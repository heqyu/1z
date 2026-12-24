//! Assistant turns, expandable reasoning and current activity summaries.

use super::process::process_row;
use super::ProcessHeaderInfo;
use crate::app::{tool_icon, tool_label_owned, tool_summary, OnezApp, RunUi, ToolStatus};
use crate::markdown_view::render_markdown;
use crate::theme;
use crate::widgets;
use cpui::{IconName, Scrollbar, Style, Ui};
use onez_core::types::{AgentMessage, AssistantMessage, Content, StopReason};
use onez_core::util;

impl OnezApp {
    /// One assistant turn: a collapsed process header ("已完成 43s") that expands into thinking,
    /// intermediate messages and tool calls, followed by the formal answer only.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn turn_block(
        &mut self,
        ui: &mut Ui,
        session: &onez_core::Session,
        session_id: &str,
        user_index: usize,
        assistant_indices: &[usize],
        streaming: Option<&AssistantMessage>,
        run: Option<&RunUi>,
        active_turn: bool,
        regenerate_at: &mut Option<usize>,
        fork_reply_at: &mut Option<usize>,
        sticky_headers: &mut Vec<ProcessHeaderInfo>,
    ) {
        let t = ui.theme();

        // Entries of this turn in order: stored assistant messages, then the live partial.
        let mut entries: Vec<(&AssistantMessage, usize, bool)> = Vec::new();
        for &idx in assistant_indices {
            if let AgentMessage::Assistant(assistant) = &session.messages[idx] {
                entries.push((assistant.as_ref(), idx, false));
            }
        }
        if let Some(partial) = streaming {
            entries.push((partial, session.messages.len(), true));
        }

        // The formal answer is the last entry, unless it still makes tool calls.
        let answer_index =
            if entries.is_empty() || message_has_tool_calls(entries[entries.len() - 1].0) {
                None
            } else {
                Some(entries.len() - 1)
            };
        let has_thinking = entries
            .iter()
            .any(|(message, _, _)| message_has_thinking(message));
        let has_tool_calls = entries
            .iter()
            .any(|(message, _, _)| message_has_tool_calls(message));
        let has_intermediate_text = entries.iter().enumerate().any(|(i, (message, _, _))| {
            Some(i) != answer_index && !answer_text(message).trim().is_empty()
        });
        let has_process = has_thinking || has_tool_calls || has_intermediate_text;

        // Duration and status label.
        let user_ts = match &session.messages[user_index] {
            AgentMessage::User(user) => user.timestamp,
            _ => 0,
        };
        let end_ts = if active_turn {
            // While the turn is running the timer must follow the wall clock, even between
            // streamed messages (for example while a tool executes or the next reply is pending).
            util::now_ms()
        } else {
            entries
                .last()
                .map(|(message, _, _)| message.timestamp)
                .unwrap_or_else(util::now_ms)
        };
        let seconds = ((end_ts - user_ts).max(0) / 1000) as u64;
        let duration = util::format_duration(seconds);
        let last = entries.last().map(|(message, _, _)| *message);
        let failed = last.is_some_and(|message| message.stop_reason == StopReason::Error);
        let aborted =
            !active_turn && last.is_some_and(|message| message.stop_reason == StopReason::Aborted);
        let label = if active_turn {
            format!("执行中 {duration}")
        } else if failed {
            format!("执行失败 {duration}")
        } else if aborted {
            format!("已停止 {duration}")
        } else {
            format!("已完成 {duration}")
        };

        let key = format!("{session_id}:{user_index}");
        if !active_turn {
            self.auto_collapsed_turns.remove(&key);
        }
        let auto_expanded =
            active_turn && self.config.show_process && !self.auto_collapsed_turns.contains(&key);
        let mut expanded = auto_expanded || self.expanded_turns.contains(&key);
        let show_header = active_turn || has_process;
        if show_header {
            let mut toggle = false;
            let retry_notice = if active_turn {
                run.and_then(|run| run.retry_notice.clone())
            } else {
                None
            };
            let (_, header) = ui
                .row()
                .w_fill()
                .items_center()
                .gap(4)
                .children_with_response(|ui| {
                    if active_turn {
                        ui.spinner().size(13);
                    }
                    let arrow = if expanded {
                        IconName::ChevronDown
                    } else {
                        IconName::ChevronRight
                    };
                    if ui
                        .button(&label)
                        .ghost()
                        .small()
                        .icon_end(arrow)
                        .tooltip(if expanded {
                            "收起执行过程"
                        } else {
                            "展开查看执行过程"
                        })
                        .clicked()
                    {
                        toggle = true;
                    }
                    if let Some(notice) = &retry_notice {
                        ui.text(notice).text_sm().muted().truncate();
                    }
                });
            if toggle && has_process {
                expanded = self.toggle_turn_expanded(&key, active_turn, expanded);
                // The transcript sticks to its end, so expanding would push the toggle above the
                // viewport; scroll it back into view so the opened process reads from the top.
                ui.scroll_into_view(&header);
            }
            sticky_headers.push(ProcessHeaderInfo {
                key: key.clone(),
                label: label.clone(),
                expanded,
                active: active_turn,
                retry_notice,
                has_process,
                rect: header.rect(),
            });
        }

        // Collapsed while running: two muted lines under the header. The dimmer top line keeps
        // the previous step visible so a fast-changing current step does not blur it; the bottom
        // line shows what the turn is doing right now (running tool, thinking, writing the
        // reply or waiting for the model).
        if active_turn && !expanded {
            let (previous, current) = activity_steps(&entries, run);
            ui.container(Style::column().w_fill().gap(2).pl(10).pr(8).pb(2))
                .children(|ui| {
                    if let Some(previous) = previous {
                        ui.container(Style::row().w_fill().items_center().gap(6))
                            .children(|ui| {
                                ui.icon(previous.icon)
                                    .size(13)
                                    .text_color(t.muted_foreground.mix(t.surface, 0.4));
                                ui.text(previous.text)
                                    .text_sm()
                                    .text_color(t.muted_foreground.mix(t.surface, 0.4))
                                    .truncate();
                            });
                    }
                    ui.container(Style::row().w_fill().items_center().gap(6))
                        .children(|ui| {
                            ui.icon(current.icon)
                                .size(13)
                                .text_color(t.muted_foreground);
                            ui.text(current.text).text_sm().muted().truncate();
                        });
                });
        }

        // Expanded process: thinking blocks and tool calls start folded again as one-line rows
        // (click a row to peek at its reasoning, arguments or output); intermediate narration
        // stays inline in order.
        if expanded && has_process {
            ui.container(Style::column().w_fill().gap(0).pl(4))
                .children(|ui| {
                    for (entry_pos, &(message, message_index, _live)) in entries.iter().enumerate()
                    {
                        let is_answer = Some(entry_pos) == answer_index;
                        let tool_batch = message
                            .content
                            .iter()
                            .filter(|block| matches!(block, Content::ToolCall(_)))
                            .count();
                        for (block_index, block) in message.content.iter().enumerate() {
                            match block {
                                Content::Thinking(thinking) => {
                                    let body = thinking.thinking.trim();
                                    if body.is_empty() {
                                        continue;
                                    }
                                    let item_key =
                                        format!("{key}:thinking:{message_index}:{block_index}");
                                    let open = self.expanded_items.contains(&item_key);
                                    if process_row(
                                        ui,
                                        IconName::Lightbulb,
                                        "深度思考",
                                        "",
                                        open,
                                        None,
                                        true,
                                        0,
                                    ) {
                                        if open {
                                            self.expanded_items.remove(&item_key);
                                        } else {
                                            self.expanded_items.insert(item_key.clone());
                                        }
                                    }
                                    if self.expanded_items.contains(&item_key) {
                                        ui.key(format!("1z-thinking:{item_key}"), |ui| {
                                            ui.container(
                                                Style::column().w_fill().pl(26).pr(8).pb(4),
                                            )
                                            .children(
                                                |ui| {
                                                    thinking_body(ui, body);
                                                },
                                            );
                                        });
                                    }
                                }
                                Content::Text(text) => {
                                    // The answer entry's text is rendered below as the formal answer.
                                    if is_answer || text.text.trim().is_empty() {
                                        continue;
                                    }
                                    if let Some(line) = plain_narration(&text.text) {
                                        ui.container(Style::column().w_fill().pl(26).pr(8).py(3))
                                            .children(|ui| {
                                                ui.text(line)
                                                    .text_sm()
                                                    .w_fill()
                                                    .line_height(20.0)
                                                    .font(theme::CHAT_FONT);
                                            });
                                    } else {
                                        let mut clicked_link = None;
                                        ui.container(Style::column().w_fill().pl(26).pr(8).py(2))
                                            .children(|ui| {
                                                clicked_link = render_markdown(ui, &text.text);
                                            });
                                        if let Some(target) = clicked_link {
                                            self.open_markdown_link(&target);
                                        }
                                    }
                                }
                                Content::ToolCall(call) => {
                                    self.tool_item(
                                        ui,
                                        format!("{key}:tool:{}", call.id),
                                        call,
                                        session,
                                        message_index,
                                        run,
                                        active_turn,
                                        tool_batch,
                                    );
                                }
                                _ => {}
                            }
                        }
                    }
                });
        }

        // Formal answer.
        if let Some((message, answer_message_index, _)) = answer_index.map(|i| entries[i]) {
            let text = answer_text(message);
            if !text.trim().is_empty() {
                if let Some(target) = render_markdown(ui, &text) {
                    self.open_markdown_link(&target);
                }
            }
            if message.stop_reason == StopReason::Error {
                if let Some(err) = &message.error_message {
                    ui.container(
                        Style::row()
                            .w_fill()
                            .gap(8)
                            .items_start()
                            .bg(theme::soft(&t, t.danger))
                            .border(1, t.danger.mix(t.surface, 0.65))
                            .rounded(10)
                            .px(12)
                            .py(8),
                    )
                    .children(|ui| {
                        ui.icon(IconName::Warning).size(15).text_color(t.danger);
                        ui.text(err).text_sm().text_color(t.danger).selectable();
                    });
                }
            } else if aborted {
                ui.text("已停止生成").text_sm().muted();
            }

            // Action row: copy, regenerate, tokens and relative time.
            if !active_turn && !text.trim().is_empty() {
                let tokens: i64 = entries
                    .iter()
                    .map(|(message, _, _)| {
                        if message.usage.total_tokens > 0 {
                            message.usage.total_tokens
                        } else {
                            message.usage.input
                                + message.usage.output
                                + message.usage.cache_read
                                + message.usage.cache_write
                        }
                    })
                    .sum();
                let last_ts = message.timestamp;
                ui.row()
                    .w_fill()
                    .items_center()
                    .gap(2)
                    .pt(2)
                    .children(|ui| {
                        if widgets::icon_button(ui, IconName::Copy, "复制回答") {
                            ui.copy_text(text.as_str());
                            ui.toast("已复制回答");
                        }
                        if ui
                            .button("重新生成")
                            .icon(IconName::Refresh)
                            .icon_only()
                            .ghost()
                            .small()
                            .tooltip("重新生成这条回复（在当前对话中替换，之后的消息会被替换）")
                            .clicked()
                        {
                            *regenerate_at = Some(user_index);
                        }
                        if ui
                            .button("分叉")
                            .icon(IconName::GitBranch)
                            .icon_only()
                            .ghost()
                            .small()
                            .tooltip("从这条回复分叉新对话（保留当前对话不变）")
                            .clicked()
                        {
                            *fork_reply_at = Some(answer_message_index);
                        }
                        ui.spacer();
                        if tokens > 0 {
                            ui.text(format_args!(
                                "Tokens: {}",
                                util::format_token_count(tokens as u64)
                            ))
                            .text_size(11.5)
                            .muted();
                        }
                        ui.text(util::format_relative_time(last_ts))
                            .text_size(11.5)
                            .muted();
                    });
            }
        }
    }

    /// Toggles one turn's process fold and returns whether it is expanded afterwards. While a
    /// turn is running with 「展示过程」 enabled, expansion is automatic and a click only records
    /// a manual override for that running turn; the override is cleared when the turn finishes
    /// so the process collapses automatically.
    pub(super) fn toggle_turn_expanded(
        &mut self,
        key: &str,
        active_turn: bool,
        expanded: bool,
    ) -> bool {
        if active_turn && self.config.show_process {
            self.expanded_turns.remove(key);
            if self.auto_collapsed_turns.remove(key) {
                true
            } else {
                self.auto_collapsed_turns.insert(key.to_string());
                let prefix = format!("{key}:");
                self.expanded_items
                    .retain(|item| !item.starts_with(&prefix));
                false
            }
        } else if expanded {
            self.expanded_turns.remove(key);
            let prefix = format!("{key}:");
            self.expanded_items
                .retain(|item| !item.starts_with(&prefix));
            false
        } else {
            self.expanded_turns.insert(key.to_string());
            true
        }
    }
}

