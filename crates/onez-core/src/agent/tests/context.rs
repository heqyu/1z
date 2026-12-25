//! Prompt inputs, images, history budgets and manual or automatic compaction.

use super::*;

#[test]
fn active_tools_include_file_shell_and_memory() {
    let names = active_tool_names();
    assert!(names.contains(&"read"));
    assert!(names.contains(&"write"));
    assert!(names.contains(&"edit"));
    assert!(names.contains(&"todo_write"));
    assert!(names.contains(&crate::ask_user::ASK_USER_QUESTION_TOOL));
    assert!(names.contains(&"memory_read"));
    assert!(names.contains(&"memory_write"));
    assert!(names.contains(&"memory_delete"));
    assert!(names.contains(&"memory_list"));
    #[cfg(windows)]
    {
        if crate::tools::fastsh_available() {
            assert!(names.contains(&"fastsh"));
            assert!(!names.contains(&"bash"));
            assert!(!names.contains(&"powershell"));
        } else {
            assert!(names.contains(&"bash"));
            assert!(names.contains(&"powershell"));
        }
    }
    #[cfg(not(windows))]
    assert!(names.contains(&"bash"));
}

#[test]
fn collab_prompt_guides_ask_user_question_usage_and_boundaries() {
    let (paths, workspace) = temp_workspace("ask-user-prompt");
    let prompt = assemble_system_prompt_with(&paths, &workspace, "m", &PromptOptions::default());
    assert!(prompt.contains("AskUserQuestion"));
    assert!(prompt.contains("discrete options"));
    assert!(prompt.contains("blocked or stuck"));
    assert!(prompt.contains("Do NOT use it for small decisions"));
    assert!(!prompt.contains("{{"));
    assert!(!active_tool_names_for(crate::WorkMode::Ptc)
        .contains(&crate::ask_user::ASK_USER_QUESTION_TOOL));
    let _ = std::fs::remove_dir_all(paths.home.parent().unwrap());
}

