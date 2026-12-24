//! Offscreen render smoke tests: every page renders without panicking at several window sizes
//! and in both themes, and produces a non-trivial image.

#![allow(clippy::field_reassign_with_default)]

use std::fs;
use std::path::PathBuf;

use cpui::{Context, Offscreen};
use onez_core::config::{AppConfig, ProviderForm, ProviderModelForm};
use onez_core::memory::{memory_dir_for, write_memory, MemoryScope};
use onez_core::session::{Session, SessionTrace};
use onez_core::skills::create_skill;
use onez_core::types::{
    AgentMessage, Api, AssistantMessage, Content, StopReason, ToolCall, ToolCallType, ToolResultMessage,
    ToolResultRole, UserContent, UserMessage,
};
use onez_core::{AppPaths, SessionStore};
use onez_desktop::app::{Page, RightTab, OnezApp};
use onez_desktop::theme;

fn tiny_png_bytes() -> Vec<u8> {
    onez_core::image::decode_base64(
        "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==",
    )
    .unwrap()
}

fn setup(tag: &str) -> (PathBuf, AppPaths, PathBuf) {
    let root = std::env::temp_dir().join(format!(
        "onez-desktop-render-{tag}-{}",
        onez_core::util::new_id("t")
    ));
    let home = root.join("home");
    let workspace = root.join("project");
    fs::create_dir_all(&workspace).unwrap();
    let paths = AppPaths::at(&home);
    create_skill(
        &workspace.join(".agents/skills"),
        "code-review",
        "Review a diff for bugs and edge cases",
        "Inspect the code carefully.",
    )
    .unwrap();
    create_skill(
        &paths.user_skills_dir(),
        "commit-message",
        "Write a clear commit message",
        "Summarize the staged diff.",
    )
    .unwrap();
    write_memory(
        &memory_dir_for(&paths, &workspace, MemoryScope::User),
        "reply_style",
        "---\nname: Reply style\ndescription: Prefer concise answers\ntype: user\n---\n\nPrefer concise answers.\n",
        None,
    )
    .unwrap();
    write_memory(
        &memory_dir_for(&paths, &workspace, MemoryScope::Project),
        "ui_stack",
        "---\nname: UI stack\ndescription: The UI is built with CPUI\ntype: project\n---\n\nThe UI is built with CPUI.\n",
        None,
    )
    .unwrap();
    fs::write(workspace.join("AGENTS.md"), "Run tests before committing.").unwrap();

    let mut config = AppConfig::default();
    config.user_name = "tester".into();
    config
        .upsert_provider(&ProviderForm {
            id: "deepseek".into(),
            name: "DeepSeek".into(),
            api: "openai-completions".into(),
            base_url: "https://api.deepseek.com".into(),
            api_key: "sk-test".into(),
            models: vec![ProviderModelForm {
                id: "deepseek-chat".into(),
                context_window: "128K".into(),
                thinking_levels: "off,low,medium,high".into(),
                supports_images: true,
            }],
        })
        .unwrap();
    config.add_workspace(&workspace);
    config.save(&paths).unwrap();

    let store = SessionStore::from_paths(&paths);
    let mut session = Session::new(&workspace);
    session.title = "Render smoke task".into();
    session.goal = Some("保持所有页面渲染正常".into());
    let mut assistant = AssistantMessage::empty(Api::OpenaiCompletions, "deepseek", "deepseek-chat", 2);
    assistant.stop_reason = StopReason::Stop;
    assistant.usage.input = 1_200;
    assistant.usage.cache_read = 800;
    assistant.usage.output = 320;
    assistant.content = vec![
        Content::thinking("Think about the structure first."),
        Content::text("Here is **the plan**:\n\n- Read `main.rs`\n- Run the tests\n\n```rust\nfn main() {}\n```"),
        Content::ToolCall(ToolCall {
            kind: ToolCallType,
            id: "call_1".into(),
            name: "read".into(),
            arguments: serde_json::json!({"path": "src/main.rs"}),
            thought_signature: None,
            namespace: None,
            recorded: None,
        }),
    ];
    let mut result = ToolResultMessage {
        role: ToolResultRole,
        tool_call_id: "call_1".into(),
        tool_name: "read".into(),
        content: vec![Content::text("fn main() {}")],
        details: None,
        usage: None,
        added_tool_names: Vec::new(),
        is_error: false,
        timestamp: 3,
    };
    result.is_error = false;
    let attachment = onez_core::image::image_content_from_bytes(&tiny_png_bytes()).unwrap();
    session.messages = vec![
        AgentMessage::User(UserMessage::new(
            UserContent::Blocks(vec![
                Content::text(onez_core::prompt::wrap_user_query(
                    "What does this project do?",
                    false,
                )),
                Content::Image(attachment),
            ]),
            1,
        )),
        AgentMessage::Assistant(Box::new(assistant)),
        AgentMessage::ToolResult(Box::new(result)),
        AgentMessage::User(UserMessage::new(
            UserContent::Text(onez_core::prompt::wrap_user_query("Now summarize it.", false)),
            4,
        )),
        onez_core::compact::compaction_summary_message(
            "## 目标\n- 保持渲染冒烟通过",
            serde_json::json!({}),
            5,
        ),
    ];
    session.trace = SessionTrace {
        recorded: true,
        turns: 2,
        model_ms: 4_200,
        tool_ms: 800,
        wait_user_ms: 1_500,
        first_reply_ms: vec![2_400, 1_800],
        first_token_ms: vec![600, 500],
        turn_traces: vec![
            onez_core::session::TurnTrace {
                turn: 1,
                duration_ms: 2_900,
                model_ms: 2_400,
                tool_ms: 800,
                first_reply_ms: Some(2_400),
                first_token_ms: Some(600),
                mode: None,
                events: vec![
                    onez_core::session::TraceEvent::Model {
                        at_ms: 1_600,
                        elapsed_ms: 1_600,
                        first_token_ms: Some(600),
                        input_tokens: 2_000,
                        output_tokens: 320,
                        tool_calls: 1,
                        stop_reason: "toolUse".into(),
                        error: None,
                    },
                    onez_core::session::TraceEvent::Tool {
                        at_ms: 2_400,
                        name: "read".into(),
                        summary: r#"{"path":"src/main.rs"}"#.into(),
                        elapsed_ms: 800,
                        is_error: false,
                    },
                ],
            },
            onez_core::session::TurnTrace {
                turn: 2,
                duration_ms: 4_800,
                model_ms: 1_800,
                tool_ms: 0,
                first_reply_ms: Some(1_800),
                first_token_ms: Some(500),
                mode: None,
                events: vec![onez_core::session::TraceEvent::Model {
                    at_ms: 1_800,
                    elapsed_ms: 1_800,
                    first_token_ms: Some(500),
                    input_tokens: 2_400,
                    output_tokens: 420,
                    tool_calls: 0,
                    stop_reason: "stop".into(),
                    error: None,
                }],
            },
        ],
        ..SessionTrace::default()
    };
    store.save(&mut session).unwrap();
    config.last_session = Some(session.id.clone());
    config.save(&paths).unwrap();
    (root, paths, workspace)
}

