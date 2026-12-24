//! High-contrast workspace badges: two-letter initials on a rounded colored tile.
//!
//! Colors follow the workspace's persisted index from [`onez_core::config::AppConfig`], wrapped
//! over a ten-color palette. Light themes use saturated backgrounds with white text; dark themes
//! use lighter tints with dark text, keeping each badge readable on its own surface.
//!
//! The sidebar and title bar draw the tile with vector text; buttons and menus, whose icons are
//! bitmaps, rasterize the same tile with the window's interface font ([`bitmap`]), so the initials
//! stay sharp at every icon size and display scale.

use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::{LazyLock, Mutex};

use cpui::{Bitmap, Color, Font, FontSet, FontSystem, Rect, Snapshot, Style, Ui};
use cpui_render::Renderer;
use onez_core::workspace_badge::{initials, BADGE_COLORS};

/// Light-theme palette as `(background, text)` `0xRRGGBB` pairs, ordered around the hue wheel.
const LIGHT: [(u32, u32); BADGE_COLORS] = [
    (0xD9475D, 0xFFFFFF),
    (0xDE7333, 0xFFFFFF),
    (0xB98618, 0xFFFFFF),
    (0x3E9C58, 0xFFFFFF),
    (0x1F948C, 0xFFFFFF),
    (0x2E86C7, 0xFFFFFF),
    (0x4767DB, 0xFFFFFF),
    (0x8454D4, 0xFFFFFF),
    (0xC14596, 0xFFFFFF),
    (0x637189, 0xFFFFFF),
];

/// Dark-theme palette: lighter tints with dark ink.
const DARK: [(u32, u32); BADGE_COLORS] = [
    (0xF2949F, 0x1A1B1F),
    (0xF5B07E, 0x1A1B1F),
    (0xEBCB72, 0x1A1B1F),
    (0x9AD3A2, 0x1A1B1F),
    (0x7DD3CB, 0x1A1B1F),
    (0x86C5EE, 0x1A1B1F),
    (0x9FB4F7, 0x1A1B1F),
    (0xC4A8F2, 0x1A1B1F),
    (0xEBA0D2, 0x1A1B1F),
    (0xB6BFCC, 0x1A1B1F),
];

/// Returns `(background, text)` colors for badge `index`, wrapping over the palette.
pub fn colors(dark: bool, index: usize) -> (Color, Color) {
    let table = if dark { DARK } else { LIGHT };
    let (background, text) = table[index % BADGE_COLORS];
    (Color::hex(background), Color::hex(text))
}

/// Corner radius and initials font size of a badge `size` logical pixels square.
fn tile_metrics(size: f32) -> (f32, f32) {
    ((size * 0.3).clamp(4.0, 7.0), (size * 0.46).clamp(7.0, 11.0))
}

/// A workspace badge `size` logical pixels square: rounded tile with centered initials derived
/// from the workspace folder `name`.
pub fn badge(ui: &mut Ui, name: &str, color: usize, size: f32) {
    let (background, text) = colors(ui.theme().is_dark(), color);
    let label = initials(name);
    let (radius, font_size) = tile_metrics(size);
    // The full-width tile lines the label's line box up with its center, which CPUI centers by
    // capital height, so initials sit optically centered.
    ui.container(
        Style::row()
            .w(size)
            .h(size)
            .rounded(radius)
            .bg(background)
            .center(),
    )
    .layout_priority(1.0)
    .children(|ui| {
        ui.text(label)
            .text_color(text)
            .font_bold()
            .text_size(font_size)
            .line_height(size);
    });
}

/// Logical side of a bitmap badge and the factor its tile is rasterized by, before it is scaled
/// down to the icon's size.
const BITMAP_SIZE: f32 = 16.0;
const BITMAP_SCALE: f32 = 4.0;

/// A rounded-square badge bitmap with centered initials, for buttons and menus whose icons are
/// bitmaps. `name` supplies the initials; the tile is rasterized at high resolution with the
/// window's interface fonts, so it matches [`badge`] and stays sharp when averaged down.
pub fn bitmap(ui: &Ui, index: usize, name: &str) -> Bitmap {
    let dark = ui.theme().is_dark();
    let index = index % BADGE_COLORS;
    cached(ui.font_system(), dark, index, &initials(name)).unwrap_or_else(|| flat(dark, index))
}

/// Rendered badge bitmaps and the revision of the interface fonts they were made with.
static BITMAPS: LazyLock<Mutex<BitmapCache>> = LazyLock::new(|| Mutex::new(BitmapCache::default()));

#[derive(Default)]
struct BitmapCache {
    fonts: Option<u64>,
    entries: HashMap<(bool, usize, String), Bitmap>,
}

/// The bitmap of `label` on tile `(dark, index)`, rendered with `fonts` when not cached yet.
fn cached(fonts: &FontSystem, dark: bool, index: usize, label: &str) -> Option<Bitmap> {
    let revision = fonts.revision();
    let key = (dark, index, label.to_string());
    {
        let mut cache = BITMAPS
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if cache.fonts != Some(revision) {
            cache.fonts = Some(revision);
            cache.entries.clear();
        }
        if let Some(bitmap) = cache.entries.get(&key) {
            return Some(bitmap.clone());
        }
    }
    let bitmap = render(fonts, dark, index, label)?;
    let mut cache = BITMAPS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    cache.entries.insert(key, bitmap.clone());
    Some(bitmap)
}

