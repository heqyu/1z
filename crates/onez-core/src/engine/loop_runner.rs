//! The provider-agnostic turn loop: streaming fold, steering injection and tool dispatch.
//!
//! Invariants enforced here:
//! - Tool-execution ordering: in a parallel batch `ToolExecutionEnd` fires in completion order,
//!   while tool-result `MessageStart`/`MessageEnd` settle in assistant source order.
//! - Truncate-fail: a `StopReason::Length` message executes no tool and fails each call in place.
//! - Duplicate and empty tool-call identities are rejected without executing any tool.
//! - Late-update suppression: `on_update` after `execute` settles is a silent no-op.
//! - Owned tool futures are driven by the loop itself and never detached.

use std::collections::{BTreeSet, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use futures::future::{BoxFuture, FutureExt};
use futures::stream::FuturesUnordered;
use futures::StreamExt;
use crate::llm::types::{
    AssistantMessage, AssistantMessageEvent, Content, StopReason, ToolCall, ToolResultMessage,
};
use crate::llm::validate_tool_arguments;

use super::error::AgentError;
use super::events::{AgentEmitter, AgentEvent};
use super::hooks::AgentLoopConfig;
use super::message::AgentMessage;
use super::stream::{open_stream, AsyncStreamFn};
use super::tool::AgentTool;
use super::types::{
    tool_result_message, AfterToolCallContext, AgentContext, AgentToolResult,
    BeforeToolCallContext, ToolExecutionMode,
};

/// Why a run ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LoopOutcome {
    Completed,
    Aborted,
    Failed,
}

impl LoopOutcome {
    fn from_stop(stop: &StopReason) -> Self {
        match stop {
            StopReason::Aborted => LoopOutcome::Aborted,
            StopReason::Error => LoopOutcome::Failed,
            _ => LoopOutcome::Completed,
        }
    }
}

/// Runs the agent loop starting from new prompts.
///
/// Appends `prompts` to `context.messages`, emits `AgentStart`, `TurnStart` and a
/// `MessageStart`/`MessageEnd` pair per prompt, then drives the turn loop until it settles.
pub async fn run_agent_loop(
    prompts: Vec<AgentMessage>,
    context: AgentContext,
    config: AgentLoopConfig,
    emit: Arc<dyn AgentEmitter>,
    stream_fn: AsyncStreamFn,
) -> Result<LoopOutcome, AgentError> {
    let mut new_messages: Vec<AgentMessage> = prompts.clone();
    let mut current_context = context;
    current_context.messages.extend(prompts);

    emit_event(&emit, AgentEvent::AgentStart).await;
    emit_event(&emit, AgentEvent::TurnStart).await;
    for prompt in &new_messages {
        emit_event(
            &emit,
            AgentEvent::MessageStart {
                message: prompt.clone(),
            },
        )
        .await;
        emit_event(
            &emit,
            AgentEvent::MessageEnd {
                message: prompt.clone(),
            },
        )
        .await;
    }

    run_loop(
        &mut current_context,
        &mut new_messages,
        &config,
        &emit,
        &stream_fn,
    )
    .await
}

