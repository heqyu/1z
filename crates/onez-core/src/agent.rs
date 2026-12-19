//! The agent run service: drives pi-rust agents on a background Tokio runtime and reports
//! progress to the UI as [`UiEvent`]s.
//!
//! Each session has at most one active *run*. A run is a loop of turns:
//! - the first turn prompts the agent with the user's message;
//! - while a turn is streaming, messages can be appended to a queue without interrupting it
//!   ("排队消息，不中断模型输出"); each queued message becomes the next turn once the current
//!   one settles; a queued message can instead be steered into the running turn with
//!   `steer_queued`, which calls `Agent::steer` so pi-rust injects it before the next model call;
//! - "中断并发送" aborts the current turn and immediately starts a new turn with the new text
//!   (queued messages are discarded);
//! - "停止" aborts the current turn and ends the run.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use rpi_agent::events::AgentEvent;
use rpi_agent::message::AgentMessage;
use rpi_agent::{Agent, AgentBuilder, AgentTool};
use rpi_ai::types::{ImageContent, StopReason, UserContent, UserMessage};
use rpi_tools::{
    create_bash_tool, create_edit_tool, create_read_tool, create_write_tool, ExecutionToolContext,
    OsExecutionEnv,
};
use tokio::runtime::Runtime;

use crate::config::{AppConfig, SessionModelConfig};
use crate::memory::{load_context_files, load_memory};
use crate::paths::AppPaths;
use crate::prompt::{build_system_prompt_with_template, load_system_prompt_template, PromptParts};
use crate::skills::load_skills;
use crate::diff::SnapshotTool;
use crate::tools::{
    MEMORY_DELETE_TOOL, MEMORY_LIST_TOOL, MEMORY_READ_TOOL, MEMORY_WRITE_TOOL,
};

/// Events pushed from the agent runtime to the UI.
#[derive(Debug, Clone)]
#[allow(clippy::large_enum_variant)]
pub enum UiEvent {
    /// A turn began; `text` is the user prompt that starts it.
    TurnStarted { session_id: String, text: String },
    /// An automatically generated title for a new session (from the rename Markdown template).
    SessionTitleUpdated {
        session_id: String,
        title: String,
        /// Title derived from the first prompt, replaced only while it still matches.
        fallback: String,
    },
    /// Raw pi-rust agent event (streaming text, tool execution, ...).
    Agent {
        session_id: String,
        event: AgentEvent,
    },
    /// A turn settled. `messages` is the authoritative transcript after the turn.
    TurnSettled {
        session_id: String,
        messages: Vec<AgentMessage>,
        aborted: bool,
        error: Option<String>,
    },
    /// The run ended (after all queued turns or on abort/error).
    RunFinished {
        session_id: String,
        messages: Vec<AgentMessage>,
        aborted: bool,
        error: Option<String>,
    },
    /// A completed run consumed and cleared the session goal.
    SessionGoalCleared { session_id: String, goal: String },
    /// The run could not start (for example the model has no credentials).
    RunFailed { session_id: String, error: String },
    /// Queued follow-up messages changed.
    QueueChanged {
        session_id: String,
        queue: Vec<String>,
        /// Index of the queued message currently being edited (held back from auto-send).
        editing: Option<usize>,
    },
    /// A queued message was steered into the running turn. Emitted immediately (before the
    /// agent drains its steering queue and emits the injected user message) so the UI can show
    /// the user bubble right away.
    Steered {
        session_id: String,
        message: AgentMessage,
    },
    /// A `memory` tool call changed a memory file.
    MemoryChanged,
    /// Persisted session trace metrics changed (recorded by the daemon coordinator).
    TraceUpdated {
        session_id: String,
        trace: crate::session::SessionTrace,
        updated_at: i64,
    },
    /// A compaction request started (manual `/compact` or automatic threshold compaction).
    CompactionStarted { session_id: String, auto: bool },
    /// A `/compact` or automatic compaction operation finished. On success `messages` replaces
    /// the session transcript with a compaction summary appended; on failure `error` explains why.
    Compacted {
        session_id: String,
        messages: Option<Vec<AgentMessage>>,
        before_tokens: u64,
        after_tokens: u64,
        updated_at: i64,
        error: Option<String>,
        /// True when triggered automatically by the context threshold instead of `/compact`.
        auto: bool,
    },
}

/// Everything needed to start a run.
#[derive(Debug, Clone)]
pub struct RunRequest {
    pub session_id: String,
    pub workspace: PathBuf,
    /// Transcript before this turn's prompt.
    pub history: Vec<AgentMessage>,
    /// The user's prompt text.
    pub text: String,
    /// Optional image attachments sent with the first turn's prompt.
    pub images: Vec<ImageContent>,
    /// Configuration snapshot used for the whole run.
    pub config: AppConfig,
    /// Model choices remembered by this session (only this session).
    pub model_config: SessionModelConfig,
    /// Global MCP server ids disabled for this session.
    pub disabled_mcps: Vec<String>,
    /// Skill names disabled for this session.
    pub disabled_skills: Vec<String>,
}

/// Queued and control state of one run.
#[derive(Debug, Default)]
struct QueueState {
    queue: VecDeque<String>,
    /// Index of the queued message currently being edited; it is held back from auto-send until
    /// editing finishes or the message is removed.
    editing: Option<usize>,
    /// Text that replaces the current turn as soon as it is aborted ("中断并发送").
    interrupt_with: Option<String>,
    /// Whether the pending interrupt replacement keeps the rest of the queue.
    interrupt_keep_queue: bool,
    /// The user pressed stop.
    aborted: bool,
}

impl QueueState {
    fn texts(&self) -> Vec<String> {
        self.queue.iter().cloned().collect()
    }

    fn snapshot(&self) -> (Vec<String>, Option<usize>) {
        (self.texts(), self.editing)
    }

    fn push(&mut self, text: String) -> Vec<String> {
        self.queue.push_back(text);
        self.texts()
    }

    /// Moves one queued message to the front so it is sent as the next turn.
    fn move_to_front(&mut self, index: usize) -> Option<(String, Vec<String>, Option<usize>)> {
        if index >= self.queue.len() {
            return None;
        }
        let text = self.queue.remove(index)?;
        self.queue.push_front(text.clone());
        self.editing = match self.editing {
            Some(editing) if editing == index => Some(0),
            Some(editing) if editing < index => Some(editing + 1),
            other => other,
        };
        Some((text, self.texts(), self.editing))
    }

    /// Drops `editing` to `None` or shifts it after removing the item at `removed`.
    fn drop_queue_index(&mut self, removed: usize) {
        match self.editing {
            Some(index) if index == removed => self.editing = None,
            Some(index) if index > removed => self.editing = Some(index - 1),
            _ => {}
        }
    }

    fn cancel(&mut self, index: usize) -> Option<Vec<String>> {
        if index < self.queue.len() {
            self.queue.remove(index);
            self.drop_queue_index(index);
            Some(self.texts())
        } else {
            None
        }
    }

    /// Removes one queued message and returns `(text, remaining queue, editing index)`.
    fn take(&mut self, index: usize) -> Option<(String, Vec<String>, Option<usize>)> {
        if index >= self.queue.len() {
            return None;
        }
        let text = self.queue.remove(index)?;
        self.drop_queue_index(index);
        Some((text, self.texts(), self.editing))
    }

    /// Replaces the queue with an interrupt request; returns whether anything was discarded.
    fn request_replace(&mut self, text: String) -> bool {
        let had = !self.queue.is_empty();
        self.queue.clear();
        self.editing = None;
        self.interrupt_with = Some(text);
        self.interrupt_keep_queue = false;
        had
    }

    /// Interrupts the current turn with the queued message at `index`, keeping the others.
    fn interrupt_queued(&mut self, index: usize) -> Option<(String, Vec<String>, Option<usize>)> {
        if index >= self.queue.len() {
            return None;
        }
        let text = self.queue.remove(index)?;
        self.drop_queue_index(index);
        self.interrupt_with = Some(text.clone());
        self.interrupt_keep_queue = true;
        Some((text, self.texts(), self.editing))
    }

    /// Takes the pending replacement and whether it keeps the remaining queue.
    fn take_interrupt(&mut self) -> Option<(String, bool)> {
        let text = self.interrupt_with.take()?;
        let keep = std::mem::take(&mut self.interrupt_keep_queue);
        Some((text, keep))
    }

    fn pop_next(&mut self) -> Option<(String, Vec<String>)> {
        if self.editing == Some(0) {
            return None;
        }
        let next = self.queue.pop_front()?;
        self.drop_queue_index(0);
        Some((next, self.texts()))
    }

    /// True when the front queued message is being edited and must not be auto-sent yet.
    fn holding_front_for_edit(&self) -> bool {
        self.editing == Some(0) && !self.queue.is_empty()
    }

    fn begin_edit(&mut self, index: usize, expected: &str) -> bool {
        if self.queue.get(index).map(String::as_str) == Some(expected) {
            self.editing = Some(index);
            true
        } else {
            false
        }
    }

    fn commit_edit(&mut self, index: usize, text: String) -> Option<(Vec<String>, Option<usize>)> {
        if index >= self.queue.len() {
            return None;
        }
        self.queue[index] = text;
        if self.editing == Some(index) {
            self.editing = None;
        }
        Some((self.texts(), self.editing))
    }

    fn cancel_edit(&mut self) {
        self.editing = None;
    }

    /// Requests a stop; clears queued messages and pending replacement.
    fn request_abort(&mut self) -> Vec<String> {
        self.queue.clear();
        self.editing = None;
        self.interrupt_with = None;
        self.interrupt_keep_queue = false;
        self.aborted = true;
        Vec::new()
    }
}

struct RunHandle {
    /// The agent of the current turn, when one is built.
    agent: Mutex<Option<Agent>>,
    state: Mutex<QueueState>,
    /// Latest app config; each new turn resolves its model/thinking binding from it.
    config: Mutex<AppConfig>,
    /// Model choices of this session; authoritative over the global config for each turn.
    model_config: Mutex<SessionModelConfig>,
    /// Session-level MCP servers disabled for this run; read fresh at each turn.
    disabled_mcps: Mutex<Vec<String>>,
    /// Session-level skills disabled for this run; read fresh at each turn.
    disabled_skills: Mutex<Vec<String>>,
    /// Session goal; read fresh at each turn and cleared when a run completes successfully.
    goal: Mutex<Option<String>>,
}

/// A request to summarize a session transcript via `/compact` or automatic compaction.
#[derive(Debug, Clone)]
pub struct CompactionRequest {
    pub session_id: String,
    pub workspace: PathBuf,
    pub messages: Vec<AgentMessage>,
    pub config: AppConfig,
    pub disabled_mcps: Vec<String>,
    pub goal: Option<String>,
    pub instructions: Option<String>,
    /// True for threshold-triggered automatic compaction rather than manual `/compact`.
    pub auto: bool,
}

type Notify = Arc<dyn Fn(UiEvent) + Send + Sync>;
type Resolver = Arc<dyn Fn(&AppConfig) -> Result<RunBinding, String> + Send + Sync>;

/// The provider, model and thinking level a run executes against.
#[derive(Clone)]
pub struct RunBinding {
    pub provider: Arc<dyn rpi_ai::Provider>,
    pub model: rpi_ai::Model,
    pub thinking_level: rpi_ai::ThinkingLevel,
}

impl RunBinding {
    /// Converts a `rpi-runtime` resolution into a run binding.
    pub fn from_resolved(resolved: &rpi_runtime::ResolvedModel) -> RunBinding {
        RunBinding {
            provider: resolved.provider.clone(),
            model: resolved.model.clone(),
            thinking_level: resolved.thinking_level,
        }
    }
}

/// Headless agent service shared by the UI (and usable without any UI).
pub struct AgentService {
    paths: AppPaths,
    notify: Notify,
    resolver: Resolver,
    runtime: Option<Runtime>,
    runs: Arc<Mutex<HashMap<String, Arc<RunHandle>>>>,
    /// Sessions with an in-flight `/compact` request.
    compacting: Arc<Mutex<HashSet<String>>>,
}

impl AgentService {
    /// Creates the service with its own multi-threaded Tokio runtime.
    pub fn new(
        paths: AppPaths,
        notify: impl Fn(UiEvent) + Send + Sync + 'static,
    ) -> Result<AgentService, String> {
        AgentService::with_resolver(
            paths,
            notify,
            |config| config.resolve().map(|resolved| RunBinding::from_resolved(&resolved)),
        )
    }

    /// Creates the service with a custom model resolver.
    ///
    /// Embedders and tests can supply any provider (for example the deterministic `faux`
    /// provider) without touching real credentials.
    pub fn with_resolver(
        paths: AppPaths,
        notify: impl Fn(UiEvent) + Send + Sync + 'static,
        resolver: impl Fn(&AppConfig) -> Result<RunBinding, String> + Send + Sync + 'static,
    ) -> Result<AgentService, String> {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("1z-agent")
            .enable_all()
            .build()
            .map_err(|err| format!("无法启动后台运行时：{err}"))?;
        Ok(AgentService {
            paths,
            notify: Arc::new(notify),
            resolver: Arc::new(resolver),
            runtime: Some(runtime),
            runs: Arc::new(Mutex::new(HashMap::new())),
            compacting: Arc::new(Mutex::new(HashSet::new())),
        })
    }

    /// Whether a session currently has a running agent.
    pub fn is_running(&self, session_id: &str) -> bool {
        self.runs
            .lock()
            .map(|runs| runs.contains_key(session_id))
            .unwrap_or(false)
    }

    /// Whether a `/compact` request is currently in flight for `session_id`.
    pub fn is_compacting(&self, session_id: &str) -> bool {
        self.compacting
            .lock()
            .map(|set| set.contains(session_id))
            .unwrap_or(false)
    }

    /// Starts a run for `session_id`. Fails when the session is already running.
    pub fn start_run(&self, request: RunRequest) -> Result<(), String> {
        let Some(runtime) = &self.runtime else {
            return Err("后台运行时已关闭".into());
        };
        if self.is_compacting(&request.session_id) {
            return Err("正在压缩上下文，请稍候再发送消息".into());
        }
        let goal = crate::session::SessionStore::from_paths(&self.paths)
            .load(&request.session_id)
            .and_then(|session| session.goal);
        let handle = Arc::new(RunHandle {
            agent: Mutex::new(None),
            state: Mutex::new(QueueState::default()),
            config: Mutex::new(request.config.clone()),
            model_config: Mutex::new(request.model_config.clone()),
            disabled_mcps: Mutex::new(request.disabled_mcps.clone()),
            disabled_skills: Mutex::new(request.disabled_skills.clone()),
            goal: Mutex::new(goal),
        });
        {
            let mut runs = self.runs.lock().map_err(|_| "运行表已损坏".to_string())?;
            if runs.contains_key(&request.session_id) {
                return Err("该会话正在运行中".into());
            }
            runs.insert(request.session_id.clone(), handle.clone());
        }
        let paths = self.paths.clone();
        let notify = self.notify.clone();
        let runs = self.runs.clone();
        let resolver = self.resolver.clone();
        runtime.spawn(async move {
            let session_id = request.session_id.clone();
            run_loop(paths, notify, handle, request, resolver).await;
            if let Ok(mut runs) = runs.lock() {
                runs.remove(&session_id);
            }
        });
        Ok(())
    }

    /// Updates the goal of an active run so the next turn uses it; idle sessions persist the goal
    /// through the session store instead.
    pub fn set_goal(&self, session_id: &str, goal: Option<String>) -> Result<(), String> {
        let handle = self
            .runs
            .lock()
            .map_err(|_| "运行表已损坏".to_string())?
            .get(session_id)
            .cloned();
        if let Some(handle) = handle {
            let mut slot = handle
                .goal
                .lock()
                .map_err(|_| "会话目标状态已损坏".to_string())?;
            *slot = goal;
        }
        Ok(())
    }

