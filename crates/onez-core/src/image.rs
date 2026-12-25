//! 图片辅助：保留原图的会话预览与附件存储、发给模型的 WebP 压缩输入、
//! base64 处理以及给桌面界面的小尺寸预览。

use std::collections::HashMap;
use std::fs;
use std::io::Cursor;
use std::path::Path;
use std::sync::{Arc, LazyLock, Mutex};

use base64::{engine::general_purpose::STANDARD, Engine};
use image::metadata::Orientation;
use image::{DynamicImage, ImageDecoder, ImageFormat, ImageReader};
use image_webp::{ColorType as WebpColorType, EncoderParams, WebPEncoder};
use crate::llm::types::{Content, ImageContent, ImageContentType, UserContent};

/// 附件本地文件时的原始文件体积上限。
pub const MAX_IMAGE_FILE_BYTES: u64 = 32 * 1024 * 1024;

/// 小尺寸界面预览（缩略图与悬停卡片）PNG 的最长边。
pub const PREVIEW_MAX_SIDE: u32 = 640;

/// 右侧面板展示图片时 PNG 的最长边。
pub const FULL_PREVIEW_MAX_SIDE: u32 = 2048;

/// 发给模型的图片经 WebP 压缩后的最长边。
pub const MODEL_IMAGE_MAX_SIDE: u32 = 2000;

/// 内联图片的 base64 上限。
const MODEL_IMAGE_MAX_BASE64_BYTES: usize = 9 * 1024 * 1024 / 2;

/// 内联图片的最大边长。
pub const INLINE_IMAGE_MAX_SIDE: u32 = 2000;

/// 内联图片的 base64 上限。
const INLINE_IMAGE_MAX_BASE64_BYTES: usize = MODEL_IMAGE_MAX_BASE64_BYTES;

/// 发给模型的有损 WebP 质量。
const MODEL_WEBP_QUALITY: u8 = 82;

/// 图片选择器提供且接受拖放的扩展名。
pub const IMAGE_EXTENSIONS: [&str; 6] = ["png", "jpg", "jpeg", "gif", "webp", "bmp"];

const UNSUPPORTED_IMAGE: &str = "不支持的图片格式（支持 PNG / JPEG / GIF / WebP / BMP）";

/// 已存储原图的基本信息。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImageInfo {
    pub width: u32,
    pub height: u32,
    pub mime_type: String,
    /// 原始图片解码后的字节长度。
    pub byte_len: usize,
}

/// `path` 是否为受支持的图片扩展名（真实格式仍由内容判定）。
pub fn is_image_path(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| {
            IMAGE_EXTENSIONS
                .iter()
                .any(|known| ext.eq_ignore_ascii_case(known))
        })
}

/// 解码标准 base64 图片负载。
pub fn decode_base64(data: &str) -> Result<Vec<u8>, String> {
    STANDARD
        .decode(data)
        .map_err(|err| format!("图片数据无法解码：{err}"))
}

/// 受支持图片 MIME 对应的文件扩展名。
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

/// 解码图片字节并应用 EXIF 方向，返回像素与 MIME 类型。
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
    let mime = detect_supported_image_mime_type(bytes)
        .or_else(|| format.map(|format| format.to_mime_type()))
        .unwrap_or("image/png");
    Ok((img, mime))
}

/// 将原始图片字节归一化为保留**原图**字节的内联图片块。
///
/// 存储的图片保持原样（原格式、原质量），使会话预览与系统图片查看器呈现的内容与
/// 用户附件完全一致。发给模型的输入由 [`model_image_content`] 单独压成 WebP。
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

/// 读取图片文件供会话存储与预览，保留其原始字节。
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

/// 描述已存储的图片（按 EXIF 方向修正后的尺寸、格式与原始字节数）。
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

/// 把图片块解码为两侧不超过 `max_side` 的 PNG 预览供界面展示，像素来自存储的原图。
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

