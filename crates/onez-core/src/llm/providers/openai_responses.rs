//! OpenAI Responses 协议服务商（`/v1/responses` 与 `openai-codex-responses`）。
//!
//! 请求侧把中性历史重建为 Responses 的 `input` 项：推理项回放其加密签名，
//! 助手文本回放为带 V1 签名的 `message` 项，工具调用与结果按调用索引配对并去重。
//! 流式侧解析 `response.*` 事件，支持网关省略 `event:` 头、重复 `sequence_number`
//! 去重与 `[DONE]` 哨兵结束。

use crate::llm::event_stream::{
    create_assistant_message_event_stream_with_cancellation, AssistantMessageEventStream,
    AssistantMessageEventStreamProducer,
};
use crate::llm::json_parse::{parse_final_tool_arguments, parse_streaming_json_preview};
use crate::llm::model::{Model, StreamingProtocolCompat};
use crate::llm::provider::{CacheRetention, SimpleStreamOptions};
use crate::llm::cost::calculate_cost;
use crate::llm::sse::SseEventStream;
use crate::llm::providers::{DELTA_FLUSH_BYTES, DELTA_FLUSH_INTERVAL};
use crate::llm::request::PreparedJsonRequest;
use crate::llm::retry::retry_provider_request;
use crate::llm::strict_schema::strict_tool_parameters;
use crate::llm::types::{
    Api, AssistantMessage, AssistantMessageEvent, Content, Context, DoneReason, ErrorReason,
    ImageContent, InputModality, Message, StopReason, ToolCall, Usage, UserContent,
};
use async_trait::async_trait;
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;

/// OpenAI Responses 协议服务商。
pub struct OpenAiResponsesProvider {
    id: String,
    api_key: Option<String>,
    allow_env_api_key: bool,
    http: reqwest::Client,
    models: Vec<Model>,
}

impl OpenAiResponsesProvider {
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
            http,
            models,
        }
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
) -> Result<PreparedRequest, String> {
    let mut headers = BTreeMap::new();
    for extra in [model.headers.as_ref(), opts.headers.as_ref()]
        .into_iter()
        .flatten()
    {
        for (name, value) in extra {
            crate::llm::provider::set_http_header(&mut headers, name, Some(value));
        }
    }
    let key = resolve_api_key(provider_key, opts, allow_env_api_key);
    apply_api_key(&mut headers, key);
    if model.api == Api::OpenaiCodexResponses {
        // Codex 请求以第一方客户端身份标识，并在 backend-api 路径使用实验性 beta。
        if !headers
            .keys()
            .any(|name| name.eq_ignore_ascii_case("originator"))
        {
            headers.insert("originator".into(), "codex_cli_rs".into());
        }
        if !headers
            .keys()
            .any(|name| name.eq_ignore_ascii_case("openai-beta"))
        {
            headers.insert("OpenAI-Beta".into(), "responses=experimental".into());
        }
    }
    crate::llm::http::ensure_user_agent(&mut headers);
    if !headers.keys().any(|name| {
        name.eq_ignore_ascii_case("authorization") || name.eq_ignore_ascii_case("x-api-key")
    }) {
        return Err("No API key".to_string());
    }

    Ok(PreparedRequest {
        headers,
        body: build_request(model, ctx, opts),
    })
}

#[async_trait]
impl crate::llm::provider::Provider for OpenAiResponsesProvider {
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
        let key = self.api_key.clone();
        let allow_env_api_key = self.allow_env_api_key;
        let preparation = prepare_request(model, ctx, opts, &key, allow_env_api_key);
        let model = model.clone();
        let mut opts = opts.clone();
        opts.signal = producer.cancellation_token();
        tokio::spawn(async move {
            run_stream(&mut producer, http, &model, preparation, &opts).await;
        });
        stream
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ResponseSlotKind {
    Thinking,
    Text,
    ToolCall,
}

#[derive(Debug, Clone)]
struct ResponseSlot {
    kind: ResponseSlotKind,
    content_index: usize,
    item_id: Option<String>,
    call_id: Option<String>,
    name: String,
    arguments: String,
    /// 常规函数参数的增量必须包含 `output_item.added` 的初始前缀一次。
    function_arguments_started: bool,
    ended: bool,
}

#[derive(Debug)]
struct ResponsesStreamState {
    slots: HashMap<usize, ResponseSlot>,
    next_index: usize,
    /// 序号本应唯一。只有在观察到多个不同序号后才抑制完全相同的重放；
    /// 出现同序号不同负载时关闭去重，避免误丢内容。
    seen_sequences: HashMap<i64, Value>,
    sequence_numbers_reliable: bool,
    sequence_numbers_unreliable: bool,
    terminal: bool,
    pending_text: String,
    pending_text_index: Option<usize>,
    pending_thinking: String,
    pending_thinking_index: Option<usize>,
    last_flush: std::time::Instant,
}

impl Default for ResponsesStreamState {
    fn default() -> Self {
        Self {
            slots: HashMap::new(),
            next_index: 0,
            seen_sequences: HashMap::new(),
            sequence_numbers_reliable: false,
            sequence_numbers_unreliable: false,
            terminal: false,
            pending_text: String::new(),
            pending_text_index: None,
            pending_thinking: String::new(),
            pending_thinking_index: None,
            last_flush: std::time::Instant::now(),
        }
    }
}

impl ResponsesStreamState {
    fn should_flush(&self, pending: &str) -> bool {
        pending.len() >= DELTA_FLUSH_BYTES || self.last_flush.elapsed() >= DELTA_FLUSH_INTERVAL
    }

    async fn flush_pending(
        &mut self,
        out: &mut AssistantMessage,
        p: &mut AssistantMessageEventStreamProducer,
    ) {
        self.flush_text(out, p).await;
        self.flush_thinking(out, p).await;
    }

    async fn flush_text(
        &mut self,
        out: &mut AssistantMessage,
        p: &mut AssistantMessageEventStreamProducer,
    ) {
        if self.pending_text.is_empty() {
            return;
        }
        let Some(content_index) = self.pending_text_index else {
            self.pending_text.clear();
            return;
        };
        let delta = std::mem::take(&mut self.pending_text);
        self.last_flush = std::time::Instant::now();
        p.push(AssistantMessageEvent::TextDelta {
            content_index,
            delta,
            partial: Arc::new(out.clone()),
        })
        .await;
    }

    async fn flush_thinking(
        &mut self,
        out: &mut AssistantMessage,
        p: &mut AssistantMessageEventStreamProducer,
    ) {
        if self.pending_thinking.is_empty() {
            return;
        }
        let Some(content_index) = self.pending_thinking_index else {
            self.pending_thinking.clear();
            return;
        };
        let delta = std::mem::take(&mut self.pending_thinking);
        self.last_flush = std::time::Instant::now();
        p.push(AssistantMessageEvent::ThinkingDelta {
            content_index,
            delta,
            partial: Arc::new(out.clone()),
        })
        .await;
    }

    fn mark_sequence(&mut self, value: &Value) -> bool {
        let Some(sequence) = value.get("sequence_number").and_then(Value::as_i64) else {
            return true;
        };
        if self.sequence_numbers_unreliable {
            return true;
        }
        if let Some(previous) = self.seen_sequences.get(&sequence) {
            if previous == value {
                return !self.sequence_numbers_reliable;
            }
            self.sequence_numbers_unreliable = true;
            self.seen_sequences.clear();
            return true;
        }
        self.sequence_numbers_reliable = !self.seen_sequences.is_empty();
        self.seen_sequences.insert(sequence, value.clone());
        true
    }

    fn reserve_index(&mut self) -> usize {
        while self.slots.contains_key(&self.next_index) {
            self.next_index = self.next_index.saturating_add(1);
        }
        let index = self.next_index;
        self.next_index = self.next_index.saturating_add(1);
        index
    }

    fn find_by_item_id(&self, item_id: &str) -> Option<usize> {
        self.slots
            .iter()
            .find_map(|(index, slot)| (slot.item_id.as_deref() == Some(item_id)).then_some(*index))
    }

