//! Anthropic Messages 请求构型：消息归一化、工具转换、思考配置与缓存断点。
//!
//! 把 `Context` 与 `SimpleStreamOptions` 变成发往 `/v1/messages` 的请求体与
//! beta 请求头。历史消息会先经 [`transform_messages`] 归一化：丢弃错误或中止的
//! 助手轮次、按模型一致性处理思考块签名、归一化工具调用 ID 并为孤立调用补齐结果。

use crate::llm::model::{AnthropicMessagesCompat, Model, StreamingProtocolCompat};
use crate::llm::provider::SimpleStreamOptions;
use crate::llm::strict_schema::make_strict_json_schema;
use crate::llm::types::{
    AssistantMessage, Content, ImageContent, InputModality, Message, ThinkingLevel, Tool,
    ToolResultMessage,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::collections::BTreeSet;

use crate::llm::providers::anthropic::cache_control::{
    get_cache_control, CacheControlEphemeral, CacheControlOption,
};

/// 思考预算与回答共享输出上限时，为回答保留的 token 数。
pub const MIN_ANSWER_TOKENS: u64 = 1024;

/// 模型未配置输出上限（`Model::max_tokens == 0`）时的默认值。
/// Anthropic 要求 `max_tokens` 必填，不能发送 `0`。
pub const DEFAULT_MAX_TOKENS: u64 = 8192;

/// 模型不支持立即推送工具参数时携带的 beta 头。
pub(crate) const FINE_GRAINED_TOOL_STREAMING_BETA: &str = "fine-grained-tool-streaming-2025-05-14";

/// 预算制思考模型携带的 beta 头（自适应思考模型已内置）。
pub(crate) const INTERLEAVED_THINKING_BETA: &str = "interleaved-thinking-2025-05-14";

// ----------------------------------------------------------------------------
// 线协议类型
// ----------------------------------------------------------------------------

/// 请求体内容块，按 `type` 字段区分。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum AnthropicContentBlock {
    #[serde(rename = "text")]
    Text {
        text: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        cache_control: Option<CacheControlEphemeral>,
    },
    Image {
        source: AnthropicImageSource,
        #[serde(skip_serializing_if = "Option::is_none")]
        cache_control: Option<CacheControlEphemeral>,
    },
    Thinking {
        thinking: String,
        signature: String,
    },
    RedactedThinking {
        data: String,
    },
    ToolUse {
        id: String,
        name: String,
        input: Value,
        #[serde(skip_serializing_if = "Option::is_none")]
        cache_control: Option<CacheControlEphemeral>,
    },
    ToolResult {
        tool_use_id: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        content: Option<ToolResultContent>,
        is_error: bool,
    },
}

/// base64 图片源。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AnthropicImageSource {
    #[serde(rename = "type")]
    pub kind: String,
    pub media_type: String,
    pub data: std::sync::Arc<str>,
}

/// 工具结果内容：纯文本折叠成字符串，含图片时是块数组。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ToolResultContent {
    Text(String),
    Blocks(Vec<AnthropicToolResultBlock>),
}

/// 工具结果中的内容块。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum AnthropicToolResultBlock {
    Text {
        text: String,
    },
    Image {
        source: AnthropicImageSource,
    },
}

/// 工具定义。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct AnthropicTool {
    pub name: String,
    pub description: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub eager_input_streaming: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub strict: Option<bool>,
    pub input_schema: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_control: Option<CacheControlEphemeral>,
}

/// 思考配置块。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum AnthropicThinking {
    Enabled {
        budget_tokens: u64,
        display: String,
    },
    Adaptive {
        display: String,
    },
    Disabled,
}

/// 系统提示块。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AnthropicSystemBlock {
    #[serde(rename = "type")]
    pub kind: String,
    pub text: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_control: Option<CacheControlEphemeral>,
}

/// 一条 Anthropic 消息。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AnthropicMessage {
    pub role: String,
    pub content: AnthropicMessageContent,
}

/// 消息内容：单字符串或块数组。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum AnthropicMessageContent {
    Text(String),
    Blocks(Vec<AnthropicContentBlock>),
}

/// `/v1/messages` 请求体。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AnthropicRequest {
    pub model: String,
    pub messages: Vec<AnthropicMessage>,
    pub max_tokens: u64,
    pub stream: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub system: Option<Vec<AnthropicSystemBlock>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub temperature: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tools: Option<Vec<AnthropicTool>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thinking: Option<AnthropicThinking>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_config: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub metadata: Option<AnthropicMetadata>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AnthropicMetadata {
    pub user_id: String,
}

// ----------------------------------------------------------------------------
// 工具调用 ID 归一化
// ----------------------------------------------------------------------------

/// Anthropic 要求工具调用 ID 只含 `[a-zA-Z0-9_-]` 且不超过 64 字符。
/// 其余字符替换为 `_` 并截断；与该调用对应的结果使用同一映射，保持一致。
pub fn normalize_tool_call_id(id: &str) -> String {
    id.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .take(64)
        .collect()
}

// ----------------------------------------------------------------------------
// 历史消息归一化
// ----------------------------------------------------------------------------

/// 助手消息是否来自当前请求的模型（服务商、协议、模型 ID 全部一致）。
fn is_same_model(msg: &AssistantMessage, model: &Model) -> bool {
    msg.provider == model.provider && msg.api == model.api && msg.model == model.id
}

