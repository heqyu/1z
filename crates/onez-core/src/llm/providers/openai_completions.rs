//! OpenAI 兼容的 Chat Completions 流式协议服务商（`/chat/completions`）。

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Instant;

use async_trait::async_trait;
use serde_json::{json, Map, Value};

use crate::llm::event_stream::{
    create_assistant_message_event_stream_with_cancellation, AssistantMessageEventStream,
    AssistantMessageEventStreamProducer,
};
use crate::llm::json_parse::{parse_final_tool_arguments, parse_streaming_json_preview};
use crate::llm::model::{MaxTokensField, Model, StreamingProtocolCompat};
use crate::llm::provider::SimpleStreamOptions;
use crate::llm::cost::calculate_cost;
use crate::llm::sse::SseEventStream;
use crate::llm::providers::request_reasoning_level;
use crate::llm::providers::{DELTA_FLUSH_BYTES, DELTA_FLUSH_INTERVAL};
use crate::llm::request::PreparedJsonRequest;
use crate::llm::retry::retry_provider_request;
use crate::llm::types::{
    Api, AssistantMessage, AssistantMessageEvent, Content, Context, DoneReason, ErrorReason,
    InputModality, Message, StopReason, ThinkingContent, ThinkingContentType, ThinkingLevel,
    ToolCall, Usage, UserContent,
};

/// OpenAI Chat Completions 协议服务商。
pub struct OpenAiCompletionsProvider {
    id: String,
    api_key: Option<String>,
    allow_env_api_key: bool,
    require_auth: bool,
    http: reqwest::Client,
    models: Vec<Model>,
}

impl OpenAiCompletionsProvider {
    /// 使用自定义模型与身份构造；`id == "openai"` 时允许回退 `OPENAI_API_KEY`。
    pub fn with_models(
        id: impl Into<String>,
        api_key: Option<String>,
        http: reqwest::Client,
        models: Vec<Model>,
    ) -> Self {
        let id = id.into();
        let allow_env_api_key = id == "openai";
        Self {
            id,
            api_key,
            allow_env_api_key,
            require_auth: true,
            http,
            models,
        }
    }

    /// 构造不继承 OpenAI 进程内凭证的兼容服务商。
    pub fn with_models_without_env_api_key(
        id: impl Into<String>,
        api_key: Option<String>,
        http: reqwest::Client,
        models: Vec<Model>,
    ) -> Self {
        Self {
            id: id.into(),
            api_key,
            allow_env_api_key: false,
            require_auth: true,
            http,
            models,
        }
    }

    /// 面向本地或代理的免鉴权端点；绝不继承 OpenAI 环境变量凭证。
    pub fn with_models_without_auth(
        id: impl Into<String>,
        http: reqwest::Client,
        models: Vec<Model>,
    ) -> Self {
        let mut provider = Self::with_models_without_env_api_key(id, None, http, models);
        provider.require_auth = false;
        provider
    }
}

struct PreparedRequest {
    headers: BTreeMap<String, String>,
    body: Value,
}

fn prepare_request(
    model: &Model,
    ctx: &Context,
    opts: &SimpleStreamOptions,
    provider_key: &Option<String>,
    allow_env_api_key: bool,
    require_auth: bool,
) -> Result<PreparedRequest, String> {
    let api_key = resolve_api_key(provider_key, opts, allow_env_api_key);
    let mut headers = BTreeMap::new();
    for extra in [model.headers.as_ref(), opts.headers.as_ref()]
        .into_iter()
        .flatten()
    {
        for (name, value) in extra {
            crate::llm::provider::set_http_header(&mut headers, name, Some(value));
        }
    }
    apply_api_key(&mut headers, api_key);
    crate::llm::http::ensure_user_agent(&mut headers);
    if require_auth && !has_auth_header(&headers) {
        return Err(format!("No API key for provider: {}", model.provider));
    }

    Ok(PreparedRequest {
        headers,
        body: build_request(model, ctx, opts),
    })
}

#[async_trait]
impl crate::llm::provider::Provider for OpenAiCompletionsProvider {
    fn id(&self) -> &str {
        &self.id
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
        let (mut producer, stream) =
            create_assistant_message_event_stream_with_cancellation(&opts.signal);
        let http = self.http.clone();
        let provider_key = self.api_key.clone();
        let allow_env_api_key = self.allow_env_api_key;
        let require_auth = self.require_auth;
        let preparation = prepare_request(
            model,
            ctx,
            opts,
            &provider_key,
            allow_env_api_key,
            require_auth,
        );
        let model = model.clone();
        let mut opts = opts.clone();
        opts.signal = producer.cancellation_token();

        tokio::spawn(async move {
            run_stream(&mut producer, http, &model, preparation, &opts).await;
        });

        stream
    }
}