#[test]
fn assemble_system_prompt_reads_skill_memory_and_instructions() {
    let root = std::env::temp_dir().join(format!("1z-prompt-test-{}", crate::util::new_id("t")));
    let workspace = root.join("ws");
    std::fs::create_dir_all(&workspace).unwrap();
    let paths = AppPaths::at(root.join("home"));
    crate::skills::create_skill(
        &workspace.join(".agents").join("skills"),
        "deploy",
        "Deploy the app",
        "Run deploy.sh",
    )
    .unwrap();
    crate::memory::write_memory(
        &crate::memory::memory_dir_for(&paths, &workspace, crate::memory::MemoryScope::User),
        "prefer_chinese",
        "---\nname: Prefer Chinese replies\n---\n\nPrefer Chinese replies\n",
        None,
    )
    .unwrap();
    std::fs::write(workspace.join("AGENTS.md"), "Always run cargo test.").unwrap();
    let prompt = assemble_system_prompt(&paths, &workspace, "hy4-flash");
    assert!(!prompt.contains("Model: hy4-flash"));
    assert!(!prompt.contains("Prefer Chinese replies"));
    assert!(!prompt.contains("Always run cargo test."));
    assert!(!prompt.contains("<name>deploy</name>"));
    assert!(prompt.contains("## Tools"));

    // Session-varying state lives in the session context message built when a session starts.
    let context = crate::agent::build_session_context_for(
        &paths,
        &workspace,
        "s-ctx-0001",
        crate::mode::WorkMode::Collab,
        true,
    );
    assert!(context.contains("Prefer Chinese replies"));
    assert!(context.contains("Always run cargo test."));
    assert!(context.contains("<name>deploy</name>"));
    assert!(context.contains("Workspace:"));

    // A user-level template overrides the repository template without rebuilding or restarting;
    // session placeholders render empty because their content moved to the session context.
    std::fs::create_dir_all(&paths.home).unwrap();
    std::fs::write(
            paths.home.join("system.md"),
            "CUSTOM TEMPLATE\n\n{{environment}}\n\n{{memory}}\n\n{{project_instructions}}\n\n{{skills}}\n",
        )
        .unwrap();
    let custom = assemble_system_prompt(&paths, &workspace, "hy4-flash");
    assert!(custom.starts_with("CUSTOM TEMPLATE"));
    assert!(!custom.contains("You are 1z"));
    assert!(!custom.contains("Always run cargo test."));
    assert!(!custom.contains("<name>deploy</name>"));
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn static_overhead_counts_system_prompt_tools_and_mcp() {
    let (paths, workspace) = temp_workspace("overhead");
    let plain = estimate_static_overhead_tokens(&paths, &workspace, "m", &[], None);
    assert!(
        plain > 100,
        "system prompt + tool schemas must be counted: {plain}"
    );
    // The goal moved to the user turn, so it no longer changes the static overhead.
    let with_goal =
        estimate_static_overhead_tokens(&paths, &workspace, "m", &[], Some("完成权限重构"));
    assert_eq!(with_goal, plain);
    let with_mcp =
        estimate_static_overhead_tokens(&paths, &workspace, "m", &["fake".to_string()], None);
    assert!(with_mcp > plain);
    let _ = std::fs::remove_dir_all(paths.home.parent().unwrap());
}

#[test]
fn session_goal_is_injected_into_the_system_prompt() {
    let (paths, workspace) = temp_workspace("goal");
    let seen = Arc::new(Mutex::new(Vec::<String>::new()));
    let seen_step = seen.clone();
    let script = FauxScript::new();
    script.set_responses(vec![crate::llm::providers::faux::FauxStep::factory(
        move |ctx| {
            if let Ok(mut slot) = seen_step.lock() {
                slot.push(
                    ctx.messages
                        .iter()
                        .filter_map(|message| match message {
                            crate::llm::types::Message::User(user) => match &user.content {
                                crate::llm::types::UserContent::Text(text) => Some(text.clone()),
                                _ => None,
                            },
                            _ => None,
                        })
                        .collect::<Vec<_>>()
                        .join("\n"),
                );
            }
            crate::llm::providers::faux::faux_assistant_message("GOAL DONE", StopReason::Stop)
        },
    )]);
    let binding = faux_binding(script);
    let (service, rx) = service_with(&paths, binding);
    let store = crate::session::SessionStore::from_paths(&paths);
    let mut session = crate::session::Session::new(&workspace);
    session.id = "s-goal".into();
    session.goal = Some("完成权限重构".into());
    store.save(&mut session).unwrap();
    start(&service, &workspace, "s-goal", "continue", Vec::new());
    let events = wait_finished(&rx, Duration::from_secs(5), |_| {});
    assert!(events
        .iter()
        .any(|event| matches!(event, UiEvent::RunFinished { .. })));
    assert!(
        events.iter().any(|event| matches!(
            event,
            UiEvent::SessionGoalCleared { session_id, goal }
                if session_id == "s-goal" && goal == "完成权限重构"
        )),
        "a completed run should clear the injected session goal"
    );
    {
        let prompts = seen.lock().unwrap();
        assert_eq!(prompts.len(), 1);
        assert!(prompts[0].contains("## Session goal"));
        assert!(prompts[0].contains("完成权限重构"));
        assert!(prompts[0].contains("<user_query kind=\"user\">\ncontinue\n</user_query>"));
    }
    // In production the daemon coordinator persists the cleared goal when it receives
    // `SessionGoalCleared`; this test drives `AgentService` directly, so mirror that write.
    let mut persisted = store.load("s-goal").expect("persisted session");
    assert_eq!(persisted.goal.as_deref(), Some("完成权限重构"));
    persisted.goal = None;
    store.save_meta(&mut persisted).unwrap();

    // A follow-up run must not have the cleared goal injected again.
    let seen_second = seen.clone();
    let script2 = FauxScript::new();
    script2.set_responses(vec![crate::llm::providers::faux::FauxStep::factory(
        move |ctx| {
            if let Ok(mut slot) = seen_second.lock() {
                slot.push(
                    ctx.messages
                        .iter()
                        .filter_map(|message| match message {
                            crate::llm::types::Message::User(user) => match &user.content {
                                crate::llm::types::UserContent::Text(text) => Some(text.clone()),
                                _ => None,
                            },
                            _ => None,
                        })
                        .collect::<Vec<_>>()
                        .join("\n"),
                );
            }
            crate::llm::providers::faux::faux_assistant_message("NEXT", StopReason::Stop)
        },
    )]);
    let (service2, rx2) = service_with(&paths, faux_binding(script2));
    start(&service2, &workspace, "s-goal", "next turn", Vec::new());
    let events = wait_finished(&rx2, Duration::from_secs(5), |_| {});
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, UiEvent::SessionGoalCleared { .. })),
        "no goal is left to clear on the next run"
    );
    let prompts = seen.lock().unwrap();
    assert_eq!(prompts.len(), 2);
    assert!(!prompts[1].contains("## Session goal"));
    let _ = std::fs::remove_dir_all(paths.home.parent().unwrap());
}

