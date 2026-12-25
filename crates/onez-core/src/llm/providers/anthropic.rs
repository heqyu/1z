//! Anthropic Messages 协议服务商（`/v1/messages`）：请求构型、请求头与认证、
//! 可重放请求、重试、SSE 映射与费用计算。

pub mod build_params;
pub mod cache_control;
pub mod mapper;

use crate::llm::event_stream::{
    create_assistant_message_event_stream_with_cancellation, AssistantMessageEventStream,
    AssistantMessageEventStreamProducer,
};
use crate::llm::model::{Model, StreamingProtocolCompat};
use crate::llm::provider::{CacheRetention, Provider, SimpleStreamOptions};
use crate::llm::request::PreparedJsonRequest;
use crate::llm::retry::retry_provider_request;
use crate::llm::sse::SseEventStream;
use crate::llm::types::{Context, Usage};
use crate::llm::providers::anthropic::build_params::{build_params, BuiltParams};
use crate::llm::cost::calculate_cost;
use crate::llm::providers::anthropic::mapper::{
    emit_terminal_error, run_mapper, MapperState,
};
use async_trait::async_trait;

/// Anthropic Messages API 固定版本头。
const ANTHROPIC_VERSION: &str = "2023-06-01";

/// Anthropic Messages 服务商。
pub struct AnthropicProvider {
    /// 默认 API key；`SimpleStreamOptions::api_key` 优先。
    api_key: Option<String>,
    /// 缺少显式 key 时是否允许回退 `ANTHROPIC_API_KEY`。自定义服务商身份必须关闭，
    /// 否则会把官方密钥发给第三方端点。
    allow_env_api_key: bool,
    http: reqwest::Client,
    models: Vec<Model>,
}

impl AnthropicProvider {
    /// 使用自定义模型目录与 HTTP 客户端构造，允许回退环境变量密钥。
    pub fn with_models(
        api_key: Option<String>,
        http: reqwest::Client,
        models: Vec<Model>,
    ) -> Self {
        Self {
            api_key,
            allow_env_api_key: true,
            http,
            models,
        }
    }

    /// 构造不自带回退密钥的 Anthropic 协议服务商：认证只能来自显式传入的密钥
    /// 或请求/模型头，保持服务商 ID 作为凭证边界。
    pub fn with_models_without_env_api_key(
        api_key: Option<String>,
        http: reqwest::Client,
        models: Vec<Model>,
    ) -> Self {
        Self {
            api_key,
            allow_env_api_key: false,
            http,
            models,
        }
    }

    pub fn api_key(&self) -> Option<&str> {
        self.api_key.as_deref()
    }
}

#[async_trait]
impl Provider for AnthropicProvider {
    fn id(&self) -> &str {
        "anthropic"
    }

    fn models(&self) -> &[Model] {
        &self.models
    }

    async fn stream_simple(
        &self,
        model: &Model,
        ctx: &Context,
        opts: &SimpleStreamOptions,
    ) -> AssistantMessageEventStream {
        // 在借用上下文期间完成请求构型，后台任务只需要已拥有的请求体。
        let (mut prod, stream) =
            create_assistant_message_event_stream_with_cancellation(&opts.signal);

        let http = self.http.clone();
        let params = prepare_params(model, ctx, opts, &self.api_key, self.allow_env_api_key);
        let model = model.clone();
        let mut opts = opts.clone();
        opts.signal = prod.cancellation_token();

        tokio::spawn(async move {
            run_anthropic_stream(&mut prod, http, &model, params, &opts).await;
        });

        stream
    }
}

struct PreparedParams {
    built: BuiltParams,
    api_key_for_header: Option<String>,
}

fn prepare_params(
    model: &Model,
    ctx: &Context,
    opts: &SimpleStreamOptions,
    provider_key: &Option<String>,
    allow_env_api_key: bool,
) -> Result<PreparedParams, String> {
    let resolved_key = resolve_api_key(provider_key, opts, allow_env_api_key);
    let header_owned_auth = has_header_auth(&opts.headers) || has_header_auth(&model.headers);
    let api_key_for_header = match (resolved_key, header_owned_auth) {
        (Some(k), _) => Some(k),
        (None, true) => None,
        (None, false) => {
            return Err(format!("No API key for provider: {}", model.provider));
        }
    };

    Ok(PreparedParams {
        built: build_params(model, ctx, opts),
        api_key_for_header,
    })
}

