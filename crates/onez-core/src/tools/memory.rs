//! `memory_read` / `memory_write` / `memory_delete` / `memory_list` 四个工具，
//! 读写项目级与用户级的长期记忆（`MEMORY.md` 索引 + 带 frontmatter 的主题文件）。

use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
use rpi_ai::types::{Schema, Tool};
use tokio_util::sync::CancellationToken;

use crate::engine::{AgentError, AgentTool, AgentToolResult, ToolResultPartial};
use crate::memory::{delete_memory, list_memory_files, read_memory, write_memory, MemoryScope};

/// 记忆工具名称。
pub const MEMORY_READ_TOOL: &str = "memory_read";
pub const MEMORY_WRITE_TOOL: &str = "memory_write";
pub const MEMORY_DELETE_TOOL: &str = "memory_delete";
pub const MEMORY_LIST_TOOL: &str = "memory_list";

struct MemoryBackend {
    user_dir: PathBuf,
    project_dir: PathBuf,
    on_change: Arc<dyn Fn() + Send + Sync>,
}

impl MemoryBackend {
    fn dir(&self, scope: MemoryScope) -> &std::path::Path {
        match scope {
            MemoryScope::User => &self.user_dir,
            MemoryScope::Project => &self.project_dir,
        }
    }

    fn scope(&self, params: &serde_json::Value) -> Result<MemoryScope, AgentError> {
        match params
            .get("scope")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
        {
            None | Some("") => Ok(MemoryScope::Project),
            Some(raw) => {
                MemoryScope::from_slug(raw).ok_or_else(|| {
                    AgentError::Validation(
                        "memory: `scope` must be \"user\" or \"project\"".to_string(),
                    )
                })
            }
        }
    }
}

fn memory_scope_schema() -> serde_json::Value {
    serde_json::json!({
        "type": "string",
        "enum": ["user", "project"],
        "description": "Optional scope: \"project\" (default, stored under <workspace>/.1z/memory) or \"user\" (stored under ~/.1z/memory)."
    })
}

fn memory_arg<'a>(params: &'a serde_json::Value, key: &str) -> Option<&'a str> {
    params
        .get(key)
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
}

/// `memory_read` 工具：读 `MEMORY.md` 索引或某个主题文件的完整内容。
pub struct MemoryReadTool {
    schema: Tool,
    backend: Arc<MemoryBackend>,
}

impl MemoryReadTool {
    fn new(backend: Arc<MemoryBackend>) -> Self {
        MemoryReadTool {
            schema: Tool {
                name: MEMORY_READ_TOOL.to_string(),
                description: "Read project or user memory: the MEMORY.md index when no `name` is \
given, or one memory topic file's full content with frontmatter. The system prompt shows the \
indexes; lines like `- [Title](file.md) — description` link to topic files, whose name is the \
file name without `.md`. `scope` defaults to \"project\"."
                    .to_string(),
                parameters: Schema::new(serde_json::json!({
                    "type": "object",
                    "properties": {
                        "name": {
                            "type": "string",
                            "description": "Memory file name without extension, e.g. feedback_use_semble_first. Omit to read the MEMORY.md index."
                        },
                        "scope": memory_scope_schema()
                    },
                    "additionalProperties": false
                })),
                constrained_sampling: None,
            },
            backend,
        }
    }
}

#[async_trait]
impl AgentTool for MemoryReadTool {
    fn schema(&self) -> &Tool {
        &self.schema
    }

    fn label(&self) -> &str {
        MEMORY_READ_TOOL
    }

    async fn execute(
        &self,
        _tool_call_id: &str,
        params: serde_json::Value,
        _signal: CancellationToken,
        _on_update: Arc<dyn Fn(ToolResultPartial) + Send + Sync>,
    ) -> Result<AgentToolResult, AgentError> {
        let scope = self.backend.scope(&params)?;
        let name = memory_arg(&params, "name");
        let (path, content) = read_memory(self.backend.dir(scope), name)
            .map_err(|err| AgentError::Tool(format!("{MEMORY_READ_TOOL} failed: {err}")))?;
        let body = if content.trim().is_empty() {
            "(empty)".to_string()
        } else {
            content.trim_end().to_string()
        };
        Ok(AgentToolResult::text(format!("{}\n\n{body}", path.display())))
    }
}

/// `memory_write` 工具：新建或更新一个主题文件并同步它的索引行。
pub struct MemoryWriteTool {
    schema: Tool,
    backend: Arc<MemoryBackend>,
}

