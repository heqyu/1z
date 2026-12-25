//! Anthropic SSE 事件到 `AssistantMessageEvent` 的映射状态机。
//!
//! 按 `anthropic_index` 维护每个内容块的临时状态，支持交错块到达顺序；
//! 工具参数在每个 `input_json_delta` 时做增量预览，`content_block_stop` 时做终态解析。

use crate::llm::error::AiError;
use crate::llm::event_stream::AssistantMessageEventStreamProducer;
use crate::llm::json_parse::{parse_final_tool_arguments, parse_streaming_json_preview};
use crate::llm::sse::{AnthropicEvent, SseEventStream};
use crate::llm::providers::{DELTA_FLUSH_BYTES, DELTA_FLUSH_INTERVAL};
use crate::llm::types::{
    AssistantMessage, AssistantMessageEvent, Content, DoneReason, ErrorReason, StopReason,
    TextContent, TextContentType, ThinkingContent, ThinkingContentType, Usage, UsageCost,
};
use std::sync::Arc;

#[derive(Debug, Clone)]
struct BlockScratch {
    anthropic_index: i64,
    content_index: usize,
    kind: BlockKind,
    partial_json: String,
    tool_ended: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BlockKind {
    Text,
    Thinking { redacted: bool },
    ToolCall,
}

/// 映射器每处理一个 SSE 事件推进的状态。
pub struct MapperState {
    pub output: AssistantMessage,
    blocks: Vec<BlockScratch>,
    started: bool,
    saw_message_end: bool,
    pending_text: String,
    pending_text_index: Option<usize>,
    pending_thinking: String,
    pending_thinking_index: Option<usize>,
    last_flush: std::time::Instant,
}

impl MapperState {
    pub fn new(
        api: crate::llm::types::Api,
        provider: impl Into<String>,
        model: impl Into<String>,
        timestamp: i64,
    ) -> Self {
        Self {
            output: AssistantMessage::empty(api, provider, model, timestamp),
            blocks: Vec::new(),
            started: false,
            saw_message_end: false,
            pending_text: String::new(),
            pending_text_index: None,
            pending_thinking: String::new(),
            pending_thinking_index: None,
            last_flush: std::time::Instant::now(),
        }
    }

    fn should_flush(&self, pending: &str) -> bool {
        pending.len() >= DELTA_FLUSH_BYTES || self.last_flush.elapsed() >= DELTA_FLUSH_INTERVAL
    }

    async fn flush_pending(&mut self, prod: &mut AssistantMessageEventStreamProducer) {
        self.flush_text(prod).await;
        self.flush_thinking(prod).await;
    }

    async fn flush_text(&mut self, prod: &mut AssistantMessageEventStreamProducer) {
        if self.pending_text.is_empty() {
            return;
        }
        let Some(content_index) = self.pending_text_index else {
            self.pending_text.clear();
            return;
        };
        let delta = std::mem::take(&mut self.pending_text);
        self.last_flush = std::time::Instant::now();
        prod.push(AssistantMessageEvent::TextDelta {
            content_index,
            delta,
            partial: Arc::new(self.output.clone()),
        })
        .await;
    }

    async fn flush_thinking(&mut self, prod: &mut AssistantMessageEventStreamProducer) {
        if self.pending_thinking.is_empty() {
            return;
        }
        let Some(content_index) = self.pending_thinking_index else {
            self.pending_thinking.clear();
            return;
        };
        let delta = std::mem::take(&mut self.pending_thinking);
        self.last_flush = std::time::Instant::now();
        prod.push(AssistantMessageEvent::ThinkingDelta {
            content_index,
            delta,
            partial: Arc::new(self.output.clone()),
        })
        .await;
    }

    async fn ensure_started(&mut self, prod: &mut AssistantMessageEventStreamProducer) {
        if !self.started {
            self.started = true;
            prod.push(AssistantMessageEvent::Start {
                partial: Arc::new(self.output.clone()),
            })
            .await;
        }
    }

    fn find_block_by_anthropic_index(&self, anthropic_index: i64) -> Option<usize> {
        self.blocks
            .iter()
            .position(|b| b.anthropic_index == anthropic_index)
    }

