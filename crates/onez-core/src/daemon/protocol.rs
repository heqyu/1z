//! Wire protocol shared by the daemon, the desktop UI and future CLI clients.
//!
//! Transport is newline-delimited JSON over a loopback TCP connection. Every connection starts
//! with a [`ClientMessage::Hello`] carrying the session token from `<home>/daemon.json`; command
//! connections then exchange request/response pairs, while subscription connections receive a
//! [`ServerMessage::Snapshot`] followed by a stream of [`ServerMessage::Event`] messages.

#![allow(clippy::large_enum_variant)]

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use rpi_agent::events::AgentEvent;
use rpi_agent::message::AgentMessage;
use rpi_agent::types::{AgentToolResult, TextContentOrImage};
use rpi_ai::types::{AssistantMessage, AssistantMessageEvent, ImageContent};
use serde::{Deserialize, Serialize};

use crate::agent::UiEvent;
use crate::ask_user::{PendingQuestionRequest, QuestionAnswer, QuestionResolution};
use crate::config::{AppConfig, SessionModelConfig};
use crate::mode::{ModeState, WorkMode};
use crate::session::{Session, SessionSummary, SessionTrace};
use crate::todo::TodoItem;

/// Bumped whenever the wire shape changes incompatibly.
pub const PROTOCOL_VERSION: u32 = 7;

/// Loopback address/port and auth token used to reach a running daemon.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Endpoint {
    pub port: u16,
    pub token: String,
}

/// Contents of `<home>/daemon.json`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DaemonFile {
    pub pid: u32,
    pub port: u16,
    pub token: String,
    pub protocol: u32,
}

