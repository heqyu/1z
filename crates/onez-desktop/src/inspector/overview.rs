//! Session overview, context usage and change statistics.

use super::{
    card_style, dot, hairline, hint, inspector_link_button, segmented_bar, stat_block, ChangedFile,
};
use crate::app::{ContextCategory, OnezApp, Page, RightTab};
use crate::theme;
use crate::widgets;
use cpui::{Color, IconName, Rect, Sizing, Style, Theme, Ui};
use onez_core::todo::{summarize_todos, TodoItem, TodoStatus};
use onez_core::trace;
use onez_core::util;

/// Maximum todo items shown inline in the Overview card before showing an expand link.
const MAX_COLLAPSED_TODOS: usize = 6;

enum OverviewAction {
    ToggleTodos,
    Compact,
    Changes,
    Trace,
    Config,
}

impl OnezApp {
    pub(super) fn inspector_overview(&mut self, ui: &mut Ui) {
        let t = ui.theme();
        let breakdown = self.context_breakdown();
        let summary = self.session.as_ref().map(|session| {
            trace::summarize_session(
                session,
                if self.active_running() {
                    Some(util::now_ms())
                } else {
                    None
                },
            )
        });
        let changes = self
            .changes_cache
            .as_ref()
            .map(|cache| cache.overall.clone());
        let change_turns = self
            .changes_cache
            .as_ref()
            .map(|cache| cache.turns.clone())
            .unwrap_or_default();
        let skills_count = self.context.skills.skills.len();
        let memory_count =
            self.context.memory.user_files.len() + self.context.memory.project_files.len();
        let instructions_count = self.context.context_files.len();
        let mcp_overrides = self
            .session
            .as_ref()
            .map(|session| session.mcp_overrides.clone())
            .unwrap_or_default();
        let mcp_config = onez_core::mcp::load_codebuddy_config(&self.paths);
        let mcp_total = mcp_config
            .servers
            .values()
            .filter(|cfg| cfg.is_supported())
            .count();
        let mcp_enabled = mcp_config.active_servers(&mcp_overrides).len();

        let mut action: Option<OverviewAction> = None;

        // Task progress card (populated live by `todo_write`, hidden when empty).
        let todos = self
            .session
            .as_ref()
            .map(|session| session.todos.clone())
            .unwrap_or_default();
        if !todos.is_empty() {
            let summary = summarize_todos(&todos);
            let expanded = self.todos_expanded;
            let (badge_label, badge_color) = if summary.is_all_done() {
                ("已完成", t.success)
            } else if summary.in_progress > 0 {
                ("进行中", t.accent)
            } else if summary.active_total == 0 {
                ("已取消", t.muted_foreground)
            } else {
                ("待执行", t.muted_foreground)
            };
            ui.container(card_style(&t)).children(|ui| {
                ui.row()
                    .w_fill()
                    .items_center()
                    .justify_between()
                    .gap(6)
                    .children(|ui| {
                        ui.row().items_center().gap(6).children(|ui| {
                            ui.icon(IconName::SquareCheck)
                                .size(14)
                                .text_color(badge_color);
                            ui.text("任务进度").text_size(13.0).font_medium();
                        });
                        ui.row().items_center().gap(6).children(|ui| {
                            widgets::tag(ui, badge_label, badge_color);
                            ui.text(format!("{}/{}", summary.completed, summary.active_total))
                                .text_size(12.5)
                                .font_semibold()
                                .text_color(if summary.is_all_done() {
                                    t.success
                                } else {
                                    t.foreground
                                });
                        });
                    });
                todo_progress_bar(ui, 6.0, summary.completed, summary.in_progress, summary.active_total);
                let visible = visible_todo_indices(&todos, expanded, MAX_COLLAPSED_TODOS);
                ui.column().w_fill().gap(4).children(|ui| {
                    for index in visible {
                        todo_item_row(ui, &t, &todos[index]);
                    }
                });
                ui.row()
                    .w_fill()
                    .items_center()
                    .justify_between()
                    .gap(6)
                    .children(|ui| {
                        let mut parts = vec![
                            format!("已完成 {}", summary.completed),
                            format!("进行中 {}", summary.in_progress),
                            format!("待处理 {}", summary.pending),
                        ];
                        if summary.cancelled > 0 {
                            parts.push(format!("已取消 {}", summary.cancelled));
                        }
                        ui.text(parts.join(" · "))
                            .text_size(11.0)
                            .muted()
                            .truncate();
                        if todos.len() > MAX_COLLAPSED_TODOS {
                            let label = if expanded {
                                "收起".to_string()
                            } else {
                                format!("展开全部（{}）", todos.len())
                            };
                            if inspector_link_button(ui, &label) {
                                action = Some(OverviewAction::ToggleTodos);
                            }
                        }
                    });
            });
        }

        // Active model card: the model, context budget and thinking level of the current
        // conversation; while idle these are changed from the composer toolbar instead.
        let running = self.active_running();
        let model_info = self.selected_model_info();
        let model_name = model_info
            .as_ref()
            .map(|info| format!("{}/{}", info.provider, info.id))
            .unwrap_or_else(|| {
                if self.selected_model_key().is_some() {
                    self.selected_model_label()
                } else {
                    "未选择模型".to_string()
                }
            });
        let (context_budget, context_limit) = model_info
            .as_ref()
            .map(|info| (self.context_window_for(info), info.context_window))
            .unwrap_or((0, 0));
        let context_text = if context_limit == 0 {
            "未配置".to_string()
        } else if context_budget >= context_limit {
            format!("{}（模型上限）", util::format_token_count(context_budget))
        } else {
            format!(
                "{} / 上限 {}",
                util::format_token_count(context_budget),
                util::format_token_count(context_limit)
            )
        };
        let thinking_text = match &model_info {
            Some(info) if info.supports_thinking() => {
                onez_core::config::thinking_level_label(self.thinking_level_for(info))
            }
            Some(_) => "不支持".to_string(),
            None => "—".to_string(),
        };
        ui.container(card_style(&t)).children(|ui| {
            ui.row()
                .w_fill()
                .items_center()
                .justify_between()
                .children(|ui| {
                    ui.text("当前模型").text_size(13.0).font_medium();
                    widgets::tag(
                        ui,
                        if running { "运行中" } else { "空闲" },
                        if running {
                            t.accent
                        } else {
                            t.muted_foreground
                        },
                    );
                });
            ui.column().w_fill().gap(5).children(|ui| {
                overview_kv(ui, &t, "模型", &model_name);
                overview_kv(ui, &t, "上下文长度", &context_text);
                overview_kv(ui, &t, "思考强度", &thinking_text);
            });
            if running {
                hint(
                    ui,
                    "运行中修改会从下一轮生效；上下文超过阈值时会自动压缩并提示。",
                );
            } else {
                hint(
                    ui,
                    "未运行时可在输入框工具栏修改模型、上下文窗口与思考强度。",
                );
            }
        });

        // Context composition card.
        ui.container(card_style(&t)).children(|ui| {
            ui.row()
                .w_fill()
                .items_center()
                .justify_between()
                .children(|ui| {
                    ui.text("上下文构成").text_size(13.0).font_medium();
                    if inspector_link_button(ui, "压缩") {
                        action = Some(OverviewAction::Compact);
                    }
                });
            let used_text = util::format_token_count(breakdown.used);
            let window_text = if breakdown.window > 0 {
                format!("/ {} tokens", util::format_token_count(breakdown.window))
            } else {
                "/ 未配置上下文窗口".to_string()
            };
            let fraction = if breakdown.window > 0 {
                (breakdown.used as f64 / breakdown.window as f64).clamp(0.0, 1.0)
            } else {
                0.0
            };
            ui.row().w_fill().items_end().gap(6).children(|ui| {
                ui.text(used_text).text_size(22.0).font_semibold();
                ui.text(window_text).text_size(12.5).muted();
                ui.spacer();
                if breakdown.window > 0 {
                    let percent = util::format_context_percent(breakdown.used, breakdown.window);
                    let color = if fraction >= 0.9 {
                        t.danger
                    } else if fraction >= 0.7 {
                        t.warning
                    } else {
                        t.accent
                    };
                    ui.text(percent)
                        .text_size(15.0)
                        .font_semibold()
                        .text_color(color);
                }
            });
            let order = [
                ContextCategory::ToolOutputs,
                ContextCategory::Conversation,
                ContextCategory::ToolDefs,
                ContextCategory::SkillsInstructions,
                ContextCategory::SystemPrompt,
                ContextCategory::Mcp,
            ];
            let segments: Vec<(f64, Color)> = order
                .iter()
                .filter_map(|category| {
                    let tokens = breakdown.tokens(*category);
                    (tokens > 0).then(|| {
                        let fraction = if breakdown.used > 0 {
                            tokens as f64 / breakdown.used as f64
                        } else {
                            0.0
                        };
                        (fraction, widgets::context_color(&t, *category))
                    })
                })
                .collect();
            segmented_bar(ui, 7.0, &segments);
            let left = [
                (ContextCategory::ToolOutputs, "工具输出"),
                (ContextCategory::ToolDefs, "工具定义"),
                (ContextCategory::SystemPrompt, "基础提示词"),
            ];
            let right = [
                (ContextCategory::Conversation, "对话与思考"),
                (ContextCategory::SkillsInstructions, "技能与项目指令"),
                (ContextCategory::Mcp, "连接器及 MCP"),
            ];
            ui.row().w_fill().gap(10).items_start().children(|ui| {
                for items in [&left[..], &right[..]] {
                    ui.column().w_fill().gap(5).children(|ui| {
                        for (category, label) in items {
                            let tokens = breakdown.tokens(*category);
                            if *category == ContextCategory::Mcp && tokens == 0 {
                                continue;
                            }
                            legend_row(
                                ui,
                                &t,
                                widgets::context_color(&t, *category),
                                label,
                                &util::format_token_count(tokens),
                            );
                        }
                    });
                }
            });
        });

        // Duration / usage card.
        ui.container(card_style(&t)).children(|ui| {
            ui.row()
                .w_fill()
                .items_center()
                .justify_between()
                .children(|ui| {
                    ui.text("耗时").text_size(13.0).font_medium();
                    if inspector_link_button(ui, "查看轨迹") {
                        action = Some(OverviewAction::Trace);
                    }
                });
            if let Some(summary) = &summary {
                let active_run = self.session.as_ref().and_then(|s| self.runs.get(&s.id));
                let now_ms = util::now_ms();
                let total = summary.total_ms.max(1);
                let live_model = active_run
                    .map(|run| run.live_model_elapsed_ms(now_ms))
                    .unwrap_or(0);
                let live_tool = active_run
                    .map(|run| run.live_tool_elapsed_ms(now_ms))
                    .unwrap_or(0);
                let model = summary
                    .model_ms
                    .unwrap_or(0)
                    .saturating_add(live_model)
                    .min(summary.total_ms);
                let tool = summary
                    .tool_ms
                    .unwrap_or(0)
                    .saturating_add(live_tool)
                    .min(summary.total_ms.saturating_sub(model));
                let other = summary.total_ms.saturating_sub(model).saturating_sub(tool);
                ui.text(trace::format_elapsed_ms(summary.total_ms))
                    .text_size(22.0)
                    .font_semibold();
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
                        "调度/等待",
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
                // Row 1: merged tool calls (succeeded / failed) + merged input / output tokens.
                let tool_succeeded = summary.tool_calls.saturating_sub(summary.tool_failures);
                ui.row().w_fill().gap(12).items_start().children(|ui| {
                    let (_, tools_box) = ui
                        .container(Style::column().w_fill().gap(2))
                        .children_with_response(|ui| {
                            ui.text("工具调用").text_size(11.0).muted();
                            if summary.tool_calls == 0 {
                                ui.text("0").text_size(14.0).font_semibold();
                            } else {
                                ui.row().gap(4).items_center().children(|ui| {
                                    ui.text(format!("{tool_succeeded} 成功"))
                                        .text_size(13.0)
                                        .font_semibold()
                                        .text_color(t.success)
                                        .truncate();
                                    ui.text("/").text_size(12.0).muted();
                                    ui.text(format!("{} 失败", summary.tool_failures))
                                        .text_size(13.0)
                                        .font_semibold()
                                        .text_color(if summary.tool_failures > 0 {
                                            t.danger
                                        } else {
                                            t.muted_foreground
                                        })
                                        .truncate();
                                });
                            }
                        });
                    ui.tooltip(
                        &tools_box,
                        format!(
                            "共 {} 次工具调用：{} 次成功，{} 次失败",
                            summary.tool_calls, tool_succeeded, summary.tool_failures
                        ),
                    );

                    let (_, tokens_box) = ui
                        .container(Style::column().w_fill().gap(2))
                        .children_with_response(|ui| {
                            ui.text("输入 / 输出").text_size(11.0).muted();
                            ui.text(format!(
                                "{} / {}",
                                util::format_token_count(summary.input_tokens),
                                util::format_token_count(summary.output_tokens)
                            ))
                            .text_size(13.0)
                            .font_semibold()
                            .truncate();
                        });
                    ui.tooltip(
                        &tokens_box,
                        format!(
                            "累计输入 {} tokens · 累计输出 {} tokens",
                            summary.input_tokens, summary.output_tokens
                        ),
                    );
                });
                // Row 2: live streaming output rate + session average output rate.
                let live_tps = active_run.and_then(|run| run.live_output_tps);
                ui.row().w_fill().gap(12).items_start().children(|ui| {
                    let (_, live_box) = ui
                        .container(Style::column().w_fill().gap(2))
                        .children_with_response(|ui| {
                            ui.text("实时速率").text_size(11.0).muted();
                            ui.text(
                                live_tps
                                    .map(trace::format_output_tps)
                                    .unwrap_or_else(|| "—".into()),
                            )
                            .text_size(13.0)
                            .font_semibold()
                            .text_color(if live_tps.is_some() {
                                t.accent
                            } else {
                                t.foreground
                            })
                            .truncate();
                        });
                    ui.tooltip(&live_box, "当前模型流式回复的实时输出速率（近 2.5 秒窗口）");

                    let (_, avg_box) = ui
                        .container(Style::column().w_fill().gap(2))
                        .children_with_response(|ui| {
                            ui.text("输出速率").text_size(11.0).muted();
                            ui.text(
                                summary
                                    .avg_output_tps
                                    .map(trace::format_output_tps)
                                    .unwrap_or_else(|| "—".into()),
                            )
                            .text_size(13.0)
                            .font_semibold()
                            .truncate();
                        });
                    ui.tooltip(&avg_box, "本次会话主模型的平均输出速率");
                });
            } else {
                hint(ui, "开始一个任务后，这里会显示耗时与 Token 统计。");
            }
        });

        // Changes summary card.
        ui.container(card_style(&t)).children(|ui| {
            ui.row()
                .w_fill()
                .items_center()
                .justify_between()
                .children(|ui| {
                    ui.text("变更").text_size(13.0).font_medium();
                    if inspector_link_button(ui, "查看变更") {
                        action = Some(OverviewAction::Changes);
                    }
                });
            if let Some(files) = &changes {
                let visible: Vec<&ChangedFile> =
                    files.iter().filter(|file| !file.artifact).collect();
                let hidden = files.len() - visible.len();
                if visible.is_empty() && hidden == 0 {
                    hint(ui, "本次会话还没有文件变更。");
                } else {
                    let added: usize = visible.iter().map(|file| file.added).sum();
                    let removed: usize = visible.iter().map(|file| file.removed).sum();
                    let latest = change_turns
                        .iter()
                        .rev()
                        .find_map(|turn| {
                            let files: Vec<&ChangedFile> =
                                turn.files.iter().filter(|file| !file.artifact).collect();
                            if files.is_empty() {
                                return None;
                            }
                            Some((
                                files.len(),
                                files.iter().map(|file| file.added).sum::<usize>(),
                                files.iter().map(|file| file.removed).sum::<usize>(),
                            ))
                        })
                        .unwrap_or((0, 0, 0));
                    ui.column().w_fill().gap(5).children(|ui| {
                        overview_change_row(ui, &t, "最近轮次", latest.0, latest.1, latest.2);
                        overview_change_row(ui, &t, "整体", visible.len(), added, removed);
                        if hidden > 0 {
                            hint(
                                ui,
                                &format!("已隐藏 {hidden} 个过程产物，可在「变更」中显示。"),
                            );
                        }
                    });
                }
            } else {
                hint(ui, "本次会话还没有文件变更。");
            }
        });

        // Configuration summary card.
        ui.container(card_style(&t)).children(|ui| {
            ui.row()
                .w_fill()
                .items_center()
                .justify_between()
                .children(|ui| {
                    ui.text("配置").text_size(13.0).font_medium();
                    if inspector_link_button(ui, "查看配置") {
                        action = Some(OverviewAction::Config);
                    }
                });
            ui.row().w_fill().gap(8).items_start().children(|ui| {
                stat_block(ui, "技能", &skills_count.to_string(), None);
                stat_block(
                    ui,
                    "MCP 服务",
                    &format!("{mcp_enabled} / {mcp_total}"),
                    None,
                );
                stat_block(ui, "记忆", &memory_count.to_string(), None);
                stat_block(ui, "项目指令", &instructions_count.to_string(), None);
            });
        });

        match action {
            Some(OverviewAction::ToggleTodos) => {
                self.todos_expanded = !self.todos_expanded;
            }
            Some(OverviewAction::Compact) => {
                if self.active_running() {
                    self.pending_toast = Some("当前任务运行中，结束后再压缩上下文".into());
                } else {
                    self.input = "/compact ".into();
                    self.focus_composer = true;
                    self.page = Page::Task;
                }
            }
            Some(OverviewAction::Changes) => self.right_tab = RightTab::Changes,
            Some(OverviewAction::Trace) => self.right_tab = RightTab::Trace,
            Some(OverviewAction::Config) => self.right_tab = RightTab::Config,
            None => {}
        }
    }
}