    /// 处理一个解码后的 Anthropic 事件。
    pub async fn apply(
        &mut self,
        event: &AnthropicEvent,
        prod: &mut AssistantMessageEventStreamProducer,
    ) -> Result<(), AiError> {
        let AnthropicEvent::Message {
            event_type,
            payload,
        } = event
        else {
            return Ok(());
        };

        let checkpoint_metadata = matches!(event_type.as_str(), "message_start" | "message_delta");
        match event_type.as_str() {
            "message_start" => self.apply_message_start(payload, prod).await,
            "content_block_start" => self.apply_content_block_start(payload, prod).await,
            "content_block_delta" => self.apply_content_block_delta(payload, prod).await?,
            "content_block_stop" => self.apply_content_block_stop(payload, prod).await,
            "message_delta" => self.apply_message_delta(payload, prod).await,
            "message_stop" => self.saw_message_end = true,
            _ => {}
        }
        if checkpoint_metadata {
            prod.commit_metadata(&self.output);
        }
        Ok(())
    }

    async fn apply_message_start(
        &mut self,
        payload: &serde_json::Value,
        prod: &mut AssistantMessageEventStreamProducer,
    ) {
        self.ensure_started(prod).await;
        if let Some(id) = payload
            .pointer("/message/id")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string())
        {
            self.output.response_id = Some(id);
        }
        if let Some(model) = payload
            .pointer("/message/model")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string())
        {
            self.output.response_model = Some(model);
        }
        if let Some(usage) = payload.pointer("/message/usage") {
            let input = usage
                .get("input_tokens")
                .and_then(|v| v.as_i64())
                .unwrap_or(0);
            let output = usage
                .get("output_tokens")
                .and_then(|v| v.as_i64())
                .unwrap_or(0);
            let cache_read = usage
                .get("cache_read_input_tokens")
                .and_then(|v| v.as_i64())
                .unwrap_or(0);
            let cache_write = usage
                .get("cache_creation_input_tokens")
                .and_then(|v| v.as_i64())
                .unwrap_or(0);
            self.output.usage.input = input;
            self.output.usage.output = output;
            self.output.usage.cache_read = cache_read;
            self.output.usage.cache_write = cache_write;
            self.output.usage.total_tokens = input + output + cache_read + cache_write;
            self.output.usage.cost = UsageCost::default();
        }
    }

    async fn apply_content_block_start(
        &mut self,
        payload: &serde_json::Value,
        prod: &mut AssistantMessageEventStreamProducer,
    ) {
        self.flush_pending(prod).await;
        self.ensure_started(prod).await;
        let anthropic_index = payload.get("index").and_then(|v| v.as_i64()).unwrap_or(0);
        let Some(block) = payload.get("content_block") else {
            return;
        };
        let kind = block.get("type").and_then(|v| v.as_str()).unwrap_or("");
        match kind {
            "text" => {
                let text = block
                    .get("text")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                self.output.content.push(Content::Text(TextContent {
                    kind: TextContentType,
                    text,
                    text_signature: None,
                }));
                let content_index = self.output.content.len() - 1;
                self.blocks.push(BlockScratch {
                    anthropic_index,
                    content_index,
                    kind: BlockKind::Text,
                    partial_json: String::new(),
                    tool_ended: false,
                });
                prod.push(AssistantMessageEvent::TextStart {
                    content_index,
                    partial: Arc::new(self.output.clone()),
                })
                .await;
            }
            "thinking" => {
                let thinking = block
                    .get("thinking")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                let signature = block
                    .get("signature")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                self.output.content.push(Content::Thinking(ThinkingContent {
                    kind: ThinkingContentType,
                    thinking,
                    thinking_signature: if signature.is_empty() {
                        None
                    } else {
                        Some(signature)
                    },
                    redacted: false,
                }));
                let content_index = self.output.content.len() - 1;
                self.blocks.push(BlockScratch {
                    anthropic_index,
                    content_index,
                    kind: BlockKind::Thinking { redacted: false },
                    partial_json: String::new(),
                    tool_ended: false,
                });
                prod.push(AssistantMessageEvent::ThinkingStart {
                    content_index,
                    partial: Arc::new(self.output.clone()),
                })
                .await;
            }
            "redacted_thinking" => {
                let data = block
                    .get("data")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                self.output.content.push(Content::Thinking(ThinkingContent {
                    kind: ThinkingContentType,
                    thinking: "[Reasoning redacted]".to_string(),
                    thinking_signature: Some(data),
                    redacted: true,
                }));
                let content_index = self.output.content.len() - 1;
                self.blocks.push(BlockScratch {
                    anthropic_index,
                    content_index,
                    kind: BlockKind::Thinking { redacted: true },
                    partial_json: String::new(),
                    tool_ended: false,
                });
                prod.push(AssistantMessageEvent::ThinkingStart {
                    content_index,
                    partial: Arc::new(self.output.clone()),
                })
                .await;
            }
            "tool_use" => {
                let id = block
                    .get("id")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                let name = block
                    .get("name")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                let args = block
                    .get("input")
                    .cloned()
                    .unwrap_or(serde_json::Value::Object(serde_json::Map::new()));
                self.output
                    .content
                    .push(Content::tool_call(id, name, args));
                let content_index = self.output.content.len() - 1;
                self.blocks.push(BlockScratch {
                    anthropic_index,
                    content_index,
                    kind: BlockKind::ToolCall,
                    partial_json: String::new(),
                    tool_ended: false,
                });
                prod.push(AssistantMessageEvent::ToolCallStart {
                    content_index,
                    partial: Arc::new(self.output.clone()),
                })
                .await;
            }
            _ => {}
        }
    }

    async fn apply_content_block_delta(
        &mut self,
        payload: &serde_json::Value,
        prod: &mut AssistantMessageEventStreamProducer,
    ) -> Result<(), AiError> {
        let anthropic_index = payload.get("index").and_then(|v| v.as_i64()).unwrap_or(0);
        let Some(delta) = payload.get("delta") else {
            return Ok(());
        };
        let delta_type = delta.get("type").and_then(|v| v.as_str()).unwrap_or("");

        let Some(scratch_index) = self.find_block_by_anthropic_index(anthropic_index) else {
            return Ok(());
        };
        let content_index = self.blocks[scratch_index].content_index;
        let block_kind = self.blocks[scratch_index].kind;

        match (block_kind, delta_type) {
            (BlockKind::Text, "text_delta") => {
                let text = delta
                    .get("text")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                if let Some(Content::Text(slot)) = self.output.content.get_mut(content_index) {
                    slot.text.push_str(&text);
                }
                self.pending_text_index = Some(content_index);
                self.pending_text.push_str(&text);
                if self.should_flush(&self.pending_text) {
                    self.flush_text(prod).await;
                }
            }
            (BlockKind::Thinking { redacted: false }, "thinking_delta") => {
                let thinking = delta
                    .get("thinking")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                if let Some(Content::Thinking(slot)) = self.output.content.get_mut(content_index) {
                    slot.thinking.push_str(&thinking);
                }
                self.flush_text(prod).await;
                self.pending_thinking_index = Some(content_index);
                self.pending_thinking.push_str(&thinking);
                if self.should_flush(&self.pending_thinking) {
                    self.flush_thinking(prod).await;
                }
            }
            (BlockKind::Thinking { redacted: false }, "signature_delta") => {
                let sig = delta
                    .get("signature")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                if let Some(Content::Thinking(slot)) = self.output.content.get_mut(content_index) {
                    let current = slot.thinking_signature.take().unwrap_or_default();
                    slot.thinking_signature = Some(format!("{current}{sig}"));
                }
            }
            (BlockKind::ToolCall, "input_json_delta") => {
                let partial = delta
                    .get("partial_json")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                if partial.is_empty() {
                    return Ok(());
                }
                self.flush_pending(prod).await;
                let scratch = &mut self.blocks[scratch_index];
                if scratch.tool_ended {
                    return Ok(());
                }
                scratch.partial_json.push_str(&partial);
                let arguments = parse_streaming_json_preview(Some(&scratch.partial_json));
                if let Some(Content::ToolCall(slot)) = self.output.content.get_mut(content_index) {
                    slot.arguments = arguments;
                }
                prod.push(AssistantMessageEvent::ToolCallDelta {
                    content_index,
                    delta: partial,
                    partial: Arc::new(self.output.clone()),
                })
                .await;
            }
            _ => {}
        }
        Ok(())
    }

    async fn apply_content_block_stop(
        &mut self,
        payload: &serde_json::Value,
        prod: &mut AssistantMessageEventStreamProducer,
    ) {
        let anthropic_index = payload.get("index").and_then(|v| v.as_i64()).unwrap_or(0);
        let Some(scratch_index) = self.find_block_by_anthropic_index(anthropic_index) else {
            return;
        };
        self.flush_pending(prod).await;
        let scratch = &mut self.blocks[scratch_index];
        let content_index = scratch.content_index;
        match scratch.kind {
            BlockKind::Text => {
                let content = match &self.output.content[content_index] {
                    Content::Text(t) => t.text.clone(),
                    _ => String::new(),
                };
                prod.push(AssistantMessageEvent::TextEnd {
                    content_index,
                    content,
                    partial: Arc::new(self.output.clone()),
                })
                .await;
            }
            BlockKind::Thinking { .. } => {
                let thinking_text = match &self.output.content[content_index] {
                    Content::Thinking(t) => t.thinking.clone(),
                    _ => String::new(),
                };
                prod.push(AssistantMessageEvent::ThinkingEnd {
                    content_index,
                    content: thinking_text,
                    partial: Arc::new(self.output.clone()),
                })
                .await;
            }
            BlockKind::ToolCall => {
                let _ = self.finish_tool_call(scratch_index, prod).await;
            }
        }
    }

    async fn finish_tool_call(
        &mut self,
        scratch_index: usize,
        prod: &mut AssistantMessageEventStreamProducer,
    ) -> Result<(), serde_json::Error> {
        let scratch = &mut self.blocks[scratch_index];
        if scratch.tool_ended {
            return Ok(());
        }
        let content_index = scratch.content_index;
        let Some(Content::ToolCall(call)) = self.output.content.get_mut(content_index) else {
            return Ok(());
        };
        if !scratch.partial_json.is_empty() {
            call.arguments = parse_final_tool_arguments(&scratch.partial_json)?;
        }
        let tool_call = call.clone();
        scratch.tool_ended = true;
        prod.push(AssistantMessageEvent::ToolCallEnd {
            content_index,
            tool_call,
            partial: Arc::new(self.output.clone()),
        })
        .await;
        Ok(())
    }

    async fn apply_message_delta(
        &mut self,
        payload: &serde_json::Value,
        _prod: &mut AssistantMessageEventStreamProducer,
    ) {
        if let Some(stop_reason) = payload
            .pointer("/delta/stop_reason")
            .and_then(|v| v.as_str())
        {
            self.output.raw_stop_reason = Some(stop_reason.to_string());
            let stop_details = payload.pointer("/delta/stop_details");
            match map_stop_reason(stop_reason, stop_details) {
                Ok(MappedStop {
                    stop_reason,
                    error_message,
                }) => {
                    self.output.stop_reason = stop_reason;
                    if let Some(msg) = error_message {
                        self.output.error_message = Some(msg);
                    }
                }
                Err(e) => {
                    self.output.stop_reason = StopReason::Error;
                    self.output.error_message = Some(e.to_string());
                }
            }
        }

        if let Some(usage) = payload.get("usage") {
            if let Some(v) = usage.get("input_tokens").and_then(|v| v.as_i64()) {
                self.output.usage.input = v;
            }
            if let Some(v) = usage.get("output_tokens").and_then(|v| v.as_i64()) {
                self.output.usage.output = v;
            }
            if let Some(v) = usage
                .get("cache_read_input_tokens")
                .and_then(|v| v.as_i64())
            {
                self.output.usage.cache_read = v;
            }
            if let Some(v) = usage
                .get("cache_creation_input_tokens")
                .and_then(|v| v.as_i64())
            {
                self.output.usage.cache_write = v;
            }
        }
        self.output.usage.total_tokens = self.output.usage.input
            + self.output.usage.output
            + self.output.usage.cache_read
            + self.output.usage.cache_write;
    }
}