/// 归一化历史消息：图片降级、思考块处理、工具调用 ID 归一化、孤立调用补结果，
/// 并跳过错误或中止的助手轮次。
pub fn transform_messages(messages: &[Message], model: &Model) -> Vec<Message> {
    let supports_images = model.input.contains(&InputModality::Image);
    let mut tool_call_id_map: std::collections::HashMap<String, String> =
        std::collections::HashMap::new();

    let mut transformed: Vec<Message> = Vec::with_capacity(messages.len());
    for msg in messages {
        match msg {
            Message::User(u) => {
                if supports_images {
                    transformed.push(Message::User(u.clone()));
                } else {
                    transformed.push(Message::User(downgrade_user_images(u)));
                }
            }
            Message::ToolResult(tr) => {
                let mut tr = *tr.clone();
                if let Some(remapped) = tool_call_id_map.get(&tr.tool_call_id) {
                    if remapped != &tr.tool_call_id {
                        tr.tool_call_id = remapped.clone();
                    }
                }
                if !supports_images {
                    tr.content = downgrade_tool_result_images(&tr.content);
                }
                transformed.push(Message::ToolResult(Box::new(tr)));
            }
            Message::Assistant(a) => {
                let a = a.as_ref();
                let same = is_same_model(a, model);
                let mut new_content: Vec<Content> = Vec::new();
                for block in &a.content {
                    match block {
                        Content::Thinking(t) => {
                            if t.redacted {
                                if same {
                                    new_content.push(block.clone());
                                }
                                continue;
                            }
                            let has_sig = t
                                .thinking_signature
                                .as_deref()
                                .map(|s| !s.trim().is_empty())
                                .unwrap_or(false);
                            if t.thinking.trim().is_empty() && !has_sig {
                                continue;
                            }
                            if same {
                                new_content.push(block.clone());
                            } else {
                                new_content.push(Content::text(t.thinking.clone()));
                            }
                        }
                        Content::Text(t) => {
                            if same {
                                new_content.push(block.clone());
                            } else {
                                new_content.push(Content::text(t.text.clone()));
                            }
                        }
                        Content::ToolCall(tc) => {
                            let mut new_tc = tc.clone();
                            if !same {
                                let normalized = normalize_tool_call_id(&tc.id);
                                if normalized != tc.id {
                                    tool_call_id_map.insert(tc.id.clone(), normalized.clone());
                                    new_tc.id = normalized;
                                }
                            }
                            new_content.push(Content::ToolCall(new_tc));
                        }
                        Content::Image(_) => new_content.push(block.clone()),
                    }
                }
                let mut new_msg = a.clone();
                new_msg.content = new_content;
                transformed.push(Message::Assistant(Box::new(new_msg)));
            }
        }
    }

    let mut result: Vec<Message> = Vec::with_capacity(transformed.len());
    let mut pending_tool_calls: Vec<crate::llm::types::ToolCall> = Vec::new();
    let mut existing_tool_result_ids: BTreeSet<String> = BTreeSet::new();

    let flush_pending = |pending: &mut Vec<crate::llm::types::ToolCall>,
                         existing: &BTreeSet<String>,
                         out: &mut Vec<Message>| {
        for tc in pending.drain(..) {
            if !existing.contains(&tc.id) {
                out.push(Message::ToolResult(Box::new(ToolResultMessage {
                    role: crate::llm::types::ToolResultRole,
                    tool_call_id: tc.id.clone(),
                    tool_name: tc.name.clone(),
                    content: vec![Content::text("No result provided")],
                    details: None,
                    usage: None,
                    is_error: true,
                    timestamp: 0,
                })));
            }
        }
    };

    for msg in transformed {
        match &msg {
            Message::Assistant(a) => {
                flush_pending(
                    &mut pending_tool_calls,
                    &existing_tool_result_ids,
                    &mut result,
                );
                existing_tool_result_ids.clear();
                if matches!(
                    a.stop_reason,
                    crate::llm::types::StopReason::Error | crate::llm::types::StopReason::Aborted
                ) {
                    continue;
                }
                let tcs: Vec<crate::llm::types::ToolCall> = a
                    .content
                    .iter()
                    .filter_map(|b| match b {
                        Content::ToolCall(tc) => Some(tc.clone()),
                        _ => None,
                    })
                    .collect();
                if !tcs.is_empty() {
                    pending_tool_calls = tcs;
                }
                result.push(msg);
            }
            Message::ToolResult(tr) => {
                existing_tool_result_ids.insert(tr.tool_call_id.clone());
                result.push(msg);
            }
            Message::User(_) => {
                flush_pending(
                    &mut pending_tool_calls,
                    &existing_tool_result_ids,
                    &mut result,
                );
                existing_tool_result_ids.clear();
                result.push(msg);
            }
        }
    }
    flush_pending(
        &mut pending_tool_calls,
        &existing_tool_result_ids,
        &mut result,
    );
    result
}

fn replace_images_with_placeholder(content: &[Content], placeholder: &str) -> Vec<Content> {
    let mut out = Vec::new();
    let mut previous_was_placeholder = false;
    for block in content {
        match block {
            Content::Image(_) => {
                if !previous_was_placeholder {
                    out.push(Content::text(placeholder));
                }
                previous_was_placeholder = true;
            }
            Content::Text(t) => {
                out.push(block.clone());
                previous_was_placeholder = t.text == placeholder;
            }
            _ => {
                out.push(block.clone());
                previous_was_placeholder = false;
            }
        }
    }
    out
}

