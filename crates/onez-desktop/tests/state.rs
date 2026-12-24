//! State-level tests for the desktop app: startup, context loading, slash completion,
//! forking and model selection.

#![allow(clippy::field_reassign_with_default)]

use std::fs;
use std::path::PathBuf;

use onez_core::config::{AppConfig, AppearancePref, ProviderForm, ProviderModelForm};
use onez_core::memory::{memory_dir_for, write_memory, MemoryScope};
use onez_core::session::Session;
use onez_core::skills::{create_skill, SkillScope};
use onez_core::types::{
    AgentMessage, Api, AssistantMessage, Content, StopReason, UserContent, UserMessage,
};
use onez_core::{AppPaths, SessionStore};
use onez_desktop::app::{Page, OnezApp};

fn temp_root(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "onez-desktop-state-{tag}-{}",
        onez_core::util::new_id("t")
    ));
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn user(text: &str) -> AgentMessage {
    AgentMessage::User(UserMessage::new(
        UserContent::Text(onez_core::prompt::wrap_user_query(text, false)),
        1,
    ))
}

fn assistant(text: &str) -> AgentMessage {
    let mut message = AssistantMessage::empty(Api::OpenaiCompletions, "deepseek", "deepseek-chat", 2);
    message.content = vec![Content::text(text)];
    message.stop_reason = StopReason::Stop;
    AgentMessage::Assistant(Box::new(message))
}

struct Fixture {
    root: PathBuf,
    paths: AppPaths,
    workspace: PathBuf,
    active_id: String,
}

fn fixture(tag: &str) -> Fixture {
    let root = temp_root(tag);
    let home = root.join("home");
    let workspace = root.join("project");
    fs::create_dir_all(&workspace).unwrap();
    let paths = AppPaths::at(&home);

    // Skills: one shared name in both scopes (project wins), plus one user-only skill.
    create_skill(
        &workspace.join(".agents/skills"),
        "code-review",
        "project review skill",
        "review carefully",
    )
    .unwrap();
    create_skill(
        &paths.user_skills_dir(),
        "code-review",
        "user review skill",
        "review casually",
    )
    .unwrap();
    create_skill(
        &paths.user_skills_dir(),
        "commit-message",
        "write commit messages",
        "summarize the diff",
    )
    .unwrap();

    // Memory at both levels and a project instruction file.
    write_memory(
        &memory_dir_for(&paths, &workspace, MemoryScope::User),
        "reply_style",
        "---\nname: Reply style\ndescription: Prefer concise replies\ntype: user\n---\n\nPrefer concise replies.\n",
        None,
    )
    .unwrap();
    write_memory(
        &memory_dir_for(&paths, &workspace, MemoryScope::Project),
        "ui_stack",
        "---\nname: UI stack\ndescription: UI uses CPUI\ntype: project\n---\n\nUI uses CPUI.\n",
        None,
    )
    .unwrap();
    fs::write(workspace.join("AGENTS.md"), "Run cargo test before committing.").unwrap();

    // Config with a custom provider.
    let mut config = AppConfig::default();
    config.user_name = "tester".into();
    config.appearance = AppearancePref::System;
    config
        .upsert_provider(&ProviderForm {
            id: "deepseek".into(),
            name: "DeepSeek".into(),
            api: "openai-completions".into(),
            base_url: "https://api.deepseek.com".into(),
            api_key: "sk-test".into(),
            models: vec![
                ProviderModelForm {
                    id: "deepseek-chat".into(),
                    context_window: "128K".into(),
                    thinking_levels: "off,low,medium,high".into(),
                    supports_images: false,
                },
                ProviderModelForm {
                    id: "deepseek-reasoner".into(),
                    context_window: "1M".into(),
                    thinking_levels: "low,high,max".into(),
                    supports_images: true,
                },
            ],
        })
        .unwrap();
    config.add_workspace(&workspace);
    config.last_workspace = Some(workspace.to_string_lossy().to_string());

    // Saved session with two exchanges.
    let store = SessionStore::from_paths(&paths);
    let mut session = Session::new(&workspace);
    session.title = "Existing task".into();
    session.messages = vec![
        user("first question"),
        assistant("first answer"),
        user("second question"),
        assistant("second answer"),
    ];
    store.save(&mut session).unwrap();
    config.last_session = Some(session.id.clone());
    config.save(&paths).unwrap();

    Fixture {
        root,
        paths,
        workspace,
        active_id: session.id,
    }
}

