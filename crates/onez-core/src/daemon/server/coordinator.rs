//! Single consumer of agent events. Persist sessions and timings before publishing updates.

use super::Hub;
use crate::agent::UiEvent;
use crate::daemon::lifecycle::Sessions;
use crate::daemon::protocol::{tool_output_text, ToolSnapshot, ToolStatusWire, UiEventWire};
use crate::session::{Session, SessionStore, TraceEvent, TurnTrace};
use rpi_agent::events::AgentEvent;
use rpi_agent::message::AgentMessage;
use rpi_ai::types::Content;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use tokio::sync::mpsc;

pub(super) fn spawn(
    store: Arc<Mutex<SessionStore>>,
    hub: Arc<Hub>,
    sessions: Arc<Sessions>,
    mut event_rx: mpsc::UnboundedReceiver<UiEvent>,
) -> Result<JoinHandle<()>, String> {
    std::thread::Builder::new()
        .name("1z-daemon-sessions".into())
        .spawn(move || {
            let mut traces: HashMap<String, LiveTraceState> = HashMap::new();
            while let Some(event) = event_rx.blocking_recv() {
                sessions.event(&event, |event, deleted| {
                    if deleted {
                        finish_deleted(&hub, &mut traces, event);
                    } else {
                        coordinate(&store, &hub, &mut traces, event);
                    }
                });
            }
        })
        .map_err(|err| format!("无法启动会话线程：{err}"))
}

fn lock_session(handle: &Arc<Mutex<Session>>) -> std::sync::MutexGuard<'_, Session> {
    handle.lock().unwrap_or_else(|err| err.into_inner())
}

fn store_guard(store: &Arc<Mutex<SessionStore>>) -> std::sync::MutexGuard<'_, SessionStore> {
    store.lock().unwrap_or_else(|err| err.into_inner())
}

/// Transient per-session timing state owned by the coordinator thread.
#[derive(Default)]
struct LiveTraceState {
    turn_started_ms: Option<u64>,
    first_reply_recorded: bool,
    request_started_ms: Option<u64>,
    first_token_recorded: bool,
    pending_first_token_ms: Option<u64>,
    active_tools: usize,
    tool_started_ms: Option<u64>,
    question_wait_started_ms: Option<u64>,
    /// 1-based number of the turn being recorded, 0 while no turn is active.
    turn_number: u64,
    turn_model_ms: u64,
    turn_tool_ms: u64,
    turn_first_reply_ms: Option<u64>,
    turn_first_token_ms: Option<u64>,
    turn_events: Vec<TraceEvent>,
    /// Running tool calls: call id -> (name, argument summary, start timestamp).
    tool_runs: HashMap<String, (String, String, u64)>,
}

impl LiveTraceState {
    fn begin_turn(&mut self, now: u64, turn_number: u64) {
        self.turn_started_ms = Some(now);
        self.first_reply_recorded = false;
        self.begin_request(now);
        self.turn_number = turn_number;
        self.turn_model_ms = 0;
        self.turn_tool_ms = 0;
        self.question_wait_started_ms = None;
        self.turn_first_reply_ms = None;
        self.turn_first_token_ms = None;
        self.turn_events.clear();
        self.tool_runs.clear();
    }

    fn begin_request(&mut self, now: u64) {
        self.request_started_ms = Some(now);
        self.first_token_recorded = false;
        self.pending_first_token_ms = None;
    }

    fn turn_offset_ms(&self, now: u64) -> u64 {
        self.turn_started_ms
            .map(|start| now.saturating_sub(start))
            .unwrap_or(0)
    }

