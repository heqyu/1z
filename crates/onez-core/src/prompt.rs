//! System prompt assembly: per-mode Markdown template, role, checkpoint, environment, memory,
//! project instructions and skills.

use std::path::{Path, PathBuf};

use crate::memory::{ContextFile, MemoryState, MAX_INDEX_CONTEXT_CHARS};
use crate::mode::WorkMode;
use crate::paths::AppPaths;
use crate::skills::{format_skills_for_prompt, Skill};
use crate::util::today_date;

/// Everything that feeds the system prompt for one run.
pub struct PromptParts<'a> {
    pub workspace: &'a Path,
    pub skills: &'a [Skill],
    pub memory: &'a MemoryState,
    pub context_files: &'a [ContextFile],
    pub tools: &'a [&'a str],
    pub model: &'a str,
    /// Ids of the globally configured MCP servers active for this run.
    pub mcp_servers: &'a [String],
    /// Session goal set with `/goal`, injected into the next run and cleared on completion.
    pub goal: Option<&'a str>,
    /// Id of the session this prompt is built for; selects the per-session scratch directory.
    pub session_id: &'a str,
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
    /// Workspace snapshot of the current run (`{{checkpoint}}`).
    pub checkpoint: CheckpointSection,
    /// User-level memory directory; PTC names it so notes can be read with the shell.
    pub user_memory_dir: Option<&'a Path>,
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

