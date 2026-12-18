//! Left sidebar: task presets, navigation and workspace/time conversation lists.

use std::path::PathBuf;

use cpui::{Color, CursorIcon, IconName, Place, Rect, Response, Style, Ui};
use onez_core::config::PresetLevel;
use onez_core::session::{SessionSummary, SessionTag};
use onez_core::util;

use crate::app::{Page, ResolvedPreset, OnezApp, SessionFilter, SessionStatus, SidebarMode};
use crate::theme;
use crate::widgets;

/// What a session row's context menu chose; applied after the list pass so editing state is not
/// mutated while the rows are being drawn.
enum SessionRowAction {
    ToggleFavorite,
    ToggleTag(String),
    Rename,
    Delete,
}

/// One filter chip in the sidebar's session filter bar.
fn filter_chip_option(
    ui: &mut Ui,
    t: &cpui::Theme,
    label: &str,
    count: usize,
    selected: bool,
    dot: Option<cpui::Color>,
) -> bool {
    let (_, resp) = ui
        .container(
            Style::row()
                .h(22)
                .px(7)
                .gap(4)
                .items_center()
                .rounded(6)
                .bg(if selected {
                    t.foreground
                } else {
                    theme::transparent()
                }),
        )
        .hover(|s| if selected { s } else { s.bg(t.muted) })
        .children_with_response(|ui| {
            if let Some(color) = dot {
                ui.container(Style::default().w(6).h(6).rounded(3).bg(color))
                    .children(|_| {});
            }
            ui.text(label)
                .text_size(11.5)
                .font_medium()
                .text_color(if selected { t.background } else { t.secondary_foreground });
            if count > 0 {
                ui.text(format_args!("{count}"))
                    .text_size(10.0)
                    .text_color(if selected {
                        t.background.mix(t.foreground, 0.3)
                    } else {
                        t.muted_foreground
                    });
            }
        });
    if resp.hovered() {
        ui.set_cursor(CursorIcon::Pointer);
    }
    resp.clicked()
}

/// Solid dots at the start of a conversation row: a star for favorites plus one dot per tag.
fn session_tag_dots(ui: &mut Ui, tag_colors: &[cpui::Color], favorite: bool, favorite_color: cpui::Color) {
    if favorite {
        ui.icon(IconName::Star)
            .size(11)
            .text_color(favorite_color);
    }
    for color in tag_colors {
        ui.container(
            Style::default()
                .w(7)
                .h(7)
                .rounded(4)
                .bg(*color),
        )
        .children(|_| {});
    }
}

/// A group header inside the conversation list, used to pin the active group at the top while
/// scrolling.
struct SidebarHeader {
    rect: Rect,
    title: String,
    count: usize,
    workspace: Option<String>,
    is_current: bool,
    expanded: bool,
}

