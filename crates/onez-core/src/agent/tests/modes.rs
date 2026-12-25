//! Tool availability and work-mode request shapes.

use super::*;

fn start_in_mode(
    service: &AgentService,
    workspace: &Path,
    session_id: &str,
    text: &str,
    mode: WorkMode,
) {
    service
        .start_run(RunRequest {
            session_id: session_id.into(),
            workspace: workspace.to_path_buf(),
            history: Vec::new(),
            text: text.into(),
            images: Vec::new(),
            config: AppConfig::default(),
            model_config: SessionModelConfig::default(),
            mcp_overrides: Default::default(),
            disabled_skills: Vec::new(),
            mode,
        })
        .unwrap();
}

#[test]
fn collab_and_blank_share_tools_except_subagent() {
    assert_eq!(active_tool_names_for(WorkMode::Collab), active_tool_names());
    assert!(active_tool_names_for(WorkMode::Collab).contains(&"subagent"));
    assert!(!active_tool_names_for(WorkMode::Blank).contains(&"subagent"));
    let collab_without_subagent: Vec<&str> = active_tool_names_for(WorkMode::Collab)
        .into_iter()
        .filter(|name| *name != "subagent")
        .collect();
    assert_eq!(
        active_tool_names_for(WorkMode::Blank),
        collab_without_subagent
    );

    let (paths, workspace) = temp_workspace("mode-tools");
    let notify: Notify = Arc::new(|_| {});
    let broker = || std::sync::Arc::new(crate::ask_user::AskUserBroker::default());
    let collab_tools = build_tools(
        &paths,
        &workspace,
        &notify,
        "s-collab",
        WorkMode::Collab,
        None,
        broker(),
    );
    assert!(collab_tools.len() > 1);
    assert!(collab_tools
        .iter()
        .any(|tool| tool.schema().name == "subagent"));
    assert!(collab_tools
        .iter()
        .any(|tool| tool.schema().name == crate::ask_user::ASK_USER_QUESTION_TOOL));
    let blank_tools = build_tools(
        &paths,
        &workspace,
        &notify,
        "s-blank",
        WorkMode::Blank,
        None,
        broker(),
    );
    assert!(blank_tools
        .iter()
        .any(|tool| tool.schema().name == crate::ask_user::ASK_USER_QUESTION_TOOL));
    assert!(!blank_tools
        .iter()
        .any(|tool| tool.schema().name == "subagent"));

    let servers = vec!["docs".to_string()];
    let collab_prompt = assemble_system_prompt_with(
        &paths,
        &workspace,
        "m",
        &PromptOptions {
            mcp_servers: &servers,
            ..PromptOptions::default()
        },
    );
    // The MCP server list moved to the session context; the static prompt never names it.
    assert!(!collab_prompt.contains("## MCP"));
    assert!(!collab_prompt.contains("configured MCP servers (docs)"));
    let context = crate::agent::build_session_context_for(
        &paths,
        &workspace,
        "s-mcp-0001",
        WorkMode::Collab,
        false,
    );
    assert!(!context.contains("## MCP"));
    let _ = std::fs::remove_dir_all(paths.home.parent().unwrap());
}

#[test]
fn blank_mode_has_no_system_prompt() {
    let (paths, workspace) = temp_workspace("blank-prompt");
    std::fs::write(workspace.join("AGENTS.md"), "Always run cargo test.").unwrap();
    let options = PromptOptions {
        mode: WorkMode::Blank,
        role: Some("客户端开发"),
        goal: Some("ship it"),
        ..PromptOptions::default()
    };
    assert!(assemble_system_prompt_with(&paths, &workspace, "m", &options).is_empty());
    assert_eq!(
        system_prompt_tokens_with(&paths, &workspace, "m", &options).base,
        0
    );
    let _ = std::fs::remove_dir_all(paths.home.parent().unwrap());
}

fn request_shape(mode: WorkMode, tag: &str) -> (Option<String>, Vec<String>) {
    let (paths, workspace) = temp_workspace(tag);
    let seen = Arc::new(Mutex::new(Vec::<(Option<String>, Vec<String>)>::new()));
    let seen_step = seen.clone();
    let script = FauxScript::new();
    script.set_responses(vec![crate::llm::providers::faux::FauxStep::factory(
        move |ctx| {
            if let Ok(mut slot) = seen_step.lock() {
                slot.push((
                    ctx.system_prompt.clone(),
                    ctx.tools.iter().map(|tool| tool.name.clone()).collect(),
                ));
            }
            crate::llm::providers::faux::faux_assistant_message("OK", StopReason::Stop)
        },
    )]);
    let (service, rx) = service_with(&paths, faux_binding(script));
    start_in_mode(&service, &workspace, tag, "hi", mode);
    let events = wait_finished(&rx, Duration::from_secs(20), |_| {});
    assert!(events
        .iter()
        .any(|event| matches!(event, UiEvent::RunFinished { error: None, .. })));
    let (system, tools) = seen.lock().unwrap().first().cloned().expect("one request");
    let _ = std::fs::remove_dir_all(paths.home.parent().unwrap());
    (system, tools)
}

#[test]
fn blank_request_has_no_system_message_and_keeps_the_tools() {
    let (system, tools) = request_shape(WorkMode::Blank, "s-blank-request");
    assert_eq!(system, None);
    let expected: Vec<String> = active_tool_names_for(WorkMode::Blank)
        .iter()
        .map(|name| name.to_string())
        .collect();
    assert_eq!(tools, expected);
}

#[test]
fn builtin_tool_schema_tokens_include_subagent_only_in_collab() {
    let (paths, workspace) = temp_workspace("schema-tokens");
    let collab = builtin_tool_schema_tokens_for(&paths, &workspace, WorkMode::Collab);
    let blank = builtin_tool_schema_tokens_for(&paths, &workspace, WorkMode::Blank);
    assert!(blank > 0);
    assert!(
        collab > blank,
        "collab should include the subagent schema: collab={collab}, blank={blank}"
    );
    let _ = std::fs::remove_dir_all(paths.home.parent().unwrap());
}
