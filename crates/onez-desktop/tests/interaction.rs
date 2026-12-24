//! Real interaction tests through CPUI's test harness: typing, Enter, slash completion
//! and the fork button.

#![allow(clippy::field_reassign_with_default)]

use std::fs;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use cpui::{Key, Shortcut};
use cpui_test::{Harness, Role, Setup};
use rpi_ai::providers::faux::{FauxProvider, FauxScript};
use rpi_ai::ThinkingLevel;
use onez_core::agent::RunBinding;
use onez_core::config::{AppConfig, PresetLevel, ProviderForm, ProviderModelForm, TaskPreset};
use onez_core::session::Session;
use onez_core::skills::{create_skill, SkillScope};
use onez_core::types::{
    AgentEvent, AgentMessage, Api, AssistantMessage, Content, StopReason, ToolCall, ToolCallType,
    ToolResultMessage, ToolResultRole, UserContent, UserMessage,
};
use onez_core::{AppPaths, SessionStore, UiEvent};
use onez_desktop::app::{
    AppEvent, McpProbeState, Page, ProviderFormEdit, RightTab, OnezApp, RunUi, SessionStatus,
    SidebarMode, ToolStatus, ToolUi,
};

fn temp_root(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "onez-desktop-ui-{tag}-{}",
        onez_core::util::new_id("t")
    ));
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn setup(tag: &str, with_session: bool) -> (PathBuf, AppPaths) {
    let root = temp_root(tag);
    let home = root.join("home");
    let workspace = root.join("project");
    fs::create_dir_all(&workspace).unwrap();
    fs::write(workspace.join("README.md"), "hello from readme").unwrap();
    let paths = AppPaths::at(&home);
    create_skill(
        &workspace.join(".agents/skills"),
        "code-review",
        "Review changes for bugs",
        "Review the diff carefully.",
    )
    .unwrap();
    create_skill(
        &workspace.join(".agents/skills"),
        "ui-polish",
        "Polish the interface",
        "Polish spacing and colors.",
    )
    .unwrap();
    create_skill(
        &paths.user_skills_dir(),
        "commit-message",
        "Write a commit message",
        "Summarize the staged diff.",
    )
    .unwrap();

    let mut config = AppConfig::default();
    config.user_name = "tester".into();
    config.add_workspace(&workspace);
    config.last_workspace = Some(workspace.to_string_lossy().to_string());
    // A model that never resolves, so sending fails fast without touching the network.
    config.default_provider = None;
    config.default_model = Some("missing-model-for-tests".into());

    if with_session {
        let store = SessionStore::from_paths(&paths);
        let mut session = Session::new(&workspace);
        session.title = "Existing task".into();
        let mut assistant = AssistantMessage::empty(Api::OpenaiCompletions, "p", "m", 2);
        assistant.content = vec![Content::text("first answer")];
        assistant.stop_reason = StopReason::Stop;
        let mut second = AssistantMessage::empty(Api::OpenaiCompletions, "p", "m", 4);
        second.content = vec![Content::text("second answer")];
        second.stop_reason = StopReason::Stop;
        session.messages = vec![
            AgentMessage::User(UserMessage::new(
                UserContent::Text("first question".into()),
                1,
            )),
            AgentMessage::Assistant(Box::new(assistant)),
            AgentMessage::User(UserMessage::new(
                UserContent::Text("second question".into()),
                3,
            )),
            AgentMessage::Assistant(Box::new(second)),
        ];
        store.save(&mut session).unwrap();
        config.last_session = Some(session.id.clone());
    }
    config.save(&paths).unwrap();
    (root, paths)
}

