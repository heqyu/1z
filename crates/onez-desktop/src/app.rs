//! Application state, construction, daemon connection and shared display helpers.

mod commands;
mod events;
mod images;
mod links;
mod models;
mod modes;
mod runs;
mod sessions;
mod shell;
mod state;
mod workspace;

pub use state::{
    AppEvent, ChangesMode, ComposerDraft, ContextBreakdown, ContextCategory, ContextSlice,
    ImageAttachment, McpProbeEntry, McpProbeState, MemoryPageTab, Page, PendingRewind,
    PendingRollback, ProviderFormEdit, QuestionDraft, ResolvedPreset, RightTab, RunUi,
    SelectedImage, SessionStatus, SettingsSection, SidebarMode, SkillForm, SkillListFilter,
    SlashEntry, ToolStatus, ToolUi, TraceFilter, MAX_PENDING_IMAGES,
};

use cpui::{Bitmap, IconName, Rect, Shortcut, Waker};
use onez_core::config::{AppConfig, ModelInfo, TaskPresets};
use onez_core::daemon::{connect_or_spawn, DaemonClient, DaemonGuard, PushEvent, Resolver};
use onez_core::session::{self, Session, SessionStore, SessionSummary};
use onez_core::skills::{Skill, SkillScope};
use onez_core::types::{
    AgentMessage, AgentToolResult, Content, TextContentOrImage, ToolResultMessage,
};
use onez_core::util;
use onez_core::{AppPaths, WorkspaceContext};
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

/// Static token parts of the prompt/tool overhead, cached separately from live messages.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct StaticContextParts {
    prompt: onez_core::agent::SystemPromptTokens,
    tool_defs: u64,
    mcp_tokens: u64,
}

