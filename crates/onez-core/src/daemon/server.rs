//! Daemon server: owns the agent runtime, persists sessions and broadcasts events to clients.
//!
//! The desktop UI, in-process test harnesses and (future) CLI clients all connect over loopback
//! TCP. Each run lives inside this daemon's process, so disconnecting or closing a client does not
//! stop the active run.

use std::collections::HashMap;
use std::fs;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use rpi_agent::events::AgentEvent;
use rpi_agent::message::AgentMessage;
use rpi_ai::types::Content;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{broadcast, mpsc, watch};

use crate::agent::{AgentService, CompactionRequest, RunRequest, UiEvent};
use crate::config::AppConfig;
use crate::paths::AppPaths;
use crate::session::{Session, SessionStore, TraceEvent, TurnTrace};

use super::protocol::{
    tool_output_text, DaemonFile, DaemonSnapshot, Endpoint, ForkKind, Request, Response, RunSnapshot,
    ServerMessage, ToolSnapshot, ToolStatusWire, UiEventWire, PROTOCOL_VERSION,
};
use super::Resolver;

/// Path of the discovery file written by the standalone daemon process.
pub fn daemon_file(paths: &AppPaths) -> PathBuf {
    paths.home.join("daemon.json")
}

fn daemon_lock_file(paths: &AppPaths) -> PathBuf {
    paths.home.join("daemon.lock")
}

pub fn read_daemon_file(paths: &AppPaths) -> Option<DaemonFile> {
    let text = fs::read_to_string(daemon_file(paths)).ok()?;
    serde_json::from_str(&text).ok()
}

fn write_atomic(path: &Path, text: &str) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|err| format!("无法创建目录：{err}"))?;
    }
    let file_name = path
        .file_name()
        .map(|name| name.to_string_lossy().to_string())
        .unwrap_or_else(|| "daemon.json".into());
    let tmp = path.with_file_name(format!("{file_name}.tmp"));
    fs::write(&tmp, text).map_err(|err| format!("无法写入 {}：{err}", path.display()))?;
    match fs::rename(&tmp, path) {
        Ok(()) => Ok(()),
        Err(_) => {
            // On Windows rename over an existing file fails; replace it explicitly.
            let _ = fs::remove_file(path);
            fs::rename(&tmp, path).map_err(|err| format!("无法写入 {}：{err}", path.display()))
        }
    }
}

fn write_daemon_file(paths: &AppPaths, info: &DaemonFile) -> Result<(), String> {
    let text = serde_json::to_string_pretty(info).map_err(|err| format!("无法序列化 daemon.json：{err}"))?;
    write_atomic(&daemon_file(paths), &text)
}

fn new_token() -> String {
    format!("{}-{}", crate::util::new_id("t"), crate::util::new_id("k"))
}

#[derive(Default)]
struct HubState {
    runs: HashMap<String, RunSnapshot>,
    active_sessions: HashMap<String, Arc<Mutex<Session>>>,
}

impl HubState {
    fn snapshot(&self) -> DaemonSnapshot {
        let active_sessions = self
            .active_sessions
            .values()
            .filter_map(|handle| handle.lock().ok().map(|session| session.clone()))
            .collect();
        DaemonSnapshot {
            protocol: PROTOCOL_VERSION,
            runs: self.runs.values().cloned().collect(),
            active_sessions,
        }
    }
}

/// Shared live state plus broadcast channel. Updates and sends happen under the state lock so a
/// new subscriber's snapshot + receiver pair never misses or reorders an event.
struct Hub {
    state: Mutex<HubState>,
    tx: broadcast::Sender<UiEventWire>,
}

impl Hub {
    fn new() -> Hub {
        let (tx, _) = broadcast::channel(4096);
        Hub {
            state: Mutex::new(HubState::default()),
            tx,
        }
    }

    fn subscribe(&self) -> (DaemonSnapshot, broadcast::Receiver<UiEventWire>) {
        let state = self.state.lock().unwrap_or_else(|err| err.into_inner());
        let snapshot = state.snapshot();
        let rx = self.tx.subscribe();
        (snapshot, rx)
    }

    fn mutate(&self, update: impl FnOnce(&mut HubState)) {
        let mut state = self.state.lock().unwrap_or_else(|err| err.into_inner());
        update(&mut state);
    }

    fn mutate_and_send_all(&self, events: Vec<UiEventWire>, update: impl FnOnce(&mut HubState)) {
        let mut state = self.state.lock().unwrap_or_else(|err| err.into_inner());
        update(&mut state);
        for event in events {
            let _ = self.tx.send(event);
        }
    }