/// 映射后的停止原因与可选错误说明。
pub struct MappedStop {
    pub stop_reason: StopReason,
    pub error_message: Option<String>,
}

/// 把 Anthropic 的 `stop_reason` 映射为平台 `StopReason`。
pub fn map_stop_reason(
    reason: &str,
    stop_details: Option<&serde_json::Value>,
) -> Result<MappedStop, AiError> {
    match reason {
        "end_turn" => Ok(MappedStop {
            stop_reason: StopReason::Stop,
            error_message: None,
        }),
        "max_tokens" => Ok(MappedStop {
            stop_reason: StopReason::Length,
            error_message: None,
        }),
        "tool_use" => Ok(MappedStop {
            stop_reason: StopReason::ToolUse,
            error_message: None,
        }),
        "refusal" => {
            let explanation = stop_details
                .and_then(|d| d.get("explanation"))
                .and_then(|v| v.as_str())
                .map(|s| s.to_string())
                .unwrap_or_else(|| "The model refused to complete the request".to_string());
            Ok(MappedStop {
                stop_reason: StopReason::Error,
                error_message: Some(explanation),
            })
        }
        "pause_turn" | "stop_sequence" => Ok(MappedStop {
            stop_reason: StopReason::Stop,
            error_message: None,
        }),
        "sensitive" => Ok(MappedStop {
            stop_reason: StopReason::Error,
            error_message: Some("Provider stopped with: sensitive".to_string()),
        }),
        other => Err(AiError::Provider {
            code: "unhandled_stop_reason".to_string(),
            message: format!("Unhandled stop reason: {other}"),
        }),
    }
}

