//! Submit prompts, edit history, queue follow-ups and fork conversations.

use super::{ImageAttachment, OnezApp, Page, PendingRewind, QueueEdit, RunUi};
use cpui::Ui;
use onez_core::daemon::ForkKind;
use onez_core::session::Session;
use onez_core::skills::{display_user_text, expand_skill_input};
use onez_core::types::{AgentMessage, ImageContent};
use onez_core::util;

impl OnezApp {
    /// Sends the composer text: starts a run when idle, or appends to the queue while running.
    pub fn send_current(&mut self, ui: &mut Ui) {
        if self.pending_images.is_empty() && self.execute_command_if_present() {
            return;
        }
        if self
            .active_session_id()
            .is_some_and(|id| self.compacting.contains(&id))
        {
            self.pending_toast = Some("正在压缩上下文，请稍候".into());
            return;
        }
        if self.active_running() {
            if !self.pending_images.is_empty() {
                self.pending_toast = Some("运行中暂不支持发送图片，请等待当前回复结束".into());
                return;
            }
            self.append_queue(ui);
            return;
        }
        let text = self.input.trim().to_string();
        if text.is_empty() && self.pending_images.is_empty() {
            return;
        }
        let expanded = expand_skill_input(&text, &self.context.skills.skills).unwrap_or(text);
        if let Some(index) = self.edit_message_index.take() {
            // Image-only messages still have to pass the daemon's non-empty prompt check.
            let prompt = if expanded.trim().is_empty() && !self.pending_images.is_empty() {
                " ".to_string()
            } else {
                expanded
            };
            let later_turns = self
                .session
                .as_ref()
                .map(|session| {
                    session
                        .messages
                        .iter()
                        .skip(index + 1)
                        .filter(|message| matches!(message, AgentMessage::User(_)))
                        .count()
                })
                .unwrap_or(0);
            if later_turns > 0 {
                self.edit_message_index = Some(index);
                self.pending_rewind = Some(PendingRewind::Edit {
                    message_index: index,
                    prompt,
                });
                return;
            }
            self.apply_edit_rewind(index, prompt);
            return;
        }
        if self.start_agent_run(expanded) {
            self.input.clear();
            self.slash_index = 0;
        }
    }

    pub fn ensure_session(&mut self) -> Option<String> {
        if self.session.is_none() {
            let mut session = Session::new(&self.workspace);
            session.mode = self.config.last_mode;
            // A new session snapshots the current model defaults so later edits in this
            // session stay local to it and later global changes do not affect it.
            session.model_config = self.config.model_config_snapshot();
            session.model = session.model_config.model.clone();
            let id = session.id.clone();
            self.session = Some(session);
            // The unsent new conversation became this session: its draft follows the id.
            if self.draft_key == Self::NEW_CONVERSATION_KEY {
                self.draft_key = id;
            }
        }
        self.session.as_ref().map(|session| session.id.clone())
    }

    /// Starts a run with an already-expanded prompt.
    pub fn start_agent_run(&mut self, prompt_text: String) -> bool {
        let images: Vec<ImageContent> = self
            .pending_images
            .iter()
            .map(|attachment| attachment.content.clone())
            .collect();
        let started = self.start_agent_run_inner(prompt_text, images, None);
        if started {
            self.pending_images.clear();
        }
        started
    }

