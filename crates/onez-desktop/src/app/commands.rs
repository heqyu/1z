//! Slash completion, session goals, compaction and quick prompts.

use super::{OnezApp, Page, SlashEntry};
use onez_core::commands::BuiltinCommand;
use onez_core::skills::Skill;

impl OnezApp {
    /// Built-in commands and skills matching the leading `/query`, commands first and recently
    /// used skills before the rest.
    pub fn slash_matches(&self) -> Vec<SlashEntry> {
        let Some(query) = self.slash_query() else {
            return Vec::new();
        };
        let mut entries: Vec<SlashEntry> = onez_core::commands::matching_commands(&query)
            .into_iter()
            .map(|spec| SlashEntry::Command(spec.command))
            .collect();
        let mut matched: Vec<Skill> = self
            .context
            .skills
            .skills
            .iter()
            .filter(|skill| query.is_empty() || skill.name.to_lowercase().contains(&query))
            .filter(|skill| onez_core::commands::find_command(&skill.name).is_none())
            .cloned()
            .collect();
        let mut ordered = Vec::with_capacity(matched.len());
        for name in &self.config.recent_skills {
            if let Some(index) = matched.iter().position(|skill| &skill.name == name) {
                ordered.push(matched.remove(index));
            }
        }
        ordered.extend(matched);
        entries.extend(ordered.into_iter().map(SlashEntry::Skill));
        entries
    }

    /// Lowercased `/query` prefix while the composer is in slash-completion mode.
    pub fn slash_query(&self) -> Option<String> {
        let trimmed = self.input.trim_start();
        let rest = trimmed.strip_prefix('/')?;
        if rest.chars().any(char::is_whitespace) {
            return None;
        }
        Some(rest.to_lowercase())
    }

    /// The skill invoked by the composer's leading `/name args`, if any.
    pub fn active_skill_hint(&self) -> Option<Skill> {
        let trimmed = self.input.trim_start();
        let rest = trimmed.strip_prefix('/')?;
        let index = rest.find(char::is_whitespace)?;
        let name = &rest[..index];
        if onez_core::commands::find_command(name).is_some() {
            return None;
        }
        self.context.skills.find(name).cloned()
    }

    /// The built-in command invoked by the composer's leading `/name args`, if any.
    pub fn active_command(&self) -> Option<BuiltinCommand> {
        let trimmed = self.input.trim_start();
        let rest = trimmed.strip_prefix('/')?;
        let index = rest.find(char::is_whitespace)?;
        onez_core::commands::find_command(&rest[..index])
    }

    pub fn apply_slash(&mut self, entry: &SlashEntry) {
        match entry {
            SlashEntry::Command(command) => {
                self.pending_input = Some(command.insert_text());
            }
            SlashEntry::Skill(skill) => {
                self.pending_input = Some(format!("/{} ", skill.name));
                self.config.record_recent_skill(&skill.name);
                self.save_config();
            }
        }
        self.focus_composer = true;
        self.slash_index = 0;
        self.slash_expanded = false;
    }

    /// Executes a leading built-in slash command in the composer, if present. Returns true when
    /// the input was a command so callers do not send it to the model.
    pub fn execute_command_if_present(&mut self) -> bool {
        let text = self.input.trim().to_string();
        let Some((command, args)) = onez_core::commands::parse_command(&text) else {
            return false;
        };
        match command {
            BuiltinCommand::Goal => self.command_goal(args),
            BuiltinCommand::Compact => self.command_compact(args),
        }
        self.input.clear();
        self.slash_index = 0;
        self.slash_expanded = false;
        true
    }

    fn command_goal(&mut self, args: &str) {
        let args = args.trim();
        if args.is_empty() {
            let goal = self
                .session
                .as_ref()
                .and_then(|session| session.goal.as_deref());
            self.pending_toast = Some(match goal {
                Some(goal) => format!("当前会话目标：{goal}"),
                None => "当前会话还没有目标。使用 /goal <目标> 设置，或 /goal clear 清除。".into(),
            });
            return;
        }
        if args.eq_ignore_ascii_case("clear")
            || args.eq_ignore_ascii_case("off")
            || args == "清除"
            || args == "取消"
        {
            if self.set_session_goal(None) {
                self.pending_toast = Some("已清除会话目标".into());
            }
            return;
        }
        if self.set_session_goal(Some(args.to_string())) {
            self.pending_toast =
                Some("已设置会话目标，将在下一轮生效并在回复完成后自动清除".into());
        }
    }