#[test]
fn typing_and_pressing_enter_sends_and_shows_config_errors() {
    let (root, paths) = setup("enter", false);
    let mut harness = Harness::with(Setup::new().size(1280, 820), OnezApp::new(paths));
    // Welcome screen: one message input.
    harness.click(Role::MultilineTextInput, "输入消息");
    harness.type_text("inspect this repo");
    assert_eq!(harness.app.input, "inspect this repo");

    // Shift+Enter is not handled by the app: it inserts a newline in the textarea.
    harness.hold_shift(true);
    harness.key(Key::Enter);
    harness.hold_shift(false);
    assert!(
        harness.app.session.is_none(),
        "Shift+Enter must not send the message"
    );

    harness.key(Key::Enter);
    assert_eq!(harness.app.input, "", "Enter sends and clears the composer");
    let session_id = harness
        .app
        .session
        .as_ref()
        .expect("a session is created for the task")
        .id
        .clone();

    // The missing model fails fast; pump frames until the failure reaches the UI.
    let deadline = Instant::now() + Duration::from_secs(8);
    while Instant::now() < deadline {
        harness.frame();
        if harness.app.run_errors.contains_key(&session_id)
            && !harness.app.runs.contains_key(&session_id)
        {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(
        harness.app.run_errors.contains_key(&session_id),
        "model resolution error should be recorded: {:?}",
        harness.app.run_errors
    );
    assert!(!harness.app.is_running(&session_id));
    // The error banner is rendered in the conversation view.
    harness.frame();
    assert!(harness.find(Role::Label, "运行未完成").is_some());
    let _ = fs::remove_dir_all(root);
}

#[test]
fn turn_started_prompt_is_not_duplicated_by_agent_echo() {
    let (root, paths) = setup("turn-echo", false);
    let workspace = root.join("project");
    let mut harness = Harness::with(Setup::new().size(1280, 820), OnezApp::new(paths));
    let session = Session::new(&workspace);
    let session_id = session.id.clone();
    harness.app.session = Some(session);
    {
        let mut events = harness.app.events.lock().unwrap();
        events.push_back(AppEvent::Ui(UiEvent::TurnStarted {
            session_id: session_id.clone(),
            text: "分析这个工程".into(),
        }));
        // The agent loop echoes the prompt as a user MessageEnd with its own timestamp.
        events.push_back(AppEvent::Ui(UiEvent::Agent {
            session_id,
            event: AgentEvent::MessageEnd {
                message_id: None,
                message: AgentMessage::User(UserMessage::new(
                    UserContent::Text("分析这个工程".into()),
                    1,
                )),
            },
        }));
    }
    harness.frame();
    assert_eq!(
        user_texts(&harness.app),
        vec!["分析这个工程".to_string()],
        "the turn prompt must appear exactly once"
    );
    let _ = fs::remove_dir_all(root);
}

#[test]
fn slash_completion_accepts_a_skill_with_enter() {
    let (root, paths) = setup("slash", false);
    let mut harness = Harness::with(Setup::new().size(1280, 820), OnezApp::new(paths));
    harness.click(Role::MultilineTextInput, "输入消息");
    harness.type_text("/");
    let names: Vec<String> = harness
        .app
        .slash_matches()
        .into_iter()
        .map(|entry| entry.name().to_string())
        .collect();
    assert!(names.contains(&"goal".to_string()));
    assert!(names.contains(&"compact".to_string()));
    assert_eq!(
        names
            .iter()
            .filter(|name| matches!(name.as_str(), "code-review" | "ui-polish" | "commit-message"))
            .count(),
        3,
        "all skills are listed next to built-in commands"
    );

    // Narrow the list, then accept the first match with Enter.
    harness.type_text("ui");
    let names: Vec<String> = harness
        .app
        .slash_matches()
        .into_iter()
        .map(|entry| entry.name().to_string())
        .collect();
    assert_eq!(names, vec!["ui-polish".to_string()]);
    harness.key(Key::Enter);
    assert_eq!(harness.app.input, "/ui-polish ");
    assert!(harness.app.active_skill_hint().is_some());

    harness.type_text("the settings page");
    assert_eq!(harness.app.input, "/ui-polish the settings page");
    // The slash popup closed once arguments were typed.
    assert!(harness.app.slash_matches().is_empty());

    // Sending uses the display text for the title and expands the skill for the agent.
    harness.key(Key::Enter);
    assert_eq!(harness.app.input, "");
    let session_id = harness.app.session.as_ref().unwrap().id.clone();
    let deadline = Instant::now() + Duration::from_secs(8);
    while Instant::now() < deadline {
        harness.frame();
        if harness.app.run_errors.contains_key(&session_id) {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let _ = fs::remove_dir_all(root);
}

#[test]
fn goal_command_sets_shows_and_clears_session_goal() {
    let (root, paths) = setup("goal-command", false);
    let mut harness = Harness::with(Setup::new().size(1280, 820), OnezApp::new(paths.clone()));
    harness.frame();
    harness.click(Role::MultilineTextInput, "输入消息");
    harness.type_text("/goal 重构错误处理");
    harness.key(Key::Enter);
    let session = harness.app.session.as_ref().expect("goal creates a session");
    let session_id = session.id.clone();
    assert_eq!(session.goal.as_deref(), Some("重构错误处理"));
    let saved = harness.app.store.load(&session_id).expect("persisted session");
    assert_eq!(saved.goal.as_deref(), Some("重构错误处理"));

    harness.frame();
    let labels: Vec<String> = harness
        .all(Role::Label)
        .into_iter()
        .filter_map(|element| element.name().map(str::to_string))
        .collect();
    assert!(
        labels.iter().any(|label| label == "重构错误处理"),
        "the goal banner shows the active goal: {labels:?}"
    );
    assert!(harness.find(Role::Button, "清除会话目标").is_some());

    harness.click(Role::MultilineTextInput, "输入消息");
    harness.type_text("/goal clear");
    harness.key(Key::Enter);
    let session = harness.app.session.as_ref().unwrap();
    assert!(session.goal.is_none());
    let saved = harness.app.store.load(&session_id).unwrap();
    assert!(saved.goal.is_none());
    harness.frame();
    assert!(harness.find(Role::Button, "清除会话目标").is_none());
    let _ = fs::remove_dir_all(root);
}

#[test]
fn goal_is_cleared_after_a_successful_run() {
    let (root, paths) = setup("goal-auto-clear", false);
    let script = FauxScript::new().with_text("GOAL DONE");
    let app = app_with_faux(paths.clone(), script);
    let mut harness = Harness::with(Setup::new().size(1280, 820), app);
    harness.frame();
    harness.click(Role::MultilineTextInput, "输入消息");
    harness.type_text("/goal 重构错误处理");
    harness.key(Key::Enter);
    let session_id = harness
        .app
        .session
        .as_ref()
        .expect("goal creates a session")
        .id
        .clone();
    assert!(harness
        .app
        .session
        .as_ref()
        .is_some_and(|session| session.goal.is_some()));

    harness.click(Role::MultilineTextInput, "输入消息");
    harness.type_text("do the work");
    harness.key(Key::Enter);
    assert!(
        pump(&mut harness, Duration::from_secs(8), |app| {
            !app.is_running(&session_id)
                && last_assistant_text(app).contains("GOAL DONE")
                && app
                    .session
                    .as_ref()
                    .is_some_and(|session| session.goal.is_none())
        }),
        "the goal should be auto-cleared after the model finishes its reply"
    );
    let saved = harness.app.store.load(&session_id).expect("persisted session");
    assert!(
        saved.goal.is_none(),
        "the cleared goal must also be persisted: {:?}",
        saved.goal
    );
    harness.frame();
    assert!(
        harness.find(Role::Button, "清除会话目标").is_none(),
        "goal banner should disappear after the run completes"
    );
    let _ = fs::remove_dir_all(root);
}

#[test]
fn mode_selector_locks_once_conversation_has_messages() {
    use onez_core::WorkMode;

    let (root, paths) = setup("mode-lock", false);
    let script = FauxScript::new().with_text("DONE");
    let app = app_with_faux(paths, script);
    let mut harness = Harness::with(Setup::new().size(1280, 820), app);
    harness.frame();

    // Before the first message, the mode selector opens and switches modes freely.
    assert!(!harness.app.mode_locked());
    assert_eq!(harness.app.current_mode(), WorkMode::Collab);
    harness.click(Role::Button, "人机协作");
    harness.frame();
    assert!(harness.find(Role::MenuItemCheckBox, "PTC").is_some());
    let blank = harness
        .find(Role::MenuItemCheckBox, "空白")
        .expect("blank mode menu item");
    harness.click_at(blank.center());
    harness.frame();
    assert_eq!(harness.app.current_mode(), WorkMode::Blank);

    // Send a message; once the conversation starts, the mode selector locks like the workspace.
    harness.click(Role::MultilineTextInput, "输入消息");
    harness.type_text("hello");
    harness.key(Key::Enter);
    let id = harness.app.session.as_ref().unwrap().id.clone();
    assert!(pump(&mut harness, Duration::from_secs(8), |app| {
        !app.is_running(&id) && last_assistant_text(app).contains("DONE")
    }));
    assert!(harness.app.mode_locked());
    harness.click(Role::Button, "空白");
    harness.frame();
    assert!(
        harness.find(Role::MenuItemCheckBox, "人机协作").is_none(),
        "locked mode button must not open the dropdown menu"
    );
    assert_eq!(harness.app.current_mode(), WorkMode::Blank);
    drop(harness);
    let _ = fs::remove_dir_all(root);
}

#[test]
fn compact_command_replaces_context_with_summary_and_continues() {
    let (root, paths) = setup("compact-command", false);
    let script = FauxScript::new()
        .with_text("FIRST REPLY")
        .with_text("SECOND REPLY")
        .with_text("THIRD REPLY")
        .with_text("## 目标\n- 保留 README 路径的压缩摘要")
        .with_text("AFTER COMPACT REPLY")
        .with_text("## 目标\n- 第二次压缩摘要");
    let app = app_with_faux(paths.clone(), script);
    let mut harness = Harness::with(Setup::new().size(1280, 900), app);
    harness.frame();
    harness.click(Role::MultilineTextInput, "输入消息");
    harness.type_text("first question");
    harness.key(Key::Enter);
    let session_id = harness
        .app
        .session
        .as_ref()
        .expect("sending creates a session")
        .id
        .clone();
    assert!(
        pump(&mut harness, Duration::from_secs(8), |app| {
            !app.is_running(&session_id) && last_assistant_text(app).contains("FIRST REPLY")
        }),
        "first turn should finish"
    );
    for (question, reply) in [
        ("second question", "SECOND REPLY"),
        ("third question", "THIRD REPLY"),
    ] {
        harness.click(Role::MultilineTextInput, "输入消息");
        harness.type_text(question);
        harness.key(Key::Enter);
        assert!(pump(&mut harness, Duration::from_secs(8), |app| {
            !app.is_running(&session_id) && last_assistant_text(app).contains(reply)
        }));
    }

    harness.click(Role::MultilineTextInput, "输入消息");
    harness.type_text("/compact 保留文件路径");
    harness.key(Key::Enter);
    assert!(
        harness.app.compacting.contains(&session_id)
            || harness
                .app
                .session
                .as_ref()
                .is_some_and(|session| session
                    .messages
                    .iter()
                    .any(onez_core::compact::is_compaction_summary)),
        "/compact should start compaction or finish immediately"
    );
    assert!(
        pump(&mut harness, Duration::from_secs(8), |app| {
            !app.compacting.contains(&session_id)
                && app.session.as_ref().is_some_and(|session| {
                    matches!(
                        session.messages.last(),
                        Some(message) if onez_core::compact::is_compaction_summary(message)
                    )
                })
        }),
        "compaction should append a summary marker while keeping the visible transcript"
    );
    let session = harness.app.session.as_ref().unwrap();
    // context message + three user turns and their replies + compaction summary.
    assert_eq!(session.messages.len(), 8);
    let summary = onez_core::compact::compaction_summary_text(session.messages.last().unwrap());
    assert!(summary.contains("保留 README 路径的压缩摘要"), "{summary:?}");
    let saved = harness.app.store.load(&session_id).expect("persisted session");
    assert_eq!(saved.messages.len(), 8);
    assert!(onez_core::compact::is_compaction_summary(
        &saved.messages[7]
    ));
    assert_eq!(
        user_texts(&harness.app),
        vec!["first question", "second question", "third question"]
    );
    assert_eq!(
        onez_core::compact::active_context_messages(&saved.messages),
        [
            &saved.messages[0],
            &saved.messages[7],
            &saved.messages[3],
            &saved.messages[4],
            &saved.messages[5],
            &saved.messages[6],
        ]
    );
    assert!(
        onez_core::trace::summarize_session(&saved, None).input_tokens > 0,
        "lifetime usage totals are still derived from the preserved history"
    );

    harness.frame();
    let labels: Vec<String> = harness
        .all(Role::Label)
        .into_iter()
        .filter_map(|element| element.name().map(str::to_string))
        .collect();
    assert!(labels.iter().any(|label| label == "上下文已压缩"), "{labels:?}");
    assert!(
        labels.iter().any(|label| label == "first question"),
        "earlier questions stay visible after compaction: {labels:?}"
    );
    harness.click(Role::Button, "查看摘要");
    harness.frame();
    assert!(harness.find(Role::Button, "收起摘要").is_some());
    let raw_estimate = onez_core::session::context_tokens(
        &harness.app.session.as_ref().unwrap().messages,
        None,
    );
    let (used, _) = harness.app.context_usage();
    assert!(
        used > raw_estimate + 100,
        "post-compaction context estimate should include system prompt/tool overhead: {used} vs {raw_estimate}"
    );

    harness.click(Role::MultilineTextInput, "输入消息");
    harness.type_text("continue after compact");
    harness.key(Key::Enter);
    assert!(
        pump(&mut harness, Duration::from_secs(8), |app| {
            !app.is_running(&session_id) && last_assistant_text(app).contains("AFTER COMPACT REPLY")
        }),
        "the conversation should continue from the compacted summary"
    );
    let messages = &harness.app.session.as_ref().unwrap().messages;
    assert_eq!(messages.len(), 10);
    assert!(onez_core::compact::is_compaction_summary(&messages[7]));
    assert_eq!(
        user_texts(&harness.app),
        vec![
            "first question",
            "second question",
            "third question",
            "continue after compact"
        ]
    );

    // A later compaction summarizes only the active context and appends another marker; all
    // earlier messages stay visible.
    harness.click(Role::MultilineTextInput, "输入消息");
    harness.type_text("/compact ");
    harness.key(Key::Enter);
    assert!(
        pump(&mut harness, Duration::from_secs(8), |app| {
            !app.compacting.contains(&session_id)
                && app.session.as_ref().is_some_and(|session| {
                    session.messages.len() == 11
                        && onez_core::compact::compaction_summary_text(session.messages.last().unwrap())
                            .contains("第二次压缩摘要")
                })
        }),
        "the second compaction should append another summary marker"
    );
    let session = harness.app.session.as_ref().unwrap();
    assert_eq!(session.messages.len(), 11);
    assert!(onez_core::compact::is_compaction_summary(
        &session.messages[7]
    ));
    assert!(onez_core::compact::is_compaction_summary(
        &session.messages[10]
    ));
    assert_eq!(
        user_texts(&harness.app),
        vec![
            "first question",
            "second question",
            "third question",
            "continue after compact"
        ]
    );
    assert_eq!(
        onez_core::compact::active_context_messages(&session.messages),
        [
            &session.messages[0],
            &session.messages[10],
            &session.messages[5],
            &session.messages[6],
            &session.messages[8],
            &session.messages[9],
        ]
    );
    let fork = harness.app.store.fork_at_assistant(&session_id, 9).unwrap();
    let fork = harness.app.store.load(&fork.id).unwrap();
    assert_eq!(
        onez_core::compact::active_context_messages(&fork.messages),
        [
            &fork.messages[0],
            &fork.messages[7],
            &fork.messages[3],
            &fork.messages[4],
            &fork.messages[5],
            &fork.messages[6],
            &fork.messages[8],
            &fork.messages[9],
        ]
    );
    let _ = fs::remove_dir_all(root);
}

#[test]
fn image_attachment_is_picked_removed_sent_and_rendered() {
    let (root, paths) = setup("image-ui", false);
    let script = FauxScript::new().with_text("IMAGE REPLY");
    let mut harness = Harness::with(
        Setup::new().size(1280, 820),
        app_with_faux(paths, script),
    );
    harness.frame();
    assert!(harness.find(Role::Button, "添加图片").is_some());

    // The composer picker opens a multi-file image dialog.
    let out = harness.click(Role::Button, "添加图片");
    assert!(
        matches!(
            out.file_dialog,
            Some((_, dialog)) if dialog.kind == cpui::FileDialogKind::OpenFiles
                && dialog.title.as_deref() == Some("选择图片")
                && dialog.filters.iter().any(|filter| filter.extensions.contains(&"png".to_string()))
        ),
        "the add-image button should open an image picker"
    );
    harness.frame();

    // Attaching a file from disk shows a removable image link in the composer, using the
    // same hover/click behavior as transcript images.
    let png = onez_core::image::decode_base64(
        "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==",
    )
    .unwrap();
    let image_path = root.join("project").join("shot.png");
    fs::write(&image_path, &png).unwrap();
    harness.app.attach_image_file(&image_path).unwrap();
    harness.frame();
    assert_eq!(harness.app.pending_images.len(), 1);
    let pending_link = harness
        .find(Role::Button, "shot.png")
        .expect("the pending image is shown as a link");
    assert!(harness.find(Role::Button, "移除图片").is_some());

    // Hovering shows the details card and clicking opens the original in the inspector.
    harness.move_to(pending_link.center());
    harness.advance(Duration::from_millis(700));
    assert!(harness.find(Role::Image, "图片预览").is_some());
    assert!(harness.find(Role::Label, "来源：待发送").is_some());
    harness.click_at(pending_link.center());
    harness.frame();
    assert!(harness.app.inspector_open);
    assert_eq!(harness.app.right_tab, RightTab::Image);
    assert_eq!(harness.app.selected_image.as_ref().unwrap().label, "shot.png");
    harness.app.selected_image = None;
    harness.app.right_tab = RightTab::Overview;
    harness.app.inspector_open = false;
    harness.frame();

    // Removing clears the pending attachment.
    harness.click(Role::Button, "移除图片");
    harness.frame();
    assert!(harness.app.pending_images.is_empty());

    // Attach again and send with no text: images alone are a valid prompt.
    harness.app.attach_image_file(&image_path).unwrap();
    harness.frame();
    harness.click(Role::MultilineTextInput, "输入消息");
    harness.key(Key::Enter);
    let session_id = harness
        .app
        .session
        .as_ref()
        .expect("image prompt creates a session")
        .id
        .clone();
    assert!(
        harness.app.pending_images.is_empty(),
        "attachments clear once sent"
    );
    assert!(
        pump(&mut harness, Duration::from_secs(8), |app| {
            !app.is_running(&session_id)
                && last_assistant_text(app).contains("IMAGE REPLY")
        }),
        "the image turn should finish"
    );
    let session = harness.app.session.as_ref().unwrap();
    assert_eq!(session.title, "图片");
    let user = session
        .messages
        .iter()
        .find_map(|message| match message {
            AgentMessage::User(user) => Some(user),
            _ => None,
        })
        .expect("user message");
    let images = onez_core::session::user_message_images(user);
    assert_eq!(images.len(), 1);
    assert_eq!(images[0].mime_type, "image/png");
    let saved = harness.app.store.load(&session_id).expect("persisted session");
    let saved_user = saved
        .messages
        .iter()
        .find_map(|message| match message {
            AgentMessage::User(user) => Some(user),
            _ => None,
        })
        .expect("persisted user message");
    assert_eq!(onez_core::session::user_message_images(saved_user).len(), 1);

    harness.frame();
    let image_link = harness
        .find(Role::Button, "image.png")
        .expect("the sent image is shown in the transcript as a link");
    assert!(
        harness.find(Role::Image, "用户发送的图片").is_none(),
        "transcript images are links, not inline previews"
    );

    // Hovering shows the image details card, clicking selects it in the right inspector.
    harness.move_to(image_link.center());
    harness.advance(Duration::from_millis(700));
    assert!(harness.find(Role::Image, "图片预览").is_some());
    assert!(harness.find(Role::Label, "来源：用户发送").is_some());
    assert!(harness.find(Role::Label, "image.png").is_some());
    harness.click_at(image_link.center());
    harness.frame();
    assert!(harness.app.inspector_open);
    assert_eq!(harness.app.right_tab, RightTab::Image);
    assert!(
        harness.find(Role::Image, "右侧预览图片").is_some(),
        "clicking the link shows the image in the right inspector"
    );
    assert_eq!(harness.app.selected_image.as_ref().unwrap().label, "image.png");
    assert!(harness.find(Role::Label, "IMAGE REPLY").is_some());
    let _ = fs::remove_dir_all(root);
}

#[test]
fn provider_dialog_image_checkbox_saves_vision_input_modality() {
    let (root, paths) = setup("provider-image", false);
    let mut harness = Harness::with(Setup::new().size(1280, 820), OnezApp::new(paths.clone()));
    harness.app.navigate(Page::Settings);
    harness.app.provider_form = Some(ProviderFormEdit {
        editing: false,
        form: ProviderForm {
            id: "vision-provider".into(),
            name: "Vision".into(),
            api: "openai-completions".into(),
            base_url: "https://api.example.com/v1".into(),
            api_key: "sk-test".into(),
            models: vec![ProviderModelForm {
                id: "vision-model".into(),
                context_window: "128K".into(),
                thinking_levels: "off".into(),
                supports_images: false,
            }],
        },
        error: None,
    });
    harness.frame();
    harness.click(Role::CheckBox, "图片");
    harness.frame();
    assert!(
        harness
            .app
            .provider_form
            .as_ref()
            .is_some_and(|edit| edit.form.models[0].supports_images),
        "clicking the image checkbox updates the model form"
    );
    harness.click(Role::Button, "保存服务商");
    harness.frame();
    let saved = AppConfig::load_or_default(&paths);
    let def = &saved.models.providers["vision-provider"].models[0];
    assert_eq!(
        def.input,
        Some(vec!["text".to_string(), "image".to_string()]),
        "saved model definition declares image input"
    );
    // The form reopens with the checkbox still checked.
    assert!(
        saved
            .provider_form("vision-provider")
            .models[0]
            .supports_images
    );
    let _ = fs::remove_dir_all(root);
}

#[test]
fn skills_page_links_existing_folder_and_removes_link_without_touching_source() {
    let (root, paths) = setup("skill-link", false);
    let source = root.join("existing-skills").join("shared-review");
    fs::create_dir_all(&source).unwrap();
    fs::write(
        source.join("SKILL.md"),
        "---\nname: shared-review\ndescription: shared review skill\n---\n\ncheck carefully",
    )
    .unwrap();

    let app = OnezApp::new(paths.clone());
    let mut harness = Harness::with(Setup::new().size(1280, 820), app);
    harness.app.navigate(Page::Skills);
    harness.frame();

    // The old manual "新建技能" flow is replaced by folder linking.
    assert!(harness.find(Role::Button, "新建技能").is_none());
    assert!(harness.find(Role::Button, "添加技能").is_some());
    assert!(harness.find(Role::Button, "链接项目技能").is_some());
    assert!(harness.find(Role::Button, "链接用户技能").is_some());

    // Clicking the add / link buttons opens a native folder picker for the right scope.
    let out = harness.click(Role::Button, "添加技能");
    assert!(
        matches!(
            out.file_dialog,
            Some((_, dialog)) if dialog.kind == cpui::FileDialogKind::OpenFolder
                && dialog.title.as_deref() == Some("选择要链接的用户技能文件夹")
        ),
        "top add button should pick a folder for user skills"
    );
    harness.frame();
    let out = harness.click(Role::Button, "链接项目技能");
    assert!(
        matches!(
            out.file_dialog,
            Some((_, dialog)) if dialog.kind == cpui::FileDialogKind::OpenFolder
                && dialog.title.as_deref() == Some("选择要链接的项目技能文件夹")
        ),
        "project link button should pick a folder for project skills"
    );
    harness.frame();

    // The dialog result is handled by link_skill_folder; the skill appears as a link.
    let outcome = harness
        .app
        .link_skill_folder(&source, SkillScope::User)
        .expect("link existing skill folder");
    assert_eq!(outcome.linked, vec!["shared-review".to_string()]);
    harness.frame();
    assert!(harness.find(Role::Label, "shared-review").is_some());
    harness.click(Role::Label, "shared-review");
    harness.frame();
    assert!(harness.find(Role::Label, "已链接").is_some());
    let linked = harness
        .app
        .context
        .skills
        .find("shared-review")
        .expect("linked skill loaded")
        .clone();
    assert!(linked.link_target.is_some());

    // Editing the source folder is reflected after a reload (single source of truth).
    fs::write(
        source.join("SKILL.md"),
        "---\nname: shared-review\ndescription: updated from source\n---\n\ncheck carefully",
    )
    .unwrap();
    harness.app.reload_context();
    harness.frame();
    assert!(harness.find(Role::Label, "updated from source").is_some());

    // Removing the linked skill only removes the link; the source stays untouched.
    onez_core::skills::delete_skill(&linked).unwrap();
    harness.app.reload_context();
    harness.frame();
    assert!(harness.find(Role::Label, "shared-review").is_none());
    assert!(source.join("SKILL.md").is_file());
    let _ = fs::remove_dir_all(root);
}

#[test]
fn memory_page_shows_selected_topic_body_and_switches_between_topics() {
    let (root, paths) = setup("memory-topic-body", false);
    let project_dir = onez_core::memory::memory_dir_for(
        &paths,
        &root.join("project"),
        onez_core::memory::MemoryScope::Project,
    );
    onez_core::memory::write_memory(
        &project_dir,
        "ui_stack",
        "---\nname: UI stack\ndescription: The UI is built with CPUI\ntype: project\n---\n\nThe UI is built with CPUI.\n",
        None,
    )
    .unwrap();
    onez_core::memory::write_memory(
        &project_dir,
        "release_flow",
        "---\nname: Release flow\ndescription: Tag then publish\ntype: project\n---\n\nTag first, then publish the release.\n",
        None,
    )
    .unwrap();

    let mut harness = Harness::with(Setup::new().size(1280, 820), OnezApp::new(paths.clone()));
    harness.app.navigate(Page::Memory);
    harness.frame();
    let has_label = |harness: &Harness<OnezApp>, name: &str| {
        harness
            .all(Role::Label)
            .iter()
            .any(|element| element.name() == Some(name))
    };
    // Files are listed by name, so `release_flow` is auto-selected first and its body is
    // rendered without the frontmatter block.
    assert!(has_label(&harness, "Tag first, then publish the release."));
    assert!(!has_label(&harness, "type: project"));

    // Selecting another topic swaps the rendered body; the previous one is gone.
    let stack_row = harness
        .all(Role::Label)
        .into_iter()
        .find(|element| element.name() == Some("UI stack"))
        .expect("ui stack topic row");
    harness.click_at(stack_row.center());
    harness.frame();
    assert!(has_label(&harness, "The UI is built with CPUI."));
    assert!(!has_label(&harness, "Tag first, then publish the release."));
    let _ = fs::remove_dir_all(root);
}

#[test]
fn memory_page_lists_user_and_project_agents_md() {
    let (root, paths) = setup("memory-agents", false);
    fs::write(paths.user_context_file(), "Keep replies concise.").unwrap();
    fs::write(
        root.join("project").join("AGENTS.md"),
        "Run cargo test before committing.",
    )
    .unwrap();
    onez_core::memory::write_memory(
        &onez_core::memory::memory_dir_for(
            &paths,
            &root.join("project"),
            onez_core::memory::MemoryScope::Project,
        ),
        "ui_stack",
        "---\nname: UI stack\ndescription: The UI is built with CPUI\ntype: project\n---\n\nThe UI is built with CPUI.\n",
        None,
    )
    .unwrap();

    let mut harness = Harness::with(Setup::new().size(1280, 820), OnezApp::new(paths.clone()));
    harness.app.navigate(Page::Memory);
    harness.frame();
    assert!(
        harness
            .all(Role::Label)
            .iter()
            .any(|element| element.name() == Some("UI stack"))
    );
    assert!(
        harness
            .all(Role::Label)
            .iter()
            .any(|element| element.name() == Some("约定"))
    );

    harness.click(Role::RadioButton, "指令 2");
    harness.frame();
    assert!(
        harness
            .all(Role::Label)
            .iter()
            .any(|element| element.name() == Some("用户 AGENTS.md"))
    );
    assert!(
        harness
            .all(Role::Label)
            .iter()
            .any(|element| element.name() == Some("项目 AGENTS.md"))
    );
    let user_agents = harness
        .all(Role::Label)
        .into_iter()
        .find(|element| element.name() == Some("用户 AGENTS.md"))
        .expect("user AGENTS.md row");
    harness.click_at(user_agents.center());
    harness.frame();
    assert!(
        harness
            .all(Role::Label)
            .iter()
            .any(|element| element.name() == Some("Keep replies concise."))
    );
    let project_agents = harness
        .all(Role::Label)
        .into_iter()
        .find(|element| element.name() == Some("项目 AGENTS.md"))
        .expect("project AGENTS.md row");
    harness.click_at(project_agents.center());
    harness.frame();
    assert!(
        harness
            .all(Role::Label)
            .iter()
            .any(|element| element.name() == Some("Run cargo test before committing."))
    );
    let _ = fs::remove_dir_all(root);
}

#[test]
fn slash_popup_groups_recent_skills_and_shows_more() {
    let (root, paths) = setup("slash-sections", false);
    for index in 0..10 {
        create_skill(
            &paths.user_skills_dir(),
            &format!("extra-{index:02}"),
            &format!("Extra helper skill {index}"),
            "Do it.",
        )
        .unwrap();
    }
    let mut harness = Harness::with(Setup::new().size(1280, 820), OnezApp::new(paths.clone()));
    harness.click(Role::MultilineTextInput, "输入消息");
    let input_y = harness
        .find(Role::MultilineTextInput, "输入消息")
        .unwrap()
        .rect()
        .y;
    harness.type_text("/");
    harness.frame();
    assert_eq!(
        harness
            .find(Role::MultilineTextInput, "输入消息")
            .unwrap()
            .rect()
            .y,
        input_y,
        "the slash popup floats above the composer instead of pushing layout"
    );
    let labels = |harness: &Harness<OnezApp>| -> Vec<String> {
        harness
            .all(Role::Label)
            .into_iter()
            .filter_map(|element| element.name().map(str::to_string))
            .collect()
    };
    assert!(labels(&harness).iter().any(|label| label == "Skills"));
    let more = harness
        .find(Role::Label, "显示更多 Skills 还有 9 个 Skills")
        .expect("thirteen skills show four rows plus a show-more footer");
    harness.click_at(more.center());
    harness.frame();
    assert!(harness.app.slash_expanded);
    assert!(labels(&harness)
        .iter()
        .all(|label| !label.starts_with("显示更多 Skills")));
    assert!(labels(&harness).iter().any(|label| label == "/extra-09"));

    // Expanded list is capped and scrolls inside the overlay.
    let row = harness.find(Role::Label, "/ui-polish").expect("skill row");
    let y_before = row.rect().y;
    harness.scroll_at(row.center(), 0.0, 120.0);
    harness.frame();
    let y_after = harness
        .find(Role::Label, "/ui-polish")
        .expect("skill row after scroll")
        .rect()
        .y;
    assert!(
        y_after < y_before - 20.0,
        "expanded skills list should scroll (before {y_before}, after {y_after})"
    );

    // Accept the first skill (after the two built-in commands listed above);
    // it is recorded as recent and shown under 最近使用 next time.
    harness.key(Key::Down);
    harness.key(Key::Down);
    harness.key(Key::Enter);
    harness.frame();
    assert_eq!(
        harness.app.config.recent_skills.first().map(String::as_str),
        Some("code-review")
    );
    harness.app.input = "/".into();
    harness.app.pending_input = Some("/".into());
    harness.frame();
    let after = labels(&harness);
    assert!(after.iter().any(|label| label == "最近使用"), "{after:?}");
    assert_eq!(
        after.iter().filter(|label| *label == "/code-review").count(),
        1,
        "recent skill is not duplicated in the Skills section"
    );
    assert!(after
        .iter()
        .any(|label| label == "显示更多 Skills 还有 8 个 Skills"));
    let _ = fs::remove_dir_all(root);
}

#[test]
fn user_actions_offer_copy_edit_and_fork_lives_on_ai_reply() {
    let (root, paths) = setup("fork", true);
    let mut harness = Harness::with(Setup::new().size(1280, 820), OnezApp::new(paths));
    let original_id = harness.app.session.as_ref().expect("session restored").id.clone();

    let count = |name: &str| {
        harness
            .all(Role::Button)
            .into_iter()
            .filter(|button| button.name() == Some(name))
            .count()
    };
    assert_eq!(count("分叉"), 2, "fork belongs to every AI reply");
    assert_eq!(count("复制"), 2, "copy is offered on every user message");
    assert_eq!(count("修改"), 2, "edit is offered on every user message");

    // Edit loads the user message into the composer; cancelling clears it.
    let edits: Vec<_> = harness
        .all(Role::Button)
        .into_iter()
        .filter(|button| button.name() == Some("修改"))
        .collect();
    harness.click_at(edits[0].center());
    harness.frame();
    assert_eq!(harness.app.input, "first question");
    assert_eq!(harness.app.edit_message_index, Some(0));
    assert!(harness.find(Role::Button, "取消修改").is_some());
    harness.click(Role::Button, "取消修改");
    harness.frame();
    assert_eq!(harness.app.input, "");
    assert!(harness.app.edit_message_index.is_none());

    // Fork from the AI reply keeps the question and reply in the new branch.
    let forks: Vec<_> = harness
        .all(Role::Button)
        .into_iter()
        .filter(|button| button.name() == Some("分叉"))
        .collect();
    harness.click_at(forks[0].center());
    let forked = harness.app.session.as_ref().expect("forked session active");
    assert_ne!(forked.id, original_id);
    assert_eq!(forked.parent_id.as_deref(), Some(original_id.as_str()));
    assert_eq!(forked.messages.len(), 2, "question and AI reply are kept");
    assert!(forked.title.contains("分叉"));
    assert!(harness.app.store.load(&forked.id).is_some());
    let _ = fs::remove_dir_all(root);
}

#[test]
fn regenerate_replaces_the_reply_in_place_in_the_same_conversation() {
    let (root, paths) = setup("regen", true);
    let mut harness = Harness::with(
        Setup::new().size(1280, 820),
        app_with_faux(paths.clone(), FauxScript::new().with_text("REGEN REPLY")),
    );
    let original_id = harness
        .app
        .session
        .as_ref()
        .expect("session restored")
        .id
        .clone();
    let buttons: Vec<_> = harness
        .all(Role::Button)
        .into_iter()
        .filter(|button| button.name() == Some("重新生成"))
        .collect();
    assert_eq!(buttons.len(), 2);
    // Regenerate the latest answer: no later turn, so no confirmation dialog.
    harness.click_at(buttons[1].center());
    harness.frame();
    assert!(harness.app.pending_rewind.is_none());
    let done = pump(&mut harness, Duration::from_secs(10), |app| {
        app.session.as_ref().is_some_and(|session| {
            !app.runs.contains_key(&session.id)
                && session.messages.len() == 4
                && last_assistant_text(app).contains("REGEN REPLY")
        })
    });
    assert!(done, "regenerate should finish");
    let session = harness.app.session.as_ref().unwrap();
    assert_eq!(session.id, original_id);
    assert_eq!(
        user_texts(&harness.app),
        vec!["first question", "second question"]
    );
    let saved = harness.app.store.load(&original_id).unwrap();
    assert_eq!(saved.messages.len(), 4);
    assert!(harness.app.store.list().iter().all(|summary| summary.id == original_id));
    let _ = fs::remove_dir_all(root);
}

#[test]
fn editing_an_earlier_user_message_confirms_and_rewrites_the_same_conversation() {
    let (root, paths) = setup("edit-send", true);
    let mut harness = Harness::with(
        Setup::new().size(1280, 820),
        app_with_faux(
            paths.clone(),
            FauxScript::new().with_text("EDITED REPLY"),
        ),
    );
    let original_id = harness
        .app
        .session
        .as_ref()
        .expect("session restored")
        .id
        .clone();
    let edits: Vec<_> = harness
        .all(Role::Button)
        .into_iter()
        .filter(|button| button.name() == Some("修改"))
        .collect();
    assert_eq!(edits.len(), 2);

    // Edit the first user message (index 0): later turns would be replaced, so confirm.
    harness.click_at(edits[0].center());
    harness.frame();
    assert_eq!(harness.app.input, "first question");
    harness.app.input = "edited question".into();
    harness.frame();
    harness.key(Key::Enter);
    harness.frame();
    assert!(harness.app.pending_rewind.is_some());
    harness.click(Role::Button, "替换并重新生成");
    harness.frame();

    let session_id = harness.app.session.as_ref().unwrap().id.clone();
    assert_eq!(session_id, original_id, "editing must stay in the same conversation");
    let done = pump(&mut harness, Duration::from_secs(10), |app| {
        app.session.as_ref().is_some_and(|session| {
            session.id == original_id
                && !app.runs.contains_key(&session.id)
                && session.messages.len() == 3
        })
    });
    assert!(done, "in-place edited run should finish");
    assert_eq!(user_texts(&harness.app), vec!["edited question"]);
    assert!(last_assistant_text(&harness.app).contains("EDITED REPLY"));
    let saved = harness.app.store.load(&original_id).unwrap();
    assert_eq!(saved.messages.len(), 3);
    assert!(onez_core::compact::is_session_context(&saved.messages[0]));
    assert!(harness.app.store.list().iter().all(|summary| summary.id == original_id));
    let _ = fs::remove_dir_all(root);
}

/// Builds an app whose in-process daemon runs the deterministic `faux` provider.
fn app_with_faux(paths: AppPaths, script: FauxScript) -> OnezApp {
    let provider = FauxProvider::new(script);
    let model = provider.default_model().clone();
    let binding = RunBinding {
        provider,
        model,
        thinking_level: ThinkingLevel::Off,
    };
    let resolver = Arc::new(move |_config: &AppConfig| Ok(binding.clone()));
    OnezApp::new_with_resolver(paths, resolver)
}

/// Pumps frames (and real time for the background runtime) until `done` returns true.
fn pump(
    harness: &mut Harness<OnezApp>,
    timeout: Duration,
    mut done: impl FnMut(&OnezApp) -> bool,
) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        harness.frame();
        if done(&harness.app) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(15));
    }
    harness.frame();
    done(&harness.app)
}

fn last_assistant_text(app: &OnezApp) -> String {
    let Some(session) = &app.session else {
        return String::new();
    };
    session
        .messages
        .iter()
        .rev()
        .find_map(|message| match message {
            AgentMessage::Assistant(assistant) => Some(
                assistant
                    .content
                    .iter()
                    .filter_map(|block| match block {
                        Content::Text(text) => Some(text.text.clone()),
                        _ => None,
                    })
                    .collect::<String>(),
            ),
            _ => None,
        })
        .unwrap_or_default()
}

fn user_texts(app: &OnezApp) -> Vec<String> {
    app.session
        .as_ref()
        .map(|session| {
            session
                .messages
                .iter()
                .filter_map(|message| match message {
                    AgentMessage::User(user) => {
                        Some(onez_core::session::user_message_display_text(user))
                    }
                    _ => None,
                })
                .collect()
        })
        .unwrap_or_default()
}

#[test]
fn running_session_steers_message_directly_without_interrupting() {
    let (root, paths) = setup("steer-ui", false);
    let script = FauxScript::new()
        .with_tokens_per_second(30.0)
        .with_text("streaming words ".repeat(10))
        .with_text("STEERED REPLY");
    let mut harness = Harness::with(
        Setup::new().size(1280, 820),
        app_with_faux(paths, script),
    );
    harness.click(Role::MultilineTextInput, "输入消息");
    harness.type_text("first prompt");
    harness.key(Key::Enter);
    assert_eq!(harness.app.input, "");

    // Wait until the assistant is streaming.
    let streaming = pump(&mut harness, Duration::from_secs(10), |app| {
        app.runs.values().any(|run| run.streaming.is_some())
    });
    assert!(streaming, "the first turn should start streaming");
    assert_eq!(
        user_texts(&harness.app),
        vec!["first prompt"],
        "the first prompt appears once while streaming"
    );
    assert!(harness.app.active_running());
    // While running with an empty composer, only the stop button is offered.
    assert!(harness.find(Role::Button, "停止").is_some());
    assert!(harness.find(Role::Button, "发送").is_none());
    assert!(harness.find(Role::Button, "中断发送").is_none());
    assert!(harness.find(Role::Button, "追加").is_none());

    // Typing while running offers a direct send button (no queue card or interrupt button).
    harness.click(Role::MultilineTextInput, "输入消息");
    harness.type_text("补充要求");
    assert!(harness.find(Role::Button, "发送").is_some());
    assert!(harness.find(Role::Button, "中断发送").is_none());
    assert!(harness.find(Role::Button, "追加").is_none());

    harness.click(Role::Button, "发送");
    assert_eq!(harness.app.input, "", "steering clears the composer");
    assert!(harness.app.active_running(), "steering must not stop the run");

    // The steered message appears right away as a pending bubble below the streaming turn.
    let pending_visible = pump(&mut harness, Duration::from_secs(3), |app| {
        app.runs.values().any(|run| !run.pending_steers.is_empty())
            || user_texts(app).iter().any(|text| text == "补充要求")
    });
    assert!(
        pending_visible,
        "the steered message should show immediately while the turn is running"
    );
    harness.frame();
    assert!(harness.find(Role::Label, "补充要求").is_some());
    assert!(harness.find(Role::Button, "队列 1").is_none());

    // The run finishes both turns without aborting and without duplicating the steered bubble.
    let finished = pump(&mut harness, Duration::from_secs(15), |app| {
        !app.active_running()
            && app
                .session
                .as_ref()
                .is_some_and(|session| session.messages.len() == 5)
    });
    assert!(finished, "both the initial and steered responses should complete");
    harness.frame();
    assert_eq!(user_texts(&harness.app), vec!["first prompt", "补充要求"]);
    assert!(last_assistant_text(&harness.app).contains("STEERED REPLY"));
    assert!(harness.find(Role::Label, "待注入").is_none());
    let id = harness.app.session.as_ref().unwrap().id.clone();
    assert!(!harness.app.run_errors.contains_key(&id));
    let saved = harness.app.store.load(&id).expect("session persisted");
    assert_eq!(saved.messages.len(), 5);
    let _ = fs::remove_dir_all(root);
}

#[test]
fn running_session_enter_submits_multiple_steers_in_order() {
    let (root, paths) = setup("steer-multi-ui", false);
    let script = FauxScript::new()
        .with_tokens_per_second(30.0)
        .with_text("first slow answer ".repeat(10))
        .with_text("SECOND REPLY")
        .with_text("THIRD REPLY");
    let mut harness = Harness::with(
        Setup::new().size(1280, 820),
        app_with_faux(paths, script),
    );
    harness.click(Role::MultilineTextInput, "输入消息");
    harness.type_text("first prompt");
    harness.key(Key::Enter);
    let streaming = pump(&mut harness, Duration::from_secs(10), |app| {
        app.runs.values().any(|run| run.streaming.is_some())
    });
    assert!(streaming, "the first turn should start streaming");

    for text in ["second steer", "third steer"] {
        harness.click(Role::MultilineTextInput, "输入消息");
        harness.type_text(text);
        harness.key(Key::Enter);
        assert_eq!(harness.app.input, "");
    }

    let finished = pump(&mut harness, Duration::from_secs(20), |app| {
        !app.active_running()
            && app
                .session
                .as_ref()
                .is_some_and(|session| session.messages.len() == 7)
    });
    assert!(finished, "all steered messages should complete in order");
    assert_eq!(
        user_texts(&harness.app),
        vec!["first prompt", "second steer", "third steer"]
    );
    assert!(last_assistant_text(&harness.app).contains("THIRD REPLY"));
    let _ = fs::remove_dir_all(root);
}

#[test]
fn stop_button_halts_the_running_turn() {
    let (root, paths) = setup("stop-ui", false);
    let script = FauxScript::new()
        .with_tokens_per_second(15.0)
        .with_text("slow slow slow ".repeat(20));
    let mut harness = Harness::with(
        Setup::new().size(1280, 820),
        app_with_faux(paths, script),
    );
    harness.click(Role::MultilineTextInput, "输入消息");
    harness.type_text("please stop");
    harness.key(Key::Enter);
    let streaming = pump(&mut harness, Duration::from_secs(10), |app| {
        app.runs.values().any(|run| run.streaming.is_some())
    });
    assert!(streaming, "the turn should start streaming");
    harness.frame();
    harness.click(Role::Button, "停止");
    let stopped = pump(&mut harness, Duration::from_secs(10), |app| {
        !app.active_running()
    });
    assert!(stopped, "the run should stop after pressing 停止");
    let id = harness.app.session.as_ref().unwrap().id.clone();
    assert!(!harness.app.run_errors.contains_key(&id), "a user stop is not an error");
    let aborted = harness
        .app
        .session
        .as_ref()
        .unwrap()
        .messages
        .iter()
        .any(|message| {
            matches!(
                message,
                AgentMessage::Assistant(assistant) if assistant.stop_reason == StopReason::Aborted
            )
        });
    assert!(aborted, "the stopped turn is recorded as aborted");
    let _ = fs::remove_dir_all(root);
}

#[test]
fn streaming_tool_call_renders_without_panicking() {
    // Regression: while the assistant message with a tool call was still streaming, the
    // tool card looked up its result past the end of the transcript and panicked.
    let (root, paths) = setup("stream-tool", false);
    let script = FauxScript::new()
        .with_tokens_per_second(30.0)
        .with_tool_call("read", serde_json::json!({"path": "README.md"}))
        .with_text("ALL DONE");
    let mut harness = Harness::with(
        Setup::new().size(1280, 820),
        app_with_faux(paths, script),
    );
    harness.click(Role::MultilineTextInput, "输入消息");
    harness.type_text("read the readme");
    harness.key(Key::Enter);
    let saw_streaming = pump(&mut harness, Duration::from_secs(10), |app| {
        app.runs.values().any(|run| {
            run.streaming.as_ref().is_some_and(|message| {
                message
                    .content
                    .iter()
                    .any(|block| matches!(block, Content::ToolCall(_)))
            })
        })
    });
    assert!(saw_streaming, "the streaming message should include the tool call");
    let finished = pump(&mut harness, Duration::from_secs(15), |app| {
        !app.active_running()
            && last_assistant_text(app).contains("ALL DONE")
    });
    assert!(finished, "the run should finish after the tool result");
    let session = harness.app.session.as_ref().unwrap();
    assert!(session.messages.iter().any(|message| matches!(
        message,
        AgentMessage::ToolResult(result) if result.tool_name == "read"
    )));
    // The formal answer is visible while thinking and tool calls stay folded.
    harness.frame();
    assert!(harness.find(Role::Label, "ALL DONE").is_some());
    assert!(
        harness.find(Role::Label, "读取文件").is_none(),
        "tool cards stay folded after completion"
    );
    assert!(harness.find(Role::Label, "深度思考").is_none());

    // Expanding the process header shows the tool call as a folded row; its output stays hidden
    // until the row itself is clicked. Collapsing hides the row again.
    let header = clock_process_header(&harness);
    harness.click_at(header.center());
    assert!(harness.find(Role::Label, "读取文件").is_some(), "tool row shows when expanded");
    assert!(
        harness.find(Role::Label, "hello from readme").is_none(),
        "tool output stays folded inside the row"
    );
    let tool_row = harness.find(Role::Label, "读取文件").unwrap();
    harness.click_at(tool_row.center());
    assert!(
        harness.find(Role::Label, "hello from readme").is_some(),
        "clicking the terminal row reveals its output"
    );
    let header = clock_process_header(&harness);
    harness.click_at(header.center());
    assert!(
        harness.find(Role::Label, "读取文件").is_none(),
        "process folds again when collapsed"
    );
    assert!(harness.find(Role::Label, "hello from readme").is_none());
    let _ = fs::remove_dir_all(root);
}

#[test]
fn expanded_process_keeps_thinking_and_tools_folded_until_clicked() {
    let (root, paths) = setup("process-fold", false);
    let workspace = root.join("project");
    let store = SessionStore::from_paths(&paths);
    let mut session = Session::new(&workspace);
    session.title = "Folded process".into();

    let mut first = AssistantMessage::empty(Api::OpenaiCompletions, "p", "m", 1_000);
    first.stop_reason = StopReason::ToolUse;
    first.content = vec![
        Content::thinking("THINK_SECRET 先读取 README 再总结启动命令。"),
        Content::text("我先看一下 README。"),
        Content::ToolCall(ToolCall {
            kind: ToolCallType,
            id: "call_read".into(),
            name: "read".into(),
            arguments: serde_json::json!({"path": "README.md"}),
            thought_signature: None,
            namespace: None,
            recorded: None,
        }),
    ];
    let png = onez_core::image::decode_base64(
        "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==",
    )
    .unwrap();
    let tool_image = onez_core::image::image_content_from_bytes(&png).unwrap();
    let result = ToolResultMessage {
        role: ToolResultRole,
        tool_call_id: "call_read".into(),
        tool_name: "read".into(),
        content: vec![Content::text("hello from readme"), Content::Image(tool_image)],
        details: None,
        usage: None,
        added_tool_names: Vec::new(),
        is_error: false,
        timestamp: 3_000,
    };
    let mut last = AssistantMessage::empty(Api::OpenaiCompletions, "p", "m", 4_000);
    last.stop_reason = StopReason::Stop;
    last.content = vec![Content::text("FINAL ANSWER 启动应用")];
    session.messages = vec![
        AgentMessage::User(UserMessage::new(
            UserContent::Text("怎么启动这个项目？".into()),
            500,
        )),
        AgentMessage::Assistant(Box::new(first)),
        AgentMessage::ToolResult(Box::new(result)),
        AgentMessage::Assistant(Box::new(last)),
    ];
    store.save(&mut session).unwrap();
    let mut app = OnezApp::new(paths.clone());
    app.open_session(&session.id);
    let mut harness = Harness::with(Setup::new().size(1280, 820), app);
    harness.frame();

    // Collapsed by default: only the final answer is shown.
    assert!(harness.find(Role::Label, "FINAL ANSWER 启动应用").is_some());
    assert!(harness.find(Role::Label, "深度思考").is_none());
    assert!(harness.find(Role::Label, "读取文件").is_none());
    assert!(harness.find(Role::Label, "我先看一下 README。").is_none());
    assert!(harness.find(Role::Label, "hello from readme").is_none());

    // Expanding the turn lists thinking and the tool call as folded one-line rows.
    let header = clock_process_header(&harness);
    harness.click_at(header.center());
    assert!(harness.find(Role::Label, "深度思考").is_some());
    assert!(harness.find(Role::Label, "读取文件").is_some());
    assert!(harness.find(Role::Label, "我先看一下 README。").is_some());
    assert!(
        harness
            .find(Role::Label, "THINK_SECRET 先读取 README 再总结启动命令。")
            .is_none(),
        "thinking text stays folded inside its row"
    );
    assert!(harness.find(Role::Label, "hello from readme").is_none());

    // Clicking the thinking row reveals its reasoning only.
    let thinking_row = harness.find(Role::Label, "深度思考").unwrap();
    harness.click_at(thinking_row.center());
    assert!(
        harness
            .find(Role::Label, "THINK_SECRET 先读取 README 再总结启动命令。")
            .is_some()
    );
    assert!(harness.find(Role::Label, "hello from readme").is_none());

    // Clicking the tool row reveals its arguments and output, including a read image link.
    let tool_row = harness.find(Role::Label, "读取文件").unwrap();
    harness.click_at(tool_row.center());
    assert!(harness.find(Role::Label, "hello from readme").is_some());
    let image_link = harness
        .find(Role::Button, "read.png")
        .expect("read tool image results render as links when the tool row is expanded");
    assert!(harness.find(Role::Image, "工具读取的图片").is_none());
    harness.click_at(image_link.center());
    harness.frame();
    assert_eq!(harness.app.right_tab, RightTab::Image);
    assert!(harness.find(Role::Image, "右侧预览图片").is_some());

    // Collapsing the turn folds everything and resets the inner rows for the next expansion.
    let header = clock_process_header(&harness);
    harness.click_at(header.center());
    assert!(harness.find(Role::Label, "深度思考").is_none());
    assert!(harness.find(Role::Label, "hello from readme").is_none());
    let header = clock_process_header(&harness);
    harness.click_at(header.center());
    assert!(harness.find(Role::Label, "深度思考").is_some());
    assert!(
        harness
            .find(Role::Label, "THINK_SECRET 先读取 README 再总结启动命令。")
            .is_none(),
        "re-expanding the turn starts with every row folded again"
    );
    assert!(harness.find(Role::Label, "hello from readme").is_none());
    let _ = fs::remove_dir_all(root);
}

#[test]
fn transcript_pins_the_scrolled_past_process_header() {
    let (root, paths) = setup("transcript-sticky", false);
    let workspace = root.join("project");
    let store = SessionStore::from_paths(&paths);
    let mut session = Session::new(&workspace);
    session.title = "Sticky process".into();

    let mut first = AssistantMessage::empty(Api::OpenaiCompletions, "p", "m", 11_000);
    first.stop_reason = StopReason::Stop;
    let long_answer = (0..30)
        .map(|index| format!("第 {index} 段很长的回答，用来撑开对话区域以便滚动。"))
        .collect::<Vec<_>>()
        .join("\n\n");
    first.content = vec![
        Content::thinking("第一轮的思考过程"),
        Content::text(long_answer),
    ];
    let mut second = AssistantMessage::empty(Api::OpenaiCompletions, "p", "m", 17_000);
    second.stop_reason = StopReason::Stop;
    second.content = vec![Content::text("SECOND TURN ANSWER")];
    session.messages = vec![
        AgentMessage::User(UserMessage::new(
            UserContent::Text("first question".into()),
            1_000,
        )),
        AgentMessage::Assistant(Box::new(first)),
        AgentMessage::User(UserMessage::new(
            UserContent::Text("second question".into()),
            12_000,
        )),
        AgentMessage::Assistant(Box::new(second)),
    ];
    store.save(&mut session).unwrap();

    let mut app = OnezApp::new(paths.clone());
    app.open_session(&session.id);
    let mut harness = Harness::with(Setup::new().size(1280, 820), app);
    harness.frame();
    assert!(harness.find(Role::Label, "深度思考").is_none());

    let pinned_header = |harness: &Harness<OnezApp>| {
        harness
            .all(Role::Button)
            .into_iter()
            .find(|button| {
                button.name() == Some("已完成 10s")
                    && button.rect().y > 40.0
                    && button.rect().y < 180.0
            })
    };

    // Collapsed: scrolling past the header must not pin it.
    harness.scroll_at((500.0, 350.0), 0.0, 500.0);
    harness.frame();
    harness.frame();
    assert!(
        pinned_header(&harness).is_none(),
        "a collapsed process header should not stick"
    );

    // Expand the process, then scroll past the header: expanded process pins it.
    harness.scroll_at((500.0, 350.0), 0.0, -1000.0);
    harness.frame();
    harness.frame();
    let header = clock_process_header(&harness);
    harness.click_at(header.center());
    harness.frame();
    assert!(harness.find(Role::Label, "深度思考").is_some());
    harness.scroll_at((500.0, 350.0), 0.0, 500.0);
    harness.frame();
    harness.frame();
    let pinned = pinned_header(&harness)
        .expect("an expanded process header should stay pinned at the top of the transcript");

    // Collapsing via the pinned header removes it from the sticky area.
    harness.click_at(pinned.center());
    harness.frame();
    harness.frame();
    assert!(
        harness.find(Role::Label, "深度思考").is_none(),
        "clicking the pinned header should collapse the process"
    );
    assert!(
        pinned_header(&harness).is_none(),
        "the sticky header should disappear once the process collapses"
    );
    let _ = fs::remove_dir_all(root);
}

#[test]
fn show_process_option_expands_while_running_and_collapses_when_done() {
    let (root, paths) = setup("show-process", false);
    let script = FauxScript::new().with_tokens_per_second(30.0);
    script.set_responses(vec![
        rpi_ai::providers::faux::FauxStep::message(
            rpi_ai::providers::faux::faux_assistant_message(
                vec![
                    rpi_ai::providers::faux::FauxBlock::thinking("先读取 README 再总结回答 ".repeat(10)),
                    rpi_ai::providers::faux::FauxBlock::text("我先看一下 README。"),
                    rpi_ai::providers::faux::FauxBlock::tool_call(
                        "read",
                        serde_json::json!({"path": "README.md"}),
                    ),
                ],
                StopReason::ToolUse,
            ),
        ),
        rpi_ai::providers::faux::FauxStep::text("FINAL ANSWER"),
    ]);
    let mut harness = Harness::with(
        Setup::new().size(1280, 820),
        app_with_faux(paths.clone(), script),
    );
    harness.frame();

    // The option lives in the composer meta row and persists to config.
    assert!(!harness.app.config.show_process);
    harness.click(Role::Button, "展示过程");
    harness.frame();
    assert!(harness.app.config.show_process);
    assert!(AppConfig::load_or_default(&paths).show_process);

    harness.click(Role::MultilineTextInput, "输入消息");
    harness.type_text("show me the process");
    harness.key(Key::Enter);

    let deadline = Instant::now() + Duration::from_secs(10);
    let mut expanded_while_running = false;
    while Instant::now() < deadline {
        harness.frame();
        if harness.find(Role::Label, "深度思考").is_some()
            && clock_process_header(&harness).name().is_some_and(|name| name.starts_with("执行中"))
        {
            expanded_while_running = true;
            break;
        }
        if !harness.app.active_running() {
            break;
        }
        std::thread::sleep(Duration::from_millis(15));
    }
    assert!(
        expanded_while_running,
        "the running process should be expanded automatically when 展示过程 is on"
    );

    let finished = pump(&mut harness, Duration::from_secs(20), |app| {
        !app.active_running() && last_assistant_text(app).contains("FINAL ANSWER")
    });
    assert!(finished, "the run should finish");
    harness.frame();
    assert!(
        harness.find(Role::Label, "深度思考").is_none(),
        "the process should collapse automatically once the turn completes"
    );
    assert!(harness.find(Role::Label, "FINAL ANSWER").is_some());
    // The collapsed turn can still be expanded manually afterwards.
    let header = clock_process_header(&harness);
    harness.click_at(header.center());
    assert!(harness.find(Role::Label, "深度思考").is_some());
    let _ = fs::remove_dir_all(root);
}

#[test]
fn expanded_process_marks_parallel_tool_batches() {
    let (root, paths) = setup("batch-badge", true);
    let workspace = root.join("project");
    let store = SessionStore::from_paths(&paths);
    let mut session = Session::new(&workspace);
    session.title = "Parallel batch".into();
    let mut first = AssistantMessage::empty(Api::OpenaiCompletions, "p", "m", 1_000);
    first.stop_reason = StopReason::ToolUse;
    first.content = vec![
        Content::thinking("先并行读取两个文件。"),
        Content::ToolCall(ToolCall {
            kind: ToolCallType,
            id: "call_a".into(),
            name: "read".into(),
            arguments: serde_json::json!({"path": "README.md"}),
            thought_signature: None,
            namespace: None,
            recorded: None,
        }),
        Content::ToolCall(ToolCall {
            kind: ToolCallType,
            id: "call_b".into(),
            name: "read".into(),
            arguments: serde_json::json!({"path": "README.md"}),
            thought_signature: None,
            namespace: None,
            recorded: None,
        }),
    ];
    let result = |id: &str, ts: i64| ToolResultMessage {
        role: ToolResultRole,
        tool_call_id: id.into(),
        tool_name: "read".into(),
        content: vec![Content::text("hello from readme")],
        details: None,
        usage: None,
        added_tool_names: Vec::new(),
        is_error: false,
        timestamp: ts,
    };
    let mut last = AssistantMessage::empty(Api::OpenaiCompletions, "p", "m", 4_000);
    last.stop_reason = StopReason::Stop;
    last.content = vec![Content::text("DONE")];
    session.messages = vec![
        AgentMessage::User(UserMessage::new(UserContent::Text("读一下".into()), 500)),
        AgentMessage::Assistant(Box::new(first)),
        AgentMessage::ToolResult(Box::new(result("call_a", 2_000))),
        AgentMessage::ToolResult(Box::new(result("call_b", 3_000))),
        AgentMessage::Assistant(Box::new(last)),
    ];
    store.save(&mut session).unwrap();
    let mut app = OnezApp::new(paths.clone());
    app.open_session(&session.id);
    let mut harness = Harness::with(Setup::new().size(1280, 820), app);
    harness.frame();
    let header = clock_process_header(&harness);
    harness.click_at(header.center());
    let badges = harness
        .all(Role::Label)
        .into_iter()
        .filter(|element| element.name() == Some("并行 ×2"))
        .count();
    assert_eq!(badges, 2, "each call in the batch shows the parallel badge");
    let _ = fs::remove_dir_all(root);
}

#[test]
fn collapsed_running_turn_shows_current_activity_line() {
    let (root, paths) = setup("activity", false);
    let workspace = root.join("project");
    let store = SessionStore::from_paths(&paths);
    let mut session = Session::new(&workspace);
    session.title = "Running activity".into();
    let mut first = AssistantMessage::empty(Api::OpenaiCompletions, "p", "m", 1_000);
    first.stop_reason = StopReason::ToolUse;
    first.content = vec![Content::ToolCall(ToolCall {
        kind: ToolCallType,
        id: "call_read".into(),
        name: "read".into(),
        arguments: serde_json::json!({"path": "README.md"}),
        thought_signature: None,
        namespace: None,
        recorded: None,
    })];
    session.messages = vec![
        AgentMessage::User(UserMessage::new(
            UserContent::Text("看看这个项目".into()),
            500,
        )),
        AgentMessage::Assistant(Box::new(first)),
        AgentMessage::ToolResult(Box::new(ToolResultMessage {
            role: ToolResultRole,
            tool_call_id: "call_read".into(),
            tool_name: "read".into(),
            content: vec![Content::text("readme body")],
            details: None,
            usage: None,
            added_tool_names: Vec::new(),
            is_error: false,
            timestamp: 1_500,
        })),
    ];
    store.save(&mut session).unwrap();
    let mut app = OnezApp::new(paths.clone());
    app.open_session(&session.id);
    let mut run = RunUi::default();
    run.tools.insert(
        "call_read".into(),
        ToolUi {
            name: "read".into(),
            args: serde_json::json!({"path": "README.md"}),
            status: ToolStatus::Running,
            output: String::new(),
        },
    );
    app.runs.insert(session.id.clone(), run);
    let mut harness = Harness::with(Setup::new().size(1280, 820), app);
    harness.frame();

    // Collapsed and running: a single status line names the tool being executed.
    assert!(clock_process_header(&harness)
        .name()
        .unwrap()
        .starts_with("执行中"));
    assert!(harness.find(Role::Label, "读取文件 README.md").is_some());
    assert!(
        harness.find(Role::Label, "深度思考").is_none(),
        "process stays folded while the activity line is shown"
    );

    // Thinking phase: the activity line shows the latest streaming thinking text, while the
    // previous step (the finished tool) stays visible as the dimmer first line.
    let mut thinking = AssistantMessage::empty(Api::OpenaiCompletions, "p", "m", 5_000);
    thinking.content = vec![Content::thinking("先分析一下项目结构\n再看 README 的启动步骤")];
    {
        let run = harness.app.runs.get_mut(&session.id).unwrap();
        run.tools.get_mut("call_read").unwrap().status = ToolStatus::Done;
        run.streaming = Some(thinking);
    }
    harness.frame();
    assert!(harness.find(Role::Label, "再看 README 的启动步骤").is_some());
    assert!(harness.find(Role::Label, "正在深度思考…").is_none());
    assert!(harness.find(Role::Label, "读取文件 README.md").is_some());

    // Writing the reply: the current line changes to generating, while the previous thinking
    // step remains visible above it.
    let mut writing = harness
        .app
        .runs
        .get(&session.id)
        .unwrap()
        .streaming
        .clone()
        .unwrap();
    writing.content.push(Content::text("正在输出的回答"));
    harness.app.runs.get_mut(&session.id).unwrap().streaming = Some(writing);
    harness.frame();
    assert!(harness.find(Role::Label, "正在生成回复…").is_some());
    assert!(harness.find(Role::Label, "再看 README 的启动步骤").is_some());

    // A shell call shows the model-written description, not the raw command.
    let mut shell = AssistantMessage::empty(Api::OpenaiCompletions, "p", "m", 6_500);
    shell.content = vec![Content::ToolCall(ToolCall {
        kind: ToolCallType,
        id: "call_shell".into(),
        name: "fastsh".into(),
        arguments: serde_json::json!({
            "command": "cargo test --workspace --all-targets",
            "description": "Run the full test suite"
        }),
        thought_signature: None,
        namespace: None,
        recorded: None,
    })];
    {
        let run = harness.app.runs.get_mut(&session.id).unwrap();
        run.streaming = Some(shell);
        run.tools.insert(
            "call_shell".into(),
            ToolUi {
                name: "fastsh".into(),
                args: serde_json::json!({
                    "command": "cargo test --workspace --all-targets",
                    "description": "Run the full test suite"
                }),
                status: ToolStatus::Running,
                output: String::new(),
            },
        );
    }
    harness.frame();
    assert!(harness.find(Role::Label, "终端 Run the full test suite").is_some());
    assert!(
        harness
            .find(Role::Label, "终端 cargo test --workspace --all-targets")
            .is_none(),
        "shell rows should show the description rather than the command"
    );
    harness.app.runs.get_mut(&session.id).unwrap().tools.clear();
    harness.app.runs.get_mut(&session.id).unwrap().streaming = None;

    // Waiting for the next model response, including a scheduled retry.
    {
        let run = harness.app.runs.get_mut(&session.id).unwrap();
        run.streaming = None;
        run.retry_notice = Some("请求失败，0.5 秒后重试（1/3）：timeout".into());
    }
    harness.frame();
    assert!(harness.find(Role::Label, "请求失败，等待重试…").is_some());
    harness
        .app
        .runs
        .get_mut(&session.id)
        .unwrap()
        .retry_notice = None;
    harness.frame();
    assert!(harness.find(Role::Label, "正在等待模型响应…").is_some());

    // Expanding swaps the activity line for the expanded process rows; collapsing restores it.
    let header = clock_process_header(&harness);
    harness.click_at(header.center());
    assert!(harness.find(Role::Label, "正在等待模型响应…").is_none());
    assert!(harness.find(Role::Label, "读取文件").is_some());
    let header = clock_process_header(&harness);
    harness.click_at(header.center());
    assert!(harness.find(Role::Label, "正在等待模型响应…").is_some());
    let _ = fs::remove_dir_all(root);
}

#[test]
fn thinking_menu_follows_model_config_and_context_meter_tracks_usage() {
    let (root, paths) = setup("thinking-ui", false);
    let mut config = AppConfig::load_or_default(&paths);
    config
        .upsert_provider(&ProviderForm {
            id: "tokenlink".into(),
            name: "TokenLink".into(),
            api: "openai-completions".into(),
            base_url: "https://tokenlink.example/openapi/v1/chat/completions".into(),
            api_key: "sk-test".into(),
            models: vec![
                ProviderModelForm {
                    id: "hy4-flash".into(),
                    context_window: "1M".into(),
                    thinking_levels: "off,high".into(),
                    supports_images: true,
                },
                ProviderModelForm {
                    id: "plain-model".into(),
                    context_window: "512K".into(),
                    thinking_levels: String::new(),
                    supports_images: false,
                },
            ],
        })
        .unwrap();
    let workspace = root.join("project");
    config.add_workspace(&workspace);
    // A session with one measured turn: 256K tokens used out of the 1M window.
    let store = SessionStore::from_paths(&paths);
    let mut session = Session::new(&workspace);
    session.title = "Context meter".into();
    let mut answer =
        AssistantMessage::empty(Api::OpenaiCompletions, "tokenlink", "hy4-flash", 2_000);
    answer.stop_reason = StopReason::Stop;
    answer.content = vec![Content::text("measured answer")];
    answer.usage.total_tokens = 262_144;
    session.messages = vec![
        AgentMessage::User(UserMessage::new(
            UserContent::Text("measure me".into()),
            1_000,
        )),
        AgentMessage::Assistant(Box::new(answer)),
    ];
    store.save(&mut session).unwrap();
    config.last_session = Some(session.id.clone());
    config.save(&paths).unwrap();

    let mut app = OnezApp::new(paths.clone());
    app.open_session(&session.id);
    let mut harness = Harness::with(Setup::new().size(1280, 820), app);
    harness.frame();

    // Permission mode is gone; thinking strength starts from the model config (high for hy4-flash).
    assert!(harness.find(Role::Button, "允许完全访问").is_none());
    assert!(harness.find(Role::Button, "仅读取").is_none());
    assert!(harness.find(Role::Button, "high").is_some());

    // The menu lists only the model's declared levels (off, high) — not medium.
    harness.click(Role::Button, "high");
    harness.frame();
    assert!(harness.find(Role::MenuItemCheckBox, "off").is_some());
    assert!(harness.find(Role::MenuItemCheckBox, "high").is_some());
    assert!(harness.find(Role::MenuItemCheckBox, "medium").is_none());
    let off = harness.find(Role::MenuItemCheckBox, "off").unwrap();
    harness.click_at(off.center());
    harness.frame();
    assert!(harness.find(Role::Button, "off").is_some());
    // The pick is remembered on the session (not the global config file).
    let stored = harness.app.store.load(&session.id).unwrap();
    assert_eq!(
        stored
            .model_config
            .thinking_by_model
            .get("tokenlink/hy4-flash")
            .map(String::as_str),
        Some("off")
    );
    let saved = AppConfig::load_or_default(&paths);
    assert!(saved.thinking_by_model.get("tokenlink/hy4-flash").is_none());

    // Context progress: circular ring in the composer and composition card in the overview.
    let ring = harness
        .find(Role::Button, "上下文 25%")
        .expect("composer context ring exposes its percent");
    // The overview shows the current model, context length and thinking configuration.
    assert!(harness.find(Role::Label, "当前模型").is_some());
    assert!(harness.find(Role::Label, "tokenlink/hy4-flash").is_some());
    assert!(harness.find(Role::Label, "上下文长度").is_some());
    assert!(harness.find(Role::Label, "1M（模型上限）").is_some());
    assert!(harness.find(Role::Label, "思考强度").is_some());
    assert!(harness.find(Role::Label, "off").is_some());
    assert!(harness.find(Role::Label, "空闲").is_some());
    assert!(harness
        .find(Role::Label, "未运行时可在输入框工具栏修改模型、上下文窗口与思考强度。")
        .is_some());
    assert!(harness.find(Role::Label, "上下文构成").is_some());
    assert!(harness.find(Role::Label, "/ 1M tokens").is_some());
    // Hovering the ring shows the context composition popover.
    harness.hover(Role::Button, "上下文 25%");
    harness.advance(Duration::from_millis(800));
    for label in [
        "上下文用量",
        "基础提示词",
        "工具及子智能体",
        "对话消息",
        "连接器及 MCP",
        "技能",
    ] {
        assert!(
            harness
                .all(Role::Label)
                .iter()
                .any(|element| element.name() == Some(label)),
            "context composition popover missing {label:?}"
        );
    }
    harness.move_to((10.0, 10.0));
    harness.advance(Duration::from_millis(400));
    let _ = ring;
    // Token counts use K/M units in the footer as well.
    assert!(harness.find(Role::Label, "Tokens: 256K").is_some());

    // A non-reasoning model hides the thinking control and uses its own configured window.
    harness.app.select_model("tokenlink/plain-model");
    harness.frame();
    assert!(harness.find(Role::Button, "off").is_none());
    assert!(harness.find(Role::Button, "high").is_none());
    assert!(harness.find(Role::Button, "上下文 50%").is_some());
    assert!(harness.find(Role::Label, "/ 512K tokens").is_some());
    assert!(harness.find(Role::Label, "tokenlink/plain-model").is_some());
    assert!(harness.find(Role::Label, "512K（模型上限）").is_some());
    assert!(harness.find(Role::Label, "不支持").is_some());

    // Switching back restores the saved per-model choice.
    harness.app.select_model("tokenlink/hy4-flash");
    harness.frame();
    assert!(harness.find(Role::Button, "off").is_some());
    let _ = fs::remove_dir_all(root);
}

#[test]
fn switching_to_a_smaller_context_triggers_auto_compaction_and_notifies() {
    let (root, paths) = setup("switch-auto-compact", false);
    let mut config = AppConfig::load_or_default(&paths);
    config
        .upsert_provider(&ProviderForm {
            id: "tokenlink".into(),
            name: "TokenLink".into(),
            api: "openai-completions".into(),
            base_url: "https://tokenlink.example/openapi/v1/chat/completions".into(),
            api_key: "sk-test".into(),
            models: vec![ProviderModelForm {
                id: "hy4-flash".into(),
                context_window: "1M".into(),
                thinking_levels: "off".into(),
                supports_images: false,
            }],
        })
        .unwrap();
    config.select_model("tokenlink/hy4-flash");
    let workspace = root.join("project");
    config.add_workspace(&workspace);
    let store = SessionStore::from_paths(&paths);
    let mut session = Session::new(&workspace);
    session.title = "Switch auto compact".into();
    let mut answer =
        AssistantMessage::empty(Api::OpenaiCompletions, "tokenlink", "hy4-flash", 2_000);
    answer.stop_reason = StopReason::Stop;
    answer.content = vec![Content::text("measured answer")];
    let early_answer = AgentMessage::Assistant(Box::new(answer.clone()));
    // 290000 tokens is 27.7% of the 1M window but 94.4% of a 300K budget.
    answer.usage.total_tokens = 290_000;
    session.messages = vec![
        AgentMessage::User(UserMessage::new(
            UserContent::Text("older topic".into()),
            100,
        )),
        early_answer.clone(),
        AgentMessage::User(UserMessage::new(
            UserContent::Text("prior question".into()),
            500,
        )),
        early_answer,
        AgentMessage::User(UserMessage::new(
            UserContent::Text("big context".into()),
            1_000,
        )),
        AgentMessage::Assistant(Box::new(answer)),
    ];
    store.save(&mut session).unwrap();
    config.last_session = Some(session.id.clone());
    config.save(&paths).unwrap();

    let script = FauxScript::new().with_text("## 目标\n切换后触发的自动压缩摘要");
    let app = app_with_faux(paths.clone(), script);
    let info = app.selected_model_info().expect("selected model info");
    assert_eq!(info.id, "hy4-flash");
    let mut harness = Harness::with(Setup::new().size(1280, 820), app);
    harness.frame();
    let session_id = session.id.clone();
    assert!(!harness.app.compacting.contains(&session_id));

    // Shrinking the budget to 300K pushes usage over the 90% threshold.
    harness.app.set_model_context_window(&info, 300 * 1024);
    assert!(
        harness.app.compacting.contains(&session_id),
        "auto compaction should start immediately"
    );
    let mut saw_toast = false;
    let deadline = Instant::now() + Duration::from_secs(10);
    let done = loop {
        harness.frame();
        let labels: Vec<String> = harness
            .all(Role::Label)
            .into_iter()
            .filter_map(|element| element.name().map(str::to_string))
            .collect();
        if labels
            .iter()
            .any(|label| label.contains("自动压缩上下文"))
        {
            saw_toast = true;
        }
        let done = !harness.app.compacting.contains(&session_id)
            && harness
                .app
                .session
                .as_ref()
                .is_some_and(|session| {
                    session
                        .messages
                        .last()
                        .is_some_and(onez_core::compact::is_compaction_summary)
                });
        if done || Instant::now() >= deadline {
            break done;
        }
        std::thread::sleep(Duration::from_millis(15));
    };
    assert!(done, "auto compaction should finish after switching context");
    assert!(
        saw_toast,
        "the user should be notified about the automatic compaction"
    );
    harness.frame();
    let session = harness.app.session.as_ref().unwrap();
    let messages = &session.messages;
    assert_eq!(messages.len(), 7);
    assert_eq!(
        onez_core::compact::active_context_messages(messages),
        [&messages[6], &messages[2], &messages[3], &messages[4], &messages[5]],
    );
    let summary = onez_core::compact::compaction_summary_text(session.messages.last().unwrap());
    assert!(summary.contains("切换后触发的自动压缩摘要"), "{summary:?}");
    assert!(!harness.app.auto_compacting.contains(&session_id));
    assert!(harness.find(Role::Label, "上下文已压缩").is_some());
    let _ = fs::remove_dir_all(root);
}

#[test]
fn context_control_adjusts_per_model_budget_and_clamps_to_model_window() {
    let (root, paths) = setup("context-budget-ui", false);
    let mut config = AppConfig::load_or_default(&paths);
    config
        .upsert_provider(&ProviderForm {
            id: "tokenlink".into(),
            name: "TokenLink".into(),
            api: "openai-completions".into(),
            base_url: "https://tokenlink.example/openapi/v1/chat/completions".into(),
            api_key: "sk-test".into(),
            models: vec![ProviderModelForm {
                id: "hy4-flash".into(),
                context_window: "1M".into(),
                thinking_levels: "off".into(),
                supports_images: false,
            }],
        })
        .unwrap();
    let workspace = root.join("project");
    config.add_workspace(&workspace);
    let store = SessionStore::from_paths(&paths);
    let mut session = Session::new(&workspace);
    session.title = "Context budget".into();
    let mut answer =
        AssistantMessage::empty(Api::OpenaiCompletions, "tokenlink", "hy4-flash", 2_000);
    answer.stop_reason = StopReason::Stop;
    answer.content = vec![Content::text("measured answer")];
    answer.usage.total_tokens = 262_144;
    session.messages = vec![
        AgentMessage::User(UserMessage::new(
            UserContent::Text("measure me".into()),
            1_000,
        )),
        AgentMessage::Assistant(Box::new(answer)),
    ];
    store.save(&mut session).unwrap();
    config.last_session = Some(session.id.clone());
    config.save(&paths).unwrap();

    let mut app = OnezApp::new(paths.clone());
    app.open_session(&session.id);
    let mut harness = Harness::with(Setup::new().size(1280, 820), app);
    harness.frame();

    // The compact context-window button sits next to thinking strength and lists the same stops.
    harness.click(Role::Button, "1M");
    harness.frame();
    let stop = harness
        .find(Role::MenuItemCheckBox, "300K")
        .expect("300K stop in the context-window menu");
    harness.click_at(stop.center());
    harness.frame();
    assert!(harness.find(Role::Button, "300K").is_some());
    let stored = harness.app.store.load(&session.id).unwrap();
    assert_eq!(
        stored
            .model_config
            .context_window_by_model
            .get("tokenlink/hy4-flash"),
        Some(&(300 * 1024))
    );
    let saved = AppConfig::load_or_default(&paths);
    assert!(saved.context_window_by_model.is_empty());
    harness.frame();
    harness.frame();
    harness.click(Role::Button, "300K");
    harness.frame();
    if harness.all(Role::MenuItemCheckBox).is_empty() {
        harness.click(Role::Button, "300K");
        harness.frame();
    }
    let native = harness
        .find(Role::MenuItemCheckBox, "1M（模型上限）")
        .expect("model max stop in the context-window menu");
    harness.click_at(native.center());
    harness.frame();
    assert!(harness.find(Role::Button, "1M").is_some());
    let stored = harness.app.store.load(&session.id).unwrap();
    assert!(!stored
        .model_config
        .context_window_by_model
        .contains_key("tokenlink/hy4-flash"));

    assert!(
        harness.find(Role::Button, "上下文 25%").is_some(),
        "ring shows current usage percent"
    );
    assert!(harness.find(Role::Label, "/ 1M tokens").is_some());
    harness.click(Role::Button, "上下文 25%");
    harness.frame();
    let slider = harness.get(Role::Slider, "上下文窗口").rect();
    // Left end of the three-stop track selects 300K; 256K / 300K = 85%.
    harness.click_at((slider.x + slider.w * 0.05, slider.y + slider.h / 2.0));
    harness.frame();
    assert!(harness.find(Role::Button, "上下文 85%").is_some());
    assert!(harness.find(Role::Label, "/ 300K tokens").is_some());
    let stored = harness.app.store.load(&session.id).unwrap();
    assert_eq!(
        stored
            .model_config
            .context_window_by_model
            .get("tokenlink/hy4-flash"),
        Some(&(300 * 1024))
    );

    // The popover stays open while dragging; the right end restores the native window and
    // removes the per-model override.
    let slider = harness.get(Role::Slider, "上下文窗口").rect();
    harness.click_at((slider.x + slider.w * 0.98, slider.y + slider.h / 2.0));
    harness.frame();
    assert!(harness.find(Role::Button, "上下文 25%").is_some());
    assert!(harness.find(Role::Label, "/ 1M tokens").is_some());
    let stored = harness.app.store.load(&session.id).unwrap();
    assert!(!stored
        .model_config
        .context_window_by_model
        .contains_key("tokenlink/hy4-flash"));
    let _ = fs::remove_dir_all(root);
}

#[test]
fn inspector_changes_show_line_summary_and_open_diff() {
    let (root, paths) = setup("changes-ui", true);
    let workspace = root.join("project");
    let store = SessionStore::from_paths(&paths);
    let mut session = Session::new(&workspace);
    session.title = "Changes detail".into();
    let after_write = "fn alpha() {\n    let a = 1;\n}\n\nfn beta() {\n    let b = 2;\n}\n\nfn gamma() {\n    let g = 3;\n}";
    // `call_write` / `call_edit` cover different files so that the Changes list shows both a
    // new file (A) and a modified file (M) with a readable unchanged middle section.
    let before_edit = "header line\nline 2\nline 3\nline 4\nline 5\nline 6\nline 7\nline 8\nold value\nline 10\nline 11\nline 12\nline 13\nline 14\nsecond old\ntail 1\ntail 2\nlet very_long_line = \"0123456789abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ_0123456789abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ_0123456789abcdefghijklmnopqrstuvwxyz\";";
    let after_edit = "header line\nline 2\nline 3\nline 4\nline 5\nline 6\nline 7\nline 8\nnew value\nline 10\nline 11\nline 12\nline 13\nline 14\nsecond new\ntail 1\ntail 2\nlet very_long_line = \"0123456789abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ_0123456789abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ_0123456789abcdefghijklmnopqrstuvwxyz\";";
    let mut first = AssistantMessage::empty(Api::OpenaiCompletions, "p", "m", 1_000);
    first.stop_reason = StopReason::ToolUse;
    first.content = vec![
        Content::ToolCall(ToolCall {
            kind: ToolCallType,
            id: "call_write".into(),
            name: "write".into(),
            arguments: serde_json::json!({
                "path": "src/new.rs",
                "content": after_write
            }),
            thought_signature: None,
            namespace: None,
            recorded: None,
        }),
        Content::ToolCall(ToolCall {
            kind: ToolCallType,
            id: "call_edit".into(),
            name: "edit".into(),
            arguments: serde_json::json!({
                "path": "src/app.rs",
                "edits": [{"oldText": "old value", "newText": "new value"}, {"oldText": "second old", "newText": "second new"}]
            }),
            thought_signature: None,
            namespace: None,
            recorded: None,
        }),
        Content::ToolCall(ToolCall {
            kind: ToolCallType,
            id: "call_legacy".into(),
            name: "edit".into(),
            arguments: serde_json::json!({
                "path": "src/legacy.rs",
                "edits": [{"oldText": "old line", "newText": "new line"}]
            }),
            thought_signature: None,
            namespace: None,
            recorded: None,
        }),
        Content::ToolCall(ToolCall {
            kind: ToolCallType,
            id: "call_fail".into(),
            name: "edit".into(),
            arguments: serde_json::json!({
                "path": "src/broken.rs",
                "edits": [{"oldText": "missing snippet", "newText": "replacement"}]
            }),
            thought_signature: None,
            namespace: None,
            recorded: None,
        }),
    ];
    let tool_result = |id: &str, name: &str, text: &str, is_error: bool| ToolResultMessage {
        role: ToolResultRole,
        tool_call_id: id.into(),
        tool_name: name.into(),
        content: vec![Content::text(text)],
        details: None,
        usage: None,
        added_tool_names: Vec::new(),
        is_error,
        timestamp: 2_000,
    };
    let mut last = AssistantMessage::empty(Api::OpenaiCompletions, "p", "m", 3_000);
    last.stop_reason = StopReason::Stop;
    last.content = vec![Content::text("done")];
    session.messages = vec![
        AgentMessage::User(UserMessage::new(
            UserContent::Text("change some files".into()),
            500,
        )),
        AgentMessage::Assistant(Box::new(first)),
        AgentMessage::ToolResult(Box::new(tool_result(
            "call_write",
            "write",
            "Wrote file",
            false,
        ))),
        AgentMessage::ToolResult(Box::new(tool_result(
            "call_edit",
            "edit",
            "Edited file",
            false,
        ))),
        AgentMessage::ToolResult(Box::new(tool_result(
            "call_legacy",
            "edit",
            "Edited file",
            false,
        ))),
        AgentMessage::ToolResult(Box::new(tool_result(
            "call_fail",
            "edit",
            "oldText not found in file",
            true,
        ))),
        AgentMessage::Assistant(Box::new(last)),
    ];
    store.save(&mut session).unwrap();
    onez_core::diff::save_snapshot(
        &paths,
        &session.id,
        "call_write",
        None,
        Some(after_write),
    )
    .unwrap();
    onez_core::diff::save_snapshot(
        &paths,
        &session.id,
        "call_edit",
        Some(before_edit),
        Some(after_edit),
    )
    .unwrap();

    let mut app = OnezApp::new(paths.clone());
    #[cfg(windows)]
    let command = r"cmd /C rem {old} {new}";
    #[cfg(not(windows))]
    let command = "true {old} {new}";
    app.config.diff_command = command.to_string();
    app.open_session(&session.id);
    let mut harness = Harness::with(Setup::new().size(1280, 820), app);
    harness.frame();
    click_inspector_tab(&mut harness, "变更");

    let labels: Vec<String> = harness
        .all(Role::Label)
        .into_iter()
        .filter_map(|element| element.name().map(str::to_string))
        .collect();
    // New file (write) is summarized as a net addition: +11 -0 A (新增); the edited file is
    // summarized as +1 -1 M (修改).
    for expected in ["new.rs", "src", "+11", "-0", "A"] {
        assert!(
            labels.iter().any(|label| label == expected),
            "missing {expected:?} in inspector labels: {labels:?}"
        );
    }
    for expected in ["app.rs", "+1", "-1", "M"] {
        assert!(
            labels.iter().any(|label| label == expected),
            "missing {expected:?} in inspector labels: {labels:?}"
        );
    }
    assert!(
        !labels.iter().any(|label| label == "broken.rs" || label == "未写入"),
        "failed edits are no longer listed: {labels:?}"
    );
    assert!(
        harness.find(Role::Button, "重试").is_none(),
        "failed edits have no retry row"
    );
    // The selected file opens in the separate Diff window instead of an inline preview.
    assert!(harness.find(Role::Button, "在编辑器打开").is_none());
    assert!(
        harness.find(Role::Button, "回滚此文件").is_none(),
        "diff actions live in the Diff window"
    );
    assert!(
        !labels
            .iter()
            .any(|label| label.contains("let a = 10;")),
        "the Changes list must not inline the diff content: {labels:?}"
    );
    assert!(harness.find(Role::Button, "打开 Diff").is_none());

    // Clicking a row selects it and opens the separate Diff window.
    let app_row = top_label(&harness, "app.rs");
    let output = harness.click_at(app_row.center());
    harness.frame();
    let window = output
        .open_windows
        .last()
        .expect("diff window opened")
        .0;
    assert_eq!(window, OnezApp::diff_window());
    assert_eq!(harness.app.changes_selected.as_deref(), Some("t1:src/app.rs"));

    let toggled = |harness: &Harness<OnezApp>| harness.app.diff_fold_unchanged;
    let labels_of = |harness: &Harness<OnezApp>| -> Vec<String> {
        harness
            .all(Role::Label)
            .into_iter()
            .filter_map(|element| element.name().map(str::to_string))
            .collect()
    };
    let context_line = "line 3";
    let earlier_line = "line 6";
    let changed_line = "new value";

    // Folding is on by default: the untouched middle is hidden behind a fold bar.
    harness.click_at(app_row.center());
    harness.frame();
    harness.ctx
        .set_windows(window, &[cpui::Window::MAIN, window]);
    harness.frame();
    harness.frame();
    assert!(toggled(&harness), "unchanged content starts folded");
    let folded = labels_of(&harness);
    assert!(
        folded.iter().any(|label| label.contains("已折叠")),
        "fold bar shows the hidden line count: {folded:?}"
    );
    assert!(
        folded.iter().any(|label| label == earlier_line),
        "context lines near the change remain visible"
    );
    assert!(
        !folded.iter().any(|label| label == context_line),
        "far unchanged lines are hidden while folded"
    );
    assert!(folded.iter().any(|label| label == changed_line));

    // Expanding shows every line.
    harness.click(Role::Button, "展开全部");
    harness.frame();
    harness.frame();
    assert!(!toggled(&harness));
    let expanded = labels_of(&harness);
    assert!(
        expanded.iter().any(|label| label == context_line),
        "all unchanged lines return when expanded: {expanded:?}"
    );

    // The fold bar itself expands the content too.
    harness.click(Role::Button, "折叠未变更");
    harness.frame();
    harness.frame();
    let fold_bar = harness
        .all(Role::Label)
        .into_iter()
        .find(|element| {
            element
                .name()
                .is_some_and(|name| name.contains("点击展开全部"))
        })
        .expect("folded marker is clickable");
    harness.click_at(fold_bar.center());
    harness.frame();
    harness.frame();
    assert!(!toggled(&harness), "clicking the fold bar expands everything");
    assert!(labels_of(&harness)
        .iter()
        .any(|label| label == context_line));

    // Inline layout interleaves removed and added lines; side-by-side lays out both columns.
    harness.click(Role::RadioButton, "内联");
    harness.frame();
    harness.frame();
    let inline = labels_of(&harness);
    assert!(inline.iter().any(|label| label == "-"));
    assert!(inline.iter().any(|label| label == "+"));
    assert!(inline.iter().any(|label| label == "old value"));
    assert!(inline.iter().any(|label| label == "new value"));
    harness.click(Role::RadioButton, "左右");
    harness.frame();
    harness.frame();
    assert!(labels_of(&harness)
        .iter()
        .any(|label| label == "old value"));
    let old_label = harness
        .all(Role::Label)
        .into_iter()
        .find(|element| element.name() == Some("old value"))
        .expect("old side text");
    let new_label = harness
        .all(Role::Label)
        .into_iter()
        .find(|element| element.name() == Some("new value"))
        .expect("new side text");
    assert!(
        old_label.rect().x < new_label.rect().x,
        "side-by-side shows old lines left of new lines"
    );
    // Both panes share the window width equally, and scrolling one horizontally scrolls both
    // by the same offset so long lines stay aligned.
    let window_w = harness
        .app
        .window_size
        .map(|(w, _)| w as f32)
        .unwrap_or(1280.0);
    let pane_gap = new_label.rect().x - old_label.rect().x;
    assert!(
        (pane_gap - window_w / 2.0).abs() < 20.0,
        "panes split the window equally: gap {pane_gap}, window {window_w}"
    );
    let old_x = old_label.rect().x;
    let new_x = new_label.rect().x;
    harness.scroll_at(old_label.center(), 64.0, 0.0);
    harness.frame();
    harness.frame();
    let old_after = harness
        .all(Role::Label)
        .into_iter()
        .find(|element| element.name() == Some("old value"))
        .expect("old side text after scroll")
        .rect()
        .x;
    let new_after = harness
        .all(Role::Label)
        .into_iter()
        .find(|element| element.name() == Some("new value"))
        .expect("new side text after scroll")
        .rect()
        .x;
    assert!(
        (old_x - old_after - 64.0).abs() < 8.0,
        "left pane scrolls horizontally: {old_x} -> {old_after}"
    );
    assert!(
        (new_x - new_after - 64.0).abs() < 8.0,
        "right pane follows the same horizontal scroll: {new_x} -> {new_after}"
    );

    // Navigation moves through changed blocks; F7 opens the next change instead of closing.
    let position = |harness: &Harness<OnezApp>| -> String {
        labels_of(harness)
            .into_iter()
            .find(|label| {
                label.matches('/').count() == 1
                    && label.chars().all(|ch| ch.is_ascii_digit() || ch == '/')
            })
            .unwrap_or_default()
    };
    harness.click(Role::Button, "下一处变更");
    harness.frame();
    let first = position(&harness);
    assert!(first.starts_with("1/2"), "first hunk position: {first:?}");
    harness.click(Role::Button, "下一处变更");
    harness.frame();
    let second = position(&harness);
    assert!(second.starts_with("2/2"), "second hunk position: {second:?}");
    harness.click(Role::Button, "下一处变更");
    harness.frame();
    assert!(position(&harness).starts_with("1/2"), "navigation wraps");
    harness.click(Role::Button, "上一处变更");
    harness.frame();
    assert!(position(&harness).starts_with("2/2"), "previous wraps backwards");
    let output = harness.key(cpui::Key::F7);
    assert!(
        !output.close_window,
        "F7 must not close the Diff window"
    );
    harness.frame();
    assert!(
        position(&harness).starts_with("1/2"),
        "F7 moves to the next change: {:?}",
        position(&harness)
    );

    // The editor action writes the diff files from the Diff window.
    harness.ctx
        .set_windows(window, &[cpui::Window::MAIN, window]);
    harness.frame();
    harness.frame();
    harness.click(Role::Button, "在编辑器打开");
    harness.frame();
    let dir = onez_core::diff::open_dir(&paths, &session.id, "src/app.rs");
    assert_eq!(fs::read_to_string(dir.join("old.txt")).unwrap(), before_edit);
    assert_eq!(fs::read_to_string(dir.join("new.txt")).unwrap(), after_edit);
    let patch = fs::read_to_string(dir.join("change.diff")).unwrap();
    assert!(patch.contains("--- src/app.rs"));
    assert!(patch.contains("old value"));
    assert!(patch.contains("new value"));

    // Back on the main window, selecting legacy.rs reloads the Diff window with that file.
    harness.ctx.set_windows(cpui::Window::MAIN, &[cpui::Window::MAIN, window]);
    harness.frame();
    let legacy_row = top_label(&harness, "legacy.rs");
    harness.click_at(legacy_row.center());
    harness.ctx.set_windows(window, &[cpui::Window::MAIN, window]);
    harness.frame();
    harness.frame();
    harness.click(Role::Button, "在编辑器打开");
    harness.frame();
    let legacy_dir = onez_core::diff::open_dir(&paths, &session.id, "src/legacy.rs");
    assert_eq!(fs::read_to_string(legacy_dir.join("old.txt")).unwrap(), "old line");
    assert_eq!(fs::read_to_string(legacy_dir.join("new.txt")).unwrap(), "new line");

    // Going back to the main window whose Changes list now has no Diff preview; selecting
    // new.rs opens its own snapshot in the Diff window.
    harness.ctx.set_windows(cpui::Window::MAIN, &[cpui::Window::MAIN, window]);
    harness.frame();
    let new_row = top_label(&harness, "new.rs");
    harness.click_at(new_row.center());
    harness.ctx.set_windows(window, &[cpui::Window::MAIN, window]);
    harness.frame();
    harness.frame();
    assert!(
        labels_of(&harness)
            .iter()
            .any(|label| label.contains("fn alpha()")),
        "Diff window shows the new file's content"
    );

    // F7 on the main window reopens the Diff window for the selected file.
    harness.ctx.set_windows(cpui::Window::MAIN, &[cpui::Window::MAIN, window]);
    harness.frame();
    let output = harness.key(cpui::Key::F7);
    assert!(
        output
            .open_windows
            .iter()
            .any(|(opened, _)| *opened == window),
        "F7 reopens the Diff window from the main window"
    );
    let _ = fs::remove_dir_all(root);
}

#[test]
fn inspector_changes_fit_at_minimum_width() {
    let (root, paths) = setup("changes-narrow", true);
    let workspace = root.join("project");
    let store = SessionStore::from_paths(&paths);
    let mut session = Session::new(&workspace);
    session.title = "Narrow changes".into();
    let long_path =
        r"D:\trunk\Survive\Source\Lua\client\slua\umg\lobby_chat\very_long_file_name_for_narrow_panel_test.lua";
    let before = "line one\nline two\nline three\n";
    let after = "line one\nline changed\nline three\nline four\n";
    let mut assistant = AssistantMessage::empty(Api::OpenaiCompletions, "p", "m", 1_000);
    assistant.stop_reason = StopReason::ToolUse;
    assistant.content = vec![Content::ToolCall(ToolCall {
        kind: ToolCallType,
        id: "call_long".into(),
        name: "edit".into(),
        arguments: serde_json::json!({
            "path": long_path,
            "edits": [{"oldText": "line two", "newText": "line changed\nline four"}]
        }),
        thought_signature: None,
        namespace: None,
        recorded: None,
    })];
    let mut result = ToolResultMessage {
        role: ToolResultRole,
        tool_call_id: "call_long".into(),
        tool_name: "edit".into(),
        content: vec![Content::text("Edited file")],
        details: None,
        usage: None,
        added_tool_names: Vec::new(),
        is_error: false,
        timestamp: 2_000,
    };
    result.is_error = false;
    session.messages = vec![
        AgentMessage::User(UserMessage::new(UserContent::Text("edit".into()), 500)),
        AgentMessage::Assistant(Box::new(assistant)),
        AgentMessage::ToolResult(Box::new(result)),
    ];
    store.save(&mut session).unwrap();
    onez_core::diff::save_snapshot(
        &paths,
        &session.id,
        "call_long",
        Some(before),
        Some(after),
    )
    .unwrap();

    let mut app = OnezApp::new(paths.clone());
    app.inspector_width = Some(260.0);
    app.open_session(&session.id);
    let mut harness = Harness::with(Setup::new().size(1280, 820), app);
    harness.frame();
    click_inspector_tab(&mut harness, "变更");

    let file_name = "very_long_file_name_for_narrow_panel_test.lua";
    let name_label = top_label(&harness, file_name);
    let row_y = name_label.rect().y;
    let near_row = |name: &str| {
        harness
            .all(Role::Label)
            .into_iter()
            .filter(|element| {
                element.name() == Some(name) && (element.rect().y - row_y).abs() < 8.0
            })
            .next()
            .unwrap_or_else(|| panic!("{name} not found in the file row"))
    };
    let plus = near_row("+2");
    let minus = near_row("-1");
    let kind = near_row("M");
    let dir_label = top_label(&harness, r"D:\trunk\Survive\Source\Lua\client\slua\umg\lobby_chat");

    // Everything stays inside the window and to the left of the stats column.
    for (name, element) in [
        ("file", &name_label),
        ("dir", &dir_label),
        ("+2", &plus),
        ("-1", &minus),
        ("M", &kind),
    ] {
        let rect = element.rect();
        assert!(
            rect.x >= 1020.0 && rect.x + rect.w <= 1280.0,
            "{name} should fit inside the min-width inspector, got {rect:?}"
        );
    }
    assert!(
        name_label.rect().x + name_label.rect().w <= plus.rect().x + 0.5,
        "file name must truncate before the stats column"
    );
    let _ = fs::remove_dir_all(root);
}
#[test]
fn inspector_follows_window_shrink_with_long_conversation_content() {
    let (root, paths) = setup("inspector-shrink", true);
    let workspace = root.join("project");
    let store = SessionStore::from_paths(&paths);
    let mut session = Session::new(&workspace);
    session.title = "Shrink with long content".into();
    let long_path =
        r"D:\trunk\Survive\Source\Lua\client\slua\logic\setting\logic_platform.lua";
    let mut assistant = AssistantMessage::empty(Api::OpenaiCompletions, "p", "m", 1_000);
    assistant.stop_reason = StopReason::ToolUse;
    assistant.content = vec![Content::ToolCall(ToolCall {
        kind: ToolCallType,
        id: "call_logic".into(),
        name: "edit".into(),
        arguments: serde_json::json!({
            "path": long_path,
            "edits": [{"oldText": "a", "newText": "b"}]
        }),
        thought_signature: None,
        namespace: None,
        recorded: None,
    })];
    let result = ToolResultMessage {
        role: ToolResultRole,
        tool_call_id: "call_logic".into(),
        tool_name: "edit".into(),
        content: vec![Content::text("Edited file")],
        details: None,
        usage: None,
        added_tool_names: Vec::new(),
        is_error: false,
        timestamp: 2_000,
    };
    session.messages = vec![
        // A long unbreakable token makes the conversation content want a large minimum width;
        // it must be clipped in its pane instead of pushing the inspector off the window.
        AgentMessage::User(UserMessage::new(
            UserContent::Text("X".repeat(1200)),
            500,
        )),
        AgentMessage::Assistant(Box::new(assistant)),
        AgentMessage::ToolResult(Box::new(result)),
    ];
    store.save(&mut session).unwrap();
    onez_core::diff::save_snapshot(&paths, &session.id, "call_logic", Some("a\n"), Some("b\n"))
        .unwrap();

    let mut app = OnezApp::new(paths.clone());
    app.inspector_width = Some(760.0);
    app.open_session(&session.id);
    app.right_tab = RightTab::Changes;
    let mut harness = Harness::with(Setup::new().size(1280, 820), app);
    harness.frame();
    for width in [1280.0, 1120.0, 980.0] {
        harness.resize(width, 820.0);
        harness.frame();
        assert!(
            harness.find(Role::Label, "会话信息").is_some(),
            "inspector stays visible at {width}px"
        );
        let header = harness.find(Role::Label, "会话信息").unwrap();
        let panel_left = header.rect().x - 14.0;
        assert!(
            panel_left <= width - 260.0 && panel_left >= width - 760.0,
            "inspector width should stay between 260 and 760 at {width}px, panel_left={panel_left}"
        );
        for name in ["+1", "-1"] {
            let labels: Vec<_> = harness
                .all(Role::Label)
                .into_iter()
                .filter(|element| element.name() == Some(name))
                .collect();
            assert!(
                !labels.is_empty(),
                "{name} missing at {width}px"
            );
            for label in labels {
                let rect = label.rect();
                assert!(
                    rect.x >= panel_left && rect.x + rect.w <= width - 8.0,
                    "{name} should stay inside the window at {width}px: {rect:?}"
                );
            }
        }
        let kind = harness
            .all(Role::Label)
            .into_iter()
            .find(|element| element.name() == Some("M") && element.rect().x > panel_left)
            .expect("kind letter visible");
        assert!(
            kind.rect().x + kind.rect().w <= width - 8.0,
            "kind letter should stay inside the window at {width}px"
        );
    }
    let _ = fs::remove_dir_all(root);
}

#[test]
fn inspector_changes_separate_turns_and_overall() {
    let (root, paths) = setup("changes-turns", true);
    let workspace = root.join("project");
    let store = SessionStore::from_paths(&paths);
    let mut session = Session::new(&workspace);
    session.title = "Turn changes".into();
    let shared = "src/shared.rs";
    let turn1_new = "one\ntwo\n";
    let turn2_new = "one\nthree\nfour\n";
    let mut turn1 = AssistantMessage::empty(Api::OpenaiCompletions, "p", "m", 1_000);
    turn1.stop_reason = StopReason::ToolUse;
    turn1.content = vec![Content::ToolCall(ToolCall {
        kind: ToolCallType,
        id: "call_t1".into(),
        name: "write".into(),
        arguments: serde_json::json!({"path": shared, "content": turn1_new}),
        thought_signature: None,
        namespace: None,
        recorded: None,
    })];
    let mut turn2 = AssistantMessage::empty(Api::OpenaiCompletions, "p", "m", 3_000);
    turn2.stop_reason = StopReason::ToolUse;
    turn2.content = vec![Content::ToolCall(ToolCall {
        kind: ToolCallType,
        id: "call_t2".into(),
        name: "edit".into(),
        arguments: serde_json::json!({
            "path": shared,
            "edits": [{"oldText": "two", "newText": "three\nfour"}]
        }),
        thought_signature: None,
        namespace: None,
        recorded: None,
    })];
    let result = |id: &str, name: &str, text: &str, ts: i64| ToolResultMessage {
        role: ToolResultRole,
        tool_call_id: id.into(),
        tool_name: name.into(),
        content: vec![Content::text(text)],
        details: None,
        usage: None,
        added_tool_names: Vec::new(),
        is_error: false,
        timestamp: ts,
    };
    session.messages = vec![
        AgentMessage::User(UserMessage::new(
            UserContent::Text("first request".into()),
            500,
        )),
        AgentMessage::Assistant(Box::new(turn1)),
        AgentMessage::ToolResult(Box::new(result("call_t1", "write", "ok", 2_000))),
        AgentMessage::User(UserMessage::new(
            UserContent::Text("second request".into()),
            2_500,
        )),
        AgentMessage::Assistant(Box::new(turn2)),
        AgentMessage::ToolResult(Box::new(result("call_t2", "edit", "ok", 4_000))),
    ];
    store.save(&mut session).unwrap();
    onez_core::diff::save_snapshot(&paths, &session.id, "call_t1", None, Some(turn1_new))
        .unwrap();
    onez_core::diff::save_snapshot(
        &paths,
        &session.id,
        "call_t2",
        Some(turn1_new),
        Some(turn2_new),
    )
    .unwrap();

    let mut app = OnezApp::new(paths.clone());
    #[cfg(windows)]
    let command = r"cmd /C rem {old} {new}";
    #[cfg(not(windows))]
    let command = "true {old} {new}";
    app.config.diff_command = command.to_string();
    app.open_session(&session.id);
    let mut harness = Harness::with(Setup::new().size(1280, 820), app);
    harness.frame();
    click_inspector_tab(&mut harness, "变更");

    let selected = |harness: &Harness<OnezApp>| {
        let mut rows: Vec<_> = harness
            .all(Role::Label)
            .into_iter()
            .filter(|element| element.name() == Some("shared.rs"))
            .collect();
        rows.sort_by(|a, b| a.rect().y.total_cmp(&b.rect().y));
        rows
    };
    let count_name = |harness: &Harness<OnezApp>, name: &str| {
        let file_rows = selected(harness);
        let (Some(first), Some(last)) = (file_rows.first(), file_rows.last()) else {
            return 0;
        };
        let top = first.rect().y - 6.0;
        let bottom = last.rect().y + 36.0;
        harness
            .all(Role::Label)
            .into_iter()
            .filter(|element| {
                element.name() == Some(name)
                    && element.rect().y >= top
                    && element.rect().y <= bottom
            })
            .count()
    };

    // Default view: by turn. Each turn has its own section and row for the same file.
    assert!(harness.find(Role::Label, "第 1 轮").is_some());
    assert!(harness.find(Role::Label, "第 2 轮").is_some());
    assert!(
        harness
            .all(Role::Label)
            .iter()
            .any(|element| element.name() == Some("first request")),
        "turn 1 prompt appears in its header"
    );
    assert!(
        harness
            .all(Role::Label)
            .iter()
            .any(|element| element.name() == Some("second request")),
        "turn 2 prompt appears in its header"
    );
    assert_eq!(selected(&harness).len(), 2, "one row per turn for the shared file");
    assert_eq!(count_name(&harness, "+2"), 2, "turn 1: +2 -0, turn 2: +2 -1");
    assert_eq!(count_name(&harness, "-0"), 1);
    assert_eq!(count_name(&harness, "-1"), 1);
    assert_eq!(count_name(&harness, "A"), 1);
    assert_eq!(count_name(&harness, "M"), 1);

    // Clicking a turn header folds only that turn's rows; clicking again restores them.
    harness.click_at(top_label(&harness, "第 1 轮").center());
    harness.frame();
    harness.frame();
    assert_eq!(selected(&harness).len(), 1, "collapsed turn 1 hides its row");
    assert!(harness.find(Role::Label, "第 1 轮").is_some());
    harness.click_at(top_label(&harness, "第 1 轮").center());
    harness.frame();
    harness.frame();
    assert_eq!(selected(&harness).len(), 2, "expanded turn 1 shows its row again");

    // Turn 1 selects and opens its own before/after snapshots in the Diff window.
    harness.click_at(selected(&harness)[0].center());
    harness.frame();
    harness.ctx.set_windows(OnezApp::diff_window(), &[cpui::Window::MAIN, OnezApp::diff_window()]);
    harness.frame();
    harness.click(Role::Button, "在编辑器打开");
    harness.frame();
    let dir = onez_core::diff::open_dir(&paths, &session.id, shared);
    assert_eq!(fs::read_to_string(dir.join("old.txt")).unwrap(), "");
    assert_eq!(fs::read_to_string(dir.join("new.txt")).unwrap(), turn1_new);

    // Turn 2 selects and opens only that turn's modification.
    harness.ctx.set_windows(cpui::Window::MAIN, &[cpui::Window::MAIN, OnezApp::diff_window()]);
    harness.frame();
    harness.click_at(selected(&harness)[1].center());
    harness.frame();
    harness.ctx.set_windows(OnezApp::diff_window(), &[cpui::Window::MAIN, OnezApp::diff_window()]);
    harness.frame();
    harness.click(Role::Button, "在编辑器打开");
    harness.frame();
    assert_eq!(fs::read_to_string(dir.join("old.txt")).unwrap(), turn1_new);
    assert_eq!(fs::read_to_string(dir.join("new.txt")).unwrap(), turn2_new);
    let patch = fs::read_to_string(dir.join("change.diff")).unwrap();
    assert!(patch.contains("-two\n"));
    assert!(patch.contains("+three\n+four\n") || patch.contains("+three\n") && patch.contains("+four\n"));

    // Overall view aggregates the session into one net row (+3 -0 A).
    harness.ctx.set_windows(cpui::Window::MAIN, &[cpui::Window::MAIN, OnezApp::diff_window()]);
    harness.frame();
    harness.click(Role::RadioButton, "整体");
    harness.frame();
    harness.frame();
    assert!(harness.find(Role::Label, "第 1 轮").is_none());
    assert_eq!(selected(&harness).len(), 1);
    assert!(harness
        .all(Role::Label)
        .iter()
        .any(|element| element.name() == Some("+3")));
    assert_eq!(count_name(&harness, "-0"), 1);
    assert_eq!(count_name(&harness, "A"), 1);
    assert_eq!(count_name(&harness, "M"), 0);

    // Overall opens the whole-session diff.
    harness.click_at(selected(&harness)[0].center());
    harness.frame();
    harness.ctx.set_windows(OnezApp::diff_window(), &[cpui::Window::MAIN, OnezApp::diff_window()]);
    harness.frame();
    harness.click(Role::Button, "在编辑器打开");
    harness.frame();
    assert_eq!(fs::read_to_string(dir.join("old.txt")).unwrap(), "");
    assert_eq!(fs::read_to_string(dir.join("new.txt")).unwrap(), turn2_new);
    assert!(fs::read_to_string(dir.join("change.diff"))
        .unwrap()
        .contains("+four"));

    // Switching back restores the per-turn sections.
    harness.ctx.set_windows(cpui::Window::MAIN, &[cpui::Window::MAIN, OnezApp::diff_window()]);
    harness.frame();
    harness.click(Role::RadioButton, "按轮次");
    harness.frame();
    harness.frame();
    assert!(harness.find(Role::Label, "第 1 轮").is_some());
    assert_eq!(selected(&harness).len(), 2);
    let _ = fs::remove_dir_all(root);
}

#[test]
fn changes_list_scrolls_under_fixed_preview_with_sticky_turns() {
    let (root, paths) = setup("changes-sticky", true);
    let workspace = root.join("project");
    let store = SessionStore::from_paths(&paths);
    let mut session = Session::new(&workspace);
    session.title = "Sticky changes".into();
    let mut messages = Vec::new();
    let mut timestamp = 500i64;
    for (turn_index, prompt) in [(1, "first turn"), (2, "second turn")] {
        timestamp += 100;
        messages.push(AgentMessage::User(UserMessage::new(
            UserContent::Text(prompt.into()),
            timestamp,
        )));
        let mut assistant =
            AssistantMessage::empty(Api::OpenaiCompletions, "p", "m", timestamp + 50);
        assistant.stop_reason = StopReason::ToolUse;
        let mut results = Vec::new();
        for file_index in 0..14 {
            timestamp += 100;
            let name = format!("t{turn_index}_{file_index}.rs");
            let target = workspace.join(&name);
            fs::write(&target, "old\n").unwrap();
            let call_id = format!("call_{turn_index}_{file_index}");
            onez_core::diff::save_snapshot(
                &paths,
                &session.id,
                &call_id,
                Some("old\n"),
                Some("new\n"),
            )
            .unwrap();
            assistant.content.push(Content::ToolCall(ToolCall {
                kind: ToolCallType,
                id: call_id.clone(),
                name: "edit".into(),
                arguments: serde_json::json!({
                    "path": name,
                    "edits": [{"oldText": "old", "newText": "new"}]
                }),
                thought_signature: None,
                namespace: None,
                recorded: None,
            }));
            results.push(AgentMessage::ToolResult(Box::new(ToolResultMessage {
                role: ToolResultRole,
                tool_call_id: call_id,
                tool_name: "edit".into(),
                content: vec![Content::text("Edited file")],
                details: None,
                usage: None,
                added_tool_names: Vec::new(),
                is_error: false,
                timestamp: timestamp + 50,
            })));
        }
        messages.push(AgentMessage::Assistant(Box::new(assistant)));
        messages.extend(results);
    }
    session.messages = messages;
    store.save(&mut session).unwrap();

    let mut app = OnezApp::new(paths);
    app.open_session(&session.id);
    let mut harness = Harness::with(Setup::new().size(1280, 900), app);
    harness.frame();
    click_inspector_tab(&mut harness, "变更");
    let row_y = |harness: &Harness<OnezApp>, name: &str| top_label(harness, name).rect().y;
    let row_before = row_y(&harness, "t1_0.rs");
    let scroll_y = top_label(&harness, "第 1 轮").rect().y + 80.0;

    harness.scroll_at((1150.0, scroll_y), 0.0, 180.0);
    harness.frame();
    harness.frame();
    assert!(
        row_y(&harness, "t1_0.rs") < row_before - 20.0,
        "file rows should scroll inside the list"
    );

    // Turn 1's header is pinned at the top of the list once scrolled past.
    let pinned = harness
        .all(Role::Label)
        .into_iter()
        .find(|element| {
            element.name() == Some("第 1 轮")
                && element.rect().y > 120.0
                && element.rect().y < 400.0
        })
        .expect("turn 1 header should stick while scrolling");
    harness.click_at(pinned.center());
    harness.frame();
    harness.frame();
    assert!(
        harness.app.changes_collapsed_turns.contains(&1),
        "clicking the pinned turn header should collapse turn 1"
    );
    harness.scroll_at((1150.0, scroll_y), 0.0, -1000.0);
    harness.frame();
    harness.frame();
    let labels: Vec<String> = harness
        .all(Role::Label)
        .into_iter()
        .filter_map(|element| element.name().map(str::to_string))
        .collect();
    assert!(
        !labels.iter().any(|label| label == "t1_1.rs"),
        "collapsed turn 1 should hide its rows: {labels:?}"
    );
    assert!(
        labels.iter().any(|label| label == "t2_0.rs"),
        "turn 2 rows should stay visible: {labels:?}"
    );
    let _ = fs::remove_dir_all(root);
}

#[test]
fn trace_tab_orders_newest_first_and_opens_only_latest_turn() {
    let (root, paths) = setup("trace-order", true);
    let workspace = root.join("project");
    let store = SessionStore::from_paths(&paths);
    let mut session = Session::new(&workspace);
    session.title = "Trace order".into();
    let call = |id: &str, path: &str, timestamp: i64| {
        let mut assistant =
            AssistantMessage::empty(Api::OpenaiCompletions, "p", "m", timestamp);
        assistant.stop_reason = StopReason::ToolUse;
        assistant.content = vec![Content::ToolCall(ToolCall {
            kind: ToolCallType,
            id: id.into(),
            name: "read".into(),
            arguments: serde_json::json!({"path": path}),
            thought_signature: None,
            namespace: None,
            recorded: None,
        })];
        AgentMessage::Assistant(Box::new(assistant))
    };
    let result = |id: &str, timestamp: i64| {
        AgentMessage::ToolResult(Box::new(ToolResultMessage {
            role: ToolResultRole,
            tool_call_id: id.into(),
            tool_name: "read".into(),
            content: vec![Content::text("ok")],
            details: None,
            usage: None,
            added_tool_names: Vec::new(),
            is_error: false,
            timestamp,
        }))
    };
    let reply = |text: &str, timestamp: i64| {
        let mut assistant =
            AssistantMessage::empty(Api::OpenaiCompletions, "p", "m", timestamp);
        assistant.stop_reason = StopReason::Stop;
        assistant.content = vec![Content::text(text)];
        AgentMessage::Assistant(Box::new(assistant))
    };
    session.messages = vec![
        AgentMessage::User(UserMessage::new(UserContent::Text("older turn".into()), 500)),
        call("call-old", "README.md", 700),
        result("call-old", 800),
        reply("old done", 900),
        AgentMessage::User(UserMessage::new(UserContent::Text("newest turn".into()), 1_500)),
        call("call-new", "Cargo.toml", 1_700),
        result("call-new", 1_800),
        reply("new done", 1_900),
    ];
    store.save(&mut session).unwrap();

    let mut app = OnezApp::new(paths);
    app.open_session(&session.id);
    let mut harness = Harness::with(Setup::new().size(1280, 820), app);
    harness.frame();
    click_inspector_tab(&mut harness, "轨迹");
    let labels: Vec<String> = harness
        .all(Role::Label)
        .into_iter()
        .filter_map(|element| element.name().map(str::to_string))
        .collect();
    let newest = top_label(&harness, "第 2 轮");
    let older = top_label(&harness, "第 1 轮");
    assert!(
        newest.rect().y < older.rect().y,
        "newest turn should be listed first: {newest:?} vs {older:?}"
    );
    assert!(
        labels.iter().any(|label| label.contains("Cargo.toml")),
        "latest turn should be open by default: {labels:?}"
    );
    assert!(
        !labels.iter().any(|label| label.contains("README.md")),
        "older turns should start collapsed: {labels:?}"
    );
    harness.click_at(top_label(&harness, "第 1 轮").center());
    harness.frame();
    harness.frame();
    let expanded: Vec<String> = harness
        .all(Role::Label)
        .into_iter()
        .filter_map(|element| element.name().map(str::to_string))
        .collect();
    assert!(
        expanded.iter().any(|label| label.contains("README.md")),
        "clicking a collapsed turn should expand it: {expanded:?}"
    );
    let _ = fs::remove_dir_all(root);
}

#[test]
fn changes_rollback_only_applies_to_the_latest_turn() {
    let (root, paths) = setup("changes-latest-turn", true);
    let workspace = root.join("project");
    fs::create_dir_all(workspace.join("src")).unwrap();
    let a = workspace.join("src").join("a.rs");
    let b = workspace.join("src").join("b.rs");
    fs::write(&a, "a new\n").unwrap();
    fs::write(&b, "b new\n").unwrap();
    let store = SessionStore::from_paths(&paths);
    let mut session = Session::new(&workspace);
    session.title = "Latest turn rollback".into();
    let turn = |id: &str, path: &str, old: &str, new: &str| {
        let mut assistant = AssistantMessage::empty(Api::OpenaiCompletions, "p", "m", 1_000);
        assistant.stop_reason = StopReason::ToolUse;
        assistant.content = vec![Content::ToolCall(ToolCall {
            kind: ToolCallType,
            id: id.into(),
            name: "edit".into(),
            arguments: serde_json::json!({
                "path": path,
                "edits": [{"oldText": old, "newText": new}]
            }),
            thought_signature: None,
            namespace: None,
            recorded: None,
        })];
        assistant
    };
    let result = |id: &str| ToolResultMessage {
        role: ToolResultRole,
        tool_call_id: id.into(),
        tool_name: "edit".into(),
        content: vec![Content::text("Edited file")],
        details: None,
        usage: None,
        added_tool_names: Vec::new(),
        is_error: false,
        timestamp: 2_000,
    };
    session.messages = vec![
        AgentMessage::User(UserMessage::new(UserContent::Text("edit a".into()), 500)),
        AgentMessage::Assistant(Box::new(turn("call_a", "src/a.rs", "a old", "a new"))),
        AgentMessage::ToolResult(Box::new(result("call_a"))),
        AgentMessage::User(UserMessage::new(UserContent::Text("edit b".into()), 1_500)),
        AgentMessage::Assistant(Box::new(turn("call_b", "src/b.rs", "b old", "b new"))),
        AgentMessage::ToolResult(Box::new(result("call_b"))),
    ];
    store.save(&mut session).unwrap();
    onez_core::diff::save_snapshot(&paths, &session.id, "call_a", Some("a old\n"), Some("a new\n"))
        .unwrap();
    onez_core::diff::save_snapshot(&paths, &session.id, "call_b", Some("b old\n"), Some("b new\n"))
        .unwrap();

    let mut app = OnezApp::new(paths);
    app.open_session(&session.id);
    let mut harness = Harness::with(Setup::new().size(1280, 820), app);
    harness.frame();
    click_inspector_tab(&mut harness, "变更");
    assert!(harness.find(Role::Button, "回滚本轮改动").is_some());
    assert!(harness.find(Role::Button, "回滚全部").is_none());
    // The first file belongs to turn 1: its Diff window has no rollback action.
    harness.click_at(top_label(&harness, "a.rs").center());
    harness.frame();
    let diff_window = OnezApp::diff_window();
    harness.ctx.set_windows(diff_window, &[cpui::Window::MAIN, diff_window]);
    harness.frame();
    harness.frame();
    assert!(
        harness.find(Role::Button, "回滚此文件").is_none(),
        "older turn diff must not offer rollback"
    );
    // Turn 2 is the current turn and can be rolled back from its Diff window.
    harness.ctx.set_windows(cpui::Window::MAIN, &[cpui::Window::MAIN, diff_window]);
    harness.frame();
    harness.click_at(top_label(&harness, "b.rs").center());
    harness.frame();
    harness.ctx.set_windows(diff_window, &[cpui::Window::MAIN, diff_window]);
    harness.frame();
    harness.frame();
    assert!(harness.find(Role::Button, "回滚此文件").is_some());
    harness.ctx.set_windows(cpui::Window::MAIN, &[cpui::Window::MAIN, diff_window]);
    harness.frame();
    harness.click(Role::Button, "回滚本轮改动");
    harness.frame();
    assert_eq!(fs::read_to_string(&b).unwrap(), "b old\n");
    assert_eq!(
        fs::read_to_string(&a).unwrap(),
        "a new\n",
        "earlier turns must stay untouched by rollback"
    );
    let _ = fs::remove_dir_all(root);
}

#[test]
fn settings_shortcuts_open_settings_and_start_middle_task() {
    let (root, paths) = setup("shortcuts", false);
    let workspace = root.join("project");
    let mut config = AppConfig::load_or_default(&paths);
    config
        .upsert_provider(&ProviderForm {
            id: "tokenlink".into(),
            name: "TokenLink".into(),
            api: "openai-completions".into(),
            base_url: "https://tokenlink.example/v1".into(),
            api_key: "sk-test".into(),
            models: vec![ProviderModelForm {
                id: "flash".into(),
                context_window: "1M".into(),
                thinking_levels: "off,low,medium,high".into(),
                supports_images: true,
            }],
        })
        .unwrap();
    config.add_workspace(&workspace);
    config.select_model("tokenlink/flash");
    config.presets.middle = TaskPreset {
        model: None,
        context_window: Some("300K".into()),
        thinking_level: Some("medium".into()),
    };
    config.save(&paths).unwrap();

    let mut app = OnezApp::new(paths);
    app.set_workspace(workspace);
    let mut harness = Harness::with(Setup::new().size(1280, 820), app);
    harness.frame();
    assert_eq!(harness.app.page, Page::Task);

    harness.shortcut(Shortcut::command(','));
    harness.frame();
    assert_eq!(
        harness.app.page,
        Page::Settings,
        "Ctrl+, should open the Settings page"
    );
    assert!(harness.find(Role::Button, "打开设置文件").is_some());
    harness.click(Role::Link, "后台服务");
    harness.frame();
    assert!(harness.find(Role::Button, "重启客户端").is_some());
    assert!(harness.find(Role::Button, "重启后台服务").is_some());

    harness.shortcut(Shortcut::command('n'));
    harness.frame();
    assert_eq!(harness.app.page, Page::Task);
    assert!(harness.app.session.is_none());
    let saved = AppConfig::load_or_default(&harness.app.paths);
    assert_eq!(
        saved.thinking_by_model.get("tokenlink/flash").map(String::as_str),
        Some("medium"),
        "Ctrl+N should start the Middle preset"
    );
    assert_eq!(
        saved.context_window_by_model.get("tokenlink/flash"),
        Some(&(300 * 1024))
    );

    // Alt+1 / Alt+2 / Alt+3 start a new conversation with the Easy / Middle / High preset.
    harness.shortcut(Shortcut::new('1').alt());
    harness.frame();
    let saved = AppConfig::load_or_default(&harness.app.paths);
    assert_eq!(
        saved.thinking_by_model.get("tokenlink/flash").map(String::as_str),
        Some("off"),
        "Alt+1 should start the Easy preset"
    );
    harness.shortcut(Shortcut::new('3').alt());
    harness.frame();
    let saved = AppConfig::load_or_default(&harness.app.paths);
    assert_eq!(
        saved.thinking_by_model.get("tokenlink/flash").map(String::as_str),
        Some("high"),
        "Alt+3 should start the High preset"
    );
    let _ = fs::remove_dir_all(root);
}

#[test]
fn trace_tab_summarizes_recorded_metrics() {
    use onez_core::session::SessionTrace;

    let (root, paths) = setup("trace-tab", true);
    let store = SessionStore::from_paths(&paths);
    let id = store
        .list()
        .first()
        .expect("fixture session")
        .id
        .clone();
    let mut session = store.load(&id).unwrap();
    let created = 1_700_000_000_000i64;
    session.created_at = created;
    session.updated_at = created + 5_000;
    let mut assistant = AssistantMessage::empty(Api::OpenaiCompletions, "p", "m", created + 1_000);
    assistant.stop_reason = StopReason::ToolUse;
    assistant.content = vec![
        Content::text("trace answer"),
        Content::ToolCall(ToolCall {
            kind: ToolCallType,
            id: "call-trace".into(),
            name: "read".into(),
            arguments: serde_json::json!({"path": "README.md"}),
            thought_signature: None,
            namespace: None,
            recorded: None,
        }),
    ];
    assistant.usage.input = 1_024;
    assistant.usage.cache_read = 1_024;
    assistant.usage.output = 256;
    let result = ToolResultMessage {
        role: ToolResultRole,
        tool_call_id: "call-trace".into(),
        tool_name: "read".into(),
        content: vec![Content::text("failed")],
        details: None,
        usage: None,
        added_tool_names: Vec::new(),
        is_error: true,
        timestamp: created + 2_000,
    };
    let mut final_reply =
        AssistantMessage::empty(Api::OpenaiCompletions, "p", "m", created + 5_000);
    final_reply.stop_reason = StopReason::Stop;
    final_reply.content = vec![Content::text("final answer")];
    session.messages = vec![
        AgentMessage::User(UserMessage::new(
            UserContent::Text("trace question".into()),
            created,
        )),
        AgentMessage::Assistant(Box::new(assistant)),
        AgentMessage::ToolResult(Box::new(result)),
        AgentMessage::Assistant(Box::new(final_reply)),
    ];
    session.trace = SessionTrace {
        recorded: true,
        turns: 3,
        model_ms: 2_500,
        tool_ms: 1_400,
        wait_user_ms: 0,
        first_reply_ms: vec![3_000, 1_000],
        first_token_ms: vec![1_400],
        ..SessionTrace::default()
    };
    store.save(&mut session).unwrap();

    let mut harness = Harness::with(Setup::new().size(1280, 820), OnezApp::new(paths));
    harness.frame();
    // The overview duration card also shows the output generation rate.
    let overview_labels: Vec<String> = harness
        .all(Role::Label)
        .into_iter()
        .filter_map(|element| element.name().map(str::to_string))
        .collect();
    assert!(
        overview_labels.iter().any(|label| label == "输出速率"),
        "overview should show the output rate label: {overview_labels:?}"
    );
    assert!(
        overview_labels.iter().any(|label| label == "102 tok/s"),
        "overview should show the output rate value: {overview_labels:?}"
    );
    click_inspector_tab(&mut harness, "轨迹");
    let labels: Vec<String> = harness
        .all(Role::Label)
        .into_iter()
        .filter_map(|element| element.name().map(str::to_string))
        .collect();
    assert!(
        labels.iter().any(|label| label.starts_with("开始于 ")),
        "trace header start time missing: {labels:?}"
    );
    for expected in [
        "5s",
        "模型",
        "2.5s",
        "工具",
        "1.4s",
        "其他",
        "1.1s",
        "首字延迟",
        "输出速率",
        "102 tok/s",
        "模型调用",
        "2 次",
        "工具调用",
        "1 次",
        "输入",
        "2K",
        "输出",
        "256",
        "全部",
        "思考",
        "读取文件 README.md",
    ] {
        assert!(
            labels.iter().any(|label| label == expected),
            "missing trace label {expected:?} in {labels:?}"
        );
    }
    assert!(
        labels.iter().any(|label| label.contains("共 3 轮")),
        "trace header should mention the turn count: {labels:?}"
    );

    // Clicking a turn header folds the whole turn; clicking again expands it.
    let turn_label = top_label(&harness, "第 1 轮");
    harness.click_at(turn_label.center());
    harness.frame();
    harness.frame();
    let collapsed: Vec<String> = harness
        .all(Role::Label)
        .into_iter()
        .filter_map(|element| element.name().map(str::to_string))
        .collect();
    assert!(
        !collapsed.iter().any(|label| label == "读取文件 README.md"),
        "collapsed turn should hide its events: {collapsed:?}"
    );
    harness.click_at(top_label(&harness, "第 1 轮").center());
    harness.frame();
    harness.frame();
    let expanded: Vec<String> = harness
        .all(Role::Label)
        .into_iter()
        .filter_map(|element| element.name().map(str::to_string))
        .collect();
    assert!(
        expanded.iter().any(|label| label == "读取文件 README.md"),
        "expanded turn should show its events again: {expanded:?}"
    );
    let _ = fs::remove_dir_all(root);
}

#[test]
fn changes_tab_hides_tool_process_artifacts_and_can_reveal_them() {
    let (root, paths) = setup("changes-artifacts", true);
    let workspace = root.join("project");
    let real = workspace.join("src").join("real.py");
    fs::create_dir_all(real.parent().unwrap()).unwrap();
    fs::write(&real, "value = 1\n").unwrap();
    let store = SessionStore::from_paths(&paths);
    let mut session = Session::new(&workspace);
    session.title = "Artifacts".into();
    let mut assistant = AssistantMessage::empty(Api::OpenaiCompletions, "p", "m", 1_000);
    assistant.stop_reason = StopReason::ToolUse;
    assistant.content = vec![
        Content::ToolCall(ToolCall {
            kind: ToolCallType,
            id: "call_scratch".into(),
            name: "write".into(),
            arguments: serde_json::json!({
                "path": "tmp_probe.py",
                "content": "print('probe')\n"
            }),
            thought_signature: None,
            namespace: None,
            recorded: None,
        }),
        Content::ToolCall(ToolCall {
            kind: ToolCallType,
            id: "call_real".into(),
            name: "edit".into(),
            arguments: serde_json::json!({
                "path": "src/real.py",
                "edits": [{"oldText": "value = 1", "newText": "value = 2"}]
            }),
            thought_signature: None,
            namespace: None,
            recorded: None,
        }),
        Content::ToolCall(ToolCall {
            kind: ToolCallType,
            id: "call_bash".into(),
            name: "bash".into(),
            arguments: serde_json::json!({"command": "python tmp_probe.py"}),
            thought_signature: None,
            namespace: None,
            recorded: None,
        }),
    ];
    let result = |id: &str, name: &str, text: &str| ToolResultMessage {
        role: ToolResultRole,
        tool_call_id: id.into(),
        tool_name: name.into(),
        content: vec![Content::text(text)],
        details: None,
        usage: None,
        added_tool_names: Vec::new(),
        is_error: false,
        timestamp: 2_000,
    };
    let mut last = AssistantMessage::empty(Api::OpenaiCompletions, "p", "m", 3_000);
    last.stop_reason = StopReason::Stop;
    last.content = vec![Content::text("done")];
    session.messages = vec![
        AgentMessage::User(UserMessage::new(
            UserContent::Text("fix the bug".into()),
            500,
        )),
        AgentMessage::Assistant(Box::new(assistant)),
        AgentMessage::ToolResult(Box::new(result("call_scratch", "write", "Wrote file"))),
        AgentMessage::ToolResult(Box::new(result("call_real", "edit", "Edited file"))),
        AgentMessage::ToolResult(Box::new(result("call_bash", "bash", "probe"))),
        AgentMessage::Assistant(Box::new(last)),
    ];
    store.save(&mut session).unwrap();
    onez_core::diff::save_snapshot(&paths, &session.id, "call_scratch", None, Some("print('probe')\n"))
        .unwrap();
    onez_core::diff::save_snapshot(
        &paths,
        &session.id,
        "call_real",
        Some("value = 1\n"),
        Some("value = 2\n"),
    )
    .unwrap();

    let mut app = OnezApp::new(paths);
    app.open_session(&session.id);
    let mut harness = Harness::with(Setup::new().size(1280, 820), app);
    harness.frame();
    click_inspector_tab(&mut harness, "变更");
    let labels: Vec<String> = harness
        .all(Role::Label)
        .into_iter()
        .filter_map(|element| element.name().map(str::to_string))
        .collect();
    assert!(labels.iter().any(|label| label == "real.py"));
    assert!(
        !labels.iter().any(|label| label == "tmp_probe.py"),
        "scratch script consumed by the shell should be hidden: {labels:?}"
    );
    let toggle = harness
        .all(Role::Button)
        .into_iter()
        .find(|button| {
            button
                .name()
                .is_some_and(|name| name.contains("已隐藏 1 个过程产物"))
        })
        .expect("hidden artifact toggle");
    harness.click_at(toggle.center());
    harness.frame();
    harness.frame();
    let labels: Vec<String> = harness
        .all(Role::Label)
        .into_iter()
        .filter_map(|element| element.name().map(str::to_string))
        .collect();
    assert!(
        labels.iter().any(|label| label == "tmp_probe.py"),
        "artifact should reappear after revealing: {labels:?}"
    );
    let _ = fs::remove_dir_all(root);
}

#[test]
fn interrupted_session_is_repaired_and_shows_a_notice() {
    use onez_core::session::INTERRUPTED_TOOL_NOTICE;

    let (root, paths) = setup("interrupted-session", true);
    let store = SessionStore::from_paths(&paths);
    let id = store.list().first().expect("fixture session").id.clone();
    let mut session = store.load(&id).unwrap();
    let mut assistant = AssistantMessage::empty(Api::OpenaiCompletions, "p", "m", 3);
    assistant.stop_reason = StopReason::ToolUse;
    assistant.content = vec![
        Content::text("still working"),
        Content::ToolCall(ToolCall {
            kind: ToolCallType,
            id: "call-dangling".into(),
            name: "read".into(),
            arguments: serde_json::json!({"path": "README.md"}),
            thought_signature: None,
            namespace: None,
            recorded: None,
        }),
    ];
    session.messages = vec![
        AgentMessage::User(UserMessage::new(UserContent::Text("do work".into()), 1)),
        AgentMessage::Assistant(Box::new(assistant)),
    ];
    store.save(&mut session).unwrap();

    let mut harness = Harness::with(Setup::new().size(1280, 820), OnezApp::new(paths));
    harness.frame();
    harness.app.open_session(&id);
    harness.frame();
    let labels: Vec<String> = harness
        .all(Role::Label)
        .into_iter()
        .filter_map(|element| element.name().map(str::to_string))
        .collect();
    assert!(
        labels.iter().any(|label| label.contains(INTERRUPTED_TOOL_NOTICE)),
        "interrupted turn notice missing: {labels:?}"
    );
    assert!(
        labels.iter().any(|label| label == "已停止生成"),
        "interrupted turn should render as stopped: {labels:?}"
    );
    let saved = store.load(&id).unwrap();
    assert!(
        matches!(
            saved.messages.last(),
            Some(AgentMessage::Assistant(assistant)) if assistant.stop_reason == StopReason::Aborted
        ),
        "daemon startup should persist the repaired transcript"
    );
    let _ = fs::remove_dir_all(root);
}

#[test]
fn sidebar_divider_drags_and_remembers_width() {
    let (root, paths) = setup("sidebar-resize", true);
    let mut harness = Harness::with(
        Setup::new().size(1280, 820),
        OnezApp::new(paths.clone()),
    );
    harness.frame();
    assert!(harness.app.sidebar_width.is_none());
    let splitter = harness
        .all(Role::Splitter)
        .into_iter()
        .next()
        .expect("the sidebar divider is the first resizable splitter");
    let center = splitter.center();

    // Dragging the divider right widens the sidebar.
    harness.drag_at(center, (center.0 + 80.0, center.1));
    harness.frame();
    let widened = harness
        .app
        .sidebar_width
        .expect("dragging records an explicit sidebar width");
    assert!(
        (widened - 336.0).abs() < 4.0,
        "expected about 336px after dragging 80px right from the default, got {widened}"
    );
    let saved = AppConfig::load_or_default(&paths);
    assert_eq!(saved.sidebar_width, Some(widened.round() as u32));

    // Dragging far left stops at the minimum width.
    let splitter = harness
        .all(Role::Splitter)
        .into_iter()
        .next()
        .expect("splitter remains after resizing");
    let center = splitter.center();
    harness.drag_at(center, (center.0 - 600.0, center.1));
    harness.frame();
    let narrowed = harness.app.sidebar_width.unwrap();
    assert!(
        (narrowed - 220.0).abs() < 0.5,
        "expected the sidebar to clamp at 220px, got {narrowed}"
    );

    // Dragging far right stops at the maximum width while leaving the conversation room.
    let splitter = harness
        .all(Role::Splitter)
        .into_iter()
        .next()
        .expect("splitter remains after resizing");
    let center = splitter.center();
    harness.drag_at(center, (center.0 + 1200.0, center.1));
    harness.frame();
    let widened = harness.app.sidebar_width.unwrap();
    assert!(
        (widened - 520.0).abs() < 0.5,
        "expected the sidebar to clamp at 520px, got {widened}"
    );
    let _ = fs::remove_dir_all(root);
}

#[test]
fn inspector_divider_drags_and_remembers_width() {
    let (root, paths) = setup("inspector-resize", true);
    let mut harness = Harness::with(
        Setup::new().size(1280, 820),
        OnezApp::new(paths.clone()),
    );
    harness.frame();
    assert!(harness.app.inspector_width.is_none());
    let splitter = harness
        .all(Role::Splitter)
        .into_iter()
        .last()
        .expect("the inspector divider is a resizable splitter");
    let center = splitter.center();

    // Dragging the divider left widens the inspector.
    harness.drag_at(center, (center.0 - 120.0, center.1));
    harness.frame();
    let widened = harness
        .app
        .inspector_width
        .expect("dragging records an explicit inspector width");
    assert!(
        (widened - 452.0).abs() < 4.0,
        "expected about 452px after dragging 120px left from the overview default, got {widened}"
    );
    let saved = AppConfig::load_or_default(&paths);
    assert_eq!(saved.inspector_width, Some(widened.round() as u32));

    // Dragging far right stops at the minimum width instead of collapsing the panel.
    let splitter = harness
        .all(Role::Splitter)
        .into_iter()
        .last()
        .expect("splitter remains after resizing");
    let center = splitter.center();
    harness.drag_at(center, (center.0 + 600.0, center.1));
    harness.frame();
    let narrowed = harness.app.inspector_width.unwrap();
    assert!(
        (narrowed - 260.0).abs() < 0.5,
        "expected the inspector to clamp at 260px, got {narrowed}"
    );
    let _ = fs::remove_dir_all(root);
}

#[test]
fn prompt_tab_shows_the_assembled_system_prompt() {
    let (root, paths) = setup("prompt-tab", false);
    let memory_dir = onez_core::memory::memory_dir_for(
        &paths,
        &root.join("project"),
        onez_core::memory::MemoryScope::User,
    );
    onez_core::memory::write_memory(
        &memory_dir,
        "reply_style",
        "---\nname: Reply style\ndescription: Prefer concise replies\n---\n\nPrefer concise replies.\n",
        None,
    )
    .unwrap();
    let mut harness = Harness::with(Setup::new().size(1280, 820), OnezApp::new(paths));
    harness.frame();
    click_inspector_tab(&mut harness, "配置");
    assert!(harness.find(Role::Label, "系统提示词").is_some());
    assert!(harness.find(Role::Label, "会话上下文").is_some());
    // The estimate is shown with K/M token units (never raw thousands separators).
    let labels: Vec<String> = harness
        .all(Role::Label)
        .into_iter()
        .filter_map(|element| element.name().map(str::to_string))
        .collect();
    assert!(
        labels
            .iter()
            .any(|label| label.contains("· 约 ") && label.ends_with("tokens")),
        "prompt token estimate missing: {labels:?}"
    );
    // Static system-prompt sections.
    for title in ["基础提示", "Working style", "Reply style", "Tools"] {
        assert!(
            harness
                .all(Role::Label)
                .iter()
                .any(|element| element.name() == Some(title)),
            "prompt section {title:?} should be listed"
        );
    }
    // Session-context sections live in their own card.
    for title in ["Environment", "Project instructions", "Memory", "Skills"] {
        assert!(
            harness
                .all(Role::Label)
                .iter()
                .any(|element| element.name() == Some(title)),
            "session-context section {title:?} should be listed"
        );
    }
    harness.app.prompt_sections_expanded.extend(
        ["基础提示", "Tools", "ctx:Environment", "ctx:Memory", "ctx:Skills"]
            .iter()
            .map(|title| title.to_string()),
    );
    harness.frame();
    let labels: Vec<String> = harness
        .all(Role::Label)
        .into_iter()
        .filter_map(|element| element.name().map(str::to_string))
        .collect();
    // System prompt is static; the session context carries the workspace state.
    let workspace_path = root.join("project").to_string_lossy().to_string();
    for needle in [
        "You are 1z",
        "native tool calls",
        "Prefer concise replies",
        "<available_skills>",
        "<name>code-review</name>",
        workspace_path.as_str(),
    ] {
        assert!(
            labels.iter().any(|label| label.contains(needle)),
            "assembled prompt missing {needle:?}: {labels:?}"
        );
    }
    let _ = fs::remove_dir_all(root);
}

#[test]
fn history_popover_lists_filters_and_scrolls_to_old_prompts() {
    let (root, paths) = setup("history-ui", false);
    let workspace = root.join("project");
    let store = SessionStore::from_paths(&paths);
    let mut session = Session::new(&workspace);
    session.title = "History".into();
    for i in 0..8 {
        let mut answer = AssistantMessage::empty(Api::OpenaiCompletions, "p", "m", 1_000 + i * 10);
        answer.stop_reason = StopReason::Stop;
        answer.content = vec![Content::text(format!(
            "answer {i} {}",
            "filler words ".repeat(120)
        ))];
        answer.usage.total_tokens = 1_000;
        session.messages.push(AgentMessage::User(UserMessage::new(
            UserContent::Text(format!("question {i} marker")),
            1_000 + i * 10,
        )));
        session.messages.push(AgentMessage::Assistant(Box::new(answer)));
    }
    store.save(&mut session).unwrap();
    let mut app = OnezApp::new(paths.clone());
    app.open_session(&session.id);
    let mut harness = Harness::with(Setup::new().size(1280, 820), app);
    harness.frame();
    harness.frame();

    // The transcript starts at the end of the conversation, so the oldest prompt is off-screen.
    let first = harness
        .find(Role::Label, "question 0 marker")
        .expect("oldest prompt exists in the transcript");
    assert!(
        first.rect().y < 0.0,
        "oldest prompt should start off-screen, y={}",
        first.rect().y
    );

    // Open the history popover from the composer toolbar.
    harness.click(Role::Button, "历史提问");
    harness.frame();
    assert!(harness.find(Role::Label, "历史提问 (8)").is_some());

    // Filter entries with the search field.
    harness.click(Role::TextInput, "搜索提问");
    harness.type_text("question 0");
    harness.frame();
    let visible_rows: Vec<String> = harness
        .all(Role::Label)
        .into_iter()
        .filter(|element| element.rect().y > 0.0 && element.rect().y < 800.0)
        .filter_map(|element| element.name().map(str::to_string))
        .filter(|name| name.starts_with("question ") && name.ends_with(" marker"))
        .collect();
    assert!(visible_rows.iter().any(|name| name == "question 0 marker"));
    for i in 1..7 {
        assert!(
            !visible_rows.contains(&format!("question {i} marker")),
            "question {i} should be filtered out: {visible_rows:?}"
        );
    }

    // Clicking the entry jumps the transcript back to that message.
    let row = harness
        .all(Role::Label)
        .into_iter()
        .find(|element| element.name() == Some("question 0 marker") && element.rect().y > 0.0)
        .expect("filtered history row");
    harness.click_at(row.center());
    harness.frame();
    harness.frame();
    let first = harness
        .find(Role::Label, "question 0 marker")
        .expect("oldest prompt after jump");
    assert!(
        first.rect().y > 0.0 && first.rect().y < 800.0,
        "oldest prompt should be scrolled into view, y={}",
        first.rect().y
    );
    assert!(harness.app.history_query.is_empty());
    let _ = fs::remove_dir_all(root);
}

#[test]
fn session_mcp_toggle_persists_overrides_including_globally_disabled() {
    let (root, paths) = setup("mcp-toggle", true);
    let mcp_path = paths.ensure_codebuddy_mcp_file().unwrap();
    fs::write(
        &mcp_path,
        r#"{
  "mcpServers": {
    "fake": { "command": "onez-nonexistent-mcp", "args": [] },
    "global-off": { "command": "onez-nonexistent-mcp", "args": [], "disabled": true }
  }
}"#,
    )
    .unwrap();
    let mut harness = Harness::with(Setup::new().size(1280, 1000), OnezApp::new(paths.clone()));
    harness.frame();
    let session_id = harness
        .app
        .session
        .as_ref()
        .expect("restored session")
        .id
        .clone();
    click_inspector_tab(&mut harness, "配置");
    // Let the background MCP probes settle so row heights stop changing under the pointer.
    settle_mcp_probes(&mut harness);
    assert!(harness
        .all(Role::Button)
        .iter()
        .any(|button| button.name() == Some("管理")));
    assert!(harness.find(Role::Switch, "在本会话启用 fake").is_some());
    assert!(harness.find(Role::Switch, "在本会话启用 global-off").is_some());
    assert!(
        harness.find(Role::Label, "全局已停用").is_none(),
        "globally disabled MCP servers must not be locked out of session overrides"
    );

    // Disable a globally enabled server for this session.
    harness.click(Role::Switch, "在本会话启用 fake");
    harness.frame();
    assert_eq!(
        harness.app.session.as_ref().unwrap().mcp_overrides.get("fake"),
        Some(&false)
    );
    let saved = harness.app.store.load(&session_id).unwrap();
    assert_eq!(saved.mcp_overrides.get("fake"), Some(&false));

    // Re-enable it for this session.
    harness.click(Role::Switch, "在本会话启用 fake");
    harness.frame();
    assert_eq!(
        harness.app.session.as_ref().unwrap().mcp_overrides.get("fake"),
        Some(&true)
    );
    let saved = harness.app.store.load(&session_id).unwrap();
    assert_eq!(saved.mcp_overrides.get("fake"), Some(&true));

    // Enable a globally disabled server for this session.
    settle_mcp_probes(&mut harness);
    harness.click(Role::Switch, "在本会话启用 global-off");
    harness.frame();
    assert_eq!(
        harness
            .app
            .session
            .as_ref()
            .unwrap()
            .mcp_overrides
            .get("global-off"),
        Some(&true)
    );
    let saved = harness.app.store.load(&session_id).unwrap();
    assert_eq!(saved.mcp_overrides.get("global-off"), Some(&true));
    assert!(harness.find(Role::Label, "MCP 服务 2 / 2").is_some());
    let _ = fs::remove_dir_all(root);
}

