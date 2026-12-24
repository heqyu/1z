//! Serialize changes to the same session across RPC workers and the event coordinator.
//! A job owns its slot until its terminal event is processed, even if AgentService has
//! already dropped the handle. Never wait for the model or a second event inside a slot.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use super::protocol::{Request, Response};
use crate::agent::UiEvent;

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Activity {
    #[default]
    Idle,
    Running,
    Compacting,
    DeletingRun,
    DeletingCompaction,
}

#[derive(Default)]
pub(super) struct Sessions {
    slots: Mutex<HashMap<String, Arc<Mutex<Activity>>>>,
}

impl Sessions {
    /// The directory lock is never held while acquiring a slot, doing I/O or notifying
    /// subscribers. A waiting caller owns a strong reference, so it cannot lose its slot.
    fn with<T>(&self, id: &str, work: impl FnOnce(&mut Activity) -> T) -> T {
        let slot = {
            let mut slots = self.slots.lock().unwrap_or_else(|e| e.into_inner());
            slots.get(id).cloned().unwrap_or_else(|| {
                let slot = Arc::new(Mutex::new(Activity::Idle));
                slots.insert(id.to_owned(), slot.clone());
                slot
            })
        };
        let mut activity = slot.lock().unwrap_or_else(|e| e.into_inner());
        let result = work(&mut activity);
        if *activity == Activity::Idle {
            let mut slots = self.slots.lock().unwrap_or_else(|e| e.into_inner());
            if Arc::strong_count(&slot) == 2 {
                slots.remove(id);
            }
        }
        result
    }

    pub(super) fn request(
        &self,
        request: Request,
        execute: impl FnOnce(Request) -> Result<Response, String>,
    ) -> Result<Response, String> {
        use Activity::*;
        let id = match &request {
            Request::StartRun { session_id, .. }
            | Request::SteerMessage { session_id, .. }
            | Request::Abort { session_id }
            | Request::AnswerQuestion { session_id, .. }
            | Request::SkipQuestion { session_id, .. }
            | Request::SetSessionMcp { session_id, .. }
            | Request::SetSessionSkills { session_id, .. }
            | Request::SetSessionModelConfig { session_id, .. }
            | Request::SetSessionTags { session_id, .. }
            | Request::SetSessionGoal { session_id, .. }
            | Request::SetSessionMode { session_id, .. }
            | Request::RenameSession { session_id, .. }
            | Request::DeleteSession { session_id }
            | Request::RollbackCheckpoint { session_id }
            | Request::CompactSession { session_id, .. } => session_id.clone(),
            Request::Ping
            | Request::Shutdown
            | Request::ListSessions
            | Request::LoadSession { .. }
            | Request::ForkSession { .. }
            | Request::UpdateConfig { .. } => return execute(request),
        };
        self.with(&id, |activity| {
            // Validate before any rewind, metadata write or snapshot replacement.
            let next = match (*activity, &request) {
                (Running, Request::DeleteSession { .. }) => DeletingRun,
                (Compacting, Request::DeleteSession { .. }) => DeletingCompaction,
                (DeletingRun | DeletingCompaction, Request::DeleteSession { .. }) => {
                    return Ok(Response::Ok)
                }
                (DeletingRun | DeletingCompaction, _) => {
                    return Err("会话已删除，正在结束后台任务".into())
                }
                (Idle, Request::StartRun { .. }) => Running,
                (Idle, Request::CompactSession { .. }) => Compacting,
                (
                    Running,
                    Request::StartRun { .. }
                    | Request::CompactSession { .. }
                    | Request::SetSessionMode { .. }
                    | Request::RollbackCheckpoint { .. },
                ) => {
                    return Err("该会话正在运行中，请先停止任务".into());
                }
                (
                    Idle | Compacting,
                    Request::AnswerQuestion { .. } | Request::SkipQuestion { .. },
                ) => {
                    return Err("当前会话没有正在等待回答的问题".into());
                }
                (
                    Compacting,
                    Request::StartRun { .. }
                    | Request::CompactSession { .. }
                    | Request::RollbackCheckpoint { .. }
                    | Request::SetSessionMode { .. },
                ) => {
                    return Err("正在压缩上下文，请稍候".into());
                }
                _ => *activity,
            };
            let response = execute(request)?;
            *activity = next;
            Ok(response)
        })
    }