/// 把原图字节压缩成适合模型输入的有损 WebP 负载。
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
    // 极小或不寻常的图片可能有损 VP8 编码失败；无损 WebP 仍能压缩。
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
    /// 以共享 base64 缓冲区的地址作为键。条目内持有原 `Arc`，因此条目存活期间该地址
    /// 不会被另一张图片复用。
    entries: HashMap<usize, (Arc<str>, ImageContent)>,
}

static MODEL_IMAGE_CACHE: LazyLock<Mutex<ModelImageCache>> = LazyLock::new(|| {
    Mutex::new(ModelImageCache {
        entries: HashMap::new(),
    })
});

/// 原图内容的缓存键：共享 base64 缓冲区的身份。克隆后的消息共享同一个 `Arc<str>`，
/// 因此重复转换不必重新哈希或重新编码大负载。
fn cache_key(content: &ImageContent) -> usize {
    Arc::as_ptr(&content.data) as *const u8 as usize
}

/// 返回图片面向模型的版本：压到内联上限内的有损 WebP。
///
/// 原内容保持不变供持久化与预览。转换结果按内容身份缓存在内存中，
/// 每次请求不会重复编码同一批历史图片。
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

/// WebP 编码失败时的降级路径：先用内联规范化器，再退回原内容。
fn fallback_model_image(content: &ImageContent) -> ImageContent {
    if let Ok(bytes) = decode_base64(&content.data) {
        if let Ok(processed) = prepare_inline_image(&bytes) {
            return processed;
        }
    }
    content.clone()
}

/// 检测受支持图片的 MIME 类型；不识别动态 PNG、JPEG-XT 与无效 BMP。
pub fn detect_supported_image_mime_type(bytes: &[u8]) -> Option<&'static str> {
    if is_jpeg(bytes) {
        return Some("image/jpeg");
    }
    if is_png(bytes) {
        return Some("image/png");
    }
    if bytes.len() >= 6 && bytes.starts_with(b"GIF") {
        return Some("image/gif");
    }
    if bytes.len() >= 12 && bytes.starts_with(b"RIFF") && &bytes[8..12] == b"WEBP" {
        return Some("image/webp");
    }
    if bytes.starts_with(b"BM") && is_bmp(bytes) {
        return Some("image/bmp");
    }
    None
}

fn read_u16_le(bytes: &[u8], offset: usize) -> u16 {
    if offset + 1 >= bytes.len() {
        return 0;
    }
    u16::from_le_bytes([bytes[offset], bytes[offset + 1]])
}

fn read_u32_be(bytes: &[u8], offset: usize) -> u32 {
    if offset + 3 >= bytes.len() {
        return 0;
    }
    u32::from_be_bytes([
        bytes[offset],
        bytes[offset + 1],
        bytes[offset + 2],
        bytes[offset + 3],
    ])
}

fn read_u32_le(bytes: &[u8], offset: usize) -> u32 {
    if offset + 3 >= bytes.len() {
        return 0;
    }
    u32::from_le_bytes([
        bytes[offset],
        bytes[offset + 1],
        bytes[offset + 2],
        bytes[offset + 3],
    ])
}

fn is_jpeg(bytes: &[u8]) -> bool {
    // JPEG-XT 变体（FF D8 FF F7）不受支持。
    bytes.starts_with(&[0xFF, 0xD8, 0xFF]) && bytes.get(3).copied() != Some(0xF7)
}

const PNG_SIGNATURE: [u8; 8] = [0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A];

/// 静态 PNG：首块为长度 13 的 IHDR，且 `IDAT` 之前没有 `acTL` 块。
fn is_png(bytes: &[u8]) -> bool {
    if !bytes.starts_with(&PNG_SIGNATURE) {
        return false;
    }
    bytes.len() >= 16
        && read_u32_be(bytes, 8) == 13
        && &bytes[12..16] == b"IHDR"
        && !is_animated_png(bytes)
}

