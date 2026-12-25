//! Hooks and configuration consumed by the turn loop.

use std::sync::Arc;
use std::time::Duration;

use futures::future::BoxFuture;
use crate::llm::provider::{CacheRetention, SimpleStreamOptions};
use crate::llm::types::{Message, ThinkingLevel};
use crate::llm::Model;
use tokio_util::sync::CancellationToken;

use super::message::AgentMessage;
use super::types::{
    AfterToolCallContext, AfterToolCallResult, BeforeToolCallContext, BeforeToolCallResult,
    ToolExecutionMode,
};

/// `(messages) -> Message[]`: the LLM-boundary converter. Must not panic.
pub type ConvertToLlm =
    Arc<dyn Fn(Vec<AgentMessage>) -> BoxFuture<'static, Vec<Message>> + Send + Sync>;

/// `() -> AgentMessage[]`: messages injected mid-run after a tool batch.
pub type GetSteeringMessages = Arc<dyn Fn() -> BoxFuture<'static, Vec<AgentMessage>> + Send + Sync>;

/// `(context) -> Option<BeforeToolCallResult>`: can rewrite or block a tool call before it runs.
pub type BeforeToolCall = Arc<
    dyn Fn(
            BeforeToolCallContext<'_>,
            CancellationToken,
        ) -> BoxFuture<'static, Option<BeforeToolCallResult>>
        + Send
        + Sync,
>;

/// `(context) -> Option<AfterToolCallResult>`: overrides fields of an executed result.
pub type AfterToolCall = Arc<
    dyn Fn(
            AfterToolCallContext<'_>,
            CancellationToken,
        ) -> BoxFuture<'static, Option<AfterToolCallResult>>
        + Send
        + Sync,
>;

/// The config bundle handed to [`super::loop_runner::run_agent_loop`].
#[derive(Clone)]
pub struct AgentLoopConfig {
    pub model: Model,
    /// Required: projects the transcript to provider messages.
    pub convert_to_llm: ConvertToLlm,
    pub get_steering_messages: Option<GetSteeringMessages>,
    pub before_tool_call: Option<BeforeToolCall>,
    pub after_tool_call: Option<AfterToolCall>,
    /// Per-batch execution mode. Default `Parallel`.
    pub tool_execution: ToolExecutionMode,
    pub thinking_level: ThinkingLevel,
    pub api_key: Option<String>,
    pub timeout: Option<Duration>,
    pub stream_idle_timeout: Option<Duration>,
    pub max_retries: Option<u32>,
    pub max_retry_delay: Option<Duration>,
    pub cache_retention: CacheRetention,
    pub session_id: Option<String>,
    /// Cancellation token for the whole run. The loop clones a child per tool.
    pub signal: CancellationToken,
}

impl std::fmt::Debug for AgentLoopConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AgentLoopConfig")
            .field("model", &self.model)
            .field("tool_execution", &self.tool_execution)
            .field("thinking_level", &self.thinking_level)
            .field("cache_retention", &self.cache_retention)
            .field("session_id", &self.session_id)
            .field(
                "get_steering_messages",
                &self.get_steering_messages.is_some(),
            )
            .field("before_tool_call", &self.before_tool_call.is_some())
            .field("after_tool_call", &self.after_tool_call.is_some())
            .finish()
    }
}

impl AgentLoopConfig {
    /// Builds the per-request stream options from this config.
    pub fn to_stream_options(&self, api_key: Option<String>) -> SimpleStreamOptions {
        let mut options = SimpleStreamOptions {
            api_key,
            timeout: self.timeout,
            stream_idle_timeout: self.stream_idle_timeout,
            max_retries: self.max_retries,
            max_retry_delay: self.max_retry_delay,
            headers: None,
            metadata: None,
            cache_retention: self.cache_retention,
            session_id: self.session_id.clone(),
            signal: self.signal.clone(),
            ..SimpleStreamOptions::default()
        };
        match self.thinking_level {
            ThinkingLevel::Off => options.reasoning = None,
            other => options.reasoning = Some(other),
        }
        options
    }
}

/// The default `convert_to_llm`: keeps `user`/`assistant`/`toolResult` messages and drops custom.
pub fn default_convert_to_llm(messages: Vec<AgentMessage>) -> Vec<Message> {
    let mut converted = Vec::with_capacity(messages.len());
    for message in messages {
        match message {
            AgentMessage::User(user) => converted.push(Message::User(user)),
            AgentMessage::Assistant(assistant) => converted.push(Message::Assistant(assistant)),
            AgentMessage::ToolResult(tool_result) => {
                converted.push(Message::ToolResult(tool_result))
            }
            AgentMessage::Custom(_) => {}
        }
    }
    converted
}

/// Wraps [`default_convert_to_llm`] in the async converter shape.
pub fn default_convert_to_llm_fn() -> ConvertToLlm {
    Arc::new(|messages: Vec<AgentMessage>| {
        let converted = default_convert_to_llm(messages);
        Box::pin(async move { converted })
    })
}
