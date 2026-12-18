//! Image helpers: original attachments for session preview, compressed WebP for model input,
//! base64 handling and small previews for the desktop UI.

use std::collections::HashMap;
use std::fs;
use std::io::Cursor;
use std::path::Path;
use std::sync::{Arc, LazyLock, Mutex};

use base64::{engine::general_purpose::STANDARD, Engine};
use image::metadata::Orientation;
use image::{DynamicImage, ImageDecoder, ImageFormat, ImageReader};
use image_webp::{ColorType as WebpColorType, EncoderParams, WebPEncoder};
use rpi_ai::types::{Content, ImageContent, ImageContentType, UserContent};
use rpi_tools::{ProcessedImage, ReadImageProcessor};

/// Largest raw image file accepted when attaching local files.
pub const MAX_IMAGE_FILE_BYTES: u64 = 32 * 1024 * 1024;

/// Longest side of the PNG used for small UI previews (thumbnails and hover cards).
pub const PREVIEW_MAX_SIDE: u32 = 640;

/// Longest side of the PNG used when showing an image in the right inspector.
pub const FULL_PREVIEW_MAX_SIDE: u32 = 2048;

/// Longest side of the image sent to the model after WebP compression.
pub const MODEL_IMAGE_MAX_SIDE: u32 = 2000;

/// Base64 ceiling for inline model images (matches pi's inline limit).
const MODEL_IMAGE_MAX_BASE64_BYTES: usize = 9 * 1024 * 1024 / 2;

/// Lossy WebP quality used for model input.
const MODEL_WEBP_QUALITY: u8 = 82;

/// File extensions offered by the image picker and accepted on drag-and-drop.
pub const IMAGE_EXTENSIONS: [&str; 6] = ["png", "jpg", "jpeg", "gif", "webp", "bmp"];

const UNSUPPORTED_IMAGE: &str = "不支持的图片格式（支持 PNG / JPEG / GIF / WebP / BMP）";

/// Basic facts about a stored original image.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImageInfo {
    pub width: u32,
    pub height: u32,
    pub mime_type: String,
    /// Decoded byte length of the original image.
    pub byte_len: usize,
}

/// Whether `path` has a supported image extension (the real format is detected by content).
pub fn is_image_path(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| {
            IMAGE_EXTENSIONS
                .iter()
                .any(|known| ext.eq_ignore_ascii_case(known))
        })
}

/// Decodes a standard base64 image payload.
pub fn decode_base64(data: &str) -> Result<Vec<u8>, String> {
    STANDARD
        .decode(data)
        .map_err(|err| format!("图片数据无法解码：{err}"))
}

/// File extension for a supported image MIME type.
pub fn extension_for_mime(mime_type: &str) -> &'static str {
    match mime_type {
        "image/png" => "png",
        "image/jpeg" => "jpg",
        "image/gif" => "gif",
        "image/webp" => "webp",
        "image/bmp" => "bmp",
        _ => "png",
    }
}

/// Decodes image bytes and applies EXIF orientation, returning the pixels and MIME type.
fn decode_oriented(bytes: &[u8]) -> Result<(DynamicImage, &'static str), String> {
    let reader = ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .map_err(|_| UNSUPPORTED_IMAGE.to_string())?;
    let format = reader.format();
    let mut decoder = reader
        .into_decoder()
        .map_err(|_| UNSUPPORTED_IMAGE.to_string())?;
    let orientation = decoder
        .orientation()
        .unwrap_or(Orientation::NoTransforms);
    let mut img = DynamicImage::from_decoder(decoder).map_err(|_| UNSUPPORTED_IMAGE.to_string())?;
    img.apply_orientation(orientation);
    let mime = rpi_tools::detect_supported_image_mime_type(bytes)
        .or_else(|| format.map(|format| format.to_mime_type()))
        .unwrap_or("image/png");
    Ok((img, mime))
}

