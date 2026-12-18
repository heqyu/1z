//! Full-page views (Skills, Memory, Settings) and modal dialogs.

use cpui::{IconName, Style, Theme, Ui};
use onez_core::config::{
    format_thinking_levels, provider_ids, thinking_level_label, PresetLevel, ProviderModelForm,
    API_STYLES,
};
use onez_core::memory::{self, MemoryFile};
use onez_core::paths::display_path;
use onez_core::skills::{Skill, SkillScope};
use onez_core::util;
use onez_core::ThinkingLevel;

use crate::app::{scope_label, ProviderFormEdit, OnezApp, SettingsSection, SkillForm};
use crate::theme;
use crate::widgets;

fn skill_template() -> String {
    "## 何时使用\n描述触发这个技能的场景。\n\n## 步骤\n1. 先阅读相关文件，确认上下文与约束。\n2. 按需执行步骤，并在完成后验证结果。\n\n## 输出\n说明完成时需要向用户汇报的内容。".to_string()
}

#[derive(Default)]
struct MemoryCardOutcome {
    add: bool,
    remove: Option<String>,
}

impl OnezApp {
    // ---- Skills page --------------------------------------------------------------------

    pub(crate) fn open_skill_editor(&mut self, editing: Option<Skill>, scope: SkillScope) {
        self.skill_form = Some(match editing {
            Some(skill) => SkillForm {
                scope: skill.scope,
                name: skill.name.clone(),
                description: skill.description.clone(),
                instructions: skill.content.clone(),
                error: None,
                editing: Some(skill),
            },
            None => SkillForm {
                scope,
                name: String::new(),
                description: String::new(),
                instructions: skill_template(),
                error: None,
                editing: None,
            },
        });
    }

    pub(crate) fn skills_page(&mut self, ui: &mut Ui) {
        let t = ui.theme();
        let mut refresh = false;
        let mut link_scope: Option<SkillScope> = None;
        let mut edit_skill: Option<Skill> = None;
        let mut delete_skill: Option<Skill> = None;
        let workspace = self.workspace.clone();
        let workspace_name = self.workspace_name();
        let user_dir = self.paths.user_skills_dir();
        let skills = self.context.skills.skills.clone();
        let diagnostics = self.context.skills.diagnostics.clone();

        ui.scroll().fill().children(|ui| {
            ui.row().w_fill().justify_center().px(24).py(22).children(|ui| {
                ui.column().w_fill().max_w(880).gap(16).children(|ui| {
                    ui.row().w_fill().justify_between().items_center().children(|ui| {
                        widgets::section_title(
                            ui,
                            "技能",
                            Some("SKILL.md 定义的可复用工作流：项目级与用户级都会加载，输入 / 即可调用。"),
                        );
                        ui.row().gap(6).items_center().children(|ui| {
                            if ui
                                .button("刷新")
                                .icon(IconName::Refresh)
                                .outline()
                                .small()
                                .clicked()
                            {
                                refresh = true;
                            }
                            if ui
                                .button("添加技能")
                                .icon(IconName::FolderPlus)
                                .primary()
                                .small()
                                .tooltip("选择已有技能文件夹，链接到用户技能（所有项目可用）")
                                .clicked()
                            {
                                link_scope = Some(SkillScope::User);
                            }
                        });
                    });
                    for message in &diagnostics {
                        ui.text(message).text_sm().text_color(t.warning);
                    }
                    let groups = [
                        (
                            SkillScope::Project,
                            format!("项目技能 · {workspace_name}"),
                            format!("{} 下的 .agents/skills", display_path(&workspace)),
                        ),
                        (
                            SkillScope::User,
                            "用户技能".to_string(),
                            format!("{}（所有项目可用）", display_path(&user_dir)),
                        ),
                    ];
                    for (scope, title, hint_text) in groups {
                        let list: Vec<&Skill> =
                            skills.iter().filter(|skill| skill.scope == scope).collect();
                        ui.column().w_fill().gap(8).children(|ui| {
                            ui.row().w_fill().items_center().gap(8).children(|ui| {
                                ui.text(&title).text_sm().font_semibold();
                                widgets::tag(
                                    ui,
                                    scope_label(scope),
                                    if scope == SkillScope::Project {
                                        t.accent
                                    } else {
                                        t.muted_foreground
                                    },
                                );
                                ui.text(&hint_text)
                                    .text_size(11.5)
                                    .muted()
                                    .w_fill()
                                    .truncate();
                                let link_label = if scope == SkillScope::Project {
                                    "链接项目技能"
                                } else {
                                    "链接用户技能"
                                };
                                let link_tip = if scope == SkillScope::Project {
                                    "选择已有技能文件夹，链接到当前项目"
                                } else {
                                    "选择已有技能文件夹，链接到用户技能（所有项目可用）"
                                };
                                if ui
                                    .button(link_label)
                                    .icon(IconName::FolderPlus)
                                    .ghost()
                                    .small()
                                    .tooltip(link_tip)
                                    .clicked()
                                {
                                    link_scope = Some(scope);
                                }
                            });
                            if list.is_empty() {
                                ui.container(
                                    Style::column()
                                        .w_fill()
                                        .items_center()
                                        .py(22)
                                        .gap(8)
                                        .bg(t.surface)
                                        .border(1, t.border)
                                        .rounded(12),
                                )
                                .children(|ui| {
                                    ui.icon(IconName::Sparkle)
                                        .size(22)
                                        .text_color(t.muted_foreground);
                                    ui.text("还没有技能").text_sm().muted();
                                    ui.text("选择已有技能文件夹建立链接，源目录修改会自动同步")
                                        .text_size(11.5)
                                        .muted();
                                    let label = if scope == SkillScope::Project {
                                        "链接项目技能文件夹"
                                    } else {
                                        "链接用户技能文件夹"
                                    };
                                    if ui
                                        .button(label)
                                        .icon(IconName::FolderPlus)
                                        .outline()
                                        .small()
                                        .clicked()
                                    {
                                        link_scope = Some(scope);
                                    }
                                });
                            }
                            for skill in list {
                                ui.container(
                                    Style::column()
                                        .w_fill()
                                        .bg(t.surface)
                                        .border(1, t.border)
                                        .rounded(12)
                                        .px(14)
                                        .py(12),
                                )
                                .children(|ui| {
                                    ui.row().w_fill().gap(10).items_start().children(|ui| {
                                        ui.container(
                                            Style::row()
                                                .size(34, 34)
                                                .rounded(9)
                                                .bg(theme::soft(&t, t.accent))
                                                .center(),
                                        )
                                        .children(|ui| {
                                            ui.icon(IconName::Sparkle)
                                                .size(17)
                                                .text_color(t.accent);
                                        });
                                        ui.column().w_fill().gap(3).children(|ui| {
                                            ui.row()
                                                .w_fill()
                                                .gap(6)
                                                .items_center()
                                                .children(|ui| {
                                                    ui.text(&skill.name)
                                                        .font_semibold()
                                                        .text_size(14.5)
                                                        .truncate();
                                                    if !skill.model_visible() {
                                                        widgets::tag(
                                                            ui,
                                                            "仅手动调用",
                                                            t.warning,
                                                        );
                                                    }
                                                    if skill.link_target.is_some() {
                                                        widgets::tag(ui, "已链接", t.accent);
                                                    }
                                                    ui.spacer();
                                                    if widgets::icon_button(
                                                        ui,
                                                        IconName::Edit,
                                                        "编辑技能",
                                                    ) {
                                                        edit_skill = Some(skill.clone());
                                                    }
                                                    if widgets::icon_button(
                                                        ui,
                                                        IconName::Trash,
                                                        "删除技能",
                                                    ) {
                                                        delete_skill = Some(skill.clone());
                                                    }
                                                });
                                            if !skill.description.is_empty() {
                                                ui.text(&skill.description)
                                                    .text_sm()
                                                    .muted()
                                                    .line_clamp(2);
                                            }
                                            let path_text = match &skill.link_target {
                                                Some(target) => format!(
                                                    "{} → {}",
                                                    display_path(&skill.file_path),
                                                    display_path(target)
                                                ),
                                                None => display_path(&skill.file_path),
                                            };
                                            ui.text(path_text)
                                                .text_size(11.0)
                                                .muted()
                                                .mono()
                                                .truncate();
                                        });
                                    });
                                });
                            }
                        });
                    }
                    ui.text("提示：技能目录下的 SKILL.md 可以附带参考文件；「添加技能 / 链接…」会选择已有技能文件夹并以目录链接方式挂入 skills 目录，源目录修改会自动同步，删除技能只移除链接；在 frontmatter 中设置 disable-model-invocation: true 可让技能仅通过 /名称 手动调用。")
                        .text_size(11.5)
                        .muted()
                        .line_height(17.0);
                });
            });
        });

        if refresh {
            self.reload_context();
            self.pending_toast = Some("技能已刷新".into());
        }
        if let Some(scope) = link_scope {
            self.pick_skill_link(ui, scope);
        }
        if let Some(skill) = edit_skill {
            let scope = skill.scope;
            self.open_skill_editor(Some(skill), scope);
        }
        if let Some(skill) = delete_skill {
            self.pending_delete_skill = Some(skill);
        }
    }