#[test]
fn auto_compaction_summarizes_before_a_turn_above_the_threshold() {
    use crate::llm::types::Message;

    let (paths, workspace) = temp_workspace("auto-compact");
    let script = FauxScript::new()
        .with_text("## 目标\n保留自动压缩摘要")
        .with_text("FINAL REPLY");
    let provider = FauxProvider::new(script);
    let mut model = provider.default_model().clone();
    model.context_window = 32 * 1024;
    let binding = RunBinding {
        provider,
        model,
        thinking_level: crate::llm::ThinkingLevel::Off,
    };
    let (service, rx) = service_with(&paths, binding);
    let mut old_assistant =
        crate::llm::types::AssistantMessage::empty(crate::llm::Api::OpenaiCompletions, "faux", "faux-1", 2);
    old_assistant.stop_reason = StopReason::Stop;
    old_assistant.content = vec![crate::llm::types::Content::text("old answer")];
    let mut recent_assistant = old_assistant.clone();
    recent_assistant.content = vec![crate::llm::types::Content::text("recent answer, option two")];
    let history = vec![
        AgentMessage::User(UserMessage::new(
            UserContent::Text("context ".repeat(16_000)),
            1,
        )),
        AgentMessage::Assistant(Box::new(old_assistant)),
        AgentMessage::User(UserMessage::new(
            UserContent::Text("recent exact question".into()),
            3,
        )),
        AgentMessage::Assistant(Box::new(recent_assistant)),
    ];
    start(&service, &workspace, "s-auto", "next question", history);
    let events = wait_finished(&rx, Duration::from_secs(15), |_| {});
    assert!(
        events
            .iter()
            .any(|event| matches!(event, UiEvent::CompactionStarted { auto: true, .. })),
        "auto compaction should announce it started"
    );
    let compacted = events
        .iter()
        .find_map(|event| match event {
            UiEvent::Compacted {
                messages: Some(messages),
                auto: true,
                error: None,
                ..
            } => Some(messages.clone()),
            _ => None,
        })
        .expect("auto compaction event");
    // Non-empty history means the session context is not (re)built here: 4 history + summary.
    assert_eq!(compacted.len(), 5);
    assert!(crate::compact::is_compaction_summary(&compacted[4]));
    assert!(crate::compact::compaction_summary_text(&compacted[4]).contains("保留自动压缩摘要"));
    let projected = crate::compact::project_to_provider(compacted);
    assert!(
        matches!(projected.as_slice(), [Message::User(_), Message::User(user), Message::Assistant(reply)]
        if matches!(&user.content, UserContent::Text(text) if text == "recent exact question")
        && crate::llm::types::Content::text_only(&reply.content, "") == "recent answer, option two")
    );
    assert_eq!(turn_texts(&events), vec!["next question".to_string()]);
    let (messages, error) = events
        .iter()
        .rev()
        .find_map(|event| match event {
            UiEvent::RunFinished {
                messages, error, ..
            } => Some((messages.clone(), error.clone())),
            _ => None,
        })
        .expect("run finished");
    assert!(error.is_none(), "{error:?}");
    // Visible history stays complete: old transcript, appended summary, new turn.
    assert_eq!(messages.len(), 7);
    assert!(crate::compact::is_compaction_summary(&messages[4]));
    assert_eq!(user_text(&messages[5]), "next question");
    assert!(assistant_text(&messages[6]).contains("FINAL REPLY"));
    let _ = std::fs::remove_dir_all(paths.home.parent().unwrap());
}

