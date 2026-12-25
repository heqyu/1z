//! Shared faux-provider harness and service-level integration tests.

mod context;
mod modes;
mod queue;
mod subagent;
mod titles;

use super::runner::{is_stream_stall_error, STREAM_STALL_MAX_RETRIES};
use super::tools::build_tools;
use super::*;
use crate::prompt::CheckpointSection;
use crate::llm::types::{StopReason, UserContent, UserMessage};

use crate::llm::providers::faux::{FauxProvider, FauxScript};
use std::path::Path;
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError};
use std::time::{Duration, Instant};

fn temp_workspace(tag: &str) -> (AppPaths, PathBuf) {
    let root = std::env::temp_dir().join(format!("1z-agent-it-{tag}-{}", crate::util::new_id("t")));
    let workspace = root.join("ws");
    std::fs::create_dir_all(&workspace).unwrap();
    (AppPaths::at(root.join("home")), workspace)
}

fn faux_binding(script: FauxScript) -> RunBinding {
    let provider = FauxProvider::new(script);
    let model = provider.default_model().clone();
    RunBinding {
        provider,
        model,
        thinking_level: crate::llm::ThinkingLevel::Off,
    }
}

fn start(
    service: &AgentService,
    workspace: &Path,
    session_id: &str,
    text: &str,
    history: Vec<AgentMessage>,
) {
    service
        .start_run(RunRequest {
            session_id: session_id.into(),
            workspace: workspace.to_path_buf(),
            history,
            text: text.into(),
            images: Vec::new(),
            config: AppConfig::default(),
            model_config: SessionModelConfig::default(),
            mcp_overrides: Default::default(),
            disabled_skills: Vec::new(),
            mode: Default::default(),
            mode_state: Default::default(),
        })
        .unwrap();
}

fn assistant_text(message: &AgentMessage) -> String {
    match message {
        AgentMessage::Assistant(assistant) => assistant
            .content
            .iter()
            .filter_map(|block| match block {
                crate::llm::types::Content::Text(text) => Some(text.text.as_str()),
                _ => None,
            })
            .collect(),
        _ => String::new(),
    }
}

fn user_text(message: &AgentMessage) -> String {
    match message {
        AgentMessage::User(user) => crate::session::user_message_display_text(user),
        _ => String::new(),
    }
}

/// The session context message persisted as the first entry of a new collab-mode session.
fn is_context_message(message: &AgentMessage) -> bool {
    crate::compact::is_session_context(message)
}

fn service_with(paths: &AppPaths, binding: RunBinding) -> (AgentService, Receiver<UiEvent>) {
    let (tx, rx) = channel();
    let service = AgentService::with_resolver(
        paths.clone(),
        move |event| {
            let _ = tx.send(event);
        },
        move |_| Ok(binding.clone()),
    )
    .unwrap();
    (service, rx)
}

fn wait_finished(
    rx: &Receiver<UiEvent>,
    timeout: Duration,
    mut on_event: impl FnMut(&UiEvent),
) -> Vec<UiEvent> {
    let deadline = Instant::now() + timeout;
    let mut events = Vec::new();
    while let Some(remaining) = deadline.checked_duration_since(Instant::now()) {
        match rx.recv_timeout(remaining.min(Duration::from_millis(200))) {
            Ok(event) => {
                on_event(&event);
                let finished = matches!(
                    event,
                    UiEvent::RunFinished { .. } | UiEvent::RunFailed { .. }
                );
                events.push(event);
                if finished {
                    break;
                }
            }
            Err(RecvTimeoutError::Timeout) => continue,
            Err(RecvTimeoutError::Disconnected) => break,
        }
    }
    events
}

fn turn_texts(events: &[UiEvent]) -> Vec<String> {
    events
        .iter()
        .filter_map(|event| match event {
            UiEvent::TurnStarted { text, .. } => Some(text.clone()),
            _ => None,
        })
        .collect()
}