    // ---- Memory page --------------------------------------------------------------------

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

    // ---- Settings page ------------------------------------------------------------------

    pub(crate) fn settings_page(&mut self, ui: &mut Ui) {
        let t = ui.theme();
        let query = self.settings_query.clone();
        let matched: Vec<SettingsSection> = SettingsSection::ALL
            .iter()
            .copied()
            .filter(|candidate| candidate.matches(&query))
            .collect();
        let shown = if matched.contains(&self.settings_section) {
            self.settings_section
        } else {
            matched.first().copied().unwrap_or(self.settings_section)
        };
        let searching = !query.trim().is_empty();
        let default_name = util::os_user_name();
        let shortcut_defaults = onez_core::config::ShortcutConfig::default();

        let mut settings_section = self.settings_section;
        ui.row().fill().children(|ui| {
            // Left pane: category navigation with a search box.
            ui.container(
                Style::column()
                    .w(216)
                    .h_fill()
                    .bg(theme::sidebar_bg(&t))
                    .px(10)
                    .py(14)
                    .gap(2),
            )
            .children(|ui| {
                ui.container(
                    Style::row()
                        .w_fill()
                        .items_center()
                        .bg(t.muted)
                        .rounded(8)
                        .px(6)
                        .py(1),
                )
                .children(|ui| {
                    ui.text_input(&mut self.settings_query)
                        .small()
                        .unframed()
                        .placeholder("搜索设置")
                        .aria_label("搜索设置")
                        .icon(IconName::Search)
                        .w_fill();
                });
                ui.scroll().w_fill().fill().pt(10).gap(1).children(|ui| {
                    if matched.is_empty() {
                        ui.container(Style::default().w_fill().px(8).py(8))
                            .children(|ui| {
                                ui.text("没有匹配的设置").text_sm().muted();
                            });
                    }
                    for candidate in &matched {
                        ui.sidebar_item(&mut settings_section, *candidate, candidate.title())
                            .icon(candidate.icon());
                    }
                });
            });
            ui.container(Style::default().w(1).h_fill().bg(t.border))
                .children(|_| {});
            self.settings_section = settings_section;

            // Right pane: the selected section, or every match while searching.
            // Left-aligned: a centered column shifts as the window width changes, which looks
            // awkward when the window is resized.
            ui.scroll().fill().children(|ui| {
                ui.row().w_fill().justify_start().children(|ui| {
                    ui.column()
                        .w_fill()
                        .max_w(860)
                        .gap(16)
                        .px(28)
                        .py(20)
                        .children(|ui| {
                            ui.row()
                                .w_fill()
                                .items_center()
                                .justify_between()
                                .children(|ui| {
                                    ui.row().gap(6).items_center().children(|ui| {
                                        ui.text("设置").text_sm().muted();
                                        ui.icon(IconName::ChevronRight)
                                            .size(12)
                                            .text_color(t.muted_foreground);
                                        let crumb = if matched.is_empty() {
                                            "搜索"
                                        } else {
                                            shown.title()
                                        };
                                        ui.text(crumb).text_sm().font_semibold();
                                    });
                                    if ui
                                        .button("打开设置文件")
                                        .icon(IconName::Edit)
                                        .outline()
                                        .small()
                                        .tooltip("用配置的编辑器程序打开 config.json")
                                        .clicked()
                                    {
                                        self.open_settings_file();
                                    }
                                });
                            if !searching {
                                self.settings_section_body(
                                    ui,
                                    shown,
                                    &default_name,
                                    &shortcut_defaults,
                                );
                            } else if matched.is_empty() {
                                ui.container(
                                    Style::column()
                                        .w_fill()
                                        .items_center()
                                        .py(28)
                                        .gap(6)
                                        .bg(t.surface)
                                        .border(1, t.border)
                                        .rounded(12),
                                )
                                .children(|ui| {
                                    ui.text("没有匹配的设置项").text_sm().muted();
                                    ui.text("换个关键词（如「模型」「字体」「快捷键」）试试")
                                        .text_size(11.5)
                                        .muted();
                                });
                            } else {
                                for candidate in &matched {
                                    self.settings_section_body(
                                        ui,
                                        *candidate,
                                        &default_name,
                                        &shortcut_defaults,
                                    );
                                }
                            }
                        });
                });
            });
        });
    }

