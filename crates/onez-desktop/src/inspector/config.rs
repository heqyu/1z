//! Session configuration, toggles and assembled prompt preview.

use super::editor::open_with_system;
use super::{card_style, hint, inspector_ghost_button, inspector_link_button};
use crate::app::{OnezApp, Page};
use crate::theme;
use crate::widgets;
use cpui::{CursorIcon, IconName, Style, Theme, Ui};
use onez_core::agent::PromptOptions;
use onez_core::paths::display_path;
use onez_core::util;
use std::path::PathBuf;

impl OnezApp {
    pub(super) fn inspector_config(&mut self, ui: &mut Ui) {
        let t = ui.theme();
        let model = self
            .selected_model_info()
            .map(|m| m.id)
            .unwrap_or_else(|| "未选择模型".to_string());
        let disabled_mcps = self
            .session
            .as_ref()
            .map(|session| session.disabled_mcps.clone())
            .unwrap_or_default();
        let disabled_skills = self
            .session
            .as_ref()
            .map(|session| session.disabled_skills.clone())
            .unwrap_or_default();
        let mcp_config = onez_core::mcp::load_codebuddy_config(&self.paths);
        let active_mcp = mcp_config.active_servers(&disabled_mcps);
        let mcp_error = mcp_config.error.clone();
        let mcp_servers: Vec<(String, bool)> = mcp_config
            .servers
            .iter()
            .filter(|(_, cfg)| {
                cfg.unsupported_reason.is_none()
                    && cfg.builtin_replacement.is_none()
                    && (!cfg.command.trim().is_empty() || !cfg.url.trim().is_empty())
            })
            .map(|(id, cfg)| (id.clone(), cfg.enabled))
            .collect();
        let goal = self
            .session
            .as_ref()
            .and_then(|session| session.goal.clone());
        let has_session = self.session.is_some();
        let skills = self.context.skills.skills.clone();
        let user_entries = self.context.memory.user_files.clone();
        let project_entries = self.context.memory.project_files.clone();
        let context_files = self.context.context_files.clone();
        let session_id = self.session.as_ref().map(|session| session.id.clone());
        let mode = self.current_mode();
        let role = onez_core::mode::resolve_role(&self.config.role, &self.workspace);
        let prompt_mcp: &[String] = if mode.uses_mcp() { &active_mcp } else { &[] };
        let prompt = onez_core::agent::assemble_system_prompt_with(
            &self.paths,
            &self.workspace,
            &model,
            &PromptOptions {
                mode,
                role: role.as_deref(),
                checkpoint: self.checkpoint_section(),
                mcp_servers: prompt_mcp,
                goal: goal.as_deref(),
                disabled_skills: &disabled_skills,
                session_id: session_id.as_deref().unwrap_or(""),
            },
        );
        let prompt_tokens = util::estimate_tokens(&prompt);
        let sections = split_prompt_sections(&prompt);
        let mut expanded_sections = self.prompt_sections_expanded.clone();

        let mut goto: Option<Page> = None;
        let mut draft: Option<String> = None;
        let mut toggle_skill: Option<(String, bool)> = None;
        let mut toggle_mcp: Option<(String, bool)> = None;
        let mut open_file: Option<PathBuf> = None;
        let mut toggle_section: Option<String> = None;

        // Session goal card.
        ui.container(card_style(&t)).children(|ui| {
            ui.row()
                .w_fill()
                .items_center()
                .justify_between()
                .children(|ui| {
                    ui.text("会话目标").text_size(13.0).font_medium();
                    if inspector_link_button(ui, "设置") {
                        draft = Some(format!("/goal {}", goal.as_deref().unwrap_or("")));
                    }
                });
            if let Some(goal) = &goal {
                ui.text(goal)
                    .text_size(13.0)
                    .line_height(20.0)
                    .w_fill()
                    .selectable();
                hint(ui, "本轮正常完成后自动清除，可用 /goal <目标> 修改。");
            } else {
                hint(
                    ui,
                    "未设置。设置后会写入之后每一轮的系统提示词，也可以在输入框用 /goal 设置。",
                );
            }
        });

        // Skills card.
        ui.container(card_style(&t)).children(|ui| {
            ui.row()
                .w_fill()
                .items_center()
                .justify_between()
                .children(|ui| {
                    ui.text(format!("技能 {}", skills.len()))
                        .text_size(13.0)
                        .font_medium();
                    if inspector_link_button(ui, "管理") {
                        goto = Some(Page::Skills);
                    }
                });
            if skills.is_empty() {
                hint(
                    ui,
                    "还没有技能。到「技能」页创建或链接，或在输入框输入 / 调用。",
                );
            } else {
                ui.column().w_fill().gap(4).children(|ui| {
                    for skill in skills.iter().take(12) {
                        let mut enabled = !disabled_skills.iter().any(|item| item == &skill.name);
                        ui.row().w_fill().items_center().gap(7).children(|ui| {
                            ui.icon(IconName::Sparkle).size(13).text_color(t.accent);
                            ui.text(&skill.name).text_size(12.5).w_fill().truncate();
                            widgets::tag(ui, skill.scope.label(), t.muted_foreground);
                            if ui
                                .switch(&mut enabled, "")
                                .aria_label(format!("在本会话启用技能 {}", skill.name))
                                .disabled(!has_session)
                                .changed()
                            {
                                toggle_skill = Some((skill.name.clone(), enabled));
                            }
                        });
                    }
                });
                if skills.len() > 12 {
                    hint(ui, &format!("还有 {} 个技能", skills.len() - 12));
                }
            }
        });

        // MCP card.
        ui.container(card_style(&t)).children(|ui| {
            let enabled_count = mcp_servers
                .iter()
                .filter(|(id, global)| *global && !disabled_mcps.iter().any(|item| item == id))
                .count();
            ui.row()
                .w_fill()
                .items_center()
                .justify_between()
                .children(|ui| {
                    ui.text(format!("MCP 服务 {enabled_count} / {}", mcp_servers.len()))
                        .text_size(13.0)
                        .font_medium();
                    if inspector_link_button(ui, "管理") {
                        goto = Some(Page::Settings);
                    }
                });
            if let Some(err) = &mcp_error {
                hint(ui, &format!("MCP 配置读取失败：{err}"));
            } else if mcp_servers.is_empty() {
                hint(ui, "还没有可用的 MCP 服务。到「设置 → MCP 服务」配置。");
            } else {
                ui.column().w_fill().gap(4).children(|ui| {
                    for (id, global_enabled) in &mcp_servers {
                        let mut enabled = !disabled_mcps.iter().any(|item| item == id);
                        ui.row().w_fill().items_center().gap(7).children(|ui| {
                            ui.icon(IconName::Server).size(13).text_color(t.accent);
                            ui.text(id).text_size(12.5).w_fill().truncate();
                            if !*global_enabled {
                                widgets::tag(ui, "全局已停用", t.muted_foreground);
                                let mut off = false;
                                ui.switch(&mut off, "")
                                    .aria_label(format!("在本会话启用 {id}"))
                                    .disabled(true);
                            } else if ui
                                .switch(&mut enabled, "")
                                .aria_label(format!("在本会话启用 {id}"))
                                .disabled(!has_session)
                                .changed()
                            {
                                toggle_mcp = Some((id.clone(), enabled));
                            }
                        });
                    }
                });
            }
            if !has_session && !mcp_servers.is_empty() {
                hint(ui, "发送消息创建会话后可在此按会话禁用 MCP。");
            }
        });

        // Project instructions card.
        ui.container(card_style(&t)).children(|ui| {
            ui.text(format!("项目指令 {}", context_files.len()))
                .text_size(13.0)
                .font_medium();
            if context_files.is_empty() {
                hint(ui, "未发现 AGENTS.md / CLAUDE.md。");
            } else {
                ui.column().w_fill().gap(4).children(|ui| {
                    for file in &context_files {
                        ui.row().w_fill().items_center().gap(7).children(|ui| {
                            ui.icon(IconName::FileText)
                                .size(13)
                                .text_color(t.muted_foreground);
                            ui.text(util::truncate_chars(&file.title, 30))
                                .text_size(12.5)
                                .w_fill()
                                .truncate();
                            if inspector_ghost_button(ui, "打开") {
                                open_file = Some(file.path.clone());
                            }
                        });
                    }
                });
            }
        });

        // Memory card.
        ui.container(card_style(&t)).children(|ui| {
            ui.row()
                .w_fill()
                .items_center()
                .justify_between()
                .children(|ui| {
                    ui.text(format!(
                        "记忆 {}",
                        user_entries.len() + project_entries.len()
                    ))
                    .text_size(13.0)
                    .font_medium();
                    if inspector_link_button(ui, "管理") {
                        goto = Some(Page::Memory);
                    }
                });
            if user_entries.is_empty() && project_entries.is_empty() {
                hint(
                    ui,
                    "还没有记忆。对智能体说“记住…”，或在记忆页添加主题文件。",
                );
            } else {
                ui.text(format!(
                    "用户记忆 {} 个文件 · 项目记忆 {} 个文件",
                    user_entries.len(),
                    project_entries.len()
                ))
                .text_size(12.0)
                .muted();
                for entry in user_entries.iter().chain(project_entries.iter()).take(2) {
                    let label = if entry.description.is_empty() {
                        entry.title.clone()
                    } else {
                        format!("{} — {}", entry.title, entry.description)
                    };
                    ui.text(format!("• {}", util::truncate_chars(&label, 72)))
                        .text_size(12.0)
                        .muted()
                        .line_clamp(2);
                }
            }
        });

        // System prompt card with collapsible sections.
        ui.container(card_style(&t)).children(|ui| {
            ui.row().w_fill().items_center().gap(6).children(|ui| {
                ui.text("系统提示词").text_size(13.0).font_medium();
                ui.spacer();
                if !prompt.is_empty() && inspector_link_button(ui, "复制全文") {
                    ui.copy_text(&prompt);
                    ui.toast("已复制系统提示词");
                }
            });
            let summary = if prompt.is_empty() {
                format!("{}模式", mode.label())
            } else {
                format!(
                    "{}模式 · 约 {} tokens",
                    mode.label(),
                    util::format_token_count(prompt_tokens)
                )
            };
            ui.text(summary).text_size(11.5).muted();
            if prompt.is_empty() {
                ui.text("（无系统提示词）").text_size(12.5).muted();
                hint(
                    ui,
                    "空白模式不发送系统提示词：技能、记忆、项目指令与会话目标都不进入上下文，模型只看到工具定义和对话本身。",
                );
                return;
            }
            if !mode.uses_mcp() {
                hint(ui, "PTC 模式不连接 MCP 服务，模型只有一个 shell 工具。");
            }
            ui.column().w_fill().gap(2).children(|ui| {
                for (title, body) in &sections {
                    let key = title.clone();
                    let open = expanded_sections.contains(&key);
                    let clicked = prompt_section_row(
                        ui,
                        &t,
                        title,
                        if title == "Environment" {
                            Some(display_path(&self.workspace))
                        } else {
                            None
                        },
                        open,
                    );
                    if clicked {
                        toggle_section = Some(key);
                    }
                    if open {
                        ui.container(Style::column().w_fill().pl(20).pr(6).pb(6))
                            .children(|ui| {
                                ui.text(body)
                                    .mono()
                                    .text_size(11.5)
                                    .line_height(18.0)
                                    .muted()
                                    .selectable()
                                    .w_fill();
                            });
                    }
                }
            });
            hint(
                ui,
                "每次运行都会重新读取提示词模板、技能、记忆与项目指令；这里的组装结果与下一次运行一致。",
            );
            hint(
                ui,
                "此处的系统提示词为完整组装结果（含基础提示词、技能、项目指令与 MCP）；上下文用量里的「基础提示词」只统计模板/环境/目标等基础部分。",
            );
        });

        if let Some(page) = goto {
            self.navigate(page);
        }
        if let Some(text) = draft {
            self.input = text;
            self.focus_composer = true;
            self.page = Page::Task;
        }
        if let Some((name, enabled)) = toggle_skill {
            self.set_session_skill_enabled(&name, enabled);
        }
        if let Some((id, enabled)) = toggle_mcp {
            self.set_session_mcp_enabled(&id, enabled);
        }
        if let Some(path) = open_file {
            if let Err(err) = open_with_system(&path.to_string_lossy()) {
                self.pending_toast = Some(format!("无法打开文件：{err}"));
            }
        }
        if let Some(section) = toggle_section {
            if !expanded_sections.remove(&section) {
                expanded_sections.insert(section);
            }
            self.prompt_sections_expanded = expanded_sections;
        }
    }
}

