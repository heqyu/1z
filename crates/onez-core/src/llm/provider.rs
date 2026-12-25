//! 服务商抽象与流式调用选项。
//!
//! 智能体循环只依赖 `Provider` trait，通过 `stream_simple` 发起一次流式请求并消费
//! 返回的事件流。`stream_simple` 自身返回时即已开始生产，失败一律以流上的
//! `Error` 终态事件呈现，不会 panic 或返回 `Err`。

use crate::llm::event_stream::AssistantMessageEventStream;
use crate::llm::model::Model;
use crate::llm::redact::RedactedHeaders;
use crate::llm::types::{Context, ThinkingBudgets, ThinkingLevel};
use std::collections::BTreeMap;
use std::fmt;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

/// 单次 LLM 请求（含响应流）的默认总超时。
pub const DEFAULT_LLM_API_TIMEOUT: Duration = Duration::from_secs(600);

/// 响应流两块字节之间的默认最大静默时间。
pub const DEFAULT_STREAM_IDLE_TIMEOUT: Duration = Duration::from_secs(300);

/// 传给服务商的缓存保留倾向。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CacheRetention {
    None,
    #[default]
    Short,
    Long,
}

/// 一次简单流式调用的选项。
#[derive(Clone)]
pub struct SimpleStreamOptions {
    /// API key。为 `None` 时服务商可按规则回退环境变量或请求头。
    pub api_key: Option<String>,
    /// 请求总超时。`None` 使用默认值。
    pub timeout: Option<Duration>,
    /// 响应流两字节之间的最大静默时间。`None` 使用默认值；
    /// `Some(Duration::ZERO)` 表示禁用看门狗。
    pub stream_idle_timeout: Option<Duration>,
    /// 可重试错误上的最大重试次数。`None` 视为 0。
    pub max_retries: Option<u32>,
    /// 服务端要求等待时间的上限。`None` 默认 60 秒。
    pub max_retry_delay: Option<Duration>,
    /// 额外请求头，按大小写不敏感名称覆盖服务商默认值。
    pub headers: Option<BTreeMap<String, String>>,
    /// 自由格式的服务商元数据。
    pub metadata: Option<BTreeMap<String, String>>,
    /// 提示缓存保留倾向。
    pub cache_retention: CacheRetention,
    /// 可选的会话 ID，用于会话亲和与提示缓存键。
    pub session_id: Option<String>,
    /// 取消令牌。服务商在分块之间检查它，触发时发出 `Error { reason: Aborted }`。
    pub signal: CancellationToken,
    /// 扩展思考级别。`None` / `Off` 表示关闭思考。
    pub reasoning: Option<ThinkingLevel>,
    /// 输出 token 上限覆盖。`None` 时由服务商把思考预算放进 `Model::max_tokens`。
    pub max_tokens: Option<u64>,
    /// 采样温度。仅在模型支持且思考关闭时发送。
    pub temperature: Option<f64>,
    /// 预算制思考模型的各档 token 预算。
    pub thinking_budgets: Option<ThinkingBudgets>,
}

impl Default for SimpleStreamOptions {
    fn default() -> Self {
        Self {
            api_key: None,
            timeout: Some(DEFAULT_LLM_API_TIMEOUT),
            stream_idle_timeout: Some(DEFAULT_STREAM_IDLE_TIMEOUT),
            max_retries: None,
            max_retry_delay: None,
            headers: None,
            metadata: None,
            cache_retention: CacheRetention::default(),
            session_id: None,
            signal: CancellationToken::new(),
            reasoning: None,
            max_tokens: None,
            temperature: None,
            thinking_budgets: None,
        }
    }
}

/// `Debug` 输出脱敏：`api_key` 只显示存在与否，敏感请求头值替换为占位符。
/// 解构是穷尽的，新增字段若未在此打印将无法通过编译。
impl fmt::Debug for SimpleStreamOptions {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self {
            api_key,
            timeout,
            stream_idle_timeout,
            max_retries,
            max_retry_delay,
            headers,
            metadata,
            cache_retention,
            session_id,
            signal,
            reasoning,
            max_tokens,
            temperature,
            thinking_budgets,
        } = self;
        f.debug_struct("SimpleStreamOptions")
            .field("api_key", &api_key.as_ref().map(|_| "<redacted>"))
            .field("timeout", timeout)
            .field("stream_idle_timeout", stream_idle_timeout)
            .field("max_retries", max_retries)
            .field("max_retry_delay", max_retry_delay)
            .field("headers", &headers.as_ref().map(RedactedHeaders))
            .field("metadata", metadata)
            .field("cache_retention", cache_retention)
            .field("session_id", session_id)
            .field("signal", signal)
            .field("reasoning", reasoning)
            .field("max_tokens", max_tokens)
            .field("temperature", temperature)
            .field("thinking_budgets", thinking_budgets)
            .finish()
    }
}

