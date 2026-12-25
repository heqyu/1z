//! Stateful `Agent` facade: transcript state, event broadcast, steering queue and run control.

use std::collections::HashSet;
use std::sync::{Arc, Mutex};

use crate::llm::types::{AssistantMessage, ThinkingLevel, UserContent, UserMessage};
use crate::llm::Model;
use tokio::sync::{broadcast, Notify};
use tokio_util::sync::CancellationToken;

use super::error::AgentError;
use super::events::{AgentEmitter, AgentEvent, BroadcastEmitter};
use super::hooks::{
    default_convert_to_llm_fn, AfterToolCall, AgentLoopConfig, BeforeToolCall, ConvertToLlm,
};
use super::loop_runner::run_agent_loop;
use super::message::AgentMessage;
use super::queue::PendingMessageQueue;
use super::stream::AsyncStreamFn;
use super::tool::AgentTool;
use super::types::{default_model, AgentContext, AgentState, QueueMode, ToolExecutionMode};

/// Capacity of the broadcast channel each `Agent` owns.
const EVENT_CHANNEL_CAPACITY: usize = 256;

struct MutableAgentState {
    system_prompt: String,
    model: Model,
    thinking_level: ThinkingLevel,
    tools: Vec<Arc<dyn AgentTool>>,
    messages: Vec<AgentMessage>,
    is_streaming: bool,
    streaming_message: Option<Arc<AssistantMessage>>,
    pending_tool_calls: HashSet<String>,
    error_message: Option<String>,
}

impl MutableAgentState {
    fn snapshot(&self) -> AgentState {
        AgentState {
            system_prompt: self.system_prompt.clone(),
            model: self.model.clone(),
            thinking_level: self.thinking_level,
            tools: self.tools.clone(),
            messages: self.messages.clone(),
            is_streaming: self.is_streaming,
            streaming_message: self.streaming_message.clone(),
            pending_tool_calls: self.pending_tool_calls.clone(),
            error_message: self.error_message.clone(),
        }
    }

    fn reduce(&mut self, event: &AgentEvent) {
        match event {
            AgentEvent::MessageStart { message } => {
                self.streaming_message = message
                    .as_assistant()
                    .map(|assistant| Arc::new(assistant.clone()));
            }
            AgentEvent::MessageUpdate { message } => {
                self.streaming_message = Some(Arc::clone(message));
            }
            AgentEvent::MessageEnd { message } => {
                self.streaming_message = None;
                self.messages.push(message.clone());
            }
            AgentEvent::ToolExecutionStart { tool_call_id, .. } => {
                self.pending_tool_calls.insert(tool_call_id.clone());
            }
            AgentEvent::ToolExecutionEnd { tool_call_id, .. } => {
                self.pending_tool_calls.remove(tool_call_id);
            }
            AgentEvent::TurnEnd { message, .. } => {
                if let Some(assistant) = message.as_assistant() {
                    if assistant.error_message.is_some() {
                        self.error_message = assistant.error_message.clone();
                    }
                }
            }
            AgentEvent::AgentEnd { .. } => {
                self.streaming_message = None;
            }
            _ => {}
        }
    }
}

/// Per-run handle: cancellation token and a completion signal.
struct ActiveRun {
    abort: CancellationToken,
    done: Arc<Notify>,
}

/// Emitter that folds each event into state before broadcasting it to subscribers.
struct StatefulEmitter {
    state: Arc<Mutex<MutableAgentState>>,
    broadcast: BroadcastEmitter,
}

impl AgentEmitter for StatefulEmitter {
    fn emit(&self, event: AgentEvent) -> futures::future::BoxFuture<'static, ()> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .reduce(&event);
        self.broadcast.try_emit(event);
        Box::pin(async {})
    }

    fn try_emit(&self, event: AgentEvent) {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .reduce(&event);
        self.broadcast.try_emit(event);
    }
}

type SharedQueue = Arc<Mutex<PendingMessageQueue>>;

struct Inner {
    state: Arc<Mutex<MutableAgentState>>,
    convert_to_llm: ConvertToLlm,
    stream_fn: AsyncStreamFn,
    steering_queue: SharedQueue,
    session_id: Option<String>,
    tool_execution: ToolExecutionMode,
    before_tool_call: Option<BeforeToolCall>,
    after_tool_call: Option<AfterToolCall>,
    event_tx: broadcast::Sender<AgentEvent>,
    active_run: Mutex<Option<ActiveRun>>,
}

/// A stateful agent. Cloning shares the same state and event channel.
#[derive(Clone)]
pub struct Agent {
    inner: Arc<Inner>,
}

