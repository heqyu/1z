//! 工作区执行环境：本地文件读写、Shell 探测、子进程流式执行与进程树回收。
//!
//! 关键不变量：
//! - 持同步锁期间绝不 `.await`。
//! - 写入经 [`super::mutation_queue`] 按规范路径串行化。
//! - Windows 上子进程以挂起方式创建并先加入作业对象再恢复，取消、超时或 future
//!   被 drop 时整棵进程树被结束；Unix 上子进程自成进程组，按组强杀。
//! - Windows 上不存在 `cmd.exe` 回退，找不到可用 Bash 即报 `ShellUnavailable`。

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use super::error::{ExecutionError, ExecutionErrorCode, FileError, FileErrorCode};
use super::mutation_queue::{with_mutation_queue, MutationQueueRegistry};
use super::output_decode::StreamDecoder;
use super::path::{resolve_read_path, resolve_workspace_path};

/// 秒为单位的超时上限（约 24.8 天）。
const MAX_TIMEOUT_SECONDS: f64 = 2_147_483.647;
/// 子进程退出后，排空尾部输出管道的宽限期。
const EXIT_STDIO_GRACE_MS: u64 = 100;
/// 钉住 Bash 可执行文件的覆盖环境变量。
pub const BASH_PATH_ENV: &str = "ONEZ_BASH_PATH";

/// 每个被创建的 Shell 子进程默认附加的非交互环境变量。
///
/// 在继承宿主环境与调用方环境之前写入，因此显式配置仍可覆盖回去。
const NON_INTERACTIVE_SHELL_ENV: &[(&str, &str)] = &[
    ("GIT_TERMINAL_PROMPT", "0"),
    ("GCM_INTERACTIVE", "Never"),
    ("SSH_ASKPASS_REQUIRE", "never"),
];

/// 文件类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileKind {
    File,
    Directory,
    Symlink,
    Other,
}

/// 文件基本信息。
#[derive(Debug, Clone)]
pub struct FileInfo {
    pub kind: FileKind,
    pub size: u64,
}

/// 解析后的 Shell 配置。
#[derive(Debug)]
struct ShellConfig {
    program: PathBuf,
    args: Vec<String>,
}

/// 输出分块回调。
pub type OutputCallback<'a> = Box<dyn FnMut(&str) + Send + 'a>;

/// 一次 Shell 调用的附加参数；`None` 字段使用默认值。
pub struct ExecOptions<'a> {
    /// 用指定解释器替代默认 Bash。
    pub shell: Option<(PathBuf, Vec<String>)>,
    /// 命令工作目录，`None` 使用工作区根。
    pub cwd: Option<PathBuf>,
    /// 追加到子进程环境变量。
    pub env: Option<HashMap<String, String>>,
    /// 是否先继承宿主环境变量。
    pub inherit_env: bool,
    /// 超时秒数。
    pub timeout: Option<f64>,
    pub cancel: Option<&'a CancellationToken>,
    pub on_stdout: Option<OutputCallback<'a>>,
    pub on_stderr: Option<OutputCallback<'a>>,
}

impl<'a> Default for ExecOptions<'a> {
    fn default() -> Self {
        Self {
            shell: None,
            cwd: None,
            env: None,
            inherit_env: true,
            timeout: None,
            cancel: None,
            on_stdout: None,
            on_stderr: None,
        }
    }
}

/// 本地工作区执行环境。
pub struct WorkspaceEnv {
    cwd: PathBuf,
    mutation_queue: MutationQueueRegistry,
    active_pids: Arc<Mutex<HashSet<u32>>>,
}

impl WorkspaceEnv {
    pub fn new(cwd: PathBuf) -> Self {
        Self {
            cwd,
            mutation_queue: MutationQueueRegistry::new(),
            active_pids: Arc::new(Mutex::new(HashSet::new())),
        }
    }

    pub fn cwd(&self) -> &Path {
        &self.cwd
    }

    /// 解析工具传入的路径为绝对路径。
    pub fn resolve_path(&self, raw: &str) -> PathBuf {
        resolve_workspace_path(&self.cwd, raw)
    }

    /// 解析读工具路径，必要时尝试排版变体。
    pub async fn resolve_read_path(&self, raw: &str) -> PathBuf {
        resolve_read_path(&self.cwd, raw).await
    }

