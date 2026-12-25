//! Steering messages and run cancellation.

use super::*;

#[test]
fn service_steer_and_abort_require_a_running_session() {
    let paths = AppPaths::at(
        std::env::temp_dir().join(format!("1z-agent-test-{}", crate::util::new_id("t"))),
    );
    let service = AgentService::new(paths, |_| {}).unwrap();
    assert!(!service.is_running("missing"));
    assert!(service.steer_message("missing", "hi".into()).is_err());
    assert!(service.steer_message("missing", "   ".into()).is_err());
    assert!(service.abort("missing").is_err());
}

#[test]
fn steered_message_joins_the_current_turn_without_aborting() {
    let (paths, workspace) = temp_workspace("steer");
    let script = FauxScript::new()
        .with_tokens_per_second(80.0)
        .with_text("first slow answer ".repeat(6))
        .with_text("STEERED REPLY");
    let binding = faux_binding(script);
    let (service, rx) = service_with(&paths, binding);
    start(&service, &workspace, "s-steer", "first prompt", Vec::new());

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
                .steer_message("s-steer", "steer prompt".into())
                .unwrap();
            steered = true;
        }
    });
    assert!(steered, "test never observed a streaming update");
    // Steering joins the running turn instead of starting another one.
    assert_eq!(turn_texts(&events), vec!["first prompt".to_string()]);
    assert!(
        events.iter().any(|event| matches!(
            event,
            UiEvent::Steered {
                session_id,
                message
            } if session_id == "s-steer" && user_text(message) == "steer prompt"
        )),
        "steering should announce the message immediately for the UI"
    );
    let messages = events
        .iter()
        .rev()
        .find_map(|event| match event {
            UiEvent::RunFinished { messages, .. } => Some(messages.clone()),
            _ => None,
        })
        .unwrap();
    let users: Vec<String> = messages
        .iter()
        .map(user_text)
        .filter(|text| !text.is_empty())
        .collect();
    assert_eq!(users, vec!["first prompt", "steer prompt"]);
    // context + user + assistant + steer + assistant
    assert_eq!(messages.len(), 5);
    assert!(assistant_text(&messages[2]).contains("first slow answer"));
    assert!(assistant_text(&messages[4]).contains("STEERED REPLY"));
    let _ = std::fs::remove_dir_all(paths.home.parent().unwrap());
}

#[test]
fn steered_message_is_injected_before_the_next_model_request() {
    let (paths, workspace) = temp_workspace("steer-after-tool");
    std::fs::write(workspace.join("README.md"), "hello from readme").unwrap();
    let seen = Arc::new(Mutex::new(false));
    let seen_next = seen.clone();
    let script = FauxScript::new().with_tokens_per_second(30.0);
    script.set_responses(vec![
        crate::llm::providers::faux::FauxStep::message(
            crate::llm::providers::faux::faux_assistant_message(
                vec![
                    crate::llm::providers::faux::FauxBlock::text("reading the file ".repeat(12)),
                    crate::llm::providers::faux::FauxBlock::tool_call(
                        "read",
                        serde_json::json!({"path": "README.md"}),
                    ),
                ],
                crate::llm::types::StopReason::ToolUse,
            ),
        ),
        crate::llm::providers::faux::FauxStep::factory(move |ctx| {
            let injected = ctx.messages.iter().any(|message| match message {
                crate::llm::types::Message::User(user) => match &user.content {
                    crate::llm::types::UserContent::Text(text) => {
                        text.contains("<user_query kind=\"steer\">\nsteer after tool\n</user_query>")
                    }
                    _ => false,
                },
                _ => false,
            });
            if let Ok(mut slot) = seen_next.lock() {
                *slot = injected;
            }
            crate::llm::providers::faux::faux_assistant_message(
                "STEERED AFTER TOOL",
                crate::llm::types::StopReason::Stop,
            )
        }),
    ]);
    let binding = faux_binding(script);
    let (service, rx) = service_with(&paths, binding);
    start(
        &service,
        &workspace,
        "s-steer-tool",
        "read the file",
        Vec::new(),
    );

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
                .steer_message("s-steer-tool", "steer after tool".into())
                .unwrap();
            steered = true;
        }
    });
    assert!(steered, "test never observed a streaming update");
    assert_eq!(
        turn_texts(&events),
        vec!["read the file".to_string()],
        "steering must not start another turn"
    );
    assert!(
        *seen.lock().unwrap(),
        "the steered message must reach the next model request in the same turn"
    );
    let messages = events
        .iter()
        .rev()
        .find_map(|event| match event {
            UiEvent::RunFinished { messages, .. } => Some(messages.clone()),
            _ => None,
        })
        .unwrap();
    let steer_index = messages
        .iter()
        .position(|message| user_text(message) == "steer after tool")
        .expect("steered user message persisted in the transcript");
    assert!(matches!(
        messages.get(steer_index - 1),
        Some(AgentMessage::ToolResult(_))
    ));
    assert!(assistant_text(&messages[steer_index + 1]).contains("STEERED AFTER TOOL"));
    let _ = std::fs::remove_dir_all(paths.home.parent().unwrap());
}