    fn find_open_delta_slot(&self, value: &Value, kind: ResponseSlotKind) -> Option<usize> {
        let call_id = value
            .get("call_id")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty());
        let name = value
            .get("name")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty());
        let item_id = value
            .get("item_id")
            .or_else(|| value.get("id"))
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty());

        // 部分兼容网关在连续增量上省略 output_index 与 item_id：
        // 元数据能识别同一次调用时复用槽位，否则取最近打开的槽位。
        let candidates = self
            .slots
            .iter()
            .filter(|(_, slot)| slot.kind == kind && !slot.ended);
        if item_id.is_some() || call_id.is_some() || name.is_some() {
            return candidates
                .clone()
                .filter(|(_, slot)| {
                    if call_id.is_some() || name.is_some() {
                        call_id.is_none_or(|call_id| slot.call_id.as_deref() == Some(call_id))
                            && name.is_none_or(|name| slot.name == name)
                    } else {
                        item_id.is_none_or(|item_id| slot.item_id.as_deref() == Some(item_id))
                    }
                })
                .map(|(index, _)| *index)
                .max();
        }
        candidates.map(|(index, _)| *index).max()
    }

    fn find_for_item(&self, item: &Value, index_hint: Option<usize>) -> Option<usize> {
        let item_type = item.get("type").and_then(Value::as_str);
        let kind = response_slot_kind(item_type)?;
        if let Some(index) = index_hint.filter(|index| {
            self.slots
                .get(index)
                .is_some_and(|slot| slot.kind == kind)
        }) {
            return Some(index);
        }
        if let Some(item_id) = item.get("id").and_then(Value::as_str) {
            if let Some(index) = self.slots.iter().find_map(|(index, slot)| {
                (slot.kind == kind && slot.item_id.as_deref() == Some(item_id)).then_some(*index)
            }) {
                return Some(index);
            }
        }
        let call_id = item.get("call_id").and_then(Value::as_str);
        let name = item.get("name").and_then(Value::as_str);
        self.slots.iter().find_map(|(index, slot)| {
            if slot.kind != kind {
                return None;
            }
            if let Some(call_id) = call_id {
                if slot.call_id.as_deref() != Some(call_id) {
                    return None;
                }
            }
            if let Some(name) = name {
                if !name.is_empty() && slot.name != name {
                    return None;
                }
            }
            Some(*index)
        })
    }

    async fn add_item(
        &mut self,
        index: usize,
        item: &Value,
        out: &mut AssistantMessage,
        p: &mut AssistantMessageEventStreamProducer,
    ) -> Option<usize> {
        let kind = response_slot_kind(item.get("type").and_then(Value::as_str))?;
        self.flush_pending(out, p).await;
        apply_message_phase(out, item);
        if let Some(slot) = self.slots.get_mut(&index) {
            if slot.kind != kind {
                return None;
            }
            update_slot_metadata(slot, item);
            return Some(slot.content_index);
        }

        let item_id = item
            .get("id")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .map(str::to_string);
        let call_id = item
            .get("call_id")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .map(str::to_string);
        let name = item
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let arguments = item
            .get("arguments")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let content_index = out.content.len();
        match kind {
            ResponseSlotKind::Thinking => out.content.push(Content::thinking("")),
            ResponseSlotKind::Text => out.content.push(Content::text("")),
            ResponseSlotKind::ToolCall => out.content.push(Content::tool_call(
                compose_tool_call_id(call_id.as_deref(), item_id.as_deref()),
                name.clone(),
                parse_streaming_json_preview(Some(&arguments)),
            )),
        }
        self.slots.insert(
            index,
            ResponseSlot {
                kind,
                content_index,
                item_id,
                call_id,
                name,
                arguments,
                function_arguments_started: false,
                ended: false,
            },
        );
        match kind {
            ResponseSlotKind::Thinking => {
                p.push(AssistantMessageEvent::ThinkingStart {
                    content_index,
                    partial: Arc::new(out.clone()),
                })
                .await
            }
            ResponseSlotKind::Text => {
                p.push(AssistantMessageEvent::TextStart {
                    content_index,
                    partial: Arc::new(out.clone()),
                })
                .await
            }
            ResponseSlotKind::ToolCall => {
                p.push(AssistantMessageEvent::ToolCallStart {
                    content_index,
                    partial: Arc::new(out.clone()),
                })
                .await
            }
        };
        Some(content_index)
    }

    async fn ensure_delta_slot(
        &mut self,
        value: &Value,
        kind: ResponseSlotKind,
        out: &mut AssistantMessage,
        p: &mut AssistantMessageEventStreamProducer,
    ) -> Option<usize> {
        let explicit = value
            .get("output_index")
            .and_then(Value::as_u64)
            .map(|v| v as usize);
        let item_id = value
            .get("item_id")
            .or_else(|| value.get("id"))
            .and_then(Value::as_str);
        let index = explicit
            .filter(|index| {
                self.slots
                    .get(index)
                    .is_none_or(|slot| slot.kind == kind)
            })
            .or_else(|| item_id.and_then(|id| self.find_by_item_id(id)))
            .or_else(|| self.find_open_delta_slot(value, kind))
            .unwrap_or_else(|| self.reserve_index());
        if !self.slots.contains_key(&index) {
            let item = json!({
                "type": response_slot_type(kind),
                "id": item_id.unwrap_or_default(),
                "call_id": value.get("call_id").and_then(Value::as_str).unwrap_or_default(),
                "name": value.get("name").and_then(Value::as_str).unwrap_or_default(),
                "arguments": "",
            });
            self.add_item(index, &item, out, p).await;
        } else if let Some(slot) = self.slots.get_mut(&index) {
            if slot.kind != kind || slot.ended {
                return None;
            }
            if let Some(id) = item_id.filter(|id| !id.is_empty()) {
                slot.item_id = Some(id.to_string());
            }
            if let Some(call_id) = value.get("call_id").and_then(Value::as_str) {
                if !call_id.is_empty() {
                    slot.call_id = Some(call_id.to_string());
                }
            }
            if let Some(name) = value.get("name").and_then(Value::as_str) {
                if !name.is_empty() {
                    slot.name = name.to_string();
                }
            }
        }
        self.slots.contains_key(&index).then_some(index)
    }

    async fn append_text(
        &mut self,
        index: usize,
        delta: &str,
        out: &mut AssistantMessage,
        p: &mut AssistantMessageEventStreamProducer,
        thinking: bool,
    ) {
        let Some(slot) = self.slots.get(&index).cloned() else {
            return;
        };
        if slot.ended {
            return;
        }
        if thinking {
            self.flush_text(out, p).await;
            if let Some(Content::Thinking(block)) = out.content.get_mut(slot.content_index) {
                block.thinking.push_str(delta);
            }
            self.pending_thinking_index = Some(slot.content_index);
            self.pending_thinking.push_str(delta);
            if self.should_flush(&self.pending_thinking) {
                self.flush_thinking(out, p).await;
            }
        } else {
            self.flush_thinking(out, p).await;
            if let Some(Content::Text(block)) = out.content.get_mut(slot.content_index) {
                block.text.push_str(delta);
            }
            self.pending_text_index = Some(slot.content_index);
            self.pending_text.push_str(delta);
            if self.should_flush(&self.pending_text) {
                self.flush_text(out, p).await;
            }
        }
    }

    async fn append_tool_delta(
        &mut self,
        index: usize,
        delta: &str,
        out: &mut AssistantMessage,
        p: &mut AssistantMessageEventStreamProducer,
    ) {
        self.flush_pending(out, p).await;
        let Some(slot) = self.slots.get_mut(&index) else {
            return;
        };
        if slot.kind != ResponseSlotKind::ToolCall || slot.ended {
            return;
        }
        slot.arguments.push_str(delta);
        // `output_item.added` 带来的初始参数还未经增量发出：第一段增量要原样带上
        // 初始字节，之后只发后缀，确保拼接结果与最终一致。
        let wire_delta = if slot.function_arguments_started {
            delta.to_string()
        } else {
            slot.function_arguments_started = true;
            slot.arguments.clone()
        };
        if let Some(Content::ToolCall(call)) = out.content.get_mut(slot.content_index) {
            call.arguments = parse_streaming_json_preview(Some(&slot.arguments));
            if !slot.name.is_empty() {
                call.name = slot.name.clone();
            }
            call.id = compose_tool_call_id(slot.call_id.as_deref(), slot.item_id.as_deref());
        }
        p.push(AssistantMessageEvent::ToolCallDelta {
            content_index: slot.content_index,
            delta: wire_delta,
            partial: Arc::new(out.clone()),
        })
        .await;
    }

    async fn finish_item(
        &mut self,
        index: usize,
        item: &Value,
        out: &mut AssistantMessage,
        p: &mut AssistantMessageEventStreamProducer,
    ) {
        self.flush_pending(out, p).await;
        apply_message_phase(out, item);
        if let Some(slot) = self.slots.get_mut(&index) {
            update_slot_metadata(slot, item);
        }
        let Some(slot) = self.slots.get_mut(&index) else {
            return;
        };
        if slot.ended {
            // 有些网关只在终态响应的 output 里带加密推理内容，保留更完整的那份。
            if slot.kind == ResponseSlotKind::Thinking {
                if let Some(Content::Thinking(block)) = out.content.get_mut(slot.content_index) {
                    let has_encrypted_content = item
                        .get("encrypted_content")
                        .and_then(Value::as_str)
                        .is_some_and(|value| !value.is_empty());
                    let has_item_id = item
                        .get("id")
                        .and_then(Value::as_str)
                        .is_some_and(|value| !value.is_empty());
                    if has_item_id && (has_encrypted_content || block.thinking_signature.is_none())
                    {
                        block.thinking_signature = Some(item.to_string());
                    }
                }
            }
            return;
        }
        match slot.kind {
            ResponseSlotKind::Thinking => {
                let summary_text = item
                    .get("summary")
                    .and_then(Value::as_array)
                    .map(|summary| {
                        summary
                            .iter()
                            .filter_map(|part| part.get("text").and_then(Value::as_str))
                            .collect::<Vec<_>>()
                            .join("\n\n")
                    })
                    .unwrap_or_default();
                let content_text = item
                    .get("content")
                    .and_then(Value::as_array)
                    .map(|content| {
                        content
                            .iter()
                            .filter_map(|part| part.get("text").and_then(Value::as_str))
                            .collect::<Vec<_>>()
                            .join("\n\n")
                    })
                    .unwrap_or_default();
                if let Some(Content::Thinking(block)) = out.content.get_mut(slot.content_index) {
                    if !summary_text.is_empty() {
                        block.thinking = summary_text;
                    } else if !content_text.is_empty() {
                        block.thinking = content_text;
                    }
                }
                if let Some(Content::Thinking(block)) = out.content.get_mut(slot.content_index) {
                    if item
                        .get("id")
                        .and_then(Value::as_str)
                        .is_some_and(|value| !value.is_empty())
                    {
                        block.thinking_signature = Some(item.to_string());
                    }
                    p.push(AssistantMessageEvent::ThinkingEnd {
                        content_index: slot.content_index,
                        content: block.thinking.clone(),
                        partial: Arc::new(out.clone()),
                    })
                    .await;
                }
            }
            ResponseSlotKind::Text => {
                if let Some(content) = item.get("content").and_then(Value::as_array) {
                    let value = content
                        .iter()
                        .filter_map(|part| {
                            part.get("text")
                                .or_else(|| part.get("refusal"))
                                .and_then(Value::as_str)
                        })
                        .collect::<Vec<_>>()
                        .join("");
                    if !value.is_empty() {
                        if let Some(Content::Text(block)) = out.content.get_mut(slot.content_index)
                        {
                            block.text = value;
                        }
                    }
                }
                if let Some(Content::Text(block)) = out.content.get_mut(slot.content_index) {
                    if let Some(id) = &slot.item_id {
                        let phase = item.get("phase").and_then(Value::as_str);
                        block.text_signature = Some(encode_text_signature_v1(id, phase));
                    }
                    p.push(AssistantMessageEvent::TextEnd {
                        content_index: slot.content_index,
                        content: block.text.clone(),
                        partial: Arc::new(out.clone()),
                    })
                    .await;
                }
            }
            ResponseSlotKind::ToolCall => {
                if let Some(arguments) = item
                    .get("arguments")
                    .and_then(Value::as_str)
                    .filter(|value| !value.is_empty())
                {
                    slot.arguments = arguments.to_string();
                }
                let Ok(arguments) = parse_final_tool_arguments(&slot.arguments) else {
                    // 终态快照可能补全尚未完整的项；等确认响应结束再报错。
                    return;
                };
                let call = ToolCall::new(
                    compose_tool_call_id(slot.call_id.as_deref(), slot.item_id.as_deref()),
                    slot.name.clone(),
                    arguments,
                );
                if let Some(content) = out.content.get_mut(slot.content_index) {
                    *content = Content::ToolCall(call.clone());
                }
                p.push(AssistantMessageEvent::ToolCallEnd {
                    content_index: slot.content_index,
                    tool_call: call,
                    partial: Arc::new(out.clone()),
                })
                .await;
            }
        }
        slot.ended = true;
    }

    async fn reconcile_terminal_output(
        &mut self,
        items: &[Value],
        out: &mut AssistantMessage,
        p: &mut AssistantMessageEventStreamProducer,
    ) {
        for (output_index, item) in items.iter().enumerate() {
            let Some(kind) = response_slot_kind(item.get("type").and_then(Value::as_str)) else {
                continue;
            };
            let index = self
                .find_for_item(item, Some(output_index))
                .unwrap_or_else(|| self.reserve_index());
            if !self.slots.contains_key(&index) {
                self.add_item(index, item, out, p).await;
            } else if self.slots.get(&index).map(|slot| slot.kind) != Some(kind) {
                continue;
            }
            self.finish_item(index, item, out, p).await;
        }
    }

    async fn finish_response(
        &mut self,
        p: &mut AssistantMessageEventStreamProducer,
        mut out: AssistantMessage,
        model: &Model,
        status: Option<&str>,
        incomplete_reason: Option<&str>,
    ) {
        self.finish_open_slots(&mut out, p).await;
        if !matches!(
            status,
            Some("incomplete" | "failed" | "cancelled" | "canceled")
        ) && self.slots.values().any(|slot| {
            slot.kind == ResponseSlotKind::ToolCall && !slot.ended
        })
        {
            out.raw_stop_reason = status.map(str::to_owned);
            emit_error(
                p,
                &mut out,
                "Invalid final tool arguments in OpenAI Responses",
                false,
            )
            .await;
            return;
        }
        finish(p, out, model, status, incomplete_reason).await;
    }

    async fn finish_open_slots(
        &mut self,
        out: &mut AssistantMessage,
        p: &mut AssistantMessageEventStreamProducer,
    ) {
        self.flush_pending(out, p).await;
        let mut indexes: Vec<usize> = self
            .slots
            .iter()
            .filter_map(|(index, slot)| (!slot.ended).then_some(*index))
            .collect();
        indexes.sort_unstable();
        for index in indexes {
            let item = self
                .slots
                .get(&index)
                .map(|slot| {
                    json!({
                        "type": response_slot_type(slot.kind),
                        "id": slot.item_id,
                        "call_id": slot.call_id,
                        "name": slot.name,
                        "arguments": slot.arguments,
                    })
                })
                .unwrap_or_else(|| json!({}));
            self.finish_item(index, &item, out, p).await;
        }
    }
}

