//! Preferences, workspace selection, catalog refresh, skills and MCP toggles.

use super::OnezApp;
use cpui::{FileDialog, Ui};
use onez_core::paths::display_path;
use onez_core::skills::SkillScope;
use onez_core::WorkspaceContext;
use std::path::{Path, PathBuf};

impl OnezApp {
    pub fn save_config(&mut self) {
        if let Err(err) = self.config.save(&self.paths) {
            self.pending_toast = Some(format!("无法保存配置：{err}"));
        }
        // Active runs pick this up when their next turn resolves its model/thinking binding.
        if let Some(service) = &self.service {
            let _ = service.update_config(self.config.clone());
        }
    }

    /// Records the current inner window size in memory; persisted on close.
    pub fn remember_window_size(&mut self, width: f32, height: f32) {
        if width < 1.0 || height < 1.0 {
            return;
        }
        self.window_size = Some((width.round() as u32, height.round() as u32));
    }

    /// Writes the last remembered window size to `config.json` when it changed.
    pub fn persist_window_size(&mut self) {
        let Some((width, height)) = self.window_size else {
            return;
        };
        if self.config.window_width == Some(width) && self.config.window_height == Some(height) {
            return;
        }
        self.config.window_width = Some(width);
        self.config.window_height = Some(height);
        self.save_config();
    }

    pub fn refresh_summaries(&mut self) {
        self.summaries = self.store.list();
    }

    pub fn reload_context(&mut self) {
        self.context = WorkspaceContext::load(&self.paths, &self.workspace);
    }

    /// Enables or disables one global MCP server for the current session only.
    pub fn set_session_mcp_enabled(&mut self, id: &str, enabled: bool) {
        let (session_id, disabled) = {
            let Some(session) = self.session.as_mut() else {
                return;
            };
            if enabled {
                session.disabled_mcps.retain(|item| item != id);
            } else if !session.disabled_mcps.iter().any(|item| item == id) {
                session.disabled_mcps.push(id.to_string());
            }
            (session.id.clone(), session.disabled_mcps.clone())
        };
        let result = self
            .service
            .as_ref()
            .map(|service| service.set_session_mcp(&session_id, disabled));
        match result {
            Some(Ok(updated)) => {
                if let Some(session) = self.session.as_mut() {
                    if session.id == updated.id {
                        session.disabled_mcps = updated.disabled_mcps;
                        session.updated_at = updated.updated_at;
                    }
                }
            }
            Some(Err(err)) => self.pending_toast = Some(format!("无法保存会话：{err}")),
            None => {
                if let Some(session) = self.session.as_mut() {
                    if let Err(err) = self.store.save(session) {
                        self.pending_toast = Some(format!("无法保存会话：{err}"));
                    }
                }
            }
        }
    }

    /// Enables or disables one skill for the current session only.
    pub fn set_session_skill_enabled(&mut self, name: &str, enabled: bool) {
        let (session_id, disabled) = {
            let Some(session) = self.session.as_mut() else {
                return;
            };
            if enabled {
                session.disabled_skills.retain(|item| item != name);
            } else if !session.disabled_skills.iter().any(|item| item == name) {
                session.disabled_skills.push(name.to_string());
            }
            (session.id.clone(), session.disabled_skills.clone())
        };
        let result = self
            .service
            .as_ref()
            .map(|service| service.set_session_skills(&session_id, disabled));
        match result {
            Some(Ok(updated)) => {
                if let Some(session) = self.session.as_mut() {
                    if session.id == updated.id {
                        session.disabled_skills = updated.disabled_skills;
                        session.updated_at = updated.updated_at;
                    }
                }
            }
            Some(Err(err)) => self.pending_toast = Some(format!("无法保存会话：{err}")),
            None => {
                if let Some(session) = self.session.as_mut() {
                    if let Err(err) = self.store.save(session) {
                        self.pending_toast = Some(format!("无法保存会话：{err}"));
                    }
                }
            }
        }
    }

    pub fn reload_catalog(&mut self) {
        let (catalog, diagnostics) = self.config.catalog();
        self.catalog = catalog;
        self.catalog_diags = diagnostics;
    }