    /// Starts a background `/compact` request: summarizes the transcript with the current model
    /// and emits [`UiEvent::Compacted`] when done. Fails while the session is running or already
    /// compacting.
    pub fn compact_session(&self, request: CompactionRequest) -> Result<(), String> {
        let Some(runtime) = &self.runtime else {
            return Err("后台运行时已关闭".into());
        };
        if self.is_running(&request.session_id) {
            return Err("该会话正在运行中，请先停止任务再压缩上下文".into());
        }
        if !crate::compact::has_compactable_content(&request.messages) {
            return Err("当前会话没有可压缩的对话内容".into());
        }
        {
            let mut compacting = self
                .compacting
                .lock()
                .map_err(|_| "压缩状态已损坏".to_string())?;
            if !compacting.insert(request.session_id.clone()) {
                return Err("正在压缩该会话的上下文".into());
            }
        }
        let notify = self.notify.clone();
        let resolver = self.resolver.clone();
        let compacting = self.compacting.clone();
        let paths = self.paths.clone();
        let auto = request.auto;
        runtime.spawn(async move {
            let session_id = request.session_id.clone();
            notify(UiEvent::CompactionStarted {
                session_id: session_id.clone(),
                auto,
            });
            let active_len = crate::compact::active_context_messages(&request.messages).len();
            let outcome: Result<(Vec<AgentMessage>, u64, u64), String> = async {
                let binding = resolver(&request.config)?;
                let active_mcp = crate::mcp::load_codebuddy_config(&paths)
                    .active_servers(&request.disabled_mcps);
                let overhead = estimate_static_overhead_tokens(
                    &paths,
                    &request.workspace,
                    &binding.model.id,
                    &active_mcp,
                    request.goal.as_deref(),
                );
                let replay_thinking =
                    rpi_ai::model::prior_reasoning_is_replayed(&binding.model);
                let before_tokens = crate::session::context_tokens_with_overhead_for(
                    &request.messages,
                    None,
                    overhead,
                    replay_thinking,
                );
                let active = crate::compact::active_context_messages(&request.messages);
                let summary = crate::compact::summarize(
                    &binding,
                    active,
                    request.goal.as_deref(),
                    request.instructions.as_deref(),
                )
                .await?;
                let now = crate::util::now_ms();
                let data = serde_json::json!({
                    "auto": auto,
                    "compacted_at": now,
                    "messages_compacted": active_len,
                    "before_tokens": before_tokens,
                });
                // Keep the visible transcript intact and append a compaction marker; later model
                // requests only use this summary plus messages after it.
                let mut messages = request.messages.clone();
                messages.push(crate::compact::compaction_summary_message(
                    &summary, data, now,
                ));
                let after_tokens = crate::session::context_tokens_with_overhead_for(
                    &messages,
                    None,
                    overhead,
                    replay_thinking,
                );
                Ok((messages, before_tokens, after_tokens))
            }
            .await;
            if let Ok(mut set) = compacting.lock() {
                set.remove(&session_id);
            }
            match outcome {
                Ok((compacted, before_tokens, after_tokens)) => notify(UiEvent::Compacted {
                    session_id,
                    messages: Some(compacted),
                    before_tokens,
                    after_tokens,
                    updated_at: 0,
                    error: None,
                    auto,
                }),
                Err(error) => notify(UiEvent::Compacted {
                    session_id,
                    messages: None,
                    before_tokens: 0,
                    after_tokens: 0,
                    updated_at: 0,
                    error: Some(error),
                    auto,
                }),
            }
        });
        Ok(())
    }

    /// Appends a message to the running session's queue without interrupting the current turn.
    pub fn queue_message(&self, session_id: &str, text: String) -> Result<(), String> {
        let handle = self.handle(session_id)?;
        let (queue, editing) = {
            let mut state = handle
                .state
                .lock()
                .map_err(|_| "运行状态已损坏".to_string())?;
            state.push(text);
            state.snapshot()
        };
        (self.notify)(UiEvent::QueueChanged {
            session_id: session_id.to_string(),
            queue,
            editing,
        });
        Ok(())
    }

    /// Removes one queued message.
    pub fn cancel_queued(&self, session_id: &str, index: usize) -> Result<(), String> {
        let handle = self.handle(session_id)?;
        let snapshot = {
            let mut state = handle
                .state
                .lock()
                .map_err(|_| "运行状态已损坏".to_string())?;
            state.cancel(index).map(|_| state.snapshot())
        };
        if let Some((queue, editing)) = snapshot {
            (self.notify)(UiEvent::QueueChanged {
                session_id: session_id.to_string(),
                queue,
                editing,
            });
        }
        Ok(())
    }

    /// Appends one queued message to the current turn as steering ("追加此消息，不中断模型输出").
    ///
    /// The message is removed from the queue and injected into the running agent so it becomes a
    /// supplement to the current turn. When no turn is currently prompting, it moves to the front
    /// of the queue and is sent as the next turn instead.
    pub fn steer_queued(&self, session_id: &str, index: usize) -> Result<(), String> {
        let handle = self.handle(session_id)?;
        let agent = handle.agent.lock().ok().and_then(|guard| guard.clone());
        let Some(agent) = agent else {
            let (queue, editing) = {
                let mut state = handle
                    .state
                    .lock()
                    .map_err(|_| "运行状态已损坏".to_string())?;
                if state.move_to_front(index).is_none() {
                    return Err("队列中没有这条消息".into());
                }
                state.snapshot()
            };
            (self.notify)(UiEvent::QueueChanged {
                session_id: session_id.to_string(),
                queue,
                editing,
            });
            return Ok(());
        };
        let (text, queue, editing) = {
            let mut state = handle
                .state
                .lock()
                .map_err(|_| "运行状态已损坏".to_string())?;
            state
                .take(index)
                .ok_or_else(|| "队列中没有这条消息".to_string())?
        };
        (self.notify)(UiEvent::QueueChanged {
            session_id: session_id.to_string(),
            queue,
            editing,
        });
        let message = AgentMessage::User(UserMessage::new(
            UserContent::Text(text),
            crate::util::now_ms(),
        ));
        (self.notify)(UiEvent::Steered {
            session_id: session_id.to_string(),
            message: message.clone(),
        });
        agent.steer(message);
        Ok(())
    }

    /// Aborts the current turn and immediately sends the queued message at `index` instead,
    /// keeping the remaining queued messages.
    pub fn interrupt_queued(&self, session_id: &str, index: usize) -> Result<(), String> {
        let handle = self.handle(session_id)?;
        let (queue, editing) = {
            let mut state = handle
                .state
                .lock()
                .map_err(|_| "运行状态已损坏".to_string())?;
            let (_, queue, editing) = state
                .interrupt_queued(index)
                .ok_or_else(|| "队列中没有这条消息".to_string())?;
            (queue, editing)
        };
        (self.notify)(UiEvent::QueueChanged {
            session_id: session_id.to_string(),
            queue,
            editing,
        });
        if let Some(agent) = handle.agent.lock().ok().and_then(|guard| guard.clone()) {
            agent.abort();
        }
        Ok(())
    }

    /// Marks one queued message as being edited; it is held back from auto-send until the edit is
    /// committed or cancelled.
    pub fn begin_edit_queued(
        &self,
        session_id: &str,
        index: usize,
        expected: &str,
    ) -> Result<(), String> {
        let handle = self.handle(session_id)?;
        let mut state = handle
            .state
            .lock()
            .map_err(|_| "运行状态已损坏".to_string())?;
        if state.begin_edit(index, expected) {
            Ok(())
        } else {
            Err("队列中的这条消息已变化".into())
        }
    }

    /// Saves the edited text of a queued message in its original position and resumes auto-send.
    pub fn commit_edit_queued(
        &self,
        session_id: &str,
        index: usize,
        text: String,
    ) -> Result<(), String> {
        if text.trim().is_empty() {
            return Err("队列消息不能为空".into());
        }
        let handle = self.handle(session_id)?;
        let (queue, editing) = {
            let mut state = handle
                .state
                .lock()
                .map_err(|_| "运行状态已损坏".to_string())?;
            state
                .commit_edit(index, text)
                .ok_or_else(|| "队列中没有这条消息".to_string())?
        };
        (self.notify)(UiEvent::QueueChanged {
            session_id: session_id.to_string(),
            queue,
            editing,
        });
        Ok(())
    }

    /// Ends inline editing without changing the queued message.
    pub fn cancel_edit_queued(&self, session_id: &str) -> Result<(), String> {
        let handle = self.handle(session_id)?;
        let mut state = handle
            .state
            .lock()
            .map_err(|_| "运行状态已损坏".to_string())?;
        state.cancel_edit();
        Ok(())
    }

    /// Aborts the current turn and immediately sends `text` instead.
    pub fn interrupt_and_send(&self, session_id: &str, text: String) -> Result<(), String> {
        let handle = self.handle(session_id)?;
        {
            let mut state = handle
                .state
                .lock()
                .map_err(|_| "运行状态已损坏".to_string())?;
            state.request_replace(text);
        }
        (self.notify)(UiEvent::QueueChanged {
            session_id: session_id.to_string(),
            queue: Vec::new(),
            editing: None,
        });
        if let Some(agent) = handle.agent.lock().ok().and_then(|guard| guard.clone()) {
            agent.abort();
        }
        Ok(())
    }

    /// Stops the run: aborts the current turn and discards queued messages.
    pub fn abort(&self, session_id: &str) -> Result<(), String> {
        let handle = self.handle(session_id)?;
        {
            let mut state = handle
                .state
                .lock()
                .map_err(|_| "运行状态已损坏".to_string())?;
            state.request_abort();
        }
        (self.notify)(UiEvent::QueueChanged {
            session_id: session_id.to_string(),
            queue: Vec::new(),
            editing: None,
        });
        if let Some(agent) = handle.agent.lock().ok().and_then(|guard| guard.clone()) {
            agent.abort();
        }
        Ok(())
    }

    /// Updates the session-level MCP disable list for an active run; applies from the next turn.
    pub fn set_disabled_mcps(
        &self,
        session_id: &str,
        disabled_mcps: Vec<String>,
    ) -> Result<(), String> {
        let handle = self.handle(session_id)?;
        if let Ok(mut slot) = handle.disabled_mcps.lock() {
            *slot = disabled_mcps;
        }
        Ok(())
    }

    /// Updates the session-level skill disable list for an active run; applies from the next turn.
    pub fn set_disabled_skills(
        &self,
        session_id: &str,
        disabled_skills: Vec<String>,
    ) -> Result<(), String> {
        let handle = self.handle(session_id)?;
        if let Ok(mut slot) = handle.disabled_skills.lock() {
            *slot = disabled_skills;
        }
        Ok(())
    }

    /// Updates the session's model choices for an active run; applies from the next turn.
    pub fn set_session_model_config(
        &self,
        session_id: &str,
        model_config: SessionModelConfig,
    ) -> Result<(), String> {
        let handle = self.handle(session_id)?;
        if let Ok(mut slot) = handle.model_config.lock() {
            *slot = model_config;
        }
        Ok(())
    }

    /// Updates the configuration used to resolve the next turn of all active runs.
    /// In-flight turns keep their existing model and thinking level; changes apply from the
    /// next turn onward.
    pub fn update_config(&self, config: AppConfig) {
        let handles: Vec<Arc<RunHandle>> = self
            .runs
            .lock()
            .map(|runs| runs.values().cloned().collect())
            .unwrap_or_default();
        for handle in handles {
            if let Ok(mut slot) = handle.config.lock() {
                *slot = config.clone();
            }
        }
    }

    fn handle(&self, session_id: &str) -> Result<Arc<RunHandle>, String> {
        self.runs
            .lock()
            .map_err(|_| "运行表已损坏".to_string())?
            .get(session_id)
            .cloned()
            .ok_or_else(|| "该会话当前没有正在运行的任务".to_string())
    }
}

impl Drop for AgentService {
    fn drop(&mut self) {
        if let Some(runtime) = self.runtime.take() {
            runtime.shutdown_background();
        }
    }
}

/// Tool names active for every run (used in the system prompt).
pub fn active_tool_names() -> Vec<&'static str> {
    let mut names = vec!["read", "write", "edit"];
    #[cfg(windows)]
    {
        if crate::tools::fastsh_available() {
            names.push(crate::tools::FASTSH_TOOL);
        } else {
            names.push("bash");
            names.push("powershell");
        }
    }
    #[cfg(not(windows))]
    names.push("bash");
    names.push(crate::tools::WEB_SEARCH_TOOL);
    names.push(MEMORY_READ_TOOL);
    names.push(MEMORY_WRITE_TOOL);
    names.push(MEMORY_DELETE_TOOL);
    names.push(MEMORY_LIST_TOOL);
    names
}

/// Assembles the system prompt exactly as a run would for `workspace` and `model`: reads the
/// current skills, memory and project instruction files from disk and includes the active tools.
pub fn assemble_system_prompt(
    paths: &AppPaths,
    workspace: &std::path::Path,
    model: &str,
) -> String {
    assemble_system_prompt_for(paths, workspace, model, &[])
}

/// Like [`assemble_system_prompt`], also naming the MCP servers active for this run/session.
pub fn assemble_system_prompt_for(
    paths: &AppPaths,
    workspace: &std::path::Path,
    model: &str,
    mcp_servers: &[String],
) -> String {
    assemble_system_prompt_with_goal(paths, workspace, model, mcp_servers, None)
}

/// Like [`assemble_system_prompt_for`], also injecting the persistent session goal (`/goal`).
pub fn assemble_system_prompt_with_goal(
    paths: &AppPaths,
    workspace: &std::path::Path,
    model: &str,
    mcp_servers: &[String],
    goal: Option<&str>,
) -> String {
    assemble_system_prompt_with_filters(paths, workspace, model, mcp_servers, goal, &[])
}

/// Assembles the system prompt while excluding skills disabled for the session.
pub fn assemble_system_prompt_with_filters(
    paths: &AppPaths,
    workspace: &std::path::Path,
    model: &str,
    mcp_servers: &[String],
    goal: Option<&str>,
    disabled_skills: &[String],
) -> String {
    let mut skills = load_skills(&paths.skill_roots(workspace)).skills;
    if !disabled_skills.is_empty() {
        skills.retain(|skill| !disabled_skills.iter().any(|name| name == &skill.name));
    }
    let memory = load_memory(paths, workspace);
    let context_files = load_context_files(paths, workspace);
    let tools = active_tool_names();
    let template = load_system_prompt_template(paths);
    build_system_prompt_with_template(
        &PromptParts {
            workspace,
            skills: &skills,
            memory: &memory,
            context_files: &context_files,
            tools: &tools,
            model,
            mcp_servers,
            goal,
            session_id: "",
        },
        &template,
    )
}

/// Like [`assemble_system_prompt_with_filters`], also naming the session (`session_id`, its
/// scratch `Temp dir` and per-session MCP/skill disable lists) the prompt is built for.
pub fn assemble_system_prompt_for_session(
    paths: &AppPaths,
    workspace: &std::path::Path,
    model: &str,
    mcp_servers: &[String],
    goal: Option<&str>,
    disabled_skills: &[String],
    session_id: &str,
) -> String {
    let mut skills = load_skills(&paths.skill_roots(workspace)).skills;
    if !disabled_skills.is_empty() {
        skills.retain(|skill| !disabled_skills.iter().any(|name| name == &skill.name));
    }
    let memory = load_memory(paths, workspace);
    let context_files = load_context_files(paths, workspace);
    let tools = active_tool_names();
    let template = load_system_prompt_template(paths);
    build_system_prompt_with_template(
        &PromptParts {
            workspace,
            skills: &skills,
            memory: &memory,
            context_files: &context_files,
            tools: &tools,
            model,
            mcp_servers,
            goal,
            session_id,
        },
        &template,
    )
}

