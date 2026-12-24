//! Apply daemon snapshots, agent events and incremental transcript updates.

use super::{
    content_blocks_text, tool_result_text, AppEvent, McpProbeState, OnezApp, Page, RunUi,
    ToolStatus, ToolUi,
};
use cpui::Ui;
use onez_core::agent::UiEvent;
use onez_core::daemon::{DaemonSnapshot, ToolStatusWire};
use onez_core::types::{AgentEvent, AgentMessage};
use onez_core::util;

impl OnezApp {
    pub(super) fn ensure_service(&mut self, ui: &mut Ui) {
        if let Ok(mut slot) = self.waker.lock() {
            *slot = Some(ui.waker());
        }
    }

    pub(super) fn drain_events(&mut self) {
        let events: Vec<AppEvent> = match self.events.lock() {
            Ok(mut queue) => queue.drain(..).collect(),
            Err(_) => Vec::new(),
        };
        for event in events {
            match event {
                AppEvent::Snapshot(snapshot) => self.apply_snapshot(snapshot),
                AppEvent::Ui(event) => self.handle_event(event),
                AppEvent::DaemonRestartDone => self.finish_pending_daemon_restart(),
                AppEvent::McpProbed { generation, result } => {
                    self.on_mcp_probed(generation, result);
                }
                AppEvent::McpAuthUrl {
                    generation,
                    server_id,
                    url,
                } => {
                    self.on_mcp_auth_url(generation, server_id, url);
                }
                AppEvent::McpAuthFinished {
                    generation,
                    server_id,
                    result,
                } => {
                    self.on_mcp_auth_finished(generation, server_id, result);
                }
            }
        }
    }

    fn on_mcp_probed(&mut self, generation: u64, result: onez_core::mcp::McpProbeResult) {
        let Some(entry) = self.mcp_probes.get_mut(&result.server_id) else {
            return;
        };
        if entry.generation != generation {
            return;
        }
        entry.state = match result.error {
            Some(error) if result.auth_required => McpProbeState::AuthRequired {
                error,
                resource_metadata: result.resource_metadata,
                latency_ms: result.latency_ms,
            },
            Some(error) => McpProbeState::Failed {
                error,
                latency_ms: result.latency_ms,
            },
            None => McpProbeState::Ready {
                tools: result.tools,
                latency_ms: result.latency_ms,
            },
        };
    }

    fn on_mcp_auth_url(&mut self, generation: u64, server_id: String, url: String) {
        let Some(entry) = self.mcp_probes.get_mut(&server_id) else {
            return;
        };
        if entry.generation != generation {
            return;
        }
        entry.state = McpProbeState::Authorizing {
            authorize_url: Some(url),
        };
    }

    fn on_mcp_auth_finished(
        &mut self,
        generation: u64,
        server_id: String,
        result: Result<(), String>,
    ) {
        let Some(config) = self
            .mcp_probes
            .get(&server_id)
            .filter(|entry| entry.generation == generation)
            .map(|entry| entry.config.clone())
        else {
            return;
        };
        self.mcp_auth_handles.remove(&server_id);
        match result {
            Ok(()) => {
                self.pending_toast =
                    Some(format!("MCP 服务 \"{server_id}\" 授权成功，正在检测工具…"));
                self.probe_mcp_servers(vec![(server_id, config)], true);
            }
            Err(error) => {
                if let Some(entry) = self.mcp_probes.get_mut(&server_id) {
                    if entry.generation == generation {
                        entry.state = McpProbeState::AuthRequired {
                            error,
                            resource_metadata: None,
                            latency_ms: 0,
                        };
                    }
                }
            }
        }
    }

    fn apply_snapshot(&mut self, snapshot: DaemonSnapshot) {
        if let Some(current) = self.session.as_mut() {
            if let Some(live) = snapshot
                .active_sessions
                .iter()
                .find(|session| session.id == current.id)
            {
                *current = live.clone();
                self.changes_cache = None;
            }
        }
        for run in snapshot.runs {
            let tools = run
                .tools
                .into_iter()
                .map(|(id, tool)| {
                    let status = match tool.status {
                        ToolStatusWire::Running => ToolStatus::Running,
                        ToolStatusWire::Done => ToolStatus::Done,
                        ToolStatusWire::Error => ToolStatus::Error,
                    };
                    (
                        id,
                        ToolUi {
                            name: tool.name,
                            args: tool.args,
                            status,
                            output: tool.output,
                        },
                    )
                })
                .collect();
            self.runs.insert(
                run.session_id,
                RunUi {
                    streaming: run.streaming,
                    tools,
                    pending_steers: run.pending_steers,
                    retry_notice: run.retry_notice,
                    pending_question: run.pending_question,
                    ..RunUi::default()
                },
            );
        }
        self.sync_question_drafts();
        self.refresh_summaries();
    }

