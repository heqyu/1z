//! 内置 `bash` 工具：以 2 秒节流把流式进度推给界面，并把失败分类为结构化结果。
//!
//! 非零退出、超时、取消与 Shell 启动错误都返回 `AgentError::StructuredTool`，使
//! `ToolResultMessage.is_error` 为真，同时保留输出正文与 `failure_kind`、`exit_code`。

use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use rpi_ai::types::{Schema, Tool};
use serde::Deserialize;
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;

use crate::engine::{AgentError, AgentTool, AgentToolResult, TextContentOrImage, ToolResultPartial};

use super::env::WorkspaceEnv;
use super::error::{ExecutionError, ExecutionErrorCode};
use super::shell_capture::{
    execute_shell_with_capture, ShellCaptureOptions, ShellCaptureProgress, ShellCaptureResult,
};
use super::truncate::{
    format_size, TruncationLimit, TruncationResult, DEFAULT_MAX_BYTES, DEFAULT_MAX_LINES,
};

/// `on_update` 的节流窗口。
const BASH_UPDATE_THROTTLE_MS: u64 = 2_000;

/// 未指定超时时的默认截止时间（秒）。
pub const DEFAULT_BASH_TIMEOUT_SECONDS: f64 = 120.0;

/// `bash` 输入参数。
#[derive(Debug, Clone, Deserialize)]
pub struct BashInput {
    /// 待执行的 Bash 命令。
    pub command: String,
    /// 命令用途的 5–10 词摘要，供折叠工具行展示；省略时界面回退显示命令本身。
    #[serde(default)]
    #[allow(dead_code)]
    pub description: Option<String>,
    /// 超时秒数；省略时使用默认值。
    #[serde(default)]
    pub timeout: Option<f64>,
}

/// 一次 `bash` 调用的结束方式。
///
/// 非零退出是命令结果而非工具故障：`grep`（无匹配）、`git config --get`（键缺失）
/// 这类探测命令返回 1 是正常的。
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum BashFailureKind {
    /// 命令已跑完但退出码非零。
    CommandFailed,
    /// 调用被取消。
    Cancelled,
    /// 命令超出超时。
    Timeout,
    /// Shell 或传输本身失败（启动、I/O 等）。
    ToolFailed,
}

/// `bash` 的结构化明细。
#[derive(Debug, Clone, serde::Serialize)]
pub struct BashToolDetails {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub truncation: Option<TruncationResult>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub full_output_path: Option<String>,
    /// Shell 报告的原始退出码。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    /// 结束原因；成功时缺省。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub failure_kind: Option<BashFailureKind>,
}

/// `bash` 工具配置。
#[derive(Clone, Default)]
pub struct BashToolOptions {
    /// 执行前拼接到命令前的脚本。
    pub command_prefix: Option<String>,
    /// 模型未传 `timeout` 时使用，缺省为 [`DEFAULT_BASH_TIMEOUT_SECONDS`]。
    pub default_timeout: Option<f64>,
}

/// 内置 `bash` 工具。
pub struct BashTool {
    schema: Tool,
    env: Arc<WorkspaceEnv>,
    options: BashToolOptions,
}