/// One step of the running turn shown under the collapsed process header.
struct ActivityStep {
    icon: IconName,
    text: String,
}

/// The previous step and what the running turn is doing right now. The current step changes
/// token by token, while the previous step is the last finished thing before it (for example
/// the tool that just ran before the reply starts streaming).
fn activity_steps(
    entries: &[(&AssistantMessage, usize, bool)],
    run: Option<&RunUi>,
) -> (Option<ActivityStep>, ActivityStep) {
    struct Step {
        icon: IconName,
        text: String,
        /// A tool call that is still executing.
        running_tool: bool,
    }

    if let Some(pending) = run.and_then(|run| run.pending_question.as_ref()) {
        let previous = pending
            .questions
            .first()
            .map(|q| (IconName::MessageCircle, format!("等待你回答：{}", q.header)));
        let label = if pending.questions.len() > 1 {
            format!("等待你回答 {} 个问题…", pending.questions.len())
        } else {
            format!("等待你回答：{}", pending.questions[0].header)
        };
        return (
            previous.map(|(icon, text)| ActivityStep { icon, text }),
            ActivityStep {
                icon: IconName::MessageCircle,
                text: label,
            },
        );
    }
    let mut steps: Vec<Step> = Vec::new();
    let mut live_last: Option<usize> = None;
    for (message, _, live) in entries {
        // Synthesized interruption/failure notices are not real steps; showing one as the
        // previous step would hide what actually ran last.
        if !*live && matches!(message.stop_reason, StopReason::Aborted | StopReason::Error) {
            continue;
        }
        let last_visible = if *live {
            message.content.iter().rposition(|block| match block {
                Content::Thinking(thinking) => !thinking.thinking.trim().is_empty(),
                Content::Text(text) => !text.text.trim().is_empty(),
                Content::ToolCall(call) => !call.name.is_empty(),
                _ => false,
            })
        } else {
            None
        };
        for (block_index, block) in message.content.iter().enumerate() {
            let is_last_live = *live && Some(block_index) == last_visible;
            match block {
                Content::Thinking(thinking) if !thinking.thinking.trim().is_empty() => {
                    let snippet = activity_snippet(&thinking.thinking, 120);
                    let text = if snippet.is_empty() {
                        "正在深度思考…".to_string()
                    } else {
                        snippet
                    };
                    steps.push(Step {
                        icon: IconName::Lightbulb,
                        text,
                        running_tool: false,
                    });
                    if is_last_live {
                        live_last = Some(steps.len() - 1);
                    }
                }
                Content::Text(text) if !text.text.trim().is_empty() => {
                    let text = if *live {
                        "正在生成回复…".to_string()
                    } else {
                        let snippet = activity_snippet(&text.text, 120);
                        if snippet.is_empty() {
                            "正在生成回复…".to_string()
                        } else {
                            snippet
                        }
                    };
                    steps.push(Step {
                        icon: IconName::Sparkle,
                        text,
                        running_tool: false,
                    });
                    if is_last_live {
                        live_last = Some(steps.len() - 1);
                    }
                }
                Content::ToolCall(call) if !call.name.is_empty() => {
                    let state = run.and_then(|run| run.tools.get(&call.id));
                    let (name, args, running) = match state {
                        Some(tool) => (
                            tool.name.as_str(),
                            &tool.args,
                            tool.status == ToolStatus::Running,
                        ),
                        None if *live => (call.name.as_str(), &call.arguments, true),
                        None => (call.name.as_str(), &call.arguments, false),
                    };
                    let (icon, text) = tool_activity(name, args);
                    steps.push(Step {
                        icon,
                        text,
                        running_tool: running,
                    });
                    if is_last_live && running {
                        live_last = Some(steps.len() - 1);
                    }
                }
                _ => {}
            }
        }
    }

    let activity = |step: &Step| ActivityStep {
        icon: step.icon,
        text: step.text.clone(),
    };

    // Prefer transcript order so parallel calls resolve to a stable one.
    if let Some(index) = steps.iter().position(|step| step.running_tool) {
        let current = activity(&steps[index]);
        let previous = index
            .checked_sub(1)
            .map(|previous| activity(&steps[previous]));
        return (previous, current);
    }
    if let Some(tool) = run.and_then(|run| {
        run.tools
            .values()
            .filter(|tool| tool.status == ToolStatus::Running)
            .min_by(|a, b| tool_summary(&a.name, &a.args).cmp(&tool_summary(&b.name, &b.args)))
    }) {
        let (icon, text) = tool_activity(&tool.name, &tool.args);
        let previous = steps.last().map(activity);
        return (previous, ActivityStep { icon, text });
    }
    if run.is_some_and(|run| run.retry_notice.is_some()) {
        let previous = steps.last().map(activity);
        return (
            previous,
            ActivityStep {
                icon: IconName::Refresh,
                text: "请求失败，等待重试…".to_string(),
            },
        );
    }
    if let Some(index) = live_last {
        let current = activity(&steps[index]);
        let previous = index
            .checked_sub(1)
            .map(|previous| activity(&steps[previous]));
        return (previous, current);
    }
    let previous = steps.last().map(activity);
    (
        previous,
        ActivityStep {
            icon: IconName::Hourglass,
            text: "正在等待模型响应…".to_string(),
        },
    )
}