/// The whole application.
pub struct OnezApp {
    pub paths: AppPaths,
    pub config: AppConfig,
    pub store: SessionStore,
    pub summaries: Vec<SessionSummary>,
    pub session: Option<Session>,
    pub page: Page,
    /// Selected section of the split-pane Settings page.
    pub settings_section: SettingsSection,
    /// Search query filtering the Settings section list.
    pub settings_query: String,
    pub right_tab: RightTab,
    pub changes_mode: ChangesMode,
    pub sidebar_mode: SidebarMode,
    pub trace_filter: TraceFilter,
    pub trace_query: String,
    pub trace_expanded: HashSet<String>,
    pub trace_expand_all: bool,
    /// Explicit open/collapsed overrides per trace turn; default keeps only the newest turn open.
    pub trace_turn_open: HashMap<usize, bool>,
    /// Whether the Changes tab also lists filtered process artifacts.
    pub show_process_artifacts: bool,
    pub prompt_sections_expanded: HashSet<String>,
    /// Selected template id in the Config inspector's project review-rules picker.
    pub selected_review_template: String,
    /// Cached connectivity/tool probes for MCP servers, keyed by server id.
    pub mcp_probes: HashMap<String, McpProbeEntry>,
    /// Monotonic counter tagging each MCP probe request so stale results are ignored.
    pub(crate) mcp_probe_gen: u64,
    /// Cancellation handles for in-flight background MCP probes (cancelled on drop).
    pub(crate) mcp_probe_handles: Vec<onez_core::mcp::McpProbeHandle>,
    /// Cancellation handles for in-flight interactive MCP OAuth flows, keyed by server id.
    pub(crate) mcp_auth_handles: HashMap<String, onez_core::mcp::McpAuthHandle>,
    /// MCP server ids whose tool lists are expanded in the Config / Settings views.
    pub mcp_expanded: HashSet<String>,
    /// Whether the Overview task-progress card shows every todo item when there are more than 6.
    pub todos_expanded: bool,
    /// Selected file in the Changes list; the diff itself opens in the separate Diff window.
    pub changes_selected: Option<String>,
    /// Files restored by the rollback action; hidden from the changes list until new edits.
    pub rolled_back_paths: HashSet<String>,
    /// Turn indices collapsed in the Changes tab's per-turn list.
    pub changes_collapsed_turns: HashSet<usize>,
    /// Row rectangles of the Changes list from the last frame, used to reveal hover actions.
    pub(crate) changes_row_rects: HashMap<String, Rect>,
    /// Content of the separate Diff window, when it has shown a file.
    pub(crate) diff_view: Option<crate::inspector::DiffWindowState>,
    /// Layout chosen for the Diff window: side-by-side or inline.
    pub diff_layout: crate::inspector::DiffLayout,
    /// Whether unchanged content is folded in the Diff window.
    pub diff_fold_unchanged: bool,
    pub sidebar_collapsed: bool,
    pub inspector_open: bool,
    /// User-chosen left sidebar width; `None` uses the default width.
    pub sidebar_width: Option<f32>,
    /// Set while a divider drag changes `sidebar_width`, persisted once the pointer is released.
    pub sidebar_width_dirty: bool,
    /// User-chosen right inspector width; `None` uses the per-tab default width.
    pub inspector_width: Option<f32>,
    /// Set while a divider drag changes `inspector_width`, persisted once the pointer is released.
    pub inspector_width_dirty: bool,
    /// Cached summary for the Changes inspector, refreshed when the session or its length changes.
    pub(crate) changes_cache: Option<crate::inspector::ChangesCache>,
    /// Cached fallback context overhead (system prompt + tool schemas) keyed by its inputs.
    context_overhead_cache: Mutex<Option<(String, u64)>>,
    /// Cached context composition keyed by its inputs.
    context_breakdown_cache: Mutex<Option<(String, ContextBreakdown)>>,
    /// Cached static prompt/tool tokens used by the context composition.
    context_parts_cache: Mutex<Option<(String, StaticContextParts)>>,
    pub input: String,
    /// Images attached to the next composer message (paste, picker or drag-and-drop).
    pub pending_images: Vec<ImageAttachment>,
    /// Text that should replace the composer content on the next frame (chip prompts,
    /// slash completion). Applied through `Ui::replace_text` so the caret moves to the end.
    pub pending_input: Option<String>,
    /// Previews of images shown in the transcript, keyed by session/message/block.
    pub(crate) image_cache: HashMap<String, Option<Bitmap>>,
    /// Cached image metadata (dimensions, format, original byte size) for hover cards.
    pub(crate) image_info_cache: HashMap<String, Option<onez_core::image::ImageInfo>>,
    /// Image currently shown in the right inspector's Image tab.
    pub selected_image: Option<SelectedImage>,
    pub focus_composer: bool,
    pub workspace: PathBuf,
    pub context: WorkspaceContext,
    pub expanded_ws: HashSet<String>,
    pub collapsed_time_buckets: HashSet<String>,
    pub show_all_ws: HashSet<String>,
    /// Turns whose execution process fold is expanded, keyed by `session_id:user_message_index`.
    pub expanded_turns: HashSet<String>,
    /// Running turns the user collapsed while the "show process" option auto-expands them.
    pub auto_collapsed_turns: HashSet<String>,
    /// Individual rows expanded inside an expanded turn's process list (each thinking block and
    /// tool call starts folded), keyed by `session_id:user_message_index:...`.
    pub expanded_items: HashSet<String>,
    /// A user message index the transcript should scroll into view on the next frame.
    pub pending_scroll_user: Option<usize>,
    /// User message index currently loaded into the composer for editing (send creates a branch).
    pub edit_message_index: Option<usize>,
    /// Per-conversation composer drafts: `"new"` for the unsent new conversation, or a session
    /// id. Switching conversations stores the current composer here and restores the target's.
    pub(crate) drafts: HashMap<String, ComposerDraft>,
    /// Conversation key whose composer is currently shown in `input` / `pending_images`.
    pub(crate) draft_key: String,
    /// Search filter of the composer's history-of-prompts popover.
    pub history_query: String,
    pub runs: HashMap<String, RunUi>,
    /// Per-session form drafts of the active `AskUserQuestion` card.
    pub question_drafts: HashMap<String, QuestionDraft>,
    /// Sessions with a submitted answer/skip RPC still in flight.
    pub question_submitting: HashSet<String>,
    pub run_errors: HashMap<String, String>,
    /// Sessions whose last run completed while the conversation was not visible (or the
    /// window was unfocused). Cleared when the conversation is opened or becomes visible again.
    pub completed_unread: HashSet<String>,
    /// Whether the main window currently has keyboard focus (used for unread completion).
    pub window_focused: bool,
    /// Sessions with an in-flight `/compact` summary request.
    pub compacting: HashSet<String>,
    /// Subset of `compacting` sessions whose compaction was triggered automatically by the
    /// context threshold (banner/toast wording differs from manual `/compact`).
    pub auto_compacting: HashSet<String>,
    pub events: Arc<Mutex<VecDeque<AppEvent>>>,
    pub service: Option<DaemonClient>,
    /// True while an external daemon restart is running on a background thread.
    pub restarting_daemon: bool,
    /// Set while the restart confirmation dialog is open.
    pub pending_restart_daemon: bool,
    /// Set while the client restart confirmation dialog is open.
    pub pending_restart_client: bool,
    restart_result: Arc<Mutex<Option<Result<DaemonClient, String>>>>,
    resolver: Resolver,
    /// Keeps an in-process daemon alive for tests/examples; production uses an external process.
    _local_daemon: Option<DaemonGuard>,
    waker: Arc<Mutex<Option<Waker>>>,
    pub catalog: Vec<ModelInfo>,
    pub catalog_diags: Vec<String>,
    pub slash_index: usize,
    /// Whether the `/` popup shows every matching skill instead of the compact preview.
    pub slash_expanded: bool,
    /// `/query` value the selection/expansion state belongs to (reset when it changes).
    pub slash_query_seen: Option<String>,
    pub skill_form: Option<SkillForm>,
    pub provider_form: Option<ProviderFormEdit>,
    pub pending_delete_skill: Option<Skill>,
    pub pending_delete_provider: Option<String>,
    /// Search query on the Skills page.
    pub skills_query: String,
    /// Scope filter on the Skills page.
    pub skills_filter: SkillListFilter,
    /// Selected skill on the Skills page, as `(scope, name)`.
    pub selected_skill: Option<(SkillScope, String)>,
    /// Active tab on the Memory page.
    pub memory_tab: MemoryPageTab,
    /// Search query on the Memory page.
    pub memory_query: String,
    /// Selected memory topic file name on the Memory page.
    pub selected_memory: Option<String>,
    /// Selected instruction file on the Memory page: `"user"` or `"project"`.
    pub selected_instruction: Option<String>,
    /// Whether the Memory page is showing the raw `MEMORY.md` index.
    pub memory_index_open: bool,
    /// Pending memory-topic deletion: scope, file name and display title.
    pub pending_delete_memory: Option<(onez_core::memory::MemoryScope, String, String)>,
    /// Pending in-place regenerate/edit confirmation when later turns would be replaced.
    pub pending_rewind: Option<PendingRewind>,
    pub pending_rollback: Option<PendingRollback>,
    pub pending_rename_session: Option<String>,
    pub rename_session_input: String,
    pub memory_input_user: String,
    pub memory_input_project: String,
    pub pending_toast: Option<String>,
    /// Latest inner window size seen from the platform, saved when the window closes.
    pub window_size: Option<(u32, u32)>,
    /// Whether the first frame has already clamped the window to the screen's work area.
    window_fit_pending: bool,
}