fn is_animated_png(bytes: &[u8]) -> bool {
    if bytes.len() < 8 {
        return false;
    }
    let mut offset = 8usize;
    loop {
        if offset + 8 > bytes.len() {
            return false;
        }
        let length = read_u32_be(bytes, offset) as usize;
        let type_offset = offset + 4;
        if type_offset + 4 > bytes.len() {
            return false;
        }
        let chunk_type = &bytes[type_offset..type_offset + 4];
        if chunk_type == b"acTL" {
            return true;
        }
        if chunk_type == b"IDAT" {
            return false;
        }
        let next = offset.checked_add(12).and_then(|value| value.checked_add(length));
        match next {
            Some(next) if next > offset => offset = next,
            _ => return false,
        }
    }
}

fn is_bmp(bytes: &[u8]) -> bool {
    if bytes.len() < 26 {
        return false;
    }
    let declared_file_size = read_u32_le(bytes, 2);
    let pixel_data_offset = read_u32_le(bytes, 10) as usize;
    let dib_header_size = read_u32_le(bytes, 14) as usize;
    if declared_file_size != 0 && declared_file_size < 26 {
        return false;
    }
    if pixel_data_offset < 14 + dib_header_size {
        return false;
    }
    if declared_file_size != 0 && pixel_data_offset >= declared_file_size as usize {
        return false;
    }
    let (planes, bpp) = if dib_header_size == 12 {
        (read_u16_le(bytes, 22), read_u16_le(bytes, 24))
    } else if (12..=124).contains(&dib_header_size) {
        if bytes.len() < 30 {
            return false;
        }
        (read_u16_le(bytes, 26), read_u16_le(bytes, 28))
    } else {
        return false;
    };
    planes == 1 && matches!(bpp, 1 | 4 | 8 | 16 | 24 | 32)
}

/// 将原始字节规范化为受内联体积上限约束的图片：小图保留原字节，超大图缩放并转码。
pub fn prepare_inline_image(bytes: &[u8]) -> Result<ImageContent, String> {
    let reader = ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .map_err(|err| err.to_string())?;
    let mut decoder = reader.into_decoder().map_err(|err| err.to_string())?;
    let orientation = decoder.orientation().map_err(|err| err.to_string())?;
    let mut img = DynamicImage::from_decoder(decoder).map_err(|err| err.to_string())?;
    img.apply_orientation(orientation);
    let original = (img.width(), img.height());
    let mime = detect_supported_image_mime_type(bytes);
    let base64_len = bytes.len().div_ceil(3) * 4;
    if matches!(
        mime,
        Some("image/png" | "image/jpeg" | "image/gif" | "image/webp")
    ) && original.0 <= INLINE_IMAGE_MAX_SIDE
        && original.1 <= INLINE_IMAGE_MAX_SIDE
        && base64_len < INLINE_IMAGE_MAX_BASE64_BYTES
        && orientation == Orientation::NoTransforms
    {
        return Ok(ImageContent {
            kind: ImageContentType,
            data: STANDARD.encode(bytes).into(),
            mime_type: mime.unwrap_or("image/png").to_string(),
        });
    }
    img = resize_image(
        img,
        Some(INLINE_IMAGE_MAX_SIDE),
        Some(INLINE_IMAGE_MAX_SIDE),
    );
    for _ in 0..8 {
        let png = encode_inline(&img, InlineFormat::Png)?;
        let mut candidate = (png, "image/png");
        if candidate.0.len().div_ceil(3) * 4 >= INLINE_IMAGE_MAX_BASE64_BYTES {
            // JPEG 不支持 alpha，把透明通道合成到白底后再编码。
            let mut rgb = img.to_rgb8();
            let rgba = img.to_rgba8();
            for (target, source) in rgb.pixels_mut().zip(rgba.pixels()) {
                let alpha = source[3] as u16;
                for channel in 0..3 {
                    target[channel] =
                        ((source[channel] as u16 * alpha + 255 * (255 - alpha)) / 255) as u8;
                }
            }
            let rgb = DynamicImage::ImageRgb8(rgb);
            for quality in [85, 70, 50] {
                let jpeg = encode_inline(&rgb, InlineFormat::Jpeg { quality })?;
                if jpeg.len() < candidate.0.len() {
                    candidate = (jpeg, "image/jpeg");
                }
                if candidate.0.len().div_ceil(3) * 4 < INLINE_IMAGE_MAX_BASE64_BYTES {
                    break;
                }
            }
        }
        if candidate.0.len().div_ceil(3) * 4 < INLINE_IMAGE_MAX_BASE64_BYTES {
            return Ok(ImageContent {
                kind: ImageContentType,
                data: STANDARD.encode(&candidate.0).into(),
                mime_type: candidate.1.to_string(),
            });
        }
        let bounds = ((img.width() * 3 / 4).max(1), (img.height() * 3 / 4).max(1));
        img = resize_image(img, Some(bounds.0), Some(bounds.1));
    }
    Err("Image could not be resized below the inline image size limit".into())
}

