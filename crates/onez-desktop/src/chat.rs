//! Welcome screen, conversation transcript, composer and its queue controls.

use std::path::PathBuf;
use std::time::Duration;

use cpui::{
    Align, IconName, Key, LineCap, Path, Place, Rect, Response, Scrollbar, Side, Sizing,
    StrokeStyle, Style, Ui,
};
use onez_core::commands::BuiltinCommand;
use onez_core::config::{thinking_level_label, thinking_level_short_label};
use onez_core::session::{user_message_images, user_message_text};
use onez_core::skills::{display_user_text, skill_invocation_display, Skill};
use onez_core::types::{
    AgentMessage, AssistantMessage, Content, ImageContent, StopReason, ToolCall, UserContent,
};
use onez_core::util;
use onez_core::ThinkingLevel;

use crate::app::{
    content_blocks_text, find_tool_result, git_branch, tool_icon, tool_label_owned, tool_summary,
    Page, OnezApp, RunUi, SlashEntry, ToolStatus,
};
use crate::markdown_view::render_markdown;
use crate::theme;
use crate::widgets;

/// Number of skills shown in the `/` popup before the "show more" row.
const SLASH_SKILL_PREVIEW: usize = 4;

/// Quick-action chips shown under the greeting: (label, icon, prompt starter).
const QUICK_ACTIONS: &[(&str, IconName, &str)] = &[
    (
        "日常开发",
        IconName::Code,
        "帮我梳理这个项目的结构，并告诉我应该从哪里开始：",
    ),
    (
        "网站",
        IconName::Globe,
        "帮我设计并实现一个网站页面：",
    ),
    (
        "小程序",
        IconName::Smartphone,
        "帮我开发一个微信小程序功能：",
    ),
    (
        "智能体",
        IconName::Cpu,
        "帮我设计一个可复用的智能体工作流：",
    ),
    (
        "Skill 开发",
        IconName::Wrench,
        "帮我创建一个新的 Skill，名称和用途是：",
    ),
    (
        "CI/CD",
        IconName::GitBranch,
        "帮我配置这个项目的 CI/CD 流水线：",
    ),
    (
        "文档",
        IconName::FileText,
        "请为这个项目编写 README 文档：",
    ),
];

impl OnezApp {
    /// The Task page: either the welcome screen or the conversation.
    pub(crate) fn task_view(&mut self, ui: &mut Ui) {
        let has_messages = self
            .session
            .as_ref()
            .is_some_and(|session| !session.messages.is_empty());
        let has_error = self
            .session
            .as_ref()
            .is_some_and(|session| self.run_errors.contains_key(&session.id));
        let running = self.active_running();
        if !has_messages && !running && !has_error {
            self.welcome_view(ui);
            return;
        }
        ui.column().fill().children(|ui| {
            let mut sticky_headers: Vec<ProcessHeaderInfo> = Vec::new();
            let (_, scroll) = ui
                .scroll()
                .fill()
                .stick_to_end()
                .children_with_response(|ui| {
                    ui.row().w_fill().justify_center().px(20).py(18).children(|ui| {
                        ui.column().w_fill().max_w(860).gap(20).children(|ui| {
                            self.transcript(ui, &mut sticky_headers);
                        });
                    });
                });
            let t = ui.theme();
            if let Some(index) = process_sticky_overlay(ui, &t, &scroll, &sticky_headers) {
                if let Some(info) = sticky_headers.get(index).cloned() {
                    if info.has_process {
                        self.toggle_turn_expanded(&info.key, info.active, info.expanded);
                    }
                }
            }
            self.composer_area(ui, false);
        });
    }

    fn welcome_view(&mut self, ui: &mut Ui) {
        let win_h = ui.window_size().1;
        let min_h = (win_h - 46.0 - 4.0).max(0.0);
        ui.scroll().fill().children(|ui| {
            ui.column()
                .w_fill()
                .min_h(min_h)
                .px(24)
                .py(20)
                .justify_center()
                .items_center()
                .children(|ui| {
                    ui.text(format!(
                        "{} {}!",
                        self.config.user_name,
                        util::greeting()
                    ))
                    .text_size(30.0)
                    .font_semibold();
                    ui.container(Style::default().w_fill().h(24)).children(|_| {});
                    ui.flow()
                        .w_fill()
                        .justify_center()
                        .gap(8)
                        .max_w(780)
                        .children(|ui| {
                            for (label, icon, prompt) in QUICK_ACTIONS {
                                if widgets::chip(ui, *icon, label) {
                                    self.apply_quick_prompt(prompt);
                                }
                            }
                        });
                    ui.container(Style::default().w_fill().h(16)).children(|_| {});
                    self.composer_area(ui, true);
                    ui.container(Style::default().w_fill().h(16)).children(|_| {});
                    ui.text("内容由 AI 生成，请核实重要信息")
                        .text_size(11.5)
                        .muted();
                });
        });
    }

    fn composer_area(&mut self, ui: &mut Ui, welcome: bool) {
        let max_w = if welcome { 760.0 } else { 860.0 };
        let side_pad = if welcome { 0.0 } else { 20.0 };
        let top_pad = if welcome { 0.0 } else { 12.0 };
        let bottom_pad = if welcome { 0.0 } else { 12.0 };

        // Slash completion: handle navigation keys before the textarea sees them and render the
        // panel above the composer from the same visible entry list.
        let mut matches = self.slash_matches();
        let query = self.slash_query();
        if query != self.slash_query_seen {
            self.slash_query_seen = query;
            self.slash_index = 0;
            self.slash_expanded = false;
        }
        if !matches.is_empty() {
            let (commands, recent, skills, _) = self.slash_visible(&matches);
            let len = commands.len() + recent.len() + skills.len();
            if len > 0 {
                self.slash_index = self.slash_index.min(len - 1);
                if ui.take_key(Key::Down) {
                    self.slash_index = (self.slash_index + 1) % len;
                }
                if ui.take_key(Key::Up) {
                    self.slash_index = (self.slash_index + len - 1) % len;
                }
                if ui.input().preedit.is_empty() {
                    let tab = ui.take_key(Key::Tab);
                    let enter = ui.take_key(Key::Enter);
                    if tab || enter {
                        let entry = matches[self.slash_index].clone();
                        self.apply_slash(&entry);
                        matches = self.slash_matches();
                    }
                }
            }
        }

        ui.row()
            .w_fill()
            .justify_center()
            .px(side_pad)
            .pt(top_pad)
            .pb(bottom_pad)
            .children(|ui| {
                ui.column().w_fill().max_w(max_w).children(|ui| {
                    let (_, anchor) = ui
                        .container(Style::column().w_fill())
                        .children_with_response(|ui| {
                            self.compaction_banner(ui);
                            self.goal_banner(ui);
                            self.queue_section(ui);
                            self.composer_card(ui);
                            self.meta_chips(ui);
                        });
                    if !matches.is_empty() {
                        self.slash_popup(ui, &matches, &anchor);
                    }
                });
            });
    }