fn response_slot_kind(kind: Option<&str>) -> Option<ResponseSlotKind> {
    match kind {
        Some("reasoning") => Some(ResponseSlotKind::Thinking),
        Some("message") => Some(ResponseSlotKind::Text),
        Some("function_call") => Some(ResponseSlotKind::ToolCall),
        _ => None,
    }
}

fn response_slot_type(kind: ResponseSlotKind) -> &'static str {
    match kind {
        ResponseSlotKind::Thinking => "reasoning",
        ResponseSlotKind::Text => "message",
        ResponseSlotKind::ToolCall => "function_call",
    }
}

fn compose_tool_call_id(call_id: Option<&str>, item_id: Option<&str>) -> String {
    match (
        call_id.filter(|value| !value.is_empty()),
        item_id.filter(|value| !value.is_empty()),
    ) {
        (Some(call_id), Some(item_id)) => format!("{call_id}|{item_id}"),
        (Some(call_id), None) => call_id.to_string(),
        (None, Some(item_id)) => item_id.to_string(),
        (None, None) => "call_unknown".to_string(),
    }
}

fn split_responses_tool_call_id(id: &str) -> (&str, Option<&str>) {
    let Some((call_id, item_id)) = id.split_once('|') else {
        return (id, None);
    };
    // 只有 Responses 自身产出的 `call_*|fc_*` 组合才拆开，其余 ID 视为不透明整体。
    if call_id.starts_with("call_") && !item_id.contains('|') && item_id.starts_with("fc_") {
        (call_id, Some(item_id))
    } else {
        (id, None)
    }
}

