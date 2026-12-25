//! Work mode transitions.

use super::OnezApp;
use onez_core::WorkMode;

impl OnezApp {
    /// Work mode of the open conversation, or the mode the next new conversation starts in.
    pub fn current_mode(&self) -> WorkMode {
        self.session
            .as_ref()
            .map(|session| session.mode)
            .unwrap_or(self.config.last_mode)
    }

    /// Cache-key part for everything that depends on the mode's prompt and tool set.
    pub(super) fn mode_cache_key(&self) -> String {
        format!("{}|{}", self.current_mode().id(), self.config.role)
    }

    fn remember_mode(&mut self, mode: WorkMode) {
        if self.config.last_mode != mode {
            self.config.last_mode = mode;
            self.save_config();
        }
    }

    /// Work mode cannot be changed once a conversation has messages or while it is running.
    pub fn mode_locked(&self) -> bool {
        self.active_running()
            || self
                .session
                .as_ref()
                .is_some_and(|session| !session.messages.is_empty())
    }

    /// Handles a choice in the mode menu. Once a conversation has started, its work mode is locked
    /// just like its workspace.
    pub fn select_mode(&mut self, mode: WorkMode) {
        if self.active_running() {
            self.pending_toast = Some("任务运行中不能切换工作模式".into());
            return;
        }
        let Some(session) = self.session.as_ref() else {
            self.remember_mode(mode);
            return;
        };
        if session.mode == mode {
            return;
        }
        if !session.messages.is_empty() && !session.mode.can_switch_to(mode) {
            self.pending_toast = Some("对话已开始，无法切换工作模式；请新建任务后再切换".into());
            return;
        }
        let session_id = session.id.clone();
        // A conversation that only exists in this window takes the mode with its first run.
        let persisted = self
            .summaries
            .iter()
            .any(|summary| summary.id == session_id);
        if persisted {
            let result = match self.service.as_ref() {
                Some(service) => service.set_session_mode(&session_id, &self.workspace, mode),
                None => Err("后台服务尚未就绪".to_string()),
            };
            match result {
                Ok(updated) => {
                    if let Some(session) = self.session.as_mut() {
                        session.mode = updated.mode;
                        session.updated_at = updated.updated_at;
                    }
                }
                Err(err) => {
                    self.pending_toast = Some(format!("无法切换工作模式：{err}"));
                    return;
                }
            }
        } else if let Some(session) = self.session.as_mut() {
            session.mode = mode;
        }
        self.changes_cache = None;
        self.remember_mode(mode);
    }
}