    pub fn workspace_name(&self) -> String {
        self.workspace
            .file_name()
            .map(|name| name.to_string_lossy().to_string())
            .filter(|name| !name.is_empty())
            .unwrap_or_else(|| display_path(&self.workspace))
    }

    /// Whether the active conversation has started (any message or a live run), which locks
    /// workspace changes until a new task is created.
    pub fn workspace_locked(&self) -> bool {
        self.active_running()
            || self
                .session
                .as_ref()
                .is_some_and(|session| !session.messages.is_empty())
    }

    /// Switches the active workspace and persists the choice.
    pub fn set_workspace(&mut self, path: PathBuf) {
        if !path.is_dir() {
            return;
        }
        let changed = path != self.workspace;
        if changed && self.workspace_locked() {
            self.pending_toast = Some("对话已开始，无法修改工作区；请新建任务后再切换".into());
            return;
        }
        self.workspace = path;
        self.config.add_workspace(&self.workspace);
        self.save_config();
        let key = self.workspace.to_string_lossy().to_string();
        self.expanded_ws.insert(key);
        if changed {
            // The active session belongs to the previous workspace.
            if self
                .session
                .as_ref()
                .is_some_and(|s| s.workspace != self.workspace.to_string_lossy())
            {
                self.session = None;
                self.switch_conversation_draft(Self::NEW_CONVERSATION_KEY);
                self.config.last_session = None;
                self.save_config();
            }
            self.reload_context();
        } else {
            self.reload_context();
        }
        self.refresh_summaries();
    }

    pub fn add_workspace(&mut self, path: PathBuf) {
        if !path.is_dir() {
            return;
        }
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| path.to_string_lossy().to_string());
        if self.workspace_locked() {
            let text = path.to_string_lossy().to_string();
            let existed = self
                .config
                .workspaces
                .iter()
                .any(|ws| ws.eq_ignore_ascii_case(&text));
            if !existed {
                self.config.workspaces.push(text);
                self.save_config();
                self.refresh_summaries();
                self.pending_toast = Some(format!(
                    "已添加工作区：{name}（对话已开始，当前工作区不变）"
                ));
            } else {
                self.pending_toast =
                    Some("对话已开始，无法修改当前工作区；请新建任务后再切换".into());
            }
            return;
        }
        self.set_workspace(path);
        self.pending_toast = Some(format!("已添加工作区：{name}"));
    }

    pub fn remove_workspace(&mut self, ws: &str) {
        if self.workspace_locked() && self.workspace.to_string_lossy().eq_ignore_ascii_case(ws) {
            self.pending_toast = Some("对话已开始，无法移除当前工作区；请新建任务后再操作".into());
            return;
        }
        self.config.remove_workspace(ws);
        if self.workspace.to_string_lossy() == ws {
            if let Some(next) = self.config.workspaces.first() {
                let path = PathBuf::from(next);
                self.workspace = path;
                self.reload_context();
            }
        }
        self.save_config();
        self.refresh_summaries();
    }

    pub fn pick_workspace(&mut self, ui: &mut Ui) {
        ui.show_file_dialog(
            "add_workspace",
            FileDialog::open_folder().title("选择工作区文件夹"),
        );
    }

    /// Opens the system folder picker to link an existing skill folder into `scope`.
    pub fn pick_skill_link(&mut self, ui: &mut Ui, scope: SkillScope) {
        let (key, title) = match scope {
            SkillScope::Project => ("link_skill_project", "选择要链接的项目技能文件夹"),
            SkillScope::User => ("link_skill_user", "选择要链接的用户技能文件夹"),
        };
        ui.show_file_dialog(key, FileDialog::open_folder().title(title));
    }

    /// Links an existing skill folder (or a folder of skill folders) into the skills root for
    /// `scope`, then reloads the workspace context. Existing links are kept; deleting the linked
    /// skill later only removes the link, never the source folder.
    pub fn link_skill_folder(
        &mut self,
        source: &Path,
        scope: SkillScope,
    ) -> Result<onez_core::skills::LinkOutcome, String> {
        let root = match scope {
            SkillScope::Project => self.workspace.join(".agents").join("skills"),
            SkillScope::User => self.paths.user_skills_dir(),
        };
        let outcome = onez_core::skills::link_skill_dir(&root, source)?;
        self.reload_context();
        Ok(outcome)
    }
}