async fn run_loop(
    current_context: &mut AgentContext,
    new_messages: &mut Vec<AgentMessage>,
    config: &AgentLoopConfig,
    emit: &Arc<dyn AgentEmitter>,
    stream_fn: &AsyncStreamFn,
) -> Result<LoopOutcome, AgentError> {
    let mut first_turn = true;
    let mut pending_messages = drain_steering(config).await;
    let mut has_more_tool_calls = true;
    while has_more_tool_calls || !pending_messages.is_empty() {
        if !first_turn {
            emit_event(emit, AgentEvent::TurnStart).await;
        } else {
            first_turn = false;
        }

        if !pending_messages.is_empty() {
            for message in pending_messages.drain(..) {
                emit_event(
                    emit,
                    AgentEvent::MessageStart {
                        message: message.clone(),
                    },
                )
                .await;
                emit_event(
                    emit,
                    AgentEvent::MessageEnd {
                        message: message.clone(),
                    },
                )
                .await;
                current_context.messages.push(message.clone());
                new_messages.push(message);
            }
        }

        let message = stream_assistant_response(current_context, config, emit, stream_fn).await?;
        new_messages.push(AgentMessage::Assistant(Box::new(message.clone())));

        if matches!(message.stop_reason, StopReason::Error | StopReason::Aborted) {
            emit_event(
                emit,
                AgentEvent::TurnEnd {
                    message: AgentMessage::Assistant(Box::new(message.clone())),
                    tool_results: Vec::new(),
                },
            )
            .await;
            emit_event(
                emit,
                AgentEvent::AgentEnd {
                    messages: new_messages.clone(),
                },
            )
            .await;
            return Ok(LoopOutcome::from_stop(&message.stop_reason));
        }

        let tool_calls: Vec<ToolCall> = message
            .content
            .iter()
            .filter_map(|block| match block {
                Content::ToolCall(call) => Some(call.clone()),
                _ => None,
            })
            .collect();

        let mut tool_results: Vec<ToolResultMessage> = Vec::new();
        has_more_tool_calls = false;
        if !tool_calls.is_empty() {
            let batch = if matches!(message.stop_reason, StopReason::Length) {
                fail_tool_calls_from_truncated_message(&tool_calls, emit).await?
            } else {
                execute_tool_calls(current_context, &message, &tool_calls, config, emit).await?
            };
            tool_results.extend(batch.messages);
            has_more_tool_calls = !batch.terminate;
            for result in &tool_results {
                let message = AgentMessage::ToolResult(Box::new(result.clone()));
                current_context.messages.push(message.clone());
                new_messages.push(message);
            }
        }

        emit_event(
            emit,
            AgentEvent::TurnEnd {
                message: AgentMessage::Assistant(Box::new(message.clone())),
                tool_results: tool_results.clone(),
            },
        )
        .await;

        // Retain steering queued during the tool batch even on abort. A cancelled tool
        // continuation ends with a new terminal assistant message while leaving the
        // tool-call assistant and its settled results untouched.
        pending_messages = drain_steering(config).await;
        if config.signal.is_cancelled() && !tool_calls.is_empty() {
            emit_event(emit, AgentEvent::TurnStart).await;
            let aborted = AgentMessage::Assistant(Box::new(AssistantMessage::terminal(
                message.api.clone(),
                message.provider.clone(),
                message.model.clone(),
                StopReason::Aborted,
                "Operation aborted",
                crate::util::now_ms(),
            )));
            for queued in pending_messages
                .drain(..)
                .chain(std::iter::once(aborted.clone()))
            {
                emit_event(
                    emit,
                    AgentEvent::MessageStart {
                        message: queued.clone(),
                    },
                )
                .await;
                current_context.messages.push(queued.clone());
                new_messages.push(queued.clone());
                emit_event(emit, AgentEvent::MessageEnd { message: queued }).await;
            }
            emit_event(
                emit,
                AgentEvent::TurnEnd {
                    message: aborted,
                    tool_results: Vec::new(),
                },
            )
            .await;
            emit_event(
                emit,
                AgentEvent::AgentEnd {
                    messages: new_messages.clone(),
                },
            )
            .await;
            return Ok(LoopOutcome::Aborted);
        }
    }

    emit_event(
        emit,
        AgentEvent::AgentEnd {
            messages: new_messages.clone(),
        },
    )
    .await;
    Ok(LoopOutcome::Completed)
}