impl OnezApp {
    /// Builds the app backed by an in-process daemon (tests, examples and embedded use).
    pub fn new(paths: AppPaths) -> OnezApp {
        OnezApp::new_with_resolver(paths, onez_core::daemon::default_resolver())
    }

    /// Builds the app with a custom provider resolver on an in-process daemon.
    pub fn new_with_resolver(paths: AppPaths, resolver: Resolver) -> OnezApp {
        let mut app = OnezApp::base(paths.clone());
        app.resolver = resolver.clone();
        match onez_core::daemon::spawn_with_resolver(paths, resolver) {
            Ok((endpoint, guard)) => {
                app._local_daemon = Some(guard);
                match DaemonClient::connect(endpoint) {
                    Ok(client) => {
                        app.attach_client(client);
                    }
                    Err(err) => app.pending_toast = Some(format!("无法连接后台服务：{err}")),
                }
            }
            Err(err) => app.pending_toast = Some(format!("无法启动后台服务：{err}")),
        }
        app
    }

    /// Builds the app connected to the long-lived daemon process (starting it if needed).
    pub fn connect(paths: AppPaths) -> OnezApp {
        let mut app = OnezApp::base(paths.clone());
        match connect_or_spawn(&paths) {
            Ok(client) => {
                app.attach_client(client);
            }
            Err(err) => app.pending_toast = Some(err),
        }
        app
    }

