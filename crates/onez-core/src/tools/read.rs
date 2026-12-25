//! 内置 `read` 工具：读取文本（头截断 + 续读提示）或图片。
//!
//! 大文件按 64 KiB 分块流式预览，选区读完后只统计剩余行数，不把整份文件读入内存。

use std::sync::Arc;

use async_trait::async_trait;
use rpi_ai::types::{ImageContent, ImageContentType, Schema, Tool};
use serde::Deserialize;
use tokio::io::AsyncReadExt;
use tokio_util::sync::CancellationToken;

use crate::engine::{AgentError, AgentTool, AgentToolResult, TextContentOrImage, ToolResultPartial};
use crate::image::{detect_supported_image_mime_type, prepare_inline_image, read_tool_image};

use super::env::WorkspaceEnv;
use super::error::FileError;
use super::truncate::{
    format_size, truncate_head, TruncationLimit, TruncationOptions, TruncationResult,
    DEFAULT_MAX_BYTES,
};

/// 流式预览的读取块大小。
const READ_CHUNK_BYTES: usize = 64 * 1024;
/// 选区读完后统计剩余行数时的块大小。
const COUNT_CHUNK_BYTES: usize = 1024 * 1024;

/// `read` 输入参数。
#[derive(Debug, Clone, Deserialize)]
pub struct ReadInput {
    /// 文件路径，可为相对或绝对路径。
    pub path: String,
    /// 起始行号，从 1 开始。
    #[serde(default)]
    pub offset: Option<u64>,
    /// 最多读取的行数。
    #[serde(default)]
    pub limit: Option<u64>,
}

/// `read` 工具配置。
///
/// 默认保留原图字节（`auto_resize_images = false`）：会话预览与系统图片查看器看到的就是
/// 用户附件本身，发给模型前再由 `model_image_content` 压成 WebP。
///
/// 需要把图片内联到受体积约束的负载时（如只读子智能体），将 `auto_resize_images` 设为真，
/// 读到的图片会先经 `prepare_inline_image` 缩放到内联上限。
#[derive(Clone, Default)]
pub struct ReadToolOptions {
    /// 为真时把读到的图片缩放到内联上限；为假时保留原图字节供界面预览。
    pub auto_resize_images: bool,
}

/// 内置 `read` 工具。
pub struct ReadTool {
    schema: Tool,
    env: Arc<WorkspaceEnv>,
    options: ReadToolOptions,
}

/// 构造 `read` 工具。
pub fn create_read_tool(env: Arc<WorkspaceEnv>, options: Option<ReadToolOptions>) -> Arc<dyn AgentTool> {
    let options = options.unwrap_or_default();
    let schema = Tool {
        name: "read".to_string(),
        description: format!(
            "Read the contents of a file. Supports text files and images (jpg, png, gif, webp, bmp). \
             Images are sent as attachments. For text files, output is truncated to {} \
             lines or {}KB (whichever is hit first). Use offset/limit for large files. When you need \
             the full file, continue with offset until complete.",
            super::truncate::DEFAULT_MAX_LINES,
            DEFAULT_MAX_BYTES / 1024
        ),
        parameters: Schema::new(serde_json::json!({
            "type": "object",
            "properties": {
                "path": {
                    "type": "string",
                    "description": "Path to the file to read (relative or absolute)."
                },
                "offset": {
                    "type": "integer",
                    "description": "Line number to start reading from (1-indexed)."
                },
                "limit": {
                    "type": "integer",
                    "description": "Maximum number of lines to read."
                }
            },
            "required": ["path"],
            "additionalProperties": false
        })),
        constrained_sampling: None,
    };
    Arc::new(ReadTool {
        schema,
        env,
        options,
    })
}

#[async_trait]
impl AgentTool for ReadTool {
    fn schema(&self) -> &Tool {
        &self.schema
    }

    fn label(&self) -> &str {
        "read"
    }