/// 构造 `bash` 工具。
pub fn create_bash_tool(
    env: Arc<WorkspaceEnv>,
    options: Option<BashToolOptions>,
) -> Arc<dyn AgentTool> {
    let options = options.unwrap_or_default();
    let default_timeout = options.default_timeout.unwrap_or(DEFAULT_BASH_TIMEOUT_SECONDS);
    let schema = Tool {
        name: "bash".to_string(),
        description: format!(
            "Execute a Bash command in the current working directory using Bash/POSIX syntax, even on Windows. PowerShell cmdlets (Get-ChildItem, Select-Object, Select-String) are not valid here; use ls, find, rg, and POSIX pipelines instead. Returns stdout and \
             stderr. Output is truncated to last {DEFAULT_MAX_LINES} lines or {}KB \
             (whichever is hit first). If truncated, full output is saved to a temp file. \
             Defaults to a {default_timeout}-second timeout; provide timeout in seconds to override it. \
             A non-zero exit code is a command result: probe commands such as grep (no match) or \
             git config --get (missing key) legitimately return 1. Read the output before deciding \
             whether to retry; details carries exit_code and failure_kind. \
             Always pass `description`: a concise 5-10 word summary of the command's purpose \
             (e.g. \"Run the test suite\"); hosts show it in the collapsed tool row.",
            DEFAULT_MAX_BYTES / 1024
        ),
        parameters: Schema::new(serde_json::json!({
            "type": "object",
            "properties": {
                "command": {
                    "type": "string",
                    "description": "Bash command to execute."
                },
                "description": {
                    "type": "string",
                    "description": "Brief description of what this command does (5–10 words), shown to the user in the collapsed tool row. Optional; the host falls back to the command text when omitted."
                },
                "timeout": {
                    "type": "number",
                    "description": format!("Timeout in seconds (optional, defaults to {default_timeout} seconds).")
                }
            },
            "required": ["command"],
            "additionalProperties": false
        })),
        constrained_sampling: None,
    };
    Arc::new(BashTool {
        schema,
        env,
        options,
    })
}

#[async_trait]
impl AgentTool for BashTool {
    fn schema(&self) -> &Tool {
        &self.schema
    }

    fn label(&self) -> &str {
        "bash"
    }

    async fn execute(
        &self,
        _tool_call_id: &str,
        params: serde_json::Value,
        signal: CancellationToken,
        on_update: Arc<dyn Fn(ToolResultPartial) + Send + Sync>,
    ) -> Result<AgentToolResult, AgentError> {
        let input: BashInput = serde_json::from_value(params)
            .map_err(|err| AgentError::Validation(format!("bash input invalid: {err}")))?;
        let timeout = Some(resolve_timeout(
            input.timeout,
            self.options.default_timeout,
        )?);
        let command = match &self.options.command_prefix {
            Some(prefix) => format!("{prefix}\n{}", input.command),
            None => input.command,
        };

        // 与既有行为一致的初始空更新。
        emit_update(&on_update, String::new(), None, None);

        let throttle = Arc::new(Mutex::new(ThrottleState {
            dirty: false,
            flush_scheduled: false,
            last_flush: Instant::now(),
            latest_output: String::new(),
            latest_truncation: None,
            latest_full_path: None,
        }));

        let throttle_for_cb = throttle.clone();
        let on_update_for_cb = on_update.clone();
        let on_chunk: Box<dyn FnMut(&str, &dyn Fn() -> ShellCaptureProgress) + Send> = Box::new(
            move |_chunk, get_progress: &dyn Fn() -> ShellCaptureProgress| {
                // 定时回调可能持有锁；终止更新总会带上最终采集结果，这里跳过即可。
                let mut state = match throttle_for_cb.try_lock() {
                    Ok(guard) => guard,
                    Err(_) => return,
                };
                let progress = get_progress();
                state.latest_output = progress.output;
                state.latest_truncation = progress.truncation.truncated.then_some(progress.truncation);
                state.latest_full_path = progress
                    .full_output_path
                    .map(|path| path.to_string_lossy().into_owned());
                state.dirty = true;
                let elapsed = state.last_flush.elapsed();
                let throttle_duration = Duration::from_millis(BASH_UPDATE_THROTTLE_MS);
                if elapsed >= throttle_duration {
                    flush_now(&mut state, &on_update_for_cb);
                } else if !state.flush_scheduled {
                    state.flush_scheduled = true;
                    let mut remaining = throttle_duration - elapsed;
                    let throttle_clone = throttle_for_cb.clone();
                    let on_update_clone = on_update_for_cb.clone();
                    tokio::spawn(async move {
                        loop {
                            tokio::time::sleep(remaining).await;
                            let mut state = throttle_clone.lock().await;
                            remaining = throttle_duration.saturating_sub(state.last_flush.elapsed());
                            if !state.dirty || remaining.is_zero() {
                                state.flush_scheduled = false;
                                flush_now(&mut state, &on_update_clone);
                                break;
                            }
                        }
                    });
                }
            },
        );

        let capture = execute_shell_with_capture(
            &self.env,
            &command,
            ShellCaptureOptions {
                shell: None,
                cwd: Some(self.env.cwd().to_path_buf()),
                env: None,
                inherit_env: true,
                timeout,
                cancel: Some(&signal),
                on_chunk: Some(on_chunk),
                return_execution_errors: true,
            },
        )
        .await
        .map_err(exec_err_to_agent)?;

        // 最终冲刷并把终止输出推给界面。
        {
            let mut state = throttle.lock().await;
            state.latest_output = capture.output.clone();
            state.latest_truncation = if capture.truncated {
                Some(capture.truncation.clone())
            } else {
                None
            };
            state.latest_full_path = capture
                .full_output_path
                .as_ref()
                .map(|path| path.to_string_lossy().into_owned());
            state.dirty = true;
            flush_now(&mut state, &on_update);
        }

        let (output_text, details) = build_shell_output(&capture);
        let append_status = |status: String| -> String {
            if output_text.is_empty() {
                status
            } else {
                format!("{output_text}\n\n{status}")
            }
        };
        if capture.cancelled {
            return Err(shell_failure(
                append_status("Command aborted".into()),
                BashFailureKind::Cancelled,
                details,
            ));
        }
        if let Some(error) = &capture.execution_error {
            if error.code == ExecutionErrorCode::Timeout {
                let limit = match timeout {
                    Some(secs) => format!("after {secs}s"),
                    None => String::new(),
                };
                return Err(shell_failure(
                    append_status(format!("Command timed out {limit}")),
                    BashFailureKind::Timeout,
                    details,
                ));
            }
            return Err(shell_failure(
                error.to_string(),
                BashFailureKind::ToolFailed,
                details,
            ));
        }
        if let Some(code) = capture.exit_code {
            if code != 0 {
                return Err(shell_failure(
                    append_status(format!("Command exited with code {code}")),
                    BashFailureKind::CommandFailed,
                    details,
                ));
            }
        }
        let text = if output_text.is_empty() {
            "(no output)".to_string()
        } else {
            output_text
        };
        Ok(shell_result(text, details))
    }
}

