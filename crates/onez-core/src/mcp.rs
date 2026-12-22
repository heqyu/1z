//! Minimal MCP (Model Context Protocol) client over stdio, exposing remote tools as pi-rust
//! [`AgentTool`]s.
//!
//! Global configuration is reused from CodeBuddy's shared `mcp.json` (`~/.codebuddy/.mcp.json`,
//! `~/.codebuddy/mcp.json` or the legacy `~/.codebuddy.json`), not stored in 1z's own config.
//! A session can disable individual servers by id; disabled servers are never spawned.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use rpi_agent::types::TextContentOrImage;
use rpi_agent::{AgentError, AgentTool, AgentToolResult, ToolResultPartial};
use rpi_ai::types::{Schema, Tool};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::{oneshot, Mutex as AsyncMutex};
use tokio::task::{AbortHandle, JoinSet};
use tokio_util::sync::CancellationToken;

use crate::paths::AppPaths;
use crate::util;

pub mod oauth;

pub use oauth::{
    clear_saved_token, has_saved_token, spawn_authorize_server, McpAuthEvent, McpAuthHandle,
};

/// Prefix of every tool name exposed from an MCP server: `mcp__<server>__<tool>`.
pub const MCP_TOOL_PREFIX: &str = "mcp__";

/// How long a single MCP JSON-RPC request may take.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

/// Maximum characters of tool output forwarded back to the model.
const MAX_TOOL_OUTPUT_CHARS: usize = 24_000;

/// One tool advertised by an MCP server's `tools/list`.
#[derive(Debug, Clone)]
pub struct McpToolInfo {
    pub name: String,
    pub description: String,
    pub input_schema: Value,
}

/// Compact summary of one tool advertised by an MCP server, suitable for UI display.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpToolSummary {
    /// Original remote tool name advertised by `tools/list`.
    pub name: String,
    /// Model-facing tool name (`mcp__<server>__<tool>`).
    pub full_name: String,
    /// Tool description advertised by the server (empty when omitted).
    #[serde(default)]
    pub description: String,
}

/// Result of probing one MCP server (`initialize` + `tools/list`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpProbeResult {
    pub server_id: String,
    pub tools: Vec<McpToolSummary>,
    pub error: Option<String>,
    pub latency_ms: u64,
    /// Set when the server responded with HTTP 401 and requires interactive OAuth 2.0 login.
    #[serde(default)]
    pub auth_required: bool,
    /// Optional RFC 9728 `resource_metadata` URL advertised in `WWW-Authenticate`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resource_metadata: Option<String>,
}

/// Handle returned by [`spawn_probe_servers`] to cancel in-flight probes cleanly.
#[derive(Clone, Default)]
pub struct McpProbeHandle {
    token: CancellationToken,
}

impl McpProbeHandle {
    pub fn cancel(&self) {
        self.token.cancel();
    }
}

/// Transport used to talk to an MCP server.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum McpTransport {
    /// Local subprocess speaking newline-delimited JSON-RPC over stdio.
    #[default]
    Stdio,
    /// MCP Streamable HTTP (single endpoint, JSON or SSE responses to POST).
    StreamableHttp,
    /// Legacy MCP HTTP+SSE (GET event stream + POST messages endpoint).
    Sse,
    /// `url` without an explicit transport type: try Streamable HTTP, fall back to SSE.
    HttpAuto,
}

impl McpTransport {
    pub fn label(self) -> &'static str {
        match self {
            McpTransport::Stdio => "stdio",
            McpTransport::StreamableHttp | McpTransport::HttpAuto => "streamable-http",
            McpTransport::Sse => "sse",
        }
    }
}

/// One MCP server entry read from CodeBuddy's shared MCP config file.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct McpServerConfig {
    pub command: String,
    pub args: Vec<String>,
    pub env: BTreeMap<String, String>,
    pub url: String,
    pub headers: BTreeMap<String, String>,
    pub transport: McpTransport,
    /// Per-request timeout from the config `timeout` field, in milliseconds.
    pub timeout_ms: Option<u64>,
    /// Whether the server is enabled (CodeBuddy's `disabled` inverted).
    pub enabled: bool,
    /// Set when 1z cannot run the entry (for example an unknown transport type).
    pub unsupported_reason: Option<String>,
    /// Set when 1z already provides the same capability as a built-in tool; the MCP entry is
    /// skipped so the model does not see duplicate tools.
    pub builtin_replacement: Option<String>,
}

impl McpServerConfig {
    /// Whether 1z can connect to this server (supported transport, not replaced by a built-in
    /// tool, and configured with a command or URL), regardless of CodeBuddy's global `disabled`.
    pub fn is_supported(&self) -> bool {
        self.unsupported_reason.is_none()
            && self.builtin_replacement.is_none()
            && (!self.command.trim().is_empty() || !self.url.trim().is_empty())
    }

    /// Whether 1z enables this server by default (enabled in global config and supported).
    pub fn is_usable(&self) -> bool {
        self.enabled && self.is_supported()
    }

    /// Whether two configs describe the same connection endpoint/command (ignoring the global
    /// `enabled` default so toggling CodeBuddy's flag does not invalidate a live probe).
    pub fn same_connection(&self, other: &McpServerConfig) -> bool {
        self.command == other.command
            && self.args == other.args
            && self.env == other.env
            && self.url == other.url
            && self.headers == other.headers
            && self.transport == other.transport
            && self.timeout_ms == other.timeout_ms
            && self.unsupported_reason == other.unsupported_reason
            && self.builtin_replacement == other.builtin_replacement
    }

    /// Whether this is an HTTP/SSE server (as opposed to stdio).
    pub fn is_http(&self) -> bool {
        self.command.trim().is_empty() && !self.url.trim().is_empty()
    }
}

/// Parsed snapshot of CodeBuddy's shared MCP configuration file.
#[derive(Debug, Clone, Default)]
pub struct McpConfigSnapshot {
    pub path: PathBuf,
    pub servers: BTreeMap<String, McpServerConfig>,
    pub error: Option<String>,
}

impl McpConfigSnapshot {
    /// Whether `id` is enabled for a session. Session-level overrides always win over CodeBuddy's
    /// global `disabled` flag: if the session sets a supported server to `true`, it is active.
    pub fn server_enabled(&self, id: &str, overrides: &BTreeMap<String, bool>) -> bool {
        let Some(server) = self.servers.get(id) else {
            return false;
        };
        if !server.is_supported() {
            return false;
        }
        overrides.get(id).copied().unwrap_or(server.enabled)
    }

    /// Active server ids for a session (supported, with session overrides taking precedence over
    /// the global `disabled` flag).
    pub fn active_servers(&self, overrides: &BTreeMap<String, bool>) -> Vec<String> {
        self.servers
            .iter()
            .filter(|(id, server)| {
                server.is_supported()
                    && overrides.get(*id).copied().unwrap_or(server.enabled)
            })
            .map(|(id, _)| id.clone())
            .collect()
    }
}

/// Detects MCP entries whose capability 1z already ships as a built-in tool.
///
/// CodeBuddy configures its `fastsh` MCP server as `fastsh.exe mcp`, which only re-exposes the
/// shell runner 1z already registers as the built-in `fastsh` tool.
fn builtin_replacement_for(id: &str, command: &str) -> Option<String> {
    let command = command.trim();
    if command.is_empty() {
        return None;
    }
    let file_name = Path::new(command)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(command)
        .to_ascii_lowercase();
    let stem = file_name
        .strip_suffix(".exe")
        .or_else(|| file_name.strip_suffix(".cmd"))
        .or_else(|| file_name.strip_suffix(".bat"))
        .unwrap_or(&file_name);
    if stem == "fastsh" || id.eq_ignore_ascii_case("fastsh") {
        Some("fastsh".to_string())
    } else {
        None
    }
}

/// Reads CodeBuddy's MCP config file (JSONC, `mcpServers`). Never creates the file.
pub fn load_codebuddy_config(paths: &AppPaths) -> McpConfigSnapshot {
    let path = paths.codebuddy_mcp_file();
    let mut snapshot = McpConfigSnapshot {
        path: path.clone(),
        servers: BTreeMap::new(),
        error: None,
    };
    if !path.is_file() {
        return snapshot;
    }
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(err) => {
            snapshot.error = Some(format!("无法读取 MCP 配置：{err}"));
            return snapshot;
        }
    };
    match parse_codebuddy_mcp(&text) {
        Ok(servers) => snapshot.servers = servers,
        Err(err) => snapshot.error = Some(err),
    }
    snapshot
}

