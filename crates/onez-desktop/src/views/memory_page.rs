//! Project and user memory, plus standing instruction files.

use crate::app::{MemoryPageTab, OnezApp};
use crate::markdown_view::render_markdown;
use crate::theme;
use crate::widgets;
use cpui::{Style, Ui};
use onez_core::memory::{self, MemoryFile, MemoryScope};
use onez_core::paths::display_path;
use std::path::PathBuf;

struct InstructionItem {
    key: &'static str,
    label: String,
    path: PathBuf,
    content: Option<String>,
    hint: &'static str,
}

fn memory_kind_label(kind: Option<&str>) -> Option<String> {
    let kind = kind?.trim();
    if kind.is_empty() {
        return None;
    }
    Some(
        match kind {
            "feedback" => "反馈",
            "project" => "约定",
            "reference" => "参考",
            "user" => "偏好",
            "note" => "笔记",
            other => other,
        }
        .to_string(),
    )
}

fn memory_matches(file: &MemoryFile, query: &str) -> bool {
    if query.is_empty() {
        return true;
    }
    let query = query.to_lowercase();
    file.title.to_lowercase().contains(&query)
        || file.name.to_lowercase().contains(&query)
        || file.description.to_lowercase().contains(&query)
        || file
            .kind
            .as_deref()
            .is_some_and(|kind| kind.to_lowercase().contains(&query))
}

