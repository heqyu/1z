//! Loopback IPC client shared by the desktop UI and CLI.

use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::net::{Shutdown, SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use rpi_ai::types::ImageContent;
use crate::config::SessionModelConfig;
use crate::mode::WorkMode;
use crate::paths::AppPaths;
use crate::session::{Session, SessionSummary};

use super::protocol::{
    ClientMessage, DaemonSnapshot, Endpoint, ForkKind, Request, Response, ServerMessage, UiEventWire,
    PROTOCOL_VERSION,
};
use super::server::read_daemon_file;

/// Event pushed by a subscription connection, in server order.
#[derive(Debug, Clone)]
#[allow(clippy::large_enum_variant)]
pub enum PushEvent {
    Snapshot(DaemonSnapshot),
    Event(UiEventWire),
}

struct CommandChannel {
    writer: TcpStream,
    reader: BufReader<TcpStream>,
}

/// Dropping this handle unblocks the reader even if the daemon sends no further events.
/// The independent command connection and any running jobs stay alive.
#[must_use = "keep the subscription alive while receiving events"]
pub struct Subscription(TcpStream);

impl Drop for Subscription {
    fn drop(&mut self) {
        let _ = self.0.shutdown(Shutdown::Both);
    }
}

/// Blocking IPC client. Commands use one request/response connection; events use a separate
/// subscription connection with a background reader thread.
pub struct DaemonClient {
    endpoint: Endpoint,
    channel: Mutex<CommandChannel>,
    subscriptions: Mutex<Vec<Subscription>>,
    next_id: AtomicU64,
}

fn connect_raw(endpoint: &Endpoint) -> Result<TcpStream, String> {
    let addr = SocketAddr::from(([127, 0, 0, 1], endpoint.port));
    TcpStream::connect_timeout(&addr, Duration::from_millis(1500))
        .map_err(|err| format!("无法连接后台服务（127.0.0.1:{}）：{err}", endpoint.port))
}

fn write_client_message(writer: &mut TcpStream, message: &ClientMessage) -> Result<(), String> {
    let mut line = serde_json::to_string(message).map_err(|err| format!("无法序列化请求：{err}"))?;
    line.push('\n');
    writer
        .write_all(line.as_bytes())
        .and_then(|_| writer.flush())
        .map_err(|err| format!("写入后台请求失败：{err}"))
}

fn read_server_message(reader: &mut BufReader<TcpStream>) -> Result<ServerMessage, String> {
    let mut line = String::new();
    let n = reader
        .read_line(&mut line)
        .map_err(|err| format!("读取后台响应失败：{err}"))?;
    if n == 0 {
        return Err("后台服务已断开连接".into());
    }
    serde_json::from_str(line.trim_end()).map_err(|err| format!("无法解析后台响应：{err}"))
}

/// Quick liveness/auth probe used to distinguish a running daemon from a stale `daemon.json`.
pub fn ping_endpoint(endpoint: &Endpoint) -> bool {
    let Ok(mut stream) = TcpStream::connect_timeout(
        &SocketAddr::from(([127, 0, 0, 1], endpoint.port)),
        Duration::from_millis(600),
    ) else {
        return false;
    };
    let _ = stream.set_read_timeout(Some(Duration::from_millis(800)));
    let _ = stream.set_write_timeout(Some(Duration::from_millis(800)));
    if write_client_message(
        &mut stream,
        &ClientMessage::Hello {
            token: endpoint.token.clone(),
            subscribe: false,
        },
    )
    .is_err()
    {
        return false;
    }
    let Ok(reader_stream) = stream.try_clone() else {
        return false;
    };
    let mut reader = BufReader::new(reader_stream);
    matches!(
        read_server_message(&mut reader),
        Ok(ServerMessage::Welcome { protocol }) if protocol == PROTOCOL_VERSION
    )
}

impl DaemonClient {
    /// Connects to a daemon endpoint and completes the auth handshake.
    pub fn connect(endpoint: Endpoint) -> Result<DaemonClient, String> {
        let stream = connect_raw(&endpoint)?;
        let _ = stream.set_nodelay(true);
        let _ = stream.set_read_timeout(Some(Duration::from_secs(30)));
        let _ = stream.set_write_timeout(Some(Duration::from_secs(10)));
        let reader_stream = stream
            .try_clone()
            .map_err(|err| format!("无法复制后台连接：{err}"))?;
        let mut reader = BufReader::new(reader_stream);
        let mut writer = stream;
        write_client_message(
            &mut writer,
            &ClientMessage::Hello {
                token: endpoint.token.clone(),
                subscribe: false,
            },
        )?;
        match read_server_message(&mut reader)? {
            ServerMessage::Welcome { protocol } if protocol == PROTOCOL_VERSION => {
                Ok(DaemonClient {
                    endpoint,
                    channel: Mutex::new(CommandChannel { writer, reader }),
                    subscriptions: Mutex::new(Vec::new()),
                    next_id: AtomicU64::new(1),
                })
            }
            ServerMessage::Welcome { protocol } => Err(format!(
                "后台服务协议版本不兼容（服务端 {protocol}，客户端 {PROTOCOL_VERSION}）"
            )),
            ServerMessage::Error { error } => Err(error),
            _ => Err("后台服务握手异常".into()),
        }
    }

    /// Sends one command and waits for its response.
    pub fn request(&self, request: Request) -> Result<Response, String> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let mut channel = self
            .channel
            .lock()
            .map_err(|_| "后台连接锁已损坏".to_string())?;
        write_client_message(
            &mut channel.writer,
            &ClientMessage::Request { id, request },
        )?;
        loop {
            match read_server_message(&mut channel.reader)? {
                ServerMessage::Response { id: got, result } if got == id => return result,
                ServerMessage::Response { .. } => continue,
                ServerMessage::Error { error } => return Err(error),
                ServerMessage::Event { .. } | ServerMessage::Snapshot { .. } | ServerMessage::Welcome { .. } => {
                    continue;
                }
            }
        }
    }

    fn expect_ok(&self, request: Request) -> Result<(), String> {
        match self.request(request)? {
            Response::Ok => Ok(()),
            other => Err(format!("后台服务返回了意外结果：{other:?}")),
        }
    }

    /// Keeps a subscription open for the lifetime of this client.
    pub fn subscribe(&self, on_push: impl Fn(PushEvent) + Send + 'static) -> Result<(), String> {
        let subscription = self.subscribe_scoped(on_push)?;
        self.subscriptions
            .lock()
            .map_err(|_| "后台订阅锁已损坏".to_string())?
            .push(subscription);
        Ok(())
    }

    /// Delivers the initial snapshot synchronously, then reads events on a background
    /// thread until the caller drops the returned handle or the daemon disconnects.
    pub fn subscribe_scoped(
        &self,
        on_push: impl Fn(PushEvent) + Send + 'static,
    ) -> Result<Subscription, String> {
        let stream = connect_raw(&self.endpoint)?;
        let _ = stream.set_nodelay(true);
        let reader_stream = stream
            .try_clone()
            .map_err(|err| format!("无法复制订阅连接：{err}"))?;
        let mut writer = stream;
        let mut reader = BufReader::new(reader_stream);
        write_client_message(
            &mut writer,
            &ClientMessage::Hello {
                token: self.endpoint.token.clone(),
                subscribe: true,
            },
        )?;
        match read_server_message(&mut reader)? {
            ServerMessage::Welcome { protocol } if protocol == PROTOCOL_VERSION => {}
            ServerMessage::Welcome { protocol } => {
                return Err(format!(
                    "后台服务协议版本不兼容（服务端 {protocol}，客户端 {PROTOCOL_VERSION}）"
                ));
            }
            ServerMessage::Error { error } => return Err(error),
            _ => return Err("后台服务订阅握手异常".into()),
        }
        match read_server_message(&mut reader)? {
            ServerMessage::Snapshot { snapshot } => on_push(PushEvent::Snapshot(snapshot)),
            ServerMessage::Error { error } => return Err(error),
            _ => return Err("后台服务缺少初始快照".into()),
        }
        std::thread::Builder::new()
            .name("1z-daemon-events".into())
            .spawn(move || loop {
                match read_server_message(&mut reader) {
                    Ok(ServerMessage::Event { event }) => on_push(PushEvent::Event(event)),
                    Ok(ServerMessage::Snapshot { snapshot }) => on_push(PushEvent::Snapshot(snapshot)),
                    Ok(ServerMessage::Error { .. }) | Ok(_) => {}
                    Err(_) => break,
                }
            })
            .map_err(|err| format!("无法启动事件订阅线程：{err}"))?;
        Ok(Subscription(writer))
    }

    pub fn start_run(
        &self,
        session_id: &str,
        workspace: &Path,
        text: String,
        images: Vec<ImageContent>,
        disabled_mcps: Vec<String>,
        disabled_skills: Vec<String>,
    ) -> Result<(), String> {
        self.start_run_rewind(
            session_id,
            workspace,
            text,
            images,
            disabled_mcps,
            disabled_skills,
            None,
            SessionModelConfig::default(),
        )
    }

    pub fn start_run_rewind(
        &self,
        session_id: &str,
        workspace: &Path,
        text: String,
        images: Vec<ImageContent>,
        disabled_mcps: Vec<String>,
        disabled_skills: Vec<String>,
        rewind_to: Option<usize>,
        model_config: SessionModelConfig,
    ) -> Result<(), String> {
        self.start_run_in_mode(
            session_id,
            workspace,
            text,
            images,
            disabled_mcps,
            disabled_skills,
            rewind_to,
            model_config,
            None,
        )
    }

    /// Starts a run in `mode`; `None` keeps the work mode stored with the session.
    #[allow(clippy::too_many_arguments)]
    pub fn start_run_in_mode(
        &self,
        session_id: &str,
        workspace: &Path,
        text: String,
        images: Vec<ImageContent>,
        disabled_mcps: Vec<String>,
        disabled_skills: Vec<String>,
        rewind_to: Option<usize>,
        model_config: SessionModelConfig,
        mode: Option<WorkMode>,
    ) -> Result<(), String> {
        self.expect_ok(Request::StartRun {
            session_id: session_id.to_string(),
            workspace: workspace.to_path_buf(),
            text,
            images,
            disabled_mcps,
            disabled_skills,
            rewind_to,
            model_config,
            mode,
        })
    }

    pub fn queue_message(&self, session_id: &str, text: String) -> Result<(), String> {
        self.expect_ok(Request::QueueMessage {
            session_id: session_id.to_string(),
            text,
        })
    }

    pub fn cancel_queued(&self, session_id: &str, index: usize) -> Result<(), String> {
        self.expect_ok(Request::CancelQueued {
            session_id: session_id.to_string(),
            index,
        })
    }

    pub fn steer_queued(&self, session_id: &str, index: usize) -> Result<(), String> {
        self.expect_ok(Request::SteerQueued {
            session_id: session_id.to_string(),
            index,
        })
    }

    pub fn interrupt_queued(&self, session_id: &str, index: usize) -> Result<(), String> {
        self.expect_ok(Request::InterruptQueued {
            session_id: session_id.to_string(),
            index,
        })
    }

    pub fn begin_edit_queued(
        &self,
        session_id: &str,
        index: usize,
        expected: &str,
    ) -> Result<(), String> {
        self.expect_ok(Request::BeginEditQueued {
            session_id: session_id.to_string(),
            index,
            expected: expected.to_string(),
        })
    }

    pub fn commit_edit_queued(
        &self,
        session_id: &str,
        index: usize,
        text: String,
    ) -> Result<(), String> {
        self.expect_ok(Request::CommitEditQueued {
            session_id: session_id.to_string(),
            index,
            text,
        })
    }

    pub fn cancel_edit_queued(&self, session_id: &str) -> Result<(), String> {
        self.expect_ok(Request::CancelEditQueued {
            session_id: session_id.to_string(),
        })
    }

    pub fn interrupt_and_send(&self, session_id: &str, text: String) -> Result<(), String> {
        self.expect_ok(Request::InterruptAndSend {
            session_id: session_id.to_string(),
            text,
        })
    }

    pub fn abort(&self, session_id: &str) -> Result<(), String> {
        self.expect_ok(Request::Abort {
            session_id: session_id.to_string(),
        })
    }

    pub fn update_config(&self, config: crate::config::AppConfig) -> Result<(), String> {
        self.expect_ok(Request::UpdateConfig { config })
    }

    pub fn set_session_mcp(
        &self,
        session_id: &str,
        disabled_mcps: Vec<String>,
    ) -> Result<Session, String> {
        match self.request(Request::SetSessionMcp {
            session_id: session_id.to_string(),
            disabled_mcps,
        })? {
            Response::SessionUpdated { session } => Ok(session),
            other => Err(format!("后台服务返回了意外结果：{other:?}")),
        }
    }

    pub fn set_session_skills(
        &self,
        session_id: &str,
        disabled_skills: Vec<String>,
    ) -> Result<Session, String> {
        match self.request(Request::SetSessionSkills {
            session_id: session_id.to_string(),
            disabled_skills,
        })? {
            Response::SessionUpdated { session } => Ok(session),
            other => Err(format!("后台服务返回了意外结果：{other:?}")),
        }
    }

    pub fn set_session_model_config(
        &self,
        session_id: &str,
        workspace: &Path,
        model_config: SessionModelConfig,
    ) -> Result<Session, String> {
        match self.request(Request::SetSessionModelConfig {
            session_id: session_id.to_string(),
            workspace: workspace.to_path_buf(),
            model_config,
        })? {
            Response::SessionUpdated { session } => Ok(session),
            other => Err(format!("后台服务返回了意外结果：{other:?}")),
        }
    }

    pub fn delete_session(&self, session_id: &str) -> Result<(), String> {
        self.expect_ok(Request::DeleteSession {
            session_id: session_id.to_string(),
        })
    }

    pub fn rename_session(&self, session_id: &str, title: &str) -> Result<(), String> {
        self.expect_ok(Request::RenameSession {
            session_id: session_id.to_string(),
            title: title.to_string(),
        })
    }

    /// Persists a session's solid-color tag ids (sidebar marking).
    pub fn set_session_tags(&self, session_id: &str, tags: Vec<String>) -> Result<(), String> {
        self.expect_ok(Request::SetSessionTags {
            session_id: session_id.to_string(),
            tags,
        })
    }

    /// Sets or clears the persistent session goal (`/goal`), creating the session when needed.
    pub fn set_session_goal(
        &self,
        session_id: &str,
        workspace: &Path,
        goal: Option<String>,
    ) -> Result<Session, String> {
        self.set_session_goal_in_mode(session_id, workspace, goal, None)
    }

    /// Supplies the work mode when this command creates a new session.
    pub fn set_session_goal_in_mode(
        &self,
        session_id: &str,
        workspace: &Path,
        goal: Option<String>,
        mode: Option<WorkMode>,
    ) -> Result<Session, String> {
        match self.request(Request::SetSessionGoal {
            session_id: session_id.to_string(),
            workspace: workspace.to_path_buf(),
            goal,
            mode,
        })? {
            Response::SessionUpdated { session } => Ok(session),
            other => Err(format!("后台服务返回了意外结果：{other:?}")),
        }
    }

    /// Sets the work mode of an idle session, creating the session when needed.
    pub fn set_session_mode(
        &self,
        session_id: &str,
        workspace: &Path,
        mode: WorkMode,
    ) -> Result<Session, String> {
        match self.request(Request::SetSessionMode {
            session_id: session_id.to_string(),
            workspace: workspace.to_path_buf(),
            mode,
        })? {
            Response::SessionUpdated { session } => Ok(session),
            other => Err(format!("后台服务返回了意外结果：{other:?}")),
        }
    }

    /// Restores the PTC session's workspace to its pre-run checkpoint and returns the updated
    /// session.
    pub fn rollback_checkpoint(&self, session_id: &str) -> Result<Session, String> {
        match self.request(Request::RollbackCheckpoint {
            session_id: session_id.to_string(),
        })? {
            Response::SessionUpdated { session } => Ok(session),
            other => Err(format!("后台服务返回了意外结果：{other:?}")),
        }
    }

    /// Starts summarizing the session transcript in the daemon (`/compact`); progress arrives as
    /// a `Compacted` subscription event.
    pub fn compact_session(
        &self,
        session_id: &str,
        instructions: Option<String>,
        auto: bool,
    ) -> Result<(), String> {
        self.expect_ok(Request::CompactSession {
            session_id: session_id.to_string(),
            instructions,
            auto,
        })
    }

    pub fn fork_session(
        &self,
        session_id: &str,
        message_index: usize,
        kind: ForkKind,
    ) -> Result<(Session, Option<String>), String> {
        match self.request(Request::ForkSession {
            session_id: session_id.to_string(),
            message_index,
            kind,
        })? {
            Response::Forked { session, prompt } => Ok((session, prompt)),
            other => Err(format!("后台服务返回了意外结果：{other:?}")),
        }
    }

    pub fn list_sessions(&self) -> Result<Vec<SessionSummary>, String> {
        match self.request(Request::ListSessions)? {
            Response::Sessions { sessions } => Ok(sessions),
            other => Err(format!("后台服务返回了意外结果：{other:?}")),
        }
    }

    pub fn load_session(&self, session_id: &str) -> Result<Option<Session>, String> {
        match self.request(Request::LoadSession {
            session_id: session_id.to_string(),
        })? {
            Response::Session { session } => Ok(session),
            other => Err(format!("后台服务返回了意外结果：{other:?}")),
        }
    }
}

