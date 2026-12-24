//! Session actions, deletions and process restart confirmations.

use crate::app::OnezApp;
use crate::widgets;
use cpui::Ui;
use onez_core::checkpoint::CheckpointChange;
use onez_core::paths::display_path;

impl OnezApp {
    pub(super) fn rename_session_dialog(&mut self, ui: &mut Ui) {
        if self.pending_rename_session.is_none() {
            return;
        }
        let key = "rename_session";
        if ui.dialog_dismissed(key) {
            self.cancel_rename_session();
            return;
        }
        if !ui.is_dialog_open(key) {
            ui.open_dialog(key);
        }
        let mut submit = false;
        let mut cancel = false;
        let _ = ui.dialog(key).title("重命名会话").children(|ui| {
            ui.column().w(360).gap(12).children(|ui| {
                ui.field("会话名称").children(|ui| {
                    ui.text_input(&mut self.rename_session_input)
                        .placeholder("输入新的会话名称")
                        .w_fill();
                });
                ui.row().w_fill().justify_end().gap(8).children(|ui| {
                    if ui.button("取消").outline().clicked() {
                        cancel = true;
                    }
                    if ui.button("保存").primary().clicked() {
                        submit = true;
                    }
                });
            });
        });
        if cancel {
            self.cancel_rename_session();
            ui.close_dialog(key);
        } else if submit {
            let title = self.rename_session_input.trim().to_string();
            if title.is_empty() {
                self.pending_toast = Some("会话名称不能为空".into());
            } else {
                self.confirm_rename_session();
                ui.close_dialog(key);
            }
        }
    }

    pub(super) fn rewind_dialog(&mut self, ui: &mut Ui) {
        let Some(pending) = self.pending_rewind.clone() else {
            return;
        };
        let key = "rewind_session";
        if ui.dialog_dismissed(key) {
            self.cancel_pending_rewind();
            return;
        }
        if !ui.is_dialog_open(key) {
            ui.open_dialog(key);
        }
        let description = match pending {
            crate::app::PendingRewind::Regenerate { later_turns, .. } => format!(
                "将从这里重新生成，之后 {later_turns} 轮对话的消息会被替换。当前对话会原地更新，不会新建对话。"
            ),
            crate::app::PendingRewind::Edit { .. } => {
                "将修改这条消息并从该处重新生成，之后的消息会被替换。当前对话会原地更新，不会新建对话。"
                    .to_string()
            }
        };
        let confirmed = ui
            .alert_dialog(key, "替换当前对话？")
            .description(description)
            .confirm("替换并重新生成")
            .danger()
            .confirmed();
        if confirmed {
            self.confirm_pending_rewind();
        }
    }

    pub(super) fn rollback_dialog(&mut self, ui: &mut Ui) {
        const MAX_ROWS: usize = 12;
        let Some(pending) = self.pending_rollback.clone() else {
            return;
        };
        let key = "rollback_run";
        if ui.dialog_dismissed(key) {
            self.cancel_rollback_run();
            return;
        }
        if !ui.is_dialog_open(key) {
            ui.open_dialog(key);
        }
        let t = ui.theme();
        let mut confirm = false;
        let mut cancel = false;
        let has_changes = pending.files.as_ref().is_ok_and(|files| !files.is_empty());
        let _ = ui.dialog(key).title("回退本次运行？").children(|ui| {
            ui.column().w(480).gap(12).children(|ui| {
                match &pending.files {
                    Err(err) => {
                        ui.text(format!("无法读取运行前的快照：{err}"))
                            .text_sm()
                            .text_color(t.danger)
                            .w_fill();
                    }
                    Ok(files) if files.is_empty() => {
                        ui.text("工作区与运行前的快照一致，没有需要回退的改动。")
                            .text_sm()
                            .muted()
                            .w_fill();
                    }
                    Ok(files) => {
                        let removed = files
                            .iter()
                            .filter(|file| file.change == CheckpointChange::Added)
                            .count();
                        let restored = files.len() - removed;
                        let mut actions = Vec::new();
                        if restored > 0 {
                            actions.push(format!("还原 {restored} 个文件"));
                        }
                        if removed > 0 {
                            actions.push(format!("删除 {removed} 个运行期间新建的文件"));
                        }
                        ui.text(format!(
                            "工作区会回到本次运行开始前的状态：{}。这段时间里你自己对这些文件的改动也会一并还原。",
                            actions.join("，")
                        ))
                        .text_sm()
                        .w_fill();
                        ui.column().w_fill().gap(4).children(|ui| {
                            for file in files.iter().take(MAX_ROWS) {
                                ui.row().w_fill().gap(8).items_center().children(|ui| {
                                    match file.change {
                                        CheckpointChange::Added => {
                                            widgets::tag(ui, "删除", t.danger)
                                        }
                                        CheckpointChange::Modified => {
                                            widgets::tag(ui, "还原", t.accent)
                                        }
                                        CheckpointChange::Deleted => {
                                            widgets::tag(ui, "恢复", t.success)
                                        }
                                    }
                                    ui.text(&file.path).text_sm().w_fill().truncate();
                                });
                            }
                            if files.len() > MAX_ROWS {
                                ui.text(format!("以及另外 {} 个文件", files.len() - MAX_ROWS))
                                    .text_size(11.5)
                                    .muted();
                            }
                        });
                    }
                }
                ui.row().w_fill().justify_end().gap(8).children(|ui| {
                    if ui.button("取消").outline().clicked() {
                        cancel = true;
                    }
                    if has_changes && ui.button("回退").danger().clicked() {
                        confirm = true;
                    }
                });
            });
        });
        if cancel {
            self.cancel_rollback_run();
            ui.close_dialog(key);
        } else if confirm {
            self.confirm_rollback_run();
            ui.close_dialog(key);
        }
    }