async fn stream_assistant_response(
    context: &mut AgentContext,
    config: &AgentLoopConfig,
    emit: &Arc<dyn AgentEmitter>,
    stream_fn: &AsyncStreamFn,
) -> Result<AssistantMessage, AgentError> {
    let llm_messages = (config.convert_to_llm)(context.messages.clone()).await;
    let llm_context = crate::llm::types::Context {
        system_prompt: if context.system_prompt.is_empty() {
            None
        } else {
            Some(context.system_prompt.clone())
        },
        messages: llm_messages,
        tools: context
            .tools
            .iter()
            .map(|tool| tool.schema().clone())
            .collect(),
    };
    let options = config.to_stream_options(config.api_key.clone());
    let mut response = open_stream(stream_fn, &config.model, &llm_context, &options).await;

    let mut added_partial = false;
    loop {
        let Some(event) = response.next().await else {
            break;
        };
        match &event {
            AssistantMessageEvent::Start { partial } => {
                let message = AgentMessage::Assistant(Box::new((**partial).clone()));
                context.messages.push(message.clone());
                added_partial = true;
                emit_event(emit, AgentEvent::MessageStart { message }).await;
            }
            AssistantMessageEvent::TextStart { partial, .. }
            | AssistantMessageEvent::TextDelta { partial, .. }
            | AssistantMessageEvent::TextEnd { partial, .. }
            | AssistantMessageEvent::ThinkingStart { partial, .. }
            | AssistantMessageEvent::ThinkingDelta { partial, .. }
            | AssistantMessageEvent::ThinkingEnd { partial, .. }
            | AssistantMessageEvent::ToolCallStart { partial, .. }
            | AssistantMessageEvent::ToolCallDelta { partial, .. }
            | AssistantMessageEvent::ToolCallEnd { partial, .. } => {
                if added_partial {
                    emit_event(
                        emit,
                        AgentEvent::MessageUpdate {
                            message: Arc::clone(partial),
                        },
                    )
                    .await;
                }
            }
            AssistantMessageEvent::Done { .. } | AssistantMessageEvent::Error { .. } => {
                let final_message = terminal_message(response).await?;
                finish_assistant_message(context, emit, &final_message, added_partial).await;
                return Ok(final_message);
            }
        }
    }

    // The stream closed without a terminal event: finalize from the published result.
    let final_message = terminal_message(response).await?;
    finish_assistant_message(context, emit, &final_message, added_partial).await;
    Ok(final_message)
}

async fn terminal_message(
    response: crate::llm::AssistantMessageEventStream,
) -> Result<AssistantMessage, AgentError> {
    response.result().await.map_err(|_| {
        AgentError::Provider("assistant-message event stream ended without a terminal event".into())
    })
}

async fn finish_assistant_message(
    context: &mut AgentContext,
    emit: &Arc<dyn AgentEmitter>,
    final_message: &AssistantMessage,
    added_partial: bool,
) {
    let message = AgentMessage::Assistant(Box::new(final_message.clone()));
    if added_partial {
        if let Some(last) = context.messages.last_mut() {
            *last = message;
        }
    } else {
        context.messages.push(message.clone());
        emit_event(emit, AgentEvent::MessageStart { message }).await;
    }
    emit_event(
        emit,
        AgentEvent::MessageEnd {
            message: AgentMessage::Assistant(Box::new(final_message.clone())),
        },
    )
    .await;
}

/// A batch of executed tool calls: per-call result messages in source order and the
/// early-termination hint.
struct ExecutedToolBatch {
    messages: Vec<ToolResultMessage>,
    terminate: bool,
}

/// A finalized tool call: the raw call, the merged result and the error flag.
pub(crate) struct FinalizedToolCall {
    pub(crate) tool_call: ToolCall,
    pub(crate) result: AgentToolResult,
    pub(crate) is_error: bool,
}

/// Rejects a batch containing duplicate tool-call ids before any invocation starts.
async fn reject_ambiguous_tool_batch(
    tool_calls: &[ToolCall],
    emit: &Arc<dyn AgentEmitter>,
) -> Option<ExecutedToolBatch> {
    let mut ids = BTreeSet::new();
    if tool_calls.iter().all(|call| ids.insert(call.id.as_str())) {
        return None;
    }
    let mut messages = Vec::with_capacity(tool_calls.len());
    for call in tool_calls {
        let finalized = FinalizedToolCall {
            tool_call: call.clone(),
            result: AgentToolResult::error_text(
                "Tool batch was rejected: provider returned duplicate tool call IDs",
            ),
            is_error: true,
        };
        emit_tool_execution_end(emit, &finalized).await;
        let result = tool_result_message(call, &finalized.result, true);
        emit_tool_result_message(emit, &result).await;
        messages.push(result);
    }
    Some(ExecutedToolBatch {
        messages,
        terminate: false,
    })
}