    async fn execute(
        &self,
        _tool_call_id: &str,
        params: serde_json::Value,
        signal: CancellationToken,
        _on_update: Arc<dyn Fn(ToolResultPartial) + Send + Sync>,
    ) -> Result<AgentToolResult, AgentError> {
        let input: ReadInput = serde_json::from_value(params)
            .map_err(|err| AgentError::Validation(format!("read input invalid: {err}")))?;
        let path = self.env.resolve_read_path(&input.path).await;
        let local = read_local(&self.env, &path, &input, &signal)
            .await
            .map_err(file_err_to_agent)?;
        let page = match local {
            LocalRead::Page(page) => page,
            LocalRead::Bytes(bytes) => {
                if let Some(mime) = detect_supported_image_mime_type(&bytes) {
                    return Ok(image_result(
                        mime,
                        &bytes,
                        self.options.auto_resize_images,
                    ));
                }
                eager_text_page(&bytes, &input)
            }
        };
        text_result(page, &input)
    }
}

enum LocalRead {
    Page(TextPage),
    Bytes(Vec<u8>),
}

struct TextPage {
    truncation: TruncationResult,
    file_lines: usize,
    selected_lines: usize,
    first_line_bytes: usize,
}

fn file_err_to_agent(err: FileError) -> AgentError {
    AgentError::Tool(err.to_string())
}

fn start_line(input: &ReadInput) -> usize {
    input.offset.unwrap_or(1).saturating_sub(1) as usize
}

/// 小文件直接读全量；大文件走分块预览以限制内存占用。
async fn read_local(
    env: &WorkspaceEnv,
    path: &std::path::Path,
    input: &ReadInput,
    signal: &CancellationToken,
) -> Result<LocalRead, FileError> {
    let addressed = path.to_string_lossy().into_owned();
    let info = env
        .file_info(path)
        .await?
        .ok_or_else(|| FileError::not_found(addressed.clone()))?;
    if info.kind != super::env::FileKind::File || info.size <= READ_CHUNK_BYTES as u64 {
        return env
            .read_binary_file(path, signal)
            .await
            .map(LocalRead::Bytes);
    }
    let mut file = tokio::fs::File::open(path)
        .await
        .map_err(|err| FileError::from_io(&err, Some(&addressed)))?;
    let first = read_chunk(&mut file, READ_CHUNK_BYTES, &addressed, signal).await?;
    // 完整签名检测可能需要更多字节，例如区分静态 PNG 与动态 PNG。
    if detect_supported_image_mime_type(&first).is_some() {
        return env
            .read_binary_file(path, signal)
            .await
            .map(LocalRead::Bytes);
    }
    read_text_preview(&mut file, info.size, first, input, &addressed, signal)
        .await
        .map(LocalRead::Page)
}

async fn read_chunk(
    file: &mut tokio::fs::File,
    max_bytes: usize,
    path: &str,
    signal: &CancellationToken,
) -> Result<Vec<u8>, FileError> {
    let mut buffer = vec![0u8; max_bytes];
    let mut filled = 0;
    while filled < max_bytes {
        let read = file.read(&mut buffer[filled..]);
        tokio::pin!(read);
        let count = tokio::select! {
            biased;
            _ = signal.cancelled() => return Err(FileError::aborted().with_path(path)),
            result = &mut read => result.map_err(|err| FileError::from_io(&err, Some(path)))?,
        };
        if count == 0 {
            break;
        }
        filled += count;
    }
    buffer.truncate(filled);
    Ok(buffer)
}

