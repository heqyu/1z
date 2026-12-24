//! Model selection, thinking, context budget and prompt history controls.

use crate::app::{git_branch, OnezApp, Page};
use crate::theme;
use crate::widgets;
use crate::workspace_badge;
use cpui::{Align, IconName, IconSource, LineCap, Path, Response, Side, Sizing, StrokeStyle, Style, Ui};
use onez_core::config::{thinking_level_label, thinking_level_short_label};
use onez_core::session::user_message_text;
use onez_core::skills::display_user_text;
use onez_core::types::{AgentMessage, Content, UserContent};
use onez_core::util;
use onez_core::ThinkingLevel;
use std::path::PathBuf;

impl OnezApp {
    pub(super) fn model_menu(&mut self, ui: &mut Ui, trigger: &Response) {
        let selected = self.selected_model_key();
        let catalog = self.catalog.clone();
        let mut chosen: Option<String> = None;
        let mut open_settings = false;
        ui.dropdown_menu(trigger).children(|ui| {
            if catalog.is_empty() {
                ui.menu_label("没有可用模型");
            }
            let mut last_provider = String::new();
            for model in &catalog {
                if model.provider != last_provider {
                    if !last_provider.is_empty() {
                        ui.menu_separator();
                    }
                    ui.menu_label(&model.provider);
                    last_provider = model.provider.clone();
                }
                let key = model.key();
                let label = if model.ready {
                    model.id.clone()
                } else {
                    format!("{}（未配置凭证）", model.id)
                };
                let icon = if model.reasoning {
                    IconName::Sparkle
                } else {
                    IconName::Cpu
                };
                if ui
                    .menu_item(label)
                    .icon(icon)
                    .checked(selected.as_deref() == Some(key.as_str()))
                    .clicked()
                {
                    chosen = Some(key);
                }
            }
            ui.menu_separator();
            if ui
                .menu_item("管理模型与服务商…")
                .icon(IconName::Settings)
                .clicked()
            {
                open_settings = true;
            }
        });
        if let Some(key) = chosen {
            self.select_model(&key);
        }
        if open_settings {
            self.navigate(Page::Settings);
        }
    }

    pub(super) fn meta_chips(&mut self, ui: &mut Ui) {
        ui.row()
            .w_fill()
            .items_center()
            .gap(4)
            .px(4)
            .pt(8)
            .children(|ui| {
                let ws_name = self.workspace_name();
                let ws_color = self.config.workspace_color(&self.workspace.to_string_lossy());
                let ws_badge = workspace_badge::bitmap(ui, ws_color, &ws_name);
                if self.workspace_locked() {
                    ui.button(ws_name.clone())
                        .icon(IconSource::Bitmap(ws_badge))
                        .ghost()
                        .small()
                        .tooltip("对话已开始，工作区已锁定；请新建任务后再切换")
                        .disabled(true);
                } else {
                    let trigger = ui
                        .button(ws_name.clone())
                        .icon(IconSource::Bitmap(ws_badge))
                        .icon_end(IconName::ChevronDown)
                        .ghost()
                        .small()
                        .tooltip("切换或添加工作区")
                        .response();
                    let workspaces = self.config.workspaces.clone();
                    let current_key = self.workspace.to_string_lossy().to_lowercase();
                    let mut pick: Option<PathBuf> = None;
                    let mut add_new = false;
                    ui.dropdown_menu(&trigger).children(|ui| {
                        for ws in &workspaces {
                            let path = PathBuf::from(ws);
                            let name = path
                                .file_name()
                                .map(|n| n.to_string_lossy().to_string())
                                .unwrap_or_else(|| ws.clone());
                            let current = ws.to_lowercase() == current_key;
                            let color = self.config.workspace_color(ws);
                            let badge = workspace_badge::bitmap(ui, color, &name);
                            if ui
                                .menu_item(&name)
                                .icon(IconSource::Bitmap(badge))
                                .description(ws)
                                .checked(current)
                                .clicked()
                            {
                                pick = Some(path);
                            }
                        }
                        ui.menu_separator();
                        if ui
                            .menu_item("添加工作区…")
                            .icon(IconName::FolderPlus)
                            .clicked()
                        {
                            add_new = true;
                        }
                    });
                    if let Some(path) = pick {
                        self.set_workspace(path);
                    }
                    if add_new {
                        self.pick_workspace(ui);
                    }
                }
                if let Some(branch) = git_branch(&self.workspace) {
                    meta_chip(ui, IconName::GitBranch, &branch);
                }
                meta_chip(ui, IconName::Monitor, "本机");
                ui.spacer();
                let mut process_button = ui
                    .button("展示过程")
                    .icon(IconName::ListTree)
                    .ghost()
                    .small()
                    .tooltip("展示过程：运行中自动展开思考与工具调用，完成后自动折叠");
                if self.config.show_process {
                    process_button = process_button.outline();
                }
                if process_button.clicked() {
                    self.config.show_process = !self.config.show_process;
                    self.save_config();
                }
            });
    }