#[test]
fn prompt_images_and_read_tool_images_reach_the_model() {
    let (paths, workspace) = temp_workspace("images");
    // 1x1 PNG used both as the prompt attachment and as a file the read tool opens.
    let png = crate::image::decode_base64(
            "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==",
        )
        .unwrap();
    std::fs::write(workspace.join("shot.png"), &png).unwrap();

    let seen = Arc::new(Mutex::new((false, false)));
    let seen_step = seen.clone();
    let script = FauxScript::new();
    script.set_responses(vec![
        crate::llm::providers::faux::FauxStep::tool_call(
            "read",
            serde_json::json!({"path": "shot.png"}),
        ),
        crate::llm::providers::faux::FauxStep::factory(move |ctx| {
            let mut prompt_image = false;
            let mut tool_image = false;
            for message in &ctx.messages {
                match message {
                    crate::llm::types::Message::User(user) => {
                        if let crate::llm::types::UserContent::Blocks(blocks) = &user.content {
                            if blocks
                                .iter()
                                .any(|block| matches!(block, crate::llm::types::Content::Image(_)))
                            {
                                prompt_image = true;
                            }
                        }
                    }
                    crate::llm::types::Message::ToolResult(result)
                        if result
                            .content
                            .iter()
                            .any(|block| matches!(block, crate::llm::types::Content::Image(_))) =>
                    {
                        tool_image = true;
                    }
                    _ => {}
                }
            }
            if let Ok(mut slot) = seen_step.lock() {
                *slot = (prompt_image, tool_image);
            }
            crate::llm::providers::faux::faux_assistant_message(
                "IMAGE SEEN",
                crate::llm::types::StopReason::Stop,
            )
        }),
    ]);
    let binding = faux_binding(script);
    let (service, rx) = service_with(&paths, binding);
    let attachment = crate::image::image_content_from_bytes(&png).unwrap();
    service
        .start_run(RunRequest {
            session_id: "s-images".into(),
            workspace: workspace.clone(),
            history: Vec::new(),
            text: "describe the screenshot".into(),
            images: vec![attachment],
            config: AppConfig::default(),
            model_config: SessionModelConfig::default(),
            mcp_overrides: Default::default(),
            disabled_skills: Vec::new(),
            mode: Default::default(),
            mode_state: Default::default(),
        })
        .unwrap();
    let events = wait_finished(&rx, Duration::from_secs(10), |_| {});
    let messages = events
        .iter()
        .rev()
        .find_map(|event| match event {
            UiEvent::RunFinished {
                messages, error, ..
            } => Some((messages.clone(), error.clone())),
            _ => None,
        })
        .expect("run finished");
    assert!(messages.1.is_none(), "{:?}", messages.1);
    let (prompt_image, tool_image) = *seen.lock().unwrap();
    assert!(
        prompt_image,
        "the prompt image must reach the model context"
    );
    assert!(
        tool_image,
        "the read tool image must reach the model context"
    );
    let user = messages
        .0
        .iter()
        .find_map(|message| match message {
            AgentMessage::User(user) => Some(user),
            _ => None,
        })
        .expect("user message");
    assert!(crate::session::user_message_images(user).len() == 1);
    let result = messages
        .0
        .iter()
        .find_map(|message| match message {
            AgentMessage::ToolResult(result) => Some(result),
            _ => None,
        })
        .expect("tool result");
    assert!(result
        .content
        .iter()
        .any(|block| matches!(block, crate::llm::types::Content::Image(_))));
    assert!(result
            .content
            .iter()
            .any(|block| matches!(block, crate::llm::types::Content::Text(text) if text.text.contains("Read image file"))));
    // The stored transcript keeps the original PNG; only the model request gets WebP.
    let stored_image = crate::session::user_message_images(user)[0];
    assert_eq!(stored_image.mime_type, "image/png");
    let stored_tool_image = result
        .content
        .iter()
        .find_map(|block| match block {
            crate::llm::types::Content::Image(image) => Some(image),
            _ => None,
        })
        .unwrap();
    assert_eq!(stored_tool_image.mime_type, "image/png");
    assert_eq!(
        crate::image::decode_base64(&stored_tool_image.data).unwrap(),
        png
    );
    // The provider-facing projection compresses the image blocks to lossy WebP.
    let projected = crate::compact::project_to_provider(messages.0.clone());
    let projected_image = projected
        .iter()
        .find_map(|message| match message {
            crate::llm::types::Message::User(user) => match &user.content {
                crate::llm::types::UserContent::Blocks(blocks) => {
                    blocks.iter().find_map(|block| match block {
                        crate::llm::types::Content::Image(image) => Some(image.clone()),
                        _ => None,
                    })
                }
                _ => None,
            },
            crate::llm::types::Message::ToolResult(result) => {
                result.content.iter().find_map(|block| match block {
                    crate::llm::types::Content::Image(image) => Some(image.clone()),
                    _ => None,
                })
            }
            _ => None,
        })
        .expect("projected image");
    assert_eq!(projected_image.mime_type, "image/webp");
    let webp = crate::image::decode_base64(&projected_image.data).unwrap();
    assert_eq!(&webp[..4], b"RIFF");
    assert_eq!(&webp[8..12], b"WEBP");
    let _ = std::fs::remove_dir_all(paths.home.parent().unwrap());
}