/// Fails every tool call of a message truncated by the output token limit without executing any.
async fn fail_tool_calls_from_truncated_message(
    tool_calls: &[ToolCall],
    emit: &Arc<dyn AgentEmitter>,
) -> Result<ExecutedToolBatch, AgentError> {
    if let Some(rejected) = reject_ambiguous_tool_batch(tool_calls, emit).await {
        return Ok(rejected);
    }
    let mut messages = Vec::with_capacity(tool_calls.len());
    for tool_call in tool_calls {
        emit_event(
            emit,
            AgentEvent::ToolExecutionStart {
                tool_call_id: tool_call.id.clone(),
                tool_name: tool_call.name.clone(),
                args: tool_call.arguments.clone(),
            },
        )
        .await;
        let reason = format!(
            "Tool call {:?} was not executed: the response hit the output token limit, so its arguments may be truncated. Re-issue the tool call with complete arguments.",
            tool_call.name
        );
        let result = AgentToolResult::error_text(&reason);
        emit_event(
            emit,
            AgentEvent::ToolExecutionEnd {
                tool_call_id: tool_call.id.clone(),
                tool_name: tool_call.name.clone(),
                result: result.clone(),
                is_error: true,
            },
        )
        .await;
        let message = tool_result_message(tool_call, &result, true);
        emit_tool_result_message(emit, &message).await;
        messages.push(message);
    }
    Ok(ExecutedToolBatch {
        messages,
        terminate: false,
    })
}

async fn execute_tool_calls(
    current_context: &AgentContext,
    assistant_message: &AssistantMessage,
    tool_calls: &[ToolCall],
    config: &AgentLoopConfig,
    emit: &Arc<dyn AgentEmitter>,
) -> Result<ExecutedToolBatch, AgentError> {
    if let Some(rejected) = reject_ambiguous_tool_batch(tool_calls, emit).await {
        return Ok(rejected);
    }
    let has_sequential = tool_calls.iter().any(|tool_call| {
        current_context
            .tools
            .iter()
            .find(|tool| tool.schema().name == tool_call.name)
            .is_some_and(|tool| tool.execution_mode() == ToolExecutionMode::Sequential)
    });
    if config.tool_execution == ToolExecutionMode::Sequential || has_sequential {
        execute_tool_calls_sequential(current_context, assistant_message, tool_calls, config, emit)
            .await
    } else {
        execute_tool_calls_parallel(current_context, assistant_message, tool_calls, config, emit)
            .await
    }
}

async fn execute_tool_calls_sequential(
    current_context: &AgentContext,
    assistant_message: &AssistantMessage,
    tool_calls: &[ToolCall],
    config: &AgentLoopConfig,
    emit: &Arc<dyn AgentEmitter>,
) -> Result<ExecutedToolBatch, AgentError> {
    let execution_context = (
        Arc::new(current_context.clone()),
        Arc::new(assistant_message.clone()),
    );
    let mut finalized_calls: Vec<FinalizedToolCall> = Vec::new();
    let mut messages: Vec<ToolResultMessage> = Vec::new();

    for tool_call in tool_calls {
        if let Some(reason) = invalid_tool_call_reason(tool_call) {
            let finalized = finalize_tool_call(
                &execution_context.0,
                &execution_context.1,
                tool_call,
                &tool_call.arguments,
                AgentToolResult::error_text(&reason),
                true,
                config,
            )
            .await;
            emit_tool_execution_end(emit, &finalized).await;
            let result = tool_result_message(tool_call, &finalized.result, true);
            emit_tool_result_message(emit, &result).await;
            messages.push(result);
            finalized_calls.push(finalized);
            continue;
        }
        emit_event(
            emit,
            AgentEvent::ToolExecutionStart {
                tool_call_id: tool_call.id.clone(),
                tool_name: tool_call.name.clone(),
                args: tool_call.arguments.clone(),
            },
        )
        .await;

        let finalized = run_one_tool_call(
            &execution_context.0,
            &execution_context.1,
            tool_call,
            config,
            emit,
        )
        .await;
        emit_tool_execution_end(emit, &finalized).await;
        let result =
            tool_result_message(&finalized.tool_call, &finalized.result, finalized.is_error);
        emit_tool_result_message(emit, &result).await;
        finalized_calls.push(finalized);
        messages.push(result);

        if config.signal.is_cancelled() {
            break;
        }
    }

    Ok(ExecutedToolBatch {
        messages,
        terminate: should_terminate_tool_batch(&finalized_calls),
    })
}