fn overview_kv(ui: &mut Ui, t: &Theme, label: &str, value: &str) {
    ui.row().w_fill().items_start().gap(8).children(|ui| {
        ui.text(label)
            .text_size(12.0)
            .text_color(t.muted_foreground)
            .w(68.0);
        ui.text(value)
            .text_size(12.5)
            .text_color(t.foreground)
            .w_fill()
            .truncate();
    });
}

fn legend_row(ui: &mut Ui, _t: &Theme, color: Color, label: &str, value: &str) {
    ui.row().w_fill().items_center().gap(5).children(|ui| {
        dot(ui, color);
        ui.text(label).text_size(11.5).muted();
        ui.spacer();
        ui.text(value).text_size(11.5).muted();
    });
}

fn overview_change_row(
    ui: &mut Ui,
    t: &Theme,
    label: &str,
    count: usize,
    added: usize,
    removed: usize,
) {
    ui.row().w_fill().items_center().gap(6).children(|ui| {
        ui.text(label).text_size(11.5).muted().w(58.0);
        ui.text(format!("{count} 个文件"))
            .text_size(13.0)
            .font_semibold();
        ui.spacer();
        ui.text(format_args!("+{added}"))
            .text_size(12.0)
            .text_color(t.success)
            .font_medium();
        ui.text(format_args!("-{removed}"))
            .text_size(12.0)
            .text_color(t.danger)
            .font_medium();
    });
}

