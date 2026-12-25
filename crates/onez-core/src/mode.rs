//! Work modes: how much prompt is sent and which tools are registered.
//!
//! - `blank`: no system prompt at all; the model sees only the tools and the conversation.
//! - `collab`: default human-AI coding mode; full built-in tools, MCP and standing instructions.

use std::path::Path;

use serde::{Deserialize, Serialize};

/// Work mode of a session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum WorkMode {
    Blank,
    #[default]
    Collab,
}

impl WorkMode {
    /// Order used by the mode picker.
    pub const MENU_ORDER: [WorkMode; 2] = [WorkMode::Collab, WorkMode::Blank];

    pub fn id(self) -> &'static str {
        match self {
            WorkMode::Blank => "blank",
            WorkMode::Collab => "collab",
        }
    }

    /// Parses a mode id; unknown ids yield `None`.
    pub fn parse(value: &str) -> Option<WorkMode> {
        match value.trim().to_ascii_lowercase().as_str() {
            "blank" => Some(WorkMode::Blank),
            "collab" => Some(WorkMode::Collab),
            _ => None,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            WorkMode::Blank => "空白",
            WorkMode::Collab => "人机协作",
        }
    }

    pub fn description(self) -> &'static str {
        match self {
            WorkMode::Blank => "不带系统提示词，测试裸模能力",
            WorkMode::Collab => "模型主力干活，职责外或需外部依赖时停下确认",
        }
    }

    /// Whether a session that already has messages may move from `self` to `target`.
    /// Once a conversation starts, its work mode is locked for the rest of the session.
    pub fn can_switch_to(self, target: WorkMode) -> bool {
        self == target
    }

    /// Whether skills, memory and project instructions are loaded for the prompt.
    pub fn uses_prompt(self) -> bool {
        !matches!(self, WorkMode::Blank)
    }

    /// Whether the read-only subagent tool is registered in this mode.
    pub fn uses_subagent(self) -> bool {
        self == WorkMode::Collab
    }
}

/// Workspace-level role file; takes precedence over the role configured in settings.
pub fn workspace_role_file(workspace: &Path) -> std::path::PathBuf {
    workspace.join(".1z").join("role.md")
}

/// The user's role description for `workspace`: the workspace role file when present and
/// non-empty, otherwise the role configured in settings, otherwise `None`.
pub fn resolve_role(configured: &str, workspace: &Path) -> Option<String> {
    let from_file = std::fs::read_to_string(workspace_role_file(workspace))
        .ok()
        .map(|text| text.trim().to_string())
        .filter(|text| !text.is_empty());
    from_file.or_else(|| {
        let configured = configured.trim();
        (!configured.is_empty()).then(|| configured.to_string())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mode_ids_roundtrip() {
        for mode in WorkMode::MENU_ORDER {
            assert_eq!(WorkMode::parse(mode.id()), Some(mode));
            let json = serde_json::to_string(&mode).unwrap();
            assert_eq!(json, format!("\"{}\"", mode.id()));
            assert_eq!(serde_json::from_str::<WorkMode>(&json).unwrap(), mode);
        }
        assert_eq!(WorkMode::parse("nope"), None);
        assert!(serde_json::from_str::<WorkMode>("\"nope\"").is_err());
        assert_eq!(WorkMode::default(), WorkMode::Collab);
    }

    #[test]
    fn started_sessions_lock_their_work_mode() {
        for from in WorkMode::MENU_ORDER {
            for to in WorkMode::MENU_ORDER {
                assert_eq!(from.can_switch_to(to), from == to);
            }
        }
    }

    #[test]
    fn role_prefers_the_workspace_file_over_settings() {
        let root = std::env::temp_dir().join(format!("1z-role-{}", crate::util::new_id("t")));
        std::fs::create_dir_all(root.join(".1z")).unwrap();
        assert_eq!(resolve_role("", &root), None);
        assert_eq!(resolve_role("  客户端开发 ", &root).as_deref(), Some("客户端开发"));
        std::fs::write(workspace_role_file(&root), "后台开发\n").unwrap();
        assert_eq!(resolve_role("客户端开发", &root).as_deref(), Some("后台开发"));
        std::fs::write(workspace_role_file(&root), "  \n").unwrap();
        assert_eq!(resolve_role("客户端开发", &root).as_deref(), Some("客户端开发"));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn only_collab_registers_the_subagent_tool() {
        assert!(WorkMode::Collab.uses_subagent());
        assert!(!WorkMode::Blank.uses_subagent());
    }
}