/// 节流状态，在分块回调与最终冲刷之间共享。
struct ThrottleState {
    dirty: bool,
    flush_scheduled: bool,
    last_flush: Instant,
    latest_output: String,
    latest_truncation: Option<TruncationResult>,
    latest_full_path: Option<String>,
}

fn flush_now(state: &mut ThrottleState, on_update: &Arc<dyn Fn(ToolResultPartial) + Send + Sync>) {
    if !state.dirty {
        return;
    }
    state.dirty = false;
    state.last_flush = Instant::now();
    emit_update(
        on_update,
        state.latest_output.clone(),
        state.latest_truncation.clone(),
        state.latest_full_path.clone(),
    );
}

fn emit_update(
    on_update: &Arc<dyn Fn(ToolResultPartial) + Send + Sync>,
    output: String,
    truncation: Option<TruncationResult>,
    full_output_path: Option<String>,
) {
    let details = match (&truncation, &full_output_path) {
        (None, None) => serde_json::Value::Null,
        _ => {
            let details = BashToolDetails {
                truncation,
                full_output_path,
                exit_code: None,
                failure_kind: None,
            };
            serde_json::to_value(details).unwrap_or(serde_json::Value::Null)
        }
    };
    on_update(AgentToolResult {
        content: vec![TextContentOrImage::text(output)],
        details,
        ..Default::default()
    });
}