async fn run_stream(
    producer: &mut AssistantMessageEventStreamProducer,
    http: reqwest::Client,
    model: &Model,
    preparation: Result<PreparedRequest, String>,
    opts: &SimpleStreamOptions,
) {
    let mut state = StreamState::new(model);
    let PreparedRequest { headers, body } = match preparation {
        Ok(prepared) => prepared,
        Err(error) => {
            state.error(producer, error, false).await;
            return;
        }
    };

    let url = chat_completions_url(&model.base_url);
    let timeout = opts.request_timeout();
    let idle_timeout = opts.stream_idle_timeout();
    let mut request = http.post(&url).timeout(timeout);
    for (name, value) in &headers {
        request = request.header(name, value);
    }
    let request = match PreparedJsonRequest::new(request, &body) {
        Ok(request) => request,
        Err(error) => {
            state
                .error(
                    producer,
                    format!("failed to encode request: {}", error.without_url()),
                    false,
                )
                .await;
            return;
        }
    };
    drop(body);
    let response = retry_provider_request(
        || request.send(idle_timeout),
        opts.max_retries,
        opts.max_retry_delay,
        &opts.signal,
    )
    .await;

    let response = match response {
        Ok(response) => response,
        Err(error) => {
            state
                .error(producer, error.to_string(), error.is_abort())
                .await;
            return;
        }
    };

    state.start(producer).await;
    let mut events =
        SseEventStream::new(response, opts.signal.clone()).with_idle_timeout(idle_timeout);
    loop {
        match events.next_event().await {
            Ok(Some(event)) if event.data.trim() == "[DONE]" => {
                state.finish(producer, model).await;
                return;
            }
            Ok(Some(event)) if event.data.trim().is_empty() => continue,
            Ok(Some(event)) => match serde_json::from_str::<Value>(&event.data) {
                Ok(chunk) => {
                    if let Some(message) = chunk
                        .get("error")
                        .and_then(|v| v.get("message"))
                        .and_then(Value::as_str)
                    {
                        state.error(producer, message.to_string(), false).await;
                        return;
                    }
                    state.apply_chunk(producer, &chunk).await;
                }
                Err(error) => {
                    state
                        .error(
                            producer,
                            format!("failed to parse OpenAI SSE chunk: {error}"),
                            false,
                        )
                        .await;
                    return;
                }
            },
            Ok(None) => {
                state.finish(producer, model).await;
                return;
            }
            Err(error) => {
                state
                    .error(producer, error.to_string(), error.is_abort())
                    .await;
                return;
            }
        }
    }
}