impl OnezApp {
    pub(crate) fn memory_page(&mut self, ui: &mut Ui) {
        let t = ui.theme();
        let user_files = self.context.memory.user_files.clone();
        let project_files = self.context.memory.project_files.clone();
        let user_index = self.context.memory.user_index.clone();
        let project_index = self.context.memory.project_index.clone();
        let user_dir = self.context.memory.user_dir.clone();
        let project_dir = self.context.memory.project_dir.clone();
        let instructions = self.instruction_items();
        let query = self.memory_query.trim().to_string();
        let tab = self.memory_tab;

        let mut reload = false;
        let mut toast: Option<String> = None;
        let mut open_path: Option<PathBuf> = None;
        let mut link_target: Option<String> = None;
        let mut input_user = std::mem::take(&mut self.memory_input_user);
        let mut input_project = std::mem::take(&mut self.memory_input_project);

        let topic_files = match tab {
            MemoryPageTab::User => user_files.clone(),
            MemoryPageTab::Project => project_files.clone(),
            MemoryPageTab::Instructions => Vec::new(),
        };
        let visible_files: Vec<MemoryFile> = topic_files
            .iter()
            .filter(|file| memory_matches(file, &query))
            .cloned()
            .collect();
        if tab != MemoryPageTab::Instructions
            && self
                .selected_memory
                .as_ref()
                .is_none_or(|name| !visible_files.iter().any(|file| file.name == *name))
        {
            self.selected_memory = visible_files.first().map(|file| file.name.clone());
        }
        if tab == MemoryPageTab::Instructions
            && self
                .selected_instruction
                .as_ref()
                .is_none_or(|key| !instructions.iter().any(|item| item.key == key))
        {
            self.selected_instruction = Some("user".into());
        }
        let selected_file = self.selected_memory.clone().and_then(|name| {
            visible_files
                .iter()
                .find(|file| file.name == name)
                .cloned()
        });
        let selected_instruction = self.selected_instruction.clone().and_then(|key| {
            instructions
                .iter()
                .find(|item| item.key == key)
                .map(|item| InstructionItem {
                    key: item.key,
                    label: item.label.clone(),
                    path: item.path.clone(),
                    content: item.content.clone(),
                    hint: item.hint,
                })
        });
        let memory_dir = match tab {
            MemoryPageTab::User => user_dir.clone(),
            MemoryPageTab::Project => project_dir.clone(),
            MemoryPageTab::Instructions => PathBuf::new(),
        };
        let index = match tab {
            MemoryPageTab::User => user_index,
            MemoryPageTab::Project => project_index,
            MemoryPageTab::Instructions => String::new(),
        };
        let add_enabled = match tab {
            MemoryPageTab::User => true,
            MemoryPageTab::Project => self.workspace.is_dir(),
            MemoryPageTab::Instructions => false,
        };

        ui.column().fill().px(24).py(18).gap(12).children(|ui| {
            ui.row().w_fill().justify_between().items_center().children(|ui| {
                widgets::section_title(
                    ui,
                    "记忆",
                    Some("主题记忆按需读取。用户级和项目级 AGENTS.md 会自动注入系统提示词。"),
                );
                ui.row().gap(6).items_center().children(|ui| {
                    if ui
                        .button("刷新")
                        .icon(cpui::IconName::Refresh)
                        .outline()
                        .small()
                        .clicked()
                    {
                        reload = true;
                    }
                    if ui.button("打开目录").outline().small().clicked() {
                        open_path = Some(match tab {
                            MemoryPageTab::User => user_dir.clone(),
                            MemoryPageTab::Project => project_dir.clone(),
                            MemoryPageTab::Instructions => self.paths.home.clone(),
                        });
                    }
                });
            });
            ui.row().w_fill().gap(8).items_center().children(|ui| {
                ui.segmented(&mut self.memory_tab)
                    .small()
                    .aria_label("记忆分类")
                    .children(|group| {
                        group.item(
                            MemoryPageTab::User,
                            format!("用户记忆 {}", user_files.len()),
                        );
                        group.item(
                            MemoryPageTab::Project,
                            format!("项目记忆 {}", project_files.len()),
                        );
                        group.item(MemoryPageTab::Instructions, "指令 2");
                    });
                if tab != MemoryPageTab::Instructions {
                    ui.text_input(&mut self.memory_query)
                        .placeholder("搜索标题、描述或文件名")
                        .aria_label("搜索记忆")
                        .w_fill()
                        .small();
                }
            });
            ui.row().w_fill().fill().gap(12).children(|ui| {
                ui.container(
                    Style::column()
                        .w(320)
                        .h_fill()
                        .bg(t.surface)
                        .border(1, t.border)
                        .rounded(12),
                )
                .children(|ui| {
                    ui.scroll().fill().children(|ui| {
                        if tab == MemoryPageTab::Instructions {
                            ui.container(Style::row().w_fill().px(12).pt(10).pb(4))
                                .children(|ui| {
                                    ui.text("指令文件").text_size(12.0).muted();
                                    ui.spacer();
                                    ui.text("只读，自动注入").text_size(12.0).muted();
                                });
                            for item in &instructions {
                                let selected_row = self
                                    .selected_instruction
                                    .as_deref()
                                    .is_some_and(|key| key == item.key);
                                let resp =
                                    widgets::clickable_row_sized(ui, selected_row, 34.0, |ui| {
                                        ui.text(&item.label)
                                            .text_sm()
                                            .font_medium()
                                            .w_fill()
                                            .truncate();
                                        widgets::tag(
                                            ui,
                                            if item.key == "user" { "用户" } else { "项目" },
                                            t.muted_foreground,
                                        );
                                    });
                                if resp.clicked() {
                                    self.selected_instruction = Some(item.key.to_string());
                                }
                            }
                        } else {
                            let title = match tab {
                                MemoryPageTab::User => "用户记忆".to_string(),
                                MemoryPageTab::Project => {
                                    format!("项目记忆 · {}", self.workspace_name())
                                }
                                MemoryPageTab::Instructions => String::new(),
                            };
                            let workspace_color = self
                                .config
                                .workspace_color(&self.workspace.to_string_lossy());
                            let workspace_name = self.workspace_name();
                            ui.container(Style::row().w_fill().px(12).pt(10).pb(4).gap(5).items_center())
                                .children(|ui| {
                                    if tab == MemoryPageTab::Project {
                                        crate::workspace_badge::badge(
                                            ui,
                                            &workspace_name,
                                            workspace_color,
                                            14.0,
                                        );
                                    }
                                    ui.text(title).text_size(12.0).muted();
                                    ui.spacer();
                                    ui.text(format!("{} 个文件", visible_files.len()))
                                        .text_size(12.0)
                                        .muted();
                                });
                            if visible_files.is_empty() {
                                ui.container(Style::column().w_fill().px(12).py(12))
                                    .children(|ui| {
                                        ui.text(if topic_files.is_empty() {
                                            "还没有内容。"
                                        } else {
                                            "没有匹配的记忆。"
                                        })
                                        .text_sm()
                                        .muted();
                                    });
                            }
                            for file in &visible_files {
                                let selected_row = selected_file
                                    .as_ref()
                                    .is_some_and(|current| current.name == file.name);
                                let resp =
                                    widgets::clickable_row_sized(ui, selected_row, 34.0, |ui| {
                                        ui.text(&file.title)
                                            .text_sm()
                                            .font_medium()
                                            .w_fill()
                                            .truncate();
                                        if let Some(kind) = memory_kind_label(file.kind.as_deref())
                                        {
                                            widgets::tag(ui, &kind, t.muted_foreground);
                                        }
                                    });
                                if resp.clicked() {
                                    self.selected_memory = Some(file.name.clone());
                                    self.memory_index_open = false;
                                }
                            }
                        }
                    });
                });
                ui.container(
                    Style::column()
                        .w_fill()
                        .h_fill()
                        .bg(t.surface)
                        .border(1, t.border)
                        .rounded(12),
                )
                .children(|ui| {
                    ui.scroll().fill().px(16).py(14).children(|ui| {
                        if tab == MemoryPageTab::Instructions {
                            if let Some(item) = selected_instruction.as_ref() {
                                ui.column().w_fill().gap(10).children(|ui| {
                                    ui.row().gap(8).items_center().children(|ui| {
                                        ui.text(&item.label).font_semibold().text_size(18.0);
                                        widgets::tag(
                                            ui,
                                            if item.key == "user" { "用户" } else { "项目" },
                                            t.muted_foreground,
                                        );
                                    });
                                    ui.text(item.hint).text_sm().muted();
                                    if let Some(content) = item.content.as_deref() {
                                        ui.container(
                                            Style::column()
                                                .w_fill()
                                                .bg(theme::code_bg(&t))
                                                .rounded(8)
                                                .px(12)
                                                .py(10),
                                        )
                                        .children(|ui| {
                                            if let Some(target) = render_markdown(ui, content) {
                                                link_target.get_or_insert(target);
                                            }
                                        });
                                    } else {
                                        ui.text("尚未创建。创建后会自动注入系统提示词。")
                                            .text_sm()
                                            .muted();
                                    }
                                    ui.text(display_path(&item.path))
                                        .text_size(11.5)
                                        .muted()
                                        .mono();
                                    if item.content.is_some()
                                        && ui.button("打开文件").outline().small().clicked()
                                    {
                                        open_path = Some(item.path.clone());
                                    }
                                });
                            }
                        } else if self.memory_index_open {
                            ui.column().w_fill().gap(10).children(|ui| {
                                ui.text("MEMORY.md 索引").font_semibold().text_size(18.0);
                                ui.text("系统提示词只注入这份索引，主题正文按需读取。")
                                    .text_sm()
                                    .muted();
                                ui.container(
                                    Style::column()
                                        .w_fill()
                                        .bg(theme::code_bg(&t))
                                        .rounded(8)
                                        .px(12)
                                        .py(10),
                                )
                                .children(|ui| {
                                    if index.trim().is_empty() {
                                        ui.text("索引还是空的。").text_sm().muted();
                                    } else if let Some(target) =
                                        render_markdown(ui, index.trim())
                                    {
                                        link_target.get_or_insert(target);
                                    }
                                });
                            });
                        } else if let Some(file) = selected_file.as_ref() {
                            ui.column().w_fill().gap(10).children(|ui| {
                                ui.row().w_fill().gap(8).items_center().children(|ui| {
                                    ui.text(&file.title).font_semibold().text_size(18.0);
                                    if let Some(kind) = memory_kind_label(file.kind.as_deref()) {
                                        widgets::tag(ui, &kind, t.muted_foreground);
                                    }
                                });
                                if !file.description.is_empty() {
                                    ui.text(&file.description).text_sm().muted();
                                }
                                ui.container(
                                    Style::column()
                                        .w_fill()
                                        .bg(theme::code_bg(&t))
                                        .rounded(8)
                                        .px(12)
                                        .py(10),
                                )
                                .children(|ui| {
                                    if file.body.trim().is_empty() {
                                        ui.text("这个主题还没有正文。").text_sm().muted();
                                    } else if let Some(target) = render_markdown(ui, &file.body) {
                                        link_target.get_or_insert(target);
                                    }
                                });
                                ui.text(display_path(&file.path))
                                    .text_size(11.5)
                                    .muted()
                                    .mono();
                                ui.row().gap(8).children(|ui| {
                                    if ui.button("打开文件").outline().small().clicked() {
                                        open_path = Some(file.path.clone());
                                    }
                                    if ui.button("删除").outline().small().clicked() {
                                        self.pending_delete_memory = Some((
                                            match tab {
                                                MemoryPageTab::User => MemoryScope::User,
                                                MemoryPageTab::Project | MemoryPageTab::Instructions => {
                                                    MemoryScope::Project
                                                }
                                            },
                                            file.name.clone(),
                                            file.title.clone(),
                                        ));
                                    }
                                });
                            });
                        } else {
                            ui.text("选择一条记忆查看详情。").text_sm().muted();
                        }
                    });
                });
            });
            if tab != MemoryPageTab::Instructions {
                ui.row().w_fill().gap(6).items_center().children(|ui| {
                    let input = if tab == MemoryPageTab::User {
                        &mut input_user
                    } else {
                        &mut input_project
                    };
                    let placeholder = if tab == MemoryPageTab::User {
                        "记下一条跨项目生效的偏好…"
                    } else {
                        "记下一条当前项目的约定…"
                    };
                    let resp = ui
                        .text_input(input)
                        .placeholder(placeholder)
                        .disabled(!add_enabled)
                        .w_fill()
                        .small()
                        .response();
                    let mut add = resp.submitted();
                    if ui
                        .button("添加")
                        .icon(cpui::IconName::Plus)
                        .outline()
                        .small()
                        .disabled(!add_enabled || input.trim().is_empty())
                        .clicked()
                    {
                        add = true;
                    }
                    if add {
                        match memory::add_quick_note(&memory_dir, input) {
                            Ok(name) => {
                                input.clear();
                                self.selected_memory = Some(name);
                                reload = true;
                            }
                            Err(err) => toast = Some(err),
                        }
                    }
                });
                ui.row().w_fill().items_center().children(|ui| {
                    if ui
                        .button(if self.memory_index_open {
                            "返回主题详情"
                        } else {
                            "查看 MEMORY.md 索引"
                        })
                        .ghost()
                        .small()
                        .clicked()
                    {
                        self.memory_index_open = !self.memory_index_open;
                    }
                    ui.spacer();
                    ui.text("索引与文件不一致时，可用 memory_list 核对。")
                        .text_size(11.5)
                        .muted();
                });
            } else {
                ui.text("指令文件只读。用户级是 ~/.agents/AGENTS.md，项目级是工作区根目录的 AGENTS.md。")
                    .text_size(11.5)
                    .muted();
            }
        });

        self.memory_input_user = input_user;
        self.memory_input_project = input_project;

        if reload {
            self.reload_context();
        }
        if let Some(path) = open_path {
            if let Err(err) =
                crate::inspector::open_path_with_editor(&self.config.editor_command, &path)
            {
                toast = Some(format!("无法打开：{err}"));
            }
        }
        if let Some(target) = link_target {
            self.open_markdown_link(&target);
        }
        if let Some(message) = toast {
            self.pending_toast = Some(message);
        }
    }