async fn run_anthropic_stream(
    prod: &mut AssistantMessageEventStreamProducer,
    http: reqwest::Client,
    model: &Model,
    params: Result<PreparedParams, String>,
    opts: &SimpleStreamOptions,
) {
    let mut state = MapperState::new(
        model.api.clone(),
        model.provider.clone(),
        model.id.clone(),
        now_ms(),
    );
    let PreparedParams {
        built,
        api_key_for_header,
    } = match params {
        Ok(params) => params,
        Err(error) => {
            emit_terminal_error(prod, &mut state, error, false).await;
            return;
        }
    };

    let headers = assemble_headers(
        model,
        opts,
        built.beta_header.as_deref(),
        api_key_for_header.as_deref(),
    );

    let url = anthropic_messages_url(&model.base_url);
    let timeout = opts.request_timeout();
    let idle_timeout = opts.stream_idle_timeout();
    let mut builder = http.post(&url).timeout(timeout);
    for (name, value) in headers {
        builder = builder.header(name, value);
    }
    let prepared = PreparedJsonRequest::new(builder, &built.request).map_err(|error| {
        format!("failed to serialize request body: {}", error.without_url())
    });
    drop(built);
    let request = match prepared {
        Ok(request) => request,
        Err(error) => {
            emit_terminal_error(prod, &mut state, error, false).await;
            return;
        }
    };

    let response_result = retry_provider_request(
        || request.send(idle_timeout),
        opts.max_retries,
        opts.max_retry_delay,
        &opts.signal,
    )
    .await;

    let response = match response_result {
        Ok(r) => r,
        Err(err) => {
            let aborted = err.is_abort();
            emit_terminal_error(prod, &mut state, err.to_string(), aborted).await;
            return;
        }
    };

    let mut sse = SseEventStream::new(response, opts.signal.clone()).with_idle_timeout(idle_timeout);
    let cost_model = model.cost.clone();
    let cost_fn = move |usage: &Usage| calculate_cost(&cost_model, usage);
    run_mapper(&mut sse, prod, &mut state, cost_fn).await;
}

/// 解析 Messages 端点：`base_url` 已含 `/v1/messages` 时原样复用，
/// 以 `/v1` 结尾时只补 `/messages`，否则补全 `/v1/messages`。
fn anthropic_messages_url(base_url: &str) -> String {
    let base = base_url.trim_end_matches('/');
    if base.ends_with("/v1/messages") {
        base.to_string()
    } else if base.ends_with("/v1") {
        format!("{base}/messages")
    } else {
        format!("{base}/v1/messages")
    }
}

fn resolve_api_key(
    provider_key: &Option<String>,
    opts: &SimpleStreamOptions,
    allow_env_api_key: bool,
) -> Option<String> {
    opts.api_key
        .clone()
        .or_else(|| provider_key.clone())
        .or_else(|| {
            allow_env_api_key
                .then(|| std::env::var("ANTHROPIC_API_KEY").ok())
                .flatten()
                .filter(|s| !s.is_empty())
        })
}

fn has_header_auth(headers: &Option<std::collections::BTreeMap<String, String>>) -> bool {
    let Some(h) = headers else {
        return false;
    };
    const NAMES: &[&str] = &["authorization", "x-api-key", "cf-aig-authorization"];
    h.keys()
        .any(|k| NAMES.contains(&k.to_ascii_lowercase().as_str()))
}

/// 组装请求头：默认头、beta 头、会话亲和头，再合入模型与调用方请求头，
/// 最后应用解析到的 `x-api-key`。
fn assemble_headers(
    model: &Model,
    opts: &SimpleStreamOptions,
    beta_header: Option<&str>,
    api_key: Option<&str>,
) -> Vec<(String, String)> {
    let mut headers: Vec<(String, String)> = Vec::new();
    headers.push(("accept".into(), "application/json".into()));
    headers.push(("user-agent".into(), crate::llm::http::user_agent()));
    headers.push(("anthropic-version".into(), ANTHROPIC_VERSION.into()));
    if let Some(beta) = beta_header {
        headers.push(("anthropic-beta".into(), beta.into()));
    }

    if !matches!(opts.cache_retention, CacheRetention::None) {
        if let Some(session_id) = &opts.session_id {
            let send = model
                .compat
                .as_ref()
                .and_then(|c| match c {
                    StreamingProtocolCompat::AnthropicMessages(a) => Some(a),
                    _ => None,
                })
                .map(|a| a.send_session_affinity_headers.unwrap_or(false))
                .unwrap_or(false);
            if send {
                headers.push(("x-session-affinity".into(), session_id.clone()));
            }
        }
    }

    if let Some(model_headers) = &model.headers {
        for (k, v) in model_headers {
            merge_header(&mut headers, k.clone(), v.clone());
        }
    }
    if let Some(opt_headers) = &opts.headers {
        for (k, v) in opt_headers {
            merge_header(&mut headers, k.clone(), v.clone());
        }
    }

    // 调用方传入的 anthropic-beta 与生成的 beta 合并，而不是覆盖。
    if let Some(beta) = beta_header {
        let existing = headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("anthropic-beta"))
            .map(|(_, v)| v.clone());
        if let Some(existing) = existing {
            let mut merged: Vec<String> = existing
                .split(',')
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect();
            for item in beta.split(',') {
                let item = item.trim();
                if !item.is_empty() && !merged.iter().any(|m| m == item) {
                    merged.push(item.to_string());
                }
            }
            merge_header(&mut headers, "anthropic-beta".into(), merged.join(","));
        }
    }

    if let Some(key) = api_key {
        headers.retain(|(k, _)| !k.eq_ignore_ascii_case("x-api-key"));
        headers.push(("x-api-key".into(), key.into()));
    }

    headers
}

