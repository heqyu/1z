//! HTTP 客户端构造：代理解析（`HTTP_PROXY`/`HTTPS_PROXY`/`ALL_PROXY`/`NO_PROXY`）、
//! User-Agent 与连接池空闲超时。
//!
//! 显式解析代理与环境变量比对，是为了与 `NO_PROXY` 的通配、后缀、`host:port`
//! 语义保持一致，并显式拒绝不支持的 SOCKS / PAC 代理。

use std::collections::HashMap;

pub use reqwest::Url;

/// 连接池空闲连接的超时默认值（毫秒）。`0` 表示禁用。
pub const DEFAULT_HTTP_IDLE_TIMEOUT_MS: i64 = 300_000;

/// 不支持的代理协议提示文案。
pub const UNSUPPORTED_PROXY_PROTOCOL_MESSAGE: &str =
    "Unsupported proxy protocol. SOCKS and PAC proxy URLs are not supported; use an HTTP or HTTPS proxy URL.";

/// 服务商请求使用的 User-Agent。
pub fn user_agent() -> String {
    format!(
        "1z/{} ({}; {})",
        env!("CARGO_PKG_VERSION"),
        std::env::consts::OS,
        std::env::consts::ARCH
    )
}

/// 在请求头未显式设置 `user-agent`（大小写不敏感）时注入默认值。
pub fn ensure_user_agent(headers: &mut std::collections::BTreeMap<String, String>) -> bool {
    if headers
        .keys()
        .any(|k| k.eq_ignore_ascii_case("user-agent"))
    {
        return false;
    }
    headers.insert("user-agent".to_string(), user_agent());
    true
}

fn default_proxy_port(protocol: &str) -> Option<u16> {
    match protocol {
        "ftp" => Some(21),
        "gopher" => Some(70),
        "http" | "ws" => Some(80),
        "https" | "wss" => Some(443),
        _ => None,
    }
}

/// 解析 `httpIdleTimeout` 配置值：数字按毫秒，`"disabled"` 为 0，
/// 空串或无法识别的值返回 `None` 表示沿用默认值。
pub fn parse_http_idle_timeout_ms(value: &serde_json::Value) -> Option<i64> {
    match value {
        serde_json::Value::Number(n) => n.as_i64().filter(|v| *v >= 0),
        serde_json::Value::String(s) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                return None;
            }
            if trimmed.eq_ignore_ascii_case("disabled") {
                return Some(0);
            }
            trimmed.parse::<i64>().ok().filter(|v| *v >= 0)
        }
        _ => None,
    }
}

fn env_get(env: Option<&HashMap<String, String>>, key: &str) -> String {
    let lower = key.to_lowercase();
    let upper = key.to_uppercase();
    if let Some(map) = env {
        if let Some(v) = map.get(&lower).or_else(|| map.get(&upper)) {
            return v.clone();
        }
    }
    std::env::var(&lower)
        .or_else(|_| std::env::var(&upper))
        .unwrap_or_default()
}

/// 主机是否应走代理。`NO_PROXY` 条目支持 `*`、`host`、`host:port`、`.suffix`、`*suffix`。
pub fn should_proxy_hostname(
    hostname: &str,
    port: u16,
    env: Option<&HashMap<String, String>>,
) -> bool {
    let no_proxy = env_get(env, "no_proxy").to_lowercase();
    if no_proxy.is_empty() {
        return true;
    }
    if no_proxy == "*" {
        return false;
    }

    no_proxy.split([',', ' ', '\t', '\n']).all(|proxy| {
        let proxy = proxy.trim();
        if proxy.is_empty() {
            return true;
        }
        let (mut proxy_hostname, proxy_port) = match proxy.rsplit_once(':') {
            Some((h, p)) if p.chars().all(|c| c.is_ascii_digit()) => {
                (h.to_string(), p.parse::<u16>().unwrap_or(0))
            }
            _ => (proxy.to_string(), 0),
        };
        if proxy_port != 0 && proxy_port != port {
            return true;
        }
        if !proxy_hostname.starts_with('.') && !proxy_hostname.starts_with('*') {
            return hostname != proxy_hostname;
        }
        if let Some(stripped) = proxy_hostname.strip_prefix('*') {
            proxy_hostname = stripped.to_string();
        }
        !hostname.ends_with(&proxy_hostname)
    })
}

