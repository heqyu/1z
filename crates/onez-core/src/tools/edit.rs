//! 内置 `edit` 工具：在单个文件上做精确文本替换（带模糊回退与批量原子校验）。
//!
//! `prepare_arguments` 负责把模型常见的参数形态规整为 `edits` 数组：`edits` 被写成
//! JSON 字符串、或误用顶层 `oldText` / `newText`。

use std::sync::Arc;

use async_trait::async_trait;
use rpi_ai::types::{Schema, Tool};
use serde::Deserialize;
use tokio_util::sync::CancellationToken;

use crate::engine::{AgentError, AgentTool, AgentToolResult, TextContentOrImage, ToolResultPartial};

use super::edit_diff::{
    apply_edits_with_cancel, detect_line_ending, diff_skipped, mutation_diff_details,
    normalize_to_lf, restore_line_endings, strip_bom, ReplaceEdit, MAX_DIFF_INPUT_BYTES,
};
use super::env::{FileKind, WorkspaceEnv};
use super::error::{FileError, FileErrorCode};

/// `edit` 输入参数。
#[derive(Debug, Clone, Deserialize)]
pub struct EditInput {
    /// 待编辑的文件路径。
    pub path: String,
    /// 一处或多处定向替换。
    pub edits: Vec<ReplaceEditJson>,
}

/// 面向参数描述的替换结构，字段名与对外契约一致。
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReplaceEditJson {
    /// 必须在原文件中唯一出现，且不得与其他编辑的 `oldText` 区间重叠。
    pub old_text: String,
    /// 替换文本。
    pub new_text: String,
}

/// 内置 `edit` 工具。
pub struct EditTool {
    schema: Tool,
    env: Arc<WorkspaceEnv>,
}

/// 构造 `edit` 工具。
pub fn create_edit_tool(env: Arc<WorkspaceEnv>) -> Arc<dyn AgentTool> {
    let schema = Tool {
        name: "edit".to_string(),
        description: "Edit a single file using exact text replacement. Before editing, use read to inspect the current target region and copy oldText from that output, preserving whitespace and excluding display line numbers or truncation markers. If matching fails, read the target region again and rebuild the edit from the current content before retrying. Every edits[].oldText must match a unique, non-overlapping region of the original file. Each edit is matched against the same original file snapshot, not incrementally after earlier edits. Do not include overlapping or nested edits. If two changes affect the same block or nearby lines, merge them into one edit. Choose enough surrounding lines from the read output to make each oldText occur exactly once in the entire file; do not use a repeated statement or short identifier alone. If multiple matches are reported, use their line numbers and context to expand oldText for the intended location before retrying. Use camelCase oldText/newText fields."
            .to_string(),
        parameters: Schema::new(serde_json::json!({
            "type": "object",
            "properties": {
                "path": {
                    "type": "string",
                    "description": "Path to the file to edit (relative or absolute)."
                },
                "edits": {
                    "type": "array",
                    "description": "One or more targeted replacements.",
                    "items": {
                        "type": "object",
                        "properties": {
                            "oldText": {
                                "type": "string",
                                "description": "Exact text for one targeted replacement. Must be unique in the original file and must not overlap with any other edit's oldText in the same call."
                            },
                            "newText": {
                                "type": "string",
                                "description": "Replacement text for this targeted edit."
                            }
                        },
                        "required": ["oldText", "newText"]
                    }
                }
            },
            "required": ["path", "edits"],
            "additionalProperties": false
        })),
        constrained_sampling: None,
    };
    Arc::new(EditTool { schema, env })
}

#[async_trait]
impl AgentTool for EditTool {
    fn schema(&self) -> &Tool {
        &self.schema
    }

    fn label(&self) -> &str {
        "edit"
    }

    fn prepare_arguments(&self, args: serde_json::Value) -> Result<serde_json::Value, AgentError> {
        Ok(prepare_edit_arguments(args))
    }