    fn settings_section_body(
        &mut self,
        ui: &mut Ui,
        section: SettingsSection,
        default_name: &str,
        shortcut_defaults: &onez_core::config::ShortcutConfig,
    ) {
        match section {
            SettingsSection::General => self.settings_general(ui, default_name),
            SettingsSection::Appearance => self.settings_appearance(ui),
            SettingsSection::Model => self.settings_model(ui),
            SettingsSection::Providers => self.settings_providers(ui),
            SettingsSection::Mcp => self.settings_mcp(ui),
            SettingsSection::Shortcuts => self.settings_shortcuts(ui, shortcut_defaults),
            SettingsSection::Daemon => self.settings_daemon(ui),
            SettingsSection::Data => self.settings_data(ui),
            SettingsSection::About => self.settings_about(ui),
        }
    }

    fn open_settings_file(&mut self) {
        if let Err(err) = self.config.save(&self.paths) {
            self.pending_toast = Some(format!("无法保存配置：{err}"));
            return;
        }
        let path = self.paths.home.join("config.json");
        if let Err(err) = crate::inspector::open_file_with_editor(&self.config.diff_command, &path)
        {
            self.pending_toast = Some(format!("无法打开设置文件：{err}"));
        }
    }

    fn settings_general(&mut self, ui: &mut Ui, default_name: &str) {
        let t = ui.theme();
        settings_card(ui, &t, "通用", |ui| {
            let mut reset_name = false;
            setting_row_with_reset(
                ui,
                &t,
                "显示名称",
                "显示在欢迎语和侧栏中",
                self.config.user_name != default_name,
                |ui| {
                    let resp = ui
                    .text_input(&mut self.config.user_name)
                    .aria_label("显示名称")
                    .w(240)
                    .response();
                    if resp.changed() || resp.lost_focus() {
                        self.save_config();
                    }
                },
                || reset_name = true,
            );
            if reset_name {
                self.config.user_name = default_name.to_string();
                self.save_config();
            }
            widgets::hairline(ui);
            let mut reset_diff = false;
            setting_row_with_reset(
                ui,
                &t,
                "Diff 打开程序",
                "用于打开 Diff 与配置文件；支持 {old} / {new} / {diff} / {file} 占位符（也可直接写 old.txt / new.txt）；留空用系统默认程序",
                !self.config.diff_command.is_empty(),
                |ui| {
                    let resp = ui
                        .text_input(&mut self.config.diff_command)
                        .aria_label("Diff 打开程序")
                        .placeholder(r"E:\aigc\Winc\target\release\winc.exe -d {old} {new}")
                        .w(300)
                        .response();
                    if resp.changed() || resp.lost_focus() {
                        self.save_config();
                    }
                },
                || reset_diff = true,
            );
            if reset_diff {
                self.config.diff_command.clear();
                self.save_config();
            }
            widgets::hairline(ui);
            setting_row(
                ui,
                &t,
                "展示过程",
                "运行中自动展开思考与工具调用（等同点击状态条展开的效果），完成后自动折叠",
                |ui| {
                    let mut enabled = self.config.show_process;
                    if ui
                        .switch(&mut enabled, "")
                        .aria_label("展示过程")
                        .changed()
                    {
                        self.config.show_process = enabled;
                        self.save_config();
                    }
                },
            );
        });
    }

    fn settings_appearance(&mut self, ui: &mut Ui) {
        let t = ui.theme();
        settings_card(ui, &t, "外观与字体", |ui| {
            setting_row(ui, &t, "外观", "跟随系统或在深浅色之间切换", |ui| {
                let mut index = match self.config.appearance {
                    onez_core::AppearancePref::System => 0usize,
                    onez_core::AppearancePref::Light => 1,
                    onez_core::AppearancePref::Dark => 2,
                };
                let options = [(0usize, "跟随系统"), (1, "浅色"), (2, "深色")];
                if ui.select(&mut index, &options).w(160).changed() {
                    let pref = match index {
                        1 => onez_core::AppearancePref::Light,
                        2 => onez_core::AppearancePref::Dark,
                        _ => onez_core::AppearancePref::System,
                    };
                    self.set_appearance_pref(ui, pref);
                }
            });
            widgets::hairline(ui);
            let mut reset_ui_font = false;
            setting_row_with_reset(
                ui,
                &t,
                "界面字体",
                "字体名称或字体文件路径（.ttf/.otf/.ttc）；留空使用系统默认字体，重启后生效",
                !self.config.ui_font.trim().is_empty(),
                |ui| {
                    let resp = ui
                        .text_input(&mut self.config.ui_font)
                        .aria_label("界面字体")
                        .placeholder("系统默认")
                        .w(240)
                        .response();
                    if resp.changed() || resp.lost_focus() {
                        self.save_config();
                    }
                },
                || reset_ui_font = true,
            );
            if reset_ui_font {
                self.config.ui_font.clear();
                self.save_config();
            }
            widgets::hairline(ui);
            let mut reset_chat_font = false;
            setting_row_with_reset(
                ui,
                &t,
                "对话字体",
                "用于用户消息与 Markdown 回复；留空使用 Markdown 默认预览字体（Noto Sans SC 等），重启后生效",
                !self.config.chat_font.trim().is_empty(),
                |ui| {
                    let resp = ui
                        .text_input(&mut self.config.chat_font)
                        .aria_label("对话字体")
                        .placeholder("Noto Sans SC（Markdown 默认）")
                        .w(240)
                        .response();
                    if resp.changed() || resp.lost_focus() {
                        self.save_config();
                    }
                },
                || reset_chat_font = true,
            );
            if reset_chat_font {
                self.config.chat_font.clear();
                self.save_config();
            }
        });
    }

