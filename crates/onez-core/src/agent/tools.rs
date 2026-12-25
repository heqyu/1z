//! 让模型可见的工具名与实际注册的内置工具在各工作模式下保持一致。

use super::{Notify, UiEvent};
use crate::diff::SnapshotTool;
use crate::engine::AgentTool;
use crate::mode::WorkMode;
use crate::paths::AppPaths;
use crate::tools::{
    create_bash_tool, create_edit_tool, create_powershell_tool, create_read_tool, create_write_tool,
    ReadToolOptions, WorkspaceEnv, MEMORY_DELETE_TOOL, MEMORY_LIST_TOOL, MEMORY_READ_TOOL,
    MEMORY_WRITE_TOOL, TODO_WRITE_TOOL,
};
use std::sync::Arc;

/// 默认（协作）模式下一次运行启用的工具名。
pub fn active_tool_names() -> Vec<&'static str> {
    active_tool_names_for(WorkMode::Collab)
}

/// Windows 上是否安装了可用的 POSIX Bash（Git Bash 或类似实现）；`System32` 下的
/// WSL 启动器不算。
#[cfg(windows)]
fn git_bash_available() -> bool {
    crate::tools::git_bash_available()
}

/// 本机 PTC 模式提供的唯一 Shell 工具名：除 Windows 外都是 `bash`；Windows 上优先
/// fastsh，没有安装 bash 时退到 PowerShell。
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

/// `mode` 下启用的工具名（写入系统提示词）；PTC 只提供一个 Shell 工具。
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

/// PTC 模式的唯一 Shell 工具（见 [`ptc_shell_tool_name`]）。
fn ptc_shell_tool(env: Arc<WorkspaceEnv>, workspace: &std::path::Path) -> Arc<dyn AgentTool> {
    #[cfg(windows)]
    {
        if let Some(fastsh) = crate::tools::find_fastsh() {
            return Arc::new(crate::tools::FastshTool::new(
                fastsh,
                workspace.to_path_buf(),
            ));
        }
        if !git_bash_available() {
            return create_powershell_tool(env);
        }
    }
    let _ = workspace;
    create_bash_tool(env, None)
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
    let env = Arc::new(WorkspaceEnv::new(workspace.to_path_buf()));
    if mode == WorkMode::Ptc {
        return vec![ptc_shell_tool(env, workspace)];
    }
    let write: Arc<dyn AgentTool> = Arc::new(SnapshotTool::new(
        create_write_tool(env.clone()),
        paths.clone(),
        workspace.to_path_buf(),
        session_id.to_string(),
    ));
    let edit: Arc<dyn AgentTool> = Arc::new(SnapshotTool::new(
        create_edit_tool(env.clone()),
        paths.clone(),
        workspace.to_path_buf(),
        session_id.to_string(),
    ));
    let read_options = ReadToolOptions {
        auto_resize_images: false,
    };
    let mut tools: Vec<Arc<dyn AgentTool>> = vec![
        create_read_tool(env.clone(), Some(read_options)),
        write,
        edit,
    ];
    // Windows 上优先用 fastsh：它的内建命令在进程内执行，不必为每条命令拉起
    // bash.exe / powershell.exe。没有安装时退到内置 Shell 工具。
    #[cfg(windows)]
    {
        if let Some(fastsh) = crate::tools::find_fastsh() {
            tools.push(Arc::new(crate::tools::FastshTool::new(
                fastsh,
                workspace.to_path_buf(),
            )));
        } else {
            tools.push(create_bash_tool(env.clone(), None));
            tools.push(create_powershell_tool(env));
        }
    }
    #[cfg(not(windows))]
    tools.push(create_bash_tool(env, None));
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