impl OnezApp {
    pub(crate) fn sidebar(&mut self, ui: &mut Ui) {
        let t = ui.theme();
        let bg = theme::sidebar_bg(&t);
        let mut chosen_preset: Option<PresetLevel> = None;

        ui.container(Style::column().w(256).h_fill().bg(bg)).children(|ui| {
            // Header: brand + actions.
            ui.row()
                .w_fill()
                .items_center()
                .justify_between()
                .px(14)
                .pt(12)
                .pb(8)
                .children(|ui| {
                    ui.row().gap(8).items_center().children(|ui| {
                        widgets::brand_mark(ui, 24.0, 7.0);
                        ui.text(theme::APP_NAME).font_semibold().text_size(15.5);
                        ui.text(format_args!("v{}", theme::APP_VERSION))
                            .text_size(10.5)
                            .muted();
                    });
                    ui.row().gap(2).items_center().children(|ui| {
                        if widgets::icon_button(ui, IconName::Edit, "新建任务 (Ctrl+N)") {
                            self.new_task_default();
                        }
                        if widgets::icon_button(ui, IconName::Sidebar, "收起侧栏") {
                            self.sidebar_collapsed = true;
                        }
                    });
                });

            // Three task presets: Easy / Middle / High.
            ui.column().w_fill().px(10).gap(6).children(|ui| {
                let resolved: Vec<ResolvedPreset> = PresetLevel::ALL
                    .iter()
                    .map(|level| self.resolve_preset(*level))
                    .collect();
                let width = ((ui.available_width() - 12.0) / 3.0).max(64.0);
                ui.row().w_fill().gap(6).children(|ui| {
                    for preset in &resolved {
                        if preset_button(ui, preset, width) {
                            chosen_preset = Some(preset.level);
                        }
                    }
                });
                ui.text("按任务难度预设模型 · 上下文 · 思考强度")
                    .text_size(10.5)
                    .muted();
            });

            // Primary navigation as a compact tile row.
            ui.column().w_fill().px(10).pt(10).gap(6).children(|ui| {
                let width = ((ui.available_width() - 12.0) / 3.0).max(64.0);
                ui.row().w_fill().gap(6).children(|ui| {
                    let skill_count = self.context.skills.skills.len();
                    let memory_count = self.context.memory.user_files.len()
                        + self.context.memory.project_files.len();
                    if nav_tile(
                        ui,
                        IconName::Sparkle,
                        "技能",
                        self.page == Page::Skills,
                        Some(skill_count),
                        width,
                    ) {
                        self.navigate(Page::Skills);
                    }
                    if nav_tile(
                        ui,
                        IconName::Lightbulb,
                        "记忆",
                        self.page == Page::Memory,
                        Some(memory_count),
                        width,
                    ) {
                        self.navigate(Page::Memory);
                    }
                    if nav_tile(
                        ui,
                        IconName::Settings,
                        "设置",
                        self.page == Page::Settings,
                        None,
                        width,
                    ) {
                        self.navigate(Page::Settings);
                    }
                });
            });

            // Conversation list heading + grouping switch.
            ui.row()
                .w_fill()
                .items_center()
                .justify_between()
                .px(14)
                .pt(14)
                .pb(6)
                .children(|ui| {
                    ui.text(format_args!("会话 ({})", self.summaries.len()))
                        .text_size(12.0)
                        .muted()
                        .font_medium();
                    ui.row().gap(0).items_center().children(|ui| {
                        if widgets::icon_button(ui, IconName::FolderPlus, "添加工作区") {
                            self.pick_workspace(ui);
                        }
                        if widgets::icon_button(ui, IconName::Refresh, "刷新会话列表") {
                            self.refresh_summaries();
                            self.reload_context();
                        }
                    });
                });
            ui.column().w_fill().px(10).pb(8).children(|ui| {
                ui.segmented(&mut self.sidebar_mode)
                    .small()
                    .w_fill()
                    .aria_label("会话分组方式")
                    .children(|group| {
                        group.item(SidebarMode::ByWorkspace, "按空间");
                        group.item(SidebarMode::ByTime, "按时间");
                    });
            });
            self.session_filter_bar(ui);

            // Conversation list.
            let mut sticky_headers: Vec<SidebarHeader> = Vec::new();
            let sticky_clicked = match self.sidebar_mode {
                SidebarMode::ByWorkspace => {
                    let workspaces = self.config.workspaces.clone();
                    let (_, scroll) = ui
                        .scroll()
                        .fill()
                        .px(8)
                        .pb(8)
                        .gap(2)
                        .children_with_response(|ui| {
                            for ws in &workspaces {
                                if let Some(header) = self.workspace_group(ui, ws) {
                                    sticky_headers.push(header);
                                }
                            }
                        });
                    sticky_header_overlay(ui, &t, bg, &scroll, &sticky_headers)
                }
                SidebarMode::ByTime => {
                    let (_, scroll) = ui
                        .scroll()
                        .fill()
                        .px(8)
                        .pb(8)
                        .gap(2)
                        .children_with_response(|ui| {
                            self.time_group(ui, &mut sticky_headers);
                        });
                    sticky_header_overlay(ui, &t, bg, &scroll, &sticky_headers)
                }
            };
            if let Some(ws) = sticky_clicked {
                if !self.expanded_ws.remove(&ws) {
                    self.expanded_ws.insert(ws);
                }
            }

            // Footer: current user.
            ui.container(Style::default().w_fill().h(1).bg(t.border))
                .children(|_| {});
            ui.row()
                .w_fill()
                .px(12)
                .py(10)
                .items_center()
                .gap(9)
                .children(|ui| {
                    ui.avatar(&self.config.user_name).small();
                    ui.column().gap(1).children(|ui| {
                        ui.text(&self.config.user_name)
                            .text_size(13.0)
                            .font_medium()
                            .truncate();
                        ui.text("本地工作区")
                            .text_size(10.5)
                            .muted();
                    });
                });
        });

        if let Some(level) = chosen_preset {
            self.start_with_preset(level);
        }
    }

