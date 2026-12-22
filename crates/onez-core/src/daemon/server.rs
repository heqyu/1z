//! Daemon startup, discovery files, process lifetime and shared subscription state.

mod coordinator;
mod requests;
mod transport;

use crate::agent::{AgentService, UiEvent};
use crate::daemon::lifecycle::Sessions;
use crate::daemon::protocol::{
    DaemonFile, DaemonSnapshot, Endpoint, RunSnapshot, UiEventWire, PROTOCOL_VERSION,
};
use crate::daemon::Resolver;
use crate::paths::AppPaths;
use crate::session::{Session, SessionStore};
use std::collections::HashMap;
use std::fs;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use tokio::sync::{broadcast, mpsc, watch};
use transport::serve_listener;

/// Path of the discovery file written by the standalone daemon process.
pub fn daemon_file(paths: &AppPaths) -> PathBuf {
    paths.home.join("daemon.json")
}

fn daemon_lock_file(paths: &AppPaths) -> PathBuf {
    paths.home.join("daemon.lock")
}

pub fn read_daemon_file(paths: &AppPaths) -> Option<DaemonFile> {
    let text = fs::read_to_string(daemon_file(paths)).ok()?;
    serde_json::from_str(&text).ok()
}

fn write_atomic(path: &Path, text: &str) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|err| format!("无法创建目录：{err}"))?;
    }
    let file_name = path
        .file_name()
        .map(|name| name.to_string_lossy().to_string())
        .unwrap_or_else(|| "daemon.json".into());
    let tmp = path.with_file_name(format!("{file_name}.tmp"));
    fs::write(&tmp, text).map_err(|err| format!("无法写入 {}：{err}", path.display()))?;
    match fs::rename(&tmp, path) {
        Ok(()) => Ok(()),
        Err(_) => {
            // On Windows rename over an existing file fails; replace it explicitly.
            let _ = fs::remove_file(path);
            fs::rename(&tmp, path).map_err(|err| format!("无法写入 {}：{err}", path.display()))
        }
    }
}

fn write_daemon_file(paths: &AppPaths, info: &DaemonFile) -> Result<(), String> {
    let text = serde_json::to_string_pretty(info)
        .map_err(|err| format!("无法序列化 daemon.json：{err}"))?;
    write_atomic(&daemon_file(paths), &text)
}

fn new_token() -> String {
    format!("{}-{}", crate::util::new_id("t"), crate::util::new_id("k"))
}

#[derive(Default)]
struct HubState {
    runs: HashMap<String, RunSnapshot>,
    active_sessions: HashMap<String, Arc<Mutex<Session>>>,
}

impl HubState {
    fn snapshot(&self) -> DaemonSnapshot {
        let active_sessions = self
            .active_sessions
            .values()
            .filter_map(|handle| handle.lock().ok().map(|session| session.clone()))
            .collect();
        DaemonSnapshot {
            protocol: PROTOCOL_VERSION,
            runs: self.runs.values().cloned().collect(),
            active_sessions,
        }
    }
}

/// Shared live state plus broadcast channel. Updates and sends happen under the state lock so a
/// new subscriber's snapshot + receiver pair never misses or reorders an event.
struct Hub {
    state: Mutex<HubState>,
    tx: broadcast::Sender<UiEventWire>,
}

impl Hub {
    fn new() -> Hub {
        let (tx, _) = broadcast::channel(4096);
        Hub {
            state: Mutex::new(HubState::default()),
            tx,
        }
    }

    fn subscribe(&self) -> (DaemonSnapshot, broadcast::Receiver<UiEventWire>) {
        let state = self.state.lock().unwrap_or_else(|err| err.into_inner());
        let snapshot = state.snapshot();
        let rx = self.tx.subscribe();
        (snapshot, rx)
    }

    fn mutate(&self, update: impl FnOnce(&mut HubState)) {
        let mut state = self.state.lock().unwrap_or_else(|err| err.into_inner());
        update(&mut state);
    }

    fn mutate_and_send_all(&self, events: Vec<UiEventWire>, update: impl FnOnce(&mut HubState)) {
        let mut state = self.state.lock().unwrap_or_else(|err| err.into_inner());
        update(&mut state);
        for event in events {
            let _ = self.tx.send(event);
        }
    }

    fn active_session(&self, session_id: &str) -> Option<Arc<Mutex<Session>>> {
        let state = self.state.lock().unwrap_or_else(|err| err.into_inner());
        state.active_sessions.get(session_id).cloned()
    }
}

#[derive(Clone)]
struct ServerState {
    paths: AppPaths,
    token: String,
    hub: Arc<Hub>,
    sessions: Arc<Sessions>,
    service: Arc<AgentService>,
    store: Arc<Mutex<SessionStore>>,
    shutdown: watch::Sender<bool>,
}

struct BuiltDaemon {
    endpoint: Endpoint,
    listener: std::net::TcpListener,
    state: ServerState,
    coordinator: JoinHandle<()>,
    shutdown_rx: watch::Receiver<bool>,
}