#[test]
fn app_loads_workspace_context_and_last_session() {
    let fx = fixture("startup");
    let app = OnezApp::new(fx.paths.clone());
    assert_eq!(app.workspace, fx.workspace);
    assert_eq!(app.page, Page::Task);
    let session = app.session.as_ref().expect("last session restored");
    assert_eq!(session.id, fx.active_id);
    assert_eq!(session.messages.len(), 4);

    // Project skill shadows the user skill with the same name.
    let review = app
        .context
        .skills
        .find("code-review")
        .expect("project skill loaded");
    assert_eq!(review.scope, SkillScope::Project);
    assert_eq!(review.description, "project review skill");
    let commit = app
        .context
        .skills
        .find("commit-message")
        .expect("user skill loaded");
    assert_eq!(commit.scope, SkillScope::User);

    // Memory at both levels and the AGENTS.md file.
    assert!(app.context.memory.user_index.contains("Prefer concise replies"));
    assert!(app.context.memory.project_index.contains("UI uses CPUI"));
    assert_eq!(app.context.memory.user_files.len(), 1);
    assert_eq!(app.context.memory.project_files.len(), 1);
    assert_eq!(app.context.context_files.len(), 1);
    assert!(app.context.context_files[0].content.contains("cargo test"));

    // Catalog contains the configured provider's models and they are selectable.
    assert!(app.catalog.iter().any(|m| m.key() == "deepseek/deepseek-chat"));
    assert!(app.summaries.iter().any(|s| s.id == fx.active_id));
    let _ = fs::remove_dir_all(fx.root);
}

#[test]
fn slash_completion_filters_and_applies_skill() {
    let fx = fixture("slash");
    let mut app = OnezApp::new(fx.paths.clone());
    app.new_task();
    assert!(app.slash_matches().is_empty());

    app.input = "/co".into();
    let names: Vec<String> = app
        .slash_matches()
        .into_iter()
        .map(|entry| entry.name().to_string())
        .collect();
    assert!(names.contains(&"code-review".to_string()));
    assert!(names.contains(&"commit-message".to_string()));

    // Matching uses the skill name only; description text does not trigger completion.
    app.input = "/write".into();
    assert!(app.slash_matches().is_empty());

    app.input = "/commit".into();
    let matches = app.slash_matches();
    assert_eq!(matches.len(), 1);
    app.apply_slash(&matches[0]);
    // The replacement is applied to the textarea on the next frame (keeps the caret at the end).
    assert_eq!(app.pending_input.as_deref(), Some("/commit-message "));
    app.pending_input = None;
    app.input = "/commit-message ".into();
    assert!(app.slash_matches().is_empty(), "menu closes after whitespace");

    // Once arguments follow, the active skill is recognised.
    app.input = "/commit-message fix the build".into();
    let hint = app.active_skill_hint().expect("skill hint");
    assert_eq!(hint.name, "commit-message");

    // Unknown commands are not skills.
    app.input = "/nope hello".into();
    assert!(app.active_skill_hint().is_none());
    assert!(app.slash_matches().is_empty());

    // Built-in slash commands are listed and insert their `/name ` template.
    app.input = "/go".into();
    let matches = app.slash_matches();
    assert_eq!(matches.len(), 1);
    assert_eq!(matches[0].name(), "goal");
    app.apply_slash(&matches[0]);
    assert_eq!(app.pending_input.as_deref(), Some("/goal "));
    app.pending_input = None;
    app.input = "/compact clear".into();
    assert_eq!(app.active_command(), Some(onez_core::commands::BuiltinCommand::Compact));
    assert!(app.active_skill_hint().is_none());
    let _ = fs::remove_dir_all(fx.root);
}