fn build_request(model: &Model, ctx: &Context, opts: &SimpleStreamOptions) -> Value {
    let mut messages = Vec::new();
    if let Some(system) = ctx.system_prompt.as_deref().filter(|s| !s.is_empty()) {
        let role = if model.reasoning && supports_developer_role(model) {
            "developer"
        } else {
            "system"
        };
        messages.push(json!({ "role": role, "content": system }));
    }
    let mut pending_tool_images = Vec::new();
    let mut last_was_tool_result = false;
    for message in &ctx.messages {
        if !matches!(message, Message::ToolResult(_)) {
            flush_tool_result_images(model, &mut messages, &mut pending_tool_images);
        }
        match message {
            Message::User(message) => {
                if last_was_tool_result && requires_assistant_after_tool_result(model) {
                    messages.push(json!({
                        "role": "assistant",
                        "content": "I have processed the tool results.",
                    }));
                }
                messages.push(json!({
                    "role": "user",
                    "content": user_content(&message.content),
                }));
                last_was_tool_result = false;
            }
            Message::Assistant(message) => {
                let assistant_content = if requires_thinking_as_text(model) {
                    let parts: Vec<Value> = message
                        .content
                        .iter()
                        .filter_map(|content| match content {
                            Content::Thinking(thinking) if !thinking.thinking.is_empty() => {
                                Some(json!({ "type": "text", "text": thinking.thinking }))
                            }
                            Content::Text(text) if !text.text.is_empty() => {
                                Some(json!({ "type": "text", "text": text.text }))
                            }
                            _ => None,
                        })
                        .collect();
                    if parts.is_empty() {
                        Value::Null
                    } else {
                        Value::Array(parts)
                    }
                } else {
                    let text = Content::text_only(&message.content, "\n");
                    if text.is_empty() {
                        Value::Null
                    } else {
                        Value::String(text)
                    }
                };
                let tool_calls: Vec<Value> = message
                    .content
                    .iter()
                    .filter_map(|content| match content {
                        Content::ToolCall(call) => Some(json!({
                            "id": call.id,
                            "type": "function",
                            "function": {
                                "name": call.name,
                                "arguments": call.arguments.to_string(),
                            }
                        })),
                        _ => None,
                    })
                    .collect();
                // 严格的中转站拒收既无 content 又无 tool_calls 的助手消息，直接丢弃。
                if assistant_content.is_null() && tool_calls.is_empty() {
                    last_was_tool_result = false;
                    continue;
                }
                let mut value = json!({
                    "role": "assistant",
                    "content": assistant_content,
                });
                if !tool_calls.is_empty() {
                    value["tool_calls"] = Value::Array(tool_calls);
                }
                if compat(model).and_then(|compat| compat.requires_reasoning_content) == Some(true)
                {
                    let reasoning: String = message
                        .content
                        .iter()
                        .filter_map(|content| match content {
                            Content::Thinking(thinking) => Some(thinking.thinking.as_str()),
                            _ => None,
                        })
                        .collect();
                    value["reasoning_content"] = Value::String(reasoning);
                }
                messages.push(value);
                last_was_tool_result = false;
            }
            Message::ToolResult(message) => {
                let text = Content::text_only(&message.content, "\n");
                let has_images = message
                    .content
                    .iter()
                    .any(|content| matches!(content, Content::Image(_)));
                let content = if !text.is_empty() {
                    text
                } else if has_images {
                    "(see attached image)".to_string()
                } else {
                    "(no tool output)".to_string()
                };
                let mut value = json!({
                    "role": "tool",
                    "tool_call_id": message.tool_call_id,
                    "content": content,
                });
                if requires_tool_result_name(model) && !message.tool_name.is_empty() {
                    value["name"] = Value::String(message.tool_name.clone());
                }
                messages.push(value);
                if model.input.contains(&InputModality::Image) {
                    pending_tool_images.extend(message.content.iter().filter_map(|content| {
                        match content {
                            Content::Image(image) => Some(json!({
                                "type": "image_url",
                                "image_url": {
                                    "url": format!("data:{};base64,{}", image.mime_type, image.data)
                                }
                            })),
                            _ => None,
                        }
                    }));
                }
                last_was_tool_result = true;
            }
        }
    }
    flush_tool_result_images(model, &mut messages, &mut pending_tool_images);

    let mut body = Map::new();
    body.insert("model".into(), Value::String(model.id.clone()));
    body.insert("messages".into(), Value::Array(messages));
    body.insert("stream".into(), Value::Bool(true));
    if supports_streaming_usage(model) {
        body.insert("stream_options".into(), json!({ "include_usage": true }));
    }
    let level = request_reasoning_level(model, opts.reasoning_level());
    let max_tokens = resolve_max_tokens(model, opts, level);
    if max_tokens > 0 {
        body.insert(max_tokens_field(model).into(), Value::from(max_tokens));
    }
    if let Some(temperature) = opts.temperature {
        body.insert("temperature".into(), Value::from(temperature));
    }
    if compat(model).and_then(|c| c.thinking_format)
        == Some(crate::llm::model::OpenaiThinkingFormat::Deepseek)
    {
        let enabled = model.reasoning && level != ThinkingLevel::Off;
        let can_disable = model.supported_thinking_levels.is_some()
            || !matches!(
                model
                    .thinking_level_map
                    .as_ref()
                    .and_then(|map| map.get(&ThinkingLevel::Off)),
                Some(None)
            );
        if enabled || can_disable {
            body.insert(
                "thinking".into(),
                json!({ "type": if enabled { "enabled" } else { "disabled" } }),
            );
        }
    }
    if model.reasoning && supports_reasoning_effort(model) {
        if let Some(effort) = crate::llm::providers::openai_reasoning_effort(model, level) {
            body.insert("reasoning_effort".into(), Value::String(effort.into()));
        }
    }
    if !ctx.tools.is_empty() {
        body.insert(
            "tools".into(),
            Value::Array(
                ctx.tools
                    .iter()
                    .map(|tool| {
                        let mut function = json!({
                            "name": tool.name,
                            "description": tool.description,
                            "parameters": crate::llm::schema::wire_parameters(tool.parameters.as_value()),
                        });
                        if supports_strict_mode(model) {
                            if let Some(strict) =
                                crate::llm::strict_schema::strict_tool_parameters(tool)
                            {
                                function["strict"] = Value::Bool(true);
                                function["parameters"] = strict;
                            }
                        }
                        json!({ "type": "function", "function": function })
                    })
                    .collect(),
            ),
        );
    }
    if supports_store(model) {
        body.insert("store".into(), Value::Bool(false));
    }
    if let Some(params) = &model.sampling_params {
        for (name, value) in params {
            body.insert(name.clone(), value.clone());
        }
    }
    Value::Object(body)
}

fn flush_tool_result_images(
    model: &Model,
    messages: &mut Vec<Value>,
    pending_images: &mut Vec<Value>,
) {
    if pending_images.is_empty() {
        return;
    }
    if requires_assistant_after_tool_result(model) {
        messages.push(json!({
            "role": "assistant",
            "content": "I have processed the tool results.",
        }));
    }
    let mut content = vec![json!({
        "type": "text",
        "text": "Attached image(s) from tool result:",
    })];
    content.append(pending_images);
    messages.push(json!({ "role": "user", "content": content }));
}