fn build_stack(paths: AppPaths, resolver: Resolver) -> Result<BuiltDaemon, String> {
    fs::create_dir_all(&paths.home).map_err(|err| format!("无法创建配置目录：{err}"))?;
    let listener = std::net::TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0)))
        .map_err(|err| format!("无法监听本地端口：{err}"))?;
    listener
        .set_nonblocking(true)
        .map_err(|err| format!("无法配置本地监听：{err}"))?;
    let port = listener
        .local_addr()
        .map_err(|err| format!("无法读取本地端口：{err}"))?
        .port();
    let token = new_token();
    let endpoint = Endpoint {
        port,
        token: token.clone(),
    };
    let hub = Arc::new(Hub::new());
    let sessions = Arc::new(Sessions::default());
    let store = SessionStore::from_paths(&paths);
    let recovered = store.recover_interrupted();
    if recovered > 0 {
        eprintln!("recovered {recovered} interrupted session(s)");
    }
    let pruned = store.prune_stale_untagged(
        crate::util::now_ms(),
        crate::session::STALE_UNTAGGED_SESSION_MAX_AGE_MS,
    );
    if pruned > 0 {
        eprintln!("pruned {pruned} stale untagged session(s)");
    }
    let store = Arc::new(Mutex::new(store));
    let (event_tx, event_rx) = mpsc::unbounded_channel::<UiEvent>();
    let notify = move |event: UiEvent| {
        let _ = event_tx.send(event);
    };
    let service =
        AgentService::with_resolver(paths.clone(), notify, move |config| resolver(config))
            .map_err(|err| format!("无法启动后台代理：{err}"))?;
    let service = Arc::new(service);

    let coordinator = coordinator::spawn(store.clone(), hub.clone(), sessions.clone(), event_rx)?;
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let state = ServerState {
        paths,
        token,
        hub,
        sessions,
        service,
        store,
        shutdown: shutdown_tx,
    };
    Ok(BuiltDaemon {
        endpoint,
        listener,
        state,
        coordinator,
        shutdown_rx,
    })
}

/// Handle for an in-process daemon started by [`spawn_with_resolver`]. Dropping it stops the
/// server thread; this is used by tests and embedded/headless frontends only.
pub struct DaemonGuard {
    endpoint: Endpoint,
    shutdown: watch::Sender<bool>,
    thread: Option<JoinHandle<()>>,
    cleanup: Vec<PathBuf>,
}

impl DaemonGuard {
    pub fn endpoint(&self) -> &Endpoint {
        &self.endpoint
    }
}

impl Drop for DaemonGuard {
    fn drop(&mut self) {
        let _ = self.shutdown.send(true);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
        for file in self.cleanup.drain(..) {
            let _ = fs::remove_file(file);
        }
    }
}

/// Starts the daemon server on a background thread bound to `127.0.0.1:0`.
pub fn spawn_with_resolver(
    paths: AppPaths,
    resolver: Resolver,
) -> Result<(Endpoint, DaemonGuard), String> {
    let BuiltDaemon {
        endpoint,
        listener,
        state,
        coordinator,
        shutdown_rx,
    } = build_stack(paths, resolver)?;
    let shutdown = state.shutdown.clone();
    let thread = std::thread::Builder::new()
        .name("1z-daemon-serve".into())
        .spawn(move || {
            let runtime = match tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
            {
                Ok(runtime) => runtime,
                Err(_) => return,
            };
            runtime.block_on(serve_listener(listener, state, shutdown_rx));
            drop(runtime);
            let _ = coordinator.join();
        })
        .map_err(|err| format!("无法启动后台服务线程：{err}"))?;
    Ok((
        endpoint.clone(),
        DaemonGuard {
            endpoint,
            shutdown,
            thread: Some(thread),
            cleanup: Vec::new(),
        },
    ))
}

fn acquire_lock(lock_file: &Path) -> Result<(), String> {
    if let Some(parent) = lock_file.parent() {
        fs::create_dir_all(parent).map_err(|err| format!("无法创建目录：{err}"))?;
    }
    let create = || {
        fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(lock_file)
    };
    match create() {
        Ok(mut file) => {
            use std::io::Write;
            let _ = write!(file, "{}", std::process::id());
            Ok(())
        }
        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
            // The previous owner did not answer a ping, so treat the lock as stale.
            let _ = fs::remove_file(lock_file);
            let mut file = create().map_err(|err| format!("无法获取后台服务锁：{err}"))?;
            use std::io::Write;
            let _ = write!(file, "{}", std::process::id());
            Ok(())
        }
        Err(err) => Err(format!("无法获取后台服务锁：{err}")),
    }
}

/// Runs the standalone daemon process until it receives a shutdown request (or the process is
/// terminated). Discovery files are written before serving and removed on graceful shutdown.
pub fn run_external(paths: AppPaths) -> Result<(), String> {
    if let Some(info) = read_daemon_file(&paths) {
        if super::client::ping_endpoint(&info.endpoint()) {
            println!("1z daemon 已在运行 (pid {})", info.pid);
            return Ok(());
        }
    }
    fs::create_dir_all(&paths.home).map_err(|err| format!("无法创建配置目录：{err}"))?;
    let lock_file = daemon_lock_file(&paths);
    acquire_lock(&lock_file)?;

    let built = match build_stack(paths.clone(), super::default_resolver()) {
        Ok(built) => built,
        Err(err) => {
            let _ = fs::remove_file(&lock_file);
            return Err(err);
        }
    };
    let BuiltDaemon {
        endpoint,
        listener,
        state,
        coordinator,
        shutdown_rx,
    } = built;
    let info = DaemonFile {
        pid: std::process::id(),
        port: endpoint.port,
        token: endpoint.token.clone(),
        protocol: PROTOCOL_VERSION,
    };
    if let Err(err) = write_daemon_file(&paths, &info) {
        let _ = fs::remove_file(&lock_file);
        return Err(err);
    }
    println!(
        "1z daemon listening on 127.0.0.1:{} (pid {})",
        endpoint.port,
        std::process::id()
    );
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .map_err(|err| format!("无法启动后台服务运行时：{err}"))?;
    runtime.block_on(serve_listener(listener, state, shutdown_rx));
    drop(runtime);
    let _ = coordinator.join();
    // Remove the lock before the discovery file so a restarting client that waits for
    // `daemon.json` to disappear never races with the old process's lock cleanup.
    let _ = fs::remove_file(&lock_file);
    let _ = fs::remove_file(daemon_file(&paths));
    Ok(())
}