type RunningToolCalls = FuturesUnordered<BoxFuture<'static, (usize, FinalizedToolCall)>>;

/// Drives owned execute futures even while preparation or event delivery waits. Completed calls
/// queue up for ordered event delivery; no tool task detaches.
async fn drive_tool_calls_while<F: std::future::Future>(
    future: F,
    running: &mut RunningToolCalls,
    completed: &mut VecDeque<(usize, FinalizedToolCall)>,
) -> F::Output {
    tokio::pin!(future);
    loop {
        tokio::select! {
            output = &mut future => return output,
            Some(result) = running.next(), if !running.is_empty() => {
                completed.push_back(result);
            }
        }
    }
}

async fn execute_tool_calls_parallel(
    current_context: &AgentContext,
    assistant_message: &AssistantMessage,
    tool_calls: &[ToolCall],
    config: &AgentLoopConfig,
    emit: &Arc<dyn AgentEmitter>,
) -> Result<ExecutedToolBatch, AgentError> {
    let mut running: RunningToolCalls = FuturesUnordered::new();
    let mut completed: VecDeque<(usize, FinalizedToolCall)> = VecDeque::new();
    let mut finalized_by_index: Vec<Option<FinalizedToolCall>> =
        Vec::with_capacity(tool_calls.len());
    let execution_context = (
        Arc::new(current_context.clone()),
        Arc::new(assistant_message.clone()),
    );

    for tool_call in tool_calls {
        let index = finalized_by_index.len();
        finalized_by_index.push(None);
        let preparation = async {
            if let Some(reason) = invalid_tool_call_reason(tool_call) {
                return Prepared::Immediate {
                    result: AgentToolResult::error_text(&reason),
                    is_error: true,
                    run_result_hooks: true,
                };
            }
            emit_event(
                emit,
                AgentEvent::ToolExecutionStart {
                    tool_call_id: tool_call.id.clone(),
                    tool_name: tool_call.name.clone(),
                    args: tool_call.arguments.clone(),
                },
            )
            .await;
            prepare_tool_call(current_context, assistant_message, tool_call, config).await
        };
        match drive_tool_calls_while(preparation, &mut running, &mut completed).await {
            Prepared::Immediate {
                result,
                is_error,
                run_result_hooks,
            } => {
                let finalized = if run_result_hooks {
                    finalize_tool_call(
                        current_context,
                        assistant_message,
                        tool_call,
                        &tool_call.arguments,
                        result,
                        is_error,
                        config,
                    )
                    .await
                } else {
                    FinalizedToolCall {
                        tool_call: tool_call.clone(),
                        result,
                        is_error,
                    }
                };
                drive_tool_calls_while(
                    emit_tool_execution_end(emit, &finalized),
                    &mut running,
                    &mut completed,
                )
                .await;
                finalized_by_index[index] = Some(finalized);
            }
            Prepared::Ready { tool, args } => {
                let tc = tool_call.clone();
                let panic_call = tc.clone();
                let (ctx, message) = (
                    Arc::clone(&execution_context.0),
                    Arc::clone(&execution_context.1),
                );
                let cfg = config.clone();
                let emitter = Arc::clone(emit);
                let execute = std::panic::AssertUnwindSafe(async move {
                    let executed =
                        execute_prepared_tool_call(&tc, &tool, &args, &cfg, &emitter).await;
                    finalize_executed_tool_call(&ctx, &message, &tc, &args, executed, &cfg).await
                })
                .catch_unwind();
                running.push(Box::pin(async move {
                    let finalized = execute.await.unwrap_or_else(|_| FinalizedToolCall {
                        tool_call: panic_call,
                        result: AgentToolResult::error_text("tool task panicked"),
                        is_error: true,
                    });
                    (index, finalized)
                }));
            }
        }
        if config.signal.is_cancelled() {
            break;
        }
    }

    // Completion events retain completion order, including peers that finished during
    // preparation or while a backpressured event was being delivered.
    loop {
        let next = match completed.pop_front() {
            Some(next) => Some(next),
            None => running.next().await,
        };
        let Some((index, finalized)) = next else {
            break;
        };
        drive_tool_calls_while(
            emit_tool_execution_end(emit, &finalized),
            &mut running,
            &mut completed,
        )
        .await;
        finalized_by_index[index] = Some(finalized);
    }

    // Tool-result messages still settle in assistant source order.
    let mut messages = Vec::new();
    let mut finalized_calls = Vec::new();
    for finalized in finalized_by_index.into_iter().flatten() {
        let result =
            tool_result_message(&finalized.tool_call, &finalized.result, finalized.is_error);
        emit_tool_result_message(emit, &result).await;
        messages.push(result);
        finalized_calls.push(finalized);
    }
    Ok(ExecutedToolBatch {
        messages,
        terminate: should_terminate_tool_batch(&finalized_calls),
    })
}

