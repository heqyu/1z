//! Prompt assembly. Two layers keep the prompt-cache prefix stable:
//!
//! - the **system prompt** is static: the mode template with its fixed placeholders filled
//!   (`role`, `checkpoint`, `tools`) and every session-varying section left to the context;
//! - the **session context** is built once when a session starts and sent as its first user
//!   message: workspace paths, scratch directory, git baseline, project instructions, memory and
//!   skills.
//!
//! Every user turn is wrapped in `<user_query>` and tagged with whether it is the user's own
//! message or a steering message sent while a run was active.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use crate::memory::{ContextFile, MemoryState, MAX_INDEX_CONTEXT_CHARS};
use crate::mode::WorkMode;
use crate::paths::AppPaths;
use crate::skills::{format_skills_for_prompt, Skill};

/// Everything that feeds the static system prompt for one run. Session-varying state (workspace
/// paths, scratch directory, git baseline, project instructions, memory indexes and skills) is
/// built by [`build_session_context`] and sent as the session's context message instead, so the
/// system prompt stays identical across sessions and keeps the prompt cache prefix stable.
pub struct PromptParts<'a> {
    /// User-level standing instructions (`~/.agents/AGENTS.md`); project instructions live in the
    /// session context and override these on conflict.
    pub user_instructions: &'a [ContextFile],
    pub tools: &'a [&'a str],
    /// Work mode and the inputs only some modes render.
    pub mode: ModePrompt<'a>,
}

/// Work-mode inputs of the system prompt. The default is the collab mode without a configured
/// role.
#[derive(Debug, Clone, Default)]
pub struct ModePrompt<'a> {
    pub mode: WorkMode,
    /// The user's role and scope of responsibility (`{{role}}`).
    pub role: Option<&'a str>,
    /// Workspace snapshot of the current run (`{{checkpoint}}`); rendered with the user turn,
    /// never in the static system prompt.
    pub checkpoint: CheckpointSection,
    /// User-level memory directory; PTC names it so notes can be read with the shell.
    pub user_memory_dir: Option<&'a Path>,
}

/// Inputs of the session context message built when a session starts.
pub struct SessionContextParts<'a> {
    pub workspace: &'a Path,
    pub session_id: &'a str,
    pub platform: &'a str,
    pub started_date: String,
    pub skills: &'a [Skill],
    pub memory: &'a MemoryState,
    /// Standing instruction files; user-level entries are excluded (they live in the system
    /// prompt) and workspace entries are included here.
    pub context_files: &'a [ContextFile],
    /// Memory directories named in the PTC read-only memory section.
    pub user_memory_dir: Option<&'a Path>,
    /// MCP servers active for this session (empty when the mode does not connect MCP).
    pub mcp_servers: &'a [String],
    /// Work mode of the session, so the context can describe mode-specific resources.
    pub mode: WorkMode,
    /// True for a brand-new session: the git baseline is captured now. False when the context
    /// message is re-sent after compaction, where only the stable parts are repeated.
    pub fresh: bool,
}

/// What the `{{checkpoint}}` placeholder renders.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum CheckpointSection {
    /// The mode takes no checkpoint; the placeholder renders nothing.
    #[default]
    None,
    /// The snapshot is taken when the run starts (prompt previews outside a run).
    Pending,
    /// Taking the snapshot failed.
    Unavailable,
    /// A snapshot exists; the commands are ready to paste into the shell.
    Snapshot {
        commit: String,
        stat_command: String,
        diff_command: String,
    },
}

/// Built-in collab template, the fallback when no template file can be read from disk.
pub const DEFAULT_SYSTEM_TEMPLATE: &str = include_str!("../../../prompts/modes/collab.md");
const PTC_TEMPLATE: &str = include_str!("../../../prompts/modes/ptc.md");

/// Built-in template of a mode; empty for the blank mode.
pub fn default_mode_template(mode: WorkMode) -> &'static str {
    match mode {
        WorkMode::Blank => "",
        WorkMode::Collab => DEFAULT_SYSTEM_TEMPLATE,
        WorkMode::Ptc => PTC_TEMPLATE,
    }
}

/// User-level collab override (`~/.1z/system.md`); `~/.1z/modes/collab.md` wins over it.
pub fn user_template_file(paths: &AppPaths) -> PathBuf {
    paths.home.join("system.md")
}

/// User-level override of one mode's template (`~/.1z/modes/<mode>.md`).
pub fn user_mode_template_file(paths: &AppPaths, mode: WorkMode) -> PathBuf {
    paths.mode_templates_dir().join(format!("{}.md", mode.id()))
}

/// Repository `prompts/` directories: under the executable's ancestors first, then under the
/// working directory's ancestors, so `target/release/1z.exe` finds `<repo>/prompts/`.
fn repo_template_candidates() -> Vec<PathBuf> {
    let mut roots: Vec<PathBuf> = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        roots.extend(exe.ancestors().skip(1).map(Path::to_path_buf));
    }
    if let Ok(cwd) = std::env::current_dir() {
        roots.extend(cwd.ancestors().map(Path::to_path_buf));
    }
    let mut candidates = Vec::new();
    for root in roots {
        let candidate = root.join("prompts");
        if !candidates.contains(&candidate) {
            candidates.push(candidate);
        }
    }
    candidates
}