impl MemoryWriteTool {
    fn new(backend: Arc<MemoryBackend>) -> Self {
        MemoryWriteTool {
            schema: Tool {
                name: MEMORY_WRITE_TOOL.to_string(),
                description: "Create or update one memory topic file (frontmatter \
name/description/type plus body) and keep its MEMORY.md index line in sync. Use it to remember \
durable preferences, facts or decisions, and to update or correct an existing topic file instead \
of creating near-duplicates; delete stale entries with memory_delete. Pass `indexLine` to control \
the index entry (defaults to `- [Title](file.md) — description` derived from frontmatter and the \
first body line). `scope` defaults to \"project\". Never store secrets, tokens or passwords."
                    .to_string(),
                parameters: Schema::new(serde_json::json!({
                    "type": "object",
                    "properties": {
                        "name": {
                            "type": "string",
                            "description": "Memory file name without extension; snake_case, e.g. feedback_use_semble_first."
                        },
                        "content": {
                            "type": "string",
                            "description": "Full file content. Include frontmatter (--- name / description / type ---) for metadata; a missing description falls back to the first body line."
                        },
                        "indexLine": {
                            "type": "string",
                            "description": "One-line index entry to upsert into MEMORY.md, e.g. \"- [Title](file.md) — short description\". Defaults to a line derived from frontmatter and the first body line."
                        },
                        "scope": memory_scope_schema()
                    },
                    "required": ["name", "content"],
                    "additionalProperties": false
                })),
                constrained_sampling: None,
            },
            backend,
        }
    }
}

#[async_trait]
impl AgentTool for MemoryWriteTool {
    fn schema(&self) -> &Tool {
        &self.schema
    }

    fn label(&self) -> &str {
        MEMORY_WRITE_TOOL
    }

    async fn execute(
        &self,
        _tool_call_id: &str,
        params: serde_json::Value,
        _signal: CancellationToken,
        _on_update: Arc<dyn Fn(ToolResultPartial) + Send + Sync>,
    ) -> Result<AgentToolResult, AgentError> {
        let scope = self.backend.scope(&params)?;
        let name = params
            .get("name")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("");
        let content = params
            .get("content")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("");
        let index_line = params
            .get("indexLine")
            .and_then(serde_json::Value::as_str);
        let outcome = write_memory(self.backend.dir(scope), name, content, index_line)
            .map_err(|err| AgentError::Tool(format!("{MEMORY_WRITE_TOOL} failed: {err}")))?;
        (self.backend.on_change)();
        Ok(AgentToolResult::text(format!(
            "{}\nindex updated: {}",
            outcome.path.display(),
            if outcome.index_updated { "yes" } else { "no" }
        )))
    }
}

/// `memory_delete` 工具：删除一个主题文件及其索引行。
pub struct MemoryDeleteTool {
    schema: Tool,
    backend: Arc<MemoryBackend>,
}

impl MemoryDeleteTool {
    fn new(backend: Arc<MemoryBackend>) -> Self {
        MemoryDeleteTool {
            schema: Tool {
                name: MEMORY_DELETE_TOOL.to_string(),
                description: "Delete one memory topic file and remove its line from the MEMORY.md \
index. Use it when the user asks to forget something or a stored note is obsolete. `scope` \
defaults to \"project\"."
                    .to_string(),
                parameters: Schema::new(serde_json::json!({
                    "type": "object",
                    "properties": {
                        "name": {
                            "type": "string",
                            "description": "Memory file name without extension."
                        },
                        "scope": memory_scope_schema()
                    },
                    "required": ["name"],
                    "additionalProperties": false
                })),
                constrained_sampling: None,
            },
            backend,
        }
    }
}

#[async_trait]
impl AgentTool for MemoryDeleteTool {
    fn schema(&self) -> &Tool {
        &self.schema
    }

    fn label(&self) -> &str {
        MEMORY_DELETE_TOOL
    }

    async fn execute(
        &self,
        _tool_call_id: &str,
        params: serde_json::Value,
        _signal: CancellationToken,
        _on_update: Arc<dyn Fn(ToolResultPartial) + Send + Sync>,
    ) -> Result<AgentToolResult, AgentError> {
        let scope = self.backend.scope(&params)?;
        let name = params
            .get("name")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("");
        let outcome = delete_memory(self.backend.dir(scope), name)
            .map_err(|err| AgentError::Tool(format!("{MEMORY_DELETE_TOOL} failed: {err}")))?;
        if outcome.deleted || outcome.index_updated {
            (self.backend.on_change)();
        }
        Ok(AgentToolResult::text(format!(
            "{}\nindex updated: {}",
            if outcome.deleted {
                "memory file deleted"
            } else {
                "memory file was already absent"
            },
            if outcome.index_updated { "yes" } else { "no" }
        )))
    }
}

