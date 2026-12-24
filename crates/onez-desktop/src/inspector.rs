//! Inspector layout, shared widgets and the per-session changes cache.

mod change_list;
mod changes;
mod collect;
mod config;
mod diff_view;
mod editor;
mod image;
mod overview;
mod timeline;

pub(crate) use diff_view::{DiffLayout, DiffWindowState};
pub(crate) use editor::{open_path_at, open_path_with_editor, EditorLocation};

use crate::app::{OnezApp, RightTab};
use crate::theme;
use crate::widgets;
use collect::{collect_changes, collect_snapshot_changes};
use cpui::{Color, CursorIcon, IconName, Rect, Sizing, Style, Theme, Ui};
use onez_core::diff::ChangeKind as FileChangeKind;
use onez_core::WorkMode;
use std::path::Path;
use timeline::trace_counts;

pub(crate) const INSPECTOR_MIN_WIDTH: f32 = 260.0;
pub(crate) const INSPECTOR_MAX_WIDTH: f32 = 760.0;
pub(crate) const INSPECTOR_MIN_REST_WIDTH: f32 = 420.0;

/// Sidebar width limits and default, in logical pixels.
pub(crate) const SIDEBAR_MIN_WIDTH: f32 = 220.0;
pub(crate) const SIDEBAR_MAX_WIDTH: f32 = 520.0;
pub(crate) const SIDEBAR_DEFAULT_WIDTH: f32 = 256.0;
pub(crate) const SIDEBAR_MIN_REST_WIDTH: f32 = 640.0;

/// Cached Changes summary for the current session transcript.
pub(crate) struct ChangesCache {
    session_id: Option<String>,
    message_count: usize,
    live: bool,
    snapshot: Option<String>,
    overall: Vec<ChangedFile>,
    turns: Vec<ChangedTurn>,
}

#[derive(Clone)]
pub(crate) struct ChangedTurn {
    pub(super) index: usize,
    pub(super) prompt: String,
    pub(super) files: Vec<ChangedFile>,
}

#[derive(Clone)]
pub(crate) struct ChangedFile {
    pub(super) path: String,
    pub(super) added: usize,
    pub(super) removed: usize,
    pub(super) kind: FileChangeKind,
    pub(super) running: bool,
    pub(super) has_success: bool,
    pub(super) old: String,
    pub(super) new: String,
    pub(super) existed_before: bool,
    pub(super) existed_after: bool,
    /// Created by tooling during the run (scratch/verification output), hidden by default.
    pub(super) artifact: bool,
}

impl Default for ChangedFile {
    fn default() -> Self {
        ChangedFile {
            path: String::new(),
            added: 0,
            removed: 0,
            kind: FileChangeKind::Modified,
            running: false,
            has_success: false,
            old: String::new(),
            new: String::new(),
            existed_before: false,
            existed_after: false,
            artifact: false,
        }
    }
}

impl OnezApp {
    /// Target width of the right inspector, before the window clamps it to leave room for the
    /// conversation.
    pub(crate) fn inspector_target_width(&self) -> f32 {
        let default = match self.right_tab {
            RightTab::Overview => 332.0,
            RightTab::Changes => 388.0,
            RightTab::Trace => 384.0,
            RightTab::Config => 336.0,
            RightTab::Image => 440.0,
        };
        self.inspector_width
            .unwrap_or(default)
            .clamp(INSPECTOR_MIN_WIDTH, INSPECTOR_MAX_WIDTH)
    }

