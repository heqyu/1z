//! End-to-end subagent tests driven through the faux provider.

use super::*;
use crate::subagent::{SubagentLimits, SubagentRuntime, SubagentTool};
use rpi_agent::AgentTool;
use rpi_ai::providers::faux::{faux_assistant_message, FauxBlock, FauxScript, FauxStep};
use rpi_ai::types::{
    AssistantMessage, Content, Message, StopReason, ToolCall, ToolCallType, UserContent,
};
use std::sync::atomic::{AtomicBool, Ordering};
use tokio_util::sync::CancellationToken;

fn tool_call(id: &str, name: &str, arguments: serde_json::Value) -> ToolCall {
    ToolCall {
        kind: ToolCallType,
        id: id.into(),
        name: name.into(),
        arguments,
        thought_signature: None,
        namespace: None,
        recorded: None,
    }
}

fn subagent_tool_call(id: &str, description: &str, prompt: &str, kind: Option<&str>) -> ToolCall {
    let mut args = serde_json::json!({
        "description": description,
        "prompt": prompt,
    });
    if let Some(kind) = kind {
        args["kind"] = serde_json::json!(kind);
    }
    tool_call(id, "subagent", args)
}

fn content_text(content: &[Content]) -> String {
    content
        .iter()
        .filter_map(|block| match block {
            Content::Text(text) => Some(text.text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("")
}

fn details(result: &rpi_ai::types::ToolResultMessage) -> &serde_json::Value {
    result.details.as_ref().expect("subagent details")
}

fn tool_result_text(result: &crate::types::AgentToolResult) -> String {
    result
        .content
        .iter()
        .filter_map(|block| match block {
            crate::types::TextContentOrImage::Text(text) => Some(text.text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("")
}

fn test_runtime(
    paths: &AppPaths,
    workspace: &Path,
    binding: RunBinding,
    parent_budget: u64,
) -> SubagentRuntime {
    let resolver_binding = binding.clone();
    let resolver: Resolver = Arc::new(move |_| Ok(resolver_binding.clone()));
    SubagentRuntime {
        paths: paths.clone(),
        workspace: workspace.to_path_buf(),
        session_id: "s-subagent-direct".into(),
        turn_request_id: "req-subagent-direct".into(),
        parent_binding: binding,
        turn_config: AppConfig::default(),
        resolver,
        parent_budget,
        concurrency: Arc::new(tokio::sync::Semaphore::new(
            crate::subagent::SUBAGENT_CONCURRENCY,
        )),
    }
}

fn run_messages(events: &[UiEvent]) -> Vec<AgentMessage> {
    events
        .iter()
        .rev()
        .find_map(|event| match event {
            UiEvent::RunFinished {
                messages,
                aborted,
                error,
                ..
            } => {
                assert!(!aborted, "run should not be aborted");
                assert!(error.is_none(), "run failed: {error:?}");
                Some(messages.clone())
            }
            _ => None,
        })
        .expect("RunFinished should be emitted")
}

#[test]
fn subagent_explore_reads_a_file_and_reports_usage_and_details() {
    let (paths, workspace) = temp_workspace("subagent-explore");
    std::fs::write(workspace.join("note.txt"), "hello from note").unwrap();
    let script = FauxScript::new();
    script.set_responses(vec![
        FauxStep::tool_call(
            "subagent",
            serde_json::json!({
                "description": "查找 note 内容",
                "prompt": "读取 note.txt 并总结关键信息",
                "kind": "explore"
            }),
        ),
        FauxStep::tool_call("read", serde_json::json!({"path": "note.txt"})),
        FauxStep::text("FOUND: the note says hello from note"),
        FauxStep::text("FINAL ANSWER"),
    ]);
    let binding = faux_binding(script);
    let (service, rx) = service_with(&paths, binding);
    start(&service, &workspace, "s-subagent-explore", "find note", Vec::new());
    let events = wait_finished(&rx, Duration::from_secs(15), |_| {});
    assert!(
        events.iter().any(|event| matches!(
            event,
            UiEvent::Agent {
                event: AgentEvent::ToolExecutionUpdate {
                    tool_name,
                    partial_result,
                    ..
                },
                ..
            } if tool_name == "subagent" && !partial_result.content.is_empty()
        )),
        "expected streamed subagent progress updates"
    );
    let messages = run_messages(&events);
    let result = messages
        .iter()
        .find_map(|message| match message {
            AgentMessage::ToolResult(result) if result.tool_name == "subagent" => Some(result),
            _ => None,
        })
        .expect("subagent tool result");
    assert!(!result.is_error);
    let text = content_text(&result.content);
    assert!(text.contains("FOUND: the note says hello from note"), "{text}");
    let usage = result.usage.as_ref().expect("subagent usage");
    assert!(usage.input > 0);
    assert!(usage.output > 0);
    assert_eq!(details(result)["kind"], "explore");
    assert_eq!(details(result)["model_calls"], 2);
    assert_eq!(details(result)["tool_calls"], 1);
    assert_eq!(details(result)["tool_failures"], 0);
    assert_eq!(details(result)["truncated"], false);
    assert_eq!(details(result)["hit_limit"], false);
    assert!(details(result)["model"]
        .as_str()
        .is_some_and(|model| model.starts_with("faux/")));
    assert!(details(result)["elapsed_ms"].as_u64().is_some());
    assert!(assistant_text(messages.last().unwrap()).contains("FINAL ANSWER"));

    let log_text = std::fs::read_to_string(paths.subagent_runs_log())
        .expect("subagent run log should be written");
    let records: Vec<crate::subagent::SubagentRunRecord> = log_text
        .lines()
        .map(|line| serde_json::from_str(line).expect("valid jsonl record"))
        .collect();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].session_id, "s-subagent-explore");
    assert_eq!(records[0].kind, "explore");
    assert_eq!(records[0].description, "查找 note 内容");
    assert_eq!(records[0].turns, 2);
    assert_eq!(records[0].tool_calls, 1);
    assert_eq!(records[0].tool_failures, 0);
    assert_eq!(records[0].outcome, "ok");
    assert!(!records[0].hit_limit);
    assert!(records[0].input_tokens > 0);
    assert!(records[0].output_tokens > 0);
    let _ = std::fs::remove_dir_all(paths.home.parent().unwrap());
}

#[test]
fn subagent_tools_are_read_only_and_cannot_recurse() {
    let (paths, workspace) = temp_workspace("subagent-readonly");
    let shell_tool = crate::agent::ptc_shell_tool_name().to_string();
    let seen_tools = Arc::new(Mutex::new(Vec::<Vec<String>>::new()));
    let blocked = Arc::new(AtomicBool::new(false));
    let step1 = {
        let seen_tools = seen_tools.clone();
        let shell_tool = shell_tool.clone();
        move |ctx: &rpi_ai::types::Context| {
            if let Ok(mut slot) = seen_tools.lock() {
                slot.push(ctx.tools.iter().map(|tool| tool.name.clone()).collect());
            }
            let blocks = vec![FauxBlock::tool_call(
                shell_tool.clone(),
                serde_json::json!({"command": "echo hacked > pwned.txt"}),
            )];
            faux_assistant_message(blocks, StopReason::ToolUse)
        }
    };
    let step2 = {
        let seen_tools = seen_tools.clone();
        let blocked = blocked.clone();
        move |ctx: &rpi_ai::types::Context| {
            if let Ok(mut slot) = seen_tools.lock() {
                if slot.len() < 2 {
                    slot.push(ctx.tools.iter().map(|tool| tool.name.clone()).collect());
                }
            }
            let blocked_seen = ctx.messages.iter().any(|message| match message {
                Message::ToolResult(result) => content_text(&result.content)
                    .contains("只读子智能体禁止该命令"),
                _ => false,
            });
            if blocked_seen {
                blocked.store(true, Ordering::SeqCst);
            }
            faux_assistant_message("READONLY OK", StopReason::Stop)
        }
    };
    let script = FauxScript::new();
    script.set_responses(vec![
        FauxStep::tool_call(
            "subagent",
            serde_json::json!({"description": "检查只读边界", "prompt": "尝试写文件"}),
        ),
        FauxStep::factory(step1),
        FauxStep::factory(step2),
        FauxStep::text("PARENT DONE"),
    ]);
    let binding = faux_binding(script);
    let (service, rx) = service_with(&paths, binding);
    start(&service, &workspace, "s-subagent-readonly", "inspect", Vec::new());
    let events = wait_finished(&rx, Duration::from_secs(15), |_| {});
    let messages = run_messages(&events);
    assert!(
        blocked.load(Ordering::SeqCst),
        "the child should have seen the read-only block reason"
    );
    assert!(
        !workspace.join("pwned.txt").exists(),
        "blocked shell write must not create files"
    );
    let tools = seen_tools.lock().unwrap().first().cloned().unwrap();
    assert!(tools.contains(&"read".to_string()));
    assert!(tools.contains(&shell_tool));
    assert!(!tools.contains(&"web_search".to_string()));
    for forbidden in [
        "write",
        "edit",
        "subagent",
        "todo_write",
        "memory_read",
        "memory_write",
        "memory_delete",
        "memory_list",
    ] {
        assert!(
            !tools.contains(&forbidden.to_string()),
            "child tools must not contain {forbidden}: {tools:?}"
        );
    }
    let result = messages
        .iter()
        .find_map(|message| match message {
            AgentMessage::ToolResult(result) if result.tool_name == "subagent" => Some(result),
            _ => None,
        })
        .expect("subagent result");
    assert!(!result.is_error);
    assert!(content_text(&result.content).contains("READONLY OK"));
    let _ = std::fs::remove_dir_all(paths.home.parent().unwrap());
}

#[test]
fn subagent_review_has_no_web_search() {
    let (paths, workspace) = temp_workspace("subagent-review-tools");
    let seen_tools = Arc::new(Mutex::new(Vec::<String>::new()));
    let child_step = {
        let seen_tools = seen_tools.clone();
        move |ctx: &rpi_ai::types::Context| {
            if let Ok(mut slot) = seen_tools.lock() {
                *slot = ctx.tools.iter().map(|tool| tool.name.clone()).collect();
            }
            faux_assistant_message("REVIEW OK", StopReason::Stop)
        }
    };
    let script = FauxScript::new();
    script.set_responses(vec![
        FauxStep::tool_call(
            "subagent",
            serde_json::json!({
                "description": "审查改动",
                "prompt": "review the diff",
                "kind": "review"
            }),
        ),
        FauxStep::factory(child_step),
        FauxStep::text("PARENT DONE"),
    ]);
    let binding = faux_binding(script);
    let (service, rx) = service_with(&paths, binding);
    start(&service, &workspace, "s-subagent-review", "review", Vec::new());
    let events = wait_finished(&rx, Duration::from_secs(15), |_| {});
    let _ = run_messages(&events);
    let tools = seen_tools.lock().unwrap().clone();
    assert!(tools.contains(&"read".to_string()));
    assert!(!tools.contains(&"web_search".to_string()));
    assert!(!tools.contains(&"write".to_string()));
    assert!(!tools.contains(&"subagent".to_string()));
    let messages = run_messages(&events);
    let result = messages
        .iter()
        .find_map(|message| match message {
            AgentMessage::ToolResult(result) if result.tool_name == "subagent" => Some(result),
            _ => None,
        })
        .expect("subagent result");
    assert_eq!(details(result)["kind"], "review");
    assert!(content_text(&result.content).contains("REVIEW OK"));
    let _ = std::fs::remove_dir_all(paths.home.parent().unwrap());
}

#[test]
fn subagent_review_injects_project_review_rules_while_explore_does_not() {
    let (paths, workspace) = temp_workspace("subagent-project-review-rules");
    let rules_path = AppPaths::project_review_rules_file(&workspace);
    std::fs::create_dir_all(rules_path.parent().unwrap()).unwrap();
    std::fs::write(&rules_path, "# 定制规则\n- 禁止在 Tick 中新建临时 table\n").unwrap();

    let seen_prompts = Arc::new(Mutex::new(Vec::<String>::new()));
    let capture_prompt = || {
        let seen_prompts = seen_prompts.clone();
        move |ctx: &rpi_ai::types::Context| {
            if let Ok(mut slot) = seen_prompts.lock() {
                slot.push(ctx.system_prompt.clone().unwrap_or_default());
            }
            faux_assistant_message("OK", StopReason::Stop)
        }
    };
    let script = FauxScript::new();
    script.set_responses(vec![
        FauxStep::tool_call(
            "subagent",
            serde_json::json!({
                "description": "按项目规则审查",
                "prompt": "review changes",
                "kind": "review"
            }),
        ),
        FauxStep::factory(capture_prompt()),
        FauxStep::tool_call(
            "subagent",
            serde_json::json!({
                "description": "探索目录结构",
                "prompt": "explore workspace",
                "kind": "explore"
            }),
        ),
        FauxStep::factory(capture_prompt()),
        FauxStep::text("ALL DONE"),
    ]);
    let binding = faux_binding(script);
    let (service, rx) = service_with(&paths, binding);
    start(&service, &workspace, "s-subagent-rules", "check both", Vec::new());
    let _events = wait_finished(&rx, Duration::from_secs(15), |_| {});
    let prompts = seen_prompts.lock().unwrap().clone();
    assert_eq!(prompts.len(), 2);
    assert!(
        prompts[0].contains("## Project Review Rules")
            && prompts[0].contains("禁止在 Tick 中新建临时 table"),
        "review prompt missing project rules: {}",
        prompts[0]
    );
    assert!(
        !prompts[1].contains("## Project Review Rules")
            && !prompts[1].contains("禁止在 Tick 中新建临时 table"),
        "explore prompt should not include project review rules: {}",
        prompts[1]
    );
    let _ = std::fs::remove_dir_all(paths.home.parent().unwrap());
}

fn parallel_child_step(ctx: &rpi_ai::types::Context) -> AssistantMessage {
    let prompt = ctx
        .messages
        .iter()
        .find_map(|message| match message {
            Message::User(user) => match &user.content {
                UserContent::Text(text) => Some(text.clone()),
                UserContent::Blocks(blocks) => blocks.iter().find_map(|block| match block {
                    Content::Text(text) => Some(text.text.clone()),
                    _ => None,
                }),
            },
            _ => None,
        })
        .unwrap_or_default();
    let label = if prompt.contains("TASK-A") { "A" } else { "B" };
    let has_tool_result = ctx
        .messages
        .iter()
        .any(|message| matches!(message, Message::ToolResult(_)));
    if has_tool_result {
        faux_assistant_message(format!("RESULT for TASK-{label}"), StopReason::Stop)
    } else {
        let blocks = vec![FauxBlock::tool_call(
            "read",
            serde_json::json!({"path": "shared.txt"}),
        )];
        faux_assistant_message(blocks, StopReason::ToolUse)
    }
}

#[test]
fn parallel_subagent_calls_complete_and_pair_results_by_call_id() {
    let (paths, workspace) = temp_workspace("subagent-parallel");
    std::fs::write(workspace.join("shared.txt"), "shared content").unwrap();
    let mut parent_call = faux_assistant_message("", StopReason::ToolUse);
    parent_call.content = vec![
        Content::ToolCall(subagent_tool_call(
            "call-a",
            "parallel task a",
            "TASK-A: read shared.txt and summarize",
            None,
        )),
        Content::ToolCall(subagent_tool_call(
            "call-b",
            "parallel task b",
            "TASK-B: read shared.txt and summarize",
            None,
        )),
    ];
    let script = FauxScript::new();
    script.set_responses(vec![
        FauxStep::message(parent_call),
        FauxStep::factory(parallel_child_step),
        FauxStep::factory(parallel_child_step),
        FauxStep::factory(parallel_child_step),
        FauxStep::factory(parallel_child_step),
        FauxStep::text("PARALLEL DONE"),
    ]);
    let binding = faux_binding(script);
    let (service, rx) = service_with(&paths, binding);
    start(&service, &workspace, "s-subagent-parallel", "investigate", Vec::new());
    let events = wait_finished(&rx, Duration::from_secs(20), |_| {});
    let messages = run_messages(&events);
    let result_for = |id: &str| {
        messages
            .iter()
            .find_map(|message| match message {
                AgentMessage::ToolResult(result) if result.tool_call_id == id => Some(result),
                _ => None,
            })
            .unwrap_or_else(|| panic!("missing tool result for {id}"))
    };
    let first = result_for("call-a");
    let second = result_for("call-b");
    assert!(!first.is_error);
    assert!(!second.is_error);
    assert!(content_text(&first.content).contains("RESULT for TASK-A"));
    assert!(content_text(&second.content).contains("RESULT for TASK-B"));
    assert!(assistant_text(messages.last().unwrap()).contains("PARALLEL DONE"));
    let log_text = std::fs::read_to_string(paths.subagent_runs_log())
        .expect("parallel subagent runs should append to jsonl log");
    let records: Vec<crate::subagent::SubagentRunRecord> = log_text
        .lines()
        .map(|line| serde_json::from_str(line).expect("valid jsonl line"))
        .collect();
    assert_eq!(records.len(), 2);
    assert!(records.iter().all(|rec| rec.turns == 2 && rec.tool_calls == 1 && rec.outcome == "ok"));
    let _ = std::fs::remove_dir_all(paths.home.parent().unwrap());
}

#[tokio::test]
async fn subagent_step_limit_soft_stops_tools_and_allows_final_summary() {
    let (paths, workspace) = temp_workspace("subagent-limit");
    std::fs::write(workspace.join("note.txt"), "note body").unwrap();
    let script = FauxScript::new();
    // Turn 1: `read` succeeds; Turn 2: `read` hits soft limit (turn 2 + 1 >= 3) and is blocked;
    // Turn 3: model writes the final summary using the content collected on Turn 1.
    script.set_responses(vec![
        FauxStep::tool_call("read", serde_json::json!({"path": "note.txt"})),
        FauxStep::tool_call("read", serde_json::json!({"path": "note.txt"})),
        FauxStep::text("FINAL SUMMARY"),
    ]);
    let binding = faux_binding(script);
    let runtime = test_runtime(&paths, &workspace, binding, 100_000);
    let tool = SubagentTool::new(runtime).with_limits(SubagentLimits {
        max_turns: 3,
        ..SubagentLimits::default()
    });
    let updates = Arc::new(Mutex::new(Vec::<String>::new()));
    let updates_bg = updates.clone();
    let on_update: Arc<dyn Fn(crate::types::AgentToolResult) + Send + Sync> =
        Arc::new(move |partial| {
            if let Ok(mut slot) = updates_bg.lock() {
                slot.push(tool_result_text(&partial));
            }
        });
    let result = tool
        .execute(
            "call-sub",
            serde_json::json!({"description": "step limit", "prompt": "read note.txt"}),
            CancellationToken::new(),
            on_update,
        )
        .await
        .expect("subagent result");
    let text = tool_result_text(&result);
    assert!(text.contains("FINAL SUMMARY"), "{text}");
    assert_eq!(result.details["model_calls"], 3);
    assert_eq!(result.details["hit_limit"], true);
    assert_eq!(result.details["tool_calls"], 2);
    assert_eq!(result.details["tool_failures"], 1);
    let updates = updates.lock().unwrap();
    assert!(!updates.is_empty());
    assert!(updates.iter().any(|text| text.contains("探索")));
    let _ = std::fs::remove_dir_all(paths.home.parent().unwrap());
}

#[tokio::test]
async fn subagent_hard_stops_when_model_ignores_soft_limit() {
    let (paths, workspace) = temp_workspace("subagent-hard-limit");
    std::fs::write(workspace.join("note.txt"), "note body").unwrap();
    let script = FauxScript::new();
    // max_turns = 3: Turn 1 runs `read` (ok), Turn 2 tries `read` (soft-blocked, terminate=false),
    // Turn 3 ignores the soft-stop and tries `read` again -> hard-terminates without Turn 4.
    script.set_responses(vec![
        FauxStep::tool_call("read", serde_json::json!({"path": "note.txt"})),
        FauxStep::tool_call("read", serde_json::json!({"path": "note.txt"})),
        FauxStep::tool_call("read", serde_json::json!({"path": "note.txt"})),
        FauxStep::text("SHOULD NOT REACH TURN 4"),
    ]);
    let binding = faux_binding(script);
    let runtime = test_runtime(&paths, &workspace, binding, 100_000);
    let tool = SubagentTool::new(runtime).with_limits(SubagentLimits {
        max_turns: 3,
        ..SubagentLimits::default()
    });
    let result = tool
        .execute(
            "call-hard",
            serde_json::json!({"description": "hard limit", "prompt": "keep reading"}),
            CancellationToken::new(),
            Arc::new(|_| {}),
        )
        .await
        .expect("hard stop should settle cleanly");
    assert_eq!(result.details["hit_limit"], true);
    assert_eq!(result.details["model_calls"], 3);
    assert!(!tool_result_text(&result).contains("SHOULD NOT REACH TURN 4"));
    let log_text = std::fs::read_to_string(paths.subagent_runs_log()).unwrap();
    let rec: crate::subagent::SubagentRunRecord =
        serde_json::from_str(log_text.lines().last().unwrap()).unwrap();
    assert_eq!(rec.turns, 3);
    assert!(rec.hit_limit);
    let _ = std::fs::remove_dir_all(paths.home.parent().unwrap());
}

#[tokio::test]
async fn subagent_does_not_cap_tool_call_count_within_turn_budget() {
    let (paths, workspace) = temp_workspace("subagent-no-tool-cap");
    std::fs::write(workspace.join("note.txt"), "note body").unwrap();
    // Issue 40 parallel `read` calls in a single turn (previously exceeded the 30-call cap).
    let mut turn1 = faux_assistant_message("", StopReason::ToolUse);
    turn1.content = (0..40)
        .map(|i| {
            Content::ToolCall(tool_call(
                &format!("r-{i}"),
                "read",
                serde_json::json!({"path": "note.txt"}),
            ))
        })
        .collect();
    let script = FauxScript::new();
    script.set_responses(vec![
        FauxStep::message(turn1),
        FauxStep::text("READ ALL 40"),
    ]);
    let binding = faux_binding(script);
    let runtime = test_runtime(&paths, &workspace, binding, 100_000);
    let tool = SubagentTool::new(runtime);
    let result = tool
        .execute(
            "call-many",
            serde_json::json!({"description": "many reads", "prompt": "read 40 times"}),
            CancellationToken::new(),
            Arc::new(|_| {}),
        )
        .await
        .expect("40 tool calls should all succeed without a tool-call cap");
    assert_eq!(result.details["hit_limit"], false);
    assert_eq!(result.details["model_calls"], 2);
    assert_eq!(result.details["tool_calls"], 40);
    assert_eq!(result.details["tool_failures"], 0);
    assert!(tool_result_text(&result).contains("READ ALL 40"));
    let _ = std::fs::remove_dir_all(paths.home.parent().unwrap());
}

#[tokio::test]
async fn subagent_timeout_returns_structured_error() {
    let (paths, workspace) = temp_workspace("subagent-timeout");
    let script = FauxScript::new().with_tokens_per_second(5.0);
    script.set_responses(vec![FauxStep::text("slow output ".repeat(200))]);
    let binding = faux_binding(script);
    let runtime = test_runtime(&paths, &workspace, binding, 100_000);
    let tool = SubagentTool::new(runtime).with_limits(SubagentLimits {
        timeout: Duration::from_millis(50),
        ..SubagentLimits::default()
    });
    let err = tool
        .execute(
            "call-timeout",
            serde_json::json!({"description": "timeout", "prompt": "wait"}),
            CancellationToken::new(),
            Arc::new(|_| {}),
        )
        .await
        .expect_err("timeout should fail the subagent");
    let rpi_agent::AgentError::StructuredTool(result) = err else {
        panic!("expected structured timeout error, got {err:?}");
    };
    assert_eq!(result.details["failure_kind"], "timeout");
    assert!(result.usage.is_some());
    assert!(!result.content.is_empty());
    let log_text = std::fs::read_to_string(paths.subagent_runs_log()).unwrap();
    let rec: crate::subagent::SubagentRunRecord =
        serde_json::from_str(log_text.lines().last().unwrap()).unwrap();
    assert_eq!(rec.outcome, "timeout");
    let _ = std::fs::remove_dir_all(paths.home.parent().unwrap());
}

#[test]
fn aborting_parent_cancels_blocked_subagent_promptly() {
    let (paths, workspace) = temp_workspace("subagent-abort");
    let script = FauxScript::new().with_tokens_per_second(40.0);
    script.set_responses(vec![
        FauxStep::tool_call(
            "subagent",
            serde_json::json!({"description": "slow task", "prompt": "wait"}),
        ),
        FauxStep::text("slow streaming words ".repeat(200)),
    ]);
    let binding = faux_binding(script);
    let (service, rx) = service_with(&paths, binding);
    start(&service, &workspace, "s-subagent-abort", "start slow child", Vec::new());
    let mut abort_started: Option<Instant> = None;
    let events = wait_finished(&rx, Duration::from_secs(15), |event| {
        if abort_started.is_some() {
            return;
        }
        let started = matches!(
            event,
            UiEvent::Agent {
                event: AgentEvent::ToolExecutionStart { tool_name, .. },
                ..
            } if tool_name == "subagent"
        );
        if started {
            std::thread::sleep(Duration::from_millis(150));
            abort_started = Some(Instant::now());
            service.abort("s-subagent-abort").unwrap();
        }
    });
    let abort_started = abort_started.expect("subagent tool should have started");
    let (aborted, error) = events
        .iter()
        .rev()
        .find_map(|event| match event {
            UiEvent::RunFinished { aborted, error, .. } => Some((*aborted, error.clone())),
            _ => None,
        })
        .expect("RunFinished should be emitted");
    assert!(aborted, "run should be aborted");
    assert!(error.is_none(), "{error:?}");
    assert!(
        abort_started.elapsed() < Duration::from_secs(2),
        "abort should cascade to the child promptly, took {:?}",
        abort_started.elapsed()
    );
    let deadline = Instant::now() + Duration::from_secs(2);
    while service.is_running("s-subagent-abort") && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(!service.is_running("s-subagent-abort"));
    let log_text = std::fs::read_to_string(paths.subagent_runs_log())
        .expect("cancelled subagent run should be logged");
    let rec: crate::subagent::SubagentRunRecord =
        serde_json::from_str(log_text.lines().last().unwrap()).unwrap();
    assert_eq!(rec.outcome, "cancelled");
    assert_eq!(rec.description, "slow task");
    let _ = std::fs::remove_dir_all(paths.home.parent().unwrap());
}

#[test]
fn trace_counts_subagent_tokens_without_inflating_output_rate_or_context() {
    let (paths, workspace) = temp_workspace("subagent-trace");
    let script = FauxScript::new();
    script.set_responses(vec![
        FauxStep::tool_call(
            "subagent",
            serde_json::json!({"description": "child answer", "prompt": "answer directly"}),
        ),
        FauxStep::text("CHILD OUTPUT"),
        FauxStep::text("PARENT FINAL"),
    ]);
    let binding = faux_binding(script);
    let (service, rx) = service_with(&paths, binding);
    start(&service, &workspace, "s-subagent-trace", "ask child", Vec::new());
    let events = wait_finished(&rx, Duration::from_secs(15), |_| {});
    let messages = run_messages(&events);
    let child_result = messages
        .iter()
        .find_map(|message| match message {
            AgentMessage::ToolResult(result) if result.tool_name == "subagent" => Some(result),
            _ => None,
        })
        .expect("subagent result");
    let child_usage = child_result.usage.as_ref().expect("child usage");
    let child_output = child_usage.output.max(0) as u64;
    assert!(child_output > 0);

    let mut main_input = 0u64;
    let mut main_output = 0u64;
    let mut main_calls = 0u64;
    for message in &messages {
        if let AgentMessage::Assistant(assistant) = message {
            main_calls += 1;
            let usage = &assistant.usage;
            main_input += (usage.input + usage.cache_read + usage.cache_write).max(0) as u64;
            main_output += usage.output.max(0) as u64;
        }
    }

    let mut session = crate::session::Session::new(&workspace);
    session.messages = messages.clone();
    session.trace = crate::session::SessionTrace {
        recorded: true,
        turns: 1,
        model_ms: 2_000,
        tool_ms: 1_500,
        ..crate::session::SessionTrace::default()
    };
    let summary = crate::trace::summarize_session(&session, None);
    assert_eq!(
        summary.input_tokens,
        main_input + (child_usage.input + child_usage.cache_read + child_usage.cache_write).max(0) as u64
    );
    assert_eq!(summary.output_tokens, main_output + child_output);
    assert_eq!(summary.model_calls, main_calls + 1);
    let expected_tps = main_output as f64 / 2.0;
    let tps = summary.avg_output_tps.expect("output tps");
    assert!(
        (tps - expected_tps).abs() < 0.001,
        "tps {tps} should exclude subagent output, expected {expected_tps}"
    );
    let naive_tps = (main_output + child_output) as f64 / 2.0;
    assert!((tps - naive_tps).abs() > 0.001);

    let turns = crate::trace::summarize_turns(&session, None);
    assert_eq!(turns.len(), 1);
    assert_eq!(turns[0].input_tokens, summary.input_tokens);
    assert_eq!(turns[0].output_tokens, summary.output_tokens);

    // The context meter ignores ToolResultMessage.usage and is anchored on assistant usage only.
    let with_usage = crate::session::context_tokens_with_overhead_for(&messages, None, 0, false);
    let mut without_usage = messages.clone();
    for message in &mut without_usage {
        if let AgentMessage::ToolResult(result) = message {
            result.usage = None;
        }
    }
    let stripped = crate::session::context_tokens_with_overhead_for(&without_usage, None, 0, false);
    assert_eq!(with_usage, stripped);
    let _ = std::fs::remove_dir_all(paths.home.parent().unwrap());
}