#[test]
fn mcp_probes_live_server_and_displays_available_tools() {
    let python = ["python", "python3", "py"].into_iter().find(|candidate| {
        let mut cmd = std::process::Command::new(candidate);
        if *candidate == "py" {
            cmd.args(["-c", "print('ok')"]);
        } else {
            cmd.arg("--version");
        }
        cmd.stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok()
    });
    let Some(python) = python else {
        eprintln!("python is not available; skipping live MCP probe UI test");
        return;
    };
    let (root, paths) = setup("mcp-probe-ui", true);
    let script = root.join("fake_mcp.py");
    fs::write(
        &script,
        r#"
import sys, json
for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    msg = json.loads(line)
    method = msg.get("method")
    mid = msg.get("id")
    if method == "initialize":
        reply = {"jsonrpc": "2.0", "id": mid, "result": {"protocolVersion": "2024-11-05", "capabilities": {"tools": {}}, "serverInfo": {"name": "fake", "version": "1.0"}}}
    elif method == "tools/list":
        reply = {"jsonrpc": "2.0", "id": mid, "result": {"tools": [
            {"name": "echo", "description": "Echo text back", "inputSchema": {"type": "object", "properties": {}}},
            {"name": "sum", "description": "Add two numbers", "inputSchema": {"type": "object", "properties": {}}}
        ]}}
    elif mid is None:
        continue
    else:
        reply = {"jsonrpc": "2.0", "id": mid, "error": {"code": -32601, "message": "unknown"}}
    print(json.dumps(reply), flush=True)
"#,
    )
    .unwrap();
    let mcp_path = paths.ensure_codebuddy_mcp_file().unwrap();
    let config = serde_json::json!({
        "mcpServers": {
            "debug-mcp": {
                "command": python,
                "args": ["-u", script.to_string_lossy()],
                "disabled": true
            }
        }
    });
    fs::write(&mcp_path, serde_json::to_string_pretty(&config).unwrap()).unwrap();

    let mut harness = Harness::with(Setup::new().size(1280, 1000), OnezApp::new(paths.clone()));
    harness.frame();
    click_inspector_tab(&mut harness, "配置");
    assert!(harness.find(Role::Label, "MCP 服务 0 / 1").is_some());

    // Turn on the globally disabled server for this session; it immediately probes and shows tools.
    harness.click(Role::Switch, "在本会话启用 debug-mcp");
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        harness.frame();
        if harness.find(Role::Label, "2 工具").is_some() {
            break;
        }
        std::thread::sleep(Duration::from_millis(40));
    }
    assert!(
        harness.find(Role::Label, "2 工具").is_some(),
        "expected connected tool count badge in Config panel"
    );
    assert!(
        harness.find(Role::Label, "echo").is_some(),
        "expected available tool `echo` to be displayed"
    );
    assert!(
        harness.find(Role::Label, "sum").is_some(),
        "expected available tool `sum` to be displayed"
    );

    // Clicking "管理" jumps straight to Settings -> MCP and reuses the probed tool list.
    let manage = harness
        .all(Role::Button)
        .into_iter()
        .filter(|button| button.name() == Some("管理"))
        .nth(1)
        .expect("MCP card manage button");
    harness.click_at(manage.center());
    harness.frame();
    assert_eq!(harness.app.page, Page::Settings);
    assert_eq!(
        harness.app.settings_section,
        onez_desktop::app::SettingsSection::Mcp
    );
    assert!(harness.find(Role::Label, "已连通 · 2 工具").is_some());
    assert!(harness.find(Role::Label, "可用工具（2）").is_some());
    assert!(harness.find(Role::Label, "echo").is_some());
    assert!(harness.find(Role::Label, "sum").is_some());
    let _ = fs::remove_dir_all(root);
}