    /// Sidebar filter applied to the conversation list: all conversations, only starred ones, or
    /// only those carrying a selected tag id.
    pub fn apply_session_filter(&self, summaries: Vec<SessionSummary>) -> Vec<SessionSummary> {
        match &self.session_filter {
            SessionFilter::All => summaries,
            SessionFilter::Favorites => {
                summaries.into_iter().filter(|summary| summary.favorite).collect()
            }
            SessionFilter::Tag(tag) => summaries
                .into_iter()
                .filter(|summary| summary.tags.iter().any(|item| item == tag))
                .collect(),
        }
    }

    /// Number of sessions matching a tag (or favorites) so the filter chips can show counts.
    pub fn session_filter_count(&self, filter: &SessionFilter) -> usize {
        match filter {
            SessionFilter::All => self.summaries.len(),
            SessionFilter::Favorites => self.summaries.iter().filter(|s| s.favorite).count(),
            SessionFilter::Tag(tag) => self
                .summaries
                .iter()
                .filter(|s| s.tags.iter().any(|item| item == tag))
                .count(),
        }
    }

    /// Persists a session's tags/favorite via the daemon (and the local summary cache).
    pub(crate) fn persist_session_marks(&mut self, id: &str, tags: Vec<String>, favorite: bool) {
        let result = match &self.service {
            Some(service) => service.set_session_tags(id, tags.clone(), favorite),
            None => self.store.set_session_marks(id, &tags, favorite),
        };
        if let Err(err) = result {
            self.pending_toast = Some(format!("无法保存会话标记：{err}"));
            return;
        }
        if let Some(summary) = self.summaries.iter_mut().find(|summary| summary.id == id) {
            summary.tags = tags.clone();
            summary.favorite = favorite;
        }
        if let Some(session) = self.session.as_mut() {
            if session.id == id {
                session.tags = tags;
                session.favorite = favorite;
            }
        }
    }

    /// Toggles the favorite flag of the session at `id`.
    pub fn toggle_session_favorite(&mut self, id: &str) {
        let Some(summary) = self.summaries.iter().find(|summary| summary.id == id).cloned() else {
            return;
        };
        let favorite = !summary.favorite;
        self.persist_session_marks(id, summary.tags, favorite);
        self.pending_toast = Some(if favorite {
            "已收藏会话".into()
        } else {
            "已取消收藏".into()
        });
    }

    /// Adds or removes one tag on the session at `id`.
    pub fn toggle_session_tag(&mut self, id: &str, tag_id: &str) {
        let Some(summary) = self.summaries.iter().find(|summary| summary.id == id).cloned() else {
            return;
        };
        let mut tags = summary.tags;
        if let Some(index) = tags.iter().position(|item| item == tag_id) {
            tags.remove(index);
        } else {
            tags.push(tag_id.to_string());
        }
        self.persist_session_marks(id, tags, summary.favorite);
    }

    /// Tag definition by id (falls back to a neutral gray dot when the tag was deleted).
    pub fn session_tag(&self, id: &str) -> Option<&SessionTag> {
        self.config.session_tags.iter().find(|tag| tag.id == id)
    }