    /// 读取路径的文件类型与大小；`NotFound` 时返回 `None`。
    pub async fn file_info(&self, path: &Path) -> Result<Option<FileInfo>, FileError> {
        let meta = match tokio::fs::symlink_metadata(path).await {
            Ok(meta) => meta,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(FileError::from_io(&err, Some(&path.to_string_lossy()))),
        };
        let file_type = meta.file_type();
        let kind = if file_type.is_file() {
            FileKind::File
        } else if file_type.is_dir() {
            FileKind::Directory
        } else if file_type.is_symlink() {
            FileKind::Symlink
        } else {
            FileKind::Other
        };
        Ok(Some(FileInfo {
            kind,
            size: meta.len(),
        }))
    }

    /// 读取完整二进制内容，响应取消信号。
    pub async fn read_binary_file(
        &self,
        path: &Path,
        cancel: &CancellationToken,
    ) -> Result<Vec<u8>, FileError> {
        check_cancel(cancel, path)?;
        let read = tokio::fs::read(path);
        tokio::pin!(read);
        tokio::select! {
            biased;
            _ = cancel.cancelled() => Err(FileError::aborted().with_path(path.to_string_lossy())),
            result = &mut read => result.map_err(|err| FileError::from_io(&err, Some(&path.to_string_lossy()))),
        }
    }

    /// 读取完整 UTF-8 文本，响应取消信号。
    pub async fn read_text_file(
        &self,
        path: &Path,
        cancel: &CancellationToken,
    ) -> Result<String, FileError> {
        let bytes = self.read_binary_file(path, cancel).await?;
        String::from_utf8(bytes).map_err(|err| {
            FileError::new(FileErrorCode::Invalid, format!("invalid utf-8: {err}"))
                .with_path(path.to_string_lossy())
        })
    }