#[test]
fn settings_mcp_section_reads_codebuddy_config_and_offers_open_button() {
    let (root, paths) = setup("mcp-settings", false);
    let mcp_path = paths.ensure_codebuddy_mcp_file().unwrap();
    assert!(
        mcp_path.ends_with(".codebuddy/mcp.json") || mcp_path.ends_with(".codebuddy\\mcp.json"),
        "default CodeBuddy MCP file is ~/.codebuddy/mcp.json, got {}",
        mcp_path.display()
    );
    fs::write(
        &mcp_path,
        r#"{
  // CodeBuddy shared MCP config (JSONC)
  "mcpServers": {
    "filesystem": { "command": "onez-nonexistent-fs", "args": ["-y", "@pkg/server"], },
    "off": { "command": "onez-nonexistent-off", "args": ["server.py"], "disabled": true },
    "remote": { "url": "http://127.0.0.1:9/mcp", "transportType": "http" },
    "bad": { "url": "http://localhost:9001/mcp", "transportType": "grpc" }
  }
}"#,
    )
    .unwrap();
    let mut harness = Harness::with(Setup::new().size(1280, 1000), OnezApp::new(paths.clone()));
    harness.frame();
    harness.app.navigate(Page::Settings);
    harness.frame();
    harness.click(Role::Link, "MCP 服务");
    harness.frame();
    assert!(harness.find(Role::Button, "配置 MCP").is_some());
    assert!(harness.find(Role::Button, "检测连通性").is_some());
    assert!(harness.find(Role::Label, "filesystem").is_some());
    assert!(harness.find(Role::Label, "off").is_some());
    assert!(harness.find(Role::Label, "remote").is_some());
    assert!(harness.find(Role::Label, "bad").is_some());
    let labels: Vec<String> = harness
        .all(Role::Label)
        .into_iter()
        .filter_map(|element| element.name().map(str::to_string))
        .collect();
    assert_eq!(labels.iter().filter(|label| *label == "默认启用").count(), 2);
    assert!(labels.iter().any(|label| label == "默认停用"));
    assert!(labels.iter().any(|label| label == "不支持"));
    assert!(labels.iter().any(|label| label == "streamable-http"));
    let _ = fs::remove_dir_all(root);
}

