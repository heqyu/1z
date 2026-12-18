//! Application state, event handling and the window shell.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use cpui::{
    App, Appearance, Bitmap, FileDialog, IconName, Key, Rect, Shortcut, Style, Ui, Waker, Window,
};
use onez_core::agent::UiEvent;
use onez_core::commands::BuiltinCommand;
use onez_core::config::{
    AppConfig, AppearancePref, ModelInfo, PresetLevel, ProviderForm, SessionModelConfig, TaskPreset,
    TaskPresets,
};
use onez_core::daemon::{
    connect_or_spawn, DaemonClient, DaemonGuard, DaemonSnapshot, ForkKind, PushEvent, Resolver,
    ToolStatusWire,
};
use onez_core::paths::display_path;
use onez_core::session::{self, Session, SessionStore, SessionSummary};
use onez_core::skills::{display_user_text, expand_skill_input, Skill, SkillScope};
use onez_core::types::{
    AgentEvent, AgentMessage, AgentToolResult, AssistantMessage, Content, ImageContent,
    TextContentOrImage, ToolResultMessage,
};
use onez_core::util;
use onez_core::{AppPaths, ThinkingLevel, WorkspaceContext};

use crate::widgets;

/// Top-level pages of the app.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Page {
    Task,
    Skills,
    Memory,
    Settings,
}

impl Page {
    pub fn title(self) -> &'static str {
        match self {
            Page::Task => "任务",
            Page::Skills => "技能",
            Page::Memory => "记忆",
            Page::Settings => "设置",
        }
    }
}

/// Sections of the split-pane Settings page.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SettingsSection {
    #[default]
    General,
    Appearance,
    Model,
    Providers,
    Mcp,
    Shortcuts,
    Daemon,
    Data,
    About,
}

impl SettingsSection {
    pub const ALL: [SettingsSection; 9] = [
        SettingsSection::General,
        SettingsSection::Appearance,
        SettingsSection::Model,
        SettingsSection::Providers,
        SettingsSection::Mcp,
        SettingsSection::Shortcuts,
        SettingsSection::Daemon,
        SettingsSection::Data,
        SettingsSection::About,
    ];

    pub fn title(self) -> &'static str {
        match self {
            SettingsSection::General => "通用",
            SettingsSection::Appearance => "外观",
            SettingsSection::Model => "模型",
            SettingsSection::Providers => "模型服务商",
            SettingsSection::Mcp => "MCP 服务",
            SettingsSection::Shortcuts => "快捷键",
            SettingsSection::Daemon => "后台服务",
            SettingsSection::Data => "数据位置",
            SettingsSection::About => "关于",
        }
    }

    pub fn icon(self) -> IconName {
        match self {
            SettingsSection::General => IconName::Settings,
            SettingsSection::Appearance => IconName::Contrast,
            SettingsSection::Model => IconName::Cpu,
            SettingsSection::Providers => IconName::Server,
            SettingsSection::Mcp => IconName::Globe,
            SettingsSection::Shortcuts => IconName::Keyboard,
            SettingsSection::Daemon => IconName::Terminal,
            SettingsSection::Data => IconName::Database,
            SettingsSection::About => IconName::Info,
        }
    }

    /// Extra search terms besides the section title.
    pub fn keywords(self) -> &'static str {
        match self {
            SettingsSection::General => "general 名称 显示名称 diff 通用",
            SettingsSection::Appearance => "appearance 字体 主题 外观 颜色",
            SettingsSection::Model => "model 模型 上下文窗口 思考强度",
            SettingsSection::Providers => "providers provider 服务商 api key 接口",
            SettingsSection::Mcp => "mcp 连接器 服务",
            SettingsSection::Shortcuts => "shortcuts shortcut 快捷键 键盘",
            SettingsSection::Daemon => "daemon 后台 守护进程 重启",
            SettingsSection::Data => "data 数据 目录 数据库 sessions.db",
            SettingsSection::About => "about 关于 版本 内核 version",
        }
    }

    /// Whether this section matches a search query by title or keywords.
    pub fn matches(self, query: &str) -> bool {
        let query = query.trim().to_lowercase();
        if query.is_empty() {
            return true;
        }
        self.title().to_lowercase().contains(&query) || self.keywords().contains(&query)
    }
}

/// Tabs of the right inspector panel.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RightTab {
    Overview,
    Changes,
    Trace,
    Config,
    /// Preview of the image selected from a transcript image link.
    Image,
}

/// How the sidebar conversation list is grouped.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SidebarMode {
    #[default]
    ByWorkspace,
    ByTime,
}

/// Sidebar conversation filter: all sessions, only favorites, or only sessions with one tag.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum SessionFilter {
    #[default]
    All,
    Favorites,
    Tag(String),
}

/// Filter of the trace timeline.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TraceFilter {
    #[default]
    All,
    Thinking,
    Tool,
    Failed,
}

/// One category of the context-window composition.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContextCategory {
    SystemPrompt,
    ToolDefs,
    ToolOutputs,
    Conversation,
    SkillsInstructions,
    Mcp,
}

/// One token slice of the context-window composition.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ContextSlice {
    pub category: ContextCategory,
    pub tokens: u64,
}

/// Context-window usage split into its main parts.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ContextBreakdown {
    pub used: u64,
    pub window: u64,
    pub slices: Vec<ContextSlice>,
}

impl ContextBreakdown {
    pub fn tokens(&self, category: ContextCategory) -> u64 {
        self.slices
            .iter()
            .filter(|slice| slice.category == category)
            .map(|slice| slice.tokens)
            .sum()
    }

    /// Popover grouping: system prompt, tools, conversation, MCP and skills.
    pub fn popover_parts(&self) -> [(&'static str, u64); 5] {
        let skills = self.tokens(ContextCategory::SkillsInstructions);
        let conversation = self
            .tokens(ContextCategory::Conversation)
            .saturating_add(self.tokens(ContextCategory::ToolOutputs));
        [
            ("基础提示词", self.tokens(ContextCategory::SystemPrompt)),
            (
                "工具及子智能体",
                self.tokens(ContextCategory::ToolDefs),
            ),
            ("对话消息", conversation),
            (
                "连接器及 MCP",
                self.tokens(ContextCategory::Mcp),
            ),
            ("技能", skills),
        ]
    }
}

/// Static token parts of the prompt/tool overhead, cached separately from live messages.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct StaticContextParts {
    prompt: onez_core::agent::SystemPromptTokens,
    tool_defs: u64,
    mcp_tokens: u64,
}

/// Resolved configuration and labels of one task preset.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedPreset {
    pub level: PresetLevel,
    pub model_key: Option<String>,
    pub model_label: String,
    pub context_window: Option<u64>,
    pub thinking: ThinkingLevel,
    pub thinking_label: String,
    pub detail: String,
}

/// Grouping of the Changes inspector tab.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ChangesMode {
    /// Changes grouped by conversation turn (each user message starts a new turn).
    #[default]
    ByTurn,
    /// All changes across the session aggregated per file.
    Overall,
}

/// Execution status of a tool call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolStatus {
    Running,
    Done,
    Error,
}

/// Presentation status of a conversation in the sidebar list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionStatus {
    /// The run is actively streaming a reply or executing a tool.
    Running,
    /// The run is open but waiting for the model (first response, retry backoff, or between tools).
    Waiting,
    /// The last run completed while the conversation was not being viewed.
    Unread,
    /// The last run ended with an error.
    Error,
}

impl SessionStatus {
    /// Short Chinese label shown beside the status indicator.
    pub fn label(self) -> &'static str {
        match self {
            SessionStatus::Running => "进行中",
            SessionStatus::Waiting => "等待中",
            SessionStatus::Unread => "未读",
            SessionStatus::Error => "错误",
        }
    }
}

/// Live state of one tool call.
#[derive(Debug, Clone)]
pub struct ToolUi {
    pub name: String,
    pub args: serde_json::Value,
    pub status: ToolStatus,
    pub output: String,
}

/// Inline editing state of one queued follow-up message.
#[derive(Debug, Clone)]
pub struct QueueEdit {
    pub index: usize,
    pub text: String,
}

/// An image attached to the composer, waiting to be sent with the next prompt.
#[derive(Clone)]
pub struct ImageAttachment {
    pub content: ImageContent,
    pub label: String,
    /// Cache key of the original content, also used by the image preview.
    pub key: String,
}

/// Composer contents kept per conversation, so switching conversations never drops an unsent
/// draft. The unsent new conversation uses the key `"new"`.
#[derive(Clone, Default)]
pub struct ComposerDraft {
    pub input: String,
    pub images: Vec<ImageAttachment>,
    /// Message being edited in this conversation, if any.
    pub edit_message_index: Option<usize>,
}

/// Maximum number of images attached to a single prompt.
pub const MAX_PENDING_IMAGES: usize = 8;

/// Decodes an image block into a bitmap no larger than `max_side` on either side.
pub(crate) fn preview_bitmap(content: &ImageContent, max_side: u32) -> Option<Bitmap> {
    let png = onez_core::image::preview_png(content, max_side).ok()?;
    Bitmap::from_png(&png).ok()
}

/// An image selected from a transcript image link, shown in the right inspector.
#[derive(Clone)]
pub struct SelectedImage {
    pub content: ImageContent,
    /// Display name shown in the transcript link and inspector header.
    pub label: String,
    /// Where the image came from (`user` / `tool`).
    pub source: &'static str,
    /// Cache key of the original content.
    pub key: String,
    /// Decoded metadata of the original image, when it could be read.
    pub info: Option<onez_core::image::ImageInfo>,
}

/// Live state of a running session.
#[derive(Debug, Clone, Default)]
pub struct RunUi {
    pub streaming: Option<AssistantMessage>,
    pub tools: HashMap<String, ToolUi>,
    pub queue: Vec<String>,
    pub queue_open: bool,
    /// The queued message currently open in the inline editor.
    pub queue_edit: Option<QueueEdit>,
    pub retry_notice: Option<String>,
}

impl RunUi {
    /// Whether the run is waiting for the model rather than actively streaming a reply or
    /// executing a tool. Retry backoff is also a waiting phase.
    pub fn is_waiting(&self) -> bool {
        self.retry_notice.is_some()
            || (self.streaming.is_none()
                && !self
                    .tools
                    .values()
                    .any(|tool| tool.status == ToolStatus::Running))
    }
}

/// One item in the composer's `/` completion popup: a built-in command or a skill.
#[derive(Debug, Clone)]
pub enum SlashEntry {
    Command(BuiltinCommand),
    Skill(Skill),
}

impl SlashEntry {
    pub fn name(&self) -> &str {
        match self {
            SlashEntry::Command(command) => command.name(),
            SlashEntry::Skill(skill) => &skill.name,
        }
    }

    pub fn description(&self) -> &str {
        match self {
            SlashEntry::Command(command) => command.spec().description,
            SlashEntry::Skill(skill) => &skill.description,
        }
    }
}

/// Event delivered from the daemon subscription to the UI thread.
#[derive(Debug, Clone)]
#[allow(clippy::large_enum_variant)]
pub enum AppEvent {
    /// Initial/resync live state of all active runs.
    Snapshot(DaemonSnapshot),
    /// Incremental run/queue/memory event.
    Ui(UiEvent),
    /// A background daemon restart finished; the new client or error sits in the restart slot.
    DaemonRestartDone,
}

/// Form state of the skill editor dialog.
#[derive(Debug, Clone)]
pub struct SkillForm {
    pub editing: Option<Skill>,
    pub scope: SkillScope,
    pub name: String,
    pub description: String,
    pub instructions: String,
    pub error: Option<String>,
}

/// Form state of the provider editor dialog.
#[derive(Debug, Clone)]
pub struct ProviderFormEdit {
    pub editing: bool,
    pub form: ProviderForm,
    pub error: Option<String>,
}