enum InlineFormat {
    Png,
    Jpeg { quality: u8 },
}

fn encode_inline(img: &DynamicImage, format: InlineFormat) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    let mut cursor = Cursor::new(&mut out);
    match format {
        InlineFormat::Png => img
            .write_to(&mut cursor, ImageFormat::Png)
            .map_err(|err| format!("Failed to encode PNG: {err}"))?,
        InlineFormat::Jpeg { quality } => {
            let encoder = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut cursor, quality);
            img.write_with_encoder(encoder)
                .map_err(|err| format!("Failed to encode JPEG: {err}"))?;
        }
    }
    Ok(out)
}

fn resize_image(
    img: DynamicImage,
    max_width: Option<u32>,
    max_height: Option<u32>,
) -> DynamicImage {
    let (original_width, original_height) = (img.width(), img.height());
    let width_scale = max_width
        .map(|width| width as f64 / original_width as f64)
        .unwrap_or(1.0);
    let height_scale = max_height
        .map(|height| height as f64 / original_height as f64)
        .unwrap_or(1.0);
    let scale = width_scale.min(height_scale).min(1.0);
    if scale >= 1.0 {
        return img;
    }
    let new_width = ((original_width as f64 * scale).round() as u32).max(1);
    let new_height = ((original_height as f64 * scale).round() as u32).max(1);
    img.resize_exact(new_width, new_height, image::imageops::FilterType::Lanczos3)
}

/// `read` 工具读取图片时的处理：文件不超过上限且签名受支持时保留原字节供界面预览，
/// 否则退化为内联缩放。
pub fn read_tool_image(bytes: &[u8], mime_type: &str) -> Result<ImageContent, String> {
    if bytes.len() as u64 <= MAX_IMAGE_FILE_BYTES {
        if let Some(detected) = detect_supported_image_mime_type(bytes) {
            return Ok(ImageContent {
                kind: ImageContentType,
                data: STANDARD.encode(bytes).into(),
                mime_type: detected.to_string(),
            });
        }
    }
    prepare_inline_image(bytes).map_err(|_| format!("不支持的图片格式：{mime_type}"))
}