    /// Persists the session goal (or clears it) through the daemon and updates local state.
    pub fn set_session_goal(&mut self, goal: Option<String>) -> bool {
        let Some(session_id) = self.ensure_session() else {
            return false;
        };
        let result = self.service.as_ref().map(|service| {
            service.set_session_goal_in_mode(
                &session_id,
                &self.workspace,
                goal,
                Some(self.current_mode()),
            )
        });
        match result {
            Some(Ok(updated)) => {
                if let Some(session) = self.session.as_mut() {
                    if session.id == updated.id {
                        session.goal = updated.goal.clone();
                        session.updated_at = updated.updated_at;
                    }
                }
                self.refresh_summaries();
                true
            }
            Some(Err(err)) => {
                self.pending_toast = Some(format!("无法保存会话目标：{err}"));
                false
            }
            None => {
                self.pending_toast = Some("后台服务尚未就绪".into());
                false
            }
        }
    }

    /// Clears the current session goal from the goal banner.
    pub fn clear_goal(&mut self) {
        if self.set_session_goal(None) {
            self.pending_toast = Some("已清除会话目标".into());
        }
    }

    fn command_compact(&mut self, args: &str) {
        let Some(session) = self.session.as_ref() else {
            self.pending_toast = Some("当前会话没有可压缩的对话内容".into());
            return;
        };
        let session_id = session.id.clone();
        if self.runs.contains_key(&session_id) {
            self.pending_toast = Some("请等待当前任务结束后再压缩上下文".into());
            return;
        }
        if self.compacting.contains(&session_id) {
            self.pending_toast = Some("正在压缩上下文，请稍候".into());
            return;
        }
        if !onez_core::compact::has_compactable_content(&session.messages) {
            self.pending_toast = Some("当前会话没有可压缩的对话内容".into());
            return;
        }
        let Some(service) = self.service.as_ref() else {
            self.pending_toast = Some("后台服务尚未就绪".into());
            return;
        };
        let instructions = if args.trim().is_empty() {
            None
        } else {
            Some(args.trim().to_string())
        };
        match service.compact_session(&session_id, instructions, false) {
            Ok(()) => {
                self.compacting.insert(session_id);
            }
            Err(err) => self.pending_toast = Some(format!("无法压缩上下文：{err}")),
        }
    }

    /// Starts automatic compaction when the idle active session's estimated context usage has
    /// reached the auto-compaction threshold. Runs after a turn finishes and when switching the
    /// model or context budget makes the active conversation exceed the threshold.
    pub fn maybe_auto_compact(&mut self) {
        if self.active_running() {
            return;
        }
        let Some(session) = self.session.as_ref() else {
            return;
        };
        let session_id = session.id.clone();
        if self.compacting.contains(&session_id) {
            return;
        }
        if !onez_core::compact::has_compactable_content(&session.messages) {
            return;
        }
        let (used, window) = self.context_usage();
        if !onez_core::compact::should_auto_compact(used, window) {
            return;
        }
        let replay_thinking = self
            .selected_model_info()
            .is_some_and(|model| model.replay_thinking);
        if !onez_core::compact::has_compactable_content_for(
            &session.messages,
            window,
            self.context_overhead_tokens(),
            replay_thinking,
        ) {
            return;
        }
        let Some(service) = self.service.as_ref() else {
            return;
        };
        match service.compact_session(&session_id, None, true) {
            Ok(()) => {
                self.compacting.insert(session_id.clone());
                self.auto_compacting.insert(session_id);
            }
            Err(err) => {
                self.pending_toast = Some(format!("无法自动压缩上下文：{err}"));
            }
        }
    }

    pub fn apply_quick_prompt(&mut self, prompt: &str) {
        self.pending_input = Some(prompt.to_string());
        self.focus_composer = true;
        self.page = Page::Task;
    }
}