/// 流式解码文件内容并按选区累积结果；选区完成后只统计剩余换行数。
async fn read_text_preview(
    file: &mut tokio::fs::File,
    length: u64,
    mut bytes: Vec<u8>,
    input: &ReadInput,
    path: &str,
    signal: &CancellationToken,
) -> Result<TextPage, FileError> {
    let mut preview = TextPreview::new(input);
    let mut offset = bytes.len() as u64;
    let mut decoder = encoding_rs::UTF_8.new_decoder_without_bom_handling();
    let mut decoded = String::new();
    loop {
        let last = offset >= length;
        if preview.selection_complete() {
            // ASCII 换行在失效 UTF-8 解码中保持不变，未选中的后续内容只需统计换行数。
            preview.file_lines += memchr::memchr_iter(b'\n', &bytes).count();
        } else {
            decoded.clear();
            let capacity = decoder
                .max_utf8_buffer_length(bytes.len())
                .unwrap_or(bytes.len() * 3 + 16);
            decoded.reserve(capacity);
            let (_, _, _) = decoder.decode_to_string(&bytes, &mut decoded, last);
            preview.push(&decoded);
        }
        if last {
            return Ok(preview.finish());
        }
        let chunk_size = if preview.selection_complete() {
            COUNT_CHUNK_BYTES
        } else {
            READ_CHUNK_BYTES
        };
        let want = (length - offset).min(chunk_size as u64) as usize;
        bytes = read_chunk(file, want, path, signal).await?;
        if bytes.is_empty() {
            // 文件在读取期间被截短，按已到达的内容收尾。
            if !preview.selection_complete() {
                decoded.clear();
                let (_, _, _) = decoder.decode_to_string(&[], &mut decoded, true);
                preview.push(&decoded);
            }
            return Ok(preview.finish());
        }
        offset += bytes.len() as u64;
    }
}

struct TextPreview {
    start: usize,
    end: usize,
    /// 与全量读取一致：按 `\n` 切分，含末尾空项。
    file_lines: usize,
    selected_bytes: usize,
    selected_newlines: usize,
    ends_with_newline: bool,
    first_line_bytes: usize,
    prefix: String,
}

impl TextPreview {
    fn new(input: &ReadInput) -> Self {
        let start = start_line(input);
        Self {
            start,
            end: input
                .limit
                .map_or(usize::MAX, |limit| start.saturating_add(limit as usize)),
            file_lines: 1,
            selected_bytes: 0,
            selected_newlines: 0,
            ends_with_newline: false,
            first_line_bytes: 0,
            prefix: String::new(),
        }
    }

    fn selection_complete(&self) -> bool {
        self.start == self.end || self.file_lines > self.end
    }

    fn push(&mut self, text: &str) {
        for part in text.split_inclusive('\n') {
            let line = self.file_lines - 1;
            let newline = part.ends_with('\n');
            self.file_lines += usize::from(newline);
            if line < self.start || line >= self.end {
                continue;
            }
            let content = part.strip_suffix('\n').unwrap_or(part);
            if line == self.start {
                self.first_line_bytes += content.len();
            }
            // 选中行之间用 `\n` 连接，最后一行不带换行。
            let selected = if self.file_lines - 1 == self.end {
                content
            } else {
                part
            };
            if selected.is_empty() {
                continue;
            }
            self.selected_bytes += selected.len();
            self.ends_with_newline = selected.ends_with('\n');
            self.selected_newlines += usize::from(self.ends_with_newline);
            self.keep_prefix(selected);
        }
    }

    fn keep_prefix(&mut self, text: &str) {
        // 多留 1 字节让 head 截断能识别首行超限；向上取整到字符边界保证文本合法。
        let remaining = (DEFAULT_MAX_BYTES + 1).saturating_sub(self.prefix.len());
        let mut end = remaining.min(text.len());
        while !text.is_char_boundary(end) {
            end += 1;
        }
        self.prefix.push_str(&text[..end]);
    }

    fn finish(self) -> TextPage {
        let mut truncation = truncate_head(&self.prefix, TruncationOptions::default());
        if truncation.truncated_by.is_none() && self.selected_bytes > self.prefix.len() {
            truncation.truncated_by = Some(TruncationLimit::Bytes);
        }
        truncation.total_bytes = self.selected_bytes;
        truncation.total_lines = self.selected_newlines
            + usize::from(self.selected_bytes != 0 && !self.ends_with_newline);
        TextPage {
            truncation,
            file_lines: self.file_lines,
            selected_lines: self.file_lines.min(self.end).saturating_sub(self.start),
            first_line_bytes: self.first_line_bytes,
        }
    }
}

