//! OAuth 2.0 authorization for HTTP/SSE MCP servers (MCP Authorization spec / Taihu unified auth).
//!
//! Flow:
//! 1. Protected Resource Metadata discovery (RFC 9728) via `WWW-Authenticate: Bearer resource_metadata=...`
//!    or well-known paths.
//! 2. Authorization Server Metadata discovery (RFC 8414 / OIDC `.well-known/openid-configuration`).
//! 3. Dynamic Client Registration (RFC 7591) for a loopback redirect URI (`http://127.0.0.1:<port>/callback`).
//! 4. Interactive OAuth 2.0 Authorization Code + PKCE (`S256`) + `resource` (RFC 8707) in the user's browser.
//! 5. Atomic token persistence in `~/.1z/mcp-auth.json` and automatic refresh-token rotation.

use std::collections::BTreeMap;
use std::fs;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use base64::engine::general_purpose::{STANDARD as BASE64_STANDARD, URL_SAFE_NO_PAD};
use base64::Engine;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::sync::Mutex as AsyncMutex;
use tokio_util::sync::CancellationToken;

use crate::util;

/// Refresh access tokens proactively when fewer than 5 minutes remain before expiry.
const REFRESH_LEEWAY_MS: i64 = 5 * 60 * 1000;

/// Maximum time to wait for the user to finish authorizing in the browser.
const AUTH_CALLBACK_TIMEOUT: Duration = Duration::from_secs(300);

/// Serializes refresh-token rotation inside this process so concurrent connects never spend a
/// one-time refresh token twice.
static REFRESH_LOCK: OnceLock<AsyncMutex<()>> = OnceLock::new();

fn refresh_lock() -> &'static AsyncMutex<()> {
    REFRESH_LOCK.get_or_init(|| AsyncMutex::new(()))
}

/// Persisted OAuth 2.0 tokens for HTTP/SSE MCP servers (`~/.1z/mcp-auth.json`).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct McpOAuthStore {
    #[serde(default)]
    pub servers: BTreeMap<String, McpOAuthRecord>,
}

/// Cached OAuth 2.0 client registration and token pair for one MCP server URL.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct McpOAuthRecord {
    pub server_url: String,
    pub resource: String,
    pub authorization_endpoint: String,
    pub token_endpoint: String,
    pub client_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_secret: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<String>,
    pub access_token: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refresh_token: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at_ms: Option<i64>,
}

/// Parsed parameters from an HTTP `WWW-Authenticate: Bearer ...` header.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct WwwAuthChallenge {
    pub resource_metadata: Option<String>,
    pub scope: Option<String>,
}

/// Discovered OAuth endpoints and scope for an MCP server.
#[derive(Debug, Clone)]
pub struct DiscoveredOAuth {
    pub resource: String,
    pub authorization_endpoint: String,
    pub token_endpoint: String,
    pub registration_endpoint: Option<String>,
    pub scope: Option<String>,
}

/// Handle returned by [`spawn_authorize_server`] to cancel an in-flight browser authorization.
#[derive(Clone, Default)]
pub struct McpAuthHandle {
    token: CancellationToken,
}

impl McpAuthHandle {
    pub fn cancel(&self) {
        self.token.cancel();
    }
}

/// Progress/completion event from [`spawn_authorize_server`].
#[derive(Debug, Clone)]
pub enum McpAuthEvent {
    /// Browser authorization URL is ready (and has been opened).
    AuthorizeUrl { server_id: String, url: String },
    /// Authorization completed successfully or failed.
    Finished {
        server_id: String,
        result: Result<(), String>,
    },
}

fn normalize_url_key(url: &str) -> String {
    url.trim().to_string()
}

/// Loads `~/.1z/mcp-auth.json`, returning an empty store when missing or unreadable.
pub fn load_store(path: &Path) -> McpOAuthStore {
    let Ok(text) = fs::read_to_string(path) else {
        return McpOAuthStore::default();
    };
    serde_json::from_str(&text).unwrap_or_default()
}

fn save_store(path: &Path, store: &McpOAuthStore) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|err| format!("无法创建授权缓存目录：{err}"))?;
    }
    let text = serde_json::to_string_pretty(store)
        .map_err(|err| format!("无法序列化 MCP 授权缓存：{err}"))?;
    let file_name = path
        .file_name()
        .map(|name| name.to_string_lossy().to_string())
        .unwrap_or_else(|| "mcp-auth.json".to_string());
    let tmp = path.with_file_name(format!("{file_name}.{}.tmp", util::new_id("t")));
    fs::write(&tmp, text).map_err(|err| format!("无法写入 MCP 授权缓存：{err}"))?;
    match fs::rename(&tmp, path) {
        Ok(()) => Ok(()),
        Err(_) => {
            let _ = fs::remove_file(path);
            fs::rename(&tmp, path).map_err(|err| format!("无法保存 MCP 授权缓存：{err}"))
        }
    }
}

/// Returns true when a cached OAuth record exists for `server_url`.
pub fn has_saved_token(auth_file: &Path, server_url: &str) -> bool {
    let key = normalize_url_key(server_url);
    !key.is_empty() && load_store(auth_file).servers.contains_key(&key)
}

/// Removes any saved OAuth token for `server_url`.
pub fn clear_saved_token(auth_file: &Path, server_url: &str) -> Result<(), String> {
    let key = normalize_url_key(server_url);
    if key.is_empty() {
        return Ok(());
    }
    let mut store = load_store(auth_file);
    if store.servers.remove(&key).is_some() {
        save_store(auth_file, &store)?;
    }
    Ok(())
}

/// Parses `resource_metadata` and `scope` from a `WWW-Authenticate` header.
pub(crate) fn parse_www_authenticate(header: &str) -> WwwAuthChallenge {
    let mut out = WwwAuthChallenge::default();
    let trimmed = header.trim();
    let rest = if let Some(idx) = trimmed.to_ascii_lowercase().find("bearer") {
        trimmed[idx + "bearer".len()..].trim()
    } else {
        trimmed
    };
    let bytes = rest.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        while i < bytes.len() && (bytes[i].is_ascii_whitespace() || bytes[i] == b',') {
            i += 1;
        }
        let key_start = i;
        while i < bytes.len() && bytes[i] != b'=' && bytes[i] != b',' && !bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        let key = rest[key_start..i].trim().to_ascii_lowercase();
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() || bytes[i] != b'=' {
            while i < bytes.len() && bytes[i] != b',' {
                i += 1;
            }
            continue;
        }
        i += 1; // skip '='
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        let value = if i < bytes.len() && bytes[i] == b'"' {
            i += 1;
            let mut val = String::new();
            while i < bytes.len() && bytes[i] != b'"' {
                if bytes[i] == b'\\' && i + 1 < bytes.len() {
                    i += 1;
                }
                val.push(bytes[i] as char);
                i += 1;
            }
            if i < bytes.len() && bytes[i] == b'"' {
                i += 1;
            }
            val
        } else {
            let val_start = i;
            while i < bytes.len() && bytes[i] != b',' && !bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            rest[val_start..i].trim().to_string()
        };
        if !value.is_empty() {
            match key.as_str() {
                "resource_metadata" => out.resource_metadata = Some(value),
                "scope" => out.scope = Some(value),
                _ => {}
            }
        }
    }
    out
}