/// Parses CodeBuddy's JSONC MCP config (`{"mcpServers": {...}}`).
pub fn parse_codebuddy_mcp(text: &str) -> Result<BTreeMap<String, McpServerConfig>, String> {
    let cleaned = strip_jsonc(text);
    let root: Value = serde_json::from_str(&cleaned)
        .map_err(|err| format!("MCP 配置不是有效的 JSON(C)：{err}"))?;
    let Some(entries) = root.get("mcpServers").and_then(Value::as_object) else {
        return Ok(BTreeMap::new());
    };
    let mut servers = BTreeMap::new();
    for (id, entry) in entries {
        let Some(object) = entry.as_object() else {
            continue;
        };
        let command = object
            .get("command")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();
        let url = object
            .get("url")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();
        if command.is_empty() && url.is_empty() {
            // CodeBuddy records plugin-owned placeholder entries with only `disabled`; ignore them.
            continue;
        }
        let disabled = object
            .get("disabled")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let enabled_flag = object
            .get("enabled")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        let args = match object.get("args") {
            Some(Value::Array(items)) => items
                .iter()
                .filter_map(|value| value.as_str().map(str::to_string))
                .collect(),
            Some(Value::String(text)) => vec![text.clone()],
            _ => Vec::new(),
        };
        let mut env = BTreeMap::new();
        if let Some(map) = object.get("env").and_then(Value::as_object) {
            for (key, value) in map {
                let value = match value {
                    Value::String(text) => text.clone(),
                    other => other.to_string(),
                };
                env.insert(key.clone(), value);
            }
        }
        let mut headers = BTreeMap::new();
        if let Some(map) = object.get("headers").and_then(Value::as_object) {
            for (key, value) in map {
                let value = match value {
                    Value::String(text) => text.clone(),
                    other => other.to_string(),
                };
                headers.insert(key.clone(), value);
            }
        }
        let transport_kind = object
            .get("transportType")
            .or_else(|| object.get("type"))
            .and_then(Value::as_str)
            .map(|value| value.trim().to_ascii_lowercase())
            .filter(|value| !value.is_empty());

        let (transport, unsupported_reason) = if !command.is_empty() {
            (McpTransport::Stdio, None)
        } else if url.starts_with("http://") || url.starts_with("https://") {
            match transport_kind.as_deref() {
                None => (McpTransport::HttpAuto, None),
                Some(kind) if kind.contains("sse") => (McpTransport::Sse, None),
                Some(kind) if kind.contains("http") || kind == "streamable" => {
                    (McpTransport::StreamableHttp, None)
                }
                Some(kind) => (
                    McpTransport::StreamableHttp,
                    Some(format!("不支持的 MCP 传输类型：{kind}")),
                ),
            }
        } else {
            (
                McpTransport::StreamableHttp,
                Some("url 必须以 http:// 或 https:// 开头".to_string()),
            )
        };
        let timeout_ms = object
            .get("timeout")
            .and_then(|value| value.as_u64())
            .filter(|ms| *ms > 0)
            .map(|ms| ms.clamp(500, 600_000));
        let builtin_replacement = builtin_replacement_for(id, &command);
        servers.insert(
            id.clone(),
            McpServerConfig {
                command,
                args,
                env,
                url,
                headers,
                transport,
                timeout_ms,
                enabled: !disabled && enabled_flag,
                unsupported_reason,
                builtin_replacement,
            },
        );
    }
    Ok(servers)
}

/// Strips `//` and `/* */` comments and trailing commas from JSONC, preserving strings.
fn strip_jsonc(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    let mut in_string = false;
    let mut escape = false;
    while let Some(ch) = chars.next() {
        if in_string {
            out.push(ch);
            if escape {
                escape = false;
            } else if ch == '\\' {
                escape = true;
            } else if ch == '"' {
                in_string = false;
            }
            continue;
        }
        if ch == '"' {
            in_string = true;
            out.push(ch);
            continue;
        }
        if ch == '/' {
            match chars.peek() {
                Some('/') => {
                    chars.next();
                    while let Some(&next) = chars.peek() {
                        if next == '\n' {
                            break;
                        }
                        chars.next();
                    }
                    continue;
                }
                Some('*') => {
                    chars.next();
                    let mut prev = '\0';
                    for next in chars.by_ref() {
                        if prev == '*' && next == '/' {
                            break;
                        }
                        prev = next;
                    }
                    continue;
                }
                _ => {}
            }
        }
        out.push(ch);
    }
    remove_trailing_commas(&out)
}

fn remove_trailing_commas(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let chars: Vec<char> = text.chars().collect();
    let mut in_string = false;
    let mut escape = false;
    for (index, &ch) in chars.iter().enumerate() {
        if in_string {
            out.push(ch);
            if escape {
                escape = false;
            } else if ch == '\\' {
                escape = true;
            } else if ch == '"' {
                in_string = false;
            }
            continue;
        }
        if ch == '"' {
            in_string = true;
            out.push(ch);
            continue;
        }
        if ch == ',' {
            let next = chars[index + 1..].iter().find(|c| !c.is_whitespace());
            if matches!(next, Some('}') | Some(']')) {
                continue;
            }
        }
        out.push(ch);
    }
    out
}

type PendingMap = Arc<Mutex<HashMap<u64, oneshot::Sender<Result<Value, String>>>>>;

/// Removes a pending request when the awaiting future is dropped (for example on cancel).
struct PendingGuard {
    id: u64,
    pending: PendingMap,
}

impl Drop for PendingGuard {
    fn drop(&mut self) {
        if let Ok(mut pending) = self.pending.lock() {
            pending.remove(&self.id);
        }
    }
}

/// Aborts spawned background reader tasks when a backend drops.
struct AbortOnDrop(Vec<AbortHandle>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        for handle in &self.0 {
            handle.abort();
        }
    }
}

struct StdioBackend {
    stdin: Arc<AsyncMutex<tokio::process::ChildStdin>>,
    pending: PendingMap,
    next_id: AtomicU64,
    stdeonez_tail: Arc<Mutex<String>>,
    /// Kept alive until the client drops; `kill_on_drop` terminates the server process then.
    _child: Mutex<tokio::process::Child>,
    _tasks: AbortOnDrop,
}

struct HttpBackend {
    client: reqwest::Client,
    url: String,
    headers: BTreeMap<String, String>,
    auth_file: Option<PathBuf>,
    session_id: AsyncMutex<Option<String>>,
    protocol_version: AsyncMutex<Option<String>>,
    next_id: AtomicU64,
}

struct SseBackend {
    client: reqwest::Client,
    server_url: String,
    endpoint: AsyncMutex<String>,
    headers: BTreeMap<String, String>,
    auth_file: Option<PathBuf>,
    pending: PendingMap,
    next_id: AtomicU64,
    _tasks: AbortOnDrop,
}

#[derive(Debug, Clone)]
struct McpError {
    message: String,
    auth_required: bool,
    resource_metadata: Option<String>,
}

impl McpError {
    fn other(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            auth_required: false,
            resource_metadata: None,
        }
    }

    fn auth_required(message: impl Into<String>, resource_metadata: Option<String>) -> Self {
        Self {
            message: message.into(),
            auth_required: true,
            resource_metadata,
        }
    }

    fn with_prefix(mut self, prefix: &str) -> Self {
        self.message = format!("{prefix}{}", self.message);
        self
    }

    fn with_suffix(mut self, suffix: &str) -> Self {
        if !suffix.is_empty() {
            self.message.push_str(suffix);
        }
        self
    }
}

impl From<String> for McpError {
    fn from(message: String) -> Self {
        Self::other(message)
    }
}

enum McpBackend {
    Stdio(StdioBackend),
    StreamableHttp(HttpBackend),
    Sse(SseBackend),
}

/// A live MCP server connection (stdio subprocess, Streamable HTTP or legacy SSE).
pub struct McpClient {
    server_id: String,
    timeout: Duration,
    backend: McpBackend,
}

impl McpClient {
    /// Connects to the configured MCP server and performs the initialize handshake.
    pub async fn connect(
        id: &str,
        config: &McpServerConfig,
        cwd: Option<&Path>,
    ) -> Result<Arc<McpClient>, String> {
        Self::connect_with_auth(id, config, cwd, None).await
    }

    /// Connects to the configured MCP server, loading/refreshing OAuth bearer tokens from
    /// `auth_file` when provided.
    pub async fn connect_with_auth(
        id: &str,
        config: &McpServerConfig,
        cwd: Option<&Path>,
        auth_file: Option<&Path>,
    ) -> Result<Arc<McpClient>, String> {
        Self::connect_inner(id, config, cwd, auth_file)
            .await
            .map_err(|err| err.message)
    }

    async fn connect_inner(
        id: &str,
        config: &McpServerConfig,
        cwd: Option<&Path>,
        auth_file: Option<&Path>,
    ) -> Result<Arc<McpClient>, McpError> {
        let timeout = config
            .timeout_ms
            .map(Duration::from_millis)
            .unwrap_or(REQUEST_TIMEOUT);
        if !config.command.trim().is_empty() {
            let backend = McpBackend::Stdio(connect_stdio(id, config, cwd).await?);
            return finish_connect(id, timeout, backend).await;
        }
        if config.url.trim().is_empty() {
            return Err(McpError::other(format!(
                "MCP 服务 \"{id}\" 未配置启动命令或 URL"
            )));
        }
        match config.transport {
            McpTransport::Sse => {
                let backend = McpBackend::Sse(connect_sse(id, config, timeout, auth_file).await?);
                finish_connect(id, timeout, backend).await
            }
            McpTransport::StreamableHttp => {
                let backend = McpBackend::StreamableHttp(http_backend(id, config, auth_file)?);
                finish_connect(id, timeout, backend).await
            }
            McpTransport::HttpAuto => {
                let backend = McpBackend::StreamableHttp(http_backend(id, config, auth_file)?);
                match finish_connect(id, timeout, backend).await {
                    Ok(client) => Ok(client),
                    Err(http_err) if http_err.auth_required => Err(http_err),
                    Err(http_err) => {
                        let backend = McpBackend::Sse(
                            connect_sse(id, config, timeout, auth_file)
                                .await
                                .map_err(|sse_err| {
                                    if sse_err.auth_required {
                                        sse_err
                                    } else {
                                        McpError::other(format!(
                                            "{}；SSE 回退失败：{}",
                                            http_err.message, sse_err.message
                                        ))
                                    }
                                })?,
                        );
                        finish_connect(id, timeout, backend).await
                    }
                }
            }
            McpTransport::Stdio => Err(McpError::other(format!(
                "MCP 服务 \"{id}\" 未配置启动命令"
            ))),
        }
    }

    /// Server id this client is connected to.
    pub fn server_id(&self) -> &str {
        &self.server_id
    }

    fn diagnostics(&self) -> String {
        match &self.backend {
            McpBackend::Stdio(stdio) => {
                let tail = stdio
                    .stdeonez_tail
                    .lock()
                    .map(|buffer| buffer.trim().to_string())
                    .unwrap_or_default();
                if tail.is_empty() {
                    String::new()
                } else {
                    format!("（stderr: {}）", util::truncate_chars(&tail, 300))
                }
            }
            _ => String::new(),
        }
    }

