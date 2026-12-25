//! Tool results, hook payloads, context and state shared by the engine.

use std::collections::HashSet;
use std::sync::Arc;

use crate::llm::types::{AssistantMessage, ImageContent, TextContent, ToolCall, Usage};
use crate::llm::{ThinkingLevel, ToolResultMessage};

use super::message::AgentMessage;
use super::tool::AgentTool;

/// How a batch of tool calls from one assistant message is executed.
///
/// `Sequential` prepares, executes and finalizes each call before the next starts. `Parallel`
/// prepares calls in order and lets them run concurrently; `ToolExecutionEnd` fires in
/// completion order while tool-result messages settle in assistant source order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ToolExecutionMode {
    Sequential,
    #[default]
    Parallel,
}

/// How many queued steering messages are injected at one drain point.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum QueueMode {
    All,
    #[default]
    OneAtATime,
}

/// Result content returned from a tool.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(untagged)]
pub enum TextContentOrImage {
    Text(TextContent),
    Image(ImageContent),
}

impl TextContentOrImage {
    pub fn text(text: impl Into<String>) -> Self {
        Self::Text(TextContent {
            kind: crate::llm::types::TextContentType,
            text: text.into(),
            text_signature: None,
        })
    }
}

/// Result returned from a tool `execute`.
///
/// `content` goes back to the model, `details` are structured log/UI payload, `usage` is
/// optionally reported, and `terminate` hints the batch should stop.
#[derive(Debug, Clone, Default, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentToolResult {
    pub content: Vec<TextContentOrImage>,
    pub details: serde_json::Value,
    pub usage: Option<Usage>,
    pub terminate: bool,
}

impl AgentToolResult {
    /// A single text block with empty details.
    pub fn text(message: impl Into<String>) -> Self {
        Self {
            content: vec![TextContentOrImage::text(message)],
            ..Self::default()
        }
    }

    /// Content carrying an error text block. The error flag lives on the `ToolResultMessage`.
    pub fn error_text(message: impl Into<String>) -> Self {
        Self::text(message)
    }

    pub fn into_content(self) -> Vec<crate::llm::types::Content> {
        self.content
            .into_iter()
            .map(|item| match item {
                TextContentOrImage::Text(text) => crate::llm::types::Content::Text(text),
                TextContentOrImage::Image(image) => crate::llm::types::Content::Image(image),
            })
            .collect()
    }
}

impl From<AgentToolResult> for Result<AgentToolResult, super::error::AgentError> {
    fn from(result: AgentToolResult) -> Self {
        Ok(result)
    }
}

/// Partial result pushed through a tool's `on_update` callback during execution.
pub type ToolResultPartial = AgentToolResult;

/// Result of a `before_tool_call` hook. `block` prevents execution; `terminate` participates
/// in the batch early-termination rule, where every result must set it. `args` replaces the
/// validated arguments without re-validation.
#[derive(Debug, Clone, Default)]
pub struct BeforeToolCallResult {
    pub block: bool,
    pub reason: Option<String>,
    pub terminate: bool,
    pub args: Option<serde_json::Value>,
}

/// Field-by-field override returned from `after_tool_call`; omitted fields keep their value.
#[derive(Debug, Clone, Default)]
pub struct AfterToolCallResult {
    pub content: Option<Vec<TextContentOrImage>>,
    pub details: Option<serde_json::Value>,
    pub is_error: Option<bool>,
    pub usage: Option<Usage>,
    pub terminate: Option<bool>,
}

/// Context passed to `before_tool_call`.
pub struct BeforeToolCallContext<'a> {
    pub assistant_message: &'a AssistantMessage,
    pub tool_call: &'a ToolCall,
    pub args: &'a serde_json::Value,
    pub context: &'a AgentContext,
}

/// Context passed to `after_tool_call`.
pub struct AfterToolCallContext<'a> {
    pub assistant_message: &'a AssistantMessage,
    pub tool_call: &'a ToolCall,
    pub args: &'a serde_json::Value,
    pub result: &'a AgentToolResult,
    pub is_error: bool,
    pub context: &'a AgentContext,
}

/// Context snapshot handed to the low-level loop.
#[derive(Clone, Default)]
pub struct AgentContext {
    pub system_prompt: String,
    pub messages: Vec<AgentMessage>,
    pub tools: Vec<Arc<dyn AgentTool>>,
}

impl std::fmt::Debug for AgentContext {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AgentContext")
            .field("system_prompt", &self.system_prompt)
            .field("messages", &self.messages)
            .field(
                "tools",
                &self
                    .tools
                    .iter()
                    .map(|tool| tool.schema().name.as_str())
                    .collect::<Vec<_>>(),
            )
            .finish()
    }
}

impl AgentContext {
    pub fn new(messages: Vec<AgentMessage>) -> Self {
        Self {
            system_prompt: String::new(),
            messages,
            tools: Vec::new(),
        }
    }
}

/// Public agent state snapshot.
#[derive(Clone)]
pub struct AgentState {
    pub system_prompt: String,
    pub model: crate::llm::Model,
    pub thinking_level: ThinkingLevel,
    pub tools: Vec<Arc<dyn AgentTool>>,
    pub messages: Vec<AgentMessage>,
    pub is_streaming: bool,
    /// The in-flight assistant message shared through `Arc` so a per-delta update does not
    /// deep-clone the growing message.
    pub streaming_message: Option<Arc<AssistantMessage>>,
    pub pending_tool_calls: HashSet<String>,
    pub error_message: Option<String>,
}

impl std::fmt::Debug for AgentState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AgentState")
            .field("system_prompt", &self.system_prompt)
            .field("model", &self.model)
            .field("thinking_level", &self.thinking_level)
            .field(
                "tools",
                &self
                    .tools
                    .iter()
                    .map(|tool| tool.schema().name.as_str())
                    .collect::<Vec<_>>(),
            )
            .field("messages", &self.messages)
            .field("is_streaming", &self.is_streaming)
            .field("streaming_message", &self.streaming_message)
            .field("pending_tool_calls", &self.pending_tool_calls)
            .field("error_message", &self.error_message)
            .finish()
    }
}

impl Default for AgentState {
    fn default() -> Self {
        Self {
            system_prompt: String::new(),
            model: default_model(),
            thinking_level: ThinkingLevel::Off,
            tools: Vec::new(),
            messages: Vec::new(),
            is_streaming: false,
            streaming_message: None,
            pending_tool_calls: HashSet::new(),
            error_message: None,
        }
    }
}

/// Placeholder model used when none is configured.
pub(crate) fn default_model() -> crate::llm::Model {
    crate::llm::Model::new(
        "unknown",
        "unknown",
        crate::llm::types::Api::Other("unknown".into()),
        "unknown",
        "",
    )
}

/// Tool-result message built from a finalized tool result.
pub(crate) fn tool_result_message(
    tool_call: &ToolCall,
    result: &AgentToolResult,
    is_error: bool,
) -> ToolResultMessage {
    ToolResultMessage {
        role: crate::llm::types::ToolResultRole,
        tool_call_id: tool_call.id.clone(),
        tool_name: tool_call.name.clone(),
        content: result.clone().into_content(),
        details: Some(result.details.clone()),
        usage: result.usage.clone(),
        is_error,
        timestamp: crate::util::now_ms(),
    }
}