/// Returns whether the user's explicit `headers` already configure an `Authorization` header.
pub(crate) fn has_explicit_authorization(headers: &BTreeMap<String, String>) -> bool {
    headers
        .keys()
        .any(|key| key.eq_ignore_ascii_case("authorization"))
}

/// Returns a valid bearer access token from `auth_file` for `server_url`, refreshing silently when
/// the cached token is close to expiry.
pub(crate) async fn get_valid_bearer_token(
    client: &reqwest::Client,
    auth_file: &Path,
    server_url: &str,
) -> Option<String> {
    let key = normalize_url_key(server_url);
    let record = load_store(auth_file).servers.get(&key)?.clone();
    let now = util::now_ms();
    let expiring = record
        .expires_at_ms
        .is_some_and(|exp| exp <= now.saturating_add(REFRESH_LEEWAY_MS));
    if !expiring {
        return Some(record.access_token);
    }
    if record.refresh_token.is_some() {
        match refresh_bearer_token(client, auth_file, &key, Some(&record.access_token)).await {
            Ok(Some(token)) => return Some(token),
            Ok(None) | Err(_) => return None,
        }
    }
    // Token has no refresh token: still try if not strictly expired yet.
    if record.expires_at_ms.is_none_or(|exp| exp > now) {
        Some(record.access_token)
    } else {
        None
    }
}

/// Refreshes the cached OAuth token pair for `server_url` using its one-time `refresh_token`.
///
/// Serialized under [`REFRESH_LOCK`] and re-checked against disk so concurrent calls never spend
/// the same refresh token twice. Returns `Ok(Some(new_access_token))` on success, `Ok(None)` when
/// no refresh token is available or the server rejected the refresh token (`invalid_grant`), and
/// `Err(...)` for transient transport failures.
pub(crate) async fn refresh_bearer_token(
    client: &reqwest::Client,
    auth_file: &Path,
    server_url: &str,
    rejected_access_token: Option<&str>,
) -> Result<Option<String>, String> {
    let _guard = refresh_lock().lock().await;
    let key = normalize_url_key(server_url);
    let mut store = load_store(auth_file);
    let Some(existing) = store.servers.get(&key).cloned() else {
        return Ok(None);
    };
    let now = util::now_ms();
    // Another task or process may already have rotated the token while we waited for the lock.
    let already_rotated = rejected_access_token
        .is_some_and(|old| !old.is_empty() && existing.access_token != old)
        && existing
            .expires_at_ms
            .is_none_or(|exp| exp > now.saturating_add(REFRESH_LEEWAY_MS));
    if already_rotated {
        return Ok(Some(existing.access_token));
    }
    let Some(refresh_token) = existing
        .refresh_token
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    else {
        return Ok(None);
    };

    let mut pairs: Vec<(&str, &str)> = vec![
        ("grant_type", "refresh_token"),
        ("refresh_token", refresh_token),
        ("client_id", &existing.client_id),
    ];
    if !existing.resource.trim().is_empty() {
        pairs.push(("resource", &existing.resource));
    }
    let body = encode_form(&pairs);
    let mut req = client
        .post(&existing.token_endpoint)
        .header("Content-Type", "application/x-www-form-urlencoded")
        .header("Accept", "application/json")
        .body(body);
    if let Some(secret) = existing
        .client_secret
        .as_deref()
        .filter(|value| !value.is_empty())
    {
        let creds = BASE64_STANDARD.encode(format!("{}:{secret}", existing.client_id));
        req = req.header("Authorization", format!("Basic {creds}"));
    }
    let response = req
        .send()
        .await
        .map_err(|err| format!("刷新 MCP 访问令牌失败：{err}"))?;
    let status = response.status();
    let text = response.text().await.unwrap_or_default();
    if status.as_u16() == 400 || status.as_u16() == 401 {
        // Refresh token expired or revoked (e.g. `invalid_grant` after 30 days idle).
        // Clear the stale record so the UI cleanly prompts for re-authorization.
        store.servers.remove(&key);
        let _ = save_store(auth_file, &store);
        return Ok(None);
    }
    if !status.is_success() {
        return Err(format!(
            "刷新 MCP 访问令牌失败（HTTP {}）：{}",
            status.as_u16(),
            util::truncate_chars(text.trim(), 200)
        ));
    }
    let payload: Value = serde_json::from_str(&text)
        .map_err(|err| format!("令牌刷新响应不是有效 JSON：{err}"))?;
    let access_token = payload
        .get("access_token")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| "令牌刷新响应缺少 access_token".to_string())?
        .to_string();
    let new_refresh = payload
        .get("refresh_token")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
        .or_else(|| existing.refresh_token.clone());
    let expires_at_ms = payload
        .get("expires_in")
        .and_then(Value::as_i64)
        .filter(|secs| *secs > 0)
        .map(|secs| util::now_ms().saturating_add(secs.saturating_mul(1000)));
    let scope = payload
        .get("scope")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
        .or(existing.scope);

    let updated = McpOAuthRecord {
        access_token: access_token.clone(),
        refresh_token: new_refresh,
        expires_at_ms,
        scope,
        ..existing
    };
    store.servers.insert(key, updated);
    save_store(auth_file, &store)?;
    Ok(Some(access_token))
}