#[test]
fn settings_restarts_embedded_daemon_and_reconnects() {
    let (root, paths) = setup("daemon-restart", true);
    let mut harness = Harness::with(Setup::new().size(1280, 1000), OnezApp::new(paths.clone()));
    harness.frame();
    let session_id = harness
        .app
        .session
        .as_ref()
        .expect("restored session")
        .id
        .clone();
    assert!(harness.app.local_daemon());

    harness.app.navigate(Page::Settings);
    harness.frame();
    harness.click(Role::Link, "后台服务");
    harness.frame();
    assert!(harness.find(Role::Button, "重启后台服务").is_some());
    let labels: Vec<String> = harness
        .all(Role::Label)
        .into_iter()
        .filter_map(|element| element.name().map(str::to_string))
        .collect();
    assert!(labels.iter().any(|label| label == "后台服务"), "{labels:?}");
    assert!(labels.iter().any(|label| label == "进程内"), "{labels:?}");

    // The button asks for confirmation before restarting.
    harness.click(Role::Button, "重启后台服务");
    harness.frame();
    assert!(harness.app.pending_restart_daemon);
    assert!(harness.find(Role::Button, "重启").is_some());

    harness.click(Role::Button, "重启");
    harness.frame();
    harness.frame();
    assert!(!harness.app.pending_restart_daemon);
    assert!(!harness.app.restarting_daemon);
    assert!(harness.app.service.is_some());
    assert_eq!(
        harness
            .app
            .session
            .as_ref()
            .map(|session| session.id.as_str()),
        Some(session_id.as_str()),
        "the current session stays loaded after reconnecting"
    );
    let sessions = harness
        .app
        .service
        .as_ref()
        .unwrap()
        .list_sessions()
        .expect("the new daemon answers requests");
    assert!(sessions.iter().any(|session| session.id == session_id));
    let _ = fs::remove_dir_all(root);
}

