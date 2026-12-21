//! Session overview, context usage and change statistics.

use super::{
    card_style, dot, hairline, hint, inspector_link_button, segmented_bar, stat_block, ChangedFile,
};
use crate::app::{ContextCategory, OnezApp, Page, RightTab};
use crate::widgets;
use cpui::{Color, Theme, Ui};
use onez_core::trace;
use onez_core::util;

enum OverviewAction {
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
        let disabled_mcps = self
            .session
            .as_ref()
            .map(|session| session.disabled_mcps.clone())
            .unwrap_or_default();
        let mcp_config = onez_core::mcp::load_codebuddy_config(&self.paths);
        let mcp_servers: Vec<(String, bool)> = mcp_config
            .servers
            .iter()
            .filter(|(_, cfg)| {
                cfg.unsupported_reason.is_none()
                    && cfg.builtin_replacement.is_none()
                    && (!cfg.command.trim().is_empty() || !cfg.url.trim().is_empty())
            })
            .map(|(id, cfg)| (id.clone(), cfg.enabled))
            .collect();
        let mcp_enabled = mcp_servers
            .iter()
            .filter(|(id, global)| *global && !disabled_mcps.iter().any(|item| item == id))
            .count();

        let mut action: Option<OverviewAction> = None;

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
                let total = summary.total_ms.max(1);
                let model = summary.model_ms.unwrap_or(0);
                let tool = summary.tool_ms.unwrap_or(0);
                let other = summary.total_ms.saturating_sub(model).saturating_sub(tool);
                ui.text(trace::format_elapsed_ms(summary.total_ms))
                    .text_size(22.0)
                    .font_semibold();
                let segments = [
                    (model as f64 / total as f64, t.success, "模型", model),
                    (tool as f64 / total as f64, t.warning, "工具", tool),
                    (
                        other as f64 / total as f64,
                        t.muted_foreground,
                        "其他",
                        other,
                    ),
                ];
                segmented_bar(
                    ui,
                    7.0,
                    &segments
                        .iter()
                        .map(|(fraction, color, _, _)| (*fraction, *color))
                        .collect::<Vec<_>>(),
                );
                ui.row().w_fill().gap(8).items_center().children(|ui| {
                    for (_, color, label, value) in &segments {
                        ui.row().gap(4).items_center().children(|ui| {
                            dot(ui, *color);
                            ui.text(*label).text_size(11.0).muted();
                            ui.text(trace::format_elapsed_ms(*value))
                                .text_size(11.0)
                                .muted();
                        });
                    }
                });
                hairline(ui, &t);
                ui.row().w_fill().gap(8).items_start().children(|ui| {
                    stat_block(ui, "工具调用", &summary.tool_calls.to_string(), None);
                    stat_block(
                        ui,
                        "失败",
                        &summary.tool_failures.to_string(),
                        (summary.tool_failures > 0).then_some(t.danger),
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
                });
                ui.row().w_fill().gap(8).items_start().children(|ui| {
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
                    &format!("{mcp_enabled} / {}", mcp_servers.len()),
                    None,
                );
                stat_block(ui, "记忆", &memory_count.to_string(), None);
                stat_block(ui, "项目指令", &instructions_count.to_string(), None);
            });
        });

        match action {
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
