//! Conversation navigation, drafts, rename, deletion and run status.

use super::{ComposerDraft, OnezApp, Page, RightTab, SessionStatus, TraceFilter};
use cpui::Ui;
use onez_core::config::PresetLevel;
use onez_core::session;
use std::path::PathBuf;

impl OnezApp {
    pub fn navigate(&mut self, page: Page) {
        if page != Page::Task {
            self.reload_context();
        }
        if page == Page::Memory {
            self.memory_input_user.clear();
            self.memory_input_project.clear();
        }
        self.page = page;
        if page == Page::Task {
            self.clear_active_unread();
        }
    }

    /// Clears the completed-unread marker of the currently open conversation.
    pub fn clear_active_unread(&mut self) {
        if let Some(id) = self.session.as_ref().map(|session| session.id.clone()) {
            self.completed_unread.remove(&id);
        }
    }

    /// Sidebar presentation status of a conversation.
    pub fn session_status(&self, id: &str) -> Option<SessionStatus> {
        if let Some(run) = self.runs.get(id) {
            return Some(if run.pending_question.is_some() || run.is_waiting() {
                SessionStatus::Waiting
            } else {
                SessionStatus::Running
            });
        }
        if self.run_errors.contains_key(id) {
            return Some(SessionStatus::Error);
        }
        if self.completed_unread.contains(id) {
            return Some(SessionStatus::Unread);
        }
        None
    }

    /// Key of the unsent new conversation in the draft map.
    pub const NEW_CONVERSATION_KEY: &'static str = "new";

    /// Stores the current composer contents under the active conversation key and restores the
    /// draft of `key` (used whenever the active conversation changes).
    pub(crate) fn switch_conversation_draft(&mut self, key: &str) {
        if self.draft_key == key {
            return;
        }
        let previous = self.draft_key.clone();
        self.store_draft_under(&previous);
        self.restore_draft(key);
    }

    /// Saves `input`, attached images and edit state under `key`; empty drafts are dropped.
    pub(crate) fn store_draft_under(&mut self, key: &str) {
        let draft = ComposerDraft {
            input: std::mem::take(&mut self.input),
            images: std::mem::take(&mut self.pending_images),
            edit_message_index: self.edit_message_index.take(),
        };
        if draft.input.is_empty() && draft.images.is_empty() && draft.edit_message_index.is_none() {
            self.drafts.remove(key);
        } else {
            self.drafts.insert(key.to_string(), draft);
        }
    }

    /// Restores the draft stored for `key` (or an empty composer) without saving the current one.
    pub(crate) fn restore_draft(&mut self, key: &str) {
        self.draft_key = key.to_string();
        let draft = self.drafts.remove(key).unwrap_or_default();
        self.input = draft.input;
        self.pending_images = draft.images;
        self.edit_message_index = draft.edit_message_index;
        // Move the caret to the end of the restored text on the next composer frame.
        self.pending_input = (!self.input.is_empty()).then(|| self.input.clone());
        self.slash_index = 0;
        self.slash_expanded = false;
    }

    pub fn new_task(&mut self) {
        self.switch_conversation_draft(Self::NEW_CONVERSATION_KEY);
        self.session = None;
        self.reset_inspector_state();
        self.image_cache.clear();
        self.image_info_cache.clear();
        self.page = Page::Task;
        self.pending_scroll_user = None;
        self.history_query.clear();
        self.config.last_session = None;
        self.save_config();
    }

    /// Starts a fresh conversation using the default Middle preset (falling back to a plain new
    /// task when no model is configured yet).
    pub fn new_task_default(&mut self) {
        if !self.start_with_preset(PresetLevel::Middle) {
            self.new_task();
        }
    }