/// Builder for [`Agent`].
pub struct AgentBuilder {
    model: Option<Model>,
    thinking_level: Option<ThinkingLevel>,
    system_prompt: String,
    tools: Vec<Arc<dyn AgentTool>>,
    messages: Vec<AgentMessage>,
    convert_to_llm: Option<ConvertToLlm>,
    stream_fn: Option<AsyncStreamFn>,
    before_tool_call: Option<BeforeToolCall>,
    after_tool_call: Option<AfterToolCall>,
    queue_mode: QueueMode,
    tool_execution: ToolExecutionMode,
    session_id: Option<String>,
}

impl Default for AgentBuilder {
    fn default() -> Self {
        Self::new()
    }
}

impl AgentBuilder {
    pub fn new() -> Self {
        Self {
            model: None,
            thinking_level: None,
            system_prompt: String::new(),
            tools: Vec::new(),
            messages: Vec::new(),
            convert_to_llm: None,
            stream_fn: None,
            before_tool_call: None,
            after_tool_call: None,
            queue_mode: QueueMode::default(),
            tool_execution: ToolExecutionMode::default(),
            session_id: None,
        }
    }

    pub fn model(mut self, model: Model) -> Self {
        self.model = Some(model);
        self
    }

    pub fn system_prompt(mut self, prompt: impl Into<String>) -> Self {
        self.system_prompt = prompt.into();
        self
    }

    pub fn thinking_level(mut self, level: ThinkingLevel) -> Self {
        self.thinking_level = Some(level);
        self
    }

    pub fn tools(mut self, tools: Vec<Arc<dyn AgentTool>>) -> Self {
        self.tools = tools;
        self
    }

    pub fn messages(mut self, messages: Vec<AgentMessage>) -> Self {
        self.messages = messages;
        self
    }

    /// Selects the borrowed asynchronous stream factory.
    pub fn async_stream_fn(mut self, stream_fn: AsyncStreamFn) -> Self {
        self.stream_fn = Some(stream_fn);
        self
    }

    pub fn before_tool_call(mut self, hook: BeforeToolCall) -> Self {
        self.before_tool_call = Some(hook);
        self
    }

    pub fn after_tool_call(mut self, hook: AfterToolCall) -> Self {
        self.after_tool_call = Some(hook);
        self
    }

    pub fn convert_to_llm(mut self, converter: ConvertToLlm) -> Self {
        self.convert_to_llm = Some(converter);
        self
    }

    pub fn queue_mode(mut self, mode: QueueMode) -> Self {
        self.queue_mode = mode;
        self
    }

    pub fn tool_execution(mut self, mode: ToolExecutionMode) -> Self {
        self.tool_execution = mode;
        self
    }

    pub fn session_id(mut self, id: impl Into<String>) -> Self {
        self.session_id = Some(id.into());
        self
    }

    /// Builds the `Agent`. Fails when no stream factory was supplied.
    pub fn build(self) -> Result<Agent, AgentError> {
        let Some(stream_fn) = self.stream_fn else {
            return Err(AgentError::State(
                "no stream factory configured for the agent".into(),
            ));
        };
        let state = MutableAgentState {
            system_prompt: self.system_prompt,
            model: self.model.unwrap_or_else(default_model),
            thinking_level: self.thinking_level.unwrap_or(ThinkingLevel::Off),
            tools: self.tools,
            messages: self.messages,
            is_streaming: false,
            streaming_message: None,
            pending_tool_calls: HashSet::new(),
            error_message: None,
        };
        let (event_tx, _) = broadcast::channel(EVENT_CHANNEL_CAPACITY);
        let inner = Inner {
            state: Arc::new(Mutex::new(state)),
            convert_to_llm: self
                .convert_to_llm
                .unwrap_or_else(default_convert_to_llm_fn),
            stream_fn,
            steering_queue: Arc::new(Mutex::new(PendingMessageQueue::new(self.queue_mode))),
            session_id: self.session_id,
            tool_execution: self.tool_execution,
            before_tool_call: self.before_tool_call,
            after_tool_call: self.after_tool_call,
            event_tx,
            active_run: Mutex::new(None),
        };
        Ok(Agent {
            inner: Arc::new(inner),
        })
    }
}

impl Agent {
    /// Subscribes to lifecycle events.
    pub fn subscribe(&self) -> broadcast::Receiver<AgentEvent> {
        self.inner.event_tx.subscribe()
    }

    /// Current agent state snapshot.
    pub fn state(&self) -> AgentState {
        self.inner
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .snapshot()
    }

    /// Queues a steering message, injected after the current turn's tool batch.
    pub fn steer(&self, message: AgentMessage) {
        self.inner
            .steering_queue
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .enqueue(message);
    }

    /// Aborts the current run, if one is active.
    pub fn abort(&self) {
        if let Some(run) = self
            .inner
            .active_run
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
        {
            run.abort.cancel();
        }
    }