/// Discovers OAuth 2.0 endpoints for `server_url` using RFC 9728 + RFC 8414 / OIDC discovery.
pub async fn discover_oauth(
    client: &reqwest::Client,
    server_url: &str,
    resource_metadata_hint: Option<&str>,
) -> Result<DiscoveredOAuth, String> {
    let server_url = normalize_url_key(server_url);
    let parsed_server =
        reqwest::Url::parse(&server_url).map_err(|err| format!("无效的 MCP URL：{err}"))?;
    let origin = origin_of(&parsed_server)?;

    // Step 1: If no `resource_metadata` hint was passed, send an unauthenticated probe to read
    // the server's `WWW-Authenticate` header (RFC 9728).
    let mut challenge = WwwAuthChallenge {
        resource_metadata: resource_metadata_hint
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string),
        scope: None,
    };
    if challenge.resource_metadata.is_none() {
        let probe_body = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2024-11-05",
                "capabilities": {},
                "clientInfo": { "name": "1z", "version": env!("CARGO_PKG_VERSION") }
            }
        });
        if let Ok(resp) = client
            .post(&server_url)
            .header("Content-Type", "application/json")
            .header("Accept", "application/json, text/event-stream")
            .json(&probe_body)
            .send()
            .await
        {
            if let Some(header) = resp
                .headers()
                .get("www-authenticate")
                .and_then(|value| value.to_str().ok())
            {
                let parsed = parse_www_authenticate(header);
                if parsed.resource_metadata.is_some() {
                    challenge.resource_metadata = parsed.resource_metadata;
                }
                if parsed.scope.is_some() {
                    challenge.scope = parsed.scope;
                }
            }
        }
    }

    // Step 2: Fetch Protected Resource Metadata (RFC 9728).
    let mut prm_candidates: Vec<String> = Vec::new();
    if let Some(url) = challenge.resource_metadata.clone() {
        prm_candidates.push(url);
    }
    let path = parsed_server.path().trim_end_matches('/');
    if !path.is_empty() && path != "/" {
        prm_candidates.push(format!("{origin}/.well-known/oauth-protected-resource{path}"));
    }
    prm_candidates.push(format!("{origin}/.well-known/oauth-protected-resource"));

    let mut prm: Option<Value> = None;
    let mut last_err = String::new();
    for candidate in &prm_candidates {
        match fetch_json(client, candidate).await {
            Ok(doc) => {
                prm = Some(doc);
                break;
            }
            Err(err) => last_err = err,
        }
    }
    let prm = prm.ok_or_else(|| {
        format!(
            "无法获取 MCP 服务的 OAuth 资源元数据（.well-known/oauth-protected-resource）：{last_err}"
        )
    })?;

    let auth_server = prm
        .get("authorization_servers")
        .and_then(Value::as_array)
        .and_then(|items| items.iter().find_map(Value::as_str))
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| "OAuth 资源元数据缺少 authorization_servers".to_string())?
        .to_string();
    let resource = prm
        .get("resource")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| server_url.clone());

    let prm_scopes = extract_string_array(&prm, "resource_scopes")
        .or_else(|| extract_string_array(&prm, "scopes_supported"));

    // Step 3: Fetch Authorization Server Metadata (RFC 8414 / OIDC Discovery).
    let as_url = reqwest::Url::parse(&auth_server)
        .map_err(|err| format!("无效的 OAuth 授权服务器 URL（{auth_server}）：{err}"))?;
    let as_origin = origin_of(&as_url)?;
    let as_trimmed = auth_server.trim_end_matches('/');
    let as_path = as_url.path().trim_end_matches('/');

    let mut as_candidates = vec![
        format!("{as_trimmed}/.well-known/openid-configuration"),
        format!("{as_trimmed}/.well-known/oauth-authorization-server"),
    ];
    if !as_path.is_empty() && as_path != "/" {
        as_candidates.push(format!("{as_origin}/.well-known/oauth-authorization-server{as_path}"));
        as_candidates.push(format!("{as_origin}/.well-known/openid-configuration{as_path}"));
    }

    let mut as_meta: Option<Value> = None;
    for candidate in &as_candidates {
        match fetch_json(client, candidate).await {
            Ok(doc) => {
                as_meta = Some(doc);
                break;
            }
            Err(err) => last_err = err,
        }
    }
    let as_meta = as_meta.ok_or_else(|| {
        format!("无法获取 OAuth 授权服务器元数据（{auth_server}）：{last_err}")
    })?;

    let authorization_endpoint = as_meta
        .get("authorization_endpoint")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| "OAuth 元数据缺少 authorization_endpoint".to_string())?
        .to_string();
    let token_endpoint = as_meta
        .get("token_endpoint")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| "OAuth 元数据缺少 token_endpoint".to_string())?
        .to_string();
    let registration_endpoint = as_meta
        .get("registration_endpoint")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string);

    let scope = if let Some(scope) = challenge.scope {
        Some(scope)
    } else if let Some(scopes) = prm_scopes.filter(|list| !list.is_empty()) {
        Some(scopes.join(" "))
    } else {
        extract_string_array(&as_meta, "scopes_supported")
            .filter(|list| !list.is_empty())
            .map(|list| list.join(" "))
    };

    Ok(DiscoveredOAuth {
        resource,
        authorization_endpoint,
        token_endpoint,
        registration_endpoint,
        scope,
    })
}