/// Repository template file lookup for a path relative to `prompts/` (`modes/collab.md`,
/// `rename.md`).
pub(crate) fn repo_template_path(relative: &str) -> Option<PathBuf> {
    repo_template_candidates()
        .into_iter()
        .map(|dir| dir.join(relative))
        .find(|candidate| candidate.is_file())
}

/// Template files of a mode in precedence order: the user's per-mode override, the user's
/// `system.md` (collab only), then the repository template.
fn mode_template_candidates(paths: &AppPaths, mode: WorkMode) -> Vec<PathBuf> {
    let mut candidates = vec![user_mode_template_file(paths, mode)];
    if mode == WorkMode::Collab {
        candidates.push(user_template_file(paths));
    }
    if let Some(repo) = repo_template_path(&format!("modes/{}.md", mode.id())) {
        candidates.push(repo);
    }
    candidates
}

fn read_mode_template(paths: &AppPaths, mode: WorkMode) -> Option<(PathBuf, String)> {
    if !mode.uses_prompt() {
        return None;
    }
    mode_template_candidates(paths, mode).into_iter().find_map(|path| {
        let text = std::fs::read_to_string(&path).ok()?;
        (!text.trim().is_empty()).then_some((path, text))
    })
}

/// The template file in effect for `mode`, or `None` when the built-in fallback is used (and
/// always for the blank mode, which has no template).
pub fn mode_template_path(paths: &AppPaths, mode: WorkMode) -> Option<PathBuf> {
    read_mode_template(paths, mode).map(|(path, _)| path)
}

/// Reads the template of `mode` from disk so edits apply on the next turn without rebuilding or
/// restarting; falls back to the built-in copy. The blank mode yields an empty template.
pub fn load_mode_template(paths: &AppPaths, mode: WorkMode) -> String {
    read_mode_template(paths, mode)
        .map(|(_, text)| text)
        .unwrap_or_else(|| default_mode_template(mode).to_string())
}

/// The collab template file currently in effect, or `None` when the built-in fallback is used.
pub fn system_prompt_template_path(paths: &AppPaths) -> Option<PathBuf> {
    mode_template_path(paths, WorkMode::Collab)
}

/// The collab template; see [`load_mode_template`].
pub fn load_system_prompt_template(paths: &AppPaths) -> String {
    load_mode_template(paths, WorkMode::Collab)
}

const MEMORY_TOOL_NAMES: &[&str] = &[
    "memory_read",
    "memory_write",
    "memory_delete",
    "memory_list",
];

const BROWSE_WITH_TOOLS: &str = "use memory_list / memory_read to browse";
const BROWSE_WITH_SHELL: &str = "list the memory directories above with the shell to browse";

/// Takes up to `budget` characters from one index, marking truncation; empty stays `(empty)`.
fn index_within_budget(text: &str, budget: &mut usize, browse_hint: &str) -> String {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return "(empty)".to_string();
    }
    if *budget == 0 {
        return format!("(omitted; {browse_hint})");
    }
    let chars = trimmed.chars().count();
    if chars <= *budget {
        *budget -= chars;
        return trimmed.to_string();
    }
    let shown = crate::util::truncate_chars(trimmed, *budget);
    *budget = 0;
    format!("{shown}\n(index truncated; {browse_hint})")
}

fn memory_indexes(memory: &MemoryState, browse_hint: &str) -> String {
    let mut budget = MAX_INDEX_CONTEXT_CHARS;
    let mut out = String::from("\n<user_memory_index>\n");
    out.push_str(&index_within_budget(&memory.user_index, &mut budget, browse_hint));
    out.push_str("\n</user_memory_index>\n\n<project_memory_index>\n");
    out.push_str(&index_within_budget(&memory.project_index, &mut budget, browse_hint));
    out.push_str("\n</project_memory_index>");
    out
}

/// Memory section of the PTC mode: there are no memory tools, so the notes are presented as
/// files the shell can read.
fn shell_memory_section(memory: &MemoryState, user_dir: Option<&Path>, workspace: &Path) -> String {
    let mut out = String::from(
        "## Memory\nDurable notes saved across conversations, stored as Markdown files on disk. \
The indexes below list them as `[Title](file.md)`; read a note with the shell when it is \
relevant, and treat the notes as read-only.\n",
    );
    if let Some(dir) = user_dir {
        out.push_str(&format!("- User memory directory: {}\n", dir.to_string_lossy()));
    }
    out.push_str(&format!(
        "- Project memory directory: {}\n",
        AppPaths::project_memory_dir(workspace).to_string_lossy()
    ));
    out.push_str(&memory_indexes(memory, BROWSE_WITH_SHELL));
    out
}

