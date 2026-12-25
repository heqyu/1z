//! Keep model-facing tool names and the actual built-in tools in sync across work modes.

use super::{Notify, UiEvent};
use crate::agent::adapt_builtin_tool;
use crate::diff::SnapshotTool;
use crate::engine::AgentTool;
use crate::mode::WorkMode;
use crate::paths::AppPaths;
use crate::tools::{
    MEMORY_DELETE_TOOL, MEMORY_LIST_TOOL, MEMORY_READ_TOOL, MEMORY_WRITE_TOOL, TODO_WRITE_TOOL,
};
use rpi_tools::{
    create_bash_tool, create_edit_tool, create_read_tool, create_write_tool, ExecutionToolContext,
    OsExecutionEnv,
};
#[cfg(windows)]
use std::path::PathBuf;
use std::sync::Arc;

/// Tool names active for a run in the default (collab) mode.
pub fn active_tool_names() -> Vec<&'static str> {
    active_tool_names_for(WorkMode::Collab)
}

/// Whether a POSIX `bash.exe` (Git for Windows or similar) is installed. `bash.exe` under the
/// Windows directory is the WSL launcher and does not count.
#[cfg(windows)]
fn git_bash_available() -> bool {
    static AVAILABLE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *AVAILABLE.get_or_init(|| {
        let system_root =
            std::env::var_os("SystemRoot").map(|root| root.to_string_lossy().to_ascii_lowercase());
        let on_path = std::env::var_os("PATH").is_some_and(|path| {
            std::env::split_paths(&path).any(|dir| {
                let lower = dir.to_string_lossy().to_ascii_lowercase();
                let inside_windows = system_root
                    .as_deref()
                    .is_some_and(|root| !root.is_empty() && lower.starts_with(root));
                !inside_windows && dir.join("bash.exe").is_file()
            })
        });
        on_path
            || ["ProgramFiles", "ProgramFiles(x86)", "LOCALAPPDATA"]
                .iter()
                .any(|var| {
                    std::env::var_os(var).is_some_and(|base| {
                        let base = PathBuf::from(base);
                        base.join("Git").join("bin").join("bash.exe").is_file()
                            || base
                                .join("Programs")
                                .join("Git")
                                .join("bin")
                                .join("bash.exe")
                                .is_file()
                    })
                })
    })
}

/// Name of the single shell tool offered in PTC mode on this machine: `bash` everywhere except
/// Windows, where fastsh is preferred and PowerShell is the fallback when no bash is installed.
pub fn ptc_shell_tool_name() -> &'static str {
    #[cfg(windows)]
    {
        if crate::tools::fastsh_available() {
            crate::tools::FASTSH_TOOL
        } else if git_bash_available() {
            "bash"
        } else {
            "powershell"
        }
    }
    #[cfg(not(windows))]
    {
        "bash"
    }
}

/// Tool names active for a run in `mode` (used in the system prompt). PTC offers exactly one
/// shell.
pub fn active_tool_names_for(mode: WorkMode) -> Vec<&'static str> {
    if mode == WorkMode::Ptc {
        return vec![ptc_shell_tool_name()];
    }
    let mut names = vec!["read", "write", "edit"];
    #[cfg(windows)]
    {
        if crate::tools::fastsh_available() {
            names.push(crate::tools::FASTSH_TOOL);
        } else {
            names.push("bash");
            names.push("powershell");
        }
    }
    #[cfg(not(windows))]
    names.push("bash");
    names.push(TODO_WRITE_TOOL);
    names.push(crate::ask_user::ASK_USER_QUESTION_TOOL);
    names.push(MEMORY_READ_TOOL);
    names.push(MEMORY_WRITE_TOOL);
    names.push(MEMORY_DELETE_TOOL);
    names.push(MEMORY_LIST_TOOL);
    if mode.uses_subagent() {
        names.push(crate::subagent::SUBAGENT_TOOL);
    }
    names
}

