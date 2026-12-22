//! Separate Diff window: side-by-side or inline lines, unchanged-content folding, change
//! navigation and the editor/rollback actions of one changed file.

use super::{
    file_basename, hairline, hint, inspector_outline_button, workspace_relative, ChangedFile,
};
use crate::app::OnezApp;
use crate::theme;
use crate::widgets;
use cpui::{
    Align, Color, CursorIcon, IconName, Key, Options, Response, Scrollbar, Style, Theme, Ui, Window,
};
use onez_core::diff::{self as file_diff, DiffRow, DiffRowKind};
use std::path::PathBuf;

/// Minimum, default and minimum-rest sizes of the Diff window.
const DIFF_MIN_WIDTH: f32 = 640.0;
const DIFF_MIN_HEIGHT: f32 = 420.0;
const DIFF_DEFAULT_WIDTH: f32 = 1080.0;
const DIFF_DEFAULT_HEIGHT: f32 = 760.0;

const DIFF_FONT_SIZE: f32 = 12.0;
const DIFF_ROW_HEIGHT: f32 = 20.0;
const LINE_NUM_WIDTH: f32 = 44.0;
const MARKER_WIDTH: f32 = 16.0;
/// Unchanged lines kept around each changed block when unchanged content is folded.
const FOLD_CONTEXT: usize = 3;

/// How the Diff window lays out a file's lines.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiffLayout {
    /// Old lines on the left, new lines on the right.
    SideBySide,
    /// Removed and added lines interleaved in one column.
    Inline,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DisplayEntry {
    Row(usize),
    /// A marker standing in for `hidden` unchanged rows while folded.
    Fold(usize),
}

/// Open file and derived diff of the separate Diff window.
///
/// Snapshots its source `session_id` and `workspace` so the Diff window stays self-contained
/// even when the user switches conversations or workspaces in the main window.
pub(crate) struct DiffWindowState {
    session_id: Option<String>,
    workspace: PathBuf,
    file: ChangedFile,
    turn: Option<usize>,
    can_rollback: bool,
    layout: DiffLayout,
    fold_unchanged: bool,
    rows: Vec<DiffRow>,
    /// Full-row ranges of each contiguous changed block.
    hunks: Vec<(usize, usize)>,
    entries: Vec<DisplayEntry>,
    /// Display entry holding the first changed row of each hunk.
    hunk_display: Vec<usize>,
    selected_hunk: Option<usize>,
    pending_scroll: Option<usize>,
    /// Shared scroll offset of both side-by-side panes, in logical pixels.
    scroll_target: Option<(f32, f32)>,
    max_old_units: f32,
    max_new_units: f32,
}

impl DiffWindowState {
    #[allow(clippy::too_many_arguments)]
    fn new(
        session_id: Option<String>,
        workspace: PathBuf,
        file: ChangedFile,
        turn: Option<usize>,
        can_rollback: bool,
        layout: DiffLayout,
        fold_unchanged: bool,
    ) -> DiffWindowState {
        let rows = file_diff::diff_rows(&file.old, &file.new);
        let hunks = compute_hunks(&rows);
        let mut state = DiffWindowState {
            session_id,
            workspace,
            file,
            turn,
            can_rollback,
            layout,
            fold_unchanged,
            rows,
            hunks,
            entries: Vec::new(),
            hunk_display: Vec::new(),
            selected_hunk: None,
            pending_scroll: None,
            scroll_target: None,
            max_old_units: 0.0,
            max_new_units: 0.0,
        };
        state.recalculate_widths();
        state.rebuild_entries();
        state
    }

    fn recalculate_widths(&mut self) {
        let mut max_old_units = 0.0f32;
        let mut max_new_units = 0.0f32;
        for row in &self.rows {
            if row.kind != DiffRowKind::Insert {
                max_old_units = max_old_units.max(line_units(&row.old_text));
            }
            if row.kind != DiffRowKind::Delete {
                max_new_units = max_new_units.max(line_units(&row.new_text));
            }
        }
        self.max_old_units = max_old_units;
        self.max_new_units = max_new_units;
    }