#[test]
fn runs_a_turn_and_reports_events() {
    let (paths, workspace) = temp_workspace("basic");
    let binding = faux_binding(FauxScript::new().with_text("Hello from faux"));
    let (service, rx) = service_with(&paths, binding);
    start(&service, &workspace, "s1", "hi", Vec::new());
    let events = wait_finished(&rx, Duration::from_secs(10), |_| {});
    assert!(
        matches!(events.first(), Some(UiEvent::TurnStarted { text, .. }) if text == "hi"),
        "first event should be TurnStarted"
    );
    assert!(events.iter().any(|event| matches!(
        event,
        UiEvent::Agent {
            event: AgentEvent::MessageUpdate { .. },
            ..
        }
    )));
    let (messages, aborted, error) = events
        .iter()
        .rev()
        .find_map(|event| match event {
            UiEvent::RunFinished {
                messages,
                aborted,
                error,
                ..
            } => Some((messages.clone(), *aborted, error.clone())),
            _ => None,
        })
        .expect("RunFinished should be emitted");
    assert!(!aborted);
    assert!(error.is_none());
    // The session context message leads the transcript, followed by the user turn and reply.
    assert_eq!(messages.len(), 3);
    assert!(is_context_message(&messages[0]));
    assert_eq!(user_text(&messages[1]), "hi");
    assert!(assistant_text(&messages[2]).contains("Hello from faux"));

    // The run entry is removed once the run settles.
    let deadline = Instant::now() + Duration::from_secs(2);
    while service.is_running("s1") && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(!service.is_running("s1"));
    let _ = std::fs::remove_dir_all(paths.home.parent().unwrap());
}

#[test]
fn session_model_config_overrides_global_config_for_the_run() {
    let (paths, workspace) = temp_workspace("per-session-model");
    let default_model = faux_binding(FauxScript::new().with_text("GLOBAL MODEL REPLY"));
    let session_model = faux_binding(FauxScript::new().with_text("SESSION MODEL REPLY"));
    let (tx, rx) = channel();
    let service = AgentService::with_resolver(
        paths.clone(),
        move |event| {
            let _ = tx.send(event);
        },
        move |config| {
            if config.default_model.as_deref() == Some("session-model") {
                Ok(session_model.clone())
            } else {
                Ok(default_model.clone())
            }
        },
    )
    .unwrap();
    let global = AppConfig {
        default_model: Some("global-model".into()),
        ..AppConfig::default()
    };
    let mut model_config = SessionModelConfig::default();
    model_config.select_model("session-model");
    service
        .start_run(RunRequest {
            session_id: "s-per-session-model".into(),
            workspace: workspace.clone(),
            history: Vec::new(),
            text: "hello".into(),
            images: Vec::new(),
            config: global.clone(),
            model_config: model_config.clone(),
            mcp_overrides: Default::default(),
            disabled_skills: Vec::new(),
            mode: Default::default(),
            mode_state: Default::default(),
        })
        .unwrap();
    let events = wait_finished(&rx, Duration::from_secs(15), |_| {});
    let messages = events
        .iter()
        .rev()
        .find_map(|event| match event {
            UiEvent::RunFinished { messages, .. } => Some(messages.clone()),
            _ => None,
        })
        .unwrap();
    assert!(
        assistant_text(&messages[2]).contains("SESSION MODEL REPLY"),
        "the run should use the session's model choice"
    );

    // The global config still points at its own default model.
    assert_eq!(global.default_model.as_deref(), Some("global-model"));
    let _ = std::fs::remove_dir_all(paths.home.parent().unwrap());
}

