//! Title generation runs independently of the main turn.

use super::*;

/// Test wrapper around two faux scripts: requests that carry the rename template (the
/// `<user_message>` marker) go to `title`, everything else to `main`. Its id is not `faux`,
/// so the automatic title request is enabled.
struct TitleAwareProvider {
    main: Arc<FauxProvider>,
    title: Arc<FauxProvider>,
}

#[async_trait::async_trait]
impl crate::llm::Provider for TitleAwareProvider {
    fn id(&self) -> &str {
        "title-aware-test"
    }
    fn models(&self) -> &[crate::llm::Model] {
        self.main.models()
    }
    async fn stream_simple(
        &self,
        model: &crate::llm::Model,
        ctx: &crate::llm::types::Context,
        opts: &crate::llm::provider::SimpleStreamOptions,
    ) -> crate::llm::AssistantMessageEventStream {
        let is_title = ctx.messages.iter().any(|message| match message {
            crate::llm::types::Message::User(user) => match &user.content {
                crate::llm::types::UserContent::Text(text) => {
                    text.contains("<user_message>") || text.starts_with("CUSTOM RENAME")
                }
                _ => false,
            },
            _ => false,
        });
        if is_title {
            self.title.stream_simple(model, ctx, opts).await
        } else {
            self.main.stream_simple(model, ctx, opts).await
        }
    }
}

fn title_aware_binding(main_script: FauxScript, title_script: FauxScript) -> RunBinding {
    let main = FauxProvider::new(main_script);
    let model = main.default_model().clone();
    let title = FauxProvider::new(title_script);
    let provider = Arc::new(TitleAwareProvider { main, title });
    RunBinding {
        provider,
        model,
        thinking_level: crate::llm::ThinkingLevel::Off,
    }
}

#[test]
fn new_session_gets_an_auto_title_from_the_rename_prompt_template() {
    let (paths, workspace) = temp_workspace("auto-title");
    // Save the new session first, as the daemon does on StartRun.
    let store = crate::session::SessionStore::from_paths(&paths);
    let mut session = crate::session::Session::new(&workspace);
    session.id = "s-title".into();
    store.save(&mut session).unwrap();

    let seen = Arc::new(Mutex::new(Vec::<String>::new()));
    let seen_step = seen.clone();
    let title_script = FauxScript::new();
    title_script.set_responses(vec![crate::llm::providers::faux::FauxStep::factory(
        move |ctx| {
            let text = ctx
                .messages
                .iter()
                .find_map(|message| match message {
                    crate::llm::types::Message::User(user) => match &user.content {
                        crate::llm::types::UserContent::Text(text) => Some(text.clone()),
                        _ => None,
                    },
                    _ => None,
                })
                .unwrap_or_default();
            if let Ok(mut slot) = seen_step.lock() {
                slot.push(text);
            }
            crate::llm::providers::faux::faux_assistant_message("修复登录 bug", StopReason::Stop)
        },
    )]);
    let binding = title_aware_binding(FauxScript::new().with_text("MAIN REPLY"), title_script);
    let (tx, rx) = channel();
    let service = AgentService::with_resolver(
        paths.clone(),
        move |event| {
            let _ = tx.send(event);
        },
        move |_| Ok(binding.clone()),
    )
    .unwrap();
    start(
        &service,
        &workspace,
        "s-title",
        "login is broken after the upgrade",
        Vec::new(),
    );
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut title_event = None;
    while Instant::now() < deadline && title_event.is_none() {
        match rx.recv_timeout(Duration::from_millis(200)) {
            Ok(UiEvent::SessionTitleUpdated {
                session_id,
                title,
                fallback,
            }) => {
                assert_eq!(session_id, "s-title");
                assert_eq!(title, "修复登录 bug");
                assert_eq!(
                    fallback,
                    crate::util::title_from_prompt("login is broken after the upgrade")
                );
                title_event = Some(title);
            }
            Ok(_) => {}
            Err(_) => continue,
        }
    }
    assert!(title_event.is_some(), "auto title event should be emitted");
    let prompts = seen.lock().unwrap();
    assert_eq!(prompts.len(), 1);
    assert!(prompts[0].contains("login is broken after the upgrade"));
    assert!(prompts[0].contains("<user_message>"));
    let _ = std::fs::remove_dir_all(paths.home.parent().unwrap());
}

