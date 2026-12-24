//! Session records and persistence (`~/.1z/sessions.db`, SQLite with WAL).
//!
//! A session stores the full pi-rust `AgentMessage` transcript so a conversation can be
//! reopened, continued and forked. Forking from a user message copies the history before that
//! message into a new session and re-runs the message there.

use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use rpi_agent::message::AgentMessage;
use rpi_ai::types::{Api, AssistantMessage, Content, StopReason, ToolCall, UserContent, UserMessage};
use rusqlite::{params, Connection, OptionalExtension, Transaction};
use serde::{Deserialize, Serialize};

use crate::config::SessionModelConfig;
use crate::mode::{ModeState, WorkMode};
use crate::paths::AppPaths;
use crate::todo::TodoItem;
use crate::util::{new_id, now_ms, title_from_prompt, truncate_chars};

/// Suffix appended to forked session titles.
pub const FORK_SUFFIX: &str = " · 分叉";

/// Removes a session's scratch directory (`<workspace>/.1z/tmp/<session-id>`). Missing directories
/// are ignored; errors are swallowed so a locked file never blocks deleting the session itself.
pub fn remove_session_tmp_dir(workspace: &Path, session_id: &str) {
    if session_id.trim().is_empty() {
        return;
    }
    let _ = fs::remove_dir_all(workspace.join(".1z").join("tmp").join(session_id));
}

/// One conversation.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Session {
    pub id: String,
    pub title: String,
    pub workspace: String,
    pub created_at: i64,
    pub updated_at: i64,
    /// `provider/model` of the last model used, informational.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Model choices remembered for this session only (model, thinking level, context budget).
    #[serde(default, skip_serializing_if = "SessionModelConfig::is_empty")]
    pub model_config: SessionModelConfig,
    #[serde(default)]
    pub messages: Vec<AgentMessage>,
    /// Row ids in `message_payloads` matching `messages`, maintained by the SQLite store.
    #[serde(skip)]
    pub payload_ids: Vec<i64>,
    /// Source session when this session was forked.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_id: Option<String>,
    /// Per-session MCP server overrides (`server_id -> enabled`), taking precedence over
    /// CodeBuddy's global `disabled` flag.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub mcp_overrides: BTreeMap<String, bool>,
    /// Skill names disabled for this session only (excluded from the model prompt).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub disabled_skills: Vec<String>,
    /// Session goal set with `/goal`, injected into the next run and cleared on completion.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub goal: Option<String>,
    /// Preset color tag ids assigned to this session (see [`SESSION_TAGS`]); shown as colored
    /// dots in the sidebar and grouped under the tag tab.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
    /// Work mode: which prompt template, tool set and checkpoint policy the session runs with.
    #[serde(default)]
    pub mode: WorkMode,
    /// Runtime state of the work mode (workspace checkpoint / rollback flag).
    #[serde(default, skip_serializing_if = "ModeState::is_empty")]
    pub mode_state: ModeState,
    /// Structured task list managed by the `todo_write` tool.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub todos: Vec<TodoItem>,
    /// Timing/phase metrics captured while runs execute in the daemon.
    #[serde(default, skip_serializing_if = "SessionTrace::is_empty")]
    pub trace: SessionTrace,
}

/// Persisted timing/phase metrics for a session, recorded incrementally by the daemon.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionTrace {
    /// Whether timing data has ever been captured for this session. Older sessions keep this
    /// false so the UI can show `—` instead of misleading zeros.
    #[serde(default)]
    pub recorded: bool,
    /// Number of user turns started (`TurnStarted` events).
    #[serde(default)]
    pub turns: u64,
    /// Time spent waiting for and streaming model responses.
    #[serde(default)]
    pub model_ms: u64,
    /// Wall time during which at least one tool was executing.
    #[serde(default)]
    pub tool_ms: u64,
    /// Interactive wait time for the user (kept for parity with trace UIs; 1z has no approval
    /// prompt today, so this stays zero).
    #[serde(default)]
    pub wait_user_ms: u64,
    /// Per-turn time from prompt submission to the first completed assistant message.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub first_reply_ms: Vec<u64>,
    /// Per-request time from model request start to the first streaming update.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub first_token_ms: Vec<u64>,
    /// Per-turn timing details, oldest first. Empty for turns recorded before per-turn traces.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub turn_traces: Vec<TurnTrace>,
    /// Cumulative usage/tool totals of messages removed by `/compact`, so the session trace keeps
    /// lifetime totals after the transcript is replaced by a summary.
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub compacted_input_tokens: u64,
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub compacted_output_tokens: u64,
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub compacted_tool_calls: u64,
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub compacted_tool_failures: u64,
}

/// Persisted timing detail for one user turn.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnTrace {
    /// 1-based turn number within the session.
    #[serde(default)]
    pub turn: u64,
    /// Wall time from turn start to turn settle.
    #[serde(default)]
    pub duration_ms: u64,
    /// Sum of model request durations within the turn.
    #[serde(default)]
    pub model_ms: u64,
    /// Union of tool execution time within the turn.
    #[serde(default)]
    pub tool_ms: u64,
    /// First reply latency of the turn, when a reply arrived.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_reply_ms: Option<u64>,
    /// First token latency of the turn's first model request.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_token_ms: Option<u64>,
    /// Work mode the turn ran in.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<WorkMode>,
    /// Ordered steps (model replies and tool calls) captured while the turn ran.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub events: Vec<TraceEvent>,
}

/// One timed step inside a turn.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum TraceEvent {
    /// A completed model response.
    Model {
        /// Offset from the turn start when the response completed.
        #[serde(default)]
        at_ms: u64,
        #[serde(default)]
        elapsed_ms: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        first_token_ms: Option<u64>,
        #[serde(default)]
        input_tokens: u64,
        #[serde(default)]
        output_tokens: u64,
        #[serde(default)]
        tool_calls: u64,
        #[serde(default)]
        stop_reason: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },
    /// A completed tool execution.
    Tool {
        /// Offset from the turn start when the tool finished.
        #[serde(default)]
        at_ms: u64,
        name: String,
        /// Short argument summary captured at execution start.
        #[serde(default)]
        summary: String,
        #[serde(default)]
        elapsed_ms: u64,
        #[serde(default)]
        is_error: bool,
    },
}

fn is_zero_u64(value: &u64) -> bool {
    *value == 0
}

impl SessionTrace {
    pub fn is_empty(&self) -> bool {
        !self.recorded
            && self.turns == 0
            && self.model_ms == 0
            && self.tool_ms == 0
            && self.wait_user_ms == 0
            && self.first_reply_ms.is_empty()
            && self.first_token_ms.is_empty()
            && self.turn_traces.is_empty()
            && self.compacted_input_tokens == 0
            && self.compacted_output_tokens == 0
            && self.compacted_tool_calls == 0
            && self.compacted_tool_failures == 0
    }

    /// Median of millisecond samples using the midpoint average for even counts.
    pub fn median(samples: &[u64]) -> Option<u64> {
        if samples.is_empty() {
            return None;
        }
        let mut sorted = samples.to_vec();
        sorted.sort_unstable();
        let mid = sorted.len() / 2;
        if sorted.len() % 2 == 1 {
            Some(sorted[mid])
        } else {
            Some((sorted[mid - 1] + sorted[mid]) / 2)
        }
    }
}

impl Session {
    pub fn new(workspace: &Path) -> Session {
        let now = now_ms();
        Session {
            id: new_id("s"),
            title: "新任务".to_string(),
            workspace: workspace.to_string_lossy().to_string(),
            created_at: now,
            updated_at: now,
            model: None,
            model_config: SessionModelConfig::default(),
            messages: Vec::new(),
            payload_ids: Vec::new(),
            parent_id: None,
            mcp_overrides: BTreeMap::new(),
            disabled_skills: Vec::new(),
            goal: None,
            tags: Vec::new(),
            mode: WorkMode::default(),
            mode_state: ModeState::default(),
            todos: Vec::new(),
            trace: SessionTrace::default(),
        }
    }

    /// Summary for the sidebar list.
    pub fn summary(&self) -> SessionSummary {
        SessionSummary {
            id: self.id.clone(),
            title: self.title.clone(),
            workspace: self.workspace.clone(),
            created_at: self.created_at,
            updated_at: self.updated_at,
            message_count: self.messages.len(),
            parent_id: self.parent_id.clone(),
            tags: self.tags.clone(),
        }
    }

    /// Sets the title from the first user prompt unless the session already has a real title.
    pub fn ensure_title(&mut self, prompt: &str) {
        if self.title.trim().is_empty() || self.title == "新任务" {
            self.title = title_from_prompt(&crate::skills::display_user_text(prompt));
        }
    }

    /// Recomputes the stored title from the first user message in the transcript.
    pub fn refresh_title_from_messages(&mut self) {
        if self.title.trim().is_empty() || self.title == "新任务" {
            if let Some(first) = self.messages.iter().find_map(|message| match message {
                AgentMessage::User(user) => Some(user),
                _ => None,
            }) {
                let text = crate::skills::display_user_text(&user_message_display_text(first));
                let title = if text.trim().is_empty() && !user_message_images(first).is_empty() {
                    "图片".to_string()
                } else {
                    title_from_prompt(&text)
                };
                self.title = title;
            }
        }
    }

    /// Whether the transcript ends with an assistant message (a completed exchange).
    pub fn ends_with_assistant(&self) -> bool {
        matches!(self.messages.last(), Some(AgentMessage::Assistant(_)))
    }
}

/// Lightweight session record for lists.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionSummary {
    pub id: String,
    pub title: String,
    pub workspace: String,
    pub created_at: i64,
    pub updated_at: i64,
    pub message_count: usize,
    pub parent_id: Option<String>,
    /// Preset color tag ids assigned to the session (colored dots in the sidebar).
    #[serde(default)]
    pub tags: Vec<String>,
}

/// A preset solid-color tag that can be attached to a session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SessionTag {
    pub id: &'static str,
    pub name: &'static str,
    /// `0xRRGGBB` shown as a solid dot in the sidebar and tag menus.
    pub color: u32,
}

/// The seven preset color tags available in the sidebar's tag tab and context menu.
pub const SESSION_TAGS: [SessionTag; 7] = [
    SessionTag {
        id: "red",
        name: "红色",
        color: 0xd9483b,
    },
    SessionTag {
        id: "orange",
        name: "橙色",
        color: 0xe07b2f,
    },
    SessionTag {
        id: "yellow",
        name: "黄色",
        color: 0xd9a521,
    },
    SessionTag {
        id: "green",
        name: "绿色",
        color: 0x2e9e6b,
    },
    SessionTag {
        id: "teal",
        name: "青色",
        color: 0x1a9ac4,
    },
    SessionTag {
        id: "blue",
        name: "蓝色",
        color: 0x3b6ef5,
    },
    SessionTag {
        id: "purple",
        name: "紫色",
        color: 0x8b5cf6,
    },
];

/// Preset tag count and automatic cleanup threshold for untagged inactive sessions.
pub const STALE_UNTAGGED_SESSION_DAYS: i64 = 30;
pub const STALE_UNTAGGED_SESSION_MAX_AGE_MS: i64 =
    STALE_UNTAGGED_SESSION_DAYS * 24 * 60 * 60 * 1000;

/// Returns whether a session carries at least one recognized preset tag.
pub fn has_valid_tag(tags: &[String]) -> bool {
    tags.iter()
        .any(|id| SESSION_TAGS.iter().any(|tag| tag.id == id))
}