#[test]
fn multiple_steered_messages_deliver_in_order() {
    let (paths, workspace) = temp_workspace("multi-steer");
    let script = FauxScript::new()
        .with_tokens_per_second(80.0)
        .with_text("first slow answer ".repeat(8))
        .with_text("SECOND REPLY")
        .with_text("THIRD REPLY");
    let binding = faux_binding(script);
    let (service, rx) = service_with(&paths, binding);
    start(&service, &workspace, "s-multi", "first", Vec::new());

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
            service.steer_message("s-multi", "second".into()).unwrap();
            service.steer_message("s-multi", "third".into()).unwrap();
            steered = true;
        }
    });
    assert!(steered);
    let messages = events
        .iter()
        .rev()
        .find_map(|event| match event {
            UiEvent::RunFinished { messages, .. } => Some(messages.clone()),
            _ => None,
        })
        .unwrap();
    let users: Vec<String> = messages
        .iter()
        .map(user_text)
        .filter(|text| !text.is_empty())
        .collect();
    assert_eq!(users, vec!["first", "second", "third"]);
    // context message + three user turns and their replies
    assert_eq!(messages.len(), 7);
    assert!(assistant_text(&messages[4]).contains("SECOND REPLY"));
    assert!(assistant_text(&messages[6]).contains("THIRD REPLY"));
    let _ = std::fs::remove_dir_all(paths.home.parent().unwrap());
}