#[test]
fn new_session_auto_title_uses_the_editable_rename_markdown() {
    let (paths, workspace) = temp_workspace("auto-title-md");
    std::fs::create_dir_all(&paths.home).unwrap();
    std::fs::write(
        crate::title::user_rename_template_file(&paths),
        "CUSTOM RENAME\n{{prompt}}\n",
    )
    .unwrap();
    let store = crate::session::SessionStore::from_paths(&paths);
    let mut session = crate::session::Session::new(&workspace);
    session.id = "s-title-md".into();
    store.save(&mut session).unwrap();
    let seen = Arc::new(Mutex::new(Vec::<String>::new()));
    let seen_step = seen.clone();
    let title_script = FauxScript::new();
    title_script.set_responses(vec![crate::llm::providers::faux::FauxStep::factory(
        move |ctx| {
            let text = ctx
                .messages
                .iter()
                .find_map(|message| match message {
                    crate::llm::types::Message::User(user) => match &user.content {
                        crate::llm::types::UserContent::Text(text) => Some(text.clone()),
                        _ => None,
                    },
                    _ => None,
                })
                .unwrap_or_default();
            if let Ok(mut slot) = seen_step.lock() {
                slot.push(text);
            }
            crate::llm::providers::faux::faux_assistant_message("CUSTOM TITLE", StopReason::Stop)
        },
    )]);
    let binding = title_aware_binding(FauxScript::new().with_text("OK"), title_script);
    let (tx, rx) = channel();
    let service = AgentService::with_resolver(
        paths.clone(),
        move |event| {
            let _ = tx.send(event);
        },
        move |_| Ok(binding.clone()),
    )
    .unwrap();
    start(&service, &workspace, "s-title-md", "hello", Vec::new());
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut title = None;
    while Instant::now() < deadline && title.is_none() {
        if let Ok(UiEvent::SessionTitleUpdated { title: t, .. }) =
            rx.recv_timeout(Duration::from_millis(200))
        {
            title = Some(t);
        }
    }
    assert_eq!(title.as_deref(), Some("CUSTOM TITLE"));
    // The custom Markdown body is sent verbatim as the rename request prompt.
    let saved = seen.lock().unwrap();
    assert_eq!(saved.len(), 1);
    assert!(
        saved[0].starts_with("CUSTOM RENAME\nhello"),
        "{:?}",
        saved[0]
    );
    let _ = std::fs::remove_dir_all(paths.home.parent().unwrap());
}