    fn handle_event(&mut self, event: UiEvent) {
        match event {
            UiEvent::TurnStarted { session_id, text } => self.on_turn_started(&session_id, &text),
            UiEvent::Agent { session_id, event } => self.on_agent_event(&session_id, event),
            UiEvent::TurnSettled {
                session_id,
                messages,
                aborted,
                error,
            } => {
                if let Some(run) = self.runs.get_mut(&session_id) {
                    run.streaming = None;
                    run.tools.clear();
                    run.retry_notice = None;
                    run.pending_question = None;
                    if aborted || error.is_some() {
                        run.pending_steers.clear();
                    } else {
                        run.pending_steers
                            .retain(|pending| !messages.iter().any(|m| m == pending));
                    }
                }
                self.question_drafts.remove(&session_id);
                self.question_submitting.remove(&session_id);
                if let Some(err) = error {
                    self.run_errors.insert(session_id.clone(), err);
                } else {
                    self.run_errors.remove(&session_id);
                }
                self.apply_messages(&session_id, messages);
            }
            UiEvent::RunFinished {
                session_id,
                messages,
                aborted,
                error,
            } => {
                let failed = error.is_some();
                if let Some(err) = error {
                    self.run_errors.insert(session_id.clone(), err);
                }
                let visible = self.page == Page::Task
                    && self.window_focused
                    && self
                        .session
                        .as_ref()
                        .is_some_and(|session| session.id == session_id);
                if failed || aborted || visible {
                    self.completed_unread.remove(&session_id);
                } else {
                    self.completed_unread.insert(session_id.clone());
                }
                self.apply_messages(&session_id, messages);
                self.runs.remove(&session_id);
                self.question_drafts.remove(&session_id);
                self.question_submitting.remove(&session_id);
                self.maybe_auto_compact();
            }
            UiEvent::SessionGoalCleared { session_id, goal } => {
                if let Some(session) = self.session.as_mut() {
                    if session.id == session_id && session.goal.as_deref() == Some(goal.as_str()) {
                        session.goal = None;
                        self.pending_toast = Some(format!(
                            "会话目标已完成，已自动清除：{}",
                            util::truncate_chars(&goal, 60)
                        ));
                        self.refresh_summaries();
                    }
                }
            }
            UiEvent::ModeStateChanged { session_id, state } => {
                if let Some(session) = self.session.as_mut() {
                    if session.id == session_id {
                        // A new snapshot changes what the Changes panel compares against.
                        if session.mode_state.checkpoint != state.checkpoint {
                            self.changes_cache = None;
                        }
                        session.mode_state = state;
                    }
                }
            }
            UiEvent::TodosUpdated { session_id, todos } => {
                if let Some(session) = self.session.as_mut() {
                    if session.id == session_id {
                        session.todos = todos;
                    }
                }
            }
            UiEvent::RunFailed { session_id, error } => {
                self.runs.remove(&session_id);
                self.question_drafts.remove(&session_id);
                self.question_submitting.remove(&session_id);
                self.run_errors.insert(session_id, error);
            }
            UiEvent::QuestionRequested {
                session_id,
                request,
            } => {
                self.question_drafts.insert(
                    session_id.clone(),
                    super::QuestionDraft::from_request(&request),
                );
                self.question_submitting.remove(&session_id);
                self.runs.entry(session_id).or_default().pending_question = Some(request);
            }
            UiEvent::QuestionResolved {
                session_id,
                question_id,
                ..
            } => {
                let matches = self
                    .runs
                    .get(&session_id)
                    .and_then(|run| run.pending_question.as_ref())
                    .is_some_and(|pending| pending.question_id == question_id);
                if matches {
                    if let Some(run) = self.runs.get_mut(&session_id) {
                        run.pending_question = None;
                    }
                    self.question_drafts.remove(&session_id);
                    self.question_submitting.remove(&session_id);
                }
            }
            UiEvent::Steered {
                session_id,
                message,
            } => {
                self.runs
                    .entry(session_id)
                    .or_default()
                    .pending_steers
                    .push(message);
            }
            UiEvent::MemoryChanged => {
                self.reload_context();
                self.pending_toast = Some("记忆已更新".into());
            }
            UiEvent::TraceUpdated {
                session_id,
                trace,
                updated_at,
            } => {
                if let Some(session) = self.session.as_mut() {
                    if session.id == session_id {
                        session.trace = trace;
                        session.updated_at = updated_at;
                    }
                }
            }
            UiEvent::SessionTitleUpdated {
                session_id,
                title,
                fallback,
            } => {
                if let Some(session) = self.session.as_mut() {
                    if session.id == *session_id
                        && onez_core::title::should_apply_auto_title(session, &title, &fallback)
                    {
                        session.title = title.clone();
                    }
                }
                self.refresh_summaries();
            }
            UiEvent::CompactionStarted { session_id, auto } => {
                self.compacting.insert(session_id.clone());
                if auto {
                    self.auto_compacting.insert(session_id);
                    self.pending_toast = Some(format!(
                        "上下文达到 {}% 阈值，正在自动压缩上下文…",
                        onez_core::compact::AUTO_COMPACT_THRESHOLD_PERCENT
                    ));
                }
            }
            UiEvent::Compacted {
                session_id,
                messages,
                before_tokens,
                after_tokens,
                updated_at,
                error,
                auto,
            } => {
                self.compacting.remove(&session_id);
                self.auto_compacting.remove(&session_id);
                if let Some(err) = error {
                    self.pending_toast = Some(if auto {
                        format!("自动压缩上下文失败：{err}；本轮将按预算裁剪较早消息继续")
                    } else {
                        format!("压缩上下文失败：{err}")
                    });
                    return;
                }
                let Some(messages) = messages else {
                    return;
                };
                let mut applied = false;
                if let Some(session) = self.session.as_mut() {
                    if session.id == session_id {
                        session.messages = messages;
                        session.refresh_title_from_messages();
                        if updated_at > 0 {
                            session.updated_at = updated_at;
                        }
                        applied = true;
                    }
                }
                if applied {
                    // Prefer the persisted copy so trace baselines and timestamps stay in sync.
                    if let Some(saved) = self.store.load(&session_id) {
                        if let Some(session) = self.session.as_mut() {
                            if session.id == session_id {
                                *session = saved;
                            }
                        }
                    }
                    self.changes_cache = None;
                    self.edit_message_index = None;
                    self.pending_toast = Some(if auto {
                        format!(
                            "已自动压缩上下文（超过 {}% 阈值）：{} → {} tokens",
                            onez_core::compact::AUTO_COMPACT_THRESHOLD_PERCENT,
                            util::format_token_count(before_tokens),
                            util::format_token_count(after_tokens)
                        )
                    } else {
                        format!(
                            "已压缩上下文：{} → {} tokens",
                            util::format_token_count(before_tokens),
                            util::format_token_count(after_tokens)
                        )
                    });
                }
                self.refresh_summaries();
            }
        }
    }