    /// Thinking-strength menu: offers exactly the levels the selected model declares in its
    /// configuration, and hides itself for models that do not support thinking.
    pub(super) fn thinking_control(&mut self, ui: &mut Ui) {
        let Some(info) = self.selected_model_info() else {
            return;
        };
        if !info.supports_thinking() {
            return;
        }
        let levels = info.thinking_levels.clone();
        let current = self.thinking_level_for(&info);
        let trigger = ui
            .button(thinking_level_short_label(current))
            .icon(IconName::Zap)
            .icon_end(IconName::ChevronDown)
            .ghost()
            .small()
            .tooltip(format!("思考强度（跟随模型 {} 的配置）", info.id))
            .response();
        let mut chosen: Option<ThinkingLevel> = None;
        ui.dropdown_menu(&trigger).children(|ui| {
            ui.menu_label(format!("思考强度 · {}", info.id));
            for level in &levels {
                if ui
                    .menu_item(thinking_level_label(*level))
                    .checked(*level == current)
                    .clicked()
                {
                    chosen = Some(*level);
                }
            }
        });
        if let Some(level) = chosen {
            self.set_model_thinking(&info, level);
        }
    }

    /// Context-window picker next to thinking strength: a compact button showing the current
    /// budget with a menu of the model's supported stops.
    pub(super) fn context_window_control(&mut self, ui: &mut Ui) {
        let Some(info) = self.selected_model_info() else {
            return;
        };
        if info.context_window == 0 {
            return;
        }
        let current = self.context_window_for(&info);
        let stops = onez_core::config::context_window_stops(info.context_window, current);
        if stops.len() <= 1 {
            return;
        }
        let trigger = ui
            .button(util::format_token_count(current))
            .icon(IconName::ArrowLeftRight)
            .icon_end(IconName::ChevronDown)
            .ghost()
            .small()
            .tooltip(format!(
                "上下文窗口（模型上限 {}）",
                util::format_token_count(info.context_window)
            ))
            .response();
        let mut chosen: Option<u64> = None;
        ui.dropdown_menu(&trigger).children(|ui| {
            ui.menu_label(format!("上下文窗口 · {}", info.id));
            for stop in &stops {
                let label = if *stop >= info.context_window {
                    format!("{}（模型上限）", util::format_token_count(*stop))
                } else {
                    util::format_token_count(*stop)
                };
                if ui.menu_item(label).checked(*stop == current).clicked() {
                    chosen = Some(*stop);
                }
            }
        });
        if let Some(tokens) = chosen {
            if tokens != current {
                self.set_model_context_window(&info, tokens);
            }
        }
    }