    /// Color of one tag id as a solid dot color.
    pub fn session_tag_color(&self, id: &str) -> cpui::Color {
        cpui::Color::hex(self.session_tag(id).map(|tag| tag.color).unwrap_or(0x8b8780))
    }

    /// Name of one tag id, falling back to the raw id when its definition was removed.
    pub fn session_tag_name(&self, id: &str) -> String {
        self.session_tag(id)
            .map(|tag| tag.name.clone())
            .unwrap_or_else(|| id.to_string())
    }

    /// Filter chips above the conversation list: all / favorites / each user tag (solid dot).
    fn session_filter_bar(&mut self, ui: &mut Ui) {
        let t = ui.theme();
        let tags = self.config.session_tags.clone();
        let all_count = self.summaries.len();
        let favorite_count = self.session_filter_count(&SessionFilter::Favorites);
        let mut next: Option<SessionFilter> = None;
        ui.flow()
            .w_fill()
            .px(10)
            .pb(8)
            .gap(4)
            .children(|ui| {
                if filter_chip_option(ui, &t, "全部", all_count, self.session_filter == SessionFilter::All, None) {
                    next = Some(SessionFilter::All);
                }
                if filter_chip_option(
                    ui,
                    &t,
                    "仅收藏",
                    favorite_count,
                    self.session_filter == SessionFilter::Favorites,
                    Some(t.warning),
                ) {
                    next = Some(SessionFilter::Favorites);
                }
                for tag in &tags {
                    let count = self.session_filter_count(&SessionFilter::Tag(tag.id.clone()));
                    let selected = matches!(
                        &self.session_filter,
                        SessionFilter::Tag(id) if id == &tag.id
                    );
                    if filter_chip_option(ui, &t, &tag.name, count, selected, Some(cpui::Color::hex(tag.color))) {
                        next = Some(SessionFilter::Tag(tag.id.clone()));
                    }
                }
            });
        if let Some(filter) = next {
            self.session_filter = if self.session_filter == filter {
                SessionFilter::All
            } else {
                filter
            };
        }
    }

    fn session_row_menu(&mut self, ui: &mut Ui, row: &cpui::Response, summary: &onez_core::session::SessionSummary) -> Option<SessionRowAction> {
        let mut action = None;
        let tags = self.config.session_tags.clone();
        let favorite = summary.favorite;
        let selected_tags = summary.tags.clone();
        ui.context_menu(row).children(|ui| {
            if ui
                .menu_item(if favorite { "取消收藏" } else { "收藏会话" })
                .icon(IconName::Star)
                .clicked()
            {
                action = Some(SessionRowAction::ToggleFavorite);
            }
            ui.submenu("标签").icon(IconName::Tag).children(|ui| {
                for tag in &tags {
                    let checked = selected_tags.iter().any(|id| id == &tag.id);
                    if ui
                        .menu_item(&tag.name)
                        .checked(checked)
                        .clicked()
                    {
                        action = Some(SessionRowAction::ToggleTag(tag.id.clone()));
                    }
                }
            });
            ui.menu_separator();
            if ui.menu_item("重命名").icon(IconName::Edit).clicked() {
                action = Some(SessionRowAction::Rename);
            }
            if ui.menu_item("删除会话").icon(IconName::Trash).danger().clicked() {
                action = Some(SessionRowAction::Delete);
            }
        });
        action
    }

