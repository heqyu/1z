//! 智能体可用的全部内置工具与它们共享的执行底座。
//!
//! - 文件与 Shell 工具（`read` / `write` / `edit` / `bash` / `powershell`）与执行环境
//!   [`WorkspaceEnv`]：见各子模块。
//! - `fastsh`：Windows 上已安装 fastsh 时替代 bash / powershell 的 Shell 工具。
//! - `todo_write`：维护会话任务列表，显示在右侧概览面板。
//! - `memory_read` / `memory_write` / `memory_delete` / `memory_list`：项目级与用户级长期记忆。

mod bash;
mod edit;
mod edit_diff;
mod env;
mod error;
mod fastsh;
mod memory;
mod mutation_queue;
mod output_decode;
mod path;
mod powershell;
mod read;
mod shell_capture;
mod todo;
mod truncate;
mod write;

pub use bash::{
    create_bash_tool, BashFailureKind, BashToolDetails, BashToolOptions,
    DEFAULT_BASH_TIMEOUT_SECONDS,
};
pub use edit::create_edit_tool;
pub use env::WorkspaceEnv;
pub use fastsh::{fastsh_available, find_fastsh, FastshTool, FASTSH_TOOL};
pub use memory::{
    memory_tools, MEMORY_DELETE_TOOL, MEMORY_LIST_TOOL, MEMORY_READ_TOOL, MEMORY_WRITE_TOOL,
};
pub use powershell::create_powershell_tool;
pub use read::{create_read_tool, ReadToolOptions};
pub use todo::{TodoWriteTool, TODO_WRITE_TOOL};
pub use truncate::{
    format_size, truncate_head, truncate_tail, TruncationLimit, TruncationOptions,
    TruncationResult, DEFAULT_MAX_BYTES, DEFAULT_MAX_LINES,
};
pub use write::create_write_tool;

pub(crate) use env::git_bash_available;
