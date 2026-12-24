//! Preferences, workspace selection, catalog refresh, skills and MCP toggles.

use super::{AppEvent, McpProbeEntry, McpProbeState, OnezApp};
use cpui::{FileDialog, Ui};
use onez_core::paths::display_path;
use onez_core::skills::SkillScope;
use onez_core::WorkspaceContext;
use std::collections::HashMap;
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

    /// Enables or disables one MCP server for the current session only, overriding CodeBuddy's
    /// global `disabled` flag in either direction. Works even on a brand-new unsent conversation.
    pub fn set_session_mcp_enabled(&mut self, id: &str, enabled: bool) {
        let Some(session_id) = self.ensure_session() else {
            return;
        };
        let overrides = {
            let Some(session) = self.session.as_mut() else {
                return;
            };
            session.mcp_overrides.insert(id.to_string(), enabled);
            session.mcp_overrides.clone()
        };
        let persisted = self.runs.contains_key(&session_id)
            || self
                .summaries
                .iter()
                .any(|summary| summary.id == session_id);
        if persisted {
            let result = self
                .service
                .as_ref()
                .map(|service| service.set_session_mcp(&session_id, overrides));
            match result {
                Some(Ok(updated)) => {
                    if let Some(session) = self.session.as_mut() {
                        if session.id == updated.id {
                            session.mcp_overrides = updated.mcp_overrides;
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
        if enabled {
            let mcp_config = onez_core::mcp::load_codebuddy_config(&self.paths);
            if let Some(cfg) = mcp_config.servers.get(id).cloned() {
                let retry_failed = matches!(
                    self.mcp_probe_state(id, &cfg),
                    Some(McpProbeState::Failed { .. })
                );
                self.probe_mcp_servers(vec![(id.to_string(), cfg)], retry_failed);
            }
        }
    }

    /// Returns the cached probe state for `id` when it still matches `config` and the active
    /// workspace.
    pub fn mcp_probe_state(
        &self,
        id: &str,
        config: &onez_core::mcp::McpServerConfig,
    ) -> Option<&McpProbeState> {
        self.mcp_probes
            .get(id)
            .filter(|entry| {
                entry.workspace == self.workspace && entry.config.same_connection(config)
            })
            .map(|entry| &entry.state)
    }

    /// Probes `servers` concurrently in the background to verify connectivity and discover
    /// available tools. When `force` is false, servers whose cached probe still matches the
    /// current connection config and workspace are skipped.
    pub fn probe_mcp_servers(
        &mut self,
        servers: Vec<(String, onez_core::mcp::McpServerConfig)>,
        force: bool,
    ) {
        let workspace = self.workspace.clone();
        let mut batch: Vec<(String, onez_core::mcp::McpServerConfig, u64)> = Vec::new();
        for (id, config) in servers {
            if !config.is_supported() {
                continue;
            }
            if !force {
                if let Some(existing) = self.mcp_probes.get(&id) {
                    if existing.workspace == workspace && existing.config.same_connection(&config) {
                        continue;
                    }
                }
            } else if let Some(handle) = self.mcp_auth_handles.remove(&id) {
                handle.cancel();
            }
            self.mcp_probe_gen = self.mcp_probe_gen.saturating_add(1);
            let generation = self.mcp_probe_gen;
            self.mcp_probes.insert(
                id.clone(),
                McpProbeEntry {
                    generation,
                    config: config.clone(),
                    workspace: workspace.clone(),
                    state: McpProbeState::Probing,
                },
            );
            batch.push((id, config, generation));
        }
        if batch.is_empty() {
            return;
        }
        let gens: HashMap<String, u64> = batch
            .iter()
            .map(|(id, _, gen)| (id.clone(), *gen))
            .collect();
        let gens_for_cb = gens.clone();
        let to_probe: Vec<(String, onez_core::mcp::McpServerConfig)> = batch
            .into_iter()
            .map(|(id, config, _)| (id, config))
            .collect();
        let events = self.events.clone();
        let waker = self.waker.clone();
        let auth_file = self.paths.mcp_auth_file();
        match onez_core::mcp::spawn_probe_servers(
            to_probe,
            Some(workspace),
            Some(auth_file),
            move |result| {
                let Some(&generation) = gens_for_cb.get(&result.server_id) else {
                    return;
                };
                if let Ok(mut queue) = events.lock() {
                    queue.push_back(AppEvent::McpProbed { generation, result });
                }
                if let Ok(slot) = waker.lock() {
                    if let Some(waker) = slot.as_ref() {
                        waker.wake();
                    }
                }
            },
        ) {
            Ok(handle) => {
                if self.mcp_probe_handles.len() > 32 {
                    self.mcp_probe_handles.drain(..16);
                }
                self.mcp_probe_handles.push(handle);
            }
            Err(err) => {
                for (id, generation) in gens {
                    if let Some(entry) = self.mcp_probes.get_mut(&id) {
                        if entry.generation == generation {
                            entry.state = McpProbeState::Failed {
                                error: err.clone(),
                                latency_ms: 0,
                            };
                        }
                    }
                }
            }
        }
    }

    /// Starts interactive OAuth 2.0 browser authorization for an HTTP/SSE MCP server.
    pub fn start_mcp_oauth(
        &mut self,
        id: &str,
        config: onez_core::mcp::McpServerConfig,
        resource_metadata: Option<String>,
    ) {
        if config.url.trim().is_empty() {
            self.pending_toast = Some(format!("MCP 服务 \"{id}\" 没有配置 HTTP URL，无法进行 OAuth 授权"));
            return;
        }
        if let Some(handle) = self.mcp_auth_handles.remove(id) {
            handle.cancel();
        }
        self.mcp_probe_gen = self.mcp_probe_gen.saturating_add(1);
        let generation = self.mcp_probe_gen;
        self.mcp_probes.insert(
            id.to_string(),
            McpProbeEntry {
                generation,
                config: config.clone(),
                workspace: self.workspace.clone(),
                state: McpProbeState::Authorizing {
                    authorize_url: None,
                },
            },
        );
        let events = self.events.clone();
        let waker = self.waker.clone();
        let auth_file = self.paths.mcp_auth_file();
        match onez_core::mcp::spawn_authorize_server(
            auth_file,
            id.to_string(),
            config.url.clone(),
            resource_metadata,
            move |event| {
                let app_event = match event {
                    onez_core::mcp::McpAuthEvent::AuthorizeUrl { server_id, url } => {
                        AppEvent::McpAuthUrl {
                            generation,
                            server_id,
                            url,
                        }
                    }
                    onez_core::mcp::McpAuthEvent::Finished { server_id, result } => {
                        AppEvent::McpAuthFinished {
                            generation,
                            server_id,
                            result,
                        }
                    }
                };
                if let Ok(mut queue) = events.lock() {
                    queue.push_back(app_event);
                }
                if let Ok(slot) = waker.lock() {
                    if let Some(waker) = slot.as_ref() {
                        waker.wake();
                    }
                }
            },
        ) {
            Ok(handle) => {
                self.mcp_auth_handles.insert(id.to_string(), handle);
            }
            Err(err) => {
                if let Some(entry) = self.mcp_probes.get_mut(id) {
                    if entry.generation == generation {
                        entry.state = McpProbeState::AuthRequired {
                            error: err,
                            resource_metadata: None,
                            latency_ms: 0,
                        };
                    }
                }
            }
        }
    }

    /// Cancels an in-flight OAuth flow and re-probes the server.
    pub fn cancel_mcp_oauth(&mut self, id: &str, config: onez_core::mcp::McpServerConfig) {
        if let Some(handle) = self.mcp_auth_handles.remove(id) {
            handle.cancel();
        }
        self.probe_mcp_servers(vec![(id.to_string(), config)], true);
    }

    /// Clears saved OAuth tokens for `id` and immediately re-probes it.
    pub fn clear_mcp_oauth(&mut self, id: &str, config: onez_core::mcp::McpServerConfig) {
        if let Some(handle) = self.mcp_auth_handles.remove(id) {
            handle.cancel();
        }
        match onez_core::mcp::clear_saved_token(&self.paths.mcp_auth_file(), &config.url) {
            Ok(()) => {
                self.pending_toast = Some(format!("已清除 MCP 服务 \"{id}\" 的授权凭据"));
            }
            Err(err) => {
                self.pending_toast = Some(format!("无法清除 MCP 授权凭据：{err}"));
            }
        }
        self.probe_mcp_servers(vec![(id.to_string(), config)], true);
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
                self.config.register_workspace(&path);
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