    /// A deleted job still owes subscribers a terminal event. Its transcript must never be
    /// written back or published. In-run automatic compaction does not finish the run.
    pub(super) fn event(&self, event: &UiEvent, apply: impl FnOnce(&UiEvent, bool)) {
        use Activity::*;
        let id = match event {
            UiEvent::TurnStarted { session_id, .. }
            | UiEvent::Agent { session_id, .. }
            | UiEvent::TurnSettled { session_id, .. }
            | UiEvent::RunFinished { session_id, .. }
            | UiEvent::RunFailed { session_id, .. }
            | UiEvent::SessionTitleUpdated { session_id, .. }
            | UiEvent::SessionGoalCleared { session_id, .. }
            | UiEvent::ModeStateChanged { session_id, .. }
            | UiEvent::TodosUpdated { session_id, .. }
            | UiEvent::QuestionRequested { session_id, .. }
            | UiEvent::QuestionResolved { session_id, .. }
            | UiEvent::Steered { session_id, .. }
            | UiEvent::TraceUpdated { session_id, .. }
            | UiEvent::CompactionStarted { session_id, .. }
            | UiEvent::Compacted { session_id, .. } => session_id,
            UiEvent::MemoryChanged => return apply(event, false),
        };
        self.with(id, |activity| {
            let terminal = matches!(
                (*activity, event),
                (
                    Running | DeletingRun,
                    UiEvent::RunFinished { .. } | UiEvent::RunFailed { .. }
                ) | (Compacting | DeletingCompaction, UiEvent::Compacted { .. })
            );
            match *activity {
                DeletingRun | DeletingCompaction if !terminal => return,
                DeletingRun | DeletingCompaction => apply(event, true),
                Idle if !matches!(event, UiEvent::SessionTitleUpdated { .. }) => return,
                Compacting
                    if !matches!(
                        event,
                        UiEvent::CompactionStarted { .. }
                            | UiEvent::Compacted { .. }
                            | UiEvent::SessionTitleUpdated { .. }
                    ) =>
                {
                    return
                }
                _ => apply(event, false),
            }
            if terminal {
                *activity = Idle;
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn compact(id: &str) -> Request {
        Request::CompactSession {
            session_id: id.to_owned(),
            instructions: None,
            auto: true,
        }
    }

    fn compacted(id: &str) -> UiEvent {
        UiEvent::Compacted {
            session_id: id.to_owned(),
            messages: Some(Vec::new()),
            before_tokens: 100,
            after_tokens: 20,
            updated_at: 0,
            error: None,
            auto: true,
        }
    }

    #[test]
    fn compaction_is_exclusive_until_its_terminal_event_even_after_delete() {
        let sessions = Sessions::default();
        assert!(sessions
            .request(compact("a"), |_| Err("failed".into()))
            .is_err());
        assert!(sessions.slots.lock().unwrap().is_empty());
        sessions
            .request(compact("a"), |_| Ok(Response::Ok))
            .unwrap();
        assert!(sessions
            .request(compact("a"), |_| panic!("second job started"))
            .is_err());
        sessions
            .request(compact("b"), |_| Ok(Response::Ok))
            .unwrap();
        sessions
            .request(
                Request::DeleteSession {
                    session_id: "a".into(),
                },
                |_| Ok(Response::Ok),
            )
            .unwrap();
        assert!(sessions
            .request(compact("a"), |_| panic!("reused a deleted slot"))
            .is_err());
        let mut finished = Vec::new();
        for id in ["a", "b"] {
            sessions.event(&compacted(id), |_, deleted| finished.push((id, deleted)));
        }
        assert_eq!(finished, [("a", true), ("b", false)]);
        assert!(sessions.slots.lock().unwrap().is_empty());
    }

    #[test]
    fn answer_question_requires_running_slot_and_never_revives_deleted() {
        use crate::ask_user::QuestionAnswer;
        let sessions = Sessions::default();
        let answer = || Request::AnswerQuestion {
            session_id: "q-slot".into(),
            question_id: "q1".into(),
            answers: vec![QuestionAnswer::default()],
        };
        assert!(sessions.request(answer(), |_| Ok(Response::Ok)).is_err());
        assert!(sessions.slots.lock().unwrap().is_empty());

        sessions
            .request(
                Request::StartRun {
                    session_id: "q-slot".into(),
                    workspace: std::path::PathBuf::from("."),
                    text: "hi".into(),
                    images: Vec::new(),
                    mcp_overrides: Default::default(),
                    disabled_skills: Vec::new(),
                    rewind_to: None,
                    model_config: crate::config::SessionModelConfig::default(),
                    mode: None,
                },
                |_| Ok(Response::Ok),
            )
            .unwrap();
        sessions.request(answer(), |_| Ok(Response::Ok)).unwrap();

        // Deleting while running blocks late answers until the terminal event arrives.
        sessions
            .request(
                Request::DeleteSession {
                    session_id: "q-slot".into(),
                },
                |_| Ok(Response::Ok),
            )
            .unwrap();
        assert!(sessions.request(answer(), |_| Ok(Response::Ok)).is_err());
        sessions.event(
            &UiEvent::QuestionRequested {
                session_id: "q-slot".into(),
                request: crate::ask_user::PendingQuestionRequest {
                    question_id: "q1".into(),
                    tool_call_id: "t1".into(),
                    questions: Vec::new(),
                },
            },
            |_, _| panic!("deleted run must not emit question events"),
        );
        assert!(sessions.slots.lock().unwrap().len() == 1);
        sessions.event(
            &UiEvent::RunFinished {
                session_id: "q-slot".into(),
                messages: Vec::new(),
                aborted: true,
                error: None,
            },
            |_, deleted| assert!(deleted),
        );
        assert!(sessions.slots.lock().unwrap().is_empty());
    }

    #[test]
    fn automatic_summary_in_a_run_does_not_release_the_slot() {
        let sessions = Sessions::default();
        sessions.with("a", |activity| *activity = Activity::Running);
        sessions.event(&compacted("a"), |_, deleted| assert!(!deleted));
        assert!(sessions
            .request(compact("a"), |_| panic!("run still active"))
            .is_err());
        sessions.event(
            &UiEvent::RunFailed {
                session_id: "a".into(),
                error: "failed".into(),
            },
            |_, deleted| assert!(!deleted),
        );
        assert!(sessions.slots.lock().unwrap().is_empty());
    }
}