impl SimpleStreamOptions {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_api_key(mut self, key: impl Into<String>) -> Self {
        self.api_key = Some(key.into());
        self
    }

    pub fn with_signal(mut self, signal: CancellationToken) -> Self {
        self.signal = signal;
        self
    }

    /// 生效的推理级别，未设置时视为 `Off`。
    pub fn reasoning_level(&self) -> ThinkingLevel {
        self.reasoning.unwrap_or(ThinkingLevel::Off)
    }

    /// 生效的请求总超时。
    pub fn request_timeout(&self) -> Duration {
        self.timeout.unwrap_or(DEFAULT_LLM_API_TIMEOUT)
    }

    /// 生效的流空闲超时；为零表示禁用看门狗。
    pub fn stream_idle_timeout(&self) -> Option<Duration> {
        let duration = self
            .stream_idle_timeout
            .unwrap_or(DEFAULT_STREAM_IDLE_TIMEOUT);
        (!duration.is_zero()).then_some(duration)
    }
}

/// 按大小写不敏感名称替换或删除请求头。
pub fn set_http_header(headers: &mut BTreeMap<String, String>, name: &str, value: Option<&str>) {
    headers.retain(|existing, _| !existing.eq_ignore_ascii_case(name));
    if let Some(value) = value {
        headers.insert(name.to_owned(), value.to_owned());
    }
}

#[async_trait::async_trait]
pub trait Provider: Send + Sync {
    /// 稳定的服务商标识。
    fn id(&self) -> &str;

    /// 该服务商提供的模型列表。
    fn models(&self) -> &[Model];

    /// 对 `ctx` 与 `model` 发起一次流式请求，返回已开始生产的消费者端。
    async fn stream_simple(
        &self,
        model: &Model,
        ctx: &Context,
        opts: &SimpleStreamOptions,
    ) -> AssistantMessageEventStream;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debug_output_redacts_api_key_and_sensitive_headers() {
        let options = SimpleStreamOptions {
            api_key: Some("sk-live-SECRET-KEY".into()),
            headers: Some(BTreeMap::from([
                ("Authorization".into(), "Bearer SECRET-BEARER".into()),
                ("x-api-key".into(), "SECRET-XAPIKEY".into()),
                ("Proxy-Authorization".into(), "SECRET-PROXY".into()),
                ("Cookie".into(), "SECRET-COOKIE".into()),
                ("x-session-token".into(), "SECRET-TOKEN".into()),
                ("x-client-secret".into(), "SECRET-CLIENT".into()),
                ("X-Tenant".into(), "tenant-visible".into()),
            ])),
            max_retries: Some(3),
            ..Default::default()
        };
        let debug = format!("{options:?}");
        for secret in [
            "SECRET-KEY",
            "SECRET-BEARER",
            "SECRET-XAPIKEY",
            "SECRET-PROXY",
            "SECRET-COOKIE",
            "SECRET-TOKEN",
            "SECRET-CLIENT",
        ] {
            assert!(!debug.contains(secret), "leaked {secret} in {debug}");
        }
        assert!(debug.contains("api_key: Some(\"<redacted>\")"), "{debug}");
        assert!(debug.contains("\"X-Tenant\": \"tenant-visible\""), "{debug}");
        assert!(debug.contains("max_retries: Some(3)"), "{debug}");
    }

    #[test]
    fn timeouts_default_and_can_be_disabled() {
        let options = SimpleStreamOptions::default();
        assert_eq!(options.request_timeout(), DEFAULT_LLM_API_TIMEOUT);
        assert_eq!(options.stream_idle_timeout(), Some(DEFAULT_STREAM_IDLE_TIMEOUT));
        let disabled = SimpleStreamOptions {
            stream_idle_timeout: Some(Duration::ZERO),
            ..Default::default()
        };
        assert_eq!(disabled.stream_idle_timeout(), None);
        assert_eq!(disabled.request_timeout(), DEFAULT_LLM_API_TIMEOUT);
    }

    #[test]
    fn set_http_header_replaces_and_deletes_case_insensitively() {
        let mut headers = BTreeMap::from([
            ("Authorization".to_string(), "Bearer Old".to_string()),
            ("X-Tenant".to_string(), "tenant".to_string()),
        ]);
        set_http_header(&mut headers, "authorization", Some("Bearer New"));
        set_http_header(&mut headers, "x-tenant", None);
        assert_eq!(
            headers,
            BTreeMap::from([("authorization".to_string(), "Bearer New".to_string())])
        );
    }
}