#[test]
fn context_budget_trims_model_request_but_keeps_visible_history() {
    let (paths, workspace) = temp_workspace("budget");
    let seen = Arc::new(Mutex::new(Vec::<Vec<String>>::new()));
    let seen_step = seen.clone();
    let script = FauxScript::new();
    script.set_responses(vec![
        // Empty summary reply: automatic compaction fails and the request falls back to
        // trimming the oldest turns to fit the budget.
        crate::llm::providers::faux::FauxStep::text(""),
        crate::llm::providers::faux::FauxStep::factory(move |ctx| {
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
                .collect();
            if let Ok(mut slot) = seen_step.lock() {
                slot.push(user_texts);
            }
            crate::llm::providers::faux::faux_assistant_message(
                "TRIMMED REPLY",
                crate::llm::types::StopReason::Stop,
            )
        }),
    ]);
    let provider = FauxProvider::new(script);
    let model = provider.default_model().clone();
    let key = format!("{}/{}", model.provider, model.id);
    let binding = RunBinding {
        provider,
        model,
        thinking_level: crate::llm::ThinkingLevel::Off,
    };
    let (service, rx) = service_with(&paths, binding);

    let old_text = format!("OLD {}", "x".repeat(200_000));
    let history = vec![
        AgentMessage::User(crate::llm::types::UserMessage::new(
            crate::llm::types::UserContent::Text(crate::prompt::wrap_user_query(&old_text, false)),
            1,
        )),
        AgentMessage::Assistant(Box::new(crate::llm::providers::faux::faux_assistant_message(
            "OLD ANSWER",
            crate::llm::types::StopReason::Stop,
        ))),
        AgentMessage::User(crate::llm::types::UserMessage::new(
            crate::llm::types::UserContent::Text(crate::prompt::wrap_user_query(
                "recent question",
                false,
            )),
            3,
        )),
        AgentMessage::Assistant(Box::new(crate::llm::providers::faux::faux_assistant_message(
            "recent answer",
            crate::llm::types::StopReason::Stop,
        ))),
    ];
    let mut config = AppConfig::default();
    config.context_window_by_model.insert(key, 32 * 1024);
    service
        .start_run(RunRequest {
            session_id: "s-budget".into(),
            workspace: workspace.clone(),
            history: history.clone(),
            text: "latest prompt".into(),
            images: Vec::new(),
            config,
            model_config: SessionModelConfig::default(),
            mcp_overrides: Default::default(),
            disabled_skills: Vec::new(),
            mode: Default::default(),
            mode_state: Default::default(),
        })
        .unwrap();
    let events = wait_finished(&rx, Duration::from_secs(10), |_| {});
    let finished = events
        .iter()
        .rev()
        .find_map(|event| match event {
            UiEvent::RunFinished {
                messages, error, ..
            } => Some((messages.clone(), error.clone())),
            _ => None,
        })
        .expect("run finished");
    assert!(finished.1.is_none(), "{:?}", finished.1);

    // The model request dropped the oversized old turn but kept the recent one.
    let requests = seen.lock().unwrap();
    assert_eq!(requests.len(), 1);
    assert_eq!(
        requests[0]
            .iter()
            .map(|text| crate::prompt::unwrap_user_query(text).0.to_string())
            .collect::<Vec<_>>(),
        vec!["recent question".to_string(), "latest prompt".to_string()]
    );

    // Non-empty history: the visible transcript is the whole history plus the new turn.
    let messages = finished.0;
    assert_eq!(messages.len(), history.len() + 2);
    assert_eq!(user_text(&messages[0]), old_text);
    assert_eq!(user_text(&messages[4]), "latest prompt");
    assert_eq!(assistant_text(messages.last().unwrap()), "TRIMMED REPLY");
    let _ = std::fs::remove_dir_all(paths.home.parent().unwrap());
}