    fn attach_client(&mut self, client: DaemonClient) -> bool {
        let events = self.events.clone();
        let waker = self.waker.clone();
        let result = client.subscribe(move |push| {
            match push {
                PushEvent::Snapshot(snapshot) => {
                    if let Ok(mut queue) = events.lock() {
                        queue.push_back(AppEvent::Snapshot(snapshot));
                    }
                }
                PushEvent::Event(wire) => {
                    if let Ok(mut queue) = events.lock() {
                        queue.push_back(AppEvent::Ui(wire.into_ui()));
                    }
                }
            }
            if let Ok(slot) = waker.lock() {
                if let Some(waker) = slot.as_ref() {
                    waker.wake();
                }
            }
        });
        match result {
            Ok(()) => {
                self.service = Some(client);
                true
            }
            Err(err) => {
                self.pending_toast = Some(format!("无法订阅后台事件：{err}"));
                false
            }
        }
    }

    /// Whether the daemon runs inside this process (tests/embedded) instead of an external
    /// `1z-daemon` process.
    pub fn local_daemon(&self) -> bool {
        self._local_daemon.is_some()
    }

    /// Starts restarting the daemon process. External daemons restart on a background thread
    /// (delivering [`AppEvent::DaemonRestartDone`]); embedded daemons are swapped in place.
    pub fn start_daemon_restart(&mut self) {
        if self.restarting_daemon {
            return;
        }
        if self._local_daemon.is_some() {
            self.restart_local_daemon();
            return;
        }
        self.restarting_daemon = true;
        let paths = self.paths.clone();
        let result_slot = self.restart_result.clone();
        let events = self.events.clone();
        let waker = self.waker.clone();
        let spawned = std::thread::Builder::new()
            .name("1z-daemon-restart".into())
            .spawn(move || {
                let result = onez_core::daemon::restart_daemon(&paths);
                if let Ok(mut slot) = result_slot.lock() {
                    *slot = Some(result);
                }
                if let Ok(mut queue) = events.lock() {
                    queue.push_back(AppEvent::DaemonRestartDone);
                }
                if let Ok(slot) = waker.lock() {
                    if let Some(waker) = slot.as_ref() {
                        waker.wake();
                    }
                }
            });
        if let Err(err) = spawned {
            self.restarting_daemon = false;
            self.pending_toast = Some(format!("无法启动重启线程：{err}"));
        }
    }

    fn restart_local_daemon(&mut self) {
        self.service = None;
        self._local_daemon = None;
        if let Ok(mut queue) = self.events.lock() {
            queue.clear();
        }
        match onez_core::daemon::spawn_with_resolver(self.paths.clone(), self.resolver.clone()) {
            Ok((endpoint, guard)) => {
                self._local_daemon = Some(guard);
                match DaemonClient::connect(endpoint) {
                    Ok(client) => self.finish_daemon_restart(Ok(client)),
                    Err(err) => self.finish_daemon_restart(Err(format!("无法连接后台服务：{err}"))),
                }
            }
            Err(err) => self.finish_daemon_restart(Err(format!("无法启动后台服务：{err}"))),
        }
    }