    /// Context-window meter: a circular ring in the composer toolbar. Hovering shows the
    /// composition of the current context; clicking opens the context-budget picker.
    pub(super) fn context_control(&mut self, ui: &mut Ui) {
        let t = ui.theme();
        let (used, window) = self.context_usage();
        let fraction = if window > 0 {
            (used as f64 / window as f64).clamp(0.0, 1.0)
        } else {
            0.0
        };
        let percent = util::format_context_percent(used, window);
        let ring_color = if fraction >= 0.9 {
            t.danger
        } else if fraction >= 0.7 {
            t.warning
        } else {
            t.success
        };
        let response = ui
            .canvas(26.0, 26.0)
            .focusable()
            .aria_role(cpui::accesskit::Role::Button)
            .aria_label(format!("上下文 {percent}"))
            .paint(|p| {
                let center = (13.0, 13.0);
                let radius = 9.5;
                p.circle(center, radius, 2.6, t.border);
                if fraction > 0.001 {
                    let start = -std::f32::consts::FRAC_PI_2;
                    let sweep = (fraction as f32) * std::f32::consts::TAU;
                    let mut arc = Path::new();
                    arc.arc(center, radius, start, start + sweep);
                    p.stroke_path(&arc, StrokeStyle::new(2.6).cap(LineCap::Round), ring_color);
                }
            });
        let breakdown = self.context_breakdown();
        self.context_hover_card(ui, &response, &breakdown, &percent);

        let Some(info) = self.selected_model_info() else {
            return;
        };
        if info.context_window == 0 {
            return;
        }
        let current = self.context_window_for(&info);
        let stops = onez_core::config::context_window_stops(info.context_window, current);
        if stops.len() <= 1 {
            return;
        }
        let mut chosen: Option<u64> = None;
        ui.popover(&response)
            .side(Side::Top)
            .align(Align::Center)
            .w(304.0)
            .children(|ui| {
                ui.column().w_fill().gap(9).children(|ui| {
                    ui.row().w_fill().justify_between().items_center().children(|ui| {
                        ui.text(&info.id).text_sm().font_medium();
                        ui.text(format!(
                            "模型上限 {}",
                            util::format_token_count(info.context_window)
                        ))
                        .text_size(11.0)
                        .muted();
                    });
                    ui.text("上下文").text_size(11.5).muted();
                    let mut index = stops.iter().position(|stop| *stop == current).unwrap_or(0);
                    let max_index = (stops.len() - 1) as u32;
                    let mut slider_value = index as u32;
                    if ui
                        .slider(&mut slider_value, 0..=max_index)
                        .w_fill()
                        .aria_label("上下文窗口")
                        .changed()
                    {
                        index = slider_value as usize;
                        chosen = stops.get(index).copied();
                    }
                    let selected = chosen.unwrap_or(current);
                    ui.row().w_fill().justify_between().px(1).children(|ui| {
                        for stop in &stops {
                            let label = util::format_token_count(*stop);
                            if *stop == selected {
                                ui.text(format_args!("{label}"))
                                    .text_size(11.0)
                                    .text_color(t.accent)
                                    .font_medium();
                            } else {
                                ui.text(format_args!("{label}")).text_size(11.0).muted();
                            }
                        }
                    });
                    ui.text("用于上下文进度统计：超出所选预算时，较早的消息不再发送给模型（对话记录仍保留）。")
                        .text_size(11.0)
                        .muted()
                        .line_height(16.0);
                });
            });
        if let Some(tokens) = chosen {
            if tokens != current {
                self.set_model_context_window(&info, tokens);
            }
        }
    }

    fn context_hover_card(
        &self,
        ui: &mut Ui,
        trigger: &Response,
        breakdown: &crate::app::ContextBreakdown,
        percent: &str,
    ) {
        let t = ui.theme();
        let parts = breakdown.popover_parts();
        let colors = [
            widgets::context_color(&t, crate::app::ContextCategory::SystemPrompt),
            widgets::context_color(&t, crate::app::ContextCategory::ToolDefs),
            widgets::context_color(&t, crate::app::ContextCategory::Conversation),
            widgets::context_color(&t, crate::app::ContextCategory::Mcp),
            widgets::context_color(&t, crate::app::ContextCategory::SkillsInstructions),
        ];
        ui.hover_card(trigger)
            .side(Side::Top)
            .align(Align::Center)
            .w(300.0)
            .children(|ui| {
                ui.column().w_fill().gap(8).children(|ui| {
                    ui.text("上下文用量").text_size(12.5).font_medium().muted();
                    ui.row().w_fill().items_center().gap(8).children(|ui| {
                        ui.text(format_args!("{percent}"))
                            .text_size(18.0)
                            .font_semibold();
                        ui.text(format_args!(
                            "已使用 {} / {}",
                            util::format_token_count(breakdown.used),
                            util::format_token_count(breakdown.window)
                        ))
                        .text_size(11.5)
                        .muted();
                    });
                    let total: u64 = parts.iter().map(|(_, tokens)| *tokens).sum();
                    ui.canvas(Sizing::FILL, 6.0).paint(|p| {
                        let (w, h) = p.size();
                        if w <= 0.0 {
                            return;
                        }
                        let track = t.muted;
                        p.rounded(cpui::Rect::new(0.0, 0.0, w, h), h / 2.0, track);
                        if total == 0 {
                            return;
                        }
                        let mut x = 0.0f32;
                        let gap = if parts.iter().filter(|(_, tokens)| *tokens > 0).count() > 1 {
                            2.0
                        } else {
                            0.0
                        };
                        for (index, (_, tokens)) in parts.iter().enumerate() {
                            if *tokens == 0 {
                                continue;
                            }
                            let mut segment = (*tokens as f32 / total as f32) * w;
                            segment = segment.max(2.0);
                            let w_left = (w - x).max(0.0);
                            segment = segment.min(w_left);
                            if segment <= 0.0 {
                                break;
                            }
                            p.rounded(
                                cpui::Rect::new(x, 0.0, (segment - gap).max(1.0), h),
                                h / 2.0,
                                colors[index],
                            );
                            x += segment;
                        }
                    });
                    for (index, (label, tokens)) in parts.iter().enumerate() {
                        ui.row().w_fill().items_center().gap(8).children(|ui| {
                            ui.container(Style::row().size(7.0, 7.0).rounded(4).bg(colors[index]))
                                .children(|_| {});
                            ui.text(*label).text_size(12.5);
                            ui.spacer();
                            ui.text(format_args!("~{}", util::format_token_count(*tokens)))
                                .text_size(11.5)
                                .muted();
                        });
                    }
                });
            });
    }

