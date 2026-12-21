//! Project and user memory cards and editing controls.

use crate::app::OnezApp;
use crate::theme;
use crate::widgets;
use cpui::{IconName, Style, Theme, Ui};
use onez_core::memory::{self, MemoryFile};
use onez_core::paths::display_path;
use onez_core::util;

#[derive(Default)]
struct MemoryCardOutcome {
    add: bool,
    remove: Option<String>,
}

impl OnezApp {
    pub(crate) fn memory_page(&mut self, ui: &mut Ui) {
        let t = ui.theme();
        let context = self.context.clone();
        let user_files = context.memory.user_files.clone();
        let project_files = context.memory.project_files.clone();
        let user_index = context.memory.user_index.clone();
        let project_index = context.memory.project_index.clone();
        let context_files = context.context_files.clone();
        let user_dir = context.memory.user_dir.clone();
        let project_dir = context.memory.project_dir.clone();
        let workspace = self.workspace.clone();

        let mut reload = false;
        let mut toast: Option<String> = None;
        let mut user_outcome = MemoryCardOutcome::default();
        let mut project_outcome = MemoryCardOutcome::default();
        let mut input_user = std::mem::take(&mut self.memory_input_user);
        let mut input_project = std::mem::take(&mut self.memory_input_project);

        ui.scroll().fill().children(|ui| {
            ui.row().w_fill().justify_center().px(24).py(22).children(|ui| {
                ui.column().w_fill().max_w(880).gap(16).children(|ui| {
                    ui.row().w_fill().justify_between().items_center().children(|ui| {
                        widgets::section_title(
                            ui,
                            "记忆",
                            Some("CodeBuddy 风格记忆：每级记忆是一个目录，含 MEMORY.md 索引与带 frontmatter 的主题文件。系统提示词只注入索引（有长度上限），智能体通过 memory_read / memory_write / memory_delete / memory_list 按需读写与维护。"),
                        );
                        if ui
                            .button("刷新")
                            .icon(IconName::Refresh)
                            .outline()
                            .small()
                            .clicked()
                        {
                            reload = true;
                        }
                    });

                    user_outcome = memory_card(
                        ui,
                        &t,
                        "用户记忆",
                        &display_path(&user_dir),
                        &user_files,
                        &user_index,
                        &mut input_user,
                        "添加一条跨项目生效的偏好（生成主题文件并写入索引）",
                        true,
                    );
                    project_outcome = memory_card(
                        ui,
                        &t,
                        &format!("项目记忆 · {}", self.workspace_name()),
                        &display_path(&project_dir),
                        &project_files,
                        &project_index,
                        &mut input_project,
                        "添加一条关于当前项目的约定（生成主题文件并写入索引）",
                        workspace.is_dir(),
                    );

                    // Standing instruction files.
                    ui.column().w_fill().gap(8).children(|ui| {
                        ui.row().gap(8).items_center().children(|ui| {
                            ui.icon(IconName::FileText).size(15).text_color(t.accent);
                            ui.text("项目指令文件").font_semibold().text_size(14.0);
                            ui.text("只读，自动注入系统提示词")
                                .text_size(11.5)
                                .muted();
                        });
                        if context_files.is_empty() {
                            ui.container(
                                Style::column()
                                    .w_fill()
                                    .bg(t.surface)
                                    .border(1, t.border)
                                    .rounded(12)
                                    .px(14)
                                    .py(14),
                            )
                            .children(|ui| {
                                ui.text("未发现 AGENTS.md / CLAUDE.md。在工作区根目录创建它们可为智能体提供长期指令；~/.1z/AGENTS.md 可作为用户级指令。")
                                    .text_sm()
                                    .muted()
                                    .line_height(21.0);
                            });
                        }
                        for file in &context_files {
                            ui.container(
                                Style::column()
                                    .w_fill()
                                    .gap(6)
                                    .bg(t.surface)
                                    .border(1, t.border)
                                    .rounded(12)
                                    .px(14)
                                    .py(12),
                            )
                            .children(|ui| {
                                ui.row().w_fill().items_center().gap(8).children(|ui| {
                                    ui.text(&file.title).font_medium().text_sm();
                                    ui.spacer();
                                    ui.text(display_path(&file.path))
                                        .text_size(11.5)
                                        .muted()
                                        .mono()
                                        .truncate();
                                });
                                ui.container(
                                    Style::column()
                                        .w_fill()
                                        .bg(theme::code_bg(&t))
                                        .rounded(8)
                                        .px(10)
                                        .py(8),
                                )
                                .children(|ui| {
                                    ui.text(util::truncate_chars(&file.content, 600))
                                        .text_sm()
                                        .muted()
                                        .mono()
                                        .line_clamp(6);
                                });
                            });
                        }
                    });
                });
            });
        });

        self.memory_input_user = input_user;
        self.memory_input_project = input_project;

        if user_outcome.add {
            match memory::add_quick_note(&user_dir, &self.memory_input_user) {
                Ok(_) => {
                    self.memory_input_user.clear();
                    reload = true;
                }
                Err(err) => toast = Some(err),
            }
        }
        if let Some(name) = user_outcome.remove {
            if let Err(err) = memory::delete_memory(&user_dir, &name) {
                toast = Some(err);
            } else {
                reload = true;
            }
        }
        if project_outcome.add {
            match memory::add_quick_note(&project_dir, &self.memory_input_project) {
                Ok(_) => {
                    self.memory_input_project.clear();
                    reload = true;
                }
                Err(err) => toast = Some(err),
            }
        }
        if let Some(name) = project_outcome.remove {
            if let Err(err) = memory::delete_memory(&project_dir, &name) {
                toast = Some(err);
            } else {
                reload = true;
            }
        }
        if reload {
            self.reload_context();
        }
        if let Some(message) = toast {
            self.pending_toast = Some(message);
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn memory_card(
    ui: &mut Ui,
    t: &Theme,
    title: &str,
    path_text: &str,
    files: &[MemoryFile],
    index: &str,
    input: &mut String,
    placeholder: &str,
    enabled: bool,
) -> MemoryCardOutcome {
    let mut outcome = MemoryCardOutcome::default();
    ui.container(
        Style::column()
            .w_fill()
            .bg(t.surface)
            .border(1, t.border)
            .rounded(12)
            .px(14)
            .py(12)
            .gap(10),
    )
    .children(|ui| {
        ui.row().w_fill().items_center().gap(8).children(|ui| {
            ui.icon(IconName::Lightbulb).size(15).text_color(t.accent);
            ui.text(title).font_semibold().text_size(14.0);
            ui.text(format_args!("{} 个文件", files.len()))
                .text_size(11.5)
                .muted();
            ui.spacer();
            ui.text(path_text).text_size(11.5).muted().mono().truncate();
        });
        if files.is_empty() && index.trim().is_empty() {
            ui.text("还没有内容。").text_sm().muted();
        } else {
            if !index.trim().is_empty() {
                ui.container(
                    Style::column()
                        .w_fill()
                        .bg(theme::code_bg(t))
                        .rounded(8)
                        .px(10)
                        .py(8),
                )
                .children(|ui| {
                    ui.text(util::truncate_chars(index.trim(), 600))
                        .mono()
                        .text_size(11.5)
                        .muted()
                        .line_height(18.0)
                        .line_clamp(8)
                        .w_fill();
                });
            }
            if !files.is_empty() {
                ui.column().w_fill().gap(4).children(|ui| {
                    for file in files {
                        ui.row().w_fill().items_start().gap(8).children(|ui| {
                            ui.container(Style::row().min_w(14).pt(2)).children(|ui| {
                                ui.text("•").text_sm().muted();
                            });
                            ui.column().w_fill().gap(2).children(|ui| {
                                ui.row().gap(6).items_center().children(|ui| {
                                    ui.text(&file.title).text_sm().font_medium().selectable();
                                    if let Some(kind) = &file.kind {
                                        widgets::tag(ui, kind, t.muted_foreground);
                                    }
                                    ui.text(&file.name)
                                        .text_size(11.0)
                                        .muted()
                                        .mono()
                                        .truncate();
                                });
                                if !file.description.is_empty() {
                                    ui.text(&file.description)
                                        .text_size(11.5)
                                        .muted()
                                        .line_clamp(2);
                                }
                            });
                            if widgets::icon_button(ui, IconName::Trash, "删除这个记忆文件")
                            {
                                outcome.remove = Some(file.name.clone());
                            }
                        });
                    }
                });
            }
        }
        ui.row().w_fill().gap(6).items_center().children(|ui| {
            let resp = ui
                .text_input(input)
                .placeholder(placeholder)
                .disabled(!enabled)
                .w_fill()
                .small()
                .response();
            if resp.submitted() {
                outcome.add = true;
            }
            if ui
                .button("添加")
                .icon(IconName::Plus)
                .outline()
                .small()
                .disabled(!enabled || input.trim().is_empty())
                .clicked()
            {
                outcome.add = true;
            }
        });
    });
    outcome
}