fn role_section(role: Option<&str>) -> String {
    match role.map(str::trim).filter(|role| !role.is_empty()) {
        Some(role) => format!("## User role\n<user_role>\n{role}\n</user_role>"),
        None => "## User role\nNot configured. Infer the user's role from the workspace \
(languages, directory layout, AGENTS.md, commit history) and state your assumption in one line \
the first time it affects a decision."
            .to_string(),
    }
}

pub fn checkpoint_section(checkpoint: &CheckpointSection) -> String {
    match checkpoint {
        CheckpointSection::None => String::new(),
        CheckpointSection::Pending => "## Checkpoint\nA snapshot of the workspace is taken when \
the run starts; its id and the commands to diff against it appear here."
            .to_string(),
        CheckpointSection::Unavailable => "## Checkpoint\nNo snapshot is available for this run. \
Be extra careful: list every changed, created and deleted file in the report."
            .to_string(),
        CheckpointSection::Snapshot {
            commit,
            stat_command,
            diff_command,
        } => format!(
            "## Checkpoint\nThe workspace state before this run is saved as a snapshot. Use it \
to review your own changes and to describe rollback in the report.\n\
- Snapshot: {commit}\n\
- Show changed files: {stat_command}\n\
- Show full diff: {diff_command}\n\
- Rollback: the \"回退本次运行\" button in the session restores the workspace to this snapshot."
        ),
    }
}

fn memory_section(memory: &MemoryState, tools: &[&str]) -> String {
    let has_memory_tools = MEMORY_TOOL_NAMES
        .iter()
        .any(|name| tools.contains(name));
    let mut out = String::from("## Memory\n");
    if has_memory_tools {
        out.push_str(
            "A persistent memory system is available. Follow the memory system: the indexes \
below list saved notes as `[Title](file.md)`, and its tools read, write or delete full notes \
when relevant.\n",
        );
    } else {
        out.push_str("Durable notes saved across conversations. Follow them when relevant.\n");
    }
    out.push_str(&memory_indexes(memory, BROWSE_WITH_TOOLS));
    out
}
/// Per-session scratch directory, relative to the workspace. Sessions running in the same
/// workspace get separate scratch directories so parallel agents do not clobber each other.
pub fn session_tmp_dir(session_id: &str) -> String {
    if session_id.trim().is_empty() {
        ".1z/tmp".to_string()
    } else {
        format!(".1z/tmp/{session_id}")
    }
}

pub fn goal_section(goal: Option<&str>) -> String {
    let Some(goal) = goal.map(str::trim).filter(|goal| !goal.is_empty()) else {
        return String::new();
    };
    format!(
        "## Session goal\nKeep this objective in mind across turns and steer work toward it. Repeat it only when relevant.\n\n<goal>\n{goal}\n</goal>"
    )
}


fn render_template(template: &str, sections: &[(&str, &str)]) -> String {
    let mut out = String::with_capacity(template.len());
    let mut rest = template;
    while let Some(open) = rest.find("{{") {
        out.push_str(&rest[..open]);
        let after_open = &rest[open + 2..];
        if let Some(close) = after_open.find("}}") {
            let name = after_open[..close].trim();
            if let Some((_, value)) = sections.iter().find(|(key, _)| *key == name) {
                out.push_str(value);
                rest = &after_open[close + 2..];
                continue;
            }
        }
        out.push('{');
        rest = &rest[open + 1..];
    }
    out.push_str(rest);
    out
}

/// Collapses blank-line runs left by empty placeholders and trims the result.
fn finish_prompt(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut newlines = 0usize;
    for ch in text.chars() {
        if ch == '\n' {
            newlines += 1;
            if newlines <= 2 {
                out.push('\n');
            }
        } else {
            newlines = 0;
            out.push(ch);
        }
    }
    let trimmed = out.trim();
    if trimmed.is_empty() {
        String::new()
    } else {
        format!("{trimmed}\n")
    }
}

/// Assembles the full system prompt using the built-in template of the mode.
pub fn build_system_prompt(parts: &PromptParts<'_>) -> String {
    build_system_prompt_with_template(parts, default_mode_template(parts.mode.mode))
}

/// User-level standing instructions shown in the static system prompt. Workspace instruction
/// files are part of the session context and take precedence on conflict.
fn user_instructions_section(files: &[ContextFile]) -> String {
    let files: Vec<&ContextFile> = files.iter().filter(|file| file.user_level).collect();
    if files.is_empty() {
        return String::new();
    }
    let mut out = String::from("## User-level instructions\nStanding instructions from the user's own files, applied to every workspace. Workspace instructions in the session context take precedence on conflict.\n\n<user_context>\n");
    for file in files {
        out.push_str(&format!(
            "<file path=\"{}\">\n{}\n</file>\n",
            file.path.to_string_lossy(),
            file.content.trim()
        ));
    }
    out.push_str("</user_context>");
    out
}