fn user_content(content: &UserContent) -> Value {
    match content {
        UserContent::Text(text) => Value::String(text.clone()),
        UserContent::Blocks(blocks) => Value::Array(
            blocks
                .iter()
                .filter_map(|block| match block {
                    Content::Text(text) => Some(json!({ "type": "text", "text": text.text })),
                    Content::Image(image) => Some(json!({
                        "type": "image_url",
                        "image_url": {
                            "url": format!("data:{};base64,{}", image.mime_type, image.data)
                        }
                    })),
                    _ => None,
                })
                .collect(),
        ),
    }
}

/// 端点规范化：已以 `/chat/completions` 结尾直接复用；末段为版本号形态时
/// 只拼 `/chat/completions`；其余补 `/v1/chat/completions`。
fn chat_completions_url(base_url: &str) -> String {
    let base = base_url.trim_end_matches('/');
    if base.ends_with("/chat/completions") {
        base.to_string()
    } else if base
        .rsplit('/')
        .next()
        .is_some_and(is_version_segment)
    {
        format!("{base}/chat/completions")
    } else {
        format!("{base}/v1/chat/completions")
    }
}

fn is_version_segment(segment: &str) -> bool {
    let Some(digits) = segment.strip_prefix('v') else {
        return false;
    };
    let digit_count = digits.chars().take_while(|ch| ch.is_ascii_digit()).count();
    digit_count > 0
        && digits
            .chars()
            .skip(digit_count)
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '-' || ch == '_')
}

fn compat(model: &Model) -> Option<&crate::llm::model::OpenaiCompletionsCompat> {
    model.compat.as_ref().and_then(|compat| match compat {
        StreamingProtocolCompat::OpenaiCompletions(compat) => Some(compat),
        _ => None,
    })
}

fn supports_streaming_usage(model: &Model) -> bool {
    compat(model)
        .and_then(|compat| compat.supports_usage_in_streaming)
        .unwrap_or(true)
}

fn supports_reasoning_effort(model: &Model) -> bool {
    compat(model)
        .and_then(|compat| compat.supports_reasoning_effort)
        .unwrap_or(model.reasoning)
}

fn supports_store(model: &Model) -> bool {
    compat(model)
        .and_then(|compat| compat.supports_store)
        .unwrap_or(false)
}

fn supports_developer_role(model: &Model) -> bool {
    compat(model)
        .and_then(|compat| compat.supports_developer_role)
        .unwrap_or(false)
}

fn supports_finish_reason(model: &Model) -> bool {
    compat(model)
        .and_then(|compat| compat.supports_finish_reason)
        .unwrap_or(true)
}

fn supports_strict_mode(model: &Model) -> bool {
    compat(model)
        .and_then(|compat| compat.supports_strict_mode)
        .unwrap_or(false)
}

fn requires_tool_result_name(model: &Model) -> bool {
    compat(model)
        .and_then(|compat| compat.requires_tool_result_name)
        .unwrap_or(false)
}

fn requires_assistant_after_tool_result(model: &Model) -> bool {
    compat(model)
        .and_then(|compat| compat.requires_assistant_after_tool_result)
        .unwrap_or(false)
}

fn requires_thinking_as_text(model: &Model) -> bool {
    compat(model)
        .and_then(|compat| compat.requires_thinking_as_text)
        .unwrap_or(false)
}

fn reasoning_counts_toward_max_tokens(model: &Model) -> bool {
    model.reasoning
        && compat(model)
            .and_then(|compat| compat.reasoning_counts_toward_max_tokens)
            .unwrap_or(false)
}

/// 解析输出上限。声明了“推理 token 计入 `max_tokens`”的模型在回答额度上额外
/// 预留当前档位的推理预算，避免长思考把回答挤成 `length` 截断。
fn resolve_max_tokens(model: &Model, opts: &SimpleStreamOptions, level: ThinkingLevel) -> u64 {
    let Some(pinned) = opts.max_tokens else {
        let base = model.max_tokens;
        return if reasoning_counts_toward_max_tokens(model) {
            base.saturating_add(
                crate::llm::providers::anthropic::build_params::thinking_budget_for_level(
                    level,
                    opts.thinking_budgets.as_ref(),
                ),
            )
        } else {
            base
        };
    };
    pinned
}

fn max_tokens_field(model: &Model) -> &'static str {
    match compat(model).and_then(|compat| compat.max_tokens_field) {
        Some(MaxTokensField::MaxCompletionTokens) => "max_completion_tokens",
        Some(MaxTokensField::MaxTokens) => "max_tokens",
        None if model.reasoning => "max_completion_tokens",
        None => "max_tokens",
    }
}

fn has_auth_header(headers: &BTreeMap<String, String>) -> bool {
    headers.keys().any(|name| {
        name.eq_ignore_ascii_case("authorization") || name.eq_ignore_ascii_case("x-api-key")
    })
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
                .then(|| std::env::var("OPENAI_API_KEY").ok())
                .flatten()
                .filter(|value| !value.is_empty())
        })
}

