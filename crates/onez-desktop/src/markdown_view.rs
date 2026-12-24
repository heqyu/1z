//! Renders Markdown replies with CPUI widgets.
//!
//! Typography follows modern agent IDEs (CodeBuddy / Cursor): comfortable line height, modest
//! heading steps, rounded inline-code chips, soft tables, and generous spacing around headings.

use cpui::{Align, FontWeight, IconName, RichTextUi, Scrollbar, Sizing, Style, Theme, Ui};
use onez_core::markdown::{parse_blocks, parse_inline, Block, Inline, TableAlign};

use crate::theme;

/// Renders a Markdown document into the current layout and returns the target of a link
/// clicked this frame, if any. Links report their URL; the caller decides how to open it.
pub fn render_markdown(ui: &mut Ui, source: &str) -> Option<String> {
    let t = ui.theme();
    let blocks = parse_blocks(source);
    let mut clicked_target: Option<String> = None;
    ui.column()
        .w_fill()
        .font(theme::CHAT_FONT)
        .children(|ui| {
        for (index, block) in blocks.iter().enumerate() {
            let previous = index.checked_sub(1).and_then(|i| blocks.get(i));
            let gap = match (previous, block) {
                (None, _) => 0.0,
                (_, Block::Heading { .. }) => 14.0,
                (Some(Block::Heading { .. }), _) => 7.0,
                _ => 11.0,
            };
            ui.container(Style::column().w_fill().pt(gap)).children(|ui| {
                if let Some(target) = render_block(ui, block, &t) {
                    clicked_target.get_or_insert(target);
                }
            });
        }
    });
    clicked_target
}

fn inline_runs(
    runs: &mut RichTextUi<'_, '_, String>,
    spans: &[Inline],
    t: &Theme,
    weight: FontWeight,
) {
    for span in spans {
        match span {
            Inline::Text(text) => {
                runs.text(text).font_weight(weight);
            }
            Inline::Bold(text) => {
                runs.text(text).font_weight(FontWeight::SEMIBOLD);
            }
            Inline::Italic(text) => {
                runs.italic(text).font_weight(weight);
            }
            Inline::Code(code) => {
                runs.code(code).bg(theme::inline_code_bg(t));
            }
            Inline::Link { text, url } => {
                // Clickable: reports its target so the caller can open it.
                runs.link(text, url.clone());
            }
        }
    }
}

fn render_block(ui: &mut Ui, block: &Block, t: &Theme) -> Option<String> {
    match block {
        Block::Heading { level, text } => {
            let size: f32 = match level {
                1 => 19.0,
                2 => 17.0,
                3 => 15.5,
                _ => 14.5,
            };
            let spans = parse_inline(text);
            ui.rich_text::<String>(|runs| {
                inline_runs(runs, &spans, t, FontWeight::SEMIBOLD);
            })
            .text_color(t.foreground)
            .text_size(size)
            .line_height((size * 1.45).ceil())
            .w_fill()
            .clicked_key()
        }
        Block::Paragraph(text) => paragraph(ui, text, t),
        Block::Code { lang, code } => {
            code_block(ui, lang, code, t);
            None
        }
        Block::List {
            ordered,
            start,
            items,
        } => {
            let mut clicked_target: Option<String> = None;
            ui.column().w_fill().gap(7).children(|ui| {
                for (i, item) in items.iter().enumerate() {
                    ui.row().w_fill().items_start().gap(8).children(|ui| {
                        let marker = if *ordered {
                            format!("{}.", start + i as u64)
                        } else {
                            "•".to_string()
                        };
                        ui.container(Style::row().min_w(20).justify_end().pt(3))
                            .children(|ui| {
                                ui.text(marker).text_sm().muted();
                            });
                        let flattened = item.replace('\n', " ");
                        let spans = parse_inline(&flattened);
                        if let Some(target) = ui
                            .rich_text::<String>(|runs| {
                                inline_runs(runs, &spans, t, FontWeight::NORMAL);
                            })
                            .selectable()
                            .text_color(t.secondary_foreground)
                            .w_fill()
                            .line_height(25.0)
                            .clicked_key()
                        {
                            clicked_target.get_or_insert(target);
                        }
                    });
                }
            });
            clicked_target
        }
        Block::Table {
            headers,
            aligns,
            rows,
        } => render_table(ui, headers, aligns, rows, t),
        Block::Quote(text) => {
            let mut clicked_target: Option<String> = None;
            ui.container(
                Style::column()
                    .w_fill()
                    .bg(theme::code_bg(t))
                    .border(1, t.border)
                    .rounded(8)
                    .px(13)
                    .py(9),
            )
            .children(|ui| {
                let spans = parse_inline(text);
                if let Some(target) = ui
                    .rich_text::<String>(|runs| {
                        inline_runs(runs, &spans, t, FontWeight::NORMAL);
                    })
                    .selectable()
                    .text_color(t.secondary_foreground)
                    .w_fill()
                    .line_height(24.0)
                    .clicked_key()
                {
                    clicked_target.get_or_insert(target);
                }
            });
            clicked_target
        }
        Block::Rule => {
            ui.container(Style::default().w_fill().py(2)).children(|ui| {
                ui.separator();
            });
            None
        }
    }
}

fn paragraph(ui: &mut Ui, text: &str, t: &Theme) -> Option<String> {
    let spans = parse_inline(text);
    ui.rich_text::<String>(|runs| {
        inline_runs(runs, &spans, t, FontWeight::NORMAL);
    })
    .selectable()
    .text_color(t.secondary_foreground)
    .w_fill()
    .line_height(25.0)
    .clicked_key()
}

