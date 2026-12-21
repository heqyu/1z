//! Selected image preview, dimensions and export for an external viewer.

use super::editor::open_with_system;
use super::{card_style, hint};
use crate::app::OnezApp;
use crate::theme;
use crate::widgets;
use cpui::{IconName, Style, Ui};
use std::fs;
use std::path::PathBuf;

impl OnezApp {
    pub(super) fn inspector_image(&mut self, ui: &mut Ui) {
        let t = ui.theme();
        let Some(selected) = self.selected_image.clone() else {
            ui.container(Style::column().w_fill().fill().center())
                .children(|ui| {
                    hint(ui, "在对话中点击图片链接，即可在这里查看原图与详情。");
                });
            return;
        };
        let key = format!("{}:full", selected.key);
        let bitmap = self.cached_image_bitmap(
            &key,
            &selected.content,
            onez_core::image::FULL_PREVIEW_MAX_SIDE,
        );
        // Copies for the system viewer are written beside the app data, keyed by content.
        let open_external = std::cell::Cell::new(false);
        let close_preview = std::cell::Cell::new(false);
        ui.column().w_fill().h_fill().gap(10).children(|ui| {
            ui.row().w_fill().items_center().gap(6).children(|ui| {
                ui.icon(IconName::Image).size(15).text_color(t.accent);
                ui.text(&selected.label)
                    .text_size(13.5)
                    .font_semibold()
                    .truncate();
                ui.spacer();
                if widgets::icon_button(ui, IconName::ExternalLink, "用系统程序打开") {
                    open_external.set(true);
                }
                if widgets::icon_button(ui, IconName::Close, "关闭图片预览") {
                    close_preview.set(true);
                }
            });
            ui.container(card_style(&t)).children(|ui| {
                let info = selected.info.clone();
                ui.row().w_fill().gap(14).items_start().children(|ui| {
                    ui.column().gap(4).children(|ui| {
                        ui.text("来源").text_size(11.0).muted();
                        ui.text(match selected.source {
                            "user" => "用户发送",
                            "tool" => "工具读取",
                            other => other,
                        })
                        .text_size(12.5)
                        .font_medium();
                    });
                    ui.column().gap(4).children(|ui| {
                        ui.text("格式").text_size(11.0).muted();
                        ui.text(
                            info.as_ref()
                                .map(|info| info.mime_type.clone())
                                .unwrap_or_else(|| selected.content.mime_type.clone()),
                        )
                        .text_size(12.5)
                        .font_medium();
                    });
                    ui.column().gap(4).children(|ui| {
                        ui.text("尺寸").text_size(11.0).muted();
                        ui.text(match &info {
                            Some(info) => format!("{} × {}", info.width, info.height),
                            None => "—".to_string(),
                        })
                        .text_size(12.5)
                        .font_medium();
                    });
                    ui.column().gap(4).children(|ui| {
                        ui.text("原图大小").text_size(11.0).muted();
                        ui.text(match &info {
                            Some(info) => format_image_size(info.byte_len),
                            None => format_image_size(selected.content.data.len() / 4 * 3),
                        })
                        .text_size(12.5)
                        .font_medium();
                    });
                });
            });
            ui.container(
                Style::column()
                    .w_fill()
                    .fill()
                    .bg(theme::code_bg(&t))
                    .border(1, t.border)
                    .rounded(12)
                    .p(8),
            )
            .children(|ui| match &bitmap {
                Some(bitmap) => {
                    ui.scroll().fill().children(|ui| {
                        let max_w = (ui.available_width() - 16.0).max(120.0);
                        let (w, h) = fit_image_size_in(bitmap.size(), max_w, 720.0);
                        ui.image(bitmap).size(w, h).alt("右侧预览图片");
                    });
                }
                None => {
                    hint(ui, "无法解码该图片，可用系统程序打开。");
                }
            });
            hint(
                ui,
                "预览与系统程序打开的都是原图；发送给模型时会自动压缩为 WebP。",
            );
        });
        if close_preview.get() {
            self.close_image_preview();
        }
        if open_external.get() {
            match self.write_selected_image_file(&selected) {
                Ok(path) => {
                    if let Err(err) = open_with_system(&path.to_string_lossy()) {
                        self.pending_toast = Some(format!("无法打开图片：{err}"));
                    }
                }
                Err(err) => self.pending_toast = Some(err),
            }
        }
    }

    /// Writes the selected original image to a cache file for the system viewer.
    fn write_selected_image_file(
        &self,
        selected: &crate::app::SelectedImage,
    ) -> Result<PathBuf, String> {
        let bytes = onez_core::image::decode_base64(&selected.content.data)?;
        let dir = self.paths.home.join("images");
        fs::create_dir_all(&dir).map_err(|err| format!("无法创建图片缓存目录：{err}"))?;
        use std::collections::hash_map::DefaultHasher;
        use std::hash::{Hash, Hasher};
        let mut hasher = DefaultHasher::new();
        selected.key.hash(&mut hasher);
        selected.content.mime_type.hash(&mut hasher);
        let hash = hasher.finish();
        let ext = onez_core::image::extension_for_mime(&selected.content.mime_type);
        let path = dir.join(format!("image-{hash:016x}.{ext}"));
        if !path.exists() {
            fs::write(&path, bytes).map_err(|err| format!("无法写入图片文件：{err}"))?;
        }
        Ok(path)
    }
}

/// Human-readable image byte size for the inspector details: `512 B`, `1.2 KB`, `3.4 MB`.
fn format_image_size(bytes: usize) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = 1024.0 * 1024.0;
    if bytes < 1024 {
        format!("{bytes} B")
    } else if (bytes as f64) < MB {
        format!("{:.1} KB", bytes as f64 / KB)
    } else {
        format!("{:.1} MB", bytes as f64 / MB)
    }
}

/// Fits `(width, height)` within `max_w` × `max_h`, scaling up small images to `max_w` when
/// `allow_upscale` is true so the inspector preview stays readable.
fn fit_image_size_in((width, height): (u32, u32), max_w: f32, max_h: f32) -> (f32, f32) {
    if width == 0 || height == 0 {
        return (max_w.min(64.0), max_h.min(64.0));
    }
    let scale = (max_w / width as f32).min(max_h / height as f32);
    (
        (width as f32 * scale).max(1.0),
        (height as f32 * scale).max(1.0),
    )
}