#[test]
fn context_budget_trims_tool_loop_steps_within_one_turn() {
    let (paths, workspace) = temp_workspace("budget-tool-loop");
    let seen = Arc::new(Mutex::new(Vec::<Vec<String>>::new()));
    let seen_step = seen.clone();
    let script = FauxScript::new();
    let big_result = "result line\n".repeat(12_000);
    let mut steps: Vec<crate::llm::providers::faux::FauxStep> = Vec::new();
    for _ in 0..8 {
        steps.push(crate::llm::providers::faux::FauxStep::tool_call(
            "read",
            serde_json::json!({"path": "a.rs"}),
        ));
    }
    steps.push(crate::llm::providers::faux::FauxStep::factory(move |ctx| {
        let tool_results: Vec<String> = ctx
            .messages
            .iter()
            .filter_map(|message| match message {
                crate::llm::types::Message::ToolResult(result) => Some(format!(
                    "{}:{}",
                    result.tool_call_id,
                    crate::llm::types::Content::text_only(&result.content, "\n").len()
                )),
                _ => None,
            })
            .collect();
        if let Ok(mut slot) = seen_step.lock() {
            slot.push(tool_results);
        }
        crate::llm::providers::faux::faux_assistant_message(
            "TOOL LOOP DONE",
            crate::llm::types::StopReason::Stop,
        )
    }));
    script.set_responses(steps);
    // A workspace file the read tool returns in full (large enough to blow the budget).
    std::fs::write(workspace.join("a.rs"), &big_result).unwrap();

    let provider = FauxProvider::new(script);
    let model = provider.default_model().clone();
    let key = format!("{}/{}", model.provider, model.id);
    let binding = RunBinding {
        provider,
        model,
        thinking_level: crate::llm::ThinkingLevel::Off,
    };
    let (service, rx) = service_with(&paths, binding);
    let mut config = AppConfig::default();
    // 8 tool results (~6K tokens each) exceed the 32K budget, so older steps must be dropped.
    config.context_window_by_model.insert(key, 32 * 1024);
    service
        .start_run(RunRequest {
            session_id: "s-tool-loop".into(),
            workspace: workspace.clone(),
            history: Vec::new(),
            text: "read the file a few times".into(),
            images: Vec::new(),
            config,
            model_config: SessionModelConfig::default(),
            mcp_overrides: Default::default(),
            disabled_skills: Vec::new(),
            mode: Default::default(),
            mode_state: Default::default(),
        })
        .unwrap();
    let events = wait_finished(&rx, Duration::from_secs(15), |_| {});
    let finished = events
        .iter()
        .rev()
        .find_map(|event| match event {
            UiEvent::RunFinished {
                messages, error, ..
            } => Some((messages.clone(), error.clone())),
            _ => None,
        })
        .expect("run finished");
    assert!(finished.1.is_none(), "{:?}", finished.1);
    let requests = seen.lock().unwrap();
    // The final request must not carry every accumulated tool result: older steps were
    // trimmed even though the turn never had a second User boundary.
    let final_request = requests.last().expect("inspected request");
    assert!(
        final_request.len() < 8,
        "tool loop request should be trimmed inside the budget, got {} tool results: {:?}",
        final_request.len(),
        final_request
    );
    // Faux IDs are process-global, so other tests can allocate IDs between these calls.
    let newest = finished
        .0
        .iter()
        .rev()
        .find_map(|msg| match msg {
            AgentMessage::ToolResult(result) => Some(result.tool_call_id.as_str()),
            _ => None,
        })
        .expect("newest tool result");
    assert!(
        final_request
            .last()
            .is_some_and(|entry| entry.starts_with(&format!("{newest}:"))),
        "newest tool result missing from the final request: {final_request:?}"
    );
    // The visible transcript still contains everything the model produced.
    let tool_results = finished
        .0
        .iter()
        .filter(|message| matches!(message, AgentMessage::ToolResult(_)))
        .count();
    assert_eq!(tool_results, 8);
    let _ = std::fs::remove_dir_all(paths.home.parent().unwrap());
}