    fn settings_model(&mut self, ui: &mut Ui) {
        let t = ui.theme();
        let catalog = self.catalog.clone();
        let diags = self.catalog_diags.clone();
        settings_card(ui, &t, "当前模型", |ui| {
            let current = self.selected_model_key().unwrap_or_default();
            let options: Vec<(String, String)> = catalog
                .iter()
                .map(|model| {
                    let label = if model.ready {
                        format!("{} · {}", model.provider, model.id)
                    } else {
                        format!("{} · {}（未配置凭证）", model.provider, model.id)
                    };
                    (model.key(), label)
                })
                .collect();
            if options.is_empty() {
                ui.text("还没有可用模型。请在「模型服务商」中添加服务商并填写 API Key。")
                    .text_sm()
                    .muted();
            } else {
                let mut selected = current;
                if ui.combobox(&mut selected, &options).w_fill().changed() {
                    self.select_model(&selected);
                }
            }
            for diag in &diags {
                ui.text(diag).text_size(11.5).muted();
            }
            // Thinking strength and context length follow this model's configuration.
            if let Some(info) = self.selected_model_info() {
                setting_row(
                    ui,
                    &t,
                    "思考强度",
                    "仅提供该模型配置中声明的思考档位",
                    |ui| {
                        if !info.supports_thinking() {
                            ui.text("该模型不支持思考").text_sm().muted();
                        } else {
                            let levels = info.thinking_levels.clone();
                            let mut chosen = self.thinking_level_for(&info);
                            let options: Vec<(ThinkingLevel, String)> = levels
                                .iter()
                                .map(|level| (*level, thinking_level_label(*level)))
                                .collect();
                            if ui.select(&mut chosen, &options).w(180).changed() {
                                self.set_model_thinking(&info, chosen);
                            }
                        }
                    },
                );
                setting_row(
                    ui,
                    &t,
                    "上下文窗口",
                    "模型配置为上限，可在此选择更小的预算（最低 32K）",
                    |ui| {
                        if info.context_window > 0 {
                            let current = self.context_window_for(&info);
                            let stops = onez_core::config::context_window_stops(
                                info.context_window,
                                current,
                            );
                            if stops.len() > 1 {
                                let max = info.context_window;
                                let options: Vec<(u64, String)> = stops
                                    .iter()
                                    .map(|tokens| {
                                        let label = if *tokens >= max {
                                            format!(
                                                "{}（模型上限）",
                                                util::format_token_count(*tokens)
                                            )
                                        } else {
                                            util::format_token_count(*tokens)
                                        };
                                        (*tokens, label)
                                    })
                                    .collect();
                                let mut chosen = current;
                                if ui.select(&mut chosen, &options).w(190).changed() {
                                    self.set_model_context_window(&info, chosen);
                                }
                            } else {
                                ui.text(format!(
                                    "{} tokens",
                                    util::format_token_count(current)
                                ))
                                .text_sm()
                                .muted();
                            }
                        } else {
                            ui.text("未配置（请在「模型服务商」中编辑服务商，为该模型填写上下文窗口）")
                                .text_sm()
                                .muted();
                        }
                    },
                );
            }
        });
    }

    fn settings_providers(&mut self, ui: &mut Ui) {
        let t = ui.theme();
        let provider_cards = self.provider_cards();
        let mut open_provider_new = false;
        let mut edit_provider: Option<String> = None;
        let mut delete_provider: Option<String> = None;

        ui.column().w_fill().gap(8).children(|ui| {
            settings_group_header(
                ui,
                "模型服务商",
                "支持任意 OpenAI 兼容或 Anthropic 兼容接口；凭证保存在本机。",
                |ui| {
                    if ui
                        .button("添加服务商")
                        .icon(IconName::Plus)
                        .primary()
                        .small()
                        .clicked()
                    {
                        open_provider_new = true;
                    }
                },
            );
            if provider_cards.is_empty() {
                ui.container(
                    Style::column()
                        .w_fill()
                        .bg(t.surface)
                        .border(1, t.border)
                        .rounded(12)
                        .px(16)
                        .py(14),
                )
                .children(|ui| {
                    ui.text("还没有配置模型服务商。点击「添加服务商」配置接口地址、API Key 与模型。")
                        .text_sm()
                        .muted();
                });
            }
            for card in &provider_cards {
                ui.container(
                    Style::column()
                        .w_fill()
                        .gap(4)
                        .bg(t.surface)
                        .border(1, t.border)
                        .rounded(12)
                        .px(14)
                        .py(11),
                )
                .children(|ui| {
                    ui.row().w_fill().gap(10).items_center().children(|ui| {
                        ui.container(
                            Style::row()
                                .size(32, 32)
                                .rounded(9)
                                .bg(theme::soft(&t, t.accent))
                                .center(),
                        )
                        .children(|ui| {
                            ui.icon(if card.custom {
                                IconName::Cloud
                            } else {
                                IconName::Server
                            })
                            .size(16)
                            .text_color(t.accent);
                        });
                        ui.column().w_fill().gap(2).children(|ui| {
                            ui.row().w_fill().gap(6).items_center().children(|ui| {
                                ui.text(&card.title).font_medium().text_sm();
                                ui.text(&card.id).text_size(11.5).muted().mono();
                                if card.ready {
                                    widgets::tag(ui, "已就绪", t.success);
                                } else {
                                    widgets::tag(ui, "未配置凭证", t.warning);
                                }
                                if card.custom {
                                    widgets::tag(ui, &card.api_label, t.muted_foreground);
                                }
                                ui.spacer();
                                if card.custom {
                                    if widgets::icon_button(ui, IconName::Edit, "编辑服务商") {
                                        edit_provider = Some(card.id.clone());
                                    }
                                    if widgets::icon_button(ui, IconName::Trash, "删除服务商") {
                                        delete_provider = Some(card.id.clone());
                                    }
                                }
                            });
                            ui.text(&card.detail).text_size(12.0).muted().line_clamp(2);
                        });
                    });
                });
            }
        });

        if open_provider_new {
            self.provider_form = Some(ProviderFormEdit {
                editing: false,
                form: onez_core::config::blank_provider_form(),
                error: None,
            });
        }
        if let Some(id) = edit_provider {
            self.provider_form = Some(ProviderFormEdit {
                editing: true,
                form: self.config.provider_form(&id),
                error: None,
            });
        }
        if let Some(id) = delete_provider {
            self.pending_delete_provider = Some(id);
        }
    }

