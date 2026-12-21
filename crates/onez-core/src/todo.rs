//! Structured session task list managed by the `todo_write` tool and rendered in the Overview
//! panel (Claude Code `TodoWrite` semantics: full-list replacement with live progress updates).

use std::collections::HashSet;

use rpi_agent::message::AgentMessage;
use rpi_ai::types::Content;
use serde::{Deserialize, Serialize};

/// Hard upper bound on items accepted in a single `todo_write` call.
pub const MAX_TODO_ITEMS: usize = 100;

/// Lifecycle state of one todo item.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TodoStatus {
    #[default]
    Pending,
    InProgress,
    Completed,
    Cancelled,
}

impl TodoStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            TodoStatus::Pending => "pending",
            TodoStatus::InProgress => "in_progress",
            TodoStatus::Completed => "completed",
            TodoStatus::Cancelled => "cancelled",
        }
    }

    pub fn checkbox(self) -> &'static str {
        match self {
            TodoStatus::Pending => "[ ]",
            TodoStatus::InProgress => "[~]",
            TodoStatus::Completed => "[x]",
            TodoStatus::Cancelled => "[-]",
        }
    }
}

/// One step in a session's todo list.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TodoItem {
    #[serde(default)]
    pub id: String,
    pub content: String,
    #[serde(default)]
    pub status: TodoStatus,
    /// Optional present-continuous wording shown while `status == TodoStatus::InProgress`.
    #[serde(
        default,
        rename = "activeForm",
        alias = "active_form",
        skip_serializing_if = "Option::is_none"
    )]
    pub active_form: Option<String>,
}

impl TodoItem {
    /// Text to present in progress UIs: prefers `active_form` while in progress.
    pub fn display_text(&self) -> &str {
        if self.status == TodoStatus::InProgress {
            if let Some(active) = self.active_form.as_deref() {
                let trimmed = active.trim();
                if !trimmed.is_empty() {
                    return trimmed;
                }
            }
        }
        self.content.as_str()
    }
}

/// Counts derived from a todo list.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TodoSummary {
    pub total: usize,
    /// Items excluding `Cancelled` (the denominator of completion progress).
    pub active_total: usize,
    pub completed: usize,
    pub in_progress: usize,
    pub pending: usize,
    pub cancelled: usize,
}

impl TodoSummary {
    pub fn is_all_done(self) -> bool {
        self.active_total > 0 && self.completed == self.active_total
    }
}

/// Computes status counts for `todos`.
pub fn summarize_todos(todos: &[TodoItem]) -> TodoSummary {
    let mut summary = TodoSummary {
        total: todos.len(),
        ..TodoSummary::default()
    };
    for item in todos {
        match item.status {
            TodoStatus::Pending => summary.pending += 1,
            TodoStatus::InProgress => summary.in_progress += 1,
            TodoStatus::Completed => summary.completed += 1,
            TodoStatus::Cancelled => summary.cancelled += 1,
        }
    }
    summary.active_total = summary.total.saturating_sub(summary.cancelled);
    summary
}

#[derive(Debug, Deserialize)]
struct RawTodoInput {
    todos: Vec<RawTodoItem>,
}

#[derive(Debug, Deserialize)]
struct RawTodoItem {
    #[serde(default)]
    id: Option<String>,
    content: String,
    status: TodoStatus,
    #[serde(default, rename = "activeForm", alias = "active_form")]
    active_form: Option<String>,
}

/// Parses and normalizes the JSON arguments of a `todo_write` call.
pub fn parse_todo_args(args: &serde_json::Value) -> Result<Vec<TodoItem>, String> {
    let raw: RawTodoInput =
        serde_json::from_value(args.clone()).map_err(|err| format!("todo_write input invalid: {err}"))?;
    if raw.todos.len() > MAX_TODO_ITEMS {
        return Err(format!(
            "todo_write accepts at most {MAX_TODO_ITEMS} items (got {})",
            raw.todos.len()
        ));
    }
    let mut seen_ids: HashSet<String> = HashSet::with_capacity(raw.todos.len());
    let mut next_auto_id = 1usize;
    let mut items = Vec::with_capacity(raw.todos.len());
    for (index, entry) in raw.todos.into_iter().enumerate() {
        let content = entry.content.trim().to_string();
        if content.is_empty() {
            return Err(format!(
                "todo_write item {} has empty `content`",
                index + 1
            ));
        }
        let active_form = entry
            .active_form
            .map(|text| text.trim().to_string())
            .filter(|text| !text.is_empty());
        let base_id = entry
            .id
            .map(|id| id.trim().to_string())
            .filter(|id| !id.is_empty())
            .unwrap_or_else(|| {
                while seen_ids.contains(&next_auto_id.to_string()) {
                    next_auto_id += 1;
                }
                let id = next_auto_id.to_string();
                next_auto_id += 1;
                id
            });
        let id = if seen_ids.insert(base_id.clone()) {
            base_id
        } else {
            let mut suffix = 2usize;
            loop {
                let candidate = format!("{base_id}-{suffix}");
                if seen_ids.insert(candidate.clone()) {
                    break candidate;
                }
                suffix += 1;
            }
        };
        items.push(TodoItem {
            id,
            content,
            status: entry.status,
            active_form,
        });
    }
    Ok(items)
}

