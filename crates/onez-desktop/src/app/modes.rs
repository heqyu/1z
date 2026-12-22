//! Work mode transitions and checkpoint preview and rollback.

use super::{OnezApp, PendingRollback};
use onez_core::prompt::CheckpointSection;
use onez_core::WorkMode;
use std::path::PathBuf;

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
        let checkpoint = self
            .session
            .as_ref()
            .and_then(|session| session.mode_state.checkpoint.as_deref())
            .unwrap_or_default();
        format!(
            "{}|{}|{checkpoint}",
            self.current_mode().id(),
            self.config.role
        )
    }

    /// Checkpoint paragraph of the open conversation's prompt. A conversation whose snapshot
    /// has not been taken yet previews the pending wording.
    pub fn checkpoint_section(&self) -> CheckpointSection {
        let commit = self
            .session
            .as_ref()
            .and_then(|session| session.mode_state.checkpoint.as_deref());
        onez_core::agent::checkpoint_prompt_section(
            &self.paths,
            &self.workspace,
            self.current_mode(),
            commit,
            CheckpointSection::Pending,
        )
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
                        session.mode_state = updated.mode_state;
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

    /// Whether the open conversation has a workspace snapshot it can be rolled back to now.
    pub fn can_rollback_run(&self) -> bool {
        !self.active_running()
            && self.session.as_ref().is_some_and(|session| {
                session.mode_state.checkpoint.is_some() && !session.mode_state.rolled_back
            })
    }

    /// Opens the rollback confirmation with the files that differ from the run's snapshot.
    pub fn begin_rollback_run(&mut self) {
        if self.active_running() {
            self.pending_toast = Some("任务运行中不能回退".into());
            return;
        }
        let Some(session) = self.session.as_ref() else {
            return;
        };
        let Some(commit) = session.mode_state.checkpoint.clone() else {
            return;
        };
        let workspace = if session.workspace.is_empty() {
            self.workspace.clone()
        } else {
            PathBuf::from(&session.workspace)
        };
        let files = onez_core::checkpoint::changes(&self.paths, &workspace, &commit);
        self.pending_rollback = Some(PendingRollback {
            session_id: session.id.clone(),
            files,
        });
    }

    /// Restores the workspace to the snapshot of the conversation's last run.
    pub fn confirm_rollback_run(&mut self) {
        let Some(pending) = self.pending_rollback.take() else {
            return;
        };
        let result = match self.service.as_ref() {
            Some(service) => service.rollback_checkpoint(&pending.session_id),
            None => Err("后台服务尚未就绪".to_string()),
        };
        match result {
            Ok(updated) => {
                let count = pending.files.as_ref().map_or(0, |files| files.len());
                if let Some(session) = self.session.as_mut() {
                    if session.id == updated.id {
                        session.mode_state = updated.mode_state;
                        session.updated_at = updated.updated_at;
                    }
                }
                self.changes_cache = None;
                self.changes_selected = None;
                self.mark_diff_view_rolled_back(Some(&updated.id), None);
                self.rolled_back_paths.clear();
                self.pending_toast = Some(format!("已回退到运行前的快照，涉及 {count} 个文件"));
                self.refresh_summaries();
            }
            Err(err) => self.pending_toast = Some(format!("回退失败：{err}")),
        }
    }

    pub fn cancel_rollback_run(&mut self) {
        self.pending_rollback = None;
    }
}
