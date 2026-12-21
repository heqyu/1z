//! Queue operations, steering and cancellation.

use super::*;

#[test]
fn service_queue_operations_require_a_running_session() {
    let paths = AppPaths::at(
        std::env::temp_dir().join(format!("1z-agent-test-{}", crate::util::new_id("t"))),
    );
    let service = AgentService::new(paths, |_| {}).unwrap();
    assert!(!service.is_running("missing"));
    assert!(service.queue_message("missing", "hi".into()).is_err());
    assert!(service.cancel_queued("missing", 0).is_err());
    assert!(service.steer_queued("missing", 0).is_err());
    assert!(service.interrupt_queued("missing", 0).is_err());
    assert!(service.begin_edit_queued("missing", 0, "hi").is_err());
    assert!(service
        .commit_edit_queued("missing", 0, "hi".into())
        .is_err());
    assert!(service.cancel_edit_queued("missing").is_err());
    assert!(service.abort("missing").is_err());
    assert!(service.interrupt_and_send("missing", "hi".into()).is_err());
}

#[test]
fn queued_message_runs_after_current_turn_without_aborting() {
    let (paths, workspace) = temp_workspace("queue");
    let long = "streaming words ".repeat(12);
    let script = FauxScript::new()
        .with_tokens_per_second(80.0)
        .with_text(long)
        .with_text("SECOND REPLY");
    let binding = faux_binding(script);
    let (service, rx) = service_with(&paths, binding);
    start(&service, &workspace, "s2", "first prompt", Vec::new());

    let mut queued = false;
    let events = wait_finished(&rx, Duration::from_secs(15), |event| {
        let is_update = matches!(
            event,
            UiEvent::Agent {
                event: AgentEvent::MessageUpdate { .. },
                ..
            }
        );
        if is_update && !queued {
            service.queue_message("s2", "second prompt".into()).unwrap();
            queued = true;
        }
    });
    assert!(queued, "test never observed a streaming update");
    assert_eq!(
        turn_texts(&events),
        vec!["first prompt".to_string(), "second prompt".to_string()]
    );
    let queue_states: Vec<Vec<String>> = events
        .iter()
        .filter_map(|event| match event {
            UiEvent::QueueChanged { queue, .. } => Some(queue.clone()),
            _ => None,
        })
        .collect();
    assert!(queue_states.contains(&vec!["second prompt".to_string()]));
    assert!(queue_states.last().is_some_and(|queue| queue.is_empty()));

    let settled: Vec<(bool, Option<String>)> = events
        .iter()
        .filter_map(|event| match event {
            UiEvent::TurnSettled { aborted, error, .. } => Some((*aborted, error.clone())),
            _ => None,
        })
        .collect();
    assert_eq!(settled.len(), 2, "both turns should settle");
    assert!(settled
        .iter()
        .all(|(aborted, error)| !*aborted && error.is_none()));

    let messages = events
        .iter()
        .rev()
        .find_map(|event| match event {
            UiEvent::RunFinished { messages, .. } => Some(messages.clone()),
            _ => None,
        })
        .unwrap();
    assert_eq!(messages.len(), 4);
    assert_eq!(user_text(&messages[0]), "first prompt");
    assert!(assistant_text(&messages[1]).contains("streaming words"));
    assert_eq!(user_text(&messages[2]), "second prompt");
    assert!(assistant_text(&messages[3]).contains("SECOND REPLY"));
    let _ = std::fs::remove_dir_all(paths.home.parent().unwrap());
}