/// Normalizes raw image bytes into an inline image block that keeps the **original** bytes.
///
/// The stored image is the untouched original (original format and quality) so the conversation
/// preview and the system image viewer show exactly what the user attached. Model input is
/// compressed to WebP separately by [`model_image_content`].
pub fn image_content_from_bytes(bytes: &[u8]) -> Result<ImageContent, String> {
    if bytes.is_empty() {
        return Err("图片内容为空".into());
    }
    let (_, mime) = decode_oriented(bytes)?;
    Ok(ImageContent {
        kind: ImageContentType,
        data: STANDARD.encode(bytes).into(),
        mime_type: mime.to_string(),
    })
}

/// Loads an image file for session storage and preview, keeping its original bytes.
pub fn image_content_from_file(path: &Path) -> Result<ImageContent, String> {
    let metadata = fs::metadata(path).map_err(|err| format!("无法读取图片文件：{err}"))?;
    if !metadata.is_file() {
        return Err("所选路径不是文件".into());
    }
    if metadata.len() > MAX_IMAGE_FILE_BYTES {
        return Err("图片文件过大（上限 32 MB）".into());
    }
    let bytes = fs::read(path).map_err(|err| format!("无法读取图片文件：{err}"))?;
    image_content_from_bytes(&bytes)
}

/// Describes a stored image (dimensions after EXIF orientation, format and original byte size).
pub fn image_info(content: &ImageContent) -> Result<ImageInfo, String> {
    let bytes = decode_base64(&content.data)?;
    let (img, mime) = decode_oriented(&bytes)?;
    let mime_type = if content.mime_type.is_empty() {
        mime.to_string()
    } else {
        content.mime_type.clone()
    };
    Ok(ImageInfo {
        width: img.width(),
        height: img.height(),
        mime_type,
        byte_len: bytes.len(),
    })
}

/// Decodes an image block into a PNG preview no larger than `max_side` on either side, for
/// display in the UI. The pixels come from the stored original image.
pub fn preview_png(content: &ImageContent, max_side: u32) -> Result<Vec<u8>, String> {
    let bytes = decode_base64(&content.data)?;
    let (img, _) = decode_oriented(&bytes)?;
    let resized = if img.width() > max_side || img.height() > max_side {
        img.resize(
            max_side,
            max_side,
            image::imageops::FilterType::Lanczos3,
        )
    } else {
        img
    };
    let mut out = Vec::new();
    resized
        .write_to(&mut Cursor::new(&mut out), ImageFormat::Png)
        .map_err(|err| format!("无法编码图片预览：{err}"))?;
    Ok(out)
}

/// Compresses original image bytes into a lossy WebP payload suitable for model input.
fn compress_to_webp(bytes: &[u8]) -> Result<Vec<u8>, String> {
    let (img, _) = decode_oriented(bytes)?;
    let mut max_side = MODEL_IMAGE_MAX_SIDE;
    let mut quality = MODEL_WEBP_QUALITY;
    for _ in 0..12 {
        let candidate = if img.width() > max_side || img.height() > max_side {
            img.resize(
                max_side,
                max_side,
                image::imageops::FilterType::Lanczos3,
            )
        } else {
            img.clone()
        };
        let encoded = encode_webp(&candidate, quality)?;
        if encoded.len().div_ceil(3) * 4 < MODEL_IMAGE_MAX_BASE64_BYTES {
            return Ok(encoded);
        }
        if quality > 46 {
            quality = quality.saturating_sub(12).max(40);
        } else {
            max_side = (max_side * 3 / 4).max(1);
            if max_side < 64 {
                break;
            }
        }
    }
    Err("图片过大，无法压缩到内联图片上限内".into())
}

