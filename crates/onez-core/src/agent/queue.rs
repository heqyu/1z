//! Pending messages, edit holds and interruption commands for one run.

use super::{AgentService, UiEvent};
use rpi_agent::message::AgentMessage;
use rpi_ai::types::{UserContent, UserMessage};
use std::collections::VecDeque;

#[derive(Debug)]
enum PendingInterrupt {
    Replace(String),
    FromQueue(String),
}

/// The runner publishes a clear only if applying the interrupt discarded additional messages.
#[derive(Debug)]
pub(super) struct Interrupt {
    pub(super) text: String,
    pub(super) cleared_queue: bool,
}

#[derive(Debug, Default)]
pub(super) struct QueueState {
    queue: VecDeque<String>,
    /// The edited message is held back until the user saves or cancels.
    editing: Option<usize>,
    interrupt: Option<PendingInterrupt>,
    aborted: bool,
}

impl QueueState {
    fn texts(&self) -> Vec<String> {
        self.queue.iter().cloned().collect()
    }

    fn snapshot(&self) -> (Vec<String>, Option<usize>) {
        (self.texts(), self.editing)
    }

    fn push(&mut self, text: String) -> (Vec<String>, Option<usize>) {
        self.queue.push_back(text);
        self.snapshot()
    }

    fn move_to_front(&mut self, index: usize) -> Option<(Vec<String>, Option<usize>)> {
        let text = self.queue.remove(index)?;
        self.queue.push_front(text);
        self.editing = match self.editing {
            Some(editing) if editing == index => Some(0),
            Some(editing) if editing < index => Some(editing + 1),
            other => other,
        };
        Some(self.snapshot())
    }

    /// All removals must also move or release the edit hold.
    fn remove(&mut self, index: usize) -> Option<String> {
        let text = self.queue.remove(index)?;
        match self.editing {
            Some(editing) if editing == index => self.editing = None,
            Some(editing) if editing > index => self.editing = Some(editing - 1),
            _ => {}
        }
        Some(text)
    }

    fn cancel(&mut self, index: usize) -> Option<(Vec<String>, Option<usize>)> {
        self.remove(index)?;
        Some(self.snapshot())
    }

    fn take(&mut self, index: usize) -> Option<(String, Vec<String>, Option<usize>)> {
        let text = self.remove(index)?;
        Some((text, self.texts(), self.editing))
    }

    fn clear_pending(&mut self) -> bool {
        let had_queue = !self.queue.is_empty();
        self.queue.clear();
        self.editing = None;
        had_queue
    }

    fn request_replace(&mut self, text: String) {
        self.clear_pending();
        self.interrupt = Some(PendingInterrupt::Replace(text));
    }

    fn interrupt_queued(&mut self, index: usize) -> Option<(Vec<String>, Option<usize>)> {
        let text = self.remove(index)?;
        self.interrupt = Some(PendingInterrupt::FromQueue(text));
        Some(self.snapshot())
    }

    /// A replacement also drops messages queued while the previous turn was stopping.
    /// Selecting a queued message instead leaves all other messages and edit holds intact.
    pub(super) fn take_interrupt(&mut self) -> Option<Interrupt> {
        Some(match self.interrupt.take()? {
            PendingInterrupt::Replace(text) => Interrupt {
                text,
                cleared_queue: self.clear_pending(),
            },
            PendingInterrupt::FromQueue(text) => Interrupt {
                text,
                cleared_queue: false,
            },
        })
    }

    pub(super) fn pop_next(&mut self) -> Option<(String, Vec<String>, Option<usize>)> {
        if self.holding_front_for_edit() {
            return None;
        }
        self.take(0)
    }

    pub(super) fn holding_front_for_edit(&self) -> bool {
        self.editing == Some(0) && !self.queue.is_empty()
    }

    fn begin_edit(&mut self, index: usize, expected: &str) -> bool {
        if self.queue.get(index).map(String::as_str) == Some(expected) {
            self.editing = Some(index);
            true
        } else {
            false
        }
    }

    fn commit_edit(&mut self, index: usize, text: String) -> Option<(Vec<String>, Option<usize>)> {
        *self.queue.get_mut(index)? = text;
        if self.editing == Some(index) {
            self.editing = None;
        }
        Some(self.snapshot())
    }

    fn cancel_edit(&mut self) {
        self.editing = None;
    }

    fn request_abort(&mut self) {
        self.clear_pending();
        self.interrupt = None;
        self.aborted = true;
    }

    pub(super) fn is_aborted(&self) -> bool {
        self.aborted
    }

    /// Reset after a stopped or failed turn. Returns whether subscribers need a queue update.
    pub(super) fn finish(&mut self) -> bool {
        self.aborted = false;
        self.clear_pending()
    }
}

impl AgentService {
    /// Appends a message to the running session's queue without interrupting the current turn.
    pub fn queue_message(&self, session_id: &str, text: String) -> Result<(), String> {
        let handle = self.handle(session_id)?;
        let (queue, editing) = {
            let mut state = handle
                .state
                .lock()
                .map_err(|_| "运行状态已损坏".to_string())?;
            state.push(text)
        };
        (self.notify)(UiEvent::QueueChanged {
            session_id: session_id.to_string(),
            queue,
            editing,
        });
        Ok(())
    }