#[test]
fn window_size_is_remembered_when_closed() {
    let fx = fixture("window-size");
    let mut app = OnezApp::new(fx.paths.clone());
    app.remember_window_size(1576.4, 820.2);
    app.persist_window_size();
    let loaded = AppConfig::load_or_default(&fx.paths);
    assert_eq!(
        (loaded.window_width, loaded.window_height),
        (Some(1576), Some(820))
    );
    let _ = fs::remove_dir_all(fx.root);
}

#[test]
fn fork_creates_branch_with_history_before_the_user_message() {
    let fx = fixture("fork");
    let mut app = OnezApp::new(fx.paths.clone());
    app.open_session(&fx.active_id);
    let original_id = fx.active_id.clone();

    // Message index 2 is the second user message.
    app.fork_from_message(2);
    let forked = app.session.as_ref().expect("forked session active");
    assert_ne!(forked.id, original_id);
    assert_eq!(forked.parent_id.as_deref(), Some(original_id.as_str()));
    assert_eq!(forked.messages.len(), 2, "history before the user message is kept");
    assert!(forked.title.contains("分叉"));
    assert!(app.refresh_saved(&forked.id), "fork is persisted");
    let summaries = app.store.list();
    assert!(summaries.iter().any(|s| s.id == forked.id && s.parent_id.as_deref() == Some(original_id.as_str())));
    // The source session is untouched.
    let source = app.store.load(&original_id).unwrap();
    assert_eq!(source.messages.len(), 4);

    // Assistant messages cannot be fork points.
    app.fork_from_message(1);
    let unchanged = app.session.as_ref().unwrap();
    assert_ne!(unchanged.id, original_id, "no new branch was created");
    assert_eq!(unchanged.messages.len(), 2);
    let _ = fs::remove_dir_all(fx.root);
}

trait RefreshSaved {
    fn refresh_saved(&self, id: &str) -> bool;
}

impl RefreshSaved for OnezApp {
    fn refresh_saved(&self, id: &str) -> bool {
        self.store.load(id).is_some()
    }
}

#[test]
fn new_task_and_model_selection_update_state_and_disk() {
    let fx = fixture("misc");
    let mut app = OnezApp::new(fx.paths.clone());
    // With no session open, selection edits the global default for new tasks.
    app.new_task();
    app.select_model("deepseek/deepseek-reasoner");
    assert_eq!(
        app.config.selected_model_key().as_deref(),
        Some("deepseek/deepseek-reasoner")
    );
    assert_eq!(app.selected_model_label(), "deepseek-reasoner");
    let saved = AppConfig::load_or_default(&fx.paths);
    assert_eq!(
        saved.selected_model_key().as_deref(),
        Some("deepseek/deepseek-reasoner")
    );

    app.new_task();
    assert!(app.session.is_none());
    assert_eq!(app.page, Page::Task);
    let saved = AppConfig::load_or_default(&fx.paths);
    assert!(saved.last_session.is_none());

    // Thinking follows the selected model's configuration: deepseek-reasoner offers low/high/max
    // with high as the default, and a saved per-model pick reaches disk.
    let info = app.selected_model_info().expect("selected model info");
    assert_eq!(info.context_window, 1024 * 1024);
    assert_eq!(app.thinking_level_for(&info), onez_core::ThinkingLevel::High);
    app.set_model_thinking(&info, onez_core::ThinkingLevel::Low);
    assert_eq!(app.thinking_level_for(&info), onez_core::ThinkingLevel::Low);
    let saved = AppConfig::load_or_default(&fx.paths);
    assert_eq!(
        saved.thinking_by_model.get("deepseek/deepseek-reasoner").map(String::as_str),
        Some("low")
    );
    // The other model keeps its own default.
    app.select_model("deepseek/deepseek-chat");
    let chat = app.selected_model_info().unwrap();
    assert_eq!(chat.context_window, 128 * 1024);
    assert_eq!(app.thinking_level_for(&chat), onez_core::ThinkingLevel::Medium);
    let _ = fs::remove_dir_all(fx.root);
}