/// Sends a shutdown request to a running daemon (if any).
pub fn stop_daemon(paths: &AppPaths) -> Result<(), String> {
    let Some(info) = read_daemon_file(paths) else {
        return Ok(());
    };
    let client = DaemonClient::connect(info.endpoint())?;
    client.request(Request::Shutdown)?;
    Ok(())
}

/// Stops the running daemon (if any) and starts a fresh process, returning a client connected
/// to the new daemon. Waits for the old process to release its discovery/lock files so the new
/// process cannot race with the old one's cleanup.
pub fn restart_daemon(paths: &AppPaths) -> Result<DaemonClient, String> {
    if let Some(info) = read_daemon_file(paths) {
        let shutdown_sent = DaemonClient::connect(info.endpoint())
            .ok()
            .is_some_and(|client| client.request(Request::Shutdown).is_ok());
        if shutdown_sent {
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                let exited_file = read_daemon_file(paths)
                    .is_none_or(|current| current.pid != info.pid);
                if exited_file && !ping_endpoint(&info.endpoint()) {
                    break;
                }
                if Instant::now() >= deadline {
                    return Err("停止后台服务超时".into());
                }
                std::thread::sleep(Duration::from_millis(25));
            }
        }
    }
    connect_or_spawn(paths)
}

fn find_daemon_bin() -> Option<PathBuf> {
    if let Some(explicit) = std::env::var_os("1Z_DAEMON_BIN") {
        let path = PathBuf::from(explicit);
        if path.is_file() {
            return Some(path);
        }
    }
    let exe = std::env::current_exe().ok()?;
    let name = if cfg!(windows) {
        "1z-daemon.exe"
    } else {
        "1z-daemon"
    };
    let candidate = exe.parent()?.join(name);
    candidate.is_file().then_some(candidate)
}

