//! 内置 `powershell` 工具（Windows）：把脚本落盘再用 `-EncodedCommand` 包装执行。
//!
//! 用户脚本以 UTF-8 BOM 原样写入独占临时目录下的 `script.ps1`，包装命令只负责设置
//! 进度偏好、切换 UTF-8 输出并用 AST 注入退出码捕获，因此 `using`、`param` 等必须
//! 位于首行的语句保持原位。无论成功、失败、超时还是取消，临时目录都会删除。

use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
use base64::{engine::general_purpose::STANDARD, Engine as _};
use rpi_ai::types::{Schema, Tool};
use serde::Deserialize;
use tokio_util::sync::CancellationToken;

use crate::engine::{AgentError, AgentTool, AgentToolResult, ToolResultPartial};

use super::bash::{build_shell_output, shell_failure, shell_result, BashFailureKind};
use super::env::WorkspaceEnv;
use super::error::ExecutionErrorCode;
use super::shell_capture::{execute_shell_with_capture, ShellCaptureOptions, ShellCaptureResult};

/// 钉住 PowerShell 解释器的环境变量。
const PROGRAM_OVERRIDE_ENV: &str = "ONEZ_POWERSHELL_PATH";

/// `powershell` 输入参数。
#[derive(Debug, Clone, Deserialize)]
pub struct PowerShellInput {
    /// 待执行的 PowerShell 命令。
    pub command: String,
    /// 命令用途的 5–10 词摘要。
    #[serde(default)]
    #[allow(dead_code)]
    pub description: Option<String>,
    /// 超时秒数。
    #[serde(default)]
    pub timeout: Option<f64>,
}

/// 内置 `powershell` 工具。
pub struct PowerShellTool {
    schema: Tool,
    env: Arc<WorkspaceEnv>,
}

/// 构造 `powershell` 工具。
pub fn create_powershell_tool(env: Arc<WorkspaceEnv>) -> Arc<dyn AgentTool> {
    let schema = Tool {
        name: "powershell".to_string(),
        description: "Execute a PowerShell command on Windows. Returns stdout and stderr. \
                      Prefer bash for file/text work; use this only for PowerShell object \
                      operations (registry, COM/WMI, scheduled tasks, .NET). Always pass \
                      `description`: a concise 5-10 word summary of the command's purpose; hosts \
                      show it in the collapsed tool row."
            .to_string(),
        parameters: Schema::new(serde_json::json!({
            "type": "object",
            "properties": {
                "command": {
                    "type": "string",
                    "description": "PowerShell command to execute on Windows."
                },
                "description": {
                    "type": "string",
                    "description": "Brief description of what this command does (5–10 words), shown in the collapsed tool row. Optional; the host falls back to the command text when omitted."
                },
                "timeout": {
                    "type": "number",
                    "description": "Timeout in seconds (optional)."
                }
            },
            "required": ["command"],
            "additionalProperties": false
        })),
        constrained_sampling: None,
    };
    Arc::new(PowerShellTool { schema, env })
}

/// 按固定顺序解析解释器：环境变量覆盖 → `PATH` 上的 `pwsh.exe` →
/// `%ProgramFiles%\PowerShell\7\pwsh.exe` → `powershell.exe`。
///
/// 纯函数，便于在任意宿主系统上验证解析顺序。
fn resolve_powershell_program(
    program_override: Option<&str>,
    program_files: Option<&str>,
    path: Option<&str>,
) -> PathBuf {
    if let Some(program) = program_override
        .map(str::trim)
        .filter(|program| !program.is_empty())
    {
        return PathBuf::from(program);
    }
    if let Some(path) = path {
        for dir in std::env::split_paths(path) {
            let candidate = dir.join("pwsh.exe");
            if candidate.is_file() {
                return candidate;
            }
        }
    }
    if let Some(program_files) = program_files {
        let candidate = PathBuf::from(program_files).join("PowerShell/7/pwsh.exe");
        if candidate.is_file() {
            return candidate;
        }
    }
    PathBuf::from("powershell.exe")
}