/// 由采集结果生成终止输出与明细，并追加截断续读提示。
///
/// PowerShell 工具共用该函数，保证被截断的尾部输出不会像完整输出那样被直接返回。
pub(crate) fn build_shell_output(capture: &ShellCaptureResult) -> (String, BashToolDetails) {
    let mut output_text = capture.output.clone();
    let details = if capture.truncated {
        let truncation = &capture.truncation;
        let start_line = truncation.total_lines.saturating_sub(truncation.output_lines) + 1;
        let end_line = truncation.total_lines;
        let path_str = capture
            .full_output_path
            .as_ref()
            .map(|path| path.to_string_lossy().into_owned());
        let full_output = path_str.as_deref().map_or_else(
            || "Full output unavailable".to_owned(),
            |path| format!("Full output: {path}"),
        );
        if truncation.last_line_partial {
            let last_line_size = format_size(capture.last_line_bytes);
            output_text.push_str(&format!(
                "\n\n[Showing last {} of line {end_line} (line is {last_line_size}). {full_output}]",
                format_size(truncation.output_bytes),
            ));
        } else if matches!(truncation.truncated_by, Some(TruncationLimit::Lines)) {
            output_text.push_str(&format!(
                "\n\n[Showing lines {start_line}-{end_line} of {}. {full_output}]",
                truncation.total_lines,
            ));
        } else {
            output_text.push_str(&format!(
                "\n\n[Showing lines {start_line}-{end_line} of {} ({} limit). {full_output}]",
                truncation.total_lines,
                format_size(DEFAULT_MAX_BYTES),
            ));
        }
        BashToolDetails {
            truncation: Some(capture.truncation.clone()),
            full_output_path: path_str,
            exit_code: capture.exit_code,
            failure_kind: None,
        }
    } else {
        BashToolDetails {
            truncation: None,
            full_output_path: None,
            exit_code: capture.exit_code,
            failure_kind: None,
        }
    };
    (output_text, details)
}

pub(crate) fn shell_result(output: String, details: BashToolDetails) -> AgentToolResult {
    AgentToolResult {
        content: vec![TextContentOrImage::text(output)],
        details: serde_json::to_value(details).unwrap_or(serde_json::Value::Null),
        ..Default::default()
    }
}

pub(crate) fn shell_failure(
    output: String,
    kind: BashFailureKind,
    mut details: BashToolDetails,
) -> AgentError {
    details.failure_kind = Some(kind);
    AgentError::StructuredTool(Box::new(shell_result(output, details)))
}

/// 校验并取出生效超时秒数。
fn resolve_timeout(
    timeout: Option<f64>,
    default_timeout: Option<f64>,
) -> Result<f64, AgentError> {
    let secs = timeout
        .or(default_timeout)
        .unwrap_or(DEFAULT_BASH_TIMEOUT_SECONDS);
    if !secs.is_finite() || secs <= 0.0 {
        return Err(AgentError::Tool(
            "Invalid timeout: must be a finite number of seconds".into(),
        ));
    }
    let max = 2_147_483_647.0 / 1000.0;
    if secs > max {
        return Err(AgentError::Tool(format!(
            "Invalid timeout: maximum is {max} seconds"
        )));
    }
    Ok(secs)
}