    /// Removes one queued message.
    pub fn cancel_queued(&self, session_id: &str, index: usize) -> Result<(), String> {
        let handle = self.handle(session_id)?;
        let snapshot = {
            let mut state = handle
                .state
                .lock()
                .map_err(|_| "运行状态已损坏".to_string())?;
            state.cancel(index)
        };
        if let Some((queue, editing)) = snapshot {
            (self.notify)(UiEvent::QueueChanged {
                session_id: session_id.to_string(),
                queue,
                editing,
            });
        }
        Ok(())
    }

    /// Appends one queued message to the current turn as steering ("追加此消息，不中断模型输出").
    ///
    /// The message is removed from the queue and injected into the running agent so it becomes a
    /// supplement to the current turn. When no turn is currently prompting, it moves to the front
    /// of the queue and is sent as the next turn instead.
    pub fn steer_queued(&self, session_id: &str, index: usize) -> Result<(), String> {
        let handle = self.handle(session_id)?;
        let agent = handle.agent.lock().ok().and_then(|guard| guard.clone());
        let Some(agent) = agent else {
            let (queue, editing) = {
                let mut state = handle
                    .state
                    .lock()
                    .map_err(|_| "运行状态已损坏".to_string())?;
                state
                    .move_to_front(index)
                    .ok_or_else(|| "队列中没有这条消息".to_string())?
            };
            (self.notify)(UiEvent::QueueChanged {
                session_id: session_id.to_string(),
                queue,
                editing,
            });
            return Ok(());
        };
        let (text, queue, editing) = {
            let mut state = handle
                .state
                .lock()
                .map_err(|_| "运行状态已损坏".to_string())?;
            state
                .take(index)
                .ok_or_else(|| "队列中没有这条消息".to_string())?
        };
        (self.notify)(UiEvent::QueueChanged {
            session_id: session_id.to_string(),
            queue,
            editing,
        });
        let message = AgentMessage::User(UserMessage::new(
            UserContent::Text(text),
            crate::util::now_ms(),
        ));
        (self.notify)(UiEvent::Steered {
            session_id: session_id.to_string(),
            message: message.clone(),
        });
        agent.steer(message);
        Ok(())
    }

    /// Aborts the current turn and immediately sends the queued message at `index` instead,
    /// keeping the remaining queued messages.
    pub fn interrupt_queued(&self, session_id: &str, index: usize) -> Result<(), String> {
        let handle = self.handle(session_id)?;
        let (queue, editing) = {
            let mut state = handle
                .state
                .lock()
                .map_err(|_| "运行状态已损坏".to_string())?;
            state
                .interrupt_queued(index)
                .ok_or_else(|| "队列中没有这条消息".to_string())?
        };
        (self.notify)(UiEvent::QueueChanged {
            session_id: session_id.to_string(),
            queue,
            editing,
        });
        if let Some(agent) = handle.agent.lock().ok().and_then(|guard| guard.clone()) {
            agent.abort();
        }
        Ok(())
    }

    /// Marks one queued message as being edited; it is held back from auto-send until the edit is
    /// committed or cancelled.
    pub fn begin_edit_queued(
        &self,
        session_id: &str,
        index: usize,
        expected: &str,
    ) -> Result<(), String> {
        let handle = self.handle(session_id)?;
        let mut state = handle
            .state
            .lock()
            .map_err(|_| "运行状态已损坏".to_string())?;
        if state.begin_edit(index, expected) {
            Ok(())
        } else {
            Err("队列中的这条消息已变化".into())
        }
    }

    /// Saves the edited text of a queued message in its original position and resumes auto-send.
    pub fn commit_edit_queued(
        &self,
        session_id: &str,
        index: usize,
        text: String,
    ) -> Result<(), String> {
        if text.trim().is_empty() {
            return Err("队列消息不能为空".into());
        }
        let handle = self.handle(session_id)?;
        let (queue, editing) = {
            let mut state = handle
                .state
                .lock()
                .map_err(|_| "运行状态已损坏".to_string())?;
            state
                .commit_edit(index, text)
                .ok_or_else(|| "队列中没有这条消息".to_string())?
        };
        (self.notify)(UiEvent::QueueChanged {
            session_id: session_id.to_string(),
            queue,
            editing,
        });
        Ok(())
    }

    /// Ends inline editing without changing the queued message.
    pub fn cancel_edit_queued(&self, session_id: &str) -> Result<(), String> {
        let handle = self.handle(session_id)?;
        let mut state = handle
            .state
            .lock()
            .map_err(|_| "运行状态已损坏".to_string())?;
        state.cancel_edit();
        Ok(())
    }