/// Extracts plain text from a user message.
pub fn user_message_text(message: &UserMessage) -> String {
    match &message.content {
        UserContent::Text(text) => text.clone(),
        UserContent::Blocks(blocks) => blocks
            .iter()
            .filter_map(|block| match block {
                Content::Text(text) => Some(text.text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n"),
    }
}

/// User-facing text of a user message: the `<user_query>` wrapper (and any leading checkpoint
/// or goal paragraphs) is stripped so the UI, titles and traces show what the user actually typed.
/// Helpers written for user queries can use this instead of [`user_message_text`].
pub fn user_message_display_text(message: &UserMessage) -> String {
    let raw = user_message_text(message);
    match crate::prompt::unwrap_user_query(&raw) {
        Some((query, _)) => query.to_string(),
        None => raw,
    }
}

/// Image attachments of a user message, in order.
pub fn user_message_images(message: &UserMessage) -> Vec<&rpi_ai::types::ImageContent> {
    match &message.content {
        UserContent::Text(_) => Vec::new(),
        UserContent::Blocks(blocks) => blocks
            .iter()
            .filter_map(|block| match block {
                Content::Image(image) => Some(image),
                _ => None,
            })
            .collect(),
    }
}

/// Extracts plain text from an assistant `Content` block.
pub fn content_text(content: &Content) -> Option<&str> {
    match content {
        Content::Text(text) => Some(text.text.as_str()),
        _ => None,
    }
}

/// Extracts the tool calls of an assistant message.
pub fn tool_calls(content: &[Content]) -> Vec<&ToolCall> {
    content
        .iter()
        .filter_map(|block| match block {
            Content::ToolCall(call) => Some(call),
            _ => None,
        })
        .collect()
}

/// Text of the synthetic aborted reply that replaces an assistant message whose tool calls never
/// received matching results because the daemon was killed mid-run.
pub const INTERRUPTED_TOOL_NOTICE: &str =
    "（本轮运行因后台服务在运行期间被终止而中断，未完成的工具调用已自动清理。可以继续提问或重新发送。）";

/// Text of the synthetic aborted reply appended when a session ends on a user message whose
/// assistant response was never persisted.
pub const INTERRUPTED_NO_REPLY_NOTICE: &str =
    "（上一轮运行在后台服务被终止时中断，未收到回复。可以重新发送或继续提问。）";

/// Text of the synthetic aborted reply appended when a session ends after tool results without
/// the final assistant reply.
pub const INTERRUPTED_TOOL_RESULT_NOTICE: &str =
    "（本轮运行因后台服务被终止而中断，工具已执行但未生成最终回复。可以继续提问。）";

/// Notice replacing a stale provider error that was caused by an incomplete tool history and was
/// automatically repaired.
pub const INTERRUPTED_STALE_ERROR_NOTICE: &str =
    "（上一轮请求因历史记录中的工具调用不完整而失败；相关记录已随会话修复自动清理，可以继续提问或重新发送。）";

/// Whether a provider error message refers to mismatched tool calls / tool results, which is the
/// symptom of a transcript left incomplete by a killed process.
fn is_tool_history_mismatch_error(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    lower.contains("tool calls and tool results do not match")
        || lower.contains("tool_call_id")
        || lower.contains("tool_call_ids")
        || (lower.contains("tool_calls") && lower.contains("followed by"))
        || (lower.contains("tool_use") && lower.contains("tool_result"))
        || (lower.contains("tool call")
            && (lower.contains("mismatch")
                || lower.contains("do not match")
                || lower.contains("without")))
}

fn assistant_tool_call_ids(assistant: &AssistantMessage) -> Vec<String> {
    assistant
        .content
        .iter()
        .filter_map(|block| match block {
            Content::ToolCall(call) => Some(call.id.clone()),
            _ => None,
        })
        .collect()
}

fn has_tool_calls(assistant: &AssistantMessage) -> bool {
    assistant
        .content
        .iter()
        .any(|block| matches!(block, Content::ToolCall(_)))
}

fn results_match_calls(call_ids: &[String], result_ids: &[&str]) -> bool {
    if call_ids.is_empty() || call_ids.len() != result_ids.len() {
        return false;
    }
    let calls: HashSet<&str> = call_ids.iter().map(String::as_str).collect();
    let results: HashSet<&str> = result_ids.iter().copied().collect();
    calls.len() == call_ids.len() && results.len() == result_ids.len() && calls == results
}

/// Turns an assistant message with dangling tool calls into a plain aborted reply: existing text
/// is kept, tool calls / thinking are dropped and a notice is appended so the history stays valid
/// for providers (every tool call must have a matching tool result).
fn interrupted_assistant(original: &AssistantMessage) -> AssistantMessage {
    let mut repaired = original.clone();
    let mut content: Vec<Content> = original
        .content
        .iter()
        .filter(|block| matches!(block, Content::Text(text) if !text.text.trim().is_empty()))
        .cloned()
        .collect();
    content.push(Content::text(INTERRUPTED_TOOL_NOTICE));
    repaired.content = content;
    repaired.stop_reason = StopReason::Aborted;
    repaired.error_message = None;
    repaired.deferred = None;
    repaired.response_id = None;
    repaired.response_model = None;
    repaired.raw_stop_reason = None;
    repaired.end_turn = None;
    repaired
}

fn synthetic_aborted_assistant(
    template: Option<&AssistantMessage>,
    timestamp: i64,
    notice: &str,
) -> AssistantMessage {
    let mut message = match template {
        Some(template) => AssistantMessage::empty(
            template.api.clone(),
            template.provider.clone(),
            template.model.clone(),
            timestamp,
        ),
        None => AssistantMessage::empty(Api::OpenaiCompletions, "", "", timestamp),
    };
    message.content = vec![Content::text(notice)];
    message.stop_reason = StopReason::Aborted;
    message.error_message = None;
    message
}

fn last_assistant_template(messages: &[AgentMessage]) -> Option<&AssistantMessage> {
    messages.iter().rev().find_map(|message| match message {
        AgentMessage::Assistant(assistant) => Some(assistant.as_ref()),
        _ => None,
    })
}

fn repair_messages(messages: &mut Vec<AgentMessage>) -> bool {
    let mut repaired = false;
    let mut out: Vec<AgentMessage> = Vec::with_capacity(messages.len());
    let original = std::mem::take(messages);
    let mut index = 0;
    while index < original.len() {
        match &original[index] {
            // A tool result without a directly preceding assistant tool call is orphaned.
            AgentMessage::ToolResult(_) => {
                repaired = true;
                index += 1;
            }
            AgentMessage::Assistant(assistant) if has_tool_calls(assistant) => {
                let call_ids = assistant_tool_call_ids(assistant);
                let mut end = index + 1;
                while end < original.len() && matches!(original[end], AgentMessage::ToolResult(_)) {
                    end += 1;
                }
                let result_ids: Vec<&str> = original[index + 1..end]
                    .iter()
                    .filter_map(|message| match message {
                        AgentMessage::ToolResult(result) => Some(result.tool_call_id.as_str()),
                        _ => None,
                    })
                    .collect();
                if results_match_calls(&call_ids, &result_ids) {
                    out.extend(original[index..end].iter().cloned());
                } else {
                    out.push(AgentMessage::Assistant(Box::new(interrupted_assistant(
                        assistant,
                    ))));
                    repaired = true;
                }
                index = end;
            }
            // A provider 400 caused by the dangling tool history above becomes a plain aborted
            // notice once the session is repaired, instead of leaving a scary JSON error bubble.
            AgentMessage::Assistant(assistant)
                if assistant.stop_reason == StopReason::Error
                    && assistant
                        .error_message
                        .as_deref()
                        .is_some_and(is_tool_history_mismatch_error) =>
            {
                out.push(AgentMessage::Assistant(Box::new(
                    synthetic_aborted_assistant(
                        Some(assistant),
                        assistant.timestamp,
                        INTERRUPTED_STALE_ERROR_NOTICE,
                    ),
                )));
                repaired = true;
                index += 1;
            }
            _ => {
                out.push(original[index].clone());
                index += 1;
            }
        }
    }
    let trailing = match out.last() {
        Some(AgentMessage::User(user)) => Some((user.timestamp, INTERRUPTED_NO_REPLY_NOTICE)),
        Some(AgentMessage::ToolResult(result)) => {
            Some((result.timestamp, INTERRUPTED_TOOL_RESULT_NOTICE))
        }
        _ => None,
    };
    if let Some((timestamp, notice)) = trailing {
        let template = last_assistant_template(&out).cloned();
        out.push(AgentMessage::Assistant(Box::new(
            synthetic_aborted_assistant(template.as_ref(), timestamp, notice),
        )));
        repaired = true;
    }
    *messages = out;
    repaired
}

/// Repairs a transcript left incomplete by a daemon killed while a run was in flight:
/// - assistant messages whose tool calls lack matching results become aborted replies with a
///   notice (their dangling / partial tool results are dropped),
/// - orphaned tool results are dropped,
/// - a trailing user message or tool-result batch gets a synthetic aborted reply.
///
/// Returns true when the session changed. Idempotent: a repaired session returns false.
pub fn repair_interrupted_session(session: &mut Session) -> bool {
    repair_messages(&mut session.messages)
}

/// Creates a forked copy of `source` that diverges at the user message at `message_index`.
///
/// The new session keeps every message before `message_index`; the returned prompt is the text
/// of that user message so the caller can start a fresh run (a new branch) from it.
pub fn fork_at_user_message(
    source: &Session,
    message_index: usize,
) -> Result<(Session, String), String> {
    let Some(AgentMessage::User(user)) = source.messages.get(message_index) else {
        return Err("只能从用户消息处分叉".into());
    };
    let prompt = user_message_text(user);
    if prompt.trim().is_empty() {
        return Err("这条消息没有文本内容".into());
    }
    let forked = fork_with_messages(source, source.messages[..message_index].to_vec());
    Ok((forked, prompt))
}

/// Creates a forked copy of `source` for editing the user message at `message_index`:
/// the new branch keeps the history before it and continues with the edited prompt.
pub fn fork_at_user_message_with_prompt(
    source: &Session,
    message_index: usize,
    prompt: String,
) -> Result<Session, String> {
    if !matches!(
        source.messages.get(message_index),
        Some(AgentMessage::User(_))
    ) {
        return Err("只能修改用户消息".into());
    }
    if prompt.trim().is_empty() {
        return Err("消息内容不能为空".into());
    }
    Ok(fork_with_messages(
        source,
        source.messages[..message_index].to_vec(),
    ))
}

/// Creates a forked copy of `source` that includes every message up to and including the
/// assistant reply at `message_index`.
pub fn fork_at_assistant_message(
    source: &Session,
    message_index: usize,
) -> Result<Session, String> {
    if !matches!(
        source.messages.get(message_index),
        Some(AgentMessage::Assistant(_))
    ) {
        return Err("只能从 AI 回复处分叉".into());
    }
    Ok(fork_with_messages(
        source,
        source.messages[..=message_index].to_vec(),
    ))
}

fn fork_meta(source: &Session) -> Session {
    let base = source
        .title
        .strip_suffix(FORK_SUFFIX)
        .unwrap_or(&source.title)
        .to_string();
    let now = now_ms();
    Session {
        id: new_id("s"),
        title: format!("{}{FORK_SUFFIX}", truncate_chars(&base, 28)),
        workspace: source.workspace.clone(),
        created_at: now,
        updated_at: now,
        model: source.model.clone(),
        model_config: source.model_config.clone(),
        messages: Vec::new(),
        payload_ids: Vec::new(),
        parent_id: Some(source.id.clone()),
        mcp_overrides: source.mcp_overrides.clone(),
        disabled_skills: source.disabled_skills.clone(),
        goal: source.goal.clone(),
        tags: Vec::new(),
        mode: source.mode,
        mode_state: ModeState::default(),
        todos: Vec::new(),
        trace: SessionTrace::default(),
    }
}

fn fork_with_messages(source: &Session, messages: Vec<AgentMessage>) -> Session {
    let mut forked = fork_meta(source);
    forked.todos = crate::todo::todos_from_messages(&messages).unwrap_or_default();
    forked.messages = messages;
    forked
}

/// Rough token estimate for a text fragment, shared with the rest of the app (CJK-aware).
fn estimate_text_tokens(text: &str) -> u64 {
    crate::util::estimate_tokens(text)
}

fn estimate_content_tokens(content: &[Content], replay_thinking: bool) -> u64 {
    let mut tokens = 0;
    for block in content {
        match block {
            Content::Text(text) => tokens += estimate_text_tokens(&text.text),
            // Thinking blocks only reach the provider when the model replays prior reasoning
            // (`requiresReasoningContent` / `requiresThinkingAsText` / Anthropic / Responses).
            // Other models drop them on the wire, so counting them would overstate the context.
            Content::Thinking(thinking) if replay_thinking => {
                tokens += estimate_text_tokens(&thinking.thinking)
            }
            Content::Thinking(_) => {}
            Content::Image(_) => tokens += 1200,
            Content::ToolCall(call) => {
                tokens += 8
                    + estimate_text_tokens(&call.name)
                    + estimate_text_tokens(&call.arguments.to_string());
            }
        }
    }
    tokens
}

/// Rough token estimate for one transcript message (without system prompt / tool overhead).
///
/// `replay_thinking` controls whether `Thinking` blocks are counted: only models that replay
/// prior reasoning send them back to the provider.
pub fn estimate_message_tokens_with_replay(message: &AgentMessage, replay_thinking: bool) -> u64 {
    let body = match message {
        AgentMessage::User(user) => match &user.content {
            UserContent::Text(text) => estimate_text_tokens(text),
            UserContent::Blocks(blocks) => estimate_content_tokens(blocks, replay_thinking),
        },
        AgentMessage::Assistant(assistant) => {
            estimate_content_tokens(&assistant.content, replay_thinking)
        }
        AgentMessage::ToolResult(result) => estimate_content_tokens(&result.content, replay_thinking),
        AgentMessage::Custom(custom) => estimate_content_tokens(&custom.content, replay_thinking),
    };
    body + 4
}

/// Rough token estimate for one transcript message (counts every block, thinking included).
pub fn estimate_message_tokens(message: &AgentMessage) -> u64 {
    estimate_message_tokens_with_replay(message, true)
}

/// Token estimate for one provider-facing message (already projected: images are compressed,
/// compaction summaries are plain user text). `replay_thinking` matches the model's wire
/// behavior, exactly like [`estimate_message_tokens_with_replay`].
pub fn estimate_provider_message_tokens(message: &rpi_ai::types::Message, replay_thinking: bool) -> u64 {
    let body = match message {
        rpi_ai::types::Message::User(user) => match &user.content {
            UserContent::Text(text) => estimate_text_tokens(text),
            UserContent::Blocks(blocks) => estimate_content_tokens(blocks, replay_thinking),
        },
        rpi_ai::types::Message::Assistant(assistant) => {
            estimate_content_tokens(&assistant.content, replay_thinking)
        }
        rpi_ai::types::Message::ToolResult(result) => {
            estimate_content_tokens(&result.content, replay_thinking)
        }
    };
    body + 4
}

/// Whether the active context contains a completed assistant response with provider-reported
/// usage, which already includes the system prompt and tool definitions.
pub fn active_context_has_usage(messages: &[AgentMessage]) -> bool {
    messages[crate::compact::active_context_start(messages)..]
        .iter()
        .rev()
        .any(|message| {
            matches!(
                message,
                AgentMessage::Assistant(assistant)
                    if !matches!(
                        assistant.stop_reason,
                        StopReason::Aborted | StopReason::Error
                    ) && assistant.usage.context_tokens() > 0
            )
        })
}

/// Tokens currently occupying the model's context for a session.
///
/// Anchors on the most recent completed assistant message that reported provider usage: its
/// `usage.context_tokens()` covers the input projected before that response plus its output, so
/// only the messages after it (a new prompt, tool results, the streaming partial) are estimated
/// from text length. Without any usage report the active transcript is estimated from text and
/// `overhead_tokens` (system prompt + tool schemas) is added, since no provider usage is available
/// to include it yet.
pub fn context_tokens(messages: &[AgentMessage], partial: Option<&AssistantMessage>) -> u64 {
    context_tokens_with_overhead(messages, partial, 0)
}

/// Like [`context_tokens`], adding `overhead_tokens` (system prompt + tool definitions) to the
/// fallback estimate used when the active context has no provider usage anchor yet.
pub fn context_tokens_with_overhead(
    messages: &[AgentMessage],
    partial: Option<&AssistantMessage>,
    overhead_tokens: u64,
) -> u64 {
    context_tokens_with_overhead_for(messages, partial, overhead_tokens, true)
}

/// Like [`context_tokens_with_overhead`], using the model's wire behavior for thinking blocks:
/// pass `replay_thinking = false` for models that drop prior reasoning, so estimates match what
/// is actually sent to the provider.
pub fn context_tokens_with_overhead_for(
    messages: &[AgentMessage],
    partial: Option<&AssistantMessage>,
    overhead_tokens: u64,
    replay_thinking: bool,
) -> u64 {
    // Retained turns still contain their old provider usage, which covers pre-compaction input.
    let since_checkpoint = &messages[crate::compact::active_context_start(messages)..];
    let mut anchored = None;
    for (index, message) in since_checkpoint.iter().enumerate().rev() {
        if let AgentMessage::Assistant(assistant) = message {
            let usable = !matches!(
                assistant.stop_reason,
                StopReason::Aborted | StopReason::Error
            );
            let reported = assistant.usage.context_tokens();
            if usable && reported > 0 {
                let trailing: u64 = since_checkpoint[index + 1..]
                    .iter()
                    .map(|message| estimate_message_tokens_with_replay(message, replay_thinking))
                    .sum();
                anchored = Some((reported.max(0) as u64).saturating_add(trailing));
                break;
            }
        }
    }
    let mut total = anchored.unwrap_or_else(|| {
        crate::compact::active_context_messages(messages)
            .into_iter()
            .map(|message| estimate_message_tokens_with_replay(message, replay_thinking))
            .sum::<u64>()
            .saturating_add(overhead_tokens)
    });
    if let Some(partial) = partial {
        total = total.saturating_add(4 + estimate_content_tokens(&partial.content, replay_thinking));
    }
    total
}

/// SQLite-backed session storage (`<home>/sessions.db`).
///
/// Session metadata lives in `sessions`, individual immutable message bodies in
/// `message_payloads`, and each session's ordered transcript in `session_messages`. Appending a
/// message touches only the new rows; forks share payload rows instead of copying message data.
#[derive(Clone)]
pub struct SessionStore {
    path: PathBuf,
    conn: Arc<Mutex<Connection>>,
}

impl std::fmt::Debug for SessionStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SessionStore")
            .field("path", &self.path)
            .finish()
    }
}

fn db_err(err: rusqlite::Error) -> String {
    format!("会话数据库错误：{err}")
}

fn message_kind(message: &AgentMessage) -> &'static str {
    match message {
        AgentMessage::User(_) => "user",
        AgentMessage::Assistant(_) => "assistant",
        AgentMessage::ToolResult(_) => "tool_result",
        AgentMessage::Custom(_) => "custom",
    }
}