fn downgrade_user_images(u: &crate::llm::types::UserMessage) -> crate::llm::types::UserMessage {
    let placeholder = "(image omitted: model does not support images)";
    match &u.content {
        crate::llm::types::UserContent::Text(_) => u.clone(),
        crate::llm::types::UserContent::Blocks(blocks) => {
            let replaced = replace_images_with_placeholder(blocks, placeholder);
            let mut new_u = u.clone();
            new_u.content = crate::llm::types::UserContent::Blocks(replaced);
            new_u
        }
    }
}

fn downgrade_tool_result_images(content: &[Content]) -> Vec<Content> {
    let placeholder = "(tool image omitted: model does not support images)";
    replace_images_with_placeholder(content, placeholder)
}

// ----------------------------------------------------------------------------
// 工具转换
// ----------------------------------------------------------------------------

/// 判断工具是否应请求严格模式参数。`supports_strict_tools` 关闭或 schema 无法
/// 变换为严格子集时返回 `None`，表示不附 `strict`。
fn resolve_strict(tool: &Tool, supports_strict_tools: bool) -> Option<bool> {
    if !supports_strict_tools {
        return None;
    }
    make_strict_json_schema(tool.parameters.as_value()).ok().map(|_| true)
}

/// 生成工具的 `input_schema`。非严格模式只发 `{type, properties, required}`
/// 并保留顶层 `definitions`/`$defs` 让 `$ref` 自包含；严格模式再叠加严格变换结果。
fn tool_input_schema(tool: &Tool, strict: Option<bool>) -> Value {
    let projected = crate::llm::schema::wire_parameters(tool.parameters.as_value());
    let params = &projected;
    let properties = params
        .get("properties")
        .cloned()
        .unwrap_or_else(|| Value::Object(Map::new()));
    let required = params
        .get("required")
        .cloned()
        .unwrap_or_else(|| Value::Array(Vec::new()));
    let mut legacy = json!({
        "type": "object",
        "properties": properties,
        "required": required,
    });
    if let Some(object) = legacy.as_object_mut() {
        for key in ["definitions", "$defs"] {
            if let Some(section) = params.get(key) {
                object.insert(key.to_string(), section.clone());
            }
        }
    }
    match strict {
        Some(true) => match make_strict_json_schema(params) {
            Ok(strict_schema) => merge_values(strict_schema, legacy),
            Err(_) => legacy,
        },
        _ => legacy,
    }
}

fn merge_values(over: Value, under: Value) -> Value {
    match (over, under) {
        (Value::Object(mut a), Value::Object(b)) => {
            for (k, v) in b {
                a.entry(k).or_insert(v);
            }
            Value::Object(a)
        }
        (a, _) => a,
    }
}

/// 转换工具列表；`cache_control` 只附在最后一个工具上。
pub fn convert_tools(
    tools: &[Tool],
    supports_eager_tool_input_streaming: bool,
    supports_strict_tools: bool,
    cache_control_on_tools: bool,
    cache_control: Option<&CacheControlEphemeral>,
) -> Vec<AnthropicTool> {
    let mut out = Vec::with_capacity(tools.len());
    let last_index = tools.len().saturating_sub(1);
    for (index, tool) in tools.iter().enumerate() {
        let strict = resolve_strict(tool, supports_strict_tools);
        let input_schema = tool_input_schema(tool, strict);
        let cc = if cache_control_on_tools && cache_control.is_some() && index == last_index {
            cache_control.cloned()
        } else {
            None
        };
        out.push(AnthropicTool {
            name: tool.name.clone(),
            description: tool.description.clone(),
            eager_input_streaming: if supports_eager_tool_input_streaming {
                Some(true)
            } else {
                None
            },
            strict: if strict == Some(true) {
                Some(true)
            } else {
                None
            },
            input_schema,
            cache_control: cc,
        });
    }
    out
}

// ----------------------------------------------------------------------------
// 消息转换
// ----------------------------------------------------------------------------