    async fn notify(&self, method: &str, params: Option<Value>) -> Result<(), McpError> {
        let mut message = json!({ "jsonrpc": "2.0", "method": method });
        if let Some(params) = params {
            message["params"] = params;
        }
        let timeout = self.timeout;
        let future = async {
            match &self.backend {
                McpBackend::Stdio(stdio) => {
                    stdio_send_line(stdio, &message).await.map_err(McpError::other)
                }
                McpBackend::StreamableHttp(http) => http_post_notification(http, &message).await,
                McpBackend::Sse(sse) => sse_post_notification(sse, &message).await,
            }
        };
        match tokio::time::timeout(timeout, future).await {
            Ok(result) => result,
            Err(_) => Err(McpError::other(format!("发送 MCP 通知 {method} 超时"))),
        }
    }

    /// Sends a JSON-RPC request and waits for its response.
    pub async fn request(&self, method: &str, params: Value) -> Result<Value, String> {
        self.request_with_timeout(method, params, self.timeout)
            .await
            .map_err(|err| err.message)
    }

    async fn request_with_timeout(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, McpError> {
        let future = async {
            match &self.backend {
                McpBackend::Stdio(stdio) => stdio_request(stdio, method, params)
                    .await
                    .map_err(McpError::other),
                McpBackend::StreamableHttp(http) => http_request(http, method, params).await,
                McpBackend::Sse(sse) => sse_request(sse, method, params).await,
            }
        };
        match tokio::time::timeout(timeout, future).await {
            Ok(result) => result,
            Err(_) => Err(McpError::other(format!("等待 MCP 方法 {method} 超时"))),
        }
    }

    /// Lists every tool advertised by the server (following pagination cursors).
    pub async fn list_tools(&self) -> Result<Vec<McpToolInfo>, String> {
        self.list_tools_inner().await.map_err(|err| err.message)
    }

    async fn list_tools_inner(&self) -> Result<Vec<McpToolInfo>, McpError> {
        let mut tools = Vec::new();
        let mut cursor: Option<String> = None;
        loop {
            let params = match &cursor {
                Some(cursor) => json!({ "cursor": cursor }),
                None => json!({}),
            };
            let result = self
                .request_with_timeout("tools/list", params, self.timeout)
                .await?;
            if let Some(items) = result.get("tools").and_then(Value::as_array) {
                for item in items {
                    let Some(name) = item.get("name").and_then(Value::as_str) else {
                        continue;
                    };
                    if name.is_empty() {
                        continue;
                    }
                    tools.push(McpToolInfo {
                        name: name.to_string(),
                        description: item
                            .get("description")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string(),
                        input_schema: item
                            .get("inputSchema")
                            .cloned()
                            .unwrap_or_else(|| json!({"type": "object", "properties": {}})),
                    });
                }
            }
            match result.get("nextCursor").and_then(Value::as_str) {
                Some(next) if !next.is_empty() => cursor = Some(next.to_string()),
                _ => break,
            }
        }
        Ok(tools)
    }

    /// Calls one remote tool and converts its MCP result into an [`AgentToolResult`].
    pub async fn call_tool(
        &self,
        name: &str,
        arguments: Value,
    ) -> Result<AgentToolResult, AgentError> {
        let result = self
            .request("tools/call", json!({ "name": name, "arguments": arguments }))
            .await
            .map_err(|err| AgentError::Tool(format!("MCP tool `{name}` failed: {err}")))?;
        let mut parts: Vec<String> = Vec::new();
        if let Some(items) = result.get("content").and_then(Value::as_array) {
            for item in items {
                match item.get("type").and_then(Value::as_str) {
                    Some("text") => parts.push(
                        item.get("text")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string(),
                    ),
                    Some("image") => {
                        let mime = item
                            .get("mimeType")
                            .and_then(Value::as_str)
                            .unwrap_or("image");
                        parts.push(format!("[image: {mime}]"));
                    }
                    Some(other) => parts.push(format!(
                        "[{other}] {}",
                        serde_json::to_string(item).unwrap_or_default()
                    )),
                    None => {}
                }
            }
        }
        if parts.is_empty() {
            if let Some(structured) = result.get("structuredContent") {
                parts.push(structured.to_string());
            }
        }
        let text = if parts.is_empty() {
            "(no output)".to_string()
        } else {
            parts.join("\n")
        };
        let text = util::truncate_chars(&text, MAX_TOOL_OUTPUT_CHARS);
        let tool_result = AgentToolResult {
            content: vec![TextContentOrImage::text(text)],
            details: json!({ "mcp": true, "server": self.server_id, "tool": name }),
            ..Default::default()
        };
        let is_error = result
            .get("isError")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if is_error {
            Err(AgentError::StructuredTool(Box::new(tool_result)))
        } else {
            Ok(tool_result)
        }
    }
}

async fn finish_connect(
    id: &str,
    timeout: Duration,
    backend: McpBackend,
) -> Result<Arc<McpClient>, McpError> {
    let client = Arc::new(McpClient {
        server_id: id.to_string(),
        timeout,
        backend,
    });
    let init = json!({
        "protocolVersion": "2024-11-05",
        "capabilities": {},
        "clientInfo": { "name": "1z", "version": env!("CARGO_PKG_VERSION") }
    });
    let result = client
        .request_with_timeout("initialize", init, timeout)
        .await
        .map_err(|err| {
            let diagnostics = client.diagnostics();
            err.with_prefix(&format!("MCP 服务 \"{id}\" 初始化失败："))
                .with_suffix(&diagnostics)
        })?;
    if let McpBackend::StreamableHttp(http) = &client.backend {
        let version = result
            .get("protocolVersion")
            .and_then(Value::as_str)
            .unwrap_or("2024-11-05")
            .to_string();
        *http.protocol_version.lock().await = Some(version);
    }
    client
        .notify("notifications/initialized", None)
        .await
        .map_err(|err| err.with_prefix(&format!("MCP 服务 \"{id}\" 初始化失败：")))?;
    Ok(client)
}

// ---- stdio transport ----------------------------------------------------------------------

fn mcp_command(
    program: &str,
    args: &[String],
    config: &McpServerConfig,
    cwd: Option<&Path>,
) -> tokio::process::Command {
    let mut cmd = tokio::process::Command::new(program);
    cmd.args(args)
        .envs(&config.env)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    if let Some(dir) = cwd {
        cmd.current_dir(dir);
    }
    #[cfg(windows)]
    cmd.creation_flags(0x0800_0000);
    cmd
}

async fn connect_stdio(
    id: &str,
    config: &McpServerConfig,
    cwd: Option<&Path>,
) -> Result<StdioBackend, String> {
    let command = config.command.trim();
    if command.is_empty() {
        return Err(format!("MCP 服务 \"{id}\" 未配置启动命令"));
    }
    let mut cmd = mcp_command(command, &config.args, config, cwd);
    let mut child = match cmd.spawn() {
        Ok(child) => child,
        Err(err) => {
            #[cfg(windows)]
            {
                // Windows cannot launch `.cmd` shims such as `npx` directly; retry via cmd.
                let mut args = vec!["/C".to_string(), command.to_string()];
                args.extend(config.args.iter().cloned());
                let mut fallback = mcp_command("cmd", &args, config, cwd);
                match fallback.spawn() {
                    Ok(child) => child,
                    Err(_) => {
                        return Err(format!("无法启动 MCP 服务 \"{id}\"（{command}）：{err}"))
                    }
                }
            }
            #[cfg(not(windows))]
            {
                return Err(format!("无法启动 MCP 服务 \"{id}\"（{command}）：{err}"));
            }
        }
    };
    let stdin = child
        .stdin
        .take()
        .ok_or_else(|| format!("MCP 服务 \"{id}\" 没有 stdin 管道"))?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| format!("MCP 服务 \"{id}\" 没有 stdout 管道"))?;
    let stderr = child.stderr.take();
    let stdin = Arc::new(AsyncMutex::new(stdin));
    let pending: PendingMap = Arc::new(Mutex::new(HashMap::new()));
    let stdeonez_tail = Arc::new(Mutex::new(String::new()));

    let mut tasks = Vec::new();
    // Reader task: route responses to pending requests and answer server pings.
    {
        let pending = pending.clone();
        let stdin = stdin.clone();
        tasks.push(
            tokio::spawn(async move {
                let mut lines = BufReader::new(stdout).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    let trimmed = line.trim();
                    if trimmed.is_empty() {
                        continue;
                    }
                    let Ok(message) = serde_json::from_str::<Value>(trimmed) else {
                        continue;
                    };
                    handle_incoming(message, &pending, &stdin).await;
                }
                fail_pending(&pending, "MCP 服务已断开");
            })
            .abort_handle(),
        );
    }

    // Keep the tail of stderr for connection diagnostics.
    if let Some(stderr) = stderr {
        let tail = stdeonez_tail.clone();
        tasks.push(
            tokio::spawn(async move {
                let mut lines = BufReader::new(stderr).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    if let Ok(mut buffer) = tail.lock() {
                        if !buffer.is_empty() {
                            buffer.push('\n');
                        }
                        buffer.push_str(line.trim_end());
                        if buffer.len() > 2000 {
                            let cut = buffer.len() - 2000;
                            buffer.drain(..cut);
                        }
                    }
                }
            })
            .abort_handle(),
        );
    }

    Ok(StdioBackend {
        stdin,
        pending,
        next_id: AtomicU64::new(1),
        stdeonez_tail,
        _child: Mutex::new(child),
        _tasks: AbortOnDrop(tasks),
    })
}