#[test]
fn task_presets_load_from_user_config_and_apply_configuration() {
    let (root, paths) = setup("presets", false);
    let workspace = root.join("project");
    let mut config = AppConfig::load_or_default(&paths);
    config
        .upsert_provider(&ProviderForm {
            id: "tokenlink".into(),
            name: "TokenLink".into(),
            api: "openai-completions".into(),
            base_url: "https://tokenlink.example/v1".into(),
            api_key: "sk-test".into(),
            models: vec![
                ProviderModelForm {
                    id: "flash".into(),
                    context_window: "1M".into(),
                    thinking_levels: "off,low,medium,high".into(),
                    supports_images: true,
                },
                ProviderModelForm {
                    id: "pro".into(),
                    context_window: "1M".into(),
                    thinking_levels: "off,high".into(),
                    supports_images: true,
                },
            ],
        })
        .unwrap();
    config.add_workspace(&workspace);
    config.presets.easy = TaskPreset {
        model: Some("tokenlink/flash".into()),
        context_window: Some("64K".into()),
        thinking_level: Some("off".into()),
    };
    config.presets.middle = TaskPreset {
        model: None,
        context_window: Some("300K".into()),
        thinking_level: Some("medium".into()),
    };
    config.presets.high = TaskPreset {
        model: Some("tokenlink/pro".into()),
        context_window: Some("1M".into()),
        thinking_level: Some("high".into()),
    };
    config.save(&paths).unwrap();

    let mut app = OnezApp::new(paths.clone());
    app.set_workspace(workspace.clone());
    let mut harness = Harness::with(Setup::new().size(1280, 820), app);
    harness.frame();
    for label in ["Easy", "Middle", "High"] {
        assert!(
            harness
                .all(Role::Label)
                .iter()
                .any(|element| element.name() == Some(label)),
            "sidebar preset button {label:?} missing"
        );
    }

    assert!(harness.app.start_with_preset(PresetLevel::Easy));
    let saved = AppConfig::load_or_default(&paths);
    assert_eq!(saved.selected_model_key().as_deref(), Some("tokenlink/flash"));
    assert_eq!(saved.thinking_by_model.get("tokenlink/flash").map(String::as_str), Some("off"));
    assert_eq!(
        saved.context_window_by_model.get("tokenlink/flash"),
        Some(&(64 * 1024))
    );
    assert_eq!(
        saved.presets.middle.context_window.as_deref(),
        Some("300K"),
        "presets persist in the user config alongside other settings"
    );
    assert!(harness.app.session.is_none(), "preset starts a fresh task");

    assert!(harness.app.start_with_preset(PresetLevel::Middle));
    let saved = AppConfig::load_or_default(&paths);
    assert_eq!(saved.selected_model_key().as_deref(), Some("tokenlink/flash"));
    assert_eq!(
        saved.thinking_by_model.get("tokenlink/flash").map(String::as_str),
        Some("medium")
    );
    assert_eq!(
        saved.context_window_by_model.get("tokenlink/flash"),
        Some(&(300 * 1024))
    );

    assert!(harness.app.start_with_preset(PresetLevel::High));
    let saved = AppConfig::load_or_default(&paths);
    assert_eq!(saved.selected_model_key().as_deref(), Some("tokenlink/pro"));
    assert_eq!(saved.thinking_by_model.get("tokenlink/pro").map(String::as_str), Some("high"));
    assert!(!saved.context_window_by_model.contains_key("tokenlink/pro"));
    let _ = fs::remove_dir_all(root);
}

#[test]
fn top_bar_shows_fork_lineage_and_sidebar_renames_sessions() {
    let (root, paths) = setup("lineage", true);
    let store = SessionStore::from_paths(&paths);
    let source_id = store.list().first().expect("fixture session").id.clone();
    let mut branch_a = store.fork_at_assistant(&source_id, 1).unwrap();
    branch_a.title = "Branch A".into();
    store.save(&mut branch_a).unwrap();
    let mut branch_b = store.fork_at_assistant(&source_id, 3).unwrap();
    branch_b.title = "Branch B".into();
    store.save(&mut branch_b).unwrap();

    let mut harness = Harness::with(Setup::new().size(1400, 900), OnezApp::new(paths));
    harness.frame();
    harness.frame();

    // Top bar keeps the workspace visible even with a long session title.
    let workspace_labels: Vec<_> = harness
        .all(Role::Label)
        .into_iter()
        .filter(|element| element.name() == Some("project") && element.rect().x > 260.0)
        .collect();
    assert!(
        !workspace_labels.is_empty(),
        "workspace name must stay visible in the top bar"
    );

    // Source top bar lists its branches in a dropdown; no names/counts are shown on the button.
    let branches_btn = harness.find(Role::Button, "Branches").expect("branches button");
    harness.click_at(branches_btn.center());
    harness.frame();
    let item = harness
        .find(Role::MenuItem, "↳ Branch A")
        .expect("branch dropdown item");
    harness.click_at(item.center());
    harness.frame();
    assert_eq!(
        harness.app.session.as_ref().expect("active session").id,
        branch_a.id
    );

    // The fork's top bar links back to its source via the fixed "From" button.
    let link = harness
        .find(Role::Button, "From")
        .expect("source lineage link");
    harness.click_at(link.center());
    harness.frame();
    assert_eq!(
        harness.app.session.as_ref().expect("active session").id,
        source_id
    );

    // Sidebar stays flat: the fork row has no inline lineage labels.
    let labels: Vec<String> = harness
        .all(Role::Label)
        .into_iter()
        .filter_map(|element| element.name().map(str::to_string))
        .collect();
    assert!(
        !labels.iter().any(|label| label.starts_with("↳ ")),
        "sidebar must stay flat: {labels:?}"
    );

    // Right-click the session row: no favorite entry; copy session ID copies the id, and
    // tags use solid color dots.
    let row = harness
        .all(Role::Label)
        .into_iter()
        .find(|element| {
            element.name() == Some("Existing task") && element.rect().x < 270.0
        })
        .expect("sidebar session row");
    harness.secondary_click_at(row.center());
    harness.frame();
    assert!(
        harness.find(Role::MenuItem, "收藏会话").is_none(),
        "favorites should not be offered"
    );
    let output = harness.click(Role::MenuItem, "复制对话 ID");
    assert_eq!(output.clipboard.as_deref(), Some(source_id.as_str()));
    harness.frame();
    // Open the tag submenu and toggle one preset color tag on the row.
    let row = harness
        .all(Role::Label)
        .into_iter()
        .find(|element| {
            element.name() == Some("Existing task") && element.rect().x < 270.0
        })
        .expect("sidebar session row");
    harness.secondary_click_at(row.center());
    harness.frame();
    let tag_item = harness.find(Role::MenuItem, "标签").expect("tag submenu");
    harness.click_at(tag_item.center());
    harness.frame();
    harness.frame();
    let red = harness
        .find(Role::MenuItemCheckBox, "红色")
        .expect("tag submenu item");
    harness.click_at(red.center());
    harness.frame();
    harness.frame();
    assert_eq!(
        harness.app.store.load(&source_id).unwrap().tags,
        vec!["red".to_string()]
    );

    // The sidebar tabs are 空间 / 时间 / 标签, with no separate filter chips.
    harness.click(Role::RadioButton, "标签");
    harness.frame();
    assert_eq!(harness.app.sidebar_mode, SidebarMode::ByTag);
    let labels: Vec<String> = harness
        .all(Role::Label)
        .into_iter()
        .filter_map(|element| element.name().map(str::to_string))
        .collect();
    assert!(
        labels.iter().any(|label| label == "Existing task"),
        "tagged session should appear in the Tag tab: {labels:?}"
    );
    assert!(
        labels.iter().all(|label| label != "红色" && label != "未标记"),
        "Tag tab should be a flat sorted list without tag section headers: {labels:?}"
    );
    assert!(
        labels.iter().all(|label| label != "仅收藏" && label != "全部"),
        "filter chips should be gone: {labels:?}"
    );
    harness.click(Role::RadioButton, "空间");
    harness.frame();
    assert_eq!(harness.app.sidebar_mode, SidebarMode::ByWorkspace);

    // Right-click rename from the sidebar context menu.
    let row = harness
        .all(Role::Label)
        .into_iter()
        .find(|element| {
            element.name() == Some("Existing task") && element.rect().x < 270.0
        })
        .expect("sidebar session row");
    harness.secondary_click_at(row.center());
    harness.frame();
    harness.click(Role::MenuItem, "重命名");
    harness.frame();
    harness.app.rename_session_input = "Renamed task".into();
    harness.frame();
    harness.click(Role::Button, "保存");
    harness.frame();
    assert_eq!(
        harness.app.session.as_ref().expect("active session").title,
        "Renamed task"
    );
    assert_eq!(harness.app.store.load(&source_id).unwrap().title, "Renamed task");
    assert!(harness.app.summaries.iter().any(|summary| summary.title == "Renamed task"));

    // Deleting the source keeps the fork usable and labels the source as deleted.
    harness.app.open_session(&branch_a.id);
    harness.frame();
    harness.app.delete_session(&source_id);
    harness.frame();
    harness.frame();
    assert!(
        harness.find(Role::Button, "From").is_some(),
        "deleted source should still keep the fixed From marker"
    );
    let from = harness.find(Role::Button, "From").unwrap();
    harness.click_at(from.center());
    harness.frame();
    assert!(
        harness.app.session.as_ref().is_some_and(|session| session.id == branch_a.id),
        "clicking From with a deleted source must not navigate"
    );
    assert!(harness.app.store.load(&branch_a.id).is_some());

    // Right-click deleting a session from the sidebar removes it immediately, with no
    // confirmation dialog.
    let row = harness
        .all(Role::Label)
        .into_iter()
        .find(|element| {
            element.name() == Some("Renamed task") && element.rect().x < 270.0
        });
    assert!(row.is_none(), "source row should already be gone");
    let branch_row = harness
        .all(Role::Label)
        .into_iter()
        .find(|element| element.name() == Some(&branch_a.title) && element.rect().x < 270.0)
        .expect("branch row");
    harness.secondary_click_at(branch_row.center());
    harness.frame();
    harness.click(Role::MenuItem, "删除会话");
    harness.frame();
    assert!(harness.app.store.load(&branch_a.id).is_none());
    assert!(harness.app.session.is_none());
    assert!(
        harness.find(Role::Button, "删除").is_none(),
        "no confirmation dialog"
    );
    let _ = fs::remove_dir_all(root);
}

#[test]
fn sidebar_row_status_replaces_time_for_running_waiting_unread_and_error() {
    let (root, paths) = setup("sidebar-status", true);
    let mut harness = Harness::with(Setup::new().size(1280, 820), OnezApp::new(paths));
    harness.frame();
    let session_id = harness
        .app
        .session
        .as_ref()
        .expect("restored session")
        .id
        .clone();

    // Running: the spinner replaces the timestamp on the conversation row.
    let mut running = RunUi::default();
    let mut streaming = AssistantMessage::empty(Api::OpenaiCompletions, "p", "m", 1);
    streaming.content = vec![Content::text("working")];
    running.streaming = Some(streaming);
    harness.app.runs.insert(session_id.clone(), running);
    harness.frame();
    assert_eq!(
        harness.app.session_status(&session_id),
        Some(SessionStatus::Running)
    );
    assert!(harness.find(Role::ProgressIndicator, "进行中").is_some());

    // Waiting: an open run that is waiting for the model shows the waiting state.
    harness
        .app
        .runs
        .get_mut(&session_id)
        .unwrap()
        .streaming = None;
    harness.frame();
    assert_eq!(
        harness.app.session_status(&session_id),
        Some(SessionStatus::Waiting)
    );
    assert!(harness.find(Role::Image, "等待中").is_some());

    // Error: a failed run shows the error state.
    harness.app.runs.remove(&session_id);
    harness.app.run_errors.insert(session_id.clone(), "boom".into());
    harness.frame();
    assert_eq!(
        harness.app.session_status(&session_id),
        Some(SessionStatus::Error)
    );
    assert!(harness.find(Role::Image, "错误").is_some());
    harness.app.run_errors.remove(&session_id);

    // Unread: a background conversation that completes without being viewed is marked unread,
    // and opening it clears the marker.
    let workspace = root.join("project");
    let mut background = Session::new(&workspace);
    background.title = "Background task".into();
    harness.app.store.save(&mut background).unwrap();
    harness.app.refresh_summaries();
    harness.frame();
    {
        let mut events = harness.app.events.lock().unwrap();
        events.push_back(AppEvent::Ui(UiEvent::RunFinished {
            session_id: background.id.clone(),
            messages: Vec::new(),
            aborted: false,
            error: None,
        }));
    }
    harness.frame();
    assert_eq!(
        harness.app.session_status(&background.id),
        Some(SessionStatus::Unread)
    );
    assert!(harness.find(Role::Image, "未读").is_some());

    let row = harness
        .all(Role::Label)
        .into_iter()
        .find(|element| element.name() == Some("Background task") && element.rect().x < 270.0)
        .expect("background session row");
    harness.click_at(row.center());
    harness.frame();
    assert_eq!(
        harness.app.session.as_ref().expect("opened session").id,
        background.id
    );
    assert!(!harness.app.completed_unread.contains(&background.id));
    assert!(harness.find(Role::Image, "未读").is_none());
    let _ = fs::remove_dir_all(root);
}

#[test]
fn sidebar_switches_between_workspace_and_time_grouping() {
    let (root, paths) = setup("sidebar-time", true);
    let mut harness = Harness::with(Setup::new().size(1280, 820), OnezApp::new(paths));
    harness.frame();
    assert_eq!(harness.app.sidebar_mode, SidebarMode::ByWorkspace);
    harness.click(Role::RadioButton, "时间");
    harness.frame();
    assert_eq!(harness.app.sidebar_mode, SidebarMode::ByTime);
    let labels: Vec<String> = harness
        .all(Role::Label)
        .into_iter()
        .filter_map(|element| element.name().map(str::to_string))
        .collect();
    assert!(
        labels.iter().any(|label| label == "今天" || label == "昨天"),
        "time grouping header missing: {labels:?}"
    );
    assert!(
        labels.iter().any(|label| label == "project"),
        "time rows should show the workspace name: {labels:?}"
    );
    harness.click(Role::RadioButton, "空间");
    harness.frame();
    assert_eq!(harness.app.sidebar_mode, SidebarMode::ByWorkspace);
    let _ = fs::remove_dir_all(root);
}