#[test]
fn model_and_thinking_changes_apply_from_the_next_run() {
    let (paths, workspace) = temp_workspace("switch");
    let first = faux_binding(
        FauxScript::new()
            .with_tokens_per_second(80.0)
            .with_text("streaming words ".repeat(8))
            .with_text("FIRST MODEL STEER REPLY"),
    );
    let second = faux_binding(FauxScript::new().with_text("SECOND MODEL REPLY"));
    let (tx, rx) = channel();
    let service = AgentService::with_resolver(
        paths.clone(),
        move |event| {
            let _ = tx.send(event);
        },
        move |config| {
            if config.default_model.as_deref() == Some("switched-model") {
                Ok(second.clone())
            } else {
                Ok(first.clone())
            }
        },
    )
    .unwrap();
    service
        .start_run(RunRequest {
            session_id: "s-switch".into(),
            workspace: workspace.clone(),
            history: Vec::new(),
            text: "first prompt".into(),
            images: Vec::new(),
            config: AppConfig::default(),
            model_config: SessionModelConfig::default(),
            mcp_overrides: Default::default(),
            disabled_skills: Vec::new(),
            mode: Default::default(),
            mode_state: Default::default(),
        })
        .unwrap();

    let mut steered = false;
    let events = wait_finished(&rx, Duration::from_secs(15), |event| {
        let is_update = matches!(
            event,
            UiEvent::Agent {
                event: AgentEvent::MessageUpdate { .. },
                ..
            }
        );
        if is_update && !steered {
            service
                .steer_message("s-switch", "steered follow-up".into())
                .unwrap();
            let config = AppConfig {
                default_model: Some("switched-model".into()),
                ..AppConfig::default()
            };
            service.update_config(config);
            steered = true;
        }
    });
    assert!(steered, "test never observed a streaming update");
    let first_run_messages = events
        .iter()
        .rev()
        .find_map(|event| match event {
            UiEvent::RunFinished { messages, .. } => Some(messages.clone()),
            _ => None,
        })
        .unwrap();
    assert_eq!(first_run_messages.len(), 5);
    assert!(assistant_text(&first_run_messages[2]).contains("streaming words"));
    assert!(
        assistant_text(&first_run_messages[4]).contains("FIRST MODEL STEER REPLY"),
        "in-flight steered messages stay on the running agent's model"
    );

    let updated = AppConfig {
        default_model: Some("switched-model".into()),
        ..AppConfig::default()
    };
    service
        .start_run(RunRequest {
            session_id: "s-switch".into(),
            workspace: workspace.clone(),
            history: first_run_messages,
            text: "next run prompt".into(),
            images: Vec::new(),
            config: updated,
            model_config: SessionModelConfig::default(),
            mcp_overrides: Default::default(),
            disabled_skills: Vec::new(),
            mode: Default::default(),
            mode_state: Default::default(),
        })
        .unwrap();
    let second_events = wait_finished(&rx, Duration::from_secs(15), |_| {});
    let second_messages = second_events
        .iter()
        .rev()
        .find_map(|event| match event {
            UiEvent::RunFinished { messages, .. } => Some(messages.clone()),
            _ => None,
        })
        .unwrap();
    assert!(
        assistant_text(second_messages.last().unwrap()).contains("SECOND MODEL REPLY"),
        "the next run should use the updated model"
    );
    let _ = std::fs::remove_dir_all(paths.home.parent().unwrap());
}

#[test]
fn resolver_failure_is_reported_as_run_failed() {
    let (paths, workspace) = temp_workspace("failed");
    let (tx, rx) = channel();
    let service = AgentService::with_resolver(
        paths.clone(),
        move |event| {
            let _ = tx.send(event);
        },
        |_| Err("缺少模型凭证".to_string()),
    )
    .unwrap();
    start(&service, &workspace, "s5", "hello", Vec::new());
    let events = wait_finished(&rx, Duration::from_secs(5), |_| {});
    assert!(matches!(
        events.as_slice(),
        [UiEvent::RunFailed { error, .. }] if error.contains("缺少模型凭证")
    ));
    let deadline = Instant::now() + Duration::from_secs(2);
    while service.is_running("s5") && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(!service.is_running("s5"));
    let _ = std::fs::remove_dir_all(paths.home.parent().unwrap());
}

fn stalled_assistant() -> crate::llm::types::AssistantMessage {
    let mut message =
        crate::llm::providers::faux::faux_assistant_message("Confirmed", StopReason::Error);
    message.error_message = Some(
            "http error 408: stream idle timeout: no response bytes received; retry the request or increase --stream-idle-timeout".into(),
        );
    message
}