/// 驱动映射器消费 SSE 流并在结束时发出终态事件。
pub async fn run_mapper<F>(
    stream: &mut SseEventStream,
    prod: &mut AssistantMessageEventStreamProducer,
    state: &mut MapperState,
    cost_fn: F,
) where
    F: Fn(&Usage) -> UsageCost,
{
    loop {
        match stream.next_event().await {
            Ok(None) => break,
            Ok(Some(sse_frame)) => {
                let event = match crate::llm::sse::parse_anthropic_event(&sse_frame) {
                    Ok(e) => e,
                    Err(err) => {
                        emit_terminal_error(prod, state, err.to_string(), false).await;
                        return;
                    }
                };
                if let Err(err) = state.apply(&event, prod).await {
                    emit_terminal_error(prod, state, err.to_string(), false).await;
                    return;
                }
                if event.event_type() == Some("message_stop") {
                    finalize_mapper(prod, state, cost_fn).await;
                    return;
                }
            }
            Err(err) => {
                let aborted = matches!(err, AiError::Abort { .. });
                emit_terminal_error(prod, state, err.to_string(), aborted).await;
                return;
            }
        }
    }

    finalize_mapper(prod, state, cost_fn).await;
}

/// 流正常结束后的终态判定。只有收到 `message_stop` 仍为 `Pending` 才按 `Stop` 收尾；
/// 未收到 `message_stop` 的流按中断处理，由上层决定是否自动续聊。
pub async fn finalize_mapper<F>(
    prod: &mut AssistantMessageEventStreamProducer,
    state: &mut MapperState,
    cost_fn: F,
) where
    F: Fn(&Usage) -> UsageCost,
{
    if state.output.stop_reason == StopReason::Pending && state.saw_message_end {
        state.output.stop_reason = StopReason::Stop;
    }
    if state.output.stop_reason == StopReason::Pending {
        emit_terminal_error(
            prod,
            state,
            "Anthropic stream ended without a stop reason".to_string(),
            false,
        )
        .await;
        return;
    }
    if matches!(
        state.output.stop_reason,
        StopReason::Aborted | StopReason::Error
    ) {
        let aborted = matches!(state.output.stop_reason, StopReason::Aborted);
        let msg = state
            .output
            .error_message
            .clone()
            .unwrap_or_else(|| "An unknown error occurred".to_string());
        emit_terminal_error(prod, state, msg, aborted).await;
        return;
    }

    if state.output.stop_reason != StopReason::Length {
        for index in 0..state.blocks.len() {
            if state.blocks[index].kind != BlockKind::ToolCall {
                continue;
            }
            if let Err(error) = state.finish_tool_call(index, prod).await {
                emit_terminal_error(
                    prod,
                    state,
                    format!("Invalid final tool arguments: {error}"),
                    false,
                )
                .await;
                return;
            }
        }
    }

    state.output.usage.cost = cost_fn(&state.output.usage);
    let reason = match state.output.stop_reason {
        StopReason::Stop => DoneReason::Stop,
        StopReason::Length => DoneReason::Length,
        StopReason::ToolUse => DoneReason::ToolUse,
        _ => DoneReason::Stop,
    };
    prod.push(AssistantMessageEvent::Done {
        reason,
        message: state.output.clone(),
    })
    .await;
}

