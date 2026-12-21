//! Page, dialog, composer and live run view models shared across the desktop UI.

use cpui::IconName;
use onez_core::agent::UiEvent;
use onez_core::checkpoint::CheckpointFile;
use onez_core::commands::BuiltinCommand;
use onez_core::config::{PresetLevel, ProviderForm};
use onez_core::daemon::DaemonSnapshot;
use onez_core::skills::{Skill, SkillScope};
use onez_core::types::{AssistantMessage, ImageContent};
use onez_core::ThinkingLevel;
use std::collections::HashMap;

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
    Modes,
    Providers,
    Mcp,
    Shortcuts,
    Daemon,
    Data,
    About,
}

impl SettingsSection {
    pub const ALL: [SettingsSection; 10] = [
        SettingsSection::General,
        SettingsSection::Appearance,
        SettingsSection::Model,
        SettingsSection::Modes,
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
            SettingsSection::Modes => "工作模式",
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
            SettingsSection::Modes => IconName::Layers,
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
            SettingsSection::Modes => "mode modes 工作模式 职责 角色 role 人机协作 ptc 空白",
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
    ByTag,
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
            ("工具及子智能体", self.tokens(ContextCategory::ToolDefs)),
            ("对话消息", conversation),
            ("连接器及 MCP", self.tokens(ContextCategory::Mcp)),
            ("技能", skills),
        ]
    }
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

/// Workspace rollback awaiting confirmation, with the files that differ from the snapshot.
#[derive(Debug, Clone)]
pub struct PendingRollback {
    pub session_id: String,
    pub files: Result<Vec<CheckpointFile>, String>,
}