#[test]
fn session_model_config_is_isolated_per_session_and_persisted() {
    let fx = fixture("per-session-model");
    let mut app = OnezApp::new(fx.paths.clone());
    app.new_task();

    // Session A starts from the global default and picks its own model/thinking/window.
    let session_a = app.ensure_session().unwrap();
    app.select_model("deepseek/deepseek-reasoner");
    let reasoner = app.selected_model_info().unwrap();
    assert_eq!(app.thinking_level_for(&reasoner), onez_core::ThinkingLevel::High);
    app.set_model_thinking(&reasoner, onez_core::ThinkingLevel::Low);
    app.set_model_context_window(&reasoner, 300 * 1024);
    // Nothing leaks into the global config file.
    let saved = AppConfig::load_or_default(&fx.paths);
    assert_eq!(saved.selected_model_key().as_deref(), Some("deepseek/deepseek-chat"));
    assert!(saved.thinking_by_model.is_empty());
    assert!(saved.context_window_by_model.is_empty());
    // A's choices are persisted on the session row.
    let stored = app.store.load(&session_a).expect("session A saved");
    assert_eq!(stored.model_config.model.as_deref(), Some("deepseek/deepseek-reasoner"));
    assert_eq!(
        stored
            .model_config
            .thinking_by_model
            .get("deepseek/deepseek-reasoner")
            .map(String::as_str),
        Some("low")
    );

    // Session B is a separate conversation with its own (default) model config.
    app.new_task();
    let session_b = app.ensure_session().unwrap();
    assert_eq!(app.selected_model_key().as_deref(), Some("deepseek/deepseek-chat"));
    let chat = app.selected_model_info().unwrap();
    assert_eq!(app.thinking_level_for(&chat), onez_core::ThinkingLevel::Medium);
    assert_eq!(app.context_window_for(&chat), 128 * 1024);
    // Changing B's config must not touch A.
    app.select_model("deepseek/deepseek-chat");
    app.set_model_thinking(&chat, onez_core::ThinkingLevel::High);
    app.set_model_context_window(&chat, 64 * 1024);
    let stored_a = app.store.load(&session_a).unwrap();
    assert_eq!(stored_a.model_config.model.as_deref(), Some("deepseek/deepseek-reasoner"));
    assert_eq!(
        stored_a
            .model_config
            .thinking_by_model
            .get("deepseek/deepseek-reasoner")
            .map(String::as_str),
        Some("low")
    );
    assert_eq!(
        stored_a
            .model_config
            .context_window_by_model
            .get("deepseek/deepseek-reasoner"),
        Some(&(300 * 1024))
    );

    // Reopening A restores its own choices; reopening B restores B's.
    let stored_b = app.store.load(&session_b).unwrap();
    assert_eq!(stored_b.model_config.model.as_deref(), Some("deepseek/deepseek-chat"));
    assert_eq!(
        stored_b
            .model_config
            .context_window_by_model
            .get("deepseek/deepseek-chat"),
        Some(&(64 * 1024))
    );
    app.open_session(&session_a);
    assert_eq!(app.selected_model_key().as_deref(), Some("deepseek/deepseek-reasoner"));
    let reasoner = app.selected_model_info().unwrap();
    assert_eq!(app.thinking_level_for(&reasoner), onez_core::ThinkingLevel::Low);
    assert_eq!(app.context_window_for(&reasoner), 300 * 1024);
    app.open_session(&session_b);
    assert_eq!(app.selected_model_key().as_deref(), Some("deepseek/deepseek-chat"));
    let chat = app.selected_model_info().unwrap();
    assert_eq!(app.thinking_level_for(&chat), onez_core::ThinkingLevel::High);
    assert_eq!(app.context_window_for(&chat), 64 * 1024);
    let _ = fs::remove_dir_all(fx.root);
}