/// 包装命令：关闭进度流噪声，尽力把控制台输出切到 UTF-8，再运行内嵌的退出码捕获
/// 并点源落盘脚本。用户脚本本身从不拼进这段文本。
fn build_wrapper_command(script_path: &str) -> String {
    let escaped = script_path.replace('\'', "\u{27}\u{27}");
    let prepare = include_str!("powershell_status.ps1");
    format!(
        "$ProgressPreference='SilentlyContinue'; try {{ [Console]::OutputEncoding=[System.Text.Encoding]::UTF8 }} catch {{}}; & {{{prepare}}} '{escaped}'\n. '{escaped}'"
    )
}

/// 把用户脚本原样写入文件，前置 UTF-8 BOM 让 Windows PowerShell 5.1 按 UTF-8 解码。
fn build_staged_script(command: &str) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(command.len() + 3);
    bytes.extend_from_slice(&[0xEF, 0xBB, 0xBF]);
    bytes.extend_from_slice(command.as_bytes());
    bytes
}

#[async_trait]
impl AgentTool for PowerShellTool {
    fn schema(&self) -> &Tool {
        &self.schema
    }

    fn label(&self) -> &str {
        "powershell"
    }

    async fn execute(
        &self,
        _tool_call_id: &str,
        params: serde_json::Value,
        signal: CancellationToken,
        _on_update: Arc<dyn Fn(ToolResultPartial) + Send + Sync>,
    ) -> Result<AgentToolResult, AgentError> {
        if !cfg!(windows) {
            return Err(AgentError::Tool(
                "PowerShell tool is only available on Windows".into(),
            ));
        }
        let input: PowerShellInput = serde_json::from_value(params)
            .map_err(|err| AgentError::Validation(format!("powershell input invalid: {err}")))?;
        // 落盘目录归本工具所有，因此收尾时可直接整体删除。
        let staged_dir = self
            .env
            .create_temp_dir("onez-ps-")
            .await
            .map_err(|err| AgentError::Tool(format!("create staged PowerShell directory: {err}")))?;
        let staged_path = staged_dir.join("script.ps1");
        if let Err(error) = self
            .env
            .write_file(&staged_path, &build_staged_script(&input.command), &signal)
            .await
        {
            self.env.remove(&staged_dir, true).await;
            return Err(AgentError::Tool(format!(
                "stage PowerShell script: {error}"
            )));
        }
        let script = build_wrapper_command(&staged_path.to_string_lossy());
        let utf16: Vec<u8> = script.encode_utf16().flat_map(u16::to_le_bytes).collect();
        let encoded = STANDARD.encode(utf16);
        let program = if cfg!(windows) {
            resolve_powershell_program(
                std::env::var(PROGRAM_OVERRIDE_ENV).ok().as_deref(),
                std::env::var("ProgramFiles").ok().as_deref(),
                std::env::var("PATH").ok().as_deref(),
            )
        } else {
            PathBuf::from("powershell.exe")
        };
        let outcome = execute_shell_with_capture(
            &self.env,
            &encoded,
            ShellCaptureOptions {
                shell: Some((
                    program,
                    vec![
                        "-NoLogo".into(),
                        "-NoProfile".into(),
                        "-NonInteractive".into(),
                        "-ExecutionPolicy".into(),
                        "Bypass".into(),
                        "-EncodedCommand".into(),
                    ],
                )),
                cwd: Some(self.env.cwd().to_path_buf()),
                env: None,
                inherit_env: true,
                timeout: input.timeout,
                cancel: Some(&signal),
                on_chunk: None,
                return_execution_errors: true,
            },
        )
        .await;
        // 包装命令同步点源该文件，采集返回后即不再需要；清理必须在传播执行错误之前完成，
        // 且不受调用方取消信号影响，否则被取消的调用会把脚本留在临时目录里。
        self.env.remove(&staged_dir, true).await;
        let capture = outcome.map_err(|err| AgentError::Tool(err.to_string()))?;
        capture_result(&capture)
    }
}