    /// 读取不超过 `max_bytes` 的 UTF-8 文本；超过或非普通文件时返回 `None`。
    ///
    /// 供 `write` 捕获改前快照：超大文件直接跳过 diff，不整份读入内存。
    pub async fn read_text_file_bounded(
        &self,
        path: &Path,
        max_bytes: usize,
        cancel: &CancellationToken,
    ) -> Result<Option<String>, FileError> {
        check_cancel(cancel, path)?;
        let addressed = path.to_string_lossy().into_owned();
        let mut options = tokio::fs::OpenOptions::new();
        options.read(true);
        let file = options
            .open(path)
            .await
            .map_err(|err| FileError::from_io(&err, Some(&addressed)))?;
        let metadata = file
            .metadata()
            .await
            .map_err(|err| FileError::from_io(&err, Some(&addressed)))?;
        if metadata.is_dir() {
            return Err(FileError::new(FileErrorCode::IsDirectory, "expected a regular file")
                .with_path(addressed));
        }
        if metadata.len() > max_bytes as u64 {
            return Ok(None);
        }
        // 多读 1 字节用于识别文件在上报大小之后继续增长的情况。
        let mut bytes = Vec::new();
        let mut reader = file.take((max_bytes as u64).saturating_add(1));
        let read = reader.read_to_end(&mut bytes);
        tokio::pin!(read);
        tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(FileError::aborted().with_path(addressed)),
            result = &mut read => result.map_err(|err| FileError::from_io(&err, Some(&addressed)))?,
        };
        if bytes.len() > max_bytes {
            return Ok(None);
        }
        match String::from_utf8(bytes) {
            Ok(text) => Ok(Some(text)),
            Err(err) => Err(FileError::new(
                FileErrorCode::Invalid,
                format!("invalid utf-8: {err}"),
            )
            .with_path(addressed)),
        }
    }

    /// 写入文件，自动创建父目录。
    pub async fn write_file(
        &self,
        path: &Path,
        bytes: &[u8],
        cancel: &CancellationToken,
    ) -> Result<(), FileError> {
        check_cancel(cancel, path)?;
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                tokio::fs::create_dir_all(parent)
                    .await
                    .map_err(|err| FileError::from_io(&err, Some(&path.to_string_lossy())))?;
            }
        }
        check_cancel(cancel, path)?;
        let display = path.to_string_lossy().into_owned();
        let owned = path.to_path_buf();
        let data = bytes.to_vec();
        let token = cancel.clone();
        let error_path = display.clone();
        tokio::task::spawn_blocking(move || {
            check_cancel(&token, Path::new(&display))?;
            std::fs::File::create(&owned)
                .and_then(|mut file| std::io::Write::write_all(&mut file, &data))
                .map_err(|err| FileError::from_io(&err, Some(&display)))
        })
        .await
        .map_err(|err| {
            FileError::new(FileErrorCode::Io, format!("file write task failed: {err}"))
                .with_path(error_path)
        })?
    }

    /// 在系统临时目录下创建独占临时文件，返回其路径。
    pub async fn create_temp_file(&self, prefix: &str, suffix: &str) -> Result<PathBuf, FileError> {
        let name = format!("{prefix}{}{suffix}", crate::util::new_id(""));
        let path = std::env::temp_dir().join(name);
        tokio::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
            .await
            .map_err(|err| FileError::from_io(&err, Some(&path.to_string_lossy())))?;
        Ok(path)
    }

    /// 在系统临时目录下创建独占临时目录，返回其路径。
    pub async fn create_temp_dir(&self, prefix: &str) -> Result<PathBuf, FileError> {
        let name = format!("{prefix}{}", crate::util::new_id(""));
        let path = std::env::temp_dir().join(name);
        tokio::fs::create_dir(&path)
            .await
            .map_err(|err| FileError::from_io(&err, Some(&path.to_string_lossy())))?;
        Ok(path)
    }

    /// 删除文件或目录，忽略不存在的错误。
    pub async fn remove(&self, path: &Path, recursive: bool) {
        if recursive {
            let _ = tokio::fs::remove_dir_all(path).await;
        } else {
            let _ = tokio::fs::remove_file(path).await;
        }
    }

    /// 按规范路径串行化地执行一次写改操作。
    pub async fn with_mutation_queue<F, R>(
        &self,
        path: &Path,
        cancel: &CancellationToken,
        f: F,
    ) -> Result<R, FileError>
    where
        F: Future<Output = Result<R, FileError>>,
    {
        with_mutation_queue(&self.mutation_queue, path, cancel, f).await
    }

    /// 结束所有仍在跟踪中的子进程树。
    pub async fn cleanup(&self) {
        let pids: Vec<u32> = self
            .active_pids
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .iter()
            .copied()
            .collect();
        for pid in pids {
            kill_process_tree(pid).await;
        }
        self.active_pids
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .clear();
    }

    /// 执行一次 Bash 命令。
    pub async fn exec_bash(
        &self,
        command: &str,
        options: ExecOptions<'_>,
    ) -> Result<ShellOutput, ExecutionError> {
        self.exec_inner(command, options, None).await
    }

    /// 执行命令并把合并后的输出流式送入 `output`。
    pub async fn exec_streamed(
        &self,
        command: &str,
        options: ExecOptions<'_>,
        output: mpsc::Sender<String>,
    ) -> Result<i32, ExecutionError> {
        self.exec_inner(command, options, Some(output))
            .await
            .map(|result| result.exit_code)
    }

    async fn exec_inner(
        &self,
        command: &str,
        options: ExecOptions<'_>,
        streamed: Option<mpsc::Sender<String>>,
    ) -> Result<ShellOutput, ExecutionError> {
        if options.cancel.is_some_and(CancellationToken::is_cancelled) {
            return Err(ExecutionError::aborted());
        }
        let timeout = resolve_timeout(options.timeout)?;
        let cwd = match &options.cwd {
            Some(cwd) => resolve_workspace_path(&self.cwd, &cwd.to_string_lossy()),
            None => self.cwd.clone(),
        };
        let shell_cfg = match &options.shell {
            Some((program, args)) => ShellConfig {
                program: program.clone(),
                args: args.clone(),
            },
            None => resolve_bash_shell()?,
        };
        if !cwd.exists() {
            return Err(ExecutionError::new(
                ExecutionErrorCode::SpawnFailed,
                format!(
                    "Working directory does not exist: {}\nCannot execute commands.",
                    cwd.display()
                ),
            ));
        }
        check_cancel_exec(options.cancel)?;

        let mut cmd = tokio::process::Command::new(&shell_cfg.program);
        cmd.current_dir(&cwd);
        cmd.env_clear();
        for (key, value) in NON_INTERACTIVE_SHELL_ENV {
            cmd.env(key, value);
        }
        // Windows 上的 Bash 默认 UTF-8，但不覆盖宿主已设置的 locale。
        #[cfg(windows)]
        if options.shell.is_none()
            && std::env::var_os("LANG").is_none()
            && std::env::var_os("LC_ALL").is_none()
        {
            cmd.env("LANG", "C.UTF-8");
        }
        if options.inherit_env {
            for (key, value) in std::env::vars() {
                cmd.env(key, value);
            }
        }
        if let Some(extra) = &options.env {
            for (key, value) in extra {
                cmd.env(key, value);
            }
        }
        cmd.kill_on_drop(true);
        cmd.stdin(std::process::Stdio::null());
        cmd.stdout(std::process::Stdio::piped());
        cmd.stderr(std::process::Stdio::piped());
        #[cfg(unix)]
        {
            // 子进程自成进程组，取消时按组强杀。
            cmd.process_group(0);
        }
        #[cfg(windows)]
        {
            use windows_sys::Win32::System::Threading::{CREATE_NO_WINDOW, CREATE_SUSPENDED};
            // 先挂起，加入作业对象后再恢复，保证派生进程都在作业对象内。
            cmd.creation_flags(CREATE_NO_WINDOW | CREATE_SUSPENDED);
        }
        cmd.args(&shell_cfg.args);
        cmd.arg(command);

        let mut child = cmd.spawn().map_err(|err| {
            ExecutionError::new(
                ExecutionErrorCode::SpawnFailed,
                format!("failed to spawn shell: {err}"),
            )
        })?;
        let pid = child.id();
        let mut guard = ShellProcessGuard {
            pid,
            active: self.active_pids.clone(),
        };
        #[cfg(windows)]
        {
            let started = match (pid, child.raw_handle()) {
                (Some(pid), Some(handle)) => shell_jobs::start(pid, handle),
                _ => Err("the shell has no process handle".to_owned()),
            };
            if let Err(error) = started {
                if let Some(pid) = pid {
                    shell_jobs::forget(pid);
                }
                let _ = child.start_kill();
                return Err(ExecutionError::new(
                    ExecutionErrorCode::SpawnFailed,
                    format!("failed to start shell: {error}"),
                ));
            }
        }
        #[cfg(unix)]
        let _ = &guard;
        if let Some(pid) = pid {
            self.active_pids
                .lock()
                .unwrap_or_else(|err| err.into_inner())
                .insert(pid);
        }

        let cancel = options.cancel;
        let shell_exited = CancellationToken::new();
        let mut stdout_buf = String::new();
        let mut stderr_buf = String::new();
        let stdout_task = drain_shell_pipe(
            child.stdout.take(),
            options.on_stdout,
            &mut stdout_buf,
            streamed.as_ref(),
            &shell_exited,
            cancel,
        );
        let stderr_task = drain_shell_pipe(
            child.stderr.take(),
            options.on_stderr,
            &mut stderr_buf,
            streamed.as_ref(),
            &shell_exited,
            cancel,
        );

        let deadline = timeout.map(|duration| tokio::time::Instant::now() + duration);
        let mut timed_out = false;
        let exit_status = {
            let status_fut = async {
                let expired = async {
                    match deadline {
                        Some(at) => tokio::time::sleep_until(at).await,
                        None => std::future::pending::<()>().await,
                    }
                };
                let cancelled = async {
                    match cancel {
                        Some(token) => token.cancelled().await,
                        None => std::future::pending::<()>().await,
                    }
                };
                tokio::select! {
                    status = child.wait() => return status,
                    () = expired => timed_out = true,
                    () = cancelled => {}
                }
                if let Some(pid) = child.id() {
                    kill_process_tree(pid).await;
                }
                child.wait().await
            };
            tokio::pin!(status_fut, stdout_task, stderr_task);
            let (mut stdout_done, mut stderr_done) = (false, false);
            let status_res = loop {
                tokio::select! {
                    status = &mut status_fut => break status,
                    () = &mut stdout_task, if !stdout_done => stdout_done = true,
                    () = &mut stderr_task, if !stderr_done => stderr_done = true,
                }
            };
            // 等待成功后立即解除守卫：子进程已被回收，PID 可能被复用。
            if status_res.is_ok() {
                guard.finish();
            }
            // 通知读任务子进程已退出，其后的读取受宽限期约束，避免后代进程持有管道卡住调用。
            shell_exited.cancel();
            tokio::join!(
                async {
                    if !stdout_done {
                        (&mut stdout_task).await;
                    }
                },
                async {
                    if !stderr_done {
                        (&mut stderr_task).await;
                    }
                },
            );
            status_res
        };

        if timed_out {
            tokio::time::sleep(Duration::from_millis(EXIT_STDIO_GRACE_MS)).await;
        }
        let status = match exit_status {
            Ok(status) => status,
            Err(err) => {
                return Err(ExecutionError::new(
                    ExecutionErrorCode::SpawnFailed,
                    format!("child wait failed: {err}"),
                ));
            }
        };
        if timed_out {
            return Err(ExecutionError::timeout(
                options.timeout.map(|secs| secs as u64).unwrap_or(0),
            ));
        }
        if cancel.is_some_and(CancellationToken::is_cancelled) {
            return Err(ExecutionError::aborted());
        }
        Ok(ShellOutput {
            stdout: stdout_buf,
            stderr: stderr_buf,
            exit_code: status.code().unwrap_or(0),
        })
    }
}