    async fn execute(
        &self,
        _tool_call_id: &str,
        params: serde_json::Value,
        signal: CancellationToken,
        _on_update: Arc<dyn Fn(ToolResultPartial) + Send + Sync>,
    ) -> Result<AgentToolResult, AgentError> {
        let input: EditInput = serde_json::from_value(params)
            .map_err(|err| AgentError::Validation(format!("edit input invalid: {err}")))?;
        if input.edits.is_empty() {
            return Err(AgentError::Tool(
                "Edit tool input is invalid. edits must contain at least one replacement.".into(),
            ));
        }
        let edits: Vec<ReplaceEdit> = input
            .edits
            .into_iter()
            .map(|edit| ReplaceEdit {
                old_text: edit.old_text,
                new_text: edit.new_text,
            })
            .collect();
        let path_for_msg = input.path.clone();
        let edits_count = edits.len();
        let abs = self.env.resolve_path(&path_for_msg);

        let env = self.env.clone();
        let edit_path = abs.clone();
        let preview = env
            .with_mutation_queue(&edit_path, &signal, async {
                let info = env.file_info(&edit_path).await?;
                let kind = info.map(|info| info.kind);
                if !matches!(kind, Some(FileKind::File | FileKind::Symlink)) {
                    return Err(FileError::new(
                        FileErrorCode::Invalid,
                        format!(
                            "Could not edit file: {path_for_msg}. Path is not a file."
                        ),
                    ));
                }
                let read = env.read_text_file(&edit_path, &signal).await?;
                let (original, final_content) =
                    prepare_replacement(read, edits, path_for_msg.clone()).await?;
                if signal.is_cancelled() {
                    return Err(FileError::aborted().with_path(edit_path.to_string_lossy()));
                }
                let preview = (original.len().saturating_add(final_content.len())
                    <= MAX_DIFF_INPUT_BYTES)
                    .then(|| (original, final_content.clone()));
                env.write_file(&edit_path, final_content.as_bytes(), &signal)
                    .await?;
                Ok(preview)
            })
            .await
            .map_err(|err| AgentError::Tool(err.to_string()))?;

        let message = format!("Successfully replaced {edits_count} block(s) in {path_for_msg}.");
        let mut details = if signal.is_cancelled() {
            diff_skipped("cancelled")
        } else if let Some((original, written)) = preview {
            mutation_diff_details(path_for_msg, original, written, &signal).await
        } else {
            diff_skipped("content_too_large")
        };
        if let Some(object) = details.as_object_mut() {
            if object
                .get("first_changed_line")
                .is_some_and(serde_json::Value::is_null)
            {
                object.remove("first_changed_line");
            }
        }
        Ok(AgentToolResult {
            content: vec![TextContentOrImage::text(message)],
            details,
            ..Default::default()
        })
    }
}

/// 在锁内完成 BOM 剥离、行尾识别、批量替换与行尾/BOM 还原。
async fn prepare_replacement(
    read: String,
    edits: Vec<ReplaceEdit>,
    path: String,
) -> Result<(String, String), FileError> {
    tokio::task::spawn_blocking(move || {
        let bom = strip_bom(&read);
        let ending = detect_line_ending(bom.text);
        let normalized = normalize_to_lf(bom.text);
        let (replaced, _) = apply_edits_with_cancel(&normalized, &edits, &path, None)?;
        let mut final_content = restore_line_endings(&replaced, ending);
        if !bom.bom.is_empty() {
            final_content.insert_str(0, bom.bom);
        }
        Ok((read, final_content))
    })
    .await
    .map_err(|err| FileError::new(FileErrorCode::Io, format!("edit preparation task failed: {err}")))?
}

