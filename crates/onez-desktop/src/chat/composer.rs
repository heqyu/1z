//! Message composition, task banners, mode selection and slash completion.

use crate::app::{OnezApp, SlashEntry};
use crate::theme;
use crate::widgets;
use cpui::{Align, IconName, Key, Place, Response, Scrollbar, Side, Style, Ui};
use onez_core::commands::BuiltinCommand;
use onez_core::skills::Skill;
use onez_core::types::ImageContent;
use onez_core::WorkMode;

/// Number of skills shown in the `/` popup before the "show more" row.
const SLASH_SKILL_PREVIEW: usize = 4;

impl OnezApp {
    pub(super) fn composer_card(&mut self, ui: &mut Ui) {
        let t = ui.theme();
        let running = self.active_running();
        let mut cancel_edit = false;
        let mut remove_image: Option<usize> = None;

        let question_pending = self.active_session_id().is_some_and(|id| {
            self.runs
                .get(&id)
                .is_some_and(|run| run.pending_question.is_some())
        });

        // Enter: send when idle, or steer into the running turn while active. Suppressed while a
        // question card is open so Enter in a custom-answer box does not inject a steer.
        let composing = !ui.input().preedit.is_empty();
        if !question_pending && !composing && ui.input().keys.contains(&Key::Enter) {
            let ctrl = ui.input().command;
            let shift = ui.input().shift;
            if !shift
                && !ctrl
                && ui.take_key(Key::Enter)
                && (!self.input.trim().is_empty() || !self.pending_images.is_empty())
            {
                if running {
                    self.steer_current(ui);
                } else {
                    self.send_current(ui);
                }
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
                        ui.text(command.spec().usage).text_sm().muted().truncate();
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
                    ui.container(Style::row().w_fill().items_center().gap(6).px(14).pt(8))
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
                    // Pending images use the same link form as transcripts: hover for a preview and
                    // details, click to open the original in the right inspector.
                    let pending: Vec<(String, ImageContent, String)> = self
                        .pending_images
                        .iter()
                        .map(|attachment| {
                            (
                                attachment.key.clone(),
                                attachment.content.clone(),
                                attachment.label.clone(),
                            )
                        })
                        .collect();
                    ui.container(Style::row().w_fill().px(14).pt(10))
                        .children(|ui| {
                            ui.flow().w_fill().gap(8).items_center().children(|ui| {
                                for (index, (key, content, label)) in pending.iter().enumerate() {
                                    ui.key(format!("1z-pending-image:{index}"), |ui| {
                                        ui.row().gap(2).items_center().children(|ui| {
                                            self.conversation_image_link(
                                                ui,
                                                key,
                                                content,
                                                label,
                                                "待发送",
                                            );
                                            if widgets::icon_button(ui, IconName::Close, "移除图片")
                                            {
                                                remove_image = Some(index);
                                            }
                                        });
                                    });
                                }
                            });
                        });
                }
                ui.container(Style::column().w_fill().px(14).pt(12).pb(4))
                    .children(|ui| {
                        let resp = ui
                            .text_input(&mut input)
                            .multiline(2)
                            .max_rows(8)
                            .unframed()
                            .placeholder(if question_pending {
                                "当前正在等待你的回答，请在上方问题卡片中选择"
                            } else {
                                "一起改变世界，/ 调用技能与指令"
                            })
                            .aria_label("输入消息")
                            .disabled(question_pending)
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
                                if let Err(err) = self.attach_image_bytes(image.png(), "剪贴板图片")
                                {
                                    self.pending_toast = Some(format!("无法粘贴图片：{err}"));
                                }
                            }
                        }
                    });
                self.input = input;
                ui.flow()
                    .w_fill()
                    .items_center()
                    .justify_between()
                    .gap(6)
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
                            if self.mode_locked() {
                                ui.button(self.current_mode().label())
                                    .icon(IconName::Layers)
                                    .ghost()
                                    .small()
                                    .tooltip("对话已开始，工作模式已锁定；请新建任务后再切换")
                                    .disabled(true);
                            } else {
                                let mode_trigger = ui
                                    .button(self.current_mode().label())
                                    .icon(IconName::Layers)
                                    .icon_end(IconName::ChevronDown)
                                    .ghost()
                                    .small()
                                    .tooltip("选择工作模式")
                                    .response();
                                self.mode_menu(ui, &mode_trigger);
                            }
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
                            if question_pending {
                                if ui
                                    .button("停止")
                                    .icon(IconName::Stop)
                                    .icon_only()
                                    .small()
                                    .tooltip("停止当前任务 (Esc)")
                                    .clicked()
                                {
                                    self.abort_active();
                                }
                            } else if running_again {
                                let has_text = !self.input.trim().is_empty();
                                if has_text
                                    && ui
                                        .button("发送")
                                        .icon(IconName::ArrowUp)
                                        .icon_only()
                                        .primary()
                                        .small()
                                        .tooltip("追加到当前对话，不中断输出 (Enter)")
                                        .clicked()
                                {
                                    self.steer_current(ui);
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
                                let can_send = !self.input.trim().is_empty()
                                    || !self.pending_images.is_empty();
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

    pub(super) fn goal_banner(&mut self, ui: &mut Ui) {
        let t = ui.theme();
        let Some(goal) = self
            .session
            .as_ref()
            .and_then(|session| session.goal.clone())
        else {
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

    /// Rollback entry of a conversation whose last run saved a workspace snapshot.
    pub(super) fn run_snapshot_banner(&mut self, ui: &mut Ui) {
        if !self.can_rollback_run() {
            return;
        }
        ui.key("1z-run-snapshot-banner", |ui| {
            ui.row()
                .w_fill()
                .px(12)
                .pt(4)
                .pb(8)
                .gap(6)
                .items_center()
                .children(|ui| {
                    ui.icon(IconName::History).size(13);
                    ui.text("本次运行开始前的工作区已保存为快照")
                        .text_sm()
                        .muted()
                        .w_fill()
                        .truncate();
                    if ui
                        .button("回退本次运行")
                        .icon(IconName::Undo)
                        .outline()
                        .small()
                        .tooltip("把工作区还原到本次运行开始前的状态")
                        .clicked()
                    {
                        self.begin_rollback_run();
                    }
                });
        });
    }

    fn mode_menu(&mut self, ui: &mut Ui, trigger: &Response) {
        let current = self.current_mode();
        let mut chosen: Option<WorkMode> = None;
        ui.dropdown_menu(trigger).children(|ui| {
            ui.menu_label("工作模式");
            for mode in WorkMode::MENU_ORDER {
                if ui
                    .menu_item(mode.label())
                    .description(mode.description())
                    .checked(mode == current)
                    .clicked()
                {
                    chosen = Some(mode);
                }
            }
        });
        if let Some(mode) = chosen {
            self.select_mode(mode);
        }
    }

    pub(super) fn compaction_banner(&mut self, ui: &mut Ui) {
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
    pub(super) fn slash_visible(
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
        let (recent, rest): (Vec<Skill>, Vec<Skill>) = skills.into_iter().partition(|skill| {
            self.config
                .recent_skills
                .iter()
                .any(|name| name == &skill.name)
        });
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

    pub(super) fn slash_popup(&mut self, ui: &mut Ui, matches: &[SlashEntry], anchor: &Response) {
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
                                        ui.text(format_args!(
                                            "显示更多 Skills 还有 {hidden} 个 Skills"
                                        ))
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
fn slash_row(ui: &mut Ui, t: &cpui::Theme, name: &str, description: &str, selected: bool) -> bool {
    let row_style = Style::row()
        .w_fill()
        .h(36)
        .px(10)
        .gap(10)
        .items_center()
        .rounded(8)
        .bg(if selected {
            t.muted
        } else {
            theme::transparent()
        });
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
            ui.text(description).text_sm().muted().w_fill().truncate();
        });
    resp.clicked()
}