/// 一次 Shell 调用的输出。
#[derive(Debug, Clone)]
pub struct ShellOutput {
    pub stdout: String,
    pub stderr: String,
    pub exit_code: i32,
}

fn check_cancel(cancel: &CancellationToken, path: &Path) -> Result<(), FileError> {
    if cancel.is_cancelled() {
        return Err(FileError::aborted().with_path(path.to_string_lossy()));
    }
    Ok(())
}

fn check_cancel_exec(cancel: Option<&CancellationToken>) -> Result<(), ExecutionError> {
    if cancel.is_some_and(CancellationToken::is_cancelled) {
        return Err(ExecutionError::aborted());
    }
    Ok(())
}

/// 校验并换算超时秒数。
fn resolve_timeout(timeout: Option<f64>) -> Result<Option<Duration>, ExecutionError> {
    let Some(secs) = timeout else {
        return Ok(None);
    };
    if !secs.is_finite() || secs <= 0.0 {
        return Err(ExecutionError::new(
            ExecutionErrorCode::Timeout,
            "Invalid timeout: must be a finite number of seconds",
        ));
    }
    if secs > MAX_TIMEOUT_SECONDS {
        return Err(ExecutionError::new(
            ExecutionErrorCode::Timeout,
            format!("Invalid timeout: maximum is {MAX_TIMEOUT_SECONDS} seconds"),
        ));
    }
    Ok(Some(Duration::from_secs_f64(secs)))
}