    fn rebuild_entries(&mut self) {
        self.entries.clear();
        self.hunk_display.clear();
        let mut row_display: Vec<Option<usize>> = vec![None; self.rows.len()];
        if self.fold_unchanged && !self.hunks.is_empty() {
            let mut ranges: Vec<(usize, usize)> = Vec::new();
            for &(start, end) in &self.hunks {
                let from = start.saturating_sub(FOLD_CONTEXT);
                let to = (end + FOLD_CONTEXT).min(self.rows.len());
                if let Some(last) = ranges.last_mut() {
                    if from <= last.1 {
                        last.1 = last.1.max(to);
                        continue;
                    }
                }
                ranges.push((from, to));
            }
            let mut cursor = 0usize;
            for (from, to) in ranges {
                if from > cursor {
                    self.entries.push(DisplayEntry::Fold(from - cursor));
                }
                for (offset, slot) in row_display[from..to].iter_mut().enumerate() {
                    let index = from + offset;
                    *slot = Some(self.entries.len());
                    self.entries.push(DisplayEntry::Row(index));
                }
                cursor = to;
            }
            if cursor < self.rows.len() {
                self.entries.push(DisplayEntry::Fold(self.rows.len() - cursor));
            }
        } else {
            for (index, slot) in row_display.iter_mut().enumerate() {
                *slot = Some(self.entries.len());
                self.entries.push(DisplayEntry::Row(index));
            }
        }
        self.hunk_display = self
            .hunks
            .iter()
            .map(|&(start, _)| row_display[start].unwrap_or(0))
            .collect();
    }

    fn set_fold(&mut self, fold: bool) {
        if self.fold_unchanged == fold {
            return;
        }
        self.fold_unchanged = fold;
        self.rebuild_entries();
        if let Some(index) = self.selected_hunk {
            self.pending_scroll = self.hunk_display.get(index).copied();
        }
    }

    /// Moves to the previous (`-1`) or next (`1`) changed block, wrapping around.
    fn navigate(&mut self, delta: isize) {
        if self.hunks.is_empty() {
            return;
        }
        let count = self.hunks.len() as isize;
        let next = match self.selected_hunk {
            Some(index) => (index as isize + delta).rem_euclid(count) as usize,
            None if delta >= 0 => 0,
            None => self.hunks.len() - 1,
        };
        self.selected_hunk = Some(next);
        self.pending_scroll = self.hunk_display.get(next).copied();
    }

    fn entry_height(&self, entry: DisplayEntry) -> f32 {
        match entry {
            DisplayEntry::Fold(_) => DIFF_ROW_HEIGHT,
            DisplayEntry::Row(index) => {
                if self.layout == DiffLayout::Inline
                    && self.rows[index].kind == DiffRowKind::Replace
                {
                    DIFF_ROW_HEIGHT * 2.0
                } else {
                    DIFF_ROW_HEIGHT
                }
            }
        }
    }

    /// Vertical offset of the start of `index` in the visible entries.
    fn entry_offset(&self, index: usize) -> f32 {
        self.entries
            .iter()
            .take(index)
            .map(|entry| self.entry_height(*entry))
            .sum()
    }

    fn hunk_position(&self) -> String {
        match self.selected_hunk {
            Some(index) => format!("{}/{}", index + 1, self.hunks.len()),
            None => format!("0/{}", self.hunks.len()),
        }
    }
}

/// Approximate monospace width in units of one ASCII character, accounting for wide characters
/// and tabs so long lines can be given enough width to avoid clipping.
fn line_units(text: &str) -> f32 {
    text.chars()
        .map(|ch| match ch {
            '\t' => 4.0,
            ch if ch.is_ascii() => 1.0,
            _ => 2.0,
        })
        .sum()
}

fn units_to_px(units: f32) -> f32 {
    units * DIFF_FONT_SIZE * 0.66 + 32.0
}

fn compute_hunks(rows: &[DiffRow]) -> Vec<(usize, usize)> {
    let mut hunks = Vec::new();
    let mut start: Option<usize> = None;
    for (index, row) in rows.iter().enumerate() {
        let changed = row.kind != DiffRowKind::Equal;
        match (start, changed) {
            (None, true) => start = Some(index),
            (Some(begin), false) => {
                hunks.push((begin, index));
                start = None;
            }
            _ => {}
        }
    }
    if let Some(begin) = start {
        hunks.push((begin, rows.len()));
    }
    hunks
}

impl OnezApp {
    /// Window identity of the separate Diff window.
    pub fn diff_window() -> Window {
        Window::named("1z-diff")
    }