/// 把统一消息转换为 Anthropic 消息。`cache_control` 附在最后一条用户消息的
/// 最后一个可缓存块上。
pub fn convert_messages(
    messages: &[Message],
    cache_control: Option<&CacheControlEphemeral>,
    allow_empty_signature: bool,
) -> Vec<AnthropicMessage> {
    let mut params: Vec<AnthropicMessage> = Vec::with_capacity(messages.len());
    let n = messages.len();
    let mut i = 0;
    while i < n {
        let msg = &messages[i];
        match msg {
            Message::User(u) => {
                match &u.content {
                    crate::llm::types::UserContent::Text(s) => {
                        if !s.trim().is_empty() {
                            params.push(AnthropicMessage {
                                role: "user".into(),
                                content: AnthropicMessageContent::Text(s.clone()),
                            });
                        }
                    }
                    crate::llm::types::UserContent::Blocks(blocks) => {
                        let mut wire_blocks: Vec<AnthropicContentBlock> = Vec::new();
                        for b in blocks {
                            match b {
                                Content::Text(t) => {
                                    wire_blocks.push(AnthropicContentBlock::Text {
                                        text: t.text.clone(),
                                        cache_control: None,
                                    });
                                }
                                Content::Image(img) => wire_blocks.push(image_block(img)),
                                _ => {}
                            }
                        }
                        wire_blocks.retain(|b| match b {
                            AnthropicContentBlock::Text { text, .. } => !text.trim().is_empty(),
                            _ => true,
                        });
                        if wire_blocks.is_empty() {
                            i += 1;
                            continue;
                        }
                        params.push(AnthropicMessage {
                            role: "user".into(),
                            content: AnthropicMessageContent::Blocks(wire_blocks),
                        });
                    }
                }
                i += 1;
            }
            Message::Assistant(a) => {
                let a = a.as_ref();
                let mut wire_blocks: Vec<AnthropicContentBlock> = Vec::new();
                for block in &a.content {
                    match block {
                        Content::Text(t) => {
                            if t.text.trim().is_empty() {
                                continue;
                            }
                            wire_blocks.push(AnthropicContentBlock::Text {
                                text: t.text.clone(),
                                cache_control: None,
                            });
                        }
                        Content::Thinking(t) => {
                            if t.redacted {
                                wire_blocks.push(AnthropicContentBlock::RedactedThinking {
                                    data: t.thinking_signature.clone().unwrap_or_default(),
                                });
                                continue;
                            }
                            let sig = t.thinking_signature.as_deref().unwrap_or("");
                            let has_sig = !sig.trim().is_empty();
                            if t.thinking.trim().is_empty() && !has_sig {
                                continue;
                            }
                            if !has_sig {
                                if allow_empty_signature {
                                    wire_blocks.push(AnthropicContentBlock::Thinking {
                                        thinking: t.thinking.clone(),
                                        signature: String::new(),
                                    });
                                } else {
                                    wire_blocks.push(AnthropicContentBlock::Text {
                                        text: t.thinking.clone(),
                                        cache_control: None,
                                    });
                                }
                            } else {
                                wire_blocks.push(AnthropicContentBlock::Thinking {
                                    thinking: t.thinking.clone(),
                                    signature: sig.to_string(),
                                });
                            }
                        }
                        Content::ToolCall(tc) => {
                            wire_blocks.push(AnthropicContentBlock::ToolUse {
                                id: tc.id.clone(),
                                name: tc.name.clone(),
                                input: tc.arguments.clone(),
                                cache_control: None,
                            });
                        }
                        Content::Image(_) => {}
                    }
                }
                if !wire_blocks.is_empty() {
                    params.push(AnthropicMessage {
                        role: "assistant".into(),
                        content: AnthropicMessageContent::Blocks(wire_blocks),
                    });
                }
                i += 1;
            }
            Message::ToolResult(_) => {
                // 连续的工具结果合并进同一条 user 消息。
                let mut tool_results: Vec<AnthropicContentBlock> = Vec::new();
                let mut j = i;
                while j < n {
                    let tr = match &messages[j] {
                        Message::ToolResult(tr) => tr.as_ref(),
                        _ => break,
                    };
                    tool_results.push(convert_tool_result(tr));
                    j += 1;
                }
                i = j;
                params.push(AnthropicMessage {
                    role: "user".into(),
                    content: AnthropicMessageContent::Blocks(tool_results),
                });
            }
        }
    }

    if let Some(cc) = cache_control {
        if let Some(last) = params.last_mut() {
            if last.role == "user" {
                attach_cache_control_to_last_block(last, cc);
            }
        }
    }

    params
}

fn convert_tool_result(msg: &ToolResultMessage) -> AnthropicContentBlock {
    AnthropicContentBlock::ToolResult {
        tool_use_id: msg.tool_call_id.clone(),
        content: Some(convert_content_blocks(&msg.content)),
        is_error: msg.is_error,
    }
}

