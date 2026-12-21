//! Changed file list, pinned turn headers, inline diff and per-file rollback.

use super::change_list::{ChangeList, ChangeRow, TurnHeaderInfo};
use super::editor::launch_diff;
use super::{
    file_basename, hairline, hint, inspector_link_button, inspector_outline_button,
    workspace_relative, ChangedFile,
};
use crate::app::{find_tool_result, ChangesMode, OnezApp};
use crate::theme;
use crate::widgets;
use cpui::{Color, CursorIcon, IconName, Place, Rect, Response, Style, Theme, Ui};
use onez_core::diff::{self as file_diff, ChangeKind as FileChangeKind, DiffLineKind};
use onez_core::types::{AgentMessage, Content};
use onez_core::util;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

enum ChangeRowOutcome {
    None,
    Preview,
    Rollback,
    Open,
}

impl OnezApp {
    pub(super) fn inspector_changes(&mut self, ui: &mut Ui) {
        let Some(cache) = self.changes_cache.as_ref() else {
            return;
        };
        let t = ui.theme();
        let workspace = &self.workspace;
        let mode = self.changes_mode;
        let show_artifacts = self.show_process_artifacts;
        let list = ChangeList::new(cache, mode, show_artifacts);
        let (hidden_count, added, removed) = (list.artifacts, list.added, list.removed);
        let preview = list.preview(self.changes_preview.as_deref());
        if self.changes_preview.as_deref() != preview.map(|row| row.key.as_str()) {
            self.changes_preview = preview.map(|row| row.key.clone());
        }
        let previous_rects = &self.changes_row_rects;
        let pointer = ui.pointer();
        let mut next_rects: HashMap<String, Rect> = HashMap::new();
        let collapsed_turns = &self.changes_collapsed_turns;
        let mut toggle_turn: Option<usize> = None;
        let latest = list.latest_rows();

        let mut set_preview: Option<String> = None;
        let mut rollback_file: Option<ChangedFile> = None;
        let mut rollback_all = None;
        let mut open_diff: Option<(String, Option<usize>)> = None;
        let mut toggle_artifacts = false;

        ui.column().w_fill().h_fill().gap(8).children(|ui| {
            ui.segmented(&mut self.changes_mode)
                .small()
                .w_fill()
                .aria_label("变更视图")
                .children(|group| {
                    group.item(ChangesMode::ByTurn, "按轮次");
                    group.item(ChangesMode::Overall, "整体");
                });

            // Totals header with batch actions.
            ui.row().w_fill().items_center().gap(6).children(|ui| {
                ui.text(format!("{} 个文件", list.rows.len()))
                    .text_size(13.5)
                    .font_semibold();
                if added > 0 || removed > 0 {
                    ui.text(format_args!("+{added}"))
                        .text_size(12.0)
                        .text_color(t.success)
                        .font_medium();
                    ui.text(format_args!("-{removed}"))
                        .text_size(12.0)
                        .text_color(t.danger)
                        .font_medium();
                }
                ui.spacer();
                if inspector_outline_button(
                    ui,
                    "回滚本轮改动",
                    latest.iter().all(|row| !row.file.has_success),
                ) {
                    // Only own file contents once an action needs to invalidate the cache.
                    rollback_all = Some(
                        latest
                            .iter()
                            .filter(|row| row.file.has_success)
                            .map(|row| row.file.clone())
                            .collect::<Vec<_>>(),
                    );
                }
            });

            if hidden_count > 0 || show_artifacts {
                let text = match (show_artifacts, hidden_count) {
                    (true, 0) => "过程产物已全部显示".to_string(),
                    (true, _) => format!("隐藏 {hidden_count} 个过程产物"),
                    (false, _) => format!("已隐藏 {hidden_count} 个过程产物 · 显示"),
                };
                ui.row().w_fill().items_center().children(|ui| {
                    toggle_artifacts = inspector_link_button(ui, &text);
                });
            }

            let mut preview_height = self.changes_preview_height;
            ui.resizable(&mut preview_height)
                .vertical()
                .size_second()
                .min(110.0)
                .max(520.0)
                .min_rest(150.0)
                .first(|ui| {
                    let mut turn_header_rects: Vec<(usize, Rect)> = Vec::new();
                    let (_, scroll) = ui
                        .scroll()
                        .w_fill()
                        .fill()
                        .gap(1)
                        .scrollbar_gutter()
                        .children_with_response(|ui| {
                            if list.rows.is_empty() {
                                if hidden_count > 0 {
                                    hint(ui, "本次会话只产生了过程产物，已默认隐藏。");
                                } else {
                                    hint(ui, "本次会话还没有文件变更。智能体写入或编辑文件后会显示在这里。");
                                }
                            }
                            let mut render_row = |ui: &mut Ui, row: &ChangeRow<'_>| {
                                let hovered = pointer.is_some_and(|(x, y)| {
                                    previous_rects
                                        .get(&row.key)
                                        .is_some_and(|rect| rect.contains(x, y))
                                });
                                let (outcome, rect) = change_row(
                                    ui,
                                    &t,
                                    workspace,
                                    row.file,
                                    preview.is_some_and(|selected| selected.key == row.key),
                                    hovered,
                                    list.can_rollback(row),
                                );
                                next_rects.insert(row.key.clone(), rect);
                                match outcome {
                                    ChangeRowOutcome::None => {}
                                    ChangeRowOutcome::Preview => set_preview = Some(row.key.clone()),
                                    ChangeRowOutcome::Rollback => {
                                        rollback_file = Some(row.file.clone())
                                    }
                                    ChangeRowOutcome::Open => {
                                        open_diff = Some((row.file.path.clone(), row.turn))
                                    }
                                }
                            };
                            match mode {
                                ChangesMode::ByTurn => {
                                    for (i, info) in list.turns.iter().enumerate() {
                                        if i > 0 {
                                            ui.container(Style::default().w_fill().h(6))
                                                .children(|_| {});
                                        }
                                        let collapsed = collapsed_turns.contains(&info.index);
                                        let header = changes_turn_header(ui, &t, info, collapsed);
                                        turn_header_rects.push((info.index, header.rect()));
                                        if header.clicked() {
                                            toggle_turn = Some(info.index);
                                        }
                                        if !collapsed {
                                            for row in &list.rows[info.rows.clone()] {
                                                render_row(ui, row);
                                            }
                                        }
                                    }
                                }
                                ChangesMode::Overall => {
                                    for row in &list.rows {
                                        render_row(ui, row);
                                    }
                                }
                            }
                        });
                    if mode == ChangesMode::ByTurn {
                        if let Some(index) = changes_sticky_turn_overlay(
                            ui,
                            &t,
                            &scroll,
                            &turn_header_rects,
                            &list.turns,
                            collapsed_turns,
                        ) {
                            toggle_turn = Some(index);
                        }
                    }
                })
                .second(|ui| {
                    // Fixed inline Diff preview region below the scrolling list; its divider is
                    // draggable to resize this region.
                    ui.container(
                        Style::column()
                            .w_fill()
                            .h_fill()
                            .bg(t.surface)
                            .border(1, t.border)
                            .rounded(12)
                            .overflow_hidden(),
                    )
                    .children(|ui| {
                        if let Some(row) = preview {
                            let file = row.file;
                            let display = workspace_relative(&file.path, workspace);
                            let (name, _) = split_path(&display);
                            ui.row()
                                .w_fill()
                                .items_center()
                                .gap(6)
                                .px(10)
                                .py(8)
                                .children(|ui| {
                                    ui.text(name).text_size(13.0).font_medium().truncate();
                                    ui.text(format_args!("+{}", file.added))
                                        .text_size(11.5)
                                        .text_color(t.success)
                                        .font_medium();
                                    ui.text(format_args!("-{}", file.removed))
                                        .text_size(11.5)
                                        .text_color(t.danger)
                                        .font_medium();
                                    ui.spacer();
                                    if inspector_outline_button(ui, "在编辑器打开", false) {
                                        open_diff = Some((file.path.clone(), row.turn));
                                    }
                                    if list.can_rollback(row)
                                        && inspector_outline_button(ui, "回滚此文件", false)
                                    {
                                        rollback_file = Some(file.clone());
                                    }
                                });
                            hairline(ui, &t);
                            if file.running && file.old.is_empty() && file.new.is_empty() {
                                ui.container(Style::default().w_fill().px(12).py(10))
                                    .children(|ui| {
                                        hint(ui, "文件正在写入…");
                                    });
                            } else {
                                ui.scroll().w_fill().fill().children(|ui| {
                                    render_inline_diff(ui, &t, &file.old, &file.new);
                                });
                            }
                        } else {
                            ui.container(Style::row().w_fill().fill().center())
                                .children(|ui| {
                                    ui.text("选择上方文件查看内联 Diff")
                                        .text_size(12.0)
                                        .muted();
                                });
                        }
                    });
                });
            self.changes_preview_height = preview_height;
        });