fn update_slot_metadata(slot: &mut ResponseSlot, item: &Value) {
    if let Some(value) = item.get("id").and_then(Value::as_str) {
        if !value.is_empty() {
            slot.item_id = Some(value.to_string());
        }
    }
    if let Some(value) = item.get("call_id").and_then(Value::as_str) {
        if !value.is_empty() {
            slot.call_id = Some(value.to_string());
        }
    }
    if let Some(value) = item.get("name").and_then(Value::as_str) {
        if !value.is_empty() {
            slot.name = value.to_string();
        }
    }
}

/// Responses 的 message 项带 phase 区分 commentary 与 final_answer；收到最终回答时
/// 提前把仍为 Pending 的停止原因标为 `Stop`。
fn apply_message_phase(out: &mut AssistantMessage, item: &Value) {
    if item.get("type").and_then(Value::as_str) == Some("message")
        && item.get("phase").and_then(Value::as_str) == Some("final_answer")
        && out.stop_reason == StopReason::Pending
    {
        out.stop_reason = StopReason::Stop;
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

async fn run_stream(
    p: &mut AssistantMessageEventStreamProducer,
    http: reqwest::Client,
    model: &Model,
    preparation: Result<PreparedRequest, String>,
    opts: &SimpleStreamOptions,
) {
    let mut out = AssistantMessage::empty(
        model.api.clone(),
        model.provider.clone(),
        model.id.clone(),
        now_ms(),
    );
    let PreparedRequest { headers, body } = match preparation {
        Ok(prepared) => prepared,
        Err(error) => {
            emit_error(p, &mut out, error, false).await;
            return;
        }
    };
    let url = responses_url(&model.base_url, &model.api);
    let timeout = opts.request_timeout();
    let idle_timeout = opts.stream_idle_timeout();
    let mut builder = http.post(&url).timeout(timeout);
    for (name, value) in headers {
        builder = builder.header(name, value);
    }
    let request = match PreparedJsonRequest::new(builder, &body) {
        Ok(request) => request,
        Err(error) => {
            emit_error(
                p,
                &mut out,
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
        Ok(r) => r,
        Err(e) => {
            emit_error(p, &mut out, e.to_string(), e.is_abort()).await;
            return;
        }
    };
    let mut events =
        SseEventStream::new(response, opts.signal.clone()).with_idle_timeout(idle_timeout);
    let mut state = ResponsesStreamState::default();
    p.push(AssistantMessageEvent::Start {
        partial: Arc::new(out.clone()),
    })
    .await;
    loop {
        match events.next_event().await {
            Ok(Some(ev)) => {
                // 部分兼容网关仍以 `[DONE]` 结束流；其他非法 JSON 帧要报错而不是静默丢帧。
                if ev.data.trim() == "[DONE]" {
                    state.terminal = true;
                    state.finish_response(p, out, model, None, None).await;
                    return;
                }
                if ev.data.trim().is_empty() {
                    continue;
                }
                let value: Value = match serde_json::from_str(&ev.data) {
                    Ok(v) => v,
                    Err(error) => {
                        emit_error(
                            p,
                            &mut out,
                            format!(
                                "invalid OpenAI Responses SSE event: {error}; data={}",
                                ev.data
                            ),
                            false,
                        )
                        .await;
                        return;
                    }
                };
                if !state.mark_sequence(&value) {
                    continue;
                }
                // 有些网关省略 SSE `event:` 头，只把判别字段放在 JSON 里。
                let kind = response_event_kind(ev.event.as_deref(), &value);
                match kind {
                    "response.created" => {
                        if let Some(response) = value.get("response") {
                            apply_response_metadata(&mut out, response);
                        }
                    }
                    "response.output_item.added" => {
                        if let Some(item) = value.get("item") {
                            let index = value
                                .get("output_index")
                                .and_then(Value::as_u64)
                                .map(|value| value as usize)
                                .or_else(|| state.find_for_item(item, None))
                                .unwrap_or_else(|| state.reserve_index());
                            state.add_item(index, item, &mut out, p).await;
                        }
                    }
                    "response.content_part.added" => {
                        if value
                            .get("part")
                            .and_then(|part| part.get("type"))
                            .and_then(Value::as_str)
                            .is_some()
                        {
                            state
                                .ensure_delta_slot(
                                    &value,
                                    ResponseSlotKind::Text,
                                    &mut out,
                                    p,
                                )
                                .await;
                        }
                    }
                    "response.output_text.delta" | "response.refusal.delta" => {
                        if let Some(delta) = value.get("delta").and_then(Value::as_str) {
                            if let Some(index) = state
                                .ensure_delta_slot(
                                    &value,
                                    ResponseSlotKind::Text,
                                    &mut out,
                                    p,
                                )
                                .await
                            {
                                state.append_text(index, delta, &mut out, p, false).await;
                            }
                        }
                    }
                    "response.reasoning_summary_text.delta" | "response.reasoning_text.delta" => {
                        if let Some(delta) = value.get("delta").and_then(Value::as_str) {
                            if let Some(index) = state
                                .ensure_delta_slot(
                                    &value,
                                    ResponseSlotKind::Thinking,
                                    &mut out,
                                    p,
                                )
                                .await
                            {
                                state.append_text(index, delta, &mut out, p, true).await;
                            }
                        }
                    }
                    "response.reasoning_summary_part.done" => {
                        if let Some(index) = state
                            .ensure_delta_slot(
                                &value,
                                ResponseSlotKind::Thinking,
                                &mut out,
                                p,
                            )
                            .await
                        {
                            state.append_text(index, "\n\n", &mut out, p, true).await;
                        }
                    }
                    "response.function_call_arguments.delta" => {
                        if let Some(delta) = value.get("delta").and_then(Value::as_str) {
                            if let Some(index) = state
                                .ensure_delta_slot(
                                    &value,
                                    ResponseSlotKind::ToolCall,
                                    &mut out,
                                    p,
                                )
                                .await
                            {
                                state.append_tool_delta(index, delta, &mut out, p).await;
                            }
                        }
                    }
                    "response.function_call_arguments.done" => {
                        let Some(arguments) = value.get("arguments").and_then(Value::as_str) else {
                            continue;
                        };
                        let Some(index) = state
                            .ensure_delta_slot(
                                &value,
                                ResponseSlotKind::ToolCall,
                                &mut out,
                                p,
                            )
                            .await
                        else {
                            continue;
                        };
                        let previous = state
                            .slots
                            .get(&index)
                            .map(|slot| slot.arguments.clone())
                            .unwrap_or_default();
                        if arguments.starts_with(&previous) {
                            let suffix = &arguments[previous.len()..];
                            if !suffix.is_empty() {
                                state.append_tool_delta(index, suffix, &mut out, p).await;
                            }
                        } else if let Some(slot) =
                            state.slots.get_mut(&index).filter(|slot| !slot.ended)
                        {
                            slot.arguments = arguments.to_string();
                            if let Some(Content::ToolCall(call)) =
                                out.content.get_mut(slot.content_index)
                            {
                                call.arguments = parse_streaming_json_preview(Some(arguments));
                            }
                        }
                    }
                    "response.output_item.done" => {
                        if let Some(item) = value.get("item") {
                            let index_hint = value
                                .get("output_index")
                                .and_then(Value::as_u64)
                                .map(|value| value as usize);
                            let index = state
                                .find_for_item(item, index_hint)
                                .unwrap_or_else(|| state.reserve_index());
                            if !state.slots.contains_key(&index) {
                                state.add_item(index, item, &mut out, p).await;
                            }
                            state.finish_item(index, item, &mut out, p).await;
                        }
                    }
                    "response.completed" | "response.done" | "response.incomplete" => {
                        let resp = value.get("response").unwrap_or(&value);
                        apply_response_metadata(&mut out, resp);
                        if let Some(items) = resp.get("output").and_then(Value::as_array) {
                            state.reconcile_terminal_output(items, &mut out, p).await;
                        }
                        state.terminal = true;
                        let status = response_terminal_status(kind, resp, &value);
                        let incomplete_reason = response_incomplete_reason(resp, &value);
                        state
                            .finish_response(p, out, model, status, incomplete_reason)
                            .await;
                        return;
                    }
                    "response.failed" | "error" => {
                        let response = value.get("response").unwrap_or(&value);
                        apply_response_metadata(&mut out, response);
                        if let Some(status) = response.get("status").and_then(Value::as_str) {
                            out.raw_stop_reason = Some(status.to_string());
                        }
                        let msg = response_error_message(&value, response);
                        emit_error(p, &mut out, msg, false).await;
                        return;
                    }
                    _ => {}
                }
                p.commit_metadata(&out);
            }
            Ok(None) => {
                if !state.terminal {
                    emit_error(
                        p,
                        &mut out,
                        "OpenAI Responses stream ended before a terminal response event",
                        false,
                    )
                    .await;
                } else {
                    state.finish_response(p, out, model, None, None).await;
                }
                return;
            }
            Err(e) => {
                emit_error(p, &mut out, e.to_string(), e.is_abort()).await;
                return;
            }
        }
    }
}

#[derive(Debug, Clone)]
struct PreparedToolCall {
    original_id: String,
    canonical_id: String,
    call_id: String,
    item_id: Option<String>,
    name: String,
    arguments: Value,
}

#[derive(Debug, Default)]
struct ToolCallIndex {
    calls: HashMap<String, PreparedToolCall>,
    /// 把历史上的每种 ID 写法映射到规范 ID；旧会话可能用 item id 作为结果 ID。
    aliases: HashMap<String, String>,
}

impl ToolCallIndex {
    fn register(&mut self, call: PreparedToolCall) {
        let key = call.canonical_id.clone();
        let original = call.original_id.clone();
        let call_id = call.call_id.clone();
        let item_id = call.item_id.clone();
        // 畸形历史重复同一规范 ID 时保留首个完整调用。
        self.calls.entry(key.clone()).or_insert(call);
        self.aliases
            .entry(original)
            .or_insert_with(|| key.clone());
        self.aliases.entry(key.clone()).or_insert_with(|| key.clone());
        self.aliases.entry(call_id).or_insert_with(|| key.clone());
        if let Some(item_id) = item_id {
            self.aliases.entry(item_id).or_insert_with(|| key.clone());
        }
    }

    fn resolve(&self, id: &str) -> Option<&PreparedToolCall> {
        self.aliases
            .get(id)
            .and_then(|key| self.calls.get(key))
            .or_else(|| self.calls.get(id))
    }
}

/// 把中性历史重建为合法的 Responses `input`。Responses 要求每个
/// `function_call_output` 前都有对应的 `function_call` 项。
fn build_request(model: &Model, ctx: &Context, opts: &SimpleStreamOptions) -> Value {
    let mut index = ToolCallIndex::default();

    for message in &ctx.messages {
        let Message::Assistant(assistant) = message else {
            continue;
        };
        if matches!(
            assistant.stop_reason,
            StopReason::Error | StopReason::Aborted
        ) {
            continue;
        }
        for content in &assistant.content {
            let Content::ToolCall(call) = content else {
                continue;
            };
            let prepared = prepare_tool_call(call, assistant, model);
            index.register(prepared);
        }
    }

    let mut input = Vec::new();
    let mut pending: Vec<String> = Vec::new();
    let mut completed: HashSet<String> = HashSet::new();
    let mut emitted_calls: HashSet<String> = HashSet::new();
    let mut emitted_call_ids: HashSet<String> = HashSet::new();
    let mut assistant_message_index = 0usize;

    for message in &ctx.messages {
        match message {
            Message::User(user) => {
                flush_pending_tool_results(&mut input, &mut pending, &mut completed, &index);
                let content = user_content_for_model(&user.content, model);
                if !content.is_null() {
                    input.push(json!({"role":"user","content":content}));
                }
            }
            Message::Assistant(assistant) => {
                let message_index = assistant_message_index;
                assistant_message_index = assistant_message_index.saturating_add(1);
                flush_pending_tool_results(&mut input, &mut pending, &mut completed, &index);
                if matches!(
                    assistant.stop_reason,
                    StopReason::Error | StopReason::Aborted
                ) {
                    continue;
                }

                // 不透明推理项必须排在函数调用之前回放，否则后续 fc_* 项可能配对失败。
                let can_replay_reasoning = assistant.provider == model.provider
                    && assistant.api == model.api
                    && assistant.model == model.id;
                let mut text_block_index = 0usize;
                pending.clear();
                for content in &assistant.content {
                    match content {
                        Content::Thinking(thinking) => {
                            if can_replay_reasoning {
                                let Some(signature) = thinking.thinking_signature.as_deref() else {
                                    continue;
                                };
                                let Ok(item) = serde_json::from_str::<Value>(signature) else {
                                    continue;
                                };
                                if item.is_object()
                                    && item.get("type").and_then(Value::as_str)
                                        == Some("reasoning")
                                {
                                    input.push(item);
                                }
                            } else if !thinking.redacted && !thinking.thinking.trim().is_empty() {
                                let fallback_id = text_block_fallback_id(
                                    message_index,
                                    &mut text_block_index,
                                );
                                input.push(text_message_item_text(
                                    &thinking.thinking,
                                    &fallback_id,
                                ));
                            }
                        }
                        Content::Text(text) => {
                            let fallback_id =
                                text_block_fallback_id(message_index, &mut text_block_index);
                            input.push(text_message_item(text, &fallback_id));
                        }
                        Content::ToolCall(call) => {
                            let Some(prepared) = index.resolve(&call.id) else {
                                continue;
                            };
                            // 畸形历史可能重复同一调用；只序列化首次完整调用。
                            if !emitted_calls.insert(prepared.canonical_id.clone())
                                || !emitted_call_ids.insert(prepared.call_id.clone())
                            {
                                continue;
                            }
                            let mut item = json!({
                                "type": "function_call",
                                "call_id": prepared.call_id,
                                "name": prepared.name,
                                "arguments": prepared.arguments.to_string(),
                            });
                            if let Some(item_id) = &prepared.item_id {
                                item["id"] = Value::String(item_id.clone());
                            }
                            input.push(item);
                            pending.push(prepared.canonical_id.clone());
                        }
                        _ => {}
                    }
                }
            }
            Message::ToolResult(result) => {
                let Some(prepared) = index.resolve(&result.tool_call_id) else {
                    continue;
                };
                let Some(position) = pending.iter().position(|key| key == &prepared.canonical_id)
                else {
                    continue;
                };
                pending.remove(position);
                let key = prepared.canonical_id.clone();
                if !completed.insert(key) {
                    continue;
                }
                input.push(json!({
                    "type": "function_call_output",
                    "call_id": prepared.call_id,
                    "output": responses_tool_result_output(model, &result.content),
                }));
            }
        }
    }
    flush_pending_tool_results(&mut input, &mut pending, &mut completed, &index);

    let mut body = json!({"model":model.id,"input":input,"stream":true,"store":false});
    if model.api == Api::OpenaiCodexResponses {
        // Codex 通过响应流里附带的加密推理内容在无状态多轮间回放思考。
        body["include"] = json!(["reasoning.encrypted_content"]);
    }
    if let Some(s) = &ctx.system_prompt {
        body["instructions"] = Value::String(s.clone());
    }
    if !matches!(opts.cache_retention, CacheRetention::None) {
        if let Some(session_id) = &opts.session_id {
            body["prompt_cache_key"] = Value::String(session_id.clone());
        }
    }
    if model.reasoning {
        let level = crate::llm::providers::request_reasoning_level(model, opts.reasoning_level());
        if let Some(effort) = crate::llm::providers::openai_reasoning_effort(model, level) {
            body["reasoning"] = json!({ "effort": effort });
        }
    }
    let max_tokens = opts.max_tokens.unwrap_or(model.max_tokens);
    if max_tokens > 0 {
        body["max_output_tokens"] = Value::from(max_tokens.max(16));
    }
    if let Some(temperature) = opts.temperature {
        body["temperature"] = Value::from(temperature);
    }
    if let Some(text) = &ctx.system_prompt {
        body["instructions"] = Value::String(text.clone());
    }
    if !ctx.tools.is_empty() {
        body["tools"] = Value::Array(
            ctx.tools
                .iter()
                .map(|tool| {
                    let mut item = json!({
                        "type": "function",
                        "name": tool.name,
                        "description": tool.description,
                        "parameters": crate::llm::schema::wire_parameters(tool.parameters.as_value()),
                        "strict": false,
                    });
                    if supports_strict_mode(model) {
                        if let Some(strict) = strict_tool_parameters(tool) {
                            item["strict"] = Value::Bool(true);
                            item["parameters"] = strict;
                        }
                    }
                    item
                })
                .collect(),
        );
    }
    if let Some(params) = &model.sampling_params {
        if let Value::Object(map) = &mut body {
            for (k, v) in params {
                map.insert(k.clone(), v.clone());
            }
        }
    }
    body
}

fn text_block_fallback_id(message_index: usize, text_block_index: &mut usize) -> String {
    let fallback_id = if *text_block_index == 0 {
        format!("msg_pi_{message_index}")
    } else {
        format!("msg_pi_{message_index}_{text_block_index}")
    };
    *text_block_index = text_block_index.saturating_add(1);
    fallback_id
}

/// 回放助手文本块时构造的 Responses `message` 项：保留 `type`/`status`/受限 item id，
/// 让服务商能跨轮关联同一项。
fn text_message_item(text: &crate::llm::types::TextContent, fallback_id: &str) -> Value {
    let (raw_id, phase) = parse_text_signature(text.text_signature.as_deref())
        .unwrap_or_else(|| (fallback_id.to_string(), None));
    let id = bounded_message_id(&raw_id);
    let mut item = json!({
        "type": "message",
        "role": "assistant",
        "content": [{
            "type": "output_text",
            "text": text.text,
            "annotations": []
        }],
        "status": "completed",
        "id": id,
    });
    if let Some(phase) = phase {
        item["phase"] = Value::String(phase);
    }
    item
}

fn text_message_item_text(text: &str, id: &str) -> Value {
    json!({
        "type": "message",
        "role": "assistant",
        "content": [{
            "type": "output_text",
            "text": text,
            "annotations": []
        }],
        "status": "completed",
        "id": bounded_message_id(id),
    })
}

/// 解析 V1 JSON 形式的 `text_signature` 与旧版纯 ID；非法 JSON 按原始值处理。
fn parse_text_signature(signature: Option<&str>) -> Option<(String, Option<String>)> {
    let signature = signature.filter(|value| !value.is_empty())?;
    if signature.starts_with('{') {
        if let Ok(value) = serde_json::from_str::<Value>(signature) {
            if value.get("v").and_then(Value::as_u64) == Some(1) {
                if let Some(id) = value.get("id").and_then(Value::as_str) {
                    if !id.is_empty() {
                        let phase = value
                            .get("phase")
                            .and_then(Value::as_str)
                            .filter(|phase| matches!(*phase, "commentary" | "final_answer"))
                            .map(str::to_string);
                        return Some((id.to_string(), phase));
                    }
                }
            }
        }
    }
    Some((signature.to_string(), None))
}

fn bounded_message_id(id: &str) -> String {
    if id.len() > 64 {
        format!("msg_{}", short_hash(id))
    } else {
        id.to_string()
    }
}

fn encode_text_signature_v1(id: &str, phase: Option<&str>) -> String {
    let mut value = json!({"v": 1, "id": id});
    if let Some(phase) = phase.filter(|phase| matches!(*phase, "commentary" | "final_answer")) {
        value["phase"] = Value::String(phase.to_string());
    }
    value.to_string()
}

fn flush_pending_tool_results(
    input: &mut Vec<Value>,
    pending: &mut Vec<String>,
    completed: &mut HashSet<String>,
    index: &ToolCallIndex,
) {
    for key in pending.drain(..) {
        if !completed.insert(key.clone()) {
            continue;
        }
        let Some(call) = index.calls.get(&key) else {
            continue;
        };
        // Responses 拒绝在下一条用户消息前留下未闭合的函数调用，补一条确定性结果。
        input.push(json!({
            "type": "function_call_output",
            "call_id": call.call_id,
            "output": "No result provided",
        }));
    }
}

fn prepare_tool_call(call: &ToolCall, source: &AssistantMessage, target: &Model) -> PreparedToolCall {
    let (raw_call_id, raw_item_id) = split_responses_tool_call_id(&call.id);
    let call_id = normalize_responses_id_part(raw_call_id, "call");
    let same_provider_different_model =
        source.provider == target.provider && source.api == target.api && source.model != target.id;
    let foreign = source.provider != target.provider || source.api != target.api;

    let item_id = raw_item_id.and_then(|raw| {
        if raw.is_empty() {
            return None;
        }
        // OpenAI 把 fc_* 项与推理项成对校验：跨模型回放旧 id 可能失败，故略去；
        // 异构服务商的长 id 做稳定短哈希以留在长度限制内。
        if same_provider_different_model && raw.starts_with("fc_") {
            return None;
        }
        if foreign {
            return Some(format!("fc_{}", short_hash(raw)));
        }
        if same_provider_different_model || !raw.starts_with("fc_") {
            return None;
        }
        Some(normalize_responses_id_part(raw, "fc"))
    });
    let canonical_id = item_id
        .as_ref()
        .map(|item| format!("{call_id}|{item}"))
        .unwrap_or_else(|| call_id.clone());

    PreparedToolCall {
        original_id: call.id.clone(),
        canonical_id,
        call_id,
        item_id,
        name: call.name.clone(),
        arguments: call.arguments.clone(),
    }
}

fn normalize_responses_id_part(raw: &str, fallback_prefix: &str) -> String {
    let mut out = raw
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' {
                ch
            } else {
                '_'
            }
        })
        .take(64)
        .collect::<String>();
    while out.ends_with('_') {
        out.pop();
    }
    if out.is_empty() {
        format!("{fallback_prefix}_unknown")
    } else {
        out
    }
}

/// 紧凑的 base-36 双字哈希，让异构服务商的 item id 在多端之间保持稳定。
fn short_hash(value: &str) -> String {
    let mut h1: u32 = 0xdead_beef;
    let mut h2: u32 = 0x41c6_ce57;
    for ch in value.encode_utf16() {
        let ch = ch as u32;
        h1 = (h1 ^ ch).wrapping_mul(2_654_435_761);
        h2 = (h2 ^ ch).wrapping_mul(1_597_334_677);
    }
    h1 = (h1 ^ (h1 >> 16)).wrapping_mul(2_246_822_507)
        ^ (h2 ^ (h2 >> 13)).wrapping_mul(3_266_489_909);
    h2 = (h2 ^ (h2 >> 16)).wrapping_mul(2_246_822_507)
        ^ (h1 ^ (h1 >> 13)).wrapping_mul(3_266_489_909);
    format!("{}{}", base36(h2), base36(h1))
}

fn base36(mut value: u32) -> String {
    if value == 0 {
        return "0".to_string();
    }
    let digits = b"0123456789abcdefghijklmnopqrstuvwxyz";
    let mut out = Vec::new();
    while value > 0 {
        out.push(digits[(value % 36) as usize] as char);
        value /= 36;
    }
    out.iter().rev().collect()
}

fn responses_tool_result_output(model: &Model, content: &[Content]) -> Value {
    let images: Vec<&ImageContent> = content
        .iter()
        .filter_map(|item| match item {
            Content::Image(image) => Some(image),
            _ => None,
        })
        .collect();
    if images.is_empty() {
        let text = Content::text_only(content, "\n");
        return Value::String(if text.is_empty() {
            "(no tool output)".to_string()
        } else {
            text
        });
    }
    if !model.input.contains(&InputModality::Image) {
        const PLACEHOLDER: &str = "(tool image omitted: model does not support images)";
        let mut parts = Vec::new();
        let mut previous_was_placeholder = false;
        for item in content {
            match item {
                Content::Image(_) => {
                    if !previous_was_placeholder {
                        parts.push(PLACEHOLDER.to_string());
                    }
                    previous_was_placeholder = true;
                }
                Content::Text(text) => {
                    parts.push(text.text.clone());
                    previous_was_placeholder = text.text == PLACEHOLDER;
                }
                _ => previous_was_placeholder = false,
            }
        }
        return Value::String(if parts.is_empty() {
            "(no tool output)".to_string()
        } else {
            parts.join("\n")
        });
    }
    // 保持文本与图片原有顺序，避免把图片全部挪到文本之后。
    let mut output = Vec::new();
    let mut text_parts: Vec<String> = Vec::new();
    let flush_text = |output: &mut Vec<Value>, text_parts: &mut Vec<String>| {
        if text_parts.is_empty() {
            return;
        }
        let text = text_parts.join("\n");
        text_parts.clear();
        if !text.is_empty() {
            output.push(json!({"type":"input_text","text":text}));
        }
    };
    for item in content {
        match item {
            Content::Text(text) if !text.text.is_empty() => text_parts.push(text.text.clone()),
            Content::Image(image) => {
                flush_text(&mut output, &mut text_parts);
                output.push(json!({
                    "type": "input_image",
                    "detail": "auto",
                    "image_url": format!("data:{};base64,{}", image.mime_type, image.data),
                }));
            }
            _ => {}
        }
    }
    flush_text(&mut output, &mut text_parts);
    if output.is_empty() {
        return Value::String("(no tool output)".to_string());
    }
    Value::Array(output)
}

fn user_content_for_model(c: &UserContent, model: &Model) -> Value {
    match c {
        UserContent::Text(s) => Value::String(s.clone()),
        UserContent::Blocks(blocks) => {
            let supports_images = model.input.contains(&InputModality::Image);
            let mut content = Vec::with_capacity(blocks.len());
            let mut previous_image = false;
            for item in blocks {
                match item {
                    Content::Text(text) => {
                        content.push(json!({"type":"input_text","text":text.text}));
                        previous_image = false;
                    }
                    Content::Image(image) if supports_images => {
                        content.push(json!({
                            "type":"input_image",
                            "detail":"auto",
                            "image_url": format!("data:{};base64,{}", image.mime_type, image.data),
                        }));
                        previous_image = false;
                    }
                    Content::Image(_) => {
                        if !previous_image {
                            content.push(json!({
                                "type":"input_text",
                                "text":"(image omitted: model does not support images)"
                            }));
                        }
                        previous_image = true;
                    }
                    _ => previous_image = false,
                }
            }
            if content.is_empty() {
                Value::Null
            } else {
                Value::Array(content)
            }
        }
    }
}

fn response_event_kind<'a>(event_name: Option<&'a str>, value: &'a Value) -> &'a str {
    let payload_type = value.get("type").and_then(Value::as_str);
    let generic_event = event_name
        .filter(|name| !name.is_empty())
        .is_some_and(is_generic_sse_event_name);
    if generic_event && payload_type.is_some_and(is_responses_event_type) {
        return payload_type.unwrap_or("");
    }
    event_name
        .filter(|name| !name.is_empty())
        .or(payload_type)
        .unwrap_or("")
}

fn is_responses_event_type(name: &str) -> bool {
    name == "error" || name.starts_with("response.")
}

fn is_generic_sse_event_name(name: &str) -> bool {
    matches!(name, "message" | "data" | "event")
}

fn response_terminal_status<'a>(
    kind: &str,
    response: &'a Value,
    event: &'a Value,
) -> Option<&'a str> {
    response
        .get("status")
        .and_then(Value::as_str)
        .or(event.get("status").and_then(Value::as_str))
        .or(match kind {
            "response.incomplete" => Some("incomplete"),
            "response.completed" | "response.done" => Some("completed"),
            _ => None,
        })
}