/// Runs the full interactive OAuth 2.0 Authorization Code + PKCE flow for `server_url` and stores
/// the resulting `(access_token, refresh_token)` pair into `auth_file`.
///
/// `on_authorize_url` is invoked once the browser authorization URL is ready (production passes a
/// callback that opens the system browser; tests can simulate the redirect directly).
pub async fn authorize_server(
    auth_file: &Path,
    server_url: &str,
    resource_metadata_hint: Option<&str>,
    cancel: CancellationToken,
    on_authorize_url: impl FnOnce(String) -> Result<(), String>,
) -> Result<McpOAuthRecord, String> {
    let client = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(15))
        .timeout(Duration::from_secs(30))
        .build()
        .map_err(|err| format!("创建 OAuth HTTP 客户端失败：{err}"))?;

    let discovered = discover_oauth(&client, server_url, resource_metadata_hint).await?;
    let registration_endpoint = discovered.registration_endpoint.as_deref().ok_or_else(|| {
        "该 OAuth 授权服务器未提供动态客户端注册端点（registration_endpoint），无法自动完成授权".to_string()
    })?;

    // Bind a loopback listener first so the redirect_uri port is guaranteed free.
    let listener = TcpListener::bind("127.0.0.1:0")
        .map_err(|err| format!("无法启动本地 OAuth 回调监听端口：{err}"))?;
    listener
        .set_nonblocking(true)
        .map_err(|err| format!("无法设置回调端口非阻塞模式：{err}"))?;
    let port = listener
        .local_addr()
        .map_err(|err| format!("无法获取本地回调端口：{err}"))?
        .port();
    let redirect_uri = format!("http://127.0.0.1:{port}/callback");

    // Dynamic Client Registration (RFC 7591).
    let (client_id, client_secret) =
        register_dynamic_client(&client, registration_endpoint, &redirect_uri).await?;

    // Build PKCE + state + authorization URL.
    let (code_verifier, code_challenge) = generate_pkce();
    let state = generate_state();
    let authorize_url = build_authorize_url(
        &discovered.authorization_endpoint,
        &client_id,
        &redirect_uri,
        &state,
        &code_challenge,
        &discovered.resource,
        discovered.scope.as_deref(),
    )?;

    on_authorize_url(authorize_url)?;

    // Wait for the browser to redirect back to `http://127.0.0.1:<port>/callback?code=...&state=...`.
    let code = wait_for_oauth_callback(listener, &state, cancel).await?;

    // Exchange authorization code for access_token + refresh_token (STEP 3).
    let mut pairs: Vec<(&str, &str)> = vec![
        ("grant_type", "authorization_code"),
        ("client_id", &client_id),
        ("code", &code),
        ("code_verifier", &code_verifier),
        ("redirect_uri", &redirect_uri),
        ("resource", &discovered.resource),
    ];
    if let Some(scope) = discovered
        .scope
        .as_deref()
        .filter(|value| !value.is_empty())
    {
        pairs.push(("scope", scope));
    }
    let body = encode_form(&pairs);
    let mut req = client
        .post(&discovered.token_endpoint)
        .header("Content-Type", "application/x-www-form-urlencoded")
        .header("Accept", "application/json")
        .body(body);
    if let Some(secret) = client_secret.as_deref().filter(|value| !value.is_empty()) {
        let creds = BASE64_STANDARD.encode(format!("{client_id}:{secret}"));
        req = req.header("Authorization", format!("Basic {creds}"));
    }
    let response = req
        .send()
        .await
        .map_err(|err| format!("换取 OAuth 访问令牌失败：{err}"))?;
    let status = response.status();
    let text = response.text().await.unwrap_or_default();
    if !status.is_success() {
        return Err(format!(
            "换取 OAuth 访问令牌失败（HTTP {}）：{}",
            status.as_u16(),
            util::truncate_chars(text.trim(), 240)
        ));
    }
    let payload: Value = serde_json::from_str(&text)
        .map_err(|err| format!("OAuth 令牌响应不是有效 JSON：{err}"))?;
    let access_token = payload
        .get("access_token")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| "OAuth 令牌响应缺少 access_token".to_string())?
        .to_string();
    let refresh_token = payload
        .get("refresh_token")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string);
    let expires_at_ms = payload
        .get("expires_in")
        .and_then(Value::as_i64)
        .filter(|secs| *secs > 0)
        .map(|secs| util::now_ms().saturating_add(secs.saturating_mul(1000)));
    let scope = payload
        .get("scope")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
        .or(discovered.scope);

    let key = normalize_url_key(server_url);
    let record = McpOAuthRecord {
        server_url: key.clone(),
        resource: discovered.resource,
        authorization_endpoint: discovered.authorization_endpoint,
        token_endpoint: discovered.token_endpoint,
        client_id,
        client_secret,
        scope,
        access_token,
        refresh_token,
        expires_at_ms,
    };

    let mut store = load_store(auth_file);
    store.servers.insert(key, record.clone());
    save_store(auth_file, &store)?;
    Ok(record)
}

/// Starts interactive browser OAuth authorization on a background thread and reports events via
/// `on_event`.
pub fn spawn_authorize_server(
    auth_file: PathBuf,
    server_id: String,
    server_url: String,
    resource_metadata_hint: Option<String>,
    on_event: impl Fn(McpAuthEvent) + Send + Sync + 'static,
) -> Result<McpAuthHandle, String> {
    let handle = McpAuthHandle::default();
    let cancel = handle.token.clone();
    std::thread::Builder::new()
        .name("1z-mcp-oauth".into())
        .spawn(move || {
            let runtime = match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(runtime) => runtime,
                Err(err) => {
                    on_event(McpAuthEvent::Finished {
                        server_id,
                        result: Err(format!("无法启动 OAuth 授权运行时：{err}")),
                    });
                    return;
                }
            };
            let on_event = std::sync::Arc::new(on_event);
            let url_cb = on_event.clone();
            let sid_for_url = server_id.clone();
            let outcome = runtime.block_on(async move {
                authorize_server(
                    &auth_file,
                    &server_url,
                    resource_metadata_hint.as_deref(),
                    cancel,
                    move |url| {
                        url_cb(McpAuthEvent::AuthorizeUrl {
                            server_id: sid_for_url,
                            url: url.clone(),
                        });
                        open_url_in_browser(&url)
                    },
                )
                .await
                .map(|_| ())
            });
            on_event(McpAuthEvent::Finished {
                server_id,
                result: outcome,
            });
        })
        .map_err(|err| format!("无法启动 OAuth 授权线程：{err}"))?;
    Ok(handle)
}

/// Opens `url` in the user's default system browser without shell-splitting `&` query params.
pub fn open_url_in_browser(url: &str) -> Result<(), String> {
    #[cfg(windows)]
    {
        use std::ffi::OsStr;
        use std::os::windows::ffi::OsStrExt;

        #[link(name = "shell32")]
        extern "system" {
            fn ShellExecuteW(
                hwnd: *mut core::ffi::c_void,
                lp_operation: *const u16,
                lp_file: *const u16,
                lp_parameters: *const u16,
                lp_directory: *const u16,
                n_show_cmd: i32,
            ) -> isize;
        }

        let op: Vec<u16> = OsStr::new("open").encode_wide().chain(Some(0)).collect();
        let target: Vec<u16> = OsStr::new(url).encode_wide().chain(Some(0)).collect();
        // SW_SHOWNORMAL = 1; Win32 documents return values > 32 as success.
        let result = unsafe {
            ShellExecuteW(
                core::ptr::null_mut(),
                op.as_ptr(),
                target.as_ptr(),
                core::ptr::null(),
                core::ptr::null(),
                1,
            )
        };
        if result > 32 {
            Ok(())
        } else {
            Err(format!("无法打开系统浏览器（ShellExecuteW 返回 {result}）"))
        }
    }
    #[cfg(target_os = "macos")]
    {
        std::process::Command::new("open")
            .arg(url)
            .spawn()
            .map_err(|err| format!("无法打开系统浏览器：{err}"))?;
        Ok(())
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        std::process::Command::new("xdg-open")
            .arg(url)
            .spawn()
            .map_err(|err| format!("无法打开系统浏览器：{err}"))?;
        Ok(())
    }
}

