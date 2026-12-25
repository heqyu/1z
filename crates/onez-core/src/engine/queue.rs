//! FIFO queue of messages waiting to be injected at a drain point.

use std::collections::VecDeque;

use super::message::AgentMessage;
use super::types::QueueMode;

/// A FIFO of `AgentMessage`s waiting to be injected. `Clone` so each drain point keeps its own.
#[derive(Debug, Clone, Default)]
pub struct PendingMessageQueue {
    mode: QueueMode,
    pending: VecDeque<AgentMessage>,
}

impl PendingMessageQueue {
    pub fn new(mode: QueueMode) -> Self {
        Self {
            mode,
            pending: VecDeque::new(),
        }
    }

    pub fn mode(&self) -> QueueMode {
        self.mode
    }

    /// Appends a message to the tail.
    pub fn enqueue(&mut self, message: AgentMessage) {
        self.pending.push_back(message);
    }

    pub fn is_empty(&self) -> bool {
        self.pending.is_empty()
    }

    pub fn len(&self) -> usize {
        self.pending.len()
    }

    /// Drains queued messages per [`QueueMode`]: `All` returns everything in enqueue order,
    /// `OneAtATime` returns only the oldest.
    pub fn try_drain(&mut self) -> Vec<AgentMessage> {
        if self.pending.is_empty() {
            return Vec::new();
        }
        match self.mode {
            QueueMode::All => self.pending.drain(..).collect(),
            QueueMode::OneAtATime => self.pending.pop_front().into_iter().collect(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm::types::UserMessage;

    fn user(text: &str) -> AgentMessage {
        AgentMessage::User(UserMessage::new(text, 0))
    }

    #[test]
    fn drain_all_and_one_at_a_time_modes() {
        let mut all = PendingMessageQueue::new(QueueMode::All);
        all.enqueue(user("a"));
        all.enqueue(user("b"));
        assert_eq!(all.try_drain().len(), 2);
        assert!(all.is_empty());
        assert!(all.try_drain().is_empty());

        let mut one = PendingMessageQueue::new(QueueMode::OneAtATime);
        one.enqueue(user("a"));
        one.enqueue(user("b"));
        assert_eq!(one.try_drain().len(), 1);
        assert_eq!(one.len(), 1);
        assert_eq!(one.mode(), QueueMode::OneAtATime);
        assert_eq!(one.try_drain().len(), 1);
        assert!(one.is_empty());
    }
}