/// Formats the model-facing (and expandable tool-output) confirmation text for `todo_write`.
pub fn format_todo_result(todos: &[TodoItem]) -> String {
    if todos.is_empty() {
        return "Todos cleared.".to_string();
    }
    let summary = summarize_todos(todos);
    let mut counts = vec![
        format!("{}/{} completed", summary.completed, summary.active_total),
        format!("{} in progress", summary.in_progress),
        format!("{} pending", summary.pending),
    ];
    if summary.cancelled > 0 {
        counts.push(format!("{} cancelled", summary.cancelled));
    }
    let mut lines = Vec::with_capacity(todos.len() + 2);
    lines.push(format!("Todos updated ({}).", counts.join(", ")));
    for item in todos {
        lines.push(format!(
            "{} {}. {}",
            item.status.checkbox(),
            item.id,
            item.display_text()
        ));
    }
    if summary.in_progress > 1 {
        lines.push(
            "Note: multiple items are marked in_progress; prefer keeping one active task at a time unless running steps in parallel."
                .to_string(),
        );
    }
    lines.join("\n")
}

/// Compact Chinese one-line progress summary for the desktop tool row and CLI output.
pub fn format_todo_summary_zh(todos: &[TodoItem]) -> String {
    if todos.is_empty() {
        return "已清空任务清单".to_string();
    }
    let summary = summarize_todos(todos);
    let current = todos
        .iter()
        .find(|item| item.status == TodoStatus::InProgress)
        .map(TodoItem::display_text);
    if summary.active_total == 0 {
        return format!("已取消 {} 项任务", summary.cancelled);
    }
    if summary.is_all_done() {
        return format!("全部完成（{}/{}）", summary.completed, summary.active_total);
    }
    match current {
        Some(active) => format!(
            "{}/{} 已完成 · 正在：{}",
            summary.completed, summary.active_total, active
        ),
        None => format!("{}/{} 已完成", summary.completed, summary.active_total),
    }
}

/// True when `messages` contain any `todo_write` tool call.
pub fn messages_contain_todo_write(messages: &[AgentMessage]) -> bool {
    messages.iter().any(|message| {
        let AgentMessage::Assistant(assistant) = message else {
            return false;
        };
        assistant.content.iter().any(|block| {
            matches!(block, Content::ToolCall(call) if call.name == crate::tools::TODO_WRITE_TOOL)
        })
    })
}