fn exec_err_to_agent(err: ExecutionError) -> AgentError {
    AgentError::Tool(err.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("1z-bash-test-{tag}-{}", crate::util::new_id("t")));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn noop() -> Arc<dyn Fn(ToolResultPartial) + Send + Sync> {
        Arc::new(|_| {})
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

    #[test]
    fn omitted_and_null_timeout_use_tool_default() {
        for params in [
            serde_json::json!({ "command": "noop" }),
            serde_json::json!({ "command": "noop", "timeout": null }),
        ] {
            let input: BashInput = serde_json::from_value(params).unwrap();
            assert_eq!(resolve_timeout(input.timeout, None).unwrap(), 120.0);
        }
    }

    #[test]
    fn effective_timeout_must_be_valid() {
        for invalid in [0.0, -1.0, f64::NAN, f64::INFINITY, 2_147_484.0] {
            assert!(resolve_timeout(Some(invalid), None).is_err());
            assert!(resolve_timeout(None, Some(invalid)).is_err());
            assert_eq!(resolve_timeout(Some(10.0), Some(invalid)).unwrap(), 10.0);
        }
    }

    /// 只有安装了 Git Bash 的 Windows 或 Unix 才会执行真实命令。
    fn bash_ready() -> bool {
        #[cfg(windows)]
        {
            crate::tools::env::git_bash_available()
        }
        #[cfg(not(windows))]
        {
            true
        }
    }

    #[tokio::test]
    async fn reports_plain_output_no_output_and_ansi_stripping() {
        if !bash_ready() {
            eprintln!("bash is not available; skipping bash tool test");
            return;
        }
        let dir = temp_dir("output");
        let env = Arc::new(WorkspaceEnv::new(dir.clone()));
        let tool = create_bash_tool(env, None);

        let result = tool
            .execute(
                "1",
                serde_json::json!({"command": "printf 'hello\\n'"}),
                CancellationToken::new(),
                noop(),
            )
            .await
            .unwrap();
        assert_eq!(text_of(&result), "hello\n");
        assert_eq!(result.details["exit_code"], 0);

        let result = tool
            .execute(
                "2",
                serde_json::json!({"command": "true"}),
                CancellationToken::new(),
                noop(),
            )
            .await
            .unwrap();
        assert_eq!(text_of(&result), "(no output)");

        let result = tool
            .execute(
                "3",
                serde_json::json!({"command": "printf '\\033[36mcyan\\033[39m\\n'"}),
                CancellationToken::new(),
                noop(),
            )
            .await
            .unwrap();
        assert_eq!(text_of(&result), "cyan\n");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn non_zero_exit_returns_structured_error_with_output() {
        if !bash_ready() {
            return;
        }
        let dir = temp_dir("exit");
        let env = Arc::new(WorkspaceEnv::new(dir.clone()));
        let tool = create_bash_tool(env, None);
        let err = tool
            .execute(
                "1",
                serde_json::json!({"command": "echo before-fail; exit 3"}),
                CancellationToken::new(),
                noop(),
            )
            .await
            .unwrap_err();
        let AgentError::StructuredTool(result) = err else {
            panic!("expected structured tool error");
        };
        assert_eq!(result.details["exit_code"], 3);
        assert_eq!(result.details["failure_kind"], "command_failed");
        let text = text_of(&result);
        assert!(text.contains("before-fail"), "{text}");
        assert!(text.contains("Command exited with code 3"), "{text}");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn timeout_and_cancellation_return_structured_errors() {
        if !bash_ready() {
            return;
        }
        let dir = temp_dir("stop");
        let env = Arc::new(WorkspaceEnv::new(dir.clone()));
        let tool = create_bash_tool(env, None);

        let err = tool
            .execute(
                "1",
                serde_json::json!({"command": "sleep 5", "timeout": 0.4}),
                CancellationToken::new(),
                noop(),
            )
            .await
            .unwrap_err();
        let AgentError::StructuredTool(result) = err else {
            panic!("expected structured timeout error");
        };
        assert_eq!(result.details["failure_kind"], "timeout");
        assert!(text_of(&result).contains("timed out"), "{}", text_of(&result));

        let signal = CancellationToken::new();
        let cancel = signal.clone();
        let canceller = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(200)).await;
            cancel.cancel();
        });
        let started = Instant::now();
        let err = tool
            .execute("2", serde_json::json!({"command": "sleep 5"}), signal, noop())
            .await
            .unwrap_err();
        let _ = canceller.await;
        assert!(started.elapsed() < Duration::from_secs(3));
        let AgentError::StructuredTool(result) = err else {
            panic!("expected structured cancelled error");
        };
        assert_eq!(result.details["failure_kind"], "cancelled");
        assert!(text_of(&result).contains("Command aborted"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn oversized_output_spills_to_temp_file_and_advertises_path() {
        if !bash_ready() {
            return;
        }
        let dir = temp_dir("spill");
        let env = Arc::new(WorkspaceEnv::new(dir.clone()));
        let tool = create_bash_tool(env, None);
        let result = tool
            .execute(
                "1",
                serde_json::json!({"command": "i=0; while [ $i -lt 3000 ]; do echo line$i; i=$((i+1)); done"}),
                CancellationToken::new(),
                noop(),
            )
            .await
            .unwrap();
        let text = text_of(&result);
        assert!(text.contains("[Showing lines"), "{text}");
        let path = result.details["full_output_path"].as_str().unwrap().to_string();
        assert!(text.contains(&format!("Full output: {path}")), "{text}");
        assert!(std::path::Path::new(&path).is_file());
        assert_eq!(result.details["truncation"]["truncated"], true);
        let _ = std::fs::remove_file(path);
        let _ = std::fs::remove_dir_all(dir);
    }
}