async fn run_one_tool_call(
    current_context: &AgentContext,
    assistant_message: &AssistantMessage,
    tool_call: &ToolCall,
    config: &AgentLoopConfig,
    emit: &Arc<dyn AgentEmitter>,
) -> FinalizedToolCall {
    match prepare_tool_call(current_context, assistant_message, tool_call, config).await {
        Prepared::Immediate {
            result,
            is_error,
            run_result_hooks,
        } => {
            if run_result_hooks {
                finalize_tool_call(
                    current_context,
                    assistant_message,
                    tool_call,
                    &tool_call.arguments,
                    result,
                    is_error,
                    config,
                )
                .await
            } else {
                FinalizedToolCall {
                    tool_call: tool_call.clone(),
                    result,
                    is_error,
                }
            }
        }
        Prepared::Ready { tool, args } => {
            let executed = std::panic::AssertUnwindSafe(execute_prepared_tool_call(
                tool_call, &tool, &args, config, emit,
            ))
            .catch_unwind()
            .await
            .unwrap_or_else(|_| ExecutedToolCallOutcome {
                result: AgentToolResult::error_text("tool task panicked"),
                is_error: true,
            });
            finalize_executed_tool_call(
                current_context,
                assistant_message,
                tool_call,
                &args,
                executed,
                config,
            )
            .await
        }
    }
}

/// Outcome of [`prepare_tool_call`].
enum Prepared {
    /// Resolved without executing (invalid, not found, blocked, aborted or invalid arguments).
    Immediate {
        result: AgentToolResult,
        is_error: bool,
        /// Errors produced by this run run the result hooks; a `before_tool_call` veto does not.
        run_result_hooks: bool,
    },
    /// Validated and ready to execute.
    Ready {
        tool: Arc<dyn AgentTool>,
        args: serde_json::Value,
    },
}

