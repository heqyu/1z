//! `todo_write` 工具：维护当前会话的结构化任务列表，实时显示在右侧概览面板。

use std::sync::Arc;

use async_trait::async_trait;
use rpi_ai::types::{Schema, Tool};
use tokio_util::sync::CancellationToken;

use crate::engine::{AgentError, AgentTool, AgentToolResult, TextContentOrImage, ToolResultPartial};

/// 会话任务列表工具的名称。
pub const TODO_WRITE_TOOL: &str = "todo_write";

/// `todo_write` 工具：维护当前会话的结构化任务列表。
pub struct TodoWriteTool {
    schema: Tool,
    on_update: Arc<dyn Fn(Vec<crate::todo::TodoItem>) + Send + Sync>,
}

impl TodoWriteTool {
    pub fn new(on_update: impl Fn(Vec<crate::todo::TodoItem>) + Send + Sync + 'static) -> Self {
        TodoWriteTool {
            schema: Tool {
                name: TODO_WRITE_TOOL.to_string(),
                description: "Create and update the structured task list for the current coding \
session. Live task progress is shown to the user in the right-hand Overview panel. Use this tool \
for multi-step or non-trivial tasks (roughly 3+ steps, or multiple distinct requirements); skip \
it for simple single-step answers or quick lookups. Always send the complete updated list (this \
replaces the previous list; send an empty array to clear it). Mark an item `in_progress` before \
starting it, keep ideally one item `in_progress` at a time when working sequentially, and mark \
it `completed` immediately after finishing and verifying it. Provide `activeForm` for the \
present-continuous wording shown while an item is `in_progress`."
                    .to_string(),
                parameters: Schema::new(serde_json::json!({
                    "type": "object",
                    "properties": {
                        "todos": {
                            "type": "array",
                            "description": "The complete updated todo list for this session. Pass [] to clear.",
                            "items": {
                                "type": "object",
                                "properties": {
                                    "id": {
                                        "type": "string",
                                        "description": "Optional short unique id; auto-assigned when omitted."
                                    },
                                    "content": {
                                        "type": "string",
                                        "description": "Concise, actionable task description (imperative form)."
                                    },
                                    "status": {
                                        "type": "string",
                                        "enum": ["pending", "in_progress", "completed", "cancelled"],
                                        "description": "Current status of the task."
                                    },
                                    "activeForm": {
                                        "type": "string",
                                        "description": "Optional present-continuous wording shown while status is in_progress."
                                    }
                                },
                                "required": ["content", "status"]
                            }
                        }
                    },
                    "required": ["todos"],
                    "additionalProperties": false
                })),
                constrained_sampling: None,
            },
            on_update: Arc::new(on_update),
        }
    }
}

#[async_trait]
impl AgentTool for TodoWriteTool {
    fn schema(&self) -> &Tool {
        &self.schema
    }

    fn label(&self) -> &str {
        TODO_WRITE_TOOL
    }

    async fn execute(
        &self,
        _tool_call_id: &str,
        params: serde_json::Value,
        _signal: CancellationToken,
        _on_update: Arc<dyn Fn(ToolResultPartial) + Send + Sync>,
    ) -> Result<AgentToolResult, AgentError> {
        let todos = crate::todo::parse_todo_args(&params).map_err(AgentError::Validation)?;
        let summary = crate::todo::summarize_todos(&todos);
        let text = crate::todo::format_todo_result(&todos);
        (self.on_update)(todos);
        let details = serde_json::json!({
            "total": summary.total,
            "active_total": summary.active_total,
            "completed": summary.completed,
            "in_progress": summary.in_progress,
            "pending": summary.pending,
            "cancelled": summary.cancelled,
        });
        Ok(AgentToolResult {
            content: vec![TextContentOrImage::text(text)],
            details,
            ..Default::default()
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn result_text(result: &AgentToolResult) -> String {
        result
            .content
            .iter()
            .filter_map(|block| match block {
                TextContentOrImage::Text(text) => Some(text.text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[tokio::test]
    async fn updates_callback_and_rejects_invalid_items() {
        let captured = Arc::new(std::sync::Mutex::new(Vec::<crate::todo::TodoItem>::new()));
        let sink = captured.clone();
        let tool = TodoWriteTool::new(move |todos| {
            *sink.lock().unwrap() = todos;
        });
        let noop: Arc<dyn Fn(ToolResultPartial) + Send + Sync> = Arc::new(|_| {});

        let result = tool
            .execute(
                "t1",
                serde_json::json!({
                    "todos": [
                        { "content": "Inspect code", "status": "completed" },
                        { "content": "Implement tool", "status": "in_progress", "activeForm": "Implementing tool" },
                        { "content": "Run tests", "status": "pending" }
                    ]
                }),
                CancellationToken::new(),
                noop.clone(),
            )
            .await
            .unwrap();
        let text = result_text(&result);
        assert!(text.contains("1/3 completed, 1 in progress, 1 pending"));
        assert!(text.contains("[~] 2. Implementing tool"));
        assert_eq!(result.details["completed"], 1);
        assert_eq!(result.details["active_total"], 3);
        assert_eq!(captured.lock().unwrap().len(), 3);

        let cleared = tool
            .execute(
                "t2",
                serde_json::json!({ "todos": [] }),
                CancellationToken::new(),
                noop.clone(),
            )
            .await
            .unwrap();
        assert_eq!(result_text(&cleared), "Todos cleared.");
        assert!(captured.lock().unwrap().is_empty());

        let err = tool
            .execute(
                "t3",
                serde_json::json!({ "todos": [{ "content": "  ", "status": "pending" }] }),
                CancellationToken::new(),
                noop,
            )
            .await
            .unwrap_err();
        assert!(matches!(err, AgentError::Validation(_)));
    }
}