    fn instruction_items(&self) -> Vec<InstructionItem> {
        let user_path = self.paths.user_context_file();
        let user_content = self
            .context
            .context_files
            .iter()
            .find(|file| file.path == user_path)
            .map(|file| file.content.clone());
        let project_file = self
            .context
            .context_files
            .iter()
            .find(|file| file.path != user_path);
        let (project_path, project_label, project_content) = match project_file {
            Some(file) => {
                let name = file
                    .path
                    .file_name()
                    .map(|name| name.to_string_lossy().into_owned())
                    .unwrap_or_else(|| "AGENTS.md".into());
                (
                    file.path.clone(),
                    format!("项目 {name}"),
                    Some(file.content.clone()),
                )
            }
            None => (
                self.workspace.join("AGENTS.md"),
                "项目 AGENTS.md".into(),
                None,
            ),
        };
        vec![
            InstructionItem {
                key: "user",
                label: "用户 AGENTS.md".into(),
                path: user_path,
                content: user_content,
                hint: "所有项目共用。内容会进入系统提示词，适合放跨项目的长期偏好。",
            },
            InstructionItem {
                key: "project",
                label: project_label,
                path: project_path,
                content: project_content,
                hint: "只作用于当前工作区。内容会进入系统提示词。",
            },
        ]
    }
}