async fn fetch_json(client: &reqwest::Client, url: &str) -> Result<Value, String> {
    let response = client
        .get(url)
        .header("Accept", "application/json")
        .send()
        .await
        .map_err(|err| format!("{url}：{err}"))?;
    let status = response.status();
    if !status.is_success() {
        return Err(format!("{url} 返回 HTTP {}", status.as_u16()));
    }
    let text = response
        .text()
        .await
        .map_err(|err| format!("读取 {url} 失败：{err}"))?;
    serde_json::from_str(&text).map_err(|err| format!("{url} 响应不是有效 JSON：{err}"))
}

async fn register_dynamic_client(
    client: &reqwest::Client,
    registration_endpoint: &str,
    redirect_uri: &str,
) -> Result<(String, Option<String>), String> {
    let payload = json!({
        "client_name": "1z",
        "redirect_uris": [redirect_uri],
        "grant_types": ["authorization_code", "refresh_token"],
        "response_types": ["code"],
        "token_endpoint_auth_method": "none",
    });
    let response = client
        .post(registration_endpoint)
        .header("Content-Type", "application/json")
        .header("Accept", "application/json")
        .json(&payload)
        .send()
        .await
        .map_err(|err| format!("动态注册 OAuth 客户端失败：{err}"))?;
    let status = response.status();
    let text = response.text().await.unwrap_or_default();
    if !status.is_success() {
        return Err(format!(
            "动态注册 OAuth 客户端失败（HTTP {}）：{}",
            status.as_u16(),
            util::truncate_chars(text.trim(), 240)
        ));
    }
    let doc: Value = serde_json::from_str(&text)
        .map_err(|err| format!("动态注册响应不是有效 JSON：{err}"))?;
    let client_id = doc
        .get("client_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| "动态注册响应缺少 client_id".to_string())?
        .to_string();
    let client_secret = doc
        .get("client_secret")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string);
    Ok((client_id, client_secret))
}

fn build_authorize_url(
    authorization_endpoint: &str,
    client_id: &str,
    redirect_uri: &str,
    state: &str,
    code_challenge: &str,
    resource: &str,
    scope: Option<&str>,
) -> Result<String, String> {
    let mut url = reqwest::Url::parse(authorization_endpoint)
        .map_err(|err| format!("无效的 authorization_endpoint：{err}"))?;
    {
        let mut pairs = url.query_pairs_mut();
        pairs.append_pair("response_type", "code");
        pairs.append_pair("client_id", client_id);
        pairs.append_pair("redirect_uri", redirect_uri);
        pairs.append_pair("state", state);
        pairs.append_pair("code_challenge", code_challenge);
        pairs.append_pair("code_challenge_method", "S256");
        if !resource.trim().is_empty() {
            pairs.append_pair("resource", resource);
        }
        if let Some(scope) = scope.map(str::trim).filter(|value| !value.is_empty()) {
            pairs.append_pair("scope", scope);
        }
    }
    Ok(url.to_string())
}

async fn wait_for_oauth_callback(
    listener: TcpListener,
    expected_state: &str,
    cancel: CancellationToken,
) -> Result<String, String> {
    let deadline = Instant::now() + AUTH_CALLBACK_TIMEOUT;
    loop {
        if cancel.is_cancelled() {
            return Err("已取消 OAuth 授权".to_string());
        }
        if Instant::now() >= deadline {
            return Err("等待浏览器完成 OAuth 授权超时".to_string());
        }
        match listener.accept() {
            Ok((mut stream, _addr)) => {
                let _ = stream.set_nonblocking(false);
                let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                let mut buf = [0u8; 8192];
                let read = stream.read(&mut buf).unwrap_or(0);
                if read == 0 {
                    continue;
                }
                let req_text = String::from_utf8_lossy(&buf[..read]);
                let Some(first_line) = req_text.lines().next() else {
                    continue;
                };
                let target = first_line.split_whitespace().nth(1).unwrap_or("/");
                if !target.starts_with("/callback") {
                    write_http_html(
                        &mut stream,
                        "404 Not Found",
                        "Not Found",
                        "未找到回调路径。",
                    );
                    continue;
                }
                let parsed = match reqwest::Url::parse(&format!("http://127.0.0.1{target}")) {
                    Ok(url) => url,
                    Err(_) => {
                        write_http_html(
                            &mut stream,
                            "400 Bad Request",
                            "授权回调无效",
                            "回调 URL 解析失败，请回到 1z 重新发起授权。",
                        );
                        return Err("OAuth 回调 URL 解析失败".to_string());
                    }
                };
                let params: BTreeMap<String, String> = parsed
                    .query_pairs()
                    .map(|(k, v)| (k.into_owned(), v.into_owned()))
                    .collect();
                if let Some(error) = params.get("error") {
                    let desc = params
                        .get("error_description")
                        .cloned()
                        .unwrap_or_else(|| error.clone());
                    write_http_html(
                        &mut stream,
                        "400 Bad Request",
                        "授权未完成",
                        &format!("授权失败：{desc}"),
                    );
                    return Err(format!("OAuth 授权失败：{desc}"));
                }
                let returned_state = params.get("state").map(String::as_str).unwrap_or("");
                if returned_state != expected_state {
                    write_http_html(
                        &mut stream,
                        "400 Bad Request",
                        "状态校验失败",
                        "OAuth state 不匹配，请回到 1z 重新发起授权。",
                    );
                    return Err("OAuth 回调 state 校验失败".to_string());
                }
                let Some(code) = params
                    .get("code")
                    .map(|value| value.trim().to_string())
                    .filter(|value| !value.is_empty())
                else {
                    write_http_html(
                        &mut stream,
                        "400 Bad Request",
                        "缺少授权码",
                        "回调缺少 code 参数，请回到 1z 重新发起授权。",
                    );
                    return Err("OAuth 回调缺少 code 参数".to_string());
                };
                write_http_html(
                    &mut stream,
                    "200 OK",
                    "授权成功",
                    "已完成 MCP 服务授权，可以关闭此页面并返回 1z。",
                );
                return Ok(code);
            }
            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                tokio::select! {
                    _ = tokio::time::sleep(Duration::from_millis(50)) => {}
                    _ = cancel.cancelled() => return Err("已取消 OAuth 授权".to_string()),
                }
            }
            Err(err) => return Err(format!("监听 OAuth 回调失败：{err}")),
        }
    }
}