    // ---- composer -----------------------------------------------------------------------

    fn composer_card(&mut self, ui: &mut Ui) {
        let t = ui.theme();
        let running = self.active_running();
        let mut cancel_edit = false;
        let mut remove_image: Option<usize> = None;

        // Enter: send when idle, append to the queue or interrupt-and-send when running.
        let composing = !ui.input().preedit.is_empty();
        if !composing && ui.input().keys.contains(&Key::Enter) {
            let ctrl = ui.input().command;
            let shift = ui.input().shift;
            if running {
                let has_any = !self.input.trim().is_empty() || !self.pending_images.is_empty();
                if ctrl {
                    if ui.take_key(Key::Enter) && has_any {
                        self.interrupt_and_send(ui);
                    }
                } else if !shift && ui.take_key(Key::Enter) && has_any {
                    self.append_queue(ui);
                }
            } else if !shift
                && !ctrl
                && ui.take_key(Key::Enter)
                && (!self.input.trim().is_empty() || !self.pending_images.is_empty())
            {
                self.send_current(ui);
            }
        }

        // Each dynamic piece gets its own keyed scope so the textarea keeps its identity
        // (and keyboard focus) when the hint appears.
        ui.key("1z-command-hint", |ui| {
            if let Some(command) = self.active_command() {
                ui.row()
                    .w_fill()
                    .px(8)
                    .pb(6)
                    .gap(6)
                    .items_center()
                    .children(|ui| {
                        widgets::tag(ui, "指令", t.accent);
                        ui.text(format_args!("/{}", command.name()))
                            .text_sm()
                            .font_medium();
                        ui.text(command.spec().usage)
                            .text_sm()
                            .muted()
                            .truncate();
                    });
            }
        });
        ui.key("1z-skill-hint", |ui| {
            if let Some(skill) = self.active_skill_hint() {
                ui.row()
                    .w_fill()
                    .px(8)
                    .pb(6)
                    .gap(6)
                    .items_center()
                    .children(|ui| {
                        widgets::tag(ui, "技能", t.accent);
                        ui.text(&skill.name).text_sm().font_medium();
                        ui.text(&skill.description).text_sm().muted().truncate();
                    });
            }
        });

        let running_again = self.active_running();
        let card = Style::column()
            .w_fill()
            .bg(t.surface)
            .border(1, t.border_strong.mix(t.border, 0.35))
            .rounded(16)
            .shadow(18, 4, theme::card_shadow(&t));
        let mut input = std::mem::take(&mut self.input);
        ui.key("1z-composer-card", |ui| {
            ui.container(card).children(|ui| {
            if self.edit_message_index.is_some() {
                ui.container(
                    Style::row().w_fill().items_center().gap(6).px(14).pt(8),
                )
                .children(|ui| {
                    ui.icon(IconName::Edit).size(13).text_color(t.accent);
                    ui.text("修改消息")
                        .text_sm()
                        .font_medium()
                        .text_color(t.accent);
                    ui.text("发送后将丢弃此后对话并基于新内容重新回复")
                        .text_size(11.5)
                        .muted();
                    ui.spacer();
                    if widgets::icon_button(ui, IconName::Close, "取消修改") {
                        cancel_edit = true;
                    }
                });
            }
            if !self.pending_images.is_empty() {
                ui.container(Style::row().w_fill().px(14).pt(10)).children(|ui| {
                    ui.flow().w_fill().gap(8).children(|ui| {
                        for (index, attachment) in self.pending_images.iter().enumerate() {
                            ui.key(format!("1z-pending-image:{index}"), |ui| {
                                ui.container(
                                    Style::row()
                                        .items_center()
                                        .gap(6)
                                        .p(4)
                                        .pr(6)
                                        .rounded(10)
                                        .bg(t.muted)
                                        .border(1, t.border),
                                )
                                .children(|ui| {
                                    if let Some(bitmap) = &attachment.preview {
                                        let (w, h) = fit_image_size(bitmap.size(), 56.0, 56.0);
                                        ui.image(bitmap).size(w, h).alt("待发送图片");
                                    } else {
                                        ui.container(
                                            Style::row()
                                                .size(48.0, 48.0)
                                                .center()
                                                .rounded(8)
                                                .bg(t.surface),
                                        )
                                        .children(|ui| {
                                            ui.icon(IconName::Image)
                                                .size(18)
                                                .text_color(t.muted_foreground);
                                        });
                                    }
                                    ui.text(&attachment.label)
                                        .text_size(11.5)
                                        .muted()
                                        .w(110.0)
                                        .truncate();
                                    if widgets::icon_button(ui, IconName::Close, "移除图片") {
                                        remove_image = Some(index);
                                    }
                                });
                            });
                        }
                    });
                });
            }
            ui.container(Style::column().w_fill().px(14).pt(12).pb(4)).children(|ui| {
                let resp = ui
                    .text_input(&mut input)
                    .multiline(2)
                    .max_rows(8)
                    .unframed()
                    .placeholder("一起改变世界，/ 调用技能与指令")
                    .aria_label("输入消息")
                    .w_fill()
                    .response();
                let pasted = resp.pasted();
                // Completion / chip prompts replace the whole text and move the caret to its end.
                if let Some(replacement) = self.pending_input.take() {
                    let end = input.len();
                    ui.replace_text(&resp, 0..end, &replacement);
                }
                if self.focus_composer {
                    ui.focus(&resp);
                    self.focus_composer = false;
                }
                if pasted {
                    if let Some(image) = ui.clipboard_image() {
                        if let Err(err) = self.attach_image_bytes(image.png(), "剪贴板图片") {
                            self.pending_toast = Some(format!("无法粘贴图片：{err}"));
                        }
                    }
                }
            });
            self.input = input;
            ui.row()
                .w_fill()
                .items_center()
                .justify_between()
                .px(10)
                .pb(9)
                .pt(2)
                .children(|ui| {
                    ui.row().gap(4).items_center().children(|ui| {
                        self.thinking_control(ui);
                        self.context_window_control(ui);
                        self.context_control(ui);
                        if ui
                            .button("添加图片")
                            .icon(IconName::Image)
                            .ghost()
                            .small()
                            .icon_only()
                            .tooltip("添加图片（支持 Ctrl+V 粘贴截图）")
                            .clicked()
                        {
                            self.pick_images(ui);
                        }
                    });
                    ui.row().gap(6).items_center().children(|ui| {
                        self.history_control(ui);
                        let model_label = self.selected_model_label();
                        let trigger = ui
                            .button(model_label)
                            .icon(IconName::Cpu)
                            .icon_end(IconName::ChevronDown)
                            .ghost()
                            .small()
                            .tooltip("选择模型")
                            .response();
                        self.model_menu(ui, &trigger);
                        if running_again {
                            let has_text = !self.input.trim().is_empty();
                            if has_text
                                && ui
                                    .button("追加")
                                    .icon(IconName::Send)
                                    .icon_only()
                                    .outline()
                                    .small()
                                    .tooltip("加入队列，本轮结束后自动发送 (Enter)")
                                    .clicked()
                            {
                                self.append_queue(ui);
                            }
                            if has_text
                                && ui
                                    .button("中断发送")
                                    .icon(IconName::ArrowUp)
                                    .icon_only()
                                    .outline()
                                    .small()
                                    .tooltip("中断当前输出并立即发送此消息 (Ctrl+Enter)")
                                    .clicked()
                            {
                                self.interrupt_and_send(ui);
                            }
                            if ui
                                .button("停止")
                                .icon(IconName::Stop)
                                .icon_only()
                                .small()
                                .tooltip("停止生成 (Esc)")
                                .clicked()
                            {
                                self.abort_active();
                            }
                        } else {
                            let can_send =
                                !self.input.trim().is_empty() || !self.pending_images.is_empty();
                            if ui
                                .button("发送")
                                .icon(IconName::ArrowUp)
                                .icon_only()
                                .primary()
                                .tooltip("发送 (Enter)")
                                .disabled(!can_send)
                                .clicked()
                            {
                                self.send_current(ui);
                            }
                        }
                    });
                });
            });
        });
        if let Some(index) = remove_image {
            self.remove_pending_image(index);
        }
        if cancel_edit {
            self.cancel_edit_message();
        }
        let _ = running;
    }

