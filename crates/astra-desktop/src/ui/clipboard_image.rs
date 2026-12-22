use std::io::Cursor;
use std::sync::Arc;

use gpui::{ClipboardEntry, ClipboardItem, ImageFormat, RenderImage};
use image::codecs::png::{CompressionType, FilterType as PngFilterType, PngEncoder};
use image::imageops::FilterType as ResizeFilter;
use image::{DynamicImage, Limits};

use crate::rtc::bgra_to_render_image;
use crate::runtime::PickedAttachmentFile;

pub const PENDING_PREVIEW_MAX_DIM: u32 = 160;
pub const MAX_CLIPBOARD_IMAGE_DIM: u32 = 16_384;
pub const MAX_CLIPBOARD_DECODED_BYTES: u64 = 256 * 1024 * 1024;
const PNG_SIGNATURE: [u8; 8] = [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];

fn has_gif_signature(bytes: &[u8]) -> bool {
    bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a")
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RawClipboardImage {
    Encoded {
        bytes: Vec<u8>,
        format_hint: Option<image::ImageFormat>,
    },
    WindowsDib(Vec<u8>),
}

#[derive(Clone)]
pub struct PreparedAttachmentPreview {
    pub image: Arc<RenderImage>,
    pub width: u32,
    pub height: u32,
}

#[derive(Clone)]
pub struct PreparedClipboardAttachment {
    pub file: PickedAttachmentFile,
    pub preview: PreparedAttachmentPreview,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChatPasteDecision {
    PasteImage,
    FallbackToText,
    Ignore,
}

/// Decides whether `Ctrl+V` / `Cmd+V` in chat should attach a clipboard image or fall back to text.
pub fn decide_chat_paste_action(
    has_active_channel: bool,
    editing_message: bool,
    show_voice_stage: bool,
    clipboard_has_image: bool,
) -> ChatPasteDecision {
    if show_voice_stage {
        return ChatPasteDecision::Ignore;
    }
    if editing_message || !has_active_channel {
        return ChatPasteDecision::FallbackToText;
    }
    if clipboard_has_image {
        ChatPasteDecision::PasteImage
    } else {
        ChatPasteDecision::FallbackToText
    }
}

#[cfg_attr(target_os = "windows", allow(dead_code))]
pub fn gpui_clipboard_image_to_raw(item: &ClipboardItem) -> Option<RawClipboardImage> {
    item.entries().iter().find_map(|entry| {
        let ClipboardEntry::Image(img) = entry else {
            return None;
        };
        let hint = match img.format {
            ImageFormat::Png => Some(image::ImageFormat::Png),
            ImageFormat::Jpeg => Some(image::ImageFormat::Jpeg),
            ImageFormat::Gif => Some(image::ImageFormat::Gif),
            ImageFormat::Webp => Some(image::ImageFormat::WebP),
            ImageFormat::Bmp => Some(image::ImageFormat::Bmp),
            _ => None,
        };
        Some(RawClipboardImage::Encoded {
            bytes: img.bytes().to_vec(),
            format_hint: hint,
        })
    })
}

/// Wraps a raw Windows `CF_DIB` or `CF_DIBV5` buffer in a 14-byte `BITMAPFILEHEADER` (`"BM"`).
/// Handles color palettes and avoids double-counting bitfields on `BITMAPV4HEADER`/`BITMAPV5HEADER`.
pub fn wrap_windows_dib_as_bmp(dib: &[u8]) -> Result<Vec<u8>, String> {
    if dib.len() < 40 {
        return Err("Данные изображения в буфере повреждены (слишком короткий DIB)".to_string());
    }
    let header_size = u32::from_le_bytes([dib[0], dib[1], dib[2], dib[3]]);
    if header_size < 40 || (header_size as usize) > dib.len() {
        return Err("Некорректный заголовок DIB-изображения из буфера обмена".to_string());
    }

    let bit_count = u16::from_le_bytes([dib[14], dib[15]]);
    let compression = u32::from_le_bytes([dib[16], dib[17], dib[18], dib[19]]);
    let colors_used = u32::from_le_bytes([dib[32], dib[33], dib[34], dib[35]]);

    let extra_bytes: u32 = if bit_count <= 8 {
        if bit_count == 0 {
            return Err("Неподдерживаемая глубина цвета DIB (0 бит)".to_string());
        }
        let palette_entries = if colors_used == 0 {
            1u32 << bit_count
        } else {
            colors_used.min(256)
        };
        palette_entries.saturating_mul(4)
    } else if header_size == 40 && compression == 3 {
        12 // BI_BITFIELDS masks immediately follow a 40-byte BITMAPINFOHEADER
    } else if header_size == 40 && compression == 6 {
        16 // BI_ALPHABITFIELDS masks immediately follow a 40-byte BITMAPINFOHEADER
    } else {
        0 // BITMAPV4/V5 headers (>= 52 bytes) embed bitfield masks inside `header_size`
    };

    let pixel_offset = 14u32
        .checked_add(header_size)
        .and_then(|v| v.checked_add(extra_bytes))
        .ok_or_else(|| "Переполнение смещения пикселей DIB".to_string())?;
    let dib_len_u32 = u32::try_from(dib.len())
        .map_err(|_| "DIB-изображение превышает 4 ГБ и не поддерживается".to_string())?;
    let file_size = 14u32
        .checked_add(dib_len_u32)
        .ok_or_else(|| "Переполнение размера BMP".to_string())?;

    if pixel_offset > file_size {
        return Err("Данные DIB-изображения из буфера обрезаны".to_string());
    }

    let mut bmp = Vec::with_capacity(file_size as usize);
    bmp.extend_from_slice(b"BM");
    bmp.extend_from_slice(&file_size.to_le_bytes());
    bmp.extend_from_slice(&0u32.to_le_bytes());
    bmp.extend_from_slice(&pixel_offset.to_le_bytes());
    bmp.extend_from_slice(dib);
    Ok(bmp)
}

pub fn decode_dynamic_image_bounded(
    bytes: &[u8],
    format_hint: Option<image::ImageFormat>,
) -> Result<DynamicImage, String> {
    if bytes.is_empty() {
        return Err("Буфер обмена не содержит байтов изображения".to_string());
    }
    let guessed = image::ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .map_err(|e| format!("Не удалось определить формат изображения: {e}"))?;
    let mut reader = if guessed.format().is_some() {
        guessed
    } else if let Some(hint) = format_hint {
        image::ImageReader::with_format(Cursor::new(bytes), hint)
    } else {
        return Err("Неподдерживаемый или повреждённый формат изображения".to_string());
    };

    let mut limits = Limits::default();
    limits.max_image_width = Some(MAX_CLIPBOARD_IMAGE_DIM);
    limits.max_image_height = Some(MAX_CLIPBOARD_IMAGE_DIM);
    limits.max_alloc = Some(MAX_CLIPBOARD_DECODED_BYTES);
    reader.limits(limits);

    reader
        .decode()
        .map_err(|e| format!("Не удалось декодировать изображение из буфера: {e}"))
}

pub fn build_attachment_thumbnail_from_dynamic(
    img: &DynamicImage,
) -> Option<PreparedAttachmentPreview> {
    let width = img.width();
    let height = img.height();
    if width == 0 || height == 0 {
        return None;
    }
    let max_dim = width.max(height);
    let thumb = if max_dim > PENDING_PREVIEW_MAX_DIM {
        let scale = f64::from(PENDING_PREVIEW_MAX_DIM) / f64::from(max_dim);
        let tw = (f64::from(width) * scale).round().max(1.0) as u32;
        let th = (f64::from(height) * scale).round().max(1.0) as u32;
        img.resize_exact(tw, th, ResizeFilter::Triangle)
    } else {
        img.clone()
    };

    let mut rgba = thumb.to_rgba8();
    for px in rgba.as_chunks_mut::<4>().0 {
        px.swap(0, 2); // RGBA -> BGRA for GPUI RenderImage
    }
    let tw = rgba.width();
    let th = rgba.height();
    let render_img = bgra_to_render_image(tw, th, rgba.into_raw())?;
    Some(PreparedAttachmentPreview {
        image: render_img,
        width,
        height,
    })
}

pub fn try_build_attachment_thumbnail_from_bytes(
    bytes: &[u8],
    mime_type: &str,
) -> Option<PreparedAttachmentPreview> {
    if !mime_type.starts_with("image/") {
        return None;
    }
    let hint = image::ImageFormat::from_mime_type(mime_type);
    let dynamic = decode_dynamic_image_bounded(bytes, hint).ok()?;
    build_attachment_thumbnail_from_dynamic(&dynamic)
}

pub fn prepare_clipboard_image_attachment(
    raw: RawClipboardImage,
    timestamp_ms: i64,
    max_upload_bytes: usize,
) -> Result<PreparedClipboardAttachment, String> {
    if let RawClipboardImage::Encoded {
        ref bytes,
        format_hint,
    } = raw
        && (has_gif_signature(bytes) || format_hint == Some(image::ImageFormat::Gif))
        && has_gif_signature(bytes)
    {
        if bytes.len() > max_upload_bytes {
            let got_mb = bytes.len() as f64 / (1024.0 * 1024.0);
            let max_mb = max_upload_bytes as f64 / (1024.0 * 1024.0);
            return Err(format!(
                "Изображение из буфера слишком большое ({got_mb:.1} МБ > лимит {max_mb:.0} МБ)"
            ));
        }
        let decoded = decode_dynamic_image_bounded(bytes, Some(image::ImageFormat::Gif))?;
        let preview = build_attachment_thumbnail_from_dynamic(&decoded)
            .ok_or_else(|| "Не удалось построить миниатюру для GIF из буфера обмена".to_string())?;
        let RawClipboardImage::Encoded { bytes, .. } = raw else {
            unreachable!();
        };
        return Ok(PreparedClipboardAttachment {
            file: PickedAttachmentFile {
                file_name: format!("clipboard_{}.gif", timestamp_ms.max(0)),
                mime_type: "image/gif".to_string(),
                bytes,
            },
            preview,
        });
    }

    let (decoded, verified_png_bytes) = match raw {
        RawClipboardImage::WindowsDib(dib) => {
            let bmp = wrap_windows_dib_as_bmp(&dib)?;
            let img = decode_dynamic_image_bounded(&bmp, Some(image::ImageFormat::Bmp))?;
            (img, None)
        }
        RawClipboardImage::Encoded { bytes, format_hint } => {
            let img = decode_dynamic_image_bounded(&bytes, format_hint)?;
            let is_verified_png = bytes.starts_with(&PNG_SIGNATURE);
            let passthrough = if is_verified_png && bytes.len() <= max_upload_bytes {
                Some(bytes)
            } else {
                None
            };
            (img, passthrough)
        }
    };

    let png_bytes = match verified_png_bytes {
        Some(existing) => existing,
        None => {
            let mut out = Vec::new();
            let encoder = PngEncoder::new_with_quality(
                &mut out,
                CompressionType::Fast,
                PngFilterType::Adaptive,
            );
            decoded
                .write_with_encoder(encoder)
                .map_err(|e| format!("Не удалось конвертировать изображение в PNG: {e}"))?;
            out
        }
    };

    if png_bytes.len() > max_upload_bytes {
        let got_mb = png_bytes.len() as f64 / (1024.0 * 1024.0);
        let max_mb = max_upload_bytes as f64 / (1024.0 * 1024.0);
        return Err(format!(
            "Изображение из буфера слишком большое ({got_mb:.1} МБ > лимит {max_mb:.0} МБ)"
        ));
    }

    let preview = build_attachment_thumbnail_from_dynamic(&decoded).ok_or_else(|| {
        "Не удалось построить миниатюру для изображения из буфера обмена".to_string()
    })?;

    Ok(PreparedClipboardAttachment {
        file: PickedAttachmentFile {
            file_name: format!("clipboard_{}.png", timestamp_ms.max(0)),
            mime_type: "image/png".to_string(),
            bytes: png_bytes,
        },
        preview,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{ImageBuffer, Rgba};

    #[test]
    fn decide_chat_paste_action_routes_images_and_falls_back_to_text() {
        assert_eq!(
            decide_chat_paste_action(true, false, false, true),
            ChatPasteDecision::PasteImage
        );
        // No image in clipboard -> keep normal Ctrl+V text paste working
        assert_eq!(
            decide_chat_paste_action(true, false, false, false),
            ChatPasteDecision::FallbackToText
        );
        // When editing an existing message or without active channel -> never attach image
        assert_eq!(
            decide_chat_paste_action(true, true, false, true),
            ChatPasteDecision::FallbackToText
        );
        assert_eq!(
            decide_chat_paste_action(false, false, false, true),
            ChatPasteDecision::FallbackToText
        );
        // Voice stage ignores composer paste shortcuts
        assert_eq!(
            decide_chat_paste_action(true, false, true, true),
            ChatPasteDecision::Ignore
        );
    }

    #[test]
    fn prepare_clipboard_png_succeeds_and_names_with_timestamp() {
        let img = ImageBuffer::from_pixel(4, 3, Rgba([12u8, 34, 56, 255]));
        let mut png = Vec::new();
        DynamicImage::ImageRgba8(img)
            .write_with_encoder(PngEncoder::new(&mut png))
            .expect("encode png");

        let prepared = prepare_clipboard_image_attachment(
            RawClipboardImage::Encoded {
                bytes: png,
                format_hint: Some(image::ImageFormat::Png),
            },
            1_734_800_123_456,
            1024 * 1024,
        )
        .expect("prepare png attachment");

        assert_eq!(prepared.file.file_name, "clipboard_1734800123456.png");
        assert_eq!(prepared.file.mime_type, "image/png");
        assert!(prepared.file.bytes.starts_with(&PNG_SIGNATURE));
        assert_eq!(prepared.preview.width, 4);
        assert_eq!(prepared.preview.height, 3);

        // Animated/raw GIF bytes MUST be preserved as `.gif` (`image/gif`) without PNG re-encoding.
        let mut gif_bytes = Vec::new();
        {
            let frame = image::Frame::new(ImageBuffer::from_pixel(2, 2, Rgba([200, 50, 100, 255])));
            let mut enc = image::codecs::gif::GifEncoder::new(&mut gif_bytes);
            enc.encode_frame(frame).expect("encode gif");
        }
        let prepared_gif = prepare_clipboard_image_attachment(
            RawClipboardImage::Encoded {
                bytes: gif_bytes.clone(),
                format_hint: Some(image::ImageFormat::Gif),
            },
            1_734_800_999_000,
            1024 * 1024,
        )
        .expect("prepare gif attachment");
        assert_eq!(prepared_gif.file.file_name, "clipboard_1734800999000.gif");
        assert_eq!(prepared_gif.file.mime_type, "image/gif");
        assert_eq!(prepared_gif.file.bytes, gif_bytes);
    }

    #[test]
    fn prepare_clipboard_dib_v1_and_dib_v5_bitfields_convert_to_valid_png() {
        // 1. 2x2 24-bit BI_RGB CF_DIB (top-down height = -2, BGR rows padded to 4-byte boundary)
        let mut dib_v1 = vec![0u8; 40];
        dib_v1[0..4].copy_from_slice(&40u32.to_le_bytes()); // biSize
        dib_v1[4..8].copy_from_slice(&2i32.to_le_bytes()); // biWidth
        dib_v1[8..12].copy_from_slice(&(-2i32).to_le_bytes()); // biHeight (top-down)
        dib_v1[12..14].copy_from_slice(&1u16.to_le_bytes()); // biPlanes
        dib_v1[14..16].copy_from_slice(&24u16.to_le_bytes()); // biBitCount
        // Row 0 (red, green) + 2 bytes padding; Row 1 (blue, white) + 2 bytes padding
        dib_v1.extend_from_slice(&[0, 0, 255, 0, 255, 0, 0, 0]);
        dib_v1.extend_from_slice(&[255, 0, 0, 255, 255, 255, 0, 0]);

        let out_v1 = prepare_clipboard_image_attachment(
            RawClipboardImage::WindowsDib(dib_v1),
            100,
            1024 * 1024,
        )
        .expect("convert CF_DIB to PNG");
        assert_eq!(out_v1.file.file_name, "clipboard_100.png");
        assert!(out_v1.file.bytes.starts_with(&PNG_SIGNATURE));
        let decoded_v1 = decode_dynamic_image_bounded(&out_v1.file.bytes, None)
            .unwrap()
            .to_rgba8();
        assert_eq!(decoded_v1.dimensions(), (2, 2));
        assert_eq!(decoded_v1.get_pixel(0, 0).0, [255, 0, 0, 255]);
        assert_eq!(decoded_v1.get_pixel(1, 0).0, [0, 255, 0, 255]);
        assert_eq!(decoded_v1.get_pixel(0, 1).0, [0, 0, 255, 255]);
        assert_eq!(decoded_v1.get_pixel(1, 1).0, [255, 255, 255, 255]);

        // 2. 2x2 32-bit BI_BITFIELDS CF_DIBV5 (124-byte header embeds RGBA bitmasks inside header)
        let mut dib_v5 = vec![0u8; 124];
        dib_v5[0..4].copy_from_slice(&124u32.to_le_bytes()); // bV5Size
        dib_v5[4..8].copy_from_slice(&2i32.to_le_bytes()); // bV5Width
        dib_v5[8..12].copy_from_slice(&(-2i32).to_le_bytes()); // bV5Height (top-down)
        dib_v5[12..14].copy_from_slice(&1u16.to_le_bytes()); // bV5Planes
        dib_v5[14..16].copy_from_slice(&32u16.to_le_bytes()); // bV5BitCount
        dib_v5[16..20].copy_from_slice(&3u32.to_le_bytes()); // BI_BITFIELDS
        dib_v5[40..44].copy_from_slice(&0x00FF_0000u32.to_le_bytes()); // Red mask
        dib_v5[44..48].copy_from_slice(&0x0000_FF00u32.to_le_bytes()); // Green mask
        dib_v5[48..52].copy_from_slice(&0x0000_00FFu32.to_le_bytes()); // Blue mask
        dib_v5[52..56].copy_from_slice(&0xFF00_0000u32.to_le_bytes()); // Alpha mask
        dib_v5[56..60].copy_from_slice(b"sRGB");
        // 4 pixels BGRA little-endian
        dib_v5.extend_from_slice(&[0, 0, 255, 255]); // red
        dib_v5.extend_from_slice(&[0, 255, 0, 255]); // green
        dib_v5.extend_from_slice(&[255, 0, 0, 255]); // blue
        dib_v5.extend_from_slice(&[10, 20, 30, 128]); // translucent

        let out_v5 = prepare_clipboard_image_attachment(
            RawClipboardImage::WindowsDib(dib_v5),
            200,
            1024 * 1024,
        )
        .expect("convert CF_DIBV5 to PNG");
        let decoded_v5 = decode_dynamic_image_bounded(&out_v5.file.bytes, None)
            .unwrap()
            .to_rgba8();
        assert_eq!(decoded_v5.dimensions(), (2, 2));
        assert_eq!(decoded_v5.get_pixel(0, 0).0, [255, 0, 0, 255]);
        assert_eq!(decoded_v5.get_pixel(1, 0).0, [0, 255, 0, 255]);
        assert_eq!(decoded_v5.get_pixel(0, 1).0, [0, 0, 255, 255]);
    }

    #[test]
    fn prepare_clipboard_image_rejects_corrupt_data_and_oversized_payload_without_panic() {
        let corrupt = prepare_clipboard_image_attachment(
            RawClipboardImage::Encoded {
                bytes: vec![1, 2, 3, 4, 5],
                format_hint: Some(image::ImageFormat::Png),
            },
            1,
            1024,
        );
        assert!(corrupt.is_err());

        let short_dib =
            prepare_clipboard_image_attachment(RawClipboardImage::WindowsDib(vec![0; 12]), 1, 1024);
        assert!(short_dib.is_err());

        let img = ImageBuffer::from_pixel(16, 16, Rgba([200u8, 100, 50, 255]));
        let mut png = Vec::new();
        DynamicImage::ImageRgba8(img)
            .write_with_encoder(PngEncoder::new(&mut png))
            .unwrap();
        let oversized = prepare_clipboard_image_attachment(
            RawClipboardImage::Encoded {
                bytes: png,
                format_hint: Some(image::ImageFormat::Png),
            },
            1,
            10,
        );
        assert!(oversized.is_err());
        assert!(oversized.err().unwrap().contains("слишком большое"));
    }
}
