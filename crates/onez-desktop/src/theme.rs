//! 1z's visual theme: a warm neutral palette that adapts to light and dark, in the spirit of
//! modern agent IDEs (CodeBuddy, Cursor).

use cpui::{BaseColor, Color, FontKind, FontSet, FontSpec, FontStack, Theme};

pub const APP_NAME: &str = "1z";
pub const APP_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Custom font stack for conversation content (user messages, Markdown replies, thinking).
pub const CHAT_FONT: FontKind = FontKind::Custom(0);

/// Default Markdown preview stack: a proportional sans-serif suitable for conversation text.
const MARKDOWN_FONTS: &[&str] = &[
    "Noto Sans SC",
    "Noto Sans CJK SC",
    "PingFang SC",
    "Microsoft YaHei UI",
    "Segoe UI",
];

/// Fallback stack for code (inline code chips and fenced code blocks). Prefer dedicated coding
/// fonts, and keep a CJK-capable mono such as Maple Mono NF CN early so mixed code comments do
/// not fall back to a serif Chinese font.
const CODE_FONTS: &[&str] = &[
    "JetBrains Mono",
    "Maple Mono NF CN",
    "Cascadia Code",
    "Cascadia Mono",
    "Consolas",
    "Menlo",
    "SF Mono",
    "DejaVu Sans Mono",
];

fn font_spec(value: &str) -> FontSpec {
    if std::path::Path::new(value).is_file() {
        FontSpec::Path(value.into())
    } else {
        FontSpec::Name(value.to_string())
    }
}

/// Returns the interface fonts plus the conversation font stack.
///
/// `ui_font` empty keeps the platform's system UI font. `chat_font` empty uses the built-in
/// Markdown preview stack; a configured family name or font file path takes precedence and keeps
/// the Markdown fonts as fallbacks.
pub fn fonts(ui_font: &str, chat_font: &str) -> FontSet {
    let mut fonts = FontSet::default();
    // Code font: explicit stack instead of the platform-only default so inline/block code stays
    // readable and matches the rest of the interface.
    fonts.mono = CODE_FONTS
        .iter()
        .map(|name| FontSpec::Name((*name).to_string()))
        .collect();
    let ui = ui_font.trim();
    if !ui.is_empty() {
        fonts.ui.push(font_spec(ui));
        fonts.ui.extend(fallback_specs());
    }
    let mut chat = Vec::new();
    let configured = chat_font.trim();
    if !configured.is_empty() {
        chat.push(font_spec(configured));
    }
    chat.extend(fallback_specs());
    fonts.add(FontStack::proportional(chat));
    fonts
}

fn fallback_specs() -> impl Iterator<Item = FontSpec> {
    MARKDOWN_FONTS
        .iter()
        .map(|name| FontSpec::Name((*name).to_string()))
}

/// Light theme: warm off-white canvas, white surfaces, blue accent.
pub fn light_theme() -> Theme {
    let mut t = Theme::light()
        .with_base_color(BaseColor::Stone)
        .with_accent(Color::hex(0x3b6ef5))
        .with_font_size(14.0)
        .with_radius(8.0);
    t.background = Color::hex(0xfaf9f7);
    t.surface = Color::hex(0xffffff);
    t.muted = Color::hex(0xefede9);
    t.muted_foreground = Color::hex(0x8b8780);
    t.foreground = Color::hex(0x1f1e1c);
    t.border = Color::hex(0xe8e5df);
    t.border_strong = Color::hex(0xd3cfc7);
    t.secondary = Color::hex(0xefede8);
    t.secondary_foreground = Color::hex(0x2b2a27);
    t.danger = Color::hex(0xd9483b);
    t.success = Color::hex(0x2e9e6b);
    t.warning = Color::hex(0xc47a15);
    t.radius_sm = 6.0;
    t.radius_lg = 14.0;
    t
}

/// Dark theme: charcoal canvas with the same blue accent.
pub fn dark_theme() -> Theme {
    let mut t = Theme::dark()
        .with_base_color(BaseColor::Zinc)
        .with_accent(Color::hex(0x5b8cff))
        .with_font_size(14.0)
        .with_radius(8.0);
    t.background = Color::hex(0x18191c);
    t.surface = Color::hex(0x202226);
    t.muted = Color::hex(0x2a2c31);
    t.muted_foreground = Color::hex(0x8f949d);
    t.foreground = Color::hex(0xececec);
    t.border = Color::hex(0x2f3137);
    t.border_strong = Color::hex(0x43464e);
    t.secondary = Color::hex(0x2b2d32);
    t.secondary_foreground = Color::hex(0xe6e6e6);
    t.danger = Color::hex(0xf0645a);
    t.success = Color::hex(0x4cc38a);
    t.warning = Color::hex(0xe2a04a);
    t.radius_sm = 6.0;
    t.radius_lg = 14.0;
    t
}

/// Sidebar background.
pub fn sidebar_bg(t: &Theme) -> Color {
    if t.is_dark() {
        Color::hex(0x141517)
    } else {
        Color::hex(0xf3f2ef)
    }
}

/// Background of neutral user message bubbles.
pub fn user_bubble(t: &Theme) -> Color {
    if t.is_dark() {
        Color::hex(0x2b2d33)
    } else {
        Color::hex(0xeceae5)
    }
}

/// Background of code blocks and inline tool output.
pub fn code_bg(t: &Theme) -> Color {
    if t.is_dark() {
        Color::hex(0x131417)
    } else {
        Color::hex(0xf6f5f2)
    }
}

/// Background of inline code chips in Markdown replies.
pub fn inline_code_bg(t: &Theme) -> Color {
    if t.is_dark() {
        Color::hex(0x2f3138)
    } else {
        Color::hex(0xeeece7)
    }
}

/// A soft tinted fill derived from `color` (about 12% color over the surface).
pub fn soft(t: &Theme, color: Color) -> Color {
    color.mix(t.surface, 0.88)
}

/// A slightly stronger tint (about 22% color over the surface).
pub fn softer(t: &Theme, color: Color) -> Color {
    color.mix(t.surface, 0.78)
}

/// Floating shadow color for cards.
pub fn card_shadow(t: &Theme) -> Color {
    if t.is_dark() {
        Color::hex(0x000000).alpha(0.45)
    } else {
        Color::hex(0x3b352c).alpha(0.10)
    }
}

/// A transparent color.
pub fn transparent() -> Color {
    Color::hex(0x000000).alpha(0.0)
}

/// Picks the cpui theme for the window appearance.
pub fn theme_for_dark(dark: bool) -> Theme {
    if dark {
        dark_theme()
    } else {
        light_theme()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fonts_include_a_dedicated_code_stack() {
        let set = fonts("", "");
        let names: Vec<&str> = set
            .mono
            .iter()
            .filter_map(|spec| match spec {
                FontSpec::Name(name) => Some(name.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(names.first().copied(), Some("JetBrains Mono"));
        assert!(names.contains(&"Maple Mono NF CN"));
        assert!(names.contains(&"Cascadia Mono"));
        assert!(names.contains(&"Consolas"));
        // User-configured interface/chat fonts never replace the code stack.
        let custom = fonts("Maple Mono NF CN", "Menlo");
        assert_eq!(custom.mono.len(), set.mono.len());
    }
}