async fn stdio_send_line(stdio: &StdioBackend, message: &Value) -> Result<(), String> {
    let mut line =
        serde_json::to_string(message).map_err(|err| format!("MCP 消息序列化失败：{err}"))?;
    line.push('\n');
    let mut stdin = stdio.stdin.lock().await;
    stdin
        .write_all(line.as_bytes())
        .await
        .map_err(|err| format!("无法写入 MCP 服务：{err}"))?;
    stdin
        .flush()
        .await
        .map_err(|err| format!("无法写入 MCP 服务：{err}"))?;
    Ok(())
}

async fn stdio_request(stdio: &StdioBackend, method: &str, params: Value) -> Result<Value, String> {
    let id = stdio.next_id.fetch_add(1, Ordering::SeqCst);
    let (tx, rx) = oneshot::channel();
    {
        let mut pending = stdio
            .pending
            .lock()
            .map_err(|_| "MCP 请求表已损坏".to_string())?;
        pending.insert(id, tx);
    }
    let _guard = PendingGuard {
        id,
        pending: stdio.pending.clone(),
    };
    let message = json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": method,
        "params": params,
    });
    stdio_send_line(stdio, &message).await?;
    match rx.await {
        Ok(result) => result,
        Err(_) => Err("MCP 连接已关闭".into()),
    }
}

fn fail_pending(pending: &PendingMap, reason: &str) {
    if let Ok(mut pending) = pending.lock() {
        for (_, sender) in pending.drain() {
            let _ = sender.send(Err(reason.to_string()));
        }
    }
}

fn jsonrpc_result(message: &Value) -> Result<Value, String> {
    if let Some(error) = message.get("error") {
        let text = error
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("MCP 请求失败");
        Err(text.to_string())
    } else {
        Ok(message.get("result").cloned().unwrap_or(Value::Null))
    }
}

fn deliver_response(message: Value, pending: &PendingMap) -> bool {
    let Some(id) = message.get("id").and_then(Value::as_u64) else {
        return false;
    };
    let result = jsonrpc_result(&message);
    let sender = pending.lock().ok().and_then(|mut map| map.remove(&id));
    if let Some(sender) = sender {
        let _ = sender.send(result);
        true
    } else {
        false
    }
}

async fn handle_incoming(
    message: Value,
    pending: &PendingMap,
    stdin: &Arc<AsyncMutex<tokio::process::ChildStdin>>,
) {
    // Server-to-client requests carry both a method and an id; notifications carry only a method.
    if let Some(method) = message.get("method").and_then(Value::as_str) {
        if let Some(id) = message.get("id").cloned() {
            let response = if method == "ping" {
                json!({ "jsonrpc": "2.0", "id": id, "result": {} })
            } else {
                json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "error": { "code": -32601, "message": format!("Method not found: {method}") }
                })
            };
            let mut guard = stdin.lock().await;
            if let Ok(mut line) = serde_json::to_string(&response) {
                line.push('\n');
                let _ = guard.write_all(line.as_bytes()).await;
                let _ = guard.flush().await;
            }
        }
        return;
    }
    deliver_response(message, pending);
}

// ---- HTTP / SSE transport -----------------------------------------------------------------

fn apply_headers(
    builder: reqwest::RequestBuilder,
    headers: &BTreeMap<String, String>,
) -> reqwest::RequestBuilder {
    let mut builder = builder;
    for (key, value) in headers {
        builder = builder.header(key.as_str(), value.as_str());
    }
    builder
}

fn http_backend(
    id: &str,
    config: &McpServerConfig,
    auth_file: Option<&Path>,
) -> Result<HttpBackend, McpError> {
    let client = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(15))
        .build()
        .map_err(|err| McpError::other(format!("MCP 服务 \"{id}\" 创建 HTTP 客户端失败：{err}")))?;
    Ok(HttpBackend {
        client,
        url: config.url.trim().to_string(),
        headers: config.headers.clone(),
        auth_file: auth_file.map(Path::to_path_buf),
        session_id: AsyncMutex::new(None),
        protocol_version: AsyncMutex::new(None),
        next_id: AtomicU64::new(1),
    })
}

async fn http_error(
    response: reqwest::Response,
    status: reqwest::StatusCode,
    headers: &BTreeMap<String, String>,
) -> McpError {
    let www_auth = response
        .headers()
        .get("www-authenticate")
        .and_then(|value| value.to_str().ok())
        .map(str::to_string);
    let body = response.text().await.unwrap_or_default();
    let body = body.trim();
    let message = if body.is_empty() {
        format!("HTTP {}", status.as_u16())
    } else {
        format!(
            "HTTP {}：{}",
            status.as_u16(),
            util::truncate_chars(body, 300)
        )
    };
    if status == reqwest::StatusCode::UNAUTHORIZED {
        let challenge = www_auth
            .as_deref()
            .map(oauth::parse_www_authenticate)
            .unwrap_or_default();
        let www_is_bearer = www_auth
            .as_deref()
            .is_some_and(|value| value.to_ascii_lowercase().contains("bearer"));
        let looks_like_oauth = challenge.resource_metadata.is_some()
            || www_is_bearer
            || (!oauth::has_explicit_authorization(headers) && headers.is_empty());
        if looks_like_oauth {
            return McpError::auth_required(message, challenge.resource_metadata);
        }
    }
    McpError::other(message)
}

async fn http_send_once(
    http: &HttpBackend,
    message: &Value,
    bearer: Option<&str>,
) -> Result<reqwest::Response, McpError> {
    let session = http.session_id.lock().await.clone();
    let version = http.protocol_version.lock().await.clone();
    let mut request = http
        .client
        .post(&http.url)
        .header("Content-Type", "application/json")
        .header("Accept", "application/json, text/event-stream")
        .json(message);
    if let Some(session) = session.filter(|value| !value.is_empty()) {
        request = request.header("Mcp-Session-Id", session);
    }
    if let Some(version) = version.filter(|value| !value.is_empty()) {
        request = request.header("MCP-Protocol-Version", version);
    }
    request = apply_headers(request, &http.headers);
    if let Some(token) = bearer {
        request = request.header("Authorization", format!("Bearer {token}"));
    }
    request
        .send()
        .await
        .map_err(|err| McpError::other(format!("HTTP 请求失败：{err}")))
}

async fn http_send(http: &HttpBackend, message: &Value) -> Result<reqwest::Response, McpError> {
    let use_oauth = http.auth_file.is_some() && !oauth::has_explicit_authorization(&http.headers);
    let initial_token = if use_oauth {
        if let Some(auth_file) = http.auth_file.as_deref() {
            oauth::get_valid_bearer_token(&http.client, auth_file, &http.url).await
        } else {
            None
        }
    } else {
        None
    };
    let response = http_send_once(http, message, initial_token.as_deref()).await?;
    if response.status() == reqwest::StatusCode::UNAUTHORIZED && use_oauth {
        if let Some(auth_file) = http.auth_file.as_deref() {
            if let Ok(Some(fresh)) = oauth::refresh_bearer_token(
                &http.client,
                auth_file,
                &http.url,
                initial_token.as_deref(),
            )
            .await
            {
                return http_send_once(http, message, Some(&fresh)).await;
            }
        }
    }
    Ok(response)
}

async fn http_store_session(http: &HttpBackend, response: &reqwest::Response) {
    if let Some(session) = response
        .headers()
        .get("mcp-session-id")
        .and_then(|value| value.to_str().ok())
    {
        let session = session.trim();
        if !session.is_empty() {
            *http.session_id.lock().await = Some(session.to_string());
        }
    }
}

fn parse_sse_block(block: &str) -> (String, String) {
    let mut event = "message".to_string();
    let mut data = Vec::new();
    for line in block.lines() {
        if line.starts_with(':') {
            continue;
        }
        if let Some(rest) = line.strip_prefix("event:") {
            event = rest.trim().to_string();
        } else if let Some(rest) = line.strip_prefix("data:") {
            data.push(rest.strip_prefix(' ').unwrap_or(rest).to_string());
        }
    }
    (event, data.join("\n"))
}

/// Pulls one complete SSE event block (terminated by a blank line) out of `buffer`.
fn take_sse_block(buffer: &mut String) -> Option<String> {
    let end = buffer.find("\n\n")?;
    let block = buffer[..end].to_string();
    buffer.drain(..end + 2);
    Some(block)
}

async fn pump_sse(
    response: &mut reqwest::Response,
    mut on_event: impl FnMut(&str, &str) -> bool,
) -> Result<(), String> {
    let mut buffer = String::new();
    loop {
        let chunk = response
            .chunk()
            .await
            .map_err(|err| format!("读取 SSE 流失败：{err}"))?;
        let Some(bytes) = chunk else {
            break;
        };
        buffer.push_str(&String::from_utf8_lossy(&bytes));
        if buffer.contains('\r') {
            buffer = buffer.replace("\r\n", "\n");
        }
        while let Some(block) = take_sse_block(&mut buffer) {
            let (event, data) = parse_sse_block(&block);
            if data.is_empty() {
                continue;
            }
            if on_event(&event, &data) {
                return Ok(());
            }
        }
    }
    let block = buffer.trim().to_string();
    if !block.is_empty() {
        let (event, data) = parse_sse_block(&block);
        if !data.is_empty() {
            on_event(&event, &data);
        }
    }
    Ok(())
}