    fn on_turn_started(&mut self, session_id: &str, text: &str) {
        self.run_errors.remove(session_id);
        let active = self
            .session
            .as_ref()
            .is_some_and(|session| session.id == session_id);
        if !active {
            return;
        }
        let model = if self.session.is_some() {
            self.selected_model_key()
        } else {
            None
        };
        if let Some(session) = self.session.as_mut() {
            let title = if text.trim().is_empty() {
                "图片"
            } else {
                text
            };
            session.ensure_title(title);
            if model.is_some() {
                session.model = model;
            }
        }
        self.refresh_summaries();
    }

    fn apply_messages(&mut self, session_id: &str, messages: Vec<AgentMessage>) {
        if self
            .session
            .as_ref()
            .is_some_and(|session| session.id == session_id)
        {
            self.changes_cache = None;
            self.rolled_back_paths.clear();
            let model = self.selected_model_key();
            if let Some(session) = self.session.as_mut() {
                session.messages = messages;
                session.refresh_title_from_messages();
                if model.is_some() {
                    session.model = model;
                }
            }
        }
        self.refresh_summaries();
    }

    fn on_agent_event(&mut self, session_id: &str, event: AgentEvent) {
        if let AgentEvent::MessageEnd {
            message: message @ AgentMessage::User(_),
            ..
        } = &event
        {
            if let Some(run) = self.runs.get_mut(session_id) {
                if let Some(pos) = run.pending_steers.iter().position(|m| m == message) {
                    run.pending_steers.remove(pos);
                }
            }
        }
        let active = self
            .session
            .as_ref()
            .is_some_and(|session| session.id == session_id);
        if !active {
            return;
        }
        match event {
            AgentEvent::TurnStart => {
                if let Some(run) = self.runs.get_mut(session_id) {
                    run.begin_model_stream(util::now_ms());
                }
            }
            AgentEvent::RetryScheduled {
                attempt,
                max_retries,
                delay_ms,
                error,
            } => {
                if let Some(run) = self.runs.get_mut(session_id) {
                    run.finish_model_stream();
                    run.retry_notice = Some(format!(
                        "请求失败，{:.1} 秒后重试（{attempt}/{max_retries}）：{error}",
                        delay_ms as f64 / 1000.0
                    ));
                }
            }
            AgentEvent::MessageStart { message, .. } => {
                if let Some(run) = self.runs.get_mut(session_id) {
                    run.retry_notice = None;
                    if let AgentMessage::Assistant(assistant) = &message {
                        run.begin_model_stream(util::now_ms());
                        run.streaming = Some((**assistant).clone());
                    }
                }
            }
            AgentEvent::MessageUpdate { message, .. } => {
                if let Some(run) = self.runs.get_mut(session_id) {
                    run.retry_notice = None;
                    run.record_stream_update(&message, util::now_ms());
                    run.streaming = Some((*message).clone());
                }
            }
            AgentEvent::MessageEnd { message, .. } => match message {
                AgentMessage::Assistant(assistant) => {
                    if let Some(run) = self.runs.get_mut(session_id) {
                        run.streaming = None;
                        run.finish_model_stream();
                    }
                    if let Some(session) = self.session.as_mut() {
                        session.messages.push(AgentMessage::Assistant(assistant));
                    }
                }
                AgentMessage::ToolResult(result) => {
                    if let Some(run) = self.runs.get_mut(session_id) {
                        if let Some(tool) = run.tools.get_mut(&result.tool_call_id) {
                            tool.status = if result.is_error {
                                ToolStatus::Error
                            } else {
                                ToolStatus::Done
                            };
                            if tool.output.is_empty() {
                                tool.output = content_blocks_text(&result.content);
                            }
                        }
                        run.refresh_tool_phase();
                    }
                    if let Some(session) = self.session.as_mut() {
                        session.messages.push(AgentMessage::ToolResult(result));
                    }
                }
                AgentMessage::User(user) => {
                    if let Some(session) = self.session.as_mut() {
                        session.messages.push(AgentMessage::User(user));
                        session.refresh_title_from_messages();
                    }
                }
                AgentMessage::Custom(_) => {}
            },
            AgentEvent::ToolExecutionStart {
                tool_call_id,
                tool_name,
                args,
            } => {
                if let Some(run) = self.runs.get_mut(session_id) {
                    run.begin_tool_phase(util::now_ms());
                    run.tools.insert(
                        tool_call_id,
                        ToolUi {
                            name: tool_name,
                            args,
                            status: ToolStatus::Running,
                            output: String::new(),
                        },
                    );
                }
            }
            AgentEvent::ToolExecutionUpdate {
                tool_call_id,
                partial_result,
                ..
            } => {
                if let Some(run) = self.runs.get_mut(session_id) {
                    if let Some(tool) = run.tools.get_mut(&tool_call_id) {
                        let text = tool_result_text(&partial_result);
                        if !text.is_empty() {
                            tool.output = text;
                        }
                    }
                }
            }
            AgentEvent::ToolExecutionEnd {
                tool_call_id,
                tool_name,
                result,
                is_error,
            } => {
                if let Some(run) = self.runs.get_mut(session_id) {
                    let entry = run.tools.entry(tool_call_id).or_insert_with(|| ToolUi {
                        name: tool_name,
                        args: serde_json::Value::Null,
                        status: ToolStatus::Running,
                        output: String::new(),
                    });
                    entry.status = if is_error {
                        ToolStatus::Error
                    } else {
                        ToolStatus::Done
                    };
                    let text = tool_result_text(&result);
                    if !text.is_empty() {
                        entry.output = text;
                    }
                    run.refresh_tool_phase();
                }
            }
            AgentEvent::AgentStart | AgentEvent::TurnEnd { .. } | AgentEvent::AgentEnd { .. } => {}
        }
    }
}
