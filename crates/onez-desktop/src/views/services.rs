//! MCP connections, background service, data directories and about page.

use super::{setting_row, settings_card, settings_group_header};
use crate::app::OnezApp;
use crate::theme;
use crate::widgets;
use cpui::{IconName, Style, Ui};
use onez_core::paths::display_path;
use onez_core::util;

impl OnezApp {
    pub(super) fn settings_mcp(&mut self, ui: &mut Ui) {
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