/// 发出终态 `Error` 事件并保留此前已流出的内容。
pub async fn emit_terminal_error(
    prod: &mut AssistantMessageEventStreamProducer,
    state: &mut MapperState,
    message: String,
    aborted: bool,
) {
    state.output.stop_reason = if aborted {
        StopReason::Aborted
    } else {
        StopReason::Error
    };
    state.output.error_message = Some(message);
    state.flush_pending(prod).await;
    let reason = if aborted {
        ErrorReason::Aborted
    } else {
        ErrorReason::Error
    };
    prod.push(AssistantMessageEvent::Error {
        reason,
        error: state.output.clone(),
    })
    .await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm::event_stream::create_assistant_message_event_stream;
    use crate::llm::types::Api;

    fn frame(event_type: &str, payload: serde_json::Value) -> AnthropicEvent {
        AnthropicEvent::Message {
            event_type: event_type.into(),
            payload,
        }
    }

    async fn run_events(
        events: Vec<AnthropicEvent>,
    ) -> (Vec<AssistantMessageEvent>, AssistantMessage) {
        let (mut prod, mut stream) = create_assistant_message_event_stream();
        let mut state = MapperState::new(Api::AnthropicMessages, "anthropic", "m", 0);
        for event in &events {
            state.apply(event, &mut prod).await.unwrap();
            if event.event_type() == Some("message_stop") {
                break;
            }
        }
        crate::llm::providers::anthropic::mapper::finalize_mapper(
            &mut prod,
            &mut state,
            |_| UsageCost::default(),
        )
        .await;
        drop(prod);
        let mut seen = Vec::new();
        while let Some(ev) = stream.next().await {
            seen.push(ev);
        }
        let message = seen.last().unwrap().partial().clone();
        (seen, message)
    }

    #[tokio::test]
    async fn interleaved_thinking_text_tool_events_assemble_final_message() {
        let events = vec![
            frame(
                "message_start",
                serde_json::json!({"message":{"id":"resp_1","model":"m","usage":{"input_tokens":10,"output_tokens":0}}}),
            ),
            frame(
                "content_block_start",
                serde_json::json!({"index":0,"content_block":{"type":"thinking","thinking":""}}),
            ),
            frame(
                "content_block_delta",
                serde_json::json!({"index":0,"delta":{"type":"thinking_delta","thinking":"plan"}}),
            ),
            frame(
                "content_block_delta",
                serde_json::json!({"index":0,"delta":{"type":"signature_delta","signature":"sig"}}),
            ),
            frame("content_block_stop", serde_json::json!({"index":0})),
            frame(
                "content_block_start",
                serde_json::json!({"index":1,"content_block":{"type":"text","text":""}}),
            ),
            frame(
                "content_block_delta",
                serde_json::json!({"index":1,"delta":{"type":"text_delta","text":"hello"}}),
            ),
            frame("content_block_stop", serde_json::json!({"index":1})),
            frame(
                "content_block_start",
                serde_json::json!({"index":2,"content_block":{"type":"tool_use","id":"t1","name":"read","input":{}}}),
            ),
            frame(
                "content_block_delta",
                serde_json::json!({"index":2,"delta":{"type":"input_json_delta","partial_json":"{\"path\":"}}),
            ),
            frame(
                "content_block_delta",
                serde_json::json!({"index":2,"delta":{"type":"input_json_delta","partial_json":"\"/x\"}"}}),
            ),
            frame("content_block_stop", serde_json::json!({"index":2})),
            frame(
                "message_delta",
                serde_json::json!({"delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":7}}),
            ),
            frame("message_stop", serde_json::json!({})),
        ];
        let (seen, message) = run_events(events).await;
        let tags: Vec<&str> = seen.iter().map(|e| e.type_tag()).collect();
        assert!(tags.contains(&"thinking_start"));
        assert!(tags.contains(&"text_end"));
        assert!(tags.contains(&"toolcall_end"));
        assert_eq!(message.stop_reason, StopReason::ToolUse);
        assert_eq!(message.response_id.as_deref(), Some("resp_1"));
        let thinking = message
            .content
            .iter()
            .find_map(|c| match c {
                Content::Thinking(t) => Some(t),
                _ => None,
            })
            .unwrap();
        assert_eq!(thinking.thinking, "plan");
        assert_eq!(thinking.thinking_signature.as_deref(), Some("sig"));
        let call = message
            .content
            .iter()
            .find_map(|c| match c {
                Content::ToolCall(t) => Some(t),
                _ => None,
            })
            .unwrap();
        assert_eq!(call.arguments, serde_json::json!({"path":"/x"}));
    }

    #[tokio::test]
    async fn missing_message_stop_is_reported_as_interrupted() {
        let (mut prod, mut stream) = create_assistant_message_event_stream();
        let mut state = MapperState::new(Api::AnthropicMessages, "anthropic", "m", 0);
        let events = vec![frame(
            "message_start",
            serde_json::json!({"message":{"id":"r","usage":{"input_tokens":1,"output_tokens":0}}}),
        )];
        for event in &events {
            state.apply(event, &mut prod).await.unwrap();
        }
        finalize_mapper(&mut prod, &mut state, |_| UsageCost::default()).await;
        drop(prod);
        let mut last = None;
        while let Some(ev) = stream.next().await {
            last = Some(ev);
        }
        let event = last.unwrap();
        assert!(matches!(event, AssistantMessageEvent::Error { .. }));
        assert_eq!(state.output.stop_reason, StopReason::Error);
    }

    #[tokio::test]
    async fn message_stop_without_message_delta_defaults_to_stop() {
        let events = vec![
            frame(
                "message_start",
                serde_json::json!({"message":{"id":"r","usage":{"input_tokens":1,"output_tokens":0}}}),
            ),
            frame(
                "content_block_start",
                serde_json::json!({"index":0,"content_block":{"type":"text","text":""}}),
            ),
            frame(
                "content_block_delta",
                serde_json::json!({"index":0,"delta":{"type":"text_delta","text":"ok"}}),
            ),
            frame("content_block_stop", serde_json::json!({"index":0})),
            frame("message_stop", serde_json::json!({})),
        ];
        let (seen, message) = run_events(events).await;
        assert!(matches!(seen.last(), Some(AssistantMessageEvent::Done { .. })));
        assert_eq!(message.stop_reason, StopReason::Stop);
    }

    #[test]
    fn stop_reason_mapping_covers_documented_values() {
        assert_eq!(map_stop_reason("end_turn", None).unwrap().stop_reason, StopReason::Stop);
        assert_eq!(map_stop_reason("max_tokens", None).unwrap().stop_reason, StopReason::Length);
        assert_eq!(map_stop_reason("tool_use", None).unwrap().stop_reason, StopReason::ToolUse);
        assert_eq!(
            map_stop_reason("pause_turn", None).unwrap().stop_reason,
            StopReason::Stop
        );
        assert!(map_stop_reason("weird", None).is_err());
    }
}
