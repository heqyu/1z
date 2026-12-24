//! Session configuration, toggles and assembled prompt preview.

use super::editor::open_path_with_editor;
use super::{card_style, hint, inspector_ghost_button, inspector_link_button};
use crate::app::{McpProbeState, OnezApp, Page, SettingsSection};
use crate::theme;
use crate::widgets;
use cpui::{CursorIcon, IconName, Style, Theme, Ui};
use onez_core::agent::PromptOptions;
use onez_core::mcp::{McpServerConfig, McpToolSummary};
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
        let mcp_overrides = self
            .session
            .as_ref()
            .map(|session| session.mcp_overrides.clone())
            .unwrap_or_default();
        let disabled_skills = self
            .session
            .as_ref()
            .map(|session| session.disabled_skills.clone())
            .unwrap_or_default();
        let mcp_config = onez_core::mcp::load_codebuddy_config(&self.paths);
        let active_mcp = mcp_config.active_servers(&mcp_overrides);
        let mcp_error = mcp_config.error.clone();
        let mcp_servers: Vec<(String, McpServerConfig)> = mcp_config
            .servers
            .iter()
            .filter(|(_, cfg)| cfg.is_supported())
            .map(|(id, cfg)| (id.clone(), cfg.clone()))
            .collect();
        let auto_probe: Vec<(String, McpServerConfig)> = mcp_servers
            .iter()
            .filter(|(id, _)| mcp_config.server_enabled(id, &mcp_overrides))
            .cloned()
            .collect();
        self.probe_mcp_servers(auto_probe, false);
        let mcp_rows: Vec<(String, McpServerConfig, bool, Option<McpProbeState>)> = mcp_servers
            .iter()
            .map(|(id, cfg)| {
                let enabled = mcp_config.server_enabled(id, &mcp_overrides);
                let probe = self.mcp_probe_state(id, cfg).cloned();
                (id.clone(), cfg.clone(), enabled, probe)
            })
            .collect();
        let expanded_mcps = self.mcp_expanded.clone();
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
        // The per-session context is built once at session start; show the persisted message when
        // the open session has one, otherwise preview what a new session would get.
        let session_context = self.session.as_ref().and_then(|session| {
            session
                .messages
                .iter()
                .find_map(onez_core::compact::session_context_text)
        });
        let session_context = Some(session_context.unwrap_or_else(|| {
            onez_core::agent::build_session_context_for(
                &self.paths,
                &self.workspace,
                session_id.as_deref().unwrap_or(""),
                mode,
                false,
            )
        }));
        let mut expanded_sections = self.prompt_sections_expanded.clone();

        let mut goto: Option<Page> = None;
        let mut goto_mcp_settings = false;
        let mut draft: Option<String> = None;
        let mut toggle_skill: Option<(String, bool)> = None;
        let mut toggle_mcp: Option<(String, bool)> = None;
        let mut toggle_mcp_expand: Option<String> = None;
        let mut reprobe_all_mcp = false;
        let mut reprobe_one_mcp: Option<(String, McpServerConfig)> = None;
        let mut authorize_mcp: Option<(String, McpServerConfig, Option<String>)> = None;
        let mut cancel_auth_mcp: Option<(String, McpServerConfig)> = None;
        let mut open_file: Option<PathBuf> = None;
        let mut open_review_templates_dir = false;
        let mut apply_review_template: Option<String> = None;
        let mut clear_review_rules = false;
        let mut toggle_section: Option<String> = None;

        let review_rules_path = onez_core::paths::AppPaths::project_review_rules_file(&self.workspace);
        let review_rules = onez_core::subagent::load_project_review_rules(&self.workspace);
        let review_templates = onez_core::subagent::list_review_rule_templates(&self.paths);
        if !review_templates
            .iter()
            .any(|item| item.id == self.selected_review_template)
        {
            if let Some(first) = review_templates.first() {
                self.selected_review_template = first.id.clone();
            }
        }
        let mut selected_review_template = self.selected_review_template.clone();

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
            let enabled_count = mcp_rows.iter().filter(|(_, _, enabled, _)| *enabled).count();
            ui.row()
                .w_fill()
                .items_center()
                .justify_between()
                .children(|ui| {
                    ui.text(format!("MCP 服务 {enabled_count} / {}", mcp_rows.len()))
                        .text_size(13.0)
                        .font_medium();
                    ui.row().items_center().gap(10).children(|ui| {
                        if enabled_count > 0 && inspector_link_button(ui, "检测") {
                            reprobe_all_mcp = true;
                        }
                        if inspector_link_button(ui, "管理") {
                            goto_mcp_settings = true;
                        }
                    });
                });
            if let Some(err) = &mcp_error {
                hint(ui, &format!("MCP 配置读取失败：{err}"));
            } else if mcp_rows.is_empty() {
                hint(ui, "还没有可用的 MCP 服务。到「设置 → MCP 服务」配置。");
            } else {
                ui.column().w_fill().gap(8).children(|ui| {
                    for (id, cfg, enabled, probe) in &mcp_rows {
                        let mut on = *enabled;
                        let icon_color = if !*enabled {
                            t.muted_foreground
                        } else {
                            match probe {
                                Some(McpProbeState::Ready { tools, .. }) if !tools.is_empty() => {
                                    t.success
                                }
                                Some(McpProbeState::Ready { .. })
                                | Some(McpProbeState::AuthRequired { .. }) => t.warning,
                                Some(McpProbeState::Failed { .. }) => t.danger,
                                _ => t.accent,
                            }
                        };
                        ui.column().w_fill().gap(4).children(|ui| {
                            ui.row().w_fill().items_center().gap(7).children(|ui| {
                                ui.icon(IconName::Server).size(13).text_color(icon_color);
                                ui.text(id).text_size(12.5).w_fill().truncate();
                                if *enabled {
                                    match probe {
                                        None | Some(McpProbeState::Probing) => {
                                            ui.spinner().size(11);
                                            widgets::tag(ui, "检测中", t.muted_foreground);
                                        }
                                        Some(McpProbeState::Ready { tools, .. }) => {
                                            if tools.is_empty() {
                                                widgets::tag(ui, "0 工具", t.warning);
                                            } else {
                                                widgets::tag(
                                                    ui,
                                                    &format!("{} 工具", tools.len()),
                                                    t.success,
                                                );
                                            }
                                        }
                                        Some(McpProbeState::AuthRequired { .. }) => {
                                            widgets::tag(ui, "需授权", t.warning);
                                        }
                                        Some(McpProbeState::Authorizing { .. }) => {
                                            ui.spinner().size(11);
                                            widgets::tag(ui, "授权中", t.accent);
                                        }
                                        Some(McpProbeState::Failed { .. }) => {
                                            widgets::tag(ui, "未连通", t.danger);
                                        }
                                    }
                                }
                                if ui
                                    .switch(&mut on, "")
                                    .aria_label(format!("在本会话启用 {id}"))
                                    .changed()
                                {
                                    toggle_mcp = Some((id.clone(), on));
                                }
                            });
                            if *enabled {
                                match probe {
                                    Some(McpProbeState::Ready { tools, latency_ms }) => {
                                        if tools.is_empty() {
                                            ui.container(Style::column().w_fill().pl(20))
                                                .children(|ui| {
                                                    ui.text(format!(
                                                        "已连通（{latency_ms} ms），未返回可用工具"
                                                    ))
                                                    .text_size(11.5)
                                                    .muted();
                                                });
                                        } else {
                                            let expanded = expanded_mcps.contains(id);
                                            render_mcp_tools_compact(
                                                ui,
                                                &t,
                                                tools,
                                                *latency_ms,
                                                expanded,
                                                || toggle_mcp_expand = Some(id.clone()),
                                            );
                                        }
                                    }
                                    Some(McpProbeState::AuthRequired {
                                        error,
                                        resource_metadata,
                                        ..
                                    }) => {
                                        ui.container(Style::column().w_fill().pl(20).gap(4))
                                            .children(|ui| {
                                                ui.text("该服务需要 OAuth 授权登录，点击下方按钮在浏览器完成授权。")
                                                    .text_size(11.5)
                                                    .text_color(t.warning)
                                                    .w_fill();
                                                ui.text(util::truncate_chars(error, 140))
                                                    .text_size(11.0)
                                                    .muted()
                                                    .w_fill()
                                                    .selectable();
                                                ui.row().items_center().gap(8).children(|ui| {
                                                    if ui
                                                        .button("授权登录")
                                                        .icon(IconName::ExternalLink)
                                                        .primary()
                                                        .small()
                                                        .aria_label(format!("授权登录 MCP {id}"))
                                                        .clicked()
                                                    {
                                                        authorize_mcp = Some((
                                                            id.clone(),
                                                            cfg.clone(),
                                                            resource_metadata.clone(),
                                                        ));
                                                    }
                                                    if inspector_link_button(ui, "重试") {
                                                        reprobe_one_mcp =
                                                            Some((id.clone(), cfg.clone()));
                                                    }
                                                });
                                            });
                                    }
                                    Some(McpProbeState::Authorizing { authorize_url }) => {
                                        ui.container(Style::column().w_fill().pl(20).gap(4))
                                            .children(|ui| {
                                                ui.text("已打开浏览器授权页，请在浏览器中完成登录…")
                                                    .text_size(11.5)
                                                    .muted()
                                                    .w_fill();
                                                ui.row().items_center().gap(8).children(|ui| {
                                                    if let Some(url) = authorize_url {
                                                        if inspector_link_button(ui, "复制链接") {
                                                            ui.copy_text(url);
                                                            ui.toast("已复制 OAuth 授权链接");
                                                        }
                                                    }
                                                    if inspector_link_button(ui, "取消") {
                                                        cancel_auth_mcp =
                                                            Some((id.clone(), cfg.clone()));
                                                    }
                                                });
                                            });
                                    }
                                    Some(McpProbeState::Failed { error, .. }) => {
                                        ui.container(Style::column().w_fill().pl(20).gap(3))
                                            .children(|ui| {
                                                ui.text(util::truncate_chars(error, 160))
                                                    .text_size(11.5)
                                                    .text_color(t.danger)
                                                    .w_fill()
                                                    .selectable();
                                                ui.row().items_center().gap(6).children(|ui| {
                                                    if inspector_link_button(ui, "重试") {
                                                        reprobe_one_mcp =
                                                            Some((id.clone(), cfg.clone()));
                                                    }
                                                });
                                            });
                                    }
                                    None | Some(McpProbeState::Probing) => {}
                                }
                            }
                        });
                    }
                });
            }
        });

        // Project instructions card.
        ui.container(card_style(&t)).children(|ui| {
            ui.text(format!("项目指令 {}", context_files.len()))
                .text_size(13.0)
                .font_medium();
            if context_files.is_empty() {
                hint(ui, "未发现 AGENTS.md。");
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

        // Per-project code review rules card.
        ui.container(card_style(&t)).children(|ui| {
            ui.row()
                .w_fill()
                .items_center()
                .justify_between()
                .children(|ui| {
                    ui.row().items_center().gap(6).children(|ui| {
                        ui.text("代码审查规则").text_size(13.0).font_medium();
                        ui.text(if review_rules.is_some() {
                            "已配置"
                        } else {
                            "未配置"
                        })
                        .text_size(11.0)
                        .muted();
                    });
                    if inspector_link_button(ui, "模板目录") {
                        open_review_templates_dir = true;
                    }
                });
            if let Some(rules) = &review_rules {
                ui.row().w_fill().items_center().gap(6).children(|ui| {
                    ui.icon(IconName::FileText)
                        .size(13)
                        .text_color(t.muted_foreground);
                    ui.text(".1z/review.md")
                        .text_size(12.5)
                        .mono()
                        .w_fill()
                        .truncate();
                    if inspector_ghost_button(ui, "编辑") {
                        open_file = Some(review_rules_path.clone());
                    }
                    if inspector_ghost_button(ui, "清除") {
                        clear_review_rules = true;
                    }
                });
                let preview: String = rules
                    .lines()
                    .map(str::trim)
                    .filter(|line| !line.is_empty())
                    .take(2)
                    .collect::<Vec<_>>()
                    .join(" · ");
                if !preview.is_empty() {
                    ui.text(util::truncate_chars(&preview, 110))
                        .text_size(11.5)
                        .muted()
                        .line_clamp(2);
                }
            } else {
                hint(
                    ui,
                    "未配置项目审查规则。从模板加载到 .1z/review.md 后，review 子智能体将自动遵循。",
                );
            }
            if !review_templates.is_empty() {
                let template_options: Vec<(String, String)> = review_templates
                    .iter()
                    .map(|item| {
                        let label = if item.is_user {
                            format!("{} [自定义]", item.title)
                        } else {
                            item.title.clone()
                        };
                        (item.id.clone(), label)
                    })
                    .collect();
                ui.row().w_fill().items_center().gap(6).children(|ui| {
                    ui.select(&mut selected_review_template, &template_options)
                        .w_fill();
                    let action_label = if review_rules.is_some() {
                        "覆盖加载"
                    } else {
                        "加载模板"
                    };
                    if ui.button(action_label).outline().small().clicked() {
                        apply_review_template = Some(selected_review_template.clone());
                    }
                });
                if let Some(current) = review_templates
                    .iter()
                    .find(|item| item.id == selected_review_template)
                {
                    if !current.description.is_empty() {
                        hint(ui, &current.description);
                    }
                }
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
                "模板与用户级指令在每次运行时重新读取；项目路径、git 基线、项目指令、记忆与技能固定在会话开始时生成的「会话上下文」里。",
            );
            hint(
                ui,
                "上下文用量里的「基础提示词」只统计系统提示词与工具定义。",
            );
        });

        // Session context card: the state fixed when the session started.
        if let Some(context) = session_context.filter(|context| !context.trim().is_empty()) {
            let context_tokens = util::estimate_tokens(&context);
            ui.container(card_style(&t)).children(|ui| {
                ui.row().w_fill().items_center().gap(6).children(|ui| {
                    ui.text("会话上下文").text_size(13.0).font_medium();
                    ui.spacer();
                    if inspector_link_button(ui, "复制全文") {
                        ui.copy_text(&context);
                        ui.toast("已复制会话上下文");
                    }
                });
                ui.text(format!(
                    "固定在会话开始时 · 约 {} tokens",
                    util::format_token_count(context_tokens)
                ))
                .text_size(11.5)
                .muted();
                let sections = split_context_sections(&context);
                ui.column().w_fill().gap(2).children(|ui| {
                    for (title, body) in &sections {
                        let key = format!("ctx:{title}");
                        let open = expanded_sections.contains(&key);
                        let clicked = prompt_section_row(ui, &t, title, None, open);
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
                    "会话上下文作为首条消息随对话保存，后续轮次复用同一份内容，不随磁盘上的文件变化。",
                );
            });
        }

        if goto_mcp_settings {
            self.settings_section = SettingsSection::Mcp;
            self.navigate(Page::Settings);
        } else if let Some(page) = goto {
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
        if let Some(id) = toggle_mcp_expand {
            if !self.mcp_expanded.remove(&id) {
                self.mcp_expanded.insert(id);
            }
        }
        if reprobe_all_mcp {
            let enabled: Vec<(String, McpServerConfig)> = mcp_rows
                .into_iter()
                .filter_map(|(id, cfg, enabled, _)| enabled.then_some((id, cfg)))
                .collect();
            self.probe_mcp_servers(enabled, true);
        }
        if let Some((id, cfg)) = reprobe_one_mcp {
            self.probe_mcp_servers(vec![(id, cfg)], true);
        }
        if let Some((id, cfg, resource_metadata)) = authorize_mcp {
            self.start_mcp_oauth(&id, cfg, resource_metadata);
        }
        if let Some((id, cfg)) = cancel_auth_mcp {
            self.cancel_mcp_oauth(&id, cfg);
        }
        self.selected_review_template = selected_review_template;
        if let Some(template_id) = apply_review_template {
            if let Err(err) = self.apply_review_rule_template(&template_id) {
                self.pending_toast = Some(format!("无法加载审查模板：{err}"));
            }
        }
        if clear_review_rules {
            if let Err(err) = self.clear_review_rules() {
                self.pending_toast = Some(format!("无法清除审查规则：{err}"));
            }
        }
        if open_review_templates_dir {
            let dir = self.paths.user_review_templates_dir();
            if let Err(err) = std::fs::create_dir_all(&dir) {
                self.pending_toast = Some(format!("无法创建模板目录：{err}"));
            } else if let Err(err) = open_path_with_editor(&self.config.editor_command, &dir) {
                self.pending_toast = Some(format!("无法打开模板目录：{err}"));
            }
        }
        if let Some(path) = open_file {
            if let Err(err) = open_path_with_editor(&self.config.editor_command, &path) {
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

fn render_mcp_tools_compact(
    ui: &mut Ui,
    t: &Theme,
    tools: &[McpToolSummary],
    latency_ms: u64,
    expanded: bool,
    mut on_toggle: impl FnMut(),
) {
    const PREVIEW_LIMIT: usize = 6;
    ui.container(Style::column().w_fill().pl(20).gap(4))
        .children(|ui| {
            if !expanded {
                ui.flow().w_fill().gap(4).children(|ui| {
                    for tool in tools.iter().take(PREVIEW_LIMIT) {
                        let (_, chip) = ui
                            .container(
                                Style::row()
                                    .px(6)
                                    .py(2)
                                    .rounded(5)
                                    .bg(t.muted)
                                    .items_center(),
                            )
                            .children_with_response(|ui| {
                                ui.text(&tool.name)
                                    .mono()
                                    .text_size(11.0)
                                    .text_color(t.foreground);
                            });
                        let tip = if tool.description.is_empty() {
                            tool.full_name.clone()
                        } else {
                            format!("{}\n{}", tool.full_name, tool.description)
                        };
                        ui.tooltip(&chip, tip);
                    }
                });
                ui.row().w_fill().items_center().gap(8).children(|ui| {
                    let toggle_label = if tools.len() > PREVIEW_LIMIT {
                        format!("展开全部（+{}）", tools.len() - PREVIEW_LIMIT)
                    } else {
                        "查看说明".to_string()
                    };
                    if inspector_link_button(ui, &toggle_label) {
                        on_toggle();
                    }
                    ui.text(format!("{latency_ms} ms")).text_size(11.0).muted();
                });
            } else {
                ui.container(
                    Style::column()
                        .w_fill()
                        .gap(5)
                        .bg(t.muted)
                        .rounded(7)
                        .px(8)
                        .py(6),
                )
                .children(|ui| {
                    for tool in tools {
                        ui.column().w_fill().gap(1).children(|ui| {
                            ui.text(&tool.name)
                                .mono()
                                .text_size(11.5)
                                .font_medium()
                                .text_color(t.foreground)
                                .selectable();
                            if !tool.description.is_empty() {
                                ui.text(&tool.description)
                                    .text_size(11.0)
                                    .muted()
                                    .line_clamp(2)
                                    .w_fill();
                            }
                        });
                    }
                });
                ui.row().w_fill().items_center().gap(8).children(|ui| {
                    if inspector_link_button(ui, "收起") {
                        on_toggle();
                    }
                    ui.text(format!("共 {} 个工具 · {latency_ms} ms", tools.len()))
                        .text_size(11.0)
                        .muted();
                });
            }
        });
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

/// Splits the session context message into its `###` subsections for the Config tab.
fn split_context_sections(context: &str) -> Vec<(String, String)> {
    let mut sections: Vec<(String, String)> = Vec::new();
    let mut current: Option<String> = None;
    let mut buffer = String::new();
    for line in context.lines() {
        let trimmed = line.trim();
        let heading = trimmed
            .strip_prefix("### ")
            .or_else(|| trimmed.strip_prefix("## "));
        if let Some(rest) = heading {
            if let Some(title) = current.take() {
                let body = buffer.trim().to_string();
                if !body.is_empty() {
                    sections.push((title, body));
                }
            }
            buffer.clear();
            current = Some(rest.trim().to_string());
        } else {
            buffer.push_str(line);
            buffer.push('\n');
        }
    }
    if let Some(title) = current {
        let body = buffer.trim().to_string();
        if !body.is_empty() {
            sections.push((title, body));
        }
    }
    sections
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