/// Fills the static system prompt from `template`. Only fixed content (role and user-level
/// instructions) is resolved here; session-varying placeholders (`environment`, `goal`, `memory`,
/// `project_instructions`, `skills`) are left empty and rendered by [`build_session_context`].
/// The blank mode has no system prompt: the result is empty whatever the template says.
pub fn build_system_prompt_with_template(parts: &PromptParts<'_>, template: &str) -> String {
    if !parts.mode.mode.uses_prompt() {
        return String::new();
    }
    let role = role_section(parts.mode.role);
    let user_section = user_instructions_section(parts.user_instructions);
    let static_template = template.replace("\r\n", "\n").replace('\r', "\n");
    let filled = render_template(
        &static_template,
        &[
            ("role", &role),
            ("checkpoint", ""),
            ("mcp", ""),
            ("environment", ""),
            ("goal", ""),
            ("memory", ""),
            ("project_instructions", ""),
            ("skills", ""),
        ],
    );
    let filled = if user_section.is_empty() {
        filled
    } else {
        format!("{filled}\n\n{user_section}")
    };
    finish_prompt(&filled)
}

/// Renders the per-session context message: the state of the project and the session's own
/// resources, fixed when the session starts. It is sent as the session's first user message so
/// later turns (and other sessions) keep a stable system prompt.
pub fn build_session_context(parts: &SessionContextParts<'_>) -> String {
    let mut out = String::from("## Session context\nThis describes the project and the resources available for this session. It is fixed at the start of the conversation; earlier turns keep that state even if files on disk change.\n\n");
    let workspace = parts.workspace.to_string_lossy();
    let tmp_dir = session_tmp_dir(parts.session_id);
    out.push_str(&format!(
        "### Environment\n<environment>\nWorkspace: {workspace}\nPlatform: {}\nStarted: {}\nSession ID: {}\nTemp dir: {}\n</environment>\n\n",
        parts.platform, parts.started_date, parts.session_id, tmp_dir
    ));
    if parts.fresh {
        if let Some(git) = git_baseline(parts.workspace) {
            out.push_str(&format!("### Git\n<git>\n{git}\n</git>\n\n"));
        }
    }
    out.push_str("### Project instructions\n");
    let project_files: Vec<&ContextFile> = parts
        .context_files
        .iter()
        .filter(|file| !file.user_level)
        .collect();
    if project_files.is_empty() {
        out.push_str("(none)\n");
    } else {
        out.push_str("Standing instructions from files in this workspace. Follow them. If they conflict with the user-level instructions in the system prompt, these project instructions take precedence.\n\n<project_context>\n");
        for file in project_files {
            out.push_str(&format!(
                "<file path=\"{}\">\n{}\n</file>\n",
                file.path.to_string_lossy(),
                file.content.trim()
            ));
        }
        out.push_str("</project_context>\n");
    }
    out.push('\n');
    let memory = if parts.mode == WorkMode::Ptc {
        shell_memory_section(parts.memory, parts.user_memory_dir, parts.workspace)
    } else {
        memory_section(parts.memory, &[])
    };
    out.push_str(&memory);
    out.push_str("\n\n");
    let skills = format_skills_for_prompt(parts.skills);
    if skills.is_empty() {
        out.push_str("### Skills\n(no skills available)\n");
    } else {
        out.push_str(&format!("### Skills\n{skills}\n"));
    }
    if parts.mode.uses_mcp() && !parts.mcp_servers.is_empty() {
        out.push_str(&format!(
            "\n### MCP\nTools whose names start with `mcp__` come from configured MCP servers ({}) for this session. Use them like built-in tools when they help.\n",
            parts.mcp_servers.join(", ")
        ));
    }
    out.trim_end().to_string()
}

/// Wraps one user turn. `kind` records whether the text is the user's own message (`user`) or a
/// steering message sent while a run was active (`steer`).
pub fn wrap_user_query(text: &str, steer: bool) -> String {
    let kind = if steer { "steer" } else { "user" };
    format!("<user_query kind=\"{kind}\">\n{text}\n</user_query>")
}

/// Builds the full user-turn text: optional checkpoint commands and session goal, then the
/// query wrapped in `<user_query kind="...">`. Empty checkpoint/goal sections add nothing.
pub fn user_turn_text(text: &str, steer: bool, checkpoint: &str, goal: &str) -> String {
    let mut out = String::new();
    if !checkpoint.trim().is_empty() {
        out.push_str(checkpoint.trim_end());
        out.push_str("\n\n");
    }
    if !goal.trim().is_empty() {
        out.push_str(goal.trim_end());
        out.push_str("\n\n");
    }
    out.push_str(&wrap_user_query(text, steer));
    out
}

