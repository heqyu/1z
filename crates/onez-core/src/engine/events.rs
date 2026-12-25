//! Lifecycle events emitted by the agent loop and the sinks they are delivered to.

use std::sync::{Arc, Mutex};

use futures::future::BoxFuture;
use crate::llm::types::{AssistantMessage, ToolResultMessage};

use super::message::AgentMessage;
use super::types::AgentToolResult;

/// An event emitted by the agent loop.
///
/// `MessageUpdate` carries the streaming partial shared through `Arc` because it fires once per
/// delta; every other message payload is owned so broadcast subscribers get independent copies.
#[derive(Debug, Clone)]
pub enum AgentEvent {
    /// Emitted once at the start of a run, before the first `TurnStart`.
    AgentStart,
    /// Emitted once at the end of a run; carries the new messages produced.
    AgentEnd { messages: Vec<AgentMessage> },
    /// Emitted after a retryable provider failure, before the backoff wait.
    RetryScheduled {
        /// One-based retry number (the initial request is not counted).
        attempt: u32,
        /// Maximum number of retries allowed for this request.
        max_retries: u32,
        /// Backoff duration before the next provider request.
        delay_ms: u64,
        /// Diagnostic from the failed provider request.
        error: String,
    },
    /// Emitted at the start of each turn (one assistant response plus its tool calls).
    TurnStart,
    /// Emitted after a turn's assistant message and tool results settle. `tool_results` is in
    /// source order.
    TurnEnd {
        message: AgentMessage,
        tool_results: Vec<ToolResultMessage>,
    },
    /// Emitted when any message is appended to the transcript.
    MessageStart { message: AgentMessage },
    /// Emitted for assistant messages on each streaming update, carrying a shared snapshot of
    /// the partial message.
    MessageUpdate { message: Arc<AssistantMessage> },
    /// Emitted when a message finishes (the complement of `MessageStart`).
    MessageEnd { message: AgentMessage },
    /// Emitted before a tool call starts executing.
    ToolExecutionStart {
        tool_call_id: String,
        tool_name: String,
        args: serde_json::Value,
    },
    /// Emitted on a partial tool result pushed through `on_update`.
    ToolExecutionUpdate {
        tool_call_id: String,
        tool_name: String,
        args: serde_json::Value,
        partial_result: Arc<AgentToolResult>,
    },
    /// Emitted when a tool call finishes. `is_error` marks the error path.
    ToolExecutionEnd {
        tool_call_id: String,
        tool_name: String,
        result: AgentToolResult,
        is_error: bool,
    },
}

impl AgentEvent {
    /// Stable wire tag of this event.
    pub fn type_tag(&self) -> &'static str {
        match self {
            AgentEvent::AgentStart => "agent_start",
            AgentEvent::AgentEnd { .. } => "agent_end",
            AgentEvent::RetryScheduled { .. } => "retry_scheduled",
            AgentEvent::TurnStart => "turn_start",
            AgentEvent::TurnEnd { .. } => "turn_end",
            AgentEvent::MessageStart { .. } => "message_start",
            AgentEvent::MessageUpdate { .. } => "message_update",
            AgentEvent::MessageEnd { .. } => "message_end",
            AgentEvent::ToolExecutionStart { .. } => "tool_execution_start",
            AgentEvent::ToolExecutionUpdate { .. } => "tool_execution_update",
            AgentEvent::ToolExecutionEnd { .. } => "tool_execution_end",
        }
    }

    /// True for the terminal `AgentEnd` event.
    pub fn is_terminal(&self) -> bool {
        matches!(self, AgentEvent::AgentEnd { .. })
    }
}

/// Sink the loop pushes events into.
///
/// `emit` is awaited in event order by the loop. `try_emit` is the synchronous non-blocking
/// surface used by tool `on_update` callbacks, which cannot await; it must never block or panic.
pub trait AgentEmitter: Send + Sync {
    fn emit(&self, event: AgentEvent) -> BoxFuture<'static, ()>;

    fn try_emit(&self, _event: AgentEvent) {}
}

/// Emitter fanning out to `broadcast::Sender<AgentEvent>` subscribers.
pub struct BroadcastEmitter {
    tx: tokio::sync::broadcast::Sender<AgentEvent>,
}

impl BroadcastEmitter {
    /// Creates a broadcast emitter and its first subscriber.
    pub fn new(buffer: usize) -> (Self, tokio::sync::broadcast::Receiver<AgentEvent>) {
        let (tx, rx) = tokio::sync::broadcast::channel(buffer);
        (Self { tx }, rx)
    }

    /// Wraps an existing broadcast sender (for example one shared with [`Shutdown`]).
    pub fn from_sender(tx: tokio::sync::broadcast::Sender<AgentEvent>) -> Self {
        Self { tx }
    }

    pub fn subscribe(&self) -> tokio::sync::broadcast::Receiver<AgentEvent> {
        self.tx.subscribe()
    }
}

impl AgentEmitter for BroadcastEmitter {
    fn emit(&self, event: AgentEvent) -> BoxFuture<'static, ()> {
        let _ = self.tx.send(event);
        Box::pin(async {})
    }

    fn try_emit(&self, event: AgentEvent) {
        let _ = self.tx.send(event);
    }
}

/// Emitter collecting every event into a shared vector, for tests and sequence assertions.
pub struct CollectorEmitter {
    events: Arc<Mutex<Vec<AgentEvent>>>,
}

impl CollectorEmitter {
    pub fn new() -> (Self, Arc<Mutex<Vec<AgentEvent>>>) {
        let events = Arc::new(Mutex::new(Vec::new()));
        (
            Self {
                events: Arc::clone(&events),
            },
            events,
        )
    }
}

impl Default for CollectorEmitter {
    fn default() -> Self {
        let (emitter, _) = Self::new();
        emitter
    }
}

impl AgentEmitter for CollectorEmitter {
    fn emit(&self, event: AgentEvent) -> BoxFuture<'static, ()> {
        self.events
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(event);
        Box::pin(async {})
    }

    fn try_emit(&self, event: AgentEvent) {
        drop(self.emit(event));
    }
}