#[test]
fn stream_idle_timeout_auto_sends_continue_prompt() {
    let (paths, workspace) = temp_workspace("stall-retry");
    let script = FauxScript::new();
    script.set_responses(vec![
        crate::llm::providers::faux::FauxStep::message(stalled_assistant()),
        crate::llm::providers::faux::FauxStep::text("CONTINUED TASK"),
    ]);
    let binding = faux_binding(script);
    let (service, rx) = service_with(&paths, binding);
    start(&service, &workspace, "s-stall", "fix the bug", Vec::new());
    let events = wait_finished(&rx, Duration::from_secs(10), |_| {});
    assert_eq!(
        turn_texts(&events),
        vec![
            "fix the bug".to_string(),
            STREAM_STALL_CONTINUE_PROMPT.to_string()
        ]
    );
    let (messages, aborted, error) = events
        .iter()
        .rev()
        .find_map(|event| match event {
            UiEvent::RunFinished {
                messages,
                aborted,
                error,
                ..
            } => Some((messages.clone(), *aborted, error.clone())),
            _ => None,
        })
        .expect("RunFinished should be emitted");
    assert!(!aborted);
    assert!(error.is_none(), "{error:?}");
    assert!(assistant_text(messages.last().unwrap()).contains("CONTINUED TASK"));
    let _ = std::fs::remove_dir_all(paths.home.parent().unwrap());
}

#[test]
fn stream_idle_timeout_stops_after_max_retries() {
    let (paths, workspace) = temp_workspace("stall-limit");
    let script = FauxScript::new();
    script.set_responses(vec![
        crate::llm::providers::faux::FauxStep::message(stalled_assistant()),
        crate::llm::providers::faux::FauxStep::message(stalled_assistant()),
        crate::llm::providers::faux::FauxStep::message(stalled_assistant()),
        crate::llm::providers::faux::FauxStep::text("SHOULD NOT RUN"),
    ]);
    let binding = faux_binding(script);
    let (service, rx) = service_with(&paths, binding);
    start(
        &service,
        &workspace,
        "s-stall-limit",
        "fix the bug",
        Vec::new(),
    );
    let events = wait_finished(&rx, Duration::from_secs(10), |_| {});
    let mut expected = vec!["fix the bug".to_string()];
    expected.extend(std::iter::repeat_n(
        STREAM_STALL_CONTINUE_PROMPT.to_string(),
        STREAM_STALL_MAX_RETRIES as usize,
    ));
    assert_eq!(turn_texts(&events), expected);
    let (messages, error) = events
        .iter()
        .rev()
        .find_map(|event| match event {
            UiEvent::RunFinished {
                messages, error, ..
            } => Some((messages.clone(), error.clone())),
            _ => None,
        })
        .expect("RunFinished should be emitted");
    assert!(
        error.as_deref().is_some_and(is_stream_stall_error),
        "unexpected error: {error:?}"
    );
    assert!(!messages
        .iter()
        .any(|message| assistant_text(message).contains("SHOULD NOT RUN")));
    let _ = std::fs::remove_dir_all(paths.home.parent().unwrap());
}

#[test]
fn interrupted_sse_body_auto_sends_continue_prompt() {
    let (paths, workspace) = temp_workspace("sse-interrupted-retry");
    let mut interrupted =
        crate::llm::providers::faux::faux_assistant_message("Partial output", StopReason::Error);
    interrupted.error_message = Some(
        "sse error: interrupted sse body: error decoding response body: unexpected EOF".into(),
    );
    let script = FauxScript::new();
    script.set_responses(vec![
        crate::llm::providers::faux::FauxStep::message(interrupted),
        crate::llm::providers::faux::FauxStep::text("RESUMED AFTER SSE DROP"),
    ]);
    let binding = faux_binding(script);
    let (service, rx) = service_with(&paths, binding);
    start(
        &service,
        &workspace,
        "s-sse-drop",
        "continue the work",
        Vec::new(),
    );
    let events = wait_finished(&rx, Duration::from_secs(10), |_| {});
    assert_eq!(
        turn_texts(&events),
        vec![
            "continue the work".to_string(),
            STREAM_STALL_CONTINUE_PROMPT.to_string()
        ]
    );
    let (messages, aborted, error) = events
        .iter()
        .rev()
        .find_map(|event| match event {
            UiEvent::RunFinished {
                messages,
                aborted,
                error,
                ..
            } => Some((messages.clone(), *aborted, error.clone())),
            _ => None,
        })
        .expect("RunFinished should be emitted");
    assert!(!aborted);
    assert!(error.is_none(), "{error:?}");
    assert!(assistant_text(messages.last().unwrap()).contains("RESUMED AFTER SSE DROP"));
    assert!(!is_stream_stall_error(
        "sse error: error reading sse body: invalid utf-8"
    ));
    let _ = std::fs::remove_dir_all(paths.home.parent().unwrap());
}