    fn start_agent_run_inner(
        &mut self,
        prompt_text: String,
        images: Vec<ImageContent>,
        rewind_to: Option<usize>,
    ) -> bool {
        let Some(session_id) = self.ensure_session() else {
            return false;
        };
        if self.compacting.contains(&session_id) {
            self.pending_toast = Some("正在压缩上下文，请稍候".into());
            return false;
        }
        if self.runs.contains_key(&session_id) {
            return false;
        }
        let disabled_mcps = self
            .session
            .as_ref()
            .map(|session| session.disabled_mcps.clone())
            .unwrap_or_default();
        let disabled_skills = self
            .session
            .as_ref()
            .map(|session| session.disabled_skills.clone())
            .unwrap_or_default();
        let model_config = self.active_model_config();
        let mode = self.current_mode();
        self.run_errors.remove(&session_id);
        self.completed_unread.remove(&session_id);
        let Some(service) = &self.service else {
            self.run_errors
                .insert(session_id, "后台服务尚未就绪".into());
            return false;
        };
        self.runs.insert(session_id.clone(), RunUi::default());
        match service.start_run_in_mode(
            &session_id,
            &self.workspace,
            prompt_text,
            images,
            disabled_mcps,
            disabled_skills,
            rewind_to,
            model_config,
            Some(mode),
        ) {
            Ok(()) => {
                // Goal changes follow the daemon's mode-state events.
                if let Some(session) = self.session.as_mut() {
                    session.mode_state.rolled_back = false;
                }
                if let Some(keep) = rewind_to {
                    if let Some(session) = self.session.as_mut() {
                        session.messages.truncate(keep);
                        session.payload_ids.truncate(keep);
                    }
                    self.changes_cache = None;
                    self.rolled_back_paths.clear();
                    self.changes_collapsed_turns.clear();
                }
                true
            }
            Err(err) => {
                self.runs.remove(&session_id);
                self.run_errors.insert(session_id, err);
                false
            }
        }
    }

    fn apply_edit_rewind(&mut self, index: usize, prompt: String) -> bool {
        let images: Vec<ImageContent> = self
            .pending_images
            .iter()
            .map(|attachment| attachment.content.clone())
            .collect();
        if self.start_agent_run_inner(prompt, images, Some(index)) {
            self.input.clear();
            self.pending_input = Some(String::new());
            self.pending_images.clear();
            self.slash_index = 0;
            self.edit_message_index = None;
            true
        } else {
            false
        }
    }

    /// Regenerates the turn at `user_index` in place, dropping its old user prompt and reply.
    pub fn regenerate_from_turn(&mut self, user_index: usize) {
        self.regenerate_from_turn_inner(user_index, false);
    }

    fn regenerate_from_turn_inner(&mut self, user_index: usize, confirmed: bool) {
        if self.active_running() {
            self.pending_toast = Some("当前回复尚未完成，请先停止或等待完成".into());
            return;
        }
        let Some(session) = self.session.as_ref() else {
            return;
        };
        let Some(AgentMessage::User(user)) = session.messages.get(user_index) else {
            return;
        };
        let prompt = display_user_text(&onez_core::session::user_message_text(user));
        let images: Vec<ImageContent> = onez_core::session::user_message_images(user)
            .into_iter()
            .cloned()
            .collect();
        let later_turns = session.messages[user_index + 1..]
            .iter()
            .filter(|message| matches!(message, AgentMessage::User(_)))
            .count();
        if later_turns > 0 && !confirmed {
            self.pending_rewind = Some(PendingRewind::Regenerate {
                user_index,
                prompt,
                images,
                later_turns,
            });
            return;
        }
        if self.start_agent_run_inner(prompt, images, Some(user_index)) {
            self.input.clear();
            self.pending_input = Some(String::new());
            self.slash_index = 0;
            self.edit_message_index = None;
        }
    }

    pub fn confirm_pending_rewind(&mut self) {
        let Some(pending) = self.pending_rewind.take() else {
            return;
        };
        match pending {
            PendingRewind::Regenerate {
                user_index,
                prompt,
                images,
                ..
            } => {
                if self.start_agent_run_inner(prompt, images, Some(user_index)) {
                    self.input.clear();
                    self.pending_input = Some(String::new());
                    self.slash_index = 0;
                    self.edit_message_index = None;
                }
            }
            PendingRewind::Edit {
                message_index,
                prompt,
            } => {
                self.apply_edit_rewind(message_index, prompt);
            }
        }
    }

    pub fn cancel_pending_rewind(&mut self) {
        self.pending_rewind = None;
    }

