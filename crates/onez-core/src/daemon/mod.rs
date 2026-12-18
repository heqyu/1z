//! Local daemon architecture: the agent runtime runs in its own long-lived process (`1z-daemon`),
//! persists sessions itself and exposes a loopback JSON-lines RPC + event stream.
//!
//! Frontends (desktop UI, CLI) talk to it through [`DaemonClient`] and can disconnect/restart
//! without interrupting active runs; reconnecting receives a [`DaemonSnapshot`] of live runs.

pub mod client;
pub mod protocol;
pub mod server;

use std::sync::Arc;

use crate::agent::RunBinding;
use crate::config::AppConfig;

pub use client::{
    connect_or_spawn, ping_endpoint, restart_daemon, stop_daemon, DaemonClient, PushEvent,
};
pub use protocol::{
    ClientMessage, DaemonFile, DaemonSnapshot, Endpoint, ForkKind, Request, Response, RunSnapshot,
    ServerMessage, ToolSnapshot, ToolStatusWire, UiEventWire, WireAgentEvent, PROTOCOL_VERSION,
};
pub use server::{
    daemon_file, read_daemon_file, run_external, spawn_with_resolver, DaemonGuard,
};

/// Turns an [`AppConfig`] snapshot into the provider/model binding for one turn.
pub type Resolver = Arc<dyn Fn(&AppConfig) -> Result<RunBinding, String> + Send + Sync>;