#[test]
fn composer_drafts_are_kept_per_conversation() {
    let fx = fixture("drafts");
    let mut app = OnezApp::new(fx.paths.clone());
    let a = fx.active_id.clone();
    let mut session_b = Session::new(&fx.workspace);
    session_b.title = "Second task".into();
    app.store.save(&mut session_b).unwrap();
    let b = session_b.id.clone();

    app.open_session(&a);
    app.input = "unsent in A".into();

    // Switching to B starts with B's own (empty) composer.
    app.open_session(&b);
    assert!(app.input.is_empty());
    app.input = "unsent in B".into();

    // Switching back to A restores A's draft, and B keeps its own.
    app.open_session(&a);
    assert_eq!(app.input, "unsent in A");
    app.open_session(&b);
    assert_eq!(app.input, "unsent in B");

    // The single unsent new conversation keeps its draft as well.
    app.new_task();
    assert!(app.input.is_empty());
    app.input = "unsent new task".into();
    app.open_session(&a);
    assert_eq!(app.input, "unsent in A");
    app.new_task();
    assert_eq!(app.input, "unsent new task");

    // Deleting the active session drops its draft and falls back to the new task draft.
    app.open_session(&b);
    app.input = "discard me".into();
    app.delete_session(&b);
    assert_eq!(app.input, "unsent new task");
    let _ = fs::remove_dir_all(fx.root);
}

#[test]
fn sidebar_tags_are_preset_colors_and_persist() {
    let fx = fixture("session-tags");
    let mut app = OnezApp::new(fx.paths.clone());
    let a = fx.active_id.clone();
    let mut session_b = Session::new(&fx.workspace);
    session_b.title = "Second task".into();
    app.store.save(&mut session_b).unwrap();
    let b = session_b.id.clone();
    app.refresh_summaries();

    // Preset color tags persist in the session store and are listed in summaries.
    app.toggle_session_tag(&a, "red");
    app.toggle_session_tag(&b, "green");
    assert_eq!(app.store.load(&a).unwrap().tags, vec!["red".to_string()]);
    assert_eq!(app.store.load(&b).unwrap().tags, vec!["green".to_string()]);
    let listed = app.store.list();
    assert!(listed.iter().any(|s| s.id == a && s.tags == vec!["red".to_string()]));
    assert!(listed.iter().any(|s| s.id == b && s.tags == vec!["green".to_string()]));

    // Toggle off removes the tag again.
    app.toggle_session_tag(&a, "red");
    assert!(app.store.load(&a).unwrap().tags.is_empty());

    // Seven preset colors are available with stable names and solid colors.
    assert_eq!(onez_core::session::SESSION_TAGS.len(), 7);
    assert_eq!(OnezApp::session_tag_name("red"), "红色");
    assert!(OnezApp::session_tag("purple").is_some());
    assert!(OnezApp::session_tag("missing").is_none());
    let _ = fs::remove_dir_all(fx.root);
}

#[test]
fn deleting_a_session_removes_it_from_disk_and_state() {
    let fx = fixture("delete");
    let mut app = OnezApp::new(fx.paths.clone());
    app.open_session(&fx.active_id);
    app.delete_session(&fx.active_id);
    assert!(app.session.is_none());
    assert!(app.store.load(&fx.active_id).is_none());
    assert!(app.summaries.iter().all(|s| s.id != fx.active_id));
    let _ = fs::remove_dir_all(fx.root);
}