#[test]
fn sidebar_sticky_header_pins_and_toggles_the_scrolled_group() {
    let (root, paths) = setup("sidebar-sticky", false);
    let workspace = root.join("project");
    let store = SessionStore::from_paths(&paths);
    for index in 0..30 {
        let mut session = Session::new(&workspace);
        session.title = format!("Task {index}");
        store.save(&mut session).unwrap();
    }
    let mut harness = Harness::with(Setup::new().size(1280, 820), OnezApp::new(paths));
    let ws_key = workspace.to_string_lossy().to_string();
    harness.app.show_all_ws.insert(ws_key.clone());
    harness.frame();
    harness.frame();

    // Scroll the conversation list until the workspace header is out of view.
    harness.scroll_at((128.0, 520.0), 0.0, 500.0);
    harness.frame();
    harness.frame();
    let pinned = harness
        .all(Role::Label)
        .into_iter()
        .find(|element| {
            element.name() == Some("project")
                && element.rect().y > 150.0
                && element.rect().y < 260.0
        })
        .expect("workspace header should stay pinned at the top of the list");
    harness.click_at(pinned.center());
    harness.frame();
    harness.frame();
    assert!(
        !harness.app.expanded_ws.contains(&ws_key),
        "clicking the pinned workspace header should collapse the group"
    );
    let _ = fs::remove_dir_all(root);
}

#[test]
fn config_tab_skill_switch_persists_disabled_skills() {
    let (root, paths) = setup("skill-toggle", true);
    let mut harness = Harness::with(Setup::new().size(1280, 1000), OnezApp::new(paths.clone()));
    harness.frame();
    click_inspector_tab(&mut harness, "配置");
    assert!(
        harness
            .all(Role::Label)
            .iter()
            .all(|element| element.name() != Some("模型")),
        "the duplicate model card is gone from the Config tab"
    );
    let session_id = harness
        .app
        .session
        .as_ref()
        .expect("restored session")
        .id
        .clone();
    harness.click(Role::Switch, "在本会话启用技能 code-review");
    harness.frame();
    assert_eq!(
        harness.app.session.as_ref().unwrap().disabled_skills,
        vec!["code-review".to_string()]
    );
    let saved = harness.app.store.load(&session_id).unwrap();
    assert_eq!(saved.disabled_skills, vec!["code-review".to_string()]);
    harness.click(Role::Switch, "在本会话启用技能 code-review");
    harness.frame();
    assert!(harness.app.session.as_ref().unwrap().disabled_skills.is_empty());
    let _ = fs::remove_dir_all(root);
}

#[test]
fn skills_page_skill_switch_persists_disabled_skills() {
    let (root, paths) = setup("skill-page-toggle", true);
    let mut harness = Harness::with(Setup::new().size(1280, 820), OnezApp::new(paths.clone()));
    harness.app.navigate(Page::Skills);
    harness.frame();
    let session_id = harness
        .app
        .session
        .as_ref()
        .expect("restored session")
        .id
        .clone();
    harness.click(Role::Switch, "在本会话启用技能 code-review");
    harness.frame();
    assert_eq!(
        harness.app.session.as_ref().unwrap().disabled_skills,
        vec!["code-review".to_string()]
    );
    let saved = harness.app.store.load(&session_id).unwrap();
    assert_eq!(saved.disabled_skills, vec!["code-review".to_string()]);
    harness.click(Role::Switch, "在本会话启用技能 code-review");
    harness.frame();
    assert!(harness.app.session.as_ref().unwrap().disabled_skills.is_empty());
    let _ = fs::remove_dir_all(root);
}

#[test]
fn changes_inline_preview_accepts_and_rolls_back_files() {
    let (root, paths) = setup("changes-rollback", true);
    let workspace = root.join("project");
    let target = workspace.join("src").join("demo.rs");
    fs::create_dir_all(target.parent().unwrap()).unwrap();
    fs::write(&target, "new line\n").unwrap();
    let store = SessionStore::from_paths(&paths);
    let mut session = Session::new(&workspace);
    session.title = "Rollback demo".into();
    let mut assistant = AssistantMessage::empty(Api::OpenaiCompletions, "p", "m", 1_000);
    assistant.stop_reason = StopReason::ToolUse;
    assistant.content = vec![Content::ToolCall(ToolCall {
        kind: ToolCallType,
        id: "call_rollback".into(),
        name: "edit".into(),
        arguments: serde_json::json!({
            "path": "src/demo.rs",
            "edits": [{"oldText": "old line", "newText": "new line"}]
        }),
        thought_signature: None,
        namespace: None,
        recorded: None,
    })];
    let result = ToolResultMessage {
        role: ToolResultRole,
        tool_call_id: "call_rollback".into(),
        tool_name: "edit".into(),
        content: vec![Content::text("Edited file")],
        details: None,
        usage: None,
        added_tool_names: Vec::new(),
        is_error: false,
        timestamp: 2_000,
    };
    session.messages = vec![
        AgentMessage::User(UserMessage::new(UserContent::Text("edit it".into()), 500)),
        AgentMessage::Assistant(Box::new(assistant)),
        AgentMessage::ToolResult(Box::new(result)),
    ];
    store.save(&mut session).unwrap();
    onez_core::diff::save_snapshot(
        &paths,
        &session.id,
        "call_rollback",
        Some("old line\n"),
        Some("new line\n"),
    )
    .unwrap();

    let mut app = OnezApp::new(paths.clone());
    app.open_session(&session.id);
    let mut harness = Harness::with(Setup::new().size(1280, 820), app);
    harness.frame();
    click_inspector_tab(&mut harness, "变更");
    harness.frame();
    assert!(harness.find(Role::Button, "回滚此文件").is_none());
    assert!(
        harness.find(Role::Button, "接受 1 项").is_none(),
        "batch accept is gone; changes are always applied"
    );

    harness.click_at(top_label(&harness, "demo.rs").center());
    harness.frame();
    let diff_window = OnezApp::diff_window();
    harness.ctx.set_windows(diff_window, &[cpui::Window::MAIN, diff_window]);
    harness.frame();
    harness.frame();
    assert!(harness.find(Role::Button, "回滚此文件").is_some());
    harness.click(Role::Button, "回滚此文件");
    harness.frame();
    assert_eq!(fs::read_to_string(&target).unwrap(), "old line\n");
    let _ = fs::remove_dir_all(root);
}

#[test]
fn overview_shows_live_todo_progress_and_toggles_long_lists() {
    use onez_core::{TodoItem, TodoStatus};

    let (root, paths) = setup("overview-todos", true);
    let mut harness = Harness::with(Setup::new().size(1280, 820), OnezApp::new(paths));
    harness.frame();
    assert_eq!(harness.app.right_tab, RightTab::Overview);
    assert!(
        harness.find(Role::Label, "任务进度").is_none(),
        "empty sessions should not clutter Overview with a todo card"
    );

    let session_id = harness.app.session.as_ref().unwrap().id.clone();
    harness
        .app
        .events
        .lock()
        .unwrap()
        .push_back(AppEvent::Ui(UiEvent::TodosUpdated {
            session_id: session_id.clone(),
            todos: vec![
                TodoItem {
                    id: "1".into(),
                    content: "梳理核心数据结构".into(),
                    status: TodoStatus::Completed,
                    active_form: None,
                },
                TodoItem {
                    id: "2".into(),
                    content: "实现概览进度卡片".into(),
                    status: TodoStatus::InProgress,
                    active_form: Some("正在实现概览进度卡片".into()),
                },
                TodoItem {
                    id: "3".into(),
                    content: "补齐测试与验证".into(),
                    status: TodoStatus::Pending,
                    active_form: None,
                },
            ],
        }));
    harness.frame();

    assert!(harness.find(Role::Label, "任务进度").is_some());
    assert!(harness.find(Role::Label, "进行中").is_some());
    assert!(harness.find(Role::Label, "1/3").is_some());
    assert!(harness.find(Role::Label, "梳理核心数据结构").is_some());
    assert!(harness.find(Role::Label, "正在实现概览进度卡片").is_some());
    assert!(harness.find(Role::Label, "补齐测试与验证").is_some());
    assert!(harness
        .find(Role::Label, "已完成 1 · 进行中 1 · 待处理 1")
        .is_some());

    // Long todo lists collapse to 6 items and expand on click.
    let long_todos: Vec<TodoItem> = (1..=8)
        .map(|i| TodoItem {
            id: i.to_string(),
            content: format!("任务步骤 {i}"),
            status: if i <= 4 {
                TodoStatus::Completed
            } else if i == 5 {
                TodoStatus::InProgress
            } else {
                TodoStatus::Pending
            },
            active_form: None,
        })
        .collect();
    harness
        .app
        .events
        .lock()
        .unwrap()
        .push_back(AppEvent::Ui(UiEvent::TodosUpdated {
            session_id: session_id.clone(),
            todos: long_todos,
        }));
    harness.frame();
    assert!(harness.find(Role::Label, "任务步骤 5").is_some());
    assert!(harness.find(Role::Label, "任务步骤 1").is_none());
    assert!(harness.find(Role::Button, "展开全部（8）").is_some());

    harness.click(Role::Button, "展开全部（8）");
    harness.frame();
    assert!(harness.find(Role::Label, "任务步骤 1").is_some());
    assert!(harness.find(Role::Label, "任务步骤 8").is_some());
    assert!(harness.find(Role::Button, "收起").is_some());

    // Completing all active items switches the badge to 已完成.
    harness
        .app
        .events
        .lock()
        .unwrap()
        .push_back(AppEvent::Ui(UiEvent::TodosUpdated {
            session_id,
            todos: vec![
                TodoItem {
                    id: "1".into(),
                    content: "第一步".into(),
                    status: TodoStatus::Completed,
                    active_form: None,
                },
                TodoItem {
                    id: "2".into(),
                    content: "第二步".into(),
                    status: TodoStatus::Completed,
                    active_form: None,
                },
            ],
        }));
    harness.frame();
    assert!(harness.find(Role::Label, "已完成").is_some());
    assert!(harness.find(Role::Label, "2/2").is_some());

    assert_eq!(onez_desktop::app::tool_label("todo_write"), "任务清单");
    assert_eq!(
        onez_desktop::app::tool_summary(
            "todo_write",
            &serde_json::json!({
                "todos": [
                    { "content": "准备", "status": "completed" },
                    { "content": "实现", "status": "in_progress", "activeForm": "编码中" }
                ]
            })
        ),
        "1/2 已完成 · 正在：编码中"
    );
    let _ = fs::remove_dir_all(root);
}

#[test]
fn todo_write_live_run_updates_overview_panel() {
    use rpi_ai::providers::faux::{faux_assistant_message, FauxStep};

    let (root, paths) = setup("live-todo-run", false);
    let mut call_msg = AssistantMessage::empty(Api::OpenaiCompletions, "faux", "faux-model", 1);
    call_msg.stop_reason = StopReason::ToolUse;
    call_msg.content = vec![Content::ToolCall(ToolCall {
        kind: ToolCallType,
        id: "todo-live-1".into(),
        name: "todo_write".into(),
        arguments: serde_json::json!({
            "todos": [
                { "id": "1", "content": "分析需求", "status": "completed" },
                { "id": "2", "content": "实现功能", "status": "in_progress", "activeForm": "正在实现功能" },
                { "id": "3", "content": "运行验证", "status": "pending" }
            ]
        }),
        thought_signature: None,
        namespace: None,
        recorded: None,
    })];
    let script = FauxScript::new();
    script.set_responses(vec![
        FauxStep::Message(call_msg),
        FauxStep::Message(faux_assistant_message("已规划并开始推进。", StopReason::Stop)),
    ]);
    let provider = FauxProvider::new(script);
    let binding = RunBinding {
        model: provider.default_model().clone(),
        provider,
        thinking_level: ThinkingLevel::Off,
    };
    let resolver = Arc::new(move |_config: &AppConfig| Ok(binding.clone()));
    let mut harness = Harness::with(
        Setup::new().size(1280, 820),
        OnezApp::new_with_resolver(paths.clone(), resolver),
    );
    harness.click(Role::MultilineTextInput, "输入消息");
    harness.type_text("请拆解任务并执行");
    harness.key(Key::Enter);

    let finished = pump(&mut harness, Duration::from_secs(15), |app| {
        !app.active_running()
            && app
                .session
                .as_ref()
                .is_some_and(|session| !session.todos.is_empty())
    });
    assert!(finished, "live run should finish and populate session todos");
    harness.frame();
    assert!(harness.find(Role::Label, "任务进度").is_some());
    assert!(harness.find(Role::Label, "1/3").is_some());
    assert!(harness.find(Role::Label, "正在实现功能").is_some());

    // Reloading from SQLite retains the persisted todos.
    let session_id = harness.app.session.as_ref().unwrap().id.clone();
    let persisted = SessionStore::from_paths(&paths)
        .load(&session_id)
        .expect("session saved");
    assert_eq!(persisted.todos.len(), 3);
    assert_eq!(persisted.todos[1].display_text(), "正在实现功能");
    let _ = fs::remove_dir_all(root);
}

fn top_label(harness: &Harness<OnezApp>, name: &str) -> cpui_test::Element {
    harness
        .all(Role::Label)
        .into_iter()
        .filter(|element| element.name() == Some(name))
        .min_by(|a, b| a.rect().y.total_cmp(&b.rect().y))
        .unwrap_or_else(|| panic!("label {name:?} not found"))
}

fn click_inspector_tab(harness: &mut Harness<OnezApp>, label: &str) {
    let element = harness
        .all(Role::Label)
        .into_iter()
        .filter(|element| element.name() == Some(label))
        .min_by(|a, b| a.rect().y.total_cmp(&b.rect().y))
        .unwrap_or_else(|| panic!("inspector tab label {label:?} not found"));
    harness.click_at(element.center());
    harness.frame();
    harness.frame();
}