    fn finish_daemon_restart(&mut self, result: Result<DaemonClient, String>) {
        self.restarting_daemon = false;
        match result {
            Ok(client) => {
                self.runs.clear();
                self.run_errors.clear();
                self.compacting.clear();
                self.changes_cache = None;
                if let Ok(mut queue) = self.events.lock() {
                    queue.clear();
                }
                let attached = self.attach_client(client);
                // Reload the persisted transcript: any in-flight streaming output is gone.
                if let Some(session) = self.session.take() {
                    self.session = Some(self.store.load(&session.id).unwrap_or(session));
                }
                self.refresh_summaries();
                self.reload_context();
                if attached {
                    let suffix = onez_core::daemon::read_daemon_file(&self.paths)
                        .map(|info| format!("（PID {}）", info.pid))
                        .unwrap_or_default();
                    self.pending_toast = Some(format!("后台服务已重启{suffix}"));
                }
            }
            Err(err) => {
                self.pending_toast = Some(format!("重启后台服务失败：{err}"));
            }
        }
    }

    fn finish_pending_daemon_restart(&mut self) {
        let result = self
            .restart_result
            .lock()
            .ok()
            .and_then(|mut slot| slot.take());
        match result {
            Some(result) => self.finish_daemon_restart(result),
            None => self.restarting_daemon = false,
        }
    }

