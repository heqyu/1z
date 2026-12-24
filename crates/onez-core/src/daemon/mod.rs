//! Local daemon architecture: the agent runtime runs in its own long-lived process (`1z-daemon`),
//! persists sessions itself and exposes a loopback JSON-lines RPC + event stream.
//!
//! Frontends (desktop UI, CLI) talk to it through [`DaemonClient`] and can disconnect/restart
//! without interrupting active runs; reconnecting receives a [`DaemonSnapshot`] of live runs.

pub mod client;
mod lifecycle;
pub mod protocol;
pub mod server;

use std::sync::Arc;

use crate::agent::RunBinding;
use crate::config::AppConfig;

pub use client::{
    connect_or_spawn, ping_endpoint, restart_daemon, stop_daemon, DaemonClient, PushEvent,
    Subscription,
};
pub use crate::ask_user::{
    PendingQuestionRequest, QuestionAnswer, QuestionOption, QuestionOutcome, QuestionResolution,
    UserQuestion, ASK_USER_QUESTION_TOOL,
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
                Default::default(),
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
                Default::default(),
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

    fn wait_run_finished(rx: &mpsc::Receiver<PushEvent>, session_id: &str) {
        let deadline = Instant::now() + Duration::from_secs(20);
        while Instant::now() < deadline {
            match rx.recv_timeout(Duration::from_millis(200)) {
                Ok(PushEvent::Event(UiEventWire::RunFinished { session_id: sid, .. }))
                    if sid == session_id =>
                {
                    return;
                }
                Ok(_) | Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }
        panic!("run {session_id} did not finish");
    }

    /// Exercise the public RPC path with two real connections. Wait for persistence via
    /// MessageEnd instead of guessing how long the runtime needs to start streaming.
    fn with_running_session(
        check: impl FnOnce(&DaemonClient, &DaemonClient, &std::path::Path, &mpsc::Receiver<PushEvent>),
    ) {
        let root = std::env::temp_dir().join(crate::util::new_id("1z-daemon-lifecycle"));
        let workspace = root.join("ws");
        std::fs::create_dir_all(&workspace).unwrap();
        let paths = AppPaths::at(root.join("home"));
        let provider = FauxProvider::new(
            FauxScript::new()
                .with_tokens_per_second(20.0)
                .with_text("streaming ".repeat(100)),
        );
        let binding = RunBinding {
            model: provider.default_model().clone(),
            provider,
            thinking_level: ThinkingLevel::Off,
        };
        let resolver: Resolver = Arc::new(move |_| Ok(binding.clone()));
        let (endpoint, guard) = spawn_with_resolver(paths, resolver).unwrap();
        let client = DaemonClient::connect(endpoint.clone()).unwrap();
        let other = DaemonClient::connect(endpoint).unwrap();
        let (tx, rx) = mpsc::channel();
        client
            .subscribe(move |push| {
                let _ = tx.send(push);
            })
            .unwrap();
        client
            .start_run("live", &workspace, "first".into(), vec![], Default::default(), vec![])
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let push = rx
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .unwrap();
            if matches!(
                push,
                PushEvent::Event(UiEventWire::Agent {
                    event: WireAgentEvent::MessageEnd {
                        message: AgentMessage::User(_)
                    },
                    ..
                })
            ) {
                break;
            }
        }
        check(&client, &other, &workspace, &rx);
        drop((client, other, guard));
        let _ = std::fs::remove_dir_all(root);
    }

    fn current_snapshot(client: &DaemonClient) -> DaemonSnapshot {
        let (tx, rx) = mpsc::channel();
        let _subscription = client
            .subscribe_scoped(move |push| {
                let _ = tx.send(push);
            })
            .unwrap();
        match rx.recv_timeout(Duration::from_secs(2)).unwrap() {
            PushEvent::Snapshot(snapshot) => snapshot,
            other => panic!("expected initial snapshot, got {other:?}"),
        }
    }

    #[test]
    fn dropping_subscription_stops_reader_without_disconnecting_client() {
        let root = std::env::temp_dir().join(crate::util::new_id("1z-subscription"));
        let resolver: Resolver = Arc::new(|_| Err("unused".into()));
        let (endpoint, guard) = spawn_with_resolver(AppPaths::at(&root), resolver).unwrap();
        let client = DaemonClient::connect(endpoint).unwrap();
        for _ in 0..3 {
            let (tx, rx) = mpsc::channel();
            let subscription = client
                .subscribe_scoped(move |push| {
                    let _ = tx.send(push);
                })
                .unwrap();
            assert!(matches!(rx.try_recv(), Ok(PushEvent::Snapshot(_))));
            drop(subscription);
            assert!(matches!(
                rx.recv_timeout(Duration::from_secs(2)),
                Err(mpsc::RecvTimeoutError::Disconnected)
            ));
        }
        assert!(client.list_sessions().unwrap().is_empty());
        drop((client, guard));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn simultaneous_starts_only_persist_the_winning_request() {
        let root = std::env::temp_dir().join(crate::util::new_id("1z-daemon-race"));
        let workspace = root.join("ws");
        std::fs::create_dir_all(&workspace).unwrap();
        let resolver: Resolver = Arc::new(|_| {
            let provider = FauxProvider::new(
                FauxScript::new()
                    .with_tokens_per_second(10.0)
                    .with_text("still running ".repeat(50)),
            );
            Ok(RunBinding {
                model: provider.default_model().clone(),
                provider,
                thinking_level: ThinkingLevel::Off,
            })
        });
        let (endpoint, guard) =
            spawn_with_resolver(AppPaths::at(root.join("home")), resolver).unwrap();
        let observer = DaemonClient::connect(endpoint.clone()).unwrap();
        let (tx, rx) = mpsc::channel();
        observer
            .subscribe(move |push| {
                let _ = tx.send(push);
            })
            .unwrap();
        let barrier = std::sync::Barrier::new(2);
        let clients = [
            DaemonClient::connect(endpoint.clone()).unwrap(),
            DaemonClient::connect(endpoint).unwrap(),
        ];
        let submit = |index: usize| {
            let name = format!("client-{index}");
            barrier.wait();
            clients[index].start_run("race", &workspace, name.clone(), vec![], Default::default(), vec![name])
        };
        let results = std::thread::scope(|scope| {
            let first = scope.spawn(|| submit(0));
            let second = submit(1);
            [first.join().unwrap(), second]
        });
        let winner = match &results {
            [Ok(()), Err(_)] => 0,
            [Err(_), Ok(())] => 1,
            _ => panic!("expected exactly one winner: {results:?}"),
        };
        let expected = vec![format!("client-{winner}")];
        let stored = observer.load_session("race").unwrap().unwrap();
        assert_eq!(stored.disabled_skills, expected);
        let snapshot = current_snapshot(&observer);
        assert_eq!(snapshot.runs.len(), 1);
        assert_eq!(snapshot.active_sessions[0].disabled_skills, expected);
        observer.abort("race").unwrap();
        wait_run_finished(&rx, "race");
        drop((observer, clients, guard));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn rejected_start_preserves_live_snapshot_settings_and_transcript() {
        with_running_session(|client, other, workspace, rx| {
            let before = client.load_session("live").unwrap().unwrap();
            assert!(!before.messages.is_empty());
            let mut new_mcps = std::collections::BTreeMap::new();
            new_mcps.insert("new-mcp".into(), false);
            let error = other
                .start_run_rewind(
                    "live",
                    workspace,
                    "duplicate".into(),
                    vec![],
                    new_mcps,
                    vec!["new-skill".into()],
                    Some(0),
                    crate::SessionModelConfig::default(),
                )
                .unwrap_err();
            assert!(error.contains("正在运行"), "{error}");
            let after = other.load_session("live").unwrap().unwrap();
            assert_eq!(after.disabled_skills, before.disabled_skills);
            assert_eq!(after.mcp_overrides, before.mcp_overrides);
            assert_eq!(after.messages, before.messages);
            let snapshot = current_snapshot(other);
            assert!(snapshot.runs.iter().any(|run| run.session_id == "live"));
            assert!(snapshot.active_sessions.iter().any(|s| s.id == "live"));
            client.abort("live").unwrap();
            wait_run_finished(rx, "live");
        });
    }

    #[test]
    fn deleting_a_run_survives_its_terminal_event() {
        with_running_session(|_, other, _, rx| {
            other.delete_session("live").unwrap();
            wait_run_finished(rx, "live");
            assert!(other.load_session("live").unwrap().is_none());
            assert!(other.list_sessions().unwrap().is_empty());
            let snapshot = current_snapshot(other);
            assert!(snapshot.runs.is_empty());
            assert!(snapshot.active_sessions.is_empty());
        });
    }

    #[test]
    fn started_session_locks_mode_and_supports_checkpoint_rollback() {
        use crate::mode::{WorkMode, ROLLBACK_NOTICE};
        use rpi_ai::providers::faux::FauxStep;

        let root = std::env::temp_dir().join(format!(
            "1z-daemon-mode-test-{}",
            crate::util::new_id("t")
        ));
        let workspace = root.join("ws");
        std::fs::create_dir_all(&workspace).unwrap();
        std::fs::write(workspace.join("keep.txt"), "before").unwrap();
        let paths = AppPaths::at(root.join("home"));
        let script = FauxScript::new();
        script.set_responses(vec![
            FauxStep::tool_call(
                "write",
                serde_json::json!({"path": "made.txt", "content": "made by the run"}),
            ),
            FauxStep::text("DONE"),
            FauxStep::text("PTC DONE"),
            FauxStep::text("AFTER ROLLBACK"),
        ]);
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
        let client = DaemonClient::connect(endpoint).unwrap();
        let (tx, rx) = mpsc::channel();
        client
            .subscribe(move |push| {
                let _ = tx.send(push);
            })
            .unwrap();
        let session_id = "s-daemon-mode";

        client
            .start_run_in_mode(
                session_id,
                &workspace,
                "create made.txt".into(),
                Vec::new(),
                Default::default(),
                Vec::new(),
                None,
                crate::SessionModelConfig::default(),
                Some(WorkMode::Collab),
            )
            .unwrap();
        assert!(
            client
                .set_session_mode(session_id, &workspace, WorkMode::Ptc)
                .is_err(),
            "the mode is fixed while the run is active"
        );
        wait_run_finished(&rx, session_id);

        let session = store.load(session_id).expect("persisted session");
        assert_eq!(session.mode, WorkMode::Collab);
        assert!(session.mode_state.checkpoint.is_none());
        assert!(!paths.checkpoints_dir().exists());
        assert!(client.rollback_checkpoint(session_id).is_err());
        assert_eq!(session.trace.turn_traces[0].mode, Some(WorkMode::Collab));
        assert_eq!(
            std::fs::read_to_string(workspace.join("made.txt")).unwrap(),
            "made by the run"
        );

        // Once a session has messages, switching to any other mode is rejected.
        for target in [WorkMode::Ptc, WorkMode::Blank] {
            let locked = client
                .set_session_mode(session_id, &workspace, target)
                .unwrap_err();
            assert!(locked.contains("新建会话"), "{locked}");
        }

        // A PTC run creates a pre-run workspace snapshot that can be rolled back.
        let ptc_session_id = "s-daemon-ptc";
        client
            .start_run_in_mode(
                ptc_session_id,
                &workspace,
                "inspect workspace".into(),
                Vec::new(),
                Default::default(),
                Vec::new(),
                None,
                crate::SessionModelConfig::default(),
                Some(WorkMode::Ptc),
            )
            .unwrap();
        wait_run_finished(&rx, ptc_session_id);
        let ptc_session = store.load(ptc_session_id).expect("persisted ptc session");
        assert_eq!(ptc_session.mode, WorkMode::Ptc);
        assert!(ptc_session.mode_state.checkpoint.is_some());

        std::fs::write(workspace.join("keep.txt"), "after").unwrap();
        std::fs::write(workspace.join("later.txt"), "after").unwrap();
        let rolled = client.rollback_checkpoint(ptc_session_id).unwrap();
        assert!(rolled.mode_state.rolled_back);
        assert!(!workspace.join("later.txt").exists());
        assert!(workspace.join("made.txt").exists());
        assert_eq!(
            std::fs::read_to_string(workspace.join("keep.txt")).unwrap(),
            "before"
        );

        client
            .start_run(
                ptc_session_id,
                &workspace,
                "what now".into(),
                Vec::new(),
                Default::default(),
                Vec::new(),
            )
            .unwrap();
        wait_run_finished(&rx, ptc_session_id);
        let session = store.load(ptc_session_id).expect("persisted ptc session");
        assert!(!session.mode_state.rolled_back);
        let last_user = session
            .messages
            .iter()
            .rev()
            .find_map(|message| match message {
                AgentMessage::User(user) => Some(crate::session::user_message_display_text(user)),
                _ => None,
            })
            .expect("user message");
        assert!(last_user.starts_with(ROLLBACK_NOTICE), "{last_user}");
        assert!(last_user.ends_with("what now"), "{last_user}");

        let missing = client.rollback_checkpoint("s-daemon-mode-missing");
        assert!(missing.is_err());
        drop(client);
        drop(guard);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn empty_sessions_take_any_mode() {
        use crate::mode::WorkMode;

        let root = std::env::temp_dir().join(format!(
            "1z-daemon-mode-switch-test-{}",
            crate::util::new_id("t")
        ));
        let workspace = root.join("ws");
        std::fs::create_dir_all(&workspace).unwrap();
        let paths = AppPaths::at(root.join("home"));
        let resolver: Resolver = Arc::new(|_config: &AppConfig| Err("unused".into()));
        let (endpoint, guard) = spawn_with_resolver(paths.clone(), resolver).unwrap();
        let client = DaemonClient::connect(endpoint).unwrap();
        for mode in WorkMode::MENU_ORDER {
            let session = client
                .set_session_mode("s-daemon-switch", &workspace, mode)
                .unwrap();
            assert_eq!(session.mode, mode);
        }
        let stored = SessionStore::from_paths(&paths)
            .load("s-daemon-switch")
            .expect("persisted session");
        assert_eq!(stored.mode, WorkMode::Blank);
        drop(client);
        drop(guard);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn ask_user_question_waits_for_client_answer_and_reconnect_snapshot() {
        use crate::ask_user::{QuestionAnswer, QuestionResolution};
        use rpi_ai::providers::faux::{faux_assistant_message, FauxStep};
        use rpi_ai::types::{Api, AssistantMessage, Content, StopReason, ToolCall, ToolCallType};

        let root = std::env::temp_dir().join(format!(
            "1z-daemon-ask-user-{}-{}",
            std::process::id(),
            crate::util::new_id("t")
        ));
        let workspace = root.join("ws");
        std::fs::create_dir_all(&workspace).unwrap();
        let paths = AppPaths::at(root.join("home"));

        let mut call_msg = AssistantMessage::empty(Api::OpenaiCompletions, "faux", "faux-model", 1);
        call_msg.stop_reason = StopReason::ToolUse;
        call_msg.content = vec![Content::ToolCall(ToolCall {
            kind: ToolCallType,
            id: "ask-1".into(),
            name: crate::ask_user::ASK_USER_QUESTION_TOOL.into(),
            arguments: serde_json::json!({
                "questions": [{
                    "question": "选择持久化方案？",
                    "header": "存储",
                    "multiSelect": false,
                    "options": [
                        { "label": "SQLite", "description": "本地嵌入式" },
                        { "label": "文件", "description": "纯文本" }
                    ]
                }]
            }),
            thought_signature: None,
            namespace: None,
            recorded: None,
        })];
        let script = FauxScript::new();
        script.set_responses(vec![
            FauxStep::Message(call_msg),
            FauxStep::Message(faux_assistant_message("按 SQLite 继续。", StopReason::Stop)),
        ]);
        let provider = FauxProvider::new(script);
        let binding = RunBinding {
            model: provider.default_model().clone(),
            provider,
            thinking_level: ThinkingLevel::Off,
        };
        let resolver: Resolver = Arc::new(move |_config: &AppConfig| Ok(binding.clone()));
        let (endpoint, guard) = spawn_with_resolver(paths.clone(), resolver).unwrap();
        let client = DaemonClient::connect(endpoint.clone()).unwrap();
        let (tx, rx) = mpsc::channel();
        let _sub = client.subscribe(move |event| {
            let _ = tx.send(event);
        });

        let session_id = "s-daemon-ask-user";
        client
            .start_run(
                session_id,
                &workspace,
                "ask me".into(),
                Vec::new(),
                Default::default(),
                Vec::new(),
            )
            .unwrap();

        let mut question_id = None;
        let deadline = Instant::now() + Duration::from_secs(10);
        while question_id.is_none() && Instant::now() < deadline {
            if let Ok(PushEvent::Event(UiEventWire::QuestionRequested {
                session_id: sid,
                request,
            })) = rx.recv_timeout(Duration::from_millis(200))
            {
                assert_eq!(sid, session_id);
                question_id = Some(request.question_id);
            }
        }
        let question_id = question_id.expect("question event received");

        // A second client connecting mid-question sees the pending question in its snapshot.
        let client2 = DaemonClient::connect(endpoint).unwrap();
        let (tx2, rx2) = mpsc::channel();
        let _sub2 = client2.subscribe(move |event| {
            let _ = tx2.send(event);
        });
        let mut snapshot_has_question = false;
        if let Ok(PushEvent::Snapshot(snap)) = rx2.recv_timeout(Duration::from_secs(3)) {
            snapshot_has_question = snap
                .runs
                .iter()
                .find(|r| r.session_id == session_id)
                .and_then(|r| r.pending_question.as_ref())
                .is_some_and(|q| q.question_id == question_id);
        }
        assert!(snapshot_has_question, "reconnect snapshot carries pending question");

        client2
            .answer_question(
                session_id,
                &question_id,
                vec![QuestionAnswer {
                    selected: vec!["SQLite".into()],
                    custom: Some("用 WAL 模式".into()),
                }],
            )
            .unwrap();

        let mut saw_resolved = false;
        let mut tool_text = String::new();
        let mut saw_wait_metric = false;
        while Instant::now() < deadline {
            match rx.recv_timeout(Duration::from_millis(200)) {
                Ok(PushEvent::Event(UiEventWire::QuestionResolved {
                    session_id: sid,
                    resolution,
                    ..
                })) if sid == session_id => {
                    assert_eq!(resolution, QuestionResolution::Answered);
                    saw_resolved = true;
                }
                Ok(PushEvent::Event(UiEventWire::TraceUpdated {
                    session_id: sid,
                    trace,
                    ..
                })) if sid == session_id => {
                    if trace.wait_user_ms > 0 {
                        saw_wait_metric = true;
                    }
                }
                Ok(PushEvent::Event(UiEventWire::RunFinished {
                    session_id: sid,
                    messages,
                    error: None,
                    ..
                })) if sid == session_id => {
                    tool_text = messages
                        .iter()
                        .filter_map(|m| match m {
                            AgentMessage::ToolResult(tool) => Some(
                                tool.content
                                    .iter()
                                    .filter_map(|b| match b {
                                        crate::types::Content::Text(t) => Some(t.text.as_str()),
                                        _ => None,
                                    })
                                    .collect::<Vec<_>>()
                                    .join("\n"),
                            ),
                            _ => None,
                        })
                        .collect::<Vec<_>>()
                        .join("\n");
                    break;
                }
                _ => {}
            }
        }
        assert!(saw_resolved, "resolution event broadcast");
        assert!(saw_wait_metric, "wait_user_ms recorded");
        assert!(tool_text.contains("SQLite"), "tool result fed to model: {tool_text}");
        assert!(tool_text.contains("用 WAL 模式"));

        drop(client2);
        drop(client);
        drop(guard);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn ask_user_question_abort_cancels_waiter_without_hanging() {
        use rpi_ai::providers::faux::FauxStep;
        use rpi_ai::types::{Api, AssistantMessage, Content, StopReason, ToolCall, ToolCallType};

        let root = std::env::temp_dir().join(format!(
            "1z-daemon-ask-abort-{}-{}",
            std::process::id(),
            crate::util::new_id("t")
        ));
        let workspace = root.join("ws");
        std::fs::create_dir_all(&workspace).unwrap();
        let paths = AppPaths::at(root.join("home"));

        let mut call_msg = AssistantMessage::empty(Api::OpenaiCompletions, "faux", "faux-model", 1);
        call_msg.stop_reason = StopReason::ToolUse;
        call_msg.content = vec![Content::ToolCall(ToolCall {
            kind: ToolCallType,
            id: "ask-abort".into(),
            name: crate::ask_user::ASK_USER_QUESTION_TOOL.into(),
            arguments: serde_json::json!({
                "questions": [{
                    "question": "要继续吗？",
                    "header": "确认",
                    "options": [
                        { "label": "继续", "description": "继续" },
                        { "label": "停止", "description": "停止" }
                    ]
                }]
            }),
            thought_signature: None,
            namespace: None,
            recorded: None,
        })];
        let script = FauxScript::new();
        script.set_responses(vec![FauxStep::Message(call_msg)]);
        let provider = FauxProvider::new(script);
        let binding = RunBinding {
            model: provider.default_model().clone(),
            provider,
            thinking_level: ThinkingLevel::Off,
        };
        let resolver: Resolver = Arc::new(move |_config: &AppConfig| Ok(binding.clone()));
        let (endpoint, guard) = spawn_with_resolver(paths.clone(), resolver).unwrap();
        let client = DaemonClient::connect(endpoint).unwrap();
        let (tx, rx) = mpsc::channel();
        let _sub = client.subscribe(move |event| {
            let _ = tx.send(event);
        });

        let session_id = "s-daemon-ask-abort";
        client
            .start_run(
                session_id,
                &workspace,
                "ask then stop".into(),
                Vec::new(),
                Default::default(),
                Vec::new(),
            )
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut asked = false;
        while Instant::now() < deadline && !asked {
            if let Ok(PushEvent::Event(UiEventWire::QuestionRequested {
                session_id: sid, ..
            })) = rx.recv_timeout(Duration::from_millis(200))
            {
                if sid == session_id {
                    asked = true;
                }
            }
        }
        assert!(asked, "question requested before abort");
        client.abort(session_id).unwrap();

        let mut finished_aborted = false;
        while Instant::now() < deadline {
            if let Ok(PushEvent::Event(UiEventWire::RunFinished {
                session_id: sid,
                aborted,
                ..
            })) = rx.recv_timeout(Duration::from_millis(200))
            {
                if sid == session_id {
                    finished_aborted = aborted;
                    break;
                }
            }
        }
        assert!(finished_aborted, "abort finishes the run promptly");

        drop(client);
        drop(guard);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn todo_write_updates_live_subscribers_and_persists_in_session() {
        use crate::todo::TodoStatus;
        use rpi_ai::providers::faux::{faux_assistant_message, FauxStep};
        use rpi_ai::types::{Api, AssistantMessage, Content, StopReason, ToolCall, ToolCallType};

        let root = std::env::temp_dir().join(format!(
            "1z-daemon-todo-test-{}",
            crate::util::new_id("t")
        ));
        let workspace = root.join("ws");
        std::fs::create_dir_all(&workspace).unwrap();
        let paths = AppPaths::at(root.join("home"));

        let mut call_msg = AssistantMessage::empty(Api::OpenaiCompletions, "faux", "faux-model", 1);
        call_msg.stop_reason = StopReason::ToolUse;
        call_msg.content = vec![Content::ToolCall(ToolCall {
            kind: ToolCallType,
            id: "todo-1".into(),
            name: crate::tools::TODO_WRITE_TOOL.into(),
            arguments: serde_json::json!({
                "todos": [
                    { "id": "1", "content": "Inspect core", "status": "completed" },
                    { "id": "2", "content": "Wire UI", "status": "in_progress", "activeForm": "Wiring UI" },
                    { "id": "3", "content": "Verify", "status": "pending" }
                ]
            }),
            thought_signature: None,
            namespace: None,
            recorded: None,
        })];
        let script = FauxScript::new();
        script.set_responses(vec![
            FauxStep::Message(call_msg),
            FauxStep::Message(faux_assistant_message("Updated todos.", StopReason::Stop)),
        ]);
        let provider = FauxProvider::new(script);
        let binding = RunBinding {
            model: provider.default_model().clone(),
            provider,
            thinking_level: ThinkingLevel::Off,
        };
        let resolver: Resolver = Arc::new(move |_config: &AppConfig| Ok(binding.clone()));
        let (endpoint, guard) = spawn_with_resolver(paths.clone(), resolver).unwrap();
        let client = DaemonClient::connect(endpoint).unwrap();
        let (tx, rx) = mpsc::channel();
        let _sub = client.subscribe(move |event| {
            let _ = tx.send(event);
        });

        let session_id = "s-daemon-todos";
        client
            .start_run(
                session_id,
                &workspace,
                "plan this".into(),
                Vec::new(),
                Default::default(),
                Vec::new(),
            )
            .unwrap();

        let mut seen_todos = None;
        let deadline = Instant::now() + Duration::from_secs(20);
        while Instant::now() < deadline {
            match rx.recv_timeout(Duration::from_millis(200)) {
                Ok(PushEvent::Event(UiEventWire::TodosUpdated {
                    session_id: sid,
                    todos,
                })) if sid == session_id => {
                    seen_todos = Some(todos);
                }
                Ok(PushEvent::Event(UiEventWire::RunFinished {
                    session_id: sid,
                    error,
                    ..
                })) if sid == session_id => {
                    assert_eq!(error, None);
                    break;
                }
                Ok(_) | Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }
        let pushed = seen_todos.expect("subscriber should receive TodosUpdated");
        assert_eq!(pushed.len(), 3);
        assert_eq!(pushed[0].status, TodoStatus::Completed);
        assert_eq!(pushed[1].status, TodoStatus::InProgress);
        assert_eq!(pushed[1].display_text(), "Wiring UI");
        assert_eq!(pushed[2].status, TodoStatus::Pending);

        let loaded = client
            .load_session(session_id)
            .unwrap()
            .expect("session persisted");
        assert_eq!(loaded.todos, pushed);

        drop(client);
        drop(guard);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn steer_message_survives_reconnect_snapshot_and_persists() {
        let root = std::env::temp_dir().join(format!(
            "1z-daemon-steer-test-{}",
            crate::util::new_id("t")
        ));
        let workspace = root.join("ws");
        std::fs::create_dir_all(&workspace).unwrap();
        let paths = AppPaths::at(root.join("home"));

        let provider = FauxProvider::new(
            FauxScript::new()
                .with_tokens_per_second(35.0)
                .with_text("streaming slow response ".repeat(12))
                .with_text("STEERED DAEMON REPLY"),
        );
        let binding = RunBinding {
            model: provider.default_model().clone(),
            provider,
            thinking_level: ThinkingLevel::Off,
        };
        let resolver: Resolver = Arc::new(move |_| Ok(binding.clone()));
        let (endpoint, guard) = spawn_with_resolver(paths, resolver).unwrap();

        let client = DaemonClient::connect(endpoint.clone()).unwrap();
        let (tx, rx) = mpsc::channel();
        client
            .subscribe(move |push| {
                let _ = tx.send(push);
            })
            .unwrap();

        let session_id = "daemon-steer";
        client
            .start_run(
                session_id,
                &workspace,
                "first prompt".into(),
                Vec::new(),
                Default::default(),
                Vec::new(),
            )
            .unwrap();

        // Wait for streaming to begin, then steer a follow-up message.
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut steered = false;
        while Instant::now() < deadline {
            match rx.recv_timeout(Duration::from_millis(200)) {
                Ok(PushEvent::Event(UiEventWire::Agent {
                    session_id: sid,
                    event: WireAgentEvent::MessageUpdate { .. },
                })) if sid == session_id && !steered => {
                    client
                        .steer_message(session_id, "steer follow up".into())
                        .unwrap();
                    steered = true;
                }
                Ok(PushEvent::Event(UiEventWire::Steered { session_id: sid, .. }))
                    if sid == session_id =>
                {
                    break;
                }
                Ok(_) | Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }
        assert!(steered, "never observed streaming update before steering");

        // A freshly connecting subscriber must see the pending steer in its DaemonSnapshot.
        let late_client = DaemonClient::connect(endpoint).unwrap();
        let (late_tx, late_rx) = mpsc::channel();
        late_client
            .subscribe(move |push| {
                let _ = late_tx.send(push);
            })
            .unwrap();
        let snapshot = match late_rx.recv_timeout(Duration::from_secs(5)).unwrap() {
            PushEvent::Snapshot(snapshot) => snapshot,
            other => panic!("expected initial snapshot, got {other:?}"),
        };
        let live_run = snapshot
            .runs
            .iter()
            .find(|run| run.session_id == session_id)
            .expect("active run present in reconnect snapshot");
        let in_pending = live_run.pending_steers.iter().any(|msg| match msg {
            AgentMessage::User(user) => {
                crate::session::user_message_display_text(user) == "steer follow up"
            }
            _ => false,
        });
        let already_persisted = snapshot
            .active_sessions
            .iter()
            .find(|session| session.id == session_id)
            .is_some_and(|session| {
                session.messages.iter().any(|msg| match msg {
                    AgentMessage::User(user) => {
                        crate::session::user_message_display_text(user) == "steer follow up"
                    }
                    _ => false,
                })
            });
        assert!(
            in_pending || already_persisted,
            "reconnecting client must observe the steered message either pending or already persisted"
        );

        wait_run_finished(&rx, session_id);
        let loaded = client
            .load_session(session_id)
            .unwrap()
            .expect("session persisted");
        let users: Vec<String> = loaded
            .messages
            .iter()
            .filter_map(|msg| match msg {
                AgentMessage::User(user) => {
                    Some(crate::session::user_message_display_text(user))
                }
                _ => None,
            })
            .collect();
        assert_eq!(users, vec!["first prompt", "steer follow up"]);
        assert!(loaded.messages.iter().any(|msg| match msg {
            AgentMessage::Assistant(assistant) => assistant.content.iter().any(|block| match block {
                Content::Text(text) => text.text.contains("STEERED DAEMON REPLY"),
                _ => false,
            }),
            _ => false,
        }));

        drop(late_client);
        drop(client);
        drop(guard);
        let _ = std::fs::remove_dir_all(root);
    }
}
