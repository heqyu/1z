//! Shell 输出的流式采集：净化、滚动尾窗与超限落盘。
//!
//! 子进程输出经有界通道送入本模块；净化后只保留尾部窗口用于返回，一旦超过行数或
//! 字节上限，就把完整净化输出分批写入系统临时目录下的日志文件，结束时把该路径
//! 随结果返回，模型可用 `read` 继续查看。

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use super::env::{ExecOptions, WorkspaceEnv};
use super::error::{ExecutionError, ExecutionErrorCode};
use super::truncate::{
    trim_to_last_utf8_bytes, truncate_tail, TruncationLimit, TruncationOptions, TruncationResult,
    DEFAULT_MAX_BYTES, DEFAULT_MAX_LINES,
};

/// 内存中保留的尾部窗口上限。
const MAX_TAIL_BYTES: usize = DEFAULT_MAX_BYTES * 2;
/// 落盘时的单批写入字节数。
const SPILL_BATCH_BYTES: usize = 64 * 1024;
/// 输出通道容量。
const NATIVE_OUTPUT_QUEUE: usize = 16;

/// 运行中的输出快照，供节流回调读取。
#[derive(Clone)]
pub struct ShellCaptureProgress {
    pub output: String,
    pub truncation: TruncationResult,
    pub full_output_path: Option<PathBuf>,
    pub last_line_bytes: usize,
}

/// 一次 Shell 采集的最终结果。
#[derive(Clone)]
pub struct ShellCaptureResult {
    pub output: String,
    pub truncation: TruncationResult,
    pub full_output_path: Option<PathBuf>,
    pub last_line_bytes: usize,
    pub exit_code: Option<i32>,
    pub cancelled: bool,
    pub truncated: bool,
    pub execution_error: Option<ExecutionError>,
}

/// 分块回调：净化后的输出块与当前进度快照。
pub type ChunkCallback<'a> = Box<dyn FnMut(&str, &dyn Fn() -> ShellCaptureProgress) + Send + 'a>;

/// 采集参数。
pub struct ShellCaptureOptions<'a> {
    /// 用指定解释器替代默认 Bash。
    pub shell: Option<(PathBuf, Vec<String>)>,
    pub cwd: Option<PathBuf>,
    pub env: Option<HashMap<String, String>>,
    pub inherit_env: bool,
    pub timeout: Option<f64>,
    pub cancel: Option<&'a CancellationToken>,
    /// 每个净化后的输出块回调一次，第二个参数给出当前进度快照。
    pub on_chunk: Option<ChunkCallback<'a>>,
    /// 为真时把执行错误随结果一并返回，由调用方自行渲染。
    pub return_execution_errors: bool,
}

impl<'a> Default for ShellCaptureOptions<'a> {
    fn default() -> Self {
        Self {
            shell: None,
            cwd: None,
            env: None,
            inherit_env: true,
            timeout: None,
            cancel: None,
            on_chunk: None,
            return_execution_errors: false,
        }
    }
}

/// 输出累计状态；只保留尾部窗口，但精确统计总行数与总字节。
#[derive(Default)]
struct CaptureState {
    tail_output: String,
    total_bytes: usize,
    completed_lines: usize,
    current_line_bytes: usize,
    last_completed_line_bytes: usize,
}

impl CaptureState {
    fn ingest_chunk(&mut self, text: &str) {
        self.total_bytes += text.len();
        self.completed_lines += text.matches('\n').count();
        if let Some((complete, tail)) = text.rsplit_once('\n') {
            self.last_completed_line_bytes = complete
                .rsplit_once('\n')
                .map_or(self.current_line_bytes + complete.len(), |(_, line)| {
                    line.len()
                });
            self.current_line_bytes = tail.len();
        } else {
            self.current_line_bytes += text.len();
        }
        if text.len() >= MAX_TAIL_BYTES {
            self.tail_output.clear();
            self.tail_output
                .push_str(trim_to_last_utf8_bytes(text, MAX_TAIL_BYTES));
        } else {
            self.tail_output.push_str(text);
            if self.tail_output.len() > MAX_TAIL_BYTES {
                // 一次性多裁掉半个窗口，避免后续每块都要移动尾部缓冲。
                let keep = trim_to_last_utf8_bytes(
                    &self.tail_output,
                    MAX_TAIL_BYTES - DEFAULT_MAX_BYTES / 2,
                )
                .len();
                self.tail_output.drain(..self.tail_output.len() - keep);
            }
        }
    }

    fn total_lines(&self) -> usize {
        self.completed_lines + usize::from(self.current_line_bytes > 0)
    }