fn encode_webp(img: &DynamicImage, quality: u8) -> Result<Vec<u8>, String> {
    let mut params = EncoderParams::default();
    params.use_lossy = true;
    params.lossy_quality = quality;
    let has_alpha = img.color().has_alpha();
    let mut out = Vec::new();
    let lossy = {
        let mut encoder = WebPEncoder::new(&mut out);
        encoder.set_params(params);
        if has_alpha {
            let rgba = img.to_rgba8();
            encoder.encode(rgba.as_raw(), rgba.width(), rgba.height(), WebpColorType::Rgba8)
        } else {
            let rgb = img.to_rgb8();
            encoder.encode(rgb.as_raw(), rgb.width(), rgb.height(), WebpColorType::Rgb8)
        }
    };
    if lossy.is_ok() {
        return Ok(out);
    }
    // Very small or unusual images can fail lossy VP8 encoding; lossless WebP still compresses.
    out.clear();
    let mut encoder = WebPEncoder::new(&mut out);
    encoder.set_params(EncoderParams::default());
    let lossless = if has_alpha {
        let rgba = img.to_rgba8();
        encoder.encode(rgba.as_raw(), rgba.width(), rgba.height(), WebpColorType::Rgba8)
    } else {
        let rgb = img.to_rgb8();
        encoder.encode(rgb.as_raw(), rgb.width(), rgb.height(), WebpColorType::Rgb8)
    };
    lossless.map_err(|err| format!("WebP 编码失败：{err}"))?;
    Ok(out)
}

struct ModelImageCache {
    /// Keyed by the address of the shared base64 buffer. The original `Arc` is held in the entry
    /// so the address cannot be reused by a different image while the entry lives.
    entries: HashMap<usize, (Arc<str>, ImageContent)>,
}

static MODEL_IMAGE_CACHE: LazyLock<Mutex<ModelImageCache>> = LazyLock::new(|| {
    Mutex::new(ModelImageCache {
        entries: HashMap::new(),
    })
});

/// Cache key of an original content: the shared base64 buffer identity. Cloned messages share the
/// `Arc<str>`, so repeat conversions avoid re-hashing or re-encoding large payloads.
fn cache_key(content: &ImageContent) -> usize {
    Arc::as_ptr(&content.data) as *const u8 as usize
}

/// Returns the model-facing version of an image: lossy WebP compressed to fit inline limits.
///
/// The original content is left untouched for persistence and preview. Conversions are cached
/// in memory by content identity so each request does not re-encode the same history images.
pub fn model_image_content(content: &ImageContent) -> ImageContent {
    let key = cache_key(content);
    if let Ok(cache) = MODEL_IMAGE_CACHE.lock() {
        if let Some((original, hit)) = cache.entries.get(&key) {
            if original.len() == content.data.len() {
                return hit.clone();
            }
        }
    }
    let converted = compress_model_image(content).unwrap_or_else(|_| fallback_model_image(content));
    if let Ok(mut cache) = MODEL_IMAGE_CACHE.lock() {
        if cache.entries.len() >= 64 {
            cache.entries.clear();
        }
        cache
            .entries
            .insert(key, (Arc::clone(&content.data), converted.clone()));
    }
    converted
}

fn compress_model_image(content: &ImageContent) -> Result<ImageContent, String> {
    let bytes = decode_base64(&content.data)?;
    let webp = compress_to_webp(&bytes)?;
    Ok(ImageContent {
        kind: ImageContentType,
        data: STANDARD.encode(webp).into(),
        mime_type: "image/webp".into(),
    })
}

/// Fallback if WebP encoding fails: use the pi inline normalizer, then the original content.
fn fallback_model_image(content: &ImageContent) -> ImageContent {
    if let Ok(bytes) = decode_base64(&content.data) {
        if let Ok(processed) = rpi_tools::image_processing::prepare_inline_image(&bytes) {
            return ImageContent {
                kind: ImageContentType,
                data: processed.data.into(),
                mime_type: processed.mime_type,
            };
        }
    }
    content.clone()
}

/// Read-tool image processor that keeps the original file bytes in the stored tool result so
/// the conversation preview shows the source image; compression happens at the model boundary.
pub struct OriginalImageProcessor;

impl ReadImageProcessor for OriginalImageProcessor {
    fn process(
        &self,
        bytes: &[u8],
        mime_type: &str,
        _auto_resize: bool,
    ) -> Result<ProcessedImage, String> {
        // Keep the original file bytes so the conversation preview shows the source image;
        // compression to WebP happens at the model boundary (`project_to_provider`).
        if bytes.len() as u64 <= MAX_IMAGE_FILE_BYTES {
            if let Some(detected) = rpi_tools::detect_supported_image_mime_type(bytes) {
                return Ok(ProcessedImage {
                    data: STANDARD.encode(bytes),
                    mime_type: detected.to_string(),
                    hints: vec![],
                });
            }
        }
        rpi_tools::image_processing::prepare_inline_image(bytes)
            .map_err(|_| format!("不支持的图片格式：{mime_type}"))
    }
}

