//! The agent run service: drives engine agents on a background Tokio runtime and reports
//! progress to the UI as [`UiEvent`]s.
//!
//! Each session has at most one active *run*. A run drives an [`crate::engine::Agent`]:
//! - the first turn prompts the agent with the user's message;
//! - while a run is active, additional user messages are always injected via `steer_message`,
//!   which calls `Agent::steer` so the engine delivers them before the next model call without
//!   interrupting the current output or tool batch;
//! - "停止" aborts the current turn and ends the run (cancelling any pending `AskUserQuestion` wait).

mod context;
mod queue;
mod runner;
mod tool_adapter;
mod tools;

pub(crate) use tool_adapter::adapt_builtin_tool;

pub use context::{
    assemble_system_prompt, assemble_system_prompt_for, assemble_system_prompt_for_session,
    assemble_system_prompt_with, assemble_system_prompt_with_filters,
    assemble_system_prompt_with_goal, build_session_context_for, builtin_tool_schema_tokens,
    builtin_tool_schema_tokens_for, checkpoint_prompt_section, estimate_static_overhead_tokens,
    estimate_static_overhead_tokens_filtered, estimate_static_overhead_tokens_with,
    system_prompt_tokens, system_prompt_tokens_with, PromptOptions, SystemPromptTokens,
};
pub use runner::STREAM_STALL_CONTINUE_PROMPT;
pub use tools::{active_tool_names, active_tool_names_for, ptc_shell_tool_name};

use crate::config::{AppConfig, SessionModelConfig};
use crate::engine::{Agent, AgentEvent, AgentMessage};
use crate::mode::{ModeState, WorkMode};
use crate::paths::AppPaths;
use queue::QueueState;
use rpi_ai::types::ImageContent;
use runner::run_loop;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use tokio::runtime::Runtime;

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
    /// Raw engine agent event (streaming text, tool execution, ...).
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
    /// The run ended (on completion, abort, or error).
    RunFinished {
        session_id: String,
        messages: Vec<AgentMessage>,
        aborted: bool,
        error: Option<String>,
    },
    /// A completed run consumed and cleared the session goal.
    SessionGoalCleared { session_id: String, goal: String },
    /// The work-mode runtime state of a session changed (for example PTC checkpoint).
    ModeStateChanged {
        session_id: String,
        state: ModeState,
    },
    /// The session's structured todo list was updated by `todo_write`.
    TodosUpdated {
        session_id: String,
        todos: Vec<crate::todo::TodoItem>,
    },
    /// `AskUserQuestion` is waiting for the user to answer a batch of questions.
    QuestionRequested {
        session_id: String,
        request: crate::ask_user::PendingQuestionRequest,
    },
    /// A pending question batch finished (answered, skipped or cancelled).
    QuestionResolved {
        session_id: String,
        question_id: String,
        resolution: crate::ask_user::QuestionResolution,
    },
    /// The run could not start (for example the model has no credentials).
    RunFailed { session_id: String, error: String },
    /// A user message was steered into the running session. Emitted immediately (before the
    /// agent drains its steering queue and emits the injected user message) so the UI can show
    /// the pending message right away.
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
    /// Per-session MCP overrides (`server_id -> enabled`), taking precedence over global disabled.
    pub mcp_overrides: BTreeMap<String, bool>,
    /// Skill names disabled for this session.
    pub disabled_skills: Vec<String>,
    /// Work mode of the session; fixed for the whole run.
    pub mode: WorkMode,
    /// Work-mode runtime state persisted with the session.
    pub mode_state: ModeState,
}

struct RunHandle {
    /// The agent of the current turn, when one is built.
    agent: Mutex<Option<Agent>>,
    state: Mutex<QueueState>,
    /// Latest app config; each new turn resolves its model/thinking binding from it.
    config: Mutex<AppConfig>,
    /// Model choices of this session; authoritative over the global config for each turn.
    model_config: Mutex<SessionModelConfig>,
    /// Session-level MCP overrides for this run; read fresh at each turn.
    mcp_overrides: Mutex<BTreeMap<String, bool>>,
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
    pub mcp_overrides: BTreeMap<String, bool>,
    pub goal: Option<String>,
    pub instructions: Option<String>,
    /// True for threshold-triggered automatic compaction rather than manual `/compact`.
    pub auto: bool,
}

type Notify = Arc<dyn Fn(UiEvent) + Send + Sync>;
pub type Resolver = Arc<dyn Fn(&AppConfig) -> Result<RunBinding, String> + Send + Sync>;

