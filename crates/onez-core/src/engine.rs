//! Provider-agnostic agent execution engine: messages, lifecycle events, tool dispatch and turn loop.

pub mod agent;
pub mod error;
pub mod events;
pub mod hooks;
pub mod loop_runner;
pub mod message;
pub mod queue;
pub mod stream;
pub mod tool;
pub mod types;

#[cfg(test)]
mod tests;

pub use agent::{Agent, AgentBuilder};
pub use error::AgentError;
pub use events::{AgentEmitter, AgentEvent, BroadcastEmitter, CollectorEmitter};
pub use hooks::{
    default_convert_to_llm, default_convert_to_llm_fn, AfterToolCall, AgentLoopConfig,
    BeforeToolCall, ConvertToLlm, GetSteeringMessages,
};
pub use loop_runner::{run_agent_loop, LoopOutcome};
pub use message::{AgentMessage, AgentMessageRole, CustomMessage};
pub use queue::PendingMessageQueue;
pub use stream::{async_stream_fn, AsyncStreamFn};
pub use tool::AgentTool;
pub use types::{
    AfterToolCallContext, AfterToolCallResult, AgentContext, AgentState, AgentToolResult,
    BeforeToolCallContext, BeforeToolCallResult, QueueMode, TextContentOrImage, ToolExecutionMode,
    ToolResultPartial,
};