/// Token estimates of the assembled system prompt split into its main parts.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SystemPromptTokens {
    /// Template, environment, goal and memory (everything outside the sections below).
    pub base: u64,
    pub skills: u64,
    pub project_instructions: u64,
    pub mcp: u64,
}

fn markdown_section<'a>(prompt: &'a str, header: &str) -> &'a str {
    let Some(start) = prompt.find(header) else {
        return "";
    };
    let before_ok = start == 0 || prompt.as_bytes()[start - 1] == b'\n';
    if !before_ok {
        return "";
    }
    let rest = &prompt[start + header.len()..];
    let end = rest
        .match_indices("\n## ")
        .map(|(index, _)| index)
        .next()
        .unwrap_or(rest.len());
    &prompt[start..start + header.len() + end]
}

/// Splits the assembled system prompt into base/skills/project-instructions/MCP token estimates.
pub fn system_prompt_tokens(
    paths: &AppPaths,
    workspace: &std::path::Path,
    model: &str,
    mcp_servers: &[String],
    goal: Option<&str>,
    disabled_skills: &[String],
) -> SystemPromptTokens {
    let prompt = assemble_system_prompt_with_filters(
        paths,
        workspace,
        model,
        mcp_servers,
        goal,
        disabled_skills,
    );
    let total = crate::util::estimate_tokens(&prompt);
    let skills = crate::util::estimate_tokens(markdown_section(&prompt, "## Skills"));
    let project_instructions =
        crate::util::estimate_tokens(markdown_section(&prompt, "## Project instructions"));
    let mcp = crate::util::estimate_tokens(markdown_section(&prompt, "## MCP"));
    let parts = skills
        .saturating_add(project_instructions)
        .saturating_add(mcp);
    SystemPromptTokens {
        base: total.saturating_sub(parts),
        skills,
        project_instructions,
        mcp,
    }
}

/// Estimated tokens of the built-in tool schemas sent with every request.
pub fn builtin_tool_schema_tokens(paths: &AppPaths, workspace: &std::path::Path) -> u64 {
    let notify: Notify = Arc::new(|_| {});
    build_tools(paths, workspace, &notify, "")
        .iter()
        .filter_map(|tool| serde_json::to_string(tool.schema()).ok())
        .map(|schema| crate::util::estimate_tokens(&schema))
        .sum()
}

/// Estimated fixed per-request tokens that accompany the active transcript: the assembled system
/// prompt (skills / memory / project instructions / goal), built-in tool schemas and a small
/// framing allowance. Used when no provider usage anchor exists in the active context yet
/// (new sessions and right after `/compact`) so the context meter does not undercount.
pub fn estimate_static_overhead_tokens(
    paths: &AppPaths,
    workspace: &std::path::Path,
    model: &str,
    mcp_servers: &[String],
    goal: Option<&str>,
) -> u64 {
    estimate_static_overhead_tokens_filtered(paths, workspace, model, mcp_servers, goal, &[])
}

/// Like [`estimate_static_overhead_tokens`], excluding skills disabled for the session.
pub fn estimate_static_overhead_tokens_filtered(
    paths: &AppPaths,
    workspace: &std::path::Path,
    model: &str,
    mcp_servers: &[String],
    goal: Option<&str>,
    disabled_skills: &[String],
) -> u64 {
    let prompt = assemble_system_prompt_with_filters(
        paths,
        workspace,
        model,
        mcp_servers,
        goal,
        disabled_skills,
    );
    let mut tokens = crate::util::estimate_tokens(&prompt);
    tokens = tokens.saturating_add(builtin_tool_schema_tokens(paths, workspace));
    // Remote MCP tool schemas are only known after connecting; allow a modest estimate per
    // active server until the next provider response anchors the exact usage.
    tokens = tokens.saturating_add(mcp_servers.len() as u64 * 320);
    tokens.saturating_add(16)
}

fn build_tools(
    paths: &AppPaths,
    workspace: &std::path::Path,
    notify: &Notify,
    session_id: &str,
) -> Vec<Arc<dyn AgentTool>> {
    let env = Arc::new(OsExecutionEnv::with_cwd(workspace.to_path_buf()));
    let env_dyn: Arc<dyn rpi_tools::ExecutionEnv> = env.clone();
    let mut_env: Arc<dyn rpi_tools::MutatingEnv> = env.clone();
    let ctx = ExecutionToolContext::new(env_dyn, Some(mut_env));
    let write: Arc<dyn AgentTool> = Arc::new(SnapshotTool::new(
        create_write_tool(&ctx),
        paths.clone(),
        workspace.to_path_buf(),
        session_id.to_string(),
    ));
    let edit: Arc<dyn AgentTool> = Arc::new(SnapshotTool::new(
        create_edit_tool(&ctx),
        paths.clone(),
        workspace.to_path_buf(),
        session_id.to_string(),
    ));
    let read_options = rpi_tools::ReadToolOptions {
        image_processor: Some(Arc::new(crate::image::OriginalImageProcessor)),
        ..rpi_tools::ReadToolOptions::default()
    };
    let mut tools: Vec<Arc<dyn AgentTool>> =
        vec![create_read_tool(&ctx, Some(read_options)), write, edit];
    // On Windows, prefer fastsh for shell commands: it runs POSIX syntax in-process for its
    // builtins instead of spawning bash.exe / powershell.exe per call. Fall back to the
    // pi-rust shell tools when fastsh is not installed.
    #[cfg(windows)]
    {
        if let Some(fastsh) = crate::tools::find_fastsh() {
            tools.push(Arc::new(crate::tools::FastshTool::new(
                fastsh,
                workspace.to_path_buf(),
            )));
        } else {
            tools.push(create_bash_tool(&ctx, None));
            tools.push(rpi_tools::create_powershell_tool(&ctx));
        }
    }
    #[cfg(not(windows))]
    tools.push(create_bash_tool(&ctx, None));
    // Web search is always available: keyless Bing RSS by default, upgraded by env config.
    tools.push(Arc::new(crate::tools::WebSearchTool::new()));
    let notify_memory = notify.clone();
    tools.extend(crate::tools::memory_tools(
        paths.user_memory_dir(),
        AppPaths::project_memory_dir(workspace),
        move || notify_memory(UiEvent::MemoryChanged),
    ));
    tools
}

/// Prompt sent automatically when a model stream stalls (SSE idle timeout) so the agent resumes
/// the unfinished task as if the user had asked it to continue.
pub const STREAM_STALL_CONTINUE_PROMPT: &str = "继续完成未完成的任务";
/// Maximum consecutive auto-continues after a stalled stream before the run fails.
const STREAM_STALL_MAX_RETRIES: u32 = 2;

/// True when a turn failed because the model stopped sending response bytes until the SSE idle
/// watchdog fired (synthesized HTTP 408 `stream idle timeout`).
fn is_stream_stall_error(error: &str) -> bool {
    error.to_ascii_lowercase().contains("stream idle timeout")
}

/// Starts the background title request for a brand-new session. The visible history must not
/// contain any user turn yet and the persisted title must still be the untitled placeholder.
/// The `faux` provider is the deterministic scripted test double, whose response queue is
/// consumed in order by the main turn; auto titles are skipped for it so scripts stay
/// predictable.
fn spawn_auto_title(
    paths: &AppPaths,
    notify: &Notify,
    session_id: &str,
    binding: &RunBinding,
    visible_history: &[AgentMessage],
    text: &str,
) {
    if binding.provider.id() == "faux" {
        return;
    }
    if visible_history
        .iter()
        .any(|message| matches!(message, AgentMessage::User(_)))
    {
        return;
    }
    if !crate::title::session_is_untitled(paths, session_id) {
        return;
    }
    let prompt = crate::skills::display_user_text(text);
    let prompt = prompt.trim();
    if prompt.is_empty() {
        return;
    }
    let fallback = crate::util::title_from_prompt(prompt);
    let prompt = crate::util::truncate_chars(prompt, 4_000);
    let binding = binding.clone();
    let notify = notify.clone();
    let paths = paths.clone();
    let session_id = session_id.to_string();
    tokio::spawn(async move {
        let template = crate::title::load_rename_prompt_template(&paths);
        match crate::title::generate_title(&binding, &template, &prompt).await {
            Ok(title) => notify(UiEvent::SessionTitleUpdated {
                session_id,
                title,
                fallback,
            }),
            Err(err) => eprintln!("auto title failed for {session_id}: {err}"),
        }
    });
}