/// True completion bar (unlike [`segmented_bar`], which normalizes active segments to 100%).
/// Draws completed items in `success`, in-progress items in `accent`, and leaves pending items
/// as the muted track.
fn todo_progress_bar(
    ui: &mut Ui,
    height: f32,
    completed: usize,
    in_progress: usize,
    active_total: usize,
) {
    ui.canvas(Sizing::FILL, height).paint(move |p| {
        let (w, h) = p.size();
        if w <= 0.0 {
            return;
        }
        let (muted, success, accent) = {
            let t = p.theme();
            (t.muted, t.success, t.accent)
        };
        p.rounded(Rect::new(0.0, 0.0, w, h), h / 2.0, muted);
        if active_total == 0 {
            return;
        }
        let denom = active_total as f32;
        let done_w = ((completed as f32 / denom) * w).clamp(0.0, w);
        let active_w = ((in_progress as f32 / denom) * w).clamp(0.0, (w - done_w).max(0.0));
        let gap = if completed > 0 && in_progress > 0 {
            2.0
        } else {
            0.0
        };
        if completed > 0 {
            let drawn = (done_w - gap * 0.5).max(h.min(w));
            p.rounded(Rect::new(0.0, 0.0, drawn.min(w), h), h / 2.0, success);
        }
        if in_progress > 0 {
            let start = (done_w + gap * 0.5).min(w);
            let avail = (w - start).max(0.0);
            if avail > 0.0 {
                let drawn = (active_w - gap * 0.5).max(h.min(avail)).min(avail);
                p.rounded(Rect::new(start, 0.0, drawn, h), h / 2.0, accent);
            }
        }
    });
}