fn open_connection(path: &Path) -> Connection {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).expect("无法创建会话数据库目录");
    }
    let conn = Connection::open(path).expect("无法打开会话数据库");
    let _ = conn.busy_timeout(std::time::Duration::from_millis(5000));
    let _: String = conn
        .query_row("PRAGMA journal_mode=WAL", [], |row| row.get(0))
        .unwrap_or_default();
    conn.execute_batch(
        "PRAGMA synchronous=NORMAL;
         PRAGMA foreign_keys=ON;
         PRAGMA auto_vacuum=INCREMENTAL;
         CREATE TABLE IF NOT EXISTS sessions (
             id TEXT PRIMARY KEY,
             title TEXT NOT NULL,
             workspace TEXT NOT NULL,
             created_at INTEGER NOT NULL,
             updated_at INTEGER NOT NULL,
             model TEXT,
             parent_id TEXT,
             mcp_overrides TEXT NOT NULL DEFAULT '{}',
             disabled_skills TEXT NOT NULL DEFAULT '[]',
             goal TEXT,
             model_config TEXT NOT NULL DEFAULT '{}',
             tags TEXT NOT NULL DEFAULT '[]',
             mode TEXT NOT NULL DEFAULT 'collab',
             mode_state TEXT NOT NULL DEFAULT '{}',
             todos TEXT NOT NULL DEFAULT '[]',
             trace TEXT NOT NULL DEFAULT '{}',
             message_count INTEGER NOT NULL DEFAULT 0
         );
         CREATE INDEX IF NOT EXISTS idx_sessions_updated ON sessions(updated_at DESC, id DESC);
         CREATE INDEX IF NOT EXISTS idx_sessions_parent ON sessions(parent_id);
         CREATE TABLE IF NOT EXISTS message_payloads (
             id INTEGER PRIMARY KEY AUTOINCREMENT,
             kind TEXT NOT NULL,
             payload TEXT NOT NULL
         );
         CREATE TABLE IF NOT EXISTS session_messages (
             session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
             seq INTEGER NOT NULL,
             message_id INTEGER NOT NULL REFERENCES message_payloads(id),
             PRIMARY KEY (session_id, seq)
         );
         CREATE INDEX IF NOT EXISTS idx_session_messages_payload
             ON session_messages(message_id);",
    )
    .expect("无法初始化会话数据库");
    // Add the per-session model config column to databases created before it existed.
    let has_model_config = conn
        .prepare("PRAGMA table_info(sessions)")
        .and_then(|mut stmt| {
            stmt.query_map([], |row| row.get::<_, String>(1))
                .map(|rows| rows.filter_map(Result::ok).any(|name| name == "model_config"))
        })
        .unwrap_or(false);
    if !has_model_config {
        let _ = conn.execute(
            "ALTER TABLE sessions ADD COLUMN model_config TEXT NOT NULL DEFAULT '{}'",
            [],
        );
    }
    // Add the tag column to databases created before it existed.
    let has_tags = conn
        .prepare("PRAGMA table_info(sessions)")
        .and_then(|mut stmt| {
            stmt.query_map([], |row| row.get::<_, String>(1))
                .map(|rows| rows.filter_map(Result::ok).any(|name| name == "tags"))
        })
        .unwrap_or(false);
    if !has_tags {
        let _ = conn.execute(
            "ALTER TABLE sessions ADD COLUMN tags TEXT NOT NULL DEFAULT '[]'",
            [],
        );
    }
    // Databases without the work-mode columns get them with the collab defaults.
    let has_mode = conn
        .prepare("PRAGMA table_info(sessions)")
        .and_then(|mut stmt| {
            stmt.query_map([], |row| row.get::<_, String>(1))
                .map(|rows| rows.filter_map(Result::ok).any(|name| name == "mode"))
        })
        .unwrap_or(false);
    if !has_mode {
        let _ = conn.execute(
            "ALTER TABLE sessions ADD COLUMN mode TEXT NOT NULL DEFAULT 'collab'",
            [],
        );
        let _ = conn.execute(
            "ALTER TABLE sessions ADD COLUMN mode_state TEXT NOT NULL DEFAULT '{}'",
            [],
        );
    }
    let has_todos = conn
        .prepare("PRAGMA table_info(sessions)")
        .and_then(|mut stmt| {
            stmt.query_map([], |row| row.get::<_, String>(1))
                .map(|rows| rows.filter_map(Result::ok).any(|name| name == "todos"))
        })
        .unwrap_or(false);
    if !has_todos {
        let _ = conn.execute(
            "ALTER TABLE sessions ADD COLUMN todos TEXT NOT NULL DEFAULT '[]'",
            [],
        );
    }
    let has_mcp_overrides = conn
        .prepare("PRAGMA table_info(sessions)")
        .and_then(|mut stmt| {
            stmt.query_map([], |row| row.get::<_, String>(1))
                .map(|rows| {
                    rows.filter_map(Result::ok)
                        .any(|name| name == "mcp_overrides")
                })
        })
        .unwrap_or(false);
    if !has_mcp_overrides {
        let _ = conn.execute(
            "ALTER TABLE sessions ADD COLUMN mcp_overrides TEXT NOT NULL DEFAULT '{}'",
            [],
        );
    }
    conn
}