fn apply_api_key(headers: &mut BTreeMap<String, String>, api_key: Option<String>) {
    if let Some(key) = api_key {
        headers.retain(|name, _| !name.eq_ignore_ascii_case("authorization"));
        headers.insert("authorization".into(), format!("Bearer {key}"));
    }
}

struct ToolState {
    content_index: usize,
    id: String,
    name: String,
    arguments: String,
}

struct StreamState {
    output: AssistantMessage,
    text_index: Option<usize>,
    thinking_index: Option<usize>,
    tools: BTreeMap<usize, ToolState>,
    finish_reason: Option<DoneReason>,
    finish_error: Option<String>,
    started: bool,
    pending_text: String,
    pending_thinking: String,
    last_flush: Instant,
}

impl StreamState {
    fn new(model: &Model) -> Self {
        Self {
            output: AssistantMessage::empty(
                Api::OpenaiCompletions,
                model.provider.clone(),
                model.id.clone(),
                now_ms(),
            ),
            text_index: None,
            thinking_index: None,
            tools: BTreeMap::new(),
            finish_reason: None,
            finish_error: None,
            started: false,
            pending_text: String::new(),
            pending_thinking: String::new(),
            last_flush: Instant::now(),
        }
    }

    fn should_flush(&self, pending: &str) -> bool {
        pending.len() >= DELTA_FLUSH_BYTES || self.last_flush.elapsed() >= DELTA_FLUSH_INTERVAL
    }

    async fn flush_pending(&mut self, producer: &mut AssistantMessageEventStreamProducer) {
        self.flush_text(producer).await;
        self.flush_thinking(producer).await;
    }

    async fn flush_text(&mut self, producer: &mut AssistantMessageEventStreamProducer) {
        if self.pending_text.is_empty() {
            return;
        }
        let Some(index) = self.text_index else {
            self.pending_text.clear();
            return;
        };
        let delta = std::mem::take(&mut self.pending_text);
        self.last_flush = Instant::now();
        producer
            .push(AssistantMessageEvent::TextDelta {
                content_index: index,
                delta,
                partial: Arc::new(self.output.clone()),
            })
            .await;
    }

    async fn flush_thinking(&mut self, producer: &mut AssistantMessageEventStreamProducer) {
        if self.pending_thinking.is_empty() {
            return;
        }
        let Some(index) = self.thinking_index else {
            self.pending_thinking.clear();
            return;
        };
        let delta = std::mem::take(&mut self.pending_thinking);
        self.last_flush = Instant::now();
        producer
            .push(AssistantMessageEvent::ThinkingDelta {
                content_index: index,
                delta,
                partial: Arc::new(self.output.clone()),
            })
            .await;
    }

    async fn start(&mut self, producer: &mut AssistantMessageEventStreamProducer) {
        if !self.started {
            self.started = true;
            producer
                .push(AssistantMessageEvent::Start {
                    partial: Arc::new(self.output.clone()),
                })
                .await;
        }
    }

    async fn apply_chunk(
        &mut self,
        producer: &mut AssistantMessageEventStreamProducer,
        chunk: &Value,
    ) {
        if let Some(id) = chunk.get("id").and_then(Value::as_str) {
            self.output.response_id = Some(id.to_string());
        }
        if let Some(model) = chunk.get("model").and_then(Value::as_str) {
            self.output.response_model = Some(model.to_string());
        }
        if let Some(usage) = chunk.get("usage").filter(|v| !v.is_null()) {
            self.output.usage = parse_usage(usage);
        }

        let Some(choice) = chunk
            .get("choices")
            .and_then(Value::as_array)
            .and_then(|choices| choices.first())
        else {
            producer.commit_metadata(&self.output);
            return;
        };
        if chunk.get("usage").is_none_or(Value::is_null) {
            if let Some(usage) = choice.get("usage").filter(|v| !v.is_null()) {
                self.output.usage = parse_usage(usage);
            }
        }
        let delta = choice.get("delta").unwrap_or(&Value::Null);
        if let Some(text) = delta
            .get("content")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            self.push_text(producer, text).await;
        }
        let thinking = delta
            .get("reasoning_content")
            .or_else(|| delta.get("reasoning"))
            .or_else(|| delta.get("reasoning_text"))
            .or_else(|| delta.get("thinking"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty());
        if let Some(thinking) = thinking {
            self.push_thinking(producer, thinking).await;
        }
        if let Some(tool_calls) = delta.get("tool_calls").and_then(Value::as_array) {
            for tool in tool_calls {
                self.push_tool_delta(producer, tool).await;
            }
        }
        if let Some(reason) = choice
            .get("finish_reason")
            .and_then(Value::as_str)
            .filter(|reason| !reason.is_empty())
        {
            self.output.raw_stop_reason = Some(reason.to_string());
            match reason {
                "stop" | "end" => {
                    self.finish_reason = Some(DoneReason::Stop);
                    self.finish_error = None;
                }
                "length" => {
                    self.finish_reason = Some(DoneReason::Length);
                    self.finish_error = None;
                }
                "tool_calls" | "function_call" => {
                    self.finish_reason = Some(DoneReason::ToolUse);
                    self.finish_error = None;
                }
                other => {
                    self.finish_error = Some(format!("Provider finish_reason: {other}"));
                }
            }
        }
        producer.commit_metadata(&self.output);
    }

