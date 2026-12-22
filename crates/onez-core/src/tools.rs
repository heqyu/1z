//! Custom agent tools provided by 1z on top of the pi-rust built-ins.
//!
//! `memory_read` / `memory_write` / `memory_delete` / `memory_list` implement CodeBuddy-style
//! project and user memory (`MEMORY.md` index plus frontmatter topic files).
//! `todo_write` maintains the session's structured task list shown in the Overview panel.
//! `fastsh` runs POSIX/bash commands through the locally installed
//! [fastsh](https://github.com/) command runner on Windows, replacing the slower
//! bash/powershell subprocess tools there when available.
//! `web_search` queries an external search API for up-to-date information when one is
//! configured through environment variables. The implementation is retained, but the tool is
//! currently not registered with agents.

use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use rpi_agent::types::TextContentOrImage;
use rpi_agent::{AgentError, AgentTool, AgentToolResult, ToolResultPartial};
use rpi_ai::types::{Schema, Tool};
use rpi_tools::truncate::{
    truncate_tail, TruncationOptions, TruncationResult, DEFAULT_MAX_BYTES, DEFAULT_MAX_LINES,
};
use tokio::io::AsyncReadExt;
use tokio_util::sync::CancellationToken;

use crate::memory::{
    delete_memory, list_memory_files, read_memory, write_memory, MemoryScope,
};

/// Names of the memory tools.
pub const MEMORY_READ_TOOL: &str = "memory_read";
pub const MEMORY_WRITE_TOOL: &str = "memory_write";
pub const MEMORY_DELETE_TOOL: &str = "memory_delete";
pub const MEMORY_LIST_TOOL: &str = "memory_list";

/// Name of the fastsh-backed shell tool used on Windows when fastsh is installed.
pub const FASTSH_TOOL: &str = "fastsh";

/// Default deadline for fastsh commands, in seconds.
const DEFAULT_FASTSH_TIMEOUT_SECONDS: f64 = 120.0;

/// Throttle for streaming partial fastsh output to the live tool row.
const FASTSH_UPDATE_THROTTLE: Duration = Duration::from_millis(600);

/// Locates the locally installed `fastsh` executable.
///
/// Order: `1Z_FASTSH_PATH` override → `%LOCALAPPDATA%\fastsh\fastsh.exe` (default per-user
/// install) → `%USERPROFILE%\.local\bin\fastsh.exe` → `fastsh.exe` / `fastsh` on `PATH`.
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

/// Whether the shell tool on this platform runs through fastsh (Windows + fastsh installed).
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

/// The `fastsh` shell tool: runs a POSIX/bash command through `fastsh run` in the workspace.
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
        FastshTool {
            schema,
            exe,
            cwd,
        }
    }
}