fn render_table(
    ui: &mut Ui,
    headers: &[String],
    aligns: &[TableAlign],
    rows: &[Vec<String>],
    t: &Theme,
) -> Option<String> {
    let columns = headers.len();
    if columns == 0 {
        return None;
    }
    // Size columns by their widest cell (CJK counts double), with a floor and a ceiling so short
    // columns stay readable and one long cell cannot starve the rest.
    let mut weights: Vec<f32> = (0..columns)
        .map(|col| {
            let mut width = display_width(&headers[col]);
            for row in rows {
                width = width.max(row.get(col).map_or(0, |cell| display_width(cell)));
            }
            (width as f32).clamp(6.0, 30.0)
        })
        .collect();
    let total: f32 = weights.iter().sum::<f32>().max(1.0);
    for weight in &mut weights {
        *weight /= total;
    }
    let mut clicked_target: Option<String> = None;
    ui.container(
        Style::column()
            .w_fill()
            .border(1, t.border)
            .rounded(9),
    )
    .children(|ui| {
        ui.row()
            .w_fill()
            .items_start()
            .bg(t.muted)
            .rounded_t(9)
            .children(|ui| {
            for (col, header) in headers.iter().enumerate() {
                if let Some(target) = table_cell(
                    ui,
                    header,
                    weights[col],
                    aligns.get(col).copied().unwrap_or(TableAlign::Left),
                    true,
                    t,
                ) {
                    clicked_target.get_or_insert(target);
                }
            }
        });
        for row in rows {
            ui.container(Style::default().w_fill().h(1).bg(t.border))
                .children(|_| {});
            ui.row().w_fill().items_start().children(|ui| {
                for (col, weight) in weights.iter().enumerate() {
                    let text = row.get(col).map(String::as_str).unwrap_or("");
                    if let Some(target) = table_cell(
                        ui,
                        text,
                        *weight,
                        aligns.get(col).copied().unwrap_or(TableAlign::Left),
                        false,
                        t,
                    ) {
                        clicked_target.get_or_insert(target);
                    }
                }
            });
        }
    });
    clicked_target
}

fn display_width(text: &str) -> usize {
    text.chars().map(|c| if c.is_ascii() { 1 } else { 2 }).sum()
}

fn table_cell(
    ui: &mut Ui,
    text: &str,
    fraction: f32,
    align: TableAlign,
    header: bool,
    t: &Theme,
) -> Option<String> {
    let align = match align {
        TableAlign::Left => Align::Start,
        TableAlign::Center => Align::Center,
        TableAlign::Right => Align::End,
    };
    let weight = if header {
        FontWeight::SEMIBOLD
    } else {
        FontWeight::NORMAL
    };
    let color = if header {
        t.foreground
    } else {
        t.secondary_foreground
    };
    let mut clicked_target: Option<String> = None;
    ui.container(
        // Use a row so `overflow_hidden()` clips along X (width is fixed by `Percent`) while
        // keeping Y content-sized for wrapped multi-line cell text.
        Style::row()
            .w(Sizing::Percent(fraction))
            .px(10)
            .py(6)
            .overflow_hidden(),
    )
    .children(|ui| {
        let spans = parse_inline(text);
        if spans.is_empty() {
            ui.text(" ").text_size(13.0).text_color(color);
            return;
        }
        let rich = ui
            .rich_text::<String>(|runs| inline_runs(runs, &spans, t, weight))
            .text_size(13.0)
            .line_height(20.0)
            .text_color(color)
            .text_align(align)
            .w_fill();
        let rich = if header { rich } else { rich.selectable() };
        if let Some(target) = rich.clicked_key() {
            clicked_target.get_or_insert(target);
        }
    });
    clicked_target
}

fn code_block(ui: &mut Ui, lang: &str, code: &str, t: &Theme) {
    let bg = theme::code_bg(t);
    ui.container(
        Style::column()
            .w_fill()
            .bg(bg)
            .border(1, t.border)
            .rounded(10),
    )
    .children(|ui| {
        ui.row()
            .w_fill()
            .justify_between()
            .items_center()
            .px(12)
            .pt(6)
            .pb(5)
            .children(|ui| {
                let label = if lang.trim().is_empty() {
                    "code"
                } else {
                    lang.trim()
                };
                ui.text(label)
                    .text_size(11.5)
                    .text_color(t.muted_foreground)
                    .mono();
                if ui
                    .button("复制")
                    .icon(IconName::Copy)
                    .ghost()
                    .small()
                    .tooltip("复制代码")
                    .clicked()
                {
                    ui.copy_text(code);
                    ui.toast("已复制代码");
                }
            });
        ui.container(Style::default().w_fill().h(1).bg(t.border))
            .children(|_| {});
        ui.scroll()
            .flex_row()
            .w_fill()
            .px(13)
            .py(10)
            .scrollbar(Scrollbar::Auto)
            .children(|ui| {
                ui.column().children(|ui| {
                    for line in code.lines() {
                        if line.trim().is_empty() {
                            ui.text(" ").mono().text_size(12.5).line_height(21.0);
                        } else {
                            ui.text(line)
                                .mono()
                                .text_size(12.5)
                                .line_height(21.0)
                                .selectable();
                        }
                    }
                });
            });
    });
}