    /// Reopens the last Diff window, or picks the selected (else first) changed file. When the
    /// session's changes changed since the window last opened, the file content is refreshed
    /// while the layout and folding preferences are kept.
    pub(crate) fn open_diff_window_for_shortcut(&mut self, ui: &mut Ui) {
        if self.page != crate::app::Page::Task {
            return;
        }
        self.ensure_changes_cache();
        let picked = {
            let Some(cache) = self.changes_cache.as_ref() else {
                self.open_diff_window(ui);
                return;
            };
            let list = super::change_list::ChangeList::new(
                cache,
                self.changes_mode,
                self.show_process_artifacts,
            );
            list.preview(self.changes_selected.as_deref()).map(|row| {
                (
                    row.key.clone(),
                    row.file.clone(),
                    row.turn,
                    list.can_rollback(row),
                )
            })
        };
        if let Some((key, file, turn, can_rollback)) = picked {
            let active_session = self.active_session_id();
            let unchanged = self.diff_view.as_ref().is_some_and(|view| {
                view.session_id == active_session
                    && view.file.path == file.path
                    && view.turn == turn
            });
            self.changes_selected = Some(key);
            if !unchanged || self.diff_view.is_none() {
                self.diff_view = Some(DiffWindowState::new(
                    active_session,
                    self.workspace.clone(),
                    file,
                    turn,
                    can_rollback,
                    self.diff_layout,
                    self.diff_fold_unchanged,
                ));
            } else if let Some(view) = self.diff_view.as_mut() {
                view.workspace = self.workspace.clone();
                view.can_rollback = can_rollback;
                view.file = file;
                view.rows = file_diff::diff_rows(&view.file.old, &view.file.new);
                view.hunks = compute_hunks(&view.rows);
                view.selected_hunk = None;
                view.scroll_target = None;
                view.rebuild_entries();
                view.recalculate_widths();
            }
            self.open_diff_window(ui);
        } else if self.diff_view.as_ref().is_some_and(|view| !view.rows.is_empty()) {
            self.open_diff_window(ui);
        } else {
            self.pending_toast = Some("本次会话还没有可查看的文件变更".into());
        }
    }

    /// Shows `file` in the separate Diff window, replacing its previous content.
    pub(crate) fn show_diff_window(
        &mut self,
        ui: &mut Ui,
        file: &ChangedFile,
        turn: Option<usize>,
        can_rollback: bool,
    ) {
        self.diff_view = Some(DiffWindowState::new(
            self.active_session_id(),
            self.workspace.clone(),
            file.clone(),
            turn,
            can_rollback,
            self.diff_layout,
            self.diff_fold_unchanged,
        ));
        self.open_diff_window(ui);
    }

    /// Disables rollback on an open Diff window when the matching file was rolled back from the
    /// main window, without blanking the Diff window or touching another session's diff.
    pub(crate) fn mark_diff_view_rolled_back(
        &mut self,
        session_id: Option<&str>,
        path: Option<&str>,
    ) {
        if let Some(view) = self.diff_view.as_mut() {
            let same_session = view.session_id.as_deref() == session_id;
            let same_file = path.is_none_or(|p| view.file.path == p);
            if same_session && same_file {
                view.can_rollback = false;
            }
        }
    }