fn combined_output(stdout: &[u8], stderr: &[u8]) -> String {
    let out = String::from_utf8_lossy(stdout).trim_end_matches(['\r', '\n']).to_string();
    let err = String::from_utf8_lossy(stderr).trim_end_matches(['\r', '\n']).to_string();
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

/// Terminates the fastsh process and any external child processes it spawned.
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
            AgentError::Tool(format!(
                "无法启动 fastsh（{}）：{err}",
                self.exe.display()
            ))
        })?;
        let mut stdout = child.stdout.take();
        let mut stderr = child.stderr.take();
        let mut out_buf: Vec<u8> = Vec::new();
        let mut eonez_buf: Vec<u8> = Vec::new();
        let mut out_done = stdout.is_none();
        let mut eonez_done = stderr.is_none();
        let mut status: Option<std::process::ExitStatus> = None;
        let mut cancelled = false;
        let mut last_emit = Instant::now();
        let mut out_chunk = [0u8; 8192];
        let mut eonez_chunk = [0u8; 8192];

        loop {
            if status.is_some() && out_done && eonez_done {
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
                        Ok(n) => out_buf.extend_from_slice(&out_chunk[..n]),
                    }
                }
                read = async {
                    match stderr.as_mut() {
                        Some(stream) => stream.read(&mut eonez_chunk).await,
                        None => Ok(0),
                    }
                }, if !eonez_done => {
                    match read {
                        Ok(0) | Err(_) => {
                            eonez_done = true;
                            stderr = None;
                        }
                        Ok(n) => eonez_buf.extend_from_slice(&eonez_chunk[..n]),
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
                let partial = combined_output(&out_buf, &eonez_buf);
                emit_fastsh_update(&on_update, &partial);
            }
        }

        if cancelled {
            let output = combined_output(&out_buf, &eonez_buf);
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
        let output = combined_output(&out_buf, &eonez_buf);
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
            Some(raw) => MemoryScope::from_slug(raw).ok_or_else(|| {
                AgentError::Validation(
                    "memory: `scope` must be \"user\" or \"project\"".to_string(),
                )
            }),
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

/// The `memory_read` tool: reads the MEMORY.md index or one topic file's full content.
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

/// The `memory_write` tool: creates or updates one topic file and syncs its index line.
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

/// The `memory_delete` tool: removes one topic file and its index line.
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

/// The `memory_list` tool: lists topic files with frontmatter summaries.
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

/// Builds the four memory tools backed by the user and project memory directories.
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

// ---- todo_write -------------------------------------------------------------------------

/// Name of the session task list tool.
pub const TODO_WRITE_TOOL: &str = "todo_write";

/// The `todo_write` tool: maintains a structured todo list for the active session, displayed
/// live in the Overview panel (Claude Code `TodoWrite` semantics).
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

// ---- web search -------------------------------------------------------------------------

/// Name of the web search tool.
pub const WEB_SEARCH_TOOL: &str = "web_search";

/// Selects the search provider. When unset, a provider is detected from the API-key variables
/// below (in this order); with no key configured the free Bing RSS endpoint is used.
const SEARCH_PROVIDER_ENV: &str = "1Z_SEARCH_PROVIDER";
const TAVILY_KEY_ENV: &str = "TAVILY_API_KEY";
const BRAVE_KEY_ENV: &str = "BRAVE_API_KEY";
const SERPER_KEY_ENV: &str = "SERPER_API_KEY";
const SEARXNG_URL_ENV: &str = "SEARXNG_URL";

const DEFAULT_MAX_RESULTS: usize = 5;
const MAX_RESULTS_CAP: usize = 10;
const SEARCH_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SearchProvider {
    Tavily,
    Brave,
    Serper,
    Searxng,
    /// Free, keyless Bing web-search RSS fallback. Always available.
    BingRss,
}

impl SearchProvider {
    fn slug(self) -> &'static str {
        match self {
            SearchProvider::Tavily => "tavily",
            SearchProvider::Brave => "brave",
            SearchProvider::Serper => "serper",
            SearchProvider::Searxng => "searxng",
            SearchProvider::BingRss => "bing_rss",
        }
    }
}

/// Resolves the search provider from an environment getter. Kept separate from [`std::env`] so
/// the precedence rules can be unit-tested without touching process-global state. Always returns
/// a provider: an unknown explicit value or missing configuration falls back to Bing RSS.
fn resolve_search_provider(get: impl Fn(&str) -> Option<String>) -> SearchProvider {
    if let Some(name) = get(SEARCH_PROVIDER_ENV) {
        let name = name.trim().to_ascii_lowercase();
        return match name.as_str() {
            "tavily" => SearchProvider::Tavily,
            "brave" => SearchProvider::Brave,
            "serper" => SearchProvider::Serper,
            "searxng" | "searx" => SearchProvider::Searxng,
            "bing" | "bing_rss" | "rss" => SearchProvider::BingRss,
            _ => SearchProvider::BingRss,
        };
    }
    [
        (TAVILY_KEY_ENV, SearchProvider::Tavily),
        (BRAVE_KEY_ENV, SearchProvider::Brave),
        (SERPER_KEY_ENV, SearchProvider::Serper),
        (SEARXNG_URL_ENV, SearchProvider::Searxng),
    ]
    .into_iter()
    .find(|(key, _)| get(key).is_some())
    .map(|(_, provider)| provider)
    .unwrap_or(SearchProvider::BingRss)
}