/// Recovers the latest successful `todo_write` state from a transcript slice (used when forking
/// or rewinding a session to an earlier message).
pub fn todos_from_messages(messages: &[AgentMessage]) -> Option<Vec<TodoItem>> {
    for (index, message) in messages.iter().enumerate().rev() {
        let AgentMessage::Assistant(assistant) = message else {
            continue;
        };
        for block in assistant.content.iter().rev() {
            let Content::ToolCall(call) = block else {
                continue;
            };
            if call.name != crate::tools::TODO_WRITE_TOOL {
                continue;
            }
            let result = messages.get(index + 1..).and_then(|tail| {
                tail.iter().find_map(|entry| match entry {
                    AgentMessage::ToolResult(result) if result.tool_call_id == call.id => {
                        Some(result.as_ref())
                    }
                    _ => None,
                })
            });
            if result.is_none_or(|res| res.is_error) {
                continue;
            }
            if let Ok(todos) = parse_todo_args(&call.arguments) {
                return Some(todos);
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use rpi_ai::types::{
        Api, AssistantMessage, StopReason, ToolCall, ToolCallType, ToolResultMessage,
        ToolResultRole,
    };

    #[test]
    fn parse_normalizes_ids_active_form_and_counts() {
        let parsed = parse_todo_args(&serde_json::json!({
            "todos": [
                { "content": "  Read codebase  ", "status": "completed" },
                { "id": "2", "content": "Wire todo tool", "status": "in_progress", "activeForm": "  Wiring todo tool " },
                { "id": "2", "content": "Render overview", "status": "pending", "active_form": "   " },
                { "content": "Drop obsolete task", "status": "cancelled" }
            ]
        }))
        .unwrap();
        assert_eq!(parsed.len(), 4);
        assert_eq!(parsed[0].id, "1");
        assert_eq!(parsed[0].content, "Read codebase");
        assert_eq!(parsed[1].id, "2");
        assert_eq!(parsed[1].display_text(), "Wiring todo tool");
        assert_eq!(parsed[2].id, "2-2");
        assert_eq!(parsed[2].active_form, None);
        assert_eq!(parsed[2].display_text(), "Render overview");

        let summary = summarize_todos(&parsed);
        assert_eq!(summary.total, 4);
        assert_eq!(summary.active_total, 3);
        assert_eq!(summary.completed, 1);
        assert_eq!(summary.in_progress, 1);
        assert_eq!(summary.pending, 1);
        assert_eq!(summary.cancelled, 1);
        assert!(!summary.is_all_done());
        assert_eq!(
            format_todo_summary_zh(&parsed),
            "1/3 已完成 · 正在：Wiring todo tool"
        );
    }

    #[test]
    fn parse_ignores_unknown_extra_fields_and_rejects_empty_content() {
        let ok = parse_todo_args(&serde_json::json!({
            "todos": [
                { "id": "a", "content": "Ship it", "status": "pending", "priority": "high" }
            ]
        }))
        .unwrap();
        assert_eq!(ok[0].id, "a");

        let err = parse_todo_args(&serde_json::json!({
            "todos": [
                { "content": "   ", "status": "pending" }
            ]
        }))
        .unwrap_err();
        assert!(err.contains("empty `content`"));
    }

    #[test]
    fn format_result_handles_empty_and_multiple_in_progress() {
        assert_eq!(format_todo_result(&[]), "Todos cleared.");
        assert_eq!(format_todo_summary_zh(&[]), "已清空任务清单");

        let items = vec![
            TodoItem {
                id: "1".into(),
                content: "A".into(),
                status: TodoStatus::InProgress,
                active_form: Some("Doing A".into()),
            },
            TodoItem {
                id: "2".into(),
                content: "B".into(),
                status: TodoStatus::InProgress,
                active_form: None,
            },
        ];
        let text = format_todo_result(&items);
        assert!(text.contains("0/2 completed, 2 in progress, 0 pending"));
        assert!(text.contains("[~] 1. Doing A"));
        assert!(text.contains("multiple items are marked in_progress"));
    }

    #[test]
    fn todos_from_messages_picks_latest_successful_call() {
        let mut assistant_ok = AssistantMessage::empty(Api::OpenaiCompletions, "p", "m", 1);
        assistant_ok.stop_reason = StopReason::ToolUse;
        assistant_ok.content = vec![Content::ToolCall(ToolCall {
            kind: ToolCallType,
            id: "call-1".into(),
            name: crate::tools::TODO_WRITE_TOOL.into(),
            arguments: serde_json::json!({
                "todos": [{ "id": "1", "content": "First step", "status": "completed" }]
            }),
            thought_signature: None,
            namespace: None,
            recorded: None,
        })];
        let result_ok = ToolResultMessage {
            role: ToolResultRole,
            tool_call_id: "call-1".into(),
            tool_name: crate::tools::TODO_WRITE_TOOL.into(),
            content: vec![Content::text("ok")],
            details: None,
            usage: None,
            added_tool_names: Vec::new(),
            is_error: false,
            timestamp: 2,
        };

        let mut assistant_err = AssistantMessage::empty(Api::OpenaiCompletions, "p", "m", 3);
        assistant_err.stop_reason = StopReason::ToolUse;
        assistant_err.content = vec![Content::ToolCall(ToolCall {
            kind: ToolCallType,
            id: "call-2".into(),
            name: crate::tools::TODO_WRITE_TOOL.into(),
            arguments: serde_json::json!({
                "todos": [{ "id": "1", "content": "Failed update", "status": "pending" }]
            }),
            thought_signature: None,
            namespace: None,
            recorded: None,
        })];
        let result_err = ToolResultMessage {
            role: ToolResultRole,
            tool_call_id: "call-2".into(),
            tool_name: crate::tools::TODO_WRITE_TOOL.into(),
            content: vec![Content::text("boom")],
            details: None,
            usage: None,
            added_tool_names: Vec::new(),
            is_error: true,
            timestamp: 4,
        };

        let messages = vec![
            AgentMessage::Assistant(Box::new(assistant_ok)),
            AgentMessage::ToolResult(Box::new(result_ok)),
            AgentMessage::Assistant(Box::new(assistant_err)),
            AgentMessage::ToolResult(Box::new(result_err)),
        ];
        let recovered = todos_from_messages(&messages).expect("recovered todos");
        assert_eq!(recovered.len(), 1);
        assert_eq!(recovered[0].content, "First step");
        assert_eq!(recovered[0].status, TodoStatus::Completed);
    }
}