    fn goal_banner(&mut self, ui: &mut Ui) {
        let t = ui.theme();
        let Some(goal) = self.session.as_ref().and_then(|session| session.goal.clone()) else {
            return;
        };
        ui.key("1z-goal-banner", |ui| {
            ui.container(
                Style::row()
                    .w_fill()
                    .items_center()
                    .gap(6)
                    .px(12)
                    .pt(6)
                    .pb(8)
                    .bg(theme::soft(&t, t.accent))
                    .border(1, t.accent.mix(t.surface, 0.75))
                    .rounded(10),
            )
            .children(|ui| {
                ui.icon(IconName::Flag).size(13).text_color(t.accent);
                widgets::tag(ui, "目标", t.accent);
                ui.text(&goal).text_sm().w_fill().truncate();
                if widgets::icon_button(ui, IconName::Close, "清除会话目标") {
                    self.clear_goal();
                }
            });
        });
    }

    fn compaction_banner(&mut self, ui: &mut Ui) {
        let session_id = self.session.as_ref().map(|session| session.id.clone());
        let compacting = session_id
            .as_ref()
            .is_some_and(|id| self.compacting.contains(id));
        if !compacting {
            return;
        }
        let auto = session_id
            .as_ref()
            .is_some_and(|id| self.auto_compacting.contains(id));
        ui.key("1z-compaction-banner", |ui| {
            ui.row()
                .w_fill()
                .px(12)
                .pt(4)
                .pb(8)
                .gap(6)
                .items_center()
                .children(|ui| {
                    ui.spinner().size(12);
                    ui.text(if auto {
                        format!(
                            "正在自动压缩上下文（上下文超过 {}% 阈值）…",
                            onez_core::compact::AUTO_COMPACT_THRESHOLD_PERCENT
                        )
                    } else {
                        "正在压缩上下文…".to_string()
                    })
                    .text_sm()
                    .muted();
                });
        });
    }

    /// Splits matching entries into built-in commands plus matching skills split into the recent
    /// section and the Skills preview, honouring "show more".
    fn slash_visible(
        &self,
        matches: &[SlashEntry],
    ) -> (Vec<BuiltinCommand>, Vec<Skill>, Vec<Skill>, usize) {
        let mut commands = Vec::new();
        let mut skills = Vec::new();
        for entry in matches {
            match entry {
                SlashEntry::Command(command) => commands.push(*command),
                SlashEntry::Skill(skill) => skills.push(skill.clone()),
            }
        }
        let (recent, rest): (Vec<Skill>, Vec<Skill>) = skills
            .into_iter()
            .partition(|skill| self.config.recent_skills.iter().any(|name| name == &skill.name));
        let hidden = if self.slash_expanded {
            0
        } else {
            rest.len().saturating_sub(SLASH_SKILL_PREVIEW)
        };
        let skills = if hidden > 0 {
            rest[..SLASH_SKILL_PREVIEW].to_vec()
        } else {
            rest
        };
        (commands, recent, skills, hidden)
    }

    fn slash_popup(&mut self, ui: &mut Ui, matches: &[SlashEntry], anchor: &Response) {
        let t = ui.theme();
        let (commands, recent, skills, hidden) = self.slash_visible(matches);
        if commands.is_empty() && recent.is_empty() && skills.is_empty() {
            return;
        }
        let rect = anchor.rect();
        let width = if rect.w > 1.0 { rect.w } else { 760.0 };
        let list_max_h = (rect.y - 20.0).clamp(120.0, 390.0);
        let place = Place::Anchored {
            anchor: rect,
            side: Side::Top,
            align: Align::Start,
        };
        let index = self.slash_index;
        let mut flat = 0usize;
        let mut accept: Option<SlashEntry> = None;
        let mut expand = false;
        ui.overlay_for(anchor, place)
            .style(
                Style::column()
                    .w(width)
                    .p(8)
                    .bg(t.surface)
                    .border(1, t.border)
                    .rounded(14)
                    .shadow(16, 4, theme::card_shadow(&t)),
            )
            .children(|ui| {
                ui.scroll()
                    .w_fill()
                    .max_h(list_max_h)
                    .scrollbar(Scrollbar::Auto)
                    .gap(0)
                    .children(|ui| {
                    if !commands.is_empty() {
                        slash_section_header(ui, "指令");
                        for command in &commands {
                            let selected = flat == index;
                            flat += 1;
                            if slash_row(
                                ui,
                                &t,
                                command.name(),
                                command.spec().description,
                                selected,
                            ) {
                                accept = Some(SlashEntry::Command(*command));
                            }
                        }
                    }
                    if !recent.is_empty() {
                        slash_section_header(ui, "最近使用");
                        for skill in &recent {
                            let selected = flat == index;
                            flat += 1;
                            if slash_row(ui, &t, &skill.name, &skill.description, selected) {
                                accept = Some(SlashEntry::Skill(skill.clone()));
                            }
                        }
                    }
                    if !skills.is_empty() {
                        slash_section_header(ui, "Skills");
                        for skill in &skills {
                            let selected = flat == index;
                            flat += 1;
                            if slash_row(ui, &t, &skill.name, &skill.description, selected) {
                                accept = Some(SlashEntry::Skill(skill.clone()));
                            }
                        }
                        if hidden > 0 {
                            let (_, resp) = ui
                                .container(
                                    Style::row()
                                        .w_fill()
                                        .h(34)
                                        .px(10)
                                        .gap(10)
                                        .items_center()
                                        .rounded(8),
                                )
                                .hover(|s| s.bg(t.muted))
                                .children_with_response(|ui| {
                                    ui.text(format_args!("显示更多 Skills 还有 {hidden} 个 Skills"))
                                        .text_sm()
                                        .muted();
                                });
                            if resp.clicked() {
                                expand = true;
                            }
                        }
                    }
                });
            });
        if expand {
            self.slash_expanded = true;
        }
        if let Some(entry) = accept {
            self.apply_slash(&entry);
        }
    }