/// In-place conversation rewrite awaiting confirmation because later turns would be dropped.
#[derive(Debug, Clone)]
pub enum PendingRewind {
    Regenerate {
        user_index: usize,
        prompt: String,
        images: Vec<ImageContent>,
        later_turns: usize,
    },
    Edit {
        message_index: usize,
        prompt: String,
    },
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
    /// Filter applied to the sidebar conversation list (all / favorites / one tag).
    pub session_filter: SessionFilter,
    pub trace_filter: TraceFilter,
    pub trace_query: String,
    pub trace_expanded: HashSet<String>,
    pub trace_expand_all: bool,
    /// Explicit open/collapsed overrides per trace turn; default keeps only the newest turn open.
    pub trace_turn_open: HashMap<usize, bool>,
    /// Whether the Changes tab also lists filtered process artifacts.
    pub show_process_artifacts: bool,
    pub prompt_sections_expanded: HashSet<String>,
    /// File previewed in the inline diff viewer.
    pub changes_preview: Option<String>,
    /// Files restored by the rollback action; hidden from the changes list until new edits.
    pub rolled_back_paths: HashSet<String>,
    /// Turn indices collapsed in the Changes tab's per-turn list.
    pub changes_collapsed_turns: HashSet<usize>,
    /// Height of the fixed inline Diff preview in the Changes tab; user-adjustable via divider.
    pub changes_preview_height: f32,
    /// Row rectangles of the Changes list from the last frame, used to reveal hover actions.
    pub(crate) changes_row_rects: HashMap<String, Rect>,
    pub sidebar_collapsed: bool,
    pub inspector_open: bool,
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
    /// Pending in-place regenerate/edit confirmation when later turns would be replaced.
    pub pending_rewind: Option<PendingRewind>,
    pub pending_rename_session: Option<String>,
    pub rename_session_input: String,
    pub memory_input_user: String,
    pub memory_input_project: String,
    pub pending_toast: Option<String>,
    /// Steered user messages already rendered optimistically from [`UiEvent::Steered`], waiting
    /// for the agent's injected user `MessageEnd` to arrive so that duplicate is skipped.
    pub pending_steered: Vec<(String, AgentMessage)>,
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
                    self.session = Some(
                        self.store
                            .load(&session.id)
                            .unwrap_or(session),
                    );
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
            session_filter: SessionFilter::All,
            trace_filter: TraceFilter::All,
            trace_query: String::new(),
            trace_expanded: HashSet::new(),
            trace_expand_all: false,
            trace_turn_open: HashMap::new(),
            show_process_artifacts: false,
            prompt_sections_expanded: HashSet::new(),
            changes_preview: None,
            rolled_back_paths: HashSet::new(),
            changes_collapsed_turns: HashSet::new(),
            changes_preview_height: crate::inspector::CHANGES_PREVIEW_HEIGHT,
            changes_row_rects: HashMap::new(),
            sidebar_collapsed: false,
            inspector_open: true,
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
            pending_rewind: None,
            pending_rename_session: None,
            rename_session_input: String::new(),
            memory_input_user: String::new(),
            memory_input_project: String::new(),
            pending_toast: None,
            pending_steered: Vec::new(),
            window_size: None,
            window_fit_pending: true,
        };
        app.refresh_summaries();
        if migrated_presets {
            app.save_config();
        }
        app
    }

    // ---- persistence & workspace helpers ------------------------------------------------

    pub fn save_config(&mut self) {
        if let Err(err) = self.config.save(&self.paths) {
            self.pending_toast = Some(format!("无法保存配置：{err}"));
        }
        // Active runs pick this up when their next turn resolves its model/thinking binding.
        if let Some(service) = &self.service {
            let _ = service.update_config(self.config.clone());
        }
    }

    /// Records the current inner window size in memory; persisted on close.
    pub fn remember_window_size(&mut self, width: f32, height: f32) {
        if width < 1.0 || height < 1.0 {
            return;
        }
        self.window_size = Some((width.round() as u32, height.round() as u32));
    }

    /// Writes the last remembered window size to `config.json` when it changed.
    pub fn persist_window_size(&mut self) {
        let Some((width, height)) = self.window_size else {
            return;
        };
        if self.config.window_width == Some(width) && self.config.window_height == Some(height) {
            return;
        }
        self.config.window_width = Some(width);
        self.config.window_height = Some(height);
        self.save_config();
    }

    pub fn refresh_summaries(&mut self) {
        self.summaries = self.store.list();
    }

    pub fn reload_context(&mut self) {
        self.context = WorkspaceContext::load(&self.paths, &self.workspace);
    }

    /// Enables or disables one global MCP server for the current session only.
    pub fn set_session_mcp_enabled(&mut self, id: &str, enabled: bool) {
        let (session_id, disabled) = {
            let Some(session) = self.session.as_mut() else {
                return;
            };
            if enabled {
                session.disabled_mcps.retain(|item| item != id);
            } else if !session.disabled_mcps.iter().any(|item| item == id) {
                session.disabled_mcps.push(id.to_string());
            }
            (session.id.clone(), session.disabled_mcps.clone())
        };
        let result = self
            .service
            .as_ref()
            .map(|service| service.set_session_mcp(&session_id, disabled));
        match result {
            Some(Ok(updated)) => {
                if let Some(session) = self.session.as_mut() {
                    if session.id == updated.id {
                        session.disabled_mcps = updated.disabled_mcps;
                        session.updated_at = updated.updated_at;
                    }
                }
            }
            Some(Err(err)) => self.pending_toast = Some(format!("无法保存会话：{err}")),
            None => {
                if let Some(session) = self.session.as_mut() {
                    if let Err(err) = self.store.save(session) {
                        self.pending_toast = Some(format!("无法保存会话：{err}"));
                    }
                }
            }
        }
    }

    /// Enables or disables one skill for the current session only.
    pub fn set_session_skill_enabled(&mut self, name: &str, enabled: bool) {
        let (session_id, disabled) = {
            let Some(session) = self.session.as_mut() else {
                return;
            };
            if enabled {
                session.disabled_skills.retain(|item| item != name);
            } else if !session.disabled_skills.iter().any(|item| item == name) {
                session.disabled_skills.push(name.to_string());
            }
            (session.id.clone(), session.disabled_skills.clone())
        };
        let result = self
            .service
            .as_ref()
            .map(|service| service.set_session_skills(&session_id, disabled));
        match result {
            Some(Ok(updated)) => {
                if let Some(session) = self.session.as_mut() {
                    if session.id == updated.id {
                        session.disabled_skills = updated.disabled_skills;
                        session.updated_at = updated.updated_at;
                    }
                }
            }
            Some(Err(err)) => self.pending_toast = Some(format!("无法保存会话：{err}")),
            None => {
                if let Some(session) = self.session.as_mut() {
                    if let Err(err) = self.store.save(session) {
                        self.pending_toast = Some(format!("无法保存会话：{err}"));
                    }
                }
            }
        }
    }

    pub fn reload_catalog(&mut self) {
        let (catalog, diagnostics) = self.config.catalog();
        self.catalog = catalog;
        self.catalog_diags = diagnostics;
    }

    pub fn workspace_name(&self) -> String {
        self.workspace
            .file_name()
            .map(|name| name.to_string_lossy().to_string())
            .filter(|name| !name.is_empty())
            .unwrap_or_else(|| display_path(&self.workspace))
    }

    /// Whether the active conversation has started (any message or a live run), which locks
    /// workspace changes until a new task is created.
    pub fn workspace_locked(&self) -> bool {
        self.active_running()
            || self
                .session
                .as_ref()
                .is_some_and(|session| !session.messages.is_empty())
    }

    /// Switches the active workspace and persists the choice.
    pub fn set_workspace(&mut self, path: PathBuf) {
        if !path.is_dir() {
            return;
        }
        let changed = path != self.workspace;
        if changed && self.workspace_locked() {
            self.pending_toast = Some("对话已开始，无法修改工作区；请新建任务后再切换".into());
            return;
        }
        self.workspace = path;
        self.config.add_workspace(&self.workspace);
        self.save_config();
        let key = self.workspace.to_string_lossy().to_string();
        self.expanded_ws.insert(key);
        if changed {
            // The active session belongs to the previous workspace.
            if self
                .session
                .as_ref()
                .is_some_and(|s| s.workspace != self.workspace.to_string_lossy())
            {
                self.session = None;
                self.switch_conversation_draft(Self::NEW_CONVERSATION_KEY);
                self.config.last_session = None;
                self.save_config();
            }
            self.reload_context();
        } else {
            self.reload_context();
        }
        self.refresh_summaries();
    }

    pub fn add_workspace(&mut self, path: PathBuf) {
        if !path.is_dir() {
            return;
        }
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| path.to_string_lossy().to_string());
        if self.workspace_locked() {
            let text = path.to_string_lossy().to_string();
            let existed = self
                .config
                .workspaces
                .iter()
                .any(|ws| ws.eq_ignore_ascii_case(&text));
            if !existed {
                self.config.workspaces.push(text);
                self.save_config();
                self.refresh_summaries();
                self.pending_toast = Some(format!(
                    "已添加工作区：{name}（对话已开始，当前工作区不变）"
                ));
            } else {
                self.pending_toast = Some("对话已开始，无法修改当前工作区；请新建任务后再切换".into());
            }
            return;
        }
        self.set_workspace(path);
        self.pending_toast = Some(format!("已添加工作区：{name}"));
    }

    pub fn remove_workspace(&mut self, ws: &str) {
        if self.workspace_locked()
            && self
                .workspace
                .to_string_lossy()
                .eq_ignore_ascii_case(ws)
        {
            self.pending_toast = Some("对话已开始，无法移除当前工作区；请新建任务后再操作".into());
            return;
        }
        self.config.remove_workspace(ws);
        if self.workspace.to_string_lossy() == ws {
            if let Some(next) = self.config.workspaces.first() {
                let path = PathBuf::from(next);
                self.workspace = path;
                self.reload_context();
            }
        }
        self.save_config();
        self.refresh_summaries();
    }

    pub fn pick_workspace(&mut self, ui: &mut Ui) {
        ui.show_file_dialog(
            "add_workspace",
            FileDialog::open_folder().title("选择工作区文件夹"),
        );
    }

    /// Opens the system folder picker to link an existing skill folder into `scope`.
    pub fn pick_skill_link(&mut self, ui: &mut Ui, scope: SkillScope) {
        let (key, title) = match scope {
            SkillScope::Project => ("link_skill_project", "选择要链接的项目技能文件夹"),
            SkillScope::User => ("link_skill_user", "选择要链接的用户技能文件夹"),
        };
        ui.show_file_dialog(key, FileDialog::open_folder().title(title));
    }

    /// Links an existing skill folder (or a folder of skill folders) into the skills root for
    /// `scope`, then reloads the workspace context. Existing links are kept; deleting the linked
    /// skill later only removes the link, never the source folder.
    pub fn link_skill_folder(
        &mut self,
        source: &Path,
        scope: SkillScope,
    ) -> Result<onez_core::skills::LinkOutcome, String> {
        let root = match scope {
            SkillScope::Project => self.workspace.join(".agents").join("skills"),
            SkillScope::User => self.paths.user_skills_dir(),
        };
        let outcome = onez_core::skills::link_skill_dir(&root, source)?;
        self.reload_context();
        Ok(outcome)
    }

    // ---- image attachments ------------------------------------------------------------------

    /// Opens the system file picker for one or more image files.
    pub fn pick_images(&mut self, ui: &mut Ui) {
        ui.show_file_dialog(
            "add_images",
            FileDialog::open_files()
                .title("选择图片")
                .filter("图片", &onez_core::image::IMAGE_EXTENSIONS),
        );
    }

    /// Normalizes image bytes (clipboard screenshots, files) and attaches them to the composer.
    pub fn attach_image_bytes(&mut self, bytes: &[u8], label: &str) -> Result<(), String> {
        if self.pending_images.len() >= MAX_PENDING_IMAGES {
            return Err(format!("一次最多添加 {MAX_PENDING_IMAGES} 张图片"));
        }
        let content = onez_core::image::image_content_from_bytes(bytes)?;
        self.pending_images.push(ImageAttachment {
            content,
            label: label.to_string(),
            key: util::new_id("pending"),
        });
        Ok(())
    }

    /// Loads an image file from disk and attaches it to the composer.
    pub fn attach_image_file(&mut self, path: &Path) -> Result<(), String> {
        if self.pending_images.len() >= MAX_PENDING_IMAGES {
            return Err(format!("一次最多添加 {MAX_PENDING_IMAGES} 张图片"));
        }
        let content = onez_core::image::image_content_from_file(path)?;
        let label = path
            .file_name()
            .map(|name| name.to_string_lossy().to_string())
            .unwrap_or_else(|| "图片".to_string());
        self.pending_images.push(ImageAttachment {
            content,
            label,
            key: util::new_id("pending"),
        });
        Ok(())
    }

    pub fn remove_pending_image(&mut self, index: usize) {
        if index < self.pending_images.len() {
            self.pending_images.remove(index);
        }
    }

    pub fn clear_pending_images(&mut self) {
        self.pending_images.clear();
    }

    /// Returns a cached display bitmap for `content` (decoded from the stored original), sized to
    /// at most `max_side` on either side. The cache key should include the size class.
    pub(crate) fn cached_image_bitmap(
        &mut self,
        key: &str,
        content: &ImageContent,
        max_side: u32,
    ) -> Option<Bitmap> {
        if let Some(cached) = self.image_cache.get(key) {
            return cached.clone();
        }
        let bitmap = preview_bitmap(content, max_side);
        self.image_cache.insert(key.to_string(), bitmap.clone());
        bitmap
    }

    /// Returns cached metadata of the stored original image for hover cards and the inspector.
    pub(crate) fn cached_image_info(
        &mut self,
        key: &str,
        content: &ImageContent,
    ) -> Option<onez_core::image::ImageInfo> {
        if let Some(cached) = self.image_info_cache.get(key) {
            return cached.clone();
        }
        let info = onez_core::image::image_info(content).ok();
        self.image_info_cache.insert(key.to_string(), info.clone());
        info
    }

    /// Shows `content` in the right inspector's Image tab, opening the inspector when hidden.
    pub(crate) fn select_image(&mut self, key: &str, content: &ImageContent, label: &str, source: &'static str) {
        let info = self.cached_image_info(key, content);
        self.selected_image = Some(SelectedImage {
            content: content.clone(),
            label: label.to_string(),
            source,
            key: key.to_string(),
            info,
        });
        self.right_tab = RightTab::Image;
        self.inspector_open = true;
    }

    /// Clears the image preview and leaves the Image tab (closing the inspector when no other tab applies).
    pub(crate) fn close_image_preview(&mut self) {
        self.selected_image = None;
        if self.right_tab == RightTab::Image {
            self.right_tab = RightTab::Overview;
        }
    }

    // ---- navigation & sessions ----------------------------------------------------------

    pub fn navigate(&mut self, page: Page) {
        if page != Page::Task {
            self.reload_context();
        }
        if page == Page::Memory {
            self.memory_input_user.clear();
            self.memory_input_project.clear();
        }
        self.page = page;
        if page == Page::Task {
            self.clear_active_unread();
        }
    }

    /// Clears the completed-unread marker of the currently open conversation.
    pub fn clear_active_unread(&mut self) {
        if let Some(id) = self.session.as_ref().map(|session| session.id.clone()) {
            self.completed_unread.remove(&id);
        }
    }

    /// Sidebar presentation status of a conversation.
    pub fn session_status(&self, id: &str) -> Option<SessionStatus> {
        if let Some(run) = self.runs.get(id) {
            return Some(if run.is_waiting() {
                SessionStatus::Waiting
            } else {
                SessionStatus::Running
            });
        }
        if self.run_errors.contains_key(id) {
            return Some(SessionStatus::Error);
        }
        if self.completed_unread.contains(id) {
            return Some(SessionStatus::Unread);
        }
        None
    }

    /// Key of the unsent new conversation in the draft map.
    pub const NEW_CONVERSATION_KEY: &'static str = "new";

    /// Stores the current composer contents under the active conversation key and restores the
    /// draft of `key` (used whenever the active conversation changes).
    pub(crate) fn switch_conversation_draft(&mut self, key: &str) {
        if self.draft_key == key {
            return;
        }
        let previous = self.draft_key.clone();
        self.store_draft_under(&previous);
        self.restore_draft(key);
    }

    /// Saves `input`, attached images and edit state under `key`; empty drafts are dropped.
    pub(crate) fn store_draft_under(&mut self, key: &str) {
        let draft = ComposerDraft {
            input: std::mem::take(&mut self.input),
            images: std::mem::take(&mut self.pending_images),
            edit_message_index: self.edit_message_index.take(),
        };
        if draft.input.is_empty() && draft.images.is_empty() && draft.edit_message_index.is_none() {
            self.drafts.remove(key);
        } else {
            self.drafts.insert(key.to_string(), draft);
        }
    }

    /// Restores the draft stored for `key` (or an empty composer) without saving the current one.
    pub(crate) fn restore_draft(&mut self, key: &str) {
        self.draft_key = key.to_string();
        let draft = self.drafts.remove(key).unwrap_or_default();
        self.input = draft.input;
        self.pending_images = draft.images;
        self.edit_message_index = draft.edit_message_index;
        // Move the caret to the end of the restored text on the next composer frame.
        self.pending_input = (!self.input.is_empty()).then(|| self.input.clone());
        self.slash_index = 0;
        self.slash_expanded = false;
    }

    pub fn new_task(&mut self) {
        self.switch_conversation_draft(Self::NEW_CONVERSATION_KEY);
        self.session = None;
        self.reset_inspector_state();
        self.image_cache.clear();
        self.image_info_cache.clear();
        self.page = Page::Task;
        self.pending_scroll_user = None;
        self.history_query.clear();
        self.config.last_session = None;
        self.save_config();
    }

    /// Starts a fresh conversation using the default Middle preset (falling back to a plain new
    /// task when no model is configured yet).
    pub fn new_task_default(&mut self) {
        if !self.start_with_preset(PresetLevel::Middle) {
            self.new_task();
        }
    }

    /// Spawns a fresh client process and closes this window.
    pub fn restart_client(&mut self, ui: &mut Ui) {
        self.persist_window_size();
        self.save_config();
        let exe = match std::env::current_exe() {
            Ok(exe) => exe,
            Err(err) => {
                self.pending_toast = Some(format!("无法定位客户端程序：{err}"));
                return;
            }
        };
        let args: Vec<String> = std::env::args().skip(1).collect();
        let mut command = std::process::Command::new(&exe);
        command.args(&args);
        #[cfg(target_os = "windows")]
        {
            use std::os::windows::process::CommandExt;
            const DETACHED_PROCESS: u32 = 0x0000_0008;
            const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
            command.creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP);
        }
        match command.spawn() {
            Ok(_) => ui.request_close(),
            Err(err) => {
                self.pending_toast = Some(format!("无法启动新的客户端进程：{err}"));
            }
        }
    }

    fn reset_inspector_state(&mut self) {
        self.changes_cache = None;
        self.changes_preview = None;
        self.rolled_back_paths.clear();
        self.changes_collapsed_turns.clear();
        self.changes_row_rects.clear();
        self.trace_filter = TraceFilter::All;
        self.trace_query.clear();
        self.trace_expanded.clear();
        self.trace_expand_all = false;
        self.trace_turn_open.clear();
        self.show_process_artifacts = false;
        self.prompt_sections_expanded.clear();
        self.selected_image = None;
        if self.right_tab == RightTab::Image {
            self.right_tab = RightTab::Overview;
        }
    }

    pub fn open_session(&mut self, id: &str) {
        self.completed_unread.remove(id);
        let Some(mut session) = self.store.load(id) else {
            self.pending_toast = Some("无法加载该会话".into());
            self.refresh_summaries();
            return;
        };
        self.switch_conversation_draft(id);
        if !self.runs.contains_key(id) {
            session::repair_interrupted_session(&mut session);
        }
        // Sessions created before per-session model settings existed inherit the current
        // defaults once; they then keep their own choices independent of other sessions.
        if session.model_config.is_empty() {
            session.model_config = self.config.model_config_snapshot();
            if let Some(service) = &self.service {
                let _ = service.set_session_model_config(
                    &session.id,
                    &self.workspace,
                    session.model_config.clone(),
                );
            } else {
                let _ = self.store.save_meta(&mut session);
            }
        }
        let ws = PathBuf::from(&session.workspace);
        if ws != self.workspace && ws.is_dir() {
            self.workspace = ws;
            self.config.add_workspace(&self.workspace);
            self.reload_context();
        }
        self.expanded_ws
            .insert(self.workspace.to_string_lossy().to_string());
        self.config.last_session = Some(session.id.clone());
        self.config.last_workspace = Some(self.workspace.to_string_lossy().to_string());
        self.save_config();
        self.session = Some(session);
        self.reset_inspector_state();
        self.image_cache.clear();
        self.image_info_cache.clear();
        self.page = Page::Task;
        self.pending_scroll_user = None;
        self.history_query.clear();
    }

    pub fn begin_rename_session(&mut self, id: &str) {
        let Some(summary) = self.summaries.iter().find(|summary| summary.id == id) else {
            return;
        };
        self.rename_session_input = summary.title.clone();
        self.pending_rename_session = Some(id.to_string());
    }

    pub fn cancel_rename_session(&mut self) {
        self.pending_rename_session = None;
        self.rename_session_input.clear();
    }

    pub fn confirm_rename_session(&mut self) {
        let Some(id) = self.pending_rename_session.clone() else {
            return;
        };
        let title = self.rename_session_input.trim().to_string();
        if title.is_empty() {
            self.pending_toast = Some("会话名称不能为空".into());
            return;
        }
        let result = match &self.service {
            Some(service) => service.rename_session(&id, &title),
            None => self.store.rename_session(&id, &title),
        };
        match result {
            Ok(()) => {
                if let Some(session) = self.session.as_mut() {
                    if session.id == id {
                        session.title = title;
                    }
                }
                self.pending_rename_session = None;
                self.rename_session_input.clear();
                self.refresh_summaries();
                self.pending_toast = Some("会话已重命名".into());
            }
            Err(err) => self.pending_toast = Some(format!("无法重命名会话：{err}")),
        }
    }

    pub fn delete_session(&mut self, id: &str) {
        let result = self
            .service
            .as_ref()
            .map(|service| service.delete_session(id));
        match result {
            Some(Ok(())) => {}
            Some(Err(err)) => {
                self.pending_toast = Some(format!("无法删除会话：{err}"));
                return;
            }
            None => {
                let workspace = self.store.workspace_of(id);
                let _ = self.store.delete(id);
                if let Some(workspace) = workspace {
                    onez_core::session::remove_session_tmp_dir(&workspace, id);
                }
            }
        }
        if self.session.as_ref().is_some_and(|s| s.id == id) {
            self.session = None;
            self.switch_conversation_draft(Self::NEW_CONVERSATION_KEY);
            self.drafts.remove(id);
            self.image_cache.clear();
            self.image_info_cache.clear();
            if self.config.last_session.as_deref() == Some(id) {
                self.config.last_session = None;
                self.save_config();
            }
        } else {
            self.drafts.remove(id);
        }
        self.runs.remove(id);
        self.run_errors.remove(id);
        self.completed_unread.remove(id);
        self.compacting.remove(id);
        self.refresh_summaries();
        self.pending_toast = Some("会话已删除".into());
    }

    // ---- running state ------------------------------------------------------------------

    pub fn active_session_id(&self) -> Option<String> {
        self.session.as_ref().map(|s| s.id.clone())
    }

    pub fn is_running(&self, session_id: &str) -> bool {
        self.runs.contains_key(session_id)
    }

    pub fn active_running(&self) -> bool {
        self.active_session_id()
            .is_some_and(|id| self.runs.contains_key(&id))
    }

    /// Selected model key for the active conversation: the session's own choice when it has
    /// one, otherwise the global default used for new tasks.
    pub fn selected_model_key(&self) -> Option<String> {
        if let Some(session) = &self.session {
            if !session.model_config.is_empty() {
                return session
                    .model_config
                    .model
                    .clone()
                    .or_else(|| self.config.selected_model_key());
            }
        }
        self.config.selected_model_key()
    }

    /// Model choices used for the active conversation: the session's own config when present,
    /// otherwise a snapshot of the global defaults.
    fn active_model_config(&self) -> SessionModelConfig {
        match &self.session {
            Some(session) if !session.model_config.is_empty() => session.model_config.clone(),
            _ => self.config.model_config_snapshot(),
        }
    }

    /// Persists a session's model choices (local state plus daemon/session store).
    fn store_active_model_config(&mut self, model_config: SessionModelConfig) {
        let Some(session) = self.session.as_mut() else {
            return;
        };
        let effective_model = model_config
            .model
            .clone()
            .or_else(|| self.config.selected_model_key());
        session.model_config = model_config.clone();
        session.model = effective_model;
        let session_id = session.id.clone();
        let workspace = self.workspace.clone();
        let result = self
            .service
            .as_ref()
            .map(|service| service.set_session_model_config(&session_id, &workspace, model_config));
        match result {
            Some(Ok(updated)) => {
                if let Some(session) = self.session.as_mut() {
                    if session.id == updated.id {
                        session.model_config = updated.model_config.clone();
                        session.model = updated.model.clone();
                        session.updated_at = updated.updated_at;
                    }
                }
            }
            Some(Err(err)) => self.pending_toast = Some(format!("无法保存会话模型配置：{err}")),
            None => {
                let mut session = self.session.take();
                if let Some(active) = session.as_mut() {
                    if let Err(err) = self.store.save_meta(active) {
                        self.pending_toast = Some(format!("无法保存会话模型配置：{err}"));
                    }
                }
                self.session = session;
            }
        }
        // Switching the model or context budget can push the active conversation over the
        // auto-compaction threshold while idle; trigger compaction and notify the user.
        self.maybe_auto_compact();
    }

    /// Applies a change to the active session's model config, seeding from the global defaults
    /// the first time this session picks its own values.
    fn update_session_model_config(&mut self, update: impl FnOnce(&mut SessionModelConfig)) {
        let mut model_config = self.active_model_config();
        update(&mut model_config);
        self.store_active_model_config(model_config);
    }

    pub fn selected_model_label(&self) -> String {
        match self.selected_model_key() {
            Some(key) => {
                let id = self
                    .catalog
                    .iter()
                    .find(|m| m.key() == key)
                    .map(|m| m.id.clone())
                    .unwrap_or_else(|| key.rsplit('/').next().unwrap_or(&key).to_string());
                util::truncate_chars(&id, 26)
            }
            None => "选择模型".to_string(),
        }
    }

    pub fn select_model(&mut self, key: &str) {
        if self.session.is_some() {
            self.update_session_model_config(|config| config.select_model(key));
        } else {
            self.config.select_model(key);
            self.save_config();
        }
        self.pending_toast = Some(format!(
            "已切换模型：{}",
            self.selected_model_label()
        ));
    }

    fn preset_model(&self, preset: &TaskPreset) -> Option<ModelInfo> {
        let target = preset.model.as_deref()?.trim();
        if target.is_empty() {
            return None;
        }
        self.catalog.iter().find_map(|model| {
            (model.key().eq_ignore_ascii_case(target)
                || model.id.eq_ignore_ascii_case(target)
                || model.name.eq_ignore_ascii_case(target))
            .then(|| model.clone())
        })
    }

    /// Resolves what a preset will use right now (project config + active catalog).
    pub fn resolve_preset(&self, level: PresetLevel) -> ResolvedPreset {
        let preset = self.config.presets.for_level(level);
        let Some(info) = self
            .preset_model(preset)
            .or_else(|| self.selected_model_info())
        else {
            return ResolvedPreset {
                level,
                model_key: None,
                model_label: "未选择模型".into(),
                context_window: None,
                thinking: ThinkingLevel::Off,
                thinking_label: "—".into(),
                detail: "请先在设置中添加模型服务商".into(),
            };
        };
        let thinking = preset
            .thinking_level
            .as_deref()
            .and_then(onez_core::config::parse_thinking_level)
            .filter(|level| info.thinking_levels.contains(level))
            .unwrap_or_else(|| {
                onez_core::config::preset_thinking_level(&info.thinking_levels, level)
            });
        let explicit_context = preset
            .context_window
            .as_deref()
            .and_then(|text| onez_core::config::parse_context_window(text).ok().flatten())
            .map(|tokens| onez_core::config::effective_context_window(info.context_window, Some(tokens)));
        let context_window = explicit_context.or_else(|| {
            let native = info.context_window;
            if native == 0 {
                return None;
            }
            let stops = onez_core::config::context_window_presets(native);
            let picked = match level {
                PresetLevel::Easy => stops.first().copied(),
                PresetLevel::Middle => {
                    let target = (native / 2).min(128 * 1024);
                    stops
                        .iter()
                        .copied()
                        .min_by_key(|stop| stop.abs_diff(target))
                }
                PresetLevel::High => Some(native),
            };
            picked.map(|tokens| {
                onez_core::config::effective_context_window(native, Some(tokens))
            })
        });
        let context_label = context_window
            .map(util::format_token_count)
            .unwrap_or_else(|| "默认".into());
        let detail = format!(
            "{} · 上下文 {} · 思考 {}",
            info.id,
            context_label,
            thinking.as_str()
        );
        ResolvedPreset {
            level,
            model_key: Some(info.key()),
            model_label: info.id.clone(),
            context_window,
            thinking,
            thinking_label: thinking.as_str().to_string(),
            detail,
        }
    }

    /// Applies a preset's model/context/thinking to the config and starts a new task.
    pub fn start_with_preset(&mut self, level: PresetLevel) -> bool {
        let resolved = self.resolve_preset(level);
        let Some(key) = resolved.model_key.clone() else {
            self.pending_toast = Some("请先在设置中添加模型服务商".into());
            return false;
        };
        let Some(info) = self.catalog.iter().find(|model| model.key() == key).cloned() else {
            self.pending_toast = Some("预设指定的模型当前不可用".into());
            return false;
        };
        if self.config.selected_model_key().as_deref() != Some(key.as_str()) {
            self.config.select_model(&key);
        }
        self.config.set_thinking_level(&info.key(), resolved.thinking);
        if let Some(tokens) = resolved.context_window {
            self.config.set_context_window(&info, tokens);
        }
        self.save_config();
        self.new_task();
        self.focus_composer = true;
        self.pending_toast = Some(format!("{} · {}", level.label(), resolved.detail));
        true
    }

    /// Info of the currently selected model from the live catalog.
    pub fn selected_model_info(&self) -> Option<ModelInfo> {
        let key = self.selected_model_key()?;
        self.catalog
            .iter()
            .find(|m| m.key() == key)
            .or_else(|| self.catalog.iter().find(|m| m.id == key))
            .cloned()
    }

    /// Effective thinking level for a model in the active conversation: the session's own pick
    /// when supported, else the model's declared default.
    pub fn thinking_level_for(&self, info: &ModelInfo) -> ThinkingLevel {
        if let Some(session) = &self.session {
            if !session.model_config.is_empty() {
                return session.model_config.thinking_level_for_model(info);
            }
        }
        self.config.thinking_level_for_model(info)
    }

    /// Saves the thinking level chosen for one model (session-scoped when a session is open).
    pub fn set_model_thinking(&mut self, info: &ModelInfo, level: ThinkingLevel) {
        if self.session.is_some() {
            let key = info.key();
            self.update_session_model_config(|config| config.set_thinking_level(&key, level));
        } else {
            self.config.set_thinking_level(&info.key(), level);
            self.save_config();
        }
    }

    /// Effective context-window budget for a model in the active conversation.
    pub fn context_window_for(&self, info: &ModelInfo) -> u64 {
        if let Some(session) = &self.session {
            if !session.model_config.is_empty() {
                return session.model_config.context_window_for_model(info);
            }
        }
        self.config.context_window_for_model(info)
    }

    /// Saves the context-window budget chosen for one model (session-scoped when a session is
    /// open); applies to context progress and request trimming from the next turn onward.
    pub fn set_model_context_window(&mut self, info: &ModelInfo, tokens: u64) {
        if self.session.is_some() {
            let model = info.clone();
            self.update_session_model_config(|config| config.set_context_window(&model, tokens));
        } else {
            self.config.set_context_window(info, tokens);
            self.save_config();
        }
    }

    /// Current context usage of the active session: `(used tokens, model context window)`.
    /// The window is `0` when the selected model does not configure one.
    pub fn context_usage(&self) -> (u64, u64) {
        let replay_thinking = self
            .selected_model_info()
            .map(|model| model.replay_thinking)
            .unwrap_or(false);
        let used = match &self.session {
            Some(session) => {
                let partial = self
                    .runs
                    .get(&session.id)
                    .and_then(|run| run.streaming.as_ref());
                let overhead = if session::active_context_has_usage(&session.messages) {
                    0
                } else {
                    self.context_overhead_tokens()
                };
                session::context_tokens_with_overhead_for(
                    &session.messages,
                    partial,
                    overhead,
                    replay_thinking,
                )
            }
            None => 0,
        };
        let window = self
            .selected_model_info()
            .map(|model| self.context_window_for(&model))
            .unwrap_or(0);
        (used, window)
    }

    /// Context-window usage split into categories, scaled to the same total as [`Self::context_usage`].
    pub fn context_breakdown(&self) -> ContextBreakdown {
        let (used, window) = self.context_usage();
        let model = self
            .selected_model_info()
            .map(|info| info.id)
            .unwrap_or_else(|| self.selected_model_label());
        let workspace = self.workspace.to_string_lossy().to_string();
        let goal = self
            .session
            .as_ref()
            .and_then(|session| session.goal.clone())
            .unwrap_or_default();
        let disabled_mcps = self
            .session
            .as_ref()
            .map(|session| session.disabled_mcps.clone())
            .unwrap_or_default();
        let disabled_skills = self
            .session
            .as_ref()
            .map(|session| session.disabled_skills.clone())
            .unwrap_or_default();
        let skills_len: usize = self
            .context
            .skills
            .skills
            .iter()
            .map(|skill| skill.name.len() + skill.description.len() + skill.content.len())
            .sum();
        let memory_len = self.context.memory.user_files.len()
            + self.context.memory.project_files.len();
        let files_len: usize = self
            .context
            .context_files
            .iter()
            .map(|file| file.path.as_os_str().len() + file.content.len())
            .sum();
        let key = format!(
            "{model}|{workspace}|{goal}|{}|{}|{skills_len}|{memory_len}|{files_len}|{used}|{window}|{}",
            disabled_mcps.join(","),
            disabled_skills.join(","),
            self.session.as_ref().map_or(0, |session| session.messages.len()),
        );
        if let Ok(cache) = self.context_breakdown_cache.lock() {
            if let Some((cached_key, breakdown)) = cache.as_ref() {
                if cached_key == &key {
                    return breakdown.clone();
                }
            }
        }
        let static_key = format!(
            "{model}|{workspace}|{goal}|{}|{}|{skills_len}|{memory_len}|{files_len}",
            disabled_mcps.join(","),
            disabled_skills.join(","),
        );
        let parts = match self.context_parts_cache.lock().ok().and_then(|cache| {
            cache
                .as_ref()
                .filter(|(cached, _)| cached == &static_key)
                .map(|(_, parts)| *parts)
        }) {
            Some(parts) => parts,
            None => {
                let mcp_config = onez_core::mcp::load_codebuddy_config(&self.paths);
                let active_mcp = mcp_config.active_servers(&disabled_mcps);
                let prompt = onez_core::agent::system_prompt_tokens(
                    &self.paths,
                    &self.workspace,
                    &model,
                    &active_mcp,
                    if goal.is_empty() { None } else { Some(goal.as_str()) },
                    &disabled_skills,
                );
                let tool_defs =
                    onez_core::agent::builtin_tool_schema_tokens(&self.paths, &self.workspace);
                let mcp_tokens = prompt.mcp + active_mcp.len() as u64 * 320;
                let parts = StaticContextParts {
                    prompt,
                    tool_defs,
                    mcp_tokens,
                };
                if let Ok(mut cache) = self.context_parts_cache.lock() {
                    *cache = Some((static_key, parts));
                }
                parts
            }
        };
        let tool_defs = parts.tool_defs;
        let mcp_tokens = parts.mcp_tokens;
        let prompt = parts.prompt;
        let mut conversation = 0u64;
        let mut tool_outputs = 0u64;
        let replay_thinking = self
            .selected_model_info()
            .map(|model| model.replay_thinking)
            .unwrap_or(false);
        if let Some(session) = &self.session {
            for message in onez_core::compact::active_context_messages(&session.messages) {
                let tokens = session::estimate_message_tokens_with_replay(message, replay_thinking);
                if matches!(message, AgentMessage::ToolResult(_)) {
                    tool_outputs = tool_outputs.saturating_add(tokens);
                } else {
                    conversation = conversation.saturating_add(tokens);
                }
            }
            if let Some(partial) = self
                .runs
                .get(&session.id)
                .and_then(|run| run.streaming.as_ref())
            {
                conversation = conversation.saturating_add(
                    session::estimate_message_tokens_with_replay(
                        &AgentMessage::Assistant(Box::new(partial.clone())),
                        replay_thinking,
                    ),
                );
            }
        }
        let raw = [
            (ContextCategory::SystemPrompt, prompt.base),
            (ContextCategory::ToolDefs, tool_defs),
            (ContextCategory::ToolOutputs, tool_outputs),
            (ContextCategory::Conversation, conversation),
            (
                ContextCategory::SkillsInstructions,
                prompt.skills.saturating_add(prompt.project_instructions),
            ),
            (ContextCategory::Mcp, mcp_tokens),
        ];
        let fixed = prompt
            .base
            .saturating_add(tool_defs)
            .saturating_add(prompt.skills)
            .saturating_add(prompt.project_instructions)
            .saturating_add(mcp_tokens);
        let raw_total: u64 = raw.iter().map(|(_, tokens)| *tokens).sum();
        let mut slices: Vec<ContextSlice> = raw
            .iter()
            .map(|(category, tokens)| ContextSlice {
                category: *category,
                tokens: *tokens,
            })
            .collect();
        let set = |slices: &mut Vec<ContextSlice>, category: ContextCategory, tokens: u64| {
            if let Some(slice) = slices.iter_mut().find(|slice| slice.category == category) {
                slice.tokens = tokens;
            }
        };
        if used == 0 {
            for slice in &mut slices {
                slice.tokens = 0;
            }
        } else if used >= fixed && raw_total > 0 {
            let remaining = used.saturating_sub(fixed);
            let message_raw = conversation.saturating_add(tool_outputs);
            let (next_conversation, next_outputs) = if message_raw > 0 {
                let conv = ((conversation as u128 * remaining as u128) / message_raw.max(1) as u128)
                    as u64;
                (conv, remaining.saturating_sub(conv))
            } else {
                (remaining, 0)
            };
            set(&mut slices, ContextCategory::Conversation, next_conversation);
            set(&mut slices, ContextCategory::ToolOutputs, next_outputs);
        } else if raw_total > 0 && raw_total != used {
            let scaled: Vec<u64> = raw
                .iter()
                .map(|(_, tokens)| {
                    ((*tokens as u128 * used as u128) / raw_total.max(1) as u128) as u64
                })
                .collect();
            let scaled_total: u64 = scaled.iter().sum();
            slices = raw
                .iter()
                .zip(scaled)
                .map(|((category, _), tokens)| ContextSlice {
                    category: *category,
                    tokens,
                })
                .collect();
            if let Some(largest) = slices.iter_mut().max_by_key(|slice| slice.tokens) {
                largest.tokens = largest
                    .tokens
                    .saturating_add(used.saturating_sub(scaled_total));
            }
        }
        let breakdown = ContextBreakdown {
            used,
            window,
            slices,
        };
        if let Ok(mut cache) = self.context_breakdown_cache.lock() {
            *cache = Some((key, breakdown.clone()));
        }
        breakdown
    }

    /// Estimated tokens for the fixed per-request prompt parts (system prompt + tool schemas),
    /// used by the fallback context estimate when no provider usage anchor is available yet.
    fn context_overhead_tokens(&self) -> u64 {
        let model = self
            .selected_model_info()
            .map(|info| info.id)
            .unwrap_or_else(|| self.selected_model_label());
        let workspace = self.workspace.to_string_lossy().to_string();
        let goal = self
            .session
            .as_ref()
            .and_then(|session| session.goal.clone())
            .unwrap_or_default();
        let disabled_mcps = self
            .session
            .as_ref()
            .map(|session| session.disabled_mcps.clone())
            .unwrap_or_default();
        let disabled_skills = self
            .session
            .as_ref()
            .map(|session| session.disabled_skills.clone())
            .unwrap_or_default();
        let disabled_key = disabled_mcps.join(",");
        let disabled_skills_key = disabled_skills.join(",");
        let skills_len: usize = self
            .context
            .skills
            .skills
            .iter()
            .map(|skill| skill.name.len() + skill.description.len() + skill.content.len())
            .sum();
        let memory_len = self.context.memory.user_index.len()
            + self.context.memory.project_index.len()
            + self
                .context
                .memory
                .user_files
                .iter()
                .chain(self.context.memory.project_files.iter())
                .map(|file| file.title.len() + file.description.len())
                .sum::<usize>();
        let files_len: usize = self
            .context
            .context_files
            .iter()
            .map(|file| file.path.as_os_str().len() + file.content.len())
            .sum();
        let key = format!(
            "{model}|{workspace}|{goal}|{disabled_key}|{disabled_skills_key}|{skills_len}|{memory_len}|{files_len}"
        );
        if let Ok(cache) = self.context_overhead_cache.lock() {
            if let Some((cached_key, tokens)) = cache.as_ref() {
                if cached_key == &key {
                    return *tokens;
                }
            }
        }
        let mcp_config = onez_core::mcp::load_codebuddy_config(&self.paths);
        let active_mcp = mcp_config.active_servers(&disabled_mcps);
        let tokens = onez_core::agent::estimate_static_overhead_tokens_filtered(
            &self.paths,
            &self.workspace,
            &model,
            &active_mcp,
            if goal.is_empty() { None } else { Some(goal.as_str()) },
            &disabled_skills,
        );
        if let Ok(mut cache) = self.context_overhead_cache.lock() {
            *cache = Some((key, tokens));
        }
        tokens
    }

    pub fn toggle_appearance(&mut self, ui: &mut Ui) {
        let pref = if ui.theme().is_dark() {
            AppearancePref::Light
        } else {
            AppearancePref::Dark
        };
        self.set_appearance_pref(ui, pref);
    }

    pub fn set_appearance_pref(&mut self, ui: &mut Ui, pref: AppearancePref) {
        self.config.appearance = pref;
        self.save_config();
        ui.set_appearance(match pref {
            AppearancePref::System => Appearance::System,
            AppearancePref::Light => Appearance::Light,
            AppearancePref::Dark => Appearance::Dark,
        });
    }

    // ---- event plumbing -----------------------------------------------------------------

    fn ensure_service(&mut self, ui: &mut Ui) {
        if let Ok(mut slot) = self.waker.lock() {
            *slot = Some(ui.waker());
        }
    }

    fn drain_events(&mut self) {
        let events: Vec<AppEvent> = match self.events.lock() {
            Ok(mut queue) => queue.drain(..).collect(),
            Err(_) => Vec::new(),
        };
        for event in events {
            match event {
                AppEvent::Snapshot(snapshot) => self.apply_snapshot(snapshot),
                AppEvent::Ui(event) => self.handle_event(event),
                AppEvent::DaemonRestartDone => self.finish_pending_daemon_restart(),
            }
        }
    }

    fn apply_snapshot(&mut self, snapshot: DaemonSnapshot) {
        if let Some(current) = self.session.as_mut() {
            if let Some(live) = snapshot
                .active_sessions
                .iter()
                .find(|session| session.id == current.id)
            {
                *current = live.clone();
                self.changes_cache = None;
            }
        }
        for run in snapshot.runs {
            let tools = run
                .tools
                .into_iter()
                .map(|(id, tool)| {
                    let status = match tool.status {
                        ToolStatusWire::Running => ToolStatus::Running,
                        ToolStatusWire::Done => ToolStatus::Done,
                        ToolStatusWire::Error => ToolStatus::Error,
                    };
                    (
                        id,
                        ToolUi {
                            name: tool.name,
                            args: tool.args,
                            status,
                            output: tool.output,
                        },
                    )
                })
                .collect();
            let queue_open = !run.queue.is_empty();
            let queue_edit = run.editing.and_then(|index| {
                run.queue.get(index).map(|text| QueueEdit {
                    index,
                    text: text.clone(),
                })
            });
            self.runs.insert(
                run.session_id,
                RunUi {
                    streaming: run.streaming,
                    tools,
                    queue: run.queue,
                    queue_open,
                    queue_edit,
                    retry_notice: run.retry_notice,
                },
            );
        }
        self.refresh_summaries();
    }

    fn handle_event(&mut self, event: UiEvent) {
        match event {
            UiEvent::TurnStarted { session_id, text } => self.on_turn_started(&session_id, &text),
            UiEvent::Agent { session_id, event } => self.on_agent_event(&session_id, event),
            UiEvent::TurnSettled {
                session_id,
                messages,
                aborted: _,
                error,
            } => {
                if let Some(run) = self.runs.get_mut(&session_id) {
                    run.streaming = None;
                    run.tools.clear();
                    run.retry_notice = None;
                }
                if let Some(err) = error {
                    self.run_errors.insert(session_id.clone(), err);
                } else {
                    self.run_errors.remove(&session_id);
                }
                self.apply_messages(&session_id, messages);
            }
            UiEvent::RunFinished {
                session_id,
                messages,
                aborted,
                error,
            } => {
                let failed = error.is_some();
                if let Some(err) = error {
                    self.run_errors.insert(session_id.clone(), err);
                }
                let visible = self.page == Page::Task
                    && self.window_focused
                    && self
                        .session
                        .as_ref()
                        .is_some_and(|session| session.id == session_id);
                if failed || aborted || visible {
                    self.completed_unread.remove(&session_id);
                } else {
                    self.completed_unread.insert(session_id.clone());
                }
                self.apply_messages(&session_id, messages);
                self.runs.remove(&session_id);
                self.maybe_auto_compact();
            }
            UiEvent::SessionGoalCleared { session_id, goal } => {
                if let Some(session) = self.session.as_mut() {
                    if session.id == session_id && session.goal.as_deref() == Some(goal.as_str())
                    {
                        session.goal = None;
                        self.pending_toast =
                            Some(format!("会话目标已完成，已自动清除：{goal}"));
                        self.refresh_summaries();
                    }
                }
            }
            UiEvent::RunFailed { session_id, error } => {
                self.runs.remove(&session_id);
                self.run_errors.insert(session_id, error);
            }            UiEvent::QueueChanged {
                session_id,
                queue,
                editing,
            } => {
                if let Some(run) = self.runs.get_mut(&session_id) {
                    let had_items = !run.queue.is_empty();
                    if !queue.is_empty() && !had_items {
                        run.queue_open = true;
                    }
                    run.queue = queue;
                    if run.queue.is_empty() {
                        run.queue_open = false;
                    }
                    match editing {
                        Some(index) => {
                            if let Some(edit) = run.queue_edit.as_mut() {
                                edit.index = index;
                            }
                        }
                        None => run.queue_edit = None,
                    }
                }
            }
            UiEvent::Steered {
                session_id,
                message,
            } => {
                let mut inserted = false;
                if let Some(session) = self.session.as_mut() {
                    if session.id == session_id
                        && !session.messages.iter().any(|existing| existing == &message)
                    {
                        session.messages.push(message.clone());
                        session.refresh_title_from_messages();
                        inserted = true;
                    }
                }
                if inserted {
                    self.pending_steered.push((session_id, message));
                }
            }
            UiEvent::MemoryChanged => {
                self.reload_context();
                self.pending_toast = Some("记忆已更新".into());
            }
            UiEvent::TraceUpdated {
                session_id,
                trace,
                updated_at,
            } => {
                if let Some(session) = self.session.as_mut() {
                    if session.id == session_id {
                        session.trace = trace;
                        session.updated_at = updated_at;
                    }
                }
            }
            UiEvent::SessionTitleUpdated {
                session_id,
                title,
                fallback,
            } => {
                if let Some(session) = self.session.as_mut() {
                    if session.id == *session_id
                        && onez_core::title::should_apply_auto_title(session, &title, &fallback)
                    {
                        session.title = title.clone();
                    }
                }
                self.refresh_summaries();
            }
            UiEvent::CompactionStarted { session_id, auto } => {
                self.compacting.insert(session_id.clone());
                if auto {
                    self.auto_compacting.insert(session_id);
                    self.pending_toast = Some(format!(
                        "上下文达到 {}% 阈值，正在自动压缩上下文…",
                        onez_core::compact::AUTO_COMPACT_THRESHOLD_PERCENT
                    ));
                }
            }
            UiEvent::Compacted {
                session_id,
                messages,
                before_tokens,
                after_tokens,
                updated_at,
                error,
                auto,
            } => {
                self.compacting.remove(&session_id);
                self.auto_compacting.remove(&session_id);
                if let Some(err) = error {
                    self.pending_toast = Some(if auto {
                        format!("自动压缩上下文失败：{err}；本轮将按预算裁剪较早消息继续")
                    } else {
                        format!("压缩上下文失败：{err}")
                    });
                    return;
                }
                let Some(messages) = messages else {
                    return;
                };
                let mut applied = false;
                if let Some(session) = self.session.as_mut() {
                    if session.id == session_id {
                        session.messages = messages;
                        session.refresh_title_from_messages();
                        if updated_at > 0 {
                            session.updated_at = updated_at;
                        }
                        applied = true;
                    }
                }
                if applied {
                    // Prefer the persisted copy so trace baselines and timestamps stay in sync.
                    if let Some(saved) = self.store.load(&session_id) {
                        if let Some(session) = self.session.as_mut() {
                            if session.id == session_id {
                                *session = saved;
                            }
                        }
                    }
                    self.changes_cache = None;
                    self.edit_message_index = None;
                    self.pending_toast = Some(if auto {
                        format!(
                            "已自动压缩上下文（超过 {}% 阈值）：{} → {} tokens",
                            onez_core::compact::AUTO_COMPACT_THRESHOLD_PERCENT,
                            util::format_token_count(before_tokens),
                            util::format_token_count(after_tokens)
                        )
                    } else {
                        format!(
                            "已压缩上下文：{} → {} tokens",
                            util::format_token_count(before_tokens),
                            util::format_token_count(after_tokens)
                        )
                    });
                }
                self.refresh_summaries();
            }
        }
    }

    fn on_turn_started(&mut self, session_id: &str, text: &str) {
        self.run_errors.remove(session_id);
        let active = self
            .session
            .as_ref()
            .is_some_and(|session| session.id == session_id);
        if !active {
            return;
        }
        let model = if self.session.is_some() {
            self.selected_model_key()
        } else {
            None
        };
        if let Some(session) = self.session.as_mut() {
            let title = if text.trim().is_empty() { "图片" } else { text };
            session.ensure_title(title);
            if model.is_some() {
                session.model = model;
            }
        }
        self.refresh_summaries();
    }

    fn apply_messages(&mut self, session_id: &str, messages: Vec<AgentMessage>) {
        self.pending_steered
            .retain(|(pending_session, _)| pending_session != session_id);
        if self
            .session
            .as_ref()
            .is_some_and(|session| session.id == session_id)
        {
            self.changes_cache = None;
            self.rolled_back_paths.clear();
            let model = self.selected_model_key();
            if let Some(session) = self.session.as_mut() {
                session.messages = messages;
                session.refresh_title_from_messages();
                if model.is_some() {
                    session.model = model;
                }
            }
        }
        self.refresh_summaries();
    }

    /// Returns true when `message` was already rendered optimistically via [`UiEvent::Steered`],
    /// consuming the pending marker so the injected `MessageEnd` does not add a duplicate bubble.
    fn consume_pending_steered(&mut self, session_id: &str, message: &AgentMessage) -> bool {
        if let Some(index) = self
            .pending_steered
            .iter()
            .position(|(pending_session, pending_message)| {
                pending_session == session_id && pending_message == message
            })
        {
            self.pending_steered.remove(index);
            true
        } else {
            false
        }
    }

    fn on_agent_event(&mut self, session_id: &str, event: AgentEvent) {
        let active = self
            .session
            .as_ref()
            .is_some_and(|session| session.id == session_id);
        if !active {
            return;
        }
        match event {
            AgentEvent::RetryScheduled {
                attempt,
                max_retries,
                delay_ms,
                error,
            } => {
                if let Some(run) = self.runs.get_mut(session_id) {
                    run.retry_notice = Some(format!(
                        "请求失败，{:.1} 秒后重试（{attempt}/{max_retries}）：{error}",
                        delay_ms as f64 / 1000.0
                    ));
                }
            }
            AgentEvent::MessageStart { message, .. } => {
                if let Some(run) = self.runs.get_mut(session_id) {
                    run.retry_notice = None;
                    if let AgentMessage::Assistant(assistant) = &message {
                        run.streaming = Some((**assistant).clone());
                    }
                }
            }
            AgentEvent::MessageUpdate { message, .. } => {
                if let Some(run) = self.runs.get_mut(session_id) {
                    run.retry_notice = None;
                    run.streaming = Some((*message).clone());
                }
            }
            AgentEvent::MessageEnd { message, .. } => match message {
                AgentMessage::Assistant(assistant) => {
                    if let Some(run) = self.runs.get_mut(session_id) {
                        run.streaming = None;
                    }
                    if let Some(session) = self.session.as_mut() {
                        session
                            .messages
                            .push(AgentMessage::Assistant(assistant));
                    }
                }
                AgentMessage::ToolResult(result) => {
                    if let Some(run) = self.runs.get_mut(session_id) {
                        if let Some(tool) = run.tools.get_mut(&result.tool_call_id) {
                            tool.status = if result.is_error {
                                ToolStatus::Error
                            } else {
                                ToolStatus::Done
                            };
                            if tool.output.is_empty() {
                                tool.output = content_blocks_text(&result.content);
                            }
                        }
                    }
                    if let Some(session) = self.session.as_mut() {
                        session.messages.push(AgentMessage::ToolResult(result));
                    }
                }
                AgentMessage::User(user) => {
                    // The turn's prompt enters through its MessageEnd event; a steered message is
                    // rendered immediately from UiEvent::Steered and skipped here to avoid a
                    // duplicate bubble when the agent injects it.
                    let user_message = AgentMessage::User(user);
                    if !self.consume_pending_steered(session_id, &user_message) {
                        if let Some(session) = self.session.as_mut() {
                            session.messages.push(user_message);
                            session.refresh_title_from_messages();
                        }
                    }
                }
                AgentMessage::Custom(_) => {}
            },
            AgentEvent::ToolExecutionStart {
                tool_call_id,
                tool_name,
                args,
            } => {
                if let Some(run) = self.runs.get_mut(session_id) {
                    run.tools.insert(
                        tool_call_id,
                        ToolUi {
                            name: tool_name,
                            args,
                            status: ToolStatus::Running,
                            output: String::new(),
                        },
                    );
                }
            }
            AgentEvent::ToolExecutionUpdate {
                tool_call_id,
                partial_result,
                ..
            } => {
                if let Some(run) = self.runs.get_mut(session_id) {
                    if let Some(tool) = run.tools.get_mut(&tool_call_id) {
                        let text = tool_result_text(&partial_result);
                        if !text.is_empty() {
                            tool.output = text;
                        }
                    }
                }
            }
            AgentEvent::ToolExecutionEnd {
                tool_call_id,
                tool_name,
                result,
                is_error,
            } => {
                if let Some(run) = self.runs.get_mut(session_id) {
                    let entry = run.tools.entry(tool_call_id).or_insert_with(|| ToolUi {
                        name: tool_name,
                        args: serde_json::Value::Null,
                        status: ToolStatus::Running,
                        output: String::new(),
                    });
                    entry.status = if is_error {
                        ToolStatus::Error
                    } else {
                        ToolStatus::Done
                    };
                    let text = tool_result_text(&result);
                    if !text.is_empty() {
                        entry.output = text;
                    }
                }
            }
            AgentEvent::AgentStart
            | AgentEvent::TurnStart
            | AgentEvent::TurnEnd { .. }
            | AgentEvent::AgentEnd { .. } => {}
        }
    }

    // ---- sending, queueing, interrupting, forking ---------------------------------------

    /// Sends the composer text: starts a run when idle, or appends to the queue while running.
    pub fn send_current(&mut self, ui: &mut Ui) {
        if self.pending_images.is_empty() && self.execute_command_if_present() {
            return;
        }
        if self
            .active_session_id()
            .is_some_and(|id| self.compacting.contains(&id))
        {
            self.pending_toast = Some("正在压缩上下文，请稍候".into());
            return;
        }
        if self.active_running() {
            if !self.pending_images.is_empty() {
                self.pending_toast = Some("运行中暂不支持发送图片，请等待当前回复结束".into());
                return;
            }
            self.append_queue(ui);
            return;
        }
        let text = self.input.trim().to_string();
        if text.is_empty() && self.pending_images.is_empty() {
            return;
        }
        let expanded = expand_skill_input(&text, &self.context.skills.skills).unwrap_or(text);
        if let Some(index) = self.edit_message_index.take() {
            // Image-only messages still have to pass the daemon's non-empty prompt check.
            let prompt = if expanded.trim().is_empty() && !self.pending_images.is_empty() {
                " ".to_string()
            } else {
                expanded
            };
            let later_turns = self
                .session
                .as_ref()
                .map(|session| {
                    session
                        .messages
                        .iter()
                        .skip(index + 1)
                        .filter(|message| matches!(message, AgentMessage::User(_)))
                        .count()
                })
                .unwrap_or(0);
            if later_turns > 0 {
                self.edit_message_index = Some(index);
                self.pending_rewind = Some(PendingRewind::Edit {
                    message_index: index,
                    prompt,
                });
                return;
            }
            self.apply_edit_rewind(index, prompt);
            return;
        }
        if self.start_agent_run(expanded) {
            self.input.clear();
            self.slash_index = 0;
        }
    }

    pub fn ensure_session(&mut self) -> Option<String> {
        if self.session.is_none() {
            let mut session = Session::new(&self.workspace);
            // A new session snapshots the current model defaults so later edits in this
            // session stay local to it and later global changes do not affect it.
            session.model_config = self.config.model_config_snapshot();
            session.model = session.model_config.model.clone();
            let id = session.id.clone();
            self.session = Some(session);
            // The unsent new conversation became this session: its draft follows the id.
            if self.draft_key == Self::NEW_CONVERSATION_KEY {
                self.draft_key = id;
            }
        }
        self.session.as_ref().map(|session| session.id.clone())
    }

    /// Starts a run with an already-expanded prompt.
    pub fn start_agent_run(&mut self, prompt_text: String) -> bool {
        let images: Vec<ImageContent> = self
            .pending_images
            .iter()
            .map(|attachment| attachment.content.clone())
            .collect();
        let started = self.start_agent_run_inner(prompt_text, images, None);
        if started {
            self.pending_images.clear();
        }
        started
    }

    fn start_agent_run_inner(
        &mut self,
        prompt_text: String,
        images: Vec<ImageContent>,
        rewind_to: Option<usize>,
    ) -> bool {
        let Some(session_id) = self.ensure_session() else {
            return false;
        };
        if self.compacting.contains(&session_id) {
            self.pending_toast = Some("正在压缩上下文，请稍候".into());
            return false;
        }
        if self.runs.contains_key(&session_id) {
            return false;
        }
        let disabled_mcps = self
            .session
            .as_ref()
            .map(|session| session.disabled_mcps.clone())
            .unwrap_or_default();
        let disabled_skills = self
            .session
            .as_ref()
            .map(|session| session.disabled_skills.clone())
            .unwrap_or_default();
        let model_config = self.active_model_config();
        self.run_errors.remove(&session_id);
        self.completed_unread.remove(&session_id);
        let Some(service) = &self.service else {
            self.run_errors
                .insert(session_id, "后台服务尚未就绪".into());
            return false;
        };
        self.runs.insert(session_id.clone(), RunUi::default());
        match service.start_run_rewind(
            &session_id,
            &self.workspace,
            prompt_text,
            images,
            disabled_mcps,
            disabled_skills,
            rewind_to,
            model_config,
        ) {
            Ok(()) => {
                if let Some(keep) = rewind_to {
                    if let Some(session) = self.session.as_mut() {
                        session.messages.truncate(keep);
                        session.payload_ids.truncate(keep);
                    }
                    self.changes_cache = None;
                    self.rolled_back_paths.clear();
                    self.changes_collapsed_turns.clear();
                }
                true
            }
            Err(err) => {
                self.runs.remove(&session_id);
                self.run_errors.insert(session_id, err);
                false
            }
        }
    }

    fn apply_edit_rewind(&mut self, index: usize, prompt: String) -> bool {
        let images: Vec<ImageContent> = self
            .pending_images
            .iter()
            .map(|attachment| attachment.content.clone())
            .collect();
        if self.start_agent_run_inner(prompt, images, Some(index)) {
            self.input.clear();
            self.pending_input = Some(String::new());
            self.pending_images.clear();
            self.slash_index = 0;
            self.edit_message_index = None;
            true
        } else {
            false
        }
    }

    /// Regenerates the turn at `user_index` in place, dropping its old user prompt and reply.
    pub fn regenerate_from_turn(&mut self, user_index: usize) {
        self.regenerate_from_turn_inner(user_index, false);
    }

    fn regenerate_from_turn_inner(&mut self, user_index: usize, confirmed: bool) {
        if self.active_running() {
            self.pending_toast = Some("当前回复尚未完成，请先停止或等待完成".into());
            return;
        }
        let Some(session) = self.session.as_ref() else {
            return;
        };
        let Some(AgentMessage::User(user)) = session.messages.get(user_index) else {
            return;
        };
        let prompt = display_user_text(&onez_core::session::user_message_text(user));
        let images: Vec<ImageContent> = onez_core::session::user_message_images(user)
            .into_iter()
            .cloned()
            .collect();
        let later_turns = session.messages[user_index + 1..]
            .iter()
            .filter(|message| matches!(message, AgentMessage::User(_)))
            .count();
        if later_turns > 0 && !confirmed {
            self.pending_rewind = Some(PendingRewind::Regenerate {
                user_index,
                prompt,
                images,
                later_turns,
            });
            return;
        }
        if self.start_agent_run_inner(prompt, images, Some(user_index)) {
            self.input.clear();
            self.pending_input = Some(String::new());
            self.slash_index = 0;
            self.edit_message_index = None;
        }
    }

    pub fn confirm_pending_rewind(&mut self) {
        let Some(pending) = self.pending_rewind.take() else {
            return;
        };
        match pending {
            PendingRewind::Regenerate {
                user_index,
                prompt,
                images,
                ..
            } => {
                if self.start_agent_run_inner(prompt, images, Some(user_index)) {
                    self.input.clear();
                    self.pending_input = Some(String::new());
                    self.slash_index = 0;
                    self.edit_message_index = None;
                }
            }
            PendingRewind::Edit {
                message_index,
                prompt,
            } => {
                self.apply_edit_rewind(message_index, prompt);
            }
        }
    }

    pub fn cancel_pending_rewind(&mut self) {
        self.pending_rewind = None;
    }

    /// Appends the composer text to the running session's queue without interrupting output.
    pub fn append_queue(&mut self, _ui: &mut Ui) {
        if self.pending_images.is_empty() && self.execute_command_if_present() {
            return;
        }
        if !self.pending_images.is_empty() {
            self.pending_toast = Some("运行中暂不支持发送图片，请等待当前回复结束".into());
            return;
        }
        let text = self.input.trim().to_string();
        if text.is_empty() {
            return;
        }
        let Some(session_id) = self.active_session_id() else {
            return;
        };
        if !self.runs.contains_key(&session_id) {
            self.send_current(_ui);
            return;
        }
        let Some(service) = &self.service else {
            return;
        };
        let expanded = expand_skill_input(&text, &self.context.skills.skills).unwrap_or(text);
        match service.queue_message(&session_id, expanded.clone()) {
            Ok(()) => {
                self.input.clear();
                self.slash_index = 0;
                // Show the queued message immediately; the matching QueueChanged event from the
                // service carries the same list and will reconcile this optimistic update.
                if let Some(run) = self.runs.get_mut(&session_id) {
                    if !run.queue.contains(&expanded) {
                        run.queue.push(expanded);
                    }
                    run.queue_open = true;
                }
            }
            Err(err) => {
                self.run_errors.insert(session_id, err);
            }
        }
    }

    /// Aborts the current output and immediately sends the composer text.
    pub fn interrupt_and_send(&mut self, ui: &mut Ui) {
        if self.pending_images.is_empty() && self.execute_command_if_present() {
            return;
        }
        if !self.pending_images.is_empty() {
            self.pending_toast = Some("运行中暂不支持发送图片，请等待当前回复结束".into());
            return;
        }
        let text = self.input.trim().to_string();
        if text.is_empty() {
            return;
        }
        let Some(session_id) = self.active_session_id() else {
            return;
        };
        if !self.runs.contains_key(&session_id) {
            self.send_current(ui);
            return;
        }
        let Some(service) = &self.service else {
            return;
        };
        let expanded = expand_skill_input(&text, &self.context.skills.skills).unwrap_or(text);
        match service.interrupt_and_send(&session_id, expanded) {
            Ok(()) => {
                self.input.clear();
                self.slash_index = 0;
                self.run_errors.remove(&session_id);
            }
            Err(err) => {
                self.run_errors.insert(session_id, err);
            }
        }
    }

    pub fn abort_active(&mut self) {
        let Some(session_id) = self.active_session_id() else {
            return;
        };
        if let Some(service) = &self.service {
            let _ = service.abort(&session_id);
        }
    }

    pub fn cancel_queued(&mut self, index: usize) {
        let Some(session_id) = self.active_session_id() else {
            return;
        };
        if let Some(service) = &self.service {
            if let Err(err) = service.cancel_queued(&session_id, index) {
                self.run_errors.insert(session_id, err);
            }
        }
    }

    /// 「追加此消息，不中断模型输出」: injects the queued message into the current turn.
    pub fn steer_queued(&mut self, index: usize) {
        let Some(session_id) = self.active_session_id() else {
            return;
        };
        if let Some(service) = &self.service {
            if let Err(err) = service.steer_queued(&session_id, index) {
                self.pending_toast = Some(err);
            }
        }
    }

    /// 「中断当前输出并发送此消息」: aborts the current turn and sends the queued message.
    pub fn interrupt_queued(&mut self, index: usize) {
        let Some(session_id) = self.active_session_id() else {
            return;
        };
        if let Some(service) = &self.service {
            if let Err(err) = service.interrupt_queued(&session_id, index) {
                self.pending_toast = Some(err);
            }
        }
    }

    /// Opens the inline editor for a queued message (held back from auto-send while editing).
    pub fn begin_queue_edit(&mut self, index: usize, text: String) {
        let Some(session_id) = self.active_session_id() else {
            return;
        };
        let Some(service) = &self.service else {
            return;
        };
        match service.begin_edit_queued(&session_id, index, &text) {
            Ok(()) => {
                if let Some(run) = self.runs.get_mut(&session_id) {
                    run.queue_edit = Some(QueueEdit { index, text });
                }
            }
            Err(err) => self.pending_toast = Some(err),
        }
    }

    /// Saves the inline edit of a queued message in its original position.
    pub fn save_queue_edit(&mut self, index: usize, text: String) {
        let text = text.trim().to_string();
        if text.is_empty() {
            self.pending_toast = Some("队列消息不能为空".into());
            return;
        }
        let Some(session_id) = self.active_session_id() else {
            return;
        };
        let Some(service) = &self.service else {
            return;
        };
        match service.commit_edit_queued(&session_id, index, text) {
            Ok(()) => {
                if let Some(run) = self.runs.get_mut(&session_id) {
                    run.queue_edit = None;
                }
            }
            Err(err) => {
                self.pending_toast = Some(err);
                if let Some(run) = self.runs.get_mut(&session_id) {
                    run.queue_edit = None;
                }
            }
        }
    }

    /// Cancels the inline edit of a queued message.
    pub fn cancel_queue_edit(&mut self) {
        let Some(session_id) = self.active_session_id() else {
            return;
        };
        if let Some(service) = &self.service {
            let _ = service.cancel_edit_queued(&session_id);
        }
        if let Some(run) = self.runs.get_mut(&session_id) {
            run.queue_edit = None;
        }
    }

    /// Loads the user message at `message_index` into the composer for editing.
    pub fn begin_edit_message(&mut self, message_index: usize) {
        if self.active_running() {
            self.pending_toast = Some("当前回复尚未完成，请先停止或等待完成".into());
            return;
        }
        let Some(session) = &self.session else {
            return;
        };
        let Some(AgentMessage::User(user)) = session.messages.get(message_index) else {
            return;
        };
        let text = display_user_text(&onez_core::session::user_message_text(user));
        let images: Vec<ImageContent> = onez_core::session::user_message_images(user)
            .into_iter()
            .cloned()
            .collect();
        self.pending_images = images
            .into_iter()
            .enumerate()
            .map(|(image_index, content)| {
                let ext = onez_core::image::extension_for_mime(&content.mime_type);
                let label = if image_index == 0 {
                    format!("image.{ext}")
                } else {
                    format!("image_{image_index}.{ext}")
                };
                ImageAttachment {
                    content,
                    label,
                    key: util::new_id("pending"),
                }
            })
            .collect();
        self.edit_message_index = Some(message_index);
        self.input = text.clone();
        self.pending_input = Some(text);
        self.focus_composer = true;
        self.slash_index = 0;
    }

    /// Cancels editing and clears the composer.
    pub fn cancel_edit_message(&mut self) {
        self.edit_message_index = None;
        self.pending_images.clear();
        self.input.clear();
        self.pending_input = Some(String::new());
        self.slash_index = 0;
    }

    /// Forks a new branch at the user message at `message_index` and regenerates its reply there.
    pub fn fork_from_message(&mut self, message_index: usize) {
        let Some(source_id) = self.session.as_ref().map(|session| session.id.clone()) else {
            return;
        };
        let result = match &self.service {
            Some(service) => service.fork_session(&source_id, message_index, ForkKind::BeforeUser),
            None => Err("后台服务尚未就绪".into()),
        };
        match result {
            Ok((forked, prompt)) => self.activate_forked_session(forked, prompt),
            Err(err) => self.pending_toast = Some(err),
        }
    }

    /// Forks a new branch from the assistant reply at `message_index`, keeping the conversation
    /// up to and including that reply.
    pub fn fork_from_reply(&mut self, message_index: usize) {
        let Some(source_id) = self.session.as_ref().map(|session| session.id.clone()) else {
            return;
        };
        let result = match &self.service {
            Some(service) => service.fork_session(&source_id, message_index, ForkKind::AtAssistant),
            None => Err("后台服务尚未就绪".into()),
        };
        match result {
            Ok((forked, prompt)) => self.activate_forked_session(forked, prompt),
            Err(err) => self.pending_toast = Some(err),
        }
    }

    fn activate_forked_session(&mut self, forked: Session, prompt: Option<String>) {
        self.refresh_summaries();
        self.expanded_ws
            .insert(self.workspace.to_string_lossy().to_string());
        self.config.last_session = Some(forked.id.clone());
        self.save_config();
        let title = forked.title.clone();
        self.session = Some(forked.clone());
        self.switch_conversation_draft(&forked.id);
        self.page = Page::Task;
        self.pending_scroll_user = None;
        if let Some(prompt) = prompt {
            self.start_agent_run(prompt);
        }
        self.pending_toast = Some(format!("已创建新分支：{title}"));
    }

    // ---- slash completion: built-in commands and skills ---------------------------------

    /// Built-in commands and skills matching the leading `/query`, commands first and recently
    /// used skills before the rest.
    pub fn slash_matches(&self) -> Vec<SlashEntry> {
        let Some(query) = self.slash_query() else {
            return Vec::new();
        };
        let mut entries: Vec<SlashEntry> = onez_core::commands::matching_commands(&query)
            .into_iter()
            .map(|spec| SlashEntry::Command(spec.command))
            .collect();
        let mut matched: Vec<Skill> = self
            .context
            .skills
            .skills
            .iter()
            .filter(|skill| query.is_empty() || skill.name.to_lowercase().contains(&query))
            .filter(|skill| onez_core::commands::find_command(&skill.name).is_none())
            .cloned()
            .collect();
        let mut ordered = Vec::with_capacity(matched.len());
        for name in &self.config.recent_skills {
            if let Some(index) = matched.iter().position(|skill| &skill.name == name) {
                ordered.push(matched.remove(index));
            }
        }
        ordered.extend(matched);
        entries.extend(ordered.into_iter().map(SlashEntry::Skill));
        entries
    }

    /// Lowercased `/query` prefix while the composer is in slash-completion mode.
    pub fn slash_query(&self) -> Option<String> {
        let trimmed = self.input.trim_start();
        let rest = trimmed.strip_prefix('/')?;
        if rest.chars().any(char::is_whitespace) {
            return None;
        }
        Some(rest.to_lowercase())
    }

    /// The skill invoked by the composer's leading `/name args`, if any.
    pub fn active_skill_hint(&self) -> Option<Skill> {
        let trimmed = self.input.trim_start();
        let rest = trimmed.strip_prefix('/')?;
        let index = rest.find(char::is_whitespace)?;
        let name = &rest[..index];
        if onez_core::commands::find_command(name).is_some() {
            return None;
        }
        self.context.skills.find(name).cloned()
    }

    /// The built-in command invoked by the composer's leading `/name args`, if any.
    pub fn active_command(&self) -> Option<BuiltinCommand> {
        let trimmed = self.input.trim_start();
        let rest = trimmed.strip_prefix('/')?;
        let index = rest.find(char::is_whitespace)?;
        onez_core::commands::find_command(&rest[..index])
    }

    pub fn apply_slash(&mut self, entry: &SlashEntry) {
        match entry {
            SlashEntry::Command(command) => {
                self.pending_input = Some(command.insert_text());
            }
            SlashEntry::Skill(skill) => {
                self.pending_input = Some(format!("/{} ", skill.name));
                self.config.record_recent_skill(&skill.name);
                self.save_config();
            }
        }
        self.focus_composer = true;
        self.slash_index = 0;
        self.slash_expanded = false;
    }

    /// Executes a leading built-in slash command in the composer, if present. Returns true when
    /// the input was a command so callers do not send it to the model.
    pub fn execute_command_if_present(&mut self) -> bool {
        let text = self.input.trim().to_string();
        let Some((command, args)) = onez_core::commands::parse_command(&text) else {
            return false;
        };
        match command {
            BuiltinCommand::Goal => self.command_goal(args),
            BuiltinCommand::Compact => self.command_compact(args),
        }
        self.input.clear();
        self.slash_index = 0;
        self.slash_expanded = false;
        true
    }

    fn command_goal(&mut self, args: &str) {
        let args = args.trim();
        if args.is_empty() {
            let goal = self.session.as_ref().and_then(|session| session.goal.clone());
            self.pending_toast = Some(match goal {
                Some(goal) => format!("当前会话目标：{goal}"),
                None => "当前会话还没有目标。使用 /goal <目标> 设置，或 /goal clear 清除。".into(),
            });
            return;
        }
        if args.eq_ignore_ascii_case("clear")
            || args.eq_ignore_ascii_case("off")
            || args == "清除"
            || args == "取消"
        {
            if self.set_session_goal(None) {
                self.pending_toast = Some("已清除会话目标".into());
            }
            return;
        }
        if self.set_session_goal(Some(args.to_string())) {
            self.pending_toast = Some("已设置会话目标，将在下一轮生效并在回复完成后自动清除".into());
        }
    }

    /// Persists the session goal (or clears it) through the daemon and updates local state.
    pub fn set_session_goal(&mut self, goal: Option<String>) -> bool {
        let Some(session_id) = self.ensure_session() else {
            return false;
        };
        let result = self
            .service
            .as_ref()
            .map(|service| service.set_session_goal(&session_id, &self.workspace, goal));
        match result {
            Some(Ok(updated)) => {
                if let Some(session) = self.session.as_mut() {
                    if session.id == updated.id {
                        session.goal = updated.goal.clone();
                        session.updated_at = updated.updated_at;
                    }
                }
                self.refresh_summaries();
                true
            }
            Some(Err(err)) => {
                self.pending_toast = Some(format!("无法保存会话目标：{err}"));
                false
            }
            None => {
                self.pending_toast = Some("后台服务尚未就绪".into());
                false
            }
        }
    }

    /// Clears the current session goal from the goal banner.
    pub fn clear_goal(&mut self) {
        if self.set_session_goal(None) {
            self.pending_toast = Some("已清除会话目标".into());
        }
    }

    fn command_compact(&mut self, args: &str) {
        let Some(session) = self.session.as_ref() else {
            self.pending_toast = Some("当前会话没有可压缩的对话内容".into());
            return;
        };
        let session_id = session.id.clone();
        if self.runs.contains_key(&session_id) {
            self.pending_toast = Some("请等待当前任务结束后再压缩上下文".into());
            return;
        }
        if self.compacting.contains(&session_id) {
            self.pending_toast = Some("正在压缩上下文，请稍候".into());
            return;
        }
        if !onez_core::compact::has_compactable_content(&session.messages) {
            self.pending_toast = Some("当前会话没有可压缩的对话内容".into());
            return;
        }
        let Some(service) = self.service.as_ref() else {
            self.pending_toast = Some("后台服务尚未就绪".into());
            return;
        };
        let instructions = if args.trim().is_empty() {
            None
        } else {
            Some(args.trim().to_string())
        };
        match service.compact_session(&session_id, instructions, false) {
            Ok(()) => {
                self.compacting.insert(session_id);
            }
            Err(err) => self.pending_toast = Some(format!("无法压缩上下文：{err}")),
        }
    }

    /// Starts automatic compaction when the idle active session's estimated context usage has
    /// reached the auto-compaction threshold. Runs after a turn finishes and when switching the
    /// model or context budget makes the active conversation exceed the threshold.
    pub fn maybe_auto_compact(&mut self) {
        if self.active_running() {
            return;
        }
        let Some(session) = self.session.as_ref() else {
            return;
        };
        let session_id = session.id.clone();
        if self.compacting.contains(&session_id) {
            return;
        }
        if !onez_core::compact::has_compactable_content(&session.messages) {
            return;
        }
        let (used, window) = self.context_usage();
        if !onez_core::compact::should_auto_compact(used, window) {
            return;
        }
        let Some(service) = self.service.as_ref() else {
            return;
        };
        match service.compact_session(&session_id, None, true) {
            Ok(()) => {
                self.compacting.insert(session_id.clone());
                self.auto_compacting.insert(session_id);
            }
            Err(err) => {
                self.pending_toast = Some(format!("无法自动压缩上下文：{err}"));
            }
        }
    }

    pub fn apply_quick_prompt(&mut self, prompt: &str) {
        self.pending_input = Some(prompt.to_string());
        self.focus_composer = true;
        self.page = Page::Task;
    }

    // ---- shell --------------------------------------------------------------------------

    fn render_shell(&mut self, ui: &mut Ui) {
        let t = ui.theme();
        let show_inspector = self.inspector_open && self.page == Page::Task;
        ui.row().fill().children(|ui| {
            if !self.sidebar_collapsed {
                self.sidebar(ui);
                ui.container(Style::default().w(1).h_fill().bg(t.border))
                    .children(|_| {});
            }
            if show_inspector {
                let before = self.inspector_target_width();
                let mut width = before;
                ui.resizable(&mut width)
                    .size_second()
                    .min(crate::inspector::INSPECTOR_MIN_WIDTH)
                    .max(crate::inspector::INSPECTOR_MAX_WIDTH)
                    .min_rest(crate::inspector::INSPECTOR_MIN_REST_WIDTH)
                    .first(|ui| self.conversation_pane(ui))
                    .second(|ui| self.inspector(ui));
                if (width - before).abs() > 0.5 {
                    self.inspector_width = Some(width);
                    self.inspector_width_dirty = true;
                }
                if self.inspector_width_dirty && !ui.input().down {
                    self.inspector_width_dirty = false;
                    if let Some(width) = self.inspector_width {
                        self.config.inspector_width = Some(width.round() as u32);
                        self.save_config();
                    }
                }
            } else {
                self.conversation_pane(ui);
            }
        });
    }

    fn conversation_pane(&mut self, ui: &mut Ui) {
        ui.column().fill().children(|ui| {
            self.top_bar(ui);
            match self.page {
                Page::Task => self.task_view(ui),
                Page::Skills => self.skills_page(ui),
                Page::Memory => self.memory_page(ui),
                Page::Settings => self.settings_page(ui),
            }
        });
    }

    fn top_bar(&mut self, ui: &mut Ui) {
        let t = ui.theme();
        let mut open_parent: Option<String> = None;
        let mut open_child: Option<String> = None;
        let current = self.session.as_ref().map(|session| session.id.clone());
        let parent = self.session.as_ref().and_then(|session| {
            session.parent_id.as_deref().map(|parent_id| {
                let title = self
                    .summaries
                    .iter()
                    .find(|summary| summary.id == parent_id)
                    .map(|summary| summary.title.clone());
                (parent_id.to_string(), title)
            })
        });
        let branches: Vec<SessionSummary> = current
            .as_deref()
            .map(|id| {
                let mut branches: Vec<SessionSummary> = self
                    .summaries
                    .iter()
                    .filter(|summary| summary.parent_id.as_deref() == Some(id))
                    .cloned()
                    .collect();
                branches.sort_by(|a, b| b.updated_at.cmp(&a.updated_at));
                branches
            })
            .unwrap_or_default();
        ui.row()
            .w_fill()
            .h(46)
            .px(14)
            .items_center()
            .justify_between()
            .children(|ui| {
                let pane_width = ui.available_width();
                let workspace_name =
                    util::truncate_chars(&self.workspace_name(), 16);
                let workspace_width =
                    (workspace_name.chars().count() as f32 * 8.0 + 4.0).clamp(36.0, 132.0);
                let has_parent = parent.is_some();
                let has_branches = !branches.is_empty();
                let lineage_width = if has_parent { 92.0 } else { 0.0 }
                    + if has_branches { 124.0 } else { 0.0 };
                let title_width = (pane_width - 28.0 - 96.0 - workspace_width - 18.0 - lineage_width)
                    .clamp(64.0, 360.0);
                ui.row().gap(8).items_center().children(|ui| {
                    if self.sidebar_collapsed
                        && widgets::icon_button(ui, IconName::Sidebar, "展开侧栏")
                    {
                        self.sidebar_collapsed = false;
                    }
                    ui.text(workspace_name)
                        .text_sm()
                        .muted()
                        .w(workspace_width);
                    ui.text("/").text_sm().muted();
                    let crumb = match self.page {
                        Page::Task => self
                            .session
                            .as_ref()
                            .map(|s| s.title.clone())
                            .filter(|title| !title.is_empty())
                            .unwrap_or_else(|| "新任务".to_string()),
                        other => other.title().to_string(),
                    };
                    ui.text(crumb)
                        .text_sm()
                        .font_medium()
                        .truncate()
                        .w(title_width);
                    if self.page == Page::Task {
                        if let Some((parent_id, parent_title)) = &parent {
                            ui.text("·").text_sm().muted();
                            if let Some(title) = parent_title {
                                if ui
                                    .button("From")
                                    .icon(IconName::GitBranch)
                                    .ghost()
                                    .small()
                                    .tooltip(format!("打开源会话：{title}"))
                                    .clicked()
                                {
                                    open_parent = Some(parent_id.clone());
                                }
                            } else {
                                let response = ui
                                    .button("From")
                                    .icon(IconName::GitBranch)
                                    .ghost()
                                    .small()
                                    .tooltip("源会话已删除")
                                    .response();
                                let _ = response;
                            }
                        }
                        if !branches.is_empty() {
                            ui.text("·").text_sm().muted();
                            let trigger = ui
                                .button("Branches")
                                .icon(IconName::GitBranch)
                                .icon_end(IconName::ChevronDown)
                                .ghost()
                                .small()
                                .tooltip(format!("查看 {} 个分叉分支", branches.len()))
                                .response();
                            ui.dropdown_menu(&trigger).children(|ui| {
                                for branch in &branches {
                                    if ui
                                        .menu_item(format!("↳ {}", branch.title))
                                        .clicked()
                                    {
                                        open_child = Some(branch.id.clone());
                                    }
                                }
                            });
                        }
                    }
                });
                ui.row().gap(4).items_center().children(|ui| {
                    if self.active_running() {
                        ui.spinner().size(13);
                        ui.text("运行中").text_sm().muted();
                    }
                    let dark = t.is_dark();
                    if widgets::icon_button(
                        ui,
                        if dark { IconName::Sun } else { IconName::Moon },
                        if dark { "切换到浅色外观" } else { "切换到深色外观" },
                    ) {
                        self.toggle_appearance(ui);
                    }
                    if widgets::icon_button(
                        ui,
                        IconName::PanelRight,
                        if self.inspector_open {
                            "隐藏右侧面板"
                        } else {
                            "显示右侧面板"
                        },
                    ) {
                        self.inspector_open = !self.inspector_open;
                    }
                });
            });
        if let Some(id) = open_parent {
            self.open_session(&id);
        }
        if let Some(id) = open_child {
            self.open_session(&id);
        }
    }
}

