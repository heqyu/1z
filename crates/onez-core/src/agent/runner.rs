//! Drive the turn loop, including provider streaming, retries, titles and follow-ups.

use super::tools::build_tools;
use super::{
    assemble_system_prompt_with, build_session_context_for, checkpoint_prompt_section,
    estimate_static_overhead_tokens_with, Notify, PromptOptions, Resolver, RunBinding, RunHandle,
    RunRequest, UiEvent,
};
use crate::mode::ModeState;
use crate::paths::AppPaths;
use crate::prompt::{checkpoint_section, goal_section, CheckpointSection};
use rpi_agent::message::AgentMessage;
use rpi_agent::AgentBuilder;
use rpi_ai::types::{StopReason, UserMessage};
use std::sync::Arc;

/// Prompt sent automatically when a model stream stalls (SSE idle timeout) so the agent resumes
/// the unfinished task as if the user had asked it to continue.
pub const STREAM_STALL_CONTINUE_PROMPT: &str = "继续完成未完成的任务";
/// Maximum consecutive auto-continues after a stalled or interrupted stream before the run fails.
pub(super) const STREAM_STALL_MAX_RETRIES: u32 = 2;
/// Maximum automatic provider retries for transient HTTP transport failures (dropped connect/TLS)
/// and retryable status codes (408/409/429/5xx).
pub(super) const PROVIDER_MAX_RETRIES: u32 = 3;
/// Upper bound on server-requested `Retry-After` delays so interactive runs stay responsive.
pub(super) const PROVIDER_MAX_RETRY_DELAY: std::time::Duration =
    std::time::Duration::from_secs(15);

/// True when a turn failed because the model stopped sending response bytes until the SSE idle
/// watchdog fired (synthesized HTTP 408 `stream idle timeout`) or the SSE response body was
/// interrupted mid-stream (`interrupted sse body`), so auto-continue recovery can resume.
pub(super) fn is_stream_stall_error(error: &str) -> bool {
    error.to_ascii_lowercase().contains("stream idle timeout")
        || rpi_ai::AiError::sse_body_retryability(error) == Some(true)
}

fn publish_mode_state(
    notify: &Notify,
    session_id: &str,
    published: &mut ModeState,
    current: &ModeState,
) {
    if published != current {
        *published = current.clone();
        notify(UiEvent::ModeStateChanged {
            session_id: session_id.to_string(),
            state: current.clone(),
        });
    }
}

/// Starts the background title request for a brand-new session. The visible history must not
/// contain any user turn yet and the persisted title must still be the untitled placeholder.
/// The `faux` provider is the deterministic scripted test double, whose response queue is
/// consumed in order by the main turn; auto titles are skipped for it so scripts stay
/// predictable.
#[allow(clippy::too_many_arguments)]
fn spawn_auto_title(
    paths: &AppPaths,
    notify: &Notify,
    session_id: &str,
    binding: &RunBinding,
    visible_history: &[AgentMessage],
    text: &str,
    request_id: &str,
) {
    if binding.provider.id() == "faux" {
        return;
    }
    if visible_history
        .iter()
        .any(|message| matches!(message, AgentMessage::User(_)))
    {
        return;
    }
    if !crate::title::session_is_untitled(paths, session_id) {
        return;
    }
    let prompt = crate::skills::display_user_text(text);
    let prompt = prompt.trim();
    if prompt.is_empty() {
        return;
    }
    let fallback = crate::util::title_from_prompt(prompt);
    let prompt = crate::util::truncate_chars(prompt, 4_000);
    let binding = binding.clone();
    let notify = notify.clone();
    let paths = paths.clone();
    let session_id = session_id.to_string();
    let request_id = request_id.to_string();
    tokio::spawn(async move {
        let template = crate::title::load_rename_prompt_template(&paths);
        match crate::title::generate_title(&binding, &template, &prompt, &session_id, &request_id)
            .await
        {
            Ok(title) => notify(UiEvent::SessionTitleUpdated {
                session_id,
                title,
                fallback,
            }),
            Err(err) => eprintln!("auto title failed for {session_id}: {err}"),
        }
    });
}