    pub(crate) fn inspector(&mut self, ui: &mut Ui) {
        self.ensure_changes_cache();
        let t = ui.theme();
        let bg = theme::sidebar_bg(&t);
        let changes_count = self
            .changes_cache
            .as_ref()
            .map(|cache| cache.overall.iter().filter(|file| !file.artifact).count())
            .unwrap_or(0);
        let (trace_total, trace_failures) =
            self.session.as_ref().map(trace_counts).unwrap_or((0, 0));
        let mut next_tab: Option<RightTab> = None;

        ui.container(Style::column().w_fill().h_fill().bg(bg))
            .children(|ui| {
                ui.row()
                    .w_fill()
                    .px(14)
                    .pt(12)
                    .pb(8)
                    .items_center()
                    .justify_between()
                    .children(|ui| {
                        ui.text("会话信息").text_size(12.5).muted().font_medium();
                        if widgets::icon_button(ui, IconName::Close, "关闭右侧面板") {
                            self.inspector_open = false;
                        }
                    });
                ui.row()
                    .w_fill()
                    .px(8)
                    .pb(10)
                    .gap(1)
                    .items_center()
                    .children(|ui| {
                        if inspector_tab(ui, "概览", None, 0, self.right_tab == RightTab::Overview)
                        {
                            next_tab = Some(RightTab::Overview);
                        }
                        if inspector_tab(
                            ui,
                            "变更",
                            Some(changes_count as u32),
                            0,
                            self.right_tab == RightTab::Changes,
                        ) {
                            next_tab = Some(RightTab::Changes);
                        }
                        if inspector_tab(
                            ui,
                            "轨迹",
                            Some(trace_total),
                            trace_failures,
                            self.right_tab == RightTab::Trace,
                        ) {
                            next_tab = Some(RightTab::Trace);
                        }
                        if inspector_tab(ui, "配置", None, 0, self.right_tab == RightTab::Config)
                        {
                            next_tab = Some(RightTab::Config);
                        }
                        if self.selected_image.is_some()
                            && inspector_tab(ui, "图片", None, 0, self.right_tab == RightTab::Image)
                        {
                            next_tab = Some(RightTab::Image);
                        }
                    });
                ui.container(Style::default().w_fill().h(1).bg(t.border))
                    .children(|_| {});
                if self.right_tab == RightTab::Changes {
                    ui.column()
                        .fill()
                        .px(14)
                        .py(12)
                        .children(|ui| self.inspector_changes(ui));
                } else if self.right_tab == RightTab::Image {
                    ui.column()
                        .fill()
                        .px(14)
                        .py(12)
                        .children(|ui| self.inspector_image(ui));
                } else {
                    ui.scroll()
                        .fill()
                        .px(14)
                        .py(12)
                        .gap(12)
                        .children(|ui| match self.right_tab {
                            RightTab::Overview => self.inspector_overview(ui),
                            RightTab::Changes | RightTab::Image => {}
                            RightTab::Trace => self.inspector_trace(ui),
                            RightTab::Config => self.inspector_config(ui),
                        });
                }
            });
        if let Some(tab) = next_tab {
            self.right_tab = tab;
        }
    }

    /// Target width of the left sidebar, before the window clamps it to leave room for the
    /// conversation and the inspector.
    pub(crate) fn sidebar_target_width(&self) -> f32 {
        self.sidebar_width
            .unwrap_or(SIDEBAR_DEFAULT_WIDTH)
            .clamp(SIDEBAR_MIN_WIDTH, SIDEBAR_MAX_WIDTH)
    }

    pub(crate) fn ensure_changes_cache(&mut self) {
        let session_id = self.session.as_ref().map(|session| session.id.clone());
        let message_count = self
            .session
            .as_ref()
            .map_or(0, |session| session.messages.len());
        let live = self.active_running();
        let snapshot = self.snapshot_changes_commit();
        let stale = self.changes_cache.as_ref().is_none_or(|cache| {
            cache.session_id != session_id
                || cache.message_count != message_count
                || cache.live != live
                || cache.snapshot != snapshot
        });
        if !stale {
            return;
        }
        let (mut overall, mut turns) = match (&snapshot, self.session.as_ref()) {
            (Some(commit), Some(session)) => {
                collect_snapshot_changes(session, &self.paths, &self.workspace, commit)
            }
            _ => collect_changes(
                self.session.as_ref(),
                &self.paths,
                session_id.as_deref(),
                live,
            ),
        };
        if snapshot.is_none() && !self.rolled_back_paths.is_empty() {
            overall.retain(|file| !self.rolled_back_paths.contains(&file.path));
            for turn in &mut turns {
                turn.files
                    .retain(|file| !self.rolled_back_paths.contains(&file.path));
            }
            turns.retain(|turn| !turn.files.is_empty());
        }
        self.changes_cache = Some(ChangesCache {
            session_id,
            message_count,
            live,
            snapshot,
            overall,
            turns,
        });
    }

    /// Snapshot the Changes list is measured against. PTC runs change files through the shell,
    /// which leaves no per-call file snapshots, so their changes are the difference between the
    /// run's workspace snapshot and the files on disk.
    fn snapshot_changes_commit(&self) -> Option<String> {
        let session = self.session.as_ref()?;
        if session.mode != WorkMode::Ptc || session.mode_state.rolled_back {
            return None;
        }
        session.mode_state.checkpoint.clone()
    }
}

fn card_style(t: &Theme) -> Style {
    Style::column()
        .w_fill()
        .gap(9)
        .bg(t.surface)
        .border(1, t.border)
        .rounded(12)
        .px(12)
        .py(11)
}

pub(super) fn hairline(ui: &mut Ui, t: &Theme) {
    ui.container(Style::default().w_fill().h(1).bg(t.border))
        .children(|_| {});
}

fn dot(ui: &mut Ui, color: Color) {
    ui.container(Style::row().w(7).h(7).rounded(4).bg(color))
        .children(|_| {});
}

fn stat_block(ui: &mut Ui, label: &str, value: &str, color: Option<Color>) {
    ui.column().w_fill().gap(2).children(|ui| {
        ui.text(label).text_size(11.0).muted().truncate();
        let mut text = ui.text(value).text_size(15.0).font_semibold();
        if let Some(color) = color {
            text = text.text_color(color);
        }
        text.truncate();
    });
}