fn merge_header(headers: &mut Vec<(String, String)>, name: String, value: String) {
    let lname = name.to_ascii_lowercase();
    if let Some(slot) = headers
        .iter_mut()
        .find(|(k, _)| k.to_ascii_lowercase() == lname)
    {
        slot.1 = value;
    } else {
        headers.push((name, value));
    }
}

fn now_ms() -> i64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm::types::{Api, Content, Message, UserMessage};
    use std::collections::BTreeMap;

    fn test_model() -> Model {
        let mut m = Model::new(
            "claude-test",
            "Claude Test",
            Api::AnthropicMessages,
            "test",
            "https://api.example.test",
        );
        m.reasoning = true;
        m.context_window = 200_000;
        m.max_tokens = 4096;
        m
    }

    #[test]
    fn messages_url_avoids_double_v1() {
        assert_eq!(
            anthropic_messages_url("https://api.anthropic.com"),
            "https://api.anthropic.com/v1/messages"
        );
        assert_eq!(
            anthropic_messages_url("https://api.anthropic.com/v1"),
            "https://api.anthropic.com/v1/messages"
        );
        assert_eq!(
            anthropic_messages_url("https://api.anthropic.com/v1/"),
            "https://api.anthropic.com/v1/messages"
        );
        assert_eq!(
            anthropic_messages_url("https://copilot.tencent.com/v1/messages"),
            "https://copilot.tencent.com/v1/messages"
        );
        assert_eq!(
            anthropic_messages_url("https://copilot.tencent.com/v1/messages/"),
            "https://copilot.tencent.com/v1/messages"
        );
    }

    #[test]
    fn headers_include_version_and_beta_merge_and_api_key_wins() {
        let model = test_model();
        let opts = SimpleStreamOptions {
            headers: Some(BTreeMap::from([
                ("anthropic-beta".into(), "custom-beta".into()),
                ("x-api-key".into(), "caller-key".into()),
            ])),
            ..Default::default()
        };
        let headers = assemble_headers(&model, &opts, Some("interleaved-thinking"), Some("resolved"));
        let lookup = |name: &str| {
            headers
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case(name))
                .map(|(_, v)| v.as_str())
        };
        assert_eq!(lookup("anthropic-version"), Some("2023-06-01"));
        assert_eq!(
            lookup("anthropic-beta"),
            Some("custom-beta,interleaved-thinking")
        );
        assert_eq!(lookup("x-api-key"), Some("resolved"));
    }

    #[test]
    fn header_owned_auth_skips_api_key() {
        let model = test_model();
        let opts = SimpleStreamOptions {
            headers: Some(BTreeMap::from([(
                "Authorization".into(),
                "Bearer token".into(),
            )])),
            ..Default::default()
        };
        let prepared = prepare_params(&model, &Context::new(vec![]), &opts, &None, false).unwrap();
        assert_eq!(prepared.api_key_for_header, None);
        let missing = SimpleStreamOptions::default();
        assert!(prepare_params(&model, &Context::new(vec![]), &missing, &None, false).is_err());
    }

    #[test]
    fn response_headers_merge_dedups_and_beta() {
        let model = test_model();
        let opts = SimpleStreamOptions {
            headers: Some(BTreeMap::from([(
                "anthropic-beta".into(),
                "custom-beta, interleaved-thinking".into(),
            )])),
            ..Default::default()
        };
        let headers = assemble_headers(&model, &opts, Some("interleaved-thinking"), Some("k"));
        let beta = headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("anthropic-beta"))
            .unwrap()
            .1
            .clone();
        assert_eq!(beta, "custom-beta,interleaved-thinking");
    }

    #[test]
    fn session_affinity_header_only_when_enabled() {
        let mut model = test_model();
        model.compat = Some(StreamingProtocolCompat::AnthropicMessages(
            crate::llm::model::AnthropicMessagesCompat {
                send_session_affinity_headers: Some(true),
                ..Default::default()
            },
        ));
        let opts = SimpleStreamOptions {
            session_id: Some("sess-1".into()),
            ..Default::default()
        };
        let headers = assemble_headers(&model, &opts, None, Some("k"));
        assert!(headers
            .iter()
            .any(|(k, v)| k.eq_ignore_ascii_case("x-session-affinity") && v == "sess-1"));
    }

    fn resolve_local_request_messages(model: &Model, ctx: &Context) -> Vec<Message> {
        build_params::transform_messages(&ctx.messages, model)
    }

    #[test]
    fn assembled_context_passes_through_transform() {
        let model = test_model();
        let ctx = Context::new(vec![
            Message::User(UserMessage::new("hi", 0)),
            Message::Assistant(Box::new({
                let mut a = crate::llm::types::AssistantMessage::empty(
                    model.api.clone(),
                    &model.provider,
                    &model.id,
                    0,
                );
                a.content = vec![Content::text("hello")];
                a
            })),
        ]);
        let messages = resolve_local_request_messages(&model, &ctx);
        assert_eq!(messages.len(), 2);
    }
}