    pub(super) fn restart_client_dialog(&mut self, ui: &mut Ui) {
        if !self.pending_restart_client {
            return;
        }
        let key = "restart_client";
        if ui.dialog_dismissed(key) {
            self.pending_restart_client = false;
            return;
        }
        if !ui.is_dialog_open(key) {
            ui.open_dialog(key);
        }
        let running = self.runs.len();
        let description = if running > 0 {
            format!(
                "当前有 {running} 个任务正在运行，重启客户端会中断它们；已保存的对话不受影响。新的客户端窗口会自动打开。"
            )
        } else {
            "重启客户端会关闭当前窗口并自动打开新的客户端进程；已保存的对话不受影响。".to_string()
        };
        let confirmed = ui
            .alert_dialog(key, "重启客户端？")
            .description(description)
            .confirm("重启客户端")
            .danger()
            .confirmed();
        if confirmed {
            self.pending_restart_client = false;
            self.restart_client(ui);
        }
    }

    pub(super) fn restart_daemon_dialog(&mut self, ui: &mut Ui) {
        if !self.pending_restart_daemon {
            return;
        }
        let key = "restart_daemon";
        if ui.dialog_dismissed(key) {
            self.pending_restart_daemon = false;
            return;
        }
        if !ui.is_dialog_open(key) {
            ui.open_dialog(key);
        }
        let running = self.runs.len();
        let description = if running > 0 {
            format!(
                "当前有 {running} 个任务正在运行，重启会立即中断它们，尚未落盘的流式回复与待注入消息不会保留；已保存的对话不受影响。"
            )
        } else {
            "重启会中断正在运行的任务；已保存的对话不受影响。重启后界面会自动连接新的 1z-daemon 进程。"
                .to_string()
        };
        let confirmed = ui
            .alert_dialog(key, "重启后台服务？")
            .description(description)
            .confirm("重启")
            .danger()
            .confirmed();
        if confirmed {
            self.pending_restart_daemon = false;
            self.start_daemon_restart();
        }
    }

    pub(super) fn delete_dialogs(&mut self, ui: &mut Ui) {
        if let Some(skill) = self.pending_delete_skill.clone() {
            let key = ("delete_skill", skill.name.clone());
            if ui.dialog_dismissed(&key) {
                self.pending_delete_skill = None;
            } else {
                if !ui.is_dialog_open(&key) {
                    ui.open_dialog(&key);
                }
                let linked = skill.link_target.is_some();
                let description = match &skill.link_target {
                    Some(target) => format!(
                        "将移除指向 {} 的链接，不会删除源目录与源文件。",
                        display_path(target)
                    ),
                    None => {
                        "将删除该技能的 SKILL.md（或整个技能目录），此操作无法撤销。".to_string()
                    }
                };
                let confirmed = ui
                    .alert_dialog(&key, format!("删除技能「{}」？", skill.name))
                    .description(description)
                    .confirm("删除")
                    .danger()
                    .confirmed();
                if confirmed {
                    self.pending_delete_skill = None;
                    match onez_core::skills::delete_skill(&skill) {
                        Ok(()) => {
                            self.reload_context();
                            self.pending_toast = Some(if linked {
                                "已移除技能链接".into()
                            } else {
                                "技能已删除".into()
                            });
                        }
                        Err(err) => self.pending_toast = Some(err),
                    }
                }
            }
        }
        if let Some((scope, name, title)) = self.pending_delete_memory.clone() {
            let key = ("delete_memory", name.clone());
            if ui.dialog_dismissed(&key) {
                self.pending_delete_memory = None;
            } else {
                if !ui.is_dialog_open(&key) {
                    ui.open_dialog(&key);
                }
                let confirmed = ui
                    .alert_dialog(&key, format!("删除记忆「{title}」？"))
                    .description("将删除主题文件，并同步移除 MEMORY.md 中的索引行。")
                    .confirm("删除")
                    .danger()
                    .confirmed();
                if confirmed {
                    self.pending_delete_memory = None;
                    let dir = onez_core::memory::memory_dir_for(&self.paths, &self.workspace, scope);
                    match onez_core::memory::delete_memory(&dir, &name) {
                        Ok(_) => {
                            if self.selected_memory.as_deref() == Some(name.as_str()) {
                                self.selected_memory = None;
                            }
                            self.reload_context();
                            self.pending_toast = Some("记忆已删除".into());
                        }
                        Err(err) => self.pending_toast = Some(err),
                    }
                }
            }
        }
        if let Some(id) = self.pending_delete_provider.clone() {
            let key = ("delete_provider", id.clone());
            if ui.dialog_dismissed(&key) {
                self.pending_delete_provider = None;
            } else {
                if !ui.is_dialog_open(&key) {
                    ui.open_dialog(&key);
                }
                let confirmed = ui
                    .alert_dialog(&key, format!("删除服务商「{id}」？"))
                    .description("将移除它的地址、API Key 与模型列表；已保存的会话不受影响。")
                    .confirm("删除")
                    .danger()
                    .confirmed();
                if confirmed {
                    self.pending_delete_provider = None;
                    self.config.remove_provider(&id);
                    self.save_config();
                    self.reload_catalog();
                    self.pending_toast = Some("服务商已删除".into());
                }
            }
        }
    }
}