    /// Resolves when the current run finishes, or immediately when idle.
    pub async fn wait_for_idle(&self) {
        let notify = self
            .inner
            .active_run
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .map(|run| Arc::clone(&run.done));
        if let Some(notify) = notify {
            notify.notified().await;
        }
    }

    /// Starts a new prompt from text.
    pub async fn prompt(&self, text: impl Into<String>) -> Result<(), AgentError> {
        let message = AgentMessage::User(UserMessage::new(
            UserContent::Text(text.into()),
            crate::util::now_ms(),
        ));
        self.prompt_messages(vec![message]).await
    }

    /// Starts a new prompt from a single message.
    pub async fn prompt_message(&self, message: AgentMessage) -> Result<(), AgentError> {
        self.prompt_messages(vec![message]).await
    }

    /// Starts a new prompt from a batch of messages.
    pub async fn prompt_messages(&self, messages: Vec<AgentMessage>) -> Result<(), AgentError> {
        self.start_active_run()?;
        let done = self.current_done();
        let outcome = self.run_prompt(messages).await;
        self.finish_run();
        if let Some(done) = done {
            done.notify_waiters();
        }
        outcome
    }

    /// Clears transcript, runtime state and the steering queue. Fails while a run is active.
    pub fn reset(&self) -> Result<(), AgentError> {
        let mut state = self
            .inner
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if self
            .inner
            .active_run
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_some()
        {
            return Err(AgentError::State(
                "Agent is already processing. Wait for completion before resetting.".into(),
            ));
        }
        state.messages.clear();
        state.is_streaming = false;
        state.streaming_message = None;
        state.pending_tool_calls.clear();
        state.error_message = None;
        drop(state);
        self.inner
            .steering_queue
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .try_drain();
        Ok(())
    }

    fn start_active_run(&self) -> Result<(), AgentError> {
        let mut guard = self
            .inner
            .active_run
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if guard.is_some() {
            return Err(AgentError::State(
                "Agent is already processing a prompt. Use steer() to queue messages, or wait for completion.".into(),
            ));
        }
        let abort = CancellationToken::new();
        let done = Arc::new(Notify::new());
        *guard = Some(ActiveRun {
            abort,
            done: Arc::clone(&done),
        });
        let mut state = self
            .inner
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.is_streaming = true;
        state.streaming_message = None;
        state.error_message = None;
        Ok(())
    }

    fn finish_run(&self) {
        {
            let mut state = self
                .inner
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state.is_streaming = false;
            state.streaming_message = None;
            state.pending_tool_calls.clear();
        }
        let mut guard = self
            .inner
            .active_run
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *guard = None;
    }

    fn current_done(&self) -> Option<Arc<Notify>> {
        self.inner
            .active_run
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .map(|run| Arc::clone(&run.done))
    }

    fn abort_token(&self) -> CancellationToken {
        self.inner
            .active_run
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .map(|run| run.abort.clone())
            .unwrap_or_default()
    }

    fn context_snapshot(&self) -> AgentContext {
        let state = self
            .inner
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        AgentContext {
            system_prompt: state.system_prompt.clone(),
            messages: state.messages.clone(),
            tools: state.tools.clone(),
        }
    }

    fn build_config(&self, signal: CancellationToken) -> AgentLoopConfig {
        let state = self
            .inner
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let steering = Arc::clone(&self.inner.steering_queue);
        AgentLoopConfig {
            model: state.model.clone(),
            convert_to_llm: Arc::clone(&self.inner.convert_to_llm),
            get_steering_messages: Some(Arc::new(move || {
                let queue = Arc::clone(&steering);
                Box::pin(async move {
                    queue
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .try_drain()
                })
            })),
            before_tool_call: self.inner.before_tool_call.clone(),
            after_tool_call: self.inner.after_tool_call.clone(),
            tool_execution: self.inner.tool_execution,
            thinking_level: state.thinking_level,
            api_key: None,
            timeout: None,
            stream_idle_timeout: None,
            max_retries: None,
            max_retry_delay: None,
            cache_retention: Default::default(),
            session_id: self.inner.session_id.clone(),
            signal,
        }
    }

    async fn run_prompt(&self, messages: Vec<AgentMessage>) -> Result<(), AgentError> {
        let signal = self.abort_token();
        let context = self.context_snapshot();
        let config = self.build_config(signal);
        let emit: Arc<dyn AgentEmitter> = Arc::new(StatefulEmitter {
            state: Arc::clone(&self.inner.state),
            broadcast: BroadcastEmitter::from_sender(self.inner.event_tx.clone()),
        });
        let stream_fn = self.inner.stream_fn.clone();
        run_agent_loop(messages, context, config, emit, stream_fn)
            .await
            .map(|_| ())
    }
}