/// Default resolver using `rpi-runtime` config resolution (reads credentials from config/env).
pub fn default_resolver() -> Resolver {
    Arc::new(|config: &AppConfig| {
        config.resolve().map(|resolved| RunBinding::from_resolved(&resolved))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::paths::AppPaths;
    use crate::session::SessionStore;
    use crate::types::{AgentMessage, Content};
    use rpi_ai::providers::faux::{FauxProvider, FauxScript};
    use rpi_ai::ThinkingLevel;
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    #[test]
    fn run_continues_after_clients_disconnect_and_reconnect_gets_live_snapshot() {
        let root = std::env::temp_dir().join(format!(
            "1z-daemon-test-{}",
            crate::util::new_id("t")
        ));
        let workspace = root.join("ws");
        std::fs::create_dir_all(&workspace).unwrap();
        let paths = AppPaths::at(root.join("home"));
        let script = FauxScript::new()
            .with_tokens_per_second(15.0)
            .with_text("slow reply ".repeat(12));
        let provider = FauxProvider::new(script);
        let model = provider.default_model().clone();
        let binding = RunBinding {
            provider,
            model,
            thinking_level: ThinkingLevel::Off,
        };
        let resolver: Resolver = Arc::new(move |_config: &AppConfig| Ok(binding.clone()));
        let (endpoint, guard) = spawn_with_resolver(paths.clone(), resolver).unwrap();
        let store = SessionStore::from_paths(&paths);

        let client = DaemonClient::connect(endpoint.clone()).unwrap();
        let session_id = "s-daemon-test";
        let png = crate::image::decode_base64(
            "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==",
        )
        .unwrap();
        let attachment = crate::image::image_content_from_bytes(&png).unwrap();
        client
            .start_run(
                session_id,
                &workspace,
                "hello daemon".into(),
                vec![attachment],
                Vec::new(),
                Vec::new(),
            )
            .unwrap();

        // Wait until the user prompt is persisted (the run is now live).
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if let Some(session) = store.load(session_id) {
                if session
                    .messages
                    .iter()
                    .any(|message| matches!(message, AgentMessage::User(_)))
                {
                    break;
                }
            }
            assert!(
                Instant::now() < deadline,
                "user prompt was not persisted by the daemon"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
        let persisted = store.load(session_id).unwrap();
        let user = persisted
            .messages
            .iter()
            .find_map(|message| match message {
                AgentMessage::User(user) => Some(user),
                _ => None,
            })
            .unwrap();
        assert_eq!(crate::session::user_message_images(user).len(), 1);

        // A freshly connected frontend gets the live run in its initial snapshot.
        let client2 = DaemonClient::connect(endpoint.clone()).unwrap();
        let (tx, rx) = mpsc::channel();
        client2
            .subscribe(move |push| {
                let _ = tx.send(push);
            })
            .unwrap();
        let first = rx.recv_timeout(Duration::from_secs(2)).expect("initial snapshot");
        match first {
            PushEvent::Snapshot(snapshot) => assert!(
                snapshot.runs.iter().any(|run| run.session_id == session_id),
                "expected active run in snapshot, got {:?}",
                snapshot.runs
            ),
            other => panic!("expected snapshot, got {other:?}"),
        }

        // Drop the clients while the turn is still streaming; the daemon must finish on its own.
        drop(client);
        drop(client2);

        let deadline = Instant::now() + Duration::from_secs(10);
        let reply = loop {
            if let Some(session) = store.load(session_id) {
                if let Some(assistant) = session.messages.iter().rev().find_map(|message| match message {
                    AgentMessage::Assistant(assistant) => Some(assistant),
                    _ => None,
                }) {
                    let text = assistant
                        .content
                        .iter()
                        .filter_map(|block| match block {
                            Content::Text(text) => Some(text.text.clone()),
                            _ => None,
                        })
                        .collect::<String>();
                    if !text.is_empty() {
                        break text;
                    }
                }
            }
            assert!(
                Instant::now() < deadline,
                "run did not finish after clients disconnected"
            );
            std::thread::sleep(Duration::from_millis(30));
        };
        assert!(reply.contains("slow reply"));

        // A later client still sees the completed session and its persisted transcript.
        let client3 = DaemonClient::connect(endpoint).unwrap();
        let sessions = client3.list_sessions().unwrap();
        assert!(sessions.iter().any(|session| session.id == session_id));
        let loaded = client3
            .load_session(session_id)
            .unwrap()
            .expect("persisted session");
        assert!(loaded
            .messages
            .iter()
            .any(|message| matches!(message, AgentMessage::Assistant(_))));
        assert!(loaded.trace.recorded, "trace timing should be recorded");
        assert_eq!(loaded.trace.turns, 1);
        assert!(loaded.trace.model_ms > 0);
        assert_eq!(loaded.trace.first_reply_ms.len(), 1);
        assert!(!loaded.trace.first_token_ms.is_empty());
        assert_eq!(loaded.trace.turn_traces.len(), 1);
        let turn = &loaded.trace.turn_traces[0];
        assert_eq!(turn.turn, 1);
        assert!(turn.duration_ms > 0);
        assert!(turn.model_ms > 0);
        assert!(turn.first_reply_ms.is_some());
        assert!(turn
            .events
            .iter()
            .any(|event| matches!(event, crate::session::TraceEvent::Model { .. })));
        let summary = crate::trace::summarize_session(&loaded, None);
        assert!(summary.recorded);
        assert!(summary.model_ms.is_some_and(|ms| ms > 0));
        assert!(summary.first_reply_ms.is_some());
        assert!(summary.first_token_ms.is_some());
        let turns = crate::trace::summarize_turns(&loaded, None);
        assert_eq!(turns.len(), 1);
        assert!(turns[0].recorded);
        assert!(!turns[0].events.is_empty());
        drop(client3);
        drop(guard);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn completed_run_clears_persisted_goal_and_broadcasts_event() {
        let root = std::env::temp_dir().join(format!(
            "1z-daemon-goal-test-{}",
            crate::util::new_id("t")
        ));
        let workspace = root.join("ws");
        std::fs::create_dir_all(&workspace).unwrap();
        let paths = AppPaths::at(root.join("home"));
        let script = FauxScript::new().with_text("DONE");
        let provider = FauxProvider::new(script);
        let model = provider.default_model().clone();
        let binding = RunBinding {
            provider,
            model,
            thinking_level: ThinkingLevel::Off,
        };
        let resolver: Resolver = Arc::new(move |_config: &AppConfig| Ok(binding.clone()));
        let (endpoint, guard) = spawn_with_resolver(paths.clone(), resolver).unwrap();
        let store = SessionStore::from_paths(&paths);

        let client = DaemonClient::connect(endpoint.clone()).unwrap();
        let session_id = "s-daemon-goal";
        let updated = client
            .set_session_goal(session_id, &workspace, Some("完成迁移".into()))
            .unwrap();
        assert_eq!(updated.goal.as_deref(), Some("完成迁移"));

        let (tx, rx) = mpsc::channel();
        client
            .subscribe(move |push| {
                let _ = tx.send(push);
            })
            .unwrap();
        let _ = rx.recv_timeout(Duration::from_secs(2));

        client
            .start_run(
                session_id,
                &workspace,
                "run the goal".into(),
                Vec::new(),
                Vec::new(),
                Vec::new(),
            )
            .unwrap();

        let mut saw_cleared = false;
        let mut saw_finished = false;
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline && !(saw_cleared && saw_finished) {
            match rx.recv_timeout(Duration::from_millis(200)) {
                Ok(PushEvent::Event(UiEventWire::SessionGoalCleared {
                    session_id: sid,
                    goal,
                })) if sid == session_id => {
                    assert_eq!(goal, "完成迁移");
                    saw_cleared = true;
                }
                Ok(PushEvent::Event(UiEventWire::RunFinished { session_id: sid, .. }))
                    if sid == session_id =>
                {
                    saw_finished = true;
                }
                Ok(_) => {}
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }
        assert!(saw_cleared, "SessionGoalCleared should be broadcast");
        assert!(saw_finished, "the run should finish");

        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            let persisted = store.load(session_id).expect("persisted session");
            if persisted.goal.is_none() {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "persisted goal should be cleared after a successful run: {:?}",
                persisted.goal
            );
            std::thread::sleep(Duration::from_millis(20));
        }
        drop(client);
        drop(guard);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn startup_recovers_interrupted_sessions() {
        use rpi_ai::types::{
            Api, AssistantMessage, StopReason, ToolCall, ToolCallType, UserContent, UserMessage,
        };

        let root = std::env::temp_dir().join(format!(
            "1z-daemon-recover-test-{}",
            crate::util::new_id("t")
        ));
        let workspace = root.join("ws");
        std::fs::create_dir_all(&workspace).unwrap();
        let paths = AppPaths::at(root.join("home"));
        let store = SessionStore::from_paths(&paths);
        let mut session = crate::Session::new(&workspace);
        let mut assistant =
            AssistantMessage::empty(Api::OpenaiCompletions, "p", "m", 2);
        assistant.stop_reason = StopReason::ToolUse;
        assistant.content = vec![Content::ToolCall(ToolCall {
            kind: ToolCallType,
            id: "call-1".into(),
            name: "read".into(),
            arguments: serde_json::json!({"path": "README.md"}),
            thought_signature: None,
            namespace: None,
            recorded: None,
        })];
        session.messages = vec![
            AgentMessage::User(UserMessage::new(UserContent::Text("q".into()), 1)),
            AgentMessage::Assistant(Box::new(assistant)),
        ];
        store.save(&mut session).unwrap();

        let resolver: Resolver = Arc::new(|_config: &AppConfig| Err("unused".into()));
        let (_endpoint, guard) = spawn_with_resolver(paths.clone(), resolver).unwrap();

        let mut loaded = store.load(&session.id).expect("persisted session");
        assert!(
            matches!(
                loaded.messages.last(),
                Some(AgentMessage::Assistant(assistant))
                    if assistant.stop_reason == StopReason::Aborted
            ),
            "daemon startup should have repaired the dangling tool call"
        );
        assert!(
            !crate::session::repair_interrupted_session(&mut loaded),
            "recovered session must already be valid"
        );
        drop(guard);
        let _ = std::fs::remove_dir_all(root);
    }
}