/// 解析访问 `target_url` 时应使用的代理地址；返回 `None` 表示直连。
/// 代理协议不被支持（SOCKS / PAC）或 URL 非法时返回错误描述。
pub fn resolve_http_proxy_url_for_target(
    target_url: &str,
    env: Option<&HashMap<String, String>>,
) -> Result<Option<Url>, String> {
    let parsed =
        Url::parse(target_url).map_err(|e| format!("invalid target URL {target_url:?}: {e}"))?;
    let protocol = parsed.scheme();
    if protocol.is_empty() || parsed.host_str().is_none() {
        return Ok(None);
    }
    let hostname = parsed.host_str().unwrap_or("").to_lowercase();
    let port = parsed
        .port()
        .or_else(|| default_proxy_port(protocol))
        .unwrap_or(0);
    if !should_proxy_hostname(&hostname, port, env) {
        return Ok(None);
    }

    let mut proxy = env_get(env, &format!("{protocol}_proxy"));
    if proxy.is_empty() {
        proxy = env_get(env, "all_proxy");
    }
    if proxy.is_empty() {
        return Ok(None);
    }
    if !proxy.contains("://") {
        proxy = format!("{protocol}://{proxy}");
    }

    let proxy_url = Url::parse(&proxy).map_err(|e| format!("invalid proxy URL {proxy:?}: {e}"))?;
    match proxy_url.scheme() {
        "http" | "https" => Ok(Some(proxy_url)),
        other => Err(format!("{UNSUPPORTED_PROXY_PROTOCOL_MESSAGE} Got {other}:")),
    }
}

/// 为 `target_url` 构造带代理与连接池空闲超时的 `reqwest::ClientBuilder`。
/// `idle_timeout_ms == 0` 关闭空闲回收。
pub fn client_builder_for(
    target_url: &str,
    idle_timeout_ms: Option<i64>,
    env: Option<&HashMap<String, String>>,
) -> Result<reqwest::ClientBuilder, String> {
    let mut builder = reqwest::Client::builder();
    if let Some(proxy_url) = resolve_http_proxy_url_for_target(target_url, env)? {
        let proxy = reqwest::Proxy::all(proxy_url.as_str()).map_err(|e| e.to_string())?;
        builder = builder.proxy(proxy);
    }
    let idle = idle_timeout_ms.unwrap_or(DEFAULT_HTTP_IDLE_TIMEOUT_MS);
    if idle > 0 {
        builder = builder.pool_idle_timeout(std::time::Duration::from_millis(idle as u64));
    } else {
        builder = builder.pool_idle_timeout(None);
    }
    Ok(builder)
}

/// 直接构造 `reqwest::Client`。
pub fn build_client(
    target_url: &str,
    idle_timeout_ms: Option<i64>,
    env: Option<&HashMap<String, String>>,
) -> Result<reqwest::Client, String> {
    client_builder_for(target_url, idle_timeout_ms, env)?
        .build()
        .map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    #[test]
    fn resolves_https_proxy() {
        let e = env(&[("https_proxy", "http://proxy.local:8080")]);
        let url = resolve_http_proxy_url_for_target("https://api.anthropic.com/v1", Some(&e))
            .unwrap()
            .unwrap();
        assert_eq!(url.as_str(), "http://proxy.local:8080/");
    }

    #[test]
    fn no_proxy_wildcard_and_host_match() {
        let star = env(&[("https_proxy", "http://proxy:8080"), ("no_proxy", "*")]);
        assert!(
            resolve_http_proxy_url_for_target("https://x.test", Some(&star))
                .unwrap()
                .is_none()
        );
        let host = env(&[("https_proxy", "http://proxy:8080"), ("no_proxy", "x.test")]);
        assert!(
            resolve_http_proxy_url_for_target("https://x.test", Some(&host))
                .unwrap()
                .is_none()
        );
        assert!(
            resolve_http_proxy_url_for_target("https://y.test", Some(&host))
                .unwrap()
                .is_some()
        );
        let suffix = env(&[("https_proxy", "http://proxy:8080"), ("no_proxy", ".corp.test")]);
        assert!(
            resolve_http_proxy_url_for_target("https://api.corp.test", Some(&suffix))
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn rejects_socks_and_pac_proxies() {
        let socks = env(&[("https_proxy", "socks5://proxy:1080")]);
        let err = resolve_http_proxy_url_for_target("https://x.test", Some(&socks)).unwrap_err();
        assert!(err.contains("SOCKS"));
        let pac = env(&[("https_proxy", "pac+https://proxy/pac.pac")]);
        assert!(resolve_http_proxy_url_for_target("https://x.test", Some(&pac)).is_err());
    }

    #[test]
    fn bare_host_port_gets_scheme() {
        let e = env(&[("http_proxy", "proxy.local:3128")]);
        let url = resolve_http_proxy_url_for_target("http://x.test", Some(&e))
            .unwrap()
            .unwrap();
        assert_eq!(url.scheme(), "http");
    }

    #[test]
    fn user_agent_is_injected_once() {
        let mut headers = std::collections::BTreeMap::new();
        assert!(ensure_user_agent(&mut headers));
        assert_eq!(headers["user-agent"], user_agent());
        assert!(!ensure_user_agent(&mut headers));
        let mut custom = std::collections::BTreeMap::from([("User-Agent".to_string(), "x".to_string())]);
        assert!(!ensure_user_agent(&mut custom));
    }
}