    fn open_diff_window(&mut self, ui: &mut Ui) {
        let name = self
            .diff_view
            .as_ref()
            .map(|view| {
                let display = workspace_relative(&view.file.path, &view.workspace);
                display
                    .rsplit(['/', '\\'])
                    .next()
                    .unwrap_or(&display)
                    .to_string()
            })
            .unwrap_or_else(|| "Diff".to_string());
        let options = Options::new(format!("Diff · {name} - {}", theme::APP_NAME))
            .size(DIFF_DEFAULT_WIDTH, DIFF_DEFAULT_HEIGHT)
            .min_size(DIFF_MIN_WIDTH, DIFF_MIN_HEIGHT)
            .parent(Window::MAIN)
            .centered();
        ui.open_window(Self::diff_window(), options);
    }
    /// Builds the whole Diff window frame.
    pub(crate) fn diff_window_ui(&mut self, ui: &mut Ui) {
        let t = ui.theme();
        let Some(mut view) = self.diff_view.take() else {
            ui.container(Style::column().fill().center().gap(10)).children(|ui| {
                hint(ui, "没有可显示的 Diff。");
                if ui.button("关闭").outline().small().clicked() {
                    ui.close_window();
                }
            });
            return;
        };
        let display = workspace_relative(&view.file.path, &view.workspace).replace('\\', "/");
        let (name, dir) = split_path(&display);
        ui.set_title(format!("Diff · {name} - {}", theme::APP_NAME));
        let mut close = false;
        if ui.take_key(Key::F7) {
            view.navigate(1);
        }
        let mut open_external = false;
        let mut rollback = false;
        let mut fold_bar_clicked = false;

        ui.container(Style::column().fill().bg(t.background)).children(|ui| {
            ui.row()
                .w_fill()
                .px(14)
                .py(10)
                .gap(8)
                .items_center()
                .children(|ui| {
                    ui.icon(IconName::AngleBrackets)
                        .size(15)
                        .text_color(t.accent);
                    ui.text(name).text_size(13.5).font_semibold().truncate();
                    if !dir.is_empty() {
                        ui.text(dir).text_size(11.5).muted().truncate();
                    }
                    ui.text(format!("+{}", view.file.added))
                        .text_size(11.5)
                        .text_color(t.success)
                        .font_medium();
                    ui.text(format!("-{}", view.file.removed))
                        .text_size(11.5)
                        .text_color(t.danger)
                        .font_medium();
                    ui.spacer();
                    if inspector_outline_button(ui, "在编辑器打开", false) {
                        open_external = true;
                    }
                    if view.can_rollback
                        && inspector_outline_button(ui, "回滚此文件", false)
                    {
                        rollback = true;
                    }
                    if widgets::icon_button(ui, IconName::Close, "关闭 Diff 窗口") {
                        close = true;
                    }
                });
            hairline(ui, &t);
            ui.row()
                .w_fill()
                .px(14)
                .py(6)
                .gap(6)
                .items_center()
                .bg(theme::sidebar_bg(&t))
                .children(|ui| {
                    if widgets::icon_button(ui, IconName::ArrowUp, "上一处变更") {
                        view.navigate(-1);
                    }
                    if widgets::icon_button(ui, IconName::ArrowDown, "下一处变更") {
                        view.navigate(1);
                    }
                    ui.text(view.hunk_position())
                        .text_size(11.5)
                        .muted();
                    ui.spacer();
                    let mut layout = view.layout;
                    let changed = ui
                        .segmented(&mut layout)
                        .small()
                        .aria_label("Diff 布局")
                        .children(|group| {
                            group
                                .item(DiffLayout::SideBySide, "左右")
                                .icon(IconName::Compare)
                                .tooltip("左右对照显示 Diff");
                            group
                                .item(DiffLayout::Inline, "内联")
                                .icon(IconName::SingleColumn)
                                .tooltip("内联显示 Diff");
                        });
                    if changed || layout != view.layout {
                        view.layout = layout;
                        view.scroll_target = None;
                    }
                    ui.container(Style::default().w(1).h(18).bg(t.border))
                        .children(|_| {});
                    let (fold_label, fold_icon, fold_tooltip) = if view.fold_unchanged {
                        (
                            "展开全部",
                            IconName::ExpandAll,
                            "展开全部内容",
                        )
                    } else {
                        (
                            "折叠未变更",
                            IconName::CollapseAll,
                            "折叠未更改的内容",
                        )
                    };
                    let resp = ui
                        .button(fold_label)
                        .icon(fold_icon)
                        .ghost()
                        .small()
                        .tooltip(fold_tooltip)
                        .response();
                    if resp.hovered() {
                        ui.set_cursor(CursorIcon::Pointer);
                    }
                    if resp.clicked() {
                        view.set_fold(!view.fold_unchanged);
                    }
                    ui.text("F7 下一处变更")
                        .text_size(11.0)
                        .muted();
                });
            hairline(ui, &t);
            if view.file.running && view.file.old.is_empty() && view.file.new.is_empty() {
                ui.container(Style::column().fill().center()).children(|ui| {
                    hint(ui, "文件正在写入…");
                });
            } else if view.rows.is_empty() {
                ui.container(Style::column().fill().center()).children(|ui| {
                    hint(ui, "没有可显示的差异内容。");
                });
            } else {
                let pending_scroll = view.pending_scroll.take();
                diff_body(ui, &mut view, pending_scroll, &mut fold_bar_clicked);
            }
        });

        self.diff_layout = view.layout;
        self.diff_fold_unchanged = view.fold_unchanged;
        if fold_bar_clicked {
            view.set_fold(false);
            self.diff_fold_unchanged = view.fold_unchanged;
        }
        if open_external {
            let session_id = view.session_id.as_deref().unwrap_or("diff");
            if let Err(err) = self.write_and_launch_diff(
                session_id,
                &view.file.path,
                &view.file.old,
                &view.file.new,
            ) {
                ui.toast(&err);
            }
        }
        if rollback {
            match super::changes::rollback_file_in_workspace(&view.workspace, &view.file) {
                Ok(()) => {
                    if self.active_session_id() == view.session_id {
                        self.rolled_back_paths.insert(view.file.path.clone());
                        self.changes_cache = None;
                        self.changes_selected = None;
                    }
                    self.diff_view = None;
                    self.pending_toast = Some(format!("已回滚 {}", file_basename(&view.file.path)));
                    ui.close_window();
                    return;
                }
                Err(err) => {
                    let message = format!("回滚失败：{err}");
                    ui.toast(&message);
                    self.pending_toast = Some(message);
                }
            }
        }
        if close {
            ui.close_window();
        }
        self.diff_view = Some(view);
    }
}