/// The provider, model and thinking level a run executes against.
#[derive(Clone)]
pub struct RunBinding {
    pub provider: Arc<dyn rpi_ai::Provider>,
    pub model: rpi_ai::Model,
    pub thinking_level: rpi_ai::ThinkingLevel,
}

impl RunBinding {
    /// Converts a provider resolution into a run binding.
    pub fn from_resolved(resolved: &crate::provider::ResolvedModel) -> RunBinding {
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
    /// Pending `AskUserQuestion` batches and their async waiters.
    pub(crate) questions: Arc<crate::ask_user::AskUserBroker>,
}

impl AgentService {
    /// Creates the service with its own multi-threaded Tokio runtime.
    pub fn new(
        paths: AppPaths,
        notify: impl Fn(UiEvent) + Send + Sync + 'static,
    ) -> Result<AgentService, String> {
        AgentService::with_resolver(paths, notify, |config| {
            config
                .resolve()
                .map(|resolved| RunBinding::from_resolved(&resolved))
        })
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
            questions: Arc::new(crate::ask_user::AskUserBroker::default()),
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
        let goal = crate::session::SessionStore::from_paths(&self.paths)
            .load(&request.session_id)
            .and_then(|session| session.goal);
        self.start_run_with_goal(request, goal)
    }

    /// The daemon already has the session. Reuse its goal instead of opening another
    /// SQLite connection and decoding the entire transcript again for one field.
    pub(crate) fn start_run_with_goal(
        &self,
        request: RunRequest,
        goal: Option<String>,
    ) -> Result<(), String> {
        let Some(runtime) = &self.runtime else {
            return Err("后台运行时已关闭".into());
        };
        if self.is_compacting(&request.session_id) {
            return Err("正在压缩上下文，请稍候再发送消息".into());
        }
        let handle = Arc::new(RunHandle {
            agent: Mutex::new(None),
            state: Mutex::new(QueueState::default()),
            config: Mutex::new(request.config.clone()),
            model_config: Mutex::new(request.model_config.clone()),
            mcp_overrides: Mutex::new(request.mcp_overrides.clone()),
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
        let questions = self.questions.clone();
        runtime.spawn(async move {
            let session_id = request.session_id.clone();
            let terminal = run_loop(
                paths,
                notify.clone(),
                handle,
                request,
                resolver,
                questions.clone(),
            )
            .await;
            questions.cancel_session(&session_id);
            if let Ok(mut runs) = runs.lock() {
                runs.remove(&session_id);
            }
            // Subscribers may immediately start the next run after the terminal event.
            notify(terminal);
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
            let outcome: Result<(Vec<AgentMessage>, u64, u64), String> = async {
                let binding = resolver(&request.config)?;
                let active_mcp = crate::mcp::load_codebuddy_config(&paths)
                    .active_servers(&request.mcp_overrides);
                let overhead = estimate_static_overhead_tokens(
                    &paths,
                    &request.workspace,
                    &binding.model.id,
                    &active_mcp,
                    request.goal.as_deref(),
                );
                let replay_thinking = rpi_ai::model::prior_reasoning_is_replayed(&binding.model);
                let model_key = format!("{}/{}", binding.model.provider, binding.model.id);
                let window = request
                    .config
                    .context_window_budget(&model_key, binding.model.context_window);
                let plan = crate::compact::plan_compaction(
                    &request.messages,
                    window,
                    overhead,
                    replay_thinking,
                )
                .ok_or_else(|| "当前只有需保留的近期问答，没有可压缩的较早内容".to_string())?;
                notify(UiEvent::CompactionStarted {
                    session_id: session_id.clone(),
                    auto,
                });
                let before_tokens = crate::session::context_tokens_with_overhead_for(
                    &request.messages,
                    None,
                    overhead,
                    replay_thinking,
                );
                let request_id = crate::request_trace::new_request_id();
                let summary = crate::compact::summarize(
                    &binding,
                    plan.summary_messages(&request.messages),
                    request.goal.as_deref(),
                    request.instructions.as_deref(),
                    &session_id,
                    &request_id,
                )
                .await?;
                let mut messages = request.messages;
                messages.push(plan.checkpoint(&summary, auto, before_tokens));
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

    /// Updates the session-level MCP overrides for an active run; applies from the next turn.
    pub fn set_mcp_overrides(
        &self,
        session_id: &str,
        mcp_overrides: BTreeMap<String, bool>,
    ) -> Result<(), String> {
        let handle = self.handle(session_id)?;
        if let Ok(mut slot) = handle.mcp_overrides.lock() {
            *slot = mcp_overrides;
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
        self.questions.cancel_all();
        if let Some(runtime) = self.runtime.take() {
            runtime.shutdown_background();
        }
    }
}

#[cfg(test)]
mod tests;