    /// Appends the composer text to the running session's queue without interrupting output.
    pub fn append_queue(&mut self, _ui: &mut Ui) {
        if self.pending_images.is_empty() && self.execute_command_if_present() {
            return;
        }
        if !self.pending_images.is_empty() {
            self.pending_toast = Some("运行中暂不支持发送图片，请等待当前回复结束".into());
            return;
        }
        let text = self.input.trim().to_string();
        if text.is_empty() {
            return;
        }
        let Some(session_id) = self.active_session_id() else {
            return;
        };
        if !self.runs.contains_key(&session_id) {
            self.send_current(_ui);
            return;
        }
        let Some(service) = &self.service else {
            return;
        };
        let expanded = expand_skill_input(&text, &self.context.skills.skills).unwrap_or(text);
        match service.queue_message(&session_id, expanded.clone()) {
            Ok(()) => {
                self.input.clear();
                self.slash_index = 0;
                // Show the queued message immediately; the matching QueueChanged event from the
                // service carries the same list and will reconcile this optimistic update.
                if let Some(run) = self.runs.get_mut(&session_id) {
                    if !run.queue.contains(&expanded) {
                        run.queue.push(expanded);
                    }
                    run.queue_open = true;
                }
            }
            Err(err) => {
                self.run_errors.insert(session_id, err);
            }
        }
    }

    /// Aborts the current output and immediately sends the composer text.
    pub fn interrupt_and_send(&mut self, ui: &mut Ui) {
        if self.pending_images.is_empty() && self.execute_command_if_present() {
            return;
        }
        if !self.pending_images.is_empty() {
            self.pending_toast = Some("运行中暂不支持发送图片，请等待当前回复结束".into());
            return;
        }
        let text = self.input.trim().to_string();
        if text.is_empty() {
            return;
        }
        let Some(session_id) = self.active_session_id() else {
            return;
        };
        if !self.runs.contains_key(&session_id) {
            self.send_current(ui);
            return;
        }
        let Some(service) = &self.service else {
            return;
        };
        let expanded = expand_skill_input(&text, &self.context.skills.skills).unwrap_or(text);
        match service.interrupt_and_send(&session_id, expanded) {
            Ok(()) => {
                self.input.clear();
                self.slash_index = 0;
                self.run_errors.remove(&session_id);
            }
            Err(err) => {
                self.run_errors.insert(session_id, err);
            }
        }
    }

    pub fn abort_active(&mut self) {
        let Some(session_id) = self.active_session_id() else {
            return;
        };
        if let Some(service) = &self.service {
            let _ = service.abort(&session_id);
        }
    }

    pub fn cancel_queued(&mut self, index: usize) {
        let Some(session_id) = self.active_session_id() else {
            return;
        };
        if let Some(service) = &self.service {
            if let Err(err) = service.cancel_queued(&session_id, index) {
                self.run_errors.insert(session_id, err);
            }
        }
    }

    /// 「追加此消息，不中断模型输出」: injects the queued message into the current turn.
    pub fn steer_queued(&mut self, index: usize) {
        let Some(session_id) = self.active_session_id() else {
            return;
        };
        if let Some(service) = &self.service {
            if let Err(err) = service.steer_queued(&session_id, index) {
                self.pending_toast = Some(err);
            }
        }
    }

    /// 「中断当前输出并发送此消息」: aborts the current turn and sends the queued message.
    pub fn interrupt_queued(&mut self, index: usize) {
        let Some(session_id) = self.active_session_id() else {
            return;
        };
        if let Some(service) = &self.service {
            if let Err(err) = service.interrupt_queued(&session_id, index) {
                self.pending_toast = Some(err);
            }
        }
    }

    /// Opens the inline editor for a queued message (held back from auto-send while editing).
    pub fn begin_queue_edit(&mut self, index: usize, text: String) {
        let Some(session_id) = self.active_session_id() else {
            return;
        };
        let Some(service) = &self.service else {
            return;
        };
        match service.begin_edit_queued(&session_id, index, &text) {
            Ok(()) => {
                if let Some(run) = self.runs.get_mut(&session_id) {
                    run.queue_edit = Some(QueueEdit { index, text });
                }
            }
            Err(err) => self.pending_toast = Some(err),
        }
    }