fn render_all(tag: &str, width: f32, height: f32, dark: bool) {
    let (root, paths, _workspace) = setup(tag);
    let mut app = OnezApp::new(paths);
    let mut t = if dark {
        theme::dark_theme()
    } else {
        theme::light_theme()
    };
    t.motion = 0.0;
    let mut target =
        Offscreen::with_fonts(width, height, 1.0, &theme::fonts("", "")).unwrap();
    let mut ctx = Context::new(t);

    let mut frames = 0;
    let mut frame = |app: &mut OnezApp, ctx: &mut Context, target: &mut Offscreen| {
        ctx.frame(target, app);
        ctx.frame(target, app);
        frames += 1;
    };

    frame(&mut app, &mut ctx, &mut target);
    for page in [Page::Skills, Page::Memory, Page::Settings] {
        app.navigate(page);
        frame(&mut app, &mut ctx, &mut target);
    }

    // Conversation page with tool cards, then the Changes inspector tab.
    app.navigate(Page::Task);
    let id = app.session.as_ref().expect("restored session").id.clone();
    app.open_session(&id);
    app.attach_image_bytes(&tiny_png_bytes(), "pixel.png").unwrap();
    app.right_tab = RightTab::Overview;
    frame(&mut app, &mut ctx, &mut target);
    app.right_tab = RightTab::Changes;
    frame(&mut app, &mut ctx, &mut target);
    app.right_tab = RightTab::Trace;
    frame(&mut app, &mut ctx, &mut target);
    app.right_tab = RightTab::Config;
    frame(&mut app, &mut ctx, &mut target);

    // Welcome page with an open slash completion menu.
    app.new_task();
    app.input = "/".into();
    frame(&mut app, &mut ctx, &mut target);

    // Dialogs.
    let edited_skill = app.context.skills.skills[0].clone();
    app.skill_form = Some(onez_desktop::app::SkillForm {
        name: edited_skill.name.clone(),
        description: edited_skill.description.clone(),
        instructions: edited_skill.content.clone(),
        error: None,
        skill: edited_skill,
    });
    frame(&mut app, &mut ctx, &mut target);
    app.skill_form = None;
    app.page = Page::Settings;
    app.provider_form = Some(onez_desktop::app::ProviderFormEdit {
        editing: false,
        form: onez_core::config::blank_provider_form(),
        error: None,
    });
    frame(&mut app, &mut ctx, &mut target);
    app.provider_form = None;

    assert!(frames >= 8);
    let snapshot = target.snapshot();
    assert_eq!(snapshot.width, width as u32);
    assert_eq!(snapshot.height, height as u32);
    // The image is not a single flat color.
    let first = snapshot.pixels[0];
    assert!(snapshot.pixels.iter().any(|pixel| *pixel != first));

    let _ = fs::remove_dir_all(root);
}

#[test]
fn renders_every_page_at_minimum_window_size() {
    render_all("min-light", 980.0, 640.0, false);
}

#[test]
fn renders_every_page_at_default_window_size_in_dark() {
    render_all("default-dark", 1600.0, 820.0, true);
}

#[test]
fn renders_every_page_at_large_window_size() {
    render_all("large-light", 1560.0, 960.0, false);
}
