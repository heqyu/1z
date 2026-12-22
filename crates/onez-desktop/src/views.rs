//! Settings navigation, dialog dispatch and common settings controls.

mod dialogs;
mod memory_page;
mod preferences;
mod providers;
mod services;
mod skills;

use crate::app::{OnezApp, SettingsSection};
use crate::theme;
use cpui::{IconName, Style, Theme, Ui};
use onez_core::util;

impl OnezApp {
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
            SettingsSection::Modes => self.settings_modes(ui),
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
        if let Err(err) = crate::inspector::open_path_with_editor(&self.config.editor_command, &path)
        {
            self.pending_toast = Some(format!("无法打开设置文件：{err}"));
        }
    }

    pub(crate) fn render_dialogs(&mut self, ui: &mut Ui) {
        self.skill_dialog(ui);
        self.provider_dialog(ui);
        self.rename_session_dialog(ui);
        self.rewind_dialog(ui);
        self.rollback_dialog(ui);
        self.delete_dialogs(ui);
        self.restart_daemon_dialog(ui);
        self.restart_client_dialog(ui);
    }
}

/// Section heading with a title, an optional description and an optional trailing action.
fn settings_group_header(
    ui: &mut Ui,
    title: &str,
    description: &str,
    action: impl FnOnce(&mut Ui),
) {
    ui.row()
        .w_fill()
        .justify_between()
        .items_center()
        .children(|ui| {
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
