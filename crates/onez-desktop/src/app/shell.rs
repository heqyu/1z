//! CPUI window layout, global shortcuts, appearance and frame lifecycle.

use super::{parse_shortcut_text, OnezApp, Page};
use crate::widgets;
use crate::workspace_badge;
use cpui::{App, Appearance, IconName, Key, Style, Ui, Window};
use onez_core::config::{AppearancePref, PresetLevel};
use onez_core::session::SessionSummary;
use onez_core::skills::SkillScope;
use onez_core::util;
use onez_core::WorkMode;
use std::path::PathBuf;

impl OnezApp {
    pub fn toggle_appearance(&mut self, ui: &mut Ui) {
        let pref = if ui.theme().is_dark() {
            AppearancePref::Light
        } else {
            AppearancePref::Dark
        };
        self.set_appearance_pref(ui, pref);
    }

    pub fn set_appearance_pref(&mut self, ui: &mut Ui, pref: AppearancePref) {
        self.config.appearance = pref;
        self.save_config();
        ui.set_appearance(match pref {
            AppearancePref::System => Appearance::System,
            AppearancePref::Light => Appearance::Light,
            AppearancePref::Dark => Appearance::Dark,
        });
    }

    fn render_shell(&mut self, ui: &mut Ui) {
        let show_inspector = self.inspector_open && self.page == Page::Task;
        ui.row().fill().children(|ui| {
            if !self.sidebar_collapsed {
                let before = self.sidebar_target_width();
                let mut width = before;
                ui.resizable(&mut width)
                    .min(crate::inspector::SIDEBAR_MIN_WIDTH)
                    .max(crate::inspector::SIDEBAR_MAX_WIDTH)
                    .min_rest(crate::inspector::SIDEBAR_MIN_REST_WIDTH)
                    .first(|ui| self.sidebar(ui))
                    .second(|ui| {
                        ui.container(Style::column().fill()).children(|ui| {
                            self.main_area(ui, show_inspector);
                        });
                    });
                if (width - before).abs() > 0.5 {
                    self.sidebar_width = Some(width);
                    self.sidebar_width_dirty = true;
                }
                if self.sidebar_width_dirty && !ui.input().down {
                    self.sidebar_width_dirty = false;
                    if let Some(width) = self.sidebar_width {
                        self.config.sidebar_width = Some(width.round() as u32);
                        self.save_config();
                    }
                }
            } else {
                self.main_area(ui, show_inspector);
            }
        });
    }

    fn main_area(&mut self, ui: &mut Ui, show_inspector: bool) {
        if show_inspector {
            let before = self.inspector_target_width();
            let mut width = before;
            ui.resizable(&mut width)
                .size_second()
                .min(crate::inspector::INSPECTOR_MIN_WIDTH)
                .max(crate::inspector::INSPECTOR_MAX_WIDTH)
                .min_rest(crate::inspector::INSPECTOR_MIN_REST_WIDTH)
                .first(|ui| self.conversation_pane(ui))
                .second(|ui| self.inspector(ui));
            if (width - before).abs() > 0.5 {
                self.inspector_width = Some(width);
                self.inspector_width_dirty = true;
            }
            if self.inspector_width_dirty && !ui.input().down {
                self.inspector_width_dirty = false;
                if let Some(width) = self.inspector_width {
                    self.config.inspector_width = Some(width.round() as u32);
                    self.save_config();
                }
            }
        } else {
            self.conversation_pane(ui);
        }
    }

    fn conversation_pane(&mut self, ui: &mut Ui) {
        ui.column().fill().children(|ui| {
            self.top_bar(ui);
            match self.page {
                Page::Task => self.task_view(ui),
                Page::Skills => self.skills_page(ui),
                Page::Memory => self.memory_page(ui),
                Page::Settings => self.settings_page(ui),
            }
        });
    }