    /// Builds the app state from `paths` (config, sessions, skills, memory).
    fn base(paths: AppPaths) -> OnezApp {
        let mut config = AppConfig::load_or_default(&paths);
        let store = SessionStore::from_paths(&paths);
        let _ = store.prune_stale_untagged(
            onez_core::util::now_ms(),
            onez_core::session::STALE_UNTAGGED_SESSION_MAX_AGE_MS,
        );

        // Restore the last session when its workspace still exists. Repair a transcript left
        // incomplete by a daemon killed mid-run so it renders and continues safely.
        let mut session = config
            .last_session
            .as_deref()
            .and_then(|id| store.load(id))
            .filter(|session| Path::new(&session.workspace).is_dir())
            .map(|mut session| {
                session::repair_interrupted_session(&mut session);
                session
            });
        // Older sessions without model choices inherit the current defaults once, so later
        // global changes do not silently change an already opened session.
        if let Some(active) = session.as_mut() {
            if active.model_config.is_empty() {
                active.model_config = config.model_config_snapshot();
                let _ = store.save_meta(active);
            }
        }

        let workspace = session
            .as_ref()
            .map(|s| PathBuf::from(&s.workspace))
            .or_else(|| config.last_workspace.as_ref().map(PathBuf::from))
            .or_else(|| config.workspaces.first().map(PathBuf::from))
            .filter(|path| path.is_dir())
            .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
        if !config
            .workspaces
            .iter()
            .any(|ws| ws.eq_ignore_ascii_case(&workspace.to_string_lossy()))
        {
            config.add_workspace(&workspace);
        }
        config.last_workspace = Some(workspace.to_string_lossy().to_string());
        config.last_session = session.as_ref().map(|s| s.id.clone());
        // Move legacy workspace-level presets into the user config once.
        let migrated_presets = if config.presets.is_empty() {
            if let Some(legacy) = TaskPresets::load_legacy(&workspace) {
                config.presets = legacy;
                true
            } else {
                false
            }
        } else {
            false
        };

        let context = WorkspaceContext::load(&paths, &workspace);
        let (catalog, catalog_diags) = config.catalog();
        let mut expanded_ws = HashSet::new();
        expanded_ws.insert(workspace.to_string_lossy().to_string());

        let inspector_width = config.inspector_width.map(|width| width as f32);
        let sidebar_width = config.sidebar_width.map(|width| width as f32);
        let draft_key = session
            .as_ref()
            .map(|session| session.id.clone())
            .unwrap_or_else(|| Self::NEW_CONVERSATION_KEY.to_string());

        let mut app = OnezApp {
            paths,
            config,
            store,
            summaries: Vec::new(),
            session,
            page: Page::Task,
            settings_section: SettingsSection::General,
            settings_query: String::new(),
            right_tab: RightTab::Overview,
            changes_mode: ChangesMode::ByTurn,
            sidebar_mode: SidebarMode::ByWorkspace,
            trace_filter: TraceFilter::All,
            trace_query: String::new(),
            trace_expanded: HashSet::new(),
            trace_expand_all: false,
            trace_turn_open: HashMap::new(),
            show_process_artifacts: false,
            prompt_sections_expanded: HashSet::new(),
            selected_review_template: "general".to_string(),
            mcp_probes: HashMap::new(),
            mcp_probe_gen: 0,
            mcp_probe_handles: Vec::new(),
            mcp_auth_handles: HashMap::new(),
            mcp_expanded: HashSet::new(),
            todos_expanded: false,
            changes_selected: None,
            rolled_back_paths: HashSet::new(),
            changes_collapsed_turns: HashSet::new(),
            changes_row_rects: HashMap::new(),
            diff_view: None,
            diff_layout: crate::inspector::DiffLayout::SideBySide,
            diff_fold_unchanged: true,
            sidebar_collapsed: false,
            inspector_open: true,
            sidebar_width,
            sidebar_width_dirty: false,
            inspector_width,
            inspector_width_dirty: false,
            changes_cache: None,
            context_overhead_cache: Mutex::new(None),
            context_breakdown_cache: Mutex::new(None),
            context_parts_cache: Mutex::new(None),
            input: String::new(),
            pending_images: Vec::new(),
            pending_input: None,
            image_cache: HashMap::new(),
            image_info_cache: HashMap::new(),
            selected_image: None,
            focus_composer: false,
            workspace,
            context,
            expanded_ws,
            collapsed_time_buckets: HashSet::new(),
            show_all_ws: HashSet::new(),
            expanded_turns: HashSet::new(),
            auto_collapsed_turns: HashSet::new(),
            expanded_items: HashSet::new(),
            pending_scroll_user: None,
            edit_message_index: None,
            drafts: HashMap::new(),
            draft_key,
            history_query: String::new(),
            runs: HashMap::new(),
            question_drafts: HashMap::new(),
            question_submitting: HashSet::new(),
            run_errors: HashMap::new(),
            completed_unread: HashSet::new(),
            window_focused: true,
            compacting: HashSet::new(),
            auto_compacting: HashSet::new(),
            events: Arc::new(Mutex::new(VecDeque::new())),
            service: None,
            restarting_daemon: false,
            pending_restart_daemon: false,
            pending_restart_client: false,
            restart_result: Arc::new(Mutex::new(None)),
            resolver: onez_core::daemon::default_resolver(),
            _local_daemon: None,
            waker: Arc::new(Mutex::new(None)),
            catalog,
            catalog_diags,
            slash_index: 0,
            slash_expanded: false,
            slash_query_seen: None,
            skill_form: None,
            provider_form: None,
            pending_delete_skill: None,
            pending_delete_provider: None,
            skills_query: String::new(),
            skills_filter: SkillListFilter::All,
            selected_skill: None,
            memory_tab: MemoryPageTab::Project,
            memory_query: String::new(),
            selected_memory: None,
            selected_instruction: None,
            memory_index_open: false,
            pending_delete_memory: None,
            pending_rewind: None,
            pending_rollback: None,
            pending_rename_session: None,
            rename_session_input: String::new(),
            memory_input_user: String::new(),
            memory_input_project: String::new(),
            pending_toast: None,
            window_size: None,
            window_fit_pending: true,
        };
        app.refresh_summaries();
        if migrated_presets {
            app.save_config();
        }
        app
    }
}

impl Drop for OnezApp {
    fn drop(&mut self) {
        for handle in &self.mcp_probe_handles {
            handle.cancel();
        }
        for handle in self.mcp_auth_handles.values() {
            handle.cancel();
        }
    }
}