        self.changes_row_rects = next_rects;
        if let Some(index) = toggle_turn {
            if !self.changes_collapsed_turns.remove(&index) {
                self.changes_collapsed_turns.insert(index);
            }
        }
        if toggle_artifacts {
            self.show_process_artifacts = !self.show_process_artifacts;
        }
        if let Some(key) = set_preview {
            self.changes_preview = Some(key);
        }
        if let Some(file) = rollback_file {
            match self.rollback_changed_file(&file) {
                Ok(()) => {
                    self.changes_cache = None;
                    self.changes_preview = None;
                    self.pending_toast = Some(format!("已回滚 {}", file_basename(&file.path)));
                }
                Err(err) => self.pending_toast = Some(format!("回滚失败：{err}")),
            }
        }
        if let Some(files) = rollback_all {
            let mut errors = Vec::new();
            let mut count = 0usize;
            for file in &files {
                match self.rollback_changed_file(file) {
                    Ok(()) => count += 1,
                    Err(err) => errors.push(err),
                }
            }
            if errors.is_empty() {
                self.changes_cache = None;
                self.changes_preview = None;
                self.pending_toast = Some(format!("已回滚本轮 {count} 个文件"));
            } else {
                self.pending_toast = Some(format!("部分回滚失败：{}", errors.join("；")));
            }
        }
        if let Some((path, turn)) = open_diff {
            self.open_changes_diff(&path, turn);
        }
    }

    fn rollback_changed_file(&mut self, file: &ChangedFile) -> Result<(), String> {
        let target = resolve_workspace_path(&self.workspace, &file.path);
        if file.existed_before {
            if let Some(parent) = target.parent() {
                fs::create_dir_all(parent).map_err(|err| err.to_string())?;
            }
            fs::write(&target, file.old.as_bytes()).map_err(|err| err.to_string())?;
        } else if target.exists() {
            fs::remove_file(&target).map_err(|err| err.to_string())?;
        }
        self.rolled_back_paths.insert(file.path.clone());
        Ok(())
    }

    fn open_changes_diff(&mut self, path: &str, turn: Option<usize>) {
        match self.write_diff_files(path, turn) {
            Ok((old_path, new_path, diff_path)) => {
                if let Err(err) =
                    launch_diff(&self.config.diff_command, &old_path, &new_path, &diff_path)
                {
                    self.pending_toast = Some(format!("无法打开 Diff：{err}"));
                }
            }
            Err(err) => self.pending_toast = Some(format!("无法生成 Diff：{err}")),
        }
    }

    fn write_diff_files(
        &self,
        path: &str,
        turn: Option<usize>,
    ) -> Result<(PathBuf, PathBuf, PathBuf), String> {
        let session = self
            .session
            .as_ref()
            .ok_or_else(|| "当前没有会话".to_string())?;
        let mut first_old: Option<String> = None;
        let mut last_new: Option<String> = None;
        let mut current_turn = 0usize;
        for (index, message) in session.messages.iter().enumerate() {
            if matches!(message, AgentMessage::User(_)) {
                current_turn += 1;
                continue;
            }
            let AgentMessage::Assistant(assistant) = message else {
                continue;
            };
            if turn.is_some_and(|selected| selected != current_turn) {
                continue;
            }
            for block in &assistant.content {
                let Content::ToolCall(call) = block else {
                    continue;
                };
                if !matches!(call.name.as_str(), "write" | "edit") {
                    continue;
                }
                let Some(call_path) = call.arguments.get("path").and_then(|value| value.as_str())
                else {
                    continue;
                };
                if call_path != path {
                    continue;
                }
                let result = find_tool_result(&session.messages, index + 1, &call.id);
                if result.is_some_and(|result| result.is_error) {
                    continue;
                }
                let snapshot = file_diff::load_snapshot(&self.paths, &session.id, &call.id)
                    .unwrap_or_else(|| file_diff::fallback_snapshot(&call.name, &call.arguments));
                if first_old.is_none() {
                    first_old = Some(snapshot.old);
                }
                last_new = Some(snapshot.new);
            }
        }
        let (old, new) = match first_old {
            Some(old) => (old, last_new.unwrap_or_default()),
            None => self
                .changes_cache
                .as_ref()
                .and_then(|cache| {
                    cache
                        .overall
                        .iter()
                        .find(|file| file.path == path && file.has_success)
                })
                .map(|file| (file.old.clone(), file.new.clone()))
                .ok_or_else(|| "没有可打开的变更".to_string())?,
        };
        let dir = file_diff::open_dir(&self.paths, &session.id, path);
        fs::create_dir_all(&dir).map_err(|err| err.to_string())?;
        let old_path = dir.join("old.txt");
        let new_path = dir.join("new.txt");
        let diff_path = dir.join("change.diff");
        fs::write(&old_path, &old).map_err(|err| err.to_string())?;
        fs::write(&new_path, &new).map_err(|err| err.to_string())?;
        fs::write(&diff_path, file_diff::unified_patch(path, &old, &new))
            .map_err(|err| err.to_string())?;
        Ok((old_path, new_path, diff_path))
    }
}