/// 读取一条管道直到结束或进入退出宽限期，逐块解码后送出。
async fn drain_shell_pipe(
    pipe: Option<impl AsyncRead + Unpin>,
    mut callback: Option<OutputCallback<'_>>,
    retained: &mut String,
    streamed: Option<&mpsc::Sender<String>>,
    shell_exited: &CancellationToken,
    cancel: Option<&CancellationToken>,
) {
    let Some(mut pipe) = pipe else { return };
    let mut buffer = [0u8; 8192];
    let mut decoder = StreamDecoder::new();
    let mut drain_budget = Duration::from_millis(EXIT_STDIO_GRACE_MS);
    let cancelled = async {
        match cancel {
            Some(token) => token.cancelled().await,
            None => std::future::pending::<()>().await,
        }
    };
    tokio::pin!(cancelled);
    loop {
        let read = async {
            let read = pipe.read(&mut buffer);
            tokio::pin!(read);
            tokio::select! {
                biased;
                _ = shell_exited.cancelled() => {},
                result = &mut read => return result.unwrap_or(0),
            }
            // 退出宽限期只约束读管道本身；把 chunk 投递给慢消费者不消耗后续读的预算。
            if drain_budget.is_zero() {
                return 0;
            }
            let started = tokio::time::Instant::now();
            let result = tokio::time::timeout(drain_budget, &mut read).await;
            drain_budget = drain_budget.saturating_sub(started.elapsed());
            result.ok().and_then(Result::ok).unwrap_or(0)
        };
        let count = tokio::select! {
            biased;
            _ = &mut cancelled => 0,
            count = read => count,
        };
        let chunk = if count == 0 {
            decoder.finish()
        } else {
            decoder.push(&buffer[..count])
        };
        if !chunk.is_empty() {
            if let Some(callback) = callback.as_mut() {
                callback(&chunk);
            }
            if let Some(sender) = streamed {
                let _ = sender.send(chunk).await;
            } else {
                retained.push_str(&chunk);
            }
        }
        if count == 0 {
            break;
        }
    }
}

/// 跟踪一个尚未回收的子进程：`Drop` 时同步强杀，保证 future 被 drop 也不留孤儿进程。
struct ShellProcessGuard {
    pid: Option<u32>,
    active: Arc<Mutex<HashSet<u32>>>,
}

