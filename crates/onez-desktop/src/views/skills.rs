//! Skill library, skill editor dialog and save actions.

use crate::app::{scope_label, OnezApp, SkillForm, SkillListFilter};
use crate::markdown_view::render_markdown;
use crate::theme;
use crate::widgets;
use cpui::{IconName, Style, Ui};
use onez_core::paths::display_path;
use onez_core::skills::{Skill, SkillScope};

fn skill_matches(skill: &Skill, query: &str) -> bool {
    if query.is_empty() {
        return true;
    }
    let query = query.to_lowercase();
    skill.name.to_lowercase().contains(&query)
        || skill.description.to_lowercase().contains(&query)
        || display_path(&skill.file_path).to_lowercase().contains(&query)
}

impl OnezApp {
    pub(crate) fn open_skill_editor(&mut self, skill: Skill) {
        self.skill_form = Some(SkillForm {
            name: skill.name.clone(),
            description: skill.description.clone(),
            instructions: skill.content.clone(),
            error: None,
            skill,
        });
    }

    pub(crate) fn skills_page(&mut self, ui: &mut Ui) {
        let t = ui.theme();
        let mut refresh = false;
        let mut link_scope: Option<SkillScope> = None;
        let mut edit_skill: Option<Skill> = None;
        let mut delete_skill: Option<Skill> = None;
        let mut open_dir: Option<std::path::PathBuf> = None;
        let mut link_target: Option<String> = None;
        let workspace_name = self.workspace_name();
        let workspace_color = self
            .config
            .workspace_color(&self.workspace.to_string_lossy());
        let skills = self.context.skills.skills.clone();
        let diagnostics = self.context.skills.diagnostics.clone();
        let query = self.skills_query.trim().to_string();
        let filter = self.skills_filter;
        let has_session = self.session.is_some();
        let disabled_skills = self
            .session
            .as_ref()
            .map(|session| session.disabled_skills.clone())
            .unwrap_or_default();
        let mut toggle_skill: Option<(String, bool)> = None;

        let visible: Vec<Skill> = skills
            .iter()
            .filter(|skill| match filter {
                SkillListFilter::All => true,
                SkillListFilter::Project => skill.scope == SkillScope::Project,
                SkillListFilter::User => skill.scope == SkillScope::User,
            })
            .filter(|skill| skill_matches(skill, &query))
            .cloned()
            .collect();
        if self
            .selected_skill
            .as_ref()
            .is_none_or(|(scope, name)| {
                !visible
                    .iter()
                    .any(|skill| skill.scope == *scope && skill.name == *name)
            })
        {
            self.selected_skill = visible
                .first()
                .map(|skill| (skill.scope, skill.name.clone()));
        }
        let selected = self.selected_skill.clone().and_then(|(scope, name)| {
            visible
                .iter()
                .find(|skill| skill.scope == scope && skill.name == name)
                .cloned()
        });
        let project_count = skills
            .iter()
            .filter(|skill| skill.scope == SkillScope::Project)
            .count();
        let user_count = skills
            .iter()
            .filter(|skill| skill.scope == SkillScope::User)
            .count();

        ui.column().fill().px(24).py(18).gap(12).children(|ui| {
            ui.row().w_fill().justify_between().items_center().children(|ui| {
                widgets::section_title(
                    ui,
                    "技能",
                    Some("输入 / 即可调用。项目技能会覆盖同名用户技能。"),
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
                        .button("链接项目技能")
                        .icon(IconName::FolderPlus)
                        .outline()
                        .small()
                        .tooltip("选择已有技能文件夹，链接到当前项目")
                        .clicked()
                    {
                        link_scope = Some(SkillScope::Project);
                    }
                    if ui
                        .button("链接用户技能")
                        .icon(IconName::FolderPlus)
                        .outline()
                        .small()
                        .tooltip("选择已有技能文件夹，链接到用户技能（所有项目可用）")
                        .clicked()
                    {
                        link_scope = Some(SkillScope::User);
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
            ui.row().w_fill().gap(8).items_center().children(|ui| {
                ui.text_input(&mut self.skills_query)
                    .placeholder("搜索技能名称、描述或路径")
                    .aria_label("搜索技能")
                    .w_fill()
                    .small();
                ui.segmented(&mut self.skills_filter)
                    .small()
                    .aria_label("技能范围")
                    .children(|group| {
                        group.item(SkillListFilter::All, format!("全部 {}", skills.len()));
                        group.item(SkillListFilter::Project, format!("项目 {project_count}"));
                        group.item(SkillListFilter::User, format!("用户 {user_count}"));
                    });
            });
            ui.row().w_fill().fill().gap(12).children(|ui| {
                ui.container(
                    Style::column()
                        .w(360)
                        .h_fill()
                        .bg(t.surface)
                        .border(1, t.border)
                        .rounded(12),
                )
                .children(|ui| {
                    ui.scroll().fill().children(|ui| {
                        if visible.is_empty() {
                            ui.column().w_fill().px(12).py(18).gap(6).children(|ui| {
                                ui.text(if skills.is_empty() {
                                    "还没有技能"
                                } else {
                                    "没有匹配的技能"
                                })
                                .text_sm()
                                .muted();
                                ui.text("选择已有技能文件夹建立链接，源目录修改会自动同步")
                                    .text_size(11.5)
                                    .muted();
                            });
                        }
                        for scope in [SkillScope::Project, SkillScope::User] {
                            if filter == SkillListFilter::Project && scope != SkillScope::Project {
                                continue;
                            }
                            if filter == SkillListFilter::User && scope != SkillScope::User {
                                continue;
                            }
                            let group: Vec<&Skill> =
                                visible.iter().filter(|skill| skill.scope == scope).collect();
                            if group.is_empty() {
                                continue;
                            }
                            if scope == SkillScope::Project {
                                ui.container(Style::row().w_fill().px(12).pt(10).pb(4).gap(5).items_center())
                                    .children(|ui| {
                                        crate::workspace_badge::badge(
                                            ui,
                                            &workspace_name,
                                            workspace_color,
                                            14.0,
                                        );
                                        ui.text(format!("项目技能 · {workspace_name}"))
                                            .text_size(12.0)
                                            .muted();
                                    });
                            } else {
                                ui.container(Style::row().w_fill().px(12).pt(10).pb(4))
                                    .children(|ui| {
                                        ui.text("用户技能").text_size(12.0).muted();
                                    });
                            }
                            for skill in group {
                                let selected_row = selected.as_ref().is_some_and(|current| {
                                    current.scope == skill.scope && current.name == skill.name
                                });
                                let mut enabled =
                                    !disabled_skills.iter().any(|item| item == &skill.name);
                                let resp = widgets::clickable_row_sized(ui, selected_row, 34.0, |ui| {
                                    ui.text(&skill.name)
                                        .text_sm()
                                        .font_medium()
                                        .w_fill()
                                        .truncate()
                                        .text_color(if enabled {
                                            t.foreground
                                        } else {
                                            t.muted_foreground
                                        });
                                    if !skill.model_visible() {
                                        widgets::tag(ui, "手动", t.warning);
                                    }
                                    if ui
                                        .switch(&mut enabled, "")
                                        .aria_label(format!("在本会话启用技能 {}", skill.name))
                                        .disabled(!has_session)
                                        .changed()
                                    {
                                        toggle_skill = Some((skill.name.clone(), enabled));
                                    }
                                });
                                if resp.clicked() {
                                    self.selected_skill =
                                        Some((skill.scope, skill.name.clone()));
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
                        if let Some(skill) = selected.as_ref() {
                            ui.column().w_fill().gap(10).children(|ui| {
                                ui.row().w_fill().gap(8).items_center().children(|ui| {
                                    ui.text(&skill.name).font_semibold().text_size(18.0);
                                    widgets::tag(ui, scope_label(skill.scope), t.muted_foreground);
                                    if skill.link_target.is_some() {
                                        widgets::tag(ui, "已链接", t.accent);
                                    }
                                    if !skill.model_visible() {
                                        widgets::tag(ui, "仅手动调用", t.warning);
                                    }
                                    ui.spacer();
                                    let mut enabled =
                                        !disabled_skills.iter().any(|item| item == &skill.name);
                                    if ui
                                        .switch(&mut enabled, "")
                                        .aria_label(format!("在本会话启用当前技能 {}", skill.name))
                                        .disabled(!has_session)
                                        .changed()
                                    {
                                        toggle_skill = Some((skill.name.clone(), enabled));
                                    }
                                });
                                if !skill.description.is_empty() {
                                    ui.text(&skill.description).text_sm().muted();
                                }
                                ui.text(format!("调用方式：/{}", skill.name))
                                    .text_size(12.0)
                                    .muted();
                                if skill.content.trim().is_empty() {
                                    ui.text("这个技能还没有正文。").text_sm().muted();
                                } else {
                                    ui.container(
                                        Style::column()
                                            .w_fill()
                                            .bg(theme::code_bg(&t))
                                            .rounded(8)
                                            .px(12)
                                            .py(10),
                                    )
                                    .children(|ui| {
                                        if let Some(target) =
                                            render_markdown(ui, &skill.content)
                                        {
                                            link_target.get_or_insert(target);
                                        }
                                    });
                                }
                                let path_text = match &skill.link_target {
                                    Some(target) => format!(
                                        "{} → {}",
                                        display_path(&skill.file_path),
                                        display_path(target)
                                    ),
                                    None => display_path(&skill.file_path),
                                };
                                ui.text(path_text).text_size(11.5).muted().mono();
                                ui.row().gap(8).children(|ui| {
                                    if ui.button("打开目录").outline().small().clicked() {
                                        open_dir = Some(
                                            skill
                                                .link_target
                                                .clone()
                                                .unwrap_or_else(|| skill.dir()),
                                        );
                                    }
                                    if ui.button("编辑").outline().small().clicked() {
                                        edit_skill = Some(skill.clone());
                                    }
                                    if ui
                                        .button(if skill.link_target.is_some() {
                                            "删除链接"
                                        } else {
                                            "删除"
                                        })
                                        .outline()
                                        .small()
                                        .clicked()
                                    {
                                        delete_skill = Some(skill.clone());
                                    }
                                });
                                ui.text(if has_session {
                                    "开关只影响当前会话。关闭后该技能不进入系统提示词，仍可用 /名称 手动调用。"
                                } else {
                                    "打开一个会话后，可以在这里开关该技能是否进入本会话的系统提示词。"
                                })
                                .text_size(11.5)
                                .muted();
                            });
                        } else {
                            ui.text("选择一个技能查看详情。").text_sm().muted();
                        }
                    });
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
            self.open_skill_editor(skill);
        }
        if let Some(skill) = delete_skill {
            self.pending_delete_skill = Some(skill);
        }
        if let Some(path) = open_dir {
            if let Err(err) =
                crate::inspector::open_path_with_editor(&self.config.editor_command, &path)
            {
                self.pending_toast = Some(format!("无法打开目录：{err}"));
            }
        }
        if let Some((name, enabled)) = toggle_skill {
            self.set_session_skill_enabled(&name, enabled);
        }
        if let Some(target) = link_target {
            self.open_markdown_link(&target);
        }
    }

    pub(super) fn skill_dialog(&mut self, ui: &mut Ui) {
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
        let scope = form.skill.scope;
        let _ = ui.dialog("skill_editor").title("编辑技能").children(|ui| {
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
                    ui.text(match scope {
                        SkillScope::Project => "项目技能（随当前工作区保存）",
                        SkillScope::User => "用户技能（所有项目可用）",
                    })
                    .text_sm()
                    .muted();
                });
                if let Some(target) = form.skill.link_target.as_ref() {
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
        let result = onez_core::skills::update_skill(
            &form.skill,
            &form.name,
            &form.description,
            &form.instructions,
        );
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
}
