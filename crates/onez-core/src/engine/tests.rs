//! Engine unit tests: event ordering, tool invariants, hooks, steering and cancellation.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use rpi_ai::event_stream::create_assistant_message_event_stream;
use rpi_ai::provider::{CacheRetention, SimpleStreamOptions};
use rpi_ai::types::{
    Api, AssistantMessage, AssistantMessageEvent, Content, DoneReason, ErrorReason, StopReason,
    ThinkingLevel, Tool, ToolCall, ToolCallType, Usage, UserContent, UserMessage,
};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

use super::error::AgentError;
use super::events::{AgentEmitter, AgentEvent, CollectorEmitter};
use super::hooks::{default_convert_to_llm_fn, AgentLoopConfig};
use super::loop_runner::{run_agent_loop, LoopOutcome};
use super::message::AgentMessage;
use super::stream::{async_stream_fn, AsyncStreamFn};
use super::tool::AgentTool;
use super::types::{
    AgentContext, AgentToolResult, BeforeToolCallResult, TextContentOrImage, ToolExecutionMode,
    ToolResultPartial,
};

fn mock_model() -> rpi_ai::Model {
    rpi_ai::Model::new(
        "mock",
        "mock",
        Api::OpenaiCompletions,
        "mock",
        "https://example.invalid",
    )
}

fn user_message(text: &str) -> AgentMessage {
    AgentMessage::User(UserMessage::new(UserContent::Text(text.into()), 1))
}

fn assistant_message(content: Vec<Content>, stop: StopReason) -> AssistantMessage {
    let mut message = AssistantMessage::empty(Api::OpenaiCompletions, "mock", "mock", 2);
    message.content = content;
    message.stop_reason = stop;
    message
}

fn text_message(text: &str, stop: StopReason) -> AssistantMessage {
    assistant_message(vec![Content::text(text)], stop)
}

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

fn tool_use(calls: Vec<ToolCall>) -> AssistantMessage {
    assistant_message(
        calls.into_iter().map(Content::ToolCall).collect(),
        StopReason::ToolUse,
    )
}