#[test]
fn workspace_is_locked_after_the_conversation_starts() {
    let fx = fixture("workspace-lock");
    let other = fx.root.join("other");
    fs::create_dir_all(&other).unwrap();
    let mut app = OnezApp::new(fx.paths.clone());
    assert!(app.workspace_locked(), "an existing conversation locks the workspace");

    // Switching is refused and leaves the conversation and workspace untouched.
    let original = app.workspace.clone();
    app.set_workspace(other.clone());
    assert_eq!(app.workspace, original);
    assert!(app.session.is_some());
    assert!(app
        .pending_toast
        .as_deref()
        .is_some_and(|toast| toast.contains("无法修改工作区")));
    assert!(!app.config.workspaces.iter().any(|ws| ws == &other.to_string_lossy()));

    // Adding another workspace to the list is allowed without switching the active one.
    app.add_workspace(other.clone());
    assert_eq!(app.workspace, original);
    assert!(app.config.workspaces.iter().any(|ws| ws == &other.to_string_lossy()));
    // Removing the current workspace is blocked while locked.
    let current_key = original.to_string_lossy().to_string();
    app.remove_workspace(&current_key);
    assert!(app.config.workspaces.iter().any(|ws| ws == &current_key));

    // Starting a new task unlocks workspace switching.
    app.new_task();
    assert!(!app.workspace_locked());
    app.set_workspace(other.clone());
    assert_eq!(app.workspace, other);
    let _ = fs::remove_dir_all(fx.root);
}

#[test]
fn tool_result_lookup_tolerates_out_of_range_starts() {
    let messages = vec![user("hello")];
    assert!(onez_desktop::app::find_tool_result(&messages, 0, "missing").is_none());
    assert!(onez_desktop::app::find_tool_result(&messages, 1, "missing").is_none());
    assert!(onez_desktop::app::find_tool_result(&messages, 2, "missing").is_none());
    assert!(onez_desktop::app::find_tool_result(&messages, usize::MAX, "missing").is_none());
}

#[test]
fn git_branch_reads_refs_and_short_hashes() {
    let root = temp_root("git");
    let ws = root.join("ws");
    fs::create_dir_all(ws.join(".git")).unwrap();
    assert!(onez_desktop::app::git_branch(&ws).is_none());
    fs::write(ws.join(".git/HEAD"), "ref: refs/heads/dev\n").unwrap();
    assert_eq!(onez_desktop::app::git_branch(&ws).as_deref(), Some("dev"));
    fs::write(ws.join(".git/HEAD"), "0123456789abcdef\n").unwrap();
    assert_eq!(onez_desktop::app::git_branch(&ws).as_deref(), Some("0123456"));
    fs::write(ws.join(".git/HEAD"), "短\n").unwrap();
    assert!(onez_desktop::app::git_branch(&ws).is_none());
    let _ = fs::remove_dir_all(root);
}

#[test]
fn subagent_tool_labels_icons_and_summaries() {
    use cpui::IconName;
    use onez_desktop::app::{tool_icon, tool_label, tool_summary};

    assert_eq!(tool_label("subagent"), "子智能体");
    assert_eq!(tool_icon("subagent"), IconName::ListTree);
    assert_eq!(
        tool_summary(
            "subagent",
            &serde_json::json!({
                "description": "查找构建流程",
                "prompt": "explore crates"
            })
        ),
        "[探索] 查找构建流程"
    );
    assert_eq!(
        tool_summary(
            "subagent",
            &serde_json::json!({
                "description": "审查当前改动",
                "kind": "review",
                "prompt": "review the diff"
            })
        ),
        "[审查] 审查当前改动"
    );
    let prompt = "p".repeat(80);
    assert_eq!(
        tool_summary("subagent", &serde_json::json!({ "prompt": prompt })),
        format!("[探索] {}…", "p".repeat(56))
    );
}