fn checkpoint_section(checkpoint: &CheckpointSection) -> String {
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

fn goal_section(goal: Option<&str>) -> String {
    let Some(goal) = goal.map(str::trim).filter(|goal| !goal.is_empty()) else {
        return String::new();
    };
    format!(
        "## Session goal\nKeep this objective in mind across turns and steer work toward it. Repeat it only when relevant.\n\n<goal>\n{goal}\n</goal>"
    )
}

fn context_section(files: &[ContextFile]) -> String {
    if files.is_empty() {
        return String::new();
    }
    let mut out = String::from("## Project instructions\nStanding instructions from files in this workspace. Follow them.\n\n<project_context>\n");
    for file in files {
        out.push_str(&format!(
            "<file path=\"{}\">\n{}\n</file>\n",
            file.path.to_string_lossy(),
            file.content.trim()
        ));
    }
    out.push_str("</project_context>");
    out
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

/// Assembles the full system prompt from `template`; placeholders are filled with the dynamic
/// sections and unknown placeholders are left untouched. The blank mode has no system prompt:
/// the result is empty whatever the template says.
pub fn build_system_prompt_with_template(parts: &PromptParts<'_>, template: &str) -> String {
    if !parts.mode.mode.uses_prompt() {
        return String::new();
    }
    let mcp_section = if parts.mcp_servers.is_empty() || !parts.mode.mode.uses_mcp() {
        String::new()
    } else {
        format!(
            "## MCP\nTools whose names start with `mcp__` come from configured MCP servers ({}). Use them like built-in tools when they help.",
            parts.mcp_servers.join(", ")
        )
    };

    let platform = std::env::consts::OS;
    let tmp_dir = session_tmp_dir(parts.session_id);
    let environment_section = format!(
        "## Environment\n<environment>\nWorkspace: {}\nPlatform: {platform}\nToday: {}\nModel: {}\nSession ID: {}\nTemp dir: {}\n</environment>",
        parts.workspace.to_string_lossy(),
        today_date(),
        parts.model,
        parts.session_id,
        tmp_dir,
    );

    let memory = if parts.mode.mode == WorkMode::Ptc {
        shell_memory_section(parts.memory, parts.mode.user_memory_dir, parts.workspace)
    } else {
        memory_section(parts.memory, parts.tools)
    };
    let role = role_section(parts.mode.role);
    let checkpoint = checkpoint_section(&parts.mode.checkpoint);
    let project_section = context_section(parts.context_files);
    let skills = format_skills_for_prompt(parts.skills);
    let skills_section = if skills.is_empty() {
        String::new()
    } else {
        format!("## Skills\n{skills}")
    };

    let goal = goal_section(parts.goal);
    let template = template.replace("\r\n", "\n").replace('\r', "\n");
    let template_has_goal = template.contains("{{goal}}");
    let filled = render_template(
        &template,
        &[
            ("role", &role),
            ("checkpoint", &checkpoint),
            ("mcp", &mcp_section),
            ("environment", &environment_section),
            ("goal", &goal),
            ("memory", &memory),
            ("project_instructions", &project_section),
            ("skills", &skills_section),
        ],
    );
    // Custom templates without a `{{goal}}` placeholder still receive an active session goal.
    let filled = if !template_has_goal && !goal.is_empty() {
        format!("{filled}\n\n{goal}")
    } else {
        filled
    };
    finish_prompt(&filled)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory::MemoryState;
    use crate::skills::{Skill, SkillScope};
    use std::path::PathBuf;

    #[test]
    fn prompt_includes_memory_context_and_skills() {
        let skill = Skill {
            name: "release".into(),
            description: "Cut a release".into(),
            content: "Run the release script".into(),
            file_path: PathBuf::from("/ws/.agents/skills/release/SKILL.md"),
            scope: SkillScope::Project,
            disable_model_invocation: false,
            link_target: None,
        };
        let memory = MemoryState {
            user_index: "- [Reply style](reply_style.md) — Prefer Chinese replies".into(),
            project_index: "- [Rust edition](rust_edition.md) — Uses Rust edition 2021".into(),
            ..Default::default()
        };
        let context = vec![ContextFile {
            path: PathBuf::from("/ws/AGENTS.md"),
            title: "项目指令 · AGENTS.md".into(),
            content: "Always run cargo test.".into(),
        }];
        let tools = [
            "read",
            "write",
            "edit",
            "bash",
            "memory_read",
            "memory_write",
            "memory_delete",
            "memory_list",
        ];
        let prompt = build_system_prompt(&PromptParts {
            workspace: Path::new("/ws"),
            skills: std::slice::from_ref(&skill),
            memory: &memory,
            context_files: &context,
            tools: &tools,
            model: "test-model",
            mcp_servers: &[],
            goal: None,
            session_id: "",
            mode: ModePrompt::default(),
        });
        assert!(prompt.contains("You are 1z"));
        assert!(prompt.contains("native tool calls"));
        assert!(prompt.contains("do not paste a diff"));
        assert!(prompt.contains("Changes/diff panel"));
        assert!(prompt.contains("## Live progress and final reply"));
        assert!(prompt.contains("between tool calls share key progress"));
        assert!(prompt.contains("folded away"));
        assert!(prompt.contains("A persistent memory system is available"));
        assert!(prompt.contains("<user_memory_index>"));
        assert!(prompt.contains("<project_memory_index>"));
        assert!(prompt.contains("- [Reply style](reply_style.md) — Prefer Chinese replies"));
        assert!(prompt.contains("- [Rust edition](rust_edition.md) — Uses Rust edition 2021"));
        assert!(!prompt.contains("call the `memory` tool"));
        assert!(prompt.contains("Always run cargo test."));
        assert!(prompt.contains("<available_skills>"));
        assert!(prompt.contains("<name>release</name>"));
        assert!(prompt.contains("Model: test-model"));
        assert!(!prompt.contains("Permissions"));
        assert!(!prompt.contains("{{"));
        assert!(!prompt.contains("`fastsh`"));
    }

    #[test]
    fn environment_names_session_and_per_session_temp_dir() {
        let memory = MemoryState::default();
        let prompt = build_system_prompt(&PromptParts {
            workspace: Path::new("/ws"),
            skills: &[],
            memory: &memory,
            context_files: &[],
            tools: &[],
            model: "m",
            mcp_servers: &[],
            goal: None,
            session_id: "s-abc-0001",
            mode: ModePrompt::default(),
        });
        assert!(prompt.contains("Session ID: s-abc-0001"));
        assert!(prompt.contains("Temp dir: .1z/tmp/s-abc-0001"));
        assert!(prompt.contains("`Temp dir` from `<environment>`"));
        assert!(!prompt.contains("system temp directory"));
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
        let tools = ["memory_read", "memory_list"];
        let prompt = build_system_prompt(&PromptParts {
            workspace: Path::new("/ws"),
            skills: &[],
            memory: &memory,
            context_files: &[],
            tools: &tools,
            model: "m",
            mcp_servers: &[],
            goal: None,
            session_id: "s-test-0001",
            mode: ModePrompt::default(),
        });
        assert!(prompt.contains("- [User note](user_note.md) — short"));
        assert!(prompt.contains("(index truncated; use memory_list / memory_read to browse)"));
        assert!(!prompt.contains("Note 400"));
        assert!(prompt.len() < memory.project_index.len());
    }

    #[test]
    fn prompt_without_tools_keeps_generic_guidance_without_memory_tool_mentions() {
        let memory = MemoryState::default();
        let prompt = build_system_prompt(&PromptParts {
            workspace: Path::new("/ws"),
            skills: &[],
            memory: &memory,
            context_files: &[],
            tools: &[],
            model: "m",
            mcp_servers: &[],
            goal: None,
            session_id: "s-test-0001",
            mode: ModePrompt::default(),
        });
        assert!(!prompt.contains("Persistent memory"));
        assert!(!prompt.contains("`edit`"));
        assert!(prompt.contains("## Tools"));
        assert!(prompt.contains("native tool calls"));
        assert!(prompt.contains("(empty)"));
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
    fn custom_template_fills_known_placeholders_from_markdown() {
        let memory = MemoryState::default();
        let tools = ["read", "edit"];
        let mcp = ["fs".to_string()];
        let template = "# Custom prompt\n\n{{environment}}\n\n{{memory}}\n\n{{mcp}}\n\n{{skills}}\n\n{{unknown}}\n";
        let prompt = build_system_prompt_with_template(
            &PromptParts {
                workspace: Path::new("/ws"),
                skills: &[],
                memory: &memory,
                context_files: &[],
                tools: &tools,
                model: "test-model",
                mcp_servers: &mcp,
                goal: None,
                session_id: "",
                mode: ModePrompt::default(),
            },
            template,
        );
        assert!(prompt.starts_with("# Custom prompt\n\n"));
        assert!(prompt.contains("## Environment"));
        assert!(prompt.contains("Model: test-model"));
        assert!(prompt.contains("<user_memory_index>"));
        assert!(prompt.contains("## MCP"));
        assert!(prompt.contains("fs"));
        assert!(!prompt.contains("## Skills"));
        assert!(prompt.contains("{{unknown}}"));
        assert!(!prompt.contains("{{memory}}"));
        assert!(!prompt.contains("\n\n\n"));
    }

    #[test]
    fn session_goal_is_rendered_and_appended_for_templates_without_placeholder() {
        let memory = MemoryState::default();
        let with_placeholder = build_system_prompt(&PromptParts {
            workspace: Path::new("/ws"),
            skills: &[],
            memory: &memory,
            context_files: &[],
            tools: &[],
            model: "m",
            mcp_servers: &[],
            goal: Some("Ship /compact"),
            session_id: "",
            mode: ModePrompt::default(),
        });
        assert!(with_placeholder.contains("## Session goal"));
        assert!(with_placeholder.contains("<goal>\nShip /compact\n</goal>"));
        let without_placeholder = build_system_prompt_with_template(
            &PromptParts {
                workspace: Path::new("/ws"),
                skills: &[],
                memory: &memory,
                context_files: &[],
                tools: &[],
                model: "m",
                mcp_servers: &[],
                goal: Some("Ship /compact"),
                session_id: "",
                mode: ModePrompt::default(),
            },
            "BASE PROMPT\n\n{{environment}}\n",
        );
        assert!(without_placeholder.starts_with("BASE PROMPT"));
        assert!(without_placeholder.contains("## Session goal"));
        assert!(without_placeholder.contains("Ship /compact"));
        assert!(!without_placeholder.contains("{{goal}}"));
    }

    fn mode_prompt(mode: ModePrompt<'_>, tools: &[&str], mcp: &[String]) -> String {
        let memory = MemoryState {
            user_index: "- [Reply style](reply_style.md) — Prefer Chinese replies".into(),
            ..Default::default()
        };
        build_system_prompt(&PromptParts {
            workspace: Path::new("/ws"),
            skills: &[],
            memory: &memory,
            context_files: &[],
            tools,
            model: "m",
            mcp_servers: mcp,
            goal: Some("Ship modes"),
            session_id: "s-mode-0001",
            mode,
        })
    }

    #[test]
    fn blank_mode_has_no_system_prompt() {
        let mcp = ["fs".to_string()];
        let prompt = mode_prompt(
            ModePrompt {
                mode: WorkMode::Blank,
                role: Some("客户端开发"),
                ..ModePrompt::default()
            },
            &["read", "bash"],
            &mcp,
        );
        assert_eq!(prompt, "");
        let memory = MemoryState::default();
        let custom = build_system_prompt_with_template(
            &PromptParts {
                workspace: Path::new("/ws"),
                skills: &[],
                memory: &memory,
                context_files: &[],
                tools: &[],
                model: "m",
                mcp_servers: &[],
                goal: Some("Ship modes"),
                session_id: "",
                mode: ModePrompt {
                    mode: WorkMode::Blank,
                    ..ModePrompt::default()
                },
            },
            "CUSTOM {{environment}}",
        );
        assert_eq!(custom, "");
    }

    #[test]
    fn collab_mode_renders_the_role_or_its_fallback() {
        let with_role = mode_prompt(
            ModePrompt {
                role: Some("  游戏客户端开发，不负责美术与服务端  "),
                ..ModePrompt::default()
            },
            &["read", "bash"],
            &[],
        );
        assert!(with_role.contains("human-AI collaboration mode"));
        assert!(with_role
            .contains("## User role\n<user_role>\n游戏客户端开发，不负责美术与服务端\n</user_role>"));
        assert!(with_role.contains("## Handoff notes"));
        assert!(!with_role.contains("## Checkpoint"));
        assert!(!with_role.contains("{{"));
        let without_role = mode_prompt(ModePrompt::default(), &["read", "bash"], &[]);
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
        let mcp = ["fs".to_string()];
        let user_dir = Path::new("/home/.1z/memory");
        let prompt = mode_prompt(
            ModePrompt {
                mode: WorkMode::Ptc,
                user_memory_dir: Some(user_dir),
                ..ModePrompt::default()
            },
            &["bash"],
            &mcp,
        );
        assert!(prompt.contains("working in programmatic tool mode"));
        assert!(prompt.contains("You have exactly one tool: a shell"));
        assert!(prompt.contains("## Live progress and final reply"));
        assert!(prompt.contains("between tool calls share key progress"));
        assert!(prompt.contains("stored as Markdown files on disk"));
        assert!(prompt.contains(&format!(
            "- User memory directory: {}",
            user_dir.to_string_lossy()
        )));
        assert!(prompt.contains(&format!(
            "- Project memory directory: {}",
            AppPaths::project_memory_dir(Path::new("/ws")).to_string_lossy()
        )));
        assert!(prompt.contains("- [Reply style](reply_style.md) — Prefer Chinese replies"));
        assert!(!prompt.contains("## MCP"));
        assert!(!prompt.contains("memory_read"));
        assert!(!prompt.contains("A persistent memory system is available"));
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
        let prompt = build_system_prompt(&PromptParts {
            workspace: Path::new("/ws"),
            skills: &[],
            memory: &memory,
            context_files: &[],
            tools: &["bash"],
            model: "m",
            mcp_servers: &[],
            goal: None,
            session_id: "s-mode-0002",
            mode: ModePrompt {
                mode: WorkMode::Ptc,
                ..ModePrompt::default()
            },
        });
        assert!(prompt
            .contains("(index truncated; list the memory directories above with the shell to browse)"));
        assert!(!prompt.contains("memory_list"));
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