fn env_value(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

impl SearchProvider {
    fn from_env() -> SearchProvider {
        resolve_search_provider(env_value)
    }
}

#[derive(Debug, serde::Deserialize)]
struct WebSearchInput {
    query: String,
    #[serde(default)]
    max_results: Option<usize>,
}

#[derive(Debug, Clone)]
struct SearchHit {
    title: String,
    url: String,
    snippet: String,
}

struct SearchOutcome {
    answer: Option<String>,
    hits: Vec<SearchHit>,
}

fn normalize_max_results(requested: Option<usize>) -> usize {
    requested.unwrap_or(DEFAULT_MAX_RESULTS).clamp(1, MAX_RESULTS_CAP)
}

fn json_field(value: &serde_json::Value, key: &str) -> String {
    value
        .get(key)
        .and_then(serde_json::Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string()
}

/// Maps a JSON array of result objects into hits using provider-specific field names.
fn parse_hits(
    items: Option<&serde_json::Value>,
    title_key: &str,
    url_key: &str,
    snippet_key: &str,
) -> Vec<SearchHit> {
    let Some(items) = items.and_then(serde_json::Value::as_array) else {
        return Vec::new();
    };
    items
        .iter()
        .map(|item| SearchHit {
            title: json_field(item, title_key),
            url: json_field(item, url_key),
            snippet: crate::util::truncate_chars(&json_field(item, snippet_key), 500),
        })
        .filter(|hit| !hit.title.is_empty() || !hit.url.is_empty())
        .collect()
}

fn format_search_result(
    query: &str,
    provider: SearchProvider,
    answer: Option<&str>,
    hits: &[SearchHit],
) -> String {
    let mut text = format!("Web search for \"{query}\" via {}:\n", provider.slug());
    if let Some(answer) = answer.filter(|answer| !answer.is_empty()) {
        text.push_str(&format!("\nAnswer: {answer}\n"));
    }
    if hits.is_empty() {
        text.push_str("\nNo results returned.");
        return text;
    }
    for (index, hit) in hits.iter().enumerate() {
        text.push_str(&format!(
            "\n{}. {}\n   URL: {}\n   {}",
            index + 1,
            if hit.title.is_empty() { "(untitled)" } else { &hit.title },
            hit.url,
            hit.snippet
        ));
    }
    text
}

fn web_search_error(provider: SearchProvider, text: String, kind: &str) -> AgentError {
    AgentError::StructuredTool(Box::new(AgentToolResult {
        content: vec![TextContentOrImage::text(text)],
        details: serde_json::json!({
            "web_search": true,
            "provider": provider.slug(),
            "failure_kind": kind,
        }),
        ..Default::default()
    }))
}

async fn response_json(response: reqwest::Response, provider: SearchProvider) -> Result<serde_json::Value, String> {
    let status = response.status();
    let body = response
        .text()
        .await
        .map_err(|err| format!("{} 读取响应失败：{err}", provider.slug()))?;
    if !status.is_success() {
        return Err(format!(
            "{} HTTP {}：{}",
            provider.slug(),
            status.as_u16(),
            crate::util::truncate_chars(body.trim(), 300)
        ));
    }
    serde_json::from_str(&body)
        .map_err(|err| format!("{} 响应解析失败：{err}", provider.slug()))
}

/// The `web_search` tool: queries a configured search API and returns titled snippets with URLs.
pub struct WebSearchTool {
    schema: Tool,
    client: reqwest::Client,
    provider: SearchProvider,
}

impl WebSearchTool {
    /// Builds the tool. Always available: falls back to a free keyless provider when nothing is
    /// configured, so the model can search the web out of the box.
    pub fn new() -> WebSearchTool {
        let provider = SearchProvider::from_env();
        let description = format!(
            "Search the web for up-to-date or external information that you do not know or that \
may have changed (news, documentation, prices, people, recent events). Returns a numbered list \
of results with title, URL and snippet (some providers also supply a short answer). Use it \
whenever online information is needed; answer local questions from the workspace instead. The \
active provider is \"{}\" (set 1Z_SEARCH_PROVIDER / a provider API key to switch).",
            provider.slug()
        );
        let schema = Tool {
            name: WEB_SEARCH_TOOL.to_string(),
            description,
            parameters: Schema::new(serde_json::json!({
                "type": "object",
                "properties": {
                    "query": {
                        "type": "string",
                        "description": "The web search query. Use specific keywords rather than a full sentence."
                    },
                    "max_results": {
                        "type": "integer",
                        "description": format!("Number of results to return, 1-{MAX_RESULTS_CAP} (defaults to {DEFAULT_MAX_RESULTS}).")
                    }
                },
                "required": ["query"],
                "additionalProperties": false
            })),
            constrained_sampling: None,
        };
        let client = reqwest::Client::builder()
            .user_agent(concat!("1z-web-search/", env!("CARGO_PKG_VERSION")))
            .timeout(SEARCH_TIMEOUT)
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        WebSearchTool {
            schema,
            client,
            provider,
        }
    }

    async fn search(
        &self,
        query: &str,
        max_results: usize,
        signal: &CancellationToken,
    ) -> Result<SearchOutcome, String> {
        let request: std::pin::Pin<
            Box<dyn std::future::Future<Output = Result<SearchOutcome, String>> + Send + '_>,
        > = match self.provider {
            SearchProvider::Tavily => Box::pin(self.search_tavily(query, max_results)),
            SearchProvider::Brave => Box::pin(self.search_brave(query, max_results)),
            SearchProvider::Serper => Box::pin(self.search_serper(query, max_results)),
            SearchProvider::Searxng => Box::pin(self.search_searxng(query, max_results)),
            SearchProvider::BingRss => Box::pin(self.search_bing_rss(query, max_results)),
        };
        tokio::select! {
            _ = signal.cancelled() => Err("cancelled".to_string()),
            result = request => result,
        }
    }

    async fn search_tavily(&self, query: &str, max_results: usize) -> Result<SearchOutcome, String> {
        let key = env_value(TAVILY_KEY_ENV)
            .ok_or_else(|| "未配置 TAVILY_API_KEY，无法使用联网搜索".to_string())?;
        let body = serde_json::json!({
            "api_key": key.clone(),
            "query": query,
            "max_results": max_results,
            "search_depth": "basic",
            "include_answer": true,
        });
        let response = self
            .client
            .post("https://api.tavily.com/search")
            .header("Authorization", format!("Bearer {key}"))
            .json(&body)
            .send()
            .await
            .map_err(|err| format!("Tavily 请求失败：{err}"))?;
        let data = response_json(response, self.provider).await?;
        let answer = data
            .get("answer")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .map(str::to_string);
        Ok(SearchOutcome {
            answer,
            hits: parse_hits(data.get("results"), "title", "url", "content"),
        })
    }

    async fn search_brave(&self, query: &str, max_results: usize) -> Result<SearchOutcome, String> {
        let key = env_value(BRAVE_KEY_ENV)
            .ok_or_else(|| "未配置 BRAVE_API_KEY，无法使用联网搜索".to_string())?;
        let response = self
            .client
            .get("https://api.search.brave.com/res/v1/web/search")
            .query(&[("q", query), ("count", &max_results.to_string())])
            .header("Accept", "application/json")
            .header("X-Subscription-Token", key)
            .send()
            .await
            .map_err(|err| format!("Brave 请求失败：{err}"))?;
        let data = response_json(response, self.provider).await?;
        let web = data.get("web");
        Ok(SearchOutcome {
            answer: None,
            hits: parse_hits(
                web.and_then(|web| web.get("results")),
                "title",
                "url",
                "description",
            ),
        })
    }

    async fn search_serper(&self, query: &str, max_results: usize) -> Result<SearchOutcome, String> {
        let key = env_value(SERPER_KEY_ENV)
            .ok_or_else(|| "未配置 SERPER_API_KEY，无法使用联网搜索".to_string())?;
        let body = serde_json::json!({ "q": query, "num": max_results });
        let response = self
            .client
            .post("https://google.serper.dev/search")
            .header("X-API-KEY", key)
            .json(&body)
            .send()
            .await
            .map_err(|err| format!("Serper 请求失败：{err}"))?;
        let data = response_json(response, self.provider).await?;
        let answer = data
            .get("answerBox")
            .and_then(|box_value| {
                box_value
                    .get("answer")
                    .or_else(|| box_value.get("snippet"))
            })
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .map(str::to_string);
        Ok(SearchOutcome {
            answer,
            hits: parse_hits(data.get("organic"), "title", "link", "snippet"),
        })
    }

    async fn search_searxng(&self, query: &str, max_results: usize) -> Result<SearchOutcome, String> {
        let base = env_value(SEARXNG_URL_ENV)
            .unwrap_or_else(|| "http://localhost:8080".to_string());
        let url = format!("{}/search", base.trim_end_matches('/'));
        let response = self
            .client
            .get(url)
            .query(&[
                ("q", query),
                ("format", "json"),
                ("language", "zh-CN"),
                ("count", &max_results.to_string()),
            ])
            .send()
            .await
            .map_err(|err| format!("SearXNG 请求失败：{err}"))?;
        let data = response_json(response, self.provider).await?;
        Ok(SearchOutcome {
            answer: None,
            hits: parse_hits(data.get("results"), "title", "url", "content"),
        })
    }

    /// Keyless fallback: Bing exposes web results as RSS. No API key or account required.
    async fn search_bing_rss(&self, query: &str, max_results: usize) -> Result<SearchOutcome, String> {
        let response = self
            .client
            .get("https://www.bing.com/search")
            .query(&[
                ("q", query),
                ("format", "rss"),
                ("setlang", "zh-CN"),
                ("count", &max_results.to_string()),
            ])
            .send()
            .await
            .map_err(|err| format!("Bing 搜索请求失败：{err}"))?;
        let status = response.status();
        let body = response
            .text()
            .await
            .map_err(|err| format!("Bing 搜索读取响应失败：{err}"))?;
        if !status.is_success() {
            return Err(format!(
                "bing_rss HTTP {}：{}",
                status.as_u16(),
                crate::util::truncate_chars(body.trim(), 300)
            ));
        }
        let mut hits = parse_rss_hits(&body);
        hits.truncate(max_results);
        if hits.is_empty() {
            return Err(
                "Bing 搜索未返回结果（可能触发了反爬限制），可稍后重试或配置 API Key 服务商"
                    .to_string(),
            );
        }
        Ok(SearchOutcome {
            answer: None,
            hits,
        })
    }
}

/// Minimal XML helpers for the Bing RSS feed (title/link/description are plain text or CDATA).
fn rss_tag_text(block: &str, tag: &str) -> String {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let Some(start) = block.find(&open).map(|index| index + open.len()) else {
        return String::new();
    };
    let Some(end) = block[start..].find(&close).map(|index| start + index) else {
        return String::new();
    };
    let mut text = block[start..end].trim().to_string();
    if text.starts_with("<![CDATA[") && text.ends_with("]]>") {
        text = text[9..text.len() - 3].trim().to_string();
    }
    decode_xml_entities(&text)
}

fn decode_xml_entities(text: &str) -> String {
    text.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&apos;", "'")
        .replace("&nbsp;", " ")
        // &amp; must be decoded last so escaped entities are not re-decoded.
        .replace("&amp;", "&")
}

fn parse_rss_hits(xml: &str) -> Vec<SearchHit> {
    let mut hits = Vec::new();
    let mut rest = xml;
    while let Some(start) = rest.find("<item>") {
        let after_open = &rest[start + "<item>".len()..];
        let Some(end) = after_open.find("</item>") else {
            break;
        };
        let block = &after_open[..end];
        hits.push(SearchHit {
            title: rss_tag_text(block, "title"),
            url: rss_tag_text(block, "link"),
            snippet: crate::util::truncate_chars(&rss_tag_text(block, "description"), 500),
        });
        rest = &after_open[end + "</item>".len()..];
    }
    hits.retain(|hit| !hit.url.is_empty() || !hit.title.is_empty());
    hits
}

#[async_trait]
impl AgentTool for WebSearchTool {
    fn schema(&self) -> &Tool {
        &self.schema
    }

    fn label(&self) -> &str {
        WEB_SEARCH_TOOL
    }

    async fn execute(
        &self,
        _tool_call_id: &str,
        params: serde_json::Value,
        signal: CancellationToken,
        on_update: Arc<dyn Fn(ToolResultPartial) + Send + Sync>,
    ) -> Result<AgentToolResult, AgentError> {
        let input: WebSearchInput = serde_json::from_value(params)
            .map_err(|err| AgentError::Validation(format!("web_search input invalid: {err}")))?;
        let query = input.query.trim();
        if query.is_empty() {
            return Err(AgentError::Validation(
                "web_search: `query` must not be empty".into(),
            ));
        }
        let max_results = normalize_max_results(input.max_results);
        on_update(AgentToolResult {
            content: vec![TextContentOrImage::text(format!("正在联网搜索：{query}"))],
            ..Default::default()
        });
        let outcome = self
            .search(query, max_results, &signal)
            .await
            .map_err(|err| {
                if err == "cancelled" {
                    web_search_error(
                        self.provider,
                        "Web search aborted".to_string(),
                        "cancelled",
                    )
                } else {
                    web_search_error(self.provider, err, "search_failed")
                }
            })?;
        let text = format_search_result(query, self.provider, outcome.answer.as_deref(), &outcome.hits);
        let details = serde_json::json!({
            "web_search": true,
            "provider": self.provider.slug(),
            "query": query,
            "result_count": outcome.hits.len(),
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

    #[tokio::test]
    async fn memory_tools_read_write_list_and_delete_with_synced_index() {
        let dir = std::env::temp_dir().join(format!("1z-tool-test-{}", crate::util::new_id("t")));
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

        // Write: creates a topic file and derives its index line; project is the default scope.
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

        // User scope writes to the user memory directory.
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

        // Read: no name returns the index, a name returns the full topic file.
        let result = call(MEMORY_READ_TOOL, serde_json::json!({})).await.unwrap();
        let text = result_text(&result);
        assert!(text.contains("MEMORY.md"), "{text}");
        assert!(text.contains("- [UI stack](ui_stack.md) — UI is built with CPUI"), "{text}");
        let result = call(
            MEMORY_READ_TOOL,
            serde_json::json!({"name": "ui_stack"}),
        )
        .await
        .unwrap();
        let text = result_text(&result);
        assert!(text.contains("Always use CPUI."), "{text}");
        assert!(text.contains("type: project"), "{text}");

        // Update: same name replaces the file and its index line without duplicating lines.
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

        // List: files with frontmatter summaries, excluding MEMORY.md itself.
        let result = call(MEMORY_LIST_TOOL, serde_json::json!({})).await.unwrap();
        let text = result_text(&result);
        assert_eq!(
            text,
            "- ui_stack [project] UI stack — UI is built with CPUI"
        );
        let result = call(
            MEMORY_LIST_TOOL,
            serde_json::json!({"scope": "user"}),
        )
        .await
        .unwrap();
        assert_eq!(
            result_text(&result),
            "- reply_style [untyped] reply_style — Prefer concise answers"
        );

        // Delete: removes the file and its index line; a second delete is a no-op.
        let result = call(
            MEMORY_DELETE_TOOL,
            serde_json::json!({"name": "ui_stack"}),
        )
        .await
        .unwrap();
        let text = result_text(&result);
        assert!(text.contains("memory file deleted"), "{text}");
        assert!(text.contains("index updated: yes"), "{text}");
        assert!(!project.join("ui_stack.md").exists());
        assert!(!std::fs::read_to_string(project.join("MEMORY.md"))
            .unwrap()
            .contains("ui_stack.md"));
        let result = call(
            MEMORY_DELETE_TOOL,
            serde_json::json!({"name": "ui_stack"}),
        )
        .await
        .unwrap();
        let text = result_text(&result);
        assert!(text.contains("already absent"), "{text}");
        assert!(text.contains("index updated: no"), "{text}");
        let result = call(MEMORY_LIST_TOOL, serde_json::json!({})).await.unwrap();
        assert_eq!(result_text(&result), "No memory files yet.");

        // Invalid input is rejected.
        assert!(call(
            MEMORY_WRITE_TOOL,
            serde_json::json!({"name": "empty", "content": "   "})
        )
        .await
        .is_err());
        assert!(call(
            MEMORY_READ_TOOL,
            serde_json::json!({"name": "../escape"})
        )
        .await
        .is_err());
        assert!(call(
            MEMORY_READ_TOOL,
            serde_json::json!({"scope": "galaxy"})
        )
        .await
        .is_err());

        let _ = std::fs::remove_dir_all(dir);
    }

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
    async fn fastsh_tool_runs_commands_reports_failures_and_cancels() {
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

        // In-process builtins, pipelines and the configured working directory.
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

        // Non-zero exit keeps the output and reports the exit code as a structured error.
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

        // Timeout: fastsh exits 124 and the tool reports a timeout failure.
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

        // Validation.
        assert!(tool
            .execute("4", serde_json::json!({"command": "  "}), signal.clone(), noop.clone())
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

        // Cancellation terminates the running command promptly.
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

    #[test]
    fn search_provider_resolution_precedence() {
        let get = |name: &str| match name {
            SEARCH_PROVIDER_ENV => None,
            TAVILY_KEY_ENV => None,
            BRAVE_KEY_ENV => Some("brave-key".to_string()),
            SERPER_KEY_ENV => Some("serper-key".to_string()),
            _ => None,
        };
        assert_eq!(resolve_search_provider(&get), SearchProvider::Brave);

        // An explicit provider overrides the auto-detected one.
        let explicit = |name: &str| match name {
            SEARCH_PROVIDER_ENV => Some(" SERPER ".to_string()),
            _ => get(name),
        };
        assert_eq!(resolve_search_provider(&explicit), SearchProvider::Serper);

        // SearXNG is detected by its URL.
        let searx = |name: &str| match name {
            SEARXNG_URL_ENV => Some("http://localhost:8080".to_string()),
            _ => None,
        };
        assert_eq!(resolve_search_provider(&searx), SearchProvider::Searxng);

        // No configuration (or unknown explicit value) falls back to the keyless Bing RSS.
        let none = |_: &str| None;
        assert_eq!(resolve_search_provider(&none), SearchProvider::BingRss);
        let invalid = |name: &str| {
            if name == SEARCH_PROVIDER_ENV {
                Some("bing".to_string())
            } else {
                None
            }
        };
        assert_eq!(resolve_search_provider(&invalid), SearchProvider::BingRss);
        let explicit_bing = |name: &str| {
            if name == SEARCH_PROVIDER_ENV {
                Some("bing_rss".to_string())
            } else {
                None
            }
        };
        assert_eq!(
            resolve_search_provider(&explicit_bing),
            SearchProvider::BingRss
        );
    }

    #[test]
    fn search_result_normalization_and_formatting() {
        assert_eq!(normalize_max_results(None), DEFAULT_MAX_RESULTS);
        assert_eq!(normalize_max_results(Some(0)), 1);
        assert_eq!(normalize_max_results(Some(99)), MAX_RESULTS_CAP);
        assert_eq!(normalize_max_results(Some(3)), 3);

        let items = serde_json::json!([
            {"title": "Title A", "url": "https://a.example", "content": "snippet a"},
            {"title": "", "url": "https://b.example", "content": "snippet b"}
        ]);
        let hits = parse_hits(Some(&items), "title", "url", "content");
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0].title, "Title A");
        assert!(hits[1].title.is_empty());
        let formatted = format_search_result(
            "rust async",
            SearchProvider::Tavily,
            Some("short answer"),
            &hits,
        );
        assert!(formatted.contains("Answer: short answer"));
        assert!(formatted.contains("URL: https://a.example"));
        assert!(formatted.contains("1. Title A"));
        assert!(formatted.contains("2. (untitled)"));

        let empty = format_search_result("x", SearchProvider::Brave, None, &[]);
        assert!(empty.contains("No results returned."));
    }

    #[tokio::test]
    #[ignore = "requires network access"]
    async fn web_search_bing_rss_returns_live_results() {
        let tool = WebSearchTool::new();
        assert_eq!(tool.provider, SearchProvider::BingRss);
        let noop: Arc<dyn Fn(ToolResultPartial) + Send + Sync> = Arc::new(|_| {});
        let result = tool
            .execute(
                "1",
                serde_json::json!({"query": "rust async", "max_results": 3}),
                CancellationToken::new(),
                noop,
            )
            .await
            .unwrap();
        let text = result_text(&result);
        assert!(text.contains("URL: http"), "no result URLs in: {text}");
        assert_eq!(result.details["provider"], "bing_rss");
        assert!(result.details["result_count"].as_u64().unwrap() >= 1);
    }

    #[test]
    fn rss_hits_are_parsed_and_entities_decoded() {
        let xml = "<?xml version=\"1.0\"?><rss><channel>\
            <item><title>A &amp; B</title><link>https://a.example/?x=1&amp;y=2</link>\
            <description>hello &lt;world&gt;</description></item>\
            <item><title><![CDATA[CData title]]></title><link>https://b.example</link>\
            <description>snippet</description></item>\
            </channel></rss>";
        let hits = parse_rss_hits(xml);
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0].title, "A & B");
        assert_eq!(hits[0].url, "https://a.example/?x=1&y=2");
        assert_eq!(hits[0].snippet, "hello <world>");
        assert_eq!(hits[1].title, "CData title");
        assert_eq!(hits[1].url, "https://b.example");
    }

    #[tokio::test]
    async fn todo_write_updates_callback_and_rejects_invalid_items() {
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