fn changes_turn_header(
    ui: &mut Ui,
    t: &Theme,
    info: &TurnHeaderInfo<'_>,
    collapsed: bool,
) -> Response {
    let title = if info.index == 0 {
        "会话".to_string()
    } else {
        format!("第 {} 轮", info.index)
    };
    let prompt = info.prompt.split_whitespace().collect::<Vec<_>>().join(" ");
    let (_, resp) = ui
        .container(
            Style::row()
                .w_fill()
                .h(30)
                .px(8)
                .gap(6)
                .items_center()
                .rounded(8)
                .bg(theme::soft(t, t.accent))
                .border(1, t.accent.mix(t.surface, 0.76)),
        )
        .hover(|s| s.bg(theme::softer(t, t.accent)))
        .active(|s| s.bg(t.accent.mix(t.surface, 0.66)))
        .children_with_response(|ui| {
            ui.icon(if collapsed {
                IconName::ChevronRight
            } else {
                IconName::ChevronDown
            })
            .size(13)
            .text_color(t.muted_foreground);
            ui.text(title)
                .text_size(12.5)
                .font_semibold()
                .truncate()
                .layout_priority(1.0);
            if prompt.is_empty() {
                ui.spacer();
            } else {
                ui.text(util::truncate_chars(&prompt, 36))
                    .text_size(11.5)
                    .muted()
                    .w_fill()
                    .truncate();
            }
            ui.text(format!("{} 个文件", info.rows.len()))
                .text_size(10.5)
                .muted();
        });
    if resp.hovered() {
        ui.set_cursor(CursorIcon::Pointer);
    }
    ui.tooltip(
        &resp,
        if collapsed {
            "展开本轮"
        } else {
            "收起本轮"
        },
    );
    resp
}