#[test]
fn auto_title_skips_sessions_with_user_history_or_a_manual_title() {
    let (paths, workspace) = temp_workspace("auto-title-skip");
    let store = crate::session::SessionStore::from_paths(&paths);

    // Existing session with a user turn: the persisted title is the prompt fallback.
    let mut named = crate::session::Session::new(&workspace);
    named.id = "s-named".into();
    named.title = "我的任务".into();
    named.messages = vec![AgentMessage::User(crate::llm::types::UserMessage::new(
        crate::llm::types::UserContent::Text("old question".into()),
        1,
    ))];
    store.save(&mut named).unwrap();
    assert!(!crate::title::session_is_untitled(&paths, "s-named"));

    // A new session in the store is untitled until its first prompt sets a fallback.
    let mut fresh = crate::session::Session::new(&workspace);
    fresh.id = "s-fresh".into();
    store.save(&mut fresh).unwrap();
    assert!(crate::title::session_is_untitled(&paths, "s-fresh"));
    assert!(crate::title::session_is_untitled(&paths, "s-not-saved-yet"));

    let seen = Arc::new(Mutex::new(0usize));
    let seen_step = seen.clone();
    let title_script = FauxScript::new();
    title_script.set_responses(vec![crate::llm::providers::faux::FauxStep::factory(
        move |_| {
            *seen_step.lock().unwrap() += 1;
            crate::llm::providers::faux::faux_assistant_message("SHOULD NOT RUN", StopReason::Stop)
        },
    )]);
    let binding = title_aware_binding(FauxScript::new().with_text("OK"), title_script);
    let (tx, rx) = channel();
    let service = AgentService::with_resolver(
        paths.clone(),
        move |event| {
            let _ = tx.send(event);
        },
        move |_| Ok(binding.clone()),
    )
    .unwrap();
    // The session already has user history, so it is not a new session.
    start(
        &service,
        &workspace,
        "s-named",
        "follow up",
        vec![AgentMessage::User(crate::llm::types::UserMessage::new(
            crate::llm::types::UserContent::Text("old question".into()),
            1,
        ))],
    );
    let events = wait_finished(&rx, Duration::from_secs(10), |_| {});
    assert!(events
        .iter()
        .any(|event| matches!(event, UiEvent::RunFinished { .. })));
    std::thread::sleep(std::time::Duration::from_millis(150));
    assert_eq!(
        *seen.lock().unwrap(),
        0,
        "no title request for an existing session"
    );
    let _ = std::fs::remove_dir_all(paths.home.parent().unwrap());
}

#[test]
fn auto_title_request_uses_a_fresh_attempt_without_blocking_the_main_turn() {
    let (paths, workspace) = temp_workspace("auto-title-attempts");
    let store = crate::session::SessionStore::from_paths(&paths);
    let mut session = crate::session::Session::new(&workspace);
    session.id = "s-title-attempts".into();
    store.save(&mut session).unwrap();

    // The title request shares the run's provider/model with the main turn; the main script
    // must still answer the main turn and the title script its own request. The title
    // request carries no tools.
    let seen_tools: Arc<Mutex<Vec<usize>>> = Arc::new(Mutex::new(Vec::new()));
    let seen_step = seen_tools.clone();
    let title_script = FauxScript::new();
    title_script.set_responses(vec![crate::llm::providers::faux::FauxStep::factory(
        move |ctx| {
            if let Ok(mut slot) = seen_step.lock() {
                slot.push(ctx.tools.len());
            }
            crate::llm::providers::faux::faux_assistant_message("新标题", StopReason::Stop)
        },
    )]);
    let binding = {
        let main = FauxProvider::new(FauxScript::new().with_text("MAIN REPLY"));
        let model = main.default_model().clone();
        let title = FauxProvider::new(title_script);
        let provider: Arc<dyn crate::llm::Provider> = Arc::new(TitleAwareProvider { main, title });
        RunBinding {
            provider,
            model,
            thinking_level: crate::llm::ThinkingLevel::Off,
        }
    };
    let (tx, rx) = channel();
    let service = AgentService::with_resolver(
        paths.clone(),
        move |event| {
            let _ = tx.send(event);
        },
        move |_| Ok(binding.clone()),
    )
    .unwrap();
    start(
        &service,
        &workspace,
        "s-title-attempts",
        "给新会话起个名字",
        Vec::new(),
    );
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut title = None;
    let mut finished = false;
    while Instant::now() < deadline && (!finished || title.is_none()) {
        let Ok(event) = rx.recv_timeout(Duration::from_millis(200)) else {
            continue;
        };
        match event {
            UiEvent::SessionTitleUpdated { title: t, .. } => title = Some(t),
            UiEvent::RunFinished { .. } => finished = true,
            _ => {}
        }
    }
    assert!(finished, "main turn should finish");
    assert_eq!(title.as_deref(), Some("新标题"));
    assert_eq!(
        *seen_tools.lock().unwrap(),
        vec![0],
        "title request has no tools"
    );
    let _ = std::fs::remove_dir_all(paths.home.parent().unwrap());
}
