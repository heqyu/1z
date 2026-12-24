//! Where 1z keeps its data on disk.
//!
//! App data lives under an app home (`~/.1z`, or `1Z_HOME`):
//! - `config.json` — app settings, provider definitions and credentials
//! - `sessions.db` — SQLite database of conversations and messages
//! - `subagent-runs.jsonl` — append-only log of read-only subagent turns, tool calls and outcomes
//! - `subagents/` — user overrides of subagent prompts and `review-templates/*.md`
//! - `memory/` — user-level memory (`MEMORY.md` index plus topic files)
//! - `modes/` — user overrides of the per-mode system prompt templates
//! - `checkpoints/` — shadow git repositories with workspace snapshots
//!
//! Skills follow the shared `.agents` convention, at the user and project levels:
//! - user: `~/.agents/skills/<name>/SKILL.md`
//! - project: `<workspace>/.agents/skills/<name>/SKILL.md`
//!
//! Per workspace (project level):
//! - `<workspace>/.1z/memory/` — project memory (`MEMORY.md` index plus topic files)
//! - `<workspace>/.1z/review.md` — per-project review rules injected into `review` subagents
//! - `<workspace>/AGENTS.md` (project instructions, read-only context)

use std::path::{Path, PathBuf};

use crate::skills::SkillScope;

/// Resolved locations of 1z's files.
#[derive(Debug, Clone)]
pub struct AppPaths {
    /// 1z's own home (`~/.1z` or `1Z_HOME`).
    pub home: PathBuf,
    /// Shared agent-config home holding skills (`~/.agents`, or `<home>/.agents` for
    /// [`AppPaths::at`]).
    pub agents_home: PathBuf,
}

impl AppPaths {
    /// Discovers the app home: `1Z_HOME` when absolute, otherwise `<os home>/.1z`.
    /// Skills live under `<os home>/.agents/skills`.
    pub fn discover() -> Self {
        if let Some(over) = std::env::var_os("1Z_HOME") {
            let path = PathBuf::from(over);
            if path.is_absolute() {
                let agents_home = path.join(".agents");
                return AppPaths {
                    home: path,
                    agents_home,
                };
            }
        }
        let os_home = os_home_dir();
        AppPaths {
            home: os_home.join(".1z"),
            agents_home: os_home.join(".agents"),
        }
    }

    /// Uses an explicit app home (tests, embeddings). Skills live under
    /// `<home>/.agents/skills` so tests stay isolated in the given directory.
    pub fn at(home: impl Into<PathBuf>) -> Self {
        let home = home.into();
        let agents_home = home.join(".agents");
        AppPaths { home, agents_home }
    }

    pub fn config_file(&self) -> PathBuf {
        self.home.join("config.json")
    }

    pub fn sessions_dir(&self) -> PathBuf {
        self.home.join("sessions")
    }

    /// SQLite database holding sessions, their messages and trace metadata.
    pub fn sessions_db(&self) -> PathBuf {
        self.home.join("sessions.db")
    }

    /// Shadow git repositories holding workspace checkpoints, one per workspace.
    pub fn checkpoints_dir(&self) -> PathBuf {
        self.home.join("checkpoints")
    }

    /// User overrides of the per-mode system prompt templates (`<mode>.md`).
    pub fn mode_templates_dir(&self) -> PathBuf {
        self.home.join("modes")
    }

    /// Append-only JSONL log recording each subagent invocation's turns, tool calls, tokens
    /// and outcome for long-term limit tuning (`~/.1z/subagent-runs.jsonl`).
    pub fn subagent_runs_log(&self) -> PathBuf {
        self.home.join("subagent-runs.jsonl")
    }

    /// Directory holding user-defined (or overriding) review rule templates
    /// (`~/.1z/subagents/review-templates/*.md`).
    pub fn user_review_templates_dir(&self) -> PathBuf {
        self.home.join("subagents").join("review-templates")
    }

    /// Cached OAuth 2.0 tokens and client registrations for HTTP/SSE MCP servers
    /// (`~/.1z/mcp-auth.json`).
    pub fn mcp_auth_file(&self) -> PathBuf {
        self.home.join("mcp-auth.json")
    }

    /// CodeBuddy's shared user-level config directory (`~/.codebuddy`).
    pub fn codebuddy_dir(&self) -> PathBuf {
        match self.agents_home.parent() {
            Some(parent) => parent.join(".codebuddy"),
            None => PathBuf::from(".codebuddy"),
        }
    }

    /// Candidate CodeBuddy MCP config files in CodeBuddy's precedence order:
    /// `~/.codebuddy/.mcp.json`, `~/.codebuddy/mcp.json`, `~/.codebuddy.json`.
    pub fn codebuddy_mcp_candidates(&self) -> Vec<PathBuf> {
        let dir = self.codebuddy_dir();
        let legacy = match self.agents_home.parent() {
            Some(parent) => parent.join(".codebuddy.json"),
            None => PathBuf::from(".codebuddy.json"),
        };
        vec![dir.join(".mcp.json"), dir.join("mcp.json"), legacy]
    }

    /// The CodeBuddy MCP config file 1z reuses: the first existing candidate, otherwise
    /// `~/.codebuddy/mcp.json` (CodeBuddy IDE's user-level file).
    pub fn codebuddy_mcp_file(&self) -> PathBuf {
        self.codebuddy_mcp_candidates()
            .into_iter()
            .find(|path| path.is_file())
            .unwrap_or_else(|| self.codebuddy_dir().join("mcp.json"))
    }