impl ShellProcessGuard {
    fn finish(&mut self) {
        if let Some(pid) = self.pid.take() {
            #[cfg(windows)]
            shell_jobs::forget(pid);
            self.active
                .lock()
                .unwrap_or_else(|err| err.into_inner())
                .remove(&pid);
        }
    }
}

impl Drop for ShellProcessGuard {
    fn drop(&mut self) {
        if let Some(pid) = self.pid {
            #[cfg(windows)]
            shell_jobs::terminate(pid);
            #[cfg(unix)]
            {
                use nix::sys::signal::{kill, Signal};
                use nix::unistd::Pid;
                let _ = kill(Pid::from_raw(-(pid as i32)), Signal::SIGKILL);
            }
            self.finish();
        }
    }
}

/// 结束一个进程树：Windows 优先结束其作业对象，其次 `taskkill /F /T /PID`；
/// Unix 按进程组强杀，失败则杀单进程。
async fn kill_process_tree(pid: u32) {
    #[cfg(windows)]
    {
        if shell_jobs::terminate(pid) {
            return;
        }
        use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;
        let mut cmd = tokio::process::Command::new("taskkill");
        cmd.args(["/F", "/T", "/PID", &pid.to_string()]);
        cmd.creation_flags(CREATE_NO_WINDOW);
        cmd.stdin(std::process::Stdio::null());
        cmd.stdout(std::process::Stdio::null());
        cmd.stderr(std::process::Stdio::null());
        let _ = cmd.status().await;
    }
    #[cfg(unix)]
    {
        use nix::sys::signal::{kill, Signal};
        use nix::unistd::Pid;
        if kill(Pid::from_raw(-(pid as i32)), Signal::SIGKILL).is_err() {
            let _ = kill(Pid::from_raw(pid as i32), Signal::SIGKILL);
        }
    }
    #[cfg(not(any(windows, unix)))]
    {
        let _ = pid;
    }
}

/// 每个运行中的 Shell 一个作业对象，按根进程 PID 索引。
///
/// 作业成员资格会被所有后代继承，因此取消时能结束 MSYS 等断掉父进程链的后代。
/// `kill_on_job_close` 只在真正强杀时打开，命令正常结束后有意留下的后台进程不会被误杀。
#[cfg(windows)]
mod shell_jobs {
    use std::collections::HashMap;
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use std::sync::{LazyLock, Mutex};

    use win32job::{ExtendedLimitInfo, Job};

    static JOBS: LazyLock<Mutex<HashMap<u32, Job>>> = LazyLock::new(Default::default);

    /// 把以 `CREATE_SUSPENDED` 创建的子进程加入作业对象，然后恢复执行。
    pub fn start(pid: u32, process: std::os::windows::io::RawHandle) -> Result<(), String> {
        if let Ok(job) = Job::create() {
            if job.assign_process(process as isize).is_ok() {
                JOBS.lock().unwrap().insert(pid, job);
            }
        }
        resume_child(pid)
    }

    /// 结束 `pid` 作业内的全部进程：打开 kill-on-close 后释放唯一的句柄。
    pub fn terminate(pid: u32) -> bool {
        let Some(job) = JOBS.lock().unwrap().remove(&pid) else {
            return false;
        };
        let mut info = ExtendedLimitInfo::new();
        info.limit_kill_on_job_close();
        job.set_extended_limit_info(&info).is_ok()
    }

    pub fn forget(pid: u32) {
        JOBS.lock().unwrap().remove(&pid);
    }