/// Starts a minimal local HTTP server speaking `POST /v1/chat/completions`, passing the 1-based
/// connection index and accepted `TcpStream` to `handler`.
fn spawn_local_openai_server<F>(
    expected_connections: usize,
    handler: F,
) -> (
    std::net::SocketAddr,
    Arc<std::sync::atomic::AtomicUsize>,
    std::thread::JoinHandle<()>,
)
where
    F: Fn(usize, std::net::TcpStream) + Send + 'static,
{
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let attempts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let attempts_bg = attempts.clone();
    let handle = std::thread::spawn(move || {
        for _ in 0..expected_connections {
            let Ok((stream, _)) = listener.accept() else {
                break;
            };
            let attempt = attempts_bg.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
            handler(attempt, stream);
        }
    });
    (addr, attempts, handle)
}

fn drain_http_request(stream: &mut std::net::TcpStream) {
    use std::io::Read;
    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    let mut header_end = None;
    let mut content_length = 0usize;
    while let Ok(n) = stream.read(&mut chunk) {
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..n]);
        if header_end.is_none() {
            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                let end = pos + 4;
                header_end = Some(end);
                let headers = String::from_utf8_lossy(&buf[..end]);
                for line in headers.lines() {
                    if let Some((name, val)) = line.split_once(':') {
                        if name.eq_ignore_ascii_case("content-length") {
                            content_length = val.trim().parse().unwrap_or(0);
                        }
                    }
                }
            }
        }
        if let Some(end) = header_end {
            if buf.len() >= end + content_length {
                break;
            }
        }
    }
}

fn write_openai_sse_reply(stream: &mut std::net::TcpStream, content: &str) {
    use std::io::Write;
    let chunk = serde_json::json!({
        "id": "chatcmpl-test",
        "object": "chat.completion.chunk",
        "created": 1,
        "model": "test-model",
        "choices": [{
            "index": 0,
            "delta": { "role": "assistant", "content": content },
            "finish_reason": null
        }]
    });
    let done = serde_json::json!({
        "id": "chatcmpl-test",
        "object": "chat.completion.chunk",
        "created": 1,
        "model": "test-model",
        "choices": [{
            "index": 0,
            "delta": {},
            "finish_reason": "stop"
        }]
    });
    let body = format!("data: {chunk}\n\ndata: {done}\n\ndata: [DONE]\n\n");
    let response = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        body.len(),
        body
    );
    let _ = stream.write_all(response.as_bytes());
    let _ = stream.flush();
}

fn local_openai_binding(addr: std::net::SocketAddr) -> RunBinding {
    let model = crate::llm::model::Model::new(
        "test-model",
        "Test Model",
        crate::llm::types::Api::OpenaiCompletions,
        "test-http",
        format!("http://{addr}/v1"),
    );
    let http = reqwest::Client::builder()
        .no_proxy()
        .build()
        .expect("build loopback reqwest client");
    let provider = Arc::new(
        crate::llm::providers::openai_completions::OpenAiCompletionsProvider::with_models_without_auth(
            "test-http",
            http,
            vec![model.clone()],
        ),
    );
    RunBinding {
        provider,
        model,
        thinking_level: crate::llm::ThinkingLevel::Off,
    }
}

fn prior_turn_history() -> Vec<AgentMessage> {
    vec![
        AgentMessage::User(UserMessage::new(UserContent::Text("prior".into()), 1)),
        AgentMessage::Assistant(Box::new(crate::llm::providers::faux::faux_assistant_message(
            "ok",
            StopReason::Stop,
        ))),
    ]
}

