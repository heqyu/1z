//! `fastsh` 工具：Windows 上通过本机安装的 fastsh 命令运行器执行 POSIX 命令。
//!
//! fastsh 的内建命令在进程内执行、无需启动子进程，因此在已安装时比拉起
//! bash / powershell 更快。

use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use rpi_ai::types::{Schema, Tool};
use tokio::io::AsyncReadExt;
use tokio_util::sync::CancellationToken;

use crate::engine::{AgentError, AgentTool, AgentToolResult, TextContentOrImage, ToolResultPartial};

use super::truncate::{
    truncate_tail, TruncationOptions, TruncationResult, DEFAULT_MAX_BYTES, DEFAULT_MAX_LINES,
};

/// 名称：在本机安装了 fastsh 时，替代 bash/powershell 的 Shell 工具名。
pub const FASTSH_TOOL: &str = "fastsh";

/// fastsh 命令的默认截止时间（秒）。
const DEFAULT_FASTSH_TIMEOUT_SECONDS: f64 = 120.0;

/// 把流式部分输出推给界面的节流间隔。
const FASTSH_UPDATE_THROTTLE: Duration = Duration::from_millis(600);

/// 定位本机安装的 fastsh 可执行文件。
///
/// 顺序：`1Z_FASTSH_PATH` 覆盖 → `%LOCALAPPDATA%\fastsh\fastsh.exe`（每用户默认安装）
/// → `%USERPROFILE%\.local\bin\fastsh.exe` → `PATH` 上的 `fastsh.exe` / `fastsh`。
pub fn find_fastsh() -> Option<PathBuf> {
    if let Some(path) = std::env::var_os("1Z_FASTSH_PATH") {
        let path = PathBuf::from(path);
        if path.is_file() {
            return Some(path);
        }
    }
    if let Some(local) = std::env::var_os("LOCALAPPDATA") {
        let candidate = PathBuf::from(local).join("fastsh").join("fastsh.exe");
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    if let Some(home) = std::env::var_os("USERPROFILE") {
        let candidate = PathBuf::from(home)
            .join(".local")
            .join("bin")
            .join("fastsh.exe");
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        for name in ["fastsh.exe", "fastsh"] {
            let candidate = dir.join(name);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

/// 本平台的 Shell 工具是否走 fastsh（Windows 且已安装 fastsh）。
pub fn fastsh_available() -> bool {
    #[cfg(windows)]
    {
        static AVAILABLE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *AVAILABLE.get_or_init(|| find_fastsh().is_some())
    }
    #[cfg(not(windows))]
    {
        false
    }
}

#[derive(Debug, serde::Deserialize)]
struct FastshInput {
    command: String,
    #[serde(default)]
    #[allow(dead_code)]
    description: Option<String>,
    #[serde(default)]
    timeout: Option<f64>,
}

/// `fastsh` Shell 工具：在工作区内经 `fastsh run` 执行 POSIX/bash 命令。
pub struct FastshTool {
    schema: Tool,
    exe: PathBuf,
    cwd: PathBuf,
}

impl FastshTool {
    pub fn new(exe: PathBuf, cwd: PathBuf) -> FastshTool {
        let description = format!(
            "Execute a command through fastsh, a native Windows command runner with a subset of shell syntax. \
Avoid shell for/while loops and other reserved words. Use a pipeline or a small script for iteration. \
Builtins (rg, fd, awk, jq, sed, diff, wc, outline, slice, ls, echo, sleep, ...) run in-process \
without spawning processes; other commands run as isolated external processes. Use POSIX syntax \
and pipelines rather than PowerShell cmdlets. Returns stdout and stderr. Output is truncated to \
the last {DEFAULT_MAX_LINES} lines or {}KB (whichever is hit first). Defaults to a \
{DEFAULT_FASTSH_TIMEOUT_SECONDS}-second timeout; pass `timeout` in seconds to override it. A non-zero \
exit code is a command result: probe commands such as grep (no match) legitimately return 1; read \
the output before deciding whether to retry. Always pass `description`: a concise 5-10 word \
summary of the command's purpose.",
            DEFAULT_MAX_BYTES / 1024
        );
        let schema = Tool {
            name: FASTSH_TOOL.to_string(),
            description,
            parameters: Schema::new(serde_json::json!({
                "type": "object",
                "properties": {
                    "command": {
                        "type": "string",
                        "description": "POSIX/bash command to run through fastsh."
                    },
                    "description": {
                        "type": "string",
                        "description": "Brief 5-10 word summary of what this command does, shown in the collapsed tool row."
                    },
                    "timeout": {
                        "type": "number",
                        "description": format!("Timeout in seconds (optional, defaults to {DEFAULT_FASTSH_TIMEOUT_SECONDS} seconds).")
                    }
                },
                "required": ["command"],
                "additionalProperties": false
            })),
            constrained_sampling: None,
        };
        FastshTool { schema, exe, cwd }
    }
}

fn combined_output(stdout: &[u8], stderr: &[u8]) -> String {
    let out = String::from_utf8_lossy(stdout)
        .trim_end_matches(['\r', '\n'])
        .to_string();
    let err = String::from_utf8_lossy(stderr)
        .trim_end_matches(['\r', '\n'])
        .to_string();
    if err.is_empty() {
        out
    } else if out.is_empty() {
        err
    } else {
        format!("{out}\n{err}")
    }
}

fn emit_fastsh_update(on_update: &Arc<dyn Fn(ToolResultPartial) + Send + Sync>, output: &str) {
    if output.is_empty() {
        return;
    }
    on_update(AgentToolResult {
        content: vec![TextContentOrImage::text(output)],
        ..Default::default()
    });
}

fn truncate_fastsh_output(output: &str) -> (String, Option<TruncationResult>) {
    let result = truncate_tail(output, TruncationOptions::default());
    if !result.truncated {
        return (output.to_string(), None);
    }
    let mut text = result.content.clone();
    text.push_str(&format!(
        "\n\n[Showing the last {} of {} lines (output capped at {} lines / {}KB).]",
        result.output_lines,
        result.total_lines,
        result.max_lines,
        result.max_bytes / 1024
    ));
    (text, Some(result))
}

fn fastsh_error(text: String, mut details: serde_json::Value, kind: &str) -> AgentError {
    details["failure_kind"] = serde_json::Value::String(kind.to_string());
    AgentError::StructuredTool(Box::new(AgentToolResult {
        content: vec![TextContentOrImage::text(text)],
        details,
        ..Default::default()
    }))
}

/// 结束 fastsh 进程及其派生的全部子进程。
async fn kill_child_tree(child: &mut tokio::process::Child) {
    #[cfg(windows)]
    if let Some(pid) = child.id() {
        let mut kill = tokio::process::Command::new("taskkill");
        kill.args(["/F", "/T", "/PID", &pid.to_string()])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        kill.creation_flags(0x0800_0000);
        let _ = kill.status().await;
    }
    let _ = tokio::time::timeout(Duration::from_secs(2), child.wait()).await;
    let _ = child.kill().await;
}

#[async_trait]
impl AgentTool for FastshTool {
    fn schema(&self) -> &Tool {
        &self.schema
    }

    fn label(&self) -> &str {
        FASTSH_TOOL
    }

    async fn execute(
        &self,
        _tool_call_id: &str,
        params: serde_json::Value,
        signal: CancellationToken,
        on_update: Arc<dyn Fn(ToolResultPartial) + Send + Sync>,
    ) -> Result<AgentToolResult, AgentError> {
        let input: FastshInput = serde_json::from_value(params)
            .map_err(|err| AgentError::Validation(format!("fastsh input invalid: {err}")))?;
        if input.command.trim().is_empty() {
            return Err(AgentError::Validation(
                "fastsh: `command` must not be empty".into(),
            ));
        }
        let timeout = input.timeout.unwrap_or(DEFAULT_FASTSH_TIMEOUT_SECONDS);
        if !timeout.is_finite() || timeout <= 0.0 {
            return Err(AgentError::Validation(
                "fastsh: `timeout` must be a positive number of seconds".into(),
            ));
        }
        let timeout_ms = (timeout * 1000.0).round().clamp(100.0, 86_400_000.0) as u64;

        let mut cmd = tokio::process::Command::new(&self.exe);
        cmd.arg("run")
            .arg("--cwd")
            .arg(&self.cwd)
            .arg("-q")
            .arg("--timeout-ms")
            .arg(timeout_ms.to_string())
            .arg(&input.command)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        #[cfg(windows)]
        cmd.creation_flags(0x0800_0000);

        let mut child = cmd.spawn().map_err(|err| {
            AgentError::Tool(format!("无法启动 fastsh（{}）：{err}", self.exe.display()))
        })?;
        let mut stdout = child.stdout.take();
        let mut stderr = child.stderr.take();
        let mut out_buf: Vec<u8> = Vec::new();
        let mut err_buf: Vec<u8> = Vec::new();
        let mut out_done = stdout.is_none();
        let mut err_done = stderr.is_none();
        let mut status: Option<std::process::ExitStatus> = None;
        let mut cancelled = false;
        let mut last_emit = Instant::now();
        let mut out_chunk = [0u8; 8192];
        let mut err_chunk = [0u8; 8192];

        loop {
            if status.is_some() && out_done && err_done {
                break;
            }
            tokio::select! {
                biased;
                _ = signal.cancelled(), if status.is_none() => {
                    cancelled = true;
                    break;
                }
                read = async {
                    match stdout.as_mut() {
                        Some(stream) => stream.read(&mut out_chunk).await,
                        None => Ok(0),
                    }
                }, if !out_done => {
                    match read {
                        Ok(0) | Err(_) => {
                            out_done = true;
                            stdout = None;
                        }
                        Ok(count) => out_buf.extend_from_slice(&out_chunk[..count]),
                    }
                }
                read = async {
                    match stderr.as_mut() {
                        Some(stream) => stream.read(&mut err_chunk).await,
                        None => Ok(0),
                    }
                }, if !err_done => {
                    match read {
                        Ok(0) | Err(_) => {
                            err_done = true;
                            stderr = None;
                        }
                        Ok(count) => err_buf.extend_from_slice(&err_chunk[..count]),
                    }
                }
                result = child.wait(), if status.is_none() => {
                    status = Some(result.map_err(|err| {
                        AgentError::Tool(format!("fastsh wait failed: {err}"))
                    })?);
                }
            }
            if last_emit.elapsed() >= FASTSH_UPDATE_THROTTLE {
                last_emit = Instant::now();
                let partial = combined_output(&out_buf, &err_buf);
                emit_fastsh_update(&on_update, &partial);
            }
        }

        if cancelled {
            let output = combined_output(&out_buf, &err_buf);
            kill_child_tree(&mut child).await;
            emit_fastsh_update(&on_update, &output);
            let text = if output.is_empty() {
                "Command aborted".to_string()
            } else {
                format!("{output}\n\nCommand aborted")
            };
            return Err(fastsh_error(
                text,
                serde_json::json!({ "fastsh": true }),
                "cancelled",
            ));
        }

        let status = match status {
            Some(status) => status,
            None => child
                .wait()
                .await
                .map_err(|err| AgentError::Tool(format!("fastsh wait failed: {err}")))?,
        };
        let output = combined_output(&out_buf, &err_buf);
        emit_fastsh_update(&on_update, &output);
        let exit_code = status.code();
        let (mut text, truncation) = truncate_fastsh_output(&output);
        let mut details = serde_json::json!({
            "fastsh": true,
            "exit_code": exit_code,
        });
        if let Some(truncation) = &truncation {
            details["truncation"] = serde_json::to_value(truncation).unwrap_or_default();
        }
        let with_status = |status: String| {
            if text.is_empty() {
                status
            } else {
                format!("{text}\n\n{status}")
            }
        };
        if let Some(code) = exit_code {
            if code == 124 {
                let body = with_status(format!("Command timed out after {timeout}s"));
                return Err(fastsh_error(body, details, "timeout"));
            }
            if code != 0 {
                let body = with_status(format!("Command exited with code {code}"));
                return Err(fastsh_error(body, details, "command_failed"));
            }
        } else if !status.success() {
            let body = with_status("Command terminated abnormally".to_string());
            return Err(fastsh_error(body, details, "tool_failed"));
        }
        if text.is_empty() {
            text = "(no output)".to_string();
        }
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
    async fn runs_commands_reports_failures_and_cancels() {
        let Some(exe) = find_fastsh() else {
            eprintln!("fastsh is not installed; skipping fastsh tool test");
            return;
        };
        let dir =
            std::env::temp_dir().join(format!("1z-fastsh-test-{}", crate::util::new_id("t")));
        std::fs::create_dir_all(&dir).unwrap();
        let tool = FastshTool::new(exe, dir.clone());
        let noop: Arc<dyn Fn(ToolResultPartial) + Send + Sync> = Arc::new(|_| {});
        let signal = CancellationToken::new();

        // 进程内建命令、管道与工作目录。
        std::fs::write(dir.join("probe.txt"), "hello").unwrap();
        let result = tool
            .execute(
                "1",
                serde_json::json!({"command": "echo hi-fastsh; ls -1 | head -5"}),
                signal.clone(),
                noop.clone(),
            )
            .await
            .unwrap();
        let text = result_text(&result);
        assert!(text.contains("hi-fastsh"), "{text}");
        assert!(text.contains("probe.txt"), "{text}");
        assert_eq!(result.details["exit_code"], 0);

        // 非零退出保留输出并以结构化错误回报退出码。
        let err = tool
            .execute(
                "2",
                serde_json::json!({"command": "echo before-fail; exit 3"}),
                signal.clone(),
                noop.clone(),
            )
            .await
            .unwrap_err();
        let AgentError::StructuredTool(result) = err else {
            panic!("expected structured tool error");
        };
        assert_eq!(result.details["exit_code"], 3);
        assert_eq!(result.details["failure_kind"], "command_failed");
        let text = result_text(&result);
        assert!(text.contains("before-fail"), "{text}");
        assert!(text.contains("Command exited with code 3"), "{text}");

        // 超时：fastsh 以 124 退出。
        let err = tool
            .execute(
                "3",
                serde_json::json!({"command": "sleep 5", "timeout": 0.3}),
                signal.clone(),
                noop.clone(),
            )
            .await
            .unwrap_err();
        let AgentError::StructuredTool(result) = err else {
            panic!("expected structured tool error");
        };
        assert_eq!(result.details["failure_kind"], "timeout");
        assert!(result_text(&result).contains("timed out"));

        // 参数校验。
        assert!(tool
            .execute(
                "4",
                serde_json::json!({"command": "  "}),
                signal.clone(),
                noop.clone()
            )
            .await
            .is_err());
        assert!(tool
            .execute(
                "5",
                serde_json::json!({"command": "echo hi", "timeout": 0}),
                signal.clone(),
                noop.clone()
            )
            .await
            .is_err());

        // 取消会及时结束命令。
        let cancel_signal = CancellationToken::new();
        let cancel = cancel_signal.clone();
        let canceller = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(150)).await;
            cancel.cancel();
        });
        let started = Instant::now();
        let err = tool
            .execute(
                "6",
                serde_json::json!({"command": "sleep 5"}),
                cancel_signal,
                noop,
            )
            .await
            .unwrap_err();
        let _ = canceller.await;
        assert!(started.elapsed() < Duration::from_secs(3));
        let AgentError::StructuredTool(result) = err else {
            panic!("expected structured tool error");
        };
        assert_eq!(result.details["failure_kind"], "cancelled");
        assert!(result_text(&result).contains("Command aborted"));

        let _ = std::fs::remove_dir_all(dir);
    }
}