fn read_session_row(conn: &Connection, id: &str) -> Result<Option<Session>, String> {
    let mut stmt = conn
        .prepare(
            "SELECT id, title, workspace, created_at, updated_at, model, parent_id,
                    mcp_overrides, disabled_skills, goal, trace, model_config, tags,
                    mode, mode_state, todos
             FROM sessions WHERE id = ?1",
        )
        .map_err(db_err)?;
    let row = stmt
        .query_row(params![id], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, i64>(3)?,
                row.get::<_, i64>(4)?,
                row.get::<_, Option<String>>(5)?,
                row.get::<_, Option<String>>(6)?,
                row.get::<_, String>(7)?,
                row.get::<_, String>(8)?,
                row.get::<_, Option<String>>(9)?,
                row.get::<_, String>(10)?,
                row.get::<_, String>(11)?,
                row.get::<_, String>(12)?,
                row.get::<_, String>(13)?,
                row.get::<_, String>(14)?,
                row.get::<_, String>(15)?,
            ))
        })
        .optional()
        .map_err(db_err)?;
    let Some((
        id,
        title,
        workspace,
        created_at,
        updated_at,
        model,
        parent_id,
        mcp_overrides,
        disabled_skills,
        goal,
        trace,
        model_config,
        tags,
        mode,
        mode_state,
        todos,
    )) = row
    else {
        return Ok(None);
    };
    Ok(Some(Session {
        id,
        title,
        workspace,
        created_at,
        updated_at,
        model,
        model_config: serde_json::from_str(&model_config).unwrap_or_default(),
        messages: Vec::new(),
        payload_ids: Vec::new(),
        parent_id,
        mcp_overrides: serde_json::from_str(&mcp_overrides).unwrap_or_default(),
        disabled_skills: serde_json::from_str(&disabled_skills).unwrap_or_default(),
        goal,
        tags: serde_json::from_str(&tags).unwrap_or_default(),
        mode: WorkMode::parse(&mode).unwrap_or_default(),
        mode_state: serde_json::from_str(&mode_state).unwrap_or_default(),
        todos: serde_json::from_str(&todos).unwrap_or_default(),
        trace: serde_json::from_str(&trace).unwrap_or_default(),
    }))
}

fn write_session_row(
    tx: &Transaction<'_>,
    session: &Session,
    message_count: usize,
) -> Result<(), String> {
    let mcp_overrides = serde_json::to_string(&session.mcp_overrides)
        .map_err(|err| format!("无法序列化会话：{err}"))?;
    let disabled_skills = serde_json::to_string(&session.disabled_skills)
        .map_err(|err| format!("无法序列化会话：{err}"))?;
    let trace = serde_json::to_string(&session.trace)
        .map_err(|err| format!("无法序列化会话轨迹：{err}"))?;
    let model_config = serde_json::to_string(&session.model_config)
        .map_err(|err| format!("无法序列化会话模型配置：{err}"))?;
    let tags = serde_json::to_string(&session.tags)
        .map_err(|err| format!("无法序列化会话标签：{err}"))?;
    let mode_state = serde_json::to_string(&session.mode_state)
        .map_err(|err| format!("无法序列化会话模式状态：{err}"))?;
    let todos = serde_json::to_string(&session.todos)
        .map_err(|err| format!("无法序列化会话任务清单：{err}"))?;
    tx.execute(
        "INSERT INTO sessions (id, title, workspace, created_at, updated_at, model, parent_id,
                               mcp_overrides, disabled_skills, goal, trace, model_config,
                               tags, message_count, mode, mode_state, todos)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17)
         ON CONFLICT(id) DO UPDATE SET
             title = excluded.title,
             workspace = excluded.workspace,
             created_at = excluded.created_at,
             updated_at = excluded.updated_at,
             model = excluded.model,
             parent_id = excluded.parent_id,
             mcp_overrides = excluded.mcp_overrides,
             disabled_skills = excluded.disabled_skills,
             goal = excluded.goal,
             trace = excluded.trace,
             model_config = excluded.model_config,
             tags = excluded.tags,
             message_count = excluded.message_count,
             mode = excluded.mode,
             mode_state = excluded.mode_state,
             todos = excluded.todos",
        params![
            session.id,
            session.title,
            session.workspace,
            session.created_at,
            session.updated_at,
            session.model,
            session.parent_id,
            mcp_overrides,
            disabled_skills,
            session.goal,
            trace,
            model_config,
            tags,
            message_count as i64,
            session.mode.id(),
            mode_state,
            todos,
        ],
    )
    .map_err(db_err)?;
    Ok(())
}

fn cleanup_orphan_payloads(tx: &Transaction<'_>) -> Result<(), String> {
    tx.execute(
        "DELETE FROM message_payloads
         WHERE NOT EXISTS (
             SELECT 1 FROM session_messages sm WHERE sm.message_id = message_payloads.id
         )",
        [],
    )
    .map_err(db_err)?;
    Ok(())
}

#[derive(Clone, Copy)]
enum ForkMode {
    BeforeUser,
    AtAssistant,
    EditedUser,
}

impl SessionStore {
    pub fn from_paths(paths: &AppPaths) -> SessionStore {
        Self::open(paths.sessions_db())
    }

    pub fn at(dir: impl Into<PathBuf>) -> SessionStore {
        Self::open(dir.into().join("sessions.db"))
    }

    fn open(path: PathBuf) -> SessionStore {
        let conn = open_connection(&path);
        SessionStore {
            path,
            conn: Arc::new(Mutex::new(conn)),
        }
    }