/// Strips [`wrap_user_query`] from a stored user message. The text may open with the
/// checkpoint/goal paragraphs [`user_turn_text`] prepends before the wrapper. A message that is
/// not wrapped is a bug: there is no unwrapped form.
pub fn unwrap_user_query(text: &str) -> (&str, bool) {
    let marker = "<user_query kind=\"";
    let start = text
        .find(marker)
        .unwrap_or_else(|| panic!("user message is not wrapped in <user_query>: {text:?}"));
    let rest = &text[start + marker.len()..];
    let (kind, rest) = rest
        .split_once("\">\n")
        .unwrap_or_else(|| panic!("malformed <user_query> opening tag: {text:?}"));
    let steer = match kind {
        "user" => false,
        "steer" => true,
        other => panic!("unknown <user_query> kind {other:?}"),
    };
    let inner = rest
        .rfind("\n</user_query>")
        .map(|end| &rest[..end])
        .unwrap_or_else(|| panic!("unterminated <user_query> wrapper: {text:?}"));
    (inner, steer)
}

/// Git state of `workspace` at session start: the current branch/head, working-tree summary and
/// the user's most recent commits. Returns `None` outside a git repository or when git fails.
fn git_baseline(workspace: &Path) -> Option<String> {
    let run = |args: &[&str]| -> Option<String> {
        let mut child = Command::new("git")
            .args(args)
            .current_dir(workspace)
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env("GIT_TERMINAL_PROMPT", "0")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .ok()?;
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            match child.try_wait().ok()? {
                Some(status) => {
                    if !status.success() {
                        return None;
                    }
                    let mut buf = String::new();
                    child.stdout.take()?.read_to_string(&mut buf).ok()?;
                    return Some(buf.trim().to_string());
                }
                None if Instant::now() >= deadline => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return None;
                }
                None => std::thread::sleep(Duration::from_millis(15)),
            }
        }
    };
    run(&["rev-parse", "--is-inside-work-tree"])?;
    let branch = run(&["rev-parse", "--abbrev-ref", "HEAD"]).unwrap_or_else(|| "unknown".into());
    let head = run(&["rev-parse", "--short", "HEAD"]).unwrap_or_default();
    let mut out = String::new();
    out.push_str(&format!("- Branch: {branch}\n"));
    if !head.is_empty() {
        out.push_str(&format!("- HEAD: {head}\n"));
    }
    let status = run(&["status", "--short"]).unwrap_or_default();
    if status.is_empty() {
        out.push_str("- Working tree at session start: clean\n");
    } else {
        let lines: Vec<&str> = status.lines().take(20).collect();
        let more = status.lines().count().saturating_sub(lines.len());
        out.push_str("- Working tree at session start:\n");
        for line in lines {
            out.push_str(&format!("  {line}\n"));
        }
        if more > 0 {
            out.push_str(&format!("  … {more} more entries\n"));
        }
    }
    let user_name = run(&["config", "user.name"]).unwrap_or_default();
    let mut log_args: Vec<&str> = vec!["log", "-10", "--pretty=format:%h %s"];
    let author = user_name.trim();
    let author_filter = (!author.is_empty())
        .then(|| format!("--author={author}"));
    if let Some(filter) = author_filter.as_deref() {
        log_args.insert(1, filter);
    }
    let log = run(&log_args).unwrap_or_default();
    if log.is_empty() {
        out.push_str("- Recent commits by the user: (none)\n");
    } else {
        out.push_str(&format!("- Recent commits by the user ({author}):\n"));
        for line in log.lines().take(10) {
            out.push_str(&format!("  {line}\n"));
        }
    }
    Some(out.trim_end().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory::MemoryState;
    use crate::skills::{Skill, SkillScope};
    use std::path::PathBuf;

    fn user_ctx(content: &str) -> Vec<ContextFile> {
        vec![ContextFile {
            path: PathBuf::from("/home/.agents/AGENTS.md"),
            title: "用户指令 · AGENTS.md".into(),
            content: content.into(),
            user_level: true,
        }]
    }

    fn project_ctx(content: &str) -> Vec<ContextFile> {
        vec![ContextFile {
            path: PathBuf::from("/ws/AGENTS.md"),
            title: "项目指令 · AGENTS.md".into(),
            content: content.into(),
            user_level: false,
        }]
    }

    fn sample_skill() -> Skill {
        Skill {
            name: "release".into(),
            description: "Cut a release".into(),
            content: "Run the release script".into(),
            file_path: PathBuf::from("/ws/.agents/skills/release/SKILL.md"),
            scope: SkillScope::Project,
            disable_model_invocation: false,
            link_target: None,
        }
    }

    fn sample_memory() -> MemoryState {
        MemoryState {
            user_index: "- [Reply style](reply_style.md) — Prefer Chinese replies".into(),
            project_index: "- [Rust edition](rust_edition.md) — Uses Rust edition 2021".into(),
            ..Default::default()
        }
    }

    fn context_parts<'a>(
        workspace: &'a Path,
        skills: &'a [Skill],
        memory: &'a MemoryState,
        context_files: &'a [ContextFile],
        mode: WorkMode,
        fresh: bool,
    ) -> SessionContextParts<'a> {
        SessionContextParts {
            workspace,
            session_id: "s-ctx-0001",
            platform: "windows",
            started_date: "2026-01-02".into(),
            skills,
            memory,
            context_files,
            user_memory_dir: None,
            mcp_servers: &[],
            mode,
            fresh,
        }
    }

    #[test]
    fn system_prompt_is_static_and_carries_user_instructions() {
        let context = user_ctx("Reply in Chinese.");
        let tools = ["read", "bash", "memory_read", "memory_list"];
        let prompt = build_system_prompt(&PromptParts {
            user_instructions: &context,
            tools: &tools,
            mode: ModePrompt::default(),
        });
        assert!(prompt.contains("You are 1z"));
        assert!(prompt.contains("native tool calls"));
        assert!(prompt.contains("do not paste a diff"));
        assert!(prompt.contains("Changes/diff panel"));
        assert!(prompt.contains("## Live progress and final reply"));
        assert!(prompt.contains("## User-level instructions"));
        assert!(prompt.contains("Reply in Chinese."));
        assert!(prompt.contains("take precedence on conflict"));
        // Session state does not leak into the static system prompt.
        assert!(!prompt.contains("## Environment"));
        assert!(!prompt.contains("## Memory"));
        assert!(!prompt.contains("## Skills"));
        assert!(!prompt.contains("## Project instructions"));
        assert!(!prompt.contains("## MCP"));
        assert!(!prompt.contains("{{"));
    }

    #[test]
    fn system_prompt_ignores_project_level_instruction_files() {
        let files = vec![
            ContextFile {
                path: PathBuf::from("/home/.agents/AGENTS.md"),
                title: "用户指令 · AGENTS.md".into(),
                content: "user rule".into(),
                user_level: true,
            },
            ContextFile {
                path: PathBuf::from("/ws/AGENTS.md"),
                title: "项目指令 · AGENTS.md".into(),
                content: "project rule".into(),
                user_level: false,
            },
        ];
        let prompt = build_system_prompt(&PromptParts {
            user_instructions: &files,
            tools: &[],
            mode: ModePrompt::default(),
        });
        assert!(prompt.contains("user rule"));
        assert!(!prompt.contains("project rule"));
    }

    #[test]
    fn session_context_carries_project_state_and_skills() {
        let skill = sample_skill();
        let memory = sample_memory();
        let project = project_ctx("Always run cargo test.");
        let body = build_session_context(&context_parts(
            Path::new("/ws"),
            std::slice::from_ref(&skill),
            &memory,
            &project,
            WorkMode::Collab,
            true,
        ));
        assert!(body.contains("## Session context"));
        assert!(body.contains("Workspace: /ws"));
        assert!(body.contains("Platform: windows"));
        assert!(body.contains("Started: 2026-01-02"));
        assert!(body.contains("Session ID: s-ctx-0001"));
        assert!(body.contains("Temp dir: .1z/tmp/s-ctx-0001"));
        assert!(body.contains("project instructions take precedence"));
        assert!(body.contains("Always run cargo test."));
        assert!(body.contains("<user_memory_index>"));
        assert!(body.contains("<project_memory_index>"));
        assert!(body.contains("- [Reply style](reply_style.md) — Prefer Chinese replies"));
        assert!(body.contains("<available_skills>"));
        assert!(body.contains("<name>release</name>"));
        assert!(!body.contains("Reply in Chinese."));
    }

    #[test]
    fn session_context_skips_git_baseline_when_not_fresh() {
        let memory = MemoryState::default();
        let fresh = build_session_context(&context_parts(
            Path::new("/ws"),
            &[],
            &memory,
            &[],
            WorkMode::Ptc,
            true,
        ));
        let stale = build_session_context(&context_parts(
            Path::new("/ws"),
            &[],
            &memory,
            &[],
            WorkMode::Ptc,
            false,
        ));
        assert!(!stale.contains("### Git"));
        assert!(stale.contains("Started: 2026-01-02"));
        // Outside a git repository the fresh context has no Git section either.
        assert!(!fresh.contains("### Git\n"));
    }

    #[test]
    fn session_tmp_dir_falls_back_to_shared_scratch_without_session() {
        assert_eq!(session_tmp_dir("s-1"), ".1z/tmp/s-1");
        assert_eq!(session_tmp_dir(""), ".1z/tmp");
    }

    #[test]
    fn memory_index_context_is_capped_with_a_note() {
        let memory = MemoryState {
            user_index: "- [User note](user_note.md) — short".into(),
            project_index: (1..=400)
                .map(|index| format!("- [Note {index}](note_{index}.md) — description number {index}"))
                .collect::<Vec<_>>()
                .join("\n"),
            ..Default::default()
        };
        let body = build_session_context(&context_parts(
            Path::new("/ws"),
            &[],
            &memory,
            &[],
            WorkMode::Collab,
            false,
        ));
        assert!(body.contains("- [User note](user_note.md) — short"));
        assert!(body.contains("(index truncated; use memory_list / memory_read to browse)"));
        assert!(!body.contains("Note 400"));
        assert!(body.len() < memory.project_index.len());
    }

    #[test]
    fn user_query_wrapper_marks_user_and_steer_messages() {
        let user = wrap_user_query("please fix the build", false);
        assert_eq!(user, "<user_query kind=\"user\">\nplease fix the build\n</user_query>");
        let steer = wrap_user_query("stop and look at main.rs", true);
        assert_eq!(steer, "<user_query kind=\"steer\">\nstop and look at main.rs\n</user_query>");
        assert_eq!(unwrap_user_query(&user), ("please fix the build", false));
        assert_eq!(
            unwrap_user_query(&steer),
            ("stop and look at main.rs", true)
        );
    }

    #[test]
    fn user_turn_text_prepends_checkpoint_and_goal_before_the_query() {
        let text = user_turn_text("do it", false, "## Checkpoint\nsnap-1", "## Session goal\n<goal>\nship\n</goal>");
        assert!(text.starts_with("## Checkpoint\nsnap-1\n\n## Session goal"));
        assert!(text.ends_with("<user_query kind=\"user\">\ndo it\n</user_query>"));
        assert_eq!(unwrap_user_query(&text), ("do it", false));
        let plain = user_turn_text("do it", true, "", "");
        assert_eq!(plain, "<user_query kind=\"steer\">\ndo it\n</user_query>");
    }

    #[test]
    fn blank_mode_has_no_system_prompt() {
        let context = user_ctx("Reply in Chinese.");
        let prompt = build_system_prompt_with_template(
            &PromptParts {
                user_instructions: &context,
                tools: &["read", "bash"],
                mode: ModePrompt {
                    mode: WorkMode::Blank,
                    role: Some("客户端开发"),
                    ..ModePrompt::default()
                },
            },
            "CUSTOM {{environment}}",
        );
        assert_eq!(prompt, "");
    }

    #[test]
    fn collab_mode_renders_the_role_or_its_fallback() {
        let with_role = build_system_prompt(&PromptParts {
            user_instructions: &[],
            tools: &["read", "bash"],
            mode: ModePrompt {
                role: Some("  游戏客户端开发，不负责美术与服务端  "),
                ..ModePrompt::default()
            },
        });
        assert!(with_role.contains("human-AI collaboration mode"));
        assert!(with_role
            .contains("## User role\n<user_role>\n游戏客户端开发，不负责美术与服务端\n</user_role>"));
        assert!(with_role.contains("## Handoff notes"));
        assert!(!with_role.contains("## Checkpoint"));
        assert!(!with_role.contains("{{"));
        let without_role = build_system_prompt(&PromptParts {
            user_instructions: &[],
            tools: &["read", "bash"],
            mode: ModePrompt::default(),
        });
        assert!(without_role.contains("## User role\nNot configured. Infer the user's role"));
        assert!(!without_role.contains("<user_role>"));
    }

    #[test]
    fn checkpoint_sections_remain_available_for_custom_templates() {
        let snapshot = checkpoint_section(&CheckpointSection::Snapshot {
            commit: "abc123".into(),
            stat_command: "git diff --stat abc123".into(),
            diff_command: "git diff abc123".into(),
        });
        assert!(snapshot.contains("- Snapshot: abc123"));
        assert!(snapshot.contains("- Show changed files: git diff --stat abc123"));
        assert!(snapshot.contains("- Show full diff: git diff abc123"));
        assert!(snapshot.contains("回退本次运行"));
        assert!(checkpoint_section(&CheckpointSection::Unavailable)
            .contains("No snapshot is available for this run"));
        assert!(checkpoint_section(&CheckpointSection::Pending)
            .contains("A snapshot of the workspace is taken when the run starts"));
    }

    #[test]
    fn ptc_mode_describes_memory_as_files_and_never_mentions_mcp() {
        let memory = sample_memory();
        let user_dir = Path::new("/home/.1z/memory");
        let mut user_ctx_part = context_parts(
            Path::new("/ws"),
            &[],
            &memory,
            &[],
            WorkMode::Ptc,
            false,
        );
        user_ctx_part.user_memory_dir = Some(user_dir);
        let body = build_session_context(&user_ctx_part);
        assert!(body.contains("stored as Markdown files on disk"));
        assert!(body.contains(&format!(
            "- User memory directory: {}",
            user_dir.to_string_lossy()
        )));
        assert!(body.contains(&format!(
            "- Project memory directory: {}",
            AppPaths::project_memory_dir(Path::new("/ws")).to_string_lossy()
        )));
        assert!(body.contains("- [Reply style](reply_style.md) — Prefer Chinese replies"));
        assert!(!body.contains("## MCP"));
        assert!(!body.contains("memory_read"));
        assert!(!body.contains("A persistent memory system is available"));
        let prompt = build_system_prompt(&PromptParts {
            user_instructions: &[],
            tools: &["bash"],
            mode: ModePrompt {
                mode: WorkMode::Ptc,
                ..ModePrompt::default()
            },
        });
        assert!(prompt.contains("working in programmatic tool mode"));
        assert!(prompt.contains("You have exactly one tool: a shell"));
        assert!(!prompt.contains("## User role"));
        assert!(!prompt.contains("## Checkpoint"));
        assert!(!prompt.contains("{{"));
    }

    #[test]
    fn ptc_memory_index_truncation_points_at_the_shell() {
        let memory = MemoryState {
            project_index: (1..=400)
                .map(|index| format!("- [Note {index}](note_{index}.md) — description number {index}"))
                .collect::<Vec<_>>()
                .join("\n"),
            ..Default::default()
        };
        let body = build_session_context(&context_parts(
            Path::new("/ws"),
            &[],
            &memory,
            &[],
            WorkMode::Ptc,
            false,
        ));
        assert!(body
            .contains("(index truncated; list the memory directories above with the shell to browse)"));
        assert!(!body.contains("memory_list"));
    }

    #[test]
    fn template_edits_are_picked_up_from_disk_without_rebuild() {
        let root = std::env::temp_dir().join(format!(
            "1z-prompt-template-{}",
            crate::util::new_id("t")
        ));
        let paths = AppPaths::at(root.join("home"));
        std::fs::create_dir_all(&paths.home).unwrap();
        let file = user_template_file(&paths);
        std::fs::write(&file, "FIRST CUSTOM\n\n{{environment}}\n").unwrap();
        assert_eq!(system_prompt_template_path(&paths), Some(file.clone()));
        let first = load_system_prompt_template(&paths);
        assert!(first.starts_with("FIRST CUSTOM"));
        assert!(first.contains("{{environment}}"));
        std::fs::write(&file, "SECOND CUSTOM\n\n{{environment}}\n").unwrap();
        let second = load_system_prompt_template(&paths);
        assert!(second.starts_with("SECOND CUSTOM"));
        assert!(!second.contains("FIRST CUSTOM"));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn custom_template_keeps_unknown_placeholders_and_drops_session_ones() {
        let template = "# Custom prompt\n\n{{environment}}\n\n{{memory}}\n\n{{skills}}\n\n{{unknown}}\n";
        let prompt = build_system_prompt_with_template(
            &PromptParts {
                user_instructions: &[],
                tools: &["read", "edit"],
                mode: ModePrompt::default(),
            },
            template,
        );
        assert!(prompt.starts_with("# Custom prompt\n\n"));
        assert!(prompt.contains("{{unknown}}"));
        assert!(!prompt.contains("{{environment}}"));
        assert!(!prompt.contains("{{memory}}"));
        assert!(!prompt.contains("## Environment"));
        assert!(!prompt.contains("## Memory"));
        assert!(!prompt.contains("\n\n\n"));
    }

    #[test]
    fn session_goal_section_is_rendered_for_the_user_turn() {
        let goal = goal_section(Some("Ship /compact"));
        assert!(goal.contains("## Session goal"));
        assert!(goal.contains("<goal>\nShip /compact\n</goal>"));
        assert!(goal_section(None).is_empty());
        // The static system prompt never carries the session goal.
        let prompt = build_system_prompt(&PromptParts {
            user_instructions: &[],
            tools: &[],
            mode: ModePrompt::default(),
        });
        assert!(!prompt.contains("## Session goal"));
    }

    #[test]
    fn mode_templates_prefer_the_per_mode_user_override() {
        let root = std::env::temp_dir().join(format!(
            "1z-mode-template-{}",
            crate::util::new_id("t")
        ));
        let paths = AppPaths::at(root.join("home"));
        std::fs::create_dir_all(paths.mode_templates_dir()).unwrap();
        assert_eq!(load_mode_template(&paths, WorkMode::Blank), "");
        assert_eq!(mode_template_path(&paths, WorkMode::Blank), None);
        assert!(load_mode_template(&paths, WorkMode::Ptc).contains("exactly one tool"));

        let legacy = user_template_file(&paths);
        std::fs::write(&legacy, "SYSTEM OVERRIDE\n").unwrap();
        assert!(load_mode_template(&paths, WorkMode::Collab).starts_with("SYSTEM OVERRIDE"));
        assert!(!load_mode_template(&paths, WorkMode::Ptc).contains("SYSTEM OVERRIDE"));

        let collab = user_mode_template_file(&paths, WorkMode::Collab);
        std::fs::write(&collab, "COLLAB OVERRIDE\n").unwrap();
        assert!(load_mode_template(&paths, WorkMode::Collab).starts_with("COLLAB OVERRIDE"));
        assert_eq!(mode_template_path(&paths, WorkMode::Collab), Some(collab.clone()));
        std::fs::write(&collab, "  \n").unwrap();
        assert!(load_mode_template(&paths, WorkMode::Collab).starts_with("SYSTEM OVERRIDE"));

        let ptc = user_mode_template_file(&paths, WorkMode::Ptc);
        std::fs::write(&ptc, "PTC OVERRIDE\n\n{{checkpoint}}\n").unwrap();
        assert!(load_mode_template(&paths, WorkMode::Ptc).starts_with("PTC OVERRIDE"));
        std::fs::write(&ptc, "").unwrap();
        assert!(load_mode_template(&paths, WorkMode::Blank).is_empty());
        let _ = std::fs::remove_dir_all(root);
    }
}
