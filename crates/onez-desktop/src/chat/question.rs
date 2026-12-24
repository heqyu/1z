//! Inline question card for `AskUserQuestion`, pinned above the composer while a run waits.

use crate::app::OnezApp;
use crate::theme;
use cpui::{IconName, Scrollbar, Style, Ui};
use onez_core::ask_user::PendingQuestionRequest;

impl OnezApp {
    pub(super) fn question_card(&mut self, ui: &mut Ui) {
        let t = ui.theme();
        let Some(session_id) = self.active_session_id() else {
            return;
        };
        let Some(request) = self
            .runs
            .get(&session_id)
            .and_then(|run| run.pending_question.clone())
        else {
            return;
        };
        self.ensure_question_draft(&session_id, &request);

        let question_count = request.questions.len();
        let multi_count = request.questions.iter().filter(|q| q.multi_select).count();
        let submitting = self.question_submitting.contains(&session_id);
        let can_submit = self
            .question_drafts
            .get(&session_id)
            .and_then(|draft| draft.answers(&request.questions))
            .is_some()
            && !submitting;

        let mut submit_clicked = false;
        let mut skip_clicked = false;
        let mut enter_submitted = false;

        ui.key(format!("1z-question-card:{}", request.question_id), |ui| {
            ui.container(
                Style::column()
                    .w_fill()
                    .mb(8)
                    .bg(t.surface)
                    .border(1, t.accent.mix(t.border, 0.45))
                    .rounded(14)
                    .shadow(14, 3, theme::card_shadow(&t)),
            )
            .children(|ui| {
                ui.row()
                    .w_fill()
                    .items_center()
                    .gap(6)
                    .px(14)
                    .pt(10)
                    .pb(6)
                    .children(|ui| {
                        ui.icon(IconName::MessageCircle)
                            .size(15)
                            .text_color(t.accent);
                        ui.text(if question_count == 1 {
                            "1z 向你提问".to_string()
                        } else {
                            format!("1z 向你提问（共 {question_count} 题）")
                        })
                        .text_sm()
                        .font_medium();
                        if multi_count > 0 {
                            ui.text(if multi_count == question_count {
                                "可多选".to_string()
                            } else {
                                "部分可多选".to_string()
                            })
                            .text_size(11.5)
                            .text_color(t.accent);
                        }
                        ui.spacer();
                        ui.text(if submitting {
                            "正在提交…"
                        } else {
                            "作答后继续 · 也可跳过"
                        })
                        .text_size(11.0)
                        .muted();
                    });

                let max_body_h = (ui.window_size().1 * 0.42).clamp(120.0, 380.0);
                ui.scroll()
                    .w_fill()
                    .max_h(max_body_h)
                    .scrollbar(Scrollbar::Auto)
                    .children(|ui| {
                        ui.column().w_fill().px(14).pb(6).gap(12).children(|ui| {
                            if self.render_question_items(ui, &session_id, &request) {
                                enter_submitted = true;
                            }
                        });
                    });

                ui.row()
                    .w_fill()
                    .items_center()
                    .justify_between()
                    .gap(8)
                    .px(12)
                    .pb(10)
                    .pt(4)
                    .children(|ui| {
                        ui.text("支持自定义输入；跳过则由 1z 自行决定")
                            .text_size(11.0)
                            .muted();
                        ui.row().gap(6).items_center().children(|ui| {
                            if ui
                                .button("跳过")
                                .ghost()
                                .small()
                                .disabled(submitting)
                                .tooltip("跳过本次提问，让 1z 根据上下文自行决定")
                                .clicked()
                            {
                                skip_clicked = true;
                            }
                            if ui
                                .button(if submitting {
                                    "提交中…"
                                } else {
                                    "提交回答"
                                })
                                .primary()
                                .small()
                                .disabled(!can_submit)
                                .tooltip("提交选择并继续执行")
                                .clicked()
                            {
                                submit_clicked = true;
                            }
                        });
                    });
            });
        });

        if submit_clicked || (enter_submitted && can_submit) {
            self.submit_question_answers();
        } else if skip_clicked {
            self.skip_question();
        }
    }

    fn ensure_question_draft(&mut self, session_id: &str, request: &PendingQuestionRequest) {
        let needs_reset = self
            .question_drafts
            .get(session_id)
            .is_none_or(|draft| draft.question_id != request.question_id);
        if needs_reset {
            self.question_drafts.insert(
                session_id.to_string(),
                crate::app::QuestionDraft::from_request(request),
            );
        }
    }

    /// Returns true when Enter was pressed inside a custom-answer input.
    fn render_question_items(
        &mut self,
        ui: &mut Ui,
        session_id: &str,
        request: &PendingQuestionRequest,
    ) -> bool {
        let t = ui.theme();
        let mut enter_submitted = false;
        let Some(draft) = self.question_drafts.get_mut(session_id) else {
            return false;
        };

        for (q_index, question) in request.questions.iter().enumerate() {
            let header = question.header.clone();
            ui.column().w_fill().gap(4).children(|ui| {
                ui.flow().w_fill().items_center().gap(6).children(|ui| {
                    crate::widgets::tag(ui, &header, t.accent);
                    ui.text(&question.question).text_sm().font_medium().w_fill();
                });

                for (o_index, option) in question.options.iter().enumerate() {
                    let selected = draft
                        .selected
                        .get(q_index)
                        .is_some_and(|list| list.contains(&o_index));
                    let icon = if question.multi_select {
                        if selected {
                            IconName::SquareCheck
                        } else {
                            IconName::Circle
                        }
                    } else if selected {
                        IconName::Success
                    } else {
                        IconName::Circle
                    };
                    let role = if question.multi_select {
                        cpui::accesskit::Role::CheckBox
                    } else {
                        cpui::accesskit::Role::RadioButton
                    };
                    let mut button = ui
                        .button(&option.label)
                        .aria_role(role)
                        .icon(icon)
                        .w_fill()
                        .small();
                    button = if selected {
                        button.outline()
                    } else {
                        button.ghost()
                    };
                    if button.clicked() {
                        if let Some(list) = draft.selected.get_mut(q_index) {
                            if question.multi_select {
                                if selected {
                                    list.retain(|&i| i != o_index);
                                } else {
                                    list.push(o_index);
                                }
                            } else if selected {
                                list.clear();
                            } else {
                                *list = vec![o_index];
                            }
                        }
                    }
                    if !option.description.trim().is_empty() {
                        ui.container(Style::column().w_fill().pl(22))
                            .children(|ui| {
                                ui.text(&option.description)
                                    .text_size(11.5)
                                    .muted()
                                    .w_fill();
                            });
                    }
                }

                let mut custom = draft.custom.get(q_index).cloned().unwrap_or_default();
                let input = ui
                    .text_input(&mut custom)
                    .placeholder(if question.multi_select {
                        "补充说明或其他想法（可选）…"
                    } else {
                        "其他答案或补充说明（可选）…"
                    });
                let submitted = input
                    .aria_label(format!("自定义回答 · {}", question.header))
                    .w_fill()
                    .submitted();
                if submitted {
                    enter_submitted = true;
                }
                if let Some(slot) = draft.custom.get_mut(q_index) {
                    *slot = custom;
                }
            });
        }
        enter_submitted
    }
}