    fn settings_mcp(&mut self, ui: &mut Ui) {
        let t = ui.theme();
        let mcp_config = onez_core::mcp::load_codebuddy_config(&self.paths);
        let mcp_path = display_path(&mcp_config.path);
        let mcp_error = mcp_config.error.clone();
        let mcp_entries: Vec<(String, onez_core::mcp::McpServerConfig)> =
            mcp_config.servers.into_iter().collect();
        let mut open_mcp_config = false;

        ui.column().w_fill().gap(8).children(|ui| {
            settings_group_header(
                ui,
                "MCP 服务",
                &format!(
                    "直接复用 CodeBuddy 的全局 MCP 配置（{mcp_path}，支持 JSONC）；会话中可在右侧「上下文 → MCP 服务」按需禁用"
                ),
                |ui| {
                    if ui
                        .button("配置 MCP")
                        .icon(IconName::Edit)
                        .primary()
                        .small()
                        .tooltip("用文本编辑器打开 CodeBuddy 的 mcp.json")
                        .clicked()
                    {
                        open_mcp_config = true;
                    }
                },
            );
            if let Some(err) = &mcp_error {
                ui.container(
                    Style::column()
                        .w_fill()
                        .bg(theme::soft(&t, t.danger))
                        .border(1, t.danger.mix(t.surface, 0.65))
                        .rounded(12)
                        .px(14)
                        .py(12),
                )
                .children(|ui| {
                    ui.text(format!("MCP 配置读取失败：{err}"))
                        .text_sm()
                        .text_color(t.danger);
                });
            } else if mcp_entries.is_empty() {
                ui.container(
                    Style::column()
                        .w_fill()
                        .bg(t.surface)
                        .border(1, t.border)
                        .rounded(12)
                        .px(14)
                        .py(12),
                )
                .children(|ui| {
                    ui.text("还没有配置 MCP 服务。点击右上角「配置 MCP」在文本编辑器中编辑 mcp.json（mcpServers 字段），保存后下一轮自动生效。")
                        .text_sm()
                        .muted();
                });
            }
            for (id, cfg) in &mcp_entries {
                ui.container(
                    Style::column()
                        .w_fill()
                        .gap(4)
                        .bg(t.surface)
                        .border(1, t.border)
                        .rounded(12)
                        .px(14)
                        .py(11),
                )
                .children(|ui| {
                    ui.row().w_fill().gap(10).items_center().children(|ui| {
                        ui.container(
                            Style::row()
                                .size(32, 32)
                                .rounded(9)
                                .bg(theme::soft(&t, t.accent))
                                .center(),
                        )
                        .children(|ui| {
                            ui.icon(IconName::Server)
                                .size(16)
                                .text_color(t.accent);
                        });
                        ui.column().w_fill().gap(2).children(|ui| {
                            ui.row().w_fill().gap(6).items_center().children(|ui| {
                                ui.text(id).font_medium().text_sm();
                                if cfg.builtin_replacement.is_some() {
                                    widgets::tag(ui, "已内置", t.muted_foreground);
                                } else if cfg.unsupported_reason.is_some() {
                                    widgets::tag(ui, "不支持", t.warning);
                                } else {
                                    widgets::tag(ui, cfg.transport.label(), t.muted_foreground);
                                    if cfg.enabled {
                                        widgets::tag(ui, "已启用", t.success);
                                    } else {
                                        widgets::tag(ui, "已停用", t.muted_foreground);
                                    }
                                }
                            });
                            let detail = if let Some(tool) = &cfg.builtin_replacement {
                                format!("已由 1z 内置工具 {tool} 提供，MCP 条目已跳过")
                            } else if let Some(reason) = &cfg.unsupported_reason {
                                reason.clone()
                            } else if !cfg.command.trim().is_empty() {
                                let mut command = cfg.command.clone();
                                if !cfg.args.is_empty() {
                                    command.push(' ');
                                    command.push_str(&cfg.args.join(" "));
                                }
                                command
                            } else {
                                cfg.url.clone()
                            };
                            ui.text(util::truncate_chars(&detail, 120))
                                .text_size(12.0)
                                .muted()
                                .mono();
                            if !cfg.env.is_empty() {
                                ui.text(format!("环境变量 {} 项", cfg.env.len()))
                                    .text_size(11.5)
                                    .muted();
                            }
                        });
                    });
                });
            }
        });

        if open_mcp_config {
            match self.paths.ensure_codebuddy_mcp_file() {
                Ok(path) => {
                    if let Err(err) = crate::inspector::open_with_system(&path.to_string_lossy()) {
                        self.pending_toast = Some(format!("无法打开 MCP 配置：{err}"));
                    }
                }
                Err(err) => {
                    self.pending_toast = Some(format!("无法创建 MCP 配置：{err}"));
                }
            }
        }
    }

    fn settings_shortcuts(
        &mut self,
        ui: &mut Ui,
        defaults: &onez_core::config::ShortcutConfig,
    ) {
        let t = ui.theme();
        settings_card(ui, &t, "快捷键", |ui| {
            let mut reset_settings = false;
            setting_row_with_reset(
                ui,
                &t,
                "打开设置",
                "默认 Ctrl+,；支持 Ctrl+, / Mod+Shift+P 等写法，留空禁用",
                self.config.shortcuts.settings != defaults.settings,
                |ui| {
                    let resp = ui
                        .text_input(&mut self.config.shortcuts.settings)
                        .aria_label("打开设置")
                        .placeholder("Ctrl+,")
                        .w(200)
                        .response();
                    if resp.changed() || resp.lost_focus() {
                        self.save_config();
                    }
                },
                || reset_settings = true,
            );
            if reset_settings {
                self.config.shortcuts.settings = defaults.settings.clone();
                self.save_config();
            }
            widgets::hairline(ui);
            let mut reset_new_task = false;
            setting_row_with_reset(
                ui,
                &t,
                "新建对话",
                "默认 Ctrl+N；按 Middle 预设新建任务，留空禁用",
                self.config.shortcuts.new_task != defaults.new_task,
                |ui| {
                    let resp = ui
                        .text_input(&mut self.config.shortcuts.new_task)
                        .aria_label("新建对话")
                        .placeholder("Ctrl+N")
                        .w(200)
                        .response();
                    if resp.changed() || resp.lost_focus() {
                        self.save_config();
                    }
                },
                || reset_new_task = true,
            );
            if reset_new_task {
                self.config.shortcuts.new_task = defaults.new_task.clone();
                self.save_config();
            }
            for level in PresetLevel::ALL {
                widgets::hairline(ui);
                let description = format!(
                    "默认 {}；按 {}（{}）预设新建任务，留空禁用",
                    defaults.preset(level),
                    level.label(),
                    level.subtitle()
                );
                let placeholder = defaults.preset(level).to_string();
                let customized = self.config.shortcuts.preset(level) != defaults.preset(level);
                let mut reset = false;
                setting_row_with_reset(
                    ui,
                    &t,
                    &format!("{} 预设", level.label()),
                    &description,
                    customized,
                    |ui| {
                        let resp = ui
                            .text_input(self.config.shortcuts.preset_mut(level))
                            .aria_label(&format!("{} 预设", level.label()))
                            .placeholder(&placeholder)
                            .w(200)
                            .response();
                        if resp.changed() || resp.lost_focus() {
                            self.save_config();
                        }
                    },
                    || reset = true,
                );
                if reset {
                    *self.config.shortcuts.preset_mut(level) = defaults.preset(level).to_string();
                    self.save_config();
                }
            }
        });
    }

