//! 工具层结构化错误：文件操作与子进程执行两类独立错误码。

use std::fmt;

/// 文件操作错误码，区分常见失败场景。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileErrorCode {
    NotFound,
    PermissionDenied,
    IsDirectory,
    Invalid,
    Aborted,
    Io,
}

impl FileErrorCode {
    pub fn as_str(self) -> &'static str {
        match self {
            FileErrorCode::NotFound => "not_found",
            FileErrorCode::PermissionDenied => "permission_denied",
            FileErrorCode::IsDirectory => "is_directory",
            FileErrorCode::Invalid => "invalid",
            FileErrorCode::Aborted => "aborted",
            FileErrorCode::Io => "io",
        }
    }
}

impl fmt::Display for FileErrorCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// 文件操作错误，携带错误码、说明与可选路径。
#[derive(Debug)]
pub struct FileError {
    pub code: FileErrorCode,
    pub message: String,
    pub path: Option<String>,
}

impl FileError {
    pub fn new(code: FileErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            path: None,
        }
    }

    pub fn with_path(mut self, path: impl Into<String>) -> Self {
        self.path = Some(path.into());
        self
    }

    /// 取消导致的错误。
    pub fn aborted() -> Self {
        Self::new(FileErrorCode::Aborted, "operation aborted")
    }

    /// 路径不存在的错误。
    pub fn not_found(path: impl Into<String>) -> Self {
        let path = path.into();
        Self::new(FileErrorCode::NotFound, format!("path not found: {path}")).with_path(path)
    }

    /// 将 `std::io::Error` 归类为文件错误。
    pub fn from_io(err: &std::io::Error, path: Option<&str>) -> Self {
        use std::io::ErrorKind;
        let code = match err.kind() {
            ErrorKind::NotFound => FileErrorCode::NotFound,
            ErrorKind::PermissionDenied => FileErrorCode::PermissionDenied,
            ErrorKind::AlreadyExists => FileErrorCode::Invalid,
            ErrorKind::TimedOut | ErrorKind::Interrupted => FileErrorCode::Aborted,
            ErrorKind::Unsupported => FileErrorCode::Invalid,
            _ => match err.raw_os_error() {
                #[cfg(unix)]
                Some(21) => FileErrorCode::IsDirectory,
                #[cfg(unix)]
                Some(20) => FileErrorCode::Io,
                _ => FileErrorCode::Io,
            },
        };
        let mut error = FileError::new(code, err.to_string());
        if let Some(path) = path {
            error = error.with_path(path);
        }
        error
    }
}

impl fmt::Display for FileError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.path {
            Some(path) => write!(f, "{}: {} (path: {path})", self.code, self.message),
            None => write!(f, "{}: {}", self.code, self.message),
        }
    }
}

impl std::error::Error for FileError {}

/// 子进程执行错误码。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExecutionErrorCode {
    ShellUnavailable,
    Timeout,
    Aborted,
    SpawnFailed,
    Io,
}

impl ExecutionErrorCode {
    pub fn as_str(self) -> &'static str {
        match self {
            ExecutionErrorCode::ShellUnavailable => "shell_unavailable",
            ExecutionErrorCode::Timeout => "timeout",
            ExecutionErrorCode::Aborted => "aborted",
            ExecutionErrorCode::SpawnFailed => "spawn_failed",
            ExecutionErrorCode::Io => "io",
        }
    }
}

impl fmt::Display for ExecutionErrorCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// 子进程执行错误，条件可克隆以便随采集结果一并传回。
#[derive(Debug, Clone)]
pub struct ExecutionError {
    pub code: ExecutionErrorCode,
    pub message: String,
}

impl ExecutionError {
    pub fn new(code: ExecutionErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    pub fn aborted() -> Self {
        Self::new(ExecutionErrorCode::Aborted, "command aborted")
    }

    pub fn timeout(seconds: u64) -> Self {
        Self::new(
            ExecutionErrorCode::Timeout,
            format!("command timed out after {seconds}s"),
        )
    }
}

impl fmt::Display for ExecutionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}

impl std::error::Error for ExecutionError {}