    /// 恢复以 `CREATE_SUSPENDED` 创建的子进程主线程。
    fn resume_child(pid: u32) -> Result<(), String> {
        use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
        use windows_sys::Win32::System::Diagnostics::ToolHelp::{
            CreateToolhelp32Snapshot, THREADENTRY32, TH32CS_SNAPTHREAD, Thread32First, Thread32Next,
        };
        use windows_sys::Win32::System::Threading::{
            OpenThread, ResumeThread, THREAD_SUSPEND_RESUME,
        };
        // SAFETY: 成功的系统调用返回自有句柄；枚举只写入已初始化的局部结构；
        // RAII 负责在每条路径上关闭快照与线程句柄。
        unsafe {
            let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0);
            if snapshot == INVALID_HANDLE_VALUE {
                return Err(format!(
                    "snapshot child thread: {}",
                    std::io::Error::last_os_error()
                ));
            }
            let snapshot = OwnedHandle::from_raw_handle(snapshot);
            let mut entry: THREADENTRY32 = std::mem::zeroed();
            entry.dwSize = std::mem::size_of_val(&entry) as u32;
            let mut found = Thread32First(snapshot.as_raw_handle(), &mut entry);
            let mut result = Err("child primary thread not found".into());
            while found != 0 {
                if entry.th32OwnerProcessID == pid {
                    let thread = OpenThread(THREAD_SUSPEND_RESUME, 0, entry.th32ThreadID);
                    if thread.is_null() {
                        result = Err(format!(
                            "open child thread: {}",
                            std::io::Error::last_os_error()
                        ));
                    } else {
                        let thread = OwnedHandle::from_raw_handle(thread);
                        let resumed = ResumeThread(thread.as_raw_handle());
                        result = if resumed == u32::MAX {
                            Err(format!(
                                "resume child thread: {}",
                                std::io::Error::last_os_error()
                            ))
                        } else {
                            Ok(())
                        };
                    }
                    break;
                }
                found = Thread32Next(snapshot.as_raw_handle(), &mut entry);
            }
            result
        }
    }
}

/// 解析默认 Bash 的配置，优先使用缓存的探测结果。
fn resolve_bash_shell() -> Result<ShellConfig, ExecutionError> {
    static CACHED: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
    if let Some(path) = std::env::var_os(BASH_PATH_ENV) {
        let raw = path.to_string_lossy().into_owned();
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err(ExecutionError::new(
                ExecutionErrorCode::ShellUnavailable,
                format!(
                    "{BASH_PATH_ENV} is set but empty; point it at Git Bash \
                     (e.g. C:\\Program Files\\Git\\bin\\bash.exe)."
                ),
            ));
        }
        return validate_bash_path(Path::new(trimmed), BASH_PATH_ENV);
    }
    if let Some(path) = CACHED.get() {
        return Ok(ShellConfig {
            program: path.clone(),
            args: vec!["-c".to_string()],
        });
    }
    let found = discover_bash()?;
    let _ = CACHED.set(found.clone());
    Ok(ShellConfig {
        program: found,
        args: vec!["-c".to_string()],
    })
}

fn validate_bash_path(path: &Path, source: &str) -> Result<ShellConfig, ExecutionError> {
    if is_wsl_bash_path(path) {
        return Err(ExecutionError::new(
            ExecutionErrorCode::ShellUnavailable,
            format!(
                "{source} points at the WSL launcher ({}). The bash tool needs Git Bash \
                 (or another MSYS2/Cygwin bash) so Windows paths and the host cwd work; \
                 point {BASH_PATH_ENV} at e.g. C:\\Program Files\\Git\\bin\\bash.exe.",
                path.display()
            ),
        ));
    }
    if !path.is_file() {
        return Err(ExecutionError::new(
            ExecutionErrorCode::ShellUnavailable,
            format!("{source} not found: {}", path.display()),
        ));
    }
    Ok(ShellConfig {
        program: path.to_path_buf(),
        args: vec!["-c".to_string()],
    })
}

/// 判定路径是否为 Windows 自带的 WSL 启动器。
fn is_wsl_bash_path(path: &Path) -> bool {
    let text = path
        .to_string_lossy()
        .replace('/', "\\")
        .to_ascii_lowercase();
    text.ends_with("\\windows\\system32\\bash.exe") || text.ends_with("\\windows\\sysnative\\bash.exe")
}

/// 探测本机可用的 Bash。
#[cfg(windows)]
fn discover_bash() -> Result<PathBuf, ExecutionError> {
    for root in windows_git_install_roots() {
        if let Some(shell) = git_bash_at(&root) {
            return Ok(shell);
        }
    }
    // 便携版可能只把 `cmd\` 目录放进 PATH。
    if let Some(found) = run_probe("where", &["git.exe"]) {
        for line in found.lines() {
            if let Some(root) = git_install_root(Path::new(line.trim())) {
                if let Some(shell) = git_bash_at(&root) {
                    return Ok(shell);
                }
            }
        }
    }
    // `where bash.exe`：跳过全部 WSL 启动器。
    if let Some(found) = run_probe("where", &["bash.exe"]) {
        for line in found.lines() {
            let candidate = PathBuf::from(line.trim());
            if !line.trim().is_empty()
                && candidate.is_file()
                && !is_wsl_bash_path(&candidate)
            {
                return Ok(candidate);
            }
        }
    }
    Err(ExecutionError::new(
        ExecutionErrorCode::ShellUnavailable,
        format!(
            "bash not found. Install Git for Windows \
             (https://git-scm.com/download/win), or set {BASH_PATH_ENV} to its \
             bin\\bash.exe. The WSL launcher (C:\\Windows\\System32\\bash.exe) is not \
             supported: it cannot run Windows-path commands in the host cwd."
        ),
    ))
}