    fn model_menu(&mut self, ui: &mut Ui, trigger: &Response) {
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

    fn meta_chips(&mut self, ui: &mut Ui) {
        ui.row().w_fill().items_center().gap(4).px(4).pt(8).children(|ui| {
            let ws_name = self.workspace_name();
            if self.workspace_locked() {
                ui.button(ws_name)
                    .icon(IconName::Folder)
                    .ghost()
                    .small()
                    .tooltip("对话已开始，工作区已锁定；请新建任务后再切换")
                    .disabled(true);
            } else {
                let trigger = ui
                    .button(ws_name)
                    .icon(IconName::Folder)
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
                        if ui
                            .menu_item(name)
                            .icon(IconName::Folder)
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
    fn thinking_control(&mut self, ui: &mut Ui) {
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
    fn context_window_control(&mut self, ui: &mut Ui) {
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
    fn context_control(&mut self, ui: &mut Ui) {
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
                    p.stroke_path(
                        &arc,
                        StrokeStyle::new(2.6).cap(LineCap::Round),
                        ring_color,
                    );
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
                            ui.container(
                                Style::row()
                                    .size(7.0, 7.0)
                                    .rounded(4)
                                    .bg(colors[index]),
                            )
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
    fn history_control(&mut self, ui: &mut Ui) {
        let items = self
            .session
            .as_ref()
            .map(history_items)
            .unwrap_or_default();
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
                                            ui.icon(IconName::Image)
                                                .size(13)
                                                .text_color(t.accent);
                                            ui.text(format_args!("图片×{}", item.images))
                                                .text_sm()
                                                .text_color(t.accent);
                                        });
                                    }
                                    ui.text(&item.text)
                                        .text_sm()
                                        .w_fill()
                                        .truncate();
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

    /// Pending follow-ups queued while the agent is running, shown above the composer as cards
    /// (grip + text + four actions) with a "队列 N" toggle below them.
    fn queue_section(&mut self, ui: &mut Ui) {
        let t = ui.theme();
        let Some(session_id) = self.active_session_id() else {
            return;
        };
        let Some(run) = self.runs.get(&session_id) else {
            return;
        };
        if run.queue.is_empty() {
            return;
        }
        let open = run.queue_open;
        let queue = run.queue.clone();
        let edit = run.queue_edit.clone();
        let count = queue.len();
        let mut draft = edit
            .as_ref()
            .map(|edit| edit.text.clone())
            .unwrap_or_default();
        let mut action: Option<QueueAction> = None;

        ui.column().w_fill().children(|ui| {
            if open {
                ui.column().w_fill().gap(6).pb(6).children(|ui| {
                    for (index, text) in queue.iter().enumerate() {
                        let editing = edit.as_ref().is_some_and(|edit| edit.index == index);
                        ui.container(
                            Style::row()
                                .w_fill()
                                .items_center()
                                .gap(8)
                                .px(10)
                                .py(7)
                                .rounded(12)
                                .bg(t.muted),
                        )
                        .children(|ui| {
                            ui.icon(IconName::GripVertical)
                                .size(14)
                                .text_color(t.muted_foreground);
                            if editing {
                                ui.text_input(&mut draft)
                                    .small()
                                    .unframed()
                                    .w_fill()
                                    .placeholder("修改队列消息")
                                    .aria_label("编辑队列消息");
                                if ui
                                    .button("保存")
                                    .icon(IconName::Check)
                                    .icon_only()
                                    .small()
                                    .primary()
                                    .tooltip("保存队列消息")
                                    .clicked()
                                {
                                    if let Some(edit) = &edit {
                                        action =
                                            Some(QueueAction::SaveEdit(edit.index, draft.clone()));
                                    }
                                }
                                if ui
                                    .button("取消")
                                    .icon(IconName::Close)
                                    .icon_only()
                                    .small()
                                    .ghost()
                                    .tooltip("取消编辑")
                                    .clicked()
                                {
                                    action = Some(QueueAction::CancelEdit);
                                }
                            } else {
                                let shown = display_user_text(text);
                                let shown = util::truncate_chars(&shown, 72);
                                ui.text(shown).text_sm().w_fill().truncate();
                                ui.row().gap(2).items_center().children(|ui| {
                                    if widgets::icon_button(
                                        ui,
                                        IconName::Redo,
                                        "追加此消息，不中断模型输出",
                                    ) {
                                        action = Some(QueueAction::Steer(index));
                                    }
                                    if widgets::icon_button(
                                        ui,
                                        IconName::Send,
                                        "中断当前输出并发送此消息",
                                    ) {
                                        action = Some(QueueAction::Interrupt(index));
                                    }
                                    if widgets::icon_button(ui, IconName::Edit, "修改队列消息") {
                                        action = Some(QueueAction::Edit(index, text.clone()));
                                    }
                                    if widgets::icon_button(ui, IconName::Trash, "删除队列消息") {
                                        action = Some(QueueAction::Delete(index));
                                    }
                                });
                            }
                        });
                    }
                });
            }
            ui.row().w_fill().items_center().gap(6).children(|ui| {
                if ui
                    .button(format_args!("队列 {count}"))
                    .icon(if open {
                        IconName::ChevronUp
                    } else {
                        IconName::ChevronDown
                    })
                    .ghost()
                    .small()
                    .tooltip(if open { "收起队列" } else { "展开队列" })
                    .clicked()
                {
                    action = Some(QueueAction::Toggle);
                }
                ui.text("不中断当前输出，本轮结束后自动发送下一条")
                    .text_size(11.5)
                    .muted();
            });
        });

        if let Some(edit) = &edit {
            if let Some(run) = self.runs.get_mut(&session_id) {
                if let Some(current) = run.queue_edit.as_mut() {
                    if current.index == edit.index {
                        current.text = draft.clone();
                    }
                }
            }
        }
        match action {
            Some(QueueAction::Toggle) => {
                if let Some(run) = self.runs.get_mut(&session_id) {
                    run.queue_open = !run.queue_open;
                }
            }
            Some(QueueAction::Steer(index)) => self.steer_queued(index),
            Some(QueueAction::Interrupt(index)) => self.interrupt_queued(index),
            Some(QueueAction::Edit(index, text)) => self.begin_queue_edit(index, text),
            Some(QueueAction::Delete(index)) => self.cancel_queued(index),
            Some(QueueAction::SaveEdit(index, text)) => self.save_queue_edit(index, text),
            Some(QueueAction::CancelEdit) => self.cancel_queue_edit(),
            None => {}
        }
    }

    // ---- transcript ---------------------------------------------------------------------

    fn transcript(&mut self, ui: &mut Ui, sticky_headers: &mut Vec<ProcessHeaderInfo>) {
        let t = ui.theme();
        let Some(session) = self.session.clone() else {
            return;
        };
        let session_id = session.id.clone();
        let run: Option<RunUi> = self.runs.get(&session_id).cloned();
        let running = run.is_some();
        if running {
            // Keep the "执行中 Ns" timer and spinner ticking.
            ui.request_repaint_after(Duration::from_millis(500));
        }
        let mut regenerate_at: Option<usize> = None;
        let mut fork_reply_at: Option<usize> = None;
        let mut edit_at: Option<usize> = None;
        let total = session.messages.len();
        let mut index = 0;
        while index < total {
            if onez_core::compact::is_compaction_summary(&session.messages[index]) {
                self.compaction_card(ui, &session_id, index, &session.messages[index]);
                index += 1;
                continue;
            }
            if !matches!(session.messages[index], AgentMessage::User(_)) {
                index += 1;
                continue;
            }
            // Collect the assistant messages that follow this user message.
            let mut next = index + 1;
            let mut assistant_indices: Vec<usize> = Vec::new();
            while next < total
                && !matches!(session.messages[next], AgentMessage::User(_))
                && !onez_core::compact::is_compaction_summary(&session.messages[next])
            {
                if matches!(session.messages[next], AgentMessage::Assistant(_)) {
                    assistant_indices.push(next);
                }
                next += 1;
            }
            let is_last_turn = next >= total;
            let active_turn = running && is_last_turn;
            let streaming = if active_turn {
                run.as_ref().and_then(|run| run.streaming.as_ref())
            } else {
                None
            };
            ui.column().w_fill().gap(10).children(|ui| {
                self.user_bubble(ui, &session, index, &mut edit_at);
                self.turn_block(
                    ui,
                    &session,
                    &session_id,
                    index,
                    &assistant_indices,
                    streaming,
                    run.as_ref(),
                    active_turn,
                    &mut regenerate_at,
                    &mut fork_reply_at,
                    sticky_headers,
                );
            });
            index = next;
        }

        // Run error banner.
        if let Some(err) = self.run_errors.get(&session_id).cloned() {
            ui.container(
                Style::column()
                    .w_fill()
                    .bg(theme::soft(&t, t.danger))
                    .border(1, t.danger.mix(t.surface, 0.65))
                    .rounded(10)
                    .px(14)
                    .py(10),
            )
            .children(|ui| {
                ui.row().gap(8).items_start().children(|ui| {
                    ui.icon(IconName::Warning).size(16).text_color(t.danger);
                    ui.column().gap(2).children(|ui| {
                        ui.text("运行未完成")
                            .font_medium()
                            .text_sm()
                            .text_color(t.danger);
                        ui.text(&err).text_sm().muted().selectable();
                    });
                });
            });
        }

        if let Some(index) = edit_at {
            self.begin_edit_message(index);
        }
        if let Some(index) = fork_reply_at {
            self.fork_from_reply(index);
        }
        if let Some(index) = regenerate_at {
            self.regenerate_from_turn(index);
        }
    }

    fn compaction_card(
        &mut self,
        ui: &mut Ui,
        session_id: &str,
        index: usize,
        message: &AgentMessage,
    ) {
        let t = ui.theme();
        let summary = onez_core::compact::compaction_summary_text(message);
        let timestamp = match message {
            AgentMessage::Custom(custom) => custom.timestamp,
            _ => 0,
        };
        let key = format!("{session_id}:compaction:{index}");
        let open = self.expanded_items.contains(&key);
        let preview: String = summary.split_whitespace().collect::<Vec<_>>().join(" ");
        let preview = util::truncate_chars(&preview, 150);
        let mut toggle = false;
        ui.container(
            Style::column()
                .w_fill()
                .gap(6)
                .bg(theme::soft(&t, t.accent))
                .border(1, t.accent.mix(t.surface, 0.7))
                .rounded(12)
                .px(14)
                .py(10),
        )
        .children(|ui| {
            ui.row().w_fill().items_center().gap(6).children(|ui| {
                ui.icon(IconName::Archive).size(14).text_color(t.accent);
                ui.text("上下文已压缩").text_sm().font_medium();
                ui.text("以上对话仍保留可见；模型后续只使用此摘要及之后的消息继续")
                    .text_size(11.5)
                    .muted()
                    .truncate();
                ui.spacer();
                ui.text(util::format_relative_time(timestamp))
                    .text_size(11.5)
                    .muted();
                if ui
                    .button(if open { "收起摘要" } else { "查看摘要" })
                    .icon(if open {
                        IconName::ChevronUp
                    } else {
                        IconName::FileText
                    })
                    .icon_only()
                    .ghost()
                    .small()
                    .tooltip(if open { "收起压缩摘要" } else { "查看压缩摘要" })
                    .clicked()
                {
                    toggle = true;
                }
            });
            if open {
                if summary.is_empty() {
                    ui.text("（摘要为空）").text_sm().muted();
                } else {
                    render_markdown(ui, &summary);
                }
            } else if !preview.is_empty() {
                ui.text(&preview).text_size(11.5).muted().line_clamp(2);
            }
        });
        if toggle {
            if open {
                self.expanded_items.remove(&key);
            } else {
                self.expanded_items.insert(key);
            }
        }
    }

    fn user_bubble(
        &mut self,
        ui: &mut Ui,
        session: &onez_core::Session,
        index: usize,
        edit_at: &mut Option<usize>,
    ) {
        let t = ui.theme();
        let Some(AgentMessage::User(user)) = session.messages.get(index) else {
            return;
        };
        let raw = user_message_text(user);
        let shown = display_user_text(&raw);
        let images = user_message_images(user);
        let has_text = !shown.trim().is_empty();
        let invoked = skill_invocation_display(&raw);
        let skill_name = invoked
            .as_deref()
            .and_then(|text| text.strip_prefix('/'))
            .map(|text| {
                text.split_whitespace()
                    .next()
                    .unwrap_or(text)
                    .to_string()
            });
        let (_, bubble) = ui
            .column()
            .w_fill()
            .gap(2)
            .items_end()
            .children_with_response(|ui| {
                ui.container(
                    Style::column()
                        .bg(theme::user_bubble(&t))
                        .rounded(14)
                        .px(14)
                        .py(10)
                        .max_w(640),
                )
                .children(|ui| {
                    if let Some(name) = &skill_name {
                        ui.row()
                            .gap(6)
                            .items_center()
                            .pb(4)
                            .children(|ui| {
                                widgets::tag(ui, "技能", t.accent);
                                ui.text(name).text_sm().font_medium().muted();
                            });
                    }
                    if !images.is_empty() {
                        ui.flow()
                            .gap(6)
                            .max_w(560.0)
                            .pb(if has_text { 6.0 } else { 0.0 })
                            .children(|ui| {
                                for (image_index, image) in images.iter().enumerate() {
                                    let key = format!(
                                        "user:{}:{}:{}:{}:{}",
                                        session.id,
                                        index,
                                        image_index,
                                        image.mime_type,
                                        image.data.len()
                                    );
                                    let ext = onez_core::image::extension_for_mime(&image.mime_type);
                                    let label = if image_index == 0 {
                                        format!("image.{ext}")
                                    } else {
                                        format!("image_{image_index}.{ext}")
                                    };
                                    self.conversation_image_link(
                                        ui,
                                        &key,
                                        image,
                                        &label,
                                        "用户发送",
                                    );
                                }
                            });
                    }
                    if has_text {
                        ui.text(&shown)
                            .selectable()
                            .line_height(22.0)
                            .font(theme::CHAT_FONT)
                            .w_fill();
                    }
                });
                ui.row().gap(2).items_center().children(|ui| {
                    if has_text
                        && ui
                            .button("复制")
                            .icon(IconName::Copy)
                            .icon_only()
                            .ghost()
                            .small()
                            .tooltip("复制这条消息")
                            .clicked()
                    {
                        ui.copy_text(&shown);
                        ui.toast("已复制");
                    }
                    if ui
                        .button("修改")
                        .icon(IconName::Edit)
                        .icon_only()
                        .ghost()
                        .small()
                        .tooltip("修改这条消息并在当前对话中重新生成（之后的消息会被替换）")
                        .clicked()
                    {
                        *edit_at = Some(index);
                    }
                });
            });
        if self.pending_scroll_user == Some(index) {
            ui.scroll_into_view(&bubble);
            self.pending_scroll_user = None;
        }
    }

    /// Renders one image in the conversation as a link: click selects it in the right inspector,
    /// hovering shows its details (name, format, dimensions, size and a small preview).
    fn conversation_image_link(
        &mut self,
        ui: &mut Ui,
        key: &str,
        image: &ImageContent,
        label: &str,
        source: &'static str,
    ) {
        let resp = ui
            .button(label)
            .icon(IconName::Image)
            .link()
            .small()
            .tooltip("点击在右侧查看图片，悬停查看详情")
            .response();
        if resp.hovered() {
            ui.set_cursor(cpui::CursorIcon::Pointer);
        }
        if resp.clicked() {
            self.select_image(key, image, label, source);
        }
        ui.hover_card(&resp).children(|ui| {
            // Decode the preview and metadata only while the card is open.
            let thumbnail = self.cached_image_bitmap(key, image, onez_core::image::PREVIEW_MAX_SIDE);
            let info = self.cached_image_info(key, image);
            ui.column().gap(6).children(|ui| {
                if let Some(bitmap) = &thumbnail {
                    let (w, h) = fit_image_size(bitmap.size(), 280.0, 180.0);
                    ui.image(bitmap).size(w, h).alt("图片预览");
                }
                let t = ui.theme();
                ui.text(label).text_sm().font_medium().truncate();
                ui.text(format_args!("来源：{source}")).text_size(11.5).muted();
                match &info {
                    Some(info) => {
                        ui.text(format_args!(
                            "{} × {} · {} · {}",
                            info.width,
                            info.height,
                            info.mime_type,
                            format_image_bytes(info.byte_len)
                        ))
                        .text_size(11.5)
                        .text_color(t.muted_foreground);
                    }
                    None => {
                        ui.text(format_args!(
                            "{} · {}",
                            image.mime_type,
                            format_image_bytes(approx_base64_bytes(image.data.len()))
                        ))
                        .text_size(11.5)
                        .text_color(t.muted_foreground);
                    }
                }
            });
        });
    }

    /// One assistant turn: a collapsed process header ("已完成 43s") that expands into thinking,
    /// intermediate messages and tool calls, followed by the formal answer only.
    #[allow(clippy::too_many_arguments)]
    fn turn_block(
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
        let auto_expanded = active_turn
            && self.config.show_process
            && !self.auto_collapsed_turns.contains(&key);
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
            ui.container(
                Style::column()
                    .w_fill()
                    .gap(2)
                    .pl(10)
                    .pr(8)
                    .pb(2),
            )
            .children(|ui| {
                if let Some(previous) = previous {
                    ui.container(
                        Style::row()
                            .w_fill()
                            .items_center()
                            .gap(6),
                    )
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
                ui.container(Style::row().w_fill().items_center().gap(6)).children(|ui| {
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
            ui.container(
                Style::column()
                    .w_fill()
                    .gap(0)
                    .pl(4),
            )
            .children(|ui| {
                for (entry_pos, &(message, message_index, _live)) in entries.iter().enumerate() {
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
                                        .children(|ui| {
                                            thinking_body(ui, body);
                                        });
                                    });
                                }
                            }
                            Content::Text(text) => {
                                // The answer entry's text is rendered below as the formal answer.
                                if is_answer || text.text.trim().is_empty() {
                                    continue;
                                }
                                if let Some(line) = plain_narration(&text.text) {
                                    ui.container(
                                        Style::row().w_fill().pl(26).pr(8).py(3),
                                    )
                                    .children(|ui| {
                                        ui.text(line)
                                            .text_sm()
                                            .w_fill()
                                            .line_height(20.0)
                                            .font(theme::CHAT_FONT);
                                    });
                                } else {
                                    ui.container(
                                        Style::column().w_fill().pl(26).pr(8).py(2),
                                    )
                                    .children(|ui| {
                                        render_markdown(ui, &text.text);
                                    });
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
                render_markdown(ui, &text);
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
                ui.row().w_fill().items_center().gap(2).pt(2).children(|ui| {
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

    #[allow(clippy::too_many_arguments)]
    fn tool_item(
        &mut self,
        ui: &mut Ui,
        item_key: String,
        call: &ToolCall,
        session: &onez_core::Session,
        message_index: usize,
        run: Option<&RunUi>,
        live: bool,
        batch: usize,
    ) {
        let stored_result = find_tool_result(&session.messages, message_index + 1, &call.id);
        let images: Vec<(usize, &ImageContent)> = stored_result
            .map(|result| {
                result
                    .content
                    .iter()
                    .enumerate()
                    .filter_map(|(block_index, block)| match block {
                        Content::Image(image) => Some((block_index, image)),
                        _ => None,
                    })
                    .collect()
            })
            .unwrap_or_default();
        let (status, output) = if let Some(tool) = run.and_then(|run| run.tools.get(&call.id)) {
            (tool.status, tool.output.clone())
        } else if let Some(result) = stored_result {
            (
                if result.is_error {
                    ToolStatus::Error
                } else {
                    ToolStatus::Done
                },
                content_blocks_text(&result.content),
            )
        } else if live {
            (ToolStatus::Running, String::new())
        } else {
            (ToolStatus::Done, String::new())
        };
        let label = tool_label_owned(&call.name);
        let icon = tool_icon(&call.name);
        let summary = tool_summary(&call.name, &call.arguments);
        let has_args = call
            .arguments
            .as_object()
            .is_some_and(|object| !object.is_empty());
        let has_output = !output.trim().is_empty() || !images.is_empty();
        let has_details = has_args || has_output;
        let open = has_details && self.expanded_items.contains(&item_key);
        if process_row(
            ui,
            icon,
            &label,
            &summary,
            open,
            Some(status),
            has_details,
            batch,
        ) {
            if open {
                self.expanded_items.remove(&item_key);
            } else {
                self.expanded_items.insert(item_key.clone());
            }
        }
        if has_details && self.expanded_items.contains(&item_key) {
            // Keyed by call id so the detail fold keeps its state as calls are appended live.
            ui.key(format!("1z-tool:{}", call.id), |ui| {
                ui.container(
                    Style::column()
                        .w_fill()
                        .pl(26)
                        .pr(8)
                        .pb(4)
                        .gap(4),
                )
                .children(|ui| {
                    if has_args {
                        let args = serde_json::to_string_pretty(&call.arguments)
                            .unwrap_or_else(|_| "{}".to_string());
                        let args = util::truncate_chars(&args, 1200);
                        code_panel(ui, &args, 24, false);
                    }
                    if has_output {
                        let text = util::truncate_chars(output.trim(), 3600);
                        if !text.is_empty() {
                            code_panel(ui, &text, 36, status == ToolStatus::Error);
                        }
                    }
                    if !images.is_empty() {
                        ui.flow().w_fill().gap(6).children(|ui| {
                            for (image_index, (block_index, image)) in images.iter().enumerate() {
                                let key = format!(
                                    "tool:{}:{}:{}:{}:{}",
                                    session.id,
                                    call.id,
                                    block_index,
                                    image.mime_type,
                                    image.data.len()
                                );
                                let ext = onez_core::image::extension_for_mime(&image.mime_type);
                                let label = if image_index == 0 {
                                    format!("{}.{ext}", call.name)
                                } else {
                                    format!("{}_{image_index}.{ext}", call.name)
                                };
                                self.conversation_image_link(
                                    ui,
                                    &key,
                                    image,
                                    &label,
                                    "工具读取",
                                );
                            }
                        });
                    }
                });
            });
        }
    }
    /// Toggles one turn's process fold and returns whether it is expanded afterwards. While a
    /// turn is running with 「展示过程」 enabled, expansion is automatic and a click only records
    /// a manual override for that running turn; the override is cleared when the turn finishes
    /// so the process collapses automatically.
    fn toggle_turn_expanded(&mut self, key: &str, active_turn: bool, expanded: bool) -> bool {
        if active_turn && self.config.show_process {
            self.expanded_turns.remove(key);
            if self.auto_collapsed_turns.remove(key) {
                true
            } else {
                self.auto_collapsed_turns.insert(key.to_string());
                let prefix = format!("{key}:");
                self.expanded_items.retain(|item| !item.starts_with(&prefix));
                false
            }
        } else if expanded {
            self.expanded_turns.remove(key);
            let prefix = format!("{key}:");
            self.expanded_items.retain(|item| !item.starts_with(&prefix));
            false
        } else {
            self.expanded_turns.insert(key.to_string());
            true
        }
    }
}

/// A turn's process header in transcript coordinates, used to pin the last scrolled-past header
/// at the top of the conversation area (sticky scroll).
#[derive(Clone)]
struct ProcessHeaderInfo {
    key: String,
    label: String,
    expanded: bool,
    active: bool,
    retry_notice: Option<String>,
    has_process: bool,
    rect: Rect,
}

/// Pins the process header of the scrolled-past turn at the top of the transcript scroll area
/// only while its process is expanded. Returns the header index that was clicked so the caller
/// can toggle its process fold.
fn process_sticky_overlay(
    ui: &mut Ui,
    t: &cpui::Theme,
    scroll: &Response,
    headers: &[ProcessHeaderInfo],
) -> Option<usize> {
    if headers.is_empty() {
        return None;
    }
    let viewport = scroll.rect();
    if viewport.w <= 0.0 || viewport.h <= 0.0 {
        return None;
    }
    if ui.scroll_offset(scroll) <= 0.5 {
        return None;
    }
    let (index, active) = headers
        .iter()
        .enumerate()
        .filter(|(_, header)| {
            header.has_process
                && header.expanded
                && header.rect.w > 0.0
                && header.rect.y <= viewport.y + 0.5
        })
        .max_by(|a, b| a.1.rect.y.total_cmp(&b.1.rect.y))?;
    if active.rect.y >= viewport.y - 0.5 {
        return None;
    }
    let height = active.rect.h.max(30.0) + 2.0;
    let mut clicked = false;
    ui.overlay(Place::At(active.rect.x, viewport.y - 1.0))
        .w(active.rect.w)
        .h(height)
        .bg(t.background)
        .children(|ui| {
            ui.row()
                .w_fill()
                .h(height)
                .items_center()
                .gap(4)
                .children(|ui| {
                    if active.active {
                        ui.spinner().size(13);
                    }
                    let arrow = if active.expanded {
                        IconName::ChevronDown
                    } else {
                        IconName::ChevronRight
                    };
                    if ui
                        .button(&active.label)
                        .ghost()
                        .small()
                        .icon_end(arrow)
                        .tooltip(if active.expanded {
                            "收起执行过程"
                        } else {
                            "展开查看执行过程"
                        })
                        .clicked()
                    {
                        if active.has_process {
                            clicked = true;
                        }
                    }
                    if active.active {
                        if let Some(notice) = &active.retry_notice {
                            ui.text(notice).text_sm().muted().truncate();
                        }
                    }
                });
        });
    clicked.then_some(index)
}

/// Human-readable image byte size: `512 B`, `1.2 KB`, `3.4 MB`.
pub(crate) fn format_image_bytes(bytes: usize) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = 1024.0 * 1024.0;
    if bytes < 1024 {
        format!("{bytes} B")
    } else if (bytes as f64) < MB {
        format!("{:.1} KB", bytes as f64 / KB)
    } else {
        format!("{:.1} MB", bytes as f64 / MB)
    }
}

/// Approximate decoded byte size of a base64 payload.
pub(crate) fn approx_base64_bytes(base64_len: usize) -> usize {
    base64_len / 4 * 3
}

/// Scales an image's pixel dimensions to fit within `max_w` × `max_h` without upscaling.
fn fit_image_size((width, height): (u32, u32), max_w: f32, max_h: f32) -> (f32, f32) {
    if width == 0 || height == 0 {
        return (max_w.min(64.0), max_h.min(64.0));
    }
    let scale = (max_w / width as f32)
        .min(max_h / height as f32)
        .clamp(0.001, 1.0);
    (
        (width as f32 * scale).max(1.0),
        (height as f32 * scale).max(1.0),
    )
}

/// A collapsible one-line row in the expanded process list: icon, title, muted summary and a
/// chevron, plus an optional tool status. Returns true when clicked.
#[allow(clippy::too_many_arguments)]
fn process_row(
    ui: &mut Ui,
    icon: IconName,
    title: &str,
    summary: &str,
    open: bool,
    status: Option<ToolStatus>,
    toggles: bool,
    batch: usize,
) -> bool {
    let t = ui.theme();
    let (_, resp) = ui
        .container(
            Style::row()
                .w_fill()
                .h(26)
                .px(6)
                .gap(6)
                .items_center()
                .rounded(7)
                .bg(theme::transparent()),
        )
        .hover(|s| s.bg(t.muted))
        .children_with_response(|ui| {
            ui.icon(icon).size(14).text_color(t.muted_foreground);
            ui.text(title).text_sm().muted().font_medium();
            if !summary.is_empty() {
                ui.text(summary)
                    .text_size(12.0)
                    .muted()
                    .mono()
                    .truncate();
            }
            ui.spacer();
            if batch > 1 {
                ui.container(
                    Style::row()
                        .h(18)
                        .px(6)
                        .items_center()
                        .rounded(5)
                        .bg(theme::soft(&t, t.accent)),
                )
                .children(|ui| {
                    ui.text(format!("并行 ×{batch}"))
                        .text_size(10.5)
                        .text_color(t.accent)
                        .font_medium();
                });
            }
            if let Some(status) = status {
                match status {
                    ToolStatus::Running => {
                        ui.spinner().size(12);
                    }
                    ToolStatus::Done => {
                        ui.icon(IconName::Check).size(13).text_color(t.success);
                    }
                    ToolStatus::Error => {
                        ui.icon(IconName::Warning).size(13).text_color(t.danger);
                    }
                }
            }
            if toggles {
                let arrow = if open {
                    IconName::ChevronDown
                } else {
                    IconName::ChevronRight
                };
                ui.icon(arrow).size(13).text_color(t.muted_foreground);
            }
        });
    if toggles {
        ui.tooltip(&resp, if open { "收起" } else { "展开查看" });
        resp.clicked()
    } else {
        false
    }
}

/// Monospace lines inside a rounded panel, capped at `max_lines`.
fn code_panel(ui: &mut Ui, text: &str, max_lines: usize, danger: bool) {
    let t = ui.theme();
    let lines: Vec<&str> = text.lines().collect();
    ui.column()
        .w_fill()
        .gap(2)
        .px(8)
        .py(6)
        .bg(theme::code_bg(&t))
        .rounded(7)
        .children(|ui| {
            for line in lines.iter().take(max_lines) {
                if line.trim().is_empty() {
                    ui.text(" ").mono().text_size(12.0);
                } else {
                    let row = ui.text(*line).mono().text_size(12.0).selectable();
                    if danger {
                        row.text_color(t.danger);
                    }
                }
            }
            if lines.len() > max_lines {
                ui.text(format_args!("… 以及另外 {} 行", lines.len() - max_lines))
                    .text_size(11.5)
                    .muted();
            }
        });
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
            .min_by(|a, b| {
                tool_summary(&a.name, &a.args).cmp(&tool_summary(&b.name, &b.args))
            })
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
    let Some(line) = text
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .next_back()
    else {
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

/// Section caption inside the `/` completion panel.
fn slash_section_header(ui: &mut Ui, title: &str) {
    ui.container(Style::row().w_fill().px(10).pt(8).pb(4))
        .children(|ui| {
            ui.text(title).text_size(11.5).muted();
        });
}

/// The small rounded-square `/` glyph shown at the start of a slash row.
fn slash_badge(ui: &mut Ui, t: &cpui::Theme, dimmed: bool) {
    let border = if dimmed {
        t.border
    } else {
        t.border_strong.mix(t.border, 0.5)
    };
    ui.container(
        Style::row()
            .w(18)
            .h(18)
            .rounded(5)
            .border(1, border)
            .center(),
    )
    .children(|ui| {
        ui.text("/").text_size(11.0).muted().font_medium();
    });
}

/// One selectable slash row: `/` badge, fixed-width name column, single-line description.
fn slash_row(
    ui: &mut Ui,
    t: &cpui::Theme,
    name: &str,
    description: &str,
    selected: bool,
) -> bool {
    let row_style = Style::row()
        .w_fill()
        .h(36)
        .px(10)
        .gap(10)
        .items_center()
        .rounded(8)
        .bg(if selected { t.muted } else { theme::transparent() });
    let (_, resp) = ui
        .container(row_style)
        .hover(|s| s.bg(t.muted))
        .children_with_response(|ui| {
            slash_badge(ui, t, false);
            ui.text(format_args!("/{name}"))
                .text_sm()
                .font_medium()
                .w(190)
                .truncate();
            ui.text(description)
                .text_sm()
                .muted()
                .w_fill()
                .truncate();
        });
    resp.clicked()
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
        || trimmed.chars().any(|ch| {
            matches!(ch, '#' | '*' | '`' | '>' | '[' | ']' | '|' | '_' | '~')
        })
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

/// Action triggered from a queued follow-up card.
enum QueueAction {
    Toggle,
    Steer(usize),
    Interrupt(usize),
    Edit(usize, String),
    Delete(usize),
    SaveEdit(usize, String),
    CancelEdit,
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