    fn settings_daemon(&mut self, ui: &mut Ui) {
        let t = ui.theme();
        let daemon_file = onez_core::daemon::read_daemon_file(&self.paths);
        let daemon_connected = self.service.is_some();
        let daemon_embedded = self.local_daemon();
        let daemon_restarting = self.restarting_daemon;
        let mut restart_daemon = false;
        let mut restart_client = false;

        settings_card(ui, &t, "后台服务", |ui| {
            setting_row(
                ui,
                &t,
                "后台守护进程",
                "独立进程运行 Agent 与队列；重启会中断正在运行的任务",
                |ui| {
                    ui.row().gap(8).items_center().children(|ui| {
                        if daemon_restarting {
                            ui.spinner().size(12);
                            widgets::tag(ui, "重启中…", t.warning);
                        } else if daemon_embedded {
                            widgets::tag(ui, "进程内", t.muted_foreground);
                        } else if let Some(info) = &daemon_file {
                            if daemon_connected {
                                widgets::tag(ui, "运行中", t.success);
                            } else {
                                widgets::tag(ui, "未连接", t.danger);
                            }
                            ui.text(format!("PID {} · 127.0.0.1:{}", info.pid, info.port))
                                .text_size(11.5)
                                .muted()
                                .mono();
                        } else if daemon_connected {
                            widgets::tag(ui, "已连接", t.success);
                        } else {
                            widgets::tag(ui, "未连接", t.danger);
                        }
                        if ui
                            .button(if daemon_restarting {
                                "重启中…"
                            } else {
                                "重启后台服务"
                            })
                            .icon(IconName::Refresh)
                            .outline()
                            .small()
                            .tooltip("重启 1z-daemon 后台进程并自动重新连接")
                            .disabled(daemon_restarting)
                            .clicked()
                        {
                            restart_daemon = true;
                        }
                        if ui
                            .button("重启客户端")
                            .icon(IconName::RotateCcw)
                            .outline()
                            .small()
                            .tooltip("关闭并重新启动 1z 客户端")
                            .clicked()
                        {
                            restart_client = true;
                        }
                    });
                },
            );
        });

        if restart_daemon {
            self.pending_restart_daemon = true;
        }
        if restart_client {
            self.pending_restart_client = true;
        }
    }

    fn settings_data(&mut self, ui: &mut Ui) {
        let t = ui.theme();
        let paths = self.paths.clone();
        let workspace = self.workspace.clone();
        settings_card(ui, &t, "数据位置", |ui| {
            setting_row(ui, &t, "应用目录", "配置 config.json、会话与用户记忆", |ui| {
                ui.text(display_path(&paths.home)).text_sm().muted().mono().truncate();
            });
            setting_row(
                ui,
                &t,
                "会话记录",
                "SQLite 数据库（会话、消息与轨迹）",
                |ui| {
                    ui.text(display_path(&paths.sessions_db()))
                        .text_sm()
                        .muted()
                        .mono()
                        .truncate();
                },
            );
            setting_row(
                ui,
                &t,
                "用户技能",
                "SKILL.md 技能目录（.agents 规范，所有项目可用）",
                |ui| {
                    ui.text(display_path(&paths.user_skills_dir()))
                        .text_sm()
                        .muted()
                        .mono()
                        .truncate();
                },
            );
            setting_row(ui, &t, "项目技能", "当前工作区的 SKILL.md 技能目录", |ui| {
                ui.text(display_path(&workspace.join(".agents").join("skills")))
                    .text_sm()
                    .muted()
                    .mono()
                    .truncate();
            });
            setting_row(
                ui,
                &t,
                "项目记忆",
                "当前工作区的记忆目录（MEMORY.md 索引 + 主题文件）",
                |ui| {
                    ui.text(display_path(&workspace.join(".1z").join("memory")))
                        .text_sm()
                        .muted()
                        .mono()
                        .truncate();
                },
            );
            setting_row(
                ui,
                &t,
                "任务预设",
                "保存在用户设置中（config.json 的 presets 字段，重启后生效）：侧栏 Easy / Middle / High 的模型、上下文预算与思考强度",
                |ui| {
                    ui.text(display_path(&paths.home.join("config.json")))
                        .text_sm()
                        .muted()
                        .mono()
                        .truncate();
                },
            );
        });
    }

    fn settings_about(&mut self, ui: &mut Ui) {
        let t = ui.theme();
        settings_card(ui, &t, "关于", |ui| {
            setting_row(ui, &t, "版本与内核", "1z 桌面智能体 IDE", |ui| {
                ui.text(format!("1z v{} · pi-rust · CPUI", theme::APP_VERSION))
                    .text_sm()
                    .muted();
            });
        });
    }

    fn provider_cards(&self) -> Vec<ProviderCard> {
        let ids = provider_ids(&self.config.models);
        let mut cards = Vec::new();
        for id in ids {
            let Some(cfg) = self.config.models.providers.get(&id) else {
                continue;
            };
            let models: Vec<_> = self.catalog.iter().filter(|m| m.provider == id).collect();
            let ready = models.iter().any(|m| m.ready);
            let title = cfg.name.clone().unwrap_or_else(|| id.clone());
            let api_label = match cfg.api.as_deref() {
                Some("openai-completions") => "OpenAI 兼容",
                Some("openai-responses") => "OpenAI Responses",
                Some("anthropic-messages") => "Anthropic Messages",
                _ => "",
            };
            let model_summary: Vec<String> = models
                .iter()
                .map(|m| {
                    let mut parts = Vec::new();
                    if m.context_window > 0 {
                        parts.push(util::format_token_count(m.context_window));
                    }
                    if m.supports_thinking() {
                        parts.push(format!(
                            "思考 {}",
                            format_thinking_levels(&m.thinking_levels)
                        ));
                    }
                    if parts.is_empty() {
                        m.id.clone()
                    } else {
                        format!("{}（{}）", m.id, parts.join(" · "))
                    }
                })
                .collect();
            let detail = format!(
                "{} · 模型：{}",
                cfg.base_url.as_deref().unwrap_or("默认地址"),
                if model_summary.is_empty() {
                    "未配置".to_string()
                } else {
                    model_summary.join("、")
                }
            );
            cards.push(ProviderCard {
                id,
                title,
                ready,
                custom: true,
                api_label: api_label.to_string(),
                detail,
            });
        }
        cards
    }

    // ---- dialogs ------------------------------------------------------------------------

    pub(crate) fn render_dialogs(&mut self, ui: &mut Ui) {
        self.skill_dialog(ui);
        self.provider_dialog(ui);
        self.rename_session_dialog(ui);
        self.rewind_dialog(ui);
        self.delete_dialogs(ui);
        self.restart_daemon_dialog(ui);
        self.restart_client_dialog(ui);
    }