    async fn push_text(&mut self, producer: &mut AssistantMessageEventStreamProducer, delta: &str) {
        self.flush_thinking(producer).await;
        let index = match self.text_index {
            Some(index) => index,
            None => {
                let index = self.output.content.len();
                self.output.content.push(Content::text(""));
                self.text_index = Some(index);
                producer
                    .push(AssistantMessageEvent::TextStart {
                        content_index: index,
                        partial: Arc::new(self.output.clone()),
                    })
                    .await;
                index
            }
        };
        if let Some(Content::Text(text)) = self.output.content.get_mut(index) {
            text.text.push_str(delta);
        }
        self.pending_text.push_str(delta);
        if self.should_flush(&self.pending_text) {
            self.flush_text(producer).await;
        }
    }

    async fn push_thinking(
        &mut self,
        producer: &mut AssistantMessageEventStreamProducer,
        delta: &str,
    ) {
        self.flush_text(producer).await;
        let index = match self.thinking_index {
            Some(index) => index,
            None => {
                let index = self.output.content.len();
                self.output.content.push(Content::Thinking(ThinkingContent {
                    kind: ThinkingContentType,
                    thinking: String::new(),
                    thinking_signature: None,
                    redacted: false,
                }));
                self.thinking_index = Some(index);
                producer
                    .push(AssistantMessageEvent::ThinkingStart {
                        content_index: index,
                        partial: Arc::new(self.output.clone()),
                    })
                    .await;
                index
            }
        };
        if let Some(Content::Thinking(thinking)) = self.output.content.get_mut(index) {
            thinking.thinking.push_str(delta);
        }
        self.pending_thinking.push_str(delta);
        if self.should_flush(&self.pending_thinking) {
            self.flush_thinking(producer).await;
        }
    }