async fn http_request(http: &HttpBackend, method: &str, params: Value) -> Result<Value, McpError> {
    let id = http.next_id.fetch_add(1, Ordering::SeqCst);
    let message = json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": method,
        "params": params,
    });
    let mut response = http_send(http, &message).await?;
    http_store_session(http, &response).await;
    let status = response.status();
    if !status.is_success() {
        return Err(http_error(response, status, &http.headers).await);
    }
    let content_type = response
        .headers()
        .get("content-type")
        .and_then(|value| value.to_str().ok())
        .unwrap_or("")
        .to_ascii_lowercase();
    if content_type.contains("text/event-stream") {
        let mut outcome: Option<Result<Value, String>> = None;
        pump_sse(&mut response, |_event, data| {
            let Ok(message) = serde_json::from_str::<Value>(data) else {
                return false;
            };
            if message.get("method").is_some() {
                return false;
            }
            if message.get("id").and_then(Value::as_u64) == Some(id) {
                outcome = Some(jsonrpc_result(&message));
                return true;
            }
            false
        })
        .await
        .map_err(McpError::other)?;
        outcome
            .unwrap_or_else(|| Err(format!("MCP 方法 {method} 的 SSE 响应中没有结果")))
            .map_err(McpError::other)
    } else {
        let text = response
            .text()
            .await
            .map_err(|err| McpError::other(format!("读取 MCP 响应失败：{err}")))?;
        if text.trim().is_empty() {
            return Err(McpError::other(format!("MCP 方法 {method} 返回了空响应")));
        }
        let message: Value = serde_json::from_str(&text)
            .map_err(|err| McpError::other(format!("MCP 响应不是有效 JSON：{err}")))?;
        jsonrpc_result(&message).map_err(McpError::other)
    }
}

async fn http_post_notification(http: &HttpBackend, message: &Value) -> Result<(), McpError> {
    let response = http_send(http, message).await?;
    http_store_session(http, &response).await;
    let status = response.status();
    if !status.is_success() {
        return Err(http_error(response, status, &http.headers).await);
    }
    Ok(())
}

fn resolve_url(base: &str, target: &str) -> Result<String, String> {
    let target = target.trim();
    if target.starts_with("http://") || target.starts_with("https://") {
        return Ok(target.to_string());
    }
    let base = reqwest::Url::parse(base).map_err(|err| format!("无效的 MCP URL：{err}"))?;
    base.join(target)
        .map(|url| url.to_string())
        .map_err(|err| format!("无法解析 SSE endpoint：{err}"))
}

async fn connect_sse(
    id: &str,
    config: &McpServerConfig,
    timeout: Duration,
    auth_file: Option<&Path>,
) -> Result<SseBackend, McpError> {
    let client = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(15))
        .build()
        .map_err(|err| McpError::other(format!("MCP 服务 \"{id}\" 创建 HTTP 客户端失败：{err}")))?;
    let base_url = config.url.trim().to_string();
    let use_oauth = auth_file.is_some() && !oauth::has_explicit_authorization(&config.headers);
    let initial_token = if use_oauth {
        if let Some(path) = auth_file {
            oauth::get_valid_bearer_token(&client, path, &base_url).await
        } else {
            None
        }
    } else {
        None
    };
    let send_get = |token: Option<&str>| {
        let request = client
            .get(&base_url)
            .header("Accept", "text/event-stream")
            .header("Cache-Control", "no-cache");
        let mut request = apply_headers(request, &config.headers);
        if let Some(token) = token {
            request = request.header("Authorization", format!("Bearer {token}"));
        }
        request.send()
    };
    let mut response = send_get(initial_token.as_deref())
        .await
        .map_err(|err| McpError::other(format!("MCP 服务 \"{id}\" SSE 连接失败：{err}")))?;
    if response.status() == reqwest::StatusCode::UNAUTHORIZED && use_oauth {
        if let Some(path) = auth_file {
            if let Ok(Some(fresh)) =
                oauth::refresh_bearer_token(&client, path, &base_url, initial_token.as_deref())
                    .await
            {
                response = send_get(Some(&fresh)).await.map_err(|err| {
                    McpError::other(format!("MCP 服务 \"{id}\" SSE 连接失败：{err}"))
                })?;
            }
        }
    }
    let status = response.status();
    if !status.is_success() {
        return Err(
            http_error(response, status, &config.headers)
                .await
                .with_prefix(&format!("MCP 服务 \"{id}\" SSE 连接失败：")),
        );
    }
    let mut buffer = String::new();
    let deadline = tokio::time::Instant::now() + timeout;
    let endpoint = loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return Err(McpError::other(format!(
                "MCP 服务 \"{id}\" 等待 SSE endpoint 超时"
            )));
        }
        let chunk = match tokio::time::timeout(remaining, response.chunk()).await {
            Ok(Ok(chunk)) => chunk,
            Ok(Err(err)) => return Err(McpError::other(format!("读取 SSE 流失败：{err}"))),
            Err(_) => {
                return Err(McpError::other(format!(
                    "MCP 服务 \"{id}\" 等待 SSE endpoint 超时"
                )))
            }
        };
        let Some(bytes) = chunk else {
            return Err(McpError::other(format!(
                "MCP 服务 \"{id}\" SSE 连接已关闭"
            )));
        };
        buffer.push_str(&String::from_utf8_lossy(&bytes));
        if buffer.contains('\r') {
            buffer = buffer.replace("\r\n", "\n");
        }
        let mut found = None;
        while let Some(block) = take_sse_block(&mut buffer) {
            let (event, data) = parse_sse_block(&block);
            if event == "endpoint" && !data.is_empty() {
                found = Some(resolve_url(&base_url, &data).map_err(McpError::other)?);
                break;
            }
        }
        if let Some(endpoint) = found {
            break endpoint;
        }
    };
    let pending: PendingMap = Arc::new(Mutex::new(HashMap::new()));
    let pending_reader = pending.clone();
    let reader_task = tokio::spawn(async move {
        loop {
            while let Some(block) = take_sse_block(&mut buffer) {
                let (_event, data) = parse_sse_block(&block);
                if data.is_empty() {
                    continue;
                }
                if let Ok(message) = serde_json::from_str::<Value>(&data) {
                    deliver_response(message, &pending_reader);
                }
            }
            match response.chunk().await {
                Ok(Some(bytes)) => {
                    buffer.push_str(&String::from_utf8_lossy(&bytes));
                    if buffer.contains('\r') {
                        buffer = buffer.replace("\r\n", "\n");
                    }
                }
                _ => break,
            }
        }
        fail_pending(&pending_reader, "SSE 连接已断开");
    })
    .abort_handle();
    Ok(SseBackend {
        client,
        server_url: base_url,
        endpoint: AsyncMutex::new(endpoint),
        headers: config.headers.clone(),
        auth_file: auth_file.map(Path::to_path_buf),
        pending,
        next_id: AtomicU64::new(1),
        _tasks: AbortOnDrop(vec![reader_task]),
    })
}

async fn sse_post_with_auth(
    sse: &SseBackend,
    endpoint: &str,
    message: &Value,
) -> Result<reqwest::Response, McpError> {
    let use_oauth = sse.auth_file.is_some() && !oauth::has_explicit_authorization(&sse.headers);
    let initial_token = if use_oauth {
        if let Some(path) = sse.auth_file.as_deref() {
            oauth::get_valid_bearer_token(&sse.client, path, &sse.server_url).await
        } else {
            None
        }
    } else {
        None
    };
    let send_post = |token: Option<&str>| {
        let request = sse
            .client
            .post(endpoint)
            .header("Content-Type", "application/json")
            .header("Accept", "application/json, text/event-stream")
            .json(message);
        let mut request = apply_headers(request, &sse.headers);
        if let Some(token) = token {
            request = request.header("Authorization", format!("Bearer {token}"));
        }
        request.send()
    };
    let response = send_post(initial_token.as_deref())
        .await
        .map_err(|err| McpError::other(format!("SSE 消息发送失败：{err}")))?;
    if response.status() == reqwest::StatusCode::UNAUTHORIZED && use_oauth {
        if let Some(path) = sse.auth_file.as_deref() {
            if let Ok(Some(fresh)) = oauth::refresh_bearer_token(
                &sse.client,
                path,
                &sse.server_url,
                initial_token.as_deref(),
            )
            .await
            {
                return send_post(Some(&fresh))
                    .await
                    .map_err(|err| McpError::other(format!("SSE 消息发送失败：{err}")));
            }
        }
    }
    Ok(response)
}

async fn sse_request(sse: &SseBackend, method: &str, params: Value) -> Result<Value, McpError> {
    let id = sse.next_id.fetch_add(1, Ordering::SeqCst);
    let (tx, rx) = oneshot::channel();
    {
        let mut pending = sse
            .pending
            .lock()
            .map_err(|_| McpError::other("MCP 请求表已损坏"))?;
        pending.insert(id, tx);
    }
    let _guard = PendingGuard {
        id,
        pending: sse.pending.clone(),
    };
    let message = json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": method,
        "params": params,
    });
    let endpoint = sse.endpoint.lock().await.clone();
    let response = sse_post_with_auth(sse, &endpoint, &message).await?;
    let status = response.status();
    if !status.is_success() {
        return Err(http_error(response, status, &sse.headers).await);
    }
    // Some servers reply directly in the POST response instead of the event stream.
    let content_type = response
        .headers()
        .get("content-type")
        .and_then(|value| value.to_str().ok())
        .unwrap_or("")
        .to_ascii_lowercase();
    if content_type.contains("application/json") {
        let text = response.text().await.unwrap_or_default();
        if let Ok(message) = serde_json::from_str::<Value>(&text) {
            if message.get("id").and_then(Value::as_u64) == Some(id) {
                return jsonrpc_result(&message).map_err(McpError::other);
            }
        }
    }
    match rx.await {
        Ok(result) => result.map_err(McpError::other),
        Err(_) => Err(McpError::other("SSE 连接已断开")),
    }
}

async fn sse_post_notification(sse: &SseBackend, message: &Value) -> Result<(), McpError> {
    let endpoint = sse.endpoint.lock().await.clone();
    let response = sse_post_with_auth(sse, &endpoint, message).await?;
    let status = response.status();
    if !status.is_success() {
        return Err(http_error(response, status, &sse.headers).await);
    }
    Ok(())
}