fn diff_body(
    ui: &mut Ui,
    view: &mut DiffWindowState,
    pending: Option<usize>,
    fold_bar_clicked: &mut bool,
) {
    let t = ui.theme();
    let window_w = ui.window_size().0;
    let inline_row_w = (LINE_NUM_WIDTH * 2.0
        + MARKER_WIDTH
        + units_to_px(view.max_old_units.max(view.max_new_units)))
    .max(window_w - 8.0);
    match view.layout {
        DiffLayout::Inline => {
            let (_, scroll) = ui
                .scroll()
                .fill()
                .both_axes()
                .scrollbar(Scrollbar::Auto)
                .children_with_response(|ui| {
                    for entry in &view.entries {
                        match *entry {
                            DisplayEntry::Row(index) => {
                                let row = &view.rows[index];
                                inline_rows(ui, &t, row, inline_row_w);
                            }
                            DisplayEntry::Fold(hidden) => {
                                if fold_marker(ui, &t, hidden, inline_row_w, inline_row_w, true) {
                                    *fold_bar_clicked = true;
                                }
                            }
                        }
                    }
                });
            if let Some(index) = pending {
                if index < view.entries.len() {
                    let offset = view.entry_offset(index) - 2.0 * DIFF_ROW_HEIGHT;
                    ui.set_scroll_offset(&scroll, offset.max(0.0));
                }
            }
        }
        DiffLayout::SideBySide => {
            // Both panes always split the width equally and scroll horizontally together with
            // one shared offset, so long lines stay aligned line for line.
            let pane_w = ((window_w - 1.0) / 2.0).max(160.0);
            let content_w = (LINE_NUM_WIDTH + MARKER_WIDTH
                + units_to_px(view.max_old_units.max(view.max_new_units)))
                .max(pane_w);
            let previous = view.scroll_target;
            let mut panes: Option<(Response, Response)> = None;
            ui.row().w_fill().h_fill().children(|ui| {
                let (_, left) = ui
                    .scroll()
                    .w(pane_w)
                    .h_fill()
                    .both_axes()
                    .scrollbar(Scrollbar::Auto)
                    .children_with_response(|ui| {
                        render_side_pane(ui, &t, view, true, content_w, pane_w, fold_bar_clicked);
                    });
                ui.container(Style::default().w(1).h_fill().bg(t.border))
                    .children(|_| {});
                let (_, right) = ui
                    .scroll()
                    .w(pane_w)
                    .h_fill()
                    .both_axes()
                    .scrollbar(Scrollbar::Auto)
                    .children_with_response(|ui| {
                        render_side_pane(ui, &t, view, false, content_w, pane_w, fold_bar_clicked);
                    });
                panes = Some((left, right));
            });
            let Some((left, right)) = panes else {
                return;
            };
            let (lx, ly) = (ui.scroll_offset_x(&left), ui.scroll_offset(&left));
            let (rx, ry) = (ui.scroll_offset_x(&right), ui.scroll_offset(&right));
            let (px, py) = previous.unwrap_or((lx.min(rx), ly.min(ry)));
            // Whichever pane moved since the last frame drives both axes.
            let x = if (lx - px).abs() > 0.5 { lx } else { rx };
            let y = if (ly - py).abs() > 0.5 { ly } else { ry };
            if (x - lx).abs() > 0.5 {
                ui.set_scroll_offset_x(&left, x);
            }
            if (x - rx).abs() > 0.5 {
                ui.set_scroll_offset_x(&right, x);
            }
            let target_y = match pending {
                Some(index) if index < view.entries.len() => {
                    (view.entry_offset(index) - 2.0 * DIFF_ROW_HEIGHT).max(0.0)
                }
                _ => y,
            };
            if (target_y - ly).abs() > 0.5 {
                ui.set_scroll_offset(&left, target_y);
            }
            if (target_y - ry).abs() > 0.5 {
                ui.set_scroll_offset(&right, target_y);
            }
            view.scroll_target = Some((x, target_y));
        }
    }
}