/// 规整模型传入的编辑参数：解析字符串化的 `edits`，并把顶层 `oldText`/`newText` 折叠进数组。
fn prepare_edit_arguments(input: serde_json::Value) -> serde_json::Value {
    let mut args = match input {
        serde_json::Value::Object(map) => map,
        other => return other,
    };
    if let Some(edits) = args.get("edits").cloned() {
        match edits {
            serde_json::Value::String(text) => {
                if let Ok(parsed) = serde_json::from_str::<serde_json::Value>(&text) {
                    if parsed.is_array() {
                        args.insert("edits".to_string(), parsed);
                    } else if is_single_edit_object(&parsed) {
                        args.insert("edits".to_string(), serde_json::Value::Array(vec![parsed]));
                    }
                }
            }
            value if is_single_edit_object(&value) => {
                args.insert("edits".to_string(), serde_json::Value::Array(vec![value]));
            }
            _ => {}
        }
    }
    fn is_single_edit_object(value: &serde_json::Value) -> bool {
        value
            .as_object()
            .map(|object| {
                matches!(object.get("oldText"), Some(serde_json::Value::String(_)))
                    && matches!(object.get("newText"), Some(serde_json::Value::String(_)))
            })
            .unwrap_or(false)
    }

    let has_top_level = matches!(args.get("oldText"), Some(serde_json::Value::String(_)))
        && matches!(args.get("newText"), Some(serde_json::Value::String(_)));
    if !has_top_level {
        return serde_json::Value::Object(args);
    }
    let old_text = args
        .get("oldText")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("")
        .to_string();
    let new_text = args
        .get("newText")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("")
        .to_string();
    let mut list = match args.get("edits").cloned() {
        Some(serde_json::Value::Array(list)) => list,
        _ => Vec::new(),
    };
    list.push(serde_json::json!({ "oldText": old_text, "newText": new_text }));
    args.remove("oldText");
    args.remove("newText");
    args.insert("edits".to_string(), serde_json::Value::Array(list));
    serde_json::Value::Object(args)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("1z-edit-test-{tag}-{}", crate::util::new_id("t")));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn noop() -> Arc<dyn Fn(ToolResultPartial) + Send + Sync> {
        Arc::new(|_| {})
    }

    #[test]
    fn prepare_arguments_folds_top_level_and_string_edits() {
        assert_eq!(
            prepare_edit_arguments(serde_json::json!({"oldText": "x", "newText": "y"})),
            serde_json::json!({"edits": [{"oldText": "x", "newText": "y"}]})
        );
        assert_eq!(
            prepare_edit_arguments(serde_json::json!({
                "edits": "[{\"oldText\": \"c\", \"newText\": \"d\"}]"
            })),
            serde_json::json!({"edits": [{"oldText": "c", "newText": "d"}]})
        );
        assert_eq!(
            prepare_edit_arguments(serde_json::json!({"edits": {"oldText": "a", "newText": "b"}})),
            serde_json::json!({"edits": [{"oldText": "a", "newText": "b"}]})
        );
        // 已是数组时保持原样。
        let array = serde_json::json!({"edits": [{"oldText": "a", "newText": "b"}]});
        assert_eq!(prepare_edit_arguments(array.clone()), array);
    }

    #[tokio::test]
    async fn replaces_text_and_preserves_crlf_and_bom() {
        let dir = temp_dir("crlf");
        let original = "\u{FEFF}line1\r\nline2\r\nline3\r\n";
        std::fs::write(dir.join("note.txt"), original).unwrap();
        let env = Arc::new(WorkspaceEnv::new(dir.clone()));
        let tool = create_edit_tool(env);
        let result = tool
            .execute(
                "1",
                serde_json::json!({
                    "path": "note.txt",
                    "edits": [{"oldText": "line2", "newText": "LINE2"}]
                }),
                CancellationToken::new(),
                noop(),
            )
            .await
            .unwrap();
        assert_eq!(
            std::fs::read_to_string(dir.join("note.txt")).unwrap(),
            "\u{FEFF}line1\r\nLINE2\r\nline3\r\n"
        );
        let text = match &result.content[0] {
            TextContentOrImage::Text(text) => text.text.clone(),
            _ => panic!("expected text block"),
        };
        assert_eq!(text, "Successfully replaced 1 block(s) in note.txt.");
        assert!(result.details["diff"].is_string());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn rejects_edits_against_a_directory() {
        let dir = temp_dir("dir");
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        let env = Arc::new(WorkspaceEnv::new(dir.clone()));
        let tool = create_edit_tool(env);
        let err = tool
            .execute(
                "1",
                serde_json::json!({
                    "path": "sub",
                    "edits": [{"oldText": "a", "newText": "b"}]
                }),
                CancellationToken::new(),
                noop(),
            )
            .await
            .unwrap_err();
        assert!(err.to_string().contains("Path is not a file"), "{err}");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn failed_edit_leaves_file_untouched() {
        let dir = temp_dir("atomic");
        std::fs::write(dir.join("note.txt"), "alpha\nbeta\n").unwrap();
        let env = Arc::new(WorkspaceEnv::new(dir.clone()));
        let tool = create_edit_tool(env);
        let err = tool
            .execute(
                "1",
                serde_json::json!({
                    "path": "note.txt",
                    "edits": [
                        {"oldText": "alpha", "newText": "A"},
                        {"oldText": "missing", "newText": "B"}
                    ]
                }),
                CancellationToken::new(),
                noop(),
            )
            .await
            .unwrap_err();
        assert!(err.to_string().contains("Could not find edits[1]"), "{err}");
        assert_eq!(
            std::fs::read_to_string(dir.join("note.txt")).unwrap(),
            "alpha\nbeta\n"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn empty_edits_and_cancelled_signal_are_rejected() {
        let dir = temp_dir("reject");
        std::fs::write(dir.join("note.txt"), "alpha\n").unwrap();
        let env = Arc::new(WorkspaceEnv::new(dir.clone()));
        let tool = create_edit_tool(env);
        let err = tool
            .execute(
                "1",
                serde_json::json!({"path": "note.txt", "edits": []}),
                CancellationToken::new(),
                noop(),
            )
            .await
            .unwrap_err();
        assert!(err.to_string().contains("at least one replacement"), "{err}");

        let signal = CancellationToken::new();
        signal.cancel();
        let err = tool
            .execute(
                "2",
                serde_json::json!({
                    "path": "note.txt",
                    "edits": [{"oldText": "alpha", "newText": "beta"}]
                }),
                signal,
                noop(),
            )
            .await
            .unwrap_err();
        assert!(err.to_string().contains("aborted"), "{err}");
        assert_eq!(std::fs::read_to_string(dir.join("note.txt")).unwrap(), "alpha\n");
        let _ = std::fs::remove_dir_all(dir);
    }
}
