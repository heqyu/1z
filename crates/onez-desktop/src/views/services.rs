//! MCP connections, background service, data directories and about page.

use super::{setting_row, settings_card, settings_group_header};
use crate::app::{McpProbeState, OnezApp};
use crate::theme;
use crate::widgets;
use cpui::{IconName, Style, Ui};
use onez_core::mcp::{McpServerConfig, McpToolSummary};
use onez_core::paths::display_path;
use onez_core::util;

impl OnezApp {
    pub(super) fn settings_mcp(&mut self, ui: &mut Ui) {
        let t = ui.theme();
        let mcp_config = onez_core::mcp::load_codebuddy_config(&self.paths);
        let mcp_path = display_path(&mcp_config.path);
        let mcp_error = mcp_config.error.clone();
        let mcp_entries: Vec<(String, McpServerConfig)> =
            mcp_config.servers.into_iter().collect();
        let auto_probe: Vec<(String, McpServerConfig)> = mcp_entries
            .iter()
            .filter(|(_, cfg)| cfg.is_usable())
            .cloned()
            .collect();
        self.probe_mcp_servers(auto_probe, false);
        let auth_file = self.paths.mcp_auth_file();
        let rows: Vec<(String, McpServerConfig, Option<McpProbeState>, bool)> = mcp_entries
            .iter()
            .map(|(id, cfg)| {
                let probe = self.mcp_probe_state(id, cfg).cloned();
                let has_auth =
                    cfg.is_http() && onez_core::mcp::has_saved_token(&auth_file, &cfg.url);
                (id.clone(), cfg.clone(), probe, has_auth)
            })
            .collect();
        let expanded_mcps = self.mcp_expanded.clone();
        let has_supported = rows.iter().any(|(_, cfg, _, _)| cfg.is_supported());
        let mut open_mcp_config = false;
        let mut probe_all = false;
        let mut probe_one: Option<(String, McpServerConfig)> = None;
        let mut authorize_one: Option<(String, McpServerConfig, Option<String>)> = None;
        let mut cancel_auth_one: Option<(String, McpServerConfig)> = None;
        let mut clear_auth_one: Option<(String, McpServerConfig)> = None;
        let mut toggle_expand: Option<String> = None;

        ui.column().w_fill().gap(8).children(|ui| {
            settings_group_header(
                ui,
                "MCP 服务",
                &format!(
                    "直接复用 CodeBuddy 的 MCP 配置（{mcp_path}，支持 JSONC）；会话中可在右侧「配置 → MCP 服务」独立开关，会话级开启不受全局停用限制"
                ),
                |ui| {
                    ui.row().items_center().gap(8).children(|ui| {
                        if has_supported
                            && ui
                                .button("检测连通性")
                                .icon(IconName::Refresh)
                                .outline()
                                .small()
                                .tooltip("连接所有受支持的 MCP 服务并获取可用工具列表")
                                .clicked()
                        {
                            probe_all = true;
                        }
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
                    });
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
            } else if rows.is_empty() {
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
            for (id, cfg, probe, has_auth) in &rows {
                let icon_color = match probe {
                    Some(McpProbeState::Ready { tools, .. }) if !tools.is_empty() => t.success,
                    Some(McpProbeState::Ready { .. })
                    | Some(McpProbeState::AuthRequired { .. }) => t.warning,
                    Some(McpProbeState::Failed { .. }) => t.danger,
                    _ => t.accent,
                };
                ui.container(
                    Style::column()
                        .w_fill()
                        .gap(8)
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
                                .bg(theme::soft(&t, icon_color))
                                .center(),
                        )
                        .children(|ui| {
                            ui.icon(IconName::Server)
                                .size(16)
                                .text_color(icon_color);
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
                                        widgets::tag(ui, "默认启用", t.success);
                                    } else {
                                        widgets::tag(ui, "默认停用", t.muted_foreground);
                                    }
                                    match probe {
                                        Some(McpProbeState::Probing) => {
                                            ui.spinner().size(12);
                                            widgets::tag(ui, "检测中", t.muted_foreground);
                                        }
                                        Some(McpProbeState::Ready { tools, latency_ms }) => {
                                            if tools.is_empty() {
                                                widgets::tag(ui, "已连通 · 0 工具", t.warning);
                                            } else {
                                                widgets::tag(
                                                    ui,
                                                    &format!("已连通 · {} 工具", tools.len()),
                                                    t.success,
                                                );
                                            }
                                            ui.text(format!("{latency_ms} ms"))
                                                .text_size(11.0)
                                                .muted();
                                        }
                                        Some(McpProbeState::AuthRequired { .. }) => {
                                            widgets::tag(ui, "需授权", t.warning);
                                        }
                                        Some(McpProbeState::Authorizing { .. }) => {
                                            ui.spinner().size(12);
                                            widgets::tag(ui, "等待授权", t.accent);
                                        }
                                        Some(McpProbeState::Failed { .. }) => {
                                            widgets::tag(ui, "未连通", t.danger);
                                        }
                                        None => {}
                                    }
                                }
                                ui.spacer();
                                if cfg.is_supported() {
                                    match probe {
                                        Some(McpProbeState::AuthRequired {
                                            resource_metadata,
                                            ..
                                        }) => {
                                            if ui
                                                .button("授权登录")
                                                .icon(IconName::ExternalLink)
                                                .primary()
                                                .small()
                                                .aria_label(format!("授权登录 MCP {id}"))
                                                .tooltip("在浏览器完成 OAuth 2.0 授权并自动保存令牌")
                                                .clicked()
                                            {
                                                authorize_one = Some((
                                                    id.clone(),
                                                    cfg.clone(),
                                                    resource_metadata.clone(),
                                                ));
                                            }
                                        }
                                        Some(McpProbeState::Authorizing { .. }) => {
                                            if ui
                                                .button("取消授权")
                                                .icon(IconName::Close)
                                                .ghost()
                                                .small()
                                                .aria_label(format!("取消授权 MCP {id}"))
                                                .clicked()
                                            {
                                                cancel_auth_one = Some((id.clone(), cfg.clone()));
                                            }
                                        }
                                        _ => {
                                            if *has_auth
                                                && ui
                                                    .button("清除授权")
                                                    .ghost()
                                                    .small()
                                                    .aria_label(format!("清除授权 MCP {id}"))
                                                    .tooltip("移除本地保存的 OAuth 访问令牌与刷新令牌")
                                                    .clicked()
                                            {
                                                clear_auth_one = Some((id.clone(), cfg.clone()));
                                            }
                                            let is_probing =
                                                matches!(probe, Some(McpProbeState::Probing));
                                            let label =
                                                if probe.is_some() { "重新检测" } else { "检测" };
                                            if ui
                                                .button(label)
                                                .icon(IconName::Refresh)
                                                .ghost()
                                                .small()
                                                .aria_label(format!("检测 MCP {id}"))
                                                .tooltip("连接该服务并获取可用工具列表")
                                                .disabled(is_probing)
                                                .clicked()
                                            {
                                                probe_one = Some((id.clone(), cfg.clone()));
                                            }
                                        }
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

                    // Live probe output: available tools, OAuth prompt, or failure reason.
                    match probe {
                        Some(McpProbeState::Probing) => {
                            ui.container(Style::row().w_fill().pl(42).gap(6).items_center())
                                .children(|ui| {
                                    ui.text("正在连接并获取可用工具列表…")
                                        .text_size(12.0)
                                        .muted();
                                });
                        }
                        Some(McpProbeState::AuthRequired { error, .. }) => {
                            ui.container(
                                Style::column()
                                    .w_fill()
                                    .gap(4)
                                    .bg(theme::soft(&t, t.warning))
                                    .border(1, t.warning.mix(t.surface, 0.65))
                                    .rounded(8)
                                    .px(10)
                                    .py(8),
                            )
                            .children(|ui| {
                                ui.text("该服务启用了 OAuth 2.0 统一认证，点击「授权登录」在浏览器完成授权后将自动保存并续期令牌。")
                                    .text_size(12.0)
                                    .text_color(t.foreground)
                                    .w_fill();
                                ui.text(error)
                                    .text_size(11.5)
                                    .muted()
                                    .w_fill()
                                    .selectable();
                            });
                        }
                        Some(McpProbeState::Authorizing { authorize_url }) => {
                            ui.container(
                                Style::column()
                                    .w_fill()
                                    .gap(6)
                                    .bg(t.muted)
                                    .rounded(8)
                                    .px(10)
                                    .py(8),
                            )
                            .children(|ui| {
                                ui.row().w_fill().items_center().justify_between().children(|ui| {
                                    ui.text("已拉起浏览器授权页，请在浏览器中完成登录并同意授权…")
                                        .text_size(12.0)
                                        .text_color(t.foreground);
                                    if let Some(url) = authorize_url {
                                        if ui
                                            .button("复制授权链接")
                                            .icon(IconName::Copy)
                                            .ghost()
                                            .small()
                                            .clicked()
                                        {
                                            ui.copy_text(url);
                                            ui.toast("已复制 OAuth 授权链接");
                                        }
                                    }
                                });
                            });
                        }
                        Some(McpProbeState::Failed { error, .. }) => {
                            ui.container(
                                Style::column()
                                    .w_fill()
                                    .bg(theme::soft(&t, t.danger))
                                    .border(1, t.danger.mix(t.surface, 0.7))
                                    .rounded(8)
                                    .px(10)
                                    .py(8),
                            )
                            .children(|ui| {
                                ui.text(format!("连接失败：{error}"))
                                    .text_size(12.0)
                                    .text_color(t.danger)
                                    .w_fill()
                                    .selectable();
                            });
                        }
                        Some(McpProbeState::Ready { tools, .. }) => {
                            if tools.is_empty() {
                                ui.container(Style::row().w_fill().pl(42))
                                    .children(|ui| {
                                        ui.text("已连通，但该服务未返回可用工具。")
                                            .text_size(12.0)
                                            .muted();
                                    });
                            } else {
                                let expanded = expanded_mcps.contains(id);
                                render_settings_mcp_tools(ui, &t, tools, expanded, || {
                                    toggle_expand = Some(id.clone());
                                });
                            }
                        }
                        None => {}
                    }
                });
            }
        });

        if probe_all {
            let all_supported: Vec<(String, McpServerConfig)> = rows
                .into_iter()
                .filter_map(|(id, cfg, _, _)| cfg.is_supported().then_some((id, cfg)))
                .collect();
            self.probe_mcp_servers(all_supported, true);
        } else if let Some((id, cfg)) = probe_one {
            self.probe_mcp_servers(vec![(id, cfg)], true);
        }
        if let Some((id, cfg, resource_metadata)) = authorize_one {
            self.start_mcp_oauth(&id, cfg, resource_metadata);
        }
        if let Some((id, cfg)) = cancel_auth_one {
            self.cancel_mcp_oauth(&id, cfg);
        }
        if let Some((id, cfg)) = clear_auth_one {
            self.clear_mcp_oauth(&id, cfg);
        }
        if let Some(id) = toggle_expand {
            if !self.mcp_expanded.remove(&id) {
                self.mcp_expanded.insert(id);
            }
        }
        if open_mcp_config {
            match self.paths.ensure_codebuddy_mcp_file() {
                Ok(path) => {
                    if let Err(err) = crate::inspector::open_path_with_editor(
                        &self.config.editor_command,
                        &path,
                    ) {
                        self.pending_toast = Some(format!("无法打开 MCP 配置：{err}"));
                    }
                }
                Err(err) => {
                    self.pending_toast = Some(format!("无法创建 MCP 配置：{err}"));
                }
            }
        }
    }

    pub(super) fn settings_daemon(&mut self, ui: &mut Ui) {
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
                "独立进程运行 Agent；重启会中断正在运行的任务",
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

    pub(super) fn settings_data(&mut self, ui: &mut Ui) {
        let t = ui.theme();
        let paths = self.paths.clone();
        let workspace = self.workspace.clone();
        settings_card(ui, &t, "数据位置", |ui| {
            setting_row(
                ui,
                &t,
                "应用目录",
                "配置 config.json、会话与用户记忆",
                |ui| {
                    ui.text(display_path(&paths.home))
                        .text_sm()
                        .muted()
                        .mono()
                        .truncate();
                },
            );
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
            setting_row(
                ui,
                &t,
                "项目技能",
                "当前工作区的 SKILL.md 技能目录",
                |ui| {
                    ui.text(display_path(&workspace.join(".agents").join("skills")))
                        .text_sm()
                        .muted()
                        .mono()
                        .truncate();
                },
            );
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

    pub(super) fn settings_about(&mut self, ui: &mut Ui) {
        let t = ui.theme();
        settings_card(ui, &t, "关于", |ui| {
            setting_row(ui, &t, "版本与内核", "1z 桌面智能体 IDE", |ui| {
                ui.text(format!("1z v{} · pi-rust · CPUI", theme::APP_VERSION))
                    .text_sm()
                    .muted();
            });
        });
    }
}

fn render_settings_mcp_tools(
    ui: &mut Ui,
    t: &cpui::Theme,
    tools: &[McpToolSummary],
    expanded: bool,
    mut on_toggle: impl FnMut(),
) {
    const COLLAPSED_LIMIT: usize = 10;
    let shown = if expanded {
        tools.len()
    } else {
        tools.len().min(COLLAPSED_LIMIT)
    };
    ui.container(
        Style::column()
            .w_fill()
            .gap(6)
            .bg(t.muted)
            .rounded(9)
            .px(11)
            .py(9),
    )
    .children(|ui| {
        ui.row()
            .w_fill()
            .items_center()
            .justify_between()
            .children(|ui| {
                ui.text(format!("可用工具（{}）", tools.len()))
                    .text_size(12.0)
                    .font_medium()
                    .text_color(t.foreground);
                if tools.len() > COLLAPSED_LIMIT {
                    let label = if expanded {
                        "收起".to_string()
                    } else {
                        format!("展开全部（{}）", tools.len())
                    };
                    if ui.button(&label).ghost().small().clicked() {
                        on_toggle();
                    }
                }
            });
        ui.column().w_fill().gap(4).children(|ui| {
            for tool in &tools[..shown] {
                let (_, row) = ui
                    .container(Style::row().w_fill().gap(10).items_baseline())
                    .children_with_response(|ui| {
                        ui.text(&tool.name)
                            .mono()
                            .text_size(12.0)
                            .font_medium()
                            .text_color(t.foreground)
                            .selectable();
                        if !tool.description.is_empty() {
                            ui.text(util::truncate_chars(&tool.description, 100))
                                .text_size(11.5)
                                .muted()
                                .w_fill()
                                .truncate();
                        }
                    });
                let tip = if tool.description.is_empty() {
                    tool.full_name.clone()
                } else {
                    format!("{}\n{}", tool.full_name, tool.description)
                };
                ui.tooltip(&row, tip);
            }
        });
    });
}