    fn is_truncated(&self) -> bool {
        self.total_lines() > DEFAULT_MAX_LINES || self.total_bytes > DEFAULT_MAX_BYTES
    }

    fn create_progress(&self, full_output_path: Option<PathBuf>) -> ShellCaptureProgress {
        let tail = truncate_tail(&self.tail_output, TruncationOptions::default());
        let truncated = self.is_truncated();
        let truncated_by = if truncated {
            tail.truncated_by.or(if self.total_bytes > DEFAULT_MAX_BYTES {
                Some(TruncationLimit::Bytes)
            } else {
                Some(TruncationLimit::Lines)
            })
        } else {
            None
        };
        let truncation = TruncationResult {
            truncated,
            truncated_by,
            total_lines: self.total_lines(),
            total_bytes: self.total_bytes,
            ..tail
        };
        ShellCaptureProgress {
            output: truncation.content.clone(),
            truncation,
            full_output_path,
            last_line_bytes: if self.current_line_bytes > 0 {
                self.current_line_bytes
            } else {
                self.last_completed_line_bytes
            },
        }
    }
}

/// 超限输出的落盘缓冲；文件创建或写入失败时降级为不落盘。
struct OutputSpill {
    env: Arc<WorkspaceEnv>,
    path: Option<PathBuf>,
    pending: String,
    failed: bool,
}

impl OutputSpill {
    async fn record(&mut self, text: &str, truncated: bool) {
        if self.failed {
            return;
        }
        self.pending.push_str(text);
        if truncated && (self.path.is_none() || self.pending.len() >= SPILL_BATCH_BYTES) {
            self.flush().await;
        }
    }

    async fn flush(&mut self) {
        if self.pending.is_empty() {
            return;
        }
        // 冲刷已到达的输出属于命令收尾的一部分，取消令牌不再影响它。
        let result = async {
            let path = match &self.path {
                Some(path) => path.clone(),
                None => {
                    let path = self.env.create_temp_file("bash-", ".log").await?;
                    self.path = Some(path.clone());
                    path
                }
            };
            let chunk = std::mem::take(&mut self.pending);
            append_output(&path, &chunk).await
        }
        .await;
        if let Err(error) = result {
            eprintln!("shell full-output file unavailable: {error}");
            self.failed = true;
            self.pending.clear();
            if let Some(path) = self.path.take() {
                self.env.remove(&path, false).await;
            }
        }
    }

    async fn finish(mut self) -> Option<PathBuf> {
        if self.path.is_some() {
            self.flush().await;
        }
        self.path.take()
    }
}

impl Drop for OutputSpill {
    fn drop(&mut self) {
        if let (Some(path), Ok(runtime)) = (self.path.take(), tokio::runtime::Handle::try_current())
        {
            let env = self.env.clone();
            runtime.spawn(async move {
                env.remove(&path, false).await;
            });
        }
    }
}

async fn append_output(path: &PathBuf, text: &str) -> Result<(), super::error::FileError> {
    use tokio::io::AsyncWriteExt;
    let mut file = tokio::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .await
        .map_err(|err| super::error::FileError::from_io(&err, Some(&path.to_string_lossy())))?;
    file.write_all(text.as_bytes())
        .await
        .map_err(|err| super::error::FileError::from_io(&err, Some(&path.to_string_lossy())))
}

/// 净化输出块：整体消费 ANSI 转义序列，丢弃其余 C0 控制字符与行间注音字符，
/// 最后移除所有 `\r`。
fn sanitize_and_strip_cr(chunk: &str) -> String {
    let mut out = String::with_capacity(chunk.len());
    let mut chars = chunk.chars().peekable();
    while let Some(c) = chars.next() {
        let code = c as u32;
        if c == '\x1b' {
            skip_escape_sequence(&mut chars);
        } else if code == 0x09 || code == 0x0a || code == 0x0d {
            out.push(c);
        } else if code <= 0x1f {
            // 其余 C0 控制字符丢弃。
        } else if (0xfff9..=0xfffb).contains(&code) {
            // 行间注音字符丢弃。
        } else {
            out.push(c);
        }
    }
    out.replace('\r', "")
}

