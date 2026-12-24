//! System prompt assembly and token estimates shared by the agent and desktop preview.

use super::tools::build_tools;
use super::{active_tool_names_for, Notify};
use crate::memory::{load_context_files, load_memory};
use crate::mode::WorkMode;
use crate::paths::AppPaths;
use crate::prompt::{
    build_system_prompt_with_template, load_mode_template, CheckpointSection, ModePrompt,
    PromptParts,
};
use crate::skills::load_skills;
use std::sync::Arc;

/// Assembles the system prompt exactly as a run would for `workspace` and `model`: reads the
/// current skills, memory and project instruction files from disk and includes the active tools.
pub fn assemble_system_prompt(
    paths: &AppPaths,
    workspace: &std::path::Path,
    model: &str,
) -> String {
    assemble_system_prompt_for(paths, workspace, model, &[])
}

/// Like [`assemble_system_prompt`], also naming the MCP servers active for this run/session.
pub fn assemble_system_prompt_for(
    paths: &AppPaths,
    workspace: &std::path::Path,
    model: &str,
    mcp_servers: &[String],
) -> String {
    assemble_system_prompt_with_goal(paths, workspace, model, mcp_servers, None)
}

/// Like [`assemble_system_prompt_for`], also injecting the persistent session goal (`/goal`).
pub fn assemble_system_prompt_with_goal(
    paths: &AppPaths,
    workspace: &std::path::Path,
    model: &str,
    mcp_servers: &[String],
    goal: Option<&str>,
) -> String {
    assemble_system_prompt_with_filters(paths, workspace, model, mcp_servers, goal, &[])
}

/// Assembles the system prompt while excluding skills disabled for the session.
pub fn assemble_system_prompt_with_filters(
    paths: &AppPaths,
    workspace: &std::path::Path,
    model: &str,
    mcp_servers: &[String],
    goal: Option<&str>,
    disabled_skills: &[String],
) -> String {
    assemble_system_prompt_with(
        paths,
        workspace,
        model,
        &PromptOptions {
            mcp_servers,
            goal,
            disabled_skills,
            ..PromptOptions::default()
        },
    )
}

/// Like [`assemble_system_prompt_with_filters`], also naming the session (`session_id`, its
/// scratch `Temp dir` and per-session MCP/skill disable lists) the prompt is built for.
pub fn assemble_system_prompt_for_session(
    paths: &AppPaths,
    workspace: &std::path::Path,
    model: &str,
    mcp_servers: &[String],
    goal: Option<&str>,
    disabled_skills: &[String],
    session_id: &str,
) -> String {
    assemble_system_prompt_with(
        paths,
        workspace,
        model,
        &PromptOptions {
            mcp_servers,
            goal,
            disabled_skills,
            session_id,
            ..PromptOptions::default()
        },
    )
}

/// Session-dependent inputs of the system prompt. The default value describes a collab-mode
/// prompt without role, MCP servers, goal or session.
#[derive(Debug, Clone, Default)]
pub struct PromptOptions<'a> {
    pub mode: WorkMode,
    /// The user's role (see [`crate::mode::resolve_role`]); `None` renders the fallback text.
    pub role: Option<&'a str>,
    /// Snapshot paragraph of modes that take a workspace checkpoint.
    pub checkpoint: CheckpointSection,
    /// MCP servers active for the session; ignored by modes that do not connect MCP.
    pub mcp_servers: &'a [String],
    pub goal: Option<&'a str>,
    pub disabled_skills: &'a [String],
    pub session_id: &'a str,
}

/// The checkpoint paragraph for a prompt in `mode`: the snapshot's review commands when
/// `checkpoint` names one, `missing` when the mode takes checkpoints but none exists, and
/// nothing for modes without checkpoints.
pub fn checkpoint_prompt_section(
    paths: &AppPaths,
    workspace: &std::path::Path,
    mode: WorkMode,
    checkpoint: Option<&str>,
    missing: CheckpointSection,
) -> CheckpointSection {
    if !mode.takes_checkpoint() {
        return CheckpointSection::None;
    }
    match checkpoint {
        Some(commit) => {
            let (stat_command, diff_command) =
                crate::checkpoint::review_commands(paths, workspace, commit);
            CheckpointSection::Snapshot {
                commit: commit.to_string(),
                stat_command,
                diff_command,
            }
        }
        None => missing,
    }
}

/// Assembles the system prompt exactly as a run in `options.mode` would: the mode's template
/// filled with the current skills, memory and project instruction files. Blank mode yields an
/// empty prompt without reading any of them.
pub fn assemble_system_prompt_with(
    paths: &AppPaths,
    workspace: &std::path::Path,
    model: &str,
    options: &PromptOptions<'_>,
) -> String {
    let mode = options.mode;
    if !mode.uses_prompt() {
        return String::new();
    }
    let mut skills = load_skills(&paths.skill_roots(workspace)).skills;
    if !options.disabled_skills.is_empty() {
        skills.retain(|skill| {
            !options
                .disabled_skills
                .iter()
                .any(|name| name == &skill.name)
        });
    }
    let memory = load_memory(paths, workspace);
    let context_files = load_context_files(paths, workspace);
    let tools = active_tool_names_for(mode);
    let template = load_mode_template(paths, mode);
    let user_memory_dir = paths.user_memory_dir();
    let mcp_servers: &[String] = if mode.uses_mcp() {
        options.mcp_servers
    } else {
        &[]
    };
    build_system_prompt_with_template(
        &PromptParts {
            workspace,
            skills: &skills,
            memory: &memory,
            context_files: &context_files,
            tools: &tools,
            model,
            mcp_servers,
            goal: options.goal,
            session_id: options.session_id,
            mode: ModePrompt {
                mode,
                role: options.role,
                checkpoint: options.checkpoint.clone(),
                user_memory_dir: Some(&user_memory_dir),
            },
        },
        &template,
    )
}