/// Finds the tool, prepares and validates arguments and runs the `before_tool_call` hook.
async fn prepare_tool_call(
    current_context: &AgentContext,
    assistant_message: &AssistantMessage,
    tool_call: &ToolCall,
    config: &AgentLoopConfig,
) -> Prepared {
    if let Some(reason) = invalid_tool_call_reason(tool_call) {
        return Prepared::Immediate {
            result: AgentToolResult::error_text(&reason),
            is_error: true,
            run_result_hooks: true,
        };
    }

    let Some(tool) = current_context
        .tools
        .iter()
        .find(|tool| tool.schema().name == tool_call.name)
        .cloned()
    else {
        return Prepared::Immediate {
            result: AgentToolResult::error_text(format!("Tool {} not found", tool_call.name)),
            is_error: true,
            run_result_hooks: true,
        };
    };

    let prepared_args = match tool.prepare_arguments(tool_call.arguments.clone()) {
        Ok(args) => args,
        Err(error) => {
            return Prepared::Immediate {
                result: AgentToolResult::error_text(error.to_string()),
                is_error: true,
                run_result_hooks: true,
            };
        }
    };
    let mut prepared_call = tool_call.clone();
    prepared_call.arguments = prepared_args;

    let mut validated_args = match validate_tool_arguments(tool.schema(), &prepared_call) {
        Ok(args) => args,
        Err(error) => {
            return Prepared::Immediate {
                result: AgentToolResult::error_text(error.to_string()),
                is_error: true,
                run_result_hooks: true,
            };
        }
    };

    if let Some(before) = &config.before_tool_call {
        let context = BeforeToolCallContext {
            assistant_message,
            tool_call: &prepared_call,
            args: &validated_args,
            context: current_context,
        };
        let before_result = before(context, config.signal.clone()).await;
        if config.signal.is_cancelled() {
            return Prepared::Immediate {
                result: AgentToolResult::error_text("Operation aborted"),
                is_error: true,
                run_result_hooks: true,
            };
        }
        if let Some(before_result) = before_result {
            if let Some(replacement) = before_result.args {
                validated_args = replacement;
            }
            if before_result.block {
                let mut result = AgentToolResult::error_text(
                    before_result
                        .reason
                        .unwrap_or_else(|| "Tool execution was blocked".to_string()),
                );
                if before_result.terminate {
                    result.terminate = true;
                }
                return Prepared::Immediate {
                    result,
                    is_error: true,
                    run_result_hooks: false,
                };
            }
        }
    }

    if config.signal.is_cancelled() {
        return Prepared::Immediate {
            result: AgentToolResult::error_text("Operation aborted"),
            is_error: true,
            run_result_hooks: true,
        };
    }

    Prepared::Ready {
        tool,
        args: validated_args,
    }
}

/// Rejects provider tool-call records that cannot be correlated or dispatched.
fn invalid_tool_call_reason(tool_call: &ToolCall) -> Option<String> {
    if tool_call.id.trim().is_empty() {
        return Some(format!(
            "Tool call for {:?} was rejected: provider returned an empty tool-call id",
            tool_call.name
        ));
    }
    if tool_call.name.trim().is_empty() {
        return Some("Tool call was rejected: provider returned an empty tool name".into());
    }
    None
}

/// Closes the update gate even if `execute` unwinds or its owner is dropped.
struct ToolUpdateGuard(Arc<AtomicBool>);