#[test]
fn review_subagent_model_and_thinking_persist_and_reset_cleanly() {
    let f = fixture("review-model");
    let mut app = OnezApp::new(f.paths.clone());

    // Configure two models with different thinking levels.
    let form = ProviderForm {
        id: "review-gw".into(),
        name: "Review GW".into(),
        api: "openai-completions".into(),
        base_url: "https://example.invalid/v1".into(),
        api_key: "sk-test".into(),
        models: vec![
            ProviderModelForm {
                id: "reviewer-max".into(),
                context_window: "256K".into(),
                thinking_levels: "off,high,max".into(),
                supports_images: false,
            },
            ProviderModelForm {
                id: "reviewer-plain".into(),
                context_window: "128K".into(),
                thinking_levels: String::new(),
                supports_images: false,
            },
        ],
    };
    app.config.upsert_provider(&form).unwrap();
    app.save_config();
    app.reload_catalog();

    assert!(app.review_subagent_model_info().is_none());

    app.set_review_subagent_model(Some("review-gw/reviewer-max".into()));
    app.set_review_subagent_thinking(Some(onez_core::ThinkingLevel::Max));
    assert_eq!(
        app.review_subagent_model_info().unwrap().key(),
        "review-gw/reviewer-max"
    );
    let saved = AppConfig::load_or_default(&f.paths);
    assert_eq!(
        saved.subagent.review.model.as_deref(),
        Some("review-gw/reviewer-max")
    );
    assert_eq!(saved.subagent.review.thinking_level.as_deref(), Some("max"));

    // Switching to a model that does not support `max` clears the stale thinking level.
    app.set_review_subagent_model(Some("review-gw/reviewer-plain".into()));
    assert_eq!(app.config.subagent.review.thinking_level, None);

    // Clearing back to "follow current session model" removes the override completely.
    app.set_review_subagent_model(None);
    let cleared = AppConfig::load_or_default(&f.paths);
    assert!(cleared.subagent.is_empty());
    let _ = fs::remove_dir_all(f.root);
}

#[test]
fn review_rule_templates_apply_and_clear_per_workspace() {
    let f = fixture("review-rules");
    let mut app = OnezApp::new(f.paths.clone());

    assert!(onez_core::subagent::load_project_review_rules(&app.workspace).is_none());
    let written = app.apply_review_rule_template("game-lua").unwrap();
    assert_eq!(written, AppPaths::project_review_rules_file(&app.workspace));
    let rules = onez_core::subagent::load_project_review_rules(&app.workspace).unwrap();
    assert!(rules.contains("游戏客户端 Lua"));

    // Custom user template placed in ~/.1z/subagents/review-templates/ can also be loaded.
    let user_dir = f.paths.user_review_templates_dir();
    fs::create_dir_all(&user_dir).unwrap();
    fs::write(
        user_dir.join("team-custom.md"),
        "# 团队自定义审查\n\n必须核对热更兼容。\n",
    )
    .unwrap();
    app.apply_review_rule_template("team-custom").unwrap();
    let updated = onez_core::subagent::load_project_review_rules(&app.workspace).unwrap();
    assert!(updated.contains("团队自定义审查"));

    app.clear_review_rules().unwrap();
    assert!(onez_core::subagent::load_project_review_rules(&app.workspace).is_none());
    let _ = fs::remove_dir_all(f.root);
}

#[test]
fn adding_workspaces_assigns_and_persists_distinct_badge_colors() {
    let fx = fixture("workspace-colors");
    let mut app = OnezApp::new(fx.paths.clone());
    for name in ["LuaClient", "LuaServer", "LuaShared"] {
        let path = fx.root.join(name);
        fs::create_dir_all(&path).unwrap();
        app.add_workspace(path);
    }
    // Locked by the active session: the extra workspaces are listed but the current one stays.
    assert_eq!(app.workspace, fx.workspace);
    let colors: Vec<usize> = app
        .config
        .workspaces
        .iter()
        .map(|ws| app.config.workspace_color(ws))
        .collect();
    let unique: std::collections::HashSet<usize> = colors.iter().copied().collect();
    assert_eq!(
        unique.len(),
        colors.len(),
        "configured workspaces share a badge color: {colors:?}"
    );

    let reloaded = onez_core::config::AppConfig::load_or_default(&fx.paths);
    for (ws, color) in app.config.workspaces.iter().zip(&colors) {
        assert_eq!(reloaded.workspace_color(ws), *color);
    }
    let _ = fs::remove_dir_all(fx.root);
}