/// `memory_list` 工具：列出主题文件及其 frontmatter 摘要。
pub struct MemoryListTool {
    schema: Tool,
    backend: Arc<MemoryBackend>,
}

impl MemoryListTool {
    fn new(backend: Arc<MemoryBackend>) -> Self {
        MemoryListTool {
            schema: Tool {
                name: MEMORY_LIST_TOOL.to_string(),
                description: "List project or user memory topic files with their frontmatter \
name, description, and type. `scope` defaults to \"project\"."
                    .to_string(),
                parameters: Schema::new(serde_json::json!({
                    "type": "object",
                    "properties": {
                        "scope": memory_scope_schema()
                    },
                    "additionalProperties": false
                })),
                constrained_sampling: None,
            },
            backend,
        }
    }
}

#[async_trait]
impl AgentTool for MemoryListTool {
    fn schema(&self) -> &Tool {
        &self.schema
    }

    fn label(&self) -> &str {
        MEMORY_LIST_TOOL
    }

    async fn execute(
        &self,
        _tool_call_id: &str,
        params: serde_json::Value,
        _signal: CancellationToken,
        _on_update: Arc<dyn Fn(ToolResultPartial) + Send + Sync>,
    ) -> Result<AgentToolResult, AgentError> {
        let scope = self.backend.scope(&params)?;
        let files = list_memory_files(self.backend.dir(scope))
            .map_err(|err| AgentError::Tool(format!("{MEMORY_LIST_TOOL} failed: {err}")))?;
        let text = if files.is_empty() {
            "No memory files yet.".to_string()
        } else {
            files
                .iter()
                .map(|file| {
                    let description = if file.description.is_empty() {
                        String::new()
                    } else {
                        format!(" — {}", file.description)
                    };
                    format!(
                        "- {} [{}] {}{}",
                        file.name,
                        file.kind.as_deref().unwrap_or("untyped"),
                        file.title,
                        description
                    )
                })
                .collect::<Vec<_>>()
                .join("\n")
        };
        Ok(AgentToolResult::text(text))
    }
}