#[test]
fn transient_http_transport_error_is_retried_automatically() {
    let (paths, workspace) = temp_workspace("http-transport-retry");
    let (addr, attempts, server) = spawn_local_openai_server(2, |attempt, mut stream| {
        if attempt == 1 {
            // Drop the connection before sending any HTTP response to produce a real
            // reqwest transport error (`AiError::Http { status: None, .. }`).
            drop(stream);
            return;
        }
        drain_http_request(&mut stream);
        write_openai_sse_reply(&mut stream, "RECOVERED AFTER TRANSPORT RETRY");
    });
    let (service, rx) = service_with(&paths, local_openai_binding(addr));
    start(
        &service,
        &workspace,
        "s-http-retry",
        "retry please",
        prior_turn_history(),
    );
    let events = wait_finished(&rx, Duration::from_secs(10), |_| {});
    let (messages, aborted, error) = events
        .iter()
        .rev()
        .find_map(|event| match event {
            UiEvent::RunFinished {
                messages,
                aborted,
                error,
                ..
            } => Some((messages.clone(), *aborted, error.clone())),
            _ => None,
        })
        .expect("RunFinished should be emitted");
    assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 2);
    assert!(!aborted);
    assert!(error.is_none(), "{error:?}");
    assert!(assistant_text(messages.last().unwrap()).contains("RECOVERED AFTER TRANSPORT RETRY"));
    let _ = server.join();
    let _ = std::fs::remove_dir_all(paths.home.parent().unwrap());
}

#[test]
fn non_retryable_http_400_fails_immediately_without_retrying() {
    use std::io::Write;
    let (paths, workspace) = temp_workspace("http-400-no-retry");
    let (addr, attempts, server) = spawn_local_openai_server(1, |_attempt, mut stream| {
        drain_http_request(&mut stream);
        let body = r#"{"error":{"message":"invalid parameter"}}"#;
        let response = format!(
            "HTTP/1.1 400 Bad Request\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        );
        let _ = stream.write_all(response.as_bytes());
        let _ = stream.flush();
    });
    let (service, rx) = service_with(&paths, local_openai_binding(addr));
    start(
        &service,
        &workspace,
        "s-http-400",
        "bad request",
        prior_turn_history(),
    );
    let events = wait_finished(&rx, Duration::from_secs(10), |_| {});
    let (aborted, error) = events
        .iter()
        .rev()
        .find_map(|event| match event {
            UiEvent::RunFinished { aborted, error, .. } => Some((*aborted, error.clone())),
            _ => None,
        })
        .expect("RunFinished should be emitted");
    assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert!(!aborted);
    assert!(
        error.as_deref().is_some_and(|e| e.contains("400")),
        "expected HTTP 400 error, got {error:?}"
    );
    let _ = server.join();
    let _ = std::fs::remove_dir_all(paths.home.parent().unwrap());
}

#[test]
fn abort_interrupts_provider_retry_backoff_promptly() {
    use std::io::Write;
    let (paths, workspace) = temp_workspace("http-retry-abort");
    let (first_done_tx, first_done_rx) = channel();
    let (addr, attempts, _server) = spawn_local_openai_server(4, move |attempt, mut stream| {
        drain_http_request(&mut stream);
        let body = r#"{"error":{"message":"temporarily overloaded"}}"#;
        let response = format!(
            "HTTP/1.1 503 Service Unavailable\r\nContent-Type: application/json\r\nRetry-After: 10\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        );
        let _ = stream.write_all(response.as_bytes());
        let _ = stream.flush();
        if attempt == 1 {
            let _ = first_done_tx.send(());
        }
    });
    let (service, rx) = service_with(&paths, local_openai_binding(addr));
    start(
        &service,
        &workspace,
        "s-http-abort",
        "wait and abort",
        prior_turn_history(),
    );
    first_done_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("first 503 attempt should reach server");
    // Wait briefly so the provider enters the retry backoff sleep before aborting.
    std::thread::sleep(Duration::from_millis(80));
    let abort_started = Instant::now();
    service.abort("s-http-abort").unwrap();
    let events = wait_finished(&rx, Duration::from_secs(3), |_| {});
    let elapsed = abort_started.elapsed();
    let (aborted, error) = events
        .iter()
        .rev()
        .find_map(|event| match event {
            UiEvent::RunFinished { aborted, error, .. } => Some((*aborted, error.clone())),
            _ => None,
        })
        .expect("RunFinished should be emitted");
    assert!(aborted, "expected aborted run, error={error:?}");
    assert!(error.is_none(), "{error:?}");
    assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert!(
        elapsed < Duration::from_secs(2),
        "abort should cancel retry backoff promptly, took {elapsed:?}"
    );
    let _ = std::fs::remove_dir_all(paths.home.parent().unwrap());
}