    fn time_group(&mut self, ui: &mut Ui, headers: &mut Vec<SidebarHeader>) {
        let mut sessions = self.apply_session_filter(self.summaries.clone());
        sessions.sort_by(|a, b| b.updated_at.cmp(&a.updated_at));
        let active_id = self.session.as_ref().map(|session| session.id.clone());
        let buckets = ["今天", "昨天", "近 7 天", "更早"];
        let mut open_id: Option<String> = None;
        let mut pending_actions: Vec<(String, SessionRowAction)> = Vec::new();

        for bucket in buckets {
            let items: Vec<_> = sessions
                .iter()
                .filter(|summary| util::time_bucket_label(summary.updated_at) == bucket)
                .collect();
            if items.is_empty() {
                continue;
            }
            let (_, header) = ui
                .container(Style::row().w_fill().px(8).pt(8).pb(4))
                .children_with_response(|ui| {
                    ui.text(bucket)
                        .text_size(11.5)
                        .muted()
                        .font_medium();
                    ui.spacer();
                    ui.text(format_args!("{}", items.len()))
                        .text_size(10.5)
                        .muted();
                });
            headers.push(SidebarHeader {
                rect: header.rect(),
                title: bucket.to_string(),
                count: items.len(),
                workspace: None,
                is_current: false,
                expanded: true,
            });
            for summary in items {
                let selected = active_id.as_deref() == Some(summary.id.as_str());
                let status = self.session_status(&summary.id);
                let workspace_name = PathBuf::from(&summary.workspace)
                    .file_name()
                    .map(|name| name.to_string_lossy().to_string())
                    .filter(|name| !name.is_empty())
                    .unwrap_or_else(|| summary.workspace.clone());
                let tag_dots: Vec<cpui::Color> = summary
                    .tags
                    .iter()
                    .map(|tag| self.session_tag_color(tag))
                    .collect();
                let favorite = summary.favorite;
                let row = widgets::clickable_row_sized(ui, selected, 44.0, |ui| {
                    let t = ui.theme();
                    ui.column().w_fill().gap(2).children(|ui| {
                        ui.row().w_fill().items_center().gap(5).children(|ui| {
                            session_tag_dots(ui, &tag_dots, favorite, t.warning);
                            ui.text(&summary.title)
                                .text_size(13.0)
                                .text_color(t.foreground)
                                .w_fill()
                                .truncate();
                            session_status_or_time(ui, status, summary.updated_at);
                        });
                        ui.row().w_fill().items_center().gap(4).children(|ui| {
                            ui.icon(IconName::Folder)
                                .size(11)
                                .text_color(t.muted_foreground);
                            ui.text(workspace_name)
                                .text_size(10.5)
                                .muted()
                                .truncate();
                        });
                    });
                });
                if let Some(action) = self.session_row_menu(ui, &row, summary) {
                    pending_actions.push((summary.id.clone(), action));
                }
                if row.clicked() {
                    open_id = Some(summary.id.clone());
                }
            }
        }
        if let Some(id) = open_id {
            self.open_session(&id);
        }
        for (id, action) in pending_actions {
            self.apply_session_row_action(&id, action);
        }
    }

    /// Applies a session row context-menu action collected while the list was drawn.
    fn apply_session_row_action(&mut self, id: &str, action: SessionRowAction) {
        match action {
            SessionRowAction::ToggleFavorite => self.toggle_session_favorite(id),
            SessionRowAction::ToggleTag(tag) => self.toggle_session_tag(id, &tag),
            SessionRowAction::Rename => self.begin_rename_session(id),
            SessionRowAction::Delete => self.delete_session(id),
        }
    }

