//! Tool cards and expandable process rows.

use crate::app::{
    content_blocks_text, find_tool_result, tool_icon, tool_label_owned, tool_summary, OnezApp,
    RunUi, ToolStatus,
};
use crate::theme;
use cpui::{IconName, Scrollbar, Style, Ui};
use onez_core::types::{Content, ImageContent, ToolCall};
use onez_core::util;

impl OnezApp {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn tool_item(
        &mut self,
        ui: &mut Ui,
        item_key: String,
        call: &ToolCall,
        session: &onez_core::Session,
        message_index: usize,
        run: Option<&RunUi>,
        live: bool,
        batch: usize,
    ) {
        let stored_result = find_tool_result(&session.messages, message_index + 1, &call.id);
        let images: Vec<(usize, &ImageContent)> = stored_result
            .map(|result| {
                result
                    .content
                    .iter()
                    .enumerate()
                    .filter_map(|(block_index, block)| match block {
                        Content::Image(image) => Some((block_index, image)),
                        _ => None,
                    })
                    .collect()
            })
            .unwrap_or_default();
        let (status, output) = if let Some(tool) = run.and_then(|run| run.tools.get(&call.id)) {
            (tool.status, tool.output.clone())
        } else if let Some(result) = stored_result {
            (
                if result.is_error {
                    ToolStatus::Error
                } else {
                    ToolStatus::Done
                },
                content_blocks_text(&result.content),
            )
        } else if live {
            (ToolStatus::Running, String::new())
        } else {
            (ToolStatus::Done, String::new())
        };
        let label = tool_label_owned(&call.name);
        let icon = tool_icon(&call.name);
        let summary = tool_summary(&call.name, &call.arguments);
        let has_args = call
            .arguments
            .as_object()
            .is_some_and(|object| !object.is_empty());
        let has_output = !output.trim().is_empty() || !images.is_empty();
        let has_details = has_args || has_output;
        let open = has_details && self.expanded_items.contains(&item_key);
        if process_row(
            ui,
            icon,
            &label,
            &summary,
            open,
            Some(status),
            has_details,
            batch,
        ) {
            if open {
                self.expanded_items.remove(&item_key);
            } else {
                self.expanded_items.insert(item_key.clone());
            }
        }
        if has_details && self.expanded_items.contains(&item_key) {
            // Keyed by call id so the detail fold keeps its state as calls are appended live.
            ui.key(format!("1z-tool:{}", call.id), |ui| {
                ui.container(Style::column().w_fill().pl(26).pr(8).pb(4).gap(4))
                    .children(|ui| {
                        if has_args {
                            let args = serde_json::to_string_pretty(&call.arguments)
                                .unwrap_or_else(|_| "{}".to_string());
                            let args = util::truncate_chars(&args, 1200);
                            code_panel(ui, &args, 24, false);
                        }
                        if has_output {
                            let max_chars = if call.name == "subagent" { 8000 } else { 3600 };
                            let text = util::truncate_chars(output.trim(), max_chars);
                            if !text.is_empty() {
                                code_panel(ui, &text, 36, status == ToolStatus::Error);
                            }
                        }
                        if !images.is_empty() {
                            ui.flow().w_fill().gap(6).children(|ui| {
                                for (image_index, (block_index, image)) in images.iter().enumerate()
                                {
                                    let key = format!(
                                        "tool:{}:{}:{}:{}:{}",
                                        session.id,
                                        call.id,
                                        block_index,
                                        image.mime_type,
                                        image.data.len()
                                    );
                                    let ext =
                                        onez_core::image::extension_for_mime(&image.mime_type);
                                    let label = if image_index == 0 {
                                        format!("{}.{ext}", call.name)
                                    } else {
                                        format!("{}_{image_index}.{ext}", call.name)
                                    };
                                    self.conversation_image_link(
                                        ui,
                                        &key,
                                        image,
                                        &label,
                                        "工具读取",
                                    );
                                }
                            });
                        }
                    });
            });
        }
    }
}

/// A collapsible one-line row in the expanded process list: icon, title, muted summary and a
/// chevron, plus an optional tool status. Returns true when clicked.
#[allow(clippy::too_many_arguments)]
pub(super) fn process_row(
    ui: &mut Ui,
    icon: IconName,
    title: &str,
    summary: &str,
    open: bool,
    status: Option<ToolStatus>,
    toggles: bool,
    batch: usize,
) -> bool {
    let t = ui.theme();
    let (_, resp) = ui
        .container(
            Style::row()
                .w_fill()
                .h(26)
                .px(6)
                .gap(6)
                .items_center()
                .rounded(7)
                .bg(theme::transparent()),
        )
        .hover(|s| s.bg(t.muted))
        .children_with_response(|ui| {
            ui.icon(icon).size(14).text_color(t.muted_foreground);
            ui.text(title).text_sm().muted().font_medium();
            if !summary.is_empty() {
                ui.text(summary).text_size(12.0).muted().mono().truncate();
            }
            ui.spacer();
            if batch > 1 {
                ui.container(
                    Style::row()
                        .h(18)
                        .px(6)
                        .items_center()
                        .rounded(5)
                        .bg(theme::soft(&t, t.accent)),
                )
                .children(|ui| {
                    ui.text(format!("并行 ×{batch}"))
                        .text_size(10.5)
                        .text_color(t.accent)
                        .font_medium();
                });
            }
            if let Some(status) = status {
                match status {
                    ToolStatus::Running => {
                        ui.spinner().size(12);
                    }
                    ToolStatus::Done => {
                        ui.icon(IconName::Check).size(13).text_color(t.success);
                    }
                    ToolStatus::Error => {
                        ui.icon(IconName::Warning).size(13).text_color(t.danger);
                    }
                }
            }
            if toggles {
                let arrow = if open {
                    IconName::ChevronDown
                } else {
                    IconName::ChevronRight
                };
                ui.icon(arrow).size(13).text_color(t.muted_foreground);
            }
        });
    if toggles {
        ui.tooltip(&resp, if open { "收起" } else { "展开查看" });
        resp.clicked()
    } else {
        false
    }
}

/// Monospace lines inside a rounded panel, capped at `max_lines`.
fn code_panel(ui: &mut Ui, text: &str, max_lines: usize, danger: bool) {
    let t = ui.theme();
    let lines: Vec<&str> = text.lines().collect();
    ui.container(
        Style::column()
            .w_fill()
            .bg(theme::code_bg(&t))
            .rounded(7),
    )
    .children(|ui| {
        ui.scroll()
            .flex_row()
            .w_fill()
            .px(8)
            .py(6)
            .scrollbar(Scrollbar::Auto)
            .children(|ui| {
                ui.column().gap(2).children(|ui| {
                    for line in lines.iter().take(max_lines) {
                        if line.trim().is_empty() {
                            ui.text(" ").mono().text_size(12.0);
                        } else {
                            let row = ui.text(*line).mono().text_size(12.0).selectable();
                            if danger {
                                row.text_color(t.danger);
                            }
                        }
                    }
                    if lines.len() > max_lines {
                        ui.text(format_args!("… 以及另外 {} 行", lines.len() - max_lines))
                            .text_size(11.5)
                            .muted();
                    }
                });
            });
    });
}