/// The single shell tool of PTC mode (see [`ptc_shell_tool_name`]).
fn ptc_shell_tool(ctx: &ExecutionToolContext, workspace: &std::path::Path) -> Arc<dyn AgentTool> {
    #[cfg(windows)]
    {
        if let Some(fastsh) = crate::tools::find_fastsh() {
            return Arc::new(crate::tools::FastshTool::new(
                fastsh,
                workspace.to_path_buf(),
            ));
        }
        if !git_bash_available() {
            return adapt_builtin_tool(rpi_tools::create_powershell_tool(ctx));
        }
    }
    let _ = workspace;
    adapt_builtin_tool(create_bash_tool(ctx, None))
}

pub(super) fn build_tools(
    paths: &AppPaths,
    workspace: &std::path::Path,
    notify: &Notify,
    session_id: &str,
    mode: WorkMode,
    subagent_runtime: Option<crate::subagent::SubagentRuntime>,
    questions: Arc<crate::ask_user::AskUserBroker>,
) -> Vec<Arc<dyn AgentTool>> {
    let env = Arc::new(OsExecutionEnv::with_cwd(workspace.to_path_buf()));
    let env_dyn: Arc<dyn rpi_tools::ExecutionEnv> = env.clone();
    let mut_env: Arc<dyn rpi_tools::MutatingEnv> = env.clone();
    let ctx = ExecutionToolContext::new(env_dyn, Some(mut_env));
    if mode == WorkMode::Ptc {
        return vec![ptc_shell_tool(&ctx, workspace)];
    }
    let write: Arc<dyn AgentTool> = Arc::new(SnapshotTool::new(
        adapt_builtin_tool(create_write_tool(&ctx)),
        paths.clone(),
        workspace.to_path_buf(),
        session_id.to_string(),
    ));
    let edit: Arc<dyn AgentTool> = Arc::new(SnapshotTool::new(
        adapt_builtin_tool(create_edit_tool(&ctx)),
        paths.clone(),
        workspace.to_path_buf(),
        session_id.to_string(),
    ));
    let read_options = rpi_tools::ReadToolOptions {
        image_processor: Some(Arc::new(crate::image::OriginalImageProcessor)),
        ..rpi_tools::ReadToolOptions::default()
    };
    let mut tools: Vec<Arc<dyn AgentTool>> = vec![
        adapt_builtin_tool(create_read_tool(&ctx, Some(read_options))),
        write,
        edit,
    ];
    // On Windows, prefer fastsh for shell commands: it runs POSIX syntax in-process for its
    // builtins instead of spawning bash.exe / powershell.exe per call. Fall back to the
    // built-in shell tools when fastsh is not installed.
    #[cfg(windows)]
    {
        if let Some(fastsh) = crate::tools::find_fastsh() {
            tools.push(Arc::new(crate::tools::FastshTool::new(
                fastsh,
                workspace.to_path_buf(),
            )));
        } else {
            tools.push(adapt_builtin_tool(create_bash_tool(&ctx, None)));
            tools.push(adapt_builtin_tool(rpi_tools::create_powershell_tool(&ctx)));
        }
    }
    #[cfg(not(windows))]
    tools.push(adapt_builtin_tool(create_bash_tool(&ctx, None)));
    let notify_todos = notify.clone();
    let todo_session_id = session_id.to_string();
    tools.push(Arc::new(crate::tools::TodoWriteTool::new(move |todos| {
        notify_todos(UiEvent::TodosUpdated {
            session_id: todo_session_id.clone(),
            todos,
        });
    })));
    let notify_question = notify.clone();
    tools.push(Arc::new(crate::ask_user::AskUserQuestionTool::new(
        session_id.to_string(),
        questions,
        move |event| notify_question(event),
    )));
    let notify_memory = notify.clone();
    tools.extend(crate::tools::memory_tools(
        paths.user_memory_dir(),
        AppPaths::project_memory_dir(workspace),
        move || notify_memory(UiEvent::MemoryChanged),
    ));
    if mode.uses_subagent() {
        let subagent = match subagent_runtime {
            Some(runtime) => crate::subagent::SubagentTool::new(runtime),
            None => crate::subagent::SubagentTool::schema_only(),
        };
        tools.push(Arc::new(subagent));
    }
    tools
}