/// Frames until every cached MCP probe has settled, so the Config panel rows stop changing
/// height under the pointer while background probes report back.
fn settle_mcp_probes(harness: &mut Harness<OnezApp>) {
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut stable = 0;
    while Instant::now() < deadline {
        harness.frame();
        let probing = harness.app.mcp_probes.values().any(|entry| {
            matches!(
                &entry.state,
                McpProbeState::Probing | McpProbeState::Authorizing { .. }
            )
        });
        if probing {
            stable = 0;
        } else {
            stable += 1;
            if stable >= 3 {
                return;
            }
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn clock_process_header(harness: &Harness<OnezApp>) -> cpui_test::Element {
    harness
        .all(Role::Button)
        .into_iter()
        .find(|button| {
            button.name().is_some_and(|name| {
                name.starts_with("已完成")
                    || name.starts_with("执行中")
                    || name.starts_with("已停止")
                    || name.starts_with("执行失败")
            })
        })
        .expect("a process header button should be shown")
}


#[test]
fn inspector_resize_reflows_chat_without_overlap() {
    let (root, paths) = setup("inspector-reflow", false);
    let workspace = root.join("project");
    let store = SessionStore::from_paths(&paths);
    let mut session = Session::new(&workspace);
    session.title = "Reflow check".into();
    let mut assistant = AssistantMessage::empty(Api::OpenaiCompletions, "p", "m", 3);
    assistant.stop_reason = StopReason::Stop;
    assistant.content = vec![Content::text(
        "answer paragraph with a long code line:\n\n```rust\nlet very_long_line = \"0123456789abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ_0123456789abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ\";\n```\n\n- item one with enough words to wrap cleanly inside a narrower conversation pane\n- item two\n",
    )];
    session.messages = vec![
        AgentMessage::User(UserMessage::new(
            UserContent::Text(
                "请帮我分析一下这个项目的模块结构以及依赖关系，看看有没有可以优化的地方，并给出详细的建议和修改方案"
                    .into(),
            ),
            1,
        )),
        AgentMessage::Assistant(Box::new(assistant)),
    ];
    store.save(&mut session).unwrap();

    let mut app = OnezApp::new(paths);
    app.open_session(&session.id);
    let mut harness = Harness::with(Setup::new().size(1280, 820), app);
    harness.frame();
    harness.frame();

    let check_bounds = |h: &Harness<OnezApp>, stage: &str| -> (f32, f32, f32, f32) {
        let right_splitter = h
            .all(Role::Splitter)
            .into_iter()
            .last()
            .expect("inspector splitter")
            .rect();
        let answer = h
            .all(Role::Label)
            .into_iter()
            .find(|e| e.name().is_some_and(|n| n.contains("answer paragraph")))
            .expect("answer label")
            .rect();
        let bubble = h
            .all(Role::Label)
            .into_iter()
            .find(|e| e.name().is_some_and(|n| n.contains("请帮我分析")))
            .expect("user bubble label")
            .rect();
        let submit = h
            .all(Role::Button)
            .into_iter()
            .find(|b| b.name() == Some("发送"))
            .expect("submit button")
            .rect();
        assert!(
            answer.x + answer.w <= right_splitter.x + 1.0,
            "{stage}: answer overflows under inspector: answer={answer:?}, splitter={right_splitter:?}"
        );
        assert!(
            bubble.x + bubble.w <= right_splitter.x + 1.0,
            "{stage}: user bubble overflows under inspector: bubble={bubble:?}, splitter={right_splitter:?}"
        );
        assert!(
            submit.x + submit.w <= right_splitter.x + 1.0,
            "{stage}: composer overflows under inspector: submit={submit:?}, splitter={right_splitter:?}"
        );
        (
            right_splitter.x,
            answer.x + answer.w,
            bubble.x + bubble.w,
            submit.x + submit.w,
        )
    };

    let (splitter_before, answer_right_before, bubble_right_before, submit_right_before) =
        check_bounds(&harness, "initial");

    // Drag the right splitter 160px left to widen the inspector and narrow the conversation.
    let splitter = harness
        .all(Role::Splitter)
        .into_iter()
        .last()
        .expect("inspector splitter");
    let center = splitter.center();
    harness.drag_at(center, (center.0 - 160.0, center.1));
    harness.frame();
    harness.frame();

    let (splitter_after, answer_right_after, bubble_right_after, submit_right_after) =
        check_bounds(&harness, "after widening inspector");
    assert!(
        splitter_before - splitter_after > 140.0,
        "inspector splitter should move left: {splitter_before} -> {splitter_after}"
    );
    assert!(
        answer_right_before - answer_right_after > 140.0,
        "answer right edge should move left with the inspector: {answer_right_before} -> {answer_right_after}"
    );
    assert!(
        bubble_right_before - bubble_right_after > 140.0,
        "user bubble should move left with the inspector: {bubble_right_before} -> {bubble_right_after}"
    );
    assert!(
        submit_right_before - submit_right_after > 140.0,
        "composer submit button should move left with the inspector: {submit_right_before} -> {submit_right_after}"
    );

    // Even when the inspector is dragged to its maximum width (leaving the conversation at its
    // minimum rest width of 420px), chat content and composer controls must not overflow under it.
    let splitter = harness
        .all(Role::Splitter)
        .into_iter()
        .last()
        .expect("inspector splitter");
    let center = splitter.center();
    harness.drag_at(center, (center.0 - 400.0, center.1));
    harness.frame();
    harness.frame();
    let _ = check_bounds(&harness, "at maximum inspector width");

    let _ = fs::remove_dir_all(root);
}

#[test]
fn diff_window_persists_across_session_switches() {
    let (root, paths) = setup("diff-persist", false);
    let workspace_a = root.join("project-a");
    let workspace_b = root.join("project-b");
    fs::create_dir_all(&workspace_a).unwrap();
    fs::create_dir_all(&workspace_b).unwrap();
    let target = workspace_a.join("alpha.rs");
    fs::write(&target, "let v = 2;\n").unwrap();

    let store = SessionStore::from_paths(&paths);
    let mut session_a = Session::new(&workspace_a);
    session_a.title = "Session A".into();
    let mut assistant = AssistantMessage::empty(Api::OpenaiCompletions, "p", "m", 2_000);
    assistant.stop_reason = StopReason::ToolUse;
    assistant.content = vec![Content::tool_call(
        "call_alpha",
        "edit",
        serde_json::json!({
            "path": "alpha.rs",
            "oldText": "let v = 1;",
            "newText": "let v = 2;",
        }),
    )];
    let result = ToolResultMessage {
        role: ToolResultRole,
        tool_call_id: "call_alpha".into(),
        tool_name: "edit".into(),
        content: vec![Content::text("Edited file")],
        details: None,
        usage: None,
        added_tool_names: Vec::new(),
        is_error: false,
        timestamp: 2_100,
    };
    let mut done = AssistantMessage::empty(Api::OpenaiCompletions, "p", "m", 2_200);
    done.stop_reason = StopReason::Stop;
    done.content = vec![Content::text("updated alpha.rs")];
    session_a.messages = vec![
        AgentMessage::User(UserMessage::new(
            UserContent::Text("edit alpha".into()),
            1_000,
        )),
        AgentMessage::Assistant(Box::new(assistant)),
        AgentMessage::ToolResult(Box::new(result)),
        AgentMessage::Assistant(Box::new(done)),
    ];
    store.save(&mut session_a).unwrap();
    onez_core::diff::save_snapshot(
        &paths,
        &session_a.id,
        "call_alpha",
        Some("let v = 1;\n"),
        Some("let v = 2;\n"),
    )
    .unwrap();

    let mut session_b = Session::new(&workspace_b);
    session_b.title = "Session B".into();
    session_b.messages = vec![AgentMessage::User(UserMessage::new(
        UserContent::Text("hello b".into()),
        3_000,
    ))];
    store.save(&mut session_b).unwrap();

    let mut config = AppConfig::load_or_default(&paths);
    config.diff_command = "cmd /c exit 0".into();
    config.save(&paths).unwrap();

    let mut app = OnezApp::new(paths.clone());
    app.open_session(&session_a.id);
    let mut harness = Harness::with(Setup::new().size(1280, 820), app);
    harness.frame();
    click_inspector_tab(&mut harness, "变更");
    harness.frame();
    harness.click_at(top_label(&harness, "alpha.rs").center());
    harness.frame();

    let diff_window = OnezApp::diff_window();
    harness
        .ctx
        .set_windows(diff_window, &[cpui::Window::MAIN, diff_window]);
    harness.frame();
    assert!(
        harness.find(Role::Label, "let v = 1;").is_some(),
        "diff window should show session A's old line"
    );
    assert!(
        harness.find(Role::Label, "let v = 2;").is_some(),
        "diff window should show session A's new line"
    );

    // Switch the main window to Session B in a different workspace.
    harness
        .ctx
        .set_windows(cpui::Window::MAIN, &[cpui::Window::MAIN, diff_window]);
    harness.app.open_session(&session_b.id);
    harness.frame();

    // The open Diff window must keep displaying Session A's file unchanged.
    harness
        .ctx
        .set_windows(diff_window, &[cpui::Window::MAIN, diff_window]);
    harness.frame();
    assert!(
        harness.find(Role::Label, "没有可显示的 Diff。").is_none(),
        "switching sessions must not blank the open Diff window"
    );
    assert!(
        harness.find(Role::Label, "alpha.rs").is_some(),
        "diff window header should keep showing alpha.rs"
    );
    assert!(
        harness.find(Role::Label, "let v = 1;").is_some(),
        "diff window should retain old content after switching sessions"
    );
    assert!(
        harness.find(Role::Label, "let v = 2;").is_some(),
        "diff window should retain new content after switching sessions"
    );

    // External diff action still writes Session A's diff even while Session B is active.
    harness.click(Role::Button, "在编辑器打开");
    harness.frame();
    let dir = onez_core::diff::open_dir(&paths, &session_a.id, "alpha.rs");
    assert_eq!(fs::read_to_string(dir.join("old.txt")).unwrap(), "let v = 1;\n");
    assert_eq!(fs::read_to_string(dir.join("new.txt")).unwrap(), "let v = 2;\n");

    // Starting a new task must also keep the Diff window intact.
    harness
        .ctx
        .set_windows(cpui::Window::MAIN, &[cpui::Window::MAIN, diff_window]);
    harness.app.new_task();
    harness.frame();
    harness
        .ctx
        .set_windows(diff_window, &[cpui::Window::MAIN, diff_window]);
    harness.frame();
    assert!(
        harness.find(Role::Label, "let v = 2;").is_some(),
        "starting a new task must not blank the open Diff window"
    );

    // Rolling back from the Diff window restores Session A's file in Workspace A.
    harness.click(Role::Button, "回滚此文件");
    harness.frame();
    assert_eq!(fs::read_to_string(&target).unwrap(), "let v = 1;\n");

    let _ = fs::remove_dir_all(root);
}

#[test]
fn sidebar_time_bucket_toggles_collapse_and_sticky_header() {
    let (root, paths) = setup("sidebar-time-collapse", false);
    let workspace = root.join("project");
    let store = SessionStore::from_paths(&paths);
    for index in 0..20 {
        let mut session = Session::new(&workspace);
        session.title = format!("Today task {index}");
        store.save(&mut session).unwrap();
    }
    let mut harness = Harness::with(Setup::new().size(1280, 820), OnezApp::new(paths));
    harness.frame();
    harness.click(Role::RadioButton, "时间");
    harness.frame();
    harness.frame();

    // Clicking the "今天" time header collapses its rows, matching workspace grouping.
    let today_header = harness
        .all(Role::Label)
        .into_iter()
        .find(|el| el.name() == Some("今天") && el.rect().x < 260.0)
        .expect("today header");
    harness.click_at(today_header.center());
    harness.frame();
    assert!(
        harness.app.collapsed_time_buckets.contains("今天"),
        "clicking time bucket header should collapse it"
    );
    assert!(
        harness
            .all(Role::Label)
            .iter()
            .all(|el| el.name() != Some("Today task 0")),
        "collapsed time bucket should hide its session rows"
    );

    // Clicking again re-expands the bucket.
    let today_header = harness
        .all(Role::Label)
        .into_iter()
        .find(|el| el.name() == Some("今天") && el.rect().x < 260.0)
        .expect("today header");
    harness.click_at(today_header.center());
    harness.frame();
    assert!(!harness.app.collapsed_time_buckets.contains("今天"));
    assert!(
        harness
            .all(Role::Label)
            .iter()
            .any(|el| el.name() == Some("Today task 0")),
        "expanded time bucket should show its session rows again"
    );

    // Scrolling past the header pins it at the top, and clicking the pinned header collapses it.
    harness.scroll_at((128.0, 520.0), 0.0, 500.0);
    harness.frame();
    harness.frame();
    let pinned = harness
        .all(Role::Label)
        .into_iter()
        .find(|el| {
            el.name() == Some("今天") && el.rect().y > 150.0 && el.rect().y < 260.0
        })
        .expect("time bucket header should pin while scrolled");
    harness.click_at(pinned.center());
    harness.frame();
    assert!(
        harness.app.collapsed_time_buckets.contains("今天"),
        "clicking the pinned time header should collapse the bucket"
    );
    let _ = fs::remove_dir_all(root);
}

#[test]
fn sidebar_tag_tab_shows_only_tagged_sorted_by_tag_without_sections() {
    let (root, paths) = setup("sidebar-tag-flat", false);
    let workspace = root.join("project");
    let store = SessionStore::from_paths(&paths);

    let mut untagged = Session::new(&workspace);
    untagged.title = "Untagged note".into();
    store.save(&mut untagged).unwrap();

    let mut blue = Session::new(&workspace);
    blue.title = "Blue task".into();
    blue.tags = vec!["blue".into()];
    store.save(&mut blue).unwrap();

    let mut red = Session::new(&workspace);
    red.title = "Red task".into();
    red.tags = vec!["red".into()];
    store.save(&mut red).unwrap();

    let mut harness = Harness::with(Setup::new().size(1280, 820), OnezApp::new(paths));
    harness.frame();
    harness.click(Role::RadioButton, "标签");
    harness.frame();

    let sidebar_labels: Vec<(String, f32)> = harness
        .all(Role::Label)
        .into_iter()
        .filter(|el| el.rect().x < 260.0)
        .filter_map(|el| el.name().map(|name| (name.to_string(), el.rect().y)))
        .collect();
    assert!(
        sidebar_labels.iter().all(|(name, _)| name != "Untagged note"),
        "untagged sessions must be excluded from the Tag tab: {sidebar_labels:?}"
    );
    assert!(
        sidebar_labels
            .iter()
            .all(|(name, _)| name != "红色" && name != "蓝色" && name != "未标记"),
        "Tag tab must not render per-tag section headers: {sidebar_labels:?}"
    );
    let red_y = sidebar_labels
        .iter()
        .find(|(name, _)| name == "Red task")
        .map(|(_, y)| *y)
        .expect("Red task visible");
    let blue_y = sidebar_labels
        .iter()
        .find(|(name, _)| name == "Blue task")
        .map(|(_, y)| *y)
        .expect("Blue task visible");
    assert!(
        red_y < blue_y,
        "tagged sessions should be sorted by preset tag order (red before blue): red={red_y}, blue={blue_y}"
    );

    let _ = fs::remove_dir_all(root);
}

#[test]
fn sidebar_yesterday_timestamp_stays_single_line_with_long_title() {
    let (root, paths) = setup("sidebar-yesterday-nowrap", false);
    let workspace = root.join("project");
    let store = SessionStore::from_paths(&paths);

    let mut session = Session::new(&workspace);
    session.title = "这是一个非常非常长的会话标题用来验证昨天时间戳不会被挤压成竖向两行显示".into();
    session.tags = vec!["red".into()];
    store.save(&mut session).unwrap();

    // Shift updated_at to yesterday while keeping it inside the current view.
    let yesterday_ms = onez_core::util::now_ms() - 24 * 60 * 60 * 1000;
    let mut harness = Harness::with(Setup::new().size(1280, 820), OnezApp::new(paths));
    harness.app.sidebar_width = Some(220.0);
    if let Some(summary) = harness
        .app
        .summaries
        .iter_mut()
        .find(|item| item.id == session.id)
    {
        summary.updated_at = yesterday_ms;
    }

    for (mode, label) in [
        (SidebarMode::ByWorkspace, "空间"),
        (SidebarMode::ByTime, "时间"),
        (SidebarMode::ByTag, "标签"),
    ] {
        harness.click(Role::RadioButton, label);
        harness.frame();
        assert_eq!(harness.app.sidebar_mode, mode);
        let yesterday = harness
            .all(Role::Label)
            .into_iter()
            .filter(|el| el.name() == Some("昨天") && el.rect().x < 230.0)
            .max_by(|a, b| a.rect().x.total_cmp(&b.rect().x))
            .expect("row timestamp label「昨天」");
        let rect = yesterday.rect();
        assert!(
            rect.h < 20.0 && rect.w > rect.h,
            "mode {mode:?}: 「昨天」must stay on one horizontal line, got rect={rect:?}"
        );
    }

    let _ = fs::remove_dir_all(root);
}

#[test]
fn overview_merges_usage_stats_and_shows_live_output_rate() {
    use onez_core::session::SessionTrace;
    use onez_core::types::{
        Api, AssistantMessage, Content, StopReason, ToolCall, ToolCallType, ToolResultMessage,
        ToolResultRole, UserContent, UserMessage,
    };

    let (root, paths) = setup("overview-merged-stats", false);
    let workspace = root.join("project");
    let store = SessionStore::from_paths(&paths);
    let mut session = Session::new(&workspace);
    session.title = "Metrics demo".into();
    let created = onez_core::util::now_ms() - 10_000;
    session.created_at = created;
    let mut reply = AssistantMessage::empty(Api::OpenaiCompletions, "p", "m", created + 2_000);
    reply.stop_reason = StopReason::ToolUse;
    reply.content = vec![
        Content::ToolCall(ToolCall {
            kind: ToolCallType,
            id: "c1".into(),
            name: "bash".into(),
            arguments: serde_json::json!({"command": "echo ok"}),
            thought_signature: None,
            namespace: None,
            recorded: None,
        }),
        Content::ToolCall(ToolCall {
            kind: ToolCallType,
            id: "c2".into(),
            name: "bash".into(),
            arguments: serde_json::json!({"command": "false"}),
            thought_signature: None,
            namespace: None,
            recorded: None,
        }),
    ];
    reply.usage.input = 2_048;
    reply.usage.output = 256;
    let ok_tool = ToolResultMessage {
        role: ToolResultRole,
        tool_call_id: "c1".into(),
        tool_name: "bash".into(),
        content: vec![Content::text("ok")],
        details: None,
        usage: None,
        added_tool_names: Vec::new(),
        is_error: false,
        timestamp: created + 2_500,
    };
    let err_tool = ToolResultMessage {
        role: ToolResultRole,
        tool_call_id: "c2".into(),
        tool_name: "bash".into(),
        content: vec![Content::text("failed")],
        details: None,
        usage: None,
        added_tool_names: Vec::new(),
        is_error: true,
        timestamp: created + 3_000,
    };
    let mut final_reply =
        AssistantMessage::empty(Api::OpenaiCompletions, "p", "m", created + 4_000);
    final_reply.stop_reason = StopReason::Stop;
    final_reply.content = vec![Content::text("done")];
    session.messages = vec![
        AgentMessage::User(UserMessage::new(
            UserContent::Text("run tools".into()),
            created,
        )),
        AgentMessage::Assistant(Box::new(reply)),
        AgentMessage::ToolResult(Box::new(ok_tool)),
        AgentMessage::ToolResult(Box::new(err_tool)),
        AgentMessage::Assistant(Box::new(final_reply)),
    ];
    session.trace = SessionTrace {
        recorded: true,
        model_ms: 2_500,
        tool_ms: 1_000,
        ..SessionTrace::default()
    };
    store.save(&mut session).unwrap();
    let mut config = AppConfig::load_or_default(&paths);
    config.last_session = Some(session.id.clone());
    config.save(&paths).unwrap();

    let mut harness = Harness::with(Setup::new().size(1280, 820), OnezApp::new(paths));
    // Simulate an active streaming run with live output TPS.
    let mut run = onez_desktop::app::RunUi::default();
    run.live_output_tps = Some(64.2);
    harness.app.runs.insert(session.id.clone(), run);
    harness.frame();

    let labels: Vec<String> = harness
        .all(Role::Label)
        .into_iter()
        .filter_map(|el| el.name().map(str::to_string))
        .collect();
    for expected in [
        "调度/等待",
        "工具调用",
        "1 成功",
        "1 失败",
        "输入 / 输出",
        "2K / 256",
        "实时速率",
        "64 tok/s",
        "输出速率",
        "102 tok/s",
    ] {
        assert!(
            labels.iter().any(|label| label == expected),
            "overview missing expected label {expected:?} in {labels:?}"
        );
    }

    let _ = fs::remove_dir_all(root);
}

#[test]
fn workspace_context_menu_and_settings_expose_external_editor() {
    let (root, paths) = setup("workspace-editor-setting", true);
    let mut harness = Harness::with(Setup::new().size(1280, 820), OnezApp::new(paths.clone()));
    harness.frame();

    // Right-clicking the workspace header in the sidebar exposes "在编辑器中打开".
    let ws_header = harness
        .all(Role::Label)
        .into_iter()
        .find(|el| el.name() == Some("project") && el.rect().x < 260.0)
        .expect("workspace header");
    harness.secondary_click_at(ws_header.center());
    harness.frame();
    assert!(
        harness.find(Role::MenuItem, "在编辑器中打开").is_some(),
        "workspace context menu should include「在编辑器中打开」"
    );

    // Settings → General exposes the external editor configuration and persists it.
    harness.app.navigate(Page::Settings);
    harness.frame();
    let editor_input = harness
        .find(Role::TextInput, "外部编辑器")
        .expect("General settings should have an「外部编辑器」text input");
    harness.click_at(editor_input.center());
    harness.app.config.editor_command = r"E:\aigc\Winc\target\release\winc.exe".into();
    harness.app.save_config();
    harness.frame();

    let reloaded = AppConfig::load_or_default(&paths);
    assert_eq!(
        reloaded.editor_command,
        r"E:\aigc\Winc\target\release\winc.exe"
    );

    let _ = fs::remove_dir_all(root);
}

#[test]
fn markdown_table_rows_and_code_blocks_keep_full_vertical_height() {
    use onez_core::types::{Api, AssistantMessage, Content, StopReason, UserContent, UserMessage};

    let (root, paths) = setup("markdown-table-height", false);
    let workspace = root.join("project");
    let store = SessionStore::from_paths(&paths);
    let mut session = Session::new(&workspace);
    session.title = "Table layout".into();
    let now = onez_core::util::now_ms();
    let mut reply = AssistantMessage::empty(Api::OpenaiCompletions, "p", "m", now);
    reply.stop_reason = StopReason::Stop;
    reply.content = vec![Content::text(
        "结论：\n\n\
| 关键环节 | 4.8.0 结果 |\n\
| --- | --- |\n\
| 环节一名称 | 第一行说明内容完整保留 |\n\
| 环节二名称 | 第二行说明内容完整保留 |\n\n\
```rust\n\
let alpha = 1;\n\
let beta = 2;\n\
```",
    )];
    session.messages = vec![
        AgentMessage::User(UserMessage::new(UserContent::Text("check table".into()), now - 1000)),
        AgentMessage::Assistant(Box::new(reply)),
    ];
    store.save(&mut session).unwrap();
    let mut config = AppConfig::load_or_default(&paths);
    config.last_session = Some(session.id.clone());
    config.save(&paths).unwrap();

    let mut harness = Harness::with(Setup::new().size(1280, 820), OnezApp::new(paths));
    harness.frame();

    let header = harness
        .find(Role::Label, "关键环节")
        .expect("table header visible");
    let row1 = harness
        .find(Role::Label, "环节一名称")
        .expect("table row 1 visible");
    let row2 = harness
        .find(Role::Label, "环节二名称")
        .expect("table row 2 visible");
    assert!(
        row1.rect().y >= header.rect().y + header.rect().h + 8.0,
        "row 1 overlaps or squishes against header: header={:?}, row1={:?}",
        header.rect(),
        row1.rect()
    );
    assert!(
        row2.rect().y >= row1.rect().y + row1.rect().h + 8.0,
        "row 2 overlaps or squishes against row 1: row1={:?}, row2={:?}",
        row1.rect(),
        row2.rect()
    );

    let code1 = harness
        .find(Role::Label, "let alpha = 1;")
        .expect("code block line 1 visible");
    let code2 = harness
        .find(Role::Label, "let beta = 2;")
        .expect("code block line 2 visible");
    assert!(
        code1.rect().h >= 16.0 && code2.rect().y >= code1.rect().y + 16.0,
        "code block lines must not collapse vertically: code1={:?}, code2={:?}",
        code1.rect(),
        code2.rect()
    );

    let _ = fs::remove_dir_all(root);
}

#[test]
fn mcp_401_prompts_oauth_login_and_shows_tools_after_token_saved() {
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;

    let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock auth mcp");
    listener.set_nonblocking(true).unwrap();
    let port = listener.local_addr().unwrap().port();
    let stop = Arc::new(AtomicBool::new(false));
    let stop_bg = stop.clone();
    std::thread::spawn(move || {
        while !stop_bg.load(Ordering::Relaxed) {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    let _ = stream.set_nonblocking(false);
                    let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
                    let mut buf = [0u8; 8192];
                    let n = stream.read(&mut buf).unwrap_or(0);
                    if n == 0 {
                        continue;
                    }
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let has_valid_bearer = req
                        .lines()
                        .any(|line| line.eq_ignore_ascii_case("authorization: bearer valid-token"));
                    if !has_valid_bearer {
                        let body = r#"{"error":"missing_bearer_token"}"#;
                        let resp = format!(
                            "HTTP/1.1 401 Unauthorized\r\nContent-Type: application/json\r\nWWW-Authenticate: Bearer resource_metadata=\"http://127.0.0.1:{port}/oauth2/.well-known/oauth-protected-resource\"\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        let _ = stream.write_all(resp.as_bytes());
                        continue;
                    }
                    let body_str = req.split("\r\n\r\n").nth(1).unwrap_or("");
                    let msg: serde_json::Value =
                        serde_json::from_str(body_str).unwrap_or(serde_json::Value::Null);
                    let mid = msg.get("id").cloned().unwrap_or(serde_json::json!(1));
                    let reply = match msg.get("method").and_then(|m| m.as_str()) {
                        Some("initialize") => serde_json::json!({
                            "jsonrpc": "2.0",
                            "id": mid,
                            "result": {
                                "protocolVersion": "2024-11-05",
                                "capabilities": {"tools": {}},
                                "serverInfo": {"name": "qkb", "version": "1.0"}
                            }
                        })
                        .to_string(),
                        Some("notifications/initialized") => {
                            let _ = stream.write_all(
                                b"HTTP/1.1 202 Accepted\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                            );
                            continue;
                        }
                        _ => serde_json::json!({
                            "jsonrpc": "2.0",
                            "id": mid,
                            "result": {
                                "tools": [{
                                    "name": "query_code",
                                    "description": "Search code knowledge base",
                                    "inputSchema": {"type": "object", "properties": {}}
                                }]
                            }
                        })
                        .to_string(),
                    };
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",
                        reply.len()
                    );
                    let _ = stream.write_all(resp.as_bytes());
                }
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(_) => break,
            }
        }
    });

    let (root, paths) = setup("mcp-oauth-ui", true);
    let server_url = format!("http://127.0.0.1:{port}/mcp/qkb");
    let mcp_path = paths.ensure_codebuddy_mcp_file().unwrap();
    fs::write(
        &mcp_path,
        serde_json::json!({
            "mcpServers": {
                "pubgm-qkb": { "url": server_url, "disabled": false }
            }
        })
        .to_string(),
    )
    .unwrap();

    let mut harness = Harness::with(Setup::new().size(1280, 820), OnezApp::new(paths.clone()));
    harness.app.inspector_open = true;
    harness.app.right_tab = RightTab::Config;
    harness.frame();

    // Wait for background probe to detect HTTP 401 -> AuthRequired.
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        harness.frame();
        if harness.find(Role::Label, "需授权").is_some() {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(
        harness.find(Role::Label, "需授权").is_some(),
        "401 MCP should display「需授权」badge"
    );
    assert!(
        harness.find(Role::Button, "授权登录 MCP pubgm-qkb").is_some(),
        "401 MCP should offer「授权登录」button in Config inspector"
    );

    // Settings → MCP also displays「需授权」and「授权登录」.
    harness.app.settings_section = onez_desktop::app::SettingsSection::Mcp;
    harness.app.navigate(Page::Settings);
    harness.frame();
    assert!(
        harness.find(Role::Button, "授权登录 MCP pubgm-qkb").is_some(),
        "401 MCP should offer「授权登录」button in Settings → MCP"
    );

    // Save a valid OAuth token to mcp-auth.json and re-probe -> turns green with query_code tool.
    let store = onez_core::mcp::oauth::McpOAuthStore {
        servers: [(
            server_url.clone(),
            onez_core::mcp::oauth::McpOAuthRecord {
                server_url: server_url.clone(),
                resource: server_url.clone(),
                authorization_endpoint: format!("http://127.0.0.1:{port}/oauth2/authorize"),
                token_endpoint: format!("http://127.0.0.1:{port}/oauth2/token"),
                client_id: "test-client".into(),
                client_secret: None,
                scope: Some("openid".into()),
                access_token: "valid-token".into(),
                refresh_token: Some("refresh-token".into()),
                expires_at_ms: None,
            },
        )]
        .into_iter()
        .collect(),
    };
    fs::write(
        paths.mcp_auth_file(),
        serde_json::to_string_pretty(&store).unwrap(),
    )
    .unwrap();
    let cfg = onez_core::mcp::load_codebuddy_config(&paths)
        .servers
        .remove("pubgm-qkb")
        .unwrap();
    harness
        .app
        .probe_mcp_servers(vec![("pubgm-qkb".into(), cfg)], true);

    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        harness.frame();
        if harness.find(Role::Label, "query_code").is_some() {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(
        harness.find(Role::Label, "query_code").is_some(),
        "authenticated MCP should show its tools in Settings → MCP"
    );
    assert!(
        harness.find(Role::Button, "清除授权 MCP pubgm-qkb").is_some(),
        "authenticated MCP should expose「清除授权」button"
    );

    stop.store(true, Ordering::Relaxed);
    let _ = fs::remove_dir_all(root);
}

#[test]
fn clicking_a_markdown_link_opens_the_file_at_the_referenced_line() {
    let (root, paths) = setup("md-links", false);
    let workspace = root.join("project");
    let store = SessionStore::from_paths(&paths);
    let mut session = Session::new(&workspace);
    session.title = "Links".into();
    let mut answer = AssistantMessage::empty(Api::OpenaiCompletions, "p", "m", 2);
    answer.stop_reason = StopReason::Stop;
    answer.content = vec![Content::text(
        "See [README](README.md), [anchored](README.md#L3), [column](README.md:3:5), \
         [range](README.md#L2-L4) and [missing](nope/missing.md).",
    )];
    session.messages.push(AgentMessage::User(UserMessage::new(
        UserContent::Text("where is the readme".into()),
        1,
    )));
    session.messages.push(AgentMessage::Assistant(Box::new(answer)));
    store.save(&mut session).unwrap();

    let mut app = OnezApp::new(paths.clone());
    app.open_session(&session.id);
    // The program is the goto token itself: it cannot exist, so the launch fails and the error
    // toast names exactly what the editor was asked to open. Winc takes `path:line[:column]`
    // as its positional argument, so this asserts the line really reaches the command line.
    app.config.editor_command = "{goto}".into();
    let mut harness = Harness::with(Setup::new().size(1280, 820), app);
    harness.frame();
    harness.frame();

    let labels = |harness: &Harness<OnezApp>| -> Vec<String> {
        harness
            .all(Role::Label)
            .into_iter()
            .filter_map(|element| element.name().map(str::to_string))
            .collect()
    };
    let clicked = |harness: &mut Harness<OnezApp>, link: &str, needle: &str| {
        harness.click(Role::Link, link);
        harness.frame();
        let shown = labels(harness);
        assert!(
            shown.iter().any(|label| label.contains(needle)),
            "clicking {link:?} should pass {needle:?} to the editor: {shown:?}"
        );
    };

    let file = workspace.join("README.md").to_string_lossy().to_string();

    // Markdown links are real links, so they can be clicked and focused.
    clicked(&mut harness, "README", &file);
    // A `#L3` anchor jumps to line 3.
    clicked(&mut harness, "anchored", &format!("{file}:3"));
    // `:3:5` jumps to line 3, column 5.
    clicked(&mut harness, "column", &format!("{file}:3:5"));
    // `#L2-L4` selects lines 2–4.
    clicked(&mut harness, "range", &format!("{file}:2-4"));

    // A link to a file that is not there reports it instead of launching the editor.
    harness.click(Role::Link, "missing");
    harness.frame();
    assert!(
        labels(&harness)
            .iter()
            .any(|label| label.contains("文件不存在")),
        "clicking a missing file link should warn: {:?}",
        labels(&harness)
    );
    let _ = fs::remove_dir_all(root);
}

/// A winc-named editor receives the `path:line` positional argument, not just the path.
#[cfg(windows)]
#[test]
fn clicking_a_link_passes_the_line_to_a_winc_style_editor() {
    let (root, paths) = setup("md-links-winc", false);
    let workspace = root.join("project");
    let store = SessionStore::from_paths(&paths);
    let mut session = Session::new(&workspace);
    session.title = "Links".into();
    let mut answer = AssistantMessage::empty(Api::OpenaiCompletions, "p", "m", 2);
    answer.stop_reason = StopReason::Stop;
    answer.content = vec![Content::text(
        "See [anchored](README.md#L3), [column](README.md:3:5) and [range](README.md#L2-L4).",
    )];
    session.messages.push(AgentMessage::User(UserMessage::new(
        UserContent::Text("where is the readme".into()),
        1,
    )));
    session.messages.push(AgentMessage::Assistant(Box::new(answer)));
    store.save(&mut session).unwrap();

    // A stand-in whose name is `winc`, so it gets the Winc argument dialect, and which records
    // the arguments it was started with.
    let tool = root.join("winc.bat");
    let record = root.join("args.txt");
    fs::write(
        &tool,
        format!("@echo %* > \"{}\"\r\n", record.display()),
    )
    .unwrap();

    let mut app = OnezApp::new(paths.clone());
    app.open_session(&session.id);
    app.config.editor_command = tool.to_string_lossy().to_string();
    let mut harness = Harness::with(Setup::new().size(1280, 820), app);
    harness.frame();
    harness.frame();

    let readme = workspace.join("README.md").display().to_string();
    for (link, suffix) in [
        ("anchored", ":3"),
        ("column", ":3:5"),
        ("range", ":2-4"),
    ] {
        let _ = fs::remove_file(&record);
        harness.click(Role::Link, link);
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut recorded = String::new();
        while Instant::now() < deadline {
            harness.frame();
            if let Ok(text) = fs::read_to_string(&record) {
                recorded = text.trim().to_string();
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let expected = format!("{readme}{suffix}");
        assert!(
            recorded.trim_matches('"').ends_with(&expected),
            "clicking {link:?} should start the editor with {expected:?}, got {recorded:?}"
        );
    }
    let _ = fs::remove_dir_all(root);
}

#[test]
fn ask_user_question_card_submits_choices_and_custom_text_end_to_end() {
    use rpi_ai::providers::faux::FauxStep;
    use rpi_ai::types::ToolCallType;

    let (root, paths) = setup("ask-user-submit", false);
    let mut call_msg = AssistantMessage::empty(Api::OpenaiCompletions, "faux", "faux-model", 1);
    call_msg.stop_reason = StopReason::ToolUse;
    call_msg.content = vec![Content::ToolCall(onez_core::types::ToolCall {
        kind: ToolCallType,
        id: "ask-ui-1".into(),
        name: onez_core::ask_user::ASK_USER_QUESTION_TOOL.into(),
        arguments: serde_json::json!({
            "questions": [
                {
                    "question": "选择缓存实现？",
                    "header": "缓存",
                    "multiSelect": false,
                    "options": [
                        { "label": "内存缓存", "description": "轻量" },
                        { "label": "Redis", "description": "共享" }
                    ]
                },
                {
                    "question": "同步到哪些端？",
                    "header": "端",
                    "multiSelect": true,
                    "options": [
                        { "label": "桌面端", "description": "桌面" },
                        { "label": "CLI", "description": "终端" }
                    ]
                }
            ]
        }),
        thought_signature: None,
        namespace: None,
        recorded: None,
    })];
    let script = FauxScript::new();
    script.set_responses(vec![
        FauxStep::Message(call_msg),
        FauxStep::Message(rpi_ai::providers::faux::faux_assistant_message(
            "ANSWERED OK",
            StopReason::Stop,
        )),
    ]);
    let app = app_with_faux(paths, script);
    let mut harness = Harness::with(Setup::new().size(1280, 860), app);
    harness.frame();

    harness.click(Role::MultilineTextInput, "输入消息");
    harness.type_text("需要确认方案");
    harness.key(Key::Enter);

    assert!(pump(&mut harness, Duration::from_secs(8), |app| {
        app.session
            .as_ref()
            .and_then(|s| app.runs.get(&s.id))
            .is_some_and(|run| run.pending_question.is_some())
    }), "question card became pending");
    harness.frame();

    assert!(harness.find(Role::Label, "1z 向你提问（共 2 题）").is_some());
    assert!(harness
        .get(Role::MultilineTextInput, "输入消息")
        .node
        .is_disabled());

    harness.click(Role::RadioButton, "Redis");
    harness.frame();
    harness.click(Role::CheckBox, "桌面端");
    harness.click(Role::CheckBox, "CLI");
    harness.frame();

    assert!(harness.find(Role::Button, "提交回答").is_some());
    harness.click(Role::Button, "提交回答");

    let session_id = harness.app.session.as_ref().unwrap().id.clone();
    assert!(pump(&mut harness, Duration::from_secs(10), |app| {
        !app.is_running(&session_id) && last_assistant_text(app).contains("ANSWERED OK")
    }), "run finishes after answers are submitted");

    let saved = harness.app.store.load(&session_id).unwrap();
    let tool_text: String = saved
        .messages
        .iter()
        .filter_map(|m| match m {
            AgentMessage::ToolResult(tool) => Some(
                tool.content
                    .iter()
                    .filter_map(|b| match b {
                        Content::Text(t) => Some(t.text.as_str()),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
                    .join("\n"),
            ),
            _ => None,
        })
        .collect();
    assert!(tool_text.contains("Redis"), "tool result: {tool_text}");
    assert!(tool_text.contains("桌面端、CLI"), "tool result: {tool_text}");
    harness.frame();
    assert!(harness.find(Role::Label, "1z 向你提问（共 2 题）").is_none());
    let _ = fs::remove_dir_all(root);
}

#[test]
fn ask_user_question_card_supports_custom_text_and_skip() {
    use rpi_ai::providers::faux::FauxStep;
    use rpi_ai::types::ToolCallType;

    let (root, paths) = setup("ask-user-custom-skip", false);
    let make_call = |id: &str, header: &str, question: &str| {
        let mut msg = AssistantMessage::empty(Api::OpenaiCompletions, "faux", "faux-model", 1);
        msg.stop_reason = StopReason::ToolUse;
        msg.content = vec![Content::ToolCall(onez_core::types::ToolCall {
            kind: ToolCallType,
            id: id.into(),
            name: onez_core::ask_user::ASK_USER_QUESTION_TOOL.into(),
            arguments: serde_json::json!({
                "questions": [{
                    "question": question,
                    "header": header,
                    "options": [
                        { "label": "简洁", "description": "少装饰" },
                        { "label": "丰富", "description": "动画多" }
                    ]
                }]
            }),
            thought_signature: None,
            namespace: None,
            recorded: None,
        })];
        FauxStep::Message(msg)
    };
    let script = FauxScript::new();
    script.set_responses(vec![
        make_call("ask-ui-custom", "风格", "想要什么风格？"),
        FauxStep::Message(rpi_ai::providers::faux::faux_assistant_message(
            "CUSTOM RECEIVED",
            StopReason::Stop,
        )),
        make_call("ask-ui-skip", "跳过", "跳过测试？"),
        FauxStep::Message(rpi_ai::providers::faux::faux_assistant_message(
            "SKIP RECEIVED",
            StopReason::Stop,
        )),
    ]);
    let app = app_with_faux(paths, script);
    let mut harness = Harness::with(Setup::new().size(1280, 820), app);
    harness.frame();

    harness.click(Role::MultilineTextInput, "输入消息");
    harness.type_text("问风格");
    harness.key(Key::Enter);
    assert!(pump(&mut harness, Duration::from_secs(8), |app| {
        app.session
            .as_ref()
            .and_then(|s| app.runs.get(&s.id))
            .is_some_and(|run| run.pending_question.is_some())
    }));
    harness.frame();

    harness.click(Role::TextInput, "自定义回答 · 风格");
    harness.type_text("混合风格，带一点动效");
    harness.frame();
    harness.click(Role::Button, "提交回答");

    let session_id = harness.app.session.as_ref().unwrap().id.clone();
    assert!(pump(&mut harness, Duration::from_secs(10), |app| {
        !app.is_running(&session_id) && last_assistant_text(app).contains("CUSTOM RECEIVED")
    }));

    harness.click(Role::MultilineTextInput, "输入消息");
    harness.type_text("再问一下");
    harness.key(Key::Enter);
    assert!(pump(&mut harness, Duration::from_secs(8), |app| {
        app.runs
            .get(&session_id)
            .and_then(|r| r.pending_question.as_ref())
            .is_some_and(|q| q.questions[0].header == "跳过")
    }));
    harness.frame();
    harness.click(Role::Button, "跳过");
    assert!(pump(&mut harness, Duration::from_secs(10), |app| {
        !app.is_running(&session_id) && last_assistant_text(app).contains("SKIP RECEIVED")
    }));

    let saved = harness.app.store.load(&session_id).unwrap();
    let skip_result_text: String = saved
        .messages
        .iter()
        .filter_map(|m| match m {
            AgentMessage::ToolResult(tool) if tool.tool_call_id == "ask-ui-skip" => Some(
                tool.content
                    .iter()
                    .filter_map(|b| match b {
                        Content::Text(t) => Some(t.text.as_str()),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
                    .join("\n"),
            ),
            _ => None,
        })
        .collect();
    assert!(skip_result_text.contains("skip"), "skip result: {skip_result_text}");
    let _ = fs::remove_dir_all(root);
}

#[test]
fn ask_user_question_card_dismisses_when_run_is_aborted() {
    use rpi_ai::providers::faux::FauxStep;
    use rpi_ai::types::ToolCallType;

    let (root, paths) = setup("ask-user-esc-abort", false);
    let mut call_msg = AssistantMessage::empty(Api::OpenaiCompletions, "faux", "faux-model", 1);
    call_msg.stop_reason = StopReason::ToolUse;
    call_msg.content = vec![Content::ToolCall(onez_core::types::ToolCall {
        kind: ToolCallType,
        id: "ask-ui-abort".into(),
        name: onez_core::ask_user::ASK_USER_QUESTION_TOOL.into(),
        arguments: serde_json::json!({
            "questions": [{
                "question": "继续执行？",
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
    let app = app_with_faux(paths, script);
    let mut harness = Harness::with(Setup::new().size(1280, 820), app);
    harness.frame();

    harness.click(Role::MultilineTextInput, "输入消息");
    harness.type_text("问我然后中止");
    harness.key(Key::Enter);
    assert!(pump(&mut harness, Duration::from_secs(8), |app| {
        app.session
            .as_ref()
            .and_then(|s| app.runs.get(&s.id))
            .is_some_and(|run| run.pending_question.is_some())
    }));
    harness.frame();
    assert!(harness.find(Role::Label, "1z 向你提问").is_some());

    harness.key(Key::Escape);
    let session_id = harness.app.session.as_ref().unwrap().id.clone();
    assert!(pump(&mut harness, Duration::from_secs(10), |app| {
        !app.is_running(&session_id)
    }), "Esc aborts run while waiting on question");
    harness.frame();
    assert!(harness.find(Role::Label, "1z 向你提问").is_none());
    assert!(harness.app.question_drafts.get(&session_id).is_none());
    let _ = fs::remove_dir_all(root);
}