pub(super) async fn run_loop(
    paths: AppPaths,
    notify: Notify,
    handle: Arc<RunHandle>,
    request: RunRequest,
    resolver: Resolver,
    questions: Arc<crate::ask_user::AskUserBroker>,
) -> UiEvent {
    let RunRequest {
        session_id,
        workspace,
        mut history,
        text: raw_text,
        mut images,
        config: initial_config,
        model_config: _,
        mcp_overrides: _,
        disabled_skills: _,
        mode,
        mut mode_state,
    } = request;
    let mut text = raw_text;

    let mut published_mode_state = mode_state.clone();
    if mode.takes_checkpoint() {
        // Snapshot the workspace before the run touches anything, so the whole run can be
        // reviewed against it and rolled back to it.
        let snapshot = {
            let paths = paths.clone();
            let workspace = workspace.clone();
            let session_id = session_id.clone();
            tokio::task::spawn_blocking(move || {
                crate::checkpoint::create(&paths, &workspace, &session_id)
            })
            .await
        };
        mode_state.checkpoint = match snapshot {
            Ok(Ok(checkpoint)) => Some(checkpoint.commit),
            Ok(Err(err)) => {
                eprintln!("checkpoint failed for {session_id}: {err}");
                None
            }
            Err(err) => {
                eprintln!("checkpoint task failed for {session_id}: {err}");
                None
            }
        };
        publish_mode_state(&notify, &session_id, &mut published_mode_state, &mode_state);
    }

    // The session context is fixed when the session starts: built once and persisted as the
    // transcript's leading `sessionContext` message, so later turns reuse it verbatim and only
    // the static system prompt is resent.
    if history.is_empty() && mode.uses_prompt() {
        let body = build_session_context_for(&paths, &workspace, &session_id, mode, true);
        history.push(crate::compact::session_context_message(
            &body,
            crate::util::now_ms(),
        ));
    }

    let mut last_aborted = false;
    let mut last_error: Option<String> = None;
    let mut stream_stall_retries: u32 = 0;
    // Set only when a steering message arrived right after `agent_loop` drained steering and
    // before the runner cleared the active `Agent` slot; preserves the exact `AgentMessage`
    // already broadcast in `UiEvent::Steered`.
    let mut steered_prompt: Option<AgentMessage> = None;
    // Goal injected into the most recent turn; used to avoid clearing a goal that was set
    // after that turn started.
    let mut applied_goal: Option<String> = None;

    'turns: loop {
        let turn_request_id = crate::request_trace::new_request_id();
        {
            let mut state = match handle.state.lock() {
                Ok(state) => state,
                Err(_) => break,
            };
            // Stop may arrive before the first turn, e.g. while a checkpoint is being made.
            if state.is_aborted() {
                last_aborted = true;
                state.finish();
                break;
            }
        }

        // Resolve model and thinking level fresh for every turn so switching them in the UI
        // takes effect from the next turn onward without disturbing the current one.
        let turn_config = {
            let base = handle
                .config
                .lock()
                .map(|config| config.clone())
                .unwrap_or_else(|_| initial_config.clone());
            let session_config = handle
                .model_config
                .lock()
                .map(|config| config.clone())
                .unwrap_or_default();
            let mut effective = base;
            effective.apply_session_model_config(&session_config);
            effective
        };
        let binding = match resolver(&turn_config) {
            Ok(binding) => binding,
            Err(error) => {
                if let Ok(mut state) = handle.state.lock() {
                    state.finish();
                }
                return UiEvent::RunFailed { session_id, error };
            }
        };
        let resolved = &binding;

        // Build fresh context every turn so skill/memory edits and MCP settings apply immediately.
        let model_label = resolved.model.id.clone();
        let mcp_overrides = handle
            .mcp_overrides
            .lock()
            .map(|guard| guard.clone())
            .unwrap_or_default();
        let mcp_config = crate::mcp::load_codebuddy_config(&paths);
        let active_mcp_servers = if mode.uses_mcp() {
            mcp_config.active_servers(&mcp_overrides)
        } else {
            Vec::new()
        };
        let goal = handle.goal.lock().ok().and_then(|slot| slot.clone());
        applied_goal = goal.clone();
        let disabled_skills = handle
            .disabled_skills
            .lock()
            .map(|guard| guard.clone())
            .unwrap_or_default();
        let role = crate::mode::resolve_role(&turn_config.role, &workspace);
        let prompt_options = PromptOptions {
            mode,
            role: role.as_deref(),
            checkpoint: checkpoint_prompt_section(
                &paths,
                &workspace,
                mode,
                mode_state.checkpoint.as_deref(),
                CheckpointSection::Unavailable,
            ),
            mcp_servers: &active_mcp_servers,
            goal: goal.as_deref(),
            disabled_skills: &disabled_skills,
            session_id: &session_id,
        };
        let system_prompt =
            assemble_system_prompt_with(&paths, &workspace, &model_label, &prompt_options);
        // Per-run checkpoint commands and session goal travel with the user turn so the static
        // system prompt stays identical between runs.
        let turn_checkpoint = checkpoint_section(&prompt_options.checkpoint);
        let turn_goal = goal_section(prompt_options.goal);
        let model_key = format!("{}/{}", resolved.model.provider, resolved.model.id);
        let budget = turn_config.context_window_budget(&model_key, resolved.model.context_window);
        let subagent_runtime = mode.uses_subagent().then(|| crate::subagent::SubagentRuntime {
            paths: paths.clone(),
            workspace: workspace.clone(),
            session_id: session_id.clone(),
            turn_request_id: turn_request_id.clone(),
            parent_binding: binding.clone(),
            turn_config: turn_config.clone(),
            resolver: resolver.clone(),
            parent_budget: budget,
            concurrency: Arc::new(tokio::sync::Semaphore::new(
                crate::subagent::SUBAGENT_CONCURRENCY,
            )),
        });
        let mut tools = build_tools(
            &paths,
            &workspace,
            &notify,
            &session_id,
            mode,
            subagent_runtime,
            questions.clone(),
        );
        if mode.uses_mcp() {
            let mcp_auth = paths.mcp_auth_file();
            tools.extend(
                crate::mcp::connect_enabled_tools(
                    &mcp_config,
                    &mcp_overrides,
                    Some(&workspace),
                    Some(&mcp_auth),
                )
                .await,
            );
        }

        // Keep the visible transcript complete, but only send the active context that fits the
        // selected model's context-window budget. The LLM-boundary converter re-fits the request
        // before every model call, so mid-turn tool loops and steering stay inside the budget
        // too; the initial trim below only seeds the agent with what fits right now.
        let replay_thinking = rpi_ai::model::prior_reasoning_is_replayed(&resolved.model);
        let overhead = if budget > 0 {
            estimate_static_overhead_tokens_with(&paths, &workspace, &model_label, &prompt_options)
        } else {
            0
        };
        // Automatic compaction: before sending a request that would cross the context budget
        // threshold, summarize the active transcript so later requests start from a checkpoint
        // instead of relying only on trimming. Failures fall back to budget trimming below.
        if budget > 0 && crate::compact::has_compactable_content(&history) {
            let pending_message = steered_prompt.clone().unwrap_or_else(|| {
                let wrapped = crate::prompt::user_turn_text(&text, false, &turn_checkpoint, &turn_goal);
                AgentMessage::User(UserMessage::new(
                    crate::image::user_content_with_images(&wrapped, &images),
                    crate::util::now_ms(),
                ))
            });
            let pending_tokens = crate::session::estimate_message_tokens_with_replay(
                &pending_message,
                replay_thinking,
            );
            let before_tokens = crate::session::context_tokens_with_overhead_for(
                &history,
                None,
                overhead,
                replay_thinking,
            );
            let plan = crate::compact::should_auto_compact(
                before_tokens.saturating_add(pending_tokens),
                budget,
            )
            .then(|| {
                crate::compact::plan_compaction(
                    &history,
                    budget,
                    overhead.saturating_add(pending_tokens),
                    replay_thinking,
                )
            })
            .flatten();
            if let Some(plan) = plan {
                notify(UiEvent::CompactionStarted {
                    session_id: session_id.clone(),
                    auto: true,
                });
                let outcome = crate::compact::summarize(
                    &binding,
                    plan.summary_messages(&history),
                    goal.as_deref(),
                    Some(crate::compact::AUTO_COMPACTION_INSTRUCTIONS),
                    &session_id,
                    &turn_request_id,
                )
                .await;
                match outcome {
                    Ok(summary) => {
                        history.push(plan.checkpoint(&summary, true, before_tokens));
                        let after_tokens = crate::session::context_tokens_with_overhead_for(
                            &history,
                            None,
                            overhead,
                            replay_thinking,
                        );
                        notify(UiEvent::Compacted {
                            session_id: session_id.clone(),
                            messages: Some(history.clone()),
                            before_tokens,
                            after_tokens,
                            updated_at: 0,
                            error: None,
                            auto: true,
                        });
                    }
                    Err(error) => {
                        notify(UiEvent::Compacted {
                            session_id: session_id.clone(),
                            messages: None,
                            before_tokens,
                            after_tokens: 0,
                            updated_at: 0,
                            error: Some(error),
                            auto: true,
                        });
                    }
                }
            }
        }
        let model_history =
            crate::compact::fit_messages_to_budget_for(&history, budget, overhead, replay_thinking);
        let model_history_len = model_history.len();

        let provider = resolved.provider.clone();
        let trace_session_id = session_id.clone();
        let trace_request_id = turn_request_id.clone();
        let stream_fn = rpi_agent::async_stream_fn(move |model, ctx, opts| {
            let provider = provider.clone();
            let mut opts = opts.clone();
            opts.max_retries = opts.max_retries.or(Some(PROVIDER_MAX_RETRIES));
            opts.max_retry_delay = opts.max_retry_delay.or(Some(PROVIDER_MAX_RETRY_DELAY));
            crate::request_trace::apply_request_headers(
                &mut opts,
                &trace_session_id,
                &trace_request_id,
                &model.id,
            );
            Box::pin(async move { provider.stream_simple(model, ctx, &opts).await })
        });
        let agent = match AgentBuilder::new()
            .model(resolved.model.clone())
            .thinking_level(resolved.thinking_level)
            .system_prompt(system_prompt)
            .tools(tools)
            .messages(model_history)
            .convert_to_llm(crate::compact::convert_to_llm_with_budget(
                budget,
                overhead,
                replay_thinking,
            ))
            .async_stream_fn(stream_fn)
            .session_id(session_id.clone())
            .build()
        {
            Ok(agent) => agent,
            Err(err) => {
                if let Ok(mut state) = handle.state.lock() {
                    state.finish();
                }
                return UiEvent::RunFailed {
                    session_id,
                    error: format!("无法创建智能体：{err}"),
                };
            }
        };

        // Publish the agent under `state` lock first (matching `steer_message`), so any steering
        // messages that arrived before the agent was ready are forwarded exactly once and a stop
        // arriving during setup aborts cleanly.
        {
            let mut state = match handle.state.lock() {
                Ok(state) => state,
                Err(_) => break,
            };
            if state.is_aborted() {
                last_aborted = true;
                state.finish();
                break;
            }
            if let Ok(mut slot) = handle.agent.lock() {
                *slot = Some(agent.clone());
            }
            for pending in state.pending_steers() {
                agent.steer(pending);
            }
        }

        let prompt_message = match steered_prompt.take() {
            Some(message) => message,
            None => {
                let turn_images = std::mem::take(&mut images);
                notify(UiEvent::TurnStarted {
                    session_id: session_id.clone(),
                    text: text.clone(),
                });

                // First message of a new session: ask the model for a short title in parallel with
                // the turn, using the editable rename Markdown template (`rename.md`).
                spawn_auto_title(
                    &paths,
                    &notify,
                    &session_id,
                    &binding,
                    &history,
                    &text,
                    &turn_request_id,
                );

                let wrapped = crate::prompt::user_turn_text(&text, false, &turn_checkpoint, &turn_goal);
                let content = crate::image::user_content_with_images(&wrapped, &turn_images);
                AgentMessage::User(UserMessage::new(content, crate::util::now_ms()))
            }
        };

        let mut rx = agent.subscribe();
        let prompt_result = {
            let mut prompt = Box::pin(agent.prompt_message(prompt_message));
            let mut rx_open = true;
            loop {
                tokio::select! {
                    biased;
                    result = &mut prompt => break result,
                    event = rx.recv(), if rx_open => {
                        match event {
                            Ok(event) => notify(UiEvent::Agent {
                                session_id: session_id.clone(),
                                event,
                            }),
                            Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                            Err(tokio::sync::broadcast::error::RecvError::Closed) => rx_open = false,
                        }
                    }
                }
            }
        };
        // Forward events that were buffered while the prompt was settling.
        while let Ok(event) = rx.try_recv() {
            notify(UiEvent::Agent {
                session_id: session_id.clone(),
                event,
            });
        }

        let state = agent.state();
        // The agent only ran on the budget-trimmed model history (the converter trims the provider
        // request further without touching the agent state); append the messages it added to the
        // full visible transcript so nothing disappears from the UI or session file.
        let tail = if state.messages.len() >= model_history_len {
            state.messages[model_history_len..].to_vec()
        } else {
            state.messages.clone()
        };
        let start = history.len();
        let mut messages = history;
        messages.extend(tail.iter().cloned());
        let last_assistant = messages[start..]
            .iter()
            .rev()
            .find_map(|message| match message {
                AgentMessage::Assistant(assistant) => Some(assistant.as_ref()),
                _ => None,
            });
        let aborted = match &prompt_result {
            Err(rpi_agent::AgentError::Abort) => true,
            _ => messages.last().is_some_and(|message| {
                matches!(message, AgentMessage::Assistant(assistant) if assistant.stop_reason == StopReason::Aborted)
            }),
        };
        let mut turn_error: Option<String> = match &prompt_result {
            Err(rpi_agent::AgentError::Abort) => None,
            Err(err) => Some(format!("智能体运行出错：{err}")),
            Ok(()) => last_assistant.and_then(|assistant| {
                if assistant.stop_reason == StopReason::Error {
                    Some(
                        assistant
                            .error_message
                            .clone()
                            .unwrap_or_else(|| "模型请求失败".to_string()),
                    )
                } else {
                    None
                }
            }),
        };
        if aborted && turn_error.is_some() {
            turn_error = None;
        }
        let stream_stalled = !aborted && turn_error.as_deref().is_some_and(is_stream_stall_error);
        if turn_error.is_none() {
            stream_stall_retries = 0;
        }

        enum NextStep {
            RetryStall,
            UnconsumedSteer(AgentMessage),
            Done,
        }
        let next_step = {
            let mut guard = match handle.state.lock() {
                Ok(state) => state,
                Err(_) => {
                    if let Ok(mut slot) = handle.agent.lock() {
                        *slot = None;
                    }
                    notify(UiEvent::TurnSettled {
                        session_id: session_id.clone(),
                        messages: messages.clone(),
                        aborted,
                        error: turn_error.clone(),
                    });
                    history = messages;
                    last_aborted = aborted;
                    last_error = turn_error;
                    break;
                }
            };
            if let Ok(mut slot) = handle.agent.lock() {
                *slot = None;
            }
            guard.reconcile_settled(&tail);
            if stream_stalled
                && !guard.is_aborted()
                && stream_stall_retries < STREAM_STALL_MAX_RETRIES
            {
                // The model stream stalled (SSE idle timeout): retry automatically by sending
                // the continuation prompt as the next user turn, keeping any pending steers.
                stream_stall_retries += 1;
                NextStep::RetryStall
            } else if guard.is_aborted() || aborted || turn_error.is_some() {
                last_aborted = aborted || guard.is_aborted();
                last_error = turn_error.clone();
                guard.finish();
                NextStep::Done
            } else if let Some(message) = guard.pop_unconsumed_steer() {
                // A steering message arrived right after `agent_loop` finished draining and before
                // the agent slot was cleared; continue the run with that exact message.
                NextStep::UnconsumedSteer(message)
            } else {
                last_aborted = aborted;
                last_error = turn_error.clone();
                guard.finish();
                NextStep::Done
            }
        };

        notify(UiEvent::TurnSettled {
            session_id: session_id.clone(),
            messages: messages.clone(),
            aborted,
            error: turn_error.clone(),
        });
        history = messages;

        match next_step {
            NextStep::RetryStall => {
                text = STREAM_STALL_CONTINUE_PROMPT.to_string();
                images.clear();
                continue 'turns;
            }            NextStep::UnconsumedSteer(message) => {
                steered_prompt = Some(message);
                images.clear();
                continue 'turns;
            }
            NextStep::Done => break,
        }
    }

    // A goal steers one run; clear it after a successful run so later turns do not keep
    // injecting a completed objective. Emit the clear before RunFinished so the daemon persists
    // the cleared goal before the run is marked complete.
    if !last_aborted && last_error.is_none() {
        let cleared_goal = handle.goal.lock().ok().and_then(|mut slot| {
            if *slot == applied_goal && slot.is_some() {
                slot.take()
            } else {
                None
            }
        });
        if let Some(goal) = cleared_goal {
            notify(UiEvent::SessionGoalCleared {
                session_id: session_id.clone(),
                goal,
            });
        }
    }
    UiEvent::RunFinished {
        session_id,
        messages: history,
        aborted: last_aborted,
        error: last_error,
    }
}