/// 为带可选图片附件的提问构造发给服务商的用户内容。
///
/// 没有图片时保持纯文本消息（会话 JSON 不变）。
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
        // 原始内容保持不变供预览。
        assert_eq!(content.mime_type, "image/png");
        // 缓存命中返回完全相同的数据。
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
    fn detects_supported_image_signatures() {
        assert_eq!(
            detect_supported_image_mime_type(&[0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x00]),
            Some("image/jpeg")
        );
        // JPEG-XT 变体不支持。
        assert_eq!(
            detect_supported_image_mime_type(&[0xFF, 0xD8, 0xFF, 0xF7, 0x00, 0x00]),
            None
        );
        // 静态 PNG：签名 + 长度 13 的 IHDR + IDAT 终止 acTL 扫描。
        let mut png = PNG_SIGNATURE.to_vec();
        png.extend_from_slice(&13u32.to_be_bytes());
        png.extend_from_slice(b"IHDR");
        png.extend_from_slice(&[0u8; 13]);
        png.extend_from_slice(&[0u8; 4]);
        png.extend_from_slice(&0u32.to_be_bytes());
        png.extend_from_slice(b"IDAT");
        png.extend_from_slice(&[0u8; 4]);
        assert_eq!(detect_supported_image_mime_type(&png), Some("image/png"));
        // 带 acTL 的动态 PNG 不支持。
        let mut apng = PNG_SIGNATURE.to_vec();
        apng.extend_from_slice(&13u32.to_be_bytes());
        apng.extend_from_slice(b"IHDR");
        apng.extend_from_slice(&[0u8; 13]);
        apng.extend_from_slice(&[0u8; 4]);
        apng.extend_from_slice(&0u32.to_be_bytes());
        apng.extend_from_slice(b"acTL");
        apng.extend_from_slice(&[0u8; 4]);
        assert_eq!(detect_supported_image_mime_type(&apng), None);
        assert_eq!(detect_supported_image_mime_type(b"GIF89a"), Some("image/gif"));
        let mut webp = b"RIFF????".to_vec();
        webp.extend_from_slice(b"WEBP");
        assert_eq!(detect_supported_image_mime_type(&webp), Some("image/webp"));
        // 有效 BMP 头：文件大小 58、像素偏移 54、DIB 头 40、平面数 1、24 位色深。
        let mut bmp = vec![0u8; 54];
        bmp[0] = b'B';
        bmp[1] = b'M';
        bmp[2..6].copy_from_slice(&58u32.to_le_bytes());
        bmp[10..14].copy_from_slice(&54u32.to_le_bytes());
        bmp[14..18].copy_from_slice(&40u32.to_le_bytes());
        bmp[26..28].copy_from_slice(&1u16.to_le_bytes());
        bmp[28..30].copy_from_slice(&24u16.to_le_bytes());
        assert_eq!(detect_supported_image_mime_type(&bmp), Some("image/bmp"));
        assert_eq!(detect_supported_image_mime_type(&[]), None);
        assert_eq!(detect_supported_image_mime_type(b"hello world"), None);
    }

    #[test]
    fn prepare_inline_image_keeps_small_supported_images() {
        let bytes = decode_base64(TINY_PNG_BASE64).unwrap();
        let content = prepare_inline_image(&bytes).unwrap();
        assert_eq!(content.mime_type, "image/png");
        assert_eq!(decode_base64(&content.data).unwrap(), bytes);
    }

    #[test]
    fn prepare_inline_image_scales_oversized_images_within_limit() {
        let big = image::RgbImage::from_fn(2600, 1300, |x, y| {
            image::Rgb([(x % 256) as u8, (y % 256) as u8, ((x + y) % 256) as u8])
        });
        let mut png = Vec::new();
        DynamicImage::ImageRgb8(big)
            .write_to(&mut Cursor::new(&mut png), ImageFormat::Png)
            .unwrap();
        let content = prepare_inline_image(&png).unwrap();
        let decoded = decode_base64(&content.data).unwrap();
        let (image, _) = decode_oriented(&decoded).unwrap();
        assert!(image.width() <= INLINE_IMAGE_MAX_SIDE, "{}", image.width());
        assert!(image.height() <= INLINE_IMAGE_MAX_SIDE, "{}", image.height());
        assert!(
            content.data.len() < INLINE_IMAGE_MAX_BASE64_BYTES,
            "base64 length {}",
            content.data.len()
        );
    }

    #[test]
    fn read_tool_image_keeps_original_bytes_when_supported() {
        let bytes = decode_base64(TINY_PNG_BASE64).unwrap();
        let content = read_tool_image(&bytes, "image/png").unwrap();
        assert_eq!(content.mime_type, "image/png");
        assert_eq!(decode_base64(&content.data).unwrap(), bytes);
        let err = read_tool_image(b"not an image", "image/png").unwrap_err();
        assert!(err.contains("不支持的图片格式"), "{err}");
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
        // 只有图片的提问不带前置空文本块。
        match user_content_with_images("", &[content]) {
            UserContent::Blocks(blocks) => {
                assert_eq!(blocks.len(), 1);
                assert!(matches!(&blocks[0], Content::Image(_)));
            }
            other => panic!("expected image block, got {other:?}"),
        }
    }
}