    fn workspace_group(&mut self, ui: &mut Ui, ws: &str) -> Option<SidebarHeader> {
        let t = ui.theme();
        let ws_path = PathBuf::from(ws);
        let name = ws_path
            .file_name()
            .map(|name| name.to_string_lossy().to_string())
            .filter(|name| !name.is_empty())
            .unwrap_or_else(|| ws.to_string());
        let expanded = self.expanded_ws.contains(ws);
        let is_current = self
            .workspace
            .to_string_lossy()
            .eq_ignore_ascii_case(ws);
        let count = self
            .summaries
            .iter()
            .filter(|summary| summary.workspace.eq_ignore_ascii_case(ws))
            .count();

        let (_, header) = ui
            .container(
                Style::row()
                    .w_fill()
                    .h(32)
                    .px(8)
                    .gap(7)
                    .items_center()
                    .rounded(8)
                    .bg(theme::transparent()),
            )
            .hover(|s| s.bg(t.muted))
            .children_with_response(|ui| {
                ui.icon(if expanded {
                    IconName::FolderOpen
                } else {
                    IconName::Folder
                })
                .size(15)
                .text_color(if is_current { t.accent } else { t.muted_foreground });
                ui.text(&name).text_size(13.0).font_medium().truncate();
                if is_current {
                    ui.container(
                        Style::default()
                            .w(5)
                            .h(5)
                            .rounded(3)
                            .bg(t.accent),
                    )
                    .children(|_| {});
                }
                ui.spacer();
                if count > 0 {
                    ui.text(format_args!("{count}")).text_size(10.5).muted();
                }
                ui.icon(if expanded {
                    IconName::ChevronDown
                } else {
                    IconName::ChevronRight
                })
                .size(13)
                .text_color(t.muted_foreground);
            });
        if header.hovered() {
            ui.set_cursor(CursorIcon::Pointer);
        }
        if header.clicked() {
            if expanded {
                self.expanded_ws.remove(ws);
            } else {
                self.expanded_ws.insert(ws.to_string());
            }
        }
        let mut make_current = false;
        let mut remove = false;
        let locked = self.workspace_locked();
        let can_set_current = !locked && !is_current;
        let can_remove = !locked || !is_current;
        if can_set_current || can_remove {
            ui.context_menu(&header).children(|ui| {
                if can_set_current
                    && ui
                        .menu_item("设为当前工作区")
                        .icon(IconName::FolderOpen)
                        .clicked()
                {
                    make_current = true;
                }
                if can_remove
                    && ui
                        .menu_item("移除工作区")
                        .icon(IconName::Trash)
                        .danger()
                        .clicked()
                {
                    remove = true;
                }
            });
        }
        if make_current {
            self.set_workspace(ws_path.clone());
        }
        if remove {
            self.remove_workspace(ws);
            return None;
        }
        let sticky = SidebarHeader {
            rect: header.rect(),
            title: name,
            count,
            workspace: Some(ws.to_string()),
            is_current,
            expanded: self.expanded_ws.contains(ws),
        };
        if !expanded {
            return Some(sticky);
        }

        let sessions: Vec<_> = self
            .apply_session_filter(self.summaries.iter().filter(|summary| summary.workspace.eq_ignore_ascii_case(ws)).cloned().collect())
            .into_iter()
            .collect();
        let total = sessions.len();
        let show_all = self.show_all_ws.contains(ws);
        let visible = if show_all { total } else { total.min(6) };
        let active_id = self.session.as_ref().map(|session| session.id.clone());
        let mut open_id: Option<String> = None;
        let mut pending_actions: Vec<(String, SessionRowAction)> = Vec::new();
        let mut show_more = false;

        ui.column().w_fill().gap(1).pl(12).pt(1).children(|ui| {
            if total == 0 {
                ui.container(Style::row().w_fill().px(9).py(6)).children(|ui| {
                    ui.text("暂无会话，开始一个新任务吧")
                        .text_size(11.5)
                        .muted();
                });
            }
            for summary in sessions.iter().take(visible) {
                let selected = active_id.as_deref() == Some(summary.id.as_str());
                let status = self.session_status(&summary.id);
                let tag_dots: Vec<cpui::Color> = summary
                    .tags
                    .iter()
                    .map(|tag| self.session_tag_color(tag))
                    .collect();
                let favorite = summary.favorite;
                let row = widgets::clickable_row(ui, selected, |ui| {
                    session_tag_dots(ui, &tag_dots, favorite, t.warning);
                    ui.text(&summary.title)
                        .text_size(13.0)
                        .text_color(t.foreground)
                        .truncate();
                    ui.spacer();
                    session_status_or_time(ui, status, summary.updated_at);
                });
                if let Some(action) = self.session_row_menu(ui, &row, summary) {
                    pending_actions.push((summary.id.clone(), action));
                }
                if row.clicked() {
                    open_id = Some(summary.id.clone());
                }
            }
            if total > visible
                && ui
                    .button(format_args!("查看更多 ({})", total - visible))
                    .ghost()
                    .small()
                    .clicked()
            {
                show_more = true;
            }
        });
        if show_more {
            self.show_all_ws.insert(ws.to_string());
        }
        if let Some(id) = open_id {
            self.open_session(&id);
        }
        for (id, action) in pending_actions {
            self.apply_session_row_action(&id, action);
        }
        Some(sticky)
    }
}