fn eager_text_page(bytes: &[u8], input: &ReadInput) -> TextPage {
    let text = String::from_utf8_lossy(bytes);
    let lines: Vec<_> = text.split('\n').collect();
    let start = start_line(input);
    let selection = lines.get(start..).unwrap_or_default();
    let selected_lines = selection
        .len()
        .min(input.limit.map_or(usize::MAX, |limit| limit as usize));
    TextPage {
        truncation: truncate_head(
            &selection[..selected_lines].join("\n"),
            TruncationOptions::default(),
        ),
        file_lines: lines.len(),
        selected_lines,
        first_line_bytes: selection.first().map_or(0, |line| line.len()),
    }
}

fn text_result(page: TextPage, input: &ReadInput) -> Result<AgentToolResult, AgentError> {
    let TextPage {
        truncation,
        file_lines,
        selected_lines,
        first_line_bytes,
    } = page;
    let start = start_line(input);
    if start >= file_lines {
        return Err(AgentError::Tool(format!(
            "Offset {} is beyond end of file ({file_lines} lines total)",
            input.offset.unwrap_or(1),
        )));
    }

    let first = start + 1;
    let (output, details) = if truncation.first_line_exceeds_limit {
        (
            format!(
                "[Line {first} is {}, exceeds {} limit. Use bash: sed -n '{first}p' {} | head -c {DEFAULT_MAX_BYTES}]",
                format_size(first_line_bytes),
                format_size(DEFAULT_MAX_BYTES),
                input.path,
            ),
            Some(truncation),
        )
    } else if truncation.truncated {
        let end = start + truncation.output_lines;
        let next = end + 1;
        let budget = if truncation.truncated_by == Some(TruncationLimit::Lines) {
            String::new()
        } else {
            format!(" ({} limit)", format_size(DEFAULT_MAX_BYTES))
        };
        let mut output = truncation.content.clone();
        output.push_str(&format!(
            "\n\n[Showing lines {first}-{end} of {file_lines}{budget}. Use offset={next} to continue.]"
        ));
        (output, Some(truncation))
    } else {
        let mut output = truncation.content;
        let end = start + selected_lines;
        if input.limit.is_some() && end < file_lines {
            let remaining = file_lines - end;
            let next = end + 1;
            output.push_str(&format!(
                "\n\n[{remaining} more lines in file. Use offset={next} to continue.]"
            ));
        }
        (output, None)
    };
    let details = details.map_or(serde_json::Value::Null, |truncation| {
        serde_json::json!({ "truncation": truncation })
    });
    Ok(AgentToolResult {
        content: vec![TextContentOrImage::text(output)],
        details,
        ..Default::default()
    })
}

