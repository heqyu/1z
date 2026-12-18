//! Loads everything a workspace contributes to a run or to the Context panel.

use std::path::Path;

use crate::config::AppConfig;
use crate::memory::{load_context_files, load_memory, ContextFile, MemoryState};
use crate::paths::AppPaths;
use crate::skills::{load_skills, SkillsLoad};

/// Skills, memory and standing instructions for one workspace.
#[derive(Debug, Clone, Default)]
pub struct WorkspaceContext {
    pub skills: SkillsLoad,
    pub memory: MemoryState,
    pub context_files: Vec<ContextFile>,
}

impl WorkspaceContext {
    /// Scans the user and project skill roots and reads memory and context files.
    pub fn load(paths: &AppPaths, workspace: &Path) -> WorkspaceContext {
        let roots = paths.skill_roots(workspace);
        WorkspaceContext {
            skills: load_skills(&roots),
            memory: load_memory(paths, workspace),
            context_files: load_context_files(paths, workspace),
        }
    }

    /// Memory directory for the given scope.
    pub fn memory_dir(&self, scope: crate::memory::MemoryScope) -> std::path::PathBuf {
        match scope {
            crate::memory::MemoryScope::User => self.memory.user_dir.clone(),
            crate::memory::MemoryScope::Project => self.memory.project_dir.clone(),
        }
    }
}

/// Convenience for callers that also hold the config.
pub fn load_workspace_context(
    paths: &AppPaths,
    _config: &AppConfig,
    workspace: &Path,
) -> WorkspaceContext {
    WorkspaceContext::load(paths, workspace)
}