#[test]
fn compact_session_summarizes_transcript_into_checkpoint_message() {
    use crate::llm::providers::faux::{faux_assistant_message, FauxStep};
    use crate::llm::types::Message;

    let (paths, workspace) = temp_workspace("compact");
    let script = FauxScript::new();
    let (prompt_tx, prompt_rx) = std::sync::mpsc::channel();
    script.set_responses(vec![FauxStep::factory(move |ctx| {
        if let [Message::User(user)] = ctx.messages.as_slice() {
            let _ = prompt_tx.send(crate::session::user_message_text(user));
        }
        faux_assistant_message(
            "## 目标\n完成 /compact\n\n## 关键上下文\n- src/main.rs",
            StopReason::Stop,
        )
    })]);
    let binding = faux_binding(script);
    let (service, rx) = service_with(&paths, binding);
    let mut messages = Vec::new();
    for question in ["fix build", "check parser", "use option two"] {
        messages.push(AgentMessage::User(UserMessage::new(
            UserContent::Text(crate::prompt::wrap_user_query(question, false)),
            1,
        )));
        let mut reply = crate::llm::types::AssistantMessage::empty(
            crate::llm::Api::OpenaiCompletions,
            "faux",
            "faux-model",
            2,
        );
        reply.stop_reason = StopReason::Stop;
        reply.content = vec![crate::llm::types::Content::text("reply")];
        messages.push(AgentMessage::Assistant(Box::new(reply)));
    }
    service
        .compact_session(CompactionRequest {
            session_id: "s-compact".into(),
            workspace: workspace.clone(),
            messages,
            config: AppConfig::default(),
            mcp_overrides: Default::default(),
            goal: Some("修复构建".into()),
            instructions: Some("保留文件路径".into()),
            auto: false,
        })
        .unwrap();
    let mut started = false;
    loop {
        match rx.recv_timeout(Duration::from_secs(5)).unwrap() {
            UiEvent::CompactionStarted { session_id, auto } => {
                assert_eq!(session_id, "s-compact");
                assert!(!auto);
                started = true;
            }
            UiEvent::Compacted {
                session_id,
                messages,
                before_tokens,
                after_tokens,
                error,
                auto,
                ..
            } => {
                assert_eq!(session_id, "s-compact");
                assert!(!auto);
                assert!(error.is_none());
                let compacted = messages.expect("compacted messages");
                // Visible history is preserved and the summary is appended as a marker.
                assert_eq!(compacted.len(), 7);
                assert!(user_text(&compacted[0]).contains("fix build"));
                assert!(crate::compact::is_compaction_summary(&compacted[6]));
                assert!(
                    crate::compact::compaction_summary_text(&compacted[6]).contains("src/main.rs")
                );
                assert!(before_tokens > 0);
                assert!(after_tokens > 0);
                break;
            }
            other => panic!("unexpected compaction event: {other:?}"),
        }
    }
    assert!(started, "compaction should announce that it started");
    let prompt = prompt_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    assert!(prompt.contains("fix build"));
    assert!(!prompt.contains("check parser"));
    assert!(!prompt.contains("use option two"));
    // Compacting again without new messages after the summary has nothing to summarize.
    let err = service
        .compact_session(CompactionRequest {
            session_id: "s-compact".into(),
            workspace: workspace.clone(),
            messages: vec![crate::compact::compaction_summary_message(
                "summary",
                serde_json::json!({}),
                1,
            )],
            config: AppConfig::default(),
            mcp_overrides: Default::default(),
            goal: None,
            instructions: None,
            auto: false,
        })
        .unwrap_err();
    assert!(err.contains("没有可压缩"), "unexpected error: {err}");

    // A running session cannot be compacted.
    let slow = faux_binding(
        FauxScript::new()
            .with_tokens_per_second(15.0)
            .with_text("slow ".repeat(20)),
    );
    let (busy, _): (AgentService, Receiver<UiEvent>) = service_with(&paths, slow);
    start(&busy, &workspace, "s-busy", "hello", Vec::new());
    let err = busy
        .compact_session(CompactionRequest {
            session_id: "s-busy".into(),
            workspace: workspace.clone(),
            messages: vec![],
            config: AppConfig::default(),
            mcp_overrides: Default::default(),
            goal: None,
            instructions: None,
            auto: false,
        })
        .unwrap_err();
    assert!(err.contains("正在运行"), "unexpected error: {err}");
    let _ = busy.abort("s-busy");
    let _ = std::fs::remove_dir_all(paths.home.parent().unwrap());
}