fn segmented_bar(ui: &mut Ui, height: f32, segments: &[(f64, Color)]) {
    let active: Vec<(f64, Color)> = segments
        .iter()
        .copied()
        .filter(|(fraction, _)| *fraction > 0.0)
        .collect();
    ui.canvas(Sizing::FILL, height).paint(move |p| {
        let (w, h) = p.size();
        if w <= 0.0 {
            return;
        }
        let t = p.theme();
        p.rounded(Rect::new(0.0, 0.0, w, h), h / 2.0, t.muted);
        if active.is_empty() {
            return;
        }
        let gap = if active.len() > 1 { 2.0 } else { 0.0 };
        let mut x = 0.0f32;
        let remaining: f64 = active.iter().map(|(fraction, _)| *fraction).sum();
        for (index, (fraction, color)) in active.iter().enumerate() {
            let weight = if remaining > 0.0 {
                *fraction / remaining
            } else {
                0.0
            };
            let mut width = (weight * w as f64) as f32;
            if index + 1 == active.len() {
                width = (w - x).max(0.0);
            }
            if width <= 0.0 {
                continue;
            }
            let drawn = (width - gap).max(1.0);
            p.rounded(Rect::new(x, 0.0, drawn, h), h / 2.0, *color);
            x += width;
        }
    });
}

pub(super) fn hint(ui: &mut Ui, text: &str) {
    ui.text(text)
        .text_size(12.0)
        .muted()
        .line_height(19.0)
        .w_fill();
}

/// Right-panel text action: ghost button with hover/pressed feedback and a pointer cursor.
fn inspector_link_button(ui: &mut Ui, label: &str) -> bool {
    inspector_ghost_button(ui, label)
}

fn inspector_ghost_button(ui: &mut Ui, label: &str) -> bool {
    let resp = ui.button(label).ghost().small().response();
    if resp.hovered() {
        ui.set_cursor(CursorIcon::Pointer);
    }
    resp.clicked()
}

pub(super) fn inspector_outline_button(ui: &mut Ui, label: &str, disabled: bool) -> bool {
    let resp = ui
        .button(label)
        .outline()
        .small()
        .disabled(disabled)
        .response();
    if resp.hovered() && !disabled {
        ui.set_cursor(CursorIcon::Pointer);
    }
    resp.clicked()
}

fn inspector_tab(
    ui: &mut Ui,
    label: &str,
    count: Option<u32>,
    failures: u32,
    selected: bool,
) -> bool {
    let t = ui.theme();
    let base = Style::row()
        .h(28)
        .px(8)
        .gap(5)
        .items_center()
        .rounded(8)
        .bg(if selected {
            t.foreground
        } else {
            theme::transparent()
        });
    let (_, resp) = ui
        .container(base)
        .hover(|s| if selected { s } else { s.bg(t.muted) })
        .active(|s| if selected { s } else { s.bg(t.border) })
        .children_with_response(|ui| {
            let color = if selected {
                t.background
            } else {
                t.muted_foreground
            };
            ui.text(label)
                .text_size(12.5)
                .font_medium()
                .text_color(color);
            if let Some(count) = count {
                if count > 0 {
                    ui.text(format_args!("{count}"))
                        .text_size(11.0)
                        .text_color(if selected {
                            t.background.mix(t.foreground, 0.25)
                        } else {
                            t.muted_foreground
                        });
                }
            }
            if failures > 0 {
                ui.container(
                    Style::row()
                        .h(18)
                        .px(5)
                        .items_center()
                        .rounded(5)
                        .bg(theme::soft(&t, t.danger)),
                )
                .children(|ui| {
                    ui.text(format!("{failures} 失败"))
                        .text_size(10.5)
                        .text_color(t.danger)
                        .font_medium();
                });
            }
        });
    if resp.hovered() {
        ui.set_cursor(CursorIcon::Pointer);
    }
    resp.clicked()
}

pub(super) fn file_basename(path: &str) -> String {
    path.rsplit(['/', '\\']).next().unwrap_or(path).to_string()
}

/// Shows files inside the workspace relative to it, so the list stays short even when the
/// tool used an absolute path.
pub(super) fn workspace_relative(path: &str, workspace: &Path) -> String {
    let ws = workspace.to_string_lossy();
    let prefix = ws.trim_end_matches(['/', '\\']);
    if prefix.is_empty() {
        return path.to_string();
    }
    let prefix_chars = prefix.chars().count();
    let head: String = path.chars().take(prefix_chars).collect();
    let norm = |value: &str| value.replace('\\', "/").to_lowercase();
    if head.chars().count() == prefix_chars && norm(&head) == norm(prefix) {
        let rest: String = path.chars().skip(prefix_chars).collect();
        let trimmed_rest = rest.trim_start_matches(['/', '\\']);
        if trimmed_rest.len() < rest.len() && !trimmed_rest.is_empty() {
            return trimmed_rest.to_string();
        }
    }
    path.to_string()
}