fn prompt_section_row(
    ui: &mut Ui,
    t: &Theme,
    title: &str,
    value: Option<String>,
    open: bool,
) -> bool {
    let (_, resp) = ui
        .container(
            Style::row()
                .w_fill()
                .h(30)
                .px(4)
                .gap(6)
                .items_center()
                .rounded(7)
                .bg(theme::transparent()),
        )
        .hover(|s| s.bg(t.muted))
        .children_with_response(|ui| {
            ui.icon(if open {
                IconName::ChevronDown
            } else {
                IconName::ChevronRight
            })
            .size(12)
            .text_color(t.muted_foreground);
            ui.text(title).text_size(12.5).font_medium();
            if let Some(value) = value {
                ui.spacer();
                ui.text(value).text_size(11.0).muted().truncate();
            }
        });
    if resp.hovered() {
        ui.set_cursor(CursorIcon::Pointer);
    }
    resp.clicked()
}

/// Splits the assembled system prompt into top-level sections for the Config tab.
fn split_prompt_sections(prompt: &str) -> Vec<(String, String)> {
    let mut sections: Vec<(String, String)> = Vec::new();
    let mut current: Option<String> = None;
    let mut buffer = String::new();
    let mut flush = |current: &mut Option<String>, buffer: &mut String| {
        let body = buffer.trim().to_string();
        if !body.is_empty() {
            let title = current.take().unwrap_or_else(|| "基础提示".to_string());
            sections.push((title, body));
        } else {
            *current = None;
        }
        buffer.clear();
    };
    for line in prompt.lines() {
        let trimmed = line.trim();
        let heading = if let Some(rest) = trimmed.strip_prefix("## ") {
            Some(rest.trim().to_string())
        } else if trimmed == "Working style:" {
            Some("Working style".to_string())
        } else if trimmed == "Reply style:" {
            Some("Reply style".to_string())
        } else {
            None
        };
        if let Some(title) = heading {
            flush(&mut current, &mut buffer);
            current = Some(title);
        } else {
            buffer.push_str(line);
            buffer.push('\n');
        }
    }
    flush(&mut current, &mut buffer);
    sections
}