    fn rename_session_dialog(&mut self, ui: &mut Ui) {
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

    fn rewind_dialog(&mut self, ui: &mut Ui) {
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

    fn restart_client_dialog(&mut self, ui: &mut Ui) {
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
            "重启客户端会关闭当前窗口并自动打开新的客户端进程；已保存的对话不受影响。"
                .to_string()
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

    fn restart_daemon_dialog(&mut self, ui: &mut Ui) {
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
                "当前有 {running} 个任务正在运行，重启会立即中断它们，尚未落盘的流式回复与队列不会保留；已保存的对话不受影响。"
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

    fn skill_dialog(&mut self, ui: &mut Ui) {
        if self.skill_form.is_none() {
            return;
        }
        if ui.dialog_dismissed("skill_editor") {
            self.skill_form = None;
            return;
        }
        if !ui.is_dialog_open("skill_editor") {
            ui.open_dialog("skill_editor");
        }
        let t = ui.theme();
        let mut submit = false;
        let mut cancel = false;
        let Some(form) = self.skill_form.as_mut() else {
            return;
        };
        let editing = form.editing.is_some();
        let title = if editing { "编辑技能" } else { "新建技能" };
        let _ = ui.dialog("skill_editor").title(title).children(|ui| {
            ui.column().w(440).gap(12).children(|ui| {
                ui.field("名称")
                    .description("在输入框用 /名称 调用")
                    .children(|ui| {
                        ui.text_input(&mut form.name)
                            .placeholder("例如：code-review")
                            .w_fill();
                    });
                ui.field("描述")
                    .description("说明技能做什么、何时使用；智能体会据此判断是否自动读取")
                    .children(|ui| {
                        ui.text_input(&mut form.description)
                            .placeholder("一句话描述这个技能")
                            .w_fill();
                    });
                ui.field("作用范围").children(|ui| {
                    if editing {
                        ui.text(match form.scope {
                            SkillScope::Project => "项目技能（随当前工作区保存）",
                            SkillScope::User => "用户技能（所有项目可用）",
                        })
                        .text_sm()
                        .muted();
                    } else {
                        ui.select(
                            &mut form.scope,
                            &[
                                (SkillScope::Project, "项目技能（当前工作区 .agents/skills）"),
                                (SkillScope::User, "用户技能（~/.agents/skills）"),
                            ],
                        )
                        .w_fill();
                    }
                });
                if let Some(target) = form
                    .editing
                    .as_ref()
                    .and_then(|skill| skill.link_target.as_ref())
                {
                    ui.text(format!(
                        "已链接到 {}：保存会直接修改源目录中的 SKILL.md",
                        display_path(target)
                    ))
                    .text_size(11.5)
                    .muted();
                }
                ui.field("技能指令")
                    .description("调用技能时智能体读到的完整说明（Markdown）")
                    .children(|ui| {
                        ui.text_input(&mut form.instructions)
                            .multiline(10)
                            .max_rows(14)
                            .mono()
                            .w_fill();
                    });
                if let Some(err) = &form.error {
                    ui.text(err).text_sm().text_color(t.danger);
                }
                ui.row().w_fill().justify_end().gap(8).children(|ui| {
                    if ui.button("取消").outline().clicked() {
                        cancel = true;
                    }
                    if ui.button("保存技能").primary().clicked() {
                        submit = true;
                    }
                });
            });
        });
        if cancel {
            self.skill_form = None;
            ui.close_dialog("skill_editor");
        } else if submit {
            self.submit_skill_form(ui);
        }
    }

    fn submit_skill_form(&mut self, ui: &mut Ui) {
        let Some(form) = self.skill_form.clone() else {
            return;
        };
        let result = match &form.editing {
            Some(skill) => onez_core::skills::update_skill(
                skill,
                &form.name,
                &form.description,
                &form.instructions,
            ),
            None => {
                let root = match form.scope {
                    SkillScope::Project => self.workspace.join(".agents").join("skills"),
                    SkillScope::User => self.paths.user_skills_dir(),
                };
                onez_core::skills::create_skill(
                    &root,
                    &form.name,
                    &form.description,
                    &form.instructions,
                )
                .map(|_| ())
            }
        };
        match result {
            Ok(()) => {
                let name = form.name.trim().to_string();
                self.skill_form = None;
                ui.close_dialog("skill_editor");
                self.reload_context();
                self.pending_toast = Some(format!("技能已保存：{name}"));
            }
            Err(err) => {
                if let Some(form) = self.skill_form.as_mut() {
                    form.error = Some(err);
                }
            }
        }
    }

    fn provider_dialog(&mut self, ui: &mut Ui) {
        if self.provider_form.is_none() {
            return;
        }
        if ui.dialog_dismissed("provider_editor") {
            self.provider_form = None;
            return;
        }
        if !ui.is_dialog_open("provider_editor") {
            ui.open_dialog("provider_editor");
        }
        let t = ui.theme();
        let mut submit = false;
        let mut cancel = false;
        let mut add_model = false;
        let mut remove_model: Option<usize> = None;
        let Some(edit) = self.provider_form.as_mut() else {
            return;
        };
        let editing = edit.editing;
        let title = if editing { "编辑服务商" } else { "添加服务商" };
        let _ = ui.dialog("provider_editor").title(title).children(|ui| {
            ui.column().w(460).gap(12).children(|ui| {
                ui.row().w_fill().gap(12).items_start().children(|ui| {
                    ui.field("服务商 ID")
                        .description("用于区分模型，例如 deepseek、openrouter")
                        .children(|ui| {
                            ui.text_input(&mut edit.form.id)
                                .placeholder("deepseek")
                                .when(editing, |input| input.read_only())
                                .w_fill();
                        });
                    ui.field("显示名称").children(|ui| {
                        ui.text_input(&mut edit.form.name)
                            .placeholder("DeepSeek")
                            .w_fill();
                    });
                });
                ui.field("接口协议").children(|ui| {
                    let options: Vec<(String, String)> = API_STYLES
                        .iter()
                        .map(|(value, label)| (value.to_string(), label.to_string()))
                        .collect();
                    ui.select(&mut edit.form.api, &options).w_fill();
                });
                ui.field("Base URL")
                    .description("例如 https://api.deepseek.com/v1 或 https://openrouter.ai/api/v1")
                    .children(|ui| {
                        ui.text_input(&mut edit.form.base_url)
                            .placeholder("https://api.example.com/v1")
                            .w_fill();
                    });
                ui.field("API Key").children(|ui| {
                    ui.text_input(&mut edit.form.api_key)
                        .placeholder("sk-…")
                        .password()
                        .revealable()
                        .w_fill();
                });
                ui.row().w_fill().items_center().justify_between().children(|ui| {
                    ui.column().w_fill().gap(2).children(|ui| {
                        ui.text("模型")
                            .font_medium()
                            .text_sm();
                        ui.text("上下文长度与思考强度按各模型的实际能力配置")
                            .text_size(11.5)
                            .muted();
                    });
                    if ui
                        .button("添加模型")
                        .icon(IconName::Plus)
                        .outline()
                        .small()
                        .clicked()
                    {
                        add_model = true;
                    }
                });
                ui.row().w_fill().gap(8).px(2).children(|ui| {
                    ui.text("模型 ID").text_size(11.5).muted().w(112);
                    ui.text("上下文窗口").text_size(11.5).muted().w(76);
                    ui.text("思考强度").text_size(11.5).muted().w_fill();
                    ui.text("图片").text_size(11.5).muted().w(56);
                    ui.container(Style::default().w(28)).children(|_| {});
                });
                for (index, row) in edit.form.models.iter_mut().enumerate() {
                    ui.row().w_fill().gap(8).items_center().children(|ui| {
                        ui.text_input(&mut row.id)
                            .placeholder("如 hy4-flash")
                            .mono()
                            .w(112);
                        ui.text_input(&mut row.context_window)
                            .placeholder("128K")
                            .mono()
                            .w(76);
                        ui.text_input(&mut row.thinking_levels)
                            .placeholder("如 off,high")
                            .mono()
                            .w_fill();
                        ui.container(Style::row().w(56)).children(|ui| {
                            ui.checkbox(&mut row.supports_images, "图片")
                                .tooltip("模型支持图片输入：对话图片与 read 工具读取的图片会发送给模型");
                        });
                        if widgets::icon_button(ui, IconName::Trash, "移除模型") {
                            remove_model = Some(index);
                        }
                    });
                }
                ui.text("1K = 1024，1M = 1,048,576 tokens；思考强度按模型实际支持填写，逗号分隔：off / minimal / low / medium / high / xhigh / max，或厂商自定义档位（如 no_think）。留空表示不支持思考。勾选「图片」会让模型配置的 input 包含 image，图片附件与 read 工具读取的图片才能发送给模型。例：hy4-flash → 1048576、off,high、勾选图片。")
                    .text_size(11.5)
                    .muted()
                    .line_height(17.0);
                if let Some(err) = &edit.error {
                    ui.text(err).text_sm().text_color(t.danger);
                }
                ui.row().w_fill().justify_end().gap(8).children(|ui| {
                    if ui.button("取消").outline().clicked() {
                        cancel = true;
                    }
                    if ui.button("保存服务商").primary().clicked() {
                        submit = true;
                    }
                });
            });
        });
        if add_model {
            if let Some(edit) = self.provider_form.as_mut() {
                edit.form.models.push(ProviderModelForm::default());
            }
        }
        if let Some(index) = remove_model {
            if let Some(edit) = self.provider_form.as_mut() {
                if edit.form.models.len() > 1 {
                    edit.form.models.remove(index);
                }
            }
        }
        if cancel {
            self.provider_form = None;
            ui.close_dialog("provider_editor");
        } else if submit {
            let Some(edit) = self.provider_form.clone() else {
                return;
            };
            match self.config.upsert_provider(&edit.form) {
                Ok(()) => {
                    self.save_config();
                    self.reload_catalog();
                    self.provider_form = None;
                    ui.close_dialog("provider_editor");
                    self.pending_toast = Some(format!(
                        "服务商已保存：{}",
                        edit.form.id.trim()
                    ));
                }
                Err(err) => {
                    if let Some(edit) = self.provider_form.as_mut() {
                        edit.error = Some(err);
                    }
                }
            }
        }
    }

    fn delete_dialogs(&mut self, ui: &mut Ui) {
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
                    None => "将删除该技能的 SKILL.md（或整个技能目录），此操作无法撤销。".to_string(),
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
        if let Some(id) = self.pending_delete_session.clone() {
            let key = ("delete_session", id.clone());
            if ui.dialog_dismissed(&key) {
                self.pending_delete_session = None;
            } else {
                if !ui.is_dialog_open(&key) {
                    ui.open_dialog(&key);
                }
                let title = self
                    .summaries
                    .iter()
                    .find(|summary| summary.id == id)
                    .map(|summary| util::truncate_chars(&summary.title, 24))
                    .unwrap_or_else(|| "该会话".to_string());
                let branch_count = self
                    .summaries
                    .iter()
                    .filter(|summary| summary.parent_id.as_deref() == Some(id.as_str()))
                    .count();
                let description = if branch_count > 0 {
                    format!(
                        "会话记录会被永久删除；其 {branch_count} 个分叉分支会保留，不影响工作区中的文件。"
                    )
                } else {
                    "会话记录会被永久删除，不影响工作区中的文件。".to_string()
                };
                let confirmed = ui
                    .alert_dialog(&key, format!("删除会话「{title}」？"))
                    .description(description)
                    .confirm("删除")
                    .danger()
                    .confirmed();
                if confirmed {
                    self.pending_delete_session = None;
                    self.delete_session(&id);
                }
            }
        }
    }
}

struct ProviderCard {
    id: String,
    title: String,
    ready: bool,
    custom: bool,
    api_label: String,
    detail: String,
}

/// Section heading with a title, an optional description and an optional trailing action.
fn settings_group_header(
    ui: &mut Ui,
    title: &str,
    description: &str,
    action: impl FnOnce(&mut Ui),
) {
    ui.row().w_fill().justify_between().items_center().children(|ui| {
        ui.column().w_fill().gap(3).children(|ui| {
            ui.text(title).font_semibold().text_size(15.0);
            if !description.is_empty() {
                ui.text(description).text_sm().muted();
            }
        });
        action(ui);
    });
}

fn settings_card(ui: &mut Ui, t: &Theme, title: &str, body: impl FnOnce(&mut Ui)) {
    let _ = t;
    ui.column().w_fill().gap(8).children(|ui| {
        ui.text(title).text_size(12.5).muted().font_medium();
        ui.container(
            Style::column()
                .w_fill()
                .gap(12)
                .bg(t.surface)
                .border(1, t.border)
                .rounded(12)
                .px(16)
                .py(14),
        )
        .children(|ui| body(ui));
    });
}

fn setting_row(
    ui: &mut Ui,
    t: &Theme,
    label: &str,
    description: &str,
    control: impl FnOnce(&mut Ui),
) {
    ui.row()
        .w_fill()
        .items_center()
        .justify_between()
        .gap(16)
        .py(3)
        .children(|ui| {
            ui.column().gap(3).children(|ui| {
                ui.text(label).text_sm().font_medium();
                ui.text(description).text_size(11.5).muted();
            });
            ui.spacer();
            control(ui);
            let _ = t;
        });
}

/// A small ghost button that resets a setting to its built-in default.
fn reset_default_button(ui: &mut Ui, tooltip: &str) -> bool {
    let resp = ui
        .button("恢复默认")
        .ghost()
        .small()
        .tooltip(tooltip)
        .response();
    if resp.hovered() {
        ui.set_cursor(cpui::CursorIcon::Pointer);
    }
    resp.clicked()
}

/// A labelled setting row with an optional trailing "恢复默认" action beside `control`.
///
/// `default_action` is only called when it differs from the current value (i.e. the setting
/// has been customized), so the reset link does not clutter unchanged rows.
fn setting_row_with_reset(
    ui: &mut Ui,
    t: &Theme,
    label: &str,
    description: &str,
    customized: bool,
    control: impl FnOnce(&mut Ui),
    on_reset: impl FnOnce(),
) {
    let mut reset = false;
    setting_row(ui, t, label, description, |ui| {
        control(ui);
        ui.row().gap(4).items_center().children(|ui| {
            if customized && reset_default_button(ui, "恢复为默认值") {
                reset = true;
            }
        });
    });
    if reset {
        on_reset();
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
            ui.text(path_text)
                .text_size(11.5)
                .muted()
                .mono()
                .truncate();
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
                            if widgets::icon_button(ui, IconName::Trash, "删除这个记忆文件") {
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