fn image_result(mime: &str, bytes: &[u8], auto_resize: bool) -> AgentToolResult {
    // 需要缩放的场景直接走内联规范化；默认保留原图字节供界面预览。
    let processed = if auto_resize {
        prepare_inline_image(bytes)
    } else {
        read_tool_image(bytes, mime)
    };
    match processed {
        Ok(image) => AgentToolResult {
            content: vec![
                TextContentOrImage::text(format!("Read image file [{}]", image.mime_type)),
                TextContentOrImage::Image(ImageContent {
                    kind: ImageContentType,
                    data: image.data,
                    mime_type: image.mime_type,
                }),
            ],
            details: serde_json::Value::Null,
            ..Default::default()
        },
        Err(message) => AgentToolResult {
            content: vec![TextContentOrImage::text(format!(
                "Read image file [{mime}]\n{message}"
            ))],
            details: serde_json::Value::Null,
            ..Default::default()
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::truncate::DEFAULT_MAX_LINES;

    fn temp_dir(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("1z-read-test-{tag}-{}", crate::util::new_id("t")));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    async fn run(tool: &Arc<dyn AgentTool>, args: serde_json::Value) -> Result<AgentToolResult, AgentError> {
        let noop: Arc<dyn Fn(ToolResultPartial) + Send + Sync> = Arc::new(|_| {});
        tool.execute("1", args, CancellationToken::new(), noop).await
    }

    fn text_of(result: &AgentToolResult) -> String {
        result
            .content
            .iter()
            .filter_map(|block| match block {
                TextContentOrImage::Text(text) => Some(text.text.clone()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[tokio::test]
    async fn reads_text_pages_and_reports_remaining_lines() {
        let dir = temp_dir("page");
        std::fs::write(dir.join("note.txt"), "a\nb\nc\nd\n").unwrap();
        let env = Arc::new(WorkspaceEnv::new(dir.clone()));
        let tool = create_read_tool(env, None);

        let result = run(&tool, serde_json::json!({"path": "note.txt"})).await.unwrap();
        assert_eq!(text_of(&result), "a\nb\nc\nd\n");
        assert!(result.details.is_null());

        let result = run(
            &tool,
            serde_json::json!({"path": "note.txt", "offset": 2, "limit": 2}),
        )
        .await
        .unwrap();
        let text = text_of(&result);
        assert!(text.starts_with("b\nc"), "{text}");
        // 按 `\n` 切分含末尾空项，总行数计为 5。
        assert!(text.contains("2 more lines in file. Use offset=4 to continue."), "{text}");

        let err = run(&tool, serde_json::json!({"path": "note.txt", "offset": 99}))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("beyond end of file"), "{err}");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn large_file_streams_preview_and_counts_total_lines() {
        let dir = temp_dir("large");
        let lines: String = (0..15000).map(|index| format!("line{index}\n")).collect();
        assert!(lines.len() > READ_CHUNK_BYTES);
        std::fs::write(dir.join("big.txt"), &lines).unwrap();
        let env = Arc::new(WorkspaceEnv::new(dir.clone()));
        let tool = create_read_tool(env, None);

        let result = run(&tool, serde_json::json!({"path": "big.txt"})).await.unwrap();
        let text = text_of(&result);
        assert!(text.starts_with("line0\nline1"), "{}", &text[..40.min(text.len())]);
        assert!(
            text.contains(&format!("[Showing lines 1-{DEFAULT_MAX_LINES} of 15001")),
            "{}",
            &text[text.len().saturating_sub(200)..]
        );
        assert_eq!(result.details["truncation"]["truncated"], true);

        let result = run(
            &tool,
            serde_json::json!({"path": "big.txt", "offset": 14996, "limit": 4}),
        )
        .await
        .unwrap();
        let text = text_of(&result);
        assert!(text.starts_with("line14995\nline14996\nline14997\nline14998"), "{text}");
        assert!(text.contains("Use offset=15000 to continue."), "{text}");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn truncated_first_line_points_to_shell_slice() {
        let dir = temp_dir("firstline");
        std::fs::write(dir.join("long.txt"), "x".repeat(DEFAULT_MAX_BYTES + 10)).unwrap();
        let env = Arc::new(WorkspaceEnv::new(dir.clone()));
        let tool = create_read_tool(env, None);
        let result = run(&tool, serde_json::json!({"path": "long.txt"})).await.unwrap();
        let text = text_of(&result);
        assert!(text.contains("exceeds"), "{text}");
        assert_eq!(result.details["truncation"]["first_line_exceeds_limit"], true);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn image_file_returns_image_block_kept_as_original() {
        let dir = temp_dir("image");
        let png = crate::image::decode_base64(
            "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==",
        )
        .unwrap();
        std::fs::write(dir.join("pixel.png"), &png).unwrap();
        let env = Arc::new(WorkspaceEnv::new(dir.clone()));
        let tool = create_read_tool(env, None);
        let result = run(&tool, serde_json::json!({"path": "pixel.png"})).await.unwrap();
        let has_image = result
            .content
            .iter()
            .any(|block| matches!(block, TextContentOrImage::Image(image) if image.mime_type == "image/png"));
        assert!(has_image);
        assert!(text_of(&result).contains("Read image file [image/png]"));
        let _ = std::fs::remove_dir_all(dir);
    }
}