fn spawn_daemon_process(paths: &AppPaths) -> Result<(), String> {
    let bin = find_daemon_bin().ok_or_else(|| {
        "未找到后台服务程序 1z-daemon，请先构建（例如 cargo build --release -p onez-daemon 或 cargo build --release）".to_string()
    })?;
    let _ = fs::create_dir_all(&paths.home);
    let mut command = Command::new(&bin);
    command.stdin(Stdio::null());
    let log_path = paths.home.join("daemon.log");
    match fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)
        .and_then(|log| log.try_clone().map(|log2| (log, log2)))
    {
        Ok((log, log2)) => {
            command.stdout(Stdio::from(log));
            command.stderr(Stdio::from(log2));
        }
        Err(_) => {
            command.stdout(Stdio::null());
            command.stderr(Stdio::null());
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    command
        .spawn()
        .map(|_child| ())
        .map_err(|err| format!("无法启动后台服务 {}：{err}", bin.display()))
}

/// Connects to the running daemon or starts `1z-daemon` next to the current executable.
pub fn connect_or_spawn(paths: &AppPaths) -> Result<DaemonClient, String> {
    if let Some(info) = read_daemon_file(paths) {
        if info.protocol == PROTOCOL_VERSION {
            if let Ok(client) = DaemonClient::connect(info.endpoint()) {
                return Ok(client);
            }
        }
    }
    spawn_daemon_process(paths)?;
    let deadline = Instant::now() + Duration::from_secs(8);
    let mut last_error = "等待后台服务启动超时".to_string();
    loop {
        if let Some(info) = read_daemon_file(paths) {
            if info.protocol == PROTOCOL_VERSION {
                match DaemonClient::connect(info.endpoint()) {
                    Ok(client) => return Ok(client),
                    Err(err) => last_error = err,
                }
            } else {
                last_error = format!("后台服务协议版本不兼容（服务端 {}）", info.protocol);
            }
        }
        if Instant::now() >= deadline {
            return Err(format!("无法连接后台服务（1z-daemon）：{last_error}"));
        }
        std::thread::sleep(Duration::from_millis(80));
    }
}