    /// Copies live progress of the active turn into the matching `TurnTrace`, creating the entry
    /// when the turn was started before per-turn traces existed.
    fn sync_turn(&self, trace: &mut crate::session::SessionTrace, now: u64, settled: bool) {
        if self.turn_number == 0 {
            return;
        }
        let index = match trace
            .turn_traces
            .iter()
            .rposition(|item| item.turn == self.turn_number)
        {
            Some(index) => index,
            None => {
                trace.turn_traces.push(TurnTrace {
                    turn: self.turn_number,
                    ..TurnTrace::default()
                });
                trace.turn_traces.len() - 1
            }
        };
        let entry = &mut trace.turn_traces[index];
        let elapsed = self
            .turn_started_ms
            .map(|start| now.saturating_sub(start))
            .unwrap_or(entry.duration_ms);
        if settled || elapsed > entry.duration_ms {
            entry.duration_ms = elapsed;
        }
        entry.model_ms = self.turn_model_ms.max(entry.model_ms);
        entry.tool_ms = self.turn_tool_ms.max(entry.tool_ms);
        if self.turn_first_reply_ms.is_some() {
            entry.first_reply_ms = self.turn_first_reply_ms;
        }
        if self.turn_first_token_ms.is_some() {
            entry.first_token_ms = self.turn_first_token_ms;
        }
        entry.events = self.turn_events.clone();
    }

    /// Flushes any in-flight model/tool phase when a run ends unusually (abort/error/missing end
    /// event). Returns true when the trace changed.
    fn flush_open(&mut self, now: u64, trace: &mut crate::session::SessionTrace) -> bool {
        let mut changed = false;
        if let Some(start) = self.request_started_ms.take() {
            let elapsed = now.saturating_sub(start);
            trace.model_ms = trace.model_ms.saturating_add(elapsed);
            self.turn_model_ms = self.turn_model_ms.saturating_add(elapsed);
            if let Some(sample) = self.pending_first_token_ms.take() {
                if self.turn_first_token_ms.is_none() {
                    self.turn_first_token_ms = Some(sample);
                }
                trace.first_token_ms.push(sample);
            }
            changed = true;
        }
        if let Some(start) = self.tool_started_ms.take() {
            let elapsed = now.saturating_sub(start);
            trace.tool_ms = trace.tool_ms.saturating_add(elapsed);
            self.turn_tool_ms = self.turn_tool_ms.saturating_add(elapsed);
            self.active_tools = 0;
            changed = true;
        }
        if let Some(start) = self.question_wait_started_ms.take() {
            trace.wait_user_ms = trace.wait_user_ms.saturating_add(now.saturating_sub(start));
            changed = true;
        }
        if changed {
            self.sync_turn(trace, now, true);
        }
        changed
    }
}

/// Compact one-line argument preview stored with a recorded tool event.
fn tool_args_preview(args: &serde_json::Value) -> String {
    let text = match args {
        serde_json::Value::Null => String::new(),
        serde_json::Value::Object(map) if map.is_empty() => String::new(),
        other => serde_json::to_string(other).unwrap_or_default(),
    };
    crate::util::truncate_chars(&text, 96)
}

fn trace_updated_event(session: &Session) -> UiEventWire {
    UiEventWire::TraceUpdated {
        session_id: session.id.clone(),
        trace: session.trace.clone(),
        updated_at: session.updated_at,
    }
}

/// Compaction normally adds just one summary. Reconcile the full transcript only when
/// incremental events were missed, preserving shared payload rows on the common path.
fn persist_compaction(
    store: &SessionStore,
    session_id: &str,
    messages: &[AgentMessage],
) -> Result<Session, String> {
    let mut session = store
        .try_load(session_id)?
        .ok_or_else(|| "会话不存在".to_string())?;
    match messages.split_last() {
        Some((summary, prefix))
            if prefix == session.messages && crate::compact::is_compaction_summary(summary) =>
        {
            store.append_message(&mut session, summary.clone())?;
        }
        _ => {
            session.messages = messages.to_vec();
            session.refresh_title_from_messages();
            store.save(&mut session)?;
        }
    }
    Ok(session)
}

/// Release observers waiting on a deleted job without publishing its former contents.
fn finish_deleted(hub: &Hub, traces: &mut HashMap<String, LiveTraceState>, event: &UiEvent) {
    let wire = match event {
        UiEvent::RunFinished { session_id, .. } | UiEvent::RunFailed { session_id, .. } => {
            traces.remove(session_id);
            UiEventWire::RunFinished {
                session_id: session_id.clone(),
                messages: Vec::new(),
                aborted: true,
                error: None,
            }
        }
        UiEvent::Compacted {
            session_id, auto, ..
        } => UiEventWire::Compacted {
            session_id: session_id.clone(),
            messages: None,
            before_tokens: 0,
            after_tokens: 0,
            updated_at: 0,
            error: Some("会话已删除".into()),
            auto: *auto,
        },
        _ => return,
    };
    hub.mutate_and_send_all(vec![wire], |_| {});
}