async fn run_loop(
    paths: AppPaths,
    notify: Notify,
    handle: Arc<RunHandle>,
    request: RunRequest,
    resolver: Resolver,
) {
    let RunRequest {
        session_id,
        workspace,
        mut history,
        mut text,
        mut images,
        config: initial_config,
        model_config: _,
        disabled_mcps: _,
        disabled_skills: _,
    } = request;

    let mut last_aborted = false;
    let mut last_error: Option<String> = None;
    let mut stream_stall_retries: u32 = 0;
    // Goal injected into the most recent turn; used to avoid clearing a goal that was set
    // after that turn started.
    let mut applied_goal: Option<String> = None;

    'turns: loop {
        // A replacement requested before this turn started simply becomes this turn's text.
        {
            let mut state = match handle.state.lock() {
                Ok(state) => state,
                Err(_) => break,
            };
            if let Some((next, keep_queue)) = state.take_interrupt() {
                let had_queue = !state.queue.is_empty();
                if !keep_queue {
                    state.queue.clear();
                    state.editing = None;
                }
                state.aborted = false;
                let (queue, editing) = state.snapshot();
                drop(state);
                if had_queue && !keep_queue {
                    notify(UiEvent::QueueChanged {
                        session_id: session_id.clone(),
                        queue,
                        editing,
                    });
                }
                text = next;
                images.clear();
            } else {
                state.aborted = false;
            }
        }

        // Resolve model and thinking level fresh for every turn so switching them in the UI
        // takes effect from the next turn onward without disturbing the current one.
        let turn_config = {
            let base = handle
                .config
                .lock()
                .map(|config| config.clone())
                .unwrap_or_else(|_| initial_config.clone());
            let session_config = handle
                .model_config
                .lock()
                .map(|config| config.clone())
                .unwrap_or_default();
            let mut effective = base;
            effective.apply_session_model_config(&session_config);
            effective
        };
        let binding = match resolver(&turn_config) {
            Ok(binding) => binding,
            Err(error) => {
                notify(UiEvent::RunFailed {
                    session_id,
                    error,
                });
                return;
            }
        };
        let resolved = &binding;

        // Build fresh context every turn so skill/memory edits and MCP settings apply immediately.
        let model_label = resolved.model.id.clone();
        let disabled_mcps = handle
            .disabled_mcps
            .lock()
            .map(|guard| guard.clone())
            .unwrap_or_default();
        let mcp_config = crate::mcp::load_codebuddy_config(&paths);
        let active_mcp_servers = mcp_config.active_servers(&disabled_mcps);
        let goal = handle.goal.lock().ok().and_then(|slot| slot.clone());
        applied_goal = goal.clone();
        let disabled_skills = handle
            .disabled_skills
            .lock()
            .map(|guard| guard.clone())
            .unwrap_or_default();
        let system_prompt = assemble_system_prompt_for_session(
            &paths,
            &workspace,
            &model_label,
            &active_mcp_servers,
            goal.as_deref(),
            &disabled_skills,
            &session_id,
        );
        let mut tools = build_tools(&paths, &workspace, &notify, &session_id);
        tools.extend(
            crate::mcp::connect_enabled_tools(&mcp_config, &disabled_mcps, Some(&workspace)).await,
        );

        // Keep the visible transcript complete, but only send the active context that fits the
        // selected model's context-window budget. The LLM-boundary converter re-fits the request
        // before every model call, so mid-turn tool loops and steering stay inside the budget
        // too; the initial trim below only seeds the agent with what fits right now.
        let model_key = format!("{}/{}", resolved.model.provider, resolved.model.id);
        let budget = turn_config.context_window_budget(&model_key, resolved.model.context_window);
        let replay_thinking = rpi_ai::model::prior_reasoning_is_replayed(&resolved.model);
        let overhead = if budget > 0 {
            estimate_static_overhead_tokens_filtered(
                &paths,
                &workspace,
                &model_label,
                &active_mcp_servers,
                goal.as_deref(),
                &disabled_skills,
            )
        } else {
            0
        };
        // Automatic compaction: before sending a request that would cross the context budget
        // threshold, summarize the active transcript so later requests start from a checkpoint
        // instead of relying only on trimming. Failures fall back to budget trimming below.
        if budget > 0 && crate::compact::has_compactable_content(&history) {
            let pending_message = AgentMessage::User(UserMessage::new(
                crate::image::user_content_with_images(&text, &images),
                crate::util::now_ms(),
            ));
            let pending_tokens = crate::session::estimate_message_tokens_with_replay(
                &pending_message,
                replay_thinking,
            );
            let before_tokens = crate::session::context_tokens_with_overhead_for(
                &history,
                None,
                overhead,
                replay_thinking,
            );
            if crate::compact::should_auto_compact(
                before_tokens.saturating_add(pending_tokens),
                budget,
            ) {
                notify(UiEvent::CompactionStarted {
                    session_id: session_id.clone(),
                    auto: true,
                });
                let active_len = crate::compact::active_context_messages(&history).len();
                let outcome = crate::compact::summarize(
                    &binding,
                    crate::compact::active_context_messages(&history),
                    goal.as_deref(),
                    Some(crate::compact::AUTO_COMPACTION_INSTRUCTIONS),
                )
                .await;
                match outcome {
                    Ok(summary) => {
                        let now = crate::util::now_ms();
                        let data = serde_json::json!({
                            "auto": true,
                            "compacted_at": now,
                            "messages_compacted": active_len,
                            "before_tokens": before_tokens,
                        });
                        history.push(crate::compact::compaction_summary_message(
                            &summary, data, now,
                        ));
                        let after_tokens = crate::session::context_tokens_with_overhead_for(
                            &history,
                            None,
                            overhead,
                            replay_thinking,
                        );
                        notify(UiEvent::Compacted {
                            session_id: session_id.clone(),
                            messages: Some(history.clone()),
                            before_tokens,
                            after_tokens,
                            updated_at: 0,
                            error: None,
                            auto: true,
                        });
                    }
                    Err(error) => {
                        notify(UiEvent::Compacted {
                            session_id: session_id.clone(),
                            messages: None,
                            before_tokens,
                            after_tokens: 0,
                            updated_at: 0,
                            error: Some(error),
                            auto: true,
                        });
                    }
                }
            }
        }
        let visible_history = history.clone();
        let model_history = crate::compact::fit_messages_to_budget_for(
            &history,
            budget,
            overhead,
            replay_thinking,
        );
        let model_history_len = model_history.len();

        let provider = resolved.provider.clone();
        let stream_fn = rpi_agent::async_stream_fn(move |model, ctx, opts| {
            let provider = provider.clone();
            let model = model.clone();
            let ctx = ctx.clone();
            let opts = opts.clone();
            Box::pin(async move { provider.stream_simple(&model, &ctx, &opts).await })
        });
        let agent = match AgentBuilder::new()
            .model(resolved.model.clone())
            .thinking_level(resolved.thinking_level)
            .system_prompt(system_prompt)
            .tools(tools)
            .messages(model_history)
            .convert_to_llm(crate::compact::convert_to_llm_with_budget(
                budget,
                overhead,
                replay_thinking,
            ))
            .async_stream_fn(stream_fn)
            .session_id(session_id.clone())
            .build()
        {
            Ok(agent) => agent,
            Err(err) => {
                notify(UiEvent::RunFailed {
                    session_id,
                    error: format!("无法创建智能体：{err}"),
                });
                return;
            }
        };
        if let Ok(mut slot) = handle.agent.lock() {
            *slot = Some(agent.clone());
        }

        // Replacement requested while the agent was being built: skip this turn.
        {
            let mut state = match handle.state.lock() {
                Ok(state) => state,
                Err(_) => break,
            };
            if let Some((next, keep_queue)) = state.take_interrupt() {
                let had_queue = !state.queue.is_empty();
                if !keep_queue {
                    state.queue.clear();
                    state.editing = None;
                }
                let (queue, editing) = state.snapshot();
                drop(state);
                if let Ok(mut slot) = handle.agent.lock() {
                    *slot = None;
                }
                if had_queue && !keep_queue {
                    notify(UiEvent::QueueChanged {
                        session_id: session_id.clone(),
                        queue,
                        editing,
                    });
                }
                text = next;
                images.clear();
                continue 'turns;
            }
        }

        let turn_images = std::mem::take(&mut images);
        notify(UiEvent::TurnStarted {
            session_id: session_id.clone(),
            text: text.clone(),
        });

        // First message of a new session: ask the model for a short title in parallel with the
        // turn, using the editable rename Markdown template (`rename.md`).
        spawn_auto_title(
            &paths,
            &notify,
            &session_id,
            &binding,
            &visible_history,
            &text,
        );

        let mut rx = agent.subscribe();
        let prompt_result = {
            let content = crate::image::user_content_with_images(&text, &turn_images);
            let prompt_message = AgentMessage::User(UserMessage::new(
                content,
                crate::util::now_ms(),
            ));
            let mut prompt = Box::pin(agent.prompt_message(prompt_message));
            let mut rx_open = true;
            loop {
                tokio::select! {
                    biased;
                    result = &mut prompt => break result,
                    event = rx.recv(), if rx_open => {
                        match event {
                            Ok(event) => notify(UiEvent::Agent {
                                session_id: session_id.clone(),
                                event,
                            }),
                            Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                            Err(tokio::sync::broadcast::error::RecvError::Closed) => rx_open = false,
                        }
                    }
                }
            }
        };
        // Forward events that were buffered while the prompt was settling.
        while let Ok(event) = rx.try_recv() {
            notify(UiEvent::Agent {
                session_id: session_id.clone(),
                event,
            });
        }

        let state = agent.state();
        // The agent only ran on the budget-trimmed model history (the converter trims the provider
        // request further without touching the agent state); append the messages it added to the
        // full visible transcript so nothing disappears from the UI or session file.
        let tail = if state.messages.len() >= model_history_len {
            state.messages[model_history_len..].to_vec()
        } else {
            state.messages.clone()
        };
        let mut messages = visible_history;
        messages.extend(tail);
        let last_assistant = messages.iter().rev().find_map(|message| match message {
            AgentMessage::Assistant(assistant) => Some(assistant.as_ref()),
            _ => None,
        });
        let aborted = match &prompt_result {
            Err(rpi_agent::AgentError::Abort) => true,
            _ => messages.last().is_some_and(|message| {
                matches!(message, AgentMessage::Assistant(assistant) if assistant.stop_reason == StopReason::Aborted)
            }),
        };
        let mut turn_error: Option<String> = match &prompt_result {
            Err(rpi_agent::AgentError::Abort) => None,
            Err(err) => Some(format!("智能体运行出错：{err}")),
            Ok(()) => last_assistant.and_then(|assistant| {
                if assistant.stop_reason == StopReason::Error {
                    Some(
                        assistant
                            .error_message
                            .clone()
                            .unwrap_or_else(|| "模型请求失败".to_string()),
                    )
                } else {
                    None
                }
            }),
        };
        if aborted && turn_error.is_some() {
            turn_error = None;
        }
        let stream_stalled = !aborted && turn_error.as_deref().is_some_and(is_stream_stall_error);
        if turn_error.is_none() {
            stream_stall_retries = 0;
        }
        if let Ok(mut slot) = handle.agent.lock() {
            *slot = None;
        }

        notify(UiEvent::TurnSettled {
            session_id: session_id.clone(),
            messages: messages.clone(),
            aborted,
            error: turn_error.clone(),
        });
        history = messages;

        last_aborted = aborted;
        last_error = turn_error.clone();

        enum NextStep {
            ContinueTurns,
            WaitForEdit,
            NextTurn(String),
            Done,
        }
        let mut next: Option<String> = None;
        loop {
            let step = {
                let mut guard = handle.state.lock().ok();
                let Some(state) = guard.as_deref_mut() else {
                    break;
                };
                // "中断并发送": replace whatever was running with the new message.
                if let Some((replacement, keep_queue)) = state.take_interrupt() {
                    let had_queue = !state.queue.is_empty();
                    if !keep_queue {
                        state.queue.clear();
                        state.editing = None;
                    }
                    let (queue, editing) = state.snapshot();
                    drop(guard);
                    if had_queue && !keep_queue {
                        notify(UiEvent::QueueChanged {
                            session_id: session_id.clone(),
                            queue,
                            editing,
                        });
                    }
                    text = replacement;
                    NextStep::ContinueTurns
                } else if stream_stalled
                    && !state.aborted
                    && stream_stall_retries < STREAM_STALL_MAX_RETRIES
                {
                    // The model stream stalled (SSE idle timeout): retry automatically by sending
                    // the continuation prompt as the next user turn, keeping the rest of the queue.
                    stream_stall_retries += 1;
                    state.aborted = false;
                    drop(guard);
                    text = STREAM_STALL_CONTINUE_PROMPT.to_string();
                    images.clear();
                    NextStep::ContinueTurns
                } else if state.aborted || aborted || turn_error.is_some() {
                    // Stop pressed, aborted turn, or provider error: do not continue with the queue.
                    let had_queue = !state.queue.is_empty();
                    state.queue.clear();
                    state.editing = None;
                    state.aborted = false;
                    let queue = state.texts();
                    drop(guard);
                    if had_queue {
                        notify(UiEvent::QueueChanged {
                            session_id: session_id.clone(),
                            queue,
                            editing: None,
                        });
                    }
                    NextStep::Done
                } else if state.holding_front_for_edit() {
                    // The front queued message is being edited: hold it back and keep the run open
                    // until the edit is saved/cancelled or the run is stopped.
                    NextStep::WaitForEdit
                } else if let Some((next_text, queue)) = state.pop_next() {
                    // Queued follow-up message becomes the next turn.
                    let editing = state.editing;
                    drop(guard);
                    notify(UiEvent::QueueChanged {
                        session_id: session_id.clone(),
                        queue,
                        editing,
                    });
                    NextStep::NextTurn(next_text)
                } else {
                    NextStep::Done
                }
            };
            match step {
                NextStep::ContinueTurns => continue 'turns,
                NextStep::WaitForEdit => {
                    tokio::time::sleep(std::time::Duration::from_millis(40)).await;
                }
                NextStep::NextTurn(next_text) => {
                    next = Some(next_text);
                    break;
                }
                NextStep::Done => break,
            }
        }
        match next {
            Some(next_text) => {
                text = next_text;
                continue 'turns;
            }
            None => break,
        }
    }

    // A goal steers one run; clear it after a successful run so later turns do not keep
    // injecting a completed objective. Emit the clear before RunFinished so the daemon
    // persists the cleared goal before the run is marked complete.
    if !last_aborted && last_error.is_none() {
        let cleared_goal = handle
            .goal
            .lock()
            .ok()
            .and_then(|mut slot| {
                if *slot == applied_goal && slot.is_some() {
                    slot.take()
                } else {
                    None
                }
            });
        if let Some(goal) = cleared_goal {
            notify(UiEvent::SessionGoalCleared {
                session_id: session_id.clone(),
                goal,
            });
        }
    }
    notify(UiEvent::RunFinished {
        session_id,
        messages: history,
        aborted: last_aborted,
        error: last_error,
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn queue_state_append_cancel_and_replace() {
        let mut state = QueueState::default();
        assert_eq!(state.push("one".into()), vec!["one"]);
        assert_eq!(state.push("two".into()), vec!["one", "two"]);
        assert_eq!(state.cancel(0), Some(vec!["two".to_string()]));
        assert_eq!(state.cancel(5), None);
        assert_eq!(state.take_interrupt(), None);
        assert!(state.request_replace("now".into()));
        assert_eq!(state.texts(), Vec::<String>::new());
        let (next, keep) = state.take_interrupt().unwrap();
        assert_eq!(next, "now");
        assert!(!keep);
        assert_eq!(state.push("three".into()), vec!["three"]);
        let (next, rest) = state.pop_next().unwrap();
        assert_eq!(next, "three");
        assert!(rest.is_empty());
        assert!(state.pop_next().is_none());
        state.push("four".into());
        assert!(state.request_abort().is_empty());
        assert!(state.aborted);
        assert!(state.texts().is_empty());
    }

    #[test]
    fn queue_state_keeps_edits_and_interrupts_in_order() {
        let mut state = QueueState::default();
        state.push("one".into());
        state.push("two".into());
        state.push("three".into());

        // Editing the front message holds it back from auto-send until committed.
        assert!(state.begin_edit(0, "one"));
        assert!(!state.begin_edit(0, "stale"));
        assert!(state.pop_next().is_none());
        assert!(state.holding_front_for_edit());
        let (queue, editing) = state.commit_edit(0, "ONE".into()).unwrap();
        assert_eq!(queue, vec!["ONE", "two", "three"]);
        assert_eq!(editing, None);
        assert!(!state.holding_front_for_edit());

        // Editing a later message survives removals before it.
        assert!(state.begin_edit(1, "two"));
        let (removed, queue, editing) = state.take(0).unwrap();
        assert_eq!(removed, "ONE");
        assert_eq!(queue, vec!["two", "three"]);
        assert_eq!(editing, Some(0));

        // Interrupting with a queued message keeps the remaining queue.
        state.push("four".into());
        let (_, queue, editing) = state.interrupt_queued(0).unwrap();
        assert_eq!(queue, vec!["three", "four"]);
        assert_eq!(editing, None);
        let (replacement, keep) = state.take_interrupt().unwrap();
        assert_eq!(replacement, "two");
        assert!(keep);

        // Steering without an active agent moves the item to the front.
        let (moved, queue, _) = state.move_to_front(1).unwrap();
        assert_eq!(moved, "four");
        assert_eq!(queue, vec!["four", "three"]);
        state.cancel_edit();
        assert!(state.editing.is_none());
    }

    #[test]
    fn active_tools_include_file_shell_and_memory() {
        let names = active_tool_names();
        assert!(names.contains(&"read"));
        assert!(names.contains(&"write"));
        assert!(names.contains(&"edit"));
        assert!(names.contains(&"memory_read"));
        assert!(names.contains(&"memory_write"));
        assert!(names.contains(&"memory_delete"));
        assert!(names.contains(&"memory_list"));
        #[cfg(windows)]
        {
            if crate::tools::fastsh_available() {
                assert!(names.contains(&"fastsh"));
                assert!(!names.contains(&"bash"));
                assert!(!names.contains(&"powershell"));
            } else {
                assert!(names.contains(&"bash"));
                assert!(names.contains(&"powershell"));
            }
        }
        #[cfg(not(windows))]
        assert!(names.contains(&"bash"));
    }

    #[test]
    fn assemble_system_prompt_reads_skill_memory_and_instructions() {
        let root = std::env::temp_dir().join(format!(
            "1z-prompt-test-{}",
            crate::util::new_id("t")
        ));
        let workspace = root.join("ws");
        std::fs::create_dir_all(&workspace).unwrap();
        let paths = AppPaths::at(root.join("home"));
        crate::skills::create_skill(
            &workspace.join(".agents").join("skills"),
            "deploy",
            "Deploy the app",
            "Run deploy.sh",
        )
        .unwrap();
        crate::memory::write_memory(
            &crate::memory::memory_dir_for(
                &paths,
                &workspace,
                crate::memory::MemoryScope::User,
            ),
            "prefer_chinese",
            "---\nname: Prefer Chinese replies\n---\n\nPrefer Chinese replies\n",
            None,
        )
        .unwrap();
        std::fs::write(workspace.join("AGENTS.md"), "Always run cargo test.").unwrap();
        let prompt = assemble_system_prompt(&paths, &workspace, "hy4-flash");
        assert!(prompt.contains("Model: hy4-flash"));
        assert!(prompt.contains("Prefer Chinese replies"));
        assert!(prompt.contains("Always run cargo test."));
        assert!(prompt.contains("<name>deploy</name>"));
        assert!(prompt.contains("## Tools"));

        // A user-level template overrides the repository template without rebuilding or restarting.
        std::fs::create_dir_all(&paths.home).unwrap();
        std::fs::write(
            paths.home.join("system.md"),
            "CUSTOM TEMPLATE\n\n{{environment}}\n\n{{memory}}\n\n{{project_instructions}}\n\n{{skills}}\n",
        )
        .unwrap();
        let custom = assemble_system_prompt(&paths, &workspace, "hy4-flash");
        assert!(custom.starts_with("CUSTOM TEMPLATE"));
        assert!(!custom.contains("You are 1z"));
        assert!(custom.contains("Model: hy4-flash"));
        assert!(custom.contains("Prefer Chinese replies"));
        assert!(custom.contains("Always run cargo test."));
        assert!(custom.contains("<name>deploy</name>"));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn service_queue_operations_require_a_running_session() {
        let paths = AppPaths::at(std::env::temp_dir().join(format!(
            "1z-agent-test-{}",
            crate::util::new_id("t")
        )));
        let service = AgentService::new(paths, |_| {}).unwrap();
        assert!(!service.is_running("missing"));
        assert!(service.queue_message("missing", "hi".into()).is_err());
        assert!(service.cancel_queued("missing", 0).is_err());
        assert!(service.steer_queued("missing", 0).is_err());
        assert!(service.interrupt_queued("missing", 0).is_err());
        assert!(service.begin_edit_queued("missing", 0, "hi").is_err());
        assert!(service.commit_edit_queued("missing", 0, "hi".into()).is_err());
        assert!(service.cancel_edit_queued("missing").is_err());
        assert!(service.abort("missing").is_err());
        assert!(service.interrupt_and_send("missing", "hi".into()).is_err());
    }

    // ---- end-to-end runs against the deterministic faux provider ------------------------

    use rpi_ai::providers::faux::{FauxProvider, FauxScript};
    use std::path::Path;
    use std::sync::mpsc::{channel, Receiver, RecvTimeoutError};
    use std::time::{Duration, Instant};

    fn temp_workspace(tag: &str) -> (AppPaths, PathBuf) {
        let root = std::env::temp_dir().join(format!(
            "1z-agent-it-{tag}-{}",
            crate::util::new_id("t")
        ));
        let workspace = root.join("ws");
        std::fs::create_dir_all(&workspace).unwrap();
        (AppPaths::at(root.join("home")), workspace)
    }

    fn faux_binding(script: FauxScript) -> RunBinding {
        let provider = FauxProvider::new(script);
        let model = provider.default_model().clone();
        RunBinding {
            provider,
            model,
            thinking_level: rpi_ai::ThinkingLevel::Off,
        }
    }

    /// Test wrapper around two faux scripts: requests that carry the rename template (the
    /// `<user_message>` marker) go to `title`, everything else to `main`. Its id is not `faux`,
    /// so the automatic title request is enabled.
    struct TitleAwareProvider {
        main: Arc<FauxProvider>,
        title: Arc<FauxProvider>,
    }

    #[async_trait::async_trait]
    impl rpi_ai::Provider for TitleAwareProvider {
        fn id(&self) -> &str {
            "title-aware-test"
        }
        fn models(&self) -> &[rpi_ai::Model] {
            self.main.models()
        }
        async fn stream_simple(
            &self,
            model: &rpi_ai::Model,
            ctx: &rpi_ai::types::Context,
            opts: &rpi_ai::provider::SimpleStreamOptions,
        ) -> rpi_ai::AssistantMessageEventStream {
            let is_title = ctx.messages.iter().any(|message| match message {
                rpi_ai::types::Message::User(user) => match &user.content {
                    rpi_ai::types::UserContent::Text(text) => {
                        text.contains("<user_message>") || text.starts_with("CUSTOM RENAME")
                    }
                    _ => false,
                },
                _ => false,
            });
            if is_title {
                self.title.stream_simple(model, ctx, opts).await
            } else {
                self.main.stream_simple(model, ctx, opts).await
            }
        }
    }

    fn title_aware_binding(main_script: FauxScript, title_script: FauxScript) -> RunBinding {
        let main = FauxProvider::new(main_script);
        let model = main.default_model().clone();
        let title = FauxProvider::new(title_script);
        let provider = Arc::new(TitleAwareProvider { main, title });
        RunBinding {
            provider,
            model,
            thinking_level: rpi_ai::ThinkingLevel::Off,
        }
    }

    fn start(
        service: &AgentService,
        workspace: &Path,
        session_id: &str,
        text: &str,
        history: Vec<AgentMessage>,
    ) {
        service
            .start_run(RunRequest {
                session_id: session_id.into(),
                workspace: workspace.to_path_buf(),
                history,
                text: text.into(),
                images: Vec::new(),
                config: AppConfig::default(),
                model_config: SessionModelConfig::default(),
                disabled_mcps: Vec::new(),
                disabled_skills: Vec::new(),
            })
            .unwrap();
    }

    fn assistant_text(message: &AgentMessage) -> String {
        match message {
            AgentMessage::Assistant(assistant) => assistant
                .content
                .iter()
                .filter_map(|block| match block {
                    rpi_ai::types::Content::Text(text) => Some(text.text.as_str()),
                    _ => None,
                })
                .collect(),
            _ => String::new(),
        }
    }

    fn user_text(message: &AgentMessage) -> String {
        match message {
            AgentMessage::User(user) => match &user.content {
                rpi_ai::types::UserContent::Text(text) => text.clone(),
                _ => String::new(),
            },
            _ => String::new(),
        }
    }

    fn service_with(paths: &AppPaths, binding: RunBinding) -> (AgentService, Receiver<UiEvent>) {
        let (tx, rx) = channel();
        let service = AgentService::with_resolver(
            paths.clone(),
            move |event| {
                let _ = tx.send(event);
            },
            move |_| Ok(binding.clone()),
        )
        .unwrap();
        (service, rx)
    }

    fn wait_finished(
        rx: &Receiver<UiEvent>,
        timeout: Duration,
        mut on_event: impl FnMut(&UiEvent),
    ) -> Vec<UiEvent> {
        let deadline = Instant::now() + timeout;
        let mut events = Vec::new();
        while let Some(remaining) = deadline.checked_duration_since(Instant::now()) {
            match rx.recv_timeout(remaining.min(Duration::from_millis(200))) {
                Ok(event) => {
                    on_event(&event);
                    let finished = matches!(
                        event,
                        UiEvent::RunFinished { .. } | UiEvent::RunFailed { .. }
                    );
                    events.push(event);
                    if finished {
                        break;
                    }
                }
                Err(RecvTimeoutError::Timeout) => continue,
                Err(RecvTimeoutError::Disconnected) => break,
            }
        }
        events
    }

    fn turn_texts(events: &[UiEvent]) -> Vec<String> {
        events
            .iter()
            .filter_map(|event| match event {
                UiEvent::TurnStarted { text, .. } => Some(text.clone()),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn runs_a_turn_and_reports_events() {
        let (paths, workspace) = temp_workspace("basic");
        let binding = faux_binding(FauxScript::new().with_text("Hello from faux"));
        let (service, rx) = service_with(&paths, binding);
        start(&service, &workspace, "s1", "hi", Vec::new());
        let events = wait_finished(&rx, Duration::from_secs(10), |_| {});
        assert!(
            matches!(events.first(), Some(UiEvent::TurnStarted { text, .. }) if text == "hi"),
            "first event should be TurnStarted"
        );
        assert!(events
            .iter()
            .any(|event| matches!(event, UiEvent::Agent { event: AgentEvent::MessageUpdate { .. }, .. })));
        let (messages, aborted, error) = events
            .iter()
            .rev()
            .find_map(|event| match event {
                UiEvent::RunFinished {
                    messages,
                    aborted,
                    error,
                    ..
                } => Some((messages.clone(), *aborted, error.clone())),
                _ => None,
            })
            .expect("RunFinished should be emitted");
        assert!(!aborted);
        assert!(error.is_none());
        assert_eq!(messages.len(), 2);
        assert_eq!(user_text(&messages[0]), "hi");
        assert!(assistant_text(&messages[1]).contains("Hello from faux"));

        // The run entry is removed once the run settles.
        let deadline = Instant::now() + Duration::from_secs(2);
        while service.is_running("s1") && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(!service.is_running("s1"));
        let _ = std::fs::remove_dir_all(paths.home.parent().unwrap());
    }

    #[test]
    fn queued_message_runs_after_current_turn_without_aborting() {
        let (paths, workspace) = temp_workspace("queue");
        let long = "streaming words ".repeat(12);
        let script = FauxScript::new()
            .with_tokens_per_second(80.0)
            .with_text(long)
            .with_text("SECOND REPLY");
        let binding = faux_binding(script);
        let (service, rx) = service_with(&paths, binding);
        start(&service, &workspace, "s2", "first prompt", Vec::new());

        let mut queued = false;
        let events = wait_finished(&rx, Duration::from_secs(15), |event| {
            let is_update = matches!(
                event,
                UiEvent::Agent {
                    event: AgentEvent::MessageUpdate { .. },
                    ..
                }
            );
            if is_update && !queued {
                service
                    .queue_message("s2", "second prompt".into())
                    .unwrap();
                queued = true;
            }
        });
        assert!(queued, "test never observed a streaming update");
        assert_eq!(
            turn_texts(&events),
            vec!["first prompt".to_string(), "second prompt".to_string()]
        );
        let queue_states: Vec<Vec<String>> = events
            .iter()
            .filter_map(|event| match event {
                UiEvent::QueueChanged { queue, .. } => Some(queue.clone()),
                _ => None,
            })
            .collect();
        assert!(queue_states.contains(&vec!["second prompt".to_string()]));
        assert!(queue_states.last().is_some_and(|queue| queue.is_empty()));

        let settled: Vec<(bool, Option<String>)> = events
            .iter()
            .filter_map(|event| match event {
                UiEvent::TurnSettled {
                    aborted, error, ..
                } => Some((*aborted, error.clone())),
                _ => None,
            })
            .collect();
        assert_eq!(settled.len(), 2, "both turns should settle");
        assert!(settled.iter().all(|(aborted, error)| !*aborted && error.is_none()));

        let messages = events
            .iter()
            .rev()
            .find_map(|event| match event {
                UiEvent::RunFinished { messages, .. } => Some(messages.clone()),
                _ => None,
            })
            .unwrap();
        assert_eq!(messages.len(), 4);
        assert_eq!(user_text(&messages[0]), "first prompt");
        assert!(assistant_text(&messages[1]).contains("streaming words"));
        assert_eq!(user_text(&messages[2]), "second prompt");
        assert!(assistant_text(&messages[3]).contains("SECOND REPLY"));
        let _ = std::fs::remove_dir_all(paths.home.parent().unwrap());
    }

    #[test]
    fn steered_queued_message_joins_the_current_turn() {
        let (paths, workspace) = temp_workspace("steer");
        let script = FauxScript::new()
            .with_tokens_per_second(80.0)
            .with_text("first slow answer ".repeat(6))
            .with_text("STEERED REPLY");
        let binding = faux_binding(script);
        let (service, rx) = service_with(&paths, binding);
        start(&service, &workspace, "s-steer", "first prompt", Vec::new());

        let mut steered = false;
        let events = wait_finished(&rx, Duration::from_secs(15), |event| {
            let is_update = matches!(
                event,
                UiEvent::Agent {
                    event: AgentEvent::MessageUpdate { .. },
                    ..
                }
            );
            if is_update && !steered {
                service
                    .queue_message("s-steer", "steer prompt".into())
                    .unwrap();
                service.steer_queued("s-steer", 0).unwrap();
                steered = true;
            }
        });
        assert!(steered, "test never observed a streaming update");
        // Steering joins the running turn instead of starting another one.
        assert_eq!(turn_texts(&events), vec!["first prompt".to_string()]);
        let queue_states: Vec<Vec<String>> = events
            .iter()
            .filter_map(|event| match event {
                UiEvent::QueueChanged { queue, .. } => Some(queue.clone()),
                _ => None,
            })
            .collect();
        assert!(queue_states.contains(&vec!["steer prompt".to_string()]));
        assert!(queue_states.last().is_some_and(|queue| queue.is_empty()));
        assert!(
            events.iter().any(|event| matches!(
                event,
                UiEvent::Steered {
                    session_id,
                    message
                } if session_id == "s-steer" && user_text(message) == "steer prompt"
            )),
            "steering should announce the message immediately for the UI"
        );
        let messages = events
            .iter()
            .rev()
            .find_map(|event| match event {
                UiEvent::RunFinished { messages, .. } => Some(messages.clone()),
                _ => None,
            })
            .unwrap();
        let users: Vec<String> = messages
            .iter()
            .map(user_text)
            .filter(|text| !text.is_empty())
            .collect();
        assert_eq!(users, vec!["first prompt", "steer prompt"]);
        assert_eq!(messages.len(), 4);
        assert!(assistant_text(&messages[1]).contains("first slow answer"));
        assert!(assistant_text(&messages[3]).contains("STEERED REPLY"));
        let _ = std::fs::remove_dir_all(paths.home.parent().unwrap());
    }

    #[test]
    fn steered_message_is_injected_before_the_next_model_request() {
        let (paths, workspace) = temp_workspace("steer-after-tool");
        std::fs::write(workspace.join("README.md"), "hello from readme").unwrap();
        let seen = Arc::new(Mutex::new(false));
        let seen_next = seen.clone();
        let script = FauxScript::new().with_tokens_per_second(30.0);
        script.set_responses(vec![
            rpi_ai::providers::faux::FauxStep::message(
                rpi_ai::providers::faux::faux_assistant_message(
                    vec![
                        rpi_ai::providers::faux::FauxBlock::text("reading the file ".repeat(12)),
                        rpi_ai::providers::faux::FauxBlock::tool_call(
                            "read",
                            serde_json::json!({"path": "README.md"}),
                        ),
                    ],
                    rpi_ai::types::StopReason::ToolUse,
                ),
            ),
            rpi_ai::providers::faux::FauxStep::factory(move |ctx| {
                let injected = ctx.messages.iter().any(|message| match message {
                    rpi_ai::types::Message::User(user) => match &user.content {
                        rpi_ai::types::UserContent::Text(text) => text == "steer after tool",
                        _ => false,
                    },
                    _ => false,
                });
                if let Ok(mut slot) = seen_next.lock() {
                    *slot = injected;
                }
                rpi_ai::providers::faux::faux_assistant_message(
                    "STEERED AFTER TOOL",
                    rpi_ai::types::StopReason::Stop,
                )
            }),
        ]);
        let binding = faux_binding(script);
        let (service, rx) = service_with(&paths, binding);
        start(&service, &workspace, "s-steer-tool", "read the file", Vec::new());

        let mut steered = false;
        let events = wait_finished(&rx, Duration::from_secs(15), |event| {
            let is_update = matches!(
                event,
                UiEvent::Agent {
                    event: AgentEvent::MessageUpdate { .. },
                    ..
                }
            );
            if is_update && !steered {
                service
                    .queue_message("s-steer-tool", "steer after tool".into())
                    .unwrap();
                service.steer_queued("s-steer-tool", 0).unwrap();
                steered = true;
            }
        });
        assert!(steered, "test never observed a streaming update");
        assert_eq!(
            turn_texts(&events),
            vec!["read the file".to_string()],
            "steering must not start another turn"
        );
        assert!(
            *seen.lock().unwrap(),
            "the steered message must reach the next model request in the same turn"
        );
        let messages = events
            .iter()
            .rev()
            .find_map(|event| match event {
                UiEvent::RunFinished { messages, .. } => Some(messages.clone()),
                _ => None,
            })
            .unwrap();
        let steer_index = messages
            .iter()
            .position(|message| user_text(message) == "steer after tool")
            .expect("steered user message persisted in the transcript");
        assert!(matches!(
            messages.get(steer_index - 1),
            Some(AgentMessage::ToolResult(_))
        ));
        assert!(assistant_text(&messages[steer_index + 1]).contains("STEERED AFTER TOOL"));
        let _ = std::fs::remove_dir_all(paths.home.parent().unwrap());
    }

    #[test]
    fn editing_a_queued_message_holds_it_until_saved() {
        let (paths, workspace) = temp_workspace("edit");
        let script = FauxScript::new()
            .with_tokens_per_second(80.0)
            .with_text("first slow answer ".repeat(6))
            .with_text("EDITED REPLY");
        let binding = faux_binding(script);
        let (service, rx) = service_with(&paths, binding);
        start(&service, &workspace, "s-edit", "first prompt", Vec::new());

        let mut queued = false;
        let mut committed = false;
        let events = wait_finished(&rx, Duration::from_secs(15), |event| {
            match event {
                UiEvent::Agent {
                    event: AgentEvent::MessageUpdate { .. },
                    ..
                } if !queued => {
                    service
                        .queue_message("s-edit", "second prompt".into())
                        .unwrap();
                    service
                        .begin_edit_queued("s-edit", 0, "second prompt")
                        .unwrap();
                    queued = true;
                }
                UiEvent::TurnSettled { .. } if queued && !committed => {
                    // The run must stay alive while the front queued message is being edited.
                    std::thread::sleep(Duration::from_millis(120));
                    assert!(service.is_running("s-edit"), "run waits for the pending edit");
                    service
                        .commit_edit_queued("s-edit", 0, "edited prompt".into())
                        .unwrap();
                    committed = true;
                }
                _ => {}
            }
        });
        assert!(committed, "the edit was never committed");
        assert_eq!(
            turn_texts(&events),
            vec!["first prompt".to_string(), "edited prompt".to_string()]
        );
        let messages = events
            .iter()
            .rev()
            .find_map(|event| match event {
                UiEvent::RunFinished { messages, .. } => Some(messages.clone()),
                _ => None,
            })
            .unwrap();
        let users: Vec<String> = messages
            .iter()
            .map(user_text)
            .filter(|text| !text.is_empty())
            .collect();
        assert_eq!(users, vec!["first prompt", "edited prompt"]);
        assert!(messages.iter().all(|message| user_text(message) != "second prompt"));
        assert!(assistant_text(messages.last().unwrap()).contains("EDITED REPLY"));
        let _ = std::fs::remove_dir_all(paths.home.parent().unwrap());
    }

    #[test]
    fn interrupt_queued_message_keeps_other_queued_messages() {
        let (paths, workspace) = temp_workspace("interrupt-queued");
        let script = FauxScript::new()
            .with_tokens_per_second(60.0)
            .with_text("slow slow slow ".repeat(20))
            .with_text("FIRST QUEUED REPLY")
            .with_text("SECOND QUEUED REPLY");
        let binding = faux_binding(script);
        let (service, rx) = service_with(&paths, binding);
        start(&service, &workspace, "s-iq", "original prompt", Vec::new());

        let mut interrupted = false;
        let events = wait_finished(&rx, Duration::from_secs(15), |event| {
            let is_update = matches!(
                event,
                UiEvent::Agent {
                    event: AgentEvent::MessageUpdate { .. },
                    ..
                }
            );
            if is_update && !interrupted {
                service
                    .queue_message("s-iq", "queued one".into())
                    .unwrap();
                service
                    .queue_message("s-iq", "queued two".into())
                    .unwrap();
                service.interrupt_queued("s-iq", 0).unwrap();
                interrupted = true;
            }
        });
        assert!(interrupted, "test never observed a streaming update");
        assert_eq!(
            turn_texts(&events),
            vec![
                "original prompt".to_string(),
                "queued one".to_string(),
                "queued two".to_string()
            ]
        );
        let messages = events
            .iter()
            .rev()
            .find_map(|event| match event {
                UiEvent::RunFinished { messages, .. } => Some(messages.clone()),
                _ => None,
            })
            .unwrap();
        let users: Vec<String> = messages
            .iter()
            .map(user_text)
            .filter(|text| !text.is_empty())
            .collect();
        assert_eq!(users, vec!["original prompt", "queued one", "queued two"]);
        let replies: Vec<String> = messages
            .iter()
            .filter(|message| matches!(message, AgentMessage::Assistant(_)))
            .map(assistant_text)
            .collect();
        assert!(replies.iter().any(|text| text.contains("FIRST QUEUED REPLY")));
        assert!(replies.iter().any(|text| text.contains("SECOND QUEUED REPLY")));
        let _ = std::fs::remove_dir_all(paths.home.parent().unwrap());
    }

    #[test]
    fn session_model_config_overrides_global_config_for_the_run() {
        let (paths, workspace) = temp_workspace("per-session-model");
        let default_model = faux_binding(FauxScript::new().with_text("GLOBAL MODEL REPLY"));
        let session_model = faux_binding(FauxScript::new().with_text("SESSION MODEL REPLY"));
        let (tx, rx) = channel();
        let service = AgentService::with_resolver(
            paths.clone(),
            move |event| {
                let _ = tx.send(event);
            },
            move |config| {
                if config.default_model.as_deref() == Some("session-model") {
                    Ok(session_model.clone())
                } else {
                    Ok(default_model.clone())
                }
            },
        )
        .unwrap();
        let global = AppConfig {
            default_model: Some("global-model".into()),
            ..AppConfig::default()
        };
        let mut model_config = SessionModelConfig::default();
        model_config.select_model("session-model");
        service
            .start_run(RunRequest {
                session_id: "s-per-session-model".into(),
                workspace: workspace.clone(),
                history: Vec::new(),
                text: "hello".into(),
                images: Vec::new(),
                config: global.clone(),
                model_config: model_config.clone(),
                disabled_mcps: Vec::new(),
                disabled_skills: Vec::new(),
            })
            .unwrap();
        let events = wait_finished(&rx, Duration::from_secs(15), |_| {});
        let messages = events
            .iter()
            .rev()
            .find_map(|event| match event {
                UiEvent::RunFinished { messages, .. } => Some(messages.clone()),
                _ => None,
            })
            .unwrap();
        assert!(
            assistant_text(&messages[1]).contains("SESSION MODEL REPLY"),
            "the run should use the session's model choice"
        );

        // The global config still points at its own default model.
        assert_eq!(global.default_model.as_deref(), Some("global-model"));
        let _ = std::fs::remove_dir_all(paths.home.parent().unwrap());
    }

    #[test]
    fn model_and_thinking_changes_apply_from_the_next_turn() {
        let (paths, workspace) = temp_workspace("switch");
        let long = "streaming words ".repeat(12);
        let first = faux_binding(
            FauxScript::new()
                .with_tokens_per_second(80.0)
                .with_text(long),
        );
        let second = faux_binding(FauxScript::new().with_text("SECOND MODEL REPLY"));
        let (tx, rx) = channel();
        let service = AgentService::with_resolver(
            paths.clone(),
            move |event| {
                let _ = tx.send(event);
            },
            move |config| {
                if config.default_model.as_deref() == Some("switched-model") {
                    Ok(second.clone())
                } else {
                    Ok(first.clone())
                }
            },
        )
        .unwrap();
        service
            .start_run(RunRequest {
                session_id: "s-switch".into(),
                workspace: workspace.clone(),
                history: Vec::new(),
                text: "first prompt".into(),
                images: Vec::new(),
                config: AppConfig::default(),
                model_config: SessionModelConfig::default(),
                disabled_mcps: Vec::new(),
                disabled_skills: Vec::new(),
            })
            .unwrap();

        let mut switched = false;
        let events = wait_finished(&rx, Duration::from_secs(15), |event| {
            let is_update = matches!(
                event,
                UiEvent::Agent {
                    event: AgentEvent::MessageUpdate { .. },
                    ..
                }
            );
            if is_update && !switched {
                service
                    .queue_message("s-switch", "second prompt".into())
                    .unwrap();
                let config = AppConfig {
                    default_model: Some("switched-model".into()),
                    ..AppConfig::default()
                };
                service.update_config(config);
                switched = true;
            }
        });
        assert!(switched, "test never observed a streaming update");
        assert_eq!(
            turn_texts(&events),
            vec!["first prompt".to_string(), "second prompt".to_string()]
        );
        let messages = events
            .iter()
            .rev()
            .find_map(|event| match event {
                UiEvent::RunFinished { messages, .. } => Some(messages.clone()),
                _ => None,
            })
            .unwrap();
        assert_eq!(messages.len(), 4);
        assert!(assistant_text(&messages[1]).contains("streaming words"));
        assert!(
            assistant_text(&messages[3]).contains("SECOND MODEL REPLY"),
            "the queued turn should use the updated config"
        );
        let _ = std::fs::remove_dir_all(paths.home.parent().unwrap());
    }

    #[test]
    fn interrupt_and_send_aborts_current_turn_and_runs_replacement() {
        let (paths, workspace) = temp_workspace("interrupt");
        let script = FauxScript::new()
            .with_tokens_per_second(15.0)
            .with_text("slow slow slow ".repeat(20))
            .with_text("REPLACEMENT REPLY");
        let binding = faux_binding(script);
        let (service, rx) = service_with(&paths, binding);
        start(&service, &workspace, "s3", "original prompt", Vec::new());

        let mut interrupted = false;
        let events = wait_finished(&rx, Duration::from_secs(15), |event| {
            let is_update = matches!(
                event,
                UiEvent::Agent {
                    event: AgentEvent::MessageUpdate { .. },
                    ..
                }
            );
            if is_update && !interrupted {
                service
                    .queue_message("s3", "discarded queued".into())
                    .unwrap();
                service
                    .interrupt_and_send("s3", "replacement prompt".into())
                    .unwrap();
                interrupted = true;
            }
        });
        assert!(interrupted, "test never observed a streaming update");
        assert_eq!(
            turn_texts(&events),
            vec!["original prompt".to_string(), "replacement prompt".to_string()]
        );
        let settled: Vec<(bool, Option<String>)> = events
            .iter()
            .filter_map(|event| match event {
                UiEvent::TurnSettled {
                    aborted, error, ..
                } => Some((*aborted, error.clone())),
                _ => None,
            })
            .collect();
        assert_eq!(settled.len(), 2);
        assert!(settled[0].0, "the first turn should be aborted");
        assert!(!settled[1].0, "the replacement turn should complete");

        let (messages, aborted, error) = events
            .iter()
            .rev()
            .find_map(|event| match event {
                UiEvent::RunFinished {
                    messages,
                    aborted,
                    error,
                    ..
                } => Some((messages.clone(), *aborted, error.clone())),
                _ => None,
            })
            .unwrap();
        assert!(!aborted, "the run itself completed after the replacement");
        assert!(error.is_none());
        let all_user: Vec<String> = messages.iter().map(user_text).filter(|t| !t.is_empty()).collect();
        assert_eq!(all_user, vec!["original prompt", "replacement prompt"]);
        assert!(messages.iter().all(|message| user_text(message) != "discarded queued"));
        let last = messages.last().unwrap();
        assert!(assistant_text(last).contains("REPLACEMENT REPLY"));
        let aborted_turns = messages
            .iter()
            .filter(|message| {
                matches!(
                    message,
                    AgentMessage::Assistant(assistant) if assistant.stop_reason == StopReason::Aborted
                )
            })
            .count();
        assert_eq!(aborted_turns, 1);
        let _ = std::fs::remove_dir_all(paths.home.parent().unwrap());
    }

    #[test]
    fn abort_stops_the_run_and_clears_the_queue() {
        let (paths, workspace) = temp_workspace("abort");
        let script = FauxScript::new()
            .with_tokens_per_second(15.0)
            .with_text("slow slow slow ".repeat(20));
        let binding = faux_binding(script);
        let (service, rx) = service_with(&paths, binding);
        start(&service, &workspace, "s4", "please run", Vec::new());

        let mut stopped = false;
        let events = wait_finished(&rx, Duration::from_secs(15), |event| {
            let is_update = matches!(
                event,
                UiEvent::Agent {
                    event: AgentEvent::MessageUpdate { .. },
                    ..
                }
            );
            if is_update && !stopped {
                service.queue_message("s4", "never runs".into()).unwrap();
                service.abort("s4").unwrap();
                stopped = true;
            }
        });
        assert!(stopped, "test never observed a streaming update");
        assert_eq!(turn_texts(&events), vec!["please run".to_string()]);
        let finished = events.iter().rev().find_map(|event| match event {
            UiEvent::RunFinished { aborted, .. } => Some(*aborted),
            _ => None,
        });
        assert_eq!(finished, Some(true));
        let queue_states: Vec<Vec<String>> = events
            .iter()
            .filter_map(|event| match event {
                UiEvent::QueueChanged { queue, .. } => Some(queue.clone()),
                _ => None,
            })
            .collect();
        assert!(queue_states.iter().any(|queue| queue == &vec!["never runs".to_string()]));
        assert!(queue_states.last().is_some_and(|queue| queue.is_empty()));
        // The aborted turn settled with an aborted assistant message.
        let messages = events
            .iter()
            .rev()
            .find_map(|event| match event {
                UiEvent::RunFinished { messages, .. } => Some(messages.clone()),
                _ => None,
            })
            .unwrap();
        assert!(messages.iter().any(|message| matches!(
            message,
            AgentMessage::Assistant(assistant) if assistant.stop_reason == StopReason::Aborted
        )));
        let _ = std::fs::remove_dir_all(paths.home.parent().unwrap());
    }

    #[test]
    fn resolver_failure_is_reported_as_run_failed() {
        let (paths, workspace) = temp_workspace("failed");
        let (tx, rx) = channel();
        let service = AgentService::with_resolver(
            paths.clone(),
            move |event| {
                let _ = tx.send(event);
            },
            |_| Err("缺少模型凭证".to_string()),
        )
        .unwrap();
        start(&service, &workspace, "s5", "hello", Vec::new());
        let events = wait_finished(&rx, Duration::from_secs(5), |_| {});
        assert!(matches!(
            events.as_slice(),
            [UiEvent::RunFailed { error, .. }] if error.contains("缺少模型凭证")
        ));
        let deadline = Instant::now() + Duration::from_secs(2);
        while service.is_running("s5") && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(!service.is_running("s5"));
        let _ = std::fs::remove_dir_all(paths.home.parent().unwrap());
    }

    #[test]
    fn static_overhead_counts_system_prompt_tools_and_goal() {
        let (paths, workspace) = temp_workspace("overhead");
        let plain = estimate_static_overhead_tokens(&paths, &workspace, "m", &[], None);
        assert!(plain > 100, "system prompt + tool schemas must be counted: {plain}");
        let with_goal =
            estimate_static_overhead_tokens(&paths, &workspace, "m", &[], Some("完成权限重构"));
        assert!(with_goal > plain, "goal section should add tokens");
        let with_mcp = estimate_static_overhead_tokens(
            &paths,
            &workspace,
            "m",
            &["fake".to_string()],
            None,
        );
        assert!(with_mcp > plain);
        let _ = std::fs::remove_dir_all(paths.home.parent().unwrap());
    }

    #[test]
    fn session_goal_is_injected_into_the_system_prompt() {
        let (paths, workspace) = temp_workspace("goal");
        let seen = Arc::new(Mutex::new(Vec::<String>::new()));
        let seen_step = seen.clone();
        let script = FauxScript::new();
        script.set_responses(vec![rpi_ai::providers::faux::FauxStep::factory(
            move |ctx| {
                if let Ok(mut slot) = seen_step.lock() {
                    slot.push(ctx.system_prompt.clone().unwrap_or_default());
                }
                rpi_ai::providers::faux::faux_assistant_message("GOAL DONE", StopReason::Stop)
            },
        )]);
        let binding = faux_binding(script);
        let (service, rx) = service_with(&paths, binding);
        let store = crate::session::SessionStore::from_paths(&paths);
        let mut session = crate::session::Session::new(&workspace);
        session.id = "s-goal".into();
        session.goal = Some("完成权限重构".into());
        store.save(&mut session).unwrap();
        start(&service, &workspace, "s-goal", "continue", Vec::new());
        let events = wait_finished(&rx, Duration::from_secs(5), |_| {});
        assert!(events
            .iter()
            .any(|event| matches!(event, UiEvent::RunFinished { .. })));
        assert!(
            events.iter().any(|event| matches!(
                event,
                UiEvent::SessionGoalCleared { session_id, goal }
                    if session_id == "s-goal" && goal == "完成权限重构"
            )),
            "a completed run should clear the injected session goal"
        );
        {
            let prompts = seen.lock().unwrap();
            assert_eq!(prompts.len(), 1);
            assert!(prompts[0].contains("## Session goal"));
            assert!(prompts[0].contains("完成权限重构"));
        }
        // In production the daemon coordinator persists the cleared goal when it receives
        // `SessionGoalCleared`; this test drives `AgentService` directly, so mirror that write.
        let mut persisted = store.load("s-goal").expect("persisted session");
        assert_eq!(persisted.goal.as_deref(), Some("完成权限重构"));
        persisted.goal = None;
        store.save_meta(&mut persisted).unwrap();

        // A follow-up run must not have the cleared goal injected again.
        let seen_second = seen.clone();
        let script2 = FauxScript::new();
        script2.set_responses(vec![rpi_ai::providers::faux::FauxStep::factory(
            move |ctx| {
                if let Ok(mut slot) = seen_second.lock() {
                    slot.push(ctx.system_prompt.clone().unwrap_or_default());
                }
                rpi_ai::providers::faux::faux_assistant_message("NEXT", StopReason::Stop)
            },
        )]);
        let (service2, rx2) = service_with(&paths, faux_binding(script2));
        start(&service2, &workspace, "s-goal", "next turn", Vec::new());
        let events = wait_finished(&rx2, Duration::from_secs(5), |_| {});
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, UiEvent::SessionGoalCleared { .. })),
            "no goal is left to clear on the next run"
        );
        let prompts = seen.lock().unwrap();
        assert_eq!(prompts.len(), 2);
        assert!(!prompts[1].contains("## Session goal"));
        let _ = std::fs::remove_dir_all(paths.home.parent().unwrap());
    }

    #[test]
    fn auto_compaction_summarizes_before_a_turn_above_the_threshold() {
        let (paths, workspace) = temp_workspace("auto-compact");
        let script = FauxScript::new()
            .with_text("## 目标\n保留自动压缩摘要")
            .with_text("FINAL REPLY");
        let provider = FauxProvider::new(script);
        let mut model = provider.default_model().clone();
        model.context_window = 32 * 1024;
        let binding = RunBinding {
            provider,
            model,
            thinking_level: rpi_ai::ThinkingLevel::Off,
        };
        let (service, rx) = service_with(&paths, binding);
        let mut old_assistant = rpi_ai::types::AssistantMessage::empty(
            rpi_ai::Api::OpenaiCompletions,
            "faux",
            "faux-1",
            2,
        );
        old_assistant.stop_reason = StopReason::Stop;
        old_assistant.content = vec![rpi_ai::types::Content::text("old answer")];
        let history = vec![
            AgentMessage::User(UserMessage::new(
                UserContent::Text("context ".repeat(16_000)),
                1,
            )),
            AgentMessage::Assistant(Box::new(old_assistant)),
        ];
        start(&service, &workspace, "s-auto", "next question", history);
        let events = wait_finished(&rx, Duration::from_secs(15), |_| {});
        assert!(
            events.iter().any(|event| matches!(
                event,
                UiEvent::CompactionStarted { auto: true, .. }
            )),
            "auto compaction should announce it started"
        );
        let compacted = events
            .iter()
            .find_map(|event| match event {
                UiEvent::Compacted {
                    messages: Some(messages),
                    auto: true,
                    error: None,
                    ..
                } => Some(messages.clone()),
                _ => None,
            })
            .expect("auto compaction event");
        assert_eq!(compacted.len(), 3);
        assert!(crate::compact::is_compaction_summary(&compacted[2]));
        assert!(crate::compact::compaction_summary_text(&compacted[2])
            .contains("保留自动压缩摘要"));
        assert_eq!(turn_texts(&events), vec!["next question".to_string()]);
        let (messages, error) = events
            .iter()
            .rev()
            .find_map(|event| match event {
                UiEvent::RunFinished {
                    messages, error, ..
                } => Some((messages.clone(), error.clone())),
                _ => None,
            })
            .expect("run finished");
        assert!(error.is_none(), "{error:?}");
        // Visible history stays complete: old transcript, appended summary, new turn.
        assert_eq!(messages.len(), 5);
        assert!(crate::compact::is_compaction_summary(&messages[2]));
        assert_eq!(user_text(&messages[3]), "next question");
        assert!(assistant_text(&messages[4]).contains("FINAL REPLY"));
        let _ = std::fs::remove_dir_all(paths.home.parent().unwrap());
    }

    #[test]
    fn prompt_images_and_read_tool_images_reach_the_model() {
        let (paths, workspace) = temp_workspace("images");
        // 1x1 PNG used both as the prompt attachment and as a file the read tool opens.
        let png = crate::image::decode_base64(
            "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==",
        )
        .unwrap();
        std::fs::write(workspace.join("shot.png"), &png).unwrap();

        let seen = Arc::new(Mutex::new((false, false)));
        let seen_step = seen.clone();
        let script = FauxScript::new();
        script.set_responses(vec![
            rpi_ai::providers::faux::FauxStep::tool_call(
                "read",
                serde_json::json!({"path": "shot.png"}),
            ),
            rpi_ai::providers::faux::FauxStep::factory(move |ctx| {
                let mut prompt_image = false;
                let mut tool_image = false;
                for message in &ctx.messages {
                    match message {
                        rpi_ai::types::Message::User(user) => {
                            if let rpi_ai::types::UserContent::Blocks(blocks) = &user.content {
                                if blocks
                                    .iter()
                                    .any(|block| matches!(block, rpi_ai::types::Content::Image(_)))
                                {
                                    prompt_image = true;
                                }
                            }
                        }
                        rpi_ai::types::Message::ToolResult(result)
                            if result.content.iter().any(|block| {
                                matches!(block, rpi_ai::types::Content::Image(_))
                            }) =>
                        {
                            tool_image = true;
                        }
                        _ => {}
                    }
                }
                if let Ok(mut slot) = seen_step.lock() {
                    *slot = (prompt_image, tool_image);
                }
                rpi_ai::providers::faux::faux_assistant_message(
                    "IMAGE SEEN",
                    rpi_ai::types::StopReason::Stop,
                )
            }),
        ]);
        let binding = faux_binding(script);
        let (service, rx) = service_with(&paths, binding);
        let attachment = crate::image::image_content_from_bytes(&png).unwrap();
        service
            .start_run(RunRequest {
                session_id: "s-images".into(),
                workspace: workspace.clone(),
                history: Vec::new(),
                text: "describe the screenshot".into(),
                images: vec![attachment],
                config: AppConfig::default(),
                model_config: SessionModelConfig::default(),
                disabled_mcps: Vec::new(),
                disabled_skills: Vec::new(),
            })
            .unwrap();
        let events = wait_finished(&rx, Duration::from_secs(10), |_| {});
        let messages = events
            .iter()
            .rev()
            .find_map(|event| match event {
                UiEvent::RunFinished {
                    messages, error, ..
                } => Some((messages.clone(), error.clone())),
                _ => None,
            })
            .expect("run finished");
        assert!(messages.1.is_none(), "{:?}", messages.1);
        let (prompt_image, tool_image) = *seen.lock().unwrap();
        assert!(prompt_image, "the prompt image must reach the model context");
        assert!(tool_image, "the read tool image must reach the model context");
        let user = messages
            .0
            .iter()
            .find_map(|message| match message {
                AgentMessage::User(user) => Some(user),
                _ => None,
            })
            .expect("user message");
        assert!(crate::session::user_message_images(user).len() == 1);
        let result = messages
            .0
            .iter()
            .find_map(|message| match message {
                AgentMessage::ToolResult(result) => Some(result),
                _ => None,
            })
            .expect("tool result");
        assert!(result
            .content
            .iter()
            .any(|block| matches!(block, rpi_ai::types::Content::Image(_))));
        assert!(result
            .content
            .iter()
            .any(|block| matches!(block, rpi_ai::types::Content::Text(text) if text.text.contains("Read image file"))));
        // The stored transcript keeps the original PNG; only the model request gets WebP.
        let stored_image = crate::session::user_message_images(user)[0];
        assert_eq!(stored_image.mime_type, "image/png");
        let stored_tool_image = result
            .content
            .iter()
            .find_map(|block| match block {
                rpi_ai::types::Content::Image(image) => Some(image),
                _ => None,
            })
            .unwrap();
        assert_eq!(stored_tool_image.mime_type, "image/png");
        assert_eq!(crate::image::decode_base64(&stored_tool_image.data).unwrap(), png);
        // The provider-facing projection compresses the image blocks to lossy WebP.
        let projected = crate::compact::project_to_provider(messages.0.clone());
        let projected_image = projected
            .iter()
            .find_map(|message| match message {
                rpi_ai::types::Message::User(user) => match &user.content {
                    rpi_ai::types::UserContent::Blocks(blocks) => blocks.iter().find_map(|block| {
                        match block {
                            rpi_ai::types::Content::Image(image) => Some(image.clone()),
                            _ => None,
                        }
                    }),
                    _ => None,
                },
                rpi_ai::types::Message::ToolResult(result) => result.content.iter().find_map(|block| {
                    match block {
                        rpi_ai::types::Content::Image(image) => Some(image.clone()),
                        _ => None,
                    }
                }),
                _ => None,
            })
            .expect("projected image");
        assert_eq!(projected_image.mime_type, "image/webp");
        let webp = crate::image::decode_base64(&projected_image.data).unwrap();
        assert_eq!(&webp[..4], b"RIFF");
        assert_eq!(&webp[8..12], b"WEBP");
        let _ = std::fs::remove_dir_all(paths.home.parent().unwrap());
    }

    #[test]
    fn context_budget_trims_model_request_but_keeps_visible_history() {
        let (paths, workspace) = temp_workspace("budget");
        let seen = Arc::new(Mutex::new(Vec::<Vec<String>>::new()));
        let seen_step = seen.clone();
        let script = FauxScript::new();
        script.set_responses(vec![
            // Empty summary reply: automatic compaction fails and the request falls back to
            // trimming the oldest turns to fit the budget.
            rpi_ai::providers::faux::FauxStep::text(""),
            rpi_ai::providers::faux::FauxStep::factory(move |ctx| {
                let user_texts: Vec<String> = ctx
                    .messages
                    .iter()
                    .filter_map(|message| match message {
                        rpi_ai::types::Message::User(user) => match &user.content {
                            rpi_ai::types::UserContent::Text(text) => Some(text.clone()),
                            _ => None,
                        },
                        _ => None,
                    })
                    .collect();
                if let Ok(mut slot) = seen_step.lock() {
                    slot.push(user_texts);
                }
                rpi_ai::providers::faux::faux_assistant_message(
                    "TRIMMED REPLY",
                    rpi_ai::types::StopReason::Stop,
                )
            }),
        ]);
        let provider = FauxProvider::new(script);
        let model = provider.default_model().clone();
        let key = format!("{}/{}", model.provider, model.id);
        let binding = RunBinding {
            provider,
            model,
            thinking_level: rpi_ai::ThinkingLevel::Off,
        };
        let (service, rx) = service_with(&paths, binding);

        let old_text = format!("OLD {}", "x".repeat(200_000));
        let history = vec![
            AgentMessage::User(rpi_ai::types::UserMessage::new(
                rpi_ai::types::UserContent::Text(old_text.clone()),
                1,
            )),
            AgentMessage::Assistant(Box::new(
                rpi_ai::providers::faux::faux_assistant_message(
                    "OLD ANSWER",
                    rpi_ai::types::StopReason::Stop,
                ),
            )),
            AgentMessage::User(rpi_ai::types::UserMessage::new(
                rpi_ai::types::UserContent::Text("recent question".into()),
                3,
            )),
            AgentMessage::Assistant(Box::new(
                rpi_ai::providers::faux::faux_assistant_message(
                    "recent answer",
                    rpi_ai::types::StopReason::Stop,
                ),
            )),
        ];
        let mut config = AppConfig::default();
        config.context_window_by_model.insert(key, 32 * 1024);
        service
            .start_run(RunRequest {
                session_id: "s-budget".into(),
                workspace: workspace.clone(),
                history: history.clone(),
                text: "latest prompt".into(),
                images: Vec::new(),
                config,
                model_config: SessionModelConfig::default(),
                disabled_mcps: Vec::new(),
                disabled_skills: Vec::new(),
            })
            .unwrap();
        let events = wait_finished(&rx, Duration::from_secs(10), |_| {});
        let finished = events
            .iter()
            .rev()
            .find_map(|event| match event {
                UiEvent::RunFinished {
                    messages,
                    error,
                    ..
                } => Some((messages.clone(), error.clone())),
                _ => None,
            })
            .expect("run finished");
        assert!(finished.1.is_none(), "{:?}", finished.1);

        // The model request dropped the oversized old turn but kept the recent one.
        let requests = seen.lock().unwrap();
        assert_eq!(requests.len(), 1);
        assert_eq!(
            requests[0],
            vec!["recent question".to_string(), "latest prompt".to_string()]
        );

        // The visible transcript still carries the whole history plus the new turn.
        let messages = finished.0;
        assert_eq!(messages.len(), history.len() + 2);
        assert_eq!(user_text(&messages[0]), old_text);
        assert_eq!(user_text(&messages[4]), "latest prompt");
        assert_eq!(assistant_text(messages.last().unwrap()), "TRIMMED REPLY");
        let _ = std::fs::remove_dir_all(paths.home.parent().unwrap());
    }

    #[test]
    fn context_budget_trims_tool_loop_steps_within_one_turn() {
        let (paths, workspace) = temp_workspace("budget-tool-loop");
        let seen = Arc::new(Mutex::new(Vec::<Vec<String>>::new()));
        let seen_step = seen.clone();
        let script = FauxScript::new();
        let big_result = "result line\n".repeat(12_000);
        let mut steps: Vec<rpi_ai::providers::faux::FauxStep> = Vec::new();
        for _ in 0..8 {
            steps.push(rpi_ai::providers::faux::FauxStep::tool_call(
                "read",
                serde_json::json!({"path": "a.rs"}),
            ));
        }
        steps.push(rpi_ai::providers::faux::FauxStep::factory(move |ctx| {
            let tool_results: Vec<String> = ctx
                .messages
                .iter()
                .filter_map(|message| match message {
                    rpi_ai::types::Message::ToolResult(result) => Some(format!(
                        "{}:{}",
                        result.tool_call_id,
                        rpi_ai::types::Content::text_only(&result.content, "\n").len()
                    )),
                    _ => None,
                })
                .collect();
            if let Ok(mut slot) = seen_step.lock() {
                slot.push(tool_results);
            }
            rpi_ai::providers::faux::faux_assistant_message(
                "TOOL LOOP DONE",
                rpi_ai::types::StopReason::Stop,
            )
        }));
        script.set_responses(steps);
        // A workspace file the read tool returns in full (large enough to blow the budget).
        std::fs::write(workspace.join("a.rs"), &big_result).unwrap();

        let provider = FauxProvider::new(script);
        let model = provider.default_model().clone();
        let key = format!("{}/{}", model.provider, model.id);
        let binding = RunBinding {
            provider,
            model,
            thinking_level: rpi_ai::ThinkingLevel::Off,
        };
        let (service, rx) = service_with(&paths, binding);
        let mut config = AppConfig::default();
        // 8 tool results (~6K tokens each) exceed the 32K budget, so older steps must be dropped.
        config.context_window_by_model.insert(key, 32 * 1024);
        service
            .start_run(RunRequest {
                session_id: "s-tool-loop".into(),
                workspace: workspace.clone(),
                history: Vec::new(),
                text: "read the file a few times".into(),
                images: Vec::new(),
                config,
                model_config: SessionModelConfig::default(),
                disabled_mcps: Vec::new(),
                disabled_skills: Vec::new(),
            })
            .unwrap();
        let events = wait_finished(&rx, Duration::from_secs(15), |_| {});
        let finished = events
            .iter()
            .rev()
            .find_map(|event| match event {
                UiEvent::RunFinished { messages, error, .. } => {
                    Some((messages.clone(), error.clone()))
                }
                _ => None,
            })
            .expect("run finished");
        assert!(finished.1.is_none(), "{:?}", finished.1);
        let requests = seen.lock().unwrap();
        // The final request must not carry every accumulated tool result: older steps were
        // trimmed even though the turn never had a second User boundary.
        let final_request = requests.last().expect("inspected request");
        assert!(
            final_request.len() < 8,
            "tool loop request should be trimmed inside the budget, got {} tool results: {:?}",
            final_request.len(),
            final_request
        );
        // The newest tool result is always in the final request.
        assert!(final_request
            .last()
            .is_some_and(|entry| entry.starts_with("tool-7:")));
        // The visible transcript still contains everything the model produced.
        let tool_results = finished
            .0
            .iter()
            .filter(|message| matches!(message, AgentMessage::ToolResult(_)))
            .count();
        assert_eq!(tool_results, 8);
        let _ = std::fs::remove_dir_all(paths.home.parent().unwrap());
    }

    #[test]
    fn compact_session_summarizes_transcript_into_checkpoint_message() {
        let (paths, workspace) = temp_workspace("compact");
        let script = FauxScript::new()
            .with_text("## 目标\n完成 /compact\n\n## 关键上下文\n- src/main.rs");
        let binding = faux_binding(script);
        let (service, rx) = service_with(&paths, binding);
        let messages = vec![
            AgentMessage::User(rpi_ai::types::UserMessage::new(
                rpi_ai::types::UserContent::Text("fix build".into()),
                1,
            )),
            AgentMessage::Assistant(Box::new(rpi_ai::types::AssistantMessage::empty(
                rpi_ai::Api::OpenaiCompletions,
                "faux",
                "faux-model",
                2,
            ))),
        ];
        service
            .compact_session(CompactionRequest {
                session_id: "s-compact".into(),
                workspace: workspace.clone(),
                messages,
                config: AppConfig::default(),
                disabled_mcps: Vec::new(),
                goal: Some("修复构建".into()),
                instructions: Some("保留文件路径".into()),
                auto: false,
            })
            .unwrap();
        let mut started = false;
        loop {
            match rx.recv_timeout(Duration::from_secs(5)).unwrap() {
                UiEvent::CompactionStarted {
                    session_id,
                    auto,
                } => {
                    assert_eq!(session_id, "s-compact");
                    assert!(!auto);
                    started = true;
                }
                UiEvent::Compacted {
                    session_id,
                    messages,
                    before_tokens,
                    after_tokens,
                    error,
                    auto,
                    ..
                } => {
                    assert_eq!(session_id, "s-compact");
                    assert!(!auto);
                    assert!(error.is_none());
                    let compacted = messages.expect("compacted messages");
                    // Visible history is preserved and the summary is appended as a marker.
                    assert_eq!(compacted.len(), 3);
                    assert!(user_text(&compacted[0]).contains("fix build"));
                    assert!(crate::compact::is_compaction_summary(&compacted[2]));
                    assert!(crate::compact::compaction_summary_text(&compacted[2])
                        .contains("src/main.rs"));
                    assert!(before_tokens > 0);
                    assert!(after_tokens > 0);
                    break;
                }
                other => panic!("unexpected compaction event: {other:?}"),
            }
        }
        assert!(started, "compaction should announce that it started");
        // Compacting again without new messages after the summary has nothing to summarize.
        let err = service
            .compact_session(CompactionRequest {
                session_id: "s-compact".into(),
                workspace: workspace.clone(),
                messages: vec![
                    crate::compact::compaction_summary_message(
                        "summary",
                        serde_json::json!({}),
                        1,
                    ),
                ],
                config: AppConfig::default(),
                disabled_mcps: Vec::new(),
                goal: None,
                instructions: None,
                auto: false,
            })
            .unwrap_err();
        assert!(err.contains("没有可压缩"), "unexpected error: {err}");

        // A running session cannot be compacted.
        let slow = faux_binding(FauxScript::new().with_tokens_per_second(15.0).with_text("slow ".repeat(20)));
        let (busy, _): (AgentService, Receiver<UiEvent>) = service_with(&paths, slow);
        start(&busy, &workspace, "s-busy", "hello", Vec::new());
        let err = busy
            .compact_session(CompactionRequest {
                session_id: "s-busy".into(),
                workspace: workspace.clone(),
                messages: vec![],
                config: AppConfig::default(),
                disabled_mcps: Vec::new(),
                goal: None,
                instructions: None,
                auto: false,
            })
            .unwrap_err();
        assert!(err.contains("正在运行"), "unexpected error: {err}");
        let _ = busy.abort("s-busy");
        let _ = std::fs::remove_dir_all(paths.home.parent().unwrap());
    }

    fn stalled_assistant() -> rpi_ai::types::AssistantMessage {
        let mut message = rpi_ai::providers::faux::faux_assistant_message(
            "Confirmed",
            StopReason::Error,
        );
        message.error_message = Some(
            "http error 408: stream idle timeout: no response bytes received; retry the request or increase --stream-idle-timeout".into(),
        );
        message
    }

    #[test]
    fn new_session_gets_an_auto_title_from_the_rename_prompt_template() {
        let (paths, workspace) = temp_workspace("auto-title");
        // Save the new session first, as the daemon does on StartRun.
        let store = crate::session::SessionStore::from_paths(&paths);
        let mut session = crate::session::Session::new(&workspace);
        session.id = "s-title".into();
        store.save(&mut session).unwrap();

        let seen = Arc::new(Mutex::new(Vec::<String>::new()));
        let seen_step = seen.clone();
        let title_script = FauxScript::new();
        title_script.set_responses(vec![
            rpi_ai::providers::faux::FauxStep::factory(move |ctx| {
                let text = ctx
                    .messages
                    .iter()
                    .find_map(|message| match message {
                        rpi_ai::types::Message::User(user) => match &user.content {
                            rpi_ai::types::UserContent::Text(text) => Some(text.clone()),
                            _ => None,
                        },
                        _ => None,
                    })
                    .unwrap_or_default();
                if let Ok(mut slot) = seen_step.lock() {
                    slot.push(text);
                }
                rpi_ai::providers::faux::faux_assistant_message(
                    "修复登录 bug",
                    StopReason::Stop,
                )
            }),
        ]);
        let binding = title_aware_binding(
            FauxScript::new().with_text("MAIN REPLY"),
            title_script,
        );
        let (tx, rx) = channel();
        let service = AgentService::with_resolver(
            paths.clone(),
            move |event| {
                let _ = tx.send(event);
            },
            move |_| Ok(binding.clone()),
        )
        .unwrap();
        start(
            &service,
            &workspace,
            "s-title",
            "login is broken after the upgrade",
            Vec::new(),
        );
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut title_event = None;
        while Instant::now() < deadline && title_event.is_none() {
            match rx.recv_timeout(Duration::from_millis(200)) {
                Ok(UiEvent::SessionTitleUpdated {
                    session_id,
                    title,
                    fallback,
                }) => {
                    assert_eq!(session_id, "s-title");
                    assert_eq!(title, "修复登录 bug");
                    assert_eq!(
                        fallback,
                        crate::util::title_from_prompt("login is broken after the upgrade")
                    );
                    title_event = Some(title);
                }
                Ok(_) => {}
                Err(_) => continue,
            }
        }
        assert!(title_event.is_some(), "auto title event should be emitted");
        let prompts = seen.lock().unwrap();
        assert_eq!(prompts.len(), 1);
        assert!(prompts[0].contains("login is broken after the upgrade"));
        assert!(prompts[0].contains("<user_message>"));
        let _ = std::fs::remove_dir_all(paths.home.parent().unwrap());
    }

    #[test]
    fn new_session_auto_title_uses_the_editable_rename_markdown() {
        let (paths, workspace) = temp_workspace("auto-title-md");
        std::fs::create_dir_all(&paths.home).unwrap();
        std::fs::write(
            crate::title::user_rename_template_file(&paths),
            "CUSTOM RENAME\n{{prompt}}\n",
        )
        .unwrap();
        let store = crate::session::SessionStore::from_paths(&paths);
        let mut session = crate::session::Session::new(&workspace);
        session.id = "s-title-md".into();
        store.save(&mut session).unwrap();
        let seen = Arc::new(Mutex::new(Vec::<String>::new()));
        let seen_step = seen.clone();
        let title_script = FauxScript::new();
        title_script.set_responses(vec![
            rpi_ai::providers::faux::FauxStep::factory(move |ctx| {
                let text = ctx
                    .messages
                    .iter()
                    .find_map(|message| match message {
                        rpi_ai::types::Message::User(user) => match &user.content {
                            rpi_ai::types::UserContent::Text(text) => Some(text.clone()),
                            _ => None,
                        },
                        _ => None,
                    })
                    .unwrap_or_default();
                if let Ok(mut slot) = seen_step.lock() {
                    slot.push(text);
                }
                rpi_ai::providers::faux::faux_assistant_message("CUSTOM TITLE", StopReason::Stop)
            }),
        ]);
        let binding = title_aware_binding(FauxScript::new().with_text("OK"), title_script);
        let (tx, rx) = channel();
        let service = AgentService::with_resolver(
            paths.clone(),
            move |event| {
                let _ = tx.send(event);
            },
            move |_| Ok(binding.clone()),
        )
        .unwrap();
        start(&service, &workspace, "s-title-md", "hello", Vec::new());
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut title = None;
        while Instant::now() < deadline && title.is_none() {
            if let Ok(UiEvent::SessionTitleUpdated { title: t, .. }) =
                rx.recv_timeout(Duration::from_millis(200))
            {
                title = Some(t);
            }
        }
        assert_eq!(title.as_deref(), Some("CUSTOM TITLE"));
        // The custom Markdown body is sent verbatim as the rename request prompt.
        let saved = seen.lock().unwrap();
        assert_eq!(saved.len(), 1);
        assert!(saved[0].starts_with("CUSTOM RENAME\nhello"), "{:?}", saved[0]);
        let _ = std::fs::remove_dir_all(paths.home.parent().unwrap());
    }

    #[test]
    fn auto_title_skips_sessions_with_user_history_or_a_manual_title() {
        let (paths, workspace) = temp_workspace("auto-title-skip");
        let store = crate::session::SessionStore::from_paths(&paths);

        // Existing session with a user turn: the persisted title is the prompt fallback.
        let mut named = crate::session::Session::new(&workspace);
        named.id = "s-named".into();
        named.title = "我的任务".into();
        named.messages = vec![AgentMessage::User(rpi_ai::types::UserMessage::new(
            rpi_ai::types::UserContent::Text("old question".into()),
            1,
        ))];
        store.save(&mut named).unwrap();
        assert!(!crate::title::session_is_untitled(&paths, "s-named"));

        // A new session in the store is untitled until its first prompt sets a fallback.
        let mut fresh = crate::session::Session::new(&workspace);
        fresh.id = "s-fresh".into();
        store.save(&mut fresh).unwrap();
        assert!(crate::title::session_is_untitled(&paths, "s-fresh"));
        assert!(crate::title::session_is_untitled(&paths, "s-not-saved-yet"));

        let seen = Arc::new(Mutex::new(0usize));
        let seen_step = seen.clone();
        let title_script = FauxScript::new();
        title_script.set_responses(vec![rpi_ai::providers::faux::FauxStep::factory(move |_| {
            *seen_step.lock().unwrap() += 1;
            rpi_ai::providers::faux::faux_assistant_message("SHOULD NOT RUN", StopReason::Stop)
        })]);
        let binding = title_aware_binding(FauxScript::new().with_text("OK"), title_script);
        let (tx, rx) = channel();
        let service = AgentService::with_resolver(
            paths.clone(),
            move |event| {
                let _ = tx.send(event);
            },
            move |_| Ok(binding.clone()),
        )
        .unwrap();
        // The session already has user history, so it is not a new session.
        start(
            &service,
            &workspace,
            "s-named",
            "follow up",
            vec![AgentMessage::User(rpi_ai::types::UserMessage::new(
                rpi_ai::types::UserContent::Text("old question".into()),
                1,
            ))],
        );
        let events = wait_finished(&rx, Duration::from_secs(10), |_| {});
        assert!(events
            .iter()
            .any(|event| matches!(event, UiEvent::RunFinished { .. })));
        std::thread::sleep(std::time::Duration::from_millis(150));
        assert_eq!(*seen.lock().unwrap(), 0, "no title request for an existing session");
        let _ = std::fs::remove_dir_all(paths.home.parent().unwrap());
    }

    #[test]
    fn auto_title_request_uses_a_fresh_attempt_without_blocking_the_main_turn() {
        let (paths, workspace) = temp_workspace("auto-title-attempts");
        let store = crate::session::SessionStore::from_paths(&paths);
        let mut session = crate::session::Session::new(&workspace);
        session.id = "s-title-attempts".into();
        store.save(&mut session).unwrap();

        // The title request shares the run's provider/model with the main turn; the main script
        // must still answer the main turn and the title script its own request. The title
        // request carries no tools.
        let seen_tools: Arc<Mutex<Vec<usize>>> = Arc::new(Mutex::new(Vec::new()));
        let seen_step = seen_tools.clone();
        let title_script = FauxScript::new();
        title_script.set_responses(vec![
            rpi_ai::providers::faux::FauxStep::factory(move |ctx| {
                if let Ok(mut slot) = seen_step.lock() {
                    slot.push(ctx.tools.len());
                }
                rpi_ai::providers::faux::faux_assistant_message("新标题", StopReason::Stop)
            }),
        ]);
        let binding = {
            let main = FauxProvider::new(FauxScript::new().with_text("MAIN REPLY"));
            let model = main.default_model().clone();
            let title = FauxProvider::new(title_script);
            let provider: Arc<dyn rpi_ai::Provider> = Arc::new(TitleAwareProvider { main, title });
            RunBinding {
                provider,
                model,
                thinking_level: rpi_ai::ThinkingLevel::Off,
            }
        };
        let (tx, rx) = channel();
        let service = AgentService::with_resolver(
            paths.clone(),
            move |event| {
                let _ = tx.send(event);
            },
            move |_| Ok(binding.clone()),
        )
        .unwrap();
        start(
            &service,
            &workspace,
            "s-title-attempts",
            "给新会话起个名字",
            Vec::new(),
        );
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut title = None;
        let mut finished = false;
        while Instant::now() < deadline && (!finished || title.is_none()) {
            let Ok(event) = rx.recv_timeout(Duration::from_millis(200)) else {
                continue;
            };
            match event {
                UiEvent::SessionTitleUpdated { title: t, .. } => title = Some(t),
                UiEvent::RunFinished { .. } => finished = true,
                _ => {}
            }
        }
        assert!(finished, "main turn should finish");
        assert_eq!(title.as_deref(), Some("新标题"));
        assert_eq!(*seen_tools.lock().unwrap(), vec![0], "title request has no tools");
        let _ = std::fs::remove_dir_all(paths.home.parent().unwrap());
    }

    #[test]
    fn stream_idle_timeout_auto_sends_continue_prompt() {
        let (paths, workspace) = temp_workspace("stall-retry");
        let script = FauxScript::new();
        script.set_responses(vec![
            rpi_ai::providers::faux::FauxStep::message(stalled_assistant()),
            rpi_ai::providers::faux::FauxStep::text("CONTINUED TASK"),
        ]);
        let binding = faux_binding(script);
        let (service, rx) = service_with(&paths, binding);
        start(&service, &workspace, "s-stall", "fix the bug", Vec::new());
        let events = wait_finished(&rx, Duration::from_secs(10), |_| {});
        assert_eq!(
            turn_texts(&events),
            vec!["fix the bug".to_string(), STREAM_STALL_CONTINUE_PROMPT.to_string()]
        );
        let (messages, aborted, error) = events
            .iter()
            .rev()
            .find_map(|event| match event {
                UiEvent::RunFinished {
                    messages,
                    aborted,
                    error,
                    ..
                } => Some((messages.clone(), *aborted, error.clone())),
                _ => None,
            })
            .expect("RunFinished should be emitted");
        assert!(!aborted);
        assert!(error.is_none(), "{error:?}");
        assert!(assistant_text(messages.last().unwrap()).contains("CONTINUED TASK"));
        let _ = std::fs::remove_dir_all(paths.home.parent().unwrap());
    }

    #[test]
    fn stream_idle_timeout_stops_after_max_retries() {
        let (paths, workspace) = temp_workspace("stall-limit");
        let script = FauxScript::new();
        script.set_responses(vec![
            rpi_ai::providers::faux::FauxStep::message(stalled_assistant()),
            rpi_ai::providers::faux::FauxStep::message(stalled_assistant()),
            rpi_ai::providers::faux::FauxStep::message(stalled_assistant()),
            rpi_ai::providers::faux::FauxStep::text("SHOULD NOT RUN"),
        ]);
        let binding = faux_binding(script);
        let (service, rx) = service_with(&paths, binding);
        start(&service, &workspace, "s-stall-limit", "fix the bug", Vec::new());
        let events = wait_finished(&rx, Duration::from_secs(10), |_| {});
        let mut expected = vec!["fix the bug".to_string()];
        expected.extend(
            std::iter::repeat(STREAM_STALL_CONTINUE_PROMPT.to_string())
                .take(STREAM_STALL_MAX_RETRIES as usize),
        );
        assert_eq!(turn_texts(&events), expected);
        let (messages, error) = events
            .iter()
            .rev()
            .find_map(|event| match event {
                UiEvent::RunFinished {
                    messages, error, ..
                } => Some((messages.clone(), error.clone())),
                _ => None,
            })
            .expect("RunFinished should be emitted");
        assert!(
            error.as_deref().is_some_and(is_stream_stall_error),
            "unexpected error: {error:?}"
        );
        assert!(!messages.iter().any(|message| assistant_text(message).contains("SHOULD NOT RUN")));
        let _ = std::fs::remove_dir_all(paths.home.parent().unwrap());
    }
}