impl DaemonFile {
    pub fn endpoint(&self) -> Endpoint {
        Endpoint {
            port: self.port,
            token: self.token.clone(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ClientMessage {
    Hello { token: String, subscribe: bool },
    Request { id: u64, request: Request },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ServerMessage {
    Welcome { protocol: u32 },
    Response { id: u64, result: Result<Response, String> },
    Snapshot { snapshot: DaemonSnapshot },
    Event { event: UiEventWire },
    Error { error: String },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ForkKind {
    BeforeUser,
    AtAssistant,
    EditedUser { prompt: String },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Request {
    Ping,
    StartRun {
        session_id: String,
        workspace: PathBuf,
        text: String,
        #[serde(default)]
        images: Vec<ImageContent>,
        #[serde(default)]
        mcp_overrides: BTreeMap<String, bool>,
        #[serde(default)]
        disabled_skills: Vec<String>,
        /// When set, truncates the stored transcript to this many messages before running.
        #[serde(default)]
        rewind_to: Option<usize>,
        /// Model choices this session uses for the run (authoritative over global config).
        #[serde(default)]
        model_config: SessionModelConfig,
        /// Work mode to run in. Applied when the session has no messages yet (or matches its
        /// current mode); `None` keeps the session's mode.
        #[serde(default)]
        mode: Option<WorkMode>,
    },
    SteerMessage {
        session_id: String,
        text: String,
    },
    Abort {
        session_id: String,
    },
    AnswerQuestion {
        session_id: String,
        question_id: String,
        answers: Vec<QuestionAnswer>,
    },
    SkipQuestion {
        session_id: String,
        question_id: String,
    },
    UpdateConfig {
        config: AppConfig,
    },
    SetSessionMcp {
        session_id: String,
        mcp_overrides: BTreeMap<String, bool>,
    },
    SetSessionSkills {
        session_id: String,
        disabled_skills: Vec<String>,
    },
    SetSessionModelConfig {
        session_id: String,
        workspace: PathBuf,
        model_config: SessionModelConfig,
    },
    DeleteSession {
        session_id: String,
    },
    RenameSession {
        session_id: String,
        title: String,
    },
    ForkSession {
        session_id: String,
        message_index: usize,
        kind: ForkKind,
    },
    /// Sets the solid-color tag ids of a session (see [`crate::session::SESSION_TAGS`]).
    SetSessionTags {
        session_id: String,
        tags: Vec<String>,
    },
    ListSessions,
    LoadSession {
        session_id: String,
    },
    SetSessionGoal {
        session_id: String,
        workspace: PathBuf,
        goal: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        mode: Option<WorkMode>,
    },
    /// Sets the work mode of an idle empty session, creating the session when needed. Once a
    /// session has messages, switching to a different mode is rejected.
    SetSessionMode {
        session_id: String,
        workspace: PathBuf,
        mode: WorkMode,
    },
    /// Restores the workspace of an idle PTC session to its pre-run checkpoint.
    RollbackCheckpoint {
        session_id: String,
    },
    CompactSession {
        session_id: String,
        instructions: Option<String>,
        /// True when triggered automatically by the context threshold.
        #[serde(default)]
        auto: bool,
    },
    Shutdown,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Response {
    Ok,
    Forked {
        session: Session,
        prompt: Option<String>,
    },
    SessionUpdated {
        session: Session,
    },
    Session {
        session: Option<Session>,
    },
    Sessions {
        sessions: Vec<SessionSummary>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolStatusWire {
    Running,
    Done,
    Error,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolSnapshot {
    pub name: String,
    pub args: serde_json::Value,
    pub status: ToolStatusWire,
    pub output: String,
}

/// Live state of one active run, sent when a client subscribes or resyncs.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RunSnapshot {
    pub session_id: String,
    #[serde(default)]
    pub streaming: Option<AssistantMessage>,
    #[serde(default)]
    pub tools: BTreeMap<String, ToolSnapshot>,
    #[serde(default)]
    pub pending_steers: Vec<AgentMessage>,
    #[serde(default)]
    pub retry_notice: Option<String>,
    /// Batch of questions currently awaiting user input for `AskUserQuestion`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_question: Option<PendingQuestionRequest>,
}

/// Initial (or resync) snapshot for subscription clients.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DaemonSnapshot {
    pub protocol: u32,
    pub runs: Vec<RunSnapshot>,
    /// Authoritative persisted transcript of sessions with a live run.
    pub active_sessions: Vec<Session>,
}

/// Agent events that cross the wire. Events the UI does not render are omitted.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum WireAgentEvent {
    RetryScheduled {
        attempt: u32,
        max_retries: u32,
        delay_ms: u64,
        error: String,
    },
    MessageStart {
        message: AgentMessage,
    },
    MessageUpdate {
        message: AssistantMessage,
    },
    MessageEnd {
        message: AgentMessage,
    },
    ToolExecutionStart {
        tool_call_id: String,
        tool_name: String,
        args: serde_json::Value,
    },
    ToolExecutionUpdate {
        tool_call_id: String,
        tool_name: String,
        args: serde_json::Value,
        output: String,
    },
    ToolExecutionEnd {
        tool_call_id: String,
        tool_name: String,
        output: String,
        is_error: bool,
    },
}

/// Extracts display text from a tool result, matching the desktop UI's summary helper.
pub fn tool_output_text(result: &AgentToolResult) -> String {
    result
        .content
        .iter()
        .map(|block| match block {
            TextContentOrImage::Text(text) => text.text.clone(),
            TextContentOrImage::Image(_) => "[图片]".to_string(),
        })
        .collect::<Vec<_>>()
        .join("\n")
}

impl WireAgentEvent {
    /// Returns `None` for lifecycle events the UI ignores.
    pub fn from_agent(event: &AgentEvent) -> Option<WireAgentEvent> {
        match event {
            AgentEvent::RetryScheduled {
                attempt,
                max_retries,
                delay_ms,
                error,
            } => Some(WireAgentEvent::RetryScheduled {
                attempt: *attempt,
                max_retries: *max_retries,
                delay_ms: *delay_ms,
                error: error.clone(),
            }),
            AgentEvent::MessageStart { message, .. } => Some(WireAgentEvent::MessageStart {
                message: message.clone(),
            }),
            AgentEvent::MessageUpdate { message, .. } => Some(WireAgentEvent::MessageUpdate {
                message: (**message).clone(),
            }),
            AgentEvent::MessageEnd { message, .. } => Some(WireAgentEvent::MessageEnd {
                message: message.clone(),
            }),
            AgentEvent::ToolExecutionStart {
                tool_call_id,
                tool_name,
                args,
            } => Some(WireAgentEvent::ToolExecutionStart {
                tool_call_id: tool_call_id.clone(),
                tool_name: tool_name.clone(),
                args: args.clone(),
            }),
            AgentEvent::ToolExecutionUpdate {
                tool_call_id,
                tool_name,
                args,
                partial_result,
            } => Some(WireAgentEvent::ToolExecutionUpdate {
                tool_call_id: tool_call_id.clone(),
                tool_name: tool_name.clone(),
                args: args.clone(),
                output: tool_output_text(partial_result),
            }),
            AgentEvent::ToolExecutionEnd {
                tool_call_id,
                tool_name,
                result,
                is_error,
            } => Some(WireAgentEvent::ToolExecutionEnd {
                tool_call_id: tool_call_id.clone(),
                tool_name: tool_name.clone(),
                output: tool_output_text(result),
                is_error: *is_error,
            }),
            AgentEvent::AgentStart | AgentEvent::TurnStart | AgentEvent::TurnEnd { .. } | AgentEvent::AgentEnd { .. } => {
                None
            }
        }
    }

    pub fn into_agent(self) -> AgentEvent {
        match self {
            WireAgentEvent::RetryScheduled {
                attempt,
                max_retries,
                delay_ms,
                error,
            } => AgentEvent::RetryScheduled {
                attempt,
                max_retries,
                delay_ms,
                error,
            },
            WireAgentEvent::MessageStart { message } => AgentEvent::MessageStart {
                message,
                message_id: None,
            },
            WireAgentEvent::MessageUpdate { message } => {
                let partial = Arc::new(message.clone());
                AgentEvent::MessageUpdate {
                    message_id: None,
                    message: partial.clone(),
                    assistant_message_event: Box::new(AssistantMessageEvent::Start { partial }),
                }
            }
            WireAgentEvent::MessageEnd { message } => AgentEvent::MessageEnd {
                message,
                message_id: None,
            },
            WireAgentEvent::ToolExecutionStart {
                tool_call_id,
                tool_name,
                args,
            } => AgentEvent::ToolExecutionStart {
                tool_call_id,
                tool_name,
                args,
            },
            WireAgentEvent::ToolExecutionUpdate {
                tool_call_id,
                tool_name,
                args,
                output,
            } => AgentEvent::ToolExecutionUpdate {
                tool_call_id,
                tool_name,
                args,
                partial_result: Arc::new(AgentToolResult::text(output)),
            },
            WireAgentEvent::ToolExecutionEnd {
                tool_call_id,
                tool_name,
                output,
                is_error,
            } => AgentEvent::ToolExecutionEnd {
                tool_call_id,
                tool_name,
                result: AgentToolResult::text(output),
                is_error,
            },
        }
    }
}

/// Serializable counterpart of [`UiEvent`].
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum UiEventWire {
    TurnStarted {
        session_id: String,
        text: String,
    },
    Agent {
        session_id: String,
        event: WireAgentEvent,
    },
    TurnSettled {
        session_id: String,
        messages: Vec<AgentMessage>,
        aborted: bool,
        error: Option<String>,
    },
    RunFinished {
        session_id: String,
        messages: Vec<AgentMessage>,
        aborted: bool,
        error: Option<String>,
    },
    SessionGoalCleared {
        session_id: String,
        goal: String,
    },
    ModeStateChanged {
        session_id: String,
        state: ModeState,
    },
    TodosUpdated {
        session_id: String,
        todos: Vec<TodoItem>,
    },
    QuestionRequested {
        session_id: String,
        request: PendingQuestionRequest,
    },
    QuestionResolved {
        session_id: String,
        question_id: String,
        resolution: QuestionResolution,
    },
    RunFailed {
        session_id: String,
        error: String,
    },
    Steered {
        session_id: String,
        message: AgentMessage,
    },
    TraceUpdated {
        session_id: String,
        trace: SessionTrace,
        updated_at: i64,
    },
    /// An automatically generated title for a new session (from the rename Markdown template).
    SessionTitleUpdated {
        session_id: String,
        title: String,
        /// Title derived from the first prompt, replaced only while it still matches.
        fallback: String,
    },
    CompactionStarted {
        session_id: String,
        auto: bool,
    },
    Compacted {
        session_id: String,
        messages: Option<Vec<AgentMessage>>,
        before_tokens: u64,
        after_tokens: u64,
        updated_at: i64,
        error: Option<String>,
        #[serde(default)]
        auto: bool,
    },
    MemoryChanged,
}

impl UiEventWire {
    pub fn from_ui(event: &UiEvent) -> Option<UiEventWire> {
        match event {
            UiEvent::TurnStarted { session_id, text } => Some(UiEventWire::TurnStarted {
                session_id: session_id.clone(),
                text: text.clone(),
            }),
            UiEvent::Agent { session_id, event } => {
                Some(UiEventWire::Agent {
                    session_id: session_id.clone(),
                    event: WireAgentEvent::from_agent(event)?,
                })
            }
            UiEvent::TurnSettled {
                session_id,
                messages,
                aborted,
                error,
            } => Some(UiEventWire::TurnSettled {
                session_id: session_id.clone(),
                messages: messages.clone(),
                aborted: *aborted,
                error: error.clone(),
            }),
            UiEvent::RunFinished {
                session_id,
                messages,
                aborted,
                error,
            } => Some(UiEventWire::RunFinished {
                session_id: session_id.clone(),
                messages: messages.clone(),
                aborted: *aborted,
                error: error.clone(),
            }),
            UiEvent::SessionGoalCleared { session_id, goal } => {
                Some(UiEventWire::SessionGoalCleared {
                    session_id: session_id.clone(),
                    goal: goal.clone(),
                })
            }
            UiEvent::ModeStateChanged { session_id, state } => {
                Some(UiEventWire::ModeStateChanged {
                    session_id: session_id.clone(),
                    state: state.clone(),
                })
            }
            UiEvent::TodosUpdated { session_id, todos } => Some(UiEventWire::TodosUpdated {
                session_id: session_id.clone(),
                todos: todos.clone(),
            }),
            UiEvent::QuestionRequested { session_id, request } => {
                Some(UiEventWire::QuestionRequested {
                    session_id: session_id.clone(),
                    request: request.clone(),
                })
            }
            UiEvent::QuestionResolved {
                session_id,
                question_id,
                resolution,
            } => Some(UiEventWire::QuestionResolved {
                session_id: session_id.clone(),
                question_id: question_id.clone(),
                resolution: *resolution,
            }),
            UiEvent::RunFailed { session_id, error } => Some(UiEventWire::RunFailed {
                session_id: session_id.clone(),
                error: error.clone(),
            }),
            UiEvent::Steered {
                session_id,
                message,
            } => Some(UiEventWire::Steered {
                session_id: session_id.clone(),
                message: message.clone(),
            }),
            UiEvent::TraceUpdated {
                session_id,
                trace,
                updated_at,
            } => Some(UiEventWire::TraceUpdated {
                session_id: session_id.clone(),
                trace: trace.clone(),
                updated_at: *updated_at,
            }),
            UiEvent::SessionTitleUpdated {
                session_id,
                title,
                fallback,
            } => Some(UiEventWire::SessionTitleUpdated {
                session_id: session_id.clone(),
                title: title.clone(),
                fallback: fallback.clone(),
            }),
            UiEvent::CompactionStarted { session_id, auto } => {
                Some(UiEventWire::CompactionStarted {
                    session_id: session_id.clone(),
                    auto: *auto,
                })
            }
            UiEvent::Compacted {
                session_id,
                messages,
                before_tokens,
                after_tokens,
                updated_at,
                error,
                auto,
            } => Some(UiEventWire::Compacted {
                session_id: session_id.clone(),
                messages: messages.clone(),
                before_tokens: *before_tokens,
                after_tokens: *after_tokens,
                updated_at: *updated_at,
                error: error.clone(),
                auto: *auto,
            }),
            UiEvent::MemoryChanged => Some(UiEventWire::MemoryChanged),
        }
    }

    pub fn into_ui(self) -> UiEvent {
        match self {
            UiEventWire::TurnStarted { session_id, text } => {
                UiEvent::TurnStarted { session_id, text }
            }
            UiEventWire::Agent { session_id, event } => UiEvent::Agent {
                session_id,
                event: event.into_agent(),
            },
            UiEventWire::TurnSettled {
                session_id,
                messages,
                aborted,
                error,
            } => UiEvent::TurnSettled {
                session_id,
                messages,
                aborted,
                error,
            },
            UiEventWire::RunFinished {
                session_id,
                messages,
                aborted,
                error,
            } => UiEvent::RunFinished {
                session_id,
                messages,
                aborted,
                error,
            },
            UiEventWire::SessionGoalCleared { session_id, goal } => {
                UiEvent::SessionGoalCleared { session_id, goal }
            }
            UiEventWire::ModeStateChanged { session_id, state } => {
                UiEvent::ModeStateChanged { session_id, state }
            }
            UiEventWire::TodosUpdated { session_id, todos } => {
                UiEvent::TodosUpdated { session_id, todos }
            }
            UiEventWire::QuestionRequested { session_id, request } => {
                UiEvent::QuestionRequested { session_id, request }
            }
            UiEventWire::QuestionResolved {
                session_id,
                question_id,
                resolution,
            } => UiEvent::QuestionResolved {
                session_id,
                question_id,
                resolution,
            },
            UiEventWire::RunFailed { session_id, error } => UiEvent::RunFailed { session_id, error },
            UiEventWire::Steered {
                session_id,
                message,
            } => UiEvent::Steered {
                session_id,
                message,
            },
            UiEventWire::TraceUpdated {
                session_id,
                trace,
                updated_at,
            } => UiEvent::TraceUpdated {
                session_id,
                trace,
                updated_at,
            },
            UiEventWire::SessionTitleUpdated {
                session_id,
                title,
                fallback,
            } => UiEvent::SessionTitleUpdated {
                session_id,
                title,
                fallback,
            },
            UiEventWire::CompactionStarted { session_id, auto } => {
                UiEvent::CompactionStarted { session_id, auto }
            }
            UiEventWire::Compacted {
                session_id,
                messages,
                before_tokens,
                after_tokens,
                updated_at,
                error,
                auto,
            } => UiEvent::Compacted {
                session_id,
                messages,
                before_tokens,
                after_tokens,
                updated_at,
                error,
                auto,
            },
            UiEventWire::MemoryChanged => UiEvent::MemoryChanged,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rpi_ai::types::{Api, AssistantMessage, StopReason, UserContent, UserMessage};

    #[test]
    fn wire_event_round_trip_keeps_frontend_fields() {
        let message = AgentMessage::User(UserMessage::new(
            UserContent::Text("hello".into()),
            7,
        ));
        let event = UiEvent::Agent {
            session_id: "s1".into(),
            event: AgentEvent::MessageEnd {
                message,
                message_id: Some("m1".into()),
            },
        };
        let wire = UiEventWire::from_ui(&event).expect("ui event serializes");
        let json = serde_json::to_string(&wire).unwrap();
        let decoded: UiEventWire = serde_json::from_str(&json).unwrap();
        match decoded.into_ui() {
            UiEvent::Agent {
                session_id,
                event: AgentEvent::MessageEnd { message, .. },
            } => {
                assert_eq!(session_id, "s1");
                match message {
                    AgentMessage::User(user) => {
                        assert_eq!(crate::session::user_message_text(&user), "hello");
                    }
                    _ => panic!("expected user message"),
                }
            }
            _ => panic!("unexpected event"),
        }

        let mut assistant = AssistantMessage::empty(Api::OpenaiCompletions, "p", "m", 9);
        assistant.stop_reason = StopReason::Stop;
        assistant.content = vec![rpi_ai::types::Content::text("streamed")];
        let wire = UiEventWire::from_ui(&UiEvent::Agent {
            session_id: "s2".into(),
            event: AgentEvent::MessageUpdate {
                message_id: None,
                message: Arc::new(assistant),
                assistant_message_event: Box::new(AssistantMessageEvent::Start {
                    partial: Arc::new(AssistantMessage::empty(
                        Api::OpenaiCompletions,
                        "p",
                        "m",
                        0,
                    )),
                }),
            },
        })
        .unwrap();
        let decoded: UiEventWire =
            serde_json::from_str(&serde_json::to_string(&wire).unwrap()).unwrap();
        match decoded.into_ui() {
            UiEvent::Agent {
                event: AgentEvent::MessageUpdate { message, .. },
                ..
            } => assert_eq!(message.content.len(), 1),
            _ => panic!("expected message update"),
        }
    }

    #[test]
    fn session_title_event_round_trips_over_the_wire() {
        let event = UiEvent::SessionTitleUpdated {
            session_id: "s1".into(),
            title: "修复登录 bug".into(),
            fallback: "login is broken".into(),
        };
        let wire = UiEventWire::from_ui(&event).expect("title event serializes");
        let decoded: UiEventWire =
            serde_json::from_str(&serde_json::to_string(&wire).unwrap()).unwrap();
        match decoded.into_ui() {
            UiEvent::SessionTitleUpdated {
                session_id,
                title,
                fallback,
            } => {
                assert_eq!(session_id, "s1");
                assert_eq!(title, "修复登录 bug");
                assert_eq!(fallback, "login is broken");
            }
            other => panic!("unexpected event: {other:?}"),
        }
    }

    #[test]
    fn todos_updated_event_round_trips_over_the_wire() {
        let todos = vec![
            crate::todo::TodoItem {
                id: "1".into(),
                content: "Inspect core".into(),
                status: crate::todo::TodoStatus::Completed,
                active_form: None,
            },
            crate::todo::TodoItem {
                id: "2".into(),
                content: "Render progress".into(),
                status: crate::todo::TodoStatus::InProgress,
                active_form: Some("Rendering progress".into()),
            },
        ];
        let event = UiEvent::TodosUpdated {
            session_id: "s1".into(),
            todos: todos.clone(),
        };
        let wire = UiEventWire::from_ui(&event).expect("todos event serializes");
        let decoded: UiEventWire =
            serde_json::from_str(&serde_json::to_string(&wire).unwrap()).unwrap();
        match decoded.into_ui() {
            UiEvent::TodosUpdated {
                session_id,
                todos: decoded_todos,
            } => {
                assert_eq!(session_id, "s1");
                assert_eq!(decoded_todos, todos);
            }
            other => panic!("unexpected event: {other:?}"),
        }
    }

    #[test]
    fn set_session_mcp_round_trips_overrides() {
        let mut overrides = BTreeMap::new();
        overrides.insert("disabled-global".into(), true);
        overrides.insert("enabled-global".into(), false);
        let request = Request::SetSessionMcp {
            session_id: "s-mcp".into(),
            mcp_overrides: overrides.clone(),
        };
        let json = serde_json::to_string(&request).unwrap();
        let decoded: Request = serde_json::from_str(&json).unwrap();
        match decoded {
            Request::SetSessionMcp {
                session_id,
                mcp_overrides,
            } => {
                assert_eq!(session_id, "s-mcp");
                assert_eq!(mcp_overrides, overrides);
            }
            other => panic!("unexpected request: {other:?}"),
        }
    }

    #[test]
    fn steer_request_event_and_snapshot_round_trip() {
        let request = Request::SteerMessage {
            session_id: "s-steer".into(),
            text: "follow up".into(),
        };
        let decoded: Request =
            serde_json::from_str(&serde_json::to_string(&request).unwrap()).unwrap();
        match decoded {
            Request::SteerMessage { session_id, text } => {
                assert_eq!(session_id, "s-steer");
                assert_eq!(text, "follow up");
            }
            other => panic!("unexpected request: {other:?}"),
        }

        let message = AgentMessage::User(UserMessage::new(
            UserContent::Text("follow up".into()),
            42,
        ));
        let wire = UiEventWire::from_ui(&UiEvent::Steered {
            session_id: "s-steer".into(),
            message: message.clone(),
        })
        .expect("steered event serializes");
        let decoded_event: UiEventWire =
            serde_json::from_str(&serde_json::to_string(&wire).unwrap()).unwrap();
        match decoded_event.into_ui() {
            UiEvent::Steered {
                session_id,
                message: decoded_msg,
            } => {
                assert_eq!(session_id, "s-steer");
                assert_eq!(decoded_msg, message);
            }
            other => panic!("unexpected event: {other:?}"),
        }

        let snapshot = RunSnapshot {
            session_id: "s-steer".into(),
            pending_steers: vec![message.clone()],
            ..RunSnapshot::default()
        };
        let decoded_snap: RunSnapshot =
            serde_json::from_str(&serde_json::to_string(&snapshot).unwrap()).unwrap();
        assert_eq!(decoded_snap.pending_steers, vec![message]);
    }

    #[test]
    fn ask_user_requests_events_and_snapshot_round_trip() {
        use crate::ask_user::{QuestionOption, UserQuestion};
        let question = UserQuestion {
            question: "选哪个？".into(),
            header: "方案".into(),
            options: vec![
                QuestionOption { label: "A".into(), description: "方案 A".into() },
                QuestionOption { label: "B".into(), description: "方案 B".into() },
            ],
            multi_select: false,
        };
        let pending = PendingQuestionRequest {
            question_id: "q-1".into(),
            tool_call_id: "tc-1".into(),
            questions: vec![question],
        };
        let request_event = UiEvent::QuestionRequested {
            session_id: "s-q".into(),
            request: pending.clone(),
        };
        let wire = UiEventWire::from_ui(&request_event).unwrap();
        let decoded: UiEventWire =
            serde_json::from_str(&serde_json::to_string(&wire).unwrap()).unwrap();
        match decoded.into_ui() {
            UiEvent::QuestionRequested { session_id, request } => {
                assert_eq!(session_id, "s-q");
                assert_eq!(request, pending);
            }
            other => panic!("unexpected: {other:?}"),
        }

        let snapshot = RunSnapshot {
            session_id: "s-q".into(),
            pending_question: Some(pending),
            ..RunSnapshot::default()
        };
        let decoded_snap: RunSnapshot =
            serde_json::from_str(&serde_json::to_string(&snapshot).unwrap()).unwrap();
        assert_eq!(decoded_snap.pending_question, snapshot.pending_question);

        let rpc = Request::AnswerQuestion {
            session_id: "s-q".into(),
            question_id: "q-1".into(),
            answers: vec![QuestionAnswer {
                selected: vec!["A".into()],
                custom: None,
            }],
        };
        let decoded_rpc: Request =
            serde_json::from_str(&serde_json::to_string(&rpc).unwrap()).unwrap();
        assert!(matches!(decoded_rpc, Request::AnswerQuestion { .. }));

        let resolved = UiEvent::QuestionResolved {
            session_id: "s-q".into(),
            question_id: "q-1".into(),
            resolution: QuestionResolution::Skipped,
        };
        let wire = UiEventWire::from_ui(&resolved).unwrap();
        let decoded: UiEventWire =
            serde_json::from_str(&serde_json::to_string(&wire).unwrap()).unwrap();
        assert!(matches!(
            decoded.into_ui(),
            UiEvent::QuestionResolved {
                resolution: QuestionResolution::Skipped,
                ..
            }
        ));
    }

    #[test]
    fn lifecycle_events_are_not_sent_over_the_wire() {
        let event = UiEvent::Agent {
            session_id: "s".into(),
            event: AgentEvent::TurnStart,
        };
        assert!(UiEventWire::from_ui(&event).is_none());
    }
}
