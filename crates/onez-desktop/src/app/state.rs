//! Page, dialog, composer and live run view models shared across the desktop UI.

use cpui::IconName;
use onez_core::agent::UiEvent;
use onez_core::checkpoint::CheckpointFile;
use onez_core::commands::BuiltinCommand;
use onez_core::config::{PresetLevel, ProviderForm};
use onez_core::daemon::DaemonSnapshot;
use onez_core::skills::Skill;
use onez_core::types::{AgentMessage, AssistantMessage, Content, ImageContent};
use onez_core::ThinkingLevel;
use std::collections::{HashMap, VecDeque};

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

/// Scope filter on the Skills page list.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SkillListFilter {
    #[default]
    All,
    Project,
    User,
}

/// Top-level tabs on the Memory page.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum MemoryPageTab {
    User,
    #[default]
    Project,
    Instructions,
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
            SettingsSection::General => {
                "general 名称 显示名称 diff 编辑器 editor 打开文件 工作区 目录 通用"
            }
            SettingsSection::Appearance => "appearance 字体 主题 外观 颜色",
            SettingsSection::Model => {
                "model 模型 上下文窗口 思考强度 review 审查 subagent 子智能体"
            }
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

/// Sliding window (ms) used to compute the live streaming output token rate.
const LIVE_TPS_WINDOW_MS: i64 = 2_500;
/// Minimum elapsed window (ms) before showing a live output rate, avoiding first-chunk spikes.
const LIVE_TPS_MIN_SPAN_MS: i64 = 250;

/// Live state of a running session.
#[derive(Debug, Clone, Default)]
pub struct RunUi {
    pub streaming: Option<AssistantMessage>,
    pub tools: HashMap<String, ToolUi>,
    /// Steered user messages accepted by the running session and waiting to be drained into the
    /// transcript before the next model call.
    pub pending_steers: Vec<AgentMessage>,
    pub retry_notice: Option<String>,
    /// Batch of `AskUserQuestion` items currently waiting for user input.
    pub pending_question: Option<onez_core::ask_user::PendingQuestionRequest>,
    /// Recent `(timestamp_ms, output_tokens)` samples from the current streaming reply.
    pub stream_samples: VecDeque<(i64, u64)>,
    /// Live streaming output generation speed in tokens/second while an assistant reply streams.
    pub live_output_tps: Option<f64>,
    /// Start timestamp (ms) of the in-flight model call, used to attribute live elapsed time.
    pub model_started_ms: Option<i64>,
    /// Start timestamp (ms) of the current overlapping tool execution batch.
    pub tool_started_ms: Option<i64>,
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

    /// Marks the start of a model request/stream so live elapsed time and TPS can be tracked.
    pub fn begin_model_stream(&mut self, now_ms: i64) {
        self.model_started_ms.get_or_insert(now_ms);
        self.stream_samples.clear();
        self.stream_samples.push_back((now_ms, 0));
        self.live_output_tps = None;
    }

    /// Records a streaming assistant update and recomputes the sliding-window live output rate.
    pub fn record_stream_update(&mut self, message: &AssistantMessage, now_ms: i64) {
        self.model_started_ms.get_or_insert(now_ms);
        let tokens = assistant_output_tokens(message);
        if self.stream_samples.is_empty() {
            self.stream_samples.push_back((now_ms, tokens));
            return;
        }
        if let Some(last) = self.stream_samples.back_mut() {
            if last.0 == now_ms {
                last.1 = last.1.max(tokens);
            } else {
                let monotonic = tokens.max(last.1);
                self.stream_samples.push_back((now_ms, monotonic));
            }
        }
        while self.stream_samples.len() > 2 {
            let Some(&(oldest_ms, _)) = self.stream_samples.front() else {
                break;
            };
            if now_ms.saturating_sub(oldest_ms) <= LIVE_TPS_WINDOW_MS {
                break;
            }
            // Keep the sample just outside the window if removing it would collapse the span
            // below the minimum measurement duration.
            if let Some(&(next_ms, _)) = self.stream_samples.get(1) {
                if now_ms.saturating_sub(next_ms) < LIVE_TPS_MIN_SPAN_MS {
                    break;
                }
            }
            self.stream_samples.pop_front();
        }
        if let (Some(&(start_ms, start_tokens)), Some(&(end_ms, end_tokens))) =
            (self.stream_samples.front(), self.stream_samples.back())
        {
            let span_ms = end_ms.saturating_sub(start_ms);
            let delta_tokens = end_tokens.saturating_sub(start_tokens);
            if span_ms >= LIVE_TPS_MIN_SPAN_MS && delta_tokens > 0 {
                self.live_output_tps = Some(delta_tokens as f64 / (span_ms as f64 / 1000.0));
            }
        }
    }

    /// Clears streaming rate and in-flight model timing once the assistant message finishes.
    pub fn finish_model_stream(&mut self) {
        self.model_started_ms = None;
        self.stream_samples.clear();
        self.live_output_tps = None;
    }

    /// Marks the start of a tool execution batch when no tool was already running.
    pub fn begin_tool_phase(&mut self, now_ms: i64) {
        self.tool_started_ms.get_or_insert(now_ms);
    }

    /// Clears the in-flight tool timer once every tool in the batch has finished.
    pub fn refresh_tool_phase(&mut self) {
        if !self
            .tools
            .values()
            .any(|tool| tool.status == ToolStatus::Running)
        {
            self.tool_started_ms = None;
        }
    }

    /// Unsettled milliseconds of an in-flight model request, for live overview breakdown.
    pub fn live_model_elapsed_ms(&self, now_ms: i64) -> u64 {
        self.model_started_ms
            .map(|start| now_ms.saturating_sub(start).max(0) as u64)
            .unwrap_or(0)
    }