/// Builds the provider-facing user content for a prompt with optional image attachments.
///
/// Without images this stays a plain text message (keeps existing session JSON unchanged).
pub fn user_content_with_images(text: &str, images: &[ImageContent]) -> UserContent {
    if images.is_empty() {
        return UserContent::Text(text.to_string());
    }
    let mut blocks = Vec::with_capacity(images.len() + usize::from(!text.is_empty()));
    if !text.is_empty() {
        blocks.push(Content::text(text));
    }
    blocks.extend(images.iter().cloned().map(Content::Image));
    UserContent::Blocks(blocks)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 1x1 transparent PNG.
    const TINY_PNG_BASE64: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==";

    #[test]
    fn image_bytes_keep_original_and_preview_as_png() {
        let bytes = decode_base64(TINY_PNG_BASE64).unwrap();
        let content = image_content_from_bytes(&bytes).unwrap();
        assert_eq!(content.mime_type, "image/png");
        assert_eq!(decode_base64(&content.data).unwrap(), bytes);
        let preview = preview_png(&content, PREVIEW_MAX_SIDE).unwrap();
        assert!(preview.starts_with(b"\x89PNG"));
        let info = image_info(&content).unwrap();
        assert_eq!((info.width, info.height), (1, 1));
        assert_eq!(info.mime_type, "image/png");
        assert_eq!(info.byte_len, bytes.len());
    }

    #[test]
    fn model_image_content_is_compressed_webp() {
        let content =
            image_content_from_bytes(&decode_base64(TINY_PNG_BASE64).unwrap()).unwrap();
        let model = model_image_content(&content);
        assert_eq!(model.mime_type, "image/webp");
        let bytes = decode_base64(&model.data).unwrap();
        assert!(bytes.starts_with(b"RIFF"));
        assert_eq!(&bytes[8..12], b"WEBP");
        // The original content stays untouched for preview.
        assert_eq!(content.mime_type, "image/png");
        // Cached conversions return identical data.
        let cached = model_image_content(&content);
        assert_eq!(cached.data, model.data);
    }

    #[test]
    fn image_files_load_and_invalid_content_is_rejected() {
        let dir = std::env::temp_dir().join(format!(
            "1z-image-test-{}",
            crate::util::new_id("t")
        ));
        fs::create_dir_all(&dir).unwrap();
        let png = dir.join("pixel.png");
        fs::write(&png, decode_base64(TINY_PNG_BASE64).unwrap()).unwrap();
        assert!(is_image_path(&png));
        assert!(is_image_path(Path::new("shot.JPG")));
        assert!(!is_image_path(Path::new("notes.txt")));
        let content = image_content_from_file(&png).unwrap();
        assert_eq!(content.mime_type, "image/png");

        let text = dir.join("notes.txt");
        fs::write(&text, "not an image").unwrap();
        let err = image_content_from_file(&text).unwrap_err();
        assert!(err.contains("不支持的图片格式"), "{err}");
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn user_content_keeps_plain_text_without_images_and_adds_blocks_with_them() {
        assert!(matches!(
            user_content_with_images("hello", &[]),
            UserContent::Text(text) if text == "hello"
        ));
        let content = image_content_from_bytes(&decode_base64(TINY_PNG_BASE64).unwrap()).unwrap();
        let message = user_content_with_images("look", std::slice::from_ref(&content));
        match message {
            UserContent::Blocks(blocks) => {
                assert!(matches!(&blocks[0], Content::Text(text) if text.text == "look"));
                assert!(matches!(&blocks[1], Content::Image(image) if image == &content));
            }
            other => panic!("expected blocks, got {other:?}"),
        }
        // Image-only prompts have no leading empty text block.
        match user_content_with_images("", &[content]) {
            UserContent::Blocks(blocks) => {
                assert_eq!(blocks.len(), 1);
                assert!(matches!(&blocks[0], Content::Image(_)));
            }
            other => panic!("expected image block, got {other:?}"),
        }
    }
}