fn response_incomplete_reason<'a>(response: &'a Value, event: &'a Value) -> Option<&'a str> {
    response
        .get("incomplete_details")
        .and_then(|details| details.get("reason"))
        .and_then(Value::as_str)
        .or_else(|| {
            event
                .get("incomplete_details")
                .and_then(|details| details.get("reason"))
                .and_then(Value::as_str)
        })
}

fn responses_url(base: &str, api: &Api) -> String {
    let b = base.trim_end_matches('/');
    if *api == Api::OpenaiCodexResponses || b.ends_with("/v1") {
        format!("{b}/responses")
    } else {
        format!("{b}/v1/responses")
    }
}

fn supports_strict_mode(model: &Model) -> bool {
    match model.compat.as_ref() {
        Some(StreamingProtocolCompat::OpenaiResponses(c)) => {
            c.supports_strict_mode.unwrap_or(false)
        }
        _ => false,
    }
}

fn apply_response_metadata(out: &mut AssistantMessage, resp: &Value) {
    if let Some(id) = resp.get("id").and_then(Value::as_str) {
        out.response_id = Some(id.into());
    }
    if let Some(m) = resp.get("model").and_then(Value::as_str) {
        out.response_model = Some(m.into());
    }
    if let Some(u) = resp.get("usage") {
        out.usage = parse_usage(u);
    }
}