#[test]
fn steer_during_model_resolution_is_forwarded_once_agent_is_ready() {
    let (paths, workspace) = temp_workspace("steer-before-agent");
    let (tx, rx) = channel();
    let (started, resolving) = channel();
    let (release, ready) = channel();
    let ready = Mutex::new(ready);
    let seen_both = Arc::new(Mutex::new(false));
    let seen_both_resolver = seen_both.clone();
    let service = AgentService::with_resolver(
        paths.clone(),
        move |event| {
            let _ = tx.send(event);
        },
        move |_| {
            started.send(()).unwrap();
            ready
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(5))
                .unwrap();
            let seen_both_step = seen_both_resolver.clone();
            let script = FauxScript::new();
            script.set_responses(vec![crate::llm::providers::faux::FauxStep::factory(
                move |ctx| {
                    let user_texts: Vec<String> = ctx
                        .messages
                        .iter()
                        .filter_map(|message| match message {
                            crate::llm::types::Message::User(user) => match &user.content {
                                crate::llm::types::UserContent::Text(text) => Some(text.clone()),
                                _ => None,
                            },
                            _ => None,
                        })
                        .filter(|text| text.contains("<user_query"))
                        .collect();
                    if user_texts.len() == 2
                        && user_texts[0].contains("<user_query kind=\"user\">\noriginal\n</user_query>")
                        && user_texts[1].contains("<user_query kind=\"steer\">\nearly steer\n</user_query>")
                    {
                        if let Ok(mut slot) = seen_both_step.lock() {
                            *slot = true;
                        }
                    }
                    crate::llm::providers::faux::faux_assistant_message(
                        "COMBINED REPLY",
                        crate::llm::types::StopReason::Stop,
                    )
                },
            )]);
            Ok(faux_binding(script))
        },
    )
    .unwrap();
    start(&service, &workspace, "early-steer", "original", Vec::new());
    resolving.recv_timeout(Duration::from_secs(5)).unwrap();
    service
        .steer_message("early-steer", "early steer".into())
        .unwrap();
    release.send(()).unwrap();
    let events = wait_finished(&rx, Duration::from_secs(10), |_| {});
    let messages = events
        .iter()
        .rev()
        .find_map(|event| match event {
            UiEvent::RunFinished { messages, .. } => Some(messages.clone()),
            _ => None,
        })
        .unwrap();
    let users: Vec<String> = messages
        .iter()
        .map(user_text)
        .filter(|text| !text.is_empty())
        .collect();
    assert_eq!(users, vec!["original", "early steer"]);
    assert!(
        *seen_both.lock().unwrap(),
        "pre-agent steering message must be forwarded before the first model call"
    );
    assert!(assistant_text(messages.last().unwrap()).contains("COMBINED REPLY"));
    drop(service);
    let _ = std::fs::remove_dir_all(paths.home.parent().unwrap());
}

#[test]
fn abort_during_tool_arguments_then_resume_in_the_same_session() {
    use crate::llm::providers::faux::{faux_assistant_message, FauxStep};
    use crate::llm::{Content, Message};

    let (paths, workspace) = temp_workspace("abort-tool");
    let script = FauxScript::new().with_tokens_per_second(40.0);
    let check = || {
        FauxStep::factory(|ctx| {
            let broken = ctx.messages.iter().any(|message| match message {
                Message::Assistant(a) => {
                    a.content.iter().any(|b| matches!(b, Content::ToolCall(_)))
                }
                Message::ToolResult(_) => true,
                _ => false,
            });
            if broken {
                faux_assistant_message(
                    "tool calls and tool results do not match",
                    StopReason::Error,
                )
            } else {
                faux_assistant_message("OK", StopReason::Stop)
            }
        })
    };
    script.set_responses(vec![
        FauxStep::tool_call(
            "write",
            serde_json::json!({"path":"unexpected.txt","content":"x".repeat(2048)}),
        ),
        check(),
        check(),
    ]);
    let (service, rx) = service_with(&paths, faux_binding(script));
    start(&service, &workspace, "tool-stop", "original", vec![]);
    let mut stopped = false;
    let events = wait_finished(&rx, Duration::from_secs(10), |event| {
        if let UiEvent::Agent {
            event: AgentEvent::MessageUpdate { message, .. },
            ..
        } = event
        {
            if !stopped
                && message
                    .content
                    .iter()
                    .any(|b| matches!(b, Content::ToolCall(_)))
            {
                service.abort("tool-stop").unwrap();
                stopped = true;
            }
        }
    });
    assert!(stopped);
    let Some(UiEvent::RunFinished {
        messages,
        error: None,
        aborted: true,
        ..
    }) = events.last()
    else {
        panic!("aborted run did not settle cleanly")
    };
    assert!(messages
        .iter()
        .any(|m| matches!(m, AgentMessage::Assistant(a) if a.stop_reason == StopReason::Aborted)));

    start(&service, &workspace, "tool-stop", "resume", messages.clone());
    let resumed = wait_finished(&rx, Duration::from_secs(10), |_| {});
    let Some(UiEvent::RunFinished {
        messages: resumed_messages,
        error: None,
        aborted: false,
        ..
    }) = resumed.last()
    else {
        panic!("resumed request failed")
    };
    assert_eq!(assistant_text(resumed_messages.last().unwrap()), "OK");

    start(
        &service,
        &workspace,
        "tool-stop",
        "again",
        resumed_messages.clone(),
    );
    let next = wait_finished(&rx, Duration::from_secs(10), |_| {});
    assert!(matches!(
        next.last(),
        Some(UiEvent::RunFinished {
            error: None,
            aborted: false,
            ..
        })
    ));
    assert!(!workspace.join("unexpected.txt").exists());
    let _ = std::fs::remove_dir_all(paths.home.parent().unwrap());
}