/// An MCP tool adapted to pi-rust's [`AgentTool`] interface.
pub struct McpTool {
    schema: Tool,
    remote_name: String,
    client: Arc<McpClient>,
}

#[async_trait]
impl AgentTool for McpTool {
    fn schema(&self) -> &Tool {
        &self.schema
    }

    fn label(&self) -> &str {
        &self.schema.name
    }

    async fn execute(
        &self,
        _tool_call_id: &str,
        params: Value,
        signal: CancellationToken,
        _on_update: Arc<dyn Fn(ToolResultPartial) + Send + Sync>,
    ) -> Result<AgentToolResult, AgentError> {
        if signal.is_cancelled() {
            return Err(AgentError::Tool(format!(
                "MCP tool `{}` aborted",
                self.remote_name
            )));
        }
        tokio::select! {
            result = self.client.call_tool(&self.remote_name, params) => result,
            _ = signal.cancelled() => Err(AgentError::Tool(format!(
                "MCP tool `{}` aborted",
                self.remote_name
            ))),
        }
    }
}

fn sanitize_part(part: &str) -> String {
    let cleaned: String = part
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-') {
                ch
            } else {
                '_'
            }
        })
        .collect();
    if cleaned.is_empty() {
        "_".to_string()
    } else {
        cleaned
    }
}

/// Builds the model-facing tool name `mcp__<server>__<tool>` (sanitized, max 64 chars).
pub fn mcp_tool_name(server: &str, tool: &str) -> String {
    let raw = format!(
        "{MCP_TOOL_PREFIX}{}__{}",
        sanitize_part(server),
        sanitize_part(tool)
    );
    util::truncate_chars(&raw, 64)
}

fn unique_tool_name(base: String, used: &mut HashSet<String>) -> String {
    if used.insert(base.clone()) {
        return base;
    }
    for suffix in 2..1000 {
        let candidate = format!("{}_{suffix}", util::truncate_chars(&base, 60));
        if used.insert(candidate.clone()) {
            return candidate;
        }
    }
    base
}

/// Connects to one MCP server, lists its advertised tools, and closes the connection.
pub async fn probe_server(
    id: &str,
    config: &McpServerConfig,
    cwd: Option<&Path>,
    auth_file: Option<&Path>,
) -> McpProbeResult {
    let started = Instant::now();
    if let Some(tool) = &config.builtin_replacement {
        return McpProbeResult {
            server_id: id.to_string(),
            tools: Vec::new(),
            error: Some(format!("已由 1z 内置工具 {tool} 提供")),
            latency_ms: started.elapsed().as_millis() as u64,
            auth_required: false,
            resource_metadata: None,
        };
    }
    if let Some(reason) = &config.unsupported_reason {
        return McpProbeResult {
            server_id: id.to_string(),
            tools: Vec::new(),
            error: Some(reason.clone()),
            latency_ms: started.elapsed().as_millis() as u64,
            auth_required: false,
            resource_metadata: None,
        };
    }
    let client = match McpClient::connect_inner(id, config, cwd, auth_file).await {
        Ok(client) => client,
        Err(err) => {
            return McpProbeResult {
                server_id: id.to_string(),
                tools: Vec::new(),
                error: Some(err.message),
                latency_ms: started.elapsed().as_millis() as u64,
                auth_required: err.auth_required,
                resource_metadata: err.resource_metadata,
            };
        }
    };
    let listed = match client.list_tools_inner().await {
        Ok(listed) => listed,
        Err(err) => {
            return McpProbeResult {
                server_id: id.to_string(),
                tools: Vec::new(),
                error: Some(format!("获取工具列表失败：{}", err.message)),
                latency_ms: started.elapsed().as_millis() as u64,
                auth_required: err.auth_required,
                resource_metadata: err.resource_metadata,
            };
        }
    };
    let mut used_names: HashSet<String> = HashSet::new();
    let tools = listed
        .into_iter()
        .map(|info| {
            let full_name = unique_tool_name(mcp_tool_name(id, &info.name), &mut used_names);
            McpToolSummary {
                name: info.name,
                full_name,
                description: info.description.trim().to_string(),
            }
        })
        .collect();
    McpProbeResult {
        server_id: id.to_string(),
        tools,
        error: None,
        latency_ms: started.elapsed().as_millis() as u64,
        auth_required: false,
        resource_metadata: None,
    }
}

/// Probes `servers` concurrently on a background thread and invokes `on_result` as each server
/// finishes. Cancelling the returned handle aborts any remaining in-flight probes cleanly.
pub fn spawn_probe_servers(
    servers: Vec<(String, McpServerConfig)>,
    cwd: Option<PathBuf>,
    auth_file: Option<PathBuf>,
    on_result: impl Fn(McpProbeResult) + Send + Sync + 'static,
) -> Result<McpProbeHandle, String> {
    let handle = McpProbeHandle::default();
    if servers.is_empty() {
        return Ok(handle);
    }
    let cancel = handle.token.clone();
    std::thread::Builder::new()
        .name("1z-mcp-probe".into())
        .spawn(move || {
            let runtime = match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(runtime) => runtime,
                Err(err) => {
                    for (id, _) in servers {
                        on_result(McpProbeResult {
                            server_id: id,
                            tools: Vec::new(),
                            error: Some(format!("无法启动 MCP 探测运行时：{err}")),
                            latency_ms: 0,
                            auth_required: false,
                            resource_metadata: None,
                        });
                    }
                    return;
                }
            };
            runtime.block_on(async move {
                let mut set = JoinSet::new();
                for (id, config) in servers {
                    let cwd = cwd.clone();
                    let auth_file = auth_file.clone();
                    let cancel = cancel.clone();
                    set.spawn(async move {
                        tokio::select! {
                            result = probe_server(&id, &config, cwd.as_deref(), auth_file.as_deref()) => Some(result),
                            _ = cancel.cancelled() => None,
                        }
                    });
                }
                while let Some(outcome) = set.join_next().await {
                    if let Ok(Some(result)) = outcome {
                        on_result(result);
                    }
                }
            });
        })
        .map_err(|err| format!("无法启动 MCP 探测线程：{err}"))?;
    Ok(handle)
}