fn response_error_message(event: &Value, response: &Value) -> String {
    let error = response
        .get("error")
        .or_else(|| event.get("error"))
        .or_else(|| {
            (response.get("code").is_some() || response.get("message").is_some())
                .then_some(response)
        });
    if let Some(error) = error {
        let code = error.get("code").and_then(Value::as_str);
        let message = error.get("message").and_then(Value::as_str);
        return match (code, message) {
            (Some(code), Some(message)) => format!("{code}: {message}"),
            (None, Some(message)) => message.to_string(),
            (Some(code), None) => code.to_string(),
            (None, None) => error.to_string(),
        };
    }
    if let Some(reason) = response
        .get("incomplete_details")
        .and_then(|details| details.get("reason"))
        .and_then(Value::as_str)
    {
        return format!("incomplete: {reason}");
    }
    response
        .get("message")
        .or_else(|| event.get("message"))
        .and_then(Value::as_str)
        .unwrap_or("Responses API error")
        .to_string()
}

fn parse_usage(v: &Value) -> Usage {
    let input = v.get("input_tokens").and_then(Value::as_i64).unwrap_or(0);
    let output = v.get("output_tokens").and_then(Value::as_i64).unwrap_or(0);
    let input_details = v.get("input_tokens_details");
    let cached = input_details
        .and_then(|x| x.get("cached_tokens"))
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let cache_write = input_details
        .and_then(|x| x.get("cache_write_tokens"))
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let total_tokens = v
        .get("total_tokens")
        .and_then(Value::as_i64)
        .unwrap_or(input + output);
    Usage {
        input: (input - cached - cache_write).max(0),
        output,
        cache_read: cached,
        cache_write,
        total_tokens,
        cost: Default::default(),
    }
}