    /// Aborts the current turn and immediately sends `text` instead.
    pub fn interrupt_and_send(&self, session_id: &str, text: String) -> Result<(), String> {
        let handle = self.handle(session_id)?;
        {
            let mut state = handle
                .state
                .lock()
                .map_err(|_| "运行状态已损坏".to_string())?;
            state.request_replace(text);
        }
        (self.notify)(UiEvent::QueueChanged {
            session_id: session_id.to_string(),
            queue: Vec::new(),
            editing: None,
        });
        if let Some(agent) = handle.agent.lock().ok().and_then(|guard| guard.clone()) {
            agent.abort();
        }
        Ok(())
    }

    /// Stops the run: aborts the current turn and discards queued messages.
    pub fn abort(&self, session_id: &str) -> Result<(), String> {
        let handle = self.handle(session_id)?;
        {
            let mut state = handle
                .state
                .lock()
                .map_err(|_| "运行状态已损坏".to_string())?;
            state.request_abort();
        }
        (self.notify)(UiEvent::QueueChanged {
            session_id: session_id.to_string(),
            queue: Vec::new(),
            editing: None,
        });
        if let Some(agent) = handle.agent.lock().ok().and_then(|guard| guard.clone()) {
            agent.abort();
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::QueueState;

    #[test]
    fn queue_state_append_cancel_and_replace() {
        let mut state = QueueState::default();
        assert_eq!(state.push("one".into()).0, vec!["one"]);
        assert_eq!(state.push("two".into()).0, vec!["one", "two"]);
        assert_eq!(state.cancel(0), Some((vec!["two".to_string()], None)));
        assert_eq!(state.cancel(5), None);
        assert!(state.take_interrupt().is_none());
        state.request_replace("now".into());
        assert_eq!(state.texts(), Vec::<String>::new());
        let next = state.take_interrupt().unwrap();
        assert_eq!(next.text, "now");
        assert!(!next.cleared_queue);
        assert_eq!(state.push("three".into()).0, vec!["three"]);
        let (next, rest, editing) = state.pop_next().unwrap();
        assert_eq!(editing, None);
        assert_eq!(next, "three");
        assert!(rest.is_empty());
        assert!(state.pop_next().is_none());
        state.push("four".into());
        state.request_abort();
        assert!(state.is_aborted());
        assert!(state.texts().is_empty());
    }

    #[test]
    fn queue_state_keeps_edits_and_interrupts_in_order() {
        let mut state = QueueState::default();
        state.push("one".into());
        state.push("two".into());
        state.push("three".into());

        // Editing the front message holds it back from auto-send until committed.
        assert!(state.begin_edit(0, "one"));
        assert!(!state.begin_edit(0, "stale"));
        assert!(state.pop_next().is_none());
        assert!(state.holding_front_for_edit());
        let (queue, editing) = state.commit_edit(0, "ONE".into()).unwrap();
        assert_eq!(queue, vec!["ONE", "two", "three"]);
        assert_eq!(editing, None);
        assert!(!state.holding_front_for_edit());

        // Editing a later message survives removals before it.
        assert!(state.begin_edit(1, "two"));
        let (removed, queue, editing) = state.take(0).unwrap();
        assert_eq!(removed, "ONE");
        assert_eq!(queue, vec!["two", "three"]);
        assert_eq!(editing, Some(0));

        // Interrupting with a queued message keeps the remaining queue.
        state.push("four".into());
        let (queue, editing) = state.interrupt_queued(0).unwrap();
        assert_eq!(queue, vec!["three", "four"]);
        assert_eq!(editing, None);
        let replacement = state.take_interrupt().unwrap();
        assert_eq!(replacement.text, "two");
        assert!(!replacement.cleared_queue);
        assert_eq!(state.texts(), vec!["three", "four"]);

        // Steering without an active agent moves the item to the front.
        let (queue, _) = state.move_to_front(1).unwrap();
        assert_eq!(queue, vec!["four", "three"]);
        state.cancel_edit();
        assert!(state.editing.is_none());
    }

    #[test]
    fn replacement_drops_late_messages_and_releases_the_edit_hold() {
        let mut state = QueueState::default();
        state.request_replace("replace".into());
        state.push("late".into());
        assert!(state.begin_edit(0, "late"));
        let interrupt = state.take_interrupt().unwrap();
        assert_eq!(interrupt.text, "replace");
        assert!(interrupt.cleared_queue);
        assert_eq!(state.snapshot(), (vec![], None));
        assert!(state.take_interrupt().is_none());
    }

    #[test]
    fn queued_interrupt_preserves_late_messages_and_edit_position() {
        let mut state = QueueState::default();
        state.push("next".into());
        state.push("draft".into());
        assert!(state.begin_edit(1, "draft"));
        state.interrupt_queued(0).unwrap();
        state.push("late".into());
        let interrupt = state.take_interrupt().unwrap();
        assert_eq!(interrupt.text, "next");
        assert!(!interrupt.cleared_queue);
        assert!(state.pop_next().is_none());
        assert_eq!(
            state.snapshot(),
            (vec!["draft".into(), "late".into()], Some(0))
        );
    }
}