#[test]
fn steered_queued_message_joins_the_current_turn() {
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
                .queue_message("s-steer", "steer prompt".into())
                .unwrap();
            service.steer_queued("s-steer", 0).unwrap();
            steered = true;
        }
    });
    assert!(steered, "test never observed a streaming update");
    // Steering joins the running turn instead of starting another one.
    assert_eq!(turn_texts(&events), vec!["first prompt".to_string()]);
    let queue_states: Vec<Vec<String>> = events
        .iter()
        .filter_map(|event| match event {
            UiEvent::QueueChanged { queue, .. } => Some(queue.clone()),
            _ => None,
        })
        .collect();
    assert!(queue_states.contains(&vec!["steer prompt".to_string()]));
    assert!(queue_states.last().is_some_and(|queue| queue.is_empty()));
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
    assert_eq!(messages.len(), 4);
    assert!(assistant_text(&messages[1]).contains("first slow answer"));
    assert!(assistant_text(&messages[3]).contains("STEERED REPLY"));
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
        rpi_ai::providers::faux::FauxStep::message(
            rpi_ai::providers::faux::faux_assistant_message(
                vec![
                    rpi_ai::providers::faux::FauxBlock::text("reading the file ".repeat(12)),
                    rpi_ai::providers::faux::FauxBlock::tool_call(
                        "read",
                        serde_json::json!({"path": "README.md"}),
                    ),
                ],
                rpi_ai::types::StopReason::ToolUse,
            ),
        ),
        rpi_ai::providers::faux::FauxStep::factory(move |ctx| {
            let injected = ctx.messages.iter().any(|message| match message {
                rpi_ai::types::Message::User(user) => match &user.content {
                    rpi_ai::types::UserContent::Text(text) => text == "steer after tool",
                    _ => false,
                },
                _ => false,
            });
            if let Ok(mut slot) = seen_next.lock() {
                *slot = injected;
            }
            rpi_ai::providers::faux::faux_assistant_message(
                "STEERED AFTER TOOL",
                rpi_ai::types::StopReason::Stop,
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
                .queue_message("s-steer-tool", "steer after tool".into())
                .unwrap();
            service.steer_queued("s-steer-tool", 0).unwrap();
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
fn editing_a_queued_message_holds_it_until_saved() {
    let (paths, workspace) = temp_workspace("edit");
    let script = FauxScript::new()
        .with_tokens_per_second(80.0)
        .with_text("first slow answer ".repeat(6))
        .with_text("EDITED REPLY");
    let binding = faux_binding(script);
    let (service, rx) = service_with(&paths, binding);
    start(&service, &workspace, "s-edit", "first prompt", Vec::new());

    let mut queued = false;
    let mut committed = false;
    let events = wait_finished(&rx, Duration::from_secs(15), |event| {
        match event {
            UiEvent::Agent {
                event: AgentEvent::MessageUpdate { .. },
                ..
            } if !queued => {
                service
                    .queue_message("s-edit", "second prompt".into())
                    .unwrap();
                service
                    .begin_edit_queued("s-edit", 0, "second prompt")
                    .unwrap();
                queued = true;
            }
            UiEvent::TurnSettled { .. } if queued && !committed => {
                // The run must stay alive while the front queued message is being edited.
                std::thread::sleep(Duration::from_millis(120));
                assert!(
                    service.is_running("s-edit"),
                    "run waits for the pending edit"
                );
                service
                    .commit_edit_queued("s-edit", 0, "edited prompt".into())
                    .unwrap();
                committed = true;
            }
            _ => {}
        }
    });
    assert!(committed, "the edit was never committed");
    assert_eq!(
        turn_texts(&events),
        vec!["first prompt".to_string(), "edited prompt".to_string()]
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
    assert_eq!(users, vec!["first prompt", "edited prompt"]);
    assert!(messages
        .iter()
        .all(|message| user_text(message) != "second prompt"));
    assert!(assistant_text(messages.last().unwrap()).contains("EDITED REPLY"));
    let _ = std::fs::remove_dir_all(paths.home.parent().unwrap());
}

#[test]
fn interrupt_queued_message_keeps_other_queued_messages() {
    let (paths, workspace) = temp_workspace("interrupt-queued");
    let script = FauxScript::new()
        .with_tokens_per_second(60.0)
        .with_text("slow slow slow ".repeat(20))
        .with_text("FIRST QUEUED REPLY")
        .with_text("SECOND QUEUED REPLY");
    let binding = faux_binding(script);
    let (service, rx) = service_with(&paths, binding);
    start(&service, &workspace, "s-iq", "original prompt", Vec::new());

    let mut interrupted = false;
    let events = wait_finished(&rx, Duration::from_secs(15), |event| {
        let is_update = matches!(
            event,
            UiEvent::Agent {
                event: AgentEvent::MessageUpdate { .. },
                ..
            }
        );
        if is_update && !interrupted {
            service.queue_message("s-iq", "queued one".into()).unwrap();
            service.queue_message("s-iq", "queued two".into()).unwrap();
            service.interrupt_queued("s-iq", 0).unwrap();
            interrupted = true;
        }
    });
    assert!(interrupted, "test never observed a streaming update");
    assert_eq!(
        turn_texts(&events),
        vec![
            "original prompt".to_string(),
            "queued one".to_string(),
            "queued two".to_string()
        ]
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
    assert_eq!(users, vec!["original prompt", "queued one", "queued two"]);
    let replies: Vec<String> = messages
        .iter()
        .filter(|message| matches!(message, AgentMessage::Assistant(_)))
        .map(assistant_text)
        .collect();
    assert!(replies
        .iter()
        .any(|text| text.contains("FIRST QUEUED REPLY")));
    assert!(replies
        .iter()
        .any(|text| text.contains("SECOND QUEUED REPLY")));
    let _ = std::fs::remove_dir_all(paths.home.parent().unwrap());
}

#[test]
fn interrupt_and_send_aborts_current_turn_and_runs_replacement() {
    let (paths, workspace) = temp_workspace("interrupt");
    let script = FauxScript::new()
        .with_tokens_per_second(15.0)
        .with_text("slow slow slow ".repeat(20))
        .with_text("REPLACEMENT REPLY");
    let binding = faux_binding(script);
    let (service, rx) = service_with(&paths, binding);
    start(&service, &workspace, "s3", "original prompt", Vec::new());

    let mut interrupted = false;
    let events = wait_finished(&rx, Duration::from_secs(15), |event| {
        let is_update = matches!(
            event,
            UiEvent::Agent {
                event: AgentEvent::MessageUpdate { .. },
                ..
            }
        );
        if is_update && !interrupted {
            service
                .queue_message("s3", "discarded queued".into())
                .unwrap();
            service
                .interrupt_and_send("s3", "replacement prompt".into())
                .unwrap();
            interrupted = true;
        }
    });
    assert!(interrupted, "test never observed a streaming update");
    assert_eq!(
        turn_texts(&events),
        vec![
            "original prompt".to_string(),
            "replacement prompt".to_string()
        ]
    );
    let settled: Vec<(bool, Option<String>)> = events
        .iter()
        .filter_map(|event| match event {
            UiEvent::TurnSettled { aborted, error, .. } => Some((*aborted, error.clone())),
            _ => None,
        })
        .collect();
    assert_eq!(settled.len(), 2);
    assert!(settled[0].0, "the first turn should be aborted");
    assert!(!settled[1].0, "the replacement turn should complete");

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
        .unwrap();
    assert!(!aborted, "the run itself completed after the replacement");
    assert!(error.is_none());
    let all_user: Vec<String> = messages
        .iter()
        .map(user_text)
        .filter(|t| !t.is_empty())
        .collect();
    assert_eq!(all_user, vec!["original prompt", "replacement prompt"]);
    assert!(messages
        .iter()
        .all(|message| user_text(message) != "discarded queued"));
    let last = messages.last().unwrap();
    assert!(assistant_text(last).contains("REPLACEMENT REPLY"));
    let aborted_turns = messages
        .iter()
        .filter(|message| {
            matches!(
                message,
                AgentMessage::Assistant(assistant) if assistant.stop_reason == StopReason::Aborted
            )
        })
        .count();
    assert_eq!(aborted_turns, 1);
    let _ = std::fs::remove_dir_all(paths.home.parent().unwrap());
}

#[test]
fn interrupt_during_tool_arguments_then_resume_in_the_same_session() {
    use rpi_ai::providers::faux::{faux_assistant_message, FauxStep};
    use rpi_ai::{Content, Message};

    let (paths, workspace) = temp_workspace("interrupt-tool");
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
                service
                    .interrupt_and_send("tool-stop", "replace".into())
                    .unwrap();
                stopped = true;
            }
        }
    });
    assert!(stopped);
    assert_eq!(turn_texts(&events), ["original", "replace"]);
    let Some(UiEvent::RunFinished {
        messages,
        error: None,
        aborted: false,
        ..
    }) = events.last()
    else {
        panic!("replacement request failed")
    };
    assert!(messages
        .iter()
        .any(|m| matches!(m, AgentMessage::Assistant(a) if a.stop_reason == StopReason::Aborted)));
    assert_eq!(assistant_text(messages.last().unwrap()), "OK");
    start(&service, &workspace, "tool-stop", "again", messages.clone());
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
        }) if messages.is_empty()));
    assert!(!service.is_running("early-stop"));
    drop(service);
    let _ = std::fs::remove_dir_all(paths.home.parent().unwrap());
}

#[test]
fn abort_stops_the_run_and_clears_the_queue() {
    let (paths, workspace) = temp_workspace("abort");
    let script = FauxScript::new()
        .with_tokens_per_second(15.0)
        .with_text("slow slow slow ".repeat(20));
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
            service.queue_message("s4", "never runs".into()).unwrap();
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
    let queue_states: Vec<Vec<String>> = events
        .iter()
        .filter_map(|event| match event {
            UiEvent::QueueChanged { queue, .. } => Some(queue.clone()),
            _ => None,
        })
        .collect();
    assert!(queue_states
        .iter()
        .any(|queue| queue == &vec!["never runs".to_string()]));
    assert!(queue_states.last().is_some_and(|queue| queue.is_empty()));
    // The aborted turn settled with an aborted assistant message.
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
    let _ = std::fs::remove_dir_all(paths.home.parent().unwrap());
}