async fn finish(
    p: &mut AssistantMessageEventStreamProducer,
    mut out: AssistantMessage,
    model: &Model,
    terminal_status: Option<&str>,
    _incomplete_reason: Option<&str>,
) {
    out.raw_stop_reason = terminal_status.map(str::to_string);
    out.stop_reason = match terminal_status {
        Some("incomplete") => StopReason::Length,
        Some("failed" | "cancelled" | "canceled") => StopReason::Error,
        _ if out
            .content
            .iter()
            .any(|c| matches!(c, Content::ToolCall(_))) =>
        {
            StopReason::ToolUse
        }
        _ => StopReason::Stop,
    };
    out.usage.cost = calculate_cost(&model.cost, &out.usage);
    if matches!(out.stop_reason, StopReason::Error | StopReason::Aborted) {
        if out.error_message.is_none() {
            out.error_message = match terminal_status {
                Some(status) => Some(format!("OpenAI Responses finished with status {status}")),
                _ => Some("OpenAI Responses ended with an error".to_string()),
            };
        }
        p.push(AssistantMessageEvent::Error {
            reason: ErrorReason::Error,
            error: out,
        })
        .await;
        return;
    }
    p.push(AssistantMessageEvent::Done {
        reason: match out.stop_reason {
            StopReason::ToolUse => DoneReason::ToolUse,
            StopReason::Length => DoneReason::Length,
            _ => DoneReason::Stop,
        },
        message: out,
    })
    .await;
}