fn render_side_pane(
    ui: &mut Ui,
    t: &Theme,
    view: &DiffWindowState,
    old_side: bool,
    content_w: f32,
    pane_w: f32,
    fold_bar_clicked: &mut bool,
) {
    for entry in &view.entries {
        match *entry {
            DisplayEntry::Row(index) => {
                let row = &view.rows[index];
                side_cell_for(ui, t, content_w, row, old_side);
            }
            DisplayEntry::Fold(hidden) => {
                if fold_marker(ui, t, hidden, content_w, pane_w, old_side) {
                    *fold_bar_clicked = true;
                }
            }
        }
    }
}

fn side_cell_for(ui: &mut Ui, t: &Theme, width: f32, row: &DiffRow, old_side: bool) {
    let (bg, marker, fg) = side_look(t, row, old_side);
    side_cell(
        ui,
        t,
        width,
        if old_side { row.old_line } else { row.new_line },
        if old_side {
            &row.old_text
        } else {
            &row.new_text
        },
        bg,
        marker,
        fg,
    );
}

fn side_look(t: &Theme, row: &DiffRow, old_side: bool) -> (Color, &'static str, Color) {
    let (old_bg, new_bg) = match row.kind {
        DiffRowKind::Equal => (theme::transparent(), theme::transparent()),
        DiffRowKind::Delete => (removed_bg(t), theme::transparent()),
        DiffRowKind::Insert => (theme::transparent(), added_bg(t)),
        DiffRowKind::Replace => (removed_bg(t), added_bg(t)),
    };
    let old_marker = match row.kind {
        DiffRowKind::Delete | DiffRowKind::Replace => "-",
        _ => " ",
    };
    let new_marker = match row.kind {
        DiffRowKind::Insert | DiffRowKind::Replace => "+",
        _ => " ",
    };
    let fg = if row.kind == DiffRowKind::Equal {
        t.secondary_foreground
    } else {
        t.foreground
    };
    if old_side {
        (old_bg, old_marker, fg)
    } else {
        (new_bg, new_marker, fg)
    }
}

fn removed_bg(t: &Theme) -> Color {
    t.danger.mix(t.surface, 0.86)
}

fn added_bg(t: &Theme) -> Color {
    t.success.mix(t.surface, 0.86)
}

#[allow(clippy::too_many_arguments)]
fn side_cell(
    ui: &mut Ui,
    t: &Theme,
    width: f32,
    line: Option<u32>,
    text: &str,
    bg: Color,
    marker: &str,
    fg: Color,
) {
    let marker_color = match marker {
        "-" => t.danger,
        "+" => t.success,
        _ => t.muted_foreground,
    };
    ui.container(
        Style::row()
            .w(width)
            .h(DIFF_ROW_HEIGHT)
            .bg(bg)
            .items_center(),
    )
    .children(|ui| {
        ui.text(line.map(|n| n.to_string()).unwrap_or_default())
            .mono()
            .text_size(11.0)
            .muted()
            .text_align(Align::End)
            .w(LINE_NUM_WIDTH);
        ui.text(marker)
            .mono()
            .text_size(11.0)
            .text_color(marker_color)
            .text_align(Align::Center)
            .w(MARKER_WIDTH);
        ui.text(text)
            .mono()
            .text_size(DIFF_FONT_SIZE)
            .line_height(DIFF_ROW_HEIGHT)
            .text_color(fg)
            .truncate()
            .w_fill();
    });
}