impl App for OnezApp {
    fn ui(&mut self, ui: &mut Ui<'_>) {
        if self.window_fit_pending {
            self.window_fit_pending = false;
            if let Some(monitor) = ui.window_monitor() {
                let area = monitor.work_area;
                let max_w = (area.w - 32.0).max(980.0);
                let max_h = (area.h - 80.0).max(640.0);
                let (width, height) = ui.window_size();
                let (next_w, next_h) = (width.min(max_w), height.min(max_h));
                if (next_w - width).abs() > 0.5 || (next_h - height).abs() > 0.5 {
                    ui.set_window_size(next_w, next_h);
                    ui.set_window_position(
                        area.x + ((area.w - next_w) / 2.0).max(0.0),
                        area.y + ((area.h - next_h) / 2.0).max(0.0),
                    );
                }
            }
        }
        if !ui.window_maximized() {
            let (width, height) = ui.window_size();
            self.remember_window_size(width, height);
        }
        self.ensure_service(ui);
        self.window_focused = ui.window_focused();
        if self.window_focused && self.page == Page::Task {
            self.clear_active_unread();
        }
        self.drain_events();

        if let Some(msg) = self.pending_toast.take() {
            ui.toast(msg);
        }

        if let Some(paths) = ui.file_dialog_result("add_workspace") {
            if let Some(path) = paths.first() {
                self.add_workspace(path.clone());
            }
        }
        if let Some(paths) = ui.file_dialog_result("add_images") {
            let mut errors = Vec::new();
            for path in paths {
                if let Err(err) = self.attach_image_file(path) {
                    errors.push(err);
                }
            }
            if !errors.is_empty() {
                self.pending_toast = Some(format!("无法添加图片：{}", errors.join("；")));
            }
        }
        let dropped_images: Vec<PathBuf> = ui
            .dropped_files()
            .iter()
            .filter(|path| onez_core::image::is_image_path(path))
            .cloned()
            .collect();
        for path in dropped_images {
            if let Err(err) = self.attach_image_file(&path) {
                self.pending_toast = Some(format!("无法添加图片：{err}"));
            }
        }
        let link_requests: Vec<(PathBuf, SkillScope)> = [
            ("link_skill_project", SkillScope::Project),
            ("link_skill_user", SkillScope::User),
        ]
        .into_iter()
        .filter_map(|(key, scope)| {
            ui.file_dialog_result(key)
                .and_then(|paths| paths.first().cloned())
                .map(|path| (path, scope))
        })
        .collect();
        for (path, scope) in link_requests {
            match self.link_skill_folder(&path, scope) {
                Ok(outcome) => self.pending_toast = Some(outcome.message()),
                Err(err) => self.pending_toast = Some(format!("无法链接技能：{err}")),
            }
        }

        let modal_open = self.skill_form.is_some()
            || self.provider_form.is_some()
            || self.pending_delete_skill.is_some()
            || self.pending_delete_provider.is_some()
            || self.pending_rewind.is_some()
            || self.pending_rename_session.is_some()
            || self.pending_restart_daemon
            || self.pending_restart_client;
        if !modal_open {
            if parse_shortcut_text(&self.config.shortcuts.settings)
                .is_some_and(|shortcut| ui.shortcut_pressed(shortcut))
            {
                self.navigate(Page::Settings);
            }
            if parse_shortcut_text(&self.config.shortcuts.new_task)
                .is_some_and(|shortcut| ui.shortcut_pressed(shortcut))
            {
                self.new_task_default();
            }
            for level in PresetLevel::ALL {
                if parse_shortcut_text(self.config.shortcuts.preset(level))
                    .is_some_and(|shortcut| ui.shortcut_pressed(shortcut))
                {
                    self.start_with_preset(level);
                }
            }
            if self.active_running() && ui.key_pressed(Key::Escape) {
                self.abort_active();
            }
        }

        self.render_shell(ui);
        self.render_dialogs(ui);
    }

    fn close_requested(&mut self, _window: Window) -> bool {
        self.persist_window_size();
        true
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
        "memory_read" | "memory_write" | "memory_delete" | "memory_list" => IconName::Lightbulb,
        _ => IconName::Wrench,
    }
}

/// One-line summary of a tool call's arguments.
pub fn tool_summary(name: &str, args: &serde_json::Value) -> String {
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