    pub fn db_path(&self) -> &Path {
        &self.path
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Connection> {
        self.conn.lock().unwrap_or_else(|err| err.into_inner())
    }

    /// Saves a session, updating its `updated_at` timestamp. Existing unchanged messages reuse
    /// their payload rows.
    pub fn save(&self, session: &mut Session) -> Result<(), String> {
        session.updated_at = now_ms();
        let mut payloads = Vec::with_capacity(session.messages.len());
        for message in &session.messages {
            let payload = serde_json::to_string(message)
                .map_err(|err| format!("无法序列化消息：{err}"))?;
            payloads.push((message_kind(message), payload));
        }
        let mut conn = self.lock();
        let tx = conn.transaction().map_err(db_err)?;
        write_session_row(&tx, session, payloads.len())?;
        let mut existing = {
            let mut stmt = tx
                .prepare(
                    "SELECT sm.seq, sm.message_id, mp.payload
                     FROM session_messages sm
                     JOIN message_payloads mp ON mp.id = sm.message_id
                     WHERE sm.session_id = ?1
                     ORDER BY sm.seq",
                )
                .map_err(db_err)?;
            let rows = stmt
                .query_map(params![session.id], |row| {
                    Ok((
                        row.get::<_, i64>(0)?,
                        row.get::<_, i64>(1)?,
                        row.get::<_, String>(2)?,
                    ))
                })
                .map_err(db_err)?;
            let mut map = std::collections::BTreeMap::new();
            for row in rows {
                let (seq, message_id, payload) = row.map_err(db_err)?;
                map.insert(seq, (message_id, payload));
            }
            map
        };
        let mut message_ids = Vec::with_capacity(payloads.len());
        for (seq, (kind, payload)) in payloads.iter().enumerate() {
            let seq = seq as i64;
            if let Some((message_id, old_payload)) = existing.remove(&seq) {
                if old_payload == *payload {
                    message_ids.push(message_id);
                    continue;
                }
            }
            tx.execute(
                "INSERT INTO message_payloads (kind, payload) VALUES (?1, ?2)",
                params![kind, payload],
            )
            .map_err(db_err)?;
            let message_id = tx.last_insert_rowid();
            tx.execute(
                "INSERT OR REPLACE INTO session_messages (session_id, seq, message_id)
                 VALUES (?1, ?2, ?3)",
                params![session.id, seq, message_id],
            )
            .map_err(db_err)?;
            message_ids.push(message_id);
        }
        for (seq, _) in existing {
            tx.execute(
                "DELETE FROM session_messages WHERE session_id = ?1 AND seq = ?2",
                params![session.id, seq],
            )
            .map_err(db_err)?;
        }
        cleanup_orphan_payloads(&tx)?;
        tx.commit().map_err(db_err)?;
        session.payload_ids = message_ids;
        Ok(())
    }

    /// Persists session metadata and trace without touching the stored messages.
    pub fn save_meta(&self, session: &mut Session) -> Result<(), String> {
        session.updated_at = now_ms();
        let mut conn = self.lock();
        let tx = conn.transaction().map_err(db_err)?;
        write_session_row(&tx, session, session.messages.len())?;
        tx.commit().map_err(db_err)
    }

    /// Appends one message to the in-memory session and atomically inserts it together with the
    /// current metadata/trace into SQLite.
    pub fn append_message(
        &self,
        session: &mut Session,
        message: AgentMessage,
    ) -> Result<(), String> {
        let kind = message_kind(&message);
        let payload = serde_json::to_string(&message)
            .map_err(|err| format!("无法序列化消息：{err}"))?;
        let seq = session.messages.len() as i64;
        session.updated_at = now_ms();
        let mut conn = self.lock();
        let tx = conn.transaction().map_err(db_err)?;
        write_session_row(&tx, session, session.messages.len() + 1)?;
        tx.execute(
            "INSERT INTO message_payloads (kind, payload) VALUES (?1, ?2)",
            params![kind, payload],
        )
        .map_err(db_err)?;
        let message_id = tx.last_insert_rowid();
        tx.execute(
            "INSERT INTO session_messages (session_id, seq, message_id) VALUES (?1, ?2, ?3)",
            params![session.id, seq, message_id],
        )
        .map_err(db_err)?;
        tx.commit().map_err(db_err)?;
        // Keep the two vectors aligned even if SQLite rejected the write. A missing
        // message is then detectable by the coordinator's end-of-turn reconciliation.
        session.messages.push(message);
        session.payload_ids.push(message_id);
        Ok(())
    }

    /// Truncates the session transcript to the first `keep` messages, persisting only the
    /// removed mapping rows and cleaning any payloads that no other session references.
    pub fn rewind_session(&self, session: &mut Session, keep: usize) -> Result<(), String> {
        if keep > session.messages.len() {
            return Err("无法重新生成：消息位置无效".into());
        }
        let dropped_had_todos = crate::todo::messages_contain_todo_write(&session.messages[keep..]);
        session.messages.truncate(keep);
        session.payload_ids.truncate(keep);
        if keep == 0 {
            session.todos.clear();
        } else if let Some(recovered) = crate::todo::todos_from_messages(&session.messages) {
            session.todos = recovered;
        } else if dropped_had_todos {
            session.todos.clear();
        }
        let turns = session
            .messages
            .iter()
            .filter(|message| matches!(message, AgentMessage::User(_)))
            .count() as u64;
        session.trace.turns = turns;
        session.trace.turn_traces.retain(|trace| trace.turn <= turns);
        session.trace.first_reply_ms.truncate(turns as usize);
        session.trace.first_token_ms.truncate(turns as usize);
        if !session.trace.turn_traces.is_empty() {
            session.trace.model_ms = session.trace.turn_traces.iter().map(|t| t.model_ms).sum();
            session.trace.tool_ms = session.trace.turn_traces.iter().map(|t| t.tool_ms).sum();
        } else if turns == 0 {
            session.trace = SessionTrace::default();
        }
        session.updated_at = now_ms();
        let mut conn = self.lock();
        let tx = conn.transaction().map_err(db_err)?;
        tx.execute(
            "DELETE FROM session_messages WHERE session_id = ?1 AND seq >= ?2",
            params![session.id, keep as i64],
        )
        .map_err(db_err)?;
        cleanup_orphan_payloads(&tx)?;
        write_session_row(&tx, session, keep)?;
        tx.commit().map_err(db_err)
    }

    /// Updates a session's title without loading or rewriting its transcript.
    pub fn rename_session(&self, id: &str, title: &str) -> Result<(), String> {
        let conn = self.lock();
        let changed = conn
            .execute(
                "UPDATE sessions SET title = ?1 WHERE id = ?2",
                params![title, id],
            )
            .map_err(db_err)?;
        if changed == 0 {
            return Err("会话不存在".into());
        }
        Ok(())
    }

    /// Persists a session's tag ids without touching its transcript.
    pub fn set_session_tags(&self, id: &str, tags: &[String]) -> Result<(), String> {
        let tags = serde_json::to_string(tags)
            .map_err(|err| format!("无法序列化会话标签：{err}"))?;
        let conn = self.lock();
        let changed = conn
            .execute(
                "UPDATE sessions SET tags = ?1 WHERE id = ?2",
                params![tags, id],
            )
            .map_err(db_err)?;
        if changed == 0 {
            return Err("会话不存在".into());
        }
        Ok(())
    }

    /// Loads one session by id.
    pub fn load(&self, id: &str) -> Option<Session> {
        self.try_load(id).ok().flatten()
    }

    /// A failed read must not be mistaken for a missing session on a read-modify-write path.
    pub fn try_load(&self, id: &str) -> Result<Option<Session>, String> {
        let conn = self.lock();
        let Some(mut session) = read_session_row(&conn, id)? else {
            return Ok(None);
        };
        let mut stmt = conn
            .prepare(
                "SELECT sm.message_id, mp.payload
                 FROM session_messages sm
                 JOIN message_payloads mp ON mp.id = sm.message_id
                 WHERE sm.session_id = ?1
                 ORDER BY sm.seq",
            )
            .map_err(db_err)?;
        let rows = stmt
            .query_map(params![id], |row| {
                Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
            })
            .map_err(db_err)?;
        for row in rows {
            let (message_id, payload) = row.map_err(db_err)?;
            let message: AgentMessage = serde_json::from_str(&payload)
                .map_err(|err| format!("无法读取会话 {id} 的消息 {message_id}：{err}"))?;
            session.messages.push(message);
            session.payload_ids.push(message_id);
        }
        Ok(Some(session))
    }

    /// Lists all sessions, newest first, without reading message bodies.
    pub fn list(&self) -> Vec<SessionSummary> {
        let conn = self.lock();
        let Ok(mut stmt) = conn.prepare(
            "SELECT id, title, workspace, created_at, updated_at, message_count, parent_id,
                    tags
             FROM sessions
             ORDER BY updated_at DESC, id DESC",
        ) else {
            return Vec::new();
        };
        let Ok(rows) = stmt.query_map([], |row| {
            let tags_json: String = row.get(7)?;
            Ok(SessionSummary {
                id: row.get(0)?,
                title: row.get(1)?,
                workspace: row.get(2)?,
                created_at: row.get(3)?,
                updated_at: row.get(4)?,
                message_count: row.get::<_, i64>(5)?.max(0) as usize,
                parent_id: row.get(6)?,
                tags: serde_json::from_str(&tags_json).unwrap_or_default(),
            })
        }) else {
            return Vec::new();
        };
        rows.filter_map(Result::ok).collect()
    }

    /// Deletes a session, its transcript mappings and any now-unreferenced message payloads.
    pub fn delete(&self, id: &str) -> Result<(), String> {
        let mut conn = self.lock();
        let tx = conn.transaction().map_err(db_err)?;
        tx.execute(
            "DELETE FROM session_messages WHERE session_id = ?1",
            params![id],
        )
        .map_err(db_err)?;
        tx.execute("DELETE FROM sessions WHERE id = ?1", params![id])
            .map_err(db_err)?;
        cleanup_orphan_payloads(&tx)?;
        tx.commit().map_err(db_err)?;
        let _ = conn.execute_batch("PRAGMA incremental_vacuum; PRAGMA wal_checkpoint(TRUNCATE);");
        Ok(())
    }

    /// Workspace the session was created in, if the session exists.
    pub fn workspace_of(&self, id: &str) -> Option<PathBuf> {
        let conn = self.lock();
        let workspace: String = conn
            .query_row(
                "SELECT workspace FROM sessions WHERE id = ?1",
                params![id],
                |row| row.get(0),
            )
            .ok()?;
        (!workspace.trim().is_empty()).then(|| PathBuf::from(workspace))
    }

    /// Deletes a session together with its per-session scratch directory
    /// (`<workspace>/.1z/tmp/<session-id>`), when the workspace is still reachable.
    pub fn delete_with_tmp(&self, id: &str) -> Result<(), String> {
        let workspace = self.workspace_of(id);
        self.delete(id)?;
        if let Some(workspace) = workspace {
            remove_session_tmp_dir(&workspace, id);
        }
        Ok(())
    }

    /// Repairs and persists every session whose transcript ends (or contains an interrupted tool
    /// exchange) incomplete, e.g. after the daemon process was killed while a run was in flight.
    /// Returns how many sessions changed.
    pub fn recover_interrupted(&self) -> usize {
        let ids: Vec<String> = {
            let conn = self.lock();
            let Ok(mut stmt) = conn.prepare("SELECT id FROM sessions") else {
                return 0;
            };
            let Ok(rows) = stmt.query_map([], |row| row.get::<_, String>(0)) else {
                return 0;
            };
            rows.filter_map(Result::ok).collect()
        };
        let mut recovered = 0;
        for id in ids {
            let Some(mut session) = self.load(&id) else {
                continue;
            };
            if repair_interrupted_session(&mut session) && self.save(&mut session).is_ok() {
                recovered += 1;
            }
        }
        recovered
    }

    /// Removes untagged sessions whose last activity is strictly older than `max_age_ms` relative
    /// to `now_ms`, along with their per-session scratch directories. Tagged sessions are always
    /// kept regardless of age. Returns how many sessions were deleted.
    pub fn prune_stale_untagged(&self, now_ms: i64, max_age_ms: i64) -> usize {
        if max_age_ms < 0 {
            return 0;
        }
        let stale_ids: Vec<String> = {
            let conn = self.lock();
            let Ok(mut stmt) =
                conn.prepare("SELECT id, updated_at, created_at, tags FROM sessions")
            else {
                return 0;
            };
            let Ok(rows) = stmt.query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, i64>(2)?,
                    row.get::<_, String>(3)?,
                ))
            }) else {
                return 0;
            };
            rows.filter_map(Result::ok)
                .filter_map(|(id, updated_at, created_at, tags_json)| {
                    let tags: Vec<String> = serde_json::from_str(&tags_json).unwrap_or_default();
                    if has_valid_tag(&tags) {
                        return None;
                    }
                    let last_active = if updated_at > 0 {
                        updated_at
                    } else {
                        created_at
                    };
                    (last_active > 0 && now_ms.saturating_sub(last_active) > max_age_ms)
                        .then_some(id)
                })
                .collect()
        };
        let mut deleted = 0;
        for id in stale_ids {
            if self.delete_with_tmp(&id).is_ok() {
                deleted += 1;
            }
        }
        deleted
    }

    fn fork_impl(
        &self,
        source_id: &str,
        message_index: usize,
        mode: ForkMode,
        prompt: Option<String>,
    ) -> Result<(Session, Option<String>), String> {
        let mut conn = self.lock();
        let tx = conn.transaction().map_err(db_err)?;
        let source = read_session_row(&tx, source_id)?
            .ok_or_else(|| "无法加载该会话".to_string())?;
        let target = {
            let mut stmt = tx
                .prepare(
                    "SELECT mp.kind, mp.payload
                     FROM session_messages sm
                     JOIN message_payloads mp ON mp.id = sm.message_id
                     WHERE sm.session_id = ?1 AND sm.seq = ?2",
                )
                .map_err(db_err)?;
            stmt.query_row(params![source_id, message_index as i64], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })
            .optional()
            .map_err(db_err)?
        };
        let invalid = match mode {
            ForkMode::BeforeUser => "只能从用户消息处分叉",
            ForkMode::AtAssistant => "只能从 AI 回复处分叉",
            ForkMode::EditedUser => "只能修改用户消息",
        };
        let (kind, payload) = target.ok_or_else(|| invalid.to_string())?;
        let (prefix_len, prompt_out) = match mode {
            ForkMode::BeforeUser => {
                if kind != "user" {
                    return Err(invalid.to_string());
                }
                let message: AgentMessage = serde_json::from_str(&payload)
                    .map_err(|err| format!("无法解析消息：{err}"))?;
                let AgentMessage::User(user) = message else {
                    return Err(invalid.to_string());
                };
                let text = user_message_display_text(&user);
                if text.trim().is_empty() {
                    return Err("这条消息没有文本内容".into());
                }
                (message_index, Some(text))
            }
            ForkMode::AtAssistant => {
                if kind != "assistant" {
                    return Err(invalid.to_string());
                }
                (message_index + 1, None)
            }
            ForkMode::EditedUser => {
                if kind != "user" {
                    return Err(invalid.to_string());
                }
                if prompt.as_deref().is_none_or(|text| text.trim().is_empty()) {
                    return Err("消息内容不能为空".into());
                }
                (message_index, None)
            }
        };
        let forked = fork_meta(&source);
        write_session_row(&tx, &forked, prefix_len)?;
        tx.execute(
            "INSERT INTO session_messages (session_id, seq, message_id)
             SELECT ?1, seq, message_id
             FROM session_messages
             WHERE session_id = ?2 AND seq < ?3",
            params![forked.id, source_id, prefix_len as i64],
        )
        .map_err(db_err)?;
        let new_id = forked.id.clone();
        tx.commit().map_err(db_err)?;
        // Drop the connection guard before loading the new branch through the same store lock.
        drop(conn);
        let mut loaded = self
            .load(&new_id)
            .ok_or_else(|| "无法加载新分支".to_string())?;
        if let Some(todos) = crate::todo::todos_from_messages(&loaded.messages) {
            loaded.todos = todos;
            self.save_meta(&mut loaded)?;
        }
        Ok((loaded, prompt_out))
    }

    /// Forks before the user message at `message_index`, reprompting that message's text.
    pub fn fork_before_user(
        &self,
        source_id: &str,
        message_index: usize,
    ) -> Result<(Session, String), String> {
        let (session, prompt) =
            self.fork_impl(source_id, message_index, ForkMode::BeforeUser, None)?;
        Ok((session, prompt.unwrap_or_default()))
    }

    /// Forks before the user message at `message_index` with an edited prompt.
    pub fn fork_edited_user(
        &self,
        source_id: &str,
        message_index: usize,
        prompt: String,
    ) -> Result<Session, String> {
        let (session, _) =
            self.fork_impl(source_id, message_index, ForkMode::EditedUser, Some(prompt))?;
        Ok(session)
    }

    /// Forks through the assistant reply at `message_index`.
    pub fn fork_at_assistant(
        &self,
        source_id: &str,
        message_index: usize,
    ) -> Result<Session, String> {
        let (session, _) =
            self.fork_impl(source_id, message_index, ForkMode::AtAssistant, None)?;
        Ok(session)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rpi_ai::types::{AssistantMessage, UserRole};
    use rpi_ai::ThinkingLevel;

    fn user(text: &str) -> AgentMessage {
        AgentMessage::User(UserMessage {
            role: UserRole,
            content: UserContent::Text(text.to_string()),
            timestamp: now_ms(),
        })
    }

    fn assistant(text: &str) -> AgentMessage {
        let mut message = AssistantMessage::empty(rpi_ai::Api::OpenaiCompletions, "p", "m", now_ms());
        message.error_message = None;
        message.content = vec![Content::Text(rpi_ai::types::TextContent {
            kind: rpi_ai::types::TextContentType,
            text: text.to_string(),
            text_signature: None,
        })];
        AgentMessage::Assistant(Box::new(message))
    }

    #[test]
    fn failed_append_can_be_retried_without_advancing_the_transcript() {
        let dir = std::env::temp_dir().join(crate::util::new_id("1z-append-retry"));
        let store = SessionStore::at(&dir);
        let mut session = Session::new(&dir);
        store
            .append_message(&mut session, user("original"))
            .unwrap();
        let before = session.clone();
        store
            .lock()
            .execute_batch(
                "CREATE TEMP TRIGGER reject_append BEFORE INSERT ON session_messages
             BEGIN SELECT RAISE(ABORT, 'write rejected'); END;",
            )
            .unwrap();
        let err = store
            .append_message(&mut session, assistant("retry"))
            .unwrap_err();
        assert!(err.contains("write rejected"));
        assert_eq!(session.messages, before.messages);
        assert_eq!(session.payload_ids, before.payload_ids);
        assert_eq!(store.list()[0].message_count, 1);
        store
            .lock()
            .execute_batch("DROP TRIGGER reject_append")
            .unwrap();
        store
            .append_message(&mut session, assistant("retry"))
            .unwrap();
        let stored = store.try_load(&session.id).unwrap().unwrap();
        assert_eq!(stored.messages, session.messages);
        assert_eq!(stored.payload_ids, session.payload_ids);
        assert_eq!(stored.messages.len(), 2);
        drop(store);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn damaged_payload_is_distinct_from_a_missing_session() {
        let dir = std::env::temp_dir().join(crate::util::new_id("1z-damaged-payload"));
        let store = SessionStore::at(&dir);
        let mut session = Session::new(&dir);
        assert!(store.try_load(&session.id).unwrap().is_none());
        store
            .append_message(&mut session, user("original"))
            .unwrap();
        store
            .lock()
            .execute("UPDATE message_payloads SET payload = 'invalid'", [])
            .unwrap();
        assert!(store
            .try_load(&session.id)
            .unwrap_err()
            .contains(&session.id));
        drop(store);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn store_roundtrip_list_and_delete() {
        let dir = std::env::temp_dir().join(format!("1z-sessions-test-{}", crate::util::new_id("t")));
        let store = SessionStore::at(&dir);
        let mut session = Session::new(Path::new("E:/proj"));
        session.ensure_title("Fix the build error in main.rs");
        session.messages.push(user("Fix the build error in main.rs"));
        session.messages.push(assistant("Done."));
        store.save(&mut session).unwrap();
        let loaded = store.load(&session.id).unwrap();
        assert_eq!(loaded.title, "Fix the build error in main.rs");
        assert_eq!(loaded.messages.len(), 2);
        let list = store.list();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].id, session.id);
        assert_eq!(list[0].message_count, 2);
        store.delete(&session.id).unwrap();
        assert!(store.list().is_empty());
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn per_session_model_config_round_trips_and_forks_with_source() {
        let dir = std::env::temp_dir().join(format!("1z-sessions-model-{}", crate::util::new_id("t")));
        let store = SessionStore::at(&dir);
        let mut session = Session::new(Path::new("E:/proj"));
        session.model_config.select_model("tokenlink/hy4-flash");
        session.model_config.set_thinking_level("tokenlink/hy4-flash", ThinkingLevel::Off);
        session.messages.push(user("question"));
        session.messages.push(assistant("answer"));
        store.save(&mut session).unwrap();

        let loaded = store.load(&session.id).unwrap();
        assert_eq!(loaded.model_config.model.as_deref(), Some("tokenlink/hy4-flash"));
        assert_eq!(
            loaded.model_config.thinking_by_model.get("tokenlink/hy4-flash").map(String::as_str),
            Some("off")
        );

        // A fork inherits the source session's model choices, and later edits stay per session.
        let forked = store.fork_at_assistant(&session.id, 1).unwrap();
        assert_eq!(forked.model_config, session.model_config);
        session.model_config.select_model("tokenlink/plain-model");
        session.model_config.thinking_by_model.clear();
        store.save_meta(&mut session).unwrap();
        let reloaded_fork = store.load(&forked.id).unwrap();
        assert_eq!(reloaded_fork.model_config.model.as_deref(), Some("tokenlink/hy4-flash"));
        assert_eq!(
            reloaded_fork.model_config.thinking_by_model.get("tokenlink/hy4-flash").map(String::as_str),
            Some("off")
        );
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn delete_with_tmp_removes_the_session_scratch_directory() {
        let dir = std::env::temp_dir().join(format!("1z-sessions-test-{}", crate::util::new_id("t")));
        let workspace = dir.join("ws");
        let store = SessionStore::at(dir.join("home"));
        let mut session = Session::new(&workspace);
        store.save(&mut session).unwrap();
        let scratch = workspace.join(".1z").join("tmp").join(&session.id);
        fs::create_dir_all(&scratch).unwrap();
        fs::write(scratch.join("check.py"), "print(1)").unwrap();
        let other = workspace.join(".1z").join("tmp").join("s-other");
        fs::create_dir_all(&other).unwrap();

        store.delete_with_tmp(&session.id).unwrap();
        assert!(store.list().is_empty());
        assert!(!scratch.exists());
        assert!(other.exists());
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn fork_copies_history_before_the_user_message() {
        let mut session = Session::new(Path::new("E:/proj"));
        session.ensure_title("First question");
        session.mcp_overrides.insert("browser".into(), false);
        session.mcp_overrides.insert("debug".into(), true);
        session.messages.push(user("First question"));
        session.messages.push(assistant("First answer"));
        session.messages.push(user("Second question"));
        session.messages.push(assistant("Second answer"));
        session.messages.push(user("Third question"));
        session.messages.push(assistant("Third answer"));

        let (forked, prompt) = fork_at_user_message(&session, 2).unwrap();
        assert_eq!(prompt, "Second question");
        assert_eq!(forked.messages.len(), 2);
        assert_eq!(forked.parent_id.as_deref(), Some(session.id.as_str()));
        assert_eq!(forked.title, format!("First question{FORK_SUFFIX}"));
        assert_eq!(forked.mcp_overrides, session.mcp_overrides);
        assert_ne!(forked.id, session.id);

        // Forking at index 0 starts an empty branch.
        let (fresh, prompt) = fork_at_user_message(&session, 0).unwrap();
        assert_eq!(prompt, "First question");
        assert!(fresh.messages.is_empty());

        // Assistant messages are not valid fork points.
        assert!(fork_at_user_message(&session, 1).is_err());
        assert!(fork_at_user_message(&session, 99).is_err());

        // Forking a fork does not stack the suffix.
        let (again, _) = fork_at_user_message(&forked, 0).unwrap();
        assert_eq!(again.title, format!("First question{FORK_SUFFIX}"));

        // Forking at an AI reply keeps the conversation through that reply.
        let reply = fork_at_assistant_message(&session, 3).unwrap();
        assert_eq!(reply.messages.len(), 4);
        assert_eq!(reply.parent_id.as_deref(), Some(session.id.as_str()));
        assert_eq!(reply.title, format!("First question{FORK_SUFFIX}"));
        assert!(fork_at_assistant_message(&session, 2).is_err());
        assert!(fork_at_assistant_message(&session, 99).is_err());

        // Editing a user message forks the history before it for the edited prompt.
        let edited = fork_at_user_message_with_prompt(&session, 2, "Edited".into()).unwrap();
        assert_eq!(edited.messages.len(), 2);
        assert_eq!(edited.title, format!("First question{FORK_SUFFIX}"));
        assert!(fork_at_user_message_with_prompt(&session, 1, "Edited".into()).is_err());
        assert!(fork_at_user_message_with_prompt(&session, 2, "  ".into()).is_err());
    }

    #[test]
    fn context_tokens_anchor_on_usage_and_estimate_trailing() {
        let mut measured = AssistantMessage::empty(rpi_ai::Api::OpenaiCompletions, "p", "m", 2);
        measured.stop_reason = StopReason::Stop;
        measured.content = vec![Content::text("short answer")];
        measured.usage.total_tokens = 1200;
        let messages = vec![
            user("first question"),
            AgentMessage::Assistant(Box::new(measured)),
        ];
        // The provider-reported usage covers the request and its output exactly.
        assert_eq!(context_tokens(&messages, None), 1200);

        // A new user prompt after the anchor is estimated from its text length.
        let mut with_prompt = messages.clone();
        let prompt = "next question ".repeat(40);
        with_prompt.push(user(&prompt));
        let used = context_tokens(&with_prompt, None);
        assert!(used > 1200 && used < 1400, "unexpected estimate {used}");

        // A streaming partial assistant adds its own estimate.
        let mut partial = AssistantMessage::empty(rpi_ai::Api::OpenaiCompletions, "p", "m", 3);
        let streamed = "streaming words ".repeat(50);
        partial.content = vec![Content::text(&streamed)];
        let streaming = context_tokens(&messages, Some(&partial));
        assert!(streaming > 1200 + 100, "unexpected streaming estimate {streaming}");

        // Aborted / error usage is ignored; the previous valid turn still anchors.
        let mut aborted = AssistantMessage::empty(rpi_ai::Api::OpenaiCompletions, "p", "m", 4);
        aborted.stop_reason = StopReason::Aborted;
        aborted.usage.total_tokens = 99_999;
        let mut with_aborted = messages.clone();
        with_aborted.push(AgentMessage::Assistant(Box::new(aborted)));
        assert!(context_tokens(&with_aborted, None) < 1500);

        // Without any usage report the transcript is estimated from text.
        let plain = vec![user("hello world"), assistant("done")];
        let estimate = context_tokens(&plain, None);
        assert!(estimate > 0 && estimate < 50, "unexpected estimate {estimate}");
    }

    #[test]
    fn context_tokens_only_counts_active_context_after_compaction() {
        let mut measured = AssistantMessage::empty(rpi_ai::Api::OpenaiCompletions, "p", "m", 2);
        measured.stop_reason = StopReason::Stop;
        measured.content = vec![Content::text("long old answer ".repeat(100))];
        measured.usage.total_tokens = 5000;
        let summary = crate::compact::compaction_summary_message(
            "## 目标\n短摘要",
            serde_json::json!({}),
            10,
        );
        let messages = vec![
            user("old question"),
            AgentMessage::Assistant(Box::new(measured)),
            summary,
            user("new question"),
        ];
        let used = context_tokens(&messages, None);
        assert!(
            used > 0 && used < 200,
            "old messages must not count toward active context: {used}"
        );
        assert!(!active_context_has_usage(&messages));
    }

    #[test]
    fn retained_reply_tokens_are_estimated_without_reusing_pre_compaction_usage() {
        let mut measured = AssistantMessage::empty(Api::OpenaiCompletions, "p", "m", 2);
        measured.stop_reason = StopReason::Stop;
        measured.content = vec![Content::text("retain this exact answer")];
        measured.usage.total_tokens = 30_000;
        let recent = [
            user("keep the question"),
            AgentMessage::Assistant(Box::new(measured)),
        ];
        let summary = crate::compact::compaction_summary_message(
            "older context",
            serde_json::json!({"retained_turns": ["full"]}),
            3,
        );
        let expected = recent.iter().map(estimate_message_tokens).sum::<u64>()
            + estimate_message_tokens(&summary)
            + 1_000;
        let mut messages = Vec::from(recent);
        messages.push(summary);
        assert!(!active_context_has_usage(&messages));
        assert_eq!(
            context_tokens_with_overhead(&messages, None, 1_000),
            expected
        );

        let mut measured = AssistantMessage::empty(Api::OpenaiCompletions, "p", "m", 5);
        measured.stop_reason = StopReason::Stop;
        measured.usage.total_tokens = 1_500;
        messages.extend([
            user("follow up"),
            AgentMessage::Assistant(Box::new(measured)),
        ]);
        assert!(active_context_has_usage(&messages));
        assert_eq!(context_tokens_with_overhead(&messages, None, 1_000), 1_500);
    }

    #[test]
    fn fallback_context_estimate_is_cjk_aware_and_adds_static_overhead() {
        let cjk = vec![user("你好世界")];
        let base = context_tokens(&cjk, None);
        assert!(base >= 8, "Chinese characters should not be four-per-token: {base}");
        assert_eq!(context_tokens_with_overhead(&cjk, None, 1_000), base + 1_000);

        // A provider-reported anchor already includes system prompt and tools, so overhead is
        // not added again.
        let mut measured = AssistantMessage::empty(rpi_ai::Api::OpenaiCompletions, "p", "m", 2);
        measured.stop_reason = StopReason::Stop;
        measured.usage.total_tokens = 1200;
        let anchored = vec![user("你好"), AgentMessage::Assistant(Box::new(measured))];
        assert!(active_context_has_usage(&anchored));
        assert_eq!(context_tokens_with_overhead(&anchored, None, 1_000), 1200);
    }

    fn tool_call_assistant(ids: &[&str], text: Option<&str>, timestamp: i64) -> AgentMessage {
        let mut message = AssistantMessage::empty(Api::OpenaiCompletions, "p", "m", timestamp);
        message.stop_reason = StopReason::ToolUse;
        if let Some(text) = text {
            message.content.push(Content::text(text));
        }
        for id in ids {
            message.content.push(Content::ToolCall(ToolCall {
                kind: rpi_ai::types::ToolCallType,
                id: (*id).to_string(),
                name: "read".into(),
                arguments: serde_json::json!({"path": "a.rs"}),
                thought_signature: None,
                namespace: None,
                recorded: None,
            }));
        }
        AgentMessage::Assistant(Box::new(message))
    }

    fn tool_result_at(id: &str, timestamp: i64) -> AgentMessage {
        AgentMessage::ToolResult(Box::new(rpi_ai::types::ToolResultMessage {
            role: rpi_ai::types::ToolResultRole,
            tool_call_id: id.to_string(),
            tool_name: "read".into(),
            content: vec![Content::text("ok")],
            details: None,
            usage: None,
            added_tool_names: Vec::new(),
            is_error: false,
            timestamp,
        }))
    }

    fn tool_pairs_are_valid(messages: &[AgentMessage]) -> bool {
        let mut index = 0;
        while index < messages.len() {
            match &messages[index] {
                AgentMessage::ToolResult(_) => return false,
                AgentMessage::Assistant(assistant) if has_tool_calls(assistant) => {
                    let call_ids = assistant_tool_call_ids(assistant);
                    let mut end = index + 1;
                    while end < messages.len()
                        && matches!(messages[end], AgentMessage::ToolResult(_))
                    {
                        end += 1;
                    }
                    let result_ids: Vec<&str> = messages[index + 1..end]
                        .iter()
                        .filter_map(|message| match message {
                            AgentMessage::ToolResult(result) => {
                                Some(result.tool_call_id.as_str())
                            }
                            _ => None,
                        })
                        .collect();
                    if !results_match_calls(&call_ids, &result_ids) {
                        return false;
                    }
                    index = end;
                }
                _ => index += 1,
            }
        }
        true
    }

    #[test]
    fn repair_fixes_dangling_tool_calls_mid_history() {
        let mut session = Session::new(Path::new("E:/proj"));
        let mut error = AssistantMessage::empty(Api::OpenaiCompletions, "p", "m", 6);
        error.stop_reason = StopReason::Error;
        error.error_message = Some(
            r#"http error 400: {"code":11148,"msg":"tool calls and tool results do not match"}"#.into(),
        );
        session.messages = vec![
            user("start"),
            tool_call_assistant(&["call-ok"], Some("checking"), 2),
            tool_result_at("call-ok", 3),
            tool_call_assistant(&["call-a", "call-b"], Some("still working"), 4),
            user("continue"),
            AgentMessage::Assistant(Box::new(error)),
        ];

        assert!(repair_interrupted_session(&mut session));
        assert_eq!(session.messages.len(), 6);
        assert!(tool_pairs_are_valid(&session.messages));
        let repaired = match &session.messages[3] {
            AgentMessage::Assistant(assistant) => assistant,
            other => panic!("expected assistant, got {other:?}"),
        };
        assert_eq!(repaired.stop_reason, StopReason::Aborted);
        assert!(!has_tool_calls(repaired));
        let text = Content::text_only(&repaired.content, "\n");
        assert!(text.contains("still working"));
        assert!(text.contains(INTERRUPTED_TOOL_NOTICE));
        assert!(matches!(&session.messages[4], AgentMessage::User(_)));
        assert!(matches!(
            &session.messages[5],
            AgentMessage::Assistant(assistant)
                if assistant.stop_reason == StopReason::Aborted
                    && Content::text_only(&assistant.content, "\n")
                        .contains(INTERRUPTED_STALE_ERROR_NOTICE)
        ));
        assert!(!repair_interrupted_session(&mut session));
    }

    #[test]
    fn repair_drops_partial_results_and_closes_trailing_turns() {
        let mut partial = Session::new(Path::new("E:/proj"));
        partial.messages = vec![
            user("q1"),
            tool_call_assistant(&["call-a", "call-b"], None, 2),
            tool_result_at("call-a", 3),
            user("q2"),
        ];
        assert!(repair_interrupted_session(&mut partial));
        assert!(tool_pairs_are_valid(&partial.messages));
        assert!(partial
            .messages
            .iter()
            .all(|message| !matches!(message, AgentMessage::ToolResult(_))));
        assert_eq!(partial.messages.len(), 4);
        assert!(matches!(
            &partial.messages[1],
            AgentMessage::Assistant(assistant)
                if assistant.stop_reason == StopReason::Aborted
                    && Content::text_only(&assistant.content, "\n")
                        .contains(INTERRUPTED_TOOL_NOTICE)
        ));
        assert!(matches!(
            partial.messages.last(),
            Some(AgentMessage::Assistant(assistant))
                if assistant.stop_reason == StopReason::Aborted
                    && Content::text_only(&assistant.content, "\n")
                        .contains(INTERRUPTED_NO_REPLY_NOTICE)
        ));
        assert!(!repair_interrupted_session(&mut partial));

        // A prompt whose assistant reply was never persisted gets a synthetic aborted reply.
        let mut no_reply = Session::new(Path::new("E:/proj"));
        no_reply.messages = vec![user("only question")];
        assert!(repair_interrupted_session(&mut no_reply));
        assert_eq!(no_reply.messages.len(), 2);
        assert!(matches!(
            no_reply.messages.last(),
            Some(AgentMessage::Assistant(assistant))
                if assistant.stop_reason == StopReason::Aborted
                    && Content::text_only(&assistant.content, "\n")
                        .contains(INTERRUPTED_NO_REPLY_NOTICE)
        ));
        assert!(!repair_interrupted_session(&mut no_reply));

        // Complete tool results at the end keep their pair and get a final aborted reply.
        let mut trailing_tools = Session::new(Path::new("E:/proj"));
        trailing_tools.messages = vec![
            user("q"),
            tool_call_assistant(&["call-1"], None, 2),
            tool_result_at("call-1", 3),
        ];
        assert!(repair_interrupted_session(&mut trailing_tools));
        assert_eq!(trailing_tools.messages.len(), 4);
        assert!(tool_pairs_are_valid(&trailing_tools.messages));
        let last = match trailing_tools.messages.last() {
            Some(AgentMessage::Assistant(assistant)) => assistant,
            other => panic!("expected assistant, got {other:?}"),
        };
        assert!(Content::text_only(&last.content, "\n").contains(INTERRUPTED_TOOL_RESULT_NOTICE));
        assert_eq!(last.timestamp, 3);
        assert!(!repair_interrupted_session(&mut trailing_tools));
    }

    #[test]
    fn repair_converts_stale_tool_mismatch_error_without_dangling_calls() {
        let mut error = AssistantMessage::empty(Api::OpenaiCompletions, "p", "m", 4);
        error.stop_reason = StopReason::Error;
        error.error_message =
            Some("http error 400: tool calls and tool results do not match".into());
        let mut session = Session::new(Path::new("E:/proj"));
        session.messages = vec![
            user("q1"),
            assistant("a1"),
            user("retry"),
            AgentMessage::Assistant(Box::new(error)),
        ];
        assert!(repair_interrupted_session(&mut session));
        assert!(matches!(
            session.messages.last(),
            Some(AgentMessage::Assistant(assistant))
                if assistant.stop_reason == StopReason::Aborted
                    && Content::text_only(&assistant.content, "\n")
                        .contains(INTERRUPTED_STALE_ERROR_NOTICE)
        ));
        assert!(!repair_interrupted_session(&mut session));
    }

    #[test]
    fn repair_removes_orphan_tool_results() {
        let mut session = Session::new(Path::new("E:/proj"));
        session.messages = vec![
            user("q"),
            tool_result_at("orphan", 2),
            assistant("answer"),
        ];
        assert!(repair_interrupted_session(&mut session));
        assert_eq!(session.messages.len(), 2);
        assert!(matches!(&session.messages[1], AgentMessage::Assistant(_)));
        assert!(!repair_interrupted_session(&mut session));
    }

    #[test]
    fn store_recovers_interrupted_sessions_and_leaves_healthy_ones_alone() {
        let dir = std::env::temp_dir().join(format!(
            "1z-sessions-recover-test-{}",
            crate::util::new_id("t")
        ));
        let store = SessionStore::at(&dir);
        let mut broken = Session::new(Path::new("E:/proj"));
        broken.messages = vec![user("q"), tool_call_assistant(&["call-x"], None, 2)];
        store.save(&mut broken).unwrap();
        let mut healthy = Session::new(Path::new("E:/proj"));
        healthy.messages = vec![user("q"), assistant("done")];
        store.save(&mut healthy).unwrap();
        let healthy_updated = store.load(&healthy.id).unwrap().updated_at;

        assert_eq!(store.recover_interrupted(), 1);
        let loaded = store.load(&broken.id).unwrap();
        assert_eq!(loaded.messages.len(), 2);
        assert!(tool_pairs_are_valid(&loaded.messages));
        assert!(matches!(
            loaded.messages.last(),
            Some(AgentMessage::Assistant(assistant))
                if assistant.stop_reason == StopReason::Aborted
        ));
        let loaded_healthy = store.load(&healthy.id).unwrap();
        assert_eq!(loaded_healthy.messages.len(), 2);
        assert_eq!(loaded_healthy.updated_at, healthy_updated);
        assert_eq!(store.recover_interrupted(), 0);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn store_incremental_append_and_meta_updates() {
        let dir = std::env::temp_dir().join(format!(
            "1z-sessions-incremental-test-{}",
            crate::util::new_id("t")
        ));
        let store = SessionStore::at(&dir);
        let mut session = Session::new(Path::new("E:/proj"));
        session.ensure_title("Incremental");
        store.save_meta(&mut session).unwrap();
        store.append_message(&mut session, user("one")).unwrap();
        store.append_message(&mut session, assistant("two")).unwrap();
        session.trace.recorded = true;
        session.trace.model_ms = 123;
        store.save_meta(&mut session).unwrap();

        let loaded = store.load(&session.id).unwrap();
        assert_eq!(loaded.messages.len(), 2);
        assert_eq!(loaded.trace.model_ms, 123);
        let list = store.list();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].message_count, 2);
        store.delete(&session.id).unwrap();
        assert!(store.list().is_empty());
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn store_shares_payloads_on_fork_and_cleans_orphans_on_delete() {
        let dir = std::env::temp_dir().join(format!(
            "1z-sessions-fork-test-{}",
            crate::util::new_id("t")
        ));
        let store = SessionStore::at(&dir);
        let payload_count = |store: &SessionStore| -> i64 {
            store
                .lock()
                .query_row("SELECT COUNT(*) FROM message_payloads", [], |row| row.get(0))
                .unwrap()
        };
        let mut session = Session::new(Path::new("E:/proj"));
        session.ensure_title("First question");
        session.messages.push(user("First question"));
        session.messages.push(assistant("First answer"));
        session.messages.push(user("Second question"));
        session.messages.push(assistant("Second answer"));
        store.save(&mut session).unwrap();
        assert_eq!(payload_count(&store), 4);

        let (mut forked, prompt) = store.fork_before_user(&session.id, 2).unwrap();
        assert_eq!(prompt, "Second question");
        assert_eq!(forked.messages.len(), 2);
        assert_eq!(forked.parent_id.as_deref(), Some(session.id.as_str()));
        assert_eq!(payload_count(&store), 4, "forking must reuse payload rows");

        let replied = store.fork_at_assistant(&session.id, 3).unwrap();
        assert_eq!(replied.messages.len(), 4);
        assert_eq!(payload_count(&store), 4);
        assert!(store.fork_before_user(&session.id, 1).is_err());
        assert!(store.fork_at_assistant(&session.id, 2).is_err());

        store
            .append_message(&mut forked, user("Fork follow-up"))
            .unwrap();
        assert_eq!(forked.messages.len(), 3);
        assert_eq!(payload_count(&store), 5);
        assert_eq!(store.load(&session.id).unwrap().messages.len(), 4);

        // Deleting the source keeps shared payloads alive for the surviving forks.
        store.delete(&session.id).unwrap();
        assert!(!store.list().iter().any(|item| item.id == session.id));
        assert_eq!(payload_count(&store), 5);
        let kept = store.load(&forked.id).unwrap();
        assert_eq!(kept.messages.len(), 3);

        // Deleting the other fork keeps only the payloads the remaining fork still references.
        store.delete(&replied.id).unwrap();
        assert_eq!(payload_count(&store), 3);

        // Deleting the remaining session removes every orphaned payload.
        store.delete(&forked.id).unwrap();
        assert!(store.list().is_empty());
        assert_eq!(payload_count(&store), 0);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn store_persists_todos_upgrades_old_schema_and_syncs_fork_rewind() {
        use crate::todo::{TodoItem, TodoStatus};

        let dir = std::env::temp_dir().join(format!(
            "1z-sessions-todos-test-{}",
            crate::util::new_id("t")
        ));
        fs::create_dir_all(&dir).unwrap();
        let db = dir.join("sessions.db");
        // Seed an older schema without the `todos` column to confirm upgrade path.
        {
            let conn = Connection::open(&db).unwrap();
            conn.execute_batch(
                "CREATE TABLE sessions (
                    id TEXT PRIMARY KEY,
                    title TEXT NOT NULL,
                    workspace TEXT NOT NULL,
                    created_at INTEGER NOT NULL,
                    updated_at INTEGER NOT NULL,
                    model TEXT,
                    parent_id TEXT,
                    disabled_mcps TEXT NOT NULL DEFAULT '[]',
                    disabled_skills TEXT NOT NULL DEFAULT '[]',
                    goal TEXT,
                    model_config TEXT NOT NULL DEFAULT '{}',
                    tags TEXT NOT NULL DEFAULT '[]',
                    mode TEXT NOT NULL DEFAULT 'collab',
                    mode_state TEXT NOT NULL DEFAULT '{}',
                    trace TEXT NOT NULL DEFAULT '{}',
                    message_count INTEGER NOT NULL DEFAULT 0
                );
                INSERT INTO sessions (id, title, workspace, created_at, updated_at)
                VALUES ('legacy', 'Old', 'E:/proj', 1, 1);",
            )
            .unwrap();
        }
        let store = SessionStore::open(db);
        let legacy = store.load("legacy").expect("legacy session upgraded");
        assert!(legacy.todos.is_empty());

        let todo_call = |id: &str, args: serde_json::Value, ts: i64| {
            let mut assistant = AssistantMessage::empty(Api::OpenaiCompletions, "p", "m", ts);
            assistant.stop_reason = StopReason::ToolUse;
            assistant.content = vec![Content::ToolCall(ToolCall {
                kind: rpi_ai::types::ToolCallType,
                id: id.into(),
                name: crate::tools::TODO_WRITE_TOOL.into(),
                arguments: args,
                thought_signature: None,
                namespace: None,
                recorded: None,
            })];
            let result = rpi_ai::types::ToolResultMessage {
                role: rpi_ai::types::ToolResultRole,
                tool_call_id: id.into(),
                tool_name: crate::tools::TODO_WRITE_TOOL.into(),
                content: vec![Content::text("Todos updated.")],
                details: None,
                usage: None,
                added_tool_names: Vec::new(),
                is_error: false,
                timestamp: ts + 1,
            };
            (
                AgentMessage::Assistant(Box::new(assistant)),
                AgentMessage::ToolResult(Box::new(result)),
            )
        };

        let mut session = Session::new(Path::new("E:/proj"));
        let (a1, r1) = todo_call(
            "c1",
            serde_json::json!({
                "todos": [
                    { "id": "1", "content": "Step one", "status": "in_progress", "activeForm": "Doing step one" },
                    { "id": "2", "content": "Step two", "status": "pending" }
                ]
            }),
            10,
        );
        let (a2, r2) = todo_call(
            "c2",
            serde_json::json!({
                "todos": [
                    { "id": "1", "content": "Step one", "status": "completed" },
                    { "id": "2", "content": "Step two", "status": "completed" }
                ]
            }),
            20,
        );
        session.messages = vec![
            user("Start"),
            a1,
            r1,
            assistant("Halfway"),
            user("Finish"),
            a2,
            r2,
            assistant("Done"),
        ];
        session.todos = vec![
            TodoItem {
                id: "1".into(),
                content: "Step one".into(),
                status: TodoStatus::Completed,
                active_form: None,
            },
            TodoItem {
                id: "2".into(),
                content: "Step two".into(),
                status: TodoStatus::Completed,
                active_form: None,
            },
        ];
        store.save(&mut session).unwrap();
        let loaded = store.load(&session.id).unwrap();
        assert_eq!(loaded.todos, session.todos);

        // Forking before turn 2 recovers the turn-1 todo snapshot, not the final state.
        let (forked, _) = store.fork_before_user(&session.id, 4).unwrap();
        assert_eq!(forked.todos.len(), 2);
        assert_eq!(forked.todos[0].status, TodoStatus::InProgress);
        assert_eq!(forked.todos[0].active_form.as_deref(), Some("Doing step one"));
        assert_eq!(forked.todos[1].status, TodoStatus::Pending);

        // Rewinding to before turn 2 also restores the earlier todo snapshot.
        let mut rewound = store.load(&session.id).unwrap();
        store.rewind_session(&mut rewound, 4).unwrap();
        assert_eq!(rewound.todos[0].status, TodoStatus::InProgress);
        assert_eq!(rewound.todos[1].status, TodoStatus::Pending);

        // Rewinding to 0 clears todos completely.
        store.rewind_session(&mut rewound, 0).unwrap();
        assert!(rewound.todos.is_empty());

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn prune_stale_untagged_removes_only_old_untagged_sessions() {
        let dir = std::env::temp_dir().join(crate::util::new_id("1z-prune-stale-untagged"));
        let workspace = dir.join("ws");
        fs::create_dir_all(&workspace).unwrap();
        let store = SessionStore::at(&dir);

        let now = 2_000_000_000_000_i64;
        let day_ms = 24 * 60 * 60 * 1000_i64;

        let mut old_untagged = Session::new(&workspace);
        old_untagged.title = "Old untagged".into();
        store.save(&mut old_untagged).unwrap();

        let mut old_tagged = Session::new(&workspace);
        old_tagged.title = "Old tagged".into();
        old_tagged.tags = vec!["red".into()];
        store.save(&mut old_tagged).unwrap();

        let mut boundary_untagged = Session::new(&workspace);
        boundary_untagged.title = "Exact 30d untagged".into();
        store.save(&mut boundary_untagged).unwrap();

        let mut recent_untagged = Session::new(&workspace);
        recent_untagged.title = "Recent untagged".into();
        store.save(&mut recent_untagged).unwrap();

        // Create a per-session scratch directory for the stale untagged session.
        let tmp_dir = workspace.join(crate::prompt::session_tmp_dir(&old_untagged.id));
        fs::create_dir_all(&tmp_dir).unwrap();
        fs::write(tmp_dir.join("note.txt"), "scratch").unwrap();

        {
            let conn = store.lock();
            conn.execute(
                "UPDATE sessions SET updated_at = ?1 WHERE id = ?2",
                params![now - 31 * day_ms, old_untagged.id],
            )
            .unwrap();
            conn.execute(
                "UPDATE sessions SET updated_at = ?1 WHERE id = ?2",
                params![now - 45 * day_ms, old_tagged.id],
            )
            .unwrap();
            conn.execute(
                "UPDATE sessions SET updated_at = ?1 WHERE id = ?2",
                params![now - STALE_UNTAGGED_SESSION_MAX_AGE_MS, boundary_untagged.id],
            )
            .unwrap();
            conn.execute(
                "UPDATE sessions SET updated_at = ?1 WHERE id = ?2",
                params![now - 5 * day_ms, recent_untagged.id],
            )
            .unwrap();
        }

        let deleted = store.prune_stale_untagged(now, STALE_UNTAGGED_SESSION_MAX_AGE_MS);
        assert_eq!(deleted, 1);
        assert!(store.load(&old_untagged.id).is_none());
        assert!(!tmp_dir.exists());
        assert!(store.load(&old_tagged.id).is_some());
        assert!(store.load(&boundary_untagged.id).is_some());
        assert!(store.load(&recent_untagged.id).is_some());

        let _ = fs::remove_dir_all(dir);
    }
}