async fn emit_error(
    p: &mut AssistantMessageEventStreamProducer,
    out: &mut AssistantMessage,
    msg: impl Into<String>,
    aborted: bool,
) {
    out.stop_reason = if aborted {
        StopReason::Aborted
    } else {
        StopReason::Error
    };
    out.error_message = Some(msg.into());
    p.push(AssistantMessageEvent::Error {
        reason: if aborted {
            ErrorReason::Aborted
        } else {
            ErrorReason::Error
        },
        error: out.clone(),
    })
    .await;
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
    use crate::llm::types::{AssistantMessage, Tool};
    use serde_json::json;

    fn responses_model() -> Model {
        let mut m = Model::new(
            "gpt-test",
            "GPT Test",
            Api::OpenaiResponses,
            "openai",
            "https://api.openai.com/v1",
        );
        m.reasoning = true;
        m.max_tokens = 2048;
        m
    }

    fn codex_model() -> Model {
        Model::new(
            "gpt-codex",
            "GPT Codex",
            Api::OpenaiCodexResponses,
            "openai",
            "https://chatgpt.com/backend-api/codex",
        )
    }

    #[test]
    fn responses_url_and_codex_paths() {
        assert_eq!(
            responses_url("https://api.openai.com/v1", &Api::OpenaiResponses),
            "https://api.openai.com/v1/responses"
        );
        assert_eq!(
            responses_url("https://api.openai.com", &Api::OpenaiResponses),
            "https://api.openai.com/v1/responses"
        );
        assert_eq!(
            responses_url("https://chatgpt.com/backend-api/codex", &Api::OpenaiCodexResponses),
            "https://chatgpt.com/backend-api/codex/responses"
        );
    }

    #[test]
    fn request_shape_contains_instructions_and_reasoning_effort() {
        let model = responses_model();
        let opts = SimpleStreamOptions {
            reasoning: Some(crate::llm::types::ThinkingLevel::Medium),
            session_id: Some("sess-1".into()),
            ..Default::default()
        };
        let body = build_request(
            &model,
            &Context {
                system_prompt: Some("sys".into()),
                messages: vec![Message::User(crate::llm::types::UserMessage::new("hi", 0))],
                tools: Vec::new(),
            },
            &opts,
        );
        assert_eq!(body["instructions"], json!("sys"));
        assert_eq!(body["stream"], json!(true));
        assert_eq!(body["store"], json!(false));
        assert_eq!(body["reasoning"]["effort"], json!("medium"));
        assert_eq!(body["prompt_cache_key"], json!("sess-1"));
        assert_eq!(body["max_output_tokens"], json!(2048));
    }

    #[test]
    fn codex_body_includes_encrypted_reasoning() {
        let model = codex_model();
        let body = build_request(
            &model,
            &Context {
                system_prompt: None,
                messages: vec![Message::User(crate::llm::types::UserMessage::new("hi", 0))],
                tools: Vec::new(),
            },
            &SimpleStreamOptions::default(),
        );
        assert_eq!(body["include"], json!(["reasoning.encrypted_content"]));
    }

    #[test]
    fn reasoning_item_is_replayed_for_same_model_and_downgraded_otherwise() {
        let model = responses_model();
        let mut assistant = AssistantMessage::empty(
            model.api.clone(),
            &model.provider,
            &model.id,
            0,
        );
        let signature = json!({"type":"reasoning","id":"rs_1","summary":[]}).to_string();
        let mut thinking = Content::thinking("plan");
        if let Content::Thinking(t) = &mut thinking {
            t.thinking_signature = Some(signature.clone());
        }
        assistant.content = vec![thinking];
        let body = build_request(
            &model,
            &Context {
                system_prompt: None,
                messages: vec![Message::Assistant(Box::new(assistant.clone()))],
                tools: Vec::new(),
            },
            &SimpleStreamOptions::default(),
        );
        assert_eq!(body["input"][0]["type"], json!("reasoning"));

        let mut foreign = assistant;
        foreign.model = "other".into();
        let body = build_request(
            &model,
            &Context {
                system_prompt: None,
                messages: vec![Message::Assistant(Box::new(foreign))],
                tools: Vec::new(),
            },
            &SimpleStreamOptions::default(),
        );
        assert_eq!(body["input"][0]["type"], json!("message"));
        assert_eq!(
            body["input"][0]["content"][0]["text"],
            json!("plan")
        );
    }

    #[test]
    fn text_block_signature_v1_round_trips_phase() {
        let text = crate::llm::types::TextContent {
            kind: Default::default(),
            text: "answer".into(),
            text_signature: Some(encode_text_signature_v1("msg_1", Some("final_answer"))),
        };
        let item = text_message_item(&text, "fallback");
        assert_eq!(item["phase"], json!("final_answer"));
        assert_eq!(item["id"], json!("msg_1"));
        let (id, phase) = parse_text_signature(Some("legacy_id")).unwrap();
        assert_eq!(id, "legacy_id");
        assert_eq!(phase, None);
    }

    #[test]
    fn tool_call_pair_splits_and_recombines_call_id_and_item_id() {
        assert_eq!(
            compose_tool_call_id(Some("call_1"), Some("fc_1")),
            "call_1|fc_1"
        );
        assert_eq!(
            split_responses_tool_call_id("call_1|fc_1"),
            ("call_1", Some("fc_1"))
        );
        assert_eq!(
            split_responses_tool_call_id("opaque|with|pipes"),
            ("opaque|with|pipes", None)
        );
    }

    #[test]
    fn tool_result_without_call_is_ignored_and_pending_call_gets_synthetic_output() {
        let model = responses_model();
        let mut assistant = AssistantMessage::empty(
            model.api.clone(),
            &model.provider,
            &model.id,
            0,
        );
        assistant.stop_reason = StopReason::ToolUse;
        assistant.content = vec![Content::tool_call("call_1|fc_1", "read", json!({"path":"a"}))];
        let body = build_request(
            &model,
            &Context {
                system_prompt: None,
                messages: vec![
                    Message::User(crate::llm::types::UserMessage::new("hi", 0)),
                    Message::Assistant(Box::new(assistant)),
                ],
                tools: vec![Tool {
                    name: "read".into(),
                    description: "d".into(),
                    parameters: crate::llm::types::Schema::new(
                        json!({"type":"object","properties":{"path":{"type":"string"}}}),
                    ),
                }],
            },
            &SimpleStreamOptions::default(),
        );
        let items = body["input"].as_array().unwrap();
        assert!(items
            .iter()
            .any(|i| i["type"] == json!("function_call") && i["call_id"] == json!("call_1")));
        assert!(items
            .iter()
            .any(|i| i["type"] == json!("function_call_output")
                && i["call_id"] == json!("call_1")));
    }

    #[test]
    fn repeated_sequence_number_is_deduplicated_until_collision() {
        let mut state = ResponsesStreamState::default();
        let first = json!({"type":"response.created","sequence_number":1});
        let second = json!({"type":"response.created","sequence_number":2});
        assert!(state.mark_sequence(&first));
        assert!(state.mark_sequence(&second));
        assert!(!state.mark_sequence(&first));
        let collision = json!({"type":"response.output_text.delta","sequence_number":2});
        assert!(state.mark_sequence(&collision));
        assert!(state.mark_sequence(&first));
    }

    #[test]
    fn event_kind_falls_back_to_payload_type_without_event_header() {
        let value = json!({"type":"response.completed"});
        assert_eq!(response_event_kind(None, &value), "response.completed");
        assert_eq!(
            response_event_kind(Some("message"), &value),
            "response.completed"
        );
        assert_eq!(
            response_event_kind(Some("custom"), &value),
            "custom"
        );
    }

    #[test]
    fn failed_response_extracts_code_and_message() {
        let value = json!({"type":"response.failed","response":{"error":{"code":"rate_limit","message":"slow down"}}});
        let response = value.get("response").unwrap();
        assert_eq!(response_error_message(&value, response), "rate_limit: slow down");
    }
}