    async fn push_tool_delta(
        &mut self,
        producer: &mut AssistantMessageEventStreamProducer,
        value: &Value,
    ) {
        self.flush_pending(producer).await;
        let wire_index = value.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
        if !self.tools.contains_key(&wire_index) {
            let content_index = self.output.content.len();
            self.output
                .content
                .push(Content::tool_call("", "", json!({})));
            self.tools.insert(
                wire_index,
                ToolState {
                    content_index,
                    id: String::new(),
                    name: String::new(),
                    arguments: String::new(),
                },
            );
            producer
                .push(AssistantMessageEvent::ToolCallStart {
                    content_index,
                    partial: Arc::new(self.output.clone()),
                })
                .await;
        }

        let tool = self
            .tools
            .get_mut(&wire_index)
            .expect("tool state inserted");
        if let Some(id) = value
            .get("id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            tool.id = id.to_string();
        }
        if let Some(name) = value
            .get("function")
            .and_then(|v| v.get("name"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            tool.name = name.to_string();
        }
        let arguments = value
            .get("function")
            .and_then(|v| v.get("arguments"))
            .and_then(Value::as_str)
            .unwrap_or_default();
        tool.arguments.push_str(arguments);
        if let Some(Content::ToolCall(call)) = self.output.content.get_mut(tool.content_index) {
            call.id = tool.id.clone();
            call.name = tool.name.clone();
            call.arguments = parse_streaming_json_preview(Some(&tool.arguments));
        }
        if !arguments.is_empty() {
            producer
                .push(AssistantMessageEvent::ToolCallDelta {
                    content_index: tool.content_index,
                    delta: arguments.to_string(),
                    partial: Arc::new(self.output.clone()),
                })
                .await;
        }
    }

    async fn finish(&mut self, producer: &mut AssistantMessageEventStreamProducer, model: &Model) {
        self.flush_pending(producer).await;
        if let Some(index) = self.text_index {
            let content = match self.output.content.get(index) {
                Some(Content::Text(text)) => text.text.clone(),
                _ => String::new(),
            };
            producer
                .push(AssistantMessageEvent::TextEnd {
                    content_index: index,
                    content,
                    partial: Arc::new(self.output.clone()),
                })
                .await;
        }
        if let Some(index) = self.thinking_index {
            let content = match self.output.content.get(index) {
                Some(Content::Thinking(thinking)) => thinking.thinking.clone(),
                _ => String::new(),
            };
            producer
                .push(AssistantMessageEvent::ThinkingEnd {
                    content_index: index,
                    content,
                    partial: Arc::new(self.output.clone()),
                })
                .await;
        }
        if let Some(message) = self.finish_error.take() {
            self.error(producer, message, false).await;
            return;
        }
        if self.finish_reason.is_none() && supports_finish_reason(model) {
            self.error(
                producer,
                "Stream ended without finish_reason".to_string(),
                false,
            )
            .await;
            return;
        }
        let reason = self.finish_reason.unwrap_or(if self.tools.is_empty() {
            DoneReason::Stop
        } else {
            DoneReason::ToolUse
        });
        for tool in self.tools.values() {
            let arguments = match parse_final_tool_arguments(&tool.arguments) {
                Ok(arguments) => arguments,
                Err(_) if reason == DoneReason::Length => continue,
                Err(error) => {
                    self.error(
                        producer,
                        format!("Invalid final tool arguments: {error}"),
                        false,
                    )
                    .await;
                    return;
                }
            };
            let call = ToolCall::new(tool.id.clone(), tool.name.clone(), arguments);
            if let Some(slot) = self.output.content.get_mut(tool.content_index) {
                *slot = Content::ToolCall(call.clone());
            }
            producer
                .push(AssistantMessageEvent::ToolCallEnd {
                    content_index: tool.content_index,
                    tool_call: call,
                    partial: Arc::new(self.output.clone()),
                })
                .await;
        }
        self.output.stop_reason = reason.into();
        self.output.usage.cost = calculate_cost(&model.cost, &self.output.usage);
        producer
            .push(AssistantMessageEvent::Done {
                reason,
                message: self.output.clone(),
            })
            .await;
    }

    async fn error(
        &mut self,
        producer: &mut AssistantMessageEventStreamProducer,
        message: String,
        aborted: bool,
    ) {
        self.output.stop_reason = if aborted {
            StopReason::Aborted
        } else {
            StopReason::Error
        };
        self.output.error_message = Some(message);
        self.flush_pending(producer).await;
        producer
            .push(AssistantMessageEvent::Error {
                reason: if aborted {
                    ErrorReason::Aborted
                } else {
                    ErrorReason::Error
                },
                error: self.output.clone(),
            })
            .await;
    }
}

fn parse_usage(value: &Value) -> Usage {
    let prompt_tokens = value
        .get("prompt_tokens")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let output = value
        .get("completion_tokens")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let cache_read = value
        .get("prompt_tokens_details")
        .and_then(|v| v.get("cached_tokens"))
        .and_then(Value::as_i64)
        .or_else(|| value.get("prompt_cache_hit_tokens").and_then(Value::as_i64))
        .or_else(|| value.get("cached_tokens").and_then(Value::as_i64))
        .unwrap_or(0);
    let cache_write = value
        .get("prompt_tokens_details")
        .and_then(|v| v.get("cache_write_tokens"))
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let input = (prompt_tokens - cache_read - cache_write).max(0);
    Usage {
        input,
        output,
        cache_read,
        cache_write,
        total_tokens: input + output + cache_read + cache_write,
        cost: Default::default(),
    }
}

fn now_ms() -> i64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm::types::{Tool, UserMessage};
    use serde_json::json;

    fn model() -> Model {
        let mut m = Model::new(
            "gpt-test",
            "GPT Test",
            Api::OpenaiCompletions,
            "openai",
            "https://api.openai.com/v1",
        );
        m.max_tokens = 1024;
        m.context_window = 100_000;
        m
    }

    #[test]
    fn url_appends_version_segment_only_when_needed() {
        assert_eq!(
            chat_completions_url("https://api.openai.com/v1"),
            "https://api.openai.com/v1/chat/completions"
        );
        assert_eq!(
            chat_completions_url("https://api.example.com/api/coding/v3"),
            "https://api.example.com/api/coding/v3/chat/completions"
        );
        assert_eq!(
            chat_completions_url("https://api.example.com/v1/chat/completions"),
            "https://api.example.com/v1/chat/completions"
        );
        assert_eq!(
            chat_completions_url("https://api.example.com"),
            "https://api.example.com/v1/chat/completions"
        );
    }

    #[test]
    fn developer_role_only_for_reasoning_models_with_compat() {
        let mut m = model();
        m.reasoning = true;
        assert_eq!(
            build_request(
                &m,
                &Context {
                    system_prompt: Some("sys".into()),
                    messages: vec![Message::User(UserMessage::new("hi", 0))],
                    tools: vec![],
                },
                &SimpleStreamOptions::default(),
            )["messages"][0]["role"],
            json!("system")
        );
        m.compat = Some(StreamingProtocolCompat::OpenaiCompletions(
            crate::llm::model::OpenaiCompletionsCompat {
                supports_developer_role: Some(true),
                ..Default::default()
            },
        ));
        assert_eq!(
            build_request(
                &m,
                &Context {
                    system_prompt: Some("sys".into()),
                    messages: vec![Message::User(UserMessage::new("hi", 0))],
                    tools: vec![],
                },
                &SimpleStreamOptions::default(),
            )["messages"][0]["role"],
            json!("developer")
        );
    }

