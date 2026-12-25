//! 确定性、脚本化的无网络服务商，供单元测试、集成测试与桌面交互测试复用。
//!
//! 支持文本、思考与工具调用三种内容块，按 `tokens_per_second` 节流分块推送，
//! 并在每个分块间响应取消令牌。

use crate::llm::event_stream::{
    create_assistant_message_event_stream_with_cancellation, AssistantMessageEventStream,
};
use crate::llm::model::Model;
use crate::llm::provider::{Provider, SimpleStreamOptions};
use crate::llm::types::{
    Api, AssistantMessage, AssistantMessageEvent, Content, Context, DoneReason, ErrorReason,
    InputModality, StopReason, TextContent, ThinkingContent,
};
use async_trait::async_trait;
use std::sync::atomic::{AtomicI64, AtomicU32, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use tokio_util::sync::CancellationToken;

const DEFAULT_PROVIDER: &str = "faux";
const DEFAULT_MODEL_ID: &str = "faux-1";
const DEFAULT_MODEL_NAME: &str = "Faux Model";
const DEFAULT_BASE_URL: &str = "http://localhost:0";
const DEFAULT_MIN_TOKEN_SIZE: usize = 3;
const DEFAULT_MAX_TOKEN_SIZE: usize = 5;

/// 脚本内容块：文本、思考或工具调用。
#[derive(Debug, Clone)]
pub enum FauxBlock {
    Text(String),
    Thinking(String),
    ToolCall {
        name: String,
        arguments: serde_json::Value,
        id: String,
    },
}

impl FauxBlock {
    pub fn text<S: Into<String>>(s: S) -> Self {
        FauxBlock::Text(s.into())
    }
    pub fn thinking<S: Into<String>>(s: S) -> Self {
        FauxBlock::Thinking(s.into())
    }
    pub fn tool_call(name: impl Into<String>, arguments: serde_json::Value) -> Self {
        FauxBlock::ToolCall {
            name: name.into(),
            arguments,
            id: faux_id("tool"),
        }
    }
}

/// 构造 `Content::Text`。
pub fn faux_text<S: Into<String>>(s: S) -> Content {
    Content::Text(TextContent {
        kind: crate::llm::types::TextContentType,
        text: s.into(),
        text_signature: None,
    })
}

/// 构造 `Content::Thinking`。
pub fn faux_thinking<S: Into<String>>(s: S) -> Content {
    Content::Thinking(ThinkingContent {
        kind: crate::llm::types::ThinkingContentType,
        thinking: s.into(),
        thinking_signature: None,
        redacted: false,
    })
}

/// 构造 `Content::ToolCall`。
pub fn faux_tool_call(name: impl Into<String>, arguments: serde_json::Value) -> Content {
    Content::tool_call(faux_id("tool"), name, arguments)
}

fn faux_id(prefix: &str) -> String {
    static COUNTER: AtomicUsize = AtomicUsize::new(0);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    format!("{prefix}-{n}")
}

fn faux_now() -> i64 {
    static T: AtomicI64 = AtomicI64::new(0);
    T.fetch_add(1, Ordering::Relaxed)
}

/// 接受字符串、单个块或块列表。
#[derive(Debug, Clone)]
pub enum FauxContent {
    Text(String),
    One(FauxBlock),
    Many(Vec<FauxBlock>),
}

impl FauxContent {
    fn into_blocks(self) -> Vec<FauxBlock> {
        match self {
            FauxContent::Text(s) => vec![FauxBlock::Text(s)],
            FauxContent::One(b) => vec![b],
            FauxContent::Many(v) => v,
        }
    }
}

impl From<&str> for FauxContent {
    fn from(s: &str) -> Self {
        FauxContent::Text(s.to_string())
    }
}
impl From<String> for FauxContent {
    fn from(s: String) -> Self {
        FauxContent::Text(s)
    }
}
impl From<FauxBlock> for FauxContent {
    fn from(b: FauxBlock) -> Self {
        FauxContent::One(b)
    }
}
impl From<Vec<FauxBlock>> for FauxContent {
    fn from(v: Vec<FauxBlock>) -> Self {
        FauxContent::Many(v)
    }
}

/// 由内容块与停止原因构造助手消息。
pub fn faux_assistant_message(
    content: impl Into<FauxContent>,
    stop_reason: StopReason,
) -> AssistantMessage {
    let blocks = content.into().into_blocks();
    let content: Vec<Content> = blocks
        .into_iter()
        .map(|b| match b {
            FauxBlock::Text(s) => faux_text(s),
            FauxBlock::Thinking(s) => faux_thinking(s),
            FauxBlock::ToolCall {
                name,
                arguments,
                id,
            } => Content::tool_call(id, name, arguments),
        })
        .collect();
    AssistantMessage {
        role: crate::llm::types::AssistantRole,
        content,
        api: Api::Faux,
        provider: DEFAULT_PROVIDER.to_string(),
        model: DEFAULT_MODEL_ID.to_string(),
        response_model: None,
        response_id: None,
        usage: crate::llm::types::Usage::zero(),
        stop_reason,
        error_message: None,
        raw_stop_reason: None,
        end_turn: None,
        timestamp: faux_now(),
    }
}

fn content_to_assistant_text(content: &[Content]) -> String {
    content
        .iter()
        .map(|c| match c {
            Content::Text(t) => t.text.clone(),
            Content::Thinking(t) => t.thinking.clone(),
            Content::ToolCall(tc) => format!("{}:{}", tc.name, tc.arguments),
            Content::Image(_) => String::new(),
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// 单个脚本步骤。
#[derive(Clone)]
#[allow(clippy::large_enum_variant)]
pub enum FauxStep {
    /// 纯文本回复（停止原因为 `Stop`）。
    Text(String),
    /// 现成的助手消息。
    Message(AssistantMessage),
    /// 调用时依据上下文快照求值。
    Factory(Arc<dyn Fn(&Context) -> AssistantMessage + Send + Sync>),
    /// 以错误结束流。
    Error(String),
}

impl std::fmt::Debug for FauxStep {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            FauxStep::Text(text) => f.debug_tuple("Text").field(text).finish(),
            FauxStep::Message(m) => f.debug_tuple("Message").field(m).finish(),
            FauxStep::Factory(_) => f.debug_struct("Factory").finish_non_exhaustive(),
            FauxStep::Error(message) => f.debug_tuple("Error").field(message).finish(),
        }
    }
}

impl FauxStep {
    pub fn message(m: AssistantMessage) -> Self {
        FauxStep::Message(m)
    }
    pub fn text<S: Into<String>>(s: S) -> Self {
        FauxStep::Text(s.into())
    }
    pub fn tool_call(name: impl Into<String>, arguments: serde_json::Value) -> Self {
        let blocks = vec![FauxBlock::tool_call(name, arguments)];
        FauxStep::Message(faux_assistant_message(blocks, StopReason::ToolUse))
    }
    pub fn factory<F>(f: F) -> Self
    where
        F: Fn(&Context) -> AssistantMessage + Send + Sync + 'static,
    {
        FauxStep::Factory(Arc::new(f))
    }
    pub fn error<S: Into<String>>(message: S) -> Self {
        FauxStep::Error(message.into())
    }
}

/// 脚本队列与流式节流参数。
#[derive(Clone)]
pub struct FauxScript {
    steps: Arc<Mutex<Vec<FauxStep>>>,
    tokens_per_second: Option<f64>,
    min_token_size: usize,
    max_token_size: usize,
    abort_after: Option<std::time::Duration>,
    calls: Arc<Mutex<Vec<Context>>>,
}

impl Default for FauxScript {
    fn default() -> Self {
        Self {
            steps: Arc::new(Mutex::new(Vec::new())),
            tokens_per_second: None,
            min_token_size: DEFAULT_MIN_TOKEN_SIZE,
            max_token_size: DEFAULT_MAX_TOKEN_SIZE,
            abort_after: None,
            calls: Arc::new(Mutex::new(Vec::new())),
        }
    }
}

impl std::fmt::Debug for FauxScript {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FauxScript")
            .field("pending", &self.steps.lock().map(|s| s.len()).unwrap_or(0))
            .field("tokens_per_second", &self.tokens_per_second)
            .field("abort_after", &self.abort_after)
            .finish()
    }
}

impl FauxScript {
    pub fn new() -> Self {
        Self::default()
    }

    /// 替换脚本队列。
    pub fn set_responses(&self, steps: Vec<FauxStep>) {
        *self.steps.lock().unwrap() = steps;
    }

    /// 追加脚本步骤。
    pub fn append_responses(&self, steps: Vec<FauxStep>) {
        self.steps.lock().unwrap().extend(steps);
    }

    pub fn with_text<S: Into<String>>(mut self, s: S) -> Self {
        self.push(FauxStep::text(s));
        self
    }
    pub fn with_thinking<S: Into<String>>(mut self, s: S) -> Self {
        let blocks = vec![FauxBlock::thinking(s)];
        self.push(FauxStep::Message(faux_assistant_message(
            blocks,
            StopReason::Stop,
        )));
        self
    }
    pub fn with_tool_call(mut self, name: impl Into<String>, arguments: serde_json::Value) -> Self {
        self.push(FauxStep::tool_call(name, arguments));
        self
    }
    pub fn with_usage_estimate(self) -> Self {
        self
    }
    pub fn with_abort_after(mut self, d: std::time::Duration) -> Self {
        self.abort_after = Some(d);
        self
    }
    pub fn with_tokens_per_second(mut self, tps: f64) -> Self {
        self.tokens_per_second = Some(tps);
        self
    }

    /// 压入一个脚本步骤。
    pub fn push(&mut self, step: FauxStep) {
        self.steps.lock().unwrap().push(step);
    }

    fn shift(&self) -> Option<FauxStep> {
        let mut guard = self.steps.lock().unwrap();
        if guard.is_empty() {
            None
        } else {
            Some(guard.remove(0))
        }
    }

    /// 已收到的上下文快照，按调用顺序排列。
    pub fn calls(&self) -> Vec<Context> {
        self.calls.lock().unwrap().clone()
    }

    pub fn pending_count(&self) -> usize {
        self.steps.lock().map(|s| s.len()).unwrap_or(0)
    }
}

#[derive(Debug, Default)]
pub struct FauxProviderState {
    pub call_count: AtomicUsize,
    pub session_ids: Mutex<Vec<Option<String>>>,
}

/// Faux 服务商。
pub struct FauxProvider {
    id: String,
    models: Vec<Model>,
    state: Arc<FauxProviderState>,
    script: FauxScript,
}

impl FauxProvider {
    /// 使用单个默认模型构造。
    pub fn new(script: FauxScript) -> Arc<Self> {
        Self::with_models(script, vec![default_faux_model()])
    }

    /// 使用自定义模型集合构造。
    pub fn with_models(script: FauxScript, models: Vec<Model>) -> Arc<Self> {
        Arc::new(Self {
            id: DEFAULT_PROVIDER.to_string(),
            models,
            state: Arc::new(FauxProviderState::default()),
            script,
        })
    }

    pub fn state(&self) -> &FauxProviderState {
        &self.state
    }
    pub fn script(&self) -> &FauxScript {
        &self.script
    }
    pub fn default_model(&self) -> &Model {
        &self.models[0]
    }
}

#[async_trait]
impl Provider for FauxProvider {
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
        let (mut prod, stream) =
            create_assistant_message_event_stream_with_cancellation(&opts.signal);

        let state = Arc::clone(&self.state);
        let script = self.script.clone();
        let id = self.id.clone();
        let model = model.clone();
        let ctx = Arc::new(ctx.clone());
        let mut opts = opts.clone();
        opts.signal = prod.cancellation_token();

        tokio::spawn(async move {
            state.call_count.fetch_add(1, Ordering::Relaxed);
            state
                .session_ids
                .lock()
                .unwrap()
                .push(opts.session_id.clone());
            script.calls.lock().unwrap().push((*ctx).clone());

            let step = script.shift();
            let mut message = match step {
                None => AssistantMessage::terminal(
                    model.api.clone(),
                    id.clone(),
                    model.id.clone(),
                    StopReason::Error,
                    "No more faux responses queued",
                    faux_now(),
                ),
                Some(FauxStep::Error(error)) => AssistantMessage::terminal(
                    model.api.clone(),
                    id.clone(),
                    model.id.clone(),
                    StopReason::Error,
                    error,
                    faux_now(),
                ),
                Some(FauxStep::Text(text)) => {
                    let mut m = faux_assistant_message(text, StopReason::Stop);
                    m.api = model.api.clone();
                    m.provider = id.clone();
                    m.model = model.id.clone();
                    m
                }
                Some(FauxStep::Message(m)) => {
                    let mut m = m;
                    m.api = model.api.clone();
                    m.provider = id.clone();
                    m.model = model.id.clone();
                    m
                }
                Some(FauxStep::Factory(f)) => {
                    let mut m = f(&ctx);
                    m.api = model.api.clone();
                    m.provider = id.clone();
                    m.model = model.id.clone();
                    m
                }
            };
            message = with_usage_estimate(message, &ctx);

            let child = opts.signal.clone();
            let timer_token = child.clone();
            let _timer = script.abort_after.map(|d| {
                tokio::spawn(async move {
                    tokio::time::sleep(d).await;
                    timer_token.cancel();
                })
            });

            stream_with_deltas(
                &mut prod,
                &mut message,
                script.min_token_size,
                script.max_token_size,
                script.tokens_per_second,
                &child,
            )
            .await;
        });

        stream
    }
}

