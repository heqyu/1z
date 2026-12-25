//! 内置 `write` 工具：写文件、建父目录，并在写锁内捕获改前快照供 diff 预览。
//!
//! 写操作成功与否只取决于磁盘写入结果；diff 预览生成失败、被取消或体积过大时
//! 只返回跳过标记。

use std::sync::Arc;

use async_trait::async_trait;
use rpi_ai::types::{Schema, Tool};
use serde::Deserialize;
use tokio_util::sync::CancellationToken;

use crate::engine::{AgentError, AgentTool, AgentToolResult, TextContentOrImage, ToolResultPartial};

use super::edit_diff::{diff_skipped, mutation_diff_details, MAX_DIFF_INPUT_BYTES};
use super::env::WorkspaceEnv;
use super::error::{FileError, FileErrorCode};

/// `write` 输入参数。
#[derive(Debug, Clone, Deserialize)]
pub struct WriteInput {
    /// 待写入文件路径。
    pub path: String,
    /// 写入内容。
    pub content: String,
}

/// 内置 `write` 工具。
pub struct WriteTool {
    schema: Tool,
    env: Arc<WorkspaceEnv>,
}

/// 构造 `write` 工具。
pub fn create_write_tool(env: Arc<WorkspaceEnv>) -> Arc<dyn AgentTool> {
    let schema = Tool {
        name: "write".to_string(),
        description: "Write content to a file. Creates the file if it doesn't exist, \
                      overwrites if it does. Automatically creates parent directories."
            .to_string(),
        parameters: Schema::new(serde_json::json!({
            "type": "object",
            "properties": {
                "path": {
                    "type": "string",
                    "description": "Path to the file to write (relative or absolute)."
                },
                "content": {
                    "type": "string",
                    "description": "Content to write to the file."
                }
            },
            "required": ["path", "content"],
            "additionalProperties": false
        })),
        constrained_sampling: None,
    };
    Arc::new(WriteTool { schema, env })
}

#[async_trait]
impl AgentTool for WriteTool {
    fn schema(&self) -> &Tool {
        &self.schema
    }

    fn label(&self) -> &str {
        "write"
    }

    async fn execute(
        &self,
        _tool_call_id: &str,
        params: serde_json::Value,
        signal: CancellationToken,
        _on_update: Arc<dyn Fn(ToolResultPartial) + Send + Sync>,
    ) -> Result<AgentToolResult, AgentError> {
        let input: WriteInput = serde_json::from_value(params)
            .map_err(|err| AgentError::Validation(format!("write input invalid: {err}")))?;
        let path_for_msg = input.path.clone();
        let content = input.content;
        let abs = self.env.resolve_path(&path_for_msg);

        // 改前读取与写入在同一个按路径串行化的队列中：diff 描述的就是本次替换掉的字节。
        let env = self.env.clone();
        let write_path = abs.clone();
        let preview = env
            .with_mutation_queue(&write_path, &signal, async {
                let previous = if content.len() > MAX_DIFF_INPUT_BYTES {
                    Err("content_too_large")
                } else {
                    let max_old_bytes = MAX_DIFF_INPUT_BYTES - content.len();
                    match env
                        .read_text_file_bounded(&write_path, max_old_bytes, &signal)
                        .await
                    {
                        Ok(Some(text)) => Ok(text),
                        Ok(None) => Err("content_too_large"),
                        Err(error) if error.code == FileErrorCode::NotFound => Ok(String::new()),
                        Err(error) if error.code == FileErrorCode::Aborted => {
                            return Err(error)
                        }
                        Err(error) => Err(error.code.as_str()),
                    }
                };
                let preview = previous.map(|old| (old, content.clone()));
                if signal.is_cancelled() {
                    return Err(FileError::aborted().with_path(write_path.to_string_lossy()));
                }
                env.write_file(&write_path, content.as_bytes(), &signal)
                    .await?;
                Ok(preview)
            })
            .await
            .map_err(|err| AgentError::Tool(err.to_string()))?;

        let message = format!("Successfully wrote to {path_for_msg}");
        let details = if signal.is_cancelled() {
            diff_skipped("cancelled")
        } else {
            match preview {
                Ok((old, new)) => mutation_diff_details(path_for_msg, old, new, &signal).await,
                Err(reason) => diff_skipped(reason),
            }
        };
        Ok(AgentToolResult {
            content: vec![TextContentOrImage::text(message)],
            details,
            ..Default::default()
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("1z-write-test-{tag}-{}", crate::util::new_id("t")));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn noop() -> Arc<dyn Fn(ToolResultPartial) + Send + Sync> {
        Arc::new(|_| {})
    }

    #[tokio::test]
    async fn creates_parent_directories_and_reports_diff() {
        let dir = temp_dir("nested");
        let env = Arc::new(WorkspaceEnv::new(dir.clone()));
        let tool = create_write_tool(env);
        let result = tool
            .execute(
                "1",
                serde_json::json!({"path": "a/b/c.txt", "content": "one\ntwo\n"}),
                CancellationToken::new(),
                noop(),
            )
            .await
            .unwrap();
        assert_eq!(std::fs::read_to_string(dir.join("a/b/c.txt")).unwrap(), "one\ntwo\n");
        assert!(result.details["diff"].is_string());
        assert_eq!(result.details["line_changes"]["added"], 2);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn cancelled_signal_aborts_before_writing() {
        let dir = temp_dir("cancel");
        let env = Arc::new(WorkspaceEnv::new(dir.clone()));
        let tool = create_write_tool(env);
        let signal = CancellationToken::new();
        signal.cancel();
        let err = tool
            .execute(
                "1",
                serde_json::json!({"path": "a.txt", "content": "data"}),
                signal,
                noop(),
            )
            .await
            .unwrap_err();
        assert!(matches!(err, AgentError::Tool(_)));
        assert!(!dir.join("a.txt").exists());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn oversized_content_skips_diff_but_still_writes() {
        let dir = temp_dir("oversize");
        let env = Arc::new(WorkspaceEnv::new(dir.clone()));
        let tool = create_write_tool(env);
        let content = "x".repeat(MAX_DIFF_INPUT_BYTES + 1);
        let result = tool
            .execute(
                "1",
                serde_json::json!({"path": "big.txt", "content": content}),
                CancellationToken::new(),
                noop(),
            )
            .await
            .unwrap();
        assert_eq!(result.details["diff_skipped"], "content_too_large");
        assert_eq!(
            std::fs::metadata(dir.join("big.txt")).unwrap().len() as usize,
            MAX_DIFF_INPUT_BYTES + 1
        );
        let _ = std::fs::remove_dir_all(dir);
    }
}