    fn active_session(&self, session_id: &str) -> Option<Arc<Mutex<Session>>> {
        let state = self.state.lock().unwrap_or_else(|err| err.into_inner());
        state.active_sessions.get(session_id).cloned()
    }
}

fn lock_session(handle: &Arc<Mutex<Session>>) -> std::sync::MutexGuard<'_, Session> {
    handle.lock().unwrap_or_else(|err| err.into_inner())
}

fn store_guard(store: &Arc<Mutex<SessionStore>>) -> std::sync::MutexGuard<'_, SessionStore> {
    store.lock().unwrap_or_else(|err| err.into_inner())
}

/// Returns the live in-memory copy of a session, loading it once if needed. The coordinator and
/// hub share this handle so event persistence never reloads or re-clones the full transcript.
fn active_session_handle(
    hub: &Hub,
    store: &Arc<Mutex<SessionStore>>,
    session_id: &str,
) -> Arc<Mutex<Session>> {
    if let Some(handle) = hub.active_session(session_id) {
        return handle;
    }
    let session = store_guard(store).load(session_id).unwrap_or_else(|| {
        let mut created = Session::new(Path::new(""));
        created.id = session_id.to_string();
        created
    });
    let handle = Arc::new(Mutex::new(session));
    hub.mutate(|state| {
        state
            .active_sessions
            .entry(session_id.to_string())
            .or_insert_with(|| handle.clone());
    });
    handle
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

/// Applies one service event to disk, trace metrics and the live snapshot, then fans out events.
fn coordinate(
    store: &Arc<Mutex<SessionStore>>,
    hub: &Hub,
    traces: &mut HashMap<String, LiveTraceState>,
    event: UiEvent,
) {
    let now = crate::util::now_ms().max(0) as u64;
    let wire = UiEventWire::from_ui(&event);
    match &event {
        UiEvent::TurnStarted { session_id, text } => {
            let handle = active_session_handle(hub, store, session_id);
            let (turn_number, trace_wire) = {
                let mut session = lock_session(&handle);
                let title = if text.trim().is_empty() { "图片" } else { text.as_str() };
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
                session.trace.turn_traces.push(TurnTrace {
                    turn: turn_number,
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
            hub.mutate_and_send_all(events, |state| {
                let _ = state.runs.entry(session_id.clone()).or_insert_with(|| RunSnapshot {
                    session_id: session_id.clone(),
                    ..RunSnapshot::default()
                });
            });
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
                        let handle = active_session_handle(hub, store, session_id);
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
                        if store_guard(store).append_message(&mut session, message).is_ok() {
                            trace_wire = Some(trace_updated_event(&session));
                        }
                        drop(session);
                    }
                    AgentMessage::User(_) => {
                        let message = message.clone();
                        let handle = active_session_handle(hub, store, session_id);
                        let mut session = lock_session(&handle);
                        let before_title = session.title.clone();
                        if store_guard(store).append_message(&mut session, message).is_ok() {
                            session.refresh_title_from_messages();
                            if session.title != before_title {
                                let _ = store_guard(store).save_meta(&mut session);
                            }
                        }
                        drop(session);
                    }
                    AgentMessage::ToolResult(_) => {
                        let message = message.clone();
                        let handle = active_session_handle(hub, store, session_id);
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
                    let (name, summary, started) = live.tool_runs.remove(tool_call_id).unwrap_or_else(
                        || (tool_name.clone(), String::new(), now),
                    );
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
                            let handle = active_session_handle(hub, store, session_id);
                            let mut session = lock_session(&handle);
                            session.trace.recorded = true;
                            session.trace.tool_ms =
                                session.trace.tool_ms.saturating_add(elapsed);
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
            let sid = session_id.clone();
            hub.mutate_and_send_all(events, |state| {
                let run = state
                    .runs
                    .entry(sid.clone())
                    .or_insert_with(|| RunSnapshot {
                        session_id: sid,
                        ..RunSnapshot::default()
                    });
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
                        if matches!(message, AgentMessage::Assistant(_)) {
                            run.streaming = None;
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
                        let entry = run.tools.entry(tool_call_id.clone()).or_insert_with(|| ToolSnapshot {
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
                        let entry = run.tools.entry(tool_call_id.clone()).or_insert_with(|| ToolSnapshot {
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
            session_id, messages, ..
        } => {
            let handle = active_session_handle(hub, store, session_id);
            let trace_wire = {
                let mut session = lock_session(&handle);
                if session.messages.len() != messages.len() {
                    session.messages = messages.clone();
                    let _ = store_guard(store).save(&mut session);
                }
                session.refresh_title_from_messages();
                let mut trace_changed = false;
                if let Some(live) = traces.get_mut(session_id) {
                    if live.turn_number != 0 {
                        live.sync_turn(&mut session.trace, now, true);
                        live.turn_number = 0;
                        trace_changed = true;
                    }
                }
                if store_guard(store).save_meta(&mut session).is_ok() && trace_changed {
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
                if let Some(run) = state.runs.get_mut(session_id) {
                    run.streaming = None;
                    run.tools.clear();
                    run.retry_notice = None;
                }
            });
        }
        UiEvent::RunFinished {
            session_id, messages, ..
        } => {
            let mut live = traces.remove(session_id);
            let handle = active_session_handle(hub, store, session_id);
            let trace_wire = {
                let mut session = lock_session(&handle);
                if session.messages.len() != messages.len() {
                    session.messages = messages.clone();
                    let _ = store_guard(store).save(&mut session);
                }
                session.refresh_title_from_messages();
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
        UiEvent::SessionGoalCleared { session_id, goal } => {
            let handle = active_session_handle(hub, store, session_id);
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
        UiEvent::RunFailed { session_id, .. } => {
            let mut live = traces.remove(session_id);
            let handle = active_session_handle(hub, store, session_id);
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
        UiEvent::QueueChanged {
            session_id,
            queue,
            editing,
        } => {
            let mut events = Vec::new();
            if let Some(wire) = wire {
                events.push(wire);
            }
            hub.mutate_and_send_all(events, |state| {
                let run = state
                    .runs
                    .entry(session_id.clone())
                    .or_insert_with(|| RunSnapshot {
                        session_id: session_id.clone(),
                        ..RunSnapshot::default()
                    });
                run.queue = queue.clone();
                run.editing = *editing;
            });
        }
        UiEvent::Steered { .. } => {
            // Broadcast immediately for the optimistic UI bubble; persistence happens when the
            // agent emits the injected user message in its real transcript position.
            if let Some(wire) = wire {
                hub.mutate_and_send_all(vec![wire], |_| {});
            }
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
            let applied = {
                let handle = hub
                    .active_session(session_id)
                    .unwrap_or_else(|| active_session_handle(hub, store, session_id));
                let mut session = lock_session(&handle);
                if crate::title::should_apply_auto_title(&session, title, fallback) {
                    session.title = title.clone();
                    store_guard(store).save_meta(&mut session).is_ok()
                } else {
                    false
                }
            };
            if applied {
                hub.mutate_and_send_all(vec![UiEventWire::SessionTitleUpdated {
                    session_id: session_id.clone(),
                    title: title.clone(),
                    fallback: fallback.clone(),
                }], |_state| {});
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
            before_tokens,
            after_tokens,
            error,
            auto,
            ..
        } => {
            let Some(messages) = messages else {
                if let Some(wire) = wire {
                    hub.mutate_and_send_all(vec![wire], |_| {});
                }
                return;
            };
            let new_messages = messages.clone();
            let saved = {
                let store = store_guard(store);
                let Some(mut session) = store.load(session_id) else {
                    return;
                };
                session.messages = new_messages;
                session.refresh_title_from_messages();
                if store.save(&mut session).is_err() {
                    return;
                }
                session
            };
            let updated_at = saved.updated_at;
            let wire = UiEventWire::Compacted {
                session_id: session_id.clone(),
                messages: Some(messages.clone()),
                before_tokens: *before_tokens,
                after_tokens: *after_tokens,
                updated_at,
                error: error.clone(),
                auto: *auto,
            };
            let handle = Arc::new(Mutex::new(saved));
            hub.mutate_and_send_all(vec![wire], |state| {
                state.active_sessions.insert(session_id.clone(), handle);
            });
        }
    }
}

#[derive(Clone)]
struct ServerState {
    paths: AppPaths,
    token: String,
    hub: Arc<Hub>,
    service: Arc<AgentService>,
    store: Arc<Mutex<SessionStore>>,
    shutdown: watch::Sender<bool>,
}

struct BuiltDaemon {
    endpoint: Endpoint,
    listener: std::net::TcpListener,
    state: ServerState,
    coordinator: JoinHandle<()>,
    shutdown_rx: watch::Receiver<bool>,
}

fn build_stack(paths: AppPaths, resolver: Resolver) -> Result<BuiltDaemon, String> {
    fs::create_dir_all(&paths.home).map_err(|err| format!("无法创建配置目录：{err}"))?;
    let listener = std::net::TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0)))
        .map_err(|err| format!("无法监听本地端口：{err}"))?;
    listener
        .set_nonblocking(true)
        .map_err(|err| format!("无法配置本地监听：{err}"))?;
    let port = listener
        .local_addr()
        .map_err(|err| format!("无法读取本地端口：{err}"))?
        .port();
    let token = new_token();
    let endpoint = Endpoint {
        port,
        token: token.clone(),
    };
    let hub = Arc::new(Hub::new());
    let store = SessionStore::from_paths(&paths);
    let recovered = store.recover_interrupted();
    if recovered > 0 {
        eprintln!("recovered {recovered} interrupted session(s)");
    }
    let store = Arc::new(Mutex::new(store));
    let (event_tx, mut event_rx) = mpsc::unbounded_channel::<UiEvent>();
    let notify = move |event: UiEvent| {
        let _ = event_tx.send(event);
    };
    let service = AgentService::with_resolver(paths.clone(), notify, move |config| resolver(config))
        .map_err(|err| format!("无法启动后台代理：{err}"))?;
    let service = Arc::new(service);
    let coordinator = {
        let store = store.clone();
        let hub = hub.clone();
        std::thread::Builder::new()
            .name("1z-daemon-sessions".into())
            .spawn(move || {
                let mut traces: HashMap<String, LiveTraceState> = HashMap::new();
                while let Some(event) = event_rx.blocking_recv() {
                    coordinate(&store, &hub, &mut traces, event);
                }
            })
            .map_err(|err| format!("无法启动会话线程：{err}"))?
    };
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let state = ServerState {
        paths,
        token,
        hub,
        service,
        store,
        shutdown: shutdown_tx,
    };
    Ok(BuiltDaemon {
        endpoint,
        listener,
        state,
        coordinator,
        shutdown_rx,
    })
}

async fn write_message(
    writer: &mut (impl AsyncWriteExt + Unpin),
    message: &ServerMessage,
) -> std::io::Result<()> {
    let mut line = serde_json::to_string(message).map_err(std::io::Error::other)?;
    line.push('\n');
    writer.write_all(line.as_bytes()).await?;
    writer.flush().await
}

fn lock_store(state: &ServerState) -> Result<std::sync::MutexGuard<'_, SessionStore>, String> {
    state
        .store
        .lock()
        .map_err(|_| "会话存储锁已损坏".to_string())
}

fn execute_request(state: &ServerState, request: Request) -> Result<Response, String> {
    match request {
        Request::Ping => Ok(Response::Ok),
        Request::StartRun {
            session_id,
            workspace,
            text,
            images,
            disabled_mcps,
            disabled_skills,
            rewind_to,
            model_config,
        } => {
            if state.service.is_compacting(&session_id) {
                return Err("正在压缩上下文，请稍候再发送消息".into());
            }
            let raw_config = AppConfig::load_or_default(&state.paths);
            let (session, effective_model_config) = {
                let store = lock_store(state)?;
                let mut session = store.load(&session_id).unwrap_or_else(|| {
                    let mut created = Session::new(&workspace);
                    created.id = session_id.clone();
                    created
                });
                if session.workspace.is_empty() {
                    session.workspace = workspace.to_string_lossy().to_string();
                }
                session.disabled_mcps = disabled_mcps.clone();
                session.disabled_skills = disabled_skills.clone();
                // Keep the session's remembered model choices when the run carries none
                // (legacy clients), otherwise store the client's per-session snapshot.
                let effective_model_config = if !model_config.is_empty() {
                    model_config.clone()
                } else if session.model_config.is_empty() {
                    raw_config.model_config_snapshot()
                } else {
                    session.model_config.clone()
                };
                session.model_config = effective_model_config.clone();
                let mut config = raw_config.clone();
                config.apply_session_model_config(&effective_model_config);
                session.model = config.selected_model_key();
                if let Some(keep) = rewind_to {
                    store.rewind_session(&mut session, keep)?;
                }
                store.save_meta(&mut session)?;
                (session, effective_model_config)
            };
            // Effective configuration for this run: the session's own model choices override
            // global defaults, so one session's model settings never leak into another.
            let config = {
                let mut effective = raw_config;
                effective.apply_session_model_config(&effective_model_config);
                effective
            };
            let history = session.messages.clone();
            let placeholder = RunSnapshot {
                session_id: session_id.clone(),
                ..RunSnapshot::default()
            };
            let active_session = Arc::new(Mutex::new(session));
            let sid = session_id.clone();
            state.hub.mutate(|hub_state| {
                hub_state.runs.insert(sid.clone(), placeholder);
                hub_state.active_sessions.insert(sid, active_session);
            });
            let result = state.service.start_run(RunRequest {
                session_id: session_id.clone(),
                workspace,
                history,
                text,
                images,
                config,
                model_config: effective_model_config,
                disabled_mcps,
                disabled_skills,
            });
            if let Err(err) = result {
                let sid = session_id;
                state.hub.mutate(|hub_state| {
                    hub_state.runs.remove(&sid);
                    hub_state.active_sessions.remove(&sid);
                });
                return Err(err);
            }
            Ok(Response::Ok)
        }
        Request::QueueMessage { session_id, text } => {
            state.service.queue_message(&session_id, text)?;
            Ok(Response::Ok)
        }
        Request::CancelQueued { session_id, index } => {
            state.service.cancel_queued(&session_id, index)?;
            Ok(Response::Ok)
        }
        Request::SteerQueued { session_id, index } => {
            state.service.steer_queued(&session_id, index)?;
            Ok(Response::Ok)
        }
        Request::InterruptQueued { session_id, index } => {
            state.service.interrupt_queued(&session_id, index)?;
            Ok(Response::Ok)
        }
        Request::BeginEditQueued {
            session_id,
            index,
            expected,
        } => {
            state
                .service
                .begin_edit_queued(&session_id, index, &expected)?;
            Ok(Response::Ok)
        }
        Request::CommitEditQueued {
            session_id,
            index,
            text,
        } => {
            state.service.commit_edit_queued(&session_id, index, text)?;
            Ok(Response::Ok)
        }
        Request::CancelEditQueued { session_id } => {
            state.service.cancel_edit_queued(&session_id)?;
            Ok(Response::Ok)
        }
        Request::InterruptAndSend { session_id, text } => {
            state.service.interrupt_and_send(&session_id, text)?;
            Ok(Response::Ok)
        }
        Request::Abort { session_id } => {
            state.service.abort(&session_id)?;
            Ok(Response::Ok)
        }
        Request::UpdateConfig { config } => {
            state.service.update_config(config);
            Ok(Response::Ok)
        }
        Request::SetSessionMcp {
            session_id,
            disabled_mcps,
        } => {
            let updated = {
                let store = lock_store(state)?;
                let mut session = store
                    .load(&session_id)
                    .ok_or_else(|| "会话不存在".to_string())?;
                session.disabled_mcps = disabled_mcps.clone();
                store.save_meta(&mut session)?;
                session
            };
            let _ = state.service.set_disabled_mcps(&session_id, disabled_mcps);
            let sid = session_id.clone();
            let disabled = updated.disabled_mcps.clone();
            state.hub.mutate(|hub_state| {
                if let Some(active) = hub_state.active_sessions.get(&sid) {
                    if let Ok(mut session) = active.lock() {
                        session.disabled_mcps = disabled;
                    }
                }
            });
            Ok(Response::SessionUpdated { session: updated })
        }
        Request::SetSessionSkills {
            session_id,
            disabled_skills,
        } => {
            let updated = {
                let store = lock_store(state)?;
                let mut session = store
                    .load(&session_id)
                    .ok_or_else(|| "会话不存在".to_string())?;
                session.disabled_skills = disabled_skills.clone();
                store.save_meta(&mut session)?;
                session
            };
            let _ = state.service.set_disabled_skills(&session_id, disabled_skills);
            let sid = session_id.clone();
            let disabled = updated.disabled_skills.clone();
            state.hub.mutate(|hub_state| {
                if let Some(active) = hub_state.active_sessions.get(&sid) {
                    if let Ok(mut session) = active.lock() {
                        session.disabled_skills = disabled;
                    }
                }
            });
            Ok(Response::SessionUpdated { session: updated })
        }
        Request::SetSessionModelConfig {
            session_id,
            workspace,
            model_config,
        } => {
            let updated = {
                let store = lock_store(state)?;
                let mut session = store.load(&session_id).unwrap_or_else(|| {
                    let mut created = Session::new(&workspace);
                    created.id = session_id.clone();
                    created
                });
                if session.workspace.is_empty() {
                    session.workspace = workspace.to_string_lossy().to_string();
                }
                let mut effective_config = AppConfig::load_or_default(&state.paths);
                effective_config.apply_session_model_config(&model_config);
                session.model = effective_config.selected_model_key();
                session.model_config = model_config.clone();
                store.save_meta(&mut session)?;
                session
            };
            let _ = state
                .service
                .set_session_model_config(&session_id, model_config.clone());
            let sid = session_id.clone();
            state.hub.mutate(|hub_state| {
                if let Some(active) = hub_state.active_sessions.get(&sid) {
                    if let Ok(mut session) = active.lock() {
                        session.model_config = model_config.clone();
                        session.model = updated.model.clone();
                    }
                }
            });
            Ok(Response::SessionUpdated { session: updated })
        }
        Request::DeleteSession { session_id } => {
            let _ = state.service.abort(&session_id);
            {
                let store = lock_store(state)?;
                store.delete_with_tmp(&session_id)?;
            }
            let sid = session_id;
            state.hub.mutate(|hub_state| {
                hub_state.runs.remove(&sid);
                hub_state.active_sessions.remove(&sid);
            });
            Ok(Response::Ok)
        }
        Request::RenameSession { session_id, title } => {
            let title = title.trim().to_string();
            if title.is_empty() {
                return Err("会话名称不能为空".into());
            }
            {
                let store = lock_store(state)?;
                store.rename_session(&session_id, &title)?;
            }
            let sid = session_id;
            state.hub.mutate(|hub_state| {
                if let Some(active) = hub_state.active_sessions.get(&sid) {
                    if let Ok(mut session) = active.lock() {
                        session.title = title;
                    }
                }
            });
            Ok(Response::Ok)
        }
        Request::SetSessionTags {
            session_id,
            tags,
            favorite,
        } => {
            {
                let store = lock_store(state)?;
                store.set_session_marks(&session_id, &tags, favorite)?;
            }
            let sid = session_id;
            state.hub.mutate(|hub_state| {
                if let Some(active) = hub_state.active_sessions.get(&sid) {
                    if let Ok(mut session) = active.lock() {
                        session.tags = tags.clone();
                        session.favorite = favorite;
                    }
                }
            });
            Ok(Response::Ok)
        }
        Request::ForkSession {
            session_id,
            message_index,
            kind,
        } => {
            let store = lock_store(state)?;
            let (forked, prompt) = match kind {
                ForkKind::BeforeUser => {
                    let (forked, prompt) = store.fork_before_user(&session_id, message_index)?;
                    (forked, Some(prompt))
                }
                ForkKind::AtAssistant => {
                    (store.fork_at_assistant(&session_id, message_index)?, None)
                }
                ForkKind::EditedUser { prompt } => (
                    store.fork_edited_user(&session_id, message_index, prompt)?,
                    None,
                ),
            };
            Ok(Response::Forked {
                session: forked,
                prompt,
            })
        }
        Request::ListSessions => {
            let store = lock_store(state)?;
            Ok(Response::Sessions {
                sessions: store.list(),
            })
        }
        Request::LoadSession { session_id } => {
            let store = lock_store(state)?;
            Ok(Response::Session {
                session: store.load(&session_id),
            })
        }
        Request::SetSessionGoal {
            session_id,
            workspace,
            goal,
        } => {
            let goal = goal
                .map(|goal| goal.trim().to_string())
                .filter(|goal| !goal.is_empty());
            let updated = {
                let store = lock_store(state)?;
                let mut session = store.load(&session_id).unwrap_or_else(|| {
                    let mut created = Session::new(&workspace);
                    created.id = session_id.clone();
                    created
                });
                if session.workspace.is_empty() {
                    session.workspace = workspace.to_string_lossy().to_string();
                }
                session.goal = goal.clone();
                store.save_meta(&mut session)?;
                session
            };
            let _ = state.service.set_goal(&session_id, goal.clone());
            let sid = session_id.clone();
            state.hub.mutate(|hub_state| {
                if let Some(active) = hub_state.active_sessions.get(&sid) {
                    if let Ok(mut session) = active.lock() {
                        session.goal = goal;
                    }
                }
            });
            Ok(Response::SessionUpdated { session: updated })
        }
        Request::CompactSession {
            session_id,
            instructions,
            auto,
        } => {
            if state.service.is_running(&session_id) {
                return Err("该会话正在运行中，请先停止任务再压缩上下文".into());
            }
            let session = {
                let store = lock_store(state)?;
                store
                    .load(&session_id)
                    .ok_or_else(|| "会话不存在".to_string())?
            };
            if !crate::compact::has_compactable_content(&session.messages) {
                return Err("当前会话没有可压缩的对话内容".into());
            }
            let config = AppConfig::load_or_default(&state.paths);
            // Compaction uses the session's own model choices when it has any.
            let config = {
                let mut effective = config;
                effective.apply_session_model_config(&session.model_config);
                effective
            };
            let workspace = PathBuf::from(&session.workspace);
            let disabled_mcps = session.disabled_mcps.clone();
            let goal = session.goal.clone();
            state.service.compact_session(CompactionRequest {
                session_id,
                workspace,
                messages: session.messages,
                config,
                disabled_mcps,
                goal,
                instructions: instructions
                    .map(|text| text.trim().to_string())
                    .filter(|text| !text.is_empty()),
                auto,
            })?;
            Ok(Response::Ok)
        }
        Request::Shutdown => Ok(Response::Ok),
    }
}

async fn handle_connection(stream: TcpStream, state: ServerState) -> Result<(), String> {
    let _ = stream.set_nodelay(true);
    let (read_half, mut writer) = stream.into_split();
    let mut reader = BufReader::new(read_half);
    let mut line = String::new();

    let n = reader
        .read_line(&mut line)
        .await
        .map_err(|err| format!("读取握手失败：{err}"))?;
    if n == 0 {
        return Ok(());
    }
    let hello: crate::daemon::protocol::ClientMessage =
        serde_json::from_str(line.trim_end()).map_err(|err| format!("无效消息：{err}"))?;
    let crate::daemon::protocol::ClientMessage::Hello { token, subscribe } = hello else {
        return Err("首条消息必须是 hello".into());
    };
    if token != state.token {
        let _ = write_message(
            &mut writer,
            &ServerMessage::Error {
                error: "token 无效".into(),
            },
        )
        .await;
        return Ok(());
    }
    write_message(
        &mut writer,
        &ServerMessage::Welcome {
            protocol: PROTOCOL_VERSION,
        },
    )
    .await
    .map_err(|err| format!("写入握手响应失败：{err}"))?;

    if subscribe {
        let (snapshot, mut rx) = state.hub.subscribe();
        write_message(&mut writer, &ServerMessage::Snapshot { snapshot })
            .await
            .map_err(|err| format!("写入运行快照失败：{err}"))?;
        loop {
            tokio::select! {
                received = rx.recv() => {
                    match received {
                        Ok(event) => {
                            if write_message(&mut writer, &ServerMessage::Event { event }).await.is_err() {
                                break;
                            }
                        }
                        Err(broadcast::error::RecvError::Lagged(_)) => {
                            let (snapshot, new_rx) = state.hub.subscribe();
                            rx = new_rx;
                            if write_message(&mut writer, &ServerMessage::Snapshot { snapshot }).await.is_err() {
                                break;
                            }
                        }
                        Err(broadcast::error::RecvError::Closed) => break,
                    }
                }
                peer = reader.read_u8() => {
                    // Subscription connections send nothing after hello; EOF or data ends it.
                    match peer {
                        Ok(_) => {}
                        Err(_) => break,
                    }
                }
            }
        }
    } else {
        loop {
            line.clear();
            let n = reader
                .read_line(&mut line)
                .await
                .map_err(|err| format!("读取请求失败：{err}"))?;
            if n == 0 {
                break;
            }
            let message: crate::daemon::protocol::ClientMessage = match serde_json::from_str(line.trim_end()) {
                Ok(message) => message,
                Err(err) => {
                    let _ = write_message(
                        &mut writer,
                        &ServerMessage::Error {
                            error: format!("无效消息：{err}"),
                        },
                    )
                    .await;
                    continue;
                }
            };
            let crate::daemon::protocol::ClientMessage::Request { id, request } = message else {
                let _ = write_message(
                    &mut writer,
                    &ServerMessage::Error {
                        error: "命令连接不支持 hello".into(),
                    },
                )
                .await;
                continue;
            };
            let shutdown = matches!(request, Request::Shutdown);
            let result = execute_request(&state, request);
            write_message(&mut writer, &ServerMessage::Response { id, result })
                .await
                .map_err(|err| format!("写入响应失败：{err}"))?;
            if shutdown {
                let _ = state.shutdown.send(true);
                break;
            }
        }
    }
    Ok(())
}

async fn serve_listener(
    listener: std::net::TcpListener,
    state: ServerState,
    mut shutdown: watch::Receiver<bool>,
) {
    let listener = match TcpListener::from_std(listener) {
        Ok(listener) => listener,
        Err(_) => return,
    };
    loop {
        if *shutdown.borrow() {
            break;
        }
        tokio::select! {
            changed = shutdown.changed() => {
                if changed.is_err() || *shutdown.borrow() {
                    break;
                }
            }
            accepted = listener.accept() => {
                match accepted {
                    Ok((stream, _addr)) => {
                        let state = state.clone();
                        tokio::spawn(async move {
                            let _ = handle_connection(stream, state).await;
                        });
                    }
                    Err(_) => {
                        tokio::time::sleep(Duration::from_millis(30)).await;
                    }
                }
            }
        }
    }
}

/// Handle for an in-process daemon started by [`spawn_with_resolver`]. Dropping it stops the
/// server thread; this is used by tests and embedded/headless frontends only.
pub struct DaemonGuard {
    endpoint: Endpoint,
    shutdown: watch::Sender<bool>,
    thread: Option<JoinHandle<()>>,
    cleanup: Vec<PathBuf>,
}

impl DaemonGuard {
    pub fn endpoint(&self) -> &Endpoint {
        &self.endpoint
    }
}

impl Drop for DaemonGuard {
    fn drop(&mut self) {
        let _ = self.shutdown.send(true);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
        for file in self.cleanup.drain(..) {
            let _ = fs::remove_file(file);
        }
    }
}

/// Starts the daemon server on a background thread bound to `127.0.0.1:0`.
pub fn spawn_with_resolver(
    paths: AppPaths,
    resolver: Resolver,
) -> Result<(Endpoint, DaemonGuard), String> {
    let BuiltDaemon {
        endpoint,
        listener,
        state,
        coordinator,
        shutdown_rx,
    } = build_stack(paths, resolver)?;
    let shutdown = state.shutdown.clone();
    let thread = std::thread::Builder::new()
        .name("1z-daemon-serve".into())
        .spawn(move || {
            let runtime = match tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
            {
                Ok(runtime) => runtime,
                Err(_) => return,
            };
            runtime.block_on(serve_listener(listener, state, shutdown_rx));
            drop(runtime);
            let _ = coordinator.join();
        })
        .map_err(|err| format!("无法启动后台服务线程：{err}"))?;
    Ok((
        endpoint.clone(),
        DaemonGuard {
            endpoint,
            shutdown,
            thread: Some(thread),
            cleanup: Vec::new(),
        },
    ))
}

fn acquire_lock(lock_file: &Path) -> Result<(), String> {
    if let Some(parent) = lock_file.parent() {
        fs::create_dir_all(parent).map_err(|err| format!("无法创建目录：{err}"))?;
    }
    let create = || {
        fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(lock_file)
    };
    match create() {
        Ok(mut file) => {
            use std::io::Write;
            let _ = write!(file, "{}", std::process::id());
            Ok(())
        }
        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
            // The previous owner did not answer a ping, so treat the lock as stale.
            let _ = fs::remove_file(lock_file);
            let mut file = create().map_err(|err| format!("无法获取后台服务锁：{err}"))?;
            use std::io::Write;
            let _ = write!(file, "{}", std::process::id());
            Ok(())
        }
        Err(err) => Err(format!("无法获取后台服务锁：{err}")),
    }
}

/// Runs the standalone daemon process until it receives a shutdown request (or the process is
/// terminated). Discovery files are written before serving and removed on graceful shutdown.
pub fn run_external(paths: AppPaths) -> Result<(), String> {
    if let Some(info) = read_daemon_file(&paths) {
        if super::client::ping_endpoint(&info.endpoint()) {
            println!("1z daemon 已在运行 (pid {})", info.pid);
            return Ok(());
        }
    }
    fs::create_dir_all(&paths.home).map_err(|err| format!("无法创建配置目录：{err}"))?;
    let lock_file = daemon_lock_file(&paths);
    acquire_lock(&lock_file)?;

    let built = match build_stack(paths.clone(), super::default_resolver()) {
        Ok(built) => built,
        Err(err) => {
            let _ = fs::remove_file(&lock_file);
            return Err(err);
        }
    };
    let BuiltDaemon {
        endpoint,
        listener,
        state,
        coordinator,
        shutdown_rx,
    } = built;
    let info = DaemonFile {
        pid: std::process::id(),
        port: endpoint.port,
        token: endpoint.token.clone(),
        protocol: PROTOCOL_VERSION,
    };
    if let Err(err) = write_daemon_file(&paths, &info) {
        let _ = fs::remove_file(&lock_file);
        return Err(err);
    }
    println!("1z daemon listening on 127.0.0.1:{} (pid {})", endpoint.port, std::process::id());
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .map_err(|err| format!("无法启动后台服务运行时：{err}"))?;
    runtime.block_on(serve_listener(listener, state, shutdown_rx));
    drop(runtime);
    let _ = coordinator.join();
    // Remove the lock before the discovery file so a restarting client that waits for
    // `daemon.json` to disappear never races with the old process's lock cleanup.
    let _ = fs::remove_file(&lock_file);
    let _ = fs::remove_file(daemon_file(&paths));
    Ok(())
}