fn todo_item_row(ui: &mut Ui, t: &Theme, item: &TodoItem) {
    let row_style = match item.status {
        TodoStatus::InProgress => Style::row()
            .w_fill()
            .items_start()
            .gap(7)
            .px(7)
            .py(5)
            .rounded(8)
            .bg(theme::soft(t, t.accent)),
        _ => Style::row().w_fill().items_start().gap(7).px(4).py(2),
    };
    ui.container(row_style).children(|ui| match item.status {
        TodoStatus::InProgress => {
            ui.container(Style::default().pt(2)).children(|ui| {
                ui.icon(IconName::Loader).size(13).text_color(t.accent);
            });
            ui.text(item.display_text())
                .text_size(12.5)
                .font_medium()
                .text_color(t.foreground)
                .line_height(18.0)
                .w_fill();
        }
        TodoStatus::Completed => {
            ui.container(Style::default().pt(2)).children(|ui| {
                ui.icon(IconName::Check).size(13).text_color(t.success);
            });
            ui.text(&item.content)
                .text_size(12.0)
                .text_color(t.muted_foreground)
                .line_height(17.5)
                .w_fill();
        }
        TodoStatus::Pending => {
            ui.container(Style::default().pt(3)).children(|ui| {
                ui.icon(IconName::Circle)
                    .size(11)
                    .text_color(t.muted_foreground);
            });
            ui.text(&item.content)
                .text_size(12.0)
                .text_color(t.foreground)
                .line_height(17.5)
                .w_fill();
        }
        TodoStatus::Cancelled => {
            ui.container(Style::default().pt(3)).children(|ui| {
                ui.icon(IconName::MinusCircle)
                    .size(11)
                    .text_color(t.muted_foreground);
            });
            ui.text(format!("{}（已取消）", item.content))
                .text_size(11.5)
                .text_color(t.muted_foreground)
                .line_height(17.0)
                .w_fill();
        }
    });
}