    /// Saves the inline edit of a queued message in its original position.
    pub fn save_queue_edit(&mut self, index: usize, text: String) {
        let text = text.trim().to_string();
        if text.is_empty() {
            self.pending_toast = Some("队列消息不能为空".into());
            return;
        }
        let Some(session_id) = self.active_session_id() else {
            return;
        };
        let Some(service) = &self.service else {
            return;
        };
        match service.commit_edit_queued(&session_id, index, text) {
            Ok(()) => {
                if let Some(run) = self.runs.get_mut(&session_id) {
                    run.queue_edit = None;
                }
            }
            Err(err) => {
                self.pending_toast = Some(err);
                if let Some(run) = self.runs.get_mut(&session_id) {
                    run.queue_edit = None;
                }
            }
        }
    }

    /// Cancels the inline edit of a queued message.
    pub fn cancel_queue_edit(&mut self) {
        let Some(session_id) = self.active_session_id() else {
            return;
        };
        if let Some(service) = &self.service {
            let _ = service.cancel_edit_queued(&session_id);
        }
        if let Some(run) = self.runs.get_mut(&session_id) {
            run.queue_edit = None;
        }
    }

    /// Loads the user message at `message_index` into the composer for editing.
    pub fn begin_edit_message(&mut self, message_index: usize) {
        if self.active_running() {
            self.pending_toast = Some("当前回复尚未完成，请先停止或等待完成".into());
            return;
        }
        let Some(session) = &self.session else {
            return;
        };
        let Some(AgentMessage::User(user)) = session.messages.get(message_index) else {
            return;
        };
        let text = display_user_text(&onez_core::session::user_message_text(user));
        let images: Vec<ImageContent> = onez_core::session::user_message_images(user)
            .into_iter()
            .cloned()
            .collect();
        self.pending_images = images
            .into_iter()
            .enumerate()
            .map(|(image_index, content)| {
                let ext = onez_core::image::extension_for_mime(&content.mime_type);
                let label = if image_index == 0 {
                    format!("image.{ext}")
                } else {
                    format!("image_{image_index}.{ext}")
                };
                ImageAttachment {
                    content,
                    label,
                    key: util::new_id("pending"),
                }
            })
            .collect();
        self.edit_message_index = Some(message_index);
        self.input = text.clone();
        self.pending_input = Some(text);
        self.focus_composer = true;
        self.slash_index = 0;
    }

    /// Cancels editing and clears the composer.
    pub fn cancel_edit_message(&mut self) {
        self.edit_message_index = None;
        self.pending_images.clear();
        self.input.clear();
        self.pending_input = Some(String::new());
        self.slash_index = 0;
    }

    /// Forks a new branch at the user message at `message_index` and regenerates its reply there.
    pub fn fork_from_message(&mut self, message_index: usize) {
        let Some(source_id) = self.session.as_ref().map(|session| session.id.clone()) else {
            return;
        };
        let result = match &self.service {
            Some(service) => service.fork_session(&source_id, message_index, ForkKind::BeforeUser),
            None => Err("后台服务尚未就绪".into()),
        };
        match result {
            Ok((forked, prompt)) => self.activate_forked_session(forked, prompt),
            Err(err) => self.pending_toast = Some(err),
        }
    }

    /// Forks a new branch from the assistant reply at `message_index`, keeping the conversation
    /// up to and including that reply.
    pub fn fork_from_reply(&mut self, message_index: usize) {
        let Some(source_id) = self.session.as_ref().map(|session| session.id.clone()) else {
            return;
        };
        let result = match &self.service {
            Some(service) => service.fork_session(&source_id, message_index, ForkKind::AtAssistant),
            None => Err("后台服务尚未就绪".into()),
        };
        match result {
            Ok((forked, prompt)) => self.activate_forked_session(forked, prompt),
            Err(err) => self.pending_toast = Some(err),
        }
    }

    fn activate_forked_session(&mut self, forked: Session, prompt: Option<String>) {
        self.refresh_summaries();
        self.expanded_ws
            .insert(self.workspace.to_string_lossy().to_string());
        self.config.last_session = Some(forked.id.clone());
        self.save_config();
        let title = forked.title.clone();
        self.session = Some(forked.clone());
        self.switch_conversation_draft(&forked.id);
        self.page = Page::Task;
        self.pending_scroll_user = None;
        if let Some(prompt) = prompt {
            self.start_agent_run(prompt);
        }
        self.pending_toast = Some(format!("已创建新分支：{title}"));
    }
}