    /// Unsettled milliseconds of an in-flight tool batch, for live overview breakdown.
    pub fn live_tool_elapsed_ms(&self, now_ms: i64) -> u64 {
        self.tool_started_ms
            .map(|start| now_ms.saturating_sub(start).max(0) as u64)
            .unwrap_or(0)
    }
}

/// Output tokens produced so far in a streaming assistant reply: uses provider-reported usage
/// when present, otherwise estimates from streamed text, thinking and tool-call argument content.
fn assistant_output_tokens(message: &AssistantMessage) -> u64 {
    if message.usage.output > 0 {
        return message.usage.output as u64;
    }
    let mut total = 0_u64;
    for block in &message.content {
        match block {
            Content::Text(text) => {
                total = total.saturating_add(onez_core::util::estimate_tokens(&text.text));
            }
            Content::Thinking(thinking) => {
                total = total.saturating_add(onez_core::util::estimate_tokens(&thinking.thinking));
            }
            Content::ToolCall(call) => {
                total = total.saturating_add(onez_core::util::estimate_tokens(&call.name));
                if let Ok(args) = serde_json::to_string(&call.arguments) {
                    total = total.saturating_add(onez_core::util::estimate_tokens(&args));
                }
            }
            Content::Image(_) => {}
        }
    }
    total
}

/// Local form state for the active session's `AskUserQuestion` card.
#[derive(Debug, Clone, Default)]
pub struct QuestionDraft {
    pub question_id: String,
    /// Selected option indices per question.
    pub selected: Vec<Vec<usize>>,
    /// Free-text input per question (custom answer or supplementary note).
    pub custom: Vec<String>,
}

impl QuestionDraft {
    pub fn from_request(request: &onez_core::ask_user::PendingQuestionRequest) -> Self {
        Self {
            question_id: request.question_id.clone(),
            selected: vec![Vec::new(); request.questions.len()],
            custom: vec![String::new(); request.questions.len()],
        }
    }

    /// Builds the answer vector for submission, if every required question has at least one
    /// selection or non-empty custom text.
    pub fn answers(
        &self,
        questions: &[onez_core::ask_user::UserQuestion],
    ) -> Option<Vec<onez_core::ask_user::QuestionAnswer>> {
        let mut answers = Vec::with_capacity(questions.len());
        for (index, question) in questions.iter().enumerate() {
            let selected: Vec<String> = self
                .selected
                .get(index)?
                .iter()
                .filter_map(|&i| question.options.get(i).map(|o| o.label.clone()))
                .collect();
            let custom = self
                .custom
                .get(index)
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty());
            if selected.is_empty() && custom.is_none() {
                return None;
            }
            answers.push(onez_core::ask_user::QuestionAnswer { selected, custom });
        }
        Some(answers)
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
    /// One background MCP connectivity/tool probe completed.
    McpProbed {
        generation: u64,
        result: onez_core::mcp::McpProbeResult,
    },
    /// Interactive MCP OAuth browser URL is ready.
    McpAuthUrl {
        generation: u64,
        server_id: String,
        url: String,
    },
    /// Interactive MCP OAuth authorization finished or failed.
    McpAuthFinished {
        generation: u64,
        server_id: String,
        result: Result<(), String>,
    },
}

/// Live probe status of one MCP server (`initialize` + `tools/list`).
#[derive(Debug, Clone)]
pub enum McpProbeState {
    /// Connecting and listing tools in the background.
    Probing,
    /// Connected and received its advertised tools.
    Ready {
        tools: Vec<onez_core::mcp::McpToolSummary>,
        latency_ms: u64,
    },
    /// Server responded with HTTP 401 and requires interactive OAuth 2.0 login.
    AuthRequired {
        error: String,
        resource_metadata: Option<String>,
        latency_ms: u64,
    },
    /// Waiting for the user to finish OAuth 2.0 login in their browser.
    Authorizing { authorize_url: Option<String> },
    /// Failed to start, connect, initialize or list tools.
    Failed { error: String, latency_ms: u64 },
}

/// Cached MCP probe entry tied to a server's connection config and workspace.
#[derive(Debug, Clone)]
pub struct McpProbeEntry {
    pub generation: u64,
    pub config: onez_core::mcp::McpServerConfig,
    pub workspace: std::path::PathBuf,
    pub state: McpProbeState,
}

/// Form state of the skill editor dialog (only existing skills can be edited).
#[derive(Debug, Clone)]
pub struct SkillForm {
    pub skill: Skill,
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

#[cfg(test)]
mod tests {
    use super::*;
    use onez_core::types::Api;

    fn streaming_reply(text: &str, reported_output: i64) -> AssistantMessage {
        let mut msg = AssistantMessage::empty(Api::OpenaiCompletions, "p", "m", 1_000);
        msg.usage.output = reported_output;
        msg.content = vec![Content::text(text)];
        msg
    }

    #[test]
    fn live_output_tps_tracks_sliding_window_and_clears_on_finish() {
        let mut run = RunUi::default();
        run.begin_model_stream(1_000);
        assert!(run.live_output_tps.is_none());

        // Under the minimum span (250 ms) no noisy spike is reported yet.
        run.record_stream_update(&streaming_reply("hello", 20), 1_100);
        assert!(run.live_output_tps.is_none());

        // 100 tokens over 1.0 second => ~100 tok/s.
        run.record_stream_update(&streaming_reply("hello world", 100), 2_000);
        let tps = run.live_output_tps.expect("live tps after 1s");
        assert!((tps - 100.0).abs() < 0.5, "unexpected tps: {tps}");

        // Finishing clears the live rate and in-flight timer.
        run.finish_model_stream();
        assert!(run.live_output_tps.is_none());
        assert_eq!(run.live_model_elapsed_ms(3_000), 0);
    }
}