fn base_config(signal: CancellationToken) -> AgentLoopConfig {
    AgentLoopConfig {
        model: mock_model(),
        convert_to_llm: default_convert_to_llm_fn(),
        get_steering_messages: None,
        before_tool_call: None,
        after_tool_call: None,
        tool_execution: ToolExecutionMode::Parallel,
        thinking_level: ThinkingLevel::Off,
        api_key: None,
        timeout: None,
        stream_idle_timeout: None,
        max_retries: None,
        max_retry_delay: None,
        cache_retention: CacheRetention::default(),
        session_id: None,
        signal,
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Shape {
    /// `Start`, one text delta, then the terminal event.
    StartDelta,
    TerminalOnly,
}

/// Scripted async stream factory: pops one message per call; an exhausted script produces an
/// error terminal so a miscounted test fails visibly.
fn scripted_stream(
    messages: Vec<AssistantMessage>,
    shape: Shape,
) -> (AsyncStreamFn, Arc<AtomicUsize>) {
    let queue: Arc<Mutex<VecDeque<AssistantMessage>>> = Arc::new(Mutex::new(messages.into()));
    let calls = Arc::new(AtomicUsize::new(0));
    let counter = calls.clone();
    let factory = async_stream_fn(move |_model, _ctx, _opts| {
        counter.fetch_add(1, Ordering::SeqCst);
        let next = queue
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .pop_front();
        Box::pin(async move {
            let (mut producer, stream) = create_assistant_message_event_stream();
            tokio::spawn(async move {
                let message = match next {
                    Some(message) => message,
                    None => AssistantMessage::terminal(
                        Api::OpenaiCompletions,
                        "mock",
                        "mock",
                        StopReason::Error,
                        "No more scripted responses",
                        0,
                    ),
                };
                if shape == Shape::StartDelta {
                    let partial =
                        if matches!(message.stop_reason, StopReason::Error | StopReason::Aborted) {
                            Arc::new(AssistantMessage::empty(
                                Api::OpenaiCompletions,
                                "mock",
                                "mock",
                                1,
                            ))
                        } else {
                            Arc::new(message.clone())
                        };
                    producer
                        .push(AssistantMessageEvent::Start {
                            partial: partial.clone(),
                        })
                        .await;
                    producer
                        .push(AssistantMessageEvent::TextDelta {
                            content_index: 0,
                            delta: "delta".into(),
                            partial,
                        })
                        .await;
                }
                match message.stop_reason {
                    StopReason::Error | StopReason::Aborted => {
                        let reason = if message.stop_reason == StopReason::Aborted {
                            ErrorReason::Aborted
                        } else {
                            ErrorReason::Error
                        };
                        producer
                            .push(AssistantMessageEvent::Error {
                                reason,
                                error: message,
                            })
                            .await;
                    }
                    StopReason::Stop => {
                        producer
                            .push(AssistantMessageEvent::Done {
                                reason: DoneReason::Stop,
                                message,
                            })
                            .await;
                    }
                    StopReason::Length => {
                        producer
                            .push(AssistantMessageEvent::Done {
                                reason: DoneReason::Length,
                                message,
                            })
                            .await;
                    }
                    _ => {
                        producer
                            .push(AssistantMessageEvent::Done {
                                reason: DoneReason::ToolUse,
                                message,
                            })
                            .await;
                    }
                }
            });
            stream
        })
    });
    (factory, calls)
}

fn schema(name: &str) -> Tool {
    Tool {
        name: name.into(),
        description: name.into(),
        parameters: rpi_ai::types::Schema::new(serde_json::json!({
            "type": "object",
            "properties": {
                "value": { "type": "string" }
            },
            "additionalProperties": true
        })),
        constrained_sampling: None,
    }
}

async fn run(
    prompts: Vec<AgentMessage>,
    context: AgentContext,
    config: AgentLoopConfig,
    stream_fn: AsyncStreamFn,
) -> (Vec<AgentEvent>, Vec<AgentMessage>, LoopOutcome) {
    let (collector, events) = CollectorEmitter::new();
    let emit: Arc<dyn AgentEmitter> = Arc::new(collector);
    let outcome = run_agent_loop(prompts, context, config, emit, stream_fn)
        .await
        .expect("run_agent_loop failed");
    let collected = events.lock().unwrap().clone();
    let messages = match collected.last() {
        Some(AgentEvent::AgentEnd { messages }) => messages.clone(),
        _ => Vec::new(),
    };
    (collected, messages, outcome)
}

fn tags(events: &[AgentEvent]) -> Vec<&'static str> {
    events.iter().map(AgentEvent::type_tag).collect()
}

#[tokio::test]
async fn basic_streaming_turn_emits_the_expected_event_sequence() {
    let (stream_fn, _) = scripted_stream(
        vec![text_message("hello", StopReason::Stop)],
        Shape::StartDelta,
    );
    let (events, messages, outcome) = run(
        vec![user_message("hi")],
        AgentContext::default(),
        base_config(CancellationToken::new()),
        stream_fn,
    )
    .await;
    assert_eq!(outcome, LoopOutcome::Completed);
    assert_eq!(
        tags(&events),
        vec![
            "agent_start",
            "turn_start",
            "message_start",
            "message_end",
            "message_start",
            "message_update",
            "message_end",
            "turn_end",
            "agent_end"
        ]
    );
    assert_eq!(messages.len(), 2);
    assert!(matches!(messages[0], AgentMessage::User(_)));
    assert!(
        matches!(&messages[1], AgentMessage::Assistant(a) if a.stop_reason == StopReason::Stop)
    );
}

#[tokio::test]
async fn terminal_only_stream_synthesizes_message_start() {
    let (stream_fn, _) = scripted_stream(
        vec![text_message("direct", StopReason::Stop)],
        Shape::TerminalOnly,
    );
    let (events, messages, outcome) = run(
        vec![user_message("hi")],
        AgentContext::default(),
        base_config(CancellationToken::new()),
        stream_fn,
    )
    .await;
    assert_eq!(outcome, LoopOutcome::Completed);
    assert_eq!(
        tags(&events),
        vec![
            "agent_start",
            "turn_start",
            "message_start",
            "message_end",
            "message_start",
            "message_end",
            "turn_end",
            "agent_end"
        ]
    );
    assert_eq!(messages.len(), 2);
}

#[tokio::test]
async fn error_terminal_ends_the_turn_without_tool_execution() {
    let error = AssistantMessage::terminal(
        Api::OpenaiCompletions,
        "mock",
        "mock",
        StopReason::Error,
        "boom",
        3,
    );
    let (stream_fn, _) = scripted_stream(vec![error], Shape::StartDelta);
    let (events, _messages, outcome) = run(
        vec![user_message("hi")],
        AgentContext::default(),
        base_config(CancellationToken::new()),
        stream_fn,
    )
    .await;
    assert_eq!(outcome, LoopOutcome::Failed);
    assert_eq!(
        tags(&events),
        vec![
            "agent_start",
            "turn_start",
            "message_start",
            "message_end",
            "message_start",
            "message_update",
            "message_end",
            "turn_end",
            "agent_end"
        ]
    );
}

struct BlockingTool {
    schema: Tool,
    name: &'static str,
    release: Arc<Notify>,
    first_finished: Arc<AtomicBool>,
}

#[async_trait]
impl AgentTool for BlockingTool {
    fn schema(&self) -> &Tool {
        &self.schema
    }

    fn label(&self) -> &str {
        self.name
    }

    async fn execute(
        &self,
        _tool_call_id: &str,
        _params: serde_json::Value,
        _signal: CancellationToken,
        _on_update: Arc<dyn Fn(ToolResultPartial) + Send + Sync>,
    ) -> Result<AgentToolResult, AgentError> {
        self.release.notified().await;
        self.first_finished.store(true, Ordering::SeqCst);
        Ok(AgentToolResult::text("first"))
    }
}

struct ImmediateTool {
    schema: Tool,
    name: &'static str,
    peer_finished: Arc<AtomicBool>,
    peer_running: Arc<AtomicBool>,
}

#[async_trait]
impl AgentTool for ImmediateTool {
    fn schema(&self) -> &Tool {
        &self.schema
    }

    fn label(&self) -> &str {
        self.name
    }

    async fn execute(
        &self,
        _tool_call_id: &str,
        _params: serde_json::Value,
        _signal: CancellationToken,
        _on_update: Arc<dyn Fn(ToolResultPartial) + Send + Sync>,
    ) -> Result<AgentToolResult, AgentError> {
        if !self.peer_finished.load(Ordering::SeqCst) {
            self.peer_running.store(true, Ordering::SeqCst);
        }
        Ok(AgentToolResult::text("second"))
    }
}

#[tokio::test]
async fn parallel_batch_ends_in_completion_order_but_settles_results_in_source_order() {
    let release = Arc::new(Notify::new());
    let first_finished = Arc::new(AtomicBool::new(false));
    let peer_running = Arc::new(AtomicBool::new(false));
    let context = AgentContext {
        tools: vec![
            Arc::new(BlockingTool {
                schema: schema("first"),
                name: "first",
                release: release.clone(),
                first_finished: first_finished.clone(),
            }) as Arc<dyn AgentTool>,
            Arc::new(ImmediateTool {
                schema: schema("second"),
                name: "second",
                peer_finished: first_finished.clone(),
                peer_running: peer_running.clone(),
            }),
        ],
        ..Default::default()
    };
    let (stream_fn, _) = scripted_stream(
        vec![
            tool_use(vec![
                tool_call("call-1", "first", serde_json::json!({})),
                tool_call("call-2", "second", serde_json::json!({})),
            ]),
            text_message("done", StopReason::Stop),
        ],
        Shape::StartDelta,
    );
    let (collector, events) = CollectorEmitter::new();
    let emit: Arc<dyn AgentEmitter> = Arc::new(collector);
    let handle = tokio::spawn({
        let config = base_config(CancellationToken::new());
        async move { run_agent_loop(vec![user_message("go")], context, config, emit, stream_fn).await }
    });

    // Wait for the immediate second tool to finish while the first is still blocked.
    for _ in 0..400 {
        let ended = events
            .lock()
            .unwrap()
            .iter()
            .any(|event| matches!(event, AgentEvent::ToolExecutionEnd { tool_call_id, .. } if tool_call_id == "call-2"));
        if ended {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(2)).await;
    }
    release.notify_waiters();
    let outcome = handle.await.unwrap().unwrap();
    assert_eq!(outcome, LoopOutcome::Completed);
    assert!(
        peer_running.load(Ordering::SeqCst),
        "second tool must run while the first is still blocked"
    );

    let events = events.lock().unwrap().clone();
    let end_order: Vec<String> = events
        .iter()
        .filter_map(|event| match event {
            AgentEvent::ToolExecutionEnd { tool_call_id, .. } => Some(tool_call_id.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(end_order, vec!["call-2", "call-1"]);
    let result_order: Vec<String> = events
        .iter()
        .filter_map(|event| match event {
            AgentEvent::MessageEnd {
                message: AgentMessage::ToolResult(result),
            } => Some(result.tool_call_id.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(result_order, vec!["call-1", "call-2"]);
    match events.last() {
        Some(AgentEvent::AgentEnd { messages }) => {
            let results: Vec<&AgentMessage> = messages
                .iter()
                .filter(|message| matches!(message, AgentMessage::ToolResult(_)))
                .collect();
            assert_eq!(results.len(), 2);
            let ids: Vec<String> = results
                .iter()
                .map(|message| match message {
                    AgentMessage::ToolResult(result) => result.tool_call_id.clone(),
                    _ => unreachable!(),
                })
                .collect();
            assert_eq!(ids, vec!["call-1", "call-2"]);
        }
        other => panic!("expected AgentEnd, got {other:?}"),
    }
}

struct SequentialTool {
    schema: Tool,
    running: Arc<AtomicBool>,
    overlapped: Arc<AtomicBool>,
}

#[async_trait]
impl AgentTool for SequentialTool {
    fn schema(&self) -> &Tool {
        &self.schema
    }

    fn label(&self) -> &str {
        "seq"
    }

    fn execution_mode(&self) -> ToolExecutionMode {
        ToolExecutionMode::Sequential
    }

    async fn execute(
        &self,
        tool_call_id: &str,
        _params: serde_json::Value,
        _signal: CancellationToken,
        _on_update: Arc<dyn Fn(ToolResultPartial) + Send + Sync>,
    ) -> Result<AgentToolResult, AgentError> {
        if self.running.swap(true, Ordering::SeqCst) {
            self.overlapped.store(true, Ordering::SeqCst);
        }
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        self.running.store(false, Ordering::SeqCst);
        Ok(AgentToolResult::text(tool_call_id))
    }
}

#[tokio::test]
async fn a_single_sequential_tool_serializes_the_whole_batch() {
    let running = Arc::new(AtomicBool::new(false));
    let overlapped = Arc::new(AtomicBool::new(false));
    let context = AgentContext {
        tools: vec![Arc::new(SequentialTool {
            schema: schema("seq"),
            running: running.clone(),
            overlapped: overlapped.clone(),
        })],
        ..Default::default()
    };
    let (stream_fn, _) = scripted_stream(
        vec![
            tool_use(vec![
                tool_call("call-1", "seq", serde_json::json!({})),
                tool_call("call-2", "seq", serde_json::json!({})),
            ]),
            text_message("done", StopReason::Stop),
        ],
        Shape::StartDelta,
    );
    let (events, _messages, outcome) = run(
        vec![user_message("go")],
        context,
        base_config(CancellationToken::new()),
        stream_fn,
    )
    .await;
    assert_eq!(outcome, LoopOutcome::Completed);
    assert!(
        !overlapped.load(Ordering::SeqCst),
        "sequential batch overlapped"
    );
    let end_order: Vec<String> = events
        .iter()
        .filter_map(|event| match event {
            AgentEvent::ToolExecutionEnd { tool_call_id, .. } => Some(tool_call_id.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(end_order, vec!["call-1", "call-2"]);
}

struct CountingTool {
    schema: Tool,
    calls: Arc<AtomicUsize>,
    terminate: bool,
}

#[async_trait]
impl AgentTool for CountingTool {
    fn schema(&self) -> &Tool {
        &self.schema
    }

    fn label(&self) -> &str {
        &self.schema.name
    }

    async fn execute(
        &self,
        _tool_call_id: &str,
        _params: serde_json::Value,
        _signal: CancellationToken,
        _on_update: Arc<dyn Fn(ToolResultPartial) + Send + Sync>,
    ) -> Result<AgentToolResult, AgentError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let mut result = AgentToolResult::text("ok");
        result.terminate = self.terminate;
        Ok(result)
    }
}

#[tokio::test]
async fn length_stop_fails_every_tool_call_without_executing() {
    let calls = Arc::new(AtomicUsize::new(0));
    let context = AgentContext {
        tools: vec![Arc::new(CountingTool {
            schema: schema("echo"),
            calls: calls.clone(),
            terminate: false,
        })],
        ..Default::default()
    };
    let (stream_fn, _) = scripted_stream(
        vec![
            assistant_message(
                vec![
                    Content::ToolCall(tool_call("call-1", "echo", serde_json::json!({}))),
                    Content::ToolCall(tool_call("call-2", "echo", serde_json::json!({}))),
                ],
                StopReason::Length,
            ),
            text_message("done", StopReason::Stop),
        ],
        Shape::StartDelta,
    );
    let (events, messages, outcome) = run(
        vec![user_message("go")],
        context,
        base_config(CancellationToken::new()),
        stream_fn,
    )
    .await;
    assert_eq!(outcome, LoopOutcome::Completed);
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    let errors: Vec<(String, bool)> = events
        .iter()
        .filter_map(|event| match event {
            AgentEvent::ToolExecutionEnd {
                tool_call_id,
                is_error,
                ..
            } => Some((tool_call_id.clone(), *is_error)),
            _ => None,
        })
        .collect();
    assert_eq!(
        errors,
        vec![("call-1".to_string(), true), ("call-2".to_string(), true)]
    );
    let results: Vec<&AgentMessage> = messages
        .iter()
        .filter(|message| matches!(message, AgentMessage::ToolResult(_)))
        .collect();
    assert_eq!(results.len(), 2);
}

#[tokio::test]
async fn duplicate_tool_ids_are_rejected_without_execution() {
    let calls = Arc::new(AtomicUsize::new(0));
    let context = AgentContext {
        tools: vec![Arc::new(CountingTool {
            schema: schema("echo"),
            calls: calls.clone(),
            terminate: false,
        })],
        ..Default::default()
    };
    let (stream_fn, _) = scripted_stream(
        vec![
            tool_use(vec![
                tool_call("dup", "echo", serde_json::json!({})),
                tool_call("dup", "echo", serde_json::json!({})),
            ]),
            text_message("done", StopReason::Stop),
        ],
        Shape::StartDelta,
    );
    let (events, _messages, outcome) = run(
        vec![user_message("go")],
        context,
        base_config(CancellationToken::new()),
        stream_fn,
    )
    .await;
    assert_eq!(outcome, LoopOutcome::Completed);
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(event, AgentEvent::ToolExecutionEnd { is_error: true, .. }))
            .count(),
        2
    );
    assert!(events
        .iter()
        .all(|event| !matches!(event, AgentEvent::ToolExecutionStart { .. })));
}

#[tokio::test]
async fn empty_tool_call_identity_is_rejected_without_before_hook() {
    let calls = Arc::new(AtomicUsize::new(0));
    let hook_calls = Arc::new(AtomicUsize::new(0));
    let hook_counter = hook_calls.clone();
    let context = AgentContext {
        tools: vec![Arc::new(CountingTool {
            schema: schema("echo"),
            calls: calls.clone(),
            terminate: false,
        })],
        ..Default::default()
    };
    let mut config = base_config(CancellationToken::new());
    config.before_tool_call = Some(Arc::new(move |_ctx, _signal| {
        hook_counter.fetch_add(1, Ordering::SeqCst);
        Box::pin(async { None })
    }));
    let (stream_fn, _) = scripted_stream(
        vec![
            tool_use(vec![
                tool_call("   ", "echo", serde_json::json!({})),
                tool_call("call-2", "  ", serde_json::json!({})),
            ]),
            text_message("done", StopReason::Stop),
        ],
        Shape::StartDelta,
    );
    let (events, _messages, _outcome) =
        run(vec![user_message("go")], context, config, stream_fn).await;
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    assert_eq!(hook_calls.load(Ordering::SeqCst), 0);
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(event, AgentEvent::ToolExecutionEnd { is_error: true, .. }))
            .count(),
        2
    );
}

#[tokio::test]
async fn before_hook_rewrites_arguments_and_blocked_calls_still_continue() {
    let seen = Arc::new(Mutex::new(Vec::<serde_json::Value>::new()));
    let seen_args = seen.clone();
    let calls = Arc::new(AtomicUsize::new(0));
    let context = AgentContext {
        tools: vec![
            Arc::new(CountingTool {
                schema: schema("echo"),
                calls: calls.clone(),
                terminate: false,
            }),
            Arc::new(CountingTool {
                schema: schema("blocked"),
                calls: calls.clone(),
                terminate: false,
            }),
        ],
        ..Default::default()
    };
    let mut config = base_config(CancellationToken::new());
    config.before_tool_call = Some(Arc::new(move |ctx, _signal| {
        let seen = seen_args.clone();
        let args = ctx.args.clone();
        let name = ctx.tool_call.name.clone();
        Box::pin(async move {
            seen.lock().unwrap().push(args);
            if name == "blocked" {
                return Some(BeforeToolCallResult {
                    block: true,
                    reason: Some("not allowed".into()),
                    terminate: false,
                    args: None,
                });
            }
            Some(BeforeToolCallResult {
                args: Some(serde_json::json!({ "value": "rewritten" })),
                ..Default::default()
            })
        })
    }));
    let (stream_fn, _) = scripted_stream(
        vec![
            tool_use(vec![
                tool_call("call-1", "echo", serde_json::json!({ "value": "original" })),
                tool_call("call-2", "blocked", serde_json::json!({})),
            ]),
            text_message("done", StopReason::Stop),
        ],
        Shape::StartDelta,
    );
    let (events, messages, outcome) =
        run(vec![user_message("go")], context, config, stream_fn).await;
    assert_eq!(outcome, LoopOutcome::Completed);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    let seen = seen.lock().unwrap().clone();
    assert_eq!(seen[0]["value"], "original");
    assert_eq!(seen[1], serde_json::json!({}));
    let blocked = messages
        .iter()
        .find_map(|message| match message {
            AgentMessage::ToolResult(result) if result.tool_call_id == "call-2" => Some(result),
            _ => None,
        })
        .expect("blocked result");
    assert!(blocked.is_error);
    // The turn continued to a second model request after the blocked call.
    assert!(matches!(
        messages.last(),
        Some(AgentMessage::Assistant(a)) if a.stop_reason == StopReason::Stop
    ));
    assert!(events
        .iter()
        .any(|event| matches!(event, AgentEvent::ToolExecutionEnd { tool_call_id, is_error: true, .. } if tool_call_id == "call-2")));
}

#[tokio::test]
async fn terminating_batch_ends_the_run_without_another_model_call() {
    let calls = Arc::new(AtomicUsize::new(0));
    let context = AgentContext {
        tools: vec![Arc::new(CountingTool {
            schema: schema("stop"),
            calls: calls.clone(),
            terminate: true,
        })],
        ..Default::default()
    };
    let (stream_fn, model_calls) = scripted_stream(
        vec![
            tool_use(vec![tool_call("call-1", "stop", serde_json::json!({}))]),
            text_message("should not run", StopReason::Stop),
        ],
        Shape::StartDelta,
    );
    let (_events, _messages, outcome) = run(
        vec![user_message("go")],
        context,
        base_config(CancellationToken::new()),
        stream_fn,
    )
    .await;
    assert_eq!(outcome, LoopOutcome::Completed);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert_eq!(model_calls.load(Ordering::SeqCst), 1);
}

struct StructuredTool;

#[async_trait]
impl AgentTool for StructuredTool {
    fn schema(&self) -> &Tool {
        static SCHEMA: std::sync::OnceLock<Tool> = std::sync::OnceLock::new();
        SCHEMA.get_or_init(|| schema("structured"))
    }

    fn label(&self) -> &str {
        "structured"
    }

    async fn execute(
        &self,
        _tool_call_id: &str,
        _params: serde_json::Value,
        _signal: CancellationToken,
        _on_update: Arc<dyn Fn(ToolResultPartial) + Send + Sync>,
    ) -> Result<AgentToolResult, AgentError> {
        let usage = Usage::zero();
        Err(AgentError::StructuredTool(Box::new(AgentToolResult {
            content: vec![TextContentOrImage::text("failed structurally")],
            details: serde_json::json!({ "kind": "structured" }),
            usage: Some(usage),
            terminate: false,
        })))
    }
}

struct PanickingTool;

#[async_trait]
impl AgentTool for PanickingTool {
    fn schema(&self) -> &Tool {
        static SCHEMA: std::sync::OnceLock<Tool> = std::sync::OnceLock::new();
        SCHEMA.get_or_init(|| schema("panics"))
    }

    fn label(&self) -> &str {
        "panics"
    }

    async fn execute(
        &self,
        _tool_call_id: &str,
        _params: serde_json::Value,
        _signal: CancellationToken,
        _on_update: Arc<dyn Fn(ToolResultPartial) + Send + Sync>,
    ) -> Result<AgentToolResult, AgentError> {
        panic!("tool exploded");
    }
}

#[tokio::test]
async fn structured_errors_keep_details_and_usage_and_panics_stay_paired() {
    let context = AgentContext {
        tools: vec![Arc::new(StructuredTool), Arc::new(PanickingTool)],
        ..Default::default()
    };
    let (stream_fn, _) = scripted_stream(
        vec![
            tool_use(vec![
                tool_call("call-s", "structured", serde_json::json!({})),
                tool_call("call-p", "panics", serde_json::json!({})),
            ]),
            text_message("done", StopReason::Stop),
        ],
        Shape::StartDelta,
    );
    let (events, messages, outcome) = run(
        vec![user_message("go")],
        context,
        base_config(CancellationToken::new()),
        stream_fn,
    )
    .await;
    assert_eq!(outcome, LoopOutcome::Completed);
    for id in ["call-s", "call-p"] {
        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(event, AgentEvent::ToolExecutionEnd { tool_call_id, is_error: true, .. } if tool_call_id == id))
                .count(),
            1
        );
    }
    let structured = messages
        .iter()
        .find_map(|message| match message {
            AgentMessage::ToolResult(result) if result.tool_call_id == "call-s" => Some(result),
            _ => None,
        })
        .expect("structured result");
    assert!(structured.is_error);
    assert_eq!(structured.details.as_ref().unwrap()["kind"], "structured");
    assert!(structured.usage.is_some());

    let panicked = messages
        .iter()
        .find_map(|message| match message {
            AgentMessage::ToolResult(result) if result.tool_call_id == "call-p" => Some(result),
            _ => None,
        })
        .expect("panic result");
    assert!(panicked.is_error);
    assert!(matches!(
        faces(panicked),
        Some(text) if text.contains("panicked")
    ));
    assert!(matches!(
        messages.last(),
        Some(AgentMessage::Assistant(a)) if a.stop_reason == StopReason::Stop
    ));
}

fn faces(result: &rpi_ai::types::ToolResultMessage) -> Option<String> {
    result.content.iter().find_map(|block| match block {
        Content::Text(text) => Some(text.text.clone()),
        _ => None,
    })
}

type ToolUpdateCallback = Arc<dyn Fn(ToolResultPartial) + Send + Sync>;

struct LateUpdateTool {
    schema: Tool,
    captured: Arc<Mutex<Option<ToolUpdateCallback>>>,
}

#[async_trait]
impl AgentTool for LateUpdateTool {
    fn schema(&self) -> &Tool {
        &self.schema
    }

    fn label(&self) -> &str {
        "late"
    }

    async fn execute(
        &self,
        _tool_call_id: &str,
        _params: serde_json::Value,
        _signal: CancellationToken,
        on_update: Arc<dyn Fn(ToolResultPartial) + Send + Sync>,
    ) -> Result<AgentToolResult, AgentError> {
        *self.captured.lock().unwrap() = Some(on_update.clone());
        on_update(AgentToolResult::text("in flight"));
        Ok(AgentToolResult::text("done"))
    }
}

#[tokio::test]
async fn updates_after_execute_settles_are_dropped() {
    let captured: Arc<Mutex<Option<ToolUpdateCallback>>> = Arc::new(Mutex::new(None));
    let context = AgentContext {
        tools: vec![Arc::new(LateUpdateTool {
            schema: schema("late"),
            captured: captured.clone(),
        })],
        ..Default::default()
    };
    let (stream_fn, _) = scripted_stream(
        vec![
            tool_use(vec![tool_call("call-1", "late", serde_json::json!({}))]),
            text_message("done", StopReason::Stop),
        ],
        Shape::StartDelta,
    );
    let (events, _messages, _outcome) = run(
        vec![user_message("go")],
        context,
        base_config(CancellationToken::new()),
        stream_fn,
    )
    .await;
    let updates = events
        .iter()
        .filter(|event| matches!(event, AgentEvent::ToolExecutionUpdate { .. }))
        .count();
    assert_eq!(updates, 1);
    let late = captured.lock().unwrap().clone();
    if let Some(callback) = late {
        callback(AgentToolResult::text("late"));
    }
}

struct PendingTool {
    schema: Tool,
    started: Arc<Notify>,
}

#[async_trait]
impl AgentTool for PendingTool {
    fn schema(&self) -> &Tool {
        &self.schema
    }

    fn label(&self) -> &str {
        "pending"
    }

    async fn execute(
        &self,
        _tool_call_id: &str,
        _params: serde_json::Value,
        signal: CancellationToken,
        _on_update: Arc<dyn Fn(ToolResultPartial) + Send + Sync>,
    ) -> Result<AgentToolResult, AgentError> {
        self.started.notify_waiters();
        signal.cancelled().await;
        Ok(AgentToolResult::text("settled"))
    }
}

#[tokio::test]
async fn steering_is_injected_before_the_next_model_request() {
    let pending = Arc::new(Mutex::new(VecDeque::from([user_message("steered")])));
    let (stream_fn, _) = scripted_stream(
        vec![
            tool_use(vec![tool_call("call-1", "echo", serde_json::json!({}))]),
            text_message("done", StopReason::Stop),
        ],
        Shape::StartDelta,
    );
    let calls = Arc::new(AtomicUsize::new(0));
    let context = AgentContext {
        tools: vec![Arc::new(CountingTool {
            schema: schema("echo"),
            calls: calls.clone(),
            terminate: false,
        })],
        ..Default::default()
    };
    let queue = pending.clone();
    let mut config = base_config(CancellationToken::new());
    config.get_steering_messages = Some(Arc::new(move || {
        let queue = queue.clone();
        Box::pin(async move { queue.lock().unwrap().pop_front().into_iter().collect() })
    }));
    let (events, messages, outcome) =
        run(vec![user_message("go")], context, config, stream_fn).await;
    assert_eq!(outcome, LoopOutcome::Completed);
    assert!(messages
        .iter()
        .any(|message| matches!(message, AgentMessage::User(user) if matches!(&user.content, UserContent::Text(text) if text == "steered"))));
    // One turn start for the prompt, one for the steering continuation.
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(event, AgentEvent::TurnStart))
            .count(),
        2
    );
}

#[tokio::test]
async fn cancel_during_tool_batch_appends_a_terminal_aborted_assistant() {
    let token = CancellationToken::new();
    let started = Arc::new(Notify::new());
    let context = AgentContext {
        tools: vec![Arc::new(PendingTool {
            schema: schema("pending"),
            started: started.clone(),
        })],
        ..Default::default()
    };
    let original = tool_use(vec![tool_call("call-1", "pending", serde_json::json!({}))]);
    let (stream_fn, _) = scripted_stream(vec![original.clone()], Shape::StartDelta);
    let (collector, events) = CollectorEmitter::new();
    let emit: Arc<dyn AgentEmitter> = Arc::new(collector);
    let config = base_config(token.clone());
    let handle = tokio::spawn(async move {
        run_agent_loop(vec![user_message("go")], context, config, emit, stream_fn).await
    });
    started.notified().await;
    token.cancel();
    let outcome = tokio::time::timeout(std::time::Duration::from_secs(5), handle)
        .await
        .expect("run settles after cancel")
        .unwrap()
        .unwrap();
    assert_eq!(outcome, LoopOutcome::Aborted);
    let events = events.lock().unwrap().clone();
    let messages = match events.last() {
        Some(AgentEvent::AgentEnd { messages }) => messages.clone(),
        other => panic!("expected AgentEnd, got {other:?}"),
    };
    assert!(
        messages.iter().any(
            |message| matches!(message, AgentMessage::ToolResult(result) if result.tool_call_id == "call-1")
        ),
        "settled tool result stays in history"
    );
    let terminal = match messages.last() {
        Some(AgentMessage::Assistant(assistant)) => assistant,
        other => panic!("expected terminal assistant, got {other:?}"),
    };
    assert_eq!(terminal.stop_reason, StopReason::Aborted);
    assert!(terminal.content.is_empty());
    assert!(terminal.error_message.is_some());
    assert!(matches!(
        events.get(events.len() - 2),
        Some(AgentEvent::TurnEnd { tool_results, .. }) if tool_results.is_empty()
    ));
}

#[tokio::test]
async fn pre_cancelled_run_never_calls_the_stream_factory() {
    let token = CancellationToken::new();
    token.cancel();
    let (stream_fn, calls) = scripted_stream(
        vec![text_message("never", StopReason::Stop)],
        Shape::StartDelta,
    );
    let (events, messages, outcome) = run(
        vec![user_message("go")],
        AgentContext {
            tools: vec![Arc::new(CountingTool {
                schema: schema("echo"),
                calls: Arc::new(AtomicUsize::new(0)),
                terminate: false,
            })],
            ..Default::default()
        },
        base_config(token),
        stream_fn,
    )
    .await;
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    assert_eq!(outcome, LoopOutcome::Aborted);
    assert!(matches!(
        messages.last(),
        Some(AgentMessage::Assistant(assistant)) if assistant.stop_reason == StopReason::Aborted
    ));
    assert!(events
        .iter()
        .any(|event| matches!(event, AgentEvent::AgentEnd { .. })));
}

#[tokio::test]
async fn agent_state_tracks_transcript_and_rejects_concurrent_prompts() {
    use super::agent::AgentBuilder;

    let (stream_fn, _) = scripted_stream(
        vec![text_message("hello", StopReason::Stop)],
        Shape::StartDelta,
    );
    let agent = AgentBuilder::new()
        .async_stream_fn(stream_fn)
        .build()
        .unwrap();
    let mut rx = agent.subscribe();
    agent.prompt("hi").await.unwrap();
    let state = agent.state();
    assert_eq!(state.messages.len(), 2);
    assert!(!state.is_streaming);
    assert!(state.streaming_message.is_none());
    let mut seen = Vec::new();
    while let Ok(event) = rx.try_recv() {
        seen.push(event.type_tag());
    }
    assert_eq!(seen.first().copied(), Some("agent_start"));
    assert_eq!(seen.last().copied(), Some("agent_end"));
    assert!(AgentBuilder::new().build().is_err());
}

#[test]
fn to_stream_options_maps_thinking_level_to_reasoning() {
    let mut config = base_config(CancellationToken::new());
    assert!(config.to_stream_options(None).reasoning.is_none());
    config.thinking_level = ThinkingLevel::High;
    assert_eq!(
        config.to_stream_options(Some("key".into())).reasoning,
        Some(ThinkingLevel::High)
    );
    let _ = SimpleStreamOptions::default();
}

/// A tool that reports when it started and waits for a release signal.
struct GatedTool {
    schema: Tool,
    started: Arc<Notify>,
    release: Arc<Notify>,
}

#[async_trait]
impl AgentTool for GatedTool {
    fn schema(&self) -> &Tool {
        &self.schema
    }

    fn label(&self) -> &str {
        "gated"
    }

    async fn execute(
        &self,
        _tool_call_id: &str,
        _params: serde_json::Value,
        _signal: CancellationToken,
        _on_update: Arc<dyn Fn(ToolResultPartial) + Send + Sync>,
    ) -> Result<AgentToolResult, AgentError> {
        self.started.notify_one();
        self.release.notified().await;
        Ok(AgentToolResult::text("released"))
    }
}

#[tokio::test]
async fn agent_steer_during_tool_execution_reaches_the_next_request() {
    use super::agent::AgentBuilder;

    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let (stream_fn, model_calls) = scripted_stream(
        vec![
            tool_use(vec![tool_call("call-1", "gated", serde_json::json!({}))]),
            text_message("done", StopReason::Stop),
        ],
        Shape::StartDelta,
    );
    let agent = AgentBuilder::new()
        .async_stream_fn(stream_fn)
        .tools(vec![Arc::new(GatedTool {
            schema: schema("gated"),
            started: started.clone(),
            release: release.clone(),
        })])
        .build()
        .unwrap();
    let prompt = {
        let agent = agent.clone();
        tokio::spawn(async move { agent.prompt("go").await })
    };
    started.notified().await;
    agent.steer(user_message("steered mid-tool"));
    release.notify_waiters();
    prompt.await.unwrap().unwrap();

    let state = agent.state();
    assert_eq!(model_calls.load(Ordering::SeqCst), 2);
    assert!(state.messages.iter().any(|message| matches!(
        message,
        AgentMessage::User(user)
            if matches!(&user.content, UserContent::Text(text) if text == "steered mid-tool")
    )));
    assert!(matches!(
        state.messages.last(),
        Some(AgentMessage::Assistant(assistant)) if assistant.stop_reason == StopReason::Stop
    ));
    assert!(agent.reset().is_ok());
    assert!(agent.state().messages.is_empty());
}

#[tokio::test]
async fn agent_abort_during_tool_execution_keeps_settled_results() {
    use super::agent::AgentBuilder;

    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let (stream_fn, model_calls) = scripted_stream(
        vec![tool_use(vec![tool_call(
            "call-1",
            "gated",
            serde_json::json!({}),
        )])],
        Shape::StartDelta,
    );
    let agent = AgentBuilder::new()
        .async_stream_fn(stream_fn)
        .tools(vec![Arc::new(GatedTool {
            schema: schema("gated"),
            started: started.clone(),
            release: release.clone(),
        })])
        .build()
        .unwrap();
    let prompt = {
        let agent = agent.clone();
        tokio::spawn(async move { agent.prompt("go").await })
    };
    started.notified().await;
    agent.abort();
    release.notify_waiters();
    prompt.await.unwrap().unwrap();

    let state = agent.state();
    assert_eq!(model_calls.load(Ordering::SeqCst), 1);
    assert!(state.messages.iter().any(|message| matches!(
        message,
        AgentMessage::ToolResult(result) if result.tool_call_id == "call-1"
    )));
    assert!(matches!(
        state.messages.last(),
        Some(AgentMessage::Assistant(assistant)) if assistant.stop_reason == StopReason::Aborted
    ));
    assert!(!state.is_streaming);
    assert!(state.streaming_message.is_none());
}