    /// Spawns a fresh client process and closes this window.
    pub fn restart_client(&mut self, ui: &mut Ui) {
        self.persist_window_size();
        self.save_config();
        let exe = match std::env::current_exe() {
            Ok(exe) => exe,
            Err(err) => {
                self.pending_toast = Some(format!("无法定位客户端程序：{err}"));
                return;
            }
        };
        let args: Vec<String> = std::env::args().skip(1).collect();
        let mut command = std::process::Command::new(&exe);
        command.args(&args);
        #[cfg(target_os = "windows")]
        {
            use std::os::windows::process::CommandExt;
            const DETACHED_PROCESS: u32 = 0x0000_0008;
            const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
            command.creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP);
        }
        match command.spawn() {
            Ok(_) => ui.request_close(),
            Err(err) => {
                self.pending_toast = Some(format!("无法启动新的客户端进程：{err}"));
            }
        }
    }

    fn reset_inspector_state(&mut self) {
        self.changes_cache = None;
        self.changes_selected = None;
        self.rolled_back_paths.clear();
        self.changes_collapsed_turns.clear();
        self.changes_row_rects.clear();
        self.trace_filter = TraceFilter::All;
        self.trace_query.clear();
        self.trace_expanded.clear();
        self.trace_expand_all = false;
        self.trace_turn_open.clear();
        self.show_process_artifacts = false;
        self.prompt_sections_expanded.clear();
        self.todos_expanded = false;
        self.selected_image = None;
        if self.right_tab == RightTab::Image {
            self.right_tab = RightTab::Overview;
        }
    }

    pub fn open_session(&mut self, id: &str) {
        self.completed_unread.remove(id);
        let Some(mut session) = self.store.load(id) else {
            self.pending_toast = Some("无法加载该会话".into());
            self.refresh_summaries();
            return;
        };
        self.switch_conversation_draft(id);
        if !self.runs.contains_key(id) {
            session::repair_interrupted_session(&mut session);
        }
        // Sessions created before per-session model settings existed inherit the current
        // defaults once; they then keep their own choices independent of other sessions.
        if session.model_config.is_empty() {
            session.model_config = self.config.model_config_snapshot();
            if let Some(service) = &self.service {
                let _ = service.set_session_model_config(
                    &session.id,
                    &self.workspace,
                    session.model_config.clone(),
                );
            } else {
                let _ = self.store.save_meta(&mut session);
            }
        }
        let ws = PathBuf::from(&session.workspace);
        if ws != self.workspace && ws.is_dir() {
            self.workspace = ws;
            self.config.add_workspace(&self.workspace);
            self.reload_context();
        }
        self.expanded_ws
            .insert(self.workspace.to_string_lossy().to_string());
        self.config.last_session = Some(session.id.clone());
        self.config.last_workspace = Some(self.workspace.to_string_lossy().to_string());
        self.save_config();
        self.session = Some(session);
        self.reset_inspector_state();
        self.image_cache.clear();
        self.image_info_cache.clear();
        self.page = Page::Task;
        self.pending_scroll_user = None;
        self.history_query.clear();
    }

    pub fn begin_rename_session(&mut self, id: &str) {
        let Some(summary) = self.summaries.iter().find(|summary| summary.id == id) else {
            return;
        };
        self.rename_session_input = summary.title.clone();
        self.pending_rename_session = Some(id.to_string());
    }

    pub fn cancel_rename_session(&mut self) {
        self.pending_rename_session = None;
        self.rename_session_input.clear();
    }

    pub fn confirm_rename_session(&mut self) {
        let Some(id) = self.pending_rename_session.clone() else {
            return;
        };
        let title = self.rename_session_input.trim().to_string();
        if title.is_empty() {
            self.pending_toast = Some("会话名称不能为空".into());
            return;
        }
        let result = match &self.service {
            Some(service) => service.rename_session(&id, &title),
            None => self.store.rename_session(&id, &title),
        };
        match result {
            Ok(()) => {
                if let Some(session) = self.session.as_mut() {
                    if session.id == id {
                        session.title = title;
                    }
                }
                self.pending_rename_session = None;
                self.rename_session_input.clear();
                self.refresh_summaries();
                self.pending_toast = Some("会话已重命名".into());
            }
            Err(err) => self.pending_toast = Some(format!("无法重命名会话：{err}")),
        }
    }

    pub fn delete_session(&mut self, id: &str) {
        let result = self
            .service
            .as_ref()
            .map(|service| service.delete_session(id));
        match result {
            Some(Ok(())) => {}
            Some(Err(err)) => {
                self.pending_toast = Some(format!("无法删除会话：{err}"));
                return;
            }
            None => {
                let workspace = self.store.workspace_of(id);
                let _ = self.store.delete(id);
                if let Some(workspace) = workspace {
                    onez_core::session::remove_session_tmp_dir(&workspace, id);
                }
            }
        }
        if self.session.as_ref().is_some_and(|s| s.id == id) {
            self.session = None;
            self.switch_conversation_draft(Self::NEW_CONVERSATION_KEY);
            self.drafts.remove(id);
            self.image_cache.clear();
            self.image_info_cache.clear();
            if self.config.last_session.as_deref() == Some(id) {
                self.config.last_session = None;
                self.save_config();
            }
        } else {
            self.drafts.remove(id);
        }
        self.runs.remove(id);
        self.question_drafts.remove(id);
        self.question_submitting.remove(id);
        self.run_errors.remove(id);
        self.completed_unread.remove(id);
        self.compacting.remove(id);
        self.refresh_summaries();
        self.pending_toast = Some("会话已删除".into());
    }

    pub fn active_session_id(&self) -> Option<String> {
        self.session.as_ref().map(|s| s.id.clone())
    }

    pub fn is_running(&self, session_id: &str) -> bool {
        self.runs.contains_key(session_id)
    }

    pub fn active_running(&self) -> bool {
        self.active_session_id()
            .is_some_and(|id| self.runs.contains_key(&id))
    }
}