fn default_faux_model() -> Model {
    let mut m = Model::new(
        DEFAULT_MODEL_ID,
        DEFAULT_MODEL_NAME,
        Api::Faux,
        DEFAULT_PROVIDER,
        DEFAULT_BASE_URL,
    );
    m.input = vec![InputModality::Text, InputModality::Image];
    m.context_window = 128_000;
    m.max_tokens = 16_384;
    m
}

fn estimate_tokens(text: &str) -> i64 {
    ((text.len() as f64) / 4.0).ceil() as i64
}

fn with_usage_estimate(mut message: AssistantMessage, ctx: &Context) -> AssistantMessage {
    let prompt_text = serialize_context(ctx);
    let prompt_tokens = estimate_tokens(&prompt_text);
    let output_tokens = estimate_tokens(&content_to_assistant_text(&message.content));
    message.usage = crate::llm::types::Usage {
        input: prompt_tokens,
        output: output_tokens,
        cache_read: 0,
        cache_write: 0,
        total_tokens: prompt_tokens + output_tokens,
        cost: crate::llm::types::UsageCost {
            input: 0.0,
            output: 0.0,
            cache_read: 0.0,
            cache_write: 0.0,
            total: 0.0,
        },
    };
    message
}

fn serialize_context(ctx: &Context) -> String {
    let mut parts = Vec::new();
    if let Some(sys) = ctx.system_prompt.as_deref() {
        parts.push(format!("system:{sys}"));
    }
    for msg in &ctx.messages {
        match msg {
            crate::llm::types::Message::User(u) => {
                parts.push(format!("user:{}", user_content_text(&u.content)));
            }
            crate::llm::types::Message::Assistant(a) => {
                parts.push(format!(
                    "assistant:{}",
                    content_to_assistant_text(&a.content)
                ));
            }
            crate::llm::types::Message::ToolResult(t) => {
                let text: String = t
                    .content
                    .iter()
                    .map(|c| match c {
                        Content::Text(t) => t.text.clone(),
                        _ => String::new(),
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
                parts.push(format!("toolResult:{}:{}", t.tool_name, text));
            }
        }
    }
    parts.join("\n\n")
}

fn user_content_text(c: &crate::llm::types::UserContent) -> String {
    match c {
        crate::llm::types::UserContent::Text(s) => s.clone(),
        crate::llm::types::UserContent::Blocks(blocks) => blocks
            .iter()
            .map(|b| match b {
                Content::Text(t) => t.text.clone(),
                Content::Image(i) => format!("[image:{}:{}]", i.mime_type, i.data.len()),
                _ => String::new(),
            })
            .collect::<Vec<_>>()
            .join("\n"),
    }
}

/// 按块依次推送 `Start`、`*Start` / `*Delta` / `*End`，并以 `Done` / `Error` 收尾。
async fn stream_with_deltas(
    prod: &mut crate::llm::event_stream::AssistantMessageEventStreamProducer,
    message: &mut AssistantMessage,
    min_token_size: usize,
    max_token_size: usize,
    tokens_per_second: Option<f64>,
    signal: &CancellationToken,
) {
    let mut partial = AssistantMessage {
        content: Vec::new(),
        stop_reason: StopReason::Pending,
        ..message.clone()
    };

    if signal.is_cancelled() {
        let aborted = create_aborted_message(&partial);
        prod.push(AssistantMessageEvent::Error {
            reason: ErrorReason::Aborted,
            error: aborted.clone(),
        })
        .await;
        *message = aborted;
        return;
    }

    prod.push(AssistantMessageEvent::Start {
        partial: Arc::new(partial.clone()),
    })
    .await;

    let mut abort_into_message = None::<AssistantMessage>;
    for index in 0..message.content.len() {
        if signal.is_cancelled() {
            abort_into_message = Some(create_aborted_message(&partial));
            break;
        }

        let block = message.content[index].clone();
        match &block {
            Content::Thinking(tc) => {
                partial.content.push(faux_thinking(""));
                prod.push(AssistantMessageEvent::ThinkingStart {
                    content_index: index,
                    partial: Arc::new(partial.clone()),
                })
                .await;
                for chunk in
                    split_string_by_token_size(&tc.thinking, min_token_size, max_token_size)
                {
                    schedule_chunk(&chunk, tokens_per_second).await;
                    if signal.is_cancelled() {
                        abort_into_message = Some(create_aborted_message(&partial));
                        break;
                    }
                    if let Content::Thinking(slot) = &mut partial.content[index] {
                        slot.thinking.push_str(&chunk);
                    }
                    prod.push(AssistantMessageEvent::ThinkingDelta {
                        content_index: index,
                        delta: chunk,
                        partial: Arc::new(partial.clone()),
                    })
                    .await;
                }
                if abort_into_message.is_some() {
                    break;
                }
                prod.push(AssistantMessageEvent::ThinkingEnd {
                    content_index: index,
                    content: tc.thinking.clone(),
                    partial: Arc::new(partial.clone()),
                })
                .await;
            }
            Content::Text(tc) => {
                partial.content.push(faux_text(""));
                prod.push(AssistantMessageEvent::TextStart {
                    content_index: index,
                    partial: Arc::new(partial.clone()),
                })
                .await;
                for chunk in split_string_by_token_size(&tc.text, min_token_size, max_token_size) {
                    schedule_chunk(&chunk, tokens_per_second).await;
                    if signal.is_cancelled() {
                        abort_into_message = Some(create_aborted_message(&partial));
                        break;
                    }
                    if let Content::Text(slot) = &mut partial.content[index] {
                        slot.text.push_str(&chunk);
                    }
                    prod.push(AssistantMessageEvent::TextDelta {
                        content_index: index,
                        delta: chunk,
                        partial: Arc::new(partial.clone()),
                    })
                    .await;
                }
                if abort_into_message.is_some() {
                    break;
                }
                prod.push(AssistantMessageEvent::TextEnd {
                    content_index: index,
                    content: tc.text.clone(),
                    partial: Arc::new(partial.clone()),
                })
                .await;
            }
            Content::ToolCall(tc) => {
                partial.content.push(Content::tool_call(
                    tc.id.clone(),
                    tc.name.clone(),
                    serde_json::Value::Object(Default::default()),
                ));
                prod.push(AssistantMessageEvent::ToolCallStart {
                    content_index: index,
                    partial: Arc::new(partial.clone()),
                })
                .await;
                for chunk in split_string_by_token_size(
                    &tc.arguments.to_string(),
                    min_token_size,
                    max_token_size,
                ) {
                    schedule_chunk(&chunk, tokens_per_second).await;
                    if signal.is_cancelled() {
                        abort_into_message = Some(create_aborted_message(&partial));
                        break;
                    }
                    prod.push(AssistantMessageEvent::ToolCallDelta {
                        content_index: index,
                        delta: chunk,
                        partial: Arc::new(partial.clone()),
                    })
                    .await;
                }
                if abort_into_message.is_some() {
                    break;
                }
                if let Content::ToolCall(slot) = &mut partial.content[index] {
                    slot.arguments = tc.arguments.clone();
                }
                prod.push(AssistantMessageEvent::ToolCallEnd {
                    content_index: index,
                    tool_call: tc.clone(),
                    partial: Arc::new(partial.clone()),
                })
                .await;
            }
            Content::Image(image) => {
                // 图片块不流式推送，但仍占用槽位，避免后续块的下标错位。
                partial.content.push(Content::Image(image.clone()));
            }
        }
    }

    if let Some(aborted) = abort_into_message {
        prod.push(AssistantMessageEvent::Error {
            reason: ErrorReason::Aborted,
            error: aborted.clone(),
        })
        .await;
        *message = aborted;
        return;
    }

    match message.stop_reason {
        StopReason::Pending => {
            let err = AssistantMessage::terminal(
                message.api.clone(),
                message.provider.clone(),
                message.model.clone(),
                StopReason::Error,
                "Faux response ended without a stop reason",
                faux_now(),
            );
            prod.push(AssistantMessageEvent::Error {
                reason: ErrorReason::Error,
                error: err.clone(),
            })
            .await;
            *message = err;
        }
        StopReason::Error | StopReason::Aborted => {
            let reason = matches!(message.stop_reason, StopReason::Aborted)
                .then_some(ErrorReason::Aborted)
                .unwrap_or(ErrorReason::Error);
            prod.push(AssistantMessageEvent::Error {
                reason,
                error: message.clone(),
            })
            .await;
        }
        StopReason::Stop | StopReason::Length | StopReason::ToolUse => {
            let reason = match message.stop_reason {
                StopReason::Stop => DoneReason::Stop,
                StopReason::Length => DoneReason::Length,
                StopReason::ToolUse => DoneReason::ToolUse,
                _ => unreachable!(),
            };
            prod.push(AssistantMessageEvent::Done {
                reason,
                message: message.clone(),
            })
            .await;
        }
    }
}

fn create_aborted_message(partial: &AssistantMessage) -> AssistantMessage {
    let mut m = partial.clone();
    m.stop_reason = StopReason::Aborted;
    m.error_message = Some("Request was aborted".to_string());
    m.timestamp = faux_now();
    m
}

async fn schedule_chunk(chunk: &str, tokens_per_second: Option<f64>) {
    match tokens_per_second {
        Some(tps) if tps > 0.0 => {
            let delay_ms = (estimate_tokens(chunk) as f64 / tps) * 1000.0;
            if delay_ms > 0.0 {
                tokio::time::sleep(std::time::Duration::from_millis(delay_ms as u64)).await;
            } else {
                tokio::task::yield_now().await;
            }
        }
        _ => tokio::task::yield_now().await,
    }
}

fn split_string_by_token_size(text: &str, min: usize, max: usize) -> Vec<String> {
    if text.is_empty() {
        return vec![String::new()];
    }
    let span = max.saturating_sub(min).max(1);
    let chars: Vec<&str> = text.char_indices().map(|(i, _)| &text[i..]).collect();
    let n = chars.len();
    let mut chunks = Vec::new();
    let mut i = 0;
    while i < n {
        let token_size = min + (faux_next_u32() as usize % (span + 1));
        let char_size = (token_size * 4).max(1);
        let end = (i + char_size).min(n);
        let start_byte = text.len() - chars[i].len();
        let end_byte = if end < n {
            text.len() - chars[end].len()
        } else {
            text.len()
        };
        chunks.push(text[start_byte..end_byte].to_string());
        i = end;
    }
    if chunks.is_empty() {
        vec![String::new()]
    } else {
        chunks
    }
}

fn faux_next_u32() -> u32 {
    static SEED: AtomicU32 = AtomicU32::new(0x9E3779B9);
    let mut x = SEED.fetch_add(1, Ordering::Relaxed);
    x ^= x << 13;
    x ^= x >> 17;
    x ^= x << 5;
    x
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm::types::UserMessage;

    #[tokio::test]
    async fn streams_blocks_and_records_calls() {
        let script = FauxScript::new();
        script.set_responses(vec![FauxStep::Message(faux_assistant_message(
            vec![
                FauxBlock::thinking("plan"),
                FauxBlock::text("answer"),
                FauxBlock::tool_call("read", serde_json::json!({"path": "a"})),
            ],
            StopReason::ToolUse,
        ))]);
        let provider = FauxProvider::new(script.clone());
        let model = provider.default_model().clone();
        let ctx = Context::new(vec![Message::User(UserMessage::new("hi", 0))]);
        let mut stream = provider
            .stream_simple(&model, &ctx, &SimpleStreamOptions::default())
            .await;
        let mut tags = Vec::new();
        while let Some(event) = stream.next().await {
            tags.push(event.type_tag());
        }
        assert!(tags.contains(&"thinking_start"));
        assert!(tags.contains(&"text_end"));
        assert!(tags.contains(&"toolcall_end"));
        assert_eq!(*tags.last().unwrap(), "done");
        assert_eq!(script.calls().len(), 1);
        assert_eq!(provider.state().call_count.load(Ordering::Relaxed), 1);
    }

    #[tokio::test]
    async fn error_step_emits_error_terminal() {
        let script = FauxScript::new();
        script.set_responses(vec![FauxStep::error("boom")]);
        let provider = FauxProvider::new(script);
        let model = provider.default_model().clone();
        let mut stream = provider
            .stream_simple(
                &model,
                &Context::default(),
                &SimpleStreamOptions::default(),
            )
            .await;
        let mut last = None;
        while let Some(event) = stream.next().await {
            last = Some(event);
        }
        assert!(matches!(last, Some(AssistantMessageEvent::Error { .. })));
    }

    #[tokio::test]
    async fn cancellation_emits_aborted_error() {
        let script = FauxScript::new()
            .with_abort_after(std::time::Duration::from_millis(1))
            .with_tokens_per_second(1.0);
        script.set_responses(vec![FauxStep::Message(faux_assistant_message(
            "a very long answer that will be split into many chunks",
            StopReason::Stop,
        ))]);
        let provider = FauxProvider::new(script);
        let model = provider.default_model().clone();
        let mut stream = provider
            .stream_simple(
                &model,
                &Context::default(),
                &SimpleStreamOptions::default(),
            )
            .await;
        let mut last = None;
        while let Some(event) = stream.next().await {
            last = Some(event);
        }
        assert!(matches!(
            last,
            Some(AssistantMessageEvent::Error {
                reason: ErrorReason::Aborted,
                ..
            })
        ));
    }

    #[test]
    fn tool_call_blocks_preserve_arguments() {
        let message = faux_assistant_message(
            vec![FauxBlock::tool_call("t", serde_json::json!({"x": 1}))],
            StopReason::ToolUse,
        );
        let Content::ToolCall(call) = &message.content[0] else {
            panic!("expected tool call");
        };
        assert_eq!(call.arguments, serde_json::json!({"x": 1}));
    }

    use crate::llm::types::Message;
}