    fn top_bar(&mut self, ui: &mut Ui) {
        let t = ui.theme();
        let mut open_parent: Option<String> = None;
        let mut open_child: Option<String> = None;
        let current = self.session.as_ref().map(|session| session.id.clone());
        let parent = self.session.as_ref().and_then(|session| {
            session.parent_id.as_deref().map(|parent_id| {
                let title = self
                    .summaries
                    .iter()
                    .find(|summary| summary.id == parent_id)
                    .map(|summary| summary.title.clone());
                (parent_id.to_string(), title)
            })
        });
        let branches: Vec<SessionSummary> = current
            .as_deref()
            .map(|id| {
                let mut branches: Vec<SessionSummary> = self
                    .summaries
                    .iter()
                    .filter(|summary| summary.parent_id.as_deref() == Some(id))
                    .cloned()
                    .collect();
                branches.sort_by_key(|branch| std::cmp::Reverse(branch.updated_at));
                branches
            })
            .unwrap_or_default();
        let mut mode_tags: Vec<&'static str> = Vec::new();
        if self.page == Page::Task {
            let mode = self.current_mode();
            if mode != WorkMode::Collab {
                mode_tags.push(mode.label());
            }
        }
        let tags_width: f32 = mode_tags
            .iter()
            .map(|label| label.chars().count() as f32 * 12.0 + 22.0)
            .sum();
        ui.row()
            .w_fill()
            .h(46)
            .px(14)
            .items_center()
            .justify_between()
            .children(|ui| {
                let pane_width = ui.available_width();
                let full_workspace_name = self.workspace_name();
                let workspace_name = util::truncate_chars(&full_workspace_name, 16);
                let workspace_width =
                    (workspace_name.chars().count() as f32 * 8.0 + 4.0).clamp(36.0, 132.0);
                let workspace_color = self
                    .config
                    .workspace_color(&self.workspace.to_string_lossy());
                let has_parent = parent.is_some();
                let has_branches = !branches.is_empty();
                let lineage_width =
                    if has_parent { 92.0 } else { 0.0 } + if has_branches { 124.0 } else { 0.0 };
                let title_width = (pane_width
                    - 28.0
                    - 96.0
                    - workspace_width
                    - 18.0
                    - lineage_width
                    - tags_width)
                    .clamp(64.0, 360.0);
                ui.row().gap(8).items_center().children(|ui| {
                    if self.sidebar_collapsed
                        && widgets::icon_button(ui, IconName::Sidebar, "展开侧栏")
                    {
                        self.sidebar_collapsed = false;
                    }
                    workspace_badge::badge(ui, &full_workspace_name, workspace_color, 16.0);
                    ui.text(workspace_name).text_sm().muted().w(workspace_width);
                    ui.text("/").text_sm().muted();
                    let crumb = match self.page {
                        Page::Task => self
                            .session
                            .as_ref()
                            .map(|s| s.title.clone())
                            .filter(|title| !title.is_empty())
                            .unwrap_or_else(|| "新任务".to_string()),
                        other => other.title().to_string(),
                    };
                    ui.text(crumb)
                        .text_sm()
                        .font_medium()
                        .truncate()
                        .w(title_width);
                    if self.page == Page::Task {
                        if let Some((parent_id, parent_title)) = &parent {
                            ui.text("·").text_sm().muted();
                            if let Some(title) = parent_title {
                                if ui
                                    .button("From")
                                    .icon(IconName::GitBranch)
                                    .ghost()
                                    .small()
                                    .tooltip(format!("打开源会话：{title}"))
                                    .clicked()
                                {
                                    open_parent = Some(parent_id.clone());
                                }
                            } else {
                                let response = ui
                                    .button("From")
                                    .icon(IconName::GitBranch)
                                    .ghost()
                                    .small()
                                    .tooltip("源会话已删除")
                                    .response();
                                let _ = response;
                            }
                        }
                        if !branches.is_empty() {
                            ui.text("·").text_sm().muted();
                            let trigger = ui
                                .button("Branches")
                                .icon(IconName::GitBranch)
                                .icon_end(IconName::ChevronDown)
                                .ghost()
                                .small()
                                .tooltip(format!("查看 {} 个分叉分支", branches.len()))
                                .response();
                            ui.dropdown_menu(&trigger).children(|ui| {
                                for branch in &branches {
                                    if ui.menu_item(format!("↳ {}", branch.title)).clicked() {
                                        open_child = Some(branch.id.clone());
                                    }
                                }
                            });
                        }
                    }
                });
                ui.row().gap(4).items_center().children(|ui| {
                    for label in &mode_tags {
                        widgets::tag(ui, label, t.accent);
                    }
                    if self.active_running() {
                        ui.spinner().size(13);
                        ui.text("运行中").text_sm().muted();
                    }
                    let dark = t.is_dark();
                    if widgets::icon_button(
                        ui,
                        if dark { IconName::Sun } else { IconName::Moon },
                        if dark {
                            "切换到浅色外观"
                        } else {
                            "切换到深色外观"
                        },
                    ) {
                        self.toggle_appearance(ui);
                    }
                    if widgets::icon_button(
                        ui,
                        IconName::PanelRight,
                        if self.inspector_open {
                            "隐藏右侧面板"
                        } else {
                            "显示右侧面板"
                        },
                    ) {
                        self.inspector_open = !self.inspector_open;
                    }
                });
            });
        if let Some(id) = open_parent {
            self.open_session(&id);
        }
        if let Some(id) = open_child {
            self.open_session(&id);
        }
    }
}