/// Connects every active MCP server for a session (supported servers where the session override,
/// or CodeBuddy's global default when not overridden, is enabled) and returns their tools.
/// A server that fails to start or list tools is skipped for this turn.
pub async fn connect_enabled_tools(
    config: &McpConfigSnapshot,
    overrides: &BTreeMap<String, bool>,
    cwd: Option<&Path>,
    auth_file: Option<&Path>,
) -> Vec<Arc<dyn AgentTool>> {
    let active: Vec<(String, McpServerConfig)> = config
        .servers
        .iter()
        .filter(|(id, server)| {
            server.is_supported() && overrides.get(*id).copied().unwrap_or(server.enabled)
        })
        .map(|(id, server)| (id.clone(), server.clone()))
        .collect();
    if active.is_empty() {
        return Vec::new();
    }
    let cwd_owned = cwd.map(Path::to_path_buf);
    let auth_owned = auth_file.map(Path::to_path_buf);
    let mut set = JoinSet::new();
    for (id, server) in active {
        let cwd = cwd_owned.clone();
        let auth_file = auth_owned.clone();
        set.spawn(async move {
            let client = match McpClient::connect_with_auth(
                &id,
                &server,
                cwd.as_deref(),
                auth_file.as_deref(),
            )
            .await
            {
                Ok(client) => client,
                Err(err) => {
                    eprintln!("MCP server \"{id}\" connect failed: {err}");
                    return None;
                }
            };
            let listed = match client.list_tools().await {
                Ok(listed) => listed,
                Err(err) => {
                    eprintln!("MCP server \"{id}\" tools/list failed: {err}");
                    return None;
                }
            };
            Some((id, client, listed))
        });
    }
    let mut connected: Vec<(String, Arc<McpClient>, Vec<McpToolInfo>)> = Vec::new();
    while let Some(outcome) = set.join_next().await {
        if let Ok(Some(entry)) = outcome {
            connected.push(entry);
        }
    }
    // Keep deterministic tool registration order across runs.
    connected.sort_by(|a, b| a.0.cmp(&b.0));

    let mut tools: Vec<Arc<dyn AgentTool>> = Vec::new();
    let mut used_names: HashSet<String> = HashSet::new();
    for (id, client, listed) in connected {
        for info in listed {
            let schema_name = unique_tool_name(mcp_tool_name(&id, &info.name), &mut used_names);
            let description = if info.description.trim().is_empty() {
                format!("MCP tool `{}` provided by server `{id}`.", info.name)
            } else {
                info.description.clone()
            };
            let schema = Tool {
                name: schema_name,
                description,
                parameters: Schema::new(info.input_schema),
                constrained_sampling: None,
            };
            tools.push(Arc::new(McpTool {
                schema,
                remote_name: info.name,
                client: client.clone(),
            }));
        }
    }
    tools
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::mpsc::{channel, RecvTimeoutError};
    use std::time::Instant;

    use rpi_agent::message::AgentMessage;
    use rpi_ai::providers::faux::{FauxProvider, FauxScript};

    use crate::agent::{AgentService, RunBinding, RunRequest, UiEvent};
    use crate::AppPaths;

    const FAKE_SERVER: &str = r#"
import sys, json
for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    try:
        msg = json.loads(line)
    except Exception:
        continue
    method = msg.get("method")
    mid = msg.get("id")
    if method == "initialize":
        reply = {"jsonrpc": "2.0", "id": mid, "result": {"protocolVersion": "2024-11-05", "capabilities": {"tools": {}}, "serverInfo": {"name": "fake", "version": "1.0"}}}
    elif method == "tools/list":
        reply = {"jsonrpc": "2.0", "id": mid, "result": {"tools": [{"name": "echo", "description": "Echo text back", "inputSchema": {"type": "object", "properties": {"text": {"type": "string"}}, "required": ["text"]}}]}}
    elif method == "tools/call":
        args = (msg.get("params") or {}).get("arguments") or {}
        text = args.get("text", "")
        reply = {"jsonrpc": "2.0", "id": mid, "result": {"content": [{"type": "text", "text": "echo: " + str(text)}]}}
    elif mid is None:
        continue
    else:
        reply = {"jsonrpc": "2.0", "id": mid, "error": {"code": -32601, "message": "unknown method"}}
    print(json.dumps(reply), flush=True)
"#;

    fn python_bin() -> Option<String> {
        for candidate in ["python", "python3", "py"] {
            let mut cmd = std::process::Command::new(candidate);
            if candidate == "py" {
                cmd.args(["-c", "print('ok')"]);
            } else {
                cmd.arg("--version");
            }
            let available = cmd
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .is_ok();
            if available {
                return Some(candidate.to_string());
            }
        }
        None
    }

    fn fake_server() -> Option<(String, PathBuf)> {
        let python = python_bin()?;
        let dir = std::env::temp_dir().join(format!("1z-mcp-test-{}", util::new_id("t")));
        std::fs::create_dir_all(&dir).ok()?;
        std::fs::write(dir.join("fake_mcp_server.py"), FAKE_SERVER).ok()?;
        Some((python, dir))
    }

    const HTTP_SERVER: &str = r#"
import sys, json, threading, time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from urllib.parse import urlparse, parse_qs

LOCK = threading.Condition()
QUEUES = {}
SESSION_COUNTER = 0
TOOLS = [{"name": "echo", "description": "Echo text back", "inputSchema": {"type": "object", "properties": {"text": {"type": "string"}}, "required": ["text"]}}]

def reply_for(msg):
    method = msg.get("method")
    mid = msg.get("id")
    if method == "initialize":
        return {"jsonrpc": "2.0", "id": mid, "result": {"protocolVersion": "2024-11-05", "capabilities": {"tools": {}}, "serverInfo": {"name": "fake-http", "version": "1.0"}}}
    if method == "tools/list":
        return {"jsonrpc": "2.0", "id": mid, "result": {"tools": TOOLS}}
    if method == "tools/call":
        args = (msg.get("params") or {}).get("arguments") or {}
        return {"jsonrpc": "2.0", "id": mid, "result": {"content": [{"type": "text", "text": "http echo: " + str(args.get("text", ""))}]}}
    if mid is None:
        return None
    return {"jsonrpc": "2.0", "id": mid, "error": {"code": -32601, "message": "unknown method"}}

class Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.0"
    def log_message(self, *args):
        pass
    def authorized(self):
        if self.headers.get("X-Test-Token") != "secret":
            self.send_response(401)
            self.send_header("Content-Length", "0")
            self.end_headers()
            return False
        return True
    def do_GET(self):
        if not self.authorized():
            return
        if self.path.startswith("/sse"):
            global SESSION_COUNTER
            with LOCK:
                SESSION_COUNTER += 1
                sid = str(SESSION_COUNTER)
                QUEUES[sid] = []
            self.send_response(200)
            self.send_header("Content-Type", "text/event-stream")
            self.send_header("Cache-Control", "no-cache")
            self.end_headers()
            self.wfile.write(("event: endpoint\ndata: /messages?sessionId=" + sid + "\n\n").encode())
            self.wfile.flush()
            deadline = time.time() + 20
            while time.time() < deadline:
                with LOCK:
                    while not QUEUES[sid] and time.time() < deadline:
                        LOCK.wait(0.2)
                    items = list(QUEUES[sid])
                    QUEUES[sid].clear()
                for item in items:
                    payload = "event: message\ndata: " + json.dumps(item) + "\n\n"
                    self.wfile.write(payload.encode())
                    self.wfile.flush()
            return
        self.send_response(404)
        self.send_header("Content-Length", "0")
        self.end_headers()
    def do_POST(self):
        if not self.authorized():
            return
        length = int(self.headers.get("Content-Length", "0"))
        body = self.rfile.read(length) if length else b"{}"
        try:
            msg = json.loads(body.decode())
        except Exception:
            self.send_response(400)
            self.send_header("Content-Length", "0")
            self.end_headers()
            return
        reply = reply_for(msg)
        if self.path.startswith("/messages"):
            self.send_response(202)
            self.send_header("Content-Length", "0")
            self.end_headers()
            if reply is not None:
                sid = (parse_qs(urlparse(self.path).query).get("sessionId") or [""])[0]
                with LOCK:
                    QUEUES.setdefault(sid, []).append(reply)
                    LOCK.notify_all()
            return
        if self.path.startswith("/mcp"):
            if reply is None:
                self.send_response(202)
                self.send_header("Content-Length", "0")
                self.end_headers()
                return
            if msg.get("method") == "tools/call":
                payload = "event: message\ndata: " + json.dumps(reply) + "\n\n"
                data = payload.encode()
                self.send_response(200)
                self.send_header("Content-Type", "text/event-stream")
                self.send_header("Mcp-Session-Id", "sess-1")
                self.send_header("Content-Length", str(len(data)))
                self.end_headers()
                self.wfile.write(data)
                return
            data = json.dumps(reply).encode()
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.send_header("Mcp-Session-Id", "sess-1")
            self.send_header("Content-Length", str(len(data)))
            self.end_headers()
            self.wfile.write(data)
            return
        self.send_response(404)
        self.send_header("Content-Length", "0")
        self.end_headers()

server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
print(server.server_address[1], flush=True)
server.serve_forever()
"#;

    fn fake_http_server() -> Option<(u16, std::process::Child)> {
        let python = python_bin()?;
        let dir = std::env::temp_dir().join(format!("1z-mcp-http-{}", util::new_id("t")));
        std::fs::create_dir_all(&dir).ok()?;
        let script = dir.join("fake_mcp_http.py");
        std::fs::write(&script, HTTP_SERVER).ok()?;
        let mut cmd = std::process::Command::new(&python);
        cmd.arg("-u")
            .arg(&script)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        let mut child = cmd.spawn().ok()?;
        let stdout = child.stdout.take()?;
        let mut line = String::new();
        use std::io::BufRead;
        let mut reader = std::io::BufReader::new(stdout);
        if reader.read_line(&mut line).ok()? == 0 {
            let _ = child.kill();
            return None;
        }
        let port: u16 = line.trim().parse().ok()?;
        Some((port, child))
    }

    /// Writes a CodeBuddy-style JSONC mcp.json under the isolated test home and loads it.
    fn write_codebuddy_config(python: &str, dir: &Path) -> (AppPaths, McpConfigSnapshot) {
        let paths = AppPaths::at(dir.join("home"));
        let path = paths.ensure_codebuddy_mcp_file().unwrap();
        let script = dir.join("fake_mcp_server.py").to_string_lossy().to_string();
        let body = json!({
            "mcpServers": {
                "fake": { "command": python, "args": ["-u", script], "disabled": false },
                "disabled-one": { "command": python, "args": ["-u", script], "disabled": true },
                "remote": { "url": "http://localhost:9999/mcp", "transportType": "http" },
                "placeholder": { "disabled": true }
            }
        });
        let jsonc = format!(
            "// CodeBuddy shared MCP config\n{}\n",
            serde_json::to_string_pretty(&body).unwrap()
        );
        std::fs::write(&path, jsonc).unwrap();
        let snapshot = load_codebuddy_config(&paths);
        (paths, snapshot)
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

    #[test]
    fn parses_codebuddy_jsonc_config() {
        let text = r#"{
            // line comment
            "mcpServers": {
                "fs": {
                    "command": "npx",
                    "args": ["-y", "@pkg/server",],
                    "env": { "TOKEN": "abc", "COUNT": 3 },
                    "disabled": false,
                },
                "off": { "command": "node", "disabled": true },
                "web": { "url": "http://localhost:9000/mcp", "transportType": "sse" },
                "fastsh": { "command": "C:\\Tools\\fastsh.exe", "args": ["mcp"] },
                "plugin": { "disabled": true }
            }
        }"#;
        let servers = parse_codebuddy_mcp(text).unwrap();
        assert_eq!(servers.len(), 4, "placeholder entry without command/url is ignored");
        let fs = &servers["fs"];
        assert_eq!(fs.command, "npx");
        assert_eq!(fs.args, vec!["-y", "@pkg/server"]);
        assert_eq!(fs.env.get("TOKEN").map(String::as_str), Some("abc"));
        assert_eq!(fs.env.get("COUNT").map(String::as_str), Some("3"));
        assert!(fs.enabled);
        assert!(fs.unsupported_reason.is_none());
        assert!(fs.is_usable());
        assert!(!servers["off"].enabled);
        let web = &servers["web"];
        assert_eq!(web.transport, McpTransport::Sse);
        assert_eq!(web.url, "http://localhost:9000/mcp");
        assert!(web.unsupported_reason.is_none());
        assert!(web.is_usable());
        // CodeBuddy's fastsh MCP duplicates 1z's built-in fastsh tool and is skipped.
        let fastsh = &servers["fastsh"];
        assert_eq!(fastsh.builtin_replacement.as_deref(), Some("fastsh"));
        assert!(!fastsh.is_usable());
        assert!(parse_codebuddy_mcp("{ not json").is_err());
    }

    #[tokio::test]
    async fn connects_lists_and_calls_stdio_tools() {
        let Some((python, dir)) = fake_server() else {
            eprintln!("python is not available; skipping MCP stdio test");
            return;
        };
        let (_paths, snapshot) = write_codebuddy_config(&python, &dir);
        assert!(
            snapshot.error.is_none(),
            "config error: {:?}",
            snapshot.error
        );
        let empty = BTreeMap::new();
        assert!(snapshot.active_servers(&empty).contains(&"fake".to_string()));
        assert!(snapshot.active_servers(&empty).contains(&"remote".to_string()));
        assert!(!snapshot
            .active_servers(&empty)
            .contains(&"disabled-one".to_string()));

        let mut disable_fake = BTreeMap::new();
        disable_fake.insert("fake".to_string(), false);
        assert!(!snapshot
            .active_servers(&disable_fake)
            .contains(&"fake".to_string()));

        // Session-level override enables a globally disabled server.
        let mut enable_disabled = BTreeMap::new();
        enable_disabled.insert("fake".to_string(), false);
        enable_disabled.insert("remote".to_string(), false);
        enable_disabled.insert("disabled-one".to_string(), true);
        assert_eq!(
            snapshot.active_servers(&enable_disabled),
            vec!["disabled-one".to_string()]
        );

        let tools = connect_enabled_tools(&snapshot, &empty, Some(&dir), None).await;
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0].schema().name, "mcp__fake__echo");
        assert!(tools[0].schema().description.contains("Echo"));
        let noop: Arc<dyn Fn(ToolResultPartial) + Send + Sync> = Arc::new(|_| {});
        let result = tools[0]
            .execute(
                "call-1",
                json!({"text": "hello"}),
                CancellationToken::new(),
                noop.clone(),
            )
            .await
            .unwrap();
        assert!(result_text(&result).contains("echo: hello"));

        // Session-level disabling skips the server entirely.
        assert!(connect_enabled_tools(&snapshot, &disable_fake, Some(&dir), None)
            .await
            .is_empty());

        // Session-level enabling connects a globally disabled server and exposes its tools.
        let overridden_tools =
            connect_enabled_tools(&snapshot, &enable_disabled, Some(&dir), None).await;
        assert_eq!(overridden_tools.len(), 1);
        assert_eq!(
            overridden_tools[0].schema().name,
            "mcp__disabled-one__echo"
        );
        let overridden_result = overridden_tools[0]
            .execute(
                "call-2",
                json!({"text": "from-disabled"}),
                CancellationToken::new(),
                noop,
            )
            .await
            .unwrap();
        assert!(result_text(&overridden_result).contains("echo: from-disabled"));

        // Probing reports advertised tools on healthy servers and errors on unreachable ones.
        let ok_probe =
            probe_server("disabled-one", &snapshot.servers["disabled-one"], Some(&dir), None)
                .await;
        assert!(ok_probe.error.is_none(), "probe error: {:?}", ok_probe.error);
        assert_eq!(ok_probe.tools.len(), 1);
        assert_eq!(ok_probe.tools[0].name, "echo");
        assert_eq!(ok_probe.tools[0].full_name, "mcp__disabled-one__echo");
        assert!(ok_probe.tools[0].description.contains("Echo"));

        let bad_cfg = McpServerConfig {
            command: python.clone(),
            args: vec!["-c".into(), "import sys; sys.exit(1)".into()],
            enabled: true,
            ..Default::default()
        };
        let err_probe = probe_server("broken", &bad_cfg, Some(&dir), None).await;
        assert!(err_probe.error.is_some());
        assert!(err_probe.tools.is_empty());

        let _ = std::fs::remove_dir_all(dir);
    }

    fn run_with_mcp(
        python: &str,
        dir: &Path,
        tool_name: &str,
        overrides: BTreeMap<String, bool>,
    ) -> Vec<AgentMessage> {
        let workspace = dir.join("ws");
        std::fs::create_dir_all(&workspace).unwrap();
        let (paths, _snapshot) = write_codebuddy_config(python, dir);
        let (tx, rx) = channel();
        let provider = FauxProvider::new(
            FauxScript::new()
                .with_tool_call(tool_name, json!({"text": "hello"}))
                .with_text("FINAL ANSWER"),
        );
        let model = provider.default_model().clone();
        let binding = RunBinding {
            provider,
            model,
            thinking_level: rpi_ai::ThinkingLevel::Off,
        };
        let service = AgentService::with_resolver(
            paths,
            move |event| {
                let _ = tx.send(event);
            },
            move |_| Ok(binding.clone()),
        )
        .unwrap();
        service
            .start_run(RunRequest {
                session_id: "s-mcp".into(),
                workspace,
                history: Vec::new(),
                text: "use the echo tool".into(),
                images: Vec::new(),
                config: crate::config::AppConfig::default(),
                model_config: Default::default(),
                mcp_overrides: overrides,
                disabled_skills: Vec::new(),
                mode: Default::default(),
                mode_state: Default::default(),
            })
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(20);
        let mut messages = Vec::new();
        while Instant::now() < deadline {
            match rx.recv_timeout(Duration::from_millis(200)) {
                Ok(UiEvent::RunFinished {
                    messages: finished,
                    ..
                }) => {
                    messages = finished;
                    break;
                }
                Ok(UiEvent::RunFailed { error, .. }) => panic!("run failed: {error}"),
                Ok(_) => {}
                Err(RecvTimeoutError::Timeout) => continue,
                Err(RecvTimeoutError::Disconnected) => break,
            }
        }
        assert!(!messages.is_empty(), "MCP run did not finish");
        messages
    }

    fn tool_results_text(messages: &[AgentMessage]) -> String {
        messages
            .iter()
            .filter_map(|message| match message {
                AgentMessage::ToolResult(result) => Some(
                    result
                        .content
                        .iter()
                        .filter_map(|block| match block {
                            rpi_ai::types::Content::Text(text) => Some(text.text.as_str()),
                            _ => None,
                        })
                        .collect::<Vec<_>>()
                        .join("\n"),
                ),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[tokio::test]
    async fn agent_runs_mcp_tools_and_respects_session_overrides() {
        let Some((python, dir)) = fake_server() else {
            eprintln!("python is not available; skipping MCP agent test");
            return;
        };
        let messages = run_with_mcp(&python, &dir, "mcp__fake__echo", BTreeMap::new());
        let results = tool_results_text(&messages);
        assert!(results.contains("echo: hello"), "unexpected results: {results}");
        assert!(messages.iter().any(|message| matches!(
            message,
            AgentMessage::Assistant(assistant)
                if assistant.content.iter().any(|block| matches!(
                    block,
                    rpi_ai::types::Content::Text(text) if text.text.contains("FINAL ANSWER")
                ))
        )));

        // Disabled for the session: the remote tool is not registered and never runs.
        let mut disable_fake = BTreeMap::new();
        disable_fake.insert("fake".into(), false);
        let disabled = run_with_mcp(&python, &dir, "mcp__fake__echo", disable_fake);
        assert!(!tool_results_text(&disabled).contains("echo: hello"));

        // Globally disabled, explicitly enabled for the session: tool runs normally.
        let mut enable_disabled = BTreeMap::new();
        enable_disabled.insert("disabled-one".into(), true);
        let enabled = run_with_mcp(
            &python,
            &dir,
            "mcp__disabled-one__echo",
            enable_disabled,
        );
        assert!(
            tool_results_text(&enabled).contains("echo: hello"),
            "session-enabled MCP should run even when globally disabled"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn connects_to_streamable_http_and_sse_servers() {
        let Some((port, mut child)) = fake_http_server() else {
            eprintln!("python is not available; skipping MCP HTTP test");
            return;
        };
        let base = format!("http://127.0.0.1:{port}");
        let headers: BTreeMap<String, String> =
            [("X-Test-Token".to_string(), "secret".to_string())]
                .into_iter()
                .collect();

        // Streamable HTTP: JSON response for initialize/tools/list, SSE response for tools/call.
        let http_config = McpServerConfig {
            url: format!("{base}/mcp"),
            transport: McpTransport::StreamableHttp,
            headers: headers.clone(),
            enabled: true,
            ..Default::default()
        };
        let client = McpClient::connect("remote-http", &http_config, None)
            .await
            .expect("streamable HTTP handshake");
        assert_eq!(client.server_id(), "remote-http");
        let tools = client.list_tools().await.unwrap();
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0].name, "echo");
        let result = client
            .call_tool("echo", json!({"text": "hi"}))
            .await
            .unwrap();
        assert!(result_text(&result).contains("http echo: hi"));

        // Missing/wrong custom headers fail the handshake.
        let mut bad = http_config.clone();
        bad.headers
            .insert("X-Test-Token".into(), "wrong".into());
        assert!(McpClient::connect("bad", &bad, None).await.is_err());

        // Legacy HTTP+SSE transport: GET event stream with endpoint, POST messages.
        let sse_config = McpServerConfig {
            url: format!("{base}/sse"),
            transport: McpTransport::Sse,
            headers: headers.clone(),
            enabled: true,
            ..Default::default()
        };
        let sse_client = McpClient::connect("remote-sse", &sse_config, None)
            .await
            .expect("legacy SSE handshake");
        let tools = sse_client.list_tools().await.unwrap();
        assert_eq!(tools.len(), 1);
        let result = sse_client
            .call_tool("echo", json!({"text": "yo"}))
            .await
            .unwrap();
        assert!(result_text(&result).contains("http echo: yo"));

        // Auto transport: streamable HTTP endpoint succeeds directly; a bare SSE endpoint falls
        // back from streamable HTTP to SSE after the HTTP attempt fails.
        let auto_http = McpServerConfig {
            transport: McpTransport::HttpAuto,
            ..http_config.clone()
        };
        assert!(McpClient::connect("auto-http", &auto_http, None).await.is_ok());
        let auto_sse = McpServerConfig {
            transport: McpTransport::HttpAuto,
            ..sse_config.clone()
        };
        let auto_client = McpClient::connect("auto-sse", &auto_sse, None)
            .await
            .expect("auto fallback to SSE");
        assert_eq!(auto_client.list_tools().await.unwrap().len(), 1);

        let _ = child.kill();
        let _ = child.wait();
    }
}

