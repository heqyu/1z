//! Trace tab, timeline projection and event filtering.

use super::{card_style, dot, hairline, hint, inspector_ghost_button, segmented_bar, stat_block};
use crate::app::{content_blocks_text, find_tool_result, OnezApp, RunUi, ToolStatus, TraceFilter};
use crate::theme;
use cpui::{CursorIcon, IconName, Style, Theme, Ui};
use onez_core::session::{self, Session};
use onez_core::trace;
use onez_core::types::{AgentMessage, Content};
use onez_core::util;

#[derive(Clone)]
struct TraceTurnView {
    index: usize,
    prompt: String,
    events: Vec<TraceEventView>,
}

#[derive(Clone)]
struct TraceEventView {
    id: String,
    kind: TraceEventKind,
    title: String,
    detail: String,
    body: String,
    failed: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TraceEventKind {
    Thinking,
    Tool,
}

impl OnezApp {
    pub(super) fn inspector_trace(&mut self, ui: &mut Ui) {
        let t = ui.theme();
        let Some(session) = self.session.clone() else {
            hint(
                ui,
                "开始一个任务后，这里会显示本次会话的耗时、Token 与工具调用等轨迹。",
            );
            return;
        };
        let live = self.active_running();
        let summary =
            trace::summarize_session(&session, if live { Some(util::now_ms()) } else { None });
        let run = self.runs.get(&session.id);
        let timeline = build_trace_timeline(&session, run);
        let total_events: usize = timeline.iter().map(|turn| turn.events.len()).sum();
        let thinking_count = timeline
            .iter()
            .flat_map(|turn| turn.events.iter())
            .filter(|event| event.kind == TraceEventKind::Thinking)
            .count();
        let tool_count = total_events.saturating_sub(thinking_count);
        let failure_count = timeline
            .iter()
            .flat_map(|turn| turn.events.iter())
            .filter(|event| event.failed)
            .count();

        let mut filter = self.trace_filter;
        let mut query = self.trace_query.clone();
        let mut expanded = self.trace_expanded.clone();
        let mut turn_open = self.trace_turn_open.clone();
        let mut toggle_event: Option<String> = None;
        let mut toggle_turn: Option<(usize, bool)> = None;

        // Summary panel.
        ui.container(card_style(&t)).children(|ui| {
            ui.row().w_fill().items_center().gap(8).children(|ui| {
                ui.text(trace::format_elapsed_ms(summary.total_ms))
                    .text_size(18.0)
                    .font_semibold();
                ui.text(format!(
                    "开始于 {} · 共 {} 轮",
                    trace::format_started_at(summary.started_at),
                    summary.turns
                ))
                .text_size(11.5)
                .muted()
                .truncate();
            });
            let total = summary.total_ms.max(1);
            let model = summary.model_ms.unwrap_or(0);
            let tool = summary.tool_ms.unwrap_or(0);
            let other = summary.total_ms.saturating_sub(model).saturating_sub(tool);
            let segments = [
                (
                    model as f64 / total as f64,
                    t.success,
                    "模型",
                    model,
                    "模型请求与流式生成耗时",
                ),
                (
                    tool as f64 / total as f64,
                    t.warning,
                    "工具",
                    tool,
                    "本地工具与 MCP 执行耗时",
                ),
                (
                    other as f64 / total as f64,
                    t.muted_foreground,
                    "其他",
                    other,
                    "非模型/工具耗时：上下文组装、工作区快照、落盘、重试退避及轮次切换间隙；未记录轨迹的旧会话也会归入此处",
                ),
            ];
            segmented_bar(
                ui,
                7.0,
                &segments
                    .iter()
                    .map(|(fraction, color, _, _, _)| (*fraction, *color))
                    .collect::<Vec<_>>(),
            );
            ui.flow().w_fill().gap(10).children(|ui| {
                for (_, color, label, value, tip) in &segments {
                    let (_, item) = ui
                        .container(Style::row().gap(4).items_center())
                        .children_with_response(|ui| {
                            dot(ui, *color);
                            ui.text(*label).text_size(11.0).muted();
                            ui.text(trace::format_elapsed_ms(*value))
                                .text_size(11.0)
                                .muted();
                        });
                    ui.tooltip(&item, *tip);
                }
            });
            hairline(ui, &t);
            ui.row().w_fill().gap(6).items_start().children(|ui| {
                stat_block(
                    ui,
                    "首字延迟",
                    &summary
                        .first_token_ms
                        .map(trace::format_elapsed_ms)
                        .unwrap_or_else(|| "—".into()),
                    None,
                );
                stat_block(
                    ui,
                    "输出速率",
                    &summary
                        .avg_output_tps
                        .map(trace::format_output_tps)
                        .unwrap_or_else(|| "—".into()),
                    None,
                );
                stat_block(ui, "模型调用", &format!("{} 次", summary.model_calls), None);
            });
            ui.row().w_fill().gap(6).items_start().children(|ui| {
                stat_block(
                    ui,
                    "输入",
                    &util::format_token_count(summary.input_tokens),
                    None,
                );
                stat_block(
                    ui,
                    "输出",
                    &util::format_token_count(summary.output_tokens),
                    None,
                );
                stat_block(ui, "工具调用", &format!("{} 次", summary.tool_calls), None);
            });
        });

        // Filter chips + search.
        ui.row().w_fill().items_center().gap(4).children(|ui| {
            if filter_chip(
                ui,
                "全部",
                total_events as u32,
                filter == TraceFilter::All,
                false,
            ) {
                filter = TraceFilter::All;
            }
            if filter_chip(
                ui,
                "思考",
                thinking_count as u32,
                filter == TraceFilter::Thinking,
                false,
            ) {
                filter = TraceFilter::Thinking;
            }
            if filter_chip(
                ui,
                "工具",
                tool_count as u32,
                filter == TraceFilter::Tool,
                false,
            ) {
                filter = TraceFilter::Tool;
            }
            if filter_chip(
                ui,
                "失败",
                failure_count as u32,
                filter == TraceFilter::Failed,
                failure_count > 0,
            ) {
                filter = TraceFilter::Failed;
            }
            ui.spacer();
            ui.text_input(&mut query)
                .small()
                .placeholder("搜索")
                .aria_label("搜索轨迹")
                .icon(IconName::Search)
                .w(110.0);
        });

        let needle = query.trim().to_lowercase();
        let visible_ids: Vec<String> = timeline
            .iter()
            .flat_map(|turn| turn.events.iter())
            .filter(|event| {
                trace_event_matches(
                    event,
                    turn_prompt(&timeline, event, &session),
                    filter,
                    &needle,
                )
            })
            .map(|event| event.id.clone())
            .collect();
        let latest_visible_turn = timeline
            .iter()
            .filter(|turn| {
                turn.events
                    .iter()
                    .any(|event| trace_event_matches(event, &turn.prompt, filter, &needle))
            })
            .map(|turn| turn.index)
            .max();
        let all_expanded =
            !visible_ids.is_empty() && visible_ids.iter().all(|id| expanded.contains(id));
        if !visible_ids.is_empty() {
            ui.row()
                .w_fill()
                .items_center()
                .justify_end()
                .children(|ui| {
                    if inspector_ghost_button(
                        ui,
                        if all_expanded {
                            "全部收起"
                        } else {
                            "全部展开"
                        },
                    ) {
                        if all_expanded {
                            for id in &visible_ids {
                                expanded.remove(id);
                            }
                        } else {
                            for id in &visible_ids {
                                expanded.insert(id.clone());
                            }
                        }
                    }
                });
        }

        let mut shown = 0usize;
        let mut ordered_turns: Vec<&TraceTurnView> = timeline.iter().collect();
        ordered_turns.sort_by_key(|turn| std::cmp::Reverse(turn.index));
        for turn in ordered_turns {
            let events: Vec<&TraceEventView> = turn
                .events
                .iter()
                .filter(|event| trace_event_matches(event, &turn.prompt, filter, &needle))
                .collect();
            if events.is_empty() {
                continue;
            }
            shown += events.len();
            let open = turn_open
                .get(&turn.index)
                .copied()
                .unwrap_or(Some(turn.index) == latest_visible_turn);
            ui.column().w_fill().gap(4).children(|ui| {
                let (_, header) = ui
                    .container(
                        Style::row()
                            .w_fill()
                            .h(28)
                            .px(4)
                            .gap(6)
                            .items_center()
                            .rounded(7)
                            .bg(theme::transparent()),
                    )
                    .hover(|s| s.bg(t.muted))
                    .children_with_response(|ui| {
                        ui.icon(if open {
                            IconName::ChevronDown
                        } else {
                            IconName::ChevronRight
                        })
                        .size(13)
                        .text_color(t.muted_foreground);
                        ui.text(format!("第 {} 轮", turn.index))
                            .text_size(12.0)
                            .font_semibold();
                        ui.text(util::truncate_chars(
                            &turn.prompt.split_whitespace().collect::<Vec<_>>().join(" "),
                            42,
                        ))
                        .text_size(12.0)
                        .muted()
                        .w_fill()
                        .truncate();
                        let turn_calls = turn
                            .events
                            .iter()
                            .filter(|event| event.kind == TraceEventKind::Tool)
                            .count();
                        ui.text(format!("{} 次调用", turn_calls))
                            .text_size(11.0)
                            .muted();
                        ui.text(format!("{} 个事件", events.len()))
                            .text_size(11.0)
                            .muted();
                    });
                if header.hovered() {
                    ui.set_cursor(CursorIcon::Pointer);
                }
                ui.tooltip(&header, if open { "收起本轮" } else { "展开本轮" });
                if header.clicked() {
                    toggle_turn = Some((turn.index, !open));
                }
                if !open {
                    return;
                }
                ui.container(
                    Style::column()
                        .w_fill()
                        .gap(2)
                        .bg(t.surface)
                        .border(1, t.border)
                        .rounded(12)
                        .px(6)
                        .py(6),
                )
                .children(|ui| {
                    for event in events {
                        let open = expanded.contains(&event.id);
                        let clicked = trace_event_row(ui, &t, event, open);
                        if clicked {
                            toggle_event = Some(event.id.clone());
                        }
                        if open {
                            trace_event_body(ui, &t, event);
                        }
                    }
                });
            });
        }
        if shown == 0 {
            if total_events == 0 {
                hint(
                    ui,
                    "本次会话还没有运行轨迹。发送消息后会在这里记录思考、工具调用与输出。",
                );
            } else {
                hint(ui, "没有匹配的轨迹事件。");
            }
        }
        if !summary.recorded && total_events > 0 {
            hint(
                ui,
                "该会话创建于轨迹计时启用前：这里还原了对话记录中的思考与工具事件，模型/工具耗时将在新对话中记录。",
            );
        }

        self.trace_filter = filter;
        self.trace_query = query;
        if let Some(id) = toggle_event {
            if !expanded.remove(&id) {
                expanded.insert(id);
            }
        }
        if let Some((index, open)) = toggle_turn {
            turn_open.insert(index, open);
        }
        self.trace_expanded = expanded;
        self.trace_turn_open = turn_open;
    }
}

fn filter_chip(ui: &mut Ui, label: &str, count: u32, selected: bool, danger: bool) -> bool {
    let t = ui.theme();
    let (_, resp) = ui
        .container(
            Style::row()
                .h(26)
                .px(8)
                .gap(4)
                .items_center()
                .rounded(7)
                .bg(if selected {
                    t.foreground
                } else {
                    theme::transparent()
                }),
        )
        .hover(|s| if selected { s } else { s.bg(t.muted) })
        .children_with_response(|ui| {
            ui.text(label)
                .text_size(12.0)
                .font_medium()
                .text_color(if selected {
                    t.background
                } else {
                    t.secondary_foreground
                });
            if count > 0 {
                ui.text(format_args!("{count}"))
                    .text_size(10.5)
                    .text_color(if selected {
                        t.background.mix(t.foreground, 0.3)
                    } else if danger {
                        t.danger
                    } else {
                        t.muted_foreground
                    });
            }
        });
    if resp.hovered() {
        ui.set_cursor(CursorIcon::Pointer);
    }
    resp.clicked()
}

fn trace_event_row(ui: &mut Ui, t: &Theme, event: &TraceEventView, open: bool) -> bool {
    let (icon, color) = match event.kind {
        TraceEventKind::Thinking => (IconName::Lightbulb, t.warning),
        TraceEventKind::Tool if event.failed => (IconName::Warning, t.danger),
        TraceEventKind::Tool => (IconName::AngleBrackets, t.muted_foreground),
    };
    let (_, resp) = ui
        .container(
            Style::row()
                .w_fill()
                .px(6)
                .py(5)
                .gap(7)
                .items_start()
                .rounded(8)
                .bg(theme::transparent()),
        )
        .hover(|s| s.bg(t.muted))
        .children_with_response(|ui| {
            ui.container(
                Style::row()
                    .size(20.0, 20.0)
                    .center()
                    .rounded(6)
                    .bg(theme::soft(t, color)),
            )
            .children(|ui| {
                ui.icon(icon).size(12).text_color(color);
            });
            ui.text(&event.title)
                .text_size(12.5)
                .text_color(if event.failed {
                    t.danger
                } else {
                    t.secondary_foreground
                })
                .w_fill()
                .truncate();
            ui.icon(if open {
                IconName::ChevronDown
            } else {
                IconName::ChevronRight
            })
            .size(12)
            .text_color(t.muted_foreground);
        });
    if resp.hovered() {
        ui.set_cursor(CursorIcon::Pointer);
    }
    resp.clicked()
}

fn trace_event_body(ui: &mut Ui, t: &Theme, event: &TraceEventView) {
    ui.container(Style::column().w_fill().pl(33).pr(8).pb(6).gap(4))
        .children(|ui| match event.kind {
            TraceEventKind::Thinking => {
                ui.text(&event.body)
                    .text_size(12.0)
                    .muted()
                    .line_height(19.0)
                    .selectable()
                    .w_fill();
            }
            TraceEventKind::Tool => {
                ui.container(
                    Style::column()
                        .w_fill()
                        .gap(4)
                        .bg(theme::code_bg(t))
                        .border(1, t.border)
                        .rounded(8)
                        .px(8)
                        .py(6),
                )
                .children(|ui| {
                    ui.row().w_fill().items_center().children(|ui| {
                        ui.text("输出").text_size(11.0).muted().font_medium();
                        ui.spacer();
                        if inspector_ghost_button(ui, "复制") {
                            ui.copy_text(&event.body);
                            ui.toast("已复制工具输出");
                        }
                    });
                    let body = if event.body.trim().is_empty() {
                        if event.detail.trim().is_empty() {
                            "（无输出）".to_string()
                        } else {
                            event.detail.clone()
                        }
                    } else {
                        util::truncate_chars(event.body.trim(), 4000)
                    };
                    ui.text(&body)
                        .mono()
                        .text_size(11.5)
                        .line_height(17.0)
                        .text_color(if event.failed {
                            t.danger
                        } else {
                            t.muted_foreground
                        })
                        .selectable()
                        .w_fill();
                });
            }
        });
}

// ---- trace timeline helpers -------------------------------------------------------------

pub(super) fn trace_counts(session: &Session) -> (u32, u32) {
    let timeline = build_trace_timeline(session, None);
    let total = timeline.iter().map(|turn| turn.events.len()).sum::<usize>() as u32;
    let failures = timeline
        .iter()
        .flat_map(|turn| turn.events.iter())
        .filter(|event| event.failed)
        .count() as u32;
    (total, failures)
}

fn build_trace_timeline(session: &Session, live: Option<&RunUi>) -> Vec<TraceTurnView> {
    let mut turns: Vec<TraceTurnView> = Vec::new();
    let mut counter = 0usize;
    let mut next_id = || {
        let id = format!("trace:{counter}");
        counter += 1;
        id
    };
    let mut current_turn = 0usize;
    for (index, message) in session.messages.iter().enumerate() {
        match message {
            AgentMessage::User(user) => {
                current_turn += 1;
                turns.push(TraceTurnView {
                    index: current_turn,
                    prompt: session::user_message_display_text(user),
                    events: Vec::new(),
                });
            }
            AgentMessage::Assistant(assistant) => {
                if turns.last().is_none_or(|turn| turn.index != current_turn) {
                    turns.push(TraceTurnView {
                        index: current_turn.max(1),
                        prompt: String::new(),
                        events: Vec::new(),
                    });
                }
                let turn = turns.last_mut().expect("turn exists");
                for block in &assistant.content {
                    match block {
                        Content::Thinking(thinking) => {
                            let body = thinking.thinking.trim();
                            if body.is_empty() {
                                continue;
                            }
                            let title = trace_title(body);
                            turn.events.push(TraceEventView {
                                id: next_id(),
                                kind: TraceEventKind::Thinking,
                                title,
                                detail: String::new(),
                                body: body.to_string(),
                                failed: false,
                            });
                        }
                        Content::ToolCall(call) => {
                            let label = crate::app::tool_label_owned(&call.name);
                            let summary = crate::app::tool_summary(&call.name, &call.arguments);
                            let title = if summary.trim().is_empty() {
                                label
                            } else {
                                format!("{label} {}", summary.trim())
                            };
                            let result = find_tool_result(&session.messages, index + 1, &call.id);
                            let failed = result.is_some_and(|result| result.is_error);
                            let body = result
                                .map(|result| content_blocks_text(&result.content))
                                .unwrap_or_default();
                            turn.events.push(TraceEventView {
                                id: call.id.clone(),
                                kind: TraceEventKind::Tool,
                                title: util::truncate_chars(title.trim(), 140),
                                detail: util::truncate_chars(
                                    &serde_json::to_string_pretty(&call.arguments)
                                        .unwrap_or_default(),
                                    1200,
                                ),
                                body,
                                failed,
                            });
                        }
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }
    // Live streaming content of a running turn.
    if let Some(run) = live {
        if let Some(streaming) = &run.streaming {
            if turns.is_empty() {
                turns.push(TraceTurnView {
                    index: 1,
                    prompt: String::new(),
                    events: Vec::new(),
                });
            }
            let turn = turns.last_mut().expect("turn exists");
            for block in &streaming.content {
                match block {
                    Content::Thinking(thinking) => {
                        let body = thinking.thinking.trim();
                        if body.is_empty() {
                            continue;
                        }
                        turn.events.push(TraceEventView {
                            id: next_id(),
                            kind: TraceEventKind::Thinking,
                            title: trace_title(body),
                            detail: String::new(),
                            body: body.to_string(),
                            failed: false,
                        });
                    }
                    Content::ToolCall(call) => {
                        let label = crate::app::tool_label_owned(&call.name);
                        let summary = crate::app::tool_summary(&call.name, &call.arguments);
                        let title = if summary.trim().is_empty() {
                            label
                        } else {
                            format!("{label} {}", summary.trim())
                        };
                        let tool = run.tools.get(&call.id);
                        let failed = tool.is_some_and(|tool| tool.status == ToolStatus::Error);
                        let body = tool.map(|tool| tool.output.clone()).unwrap_or_default();
                        turn.events.push(TraceEventView {
                            id: call.id.clone(),
                            kind: TraceEventKind::Tool,
                            title: util::truncate_chars(title.trim(), 140),
                            detail: util::truncate_chars(
                                &serde_json::to_string_pretty(&call.arguments).unwrap_or_default(),
                                1200,
                            ),
                            body,
                            failed,
                        });
                    }
                    _ => {}
                }
            }
        }
    }
    turns.retain(|turn| !turn.events.is_empty() || !turn.prompt.is_empty());
    // Stable unique ids for events that may have come from live content.
    let mut seen = std::collections::HashSet::new();
    for turn in &mut turns {
        for event in &mut turn.events {
            if !seen.insert(event.id.clone()) {
                event.id = next_id();
            }
        }
    }
    turns
}

fn trace_title(text: &str) -> String {
    let line = text
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("");
    util::truncate_chars(&line.split_whitespace().collect::<Vec<_>>().join(" "), 120)
}

fn trace_event_matches(
    event: &TraceEventView,
    prompt: &str,
    filter: TraceFilter,
    needle: &str,
) -> bool {
    let kind_ok = match filter {
        TraceFilter::All => true,
        TraceFilter::Thinking => event.kind == TraceEventKind::Thinking,
        TraceFilter::Tool => event.kind == TraceEventKind::Tool,
        TraceFilter::Failed => event.failed,
    };
    if !kind_ok {
        return false;
    }
    if needle.is_empty() {
        return true;
    }
    event.title.to_lowercase().contains(needle)
        || event.body.to_lowercase().contains(needle)
        || event.detail.to_lowercase().contains(needle)
        || prompt.to_lowercase().contains(needle)
}

fn turn_prompt<'a>(
    timeline: &'a [TraceTurnView],
    event: &TraceEventView,
    _session: &Session,
) -> &'a str {
    timeline
        .iter()
        .find(|turn| turn.events.iter().any(|candidate| candidate.id == event.id))
        .map(|turn| turn.prompt.as_str())
        .unwrap_or("")
}
