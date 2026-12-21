//! Queued follow-up cards, editing and interrupt actions.

use crate::app::OnezApp;
use crate::widgets;
use cpui::{IconName, Style, Ui};
use onez_core::skills::display_user_text;
use onez_core::util;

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

impl OnezApp {
    /// Pending follow-ups queued while the agent is running, shown above the composer as cards
    /// (grip + text + four actions) with a "队列 N" toggle below them.
    pub(super) fn queue_section(&mut self, ui: &mut Ui) {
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
                                    if widgets::icon_button(ui, IconName::Edit, "修改队列消息")
                                    {
                                        action = Some(QueueAction::Edit(index, text.clone()));
                                    }
                                    if widgets::icon_button(ui, IconName::Trash, "删除队列消息")
                                    {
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
}
