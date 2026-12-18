//! Small visual helpers shared by the views.

use cpui::{Color, CursorIcon, IconName, Response, Style, Ui};

use crate::app::ContextCategory;
use crate::theme;

/// An icon-only ghost button. `label` is both its tooltip and its accessible name.
pub fn icon_button(ui: &mut Ui, icon: IconName, label: &str) -> bool {
    let resp = ui
        .button(label)
        .icon(icon)
        .ghost()
        .small()
        .icon_only()
        .tooltip(label)
        .response();
    if resp.hovered() {
        ui.set_cursor(CursorIcon::Pointer);
    }
    resp.clicked()
}

/// A small ghost button with an icon and a visible text label.
pub fn small_action(ui: &mut Ui, icon: IconName, label: &str, tooltip: &str) -> bool {
    let resp = ui
        .button(label)
        .icon(icon)
        .ghost()
        .small()
        .tooltip(tooltip)
        .response();
    if resp.hovered() {
        ui.set_cursor(CursorIcon::Pointer);
    }
    resp.clicked()
}

/// The default tile rendered where a preview image would appear in the mock.
pub fn brand_mark(ui: &mut Ui, size: f32, radius: f32) {
    let t = ui.theme();
    ui.container(
        Style::row()
            .size(size, size)
            .rounded(radius)
            .bg(t.accent)
            .center(),
    )
    .children(|ui| {
        ui.text("1z")
            .text_color(t.accent_foreground)
            .font_bold()
            .text_size(size * 0.42);
    });
}

/// A pill-shaped quick action used under the greeting.
pub fn chip(ui: &mut Ui, icon: IconName, label: &str) -> bool {
    let t = ui.theme();
    let (_, resp) = ui
        .container(
            Style::row()
                .h(34)
                .px(13)
                .gap(6)
                .items_center()
                .bg(t.surface)
                .border(1, t.border),
        )
        .rounded_full()
        .hover(|s| s.bg(t.muted).border(1, t.border_strong))
        .children_with_response(|ui| {
            ui.icon(icon).size(14).text_color(t.muted_foreground);
            ui.text(label).text_sm().text_color(t.foreground);
        });
    if resp.hovered() {
        ui.set_cursor(CursorIcon::Pointer);
    }
    resp.clicked()
}

/// A clickable navigation row for the sidebar.
pub fn nav_row(
    ui: &mut Ui,
    icon: IconName,
    label: &str,
    selected: bool,
    badge: Option<usize>,
) -> bool {
    let t = ui.theme();
    let base = Style::row()
        .w_fill()
        .h(36)
        .px(10)
        .gap(10)
        .items_center()
        .rounded(9)
        .bg(if selected { t.muted } else { theme::transparent() });
    let mut row = ui.container(base);
    if !selected {
        row = row.hover(|s| s.bg(t.muted));
    }
    let (_, resp) = row.children_with_response(|ui| {
        ui.icon(icon)
            .size(16)
            .text_color(if selected { t.foreground } else { t.muted_foreground });
        ui.text(label)
            .text_sm()
            .font_medium()
            .text_color(t.foreground);
        ui.spacer();
        if let Some(count) = badge {
            if count > 0 {
                ui.text(format_args!("{count}")).text_size(11.5).muted();
            }
        }
    });
    if resp.hovered() {
        ui.set_cursor(CursorIcon::Pointer);
    }
    resp.clicked()
}

/// A clickable row with hover/selected feedback; returns its response for click and
/// context-menu handling.
pub fn clickable_row(
    ui: &mut Ui,
    workspace_selected: bool,
    content: impl FnOnce(&mut Ui),
) -> Response {
    clickable_row_sized(ui, workspace_selected, 32.0, content)
}

/// Like [`clickable_row`], with an explicit height.
pub fn clickable_row_sized(
    ui: &mut Ui,
    selected: bool,
    height: f32,
    content: impl FnOnce(&mut Ui),
) -> Response {
    let t = ui.theme();
    let base = Style::row()
        .w_fill()
        .h(height)
        .px(9)
        .gap(8)
        .items_center()
        .rounded(8)
        .bg(if selected {
            t.accent.mix(t.surface, if t.is_dark() { 0.80 } else { 0.88 })
        } else {
            theme::transparent()
        });
    let mut row = ui.container(base);
    if !selected {
        row = row.hover(|s| s.bg(t.muted));
    }
    let (_, resp) = row.children_with_response(content);
    if resp.hovered() {
        ui.set_cursor(CursorIcon::Pointer);
    }
    resp
}

/// A thin dashed divider used inside cards.
pub fn hairline(ui: &mut Ui) {
    let t = ui.theme();
    ui.container(Style::default().w_fill().h(1).bg(t.border))
        .children(|_| {});
}

/// Section heading used on full-page views.
pub fn section_title(ui: &mut Ui, title: &str, subtitle: Option<&str>) {
    ui.column().w_fill().gap(4).children(|ui| {
        ui.text(title).font_semibold().text_size(16.0);
        if let Some(subtitle) = subtitle {
            ui.text(subtitle).text_sm().muted();
        }
    });
}

/// A pill tag with tinted background.
pub fn tag(ui: &mut Ui, text: &str, color: Color) {
    let t = ui.theme();
    ui.container(
        Style::row()
            .h(20)
            .px(8)
            .items_center()
            .rounded(6)
            .bg(theme::soft(&t, color)),
    )
    .children(|ui| {
        ui.text(text).text_size(11.5).text_color(color).font_medium();
    });
}

/// Color used for one context-composition category in bars and legends.
pub fn context_color(t: &cpui::Theme, category: ContextCategory) -> Color {
    if t.is_dark() {
        match category {
            ContextCategory::SystemPrompt => Color::hex(0x8f98a8),
            ContextCategory::ToolDefs => Color::hex(0xe2a04a),
            ContextCategory::ToolOutputs => Color::hex(0x5b8cff),
            ContextCategory::Conversation => Color::hex(0x4cc38a),
            ContextCategory::SkillsInstructions => Color::hex(0xa78bfa),
            ContextCategory::Mcp => Color::hex(0x38bdf8),
        }
    } else {
        match category {
            ContextCategory::SystemPrompt => Color::hex(0x8b94a3),
            ContextCategory::ToolDefs => Color::hex(0xd99a2b),
            ContextCategory::ToolOutputs => Color::hex(0x4c6ef5),
            ContextCategory::Conversation => Color::hex(0x18a07a),
            ContextCategory::SkillsInstructions => Color::hex(0x8b5cf6),
            ContextCategory::Mcp => Color::hex(0x0ea5c6),
        }
    }
}