/// Latest visible part of streaming thinking text, collapsed to one line and capped in length.
fn activity_snippet(text: &str, max_chars: usize) -> String {
    let Some(line) = text.lines().map(str::trim).rfind(|line| !line.is_empty()) else {
        return String::new();
    };
    let normalized = line.split_whitespace().collect::<Vec<_>>().join(" ");
    let chars: Vec<char> = normalized.chars().collect();
    if chars.len() <= max_chars {
        normalized
    } else {
        let tail: String = chars[chars.len() - max_chars..].iter().collect();
        format!("…{tail}")
    }
}

fn tool_activity(name: &str, args: &serde_json::Value) -> (IconName, String) {
    let label = tool_label_owned(name);
    let summary = tool_summary(name, args);
    let text = if summary.is_empty() {
        label
    } else {
        format!("{label} {summary}")
    };
    (tool_icon(name), text)
}

fn message_has_thinking(message: &AssistantMessage) -> bool {
    message.content.iter().any(|block| {
        matches!(block, Content::Thinking(thinking) if !thinking.thinking.trim().is_empty())
    })
}

/// Single-line plain narration (no block or inline markdown) that can be drawn as one compact row
/// instead of full Markdown with its paragraph spacing.
fn plain_narration(text: &str) -> Option<&str> {
    let trimmed = text.trim();
    if trimmed.is_empty()
        || trimmed.contains('\n')
        || trimmed
            .chars()
            .any(|ch| matches!(ch, '#' | '*' | '`' | '>' | '[' | ']' | '|' | '_' | '~'))
        || trimmed.starts_with("- ")
        || trimmed.starts_with("+ ")
    {
        return None;
    }
    Some(trimmed)
}

fn message_has_tool_calls(message: &AssistantMessage) -> bool {
    message
        .content
        .iter()
        .any(|block| matches!(block, Content::ToolCall(_)))
}

fn answer_text(message: &AssistantMessage) -> String {
    message
        .content
        .iter()
        .filter_map(|block| match block {
            Content::Text(text) => Some(text.text.as_str()),
            _ => None,
        })
        .filter(|text| !text.trim().is_empty())
        .collect::<Vec<_>>()
        .join("\n\n")
}

/// Thinking text in muted style; long reasoning scrolls inside a bounded box.
fn thinking_body(ui: &mut Ui, text: &str) {
    let long = text.chars().count() > 360 || text.lines().count() > 9;
    if long {
        ui.scroll()
            .w_fill()
            .h(200.0)
            .scrollbar(Scrollbar::Auto)
            .children(|ui| {
                ui.text(text)
                    .text_sm()
                    .muted()
                    .selectable()
                    .line_height(20.0)
                    .font(theme::CHAT_FONT);
            });
    } else {
        ui.text(text)
            .text_sm()
            .muted()
            .selectable()
            .line_height(20.0)
            .font(theme::CHAT_FONT);
    }
}