#[test]
fn abort_during_model_resolution_skips_the_prompt() {
    let (paths, workspace) = temp_workspace("abort-before-agent");
    let (tx, rx) = channel();
    let (started, resolving) = channel();
    let (release, ready) = channel();
    let ready = Mutex::new(ready);
    let service = AgentService::with_resolver(
        paths.clone(),
        move |event| {
            let _ = tx.send(event);
        },
        move |_| {
            started.send(()).unwrap();
            ready
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(5))
                .unwrap();
            Ok(faux_binding(FauxScript::new().with_text("must not run")))
        },
    )
    .unwrap();
    start(&service, &workspace, "early-stop", "original", Vec::new());
    resolving.recv_timeout(Duration::from_secs(5)).unwrap();
    service.abort("early-stop").unwrap();
    release.send(()).unwrap();
    let events = wait_finished(&rx, Duration::from_secs(5), |_| {});
    assert!(turn_texts(&events).is_empty());
    assert!(matches!(events.last(), Some(UiEvent::RunFinished {
            aborted: true, messages, ..
        }) if messages.len() == 1 && is_context_message(&messages[0])));
    assert!(!service.is_running("early-stop"));
    drop(service);
    let _ = std::fs::remove_dir_all(paths.home.parent().unwrap());
}

#[test]
fn abort_stops_the_run_and_discards_pending_steers() {
    let (paths, workspace) = temp_workspace("abort");
    let script = FauxScript::new()
        .with_tokens_per_second(15.0)
        .with_text("slow slow slow ".repeat(20))
        .with_text("SHOULD NOT RUN");
    let binding = faux_binding(script);
    let (service, rx) = service_with(&paths, binding);
    start(&service, &workspace, "s4", "please run", Vec::new());

    let mut stopped = false;
    let events = wait_finished(&rx, Duration::from_secs(15), |event| {
        let is_update = matches!(
            event,
            UiEvent::Agent {
                event: AgentEvent::MessageUpdate { .. },
                ..
            }
        );
        if is_update && !stopped {
            service.steer_message("s4", "never runs".into()).unwrap();
            service.abort("s4").unwrap();
            stopped = true;
        }
    });
    assert!(stopped, "test never observed a streaming update");
    assert_eq!(turn_texts(&events), vec!["please run".to_string()]);
    let finished = events.iter().rev().find_map(|event| match event {
        UiEvent::RunFinished { aborted, .. } => Some(*aborted),
        _ => None,
    });
    assert_eq!(finished, Some(true));
    // The aborted turn settled with an aborted assistant message and did not answer the steer.
    let messages = events
        .iter()
        .rev()
        .find_map(|event| match event {
            UiEvent::RunFinished { messages, .. } => Some(messages.clone()),
            _ => None,
        })
        .unwrap();
    assert!(messages.iter().any(|message| matches!(
        message,
        AgentMessage::Assistant(assistant) if assistant.stop_reason == StopReason::Aborted
    )));
    assert!(messages
        .iter()
        .all(|message| !assistant_text(message).contains("SHOULD NOT RUN")));
    let _ = std::fs::remove_dir_all(paths.home.parent().unwrap());
}