/// 工具结果内容转换：纯文本折叠成单个字符串；含图片时转为文本+图片块。
fn convert_content_blocks(content: &[Content]) -> ToolResultContent {
    let has_images = content.iter().any(|c| matches!(c, Content::Image(_)));
    if !has_images {
        let text: String = content
            .iter()
            .filter_map(|c| match c {
                Content::Text(t) => Some(t.text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n");
        return ToolResultContent::Text(text);
    }
    let mut blocks: Vec<AnthropicToolResultBlock> = Vec::new();
    for block in content {
        match block {
            Content::Text(t) => blocks.push(AnthropicToolResultBlock::Text {
                text: t.text.clone(),
            }),
            Content::Image(img) => {
                blocks.push(AnthropicToolResultBlock::Image {
                    source: AnthropicImageSource {
                        kind: "base64".into(),
                        media_type: img.mime_type.clone(),
                        data: img.data.clone(),
                    },
                });
            }
            _ => {}
        }
    }
    ToolResultContent::Blocks(blocks)
}

fn image_block(img: &ImageContent) -> AnthropicContentBlock {
    AnthropicContentBlock::Image {
        source: AnthropicImageSource {
            kind: "base64".into(),
            media_type: img.mime_type.clone(),
            data: img.data.clone(),
        },
        cache_control: None,
    }
}

fn attach_cache_control_to_last_block(msg: &mut AnthropicMessage, cc: &CacheControlEphemeral) {
    match &mut msg.content {
        AnthropicMessageContent::Text(s) => {
            let text = std::mem::take(s);
            msg.content = AnthropicMessageContent::Blocks(vec![AnthropicContentBlock::Text {
                text,
                cache_control: Some(cc.clone()),
            }]);
        }
        AnthropicMessageContent::Blocks(blocks) => {
            if let Some(last) = blocks.last_mut() {
                set_cache_control_on_block(last, Some(cc.clone()));
            }
        }
    }
}

fn set_cache_control_on_block(block: &mut AnthropicContentBlock, cc: Option<CacheControlEphemeral>) {
    match block {
        AnthropicContentBlock::Text { cache_control, .. }
        | AnthropicContentBlock::Image { cache_control, .. }
        | AnthropicContentBlock::ToolUse { cache_control, .. } => {
            *cache_control = cc;
        }
        _ => {}
    }
}

// ----------------------------------------------------------------------------
// 思考配置
// ----------------------------------------------------------------------------

/// 各档默认思考预算（token）。
pub fn default_thinking_budgets() -> crate::llm::types::ThinkingBudgets {
    crate::llm::types::ThinkingBudgets {
        minimal: Some(1024),
        low: Some(2048),
        medium: Some(8192),
        high: Some(16384),
    }
}

/// 某一推理级别对应的思考预算，自定义预算优先。
pub fn thinking_budget_for_level(
    level: ThinkingLevel,
    custom_budgets: Option<&crate::llm::types::ThinkingBudgets>,
) -> u64 {
    let defaults = default_thinking_budgets();
    let custom = custom_budgets.copied().unwrap_or_default();
    match level {
        ThinkingLevel::Off | ThinkingLevel::Provider(_) => None,
        ThinkingLevel::Minimal => custom.minimal.or(defaults.minimal),
        ThinkingLevel::Low => custom.low.or(defaults.low),
        ThinkingLevel::Medium => custom.medium.or(defaults.medium),
        ThinkingLevel::High | ThinkingLevel::Xhigh | ThinkingLevel::Max => {
            custom.high.or(defaults.high)
        }
    }
    .unwrap_or(0)
}

/// 模型的输出上限；未配置时取默认值，避免把必填字段发成 0。
fn model_max_tokens(model: &Model) -> u64 {
    if model.max_tokens > 0 {
        model.max_tokens
    } else {
        DEFAULT_MAX_TOKENS
    }
}

/// 在输出上限内放入思考预算，返回生效的 `max_tokens` 与 `budget_tokens`。
pub fn adjust_max_tokens_for_thinking(
    base_max_tokens: Option<u64>,
    model: &Model,
    reasoning_level: ThinkingLevel,
    custom_budgets: Option<&crate::llm::types::ThinkingBudgets>,
) -> (u64, u64) {
    let model_max_tokens = model_max_tokens(model);
    let thinking_budget = thinking_budget_for_level(reasoning_level, custom_budgets);
    let max_tokens = match base_max_tokens {
        None => model_max_tokens,
        Some(base) => std::cmp::min(base + thinking_budget, model_max_tokens),
    };
    let final_budget = if max_tokens <= thinking_budget {
        std::cmp::max(0, max_tokens.saturating_sub(MIN_ANSWER_TOKENS))
    } else {
        thinking_budget
    };
    (max_tokens, final_budget)
}

/// 显式档位列表直接给出原生 effort，否则走旧映射。
fn adaptive_effort(model: &Model, level: ThinkingLevel) -> &str {
    if let Some(native) = model
        .supported_thinking_levels
        .as_ref()
        .and_then(|levels| levels.iter().find(|&&candidate| candidate == level))
    {
        return native.as_str();
    }
    map_thinking_level_to_effort(model, level)
}

/// 把平台推理级别映射到 Anthropic 自适应思考的 effort 字符串。
pub fn map_thinking_level_to_effort(model: &Model, level: ThinkingLevel) -> &'static str {
    if let Some(map) = &model.thinking_level_map {
        if let Some(Some(mapped)) = map.get(&level) {
            return match mapped.as_str() {
                "xhigh" => "xhigh",
                "max" => "max",
                "low" => "low",
                "medium" => "medium",
                "high" => "high",
                _ => "high",
            };
        }
    }
    match level {
        ThinkingLevel::Minimal | ThinkingLevel::Low => "low",
        ThinkingLevel::Medium => "medium",
        _ => "high",
    }
}

// ----------------------------------------------------------------------------
// 上下文 token 估算与上限钳制
// ----------------------------------------------------------------------------

/// 粗略估算上下文 token：文本按字符数除 4，图片按 4800 字符计。
pub fn estimate_context_tokens(messages: &[Message], system_prompt: Option<&str>) -> u64 {
    let mut chars: u64 = 0;
    if let Some(s) = system_prompt {
        chars += s.chars().count() as u64;
    }
    for msg in messages {
        match msg {
            Message::User(u) => match &u.content {
                crate::llm::types::UserContent::Text(s) => chars += s.chars().count() as u64,
                crate::llm::types::UserContent::Blocks(blocks) => {
                    for b in blocks {
                        match b {
                            Content::Text(t) => chars += t.text.chars().count() as u64,
                            Content::Image(_) => chars += 4800,
                            _ => {}
                        }
                    }
                }
            },
            Message::Assistant(a) => {
                for b in &a.content {
                    match b {
                        Content::Text(t) => chars += t.text.chars().count() as u64,
                        Content::Thinking(t) => chars += t.thinking.chars().count() as u64,
                        Content::Image(_) => chars += 4800,
                        _ => {}
                    }
                }
            }
            Message::ToolResult(tr) => {
                for b in &tr.content {
                    match b {
                        Content::Text(t) => chars += t.text.chars().count() as u64,
                        Content::Image(_) => chars += 4800,
                        _ => {}
                    }
                }
            }
        }
    }
    chars.div_ceil(4)
}

fn clamp_max_tokens_to_context_with_tokens(model: &Model, tokens: u64, max_tokens: u64) -> u64 {
    const CONTEXT_SAFETY_TOKENS: u64 = 4096;
    const MIN_MAX_TOKENS: u64 = 1;
    let available = model
        .context_window
        .saturating_sub(tokens)
        .saturating_sub(CONTEXT_SAFETY_TOKENS);
    std::cmp::min(max_tokens, std::cmp::max(MIN_MAX_TOKENS, available))
}

fn clamp_max_tokens_to_context_with_estimate(
    model: &Model,
    tokens: Option<u64>,
    max_tokens: u64,
) -> u64 {
    const MIN_MAX_TOKENS: u64 = 1;
    if model.context_window == 0 {
        return std::cmp::max(MIN_MAX_TOKENS, max_tokens);
    }
    clamp_max_tokens_to_context_with_tokens(model, tokens.unwrap_or_default(), max_tokens)
}

/// 按上下文窗口钳制输出上限，减去安全余量。
pub fn clamp_max_tokens_to_context(
    model: &Model,
    messages: &[Message],
    system_prompt: Option<&str>,
    max_tokens: u64,
) -> u64 {
    if model.context_window == 0 {
        return std::cmp::max(1, max_tokens);
    }
    let tokens = estimate_context_tokens(messages, system_prompt);
    clamp_max_tokens_to_context_with_tokens(model, tokens, max_tokens)
}

// ----------------------------------------------------------------------------
// 请求构型
// ----------------------------------------------------------------------------

/// 读取模型的 Anthropic 兼容开关，未配置时取文档默认值。
pub fn get_anthropic_compat(model: &Model) -> AnthropicMessagesCompat {
    model
        .compat
        .as_ref()
        .and_then(|c| match c {
            StreamingProtocolCompat::AnthropicMessages(a) => Some(a.clone()),
            _ => None,
        })
        .unwrap_or_default()
}

/// 模型的 `thinking_level_map` 是否把 `Off` 显式映射为 `null`（表示不支持关闭）。
fn off_mapped_to_null(model: &Model) -> bool {
    matches!(
        model
            .thinking_level_map
            .as_ref()
            .and_then(|m| m.get(&ThinkingLevel::Off)),
        Some(None)
    )
}

/// 构型完成的请求参数。
pub struct BuiltParams {
    pub request: AnthropicRequest,
    pub cache_control: CacheControlOption,
    /// 合并后的 `anthropic-beta` 值，无 beta 时为 `None`。
    pub beta_header: Option<String>,
}

/// 从上下文构造完整 Anthropic 请求体、缓存块与 beta 头。
pub fn build_params(model: &Model, ctx: &Context, opts: &SimpleStreamOptions) -> BuiltParams {
    let compat = get_anthropic_compat(model);
    let cache_control_opt = get_cache_control(model, opts.cache_retention);
    let cache_ref = cache_control_opt.cache_control.as_ref();

    let transformed = transform_messages(&ctx.messages, model);
    let messages = convert_messages(&transformed, cache_ref, compat.empty_signature());

    let base_max_tokens = opts
        .max_tokens
        .filter(|value| *value > 0)
        .unwrap_or_else(|| model_max_tokens(model));
    let context_tokens = (model.context_window != 0)
        .then(|| estimate_context_tokens(&ctx.messages, ctx.system_prompt.as_deref()));
    let mut max_tokens =
        clamp_max_tokens_to_context_with_estimate(model, context_tokens, base_max_tokens);

    // 思考配置。
    let level = opts
        .reasoning
        .map(|level| crate::llm::providers::request_reasoning_level(model, level));
    let mut thinking: Option<AnthropicThinking> = None;
    let mut output_config: Option<Value> = None;

    if model.reasoning {
        if let Some(level) = level.filter(|&level| level != ThinkingLevel::Off) {
            let display = "summarized".to_string();
            if compat.adaptive_thinking() {
                thinking = Some(AnthropicThinking::Adaptive { display });
                output_config = Some(json!({ "effort": adaptive_effort(model, level) }));
            } else {
                let (adjusted_max, budget) = adjust_max_tokens_for_thinking(
                    opts.max_tokens,
                    model,
                    level,
                    opts.thinking_budgets.as_ref(),
                );
                max_tokens =
                    clamp_max_tokens_to_context_with_estimate(model, context_tokens, adjusted_max);
                let budget = std::cmp::min(budget, max_tokens.saturating_sub(MIN_ANSWER_TOKENS));
                if budget > 0 {
                    thinking = Some(AnthropicThinking::Enabled {
                        budget_tokens: budget,
                        display,
                    });
                }
            }
        } else if level == Some(ThinkingLevel::Off)
            && (model.supported_thinking_levels.is_some() || !off_mapped_to_null(model))
        {
            thinking = Some(AnthropicThinking::Disabled);
        }
    }
    let thinking_enabled = matches!(
        thinking,
        Some(AnthropicThinking::Adaptive { .. } | AnthropicThinking::Enabled { .. })
    );

    let system: Option<Vec<AnthropicSystemBlock>> = ctx.system_prompt.as_ref().map(|sp| {
        vec![AnthropicSystemBlock {
            kind: "text".into(),
            text: sp.clone(),
            cache_control: cache_ref.cloned(),
        }]
    });

    // 思考开启时 Anthropic 拒绝 temperature。
    let temperature = if !thinking_enabled && compat.temperature() && opts.temperature.is_some() {
        opts.temperature
    } else {
        None
    };

    let tools: Option<Vec<AnthropicTool>> = if !ctx.tools.is_empty() {
        Some(convert_tools(
            &ctx.tools,
            compat.eager_tool_input_streaming(),
            compat.strict_tools(),
            compat.cache_control_on_tools(),
            cache_ref,
        ))
    } else {
        None
    };

    let metadata = opts
        .metadata
        .as_ref()
        .and_then(|m| m.get("user_id"))
        .map(|v| AnthropicMetadata {
            user_id: v.clone(),
        });

    let use_fine_grained_tool_streaming_beta =
        !ctx.tools.is_empty() && !compat.eager_tool_input_streaming();
    let needs_interleaved_beta = thinking_enabled && !compat.adaptive_thinking();
    let beta_header =
        build_beta_header(use_fine_grained_tool_streaming_beta, needs_interleaved_beta);

    let request = AnthropicRequest {
        model: model.id.clone(),
        messages,
        max_tokens,
        stream: true,
        system,
        temperature,
        tools,
        thinking,
        output_config,
        metadata,
    };

    BuiltParams {
        request,
        cache_control: cache_control_opt,
        beta_header,
    }
}

fn build_beta_header(fine_grained: bool, interleaved: bool) -> Option<String> {
    let mut betas: Vec<&str> = Vec::new();
    if fine_grained {
        betas.push(FINE_GRAINED_TOOL_STREAMING_BETA);
    }
    if interleaved {
        betas.push(INTERLEAVED_THINKING_BETA);
    }
    if betas.is_empty() {
        None
    } else {
        Some(betas.join(","))
    }
}

pub use crate::llm::types::Context;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm::model::StreamingProtocolCompat;
    use crate::llm::types::{Api, UserMessage};
    use serde_json::json;

    fn model_with_compat(compat: AnthropicMessagesCompat) -> Model {
        let mut m = Model::new(
            "claude-haiku-4-5",
            "Claude Haiku 4.5",
            Api::AnthropicMessages,
            "anthropic",
            "https://api.anthropic.com",
        );
        m.input = vec![InputModality::Text, InputModality::Image];
        m.context_window = 200_000;
        m.max_tokens = 8_192;
        m.compat = Some(StreamingProtocolCompat::AnthropicMessages(compat));
        m
    }

    fn user_ctx(_model: &Model) -> Context {
        Context {
            system_prompt: None,
            messages: vec![Message::User(UserMessage::new("hi", 0))],
            tools: Vec::new(),
        }
    }

    #[test]
    fn missing_model_max_tokens_falls_back_to_default() {
        let mut model = model_with_compat(AnthropicMessagesCompat::default());
        model.max_tokens = 0;
        let built = build_params(&model, &user_ctx(&model), &SimpleStreamOptions::default());
        assert_eq!(built.request.max_tokens, DEFAULT_MAX_TOKENS);
        assert!(built.request.max_tokens > 0);

        let mut thinking = model.clone();
        thinking.reasoning = true;
        let opts = SimpleStreamOptions {
            reasoning: Some(ThinkingLevel::High),
            ..Default::default()
        };
        let built = build_params(&thinking, &user_ctx(&thinking), &opts);
        assert_eq!(built.request.max_tokens, DEFAULT_MAX_TOKENS);
        assert!(matches!(
            built.request.thinking,
            Some(AnthropicThinking::Enabled { budget_tokens, .. }) if budget_tokens > 0
        ));
    }

    #[test]
    fn explicit_max_tokens_zero_is_ignored() {
        let mut model = model_with_compat(AnthropicMessagesCompat::default());
        model.max_tokens = 4096;
        let opts = SimpleStreamOptions {
            max_tokens: Some(0),
            ..Default::default()
        };
        let built = build_params(&model, &user_ctx(&model), &opts);
        assert_eq!(built.request.max_tokens, 4096);
    }

    #[test]
    fn thinking_enables_interleaved_beta_and_drops_temperature() {
        let mut model = model_with_compat(AnthropicMessagesCompat::default());
        model.reasoning = true;
        let opts = SimpleStreamOptions {
            reasoning: Some(ThinkingLevel::High),
            temperature: Some(0.5),
            ..Default::default()
        };
        let built = build_params(&model, &user_ctx(&model), &opts);
        assert_eq!(
            built.beta_header.as_deref(),
            Some("interleaved-thinking-2025-05-14")
        );
        assert!(built.request.thinking.is_some());
        assert_eq!(built.request.temperature, None);
    }

    #[test]
    fn adaptive_thinking_uses_output_config_and_omits_budget() {
        let mut model = model_with_compat(AnthropicMessagesCompat {
            force_adaptive_thinking: Some(true),
            ..Default::default()
        });
        model.reasoning = true;
        let opts = SimpleStreamOptions {
            reasoning: Some(ThinkingLevel::Medium),
            temperature: Some(0.5),
            ..Default::default()
        };
        let built = build_params(&model, &user_ctx(&model), &opts);
        assert!(built.beta_header.is_none());
        assert_eq!(
            built.request.thinking.as_ref().map(|t| serde_json::to_value(t).unwrap()["type"].clone()),
            Some(json!("adaptive"))
        );
        assert!(built.request.output_config.is_some());
        assert!(built.request.temperature.is_none());
    }

    #[test]
    fn cache_control_breakpoints_follow_retention() {
        let model = model_with_compat(AnthropicMessagesCompat::default());
        let ctx = Context {
            system_prompt: Some("sys".into()),
            messages: vec![Message::User(UserMessage::new("hi", 0))],
            tools: vec![Tool {
                name: "t".into(),
                description: "d".into(),
                parameters: crate::llm::types::Schema::new(json!({"type":"object","properties":{}})),
            }],
        };
        for (retention, expected_ttl) in [
            (crate::llm::provider::CacheRetention::None, None),
            (crate::llm::provider::CacheRetention::Short, None),
            (crate::llm::provider::CacheRetention::Long, Some("1h")),
        ] {
            let opts = SimpleStreamOptions {
                cache_retention: retention,
                ..Default::default()
            };
            let built = build_params(&model, &ctx, &opts);
            let value = serde_json::to_value(&built.request).unwrap();
            let has_cc = value["system"][0].get("cache_control").is_some();
            assert_eq!(has_cc, !matches!(retention, crate::llm::provider::CacheRetention::None));
            let tool_cc = value["tools"][0].get("cache_control");
            assert_eq!(tool_cc.is_some(), !matches!(retention, crate::llm::provider::CacheRetention::None));
            if let Some(ttl) = expected_ttl {
                assert_eq!(value["system"][0]["cache_control"]["ttl"], json!(ttl));
            }
            assert_eq!(
                value["messages"][0]["content"][0]
                    .get("cache_control")
                    .is_some(),
                !matches!(retention, crate::llm::provider::CacheRetention::None)
            );
        }
    }

    #[test]
    fn transform_drops_error_turns_and_synthesizes_orphan_tool_results() {
        let model = model_with_compat(AnthropicMessagesCompat::default());
        let mut assistant = AssistantMessage::empty(model.api.clone(), &model.provider, &model.id, 0);
        assistant.stop_reason = crate::llm::types::StopReason::ToolUse;
        assistant.content = vec![Content::tool_call("call|needs-normalizing", "echo", json!({}))];
        let messages = vec![
            Message::User(UserMessage::new("hi", 0)),
            Message::Assistant(Box::new(assistant)),
        ];
        let transformed = transform_messages(&messages, &model);
        assert!(transformed.iter().any(|m| matches!(m, Message::ToolResult(_))));
        let mut errored = AssistantMessage::empty(model.api.clone(), &model.provider, &model.id, 0);
        errored.stop_reason = crate::llm::types::StopReason::Error;
        let transformed = transform_messages(
            &[Message::User(UserMessage::new("x", 0)), Message::Assistant(Box::new(errored))],
            &model,
        );
        assert_eq!(transformed.len(), 1);
    }

    #[test]
    fn thinking_signature_replay_same_model_and_downgrade_cross_model() {
        let model = model_with_compat(AnthropicMessagesCompat::default());
        let mut same = AssistantMessage::empty(model.api.clone(), &model.provider, &model.id, 0);
        let mut thinking = Content::thinking("plan");
        if let Content::Thinking(t) = &mut thinking {
            t.thinking_signature = Some("sig".into());
        }
        same.content = vec![thinking];
        let mixed = transform_messages(&[Message::Assistant(Box::new(same))], &model);
        let Message::Assistant(assistant) = &mixed[0] else { panic!() };
        assert!(matches!(&assistant.content[0], Content::Thinking(t) if t.thinking_signature.as_deref() == Some("sig")));

        let mut foreign = AssistantMessage::empty(Api::OpenaiCompletions, "other", "other", 0);
        let mut t = Content::thinking("plan");
        if let Content::Thinking(x) = &mut t {
            x.thinking_signature = Some("sig".into());
        }
        foreign.content = vec![t];
        let mixed = transform_messages(&[Message::Assistant(Box::new(foreign))], &model);
        let Message::Assistant(assistant) = &mixed[0] else { panic!() };
        assert!(matches!(&assistant.content[0], Content::Text(t) if t.text == "plan"));
    }

    #[test]
    fn tool_result_with_image_encodes_blocks_and_text_only_collapses() {
        let image = Content::Image(ImageContent {
            kind: Default::default(),
            data: "AA==".into(),
            mime_type: "image/png".into(),
        });
        assert!(matches!(
            convert_content_blocks(&[Content::text("a"), image.clone()]),
            ToolResultContent::Blocks(_)
        ));
        assert!(matches!(
            convert_content_blocks(&[Content::text("a"), Content::text("b")]),
            ToolResultContent::Text(s) if s == "a\nb"
        ));
    }
}