/// Right edge of a conversation row: a status indicator while the conversation is active or
/// unread, otherwise its timestamp.
fn session_status_or_time(ui: &mut Ui, status: Option<SessionStatus>, updated_at: i64) {
    let t = ui.theme();
    match status {
        // In-progress conversations replace the timestamp with a spinner.
        Some(SessionStatus::Running) => {
            ui.spinner()
                .size(10)
                .aria_label(SessionStatus::Running.label());
        }
        Some(SessionStatus::Waiting) => {
            ui.icon(IconName::Hourglass)
                .size(10)
                .text_color(t.warning)
                .aria_label(SessionStatus::Waiting.label());
        }
        Some(SessionStatus::Unread) => {
            ui.canvas(5.0, 5.0)
                .aria_label(SessionStatus::Unread.label())
                .paint(|p| {
                    let (w, h) = p.size();
                    let accent = p.theme().accent;
                    p.rounded(Rect::new(0.0, 0.0, w, h), 3.0, accent);
                });
        }
        Some(SessionStatus::Error) => {
            ui.icon(IconName::Warning)
                .size(11)
                .text_color(t.danger)
                .aria_label(SessionStatus::Error.label());
        }
        None => {
            ui.text(util::format_list_time(updated_at))
                .text_size(10.5)
                .muted();
        }
    }
}

/// Pins the group header of the scrolled-past section at the top of the conversation list.
fn sticky_header_overlay(
    ui: &mut Ui,
    t: &cpui::Theme,
    bg: Color,
    scroll: &Response,
    headers: &[SidebarHeader],
) -> Option<String> {
    if headers.is_empty() {
        return None;
    }
    let viewport = scroll.rect();
    if viewport.w <= 0.0 || viewport.h <= 0.0 {
        return None;
    }
    if ui.scroll_offset(scroll) <= 0.5 {
        return None;
    }
    let active = headers
        .iter()
        .filter(|header| header.rect.w > 0.0 && header.rect.y <= viewport.y + 0.5)
        .max_by(|a, b| a.rect.y.total_cmp(&b.rect.y))?;
    if active.rect.y >= viewport.y - 0.5 {
        return None;
    }
    let mut clicked: Option<String> = None;
    let height = active.rect.h.max(30.0);
    ui.overlay(Place::At(active.rect.x, viewport.y))
        .w(active.rect.w)
        .h(height)
        .bg(bg)
        .children(|ui| {
            if let Some(ws) = &active.workspace {
                let (_, resp) = ui
                    .container(
                        Style::row()
                            .w_fill()
                            .h(32)
                            .px(8)
                            .gap(7)
                            .items_center()
                            .rounded(8)
                            .bg(theme::transparent()),
                    )
                    .hover(|s| s.bg(t.muted))
                    .children_with_response(|ui| {
                        ui.icon(if active.expanded {
                            IconName::FolderOpen
                        } else {
                            IconName::Folder
                        })
                        .size(15)
                        .text_color(if active.is_current {
                            t.accent
                        } else {
                            t.muted_foreground
                        });
                        ui.text(&active.title)
                            .text_size(13.0)
                            .font_medium()
                            .truncate();
                        if active.is_current {
                            ui.container(
                                Style::default()
                                    .w(5)
                                    .h(5)
                                    .rounded(3)
                                    .bg(t.accent),
                            )
                            .children(|_| {});
                        }
                        ui.spacer();
                        if active.count > 0 {
                            ui.text(format_args!("{}", active.count))
                                .text_size(10.5)
                                .muted();
                        }
                        ui.icon(if active.expanded {
                            IconName::ChevronDown
                        } else {
                            IconName::ChevronRight
                        })
                        .size(13)
                        .text_color(t.muted_foreground);
                    });
                if resp.hovered() {
                    ui.set_cursor(CursorIcon::Pointer);
                }
                if resp.clicked() {
                    clicked = Some(ws.clone());
                }
            } else {
                ui.container(
                    Style::row()
                        .w_fill()
                        .h(height)
                        .px(8)
                        .gap(6)
                        .items_center(),
                )
                .children(|ui| {
                    ui.text(&active.title)
                        .text_size(11.5)
                        .muted()
                        .font_medium();
                    ui.spacer();
                    ui.text(format_args!("{}", active.count))
                        .text_size(10.5)
                        .muted();
                });
            }
        });
    clicked
}