/// Applies one service event to disk, trace metrics and the live snapshot, then fans out events.
fn coordinate(
    store: &Arc<Mutex<SessionStore>>,
    hub: &Hub,
    traces: &mut HashMap<String, LiveTraceState>,
    event: &UiEvent,
) {
    let now = crate::util::now_ms().max(0) as u64;
    let wire = UiEventWire::from_ui(event);
    match event {
        UiEvent::TurnStarted { session_id, text } => {
            let Some(handle) = hub.active_session(session_id) else {
                return;
            };
            let (turn_number, trace_wire) = {
                let mut session = lock_session(&handle);
                let title = if text.trim().is_empty() {
                    "图片"
                } else {
                    text.as_str()
                };
                session.ensure_title(title);
                let was_recorded = session.trace.recorded;
                session.trace.recorded = true;
                if !was_recorded {
                    // Continue counting existing user turns for sessions created before traces.
                    let existing = session
                        .messages
                        .iter()
                        .filter(|message| matches!(message, AgentMessage::User(_)))
                        .count() as u64;
                    session.trace.turns = existing;
                }
                session.trace.turns = session.trace.turns.saturating_add(1);
                let turn_number = session.trace.turns;
                session
                    .trace
                    .turn_traces
                    .retain(|trace| trace.turn < turn_number);
                let mode = session.mode;
                session.trace.turn_traces.push(TurnTrace {
                    turn: turn_number,
                    mode: Some(mode),
                    ..TurnTrace::default()
                });
                let trace_wire = if store_guard(store).save_meta(&mut session).is_ok() {
                    Some(trace_updated_event(&session))
                } else {
                    None
                };
                (turn_number, trace_wire)
            };
            traces
                .entry(session_id.clone())
                .or_default()
                .begin_turn(now, turn_number);
            let mut events = Vec::new();
            if let Some(wire) = trace_wire {
                events.push(wire);
            }
            if let Some(wire) = wire {
                events.push(wire);
            }
            hub.mutate_and_send_all(events, |_| {});
        }
        UiEvent::Agent {
            session_id,
            event: agent_event,
        } => {
            let live = traces.entry(session_id.clone()).or_default();
            let mut trace_wire: Option<UiEventWire> = None;
            match agent_event {
                AgentEvent::AgentStart => {
                    if live.request_started_ms.is_none() {
                        live.begin_request(now);
                    }
                }
                AgentEvent::TurnStart => {
                    live.begin_request(now);
                }
                AgentEvent::RetryScheduled { .. } => {}
                AgentEvent::MessageStart {
                    message: AgentMessage::Assistant(_),
                    ..
                } => {
                    if live.request_started_ms.is_none() {
                        live.begin_request(now);
                    }
                }
                AgentEvent::MessageStart { .. } => {}
                AgentEvent::MessageUpdate { .. } => {
                    if live.request_started_ms.is_none() {
                        live.begin_request(now);
                    }
                    if !live.first_token_recorded {
                        live.first_token_recorded = true;
                        let start = live.request_started_ms.unwrap_or(now);
                        live.pending_first_token_ms = Some(now.saturating_sub(start));
                    }
                }
                AgentEvent::MessageEnd { message, .. } => match message {
                    AgentMessage::Assistant(assistant) => {
                        let model_elapsed = live
                            .request_started_ms
                            .take()
                            .map(|start| now.saturating_sub(start))
                            .unwrap_or(0);
                        let first_token = live.pending_first_token_ms.take();
                        live.turn_model_ms = live.turn_model_ms.saturating_add(model_elapsed);
                        if let Some(sample) = first_token {
                            live.turn_first_token_ms.get_or_insert(sample);
                        }
                        let first_reply = if !live.first_reply_recorded {
                            live.first_reply_recorded = true;
                            live.turn_started_ms.map(|start| now.saturating_sub(start))
                        } else {
                            None
                        };
                        if let Some(sample) = first_reply {
                            live.turn_first_reply_ms.get_or_insert(sample);
                        }
                        live.first_token_recorded = false;
                        let usage = &assistant.usage;
                        let input_tokens =
                            (usage.input + usage.cache_read + usage.cache_write).max(0) as u64;
                        let output_tokens = usage.output.max(0) as u64;
                        let tool_calls = assistant
                            .content
                            .iter()
                            .filter(|block| matches!(block, Content::ToolCall(_)))
                            .count() as u64;
                        live.turn_events.push(TraceEvent::Model {
                            at_ms: live.turn_offset_ms(now),
                            elapsed_ms: model_elapsed,
                            first_token_ms: first_token,
                            input_tokens,
                            output_tokens,
                            tool_calls,
                            stop_reason: assistant.stop_reason.as_str().to_string(),
                            error: assistant.error_message.clone(),
                        });
                        let message = message.clone();
                        let Some(handle) = hub.active_session(session_id) else {
                            return;
                        };
                        let mut session = lock_session(&handle);
                        session.trace.recorded = true;
                        session.trace.model_ms =
                            session.trace.model_ms.saturating_add(model_elapsed);
                        if let Some(sample) = first_token {
                            session.trace.first_token_ms.push(sample);
                        }
                        if let Some(sample) = first_reply {
                            session.trace.first_reply_ms.push(sample);
                        }
                        live.sync_turn(&mut session.trace, now, false);
                        if store_guard(store)
                            .append_message(&mut session, message)
                            .is_ok()
                        {
                            trace_wire = Some(trace_updated_event(&session));
                        }
                        drop(session);
                    }
                    AgentMessage::User(_) => {
                        let message = message.clone();
                        let Some(handle) = hub.active_session(session_id) else {
                            return;
                        };
                        let mut session = lock_session(&handle);
                        let before_title = session.title.clone();
                        if store_guard(store)
                            .append_message(&mut session, message)
                            .is_ok()
                        {
                            session.refresh_title_from_messages();
                            if session.title != before_title {
                                let _ = store_guard(store).save_meta(&mut session);
                            }
                        }
                        drop(session);
                    }
                    AgentMessage::ToolResult(_) => {
                        let message = message.clone();
                        let Some(handle) = hub.active_session(session_id) else {
                            return;
                        };
                        let mut session = lock_session(&handle);
                        let _ = store_guard(store).append_message(&mut session, message);
                        drop(session);
                    }
                    AgentMessage::Custom(_) => {}
                },
                AgentEvent::ToolExecutionStart {
                    tool_call_id,
                    tool_name,
                    args,
                } => {
                    if live.active_tools == 0 {
                        live.tool_started_ms = Some(now);
                    }
                    live.active_tools = live.active_tools.saturating_add(1);
                    live.tool_runs.insert(
                        tool_call_id.clone(),
                        (tool_name.clone(), tool_args_preview(args), now),
                    );
                }
                AgentEvent::ToolExecutionUpdate { .. } => {}
                AgentEvent::ToolExecutionEnd {
                    tool_call_id,
                    tool_name,
                    result: _,
                    is_error,
                } => {
                    live.active_tools = live.active_tools.saturating_sub(1);
                    let (name, summary, started) = live
                        .tool_runs
                        .remove(tool_call_id)
                        .unwrap_or_else(|| (tool_name.clone(), String::new(), now));
                    live.turn_events.push(TraceEvent::Tool {
                        at_ms: live.turn_offset_ms(now),
                        name,
                        summary,
                        elapsed_ms: now.saturating_sub(started),
                        is_error: *is_error,
                    });
                    if live.active_tools == 0 {
                        if let Some(start) = live.tool_started_ms.take() {
                            let elapsed = now.saturating_sub(start);
                            live.turn_tool_ms = live.turn_tool_ms.saturating_add(elapsed);
                            let Some(handle) = hub.active_session(session_id) else {
                                return;
                            };
                            let mut session = lock_session(&handle);
                            session.trace.recorded = true;
                            session.trace.tool_ms = session.trace.tool_ms.saturating_add(elapsed);
                            live.sync_turn(&mut session.trace, now, false);
                            if store_guard(store).save_meta(&mut session).is_ok() {
                                trace_wire = Some(trace_updated_event(&session));
                            }
                            drop(session);
                        }
                    }
                }
                AgentEvent::TurnEnd { .. } | AgentEvent::AgentEnd { .. } => {}
            }
            let Some(wire) = wire else {
                return;
            };
            let mut events = Vec::new();
            if let Some(wire) = trace_wire {
                events.push(wire);
            }
            events.push(wire);
            hub.mutate_and_send_all(events, |state| {
                let Some(run) = state.runs.get_mut(session_id) else {
                    return;
                };
                match agent_event {
                    AgentEvent::RetryScheduled {
                        attempt,
                        max_retries,
                        delay_ms,
                        error,
                    } => {
                        run.retry_notice = Some(format!(
                            "请求失败，{:.1} 秒后重试（{attempt}/{max_retries}）：{error}",
                            *delay_ms as f64 / 1000.0
                        ));
                    }
                    AgentEvent::MessageStart {
                        message: AgentMessage::Assistant(assistant),
                        ..
                    } => {
                        run.streaming = Some((**assistant).clone());
                    }
                    AgentEvent::MessageUpdate { message, .. } => {
                        run.streaming = Some((**message).clone());
                    }
                    AgentEvent::MessageEnd { message, .. } => {
                        match message {
                            AgentMessage::Assistant(_) => {
                                run.streaming = None;
                            }
                            AgentMessage::User(_) => {
                                if let Some(pos) =
                                    run.pending_steers.iter().position(|m| m == message)
                                {
                                    run.pending_steers.remove(pos);
                                }
                            }
                            _ => {}
                        }
                        run.retry_notice = None;
                    }
                    AgentEvent::ToolExecutionStart {
                        tool_call_id,
                        tool_name,
                        args,
                    } => {
                        run.tools.insert(
                            tool_call_id.clone(),
                            ToolSnapshot {
                                name: tool_name.clone(),
                                args: args.clone(),
                                status: ToolStatusWire::Running,
                                output: String::new(),
                            },
                        );
                    }
                    AgentEvent::ToolExecutionUpdate {
                        tool_call_id,
                        tool_name,
                        args,
                        partial_result,
                    } => {
                        let entry =
                            run.tools
                                .entry(tool_call_id.clone())
                                .or_insert_with(|| ToolSnapshot {
                                    name: tool_name.clone(),
                                    args: args.clone(),
                                    status: ToolStatusWire::Running,
                                    output: String::new(),
                                });
                        let text = tool_output_text(partial_result);
                        if !text.is_empty() {
                            entry.output = text;
                        }
                    }
                    AgentEvent::ToolExecutionEnd {
                        tool_call_id,
                        tool_name,
                        result,
                        is_error,
                    } => {
                        let entry =
                            run.tools
                                .entry(tool_call_id.clone())
                                .or_insert_with(|| ToolSnapshot {
                                    name: tool_name.clone(),
                                    args: serde_json::Value::Null,
                                    status: ToolStatusWire::Running,
                                    output: String::new(),
                                });
                        entry.status = if *is_error {
                            ToolStatusWire::Error
                        } else {
                            ToolStatusWire::Done
                        };
                        let text = tool_output_text(result);
                        if !text.is_empty() {
                            entry.output = text;
                        }
                    }
                    _ => {}
                }
            });
        }
        UiEvent::TurnSettled {
            session_id,
            messages,
            aborted,
            error,
        }
        | UiEvent::RunFinished {
            session_id,
            messages,
            aborted,
            error,
        } => {
            let finished = matches!(event, UiEvent::RunFinished { .. });
            let Some(handle) = hub.active_session(session_id) else {
                return;
            };
            let mut events = Vec::new();
            let mut wire = wire;
            {
                let mut session = lock_session(&handle);
                let changed = if finished {
                    traces
                        .remove(session_id)
                        .is_some_and(|mut live| live.flush_open(now, &mut session.trace))
                } else if let Some(live) = traces.get_mut(session_id).filter(|l| l.turn_number != 0)
                {
                    live.sync_turn(&mut session.trace, now, true);
                    live.turn_number = 0;
                    true
                } else {
                    false
                };
                // A lost MessageEnd or a failed incremental write leaves a gap. Keep
                // the payload ids from the last commit so RunFinished can retry a failed save.
                let repair = session.messages.len() != messages.len()
                    || session.payload_ids.len() != messages.len();
                if repair {
                    session.messages.clone_from(messages);
                }
                session.refresh_title_from_messages();
                let result = if repair {
                    store_guard(store).save(&mut session)
                } else {
                    store_guard(store).save_meta(&mut session)
                };
                match result {
                    Ok(()) if changed => events.push(trace_updated_event(&session)),
                    Ok(()) => {}
                    Err(err) => {
                        eprintln!("session {session_id} save failed: {err}");
                        if let Some(UiEventWire::RunFinished { error, .. }) = &mut wire {
                            let detail = format!("会话未能保存：{err}");
                            *error = Some(match error.take() {
                                Some(previous) => format!("{previous}\n{detail}"),
                                None => detail,
                            });
                        }
                    }
                }
            }
            events.extend(wire);
            hub.mutate_and_send_all(events, |state| {
                if finished {
                    state.runs.remove(session_id);
                    state.active_sessions.remove(session_id);
                } else if let Some(run) = state.runs.get_mut(session_id) {
                    run.streaming = None;
                    run.tools.clear();
                    run.retry_notice = None;
                    run.pending_question = None;
                    if *aborted || error.is_some() {
                        run.pending_steers.clear();
                    } else {
                        run.pending_steers
                            .retain(|pending| !messages.iter().any(|m| m == pending));
                    }
                }
            });
        }
        UiEvent::SessionGoalCleared { session_id, goal } => {
            let Some(handle) = hub.active_session(session_id) else {
                return;
            };
            let cleared = {
                let mut session = lock_session(&handle);
                // Only clear the goal that the run actually consumed; a newer goal set
                // right after the run finished must be preserved.
                let matches = session.goal.as_deref() == Some(goal.as_str());
                if matches {
                    session.goal = None;
                    let _ = store_guard(store).save_meta(&mut session);
                }
                matches
            };
            if cleared {
                hub.mutate_and_send_all(
                    vec![UiEventWire::SessionGoalCleared {
                        session_id: session_id.clone(),
                        goal: goal.clone(),
                    }],
                    |_| {},
                );
            }
        }
        UiEvent::ModeStateChanged { session_id, state } => {
            let Some(handle) = hub.active_session(session_id) else {
                return;
            };
            {
                let mut session = lock_session(&handle);
                session.mode_state = state.clone();
                let _ = store_guard(store).save_meta(&mut session);
            }
            hub.mutate_and_send_all(
                vec![UiEventWire::ModeStateChanged {
                    session_id: session_id.clone(),
                    state: state.clone(),
                }],
                |_| {},
            );
        }
        UiEvent::TodosUpdated { session_id, todos } => {
            let Some(handle) = hub.active_session(session_id) else {
                return;
            };
            {
                let mut session = lock_session(&handle);
                session.todos = todos.clone();
                let _ = store_guard(store).save_meta(&mut session);
            }
            hub.mutate_and_send_all(
                vec![UiEventWire::TodosUpdated {
                    session_id: session_id.clone(),
                    todos: todos.clone(),
                }],
                |_| {},
            );
        }
        UiEvent::QuestionRequested {
            session_id,
            request,
        } => {
            traces
                .entry(session_id.clone())
                .or_default()
                .question_wait_started_ms = Some(now);
            hub.mutate_and_send_all(wire.into_iter().collect(), |state| {
                if let Some(run) = state.runs.get_mut(session_id) {
                    run.pending_question = Some(request.clone());
                }
            });
        }
        UiEvent::QuestionResolved {
            session_id,
            question_id,
            ..
        } => {
            let mut events: Vec<UiEventWire> = wire.into_iter().collect();
            let started = traces
                .get_mut(session_id)
                .and_then(|live| live.question_wait_started_ms.take());
            if let (Some(start), Some(handle)) = (started, hub.active_session(session_id)) {
                let mut session = lock_session(&handle);
                let elapsed = now.saturating_sub(start);
                session.trace.wait_user_ms = session.trace.wait_user_ms.saturating_add(elapsed);
                if store_guard(store).save_meta(&mut session).is_ok() {
                    events.push(trace_updated_event(&session));
                }
            }
            hub.mutate_and_send_all(events, |state| {
                if let Some(run) = state.runs.get_mut(session_id) {
                    if run
                        .pending_question
                        .as_ref()
                        .is_some_and(|pending| &pending.question_id == question_id)
                    {
                        run.pending_question = None;
                    }
                }
            });
        }
        UiEvent::RunFailed { session_id, .. } => {
            let mut live = traces.remove(session_id);
            let Some(handle) = hub.active_session(session_id) else {
                return;
            };
            let trace_wire = {
                let mut session = lock_session(&handle);
                let flushed = if let Some(live) = live.as_mut() {
                    live.flush_open(now, &mut session.trace)
                } else {
                    false
                };
                if store_guard(store).save_meta(&mut session).is_ok() && flushed {
                    Some(trace_updated_event(&session))
                } else {
                    None
                }
            };
            let mut events = Vec::new();
            if let Some(wire) = trace_wire {
                events.push(wire);
            }
            if let Some(wire) = wire {
                events.push(wire);
            }
            hub.mutate_and_send_all(events, |state| {
                state.runs.remove(session_id);
                state.active_sessions.remove(session_id);
            });
        }
        UiEvent::Steered {
            session_id,
            message,
        } => {
            // Broadcast immediately for the pending steer bubble and track in RunSnapshot
            // for reconnecting clients; persistence happens when the agent emits the injected
            // user message in its real transcript position.
            let events: Vec<UiEventWire> = wire.into_iter().collect();
            hub.mutate_and_send_all(events, |state| {
                if let Some(run) = state.runs.get_mut(session_id) {
                    run.pending_steers.push(message.clone());
                }
            });
        }
        UiEvent::MemoryChanged => {
            if let Some(wire) = wire {
                hub.mutate_and_send_all(vec![wire], |_| {});
            }
        }
        UiEvent::TraceUpdated {
            session_id,
            trace,
            updated_at,
        } => {
            hub.mutate_and_send_all(
                vec![UiEventWire::TraceUpdated {
                    session_id: session_id.clone(),
                    trace: trace.clone(),
                    updated_at: *updated_at,
                }],
                |state| {
                    if let Some(active) = state.active_sessions.get(session_id) {
                        if let Ok(mut session) = active.lock() {
                            session.trace = trace.clone();
                            session.updated_at = *updated_at;
                        }
                    }
                },
            );
        }
        UiEvent::SessionTitleUpdated {
            session_id,
            title,
            fallback,
        } => {
            // Apply the generated title only while the session still carries the placeholder or
            // the fallback derived from its first prompt, so a manual rename is never overwritten.
            let applied = if let Some(handle) = hub.active_session(session_id) {
                let mut session = lock_session(&handle);
                if crate::title::should_apply_auto_title(&session, title, fallback)
                    && store_guard(store).rename_session(session_id, title).is_ok()
                {
                    session.title = title.clone();
                    true
                } else {
                    false
                }
            } else {
                // A title may arrive after the run ended. Only update an existing row and
                // never put an idle session back into the reconnect snapshot.
                let store = store_guard(store);
                store.load(session_id).is_some_and(|session| {
                    crate::title::should_apply_auto_title(&session, title, fallback)
                        && store.rename_session(session_id, title).is_ok()
                })
            };
            if applied {
                hub.mutate_and_send_all(
                    vec![UiEventWire::SessionTitleUpdated {
                        session_id: session_id.clone(),
                        title: title.clone(),
                        fallback: fallback.clone(),
                    }],
                    |_state| {},
                );
            }
        }
        UiEvent::CompactionStarted { .. } => {
            if let Some(wire) = wire {
                hub.mutate_and_send_all(vec![wire], |_| {});
            }
        }
        UiEvent::Compacted {
            session_id,
            messages,
            ..
        } => {
            let Some(mut wire) = wire else { return };
            if let Some(messages) = messages {
                let result = persist_compaction(&store_guard(store), session_id, messages);
                if let UiEventWire::Compacted {
                    messages,
                    updated_at,
                    error,
                    ..
                } = &mut wire
                {
                    match result {
                        Ok(saved) => {
                            *updated_at = saved.updated_at;
                            if let Some(handle) = hub.active_session(session_id) {
                                *lock_session(&handle) = saved;
                            }
                        }
                        Err(err) => {
                            *messages = None;
                            *error = Some(format!("压缩结果未能保存：{err}"));
                        }
                    }
                }
            }
            hub.mutate_and_send_all(vec![wire], |_| {});
        }
    }
}
