//! Pending steering messages and abort control for one active run.

use super::{AgentService, UiEvent};
use crate::engine::AgentMessage;
use crate::llm::types::{UserContent, UserMessage};
use std::collections::VecDeque;

#[derive(Debug, Default)]
pub(super) struct QueueState {
    /// Steered user messages accepted while the run is active that have not yet been confirmed
    /// in a settled turn's transcript. Held so messages arriving before the `Agent` is created
    /// or right after `agent_loop` finishes draining are still forwarded and never lost.
    pending_steers: VecDeque<AgentMessage>,
    aborted: bool,
    finished: bool,
}

impl QueueState {
    fn push_steer(&mut self, message: AgentMessage) -> Result<(), String> {
        if self.aborted {
            return Err("当前运行正在停止".into());
        }
        if self.finished {
            return Err("当前运行正在结束".into());
        }
        self.pending_steers.push_back(message);
        Ok(())
    }

    pub(super) fn pending_steers(&self) -> Vec<AgentMessage> {
        self.pending_steers.iter().cloned().collect()
    }

    /// Removes steering messages that were already consumed by `agent_loop` and appear in `tail`.
    pub(super) fn reconcile_settled(&mut self, tail: &[AgentMessage]) {
        for message in tail {
            if matches!(message, AgentMessage::User(_)) {
                if let Some(pos) = self.pending_steers.iter().position(|m| m == message) {
                    self.pending_steers.remove(pos);
                }
            }
        }
    }

    /// Pops the next steering message that arrived after `agent_loop` finished draining and before
    /// the runner cleared the active `Agent` handle.
    pub(super) fn pop_unconsumed_steer(&mut self) -> Option<AgentMessage> {
        self.pending_steers.pop_front()
    }

    fn request_abort(&mut self) {
        self.pending_steers.clear();
        self.aborted = true;
    }

    pub(super) fn is_aborted(&self) -> bool {
        self.aborted
    }

    /// Marks the run finished so late steering calls cannot enqueue after the loop exits.
    pub(super) fn finish(&mut self) {
        self.finished = true;
        self.pending_steers.clear();
    }
}

impl AgentService {
    /// Injects a user message into the running session via `Agent::steer`, so the engine delivers
    /// it before the next model call without interrupting the current output or tool batch.
    pub fn steer_message(&self, session_id: &str, text: String) -> Result<(), String> {
        if text.trim().is_empty() {
            return Err("消息不能为空".into());
        }
        let handle = self.handle(session_id)?;
        // Steering messages are wrapped like user turns, marked as `steer` so the model can tell
        // a follow-up sent mid-run from the user's original message.
        let message = AgentMessage::User(UserMessage::new(
            UserContent::Text(crate::prompt::wrap_user_query(&text, true)),
            crate::util::now_ms(),
        ));
        {
            // Lock `state` before `agent` everywhere so the runner's agent-publish and
            // agent-clear transitions never miss or duplicate a steering message.
            let mut state = handle
                .state
                .lock()
                .map_err(|_| "运行状态已损坏".to_string())?;
            state.push_steer(message.clone())?;
            if let Ok(agent_guard) = handle.agent.lock() {
                if let Some(agent) = agent_guard.as_ref() {
                    agent.steer(message.clone());
                }
            }
        }
        (self.notify)(UiEvent::Steered {
            session_id: session_id.to_string(),
            message,
        });
        Ok(())
    }

    /// Answers a pending `AskUserQuestion` batch for `session_id`.
    pub fn answer_question(
        &self,
        session_id: &str,
        question_id: &str,
        answers: Vec<crate::ask_user::QuestionAnswer>,
    ) -> Result<(), String> {
        self.questions.answer(session_id, question_id, answers)
    }

    /// Skips a pending `AskUserQuestion` batch so the model decides on its own.
    pub fn skip_question(&self, session_id: &str, question_id: &str) -> Result<(), String> {
        self.questions.skip(session_id, question_id)
    }

    /// Stops the active run and discards any pending steering messages.
    pub fn abort(&self, session_id: &str) -> Result<(), String> {
        // Wake a question waiter immediately in addition to cancelling the agent token.
        self.questions.cancel_session(session_id);
        let handle = self.handle(session_id)?;
        let agent = {
            let mut state = handle
                .state
                .lock()
                .map_err(|_| "运行状态已损坏".to_string())?;
            state.request_abort();
            handle
                .agent
                .lock()
                .ok()
                .and_then(|slot| slot.as_ref().cloned())
        };
        if let Some(agent) = agent {
            agent.abort();
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn user_msg(text: &str, ts: i64) -> AgentMessage {
        AgentMessage::User(UserMessage::new(UserContent::Text(text.into()), ts))
    }

    #[test]
    fn reconcile_settled_removes_only_consumed_messages() {
        let mut state = QueueState::default();
        let m1 = user_msg("first", 1);
        let m2 = user_msg("second", 2);
        let m3 = user_msg("second", 2);
        state.push_steer(m1.clone()).unwrap();
        state.push_steer(m2.clone()).unwrap();
        state.push_steer(m3.clone()).unwrap();

        // Only m1 and one copy of m2 entered the settled transcript.
        state.reconcile_settled(&[m1, m2]);

        assert_eq!(state.pending_steers(), vec![m3.clone()]);
        assert_eq!(state.pop_unconsumed_steer(), Some(m3));
        assert!(state.pop_unconsumed_steer().is_none());
    }

    #[test]
    fn abort_and_finish_reject_further_steers_and_clear_pending() {
        let mut state = QueueState::default();
        state.push_steer(user_msg("a", 1)).unwrap();
        state.request_abort();
        assert!(state.is_aborted());
        assert!(state.pending_steers().is_empty());
        assert!(state.push_steer(user_msg("b", 2)).is_err());

        let mut finished = QueueState::default();
        finished.push_steer(user_msg("a", 1)).unwrap();
        finished.finish();
        assert!(finished.pending_steers().is_empty());
        assert!(finished.push_steer(user_msg("b", 2)).is_err());
    }
}