/// Picks up to `limit` todo indices in original order when collapsed, keeping active items visible
/// and framing them with nearby completed/pending steps.
fn visible_todo_indices(todos: &[TodoItem], expanded: bool, limit: usize) -> Vec<usize> {
    if expanded || todos.len() <= limit {
        return (0..todos.len()).collect();
    }
    if let Some(first_active) = todos
        .iter()
        .position(|item| item.status == TodoStatus::InProgress)
    {
        let start = first_active.saturating_sub(1).min(todos.len() - limit);
        return (start..start + limit).collect();
    }
    if let Some(first_pending) = todos
        .iter()
        .position(|item| item.status == TodoStatus::Pending)
    {
        let start = first_pending.saturating_sub(1).min(todos.len() - limit);
        return (start..start + limit).collect();
    }
    (todos.len() - limit..todos.len()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(id: &str, status: TodoStatus) -> TodoItem {
        TodoItem {
            id: id.into(),
            content: format!("Task {id}"),
            status,
            active_form: None,
        }
    }

    #[test]
    fn visible_todo_indices_frames_active_frontier_when_collapsed() {
        let todos = vec![
            item("1", TodoStatus::Completed),
            item("2", TodoStatus::Completed),
            item("3", TodoStatus::Completed),
            item("4", TodoStatus::Completed),
            item("5", TodoStatus::InProgress),
            item("6", TodoStatus::Pending),
            item("7", TodoStatus::Pending),
            item("8", TodoStatus::Pending),
        ];
        assert_eq!(visible_todo_indices(&todos, false, 6), vec![2, 3, 4, 5, 6, 7]);
        assert_eq!(
            visible_todo_indices(&todos, true, 6),
            vec![0, 1, 2, 3, 4, 5, 6, 7]
        );
    }
}