impl Drop for ToolUpdateGuard {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

struct ExecutedToolCallOutcome {
    result: AgentToolResult,
    is_error: bool,
}

/// Runs the tool with late-update suppression and structured-error mapping.
async fn execute_prepared_tool_call(
    tool_call: &ToolCall,
    tool: &Arc<dyn AgentTool>,
    args: &serde_json::Value,
    config: &AgentLoopConfig,
    emit: &Arc<dyn AgentEmitter>,
) -> ExecutedToolCallOutcome {
    let child_token = config.signal.child_token();
    let accepting_updates = Arc::new(AtomicBool::new(true));
    let _update_guard = ToolUpdateGuard(Arc::clone(&accepting_updates));
    let tool_call_id = tool_call.id.clone();
    let tool_name = tool_call.name.clone();
    let args_clone = args.clone();
    let emit_clone = Arc::clone(emit);

    let on_update: Arc<dyn Fn(super::types::ToolResultPartial) + Send + Sync> = {
        let gate = Arc::clone(&accepting_updates);
        let update_signal = child_token.clone();
        Arc::new(move |partial: super::types::ToolResultPartial| {
            if !gate.load(Ordering::SeqCst) || update_signal.is_cancelled() {
                return;
            }
            emit_clone.try_emit(AgentEvent::ToolExecutionUpdate {
                tool_call_id: tool_call_id.clone(),
                tool_name: tool_name.clone(),
                args: args_clone.clone(),
                partial_result: Arc::new(partial),
            });
        })
    };

    let executed = std::panic::AssertUnwindSafe(tool.execute(
        &tool_call.id,
        args.clone(),
        child_token,
        on_update,
    ))
    .catch_unwind()
    .await;
    accepting_updates.store(false, Ordering::SeqCst);
    match executed {
        Ok(Ok(result)) => ExecutedToolCallOutcome {
            result,
            is_error: false,
        },
        Ok(Err(AgentError::StructuredTool(result))) => ExecutedToolCallOutcome {
            result: *result,
            is_error: true,
        },
        Ok(Err(error)) => ExecutedToolCallOutcome {
            result: AgentToolResult::error_text(error.to_string()),
            is_error: true,
        },
        Err(_) => ExecutedToolCallOutcome {
            result: AgentToolResult::error_text("tool task panicked"),
            is_error: true,
        },
    }
}

async fn finalize_executed_tool_call(
    current_context: &AgentContext,
    assistant_message: &AssistantMessage,
    tool_call: &ToolCall,
    args: &serde_json::Value,
    executed: ExecutedToolCallOutcome,
    config: &AgentLoopConfig,
) -> FinalizedToolCall {
    finalize_tool_call(
        current_context,
        assistant_message,
        tool_call,
        args,
        executed.result,
        executed.is_error,
        config,
    )
    .await
}

/// Applies `after_tool_call` overrides field by field.
async fn finalize_tool_call(
    current_context: &AgentContext,
    assistant_message: &AssistantMessage,
    tool_call: &ToolCall,
    args: &serde_json::Value,
    mut result: AgentToolResult,
    mut is_error: bool,
    config: &AgentLoopConfig,
) -> FinalizedToolCall {
    if let Some(after) = &config.after_tool_call {
        let context = AfterToolCallContext {
            assistant_message,
            tool_call,
            args,
            result: &result,
            is_error,
            context: current_context,
        };
        if let Some(after_result) = after(context, config.signal.clone()).await {
            if let Some(content) = after_result.content {
                result.content = content;
            }
            if let Some(details) = after_result.details {
                result.details = details;
            }
            if let Some(usage) = after_result.usage {
                result.usage = Some(usage);
            }
            if let Some(terminate) = after_result.terminate {
                result.terminate = terminate;
            }
            if let Some(flag) = after_result.is_error {
                is_error = flag;
            }
        }
    }
    FinalizedToolCall {
        tool_call: tool_call.clone(),
        result,
        is_error,
    }
}

/// Early-terminate iff the batch is non-empty and every result sets `terminate`.
fn should_terminate_tool_batch(finalized_calls: &[FinalizedToolCall]) -> bool {
    !finalized_calls.is_empty() && finalized_calls.iter().all(|call| call.result.terminate)
}

async fn emit_tool_execution_end(emit: &Arc<dyn AgentEmitter>, finalized: &FinalizedToolCall) {
    emit_event(
        emit,
        AgentEvent::ToolExecutionEnd {
            tool_call_id: finalized.tool_call.id.clone(),
            tool_name: finalized.tool_call.name.clone(),
            result: finalized.result.clone(),
            is_error: finalized.is_error,
        },
    )
    .await;
}

/// Emits a tool-result message. Tool-result messages fire after every `ToolExecutionEnd`, in
/// assistant source order.
async fn emit_tool_result_message(emit: &Arc<dyn AgentEmitter>, result: &ToolResultMessage) {
    let message = AgentMessage::ToolResult(Box::new(result.clone()));
    emit_event(
        emit,
        AgentEvent::MessageStart {
            message: message.clone(),
        },
    )
    .await;
    emit_event(emit, AgentEvent::MessageEnd { message }).await;
}

async fn drain_steering(config: &AgentLoopConfig) -> Vec<AgentMessage> {
    match &config.get_steering_messages {
        Some(hook) => hook().await,
        None => Vec::new(),
    }
}

async fn emit_event(emit: &Arc<dyn AgentEmitter>, event: AgentEvent) {
    emit.emit(event).await;
}