/// Pins the header of the turn currently scrolled past at the top of the Changes list.
fn changes_sticky_turn_overlay(
    ui: &mut Ui,
    t: &Theme,
    scroll: &Response,
    headers: &[(usize, Rect)],
    turn_views: &[TurnHeaderInfo<'_>],
    collapsed_turns: &HashSet<usize>,
) -> Option<usize> {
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
        .filter(|(_, rect)| rect.w > 0.0 && rect.y <= viewport.y + 0.5)
        .max_by(|a, b| a.1.y.total_cmp(&b.1.y))?;
    if active.1.y >= viewport.y - 0.5 {
        return None;
    }
    let (index, rect) = *active;
    let info = turn_views.iter().find(|info| info.index == index)?;
    let collapsed = collapsed_turns.contains(&index);
    let bg = theme::sidebar_bg(t);
    let mut clicked = false;
    ui.overlay(Place::At(rect.x, viewport.y - 1.0))
        .w(rect.w)
        .h(rect.h.max(30.0) + 2.0)
        .bg(bg)
        .children(|ui| {
            if changes_turn_header(ui, t, info, collapsed).clicked() {
                clicked = true;
            }
        });
    clicked.then_some(index)
}

#[allow(clippy::too_many_arguments)]
fn change_row(
    ui: &mut Ui,
    t: &Theme,
    workspace: &Path,
    file: &ChangedFile,
    previewed: bool,
    hovered: bool,
    can_rollback: bool,
) -> (ChangeRowOutcome, Rect) {
    let display = workspace_relative(&file.path, workspace);
    let (name, dir) = split_path(&display);
    let display = display.replace('\\', "/");
    let clickable = file.has_success;
    let bg = if previewed {
        theme::soft(t, t.accent)
    } else {
        theme::transparent()
    };
    let mut rollback_clicked = false;
    let mut open_clicked = false;
    let (_, row) = ui
        .container(
            Style::row()
                .w_fill()
                .h(30)
                .px(7)
                .gap(6)
                .items_center()
                .rounded(7)
                .bg(bg),
        )
        .hover(|s| s.bg(t.muted))
        .children_with_response(|ui| {
            ui.icon(IconName::AngleBrackets)
                .size(13)
                .text_color(if file.has_success {
                    t.accent
                } else {
                    t.muted_foreground
                });
            ui.row().w_fill().gap(6).items_center().children(|ui| {
                ui.text(name)
                    .text_size(12.5)
                    .text_color(t.foreground)
                    .truncate()
                    .layout_priority(1.0);
                if !dir.is_empty() {
                    ui.text(dir).text_size(11.0).muted().truncate();
                }
            });
            if file.artifact {
                widgets::tag(ui, "过程产物", t.muted_foreground);
            }
            if file.running {
                widgets::tag(ui, "执行中", t.warning);
            }
            if file.has_success {
                if hovered {
                    if can_rollback
                        && widgets::icon_button(ui, IconName::Undo, &format!("回滚 {display}"))
                    {
                        rollback_clicked = true;
                    }
                    if widgets::icon_button(ui, IconName::ExternalLink, &format!("打开 {display}"))
                    {
                        open_clicked = true;
                    }
                } else {
                    ui.text(format_args!("+{}", file.added))
                        .text_size(11.0)
                        .text_color(t.success)
                        .font_medium();
                    ui.text(format_args!("-{}", file.removed))
                        .text_size(11.0)
                        .text_color(t.danger)
                        .font_medium();
                }
                ui.text(kind_letter(file.kind))
                    .text_size(11.0)
                    .text_color(kind_color(t, file.kind))
                    .font_medium();
            }
        });
    let rect = row.rect();
    if clickable && row.hovered() {
        ui.set_cursor(CursorIcon::Pointer);
    }
    if !clickable {
        return (ChangeRowOutcome::None, rect);
    }
    if rollback_clicked {
        return (ChangeRowOutcome::Rollback, rect);
    }
    if open_clicked {
        return (ChangeRowOutcome::Open, rect);
    }
    if row.double_clicked() {
        return (ChangeRowOutcome::Open, rect);
    }
    if row.clicked() {
        return (ChangeRowOutcome::Preview, rect);
    }
    (ChangeRowOutcome::None, rect)
}

fn render_inline_diff(ui: &mut Ui, t: &Theme, old: &str, new: &str) {
    let lines = file_diff::diff_lines(old, new, 3);
    if lines.is_empty() {
        ui.container(Style::default().w_fill().px(12).py(10))
            .children(|ui| {
                hint(ui, "没有可显示的差异内容。");
            });
        return;
    }
    let max_lines = 200usize;
    ui.column().w_fill().py(4).gap(0).children(|ui| {
        for line in lines.iter().take(max_lines) {
            let (bg, marker, fg) = match line.kind {
                DiffLineKind::Hunk => (theme::soft(t, t.accent), " ", t.accent),
                DiffLineKind::Added => (t.success.mix(t.surface, 0.86), "+", t.foreground),
                DiffLineKind::Removed => (t.danger.mix(t.surface, 0.86), "-", t.foreground),
                DiffLineKind::Context => (theme::transparent(), " ", t.secondary_foreground),
            };
            ui.container(Style::row().w_fill().items_start().bg(bg).px(8).h(18))
                .children(|ui| {
                    let old_num = line.old_line.map(|n| n.to_string()).unwrap_or_default();
                    let new_num = line.new_line.map(|n| n.to_string()).unwrap_or_default();
                    ui.container(Style::row().w(26).justify_end())
                        .children(|ui| {
                            ui.text(old_num).mono().text_size(10.5).muted();
                        });
                    ui.container(Style::row().w(26).justify_end())
                        .children(|ui| {
                            ui.text(new_num).mono().text_size(10.5).muted();
                        });
                    ui.container(Style::row().w(12)).children(|ui| {
                        ui.text(marker).mono().text_size(11.0).text_color(
                            if line.kind == DiffLineKind::Hunk {
                                t.accent
                            } else if line.kind == DiffLineKind::Added {
                                t.success
                            } else if line.kind == DiffLineKind::Removed {
                                t.danger
                            } else {
                                t.muted_foreground
                            },
                        );
                    });
                    ui.text(&line.text)
                        .mono()
                        .text_size(11.5)
                        .line_height(18.0)
                        .text_color(fg)
                        .w_fill()
                        .truncate();
                });
        }
        if lines.len() > max_lines {
            ui.container(Style::default().w_fill().px(12).py(5))
                .children(|ui| {
                    hint(
                        ui,
                        &format!(
                            "… 还有 {} 行差异，点击「在编辑器打开」查看完整内容",
                            lines.len() - max_lines
                        ),
                    );
                });
        }
    });
}

fn kind_color(t: &Theme, kind: FileChangeKind) -> Color {
    match kind {
        FileChangeKind::Added => t.success,
        FileChangeKind::Modified => t.accent,
        FileChangeKind::Deleted => t.danger,
    }
}

fn resolve_workspace_path(workspace: &Path, path: &str) -> PathBuf {
    let candidate = Path::new(path);
    if candidate.is_absolute() {
        candidate.to_path_buf()
    } else {
        workspace.join(candidate)
    }
}

fn split_path(path: &str) -> (&str, &str) {
    let trimmed = path.trim_end_matches(['/', '\\']);
    match trimmed.rfind(['/', '\\']) {
        Some(index) => (&trimmed[index + 1..], &trimmed[..index]),
        None => (trimmed, ""),
    }
}

fn kind_letter(kind: FileChangeKind) -> &'static str {
    match kind {
        FileChangeKind::Added => "A",
        FileChangeKind::Modified => "M",
        FileChangeKind::Deleted => "D",
    }
}