fn write_http_html(stream: &mut std::net::TcpStream, status: &str, title: &str, message: &str) {
    let body = format!(
        "<!doctype html><html lang=\"zh-CN\"><head><meta charset=\"utf-8\"><title>{title}</title>\
         <style>body{{font-family:-apple-system,BlinkMacSystemFont,'Segoe UI',sans-serif;\
         display:flex;align-items:center;justify-content:center;min-height:100vh;margin:0;\
         background:#f7f8fa;color:#1f2328}}main{{background:#fff;padding:28px 36px;\
         border-radius:12px;box-shadow:0 6px 24px rgba(0,0,0,.08);text-align:center;\
         max-width:420px}}h1{{font-size:18px;margin:0 0 10px}}p{{margin:0;color:#57606a;\
         line-height:1.6;font-size:14px}}</style></head><body><main><h1>{title}</h1>\
         <p>{message}</p></main></body></html>"
    );
    let response = format!(
        "HTTP/1.1 {status}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(response.as_bytes());
    let _ = stream.flush();
}

fn origin_of(url: &reqwest::Url) -> Result<String, String> {
    let host = url
        .host_str()
        .ok_or_else(|| format!("URL 缺少主机名：{url}"))?;
    match url.port() {
        Some(port) => Ok(format!("{}://{host}:{port}", url.scheme())),
        None => Ok(format!("{}://{host}", url.scheme())),
    }
}

fn extract_string_array(doc: &Value, key: &str) -> Option<Vec<String>> {
    let items = doc.get(key)?.as_array()?;
    let values: Vec<String> = items
        .iter()
        .filter_map(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
        .collect();
    Some(values)
}

fn encode_form(pairs: &[(&str, &str)]) -> String {
    let mut url = reqwest::Url::parse("http://localhost").expect("valid static URL");
    {
        let mut query = url.query_pairs_mut();
        for (k, v) in pairs {
            query.append_pair(k, v);
        }
    }
    url.query().unwrap_or("").to_string()
}

fn generate_state() -> String {
    URL_SAFE_NO_PAD.encode(uuid::Uuid::new_v4().as_bytes())
}

fn generate_pkce() -> (String, String) {
    let mut bytes = [0u8; 32];
    bytes[..16].copy_from_slice(uuid::Uuid::new_v4().as_bytes());
    bytes[16..].copy_from_slice(uuid::Uuid::new_v4().as_bytes());
    let verifier = URL_SAFE_NO_PAD.encode(bytes);
    let challenge = URL_SAFE_NO_PAD.encode(sha256(verifier.as_bytes()));
    (verifier, challenge)
}

/// FIPS 180-4 SHA-256 implementation (avoids adding external crypto dependencies).
fn sha256(data: &[u8]) -> [u8; 32] {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];
    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut padded = Vec::with_capacity((data.len() + 9 + 63) & !63);
    padded.extend_from_slice(data);
    padded.push(0x80);
    while padded.len() % 64 != 56 {
        padded.push(0);
    }
    padded.extend_from_slice(&bit_len.to_be_bytes());

    for chunk in padded.as_chunks::<64>().0 {
        let mut w = [0u32; 64];
        for (i, word) in chunk.as_chunks::<4>().0.iter().enumerate() {
            w[i] = u32::from_be_bytes(*word);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);

            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
        h[5] = h[5].wrapping_add(f);
        h[6] = h[6].wrapping_add(g);
        h[7] = h[7].wrapping_add(hh);
    }

    let mut out = [0u8; 32];
    for (i, word) in h.iter().enumerate() {
        out[i * 4..i * 4 + 4].copy_from_slice(&word.to_be_bytes());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sha256_and_pkce_match_rfc7636_test_vector() {
        // RFC 7636 Appendix B test vector.
        let verifier = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
        let challenge = URL_SAFE_NO_PAD.encode(sha256(verifier.as_bytes()));
        assert_eq!(challenge, "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM");
    }

    #[test]
    fn parses_www_authenticate_resource_metadata_and_scope() {
        let header = r#"Bearer resource_metadata="https://qkb.mcp.woa.com/oauth2/.well-known/oauth-protected-resource?resource=https://qkb.mcp.woa.com/mcp/pubgm-backend-src", scope="openid profile""#;
        let parsed = parse_www_authenticate(header);
        assert_eq!(
            parsed.resource_metadata.as_deref(),
            Some("https://qkb.mcp.woa.com/oauth2/.well-known/oauth-protected-resource?resource=https://qkb.mcp.woa.com/mcp/pubgm-backend-src")
        );
        assert_eq!(parsed.scope.as_deref(), Some("openid profile"));
    }

    struct MockOAuthState {
        valid_access: Option<String>,
        valid_refresh: Option<String>,
        expected_challenge: Option<String>,
        expected_redirect: Option<String>,
        refresh_count: usize,
    }

    fn spawn_mock_oauth_mcp_server() -> (
        u16,
        std::sync::Arc<std::sync::Mutex<MockOAuthState>>,
        std::sync::Arc<std::sync::atomic::AtomicBool>,
    ) {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::{Arc, Mutex};

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock oauth server");
        listener.set_nonblocking(true).expect("set nonblocking");
        let port = listener.local_addr().unwrap().port();
        let state = Arc::new(Mutex::new(MockOAuthState {
            valid_access: None,
            valid_refresh: None,
            expected_challenge: None,
            expected_redirect: None,
            refresh_count: 0,
        }));
        let stop = Arc::new(AtomicBool::new(false));
        let state_bg = state.clone();
        let stop_bg = stop.clone();

        std::thread::spawn(move || {
            let base = format!("http://127.0.0.1:{port}");
            let resource = format!("{base}/mcp/pubgm-backend-src");
            while !stop_bg.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                        let Some((method, target, headers, body)) = read_http_request(&mut stream)
                        else {
                            continue;
                        };
                        let parsed = reqwest::Url::parse(&format!("{base}{target}")).unwrap();
                        let path = parsed.path();
                        let query: BTreeMap<String, String> = parsed
                            .query_pairs()
                            .map(|(k, v)| (k.into_owned(), v.into_owned()))
                            .collect();

                        if method == "GET" && path == "/oauth2/.well-known/oauth-protected-resource"
                        {
                            let doc = json!({
                                "authorization_servers": [format!("{base}/oauth2/")],
                                "bearer_methods_supported": ["authorization_header"],
                                "resource_scopes": ["openid", "profile", "offline", "offline_access"],
                                "resource": resource,
                            });
                            send_json(&mut stream, "200 OK", &[], &doc);
                            continue;
                        }
                        if method == "GET" && path == "/oauth2/.well-known/openid-configuration" {
                            let doc = json!({
                                "issuer": format!("{base}/oauth2/"),
                                "authorization_endpoint": format!("{base}/oauth2/authorize"),
                                "token_endpoint": format!("{base}/oauth2/token"),
                                "registration_endpoint": format!("{base}/oauth2/register"),
                                "code_challenge_methods_supported": ["S256"],
                            });
                            send_json(&mut stream, "200 OK", &[], &doc);
                            continue;
                        }
                        if method == "POST" && path == "/oauth2/register" {
                            let doc = json!({
                                "client_id": "dynamic_1z_test",
                                "token_endpoint_auth_method": "none",
                            });
                            send_json(&mut stream, "201 Created", &[], &doc);
                            continue;
                        }
                        if method == "GET" && path == "/oauth2/authorize" {
                            assert_eq!(query.get("response_type").map(String::as_str), Some("code"));
                            assert_eq!(
                                query.get("client_id").map(String::as_str),
                                Some("dynamic_1z_test")
                            );
                            assert_eq!(
                                query.get("code_challenge_method").map(String::as_str),
                                Some("S256")
                            );
                            assert_eq!(
                                query.get("resource").map(String::as_str),
                                Some(resource.as_str())
                            );
                            let redirect = query.get("redirect_uri").cloned().unwrap_or_default();
                            let state_param = query.get("state").cloned().unwrap_or_default();
                            let challenge = query.get("code_challenge").cloned().unwrap_or_default();
                            {
                                let mut guard = state_bg.lock().unwrap();
                                guard.expected_challenge = Some(challenge);
                                guard.expected_redirect = Some(redirect.clone());
                            }
                            let location = format!("{redirect}?code=code-1&state={state_param}");
                            let resp = format!(
                                "HTTP/1.1 302 Found\r\nLocation: {location}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                            );
                            let _ = stream.write_all(resp.as_bytes());
                            continue;
                        }
                        if method == "POST" && path == "/oauth2/token" {
                            let form_url =
                                reqwest::Url::parse(&format!("http://localhost/?{body}")).unwrap();
                            let form: BTreeMap<String, String> = form_url
                                .query_pairs()
                                .map(|(k, v)| (k.into_owned(), v.into_owned()))
                                .collect();
                            match form.get("grant_type").map(String::as_str) {
                                Some("authorization_code") => {
                                    let verifier = form.get("code_verifier").cloned().unwrap_or_default();
                                    let computed =
                                        URL_SAFE_NO_PAD.encode(sha256(verifier.as_bytes()));
                                    let mut guard = state_bg.lock().unwrap();
                                    if guard.expected_challenge.as_deref() == Some(computed.as_str())
                                        && guard.expected_redirect.as_deref()
                                            == form.get("redirect_uri").map(String::as_str)
                                        && form.get("code").map(String::as_str) == Some("code-1")
                                    {
                                        guard.valid_access = Some("tok-1".into());
                                        guard.valid_refresh = Some("ref-1".into());
                                        let doc = json!({
                                            "access_token": "tok-1",
                                            "refresh_token": "ref-1",
                                            "token_type": "Bearer",
                                            "expires_in": 3600,
                                        });
                                        send_json(&mut stream, "200 OK", &[], &doc);
                                    } else {
                                        send_json(
                                            &mut stream,
                                            "400 Bad Request",
                                            &[],
                                            &json!({"error": "invalid_grant"}),
                                        );
                                    }
                                }
                                Some("refresh_token") => {
                                    let mut guard = state_bg.lock().unwrap();
                                    if guard.valid_refresh.as_deref()
                                        == form.get("refresh_token").map(String::as_str)
                                    {
                                        guard.refresh_count += 1;
                                        let n = guard.refresh_count + 1;
                                        let new_access = format!("tok-{n}");
                                        let new_refresh = format!("ref-{n}");
                                        guard.valid_access = Some(new_access.clone());
                                        guard.valid_refresh = Some(new_refresh.clone());
                                        let doc = json!({
                                            "access_token": new_access,
                                            "refresh_token": new_refresh,
                                            "token_type": "Bearer",
                                            "expires_in": 3600,
                                        });
                                        send_json(&mut stream, "200 OK", &[], &doc);
                                    } else {
                                        send_json(
                                            &mut stream,
                                            "400 Bad Request",
                                            &[],
                                            &json!({"error": "invalid_grant"}),
                                        );
                                    }
                                }
                                _ => {
                                    send_json(
                                        &mut stream,
                                        "400 Bad Request",
                                        &[],
                                        &json!({"error": "unsupported_grant_type"}),
                                    );
                                }
                            }
                            continue;
                        }
                        if method == "POST" && path == "/mcp/pubgm-backend-src" {
                            let expected = state_bg
                                .lock()
                                .unwrap()
                                .valid_access
                                .clone()
                                .map(|tok| format!("Bearer {tok}"));
                            if headers.get("authorization") != expected.as_ref()
                                || expected.is_none()
                            {
                                let www = format!(
                                    "Bearer resource_metadata=\"{base}/oauth2/.well-known/oauth-protected-resource?resource={resource}\""
                                );
                                send_json(
                                    &mut stream,
                                    "401 Unauthorized",
                                    &[("WWW-Authenticate", www.as_str())],
                                    &json!({"error": "missing_bearer_token"}),
                                );
                                continue;
                            }
                            let msg: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
                            let mid = msg.get("id").cloned();
                            match msg.get("method").and_then(Value::as_str) {
                                Some("initialize") => {
                                    send_json(
                                        &mut stream,
                                        "200 OK",
                                        &[],
                                        &json!({
                                            "jsonrpc": "2.0",
                                            "id": mid,
                                            "result": {
                                                "protocolVersion": "2024-11-05",
                                                "capabilities": {"tools": {}},
                                                "serverInfo": {"name": "pubgm-qkb", "version": "1.0"}
                                            }
                                        }),
                                    );
                                }
                                Some("notifications/initialized") => {
                                    let resp = "HTTP/1.1 202 Accepted\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                                    let _ = stream.write_all(resp.as_bytes());
                                }
                                Some("tools/list") => {
                                    send_json(
                                        &mut stream,
                                        "200 OK",
                                        &[],
                                        &json!({
                                            "jsonrpc": "2.0",
                                            "id": mid,
                                            "result": {
                                                "tools": [{
                                                    "name": "search_code",
                                                    "description": "Search PUBGM backend source code",
                                                    "inputSchema": {"type": "object", "properties": {}}
                                                }]
                                            }
                                        }),
                                    );
                                }
                                _ => {
                                    send_json(
                                        &mut stream,
                                        "200 OK",
                                        &[],
                                        &json!({"jsonrpc": "2.0", "id": mid, "result": {}}),
                                    );
                                }
                            }
                            continue;
                        }
                        let resp = "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                        let _ = stream.write_all(resp.as_bytes());
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => break,
                }
            }
        });

        (port, state, stop)
    }

    fn read_http_request(
        stream: &mut std::net::TcpStream,
    ) -> Option<(String, String, BTreeMap<String, String>, String)> {
        let mut raw = Vec::new();
        let mut chunk = [0u8; 4096];
        let header_end;
        loop {
            let n = stream.read(&mut chunk).ok()?;
            if n == 0 {
                return None;
            }
            raw.extend_from_slice(&chunk[..n]);
            if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                header_end = pos + 4;
                break;
            }
        }
        let header_text = String::from_utf8_lossy(&raw[..header_end - 4]);
        let mut lines = header_text.lines();
        let first = lines.next()?;
        let mut parts = first.split_whitespace();
        let method = parts.next()?.to_string();
        let target = parts.next()?.to_string();
        let mut headers = BTreeMap::new();
        for line in lines {
            if let Some((k, v)) = line.split_once(':') {
                headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
            }
        }
        let content_len: usize = headers
            .get("content-length")
            .and_then(|v| v.parse().ok())
            .unwrap_or(0);
        while raw.len() < header_end + content_len {
            let n = stream.read(&mut chunk).ok()?;
            if n == 0 {
                break;
            }
            raw.extend_from_slice(&chunk[..n]);
        }
        let body = String::from_utf8_lossy(&raw[header_end..raw.len().min(header_end + content_len)])
            .to_string();
        Some((method, target, headers, body))
    }

    fn send_json(
        stream: &mut std::net::TcpStream,
        status: &str,
        extra_headers: &[(&str, &str)],
        doc: &Value,
    ) {
        let body = doc.to_string();
        let mut header_lines = format!(
            "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n",
            body.len()
        );
        for (k, v) in extra_headers {
            header_lines.push_str(&format!("{k}: {v}\r\n"));
        }
        header_lines.push_str("\r\n");
        let _ = stream.write_all(header_lines.as_bytes());
        let _ = stream.write_all(body.as_bytes());
        let _ = stream.flush();
    }

    #[tokio::test]
    async fn oauth_pkce_authorize_probe_refresh_and_invalid_grant_cleanup() {
        use std::sync::atomic::Ordering;

        let (port, state, stop) = spawn_mock_oauth_mcp_server();
        let server_url = format!("http://127.0.0.1:{port}/mcp/pubgm-backend-src");
        let dir = std::env::temp_dir().join(format!("1z-mcp-oauth-{}", util::new_id("t")));
        std::fs::create_dir_all(&dir).unwrap();
        let auth_file = dir.join("mcp-auth.json");
        let cfg = crate::mcp::McpServerConfig {
            url: server_url.clone(),
            transport: crate::mcp::McpTransport::HttpAuto,
            enabled: true,
            ..Default::default()
        };

        // 1. Without token: probe recognizes 401 WWW-Authenticate as auth_required without SSE noise.
        let unauth = crate::mcp::probe_server("qkb", &cfg, None, Some(&auth_file)).await;
        assert!(unauth.auth_required, "expected auth_required: {unauth:?}");
        assert!(unauth.resource_metadata.is_some());
        assert!(
            !unauth.error.as_deref().unwrap_or("").contains("SSE 回退失败"),
            "401 should not fall back to SSE: {:?}",
            unauth.error
        );

        // 2. Interactive PKCE OAuth flow (simulated browser visiting authorize URL -> loopback callback).
        let record = authorize_server(
            &auth_file,
            &server_url,
            unauth.resource_metadata.as_deref(),
            CancellationToken::new(),
            |authorize_url| {
                std::thread::spawn(move || {
                    let rt = tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                        .unwrap();
                    rt.block_on(async move {
                        let client = reqwest::Client::new();
                        let _ = client.get(&authorize_url).send().await;
                    });
                });
                Ok(())
            },
        )
        .await
        .expect("OAuth PKCE flow should succeed");
        assert_eq!(record.access_token, "tok-1");
        assert_eq!(record.refresh_token.as_deref(), Some("ref-1"));
        assert!(has_saved_token(&auth_file, &server_url));

        // 3. Probe now succeeds with Bearer token and lists tools.
        let ok = crate::mcp::probe_server("qkb", &cfg, None, Some(&auth_file)).await;
        assert!(ok.error.is_none(), "probe failed: {:?}", ok.error);
        assert!(!ok.auth_required);
        assert_eq!(ok.tools.len(), 1);
        assert_eq!(ok.tools[0].name, "search_code");

        // 4. Server expires access_token -> 401 transparently triggers one-time refresh_token rotation.
        state.lock().unwrap().valid_access = Some("expired-on-server".into());
        let refreshed = crate::mcp::probe_server("qkb", &cfg, None, Some(&auth_file)).await;
        assert!(
            refreshed.error.is_none(),
            "probe after refresh should succeed: {:?}",
            refreshed.error
        );
        assert_eq!(refreshed.tools.len(), 1);
        assert_eq!(state.lock().unwrap().refresh_count, 1);
        let stored = load_store(&auth_file);
        assert_eq!(stored.servers[&server_url].access_token, "tok-2");
        assert_eq!(
            stored.servers[&server_url].refresh_token.as_deref(),
            Some("ref-2")
        );

        // 5. Both access_token and refresh_token revoked -> invalid_grant clears stale record and prompts re-auth.
        {
            let mut guard = state.lock().unwrap();
            guard.valid_access = None;
            guard.valid_refresh = None;
        }
        let expired = crate::mcp::probe_server("qkb", &cfg, None, Some(&auth_file)).await;
        assert!(expired.auth_required, "expected auth_required after invalid_grant: {expired:?}");
        assert!(
            !has_saved_token(&auth_file, &server_url),
            "stale token should be cleared on invalid_grant"
        );

        stop.store(true, Ordering::Relaxed);
        let _ = std::fs::remove_dir_all(dir);
    }
}
