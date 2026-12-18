//! System prompt assembly: Markdown template, environment, memory, project instructions and
//! skills.

use std::path::{Path, PathBuf};

use crate::memory::{ContextFile, MemoryState, MAX_INDEX_CONTEXT_CHARS};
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
}

/// Built-in fallback used when no template file can be read from disk.
pub const DEFAULT_SYSTEM_TEMPLATE: &str = include_str!("../../../prompts/system.md");

/// User-level override file (`~/.1z/system.md`); takes precedence over the repository template.
pub fn user_template_file(paths: &AppPaths) -> PathBuf {
    paths.home.join("system.md")
}

/// Repository template lookup roots: the executable's ancestors first, then the working
/// directory's ancestors, so `target/release/1z.exe` finds `<repo>/prompts/system.md`.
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
        let candidate = root.join("prompts").join("system.md");
        if !candidates.contains(&candidate) {
            candidates.push(candidate);
        }
    }
    candidates
}

/// Repository template file lookup for an arbitrary prompt name (`system.md`, `rename.md`).
pub(crate) fn repo_template_path(file_name: &str) -> Option<PathBuf> {
    repo_template_candidates()
        .into_iter()
        .map(|candidate| candidate.with_file_name(file_name))
        .find(|candidate| candidate.is_file())
}

/// The template file currently in effect, or `None` when the built-in fallback is used.
pub fn system_prompt_template_path(paths: &AppPaths) -> Option<PathBuf> {
    let user = user_template_file(paths);
    if user.is_file() {
        return Some(user);
    }
    repo_template_path("system.md")
}

/// Reads the system prompt template from disk so edits apply on the next turn without
/// rebuilding or restarting; falls back to the built-in markdown copy when unavailable.
pub fn load_system_prompt_template(paths: &AppPaths) -> String {
    system_prompt_template_path(paths)
        .and_then(|path| std::fs::read_to_string(path).ok())
        .filter(|text| !text.trim().is_empty())
        .unwrap_or_else(|| DEFAULT_SYSTEM_TEMPLATE.to_string())
}

const MEMORY_TOOL_NAMES: &[&str] = &[
    "memory_read",
    "memory_write",
    "memory_delete",
    "memory_list",
];

/// Takes up to `budget` characters from one index, marking truncation; empty stays `(empty)`.
fn index_within_budget(text: &str, budget: &mut usize) -> String {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return "(empty)".to_string();
    }
    if *budget == 0 {
        return "(omitted; use memory_list / memory_read to browse)".to_string();
    }
    let chars = trimmed.chars().count();
    if chars <= *budget {
        *budget -= chars;
        return trimmed.to_string();
    }
    let shown = crate::util::truncate_chars(trimmed, *budget);
    *budget = 0;
    format!("{shown}\n(index truncated; use memory_list / memory_read to browse)")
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
    let mut budget = MAX_INDEX_CONTEXT_CHARS;
    out.push_str("\n<user_memory_index>\n");
    out.push_str(&index_within_budget(&memory.user_index, &mut budget));
    out.push_str("\n</user_memory_index>\n\n<project_memory_index>\n");
    out.push_str(&index_within_budget(&memory.project_index, &mut budget));
    out.push_str("\n</project_memory_index>");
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
        "## Session goal\nThe user set a persistent goal for this conversation. Keep it in mind across turns and steer work toward it; do not repeat it unless relevant.\n\n<goal>\n{goal}\n</goal>"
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

/// Assembles the full system prompt using the built-in markdown template.
pub fn build_system_prompt(parts: &PromptParts<'_>) -> String {
    build_system_prompt_with_template(parts, DEFAULT_SYSTEM_TEMPLATE)
}

/// Assembles the full system prompt from `template`; placeholders are filled with the dynamic
/// sections and unknown placeholders are left untouched.
pub fn build_system_prompt_with_template(parts: &PromptParts<'_>, template: &str) -> String {
    let mcp_section = if parts.mcp_servers.is_empty() {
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

    let memory = memory_section(parts.memory, parts.tools);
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
        });
        assert!(prompt.contains("You are 1z"));
        assert!(prompt.contains("native tool calls"));
        assert!(prompt.contains("do not paste a diff"));
        assert!(prompt.contains("Changes/diff panel"));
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
        });
        assert!(prompt.contains("- [User note](user_note.md) — short"));
        assert!(prompt.contains("(index truncated; use memory_list / memory_read to browse)"));
        assert!(!prompt.contains("Note 400"));
        assert!(prompt.len() < 12_000);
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
            },
            "BASE PROMPT\n\n{{environment}}\n",
        );
        assert!(without_placeholder.starts_with("BASE PROMPT"));
        assert!(without_placeholder.contains("## Session goal"));
        assert!(without_placeholder.contains("Ship /compact"));
        assert!(!without_placeholder.contains("{{goal}}"));
    }
}