// ---- shared helpers ---------------------------------------------------------------------

/// Parses a user-entered shortcut such as `Ctrl+,`, `Ctrl+N` or `Mod+Shift+P`.
pub fn parse_shortcut_text(text: &str) -> Option<Shortcut> {
    let cleaned: String = text
        .trim()
        .chars()
        .filter(|ch| !ch.is_whitespace())
        .collect();
    if cleaned.is_empty() {
        return None;
    }
    Shortcut::parse(&cleaned.replace('+', "-"))
}

/// Plain text of provider-facing content blocks.
pub fn content_blocks_text(content: &[Content]) -> String {
    content
        .iter()
        .filter_map(|block| match block {
            Content::Text(text) => Some(text.text.as_str()),
            Content::Thinking(thinking) => Some(thinking.thinking.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Plain text of a tool result.
pub fn tool_result_text(result: &AgentToolResult) -> String {
    result
        .content
        .iter()
        .map(|block| match block {
            TextContentOrImage::Text(text) => text.text.clone(),
            TextContentOrImage::Image(_) => "[图片]".to_string(),
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Finds the tool result for a tool call id in messages after `start`.
///
/// `start` may be past the end of `messages` (for example while an assistant message is still
/// streaming and its tool call has no result yet); out-of-range starts simply find nothing.
pub fn find_tool_result<'a>(
    messages: &'a [AgentMessage],
    start: usize,
    tool_call_id: &str,
) -> Option<&'a ToolResultMessage> {
    messages
        .get(start..)?
        .iter()
        .find_map(|message| match message {
            AgentMessage::ToolResult(result) if result.tool_call_id == tool_call_id => {
                Some(result.as_ref())
            }
            _ => None,
        })
}

/// Current git branch of a workspace, read from `.git/HEAD` (no git process needed).
pub fn git_branch(workspace: &Path) -> Option<String> {
    let head = std::fs::read_to_string(workspace.join(".git").join("HEAD")).ok()?;
    let head = head.trim();
    if let Some(reference) = head.strip_prefix("ref: ") {
        return Some(
            reference
                .strip_prefix("refs/heads/")
                .unwrap_or(reference)
                .to_string(),
        );
    }
    let short: String = head.chars().take(7).collect();
    if short.chars().count() == 7 {
        Some(short)
    } else {
        None
    }
}

/// Human label of a tool.
pub fn tool_label(name: &str) -> &'static str {
    match name {
        "read" => "读取文件",
        "write" => "写入文件",
        "edit" => "编辑文件",
        "bash" | "fastsh" => "终端",
        "powershell" => "PowerShell",
        "web_search" => "联网搜索",
        "todo_write" => "任务清单",
        "AskUserQuestion" => "向你提问",
        "subagent" => "子智能体",
        "memory_read" => "读取记忆",
        "memory_write" => "写入记忆",
        "memory_delete" => "删除记忆",
        "memory_list" => "列出记忆",
        _ => "工具",
    }
}

/// Splits a model-facing MCP tool name (`mcp__<server>__<tool>`) into server and remote tool.
pub fn mcp_tool_parts(name: &str) -> Option<(&str, &str)> {
    let rest = name.strip_prefix(onez_core::mcp::MCP_TOOL_PREFIX)?;
    let (server, tool) = rest.split_once("__")?;
    if server.is_empty() || tool.is_empty() {
        None
    } else {
        Some((server, tool))
    }
}

/// Human label of a tool, including the remote tool name for MCP tools.
pub fn tool_label_owned(name: &str) -> String {
    match mcp_tool_parts(name) {
        Some((_, tool)) => format!("MCP · {tool}"),
        None => tool_label(name).to_string(),
    }
}

/// Icon of a tool.
pub fn tool_icon(name: &str) -> IconName {
    if mcp_tool_parts(name).is_some() {
        return IconName::Server;
    }
    match name {
        "read" => IconName::FileText,
        "write" => IconName::FilePlus,
        "edit" => IconName::Edit,
        "bash" | "powershell" | "fastsh" => IconName::Terminal,
        "web_search" => IconName::Globe,
        "todo_write" => IconName::SquareCheck,
        "AskUserQuestion" => IconName::MessageCircle,
        "subagent" => IconName::ListTree,
        "memory_read" | "memory_write" | "memory_delete" | "memory_list" => IconName::Lightbulb,
        _ => IconName::Wrench,
    }
}

/// One-line summary of a tool call's arguments.
pub fn tool_summary(name: &str, args: &serde_json::Value) -> String {
    if name == onez_core::ask_user::ASK_USER_QUESTION_TOOL {
        if let Some(first) = args
            .get("questions")
            .and_then(|value| value.as_array())
            .and_then(|list| list.first())
            .and_then(|q| q.get("header").or_else(|| q.get("question")))
            .and_then(|value| value.as_str())
        {
            return util::truncate_chars(first, 56);
        }
        return String::new();
    }
    if name == "subagent" {
        let kind = match args.get("kind").and_then(|value| value.as_str()) {
            Some("review") => "审查",
            _ => "探索",
        };
        let description = args
            .get("description")
            .and_then(|value| value.as_str())
            .map(str::trim)
            .unwrap_or("");
        let detail = if description.is_empty() {
            args.get("prompt")
                .and_then(|value| value.as_str())
                .map(str::trim)
                .unwrap_or("")
        } else {
            description
        };
        let collapsed = detail.split_whitespace().collect::<Vec<_>>().join(" ");
        return format!("[{kind}] {}", util::truncate_chars(&collapsed, 56));
    }
    // Tools that take a model-written `description` (shell tools and some MCP tools) meant for
    // the collapsed tool row show that purpose instead of the raw command or first argument.
    let description = args
        .get("description")
        .and_then(|value| value.as_str())
        .map(str::trim)
        .unwrap_or("");
    if !description.is_empty() {
        return util::truncate_chars(
            &description.split_whitespace().collect::<Vec<_>>().join(" "),
            56,
        );
    }
    if let Some((server, _)) = mcp_tool_parts(name) {
        let value = args
            .as_object()
            .and_then(|object| object.values().find_map(|value| value.as_str()))
            .unwrap_or("");
        let text = if value.is_empty() {
            server.to_string()
        } else {
            format!("{server} · {value}")
        };
        return util::truncate_chars(&text.split_whitespace().collect::<Vec<_>>().join(" "), 56);
    }
    let text = match name {
        "bash" | "powershell" | "fastsh" => args
            .get("command")
            .and_then(|value| value.as_str())
            .unwrap_or("")
            .to_string(),
        "web_search" => args
            .get("query")
            .and_then(|value| value.as_str())
            .unwrap_or("")
            .to_string(),
        "todo_write" => onez_core::todo::parse_todo_args(args)
            .map(|todos| onez_core::todo::format_todo_summary_zh(&todos))
            .unwrap_or_default(),
        "memory_read" | "memory_write" | "memory_delete" | "memory_list" => {
            let scope = args.get("scope").and_then(|v| v.as_str()).unwrap_or("");
            let name = args.get("name").and_then(|v| v.as_str()).unwrap_or("");
            let scope_label = match scope {
                "user" => "用户",
                "project" | "" => "项目",
                other => other,
            };
            if name.is_empty() {
                format!("[{scope_label}]")
            } else {
                format!("[{scope_label}] {name}")
            }
        }
        _ => args
            .get("path")
            .and_then(|value| value.as_str())
            .unwrap_or("")
            .to_string(),
    };
    util::truncate_chars(&text.split_whitespace().collect::<Vec<_>>().join(" "), 56)
}

/// Memory scope display helper shared by views.
pub fn scope_label(scope: SkillScope) -> &'static str {
    match scope {
        SkillScope::Project => "项目",
        SkillScope::User => "用户",
    }
}