/// 探测本机可用的 Bash。
#[cfg(not(windows))]
fn discover_bash() -> Result<PathBuf, ExecutionError> {
    for candidate in ["/bin/bash", "/usr/bin/bash"] {
        if Path::new(candidate).is_file() {
            return Ok(PathBuf::from(candidate));
        }
    }
    if let Some(found) = run_probe("which", &["bash"]) {
        let trimmed = found.trim();
        if !trimmed.is_empty() && Path::new(trimmed).is_file() {
            return Ok(PathBuf::from(trimmed));
        }
    }
    if Path::new("/bin/sh").is_file() {
        return Ok(PathBuf::from("/bin/sh"));
    }
    Err(ExecutionError::new(
        ExecutionErrorCode::ShellUnavailable,
        "bash not found; install bash or set ONEZ_BASH_PATH.",
    ))
}

/// 常见 Git for Windows 安装根列表。
#[cfg(windows)]
fn windows_git_install_roots() -> Vec<PathBuf> {
    let mut roots: Vec<PathBuf> = Vec::new();
    let mut push = |root: PathBuf| {
        if !roots.contains(&root) {
            roots.push(root);
        }
    };
    for var in ["ProgramFiles", "ProgramW6432", "ProgramFiles(x86)"] {
        if let Some(base) = std::env::var_os(var) {
            push(PathBuf::from(base).join("Git"));
        }
    }
    if let Some(local) = std::env::var_os("LOCALAPPDATA") {
        push(PathBuf::from(local).join("Programs").join("Git"));
    }
    roots
}

/// 由 `git.exe` 路径反推安装根：`<root>\cmd\git.exe`、`<root>\bin\git.exe`
/// 或 `<root>\mingw64\bin\git.exe`。
#[cfg(windows)]
fn git_install_root(git_exe: &Path) -> Option<PathBuf> {
    let dir = git_exe.parent()?;
    let name = dir.file_name()?.to_string_lossy().to_ascii_lowercase();
    if name == "cmd" {
        return dir.parent().map(Path::to_path_buf);
    }
    if name == "bin" {
        let parent = dir.parent()?;
        if matches!(
            parent
                .file_name()?
                .to_string_lossy()
                .to_ascii_lowercase()
                .as_str(),
            "mingw64" | "mingw32"
        ) {
            return parent.parent().map(Path::to_path_buf);
        }
        return Some(parent.to_path_buf());
    }
    None
}

#[cfg(windows)]
fn git_bash_at(root: &Path) -> Option<PathBuf> {
    [
        root.join("bin").join("bash.exe"),
        root.join("usr").join("bin").join("bash.exe"),
    ]
    .into_iter()
    .find(|candidate| candidate.is_file())
}

/// 运行一条短探测命令，返回解码后的标准输出；失败或超时返回 `None`。
fn run_probe(program: &str, args: &[&str]) -> Option<String> {
    let mut cmd = std::process::Command::new(program);
    cmd.args(args);
    cmd.stdin(std::process::Stdio::null());
    cmd.stdout(std::process::Stdio::piped());
    cmd.stderr(std::process::Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    let output = cmd.output().ok()?;
    if !output.status.success() {
        return None;
    }
    let text = super::output_decode::decode_output(&output.stdout);
    if text.trim().is_empty() {
        None
    } else {
        Some(text)
    }
}

/// Windows 上是否存在可用的 Git Bash（排除 WSL 启动器）。
#[cfg(windows)]
pub fn git_bash_available() -> bool {
    static AVAILABLE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *AVAILABLE.get_or_init(|| {
        if let Some(path) = std::env::var_os(BASH_PATH_ENV) {
            let candidate = PathBuf::from(path);
            return candidate.is_file() && !is_wsl_bash_path(&candidate);
        }
        discover_bash().is_ok()
    })
}

#[cfg(not(windows))]
pub fn git_bash_available() -> bool {
    false
}
