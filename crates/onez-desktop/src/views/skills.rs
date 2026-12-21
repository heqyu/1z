//! Skill library, skill form and save actions.

use crate::app::{scope_label, OnezApp, SkillForm};
use crate::theme;
use crate::widgets;
use cpui::{IconName, Style, Ui};
use onez_core::paths::display_path;
use onez_core::skills::{Skill, SkillScope};

fn skill_template() -> String {
    "## 何时使用\n描述触发这个技能的场景。\n\n## 步骤\n1. 先阅读相关文件，确认上下文与约束。\n2. 按需执行步骤，并在完成后验证结果。\n\n## 输出\n说明完成时需要向用户汇报的内容。".to_string()
}

impl OnezApp {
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
        let editing = form.editing.is_some();
        let title = if editing {
            "编辑技能"
        } else {
            "新建技能"
        };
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
}