/// 由用户级与项目级记忆目录构造四个记忆工具。
pub fn memory_tools(
    user_dir: PathBuf,
    project_dir: PathBuf,
    on_change: impl Fn() + Send + Sync + 'static,
) -> Vec<Arc<dyn AgentTool>> {
    let backend = Arc::new(MemoryBackend {
        user_dir,
        project_dir,
        on_change: Arc::new(on_change),
    });
    vec![
        Arc::new(MemoryReadTool::new(backend.clone())),
        Arc::new(MemoryWriteTool::new(backend.clone())),
        Arc::new(MemoryDeleteTool::new(backend.clone())),
        Arc::new(MemoryListTool::new(backend)),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::TextContentOrImage;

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
    async fn read_write_list_and_delete_with_synced_index() {
        let dir = std::env::temp_dir().join(format!("1z-memory-test-{}", crate::util::new_id("t")));
        let user = dir.join("user/memory");
        let project = dir.join("ws/.1z/memory");
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let calls_clone = calls.clone();
        let tools = memory_tools(user.clone(), project.clone(), move || {
            calls_clone.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        });
        let noop: Arc<dyn Fn(ToolResultPartial) + Send + Sync> = Arc::new(|_| {});
        let signal = CancellationToken::new();
        let call = |label: &str, args: serde_json::Value| {
            let tool = tools
                .iter()
                .find(|tool| tool.label() == label)
                .expect("memory tool")
                .clone();
            let signal = signal.clone();
            let noop = noop.clone();
            async move { tool.execute("1", args, signal, noop).await }
        };

        // 写入：创建主题文件并推导索引行；默认作用域是项目级。
        let result = call(
            MEMORY_WRITE_TOOL,
            serde_json::json!({
                "name": "ui_stack",
                "content": "---\nname: UI stack\ndescription: UI is built with CPUI\ntype: project\n---\n\nAlways use CPUI.\n"
            }),
        )
        .await
        .unwrap();
        let text = result_text(&result);
        assert!(text.contains("ui_stack.md"), "{text}");
        assert!(text.contains("index updated: yes"), "{text}");
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
        let project_index = std::fs::read_to_string(project.join("MEMORY.md")).unwrap();
        assert_eq!(
            project_index,
            "- [UI stack](ui_stack.md) — UI is built with CPUI\n"
        );

        // 用户级作用域写到用户目录。
        let result = call(
            MEMORY_WRITE_TOOL,
            serde_json::json!({"scope": "user", "name": "reply_style", "content": "Prefer concise answers\n"}),
        )
        .await
        .unwrap();
        assert!(result_text(&result).contains("index updated: yes"));
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 2);
        let user_index = std::fs::read_to_string(user.join("MEMORY.md")).unwrap();
        assert_eq!(
            user_index,
            "- [reply_style](reply_style.md) — Prefer concise answers\n"
        );

        // 读取：不带 name 返回索引，带 name 返回主题文件全文。
        let result = call(MEMORY_READ_TOOL, serde_json::json!({})).await.unwrap();
        let text = result_text(&result);
        assert!(text.contains("MEMORY.md"), "{text}");
        assert!(
            text.contains("- [UI stack](ui_stack.md) — UI is built with CPUI"),
            "{text}"
        );
        let result = call(MEMORY_READ_TOOL, serde_json::json!({"name": "ui_stack"}))
            .await
            .unwrap();
        let text = result_text(&result);
        assert!(text.contains("Always use CPUI."), "{text}");
        assert!(text.contains("type: project"), "{text}");

        // 更新：同名覆盖并更新索引行，不产生重复行。
        let result = call(
            MEMORY_WRITE_TOOL,
            serde_json::json!({
                "name": "ui_stack",
                "content": "---\nname: UI stack\ndescription: UI is built with CPUI\ntype: project\n---\n\nAlways use CPUI.\n",
                "indexLine": "- [UI](ui_stack.md) — CPUI only"
            }),
        )
        .await
        .unwrap();
        assert!(result_text(&result).contains("index updated: yes"));
        let project_index = std::fs::read_to_string(project.join("MEMORY.md")).unwrap();
        assert_eq!(project_index.lines().count(), 1);
        assert_eq!(project_index, "- [UI](ui_stack.md) — CPUI only\n");

        // 列表：带 frontmatter 摘要，不含 MEMORY.md 本身。
        let result = call(MEMORY_LIST_TOOL, serde_json::json!({})).await.unwrap();
        assert_eq!(
            result_text(&result),
            "- ui_stack [project] UI stack — UI is built with CPUI"
        );
        let result = call(MEMORY_LIST_TOOL, serde_json::json!({"scope": "user"}))
            .await
            .unwrap();
        assert_eq!(
            result_text(&result),
            "- reply_style [untyped] reply_style — Prefer concise answers"
        );

        // 删除：移除文件与索引行；再次删除是幂等的。
        let result = call(MEMORY_DELETE_TOOL, serde_json::json!({"name": "ui_stack"}))
            .await
            .unwrap();
        let text = result_text(&result);
        assert!(text.contains("memory file deleted"), "{text}");
        assert!(text.contains("index updated: yes"), "{text}");
        assert!(!project.join("ui_stack.md").exists());
        assert!(!std::fs::read_to_string(project.join("MEMORY.md"))
            .unwrap()
            .contains("ui_stack.md"));
        let result = call(MEMORY_DELETE_TOOL, serde_json::json!({"name": "ui_stack"}))
            .await
            .unwrap();
        let text = result_text(&result);
        assert!(text.contains("already absent"), "{text}");
        assert!(text.contains("index updated: no"), "{text}");
        let result = call(MEMORY_LIST_TOOL, serde_json::json!({})).await.unwrap();
        assert_eq!(result_text(&result), "No memory files yet.");

        // 非法输入被拒绝。
        assert!(call(
            MEMORY_WRITE_TOOL,
            serde_json::json!({"name": "empty", "content": "   "})
        )
        .await
        .is_err());
        assert!(call(MEMORY_READ_TOOL, serde_json::json!({"name": "../escape"}))
            .await
            .is_err());
        assert!(call(MEMORY_READ_TOOL, serde_json::json!({"scope": "galaxy"}))
            .await
            .is_err());

        let _ = std::fs::remove_dir_all(dir);
    }
}