impl App for OnezApp {
    fn ui(&mut self, ui: &mut Ui<'_>) {
        if ui.window() != Window::MAIN {
            if ui.window() == Self::diff_window() {
                self.diff_window_ui(ui);
            }
            return;
        }
        if self.window_fit_pending {
            self.window_fit_pending = false;
            if let Some(monitor) = ui.window_monitor() {
                let area = monitor.work_area;
                let max_w = (area.w - 32.0).max(980.0);
                let max_h = (area.h - 80.0).max(640.0);
                let (width, height) = ui.window_size();
                let (next_w, next_h) = (width.min(max_w), height.min(max_h));
                if (next_w - width).abs() > 0.5 || (next_h - height).abs() > 0.5 {
                    ui.set_window_size(next_w, next_h);
                    ui.set_window_position(
                        area.x + ((area.w - next_w) / 2.0).max(0.0),
                        area.y + ((area.h - next_h) / 2.0).max(0.0),
                    );
                }
            }
        }
        if !ui.window_maximized() {
            let (width, height) = ui.window_size();
            self.remember_window_size(width, height);
        }
        self.ensure_service(ui);
        self.window_focused = ui.window_focused();
        if self.window_focused && self.page == Page::Task {
            self.clear_active_unread();
        }
        self.drain_events();

        if let Some(msg) = self.pending_toast.take() {
            ui.toast(msg);
        }

        if let Some(paths) = ui.file_dialog_result("add_workspace") {
            if let Some(path) = paths.first() {
                self.add_workspace(path.clone());
            }
        }
        if let Some(paths) = ui.file_dialog_result("add_images") {
            let mut errors = Vec::new();
            for path in paths {
                if let Err(err) = self.attach_image_file(path) {
                    errors.push(err);
                }
            }
            if !errors.is_empty() {
                self.pending_toast = Some(format!("无法添加图片：{}", errors.join("；")));
            }
        }
        let dropped_images: Vec<PathBuf> = ui
            .dropped_files()
            .iter()
            .filter(|path| onez_core::image::is_image_path(path))
            .cloned()
            .collect();
        for path in dropped_images {
            if let Err(err) = self.attach_image_file(&path) {
                self.pending_toast = Some(format!("无法添加图片：{err}"));
            }
        }
        let link_requests: Vec<(PathBuf, SkillScope)> = [
            ("link_skill_project", SkillScope::Project),
            ("link_skill_user", SkillScope::User),
        ]
        .into_iter()
        .filter_map(|(key, scope)| {
            ui.file_dialog_result(key)
                .and_then(|paths| paths.first().cloned())
                .map(|path| (path, scope))
        })
        .collect();
        for (path, scope) in link_requests {
            match self.link_skill_folder(&path, scope) {
                Ok(outcome) => self.pending_toast = Some(outcome.message()),
                Err(err) => self.pending_toast = Some(format!("无法链接技能：{err}")),
            }
        }

        let modal_open = self.skill_form.is_some()
            || self.provider_form.is_some()
            || self.pending_delete_skill.is_some()
            || self.pending_delete_memory.is_some()
            || self.pending_delete_provider.is_some()
            || self.pending_rewind.is_some()
            || self.pending_rollback.is_some()
            || self.pending_rename_session.is_some()
            || self.pending_restart_daemon
            || self.pending_restart_client;
        if !modal_open {
            if parse_shortcut_text(&self.config.shortcuts.settings)
                .is_some_and(|shortcut| ui.shortcut_pressed(shortcut))
            {
                self.navigate(Page::Settings);
            }
            if parse_shortcut_text(&self.config.shortcuts.new_task)
                .is_some_and(|shortcut| ui.shortcut_pressed(shortcut))
            {
                self.new_task_default();
            }
            for level in PresetLevel::ALL {
                if parse_shortcut_text(self.config.shortcuts.preset(level))
                    .is_some_and(|shortcut| ui.shortcut_pressed(shortcut))
                {
                    self.start_with_preset(level);
                }
            }
            if self.active_running() && ui.key_pressed(Key::Escape) {
                self.abort_active();
            }
            if ui.key_pressed(Key::F7) {
                self.open_diff_window_for_shortcut(ui);
            }
        }

        self.render_shell(ui);
        self.render_dialogs(ui);
    }

    fn close_requested(&mut self, _window: Window) -> bool {
        self.persist_window_size();
        true
    }
}