/// 由一次采集结果生成终止结果；与 `execute` 分开以便不依赖真实 PowerShell 验证。
fn capture_result(capture: &ShellCaptureResult) -> Result<AgentToolResult, AgentError> {
    let (mut output, details) = build_shell_output(capture);
    let (status, kind) = if capture.cancelled {
        (
            "PowerShell command aborted".into(),
            BashFailureKind::Cancelled,
        )
    } else if let Some(error) = &capture.execution_error {
        let kind = if error.code == ExecutionErrorCode::Timeout {
            BashFailureKind::Timeout
        } else {
            BashFailureKind::ToolFailed
        };
        (error.to_string(), kind)
    } else if let Some(code) = capture.exit_code.filter(|code| *code != 0) {
        (
            format!("PowerShell exited with code {code}"),
            BashFailureKind::CommandFailed,
        )
    } else {
        if output.trim().is_empty() {
            output = "(no output)".into();
        }
        return Ok(shell_result(output, details));
    };
    if !output.trim().is_empty() {
        output.push_str("\n\n");
        output.push_str(&status);
    } else {
        output = status;
    }
    Err(shell_failure(output, kind, details))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::TextContentOrImage;
    use crate::tools::error::ExecutionError;
    use crate::tools::truncate::{truncate_tail, TruncationOptions};
    use std::path::Path;

    fn truncated_capture() -> ShellCaptureResult {
        let big = format!("{}\nlast line\n", "x".repeat(60 * 1024));
        let truncation = truncate_tail(&big, TruncationOptions::default());
        assert!(truncation.truncated, "fixture must truncate");
        ShellCaptureResult {
            output: truncation.content.clone(),
            truncation,
            full_output_path: Some(PathBuf::from("C:/temp/pwsh.log")),
            last_line_bytes: "last line".len(),
            exit_code: Some(0),
            cancelled: false,
            truncated: true,
            execution_error: None,
        }
    }

    #[test]
    fn truncated_capture_keeps_notice_and_details() {
        let result = capture_result(&truncated_capture()).expect("clean exit is a success result");
        let text = match result.content.first() {
            Some(TextContentOrImage::Text(text)) => text.text.clone(),
            other => panic!("expected one text block, got {other:?}"),
        };
        assert!(text.contains("[Showing"), "notice missing: {text}");
        assert!(text.contains("Full output: C:/temp/pwsh.log"));
        assert_eq!(result.details["full_output_path"], "C:/temp/pwsh.log");
        assert_eq!(result.details["truncation"]["truncated"], true);
        assert_eq!(result.details["exit_code"], 0);
    }

    #[test]
    fn truncated_failures_keep_output_and_structured_details() {
        for (exit_code, cancelled, execution_error, kind, status) in [
            (
                Some(7),
                false,
                None,
                "command_failed",
                "PowerShell exited with code 7",
            ),
            (None, true, None, "cancelled", "PowerShell command aborted"),
            (
                None,
                false,
                Some(ExecutionError::timeout(2)),
                "timeout",
                "command timed out after 2s",
            ),
            (
                None,
                false,
                Some(ExecutionError::new(
                    ExecutionErrorCode::Io,
                    "shell disconnected",
                )),
                "tool_failed",
                "shell disconnected",
            ),
        ] {
            let capture = ShellCaptureResult {
                exit_code,
                cancelled,
                execution_error,
                ..truncated_capture()
            };
            let Err(AgentError::StructuredTool(result)) = capture_result(&capture) else {
                panic!("expected structured {kind} error");
            };
            let Some(TextContentOrImage::Text(text)) = result.content.first() else {
                panic!("expected captured text for {kind}");
            };
            assert!(text.text.contains("last line"));
            assert!(text.text.contains("Full output: C:/temp/pwsh.log"));
            assert!(text.text.ends_with(status));
            assert_eq!(result.details["truncation"]["truncated"], true);
            assert_eq!(result.details["full_output_path"], "C:/temp/pwsh.log");
            assert_eq!(result.details["failure_kind"], kind);
            assert_eq!(
                result
                    .details
                    .get("exit_code")
                    .and_then(serde_json::Value::as_i64),
                exit_code.map(i64::from)
            );
        }
    }

    #[test]
    fn untruncated_capture_is_unchanged() {
        let truncation = truncate_tail("plain output\n", TruncationOptions::default());
        let capture = ShellCaptureResult {
            output: truncation.content.clone(),
            truncation,
            full_output_path: None,
            last_line_bytes: 0,
            exit_code: Some(0),
            cancelled: false,
            truncated: false,
            execution_error: None,
        };
        let result = capture_result(&capture).expect("clean exit is a success result");
        let text = match result.content.first() {
            Some(TextContentOrImage::Text(text)) => text.text.clone(),
            other => panic!("expected one text block, got {other:?}"),
        };
        assert_eq!(text, "plain output\n");
        assert!(result.details.get("truncation").is_none());
        assert!(result.details.get("full_output_path").is_none());
    }

    fn temp_dir() -> PathBuf {
        let dir = std::env::temp_dir().join(format!("1z-ps-test-{}", crate::util::new_id("t")));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn touch(dir: &Path, name: &str) -> PathBuf {
        std::fs::create_dir_all(dir).unwrap();
        let file = dir.join(name);
        std::fs::write(&file, b"").unwrap();
        file
    }

    #[test]
    fn path_pwsh_wins_over_fixed_location_and_51_fallback() {
        let tmp = temp_dir();
        let on_path = tmp.join("scoop").join("shims");
        let pwsh = touch(&on_path, "pwsh.exe");
        let program_files = tmp.join("pf");
        let fixed = touch(&program_files.join("PowerShell").join("7"), "pwsh.exe");
        let path = on_path.to_string_lossy().into_owned();
        let pf = program_files.to_string_lossy().into_owned();
        assert_eq!(
            resolve_powershell_program(None, Some(&pf), Some(&path)),
            pwsh
        );
        assert_eq!(resolve_powershell_program(None, Some(&pf), None), fixed);
        assert_eq!(
            resolve_powershell_program(None, Some(&pf), Some("")),
            fixed
        );
        let missing = tmp.join("no-such-program-files");
        assert_eq!(
            resolve_powershell_program(None, Some(&missing.to_string_lossy()), None),
            PathBuf::from("powershell.exe")
        );
        assert_eq!(
            resolve_powershell_program(None, None, None),
            PathBuf::from("powershell.exe")
        );
        let _ = std::fs::remove_dir_all(tmp);
    }

    #[test]
    fn program_override_wins_over_path_and_fixed_install() {
        let pinned = PathBuf::from("C:\\Program Files\\WindowsPowerShell\\v1.0\\powershell.exe");
        assert_eq!(
            resolve_powershell_program(
                Some(&pinned.to_string_lossy()),
                Some("C:\\PF"),
                Some("C:\\bin")
            ),
            pinned
        );
        // 空白覆盖不算钉住，仍按正常顺序解析。
        assert_eq!(
            resolve_powershell_program(Some("   "), Some("C:\\PF"), Some("C:\\bin")),
            PathBuf::from("powershell.exe")
        );
    }

    #[test]
    fn empty_path_entries_do_not_shadow_powershell() {
        let tmp = temp_dir();
        let empty = tmp.join("empty");
        std::fs::create_dir_all(&empty).unwrap();
        let path = empty.to_string_lossy().into_owned();
        assert_eq!(
            resolve_powershell_program(None, Some(&path), None),
            PathBuf::from("powershell.exe")
        );
        let _ = std::fs::remove_dir_all(tmp);
    }

    /// `using` 必须是第一条语句，`param` 必须是脚本块中第一个可执行记号；
    /// 通过独立文件间接执行保证脚本原文不被改写。
    const USING_SCRIPT: &str = "using namespace System.Text\n[StringBuilder]::new().GetType().Name\n";
    const PARAM_SCRIPT: &str = "param([string]$Name='ok')\nWrite-Output $Name\n";

    #[test]
    fn wrapper_never_inlines_the_user_script() {
        for script in [USING_SCRIPT, PARAM_SCRIPT] {
            let wrapper = build_wrapper_command("C:\\temp\\x.ps1");
            assert!(
                !wrapper.contains(script.trim_end()),
                "the user script must not be inlined into the wrapper: {wrapper}"
            );
        }
    }

    #[test]
    fn wrapper_sets_progress_preference_and_utf8_then_dot_sources_script() {
        let wrapper = build_wrapper_command("C:\\temp\\it's\\x.ps1");
        assert!(
            wrapper.starts_with("$ProgressPreference='SilentlyContinue';"),
            "{wrapper}"
        );
        let encoding = wrapper
            .find("[Console]::OutputEncoding=[System.Text.Encoding]::UTF8")
            .unwrap_or_else(|| panic!("wrapper must request UTF-8 output: {wrapper}"));
        let script = wrapper
            .find(". 'C:\\temp\\it''s\\x.ps1'")
            .unwrap_or_else(|| panic!("wrapper must dot-source the escaped path: {wrapper}"));
        assert!(encoding < script, "{wrapper}");
    }

    #[test]
    fn staged_script_is_written_verbatim_with_utf8_bom() {
        for script in [USING_SCRIPT, PARAM_SCRIPT] {
            let staged = build_staged_script(script);
            assert!(staged.starts_with(b"\xEF\xBB\xBF"), "BOM required for 5.1");
            assert_eq!(&staged[3..], script.as_bytes());
        }
    }

    #[test]
    fn encoded_command_round_trips_to_the_wrapper() {
        let wrapper = build_wrapper_command("C:\\temp\\x.ps1");
        let utf16: Vec<u8> = wrapper.encode_utf16().flat_map(u16::to_le_bytes).collect();
        let encoded = STANDARD.encode(utf16);
        let bytes = STANDARD.decode(&encoded).unwrap();
        let units: Vec<u16> = bytes
            .as_chunks::<2>()
            .0
            .iter()
            .map(|chunk| u16::from_le_bytes(*chunk))
            .collect();
        assert_eq!(String::from_utf16(&units).unwrap(), wrapper);
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn runs_script_with_first_line_param_and_cleans_stage_dir() {
        let dir = temp_dir();
        let env = Arc::new(WorkspaceEnv::new(dir.clone()));
        let tool = create_powershell_tool(env);
        let noop: Arc<dyn Fn(ToolResultPartial) + Send + Sync> = Arc::new(|_| {});
        let result = tool
            .execute(
                "1",
                serde_json::json!({"command": "param([string]$Name='ok')\nWrite-Output $Name"}),
                CancellationToken::new(),
                noop.clone(),
            )
            .await
            .unwrap();
        let text = result
            .content
            .iter()
            .filter_map(|block| match block {
                TextContentOrImage::Text(text) => Some(text.text.clone()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert_eq!(text.trim(), "ok", "{text}");

        let leftovers: Vec<_> = std::fs::read_dir(std::env::temp_dir())
            .unwrap()
            .filter_map(Result::ok)
            .filter(|entry| entry.file_name().to_string_lossy().starts_with("onez-ps-"))
            .collect();
        assert!(leftovers.is_empty(), "stage directories left behind: {leftovers:?}");

        let err = tool
            .execute(
                "2",
                serde_json::json!({"command": "cmd /c exit 4"}),
                CancellationToken::new(),
                noop,
            )
            .await
            .unwrap_err();
        let AgentError::StructuredTool(result) = err else {
            panic!("expected structured failure");
        };
        assert_eq!(result.details["failure_kind"], "command_failed");
        assert_eq!(result.details["exit_code"], 4);
        let _ = std::fs::remove_dir_all(dir);
    }
}