/// 从已读出的 ESC 之后开始，整体消费一个 ANSI 转义序列。
///
/// 覆盖 CSI（`ESC [` 到 `0x40..=0x7E` 终结字节）、OSC（`ESC ]` 到 `BEL` 或 `ESC \`）、
/// 字符集切换（`ESC (` / `ESC )` 加一个字符）；其余情形吞掉紧随的一个字符。
/// 只删 ESC 会把序列主体（如 `[36m`）残留在输出中。
fn skip_escape_sequence(chars: &mut std::iter::Peekable<std::str::Chars<'_>>) {
    match chars.peek() {
        Some('[') => {
            chars.next();
            for c in chars.by_ref() {
                if (0x40..=0x7e).contains(&(c as u32)) {
                    break;
                }
            }
        }
        Some(']') => {
            chars.next();
            while let Some(c) = chars.next() {
                if c == '\x07' {
                    break;
                }
                if c == '\x1b' {
                    if let Some('\\') = chars.peek() {
                        chars.next();
                    }
                    break;
                }
            }
        }
        Some('(') | Some(')') => {
            chars.next();
            chars.next();
        }
        Some(_) => {
            chars.next();
        }
        None => {}
    }
}

/// 运行 Shell 并在命令执行期间持续消费其输出。
pub async fn execute_shell_with_capture(
    env: &Arc<WorkspaceEnv>,
    command: &str,
    options: ShellCaptureOptions<'_>,
) -> Result<ShellCaptureResult, ExecutionError> {
    let (sender, mut receiver) = mpsc::channel::<String>(NATIVE_OUTPUT_QUEUE);
    let exec = env.exec_streamed(
        command,
        ExecOptions {
            shell: options.shell,
            cwd: options.cwd,
            env: options.env,
            inherit_env: options.inherit_env,
            timeout: options.timeout,
            cancel: options.cancel,
            ..Default::default()
        },
        sender,
    );
    let collect = async {
        let mut state = CaptureState::default();
        let mut spill = OutputSpill {
            env: env.clone(),
            path: None,
            pending: String::new(),
            failed: false,
        };
        let mut on_chunk = options.on_chunk;
        while let Some(chunk) = receiver.recv().await {
            let text = sanitize_and_strip_cr(&chunk);
            state.ingest_chunk(&text);
            spill.record(&text, state.is_truncated()).await;
            if let Some(callback) = on_chunk.as_mut() {
                callback(&chunk, &|| state.create_progress(None));
            }
        }
        state.create_progress(spill.finish().await)
    };

    let (exec_result, progress) = tokio::join!(exec, collect);
    let cancelled = options.cancel.is_some_and(CancellationToken::is_cancelled)
        || exec_result
            .as_ref()
            .is_err_and(|error| error.code == ExecutionErrorCode::Aborted);
    let (exit_code, execution_error) = match exec_result {
        _ if cancelled => (None, None),
        Ok(code) => (Some(code), None),
        Err(error) if options.return_execution_errors => (None, Some(error)),
        Err(error) => {
            if let Some(path) = progress.full_output_path {
                env.remove(&path, false).await;
            }
            return Err(error);
        }
    };
    Ok(ShellCaptureResult {
        output: progress.output,
        truncated: progress.truncation.truncated,
        truncation: progress.truncation,
        full_output_path: progress.full_output_path,
        last_line_bytes: progress.last_line_bytes,
        exit_code,
        cancelled,
        execution_error,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_strips_controls_keeps_tab_lf() {
        let out = sanitize_and_strip_cr("a\x01b\tc\nd\x0be");
        assert_eq!(out, "ab\tc\nde");
    }

    #[test]
    fn sanitize_strips_cr() {
        assert_eq!(sanitize_and_strip_cr("a\r\nb\rc"), "a\nbc");
    }

    #[test]
    fn sanitize_strips_interlinear_annotation() {
        assert_eq!(sanitize_and_strip_cr("a\u{fff9}b\u{fffb}c"), "abc");
    }

    #[test]
    fn sanitize_strips_full_ansi_sequences() {
        let text = "\x1b[36mvite v6.4.3\x1b[39m \x1b[32m\u{2713}\x1b[39m built\n";
        assert_eq!(sanitize_and_strip_cr(text), "vite v6.4.3 \u{2713} built\n");
        let nested = "a\x1b[1m\x1b[2mX\x1b[22m\x1b[22mb";
        assert_eq!(sanitize_and_strip_cr(nested), "aXb");
    }

    #[test]
    fn sanitize_strips_osc_sequences() {
        assert_eq!(sanitize_and_strip_cr("a\x1b]0;title\x07b"), "ab");
        assert_eq!(sanitize_and_strip_cr("a\x1b]8;;http://x\x1b\\b"), "ab");
    }

    #[test]
    fn capture_state_ingest_and_progress() {
        let mut state = CaptureState::default();
        state.ingest_chunk("line1\nline2\n");
        state.ingest_chunk("line3");
        let progress = state.create_progress(None);
        assert_eq!(progress.truncation.total_lines, 3);
        assert!(!progress.truncation.truncated);
        assert_eq!(progress.output, "line1\nline2\nline3");
        assert_eq!(progress.last_line_bytes, "line3".len());
    }
}