    /// Returns the existing CodeBuddy MCP config file, creating an empty one when none exists.
    pub fn ensure_codebuddy_mcp_file(&self) -> std::io::Result<PathBuf> {
        let path = self.codebuddy_mcp_file();
        if !path.is_file() {
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::write(&path, "{\n  \"mcpServers\": {}\n}\n")?;
        }
        Ok(path)
    }

    /// User-level skills directory: `<agents home>/skills` (`~/.agents/skills`).
    pub fn user_skills_dir(&self) -> PathBuf {
        self.agents_home.join("skills")
    }

    /// User-level memory directory: `~/.1z/memory/` (`MEMORY.md` + topic files).
    pub fn user_memory_dir(&self) -> PathBuf {
        self.home.join("memory")
    }

    /// User-level standing instructions: `~/.agents/AGENTS.md` (the parent of [`agents_home`]).
    pub fn user_context_file(&self) -> PathBuf {
        self.agents_home.join("AGENTS.md")
    }

    /// Project-level skills directory (`<workspace>/.agents/skills`).
    pub fn project_skill_dirs(workspace: &Path) -> Vec<PathBuf> {
        vec![workspace.join(".agents").join("skills")]
    }

    /// Project-level memory directory: `<workspace>/.1z/memory/` (`MEMORY.md` + topic files).
    pub fn project_memory_dir(workspace: &Path) -> PathBuf {
        workspace.join(".1z").join("memory")
    }

    /// Per-project code review rules injected into `review` subagents (`<workspace>/.1z/review.md`).
    pub fn project_review_rules_file(workspace: &Path) -> PathBuf {
        workspace.join(".1z").join("review.md")
    }

    /// Skill roots in precedence order: project first (project overrides user by name).
    pub fn skill_roots(&self, workspace: &Path) -> Vec<(PathBuf, SkillScope)> {
        let mut roots: Vec<(PathBuf, SkillScope)> = Self::project_skill_dirs(workspace)
            .into_iter()
            .map(|dir| (dir, SkillScope::Project))
            .collect();
        roots.push((self.user_skills_dir(), SkillScope::User));
        roots
    }
}

/// The operating system's home directory.
pub fn os_home_dir() -> PathBuf {
    std::env::var_os("USERPROFILE")
        .filter(|value| !value.is_empty())
        .or_else(|| std::env::var_os("HOME").filter(|value| !value.is_empty()))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
}

/// Shortens a home directory prefix in a path to `~` for display.
pub fn display_path(path: &Path) -> String {
    let home = os_home_dir();
    match path.strip_prefix(&home) {
        Ok(rest) => format!("~{}", std::path::MAIN_SEPARATOR).replace('\\', "/")
            + &rest.to_string_lossy().replace('\\', "/"),
        Err(_) => path.to_string_lossy().replace('\\', "/"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn skills_live_under_dot_agents() {
        let paths = AppPaths::at(std::env::temp_dir().join("1z-home"));
        let workspace = Path::new("/ws");
        let roots = paths.skill_roots(workspace);
        assert_eq!(
            roots,
            vec![
                (
                    workspace.join(".agents").join("skills"),
                    SkillScope::Project
                ),
                (
                    std::env::temp_dir()
                        .join("1z-home")
                        .join(".agents")
                        .join("skills"),
                    SkillScope::User
                ),
            ]
        );
        let discovered = AppPaths::discover();
        assert!(discovered.user_skills_dir().ends_with(".agents/skills"));
    }

    #[test]
    fn codebuddy_mcp_config_reuses_existing_file_and_creates_default() {
        let root = std::env::temp_dir().join(format!("1z-paths-test-{}", crate::util::new_id("t")));
        let paths = AppPaths::at(root.join("home"));
        let dir = paths.codebuddy_dir();
        assert_eq!(dir, root.join("home").join(".codebuddy"));
        assert_eq!(
            paths.codebuddy_mcp_candidates(),
            vec![
                dir.join(".mcp.json"),
                dir.join("mcp.json"),
                root.join("home").join(".codebuddy.json"),
            ]
        );

        // Nothing exists: open should use (and create) ~/.codebuddy/mcp.json.
        assert_eq!(paths.codebuddy_mcp_file(), dir.join("mcp.json"));
        let created = paths.ensure_codebuddy_mcp_file().unwrap();
        assert_eq!(created, dir.join("mcp.json"));
        let text = std::fs::read_to_string(&created).unwrap();
        assert!(text.contains("\"mcpServers\""));
        // Existing file is reused without touching its content.
        std::fs::write(&created, "{\"mcpServers\":{\"a\":{\"command\":\"x\"}}}").unwrap();
        assert_eq!(paths.ensure_codebuddy_mcp_file().unwrap(), created);
        assert_eq!(
            std::fs::read_to_string(&created).unwrap(),
            "{\"mcpServers\":{\"a\":{\"command\":\"x\"}}}"
        );

        // Higher-priority CodeBuddy files win when they exist.
        let legacy = root.join("home").join(".codebuddy.json");
        std::fs::write(&legacy, "{}").unwrap();
        assert_eq!(paths.codebuddy_mcp_file(), created);
        let preferred = dir.join(".mcp.json");
        std::fs::write(&preferred, "{}").unwrap();
        assert_eq!(paths.codebuddy_mcp_file(), preferred);
        assert_eq!(paths.ensure_codebuddy_mcp_file().unwrap(), preferred);
        let _ = std::fs::remove_dir_all(root);
    }
}