/// One of the three new-task preset buttons (Easy / Middle / High).
fn preset_button(ui: &mut Ui, preset: &ResolvedPreset, width: f32) -> bool {
    let t = ui.theme();
    let color = match preset.level {
        PresetLevel::Easy => t.success,
        PresetLevel::Middle => t.accent,
        PresetLevel::High => cpui::Color::hex(0x8b5cf6),
    };
    let subtitle = match preset.level {
        PresetLevel::Easy => "轻量",
        PresetLevel::Middle => "均衡",
        PresetLevel::High => "深度",
    };
    let (_, resp) = ui
        .container(
            Style::column()
                .w(width)
                .h(44)
                .items_center()
                .justify_center()
                .gap(1)
                .rounded(10)
                .bg(t.surface)
                .border(1, t.border)
                .shadow(2.0, 1.0, theme::card_shadow(&t)),
        )
        .hover(|s| {
            s.bg(color.mix(t.surface, if t.is_dark() { 0.72 } else { 0.84 }))
                .border(1, color.mix(t.surface, 0.2))
        })
        .children_with_response(|ui| {
            ui.row().gap(5).items_center().children(|ui| {
                ui.container(
                    Style::row()
                        .w(6)
                        .h(6)
                        .rounded(3)
                        .bg(color),
                )
                .children(|_| {});
                ui.text(preset.level.label())
                    .text_size(12.5)
                    .font_semibold();
            });
            ui.text(subtitle).text_size(10.0).muted();
        });
    if resp.hovered() {
        ui.set_cursor(CursorIcon::Pointer);
    }
    ui.tooltip(
        &resp,
        format!(
            "{} 预设：{} · 点击按此预设新建任务",
            preset.level.label(),
            preset.detail
        ),
    );
    resp.clicked()
}

/// A compact navigation tile with icon, label and optional count.
fn nav_tile(
    ui: &mut Ui,
    icon: IconName,
    label: &str,
    selected: bool,
    badge: Option<usize>,
    width: f32,
) -> bool {
    let t = ui.theme();
    let mut style = Style::column()
        .w(width)
        .h(52)
        .items_center()
        .justify_center()
        .gap(4)
        .rounded(10)
        .bg(if selected {
            t.surface
        } else {
            theme::transparent()
        });
    if selected {
        style = style
            .border(1, t.border)
            .shadow(2.0, 1.0, theme::card_shadow(&t));
    }
    let (_, resp) = ui
        .container(style)
        .hover(|s| s.bg(if selected { t.surface } else { t.muted }))
        .children_with_response(|ui| {
            ui.row().gap(4).items_center().children(|ui| {
                ui.icon(icon)
                    .size(16)
                    .text_color(if selected { t.accent } else { t.muted_foreground });
                if let Some(count) = badge {
                    if count > 0 {
                        ui.text(format_args!("{count}"))
                            .text_size(10.5)
                            .muted();
                    }
                }
            });
            ui.text(label)
                .text_size(11.5)
                .font_medium()
                .text_color(t.foreground);
        });
    if resp.hovered() {
        ui.set_cursor(CursorIcon::Pointer);
    }
    resp.clicked()
}