/// Rasterizes the badge with `fonts` at [`BITMAP_SCALE`] times [`BITMAP_SIZE`] pixels.
fn render(fonts: &FontSystem, dark: bool, index: usize, label: &str) -> Option<Bitmap> {
    thread_local! {
        /// One offscreen renderer per thread, rebuilt when the window's fonts change.
        static RENDERER: RefCell<Option<(u64, Renderer)>> = const { RefCell::new(None) };
    }
    RENDERER.with(|cell| {
        let mut cell = cell.borrow_mut();
        let revision = fonts.revision();
        if !matches!(&*cell, Some((seen, _)) if *seen == revision) {
            let mut renderer = Renderer::offscreen_with(
                BITMAP_SIZE,
                BITMAP_SIZE,
                BITMAP_SCALE,
                Color::hex(0xFFFFFF),
                &FontSet::default(),
            )
            .ok()?;
            renderer.set_font_system(fonts.clone());
            *cell = Some((revision, renderer));
        }
        let (_, renderer) = cell.as_mut()?;
        let (background, foreground) = colors(dark, index);
        // Text gamma follows the tile the initials sit on.
        renderer.set_background(background);
        let (radius, font_size) = tile_metrics(BITMAP_SIZE);
        let snapshot = renderer.draw_transparent(BITMAP_SIZE, BITMAP_SIZE, |frame| {
            let tile = Rect::new(0.0, 0.0, BITMAP_SIZE, BITMAP_SIZE);
            frame.rounded(tile, radius, background);
            if label.is_empty() {
                return;
            }
            let font = Font::ui(font_size).bold();
            let metrics = frame.metrics(font);
            let width = frame.measure(font, label);
            // Same vertical centering as CPUI text in a line box of `BITMAP_SIZE`, on a physical
            // pixel.
            let scale = frame.scale();
            let baseline = ((BITMAP_SIZE + metrics.cap_height) / 2.0 * scale).round() / scale;
            let clip = frame.bounds();
            frame.text(
                font,
                ((BITMAP_SIZE - width) / 2.0, baseline),
                label,
                foreground,
                clip,
            );
        });
        Some(non_premultiplied(snapshot))
    })
}

/// Converts the premultiplied ARGB pixels of a transparent render to a [`Bitmap`].
fn non_premultiplied(snapshot: Snapshot) -> Bitmap {
    let (width, height) = (snapshot.width, snapshot.height);
    let mut rgba = Vec::with_capacity(snapshot.pixels.len() * 4);
    for pixel in snapshot.pixels {
        let alpha = pixel >> 24;
        let channel = |c: u32| match alpha {
            0 => 0,
            a => ((c * 255 + a / 2) / a).min(255) as u8,
        };
        rgba.extend_from_slice(&[
            channel((pixel >> 16) & 0xff),
            channel((pixel >> 8) & 0xff),
            channel(pixel & 0xff),
            alpha as u8,
        ]);
    }
    Bitmap::from_rgba(width, height, rgba).expect("badge bitmap has the snapshot's size")
}

/// The tile of `(dark, index)` without initials, used when the fonts cannot be rasterized.
fn flat(dark: bool, index: usize) -> Bitmap {
    let (background, _) = colors(dark, index);
    let px = (BITMAP_SIZE * BITMAP_SCALE) as u32;
    let radius = tile_metrics(BITMAP_SIZE).0 * BITMAP_SCALE;
    let (r, g, b) = (
        (background.r * 255.0).round() as u8,
        (background.g * 255.0).round() as u8,
        (background.b * 255.0).round() as u8,
    );
    let half = px as f32 / 2.0;
    let mut rgba = vec![0u8; (px * px * 4) as usize];
    for y in 0..px {
        for x in 0..px {
            let qx = (x as f32 + 0.5 - half).abs() - (half - radius);
            let qy = (y as f32 + 0.5 - half).abs() - (half - radius);
            let outside =
                (qx.max(0.0).powi(2) + qy.max(0.0).powi(2)).sqrt() + qx.max(qy).min(0.0) - radius;
            let alpha = (0.5 - outside).clamp(0.0, 1.0);
            if alpha <= 0.0 {
                continue;
            }
            let at = ((y * px + x) * 4) as usize;
            rgba[at..at + 4].copy_from_slice(&[r, g, b, (alpha * 255.0).round() as u8]);
        }
    }
    Bitmap::from_rgba(px, px, rgba).expect("badge bitmap has the declared size")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn palettes_are_readable_and_wrap() {
        for index in 0..BADGE_COLORS * 2 {
            let (light_bg, light_text) = colors(false, index);
            assert_eq!(light_text, Color::hex(0xFFFFFF));
            assert_ne!(light_bg, light_text);
            let (dark_bg, dark_text) = colors(true, index);
            assert_eq!(dark_text, Color::hex(0x1A1B1F));
            assert_ne!(dark_bg, dark_text);
        }
        assert_eq!(colors(false, 0), colors(false, BADGE_COLORS));
    }

    #[test]
    fn bitmap_badges_use_the_real_interface_font() {
        let Some(fonts) = FontSystem::new(&FontSet::default()).ok() else {
            return; // No usable fonts in this environment: nothing to rasterize with.
        };
        let size = (BITMAP_SIZE * BITMAP_SCALE) as u32;
        let lua = cached(&fonts, false, 0, "LU").expect("badge bitmap");
        assert_eq!(lua.size(), (size, size));
        // Different initials draw different pixels, and the same request is cached.
        let notes = cached(&fonts, false, 0, "NO").expect("badge bitmap");
        assert_ne!(lua, notes);
        assert_eq!(lua, cached(&fonts, false, 0, "LU").expect("badge bitmap"));
        // A full-width initial is drawn too, not dropped like the old dot-matrix font did.
        let chinese = cached(&fonts, false, 0, "我").expect("badge bitmap");
        assert_ne!(chinese, flat(false, 0));
    }
}