    /// A popover listing every user prompt of the current session, with search; clicking an entry
    /// scrolls the transcript back to that message.
    pub(super) fn history_control(&mut self, ui: &mut Ui) {
        let items = self.session.as_ref().map(history_items).unwrap_or_default();
        if items.is_empty() {
            return;
        }
        let t = ui.theme();
        let total = items.len();
        let last_user_index = items.last().map(|item| item.message_index);
        let trigger = ui
            .button("历史提问")
            .icon(IconName::History)
            .icon_only()
            .ghost()
            .small()
            .tooltip(format!("历史提问（{total}）"))
            .response();
        let mut scroll_to: Option<usize> = None;
        let opened = ui
            .popover(&trigger)
            .side(Side::Top)
            .align(Align::End)
            .w(400.0)
            .children(|ui| {
                ui.text(format!("历史提问 ({total})"))
                    .text_sm()
                    .font_medium();
                ui.container(
                    Style::row()
                        .w_fill()
                        .items_center()
                        .bg(t.muted)
                        .rounded(8)
                        .px(8)
                        .py(2),
                )
                .children(|ui| {
                    ui.text_input(&mut self.history_query)
                        .small()
                        .unframed()
                        .placeholder("搜索提问")
                        .aria_label("搜索提问")
                        .icon(IconName::Search)
                        .w_fill();
                });
                let query = self.history_query.trim().to_lowercase();
                let filtered: Vec<&HistoryItem> = items
                    .iter()
                    .filter(|item| query.is_empty() || item.text.to_lowercase().contains(&query))
                    .collect();
                if filtered.is_empty() {
                    ui.container(Style::column().w_fill().py(6)).children(|ui| {
                        ui.text("没有匹配的提问").text_sm().muted();
                    });
                } else {
                    ui.scroll().w_fill().max_h(320.0).gap(2).children(|ui| {
                        for item in filtered {
                            let current = Some(item.message_index) == last_user_index;
                            let base = if current {
                                t.muted
                            } else {
                                theme::transparent()
                            };
                            let (_, row) = ui
                                .container(
                                    Style::row()
                                        .w_fill()
                                        .items_center()
                                        .gap(6)
                                        .px(8)
                                        .py(6)
                                        .rounded(8)
                                        .bg(base),
                                )
                                .hover(|s| s.bg(t.muted))
                                .children_with_response(|ui| {
                                    if item.images > 0 {
                                        ui.row().gap(3).items_center().children(|ui| {
                                            ui.icon(IconName::Image).size(13).text_color(t.accent);
                                            ui.text(format_args!("图片×{}", item.images))
                                                .text_sm()
                                                .text_color(t.accent);
                                        });
                                    }
                                    ui.text(&item.text).text_sm().w_fill().truncate();
                                });
                            if row.clicked() {
                                scroll_to = Some(item.message_index);
                            }
                        }
                    });
                }
                if scroll_to.is_some() {
                    ui.close_popover();
                }
            });
        if let Some(index) = scroll_to {
            self.pending_scroll_user = Some(index);
            self.history_query.clear();
        } else if opened.is_none() {
            self.history_query.clear();
        }
    }
}

/// One user prompt in the history popover.
struct HistoryItem {
    message_index: usize,
    text: String,
    images: usize,
}

fn history_items(session: &onez_core::Session) -> Vec<HistoryItem> {
    let mut items = Vec::new();
    for (index, message) in session.messages.iter().enumerate() {
        let AgentMessage::User(user) = message else {
            continue;
        };
        let raw = user_message_text(user);
        let shown = display_user_text(&raw);
        let single_line = shown.split_whitespace().collect::<Vec<_>>().join(" ");
        let images = match &user.content {
            UserContent::Blocks(blocks) => blocks
                .iter()
                .filter(|block| matches!(block, Content::Image(_)))
                .count(),
            UserContent::Text(_) => 0,
        };
        let text = if single_line.is_empty() {
            if images > 0 {
                format!("{images} 张图片")
            } else {
                "（空消息）".to_string()
            }
        } else {
            single_line
        };
        items.push(HistoryItem {
            message_index: index,
            text,
            images,
        });
    }
    items
}

fn meta_chip(ui: &mut Ui, icon: IconName, label: &str) {
    let t = ui.theme();
    ui.container(Style::row().h(26).px(8).gap(5).items_center().rounded(7))
        .children(|ui| {
            ui.icon(icon).size(13).text_color(t.muted_foreground);
            ui.text(label).text_sm().muted().truncate();
        });
}