    #[test]
    fn deepseek_thinking_format_and_reasoning_content() {
        let mut m = model();
        m.reasoning = true;
        m.compat = Some(StreamingProtocolCompat::OpenaiCompletions(
            crate::llm::model::OpenaiCompletionsCompat {
                thinking_format: Some(crate::llm::model::OpenaiThinkingFormat::Deepseek),
                requires_reasoning_content: Some(true),
                ..Default::default()
            },
        ));
        let opts = SimpleStreamOptions {
            reasoning: Some(ThinkingLevel::High),
            ..Default::default()
        };
        let body = build_request(
            &m,
            &Context {
                system_prompt: None,
                messages: vec![
                    Message::User(UserMessage::new("q", 0)),
                    Message::Assistant(Box::new({
                        let mut a = AssistantMessage::empty(
                            m.api.clone(),
                            &m.provider,
                            &m.id,
                            0,
                        );
                        a.content = vec![Content::thinking("plan"), Content::text("answer")];
                        a
                    })),
                ],
                tools: vec![],
            },
            &opts,
        );
        assert_eq!(body["thinking"], json!({"type": "enabled"}));
        assert_eq!(body["messages"][1]["reasoning_content"], json!("plan"));
        assert_eq!(body["messages"][1]["content"], json!("answer"));
    }

    #[test]
    fn empty_assistant_message_is_dropped() {
        let m = model();
        let body = build_request(
            &m,
            &Context {
                system_prompt: None,
                messages: vec![
                    Message::User(UserMessage::new("q", 0)),
                    Message::Assistant(Box::new(AssistantMessage::empty(
                        m.api.clone(),
                        &m.provider,
                        &m.id,
                        0,
                    ))),
                ],
                tools: vec![],
            },
            &SimpleStreamOptions::default(),
        );
        assert_eq!(body["messages"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn tool_result_with_images_flushes_user_message() {
        let mut m = model();
        m.input = vec![InputModality::Text, InputModality::Image];
        let image = Content::Image(crate::llm::types::ImageContent {
            kind: Default::default(),
            data: "AA==".into(),
            mime_type: "image/png".into(),
        });
        let body = build_request(
            &m,
            &Context {
                system_prompt: None,
                messages: vec![
                    Message::User(UserMessage::new("q", 0)),
                    Message::ToolResult(Box::new(crate::llm::types::ToolResultMessage {
                        role: crate::llm::types::ToolResultRole,
                        tool_call_id: "c".into(),
                        tool_name: "t".into(),
                        content: vec![Content::text("out"), image],
                        details: None,
                        usage: None,
                        is_error: false,
                        timestamp: 0,
                    })),
                ],
                tools: vec![],
            },
            &SimpleStreamOptions::default(),
        );
        let messages = body["messages"].as_array().unwrap();
        assert!(messages
            .iter()
            .any(|m| m["role"] == json!("user") && m["content"].is_array()));
    }

    #[test]
    fn strict_mode_attaches_only_when_supported() {
        let mut m = model();
        m.compat = Some(StreamingProtocolCompat::OpenaiCompletions(
            crate::llm::model::OpenaiCompletionsCompat {
                supports_strict_mode: Some(true),
                ..Default::default()
            },
        ));
        let ctx = Context {
            system_prompt: None,
            messages: vec![Message::User(UserMessage::new("q", 0))],
            tools: vec![Tool {
                name: "t".into(),
                description: "d".into(),
                parameters: crate::llm::types::Schema::new(
                    json!({"type":"object","properties":{"a":{"type":"string"}}}),
                ),
            }],
        };
        let body = build_request(&m, &ctx, &SimpleStreamOptions::default());
        assert_eq!(body["tools"][0]["function"]["strict"], json!(true));
        assert_eq!(
            body["tools"][0]["function"]["parameters"]["additionalProperties"],
            json!(false)
        );
    }

    #[test]
    fn usage_parses_cache_and_output_tokens() {
        let usage = parse_usage(&json!({
            "prompt_tokens": 100,
            "completion_tokens": 20,
            "prompt_tokens_details": {"cached_tokens": 30},
        }));
        assert_eq!(usage.cache_read, 30);
        assert_eq!(usage.input, 70);
        assert_eq!(usage.output, 20);
        assert_eq!(usage.total_tokens, 120);
    }

    #[test]
    fn empty_tool_result_content_is_placeholder() {
        let m = model();
        let body = build_request(
            &m,
            &Context {
                system_prompt: None,
                messages: vec![Message::ToolResult(Box::new(
                    crate::llm::types::ToolResultMessage {
                        role: crate::llm::types::ToolResultRole,
                        tool_call_id: "c".into(),
                        tool_name: "t".into(),
                        content: vec![],
                        details: None,
                        usage: None,
                        is_error: false,
                        timestamp: 0,
                    },
                ))],
                tools: vec![],
            },
            &SimpleStreamOptions::default(),
        );
        assert_eq!(body["messages"][0]["content"], json!("(no tool output)"));
    }
}