fn inline_rows(ui: &mut Ui, t: &Theme, row: &DiffRow, row_w: f32) {
    match row.kind {
        DiffRowKind::Equal => {
            inline_line(
                ui,
                t,
                row.old_line,
                row.new_line,
                " ",
                &row.old_text,
                theme::transparent(),
                t.secondary_foreground,
                row_w,
            );
        }
        DiffRowKind::Delete => {
            inline_line(
                ui,
                t,
                row.old_line,
                None,
                "-",
                &row.old_text,
                removed_bg(t),
                t.foreground,
                row_w,
            );
        }
        DiffRowKind::Insert => {
            inline_line(
                ui,
                t,
                None,
                row.new_line,
                "+",
                &row.new_text,
                added_bg(t),
                t.foreground,
                row_w,
            );
        }
        DiffRowKind::Replace => {
            inline_line(
                ui,
                t,
                row.old_line,
                None,
                "-",
                &row.old_text,
                removed_bg(t),
                t.foreground,
                row_w,
            );
            inline_line(
                ui,
                t,
                None,
                row.new_line,
                "+",
                &row.new_text,
                added_bg(t),
                t.foreground,
                row_w,
            );
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn inline_line(
    ui: &mut Ui,
    t: &Theme,
    old_line: Option<u32>,
    new_line: Option<u32>,
    marker: &str,
    text: &str,
    bg: Color,
    fg: Color,
    row_w: f32,
) {
    let marker_color = match marker {
        "-" => t.danger,
        "+" => t.success,
        _ => t.muted_foreground,
    };
    ui.container(
        Style::row()
            .w(row_w)
            .h(DIFF_ROW_HEIGHT)
            .bg(bg)
            .items_center(),
    )
    .children(|ui| {
        ui.text(old_line.map(|n| n.to_string()).unwrap_or_default())
            .mono()
            .text_size(11.0)
            .muted()
            .text_align(Align::End)
            .w(LINE_NUM_WIDTH);
        ui.text(new_line.map(|n| n.to_string()).unwrap_or_default())
            .mono()
            .text_size(11.0)
            .muted()
            .text_align(Align::End)
            .w(LINE_NUM_WIDTH);
        ui.text(marker)
            .mono()
            .text_size(11.0)
            .text_color(marker_color)
            .text_align(Align::Center)
            .w(MARKER_WIDTH);
        ui.text(text)
            .mono()
            .text_size(DIFF_FONT_SIZE)
            .line_height(DIFF_ROW_HEIGHT)
            .text_color(fg)
            .truncate()
            .w_fill();
    });
}

fn fold_marker(
    ui: &mut Ui,
    t: &Theme,
    hidden: usize,
    rect_w: f32,
    align_w: f32,
    labelled: bool,
) -> bool {
    let (_, resp) = ui
        .container(
            Style::row()
                .w(rect_w)
                .h(DIFF_ROW_HEIGHT)
                .bg(theme::soft(t, t.accent))
                .items_center()
                .justify_start()
                .gap(6),
        )
        .hover(|s| s.bg(theme::softer(t, t.accent)))
        .children_with_response(|ui| {
            // The label stays inside the visible pane while the bar spans the full content width.
            ui.container(
                Style::row()
                    .w(align_w)
                    .justify_center()
                    .items_center()
                    .gap(6),
            )
            .children(|ui| {
                if labelled {
                    ui.icon(IconName::ExpandAll)
                        .size(12)
                        .text_color(t.accent);
                    ui.text(format!("已折叠 {hidden} 行未变更内容 · 点击展开全部"))
                        .text_size(11.5)
                        .text_color(t.accent)
                        .truncate();
                }
            });
        });
    if resp.hovered() {
        ui.set_cursor(CursorIcon::Pointer);
    }
    if labelled {
        ui.tooltip(&resp, "展开全部内容");
    }
    resp.clicked()
}

fn split_path(path: &str) -> (&str, &str) {
    let trimmed = path.trim_end_matches(['/', '\\']);
    match trimmed.rfind(['/', '\\']) {
        Some(index) => (&trimmed[index + 1..], &trimmed[..index]),
        None => (trimmed, ""),
    }
}