/// Token estimates of the assembled system prompt split into its main parts.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SystemPromptTokens {
    /// Template, environment, goal and memory (everything outside the sections below).
    pub base: u64,
    pub skills: u64,
    pub project_instructions: u64,
    pub mcp: u64,
}

fn markdown_section<'a>(prompt: &'a str, header: &str) -> &'a str {
    let Some(start) = prompt.find(header) else {
        return "";
    };
    let before_ok = start == 0 || prompt.as_bytes()[start - 1] == b'\n';
    if !before_ok {
        return "";
    }
    let rest = &prompt[start + header.len()..];
    let end = rest
        .match_indices("\n## ")
        .map(|(index, _)| index)
        .next()
        .unwrap_or(rest.len());
    &prompt[start..start + header.len() + end]
}

/// Splits the assembled system prompt into base/skills/project-instructions/MCP token estimates.
pub fn system_prompt_tokens(
    paths: &AppPaths,
    workspace: &std::path::Path,
    model: &str,
    mcp_servers: &[String],
    goal: Option<&str>,
    disabled_skills: &[String],
) -> SystemPromptTokens {
    system_prompt_tokens_with(
        paths,
        workspace,
        model,
        &PromptOptions {
            mcp_servers,
            goal,
            disabled_skills,
            ..PromptOptions::default()
        },
    )
}

/// Like [`system_prompt_tokens`] for the prompt of `options.mode`.
pub fn system_prompt_tokens_with(
    paths: &AppPaths,
    workspace: &std::path::Path,
    model: &str,
    options: &PromptOptions<'_>,
) -> SystemPromptTokens {
    let prompt = assemble_system_prompt_with(paths, workspace, model, options);
    let total = crate::util::estimate_tokens(&prompt);
    let skills = crate::util::estimate_tokens(markdown_section(&prompt, "## Skills"));
    let project_instructions =
        crate::util::estimate_tokens(markdown_section(&prompt, "## Project instructions"));
    let mcp = crate::util::estimate_tokens(markdown_section(&prompt, "## MCP"));
    let parts = skills
        .saturating_add(project_instructions)
        .saturating_add(mcp);
    SystemPromptTokens {
        base: total.saturating_sub(parts),
        skills,
        project_instructions,
        mcp,
    }
}

/// Estimated tokens of the built-in tool schemas sent with every collab-mode request.
pub fn builtin_tool_schema_tokens(paths: &AppPaths, workspace: &std::path::Path) -> u64 {
    builtin_tool_schema_tokens_for(paths, workspace, WorkMode::Collab)
}

/// Estimated tokens of the built-in tool schemas sent with every request in `mode`.
pub fn builtin_tool_schema_tokens_for(
    paths: &AppPaths,
    workspace: &std::path::Path,
    mode: WorkMode,
) -> u64 {
    let notify: Notify = Arc::new(|_| {});
    let tools = build_tools(
        paths,
        workspace,
        &notify,
        "",
        mode,
        None,
        std::sync::Arc::new(crate::ask_user::AskUserBroker::default()),
    );
    tools
        .iter()
        .filter_map(|tool| serde_json::to_string(tool.schema()).ok())
        .map(|schema| crate::util::estimate_tokens(&schema))
        .sum()
}

/// Estimated fixed per-request tokens that accompany the active transcript: the assembled system
/// prompt (skills / memory / project instructions / goal), built-in tool schemas and a small
/// framing allowance. Used when no provider usage anchor exists in the active context yet
/// (new sessions and right after `/compact`) so the context meter does not undercount.
pub fn estimate_static_overhead_tokens(
    paths: &AppPaths,
    workspace: &std::path::Path,
    model: &str,
    mcp_servers: &[String],
    goal: Option<&str>,
) -> u64 {
    estimate_static_overhead_tokens_filtered(paths, workspace, model, mcp_servers, goal, &[])
}

/// Like [`estimate_static_overhead_tokens`], excluding skills disabled for the session.
pub fn estimate_static_overhead_tokens_filtered(
    paths: &AppPaths,
    workspace: &std::path::Path,
    model: &str,
    mcp_servers: &[String],
    goal: Option<&str>,
    disabled_skills: &[String],
) -> u64 {
    estimate_static_overhead_tokens_with(
        paths,
        workspace,
        model,
        &PromptOptions {
            mcp_servers,
            goal,
            disabled_skills,
            ..PromptOptions::default()
        },
    )
}

/// Like [`estimate_static_overhead_tokens`] for the prompt and tool set of `options.mode`.
pub fn estimate_static_overhead_tokens_with(
    paths: &AppPaths,
    workspace: &std::path::Path,
    model: &str,
    options: &PromptOptions<'_>,
) -> u64 {
    let prompt = assemble_system_prompt_with(paths, workspace, model, options);
    let mut tokens = crate::util::estimate_tokens(&prompt);
    tokens = tokens.saturating_add(builtin_tool_schema_tokens_for(
        paths,
        workspace,
        options.mode,
    ));
    // Remote MCP tool schemas are only known after connecting; allow a modest estimate per
    // active server until the next provider response anchors the exact usage.
    if options.mode.uses_mcp() {
        tokens = tokens.saturating_add(options.mcp_servers.len() as u64 * 320);
    }
    tokens.saturating_add(16)
}
