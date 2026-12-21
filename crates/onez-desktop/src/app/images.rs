//! Attachment loading, preview caches and image selection.

use super::{ImageAttachment, OnezApp, RightTab, SelectedImage, MAX_PENDING_IMAGES};
use cpui::{Bitmap, FileDialog, Ui};
use onez_core::types::ImageContent;
use onez_core::util;
use std::path::Path;

/// Decodes an image block into a bitmap no larger than `max_side` on either side.
fn preview_bitmap(content: &ImageContent, max_side: u32) -> Option<Bitmap> {
    let png = onez_core::image::preview_png(content, max_side).ok()?;
    Bitmap::from_png(&png).ok()
}

impl OnezApp {
    /// Opens the system file picker for one or more image files.
    pub fn pick_images(&mut self, ui: &mut Ui) {
        ui.show_file_dialog(
            "add_images",
            FileDialog::open_files()
                .title("选择图片")
                .filter("图片", &onez_core::image::IMAGE_EXTENSIONS),
        );
    }

    /// Normalizes image bytes (clipboard screenshots, files) and attaches them to the composer.
    pub fn attach_image_bytes(&mut self, bytes: &[u8], label: &str) -> Result<(), String> {
        if self.pending_images.len() >= MAX_PENDING_IMAGES {
            return Err(format!("一次最多添加 {MAX_PENDING_IMAGES} 张图片"));
        }
        let content = onez_core::image::image_content_from_bytes(bytes)?;
        self.pending_images.push(ImageAttachment {
            content,
            label: label.to_string(),
            key: util::new_id("pending"),
        });
        Ok(())
    }

    /// Loads an image file from disk and attaches it to the composer.
    pub fn attach_image_file(&mut self, path: &Path) -> Result<(), String> {
        if self.pending_images.len() >= MAX_PENDING_IMAGES {
            return Err(format!("一次最多添加 {MAX_PENDING_IMAGES} 张图片"));
        }
        let content = onez_core::image::image_content_from_file(path)?;
        let label = path
            .file_name()
            .map(|name| name.to_string_lossy().to_string())
            .unwrap_or_else(|| "图片".to_string());
        self.pending_images.push(ImageAttachment {
            content,
            label,
            key: util::new_id("pending"),
        });
        Ok(())
    }

    pub fn remove_pending_image(&mut self, index: usize) {
        if index < self.pending_images.len() {
            self.pending_images.remove(index);
        }
    }

    pub fn clear_pending_images(&mut self) {
        self.pending_images.clear();
    }

    /// Returns a cached display bitmap for `content` (decoded from the stored original), sized to
    /// at most `max_side` on either side. The cache key should include the size class.
    pub(crate) fn cached_image_bitmap(
        &mut self,
        key: &str,
        content: &ImageContent,
        max_side: u32,
    ) -> Option<Bitmap> {
        if let Some(cached) = self.image_cache.get(key) {
            return cached.clone();
        }
        let bitmap = preview_bitmap(content, max_side);
        self.image_cache.insert(key.to_string(), bitmap.clone());
        bitmap
    }

    /// Returns cached metadata of the stored original image for hover cards and the inspector.
    pub(crate) fn cached_image_info(
        &mut self,
        key: &str,
        content: &ImageContent,
    ) -> Option<onez_core::image::ImageInfo> {
        if let Some(cached) = self.image_info_cache.get(key) {
            return cached.clone();
        }
        let info = onez_core::image::image_info(content).ok();
        self.image_info_cache.insert(key.to_string(), info.clone());
        info
    }

    /// Shows `content` in the right inspector's Image tab, opening the inspector when hidden.
    pub(crate) fn select_image(
        &mut self,
        key: &str,
        content: &ImageContent,
        label: &str,
        source: &'static str,
    ) {
        let info = self.cached_image_info(key, content);
        self.selected_image = Some(SelectedImage {
            content: content.clone(),
            label: label.to_string(),
            source,
            key: key.to_string(),
            info,
        });
        self.right_tab = RightTab::Image;
        self.inspector_open = true;
    }

    /// Clears the image preview and leaves the Image tab (closing the inspector when no other tab applies).
    pub(crate) fn close_image_preview(&mut self) {
        self.selected_image = None;
        if self.right_tab == RightTab::Image {
            self.right_tab = RightTab::Overview;
        }
    }
}
