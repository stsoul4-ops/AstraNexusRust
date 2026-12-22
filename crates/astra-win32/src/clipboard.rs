//! Native Win32 clipboard image reader supporting `PNG`, `image/png`, `CF_DIBV5`, `CF_DIB`,
//! `JFIF`, `image/jpeg`, and `GIF` formats with bounded allocation and retry on clipboard lock.

use std::sync::OnceLock;
use std::time::Duration;

use windows::Win32::Foundation::HGLOBAL;
use windows::Win32::System::DataExchange::{
    CloseClipboard, GetClipboardData, IsClipboardFormatAvailable, OpenClipboard,
    RegisterClipboardFormatW,
};
use windows::Win32::System::Memory::{GlobalLock, GlobalSize, GlobalUnlock};
use windows::Win32::System::Ole::{CF_DIB, CF_DIBV5};
use windows::core::{PCWSTR, w};

/// Upper bound on raw clipboard payload size before copying out of `HGLOBAL` (128 MiB).
pub const MAX_CLIPBOARD_RAW_BYTES: usize = 128 * 1024 * 1024;
const CLIPBOARD_OPEN_ATTEMPTS: usize = 3;
const CLIPBOARD_OPEN_RETRY_DELAY: Duration = Duration::from_millis(10);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClipboardEncodedFormat {
    Png,
    Jpeg,
    Gif,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WindowsClipboardImage {
    Encoded {
        bytes: Vec<u8>,
        format: ClipboardEncodedFormat,
    },
    Dib(Vec<u8>),
}

fn register_format_once(slot: &'static OnceLock<u32>, name: PCWSTR) -> u32 {
    *slot.get_or_init(|| unsafe { RegisterClipboardFormatW(name) })
}

fn fmt_png() -> u32 {
    static FMT: OnceLock<u32> = OnceLock::new();
    register_format_once(&FMT, w!("PNG"))
}

fn fmt_image_png() -> u32 {
    static FMT: OnceLock<u32> = OnceLock::new();
    register_format_once(&FMT, w!("image/png"))
}

fn fmt_jfif() -> u32 {
    static FMT: OnceLock<u32> = OnceLock::new();
    register_format_once(&FMT, w!("JFIF"))
}

fn fmt_image_jpeg() -> u32 {
    static FMT: OnceLock<u32> = OnceLock::new();
    register_format_once(&FMT, w!("image/jpeg"))
}

fn fmt_gif() -> u32 {
    static FMT: OnceLock<u32> = OnceLock::new();
    register_format_once(&FMT, w!("GIF"))
}

fn fmt_image_gif() -> u32 {
    static FMT: OnceLock<u32> = OnceLock::new();
    register_format_once(&FMT, w!("image/gif"))
}

fn format_priority_list() -> [(u32, Option<ClipboardEncodedFormat>); 8] {
    [
        (fmt_gif(), Some(ClipboardEncodedFormat::Gif)),
        (fmt_image_gif(), Some(ClipboardEncodedFormat::Gif)),
        (fmt_png(), Some(ClipboardEncodedFormat::Png)),
        (fmt_image_png(), Some(ClipboardEncodedFormat::Png)),
        (CF_DIBV5.0 as u32, None),
        (CF_DIB.0 as u32, None),
        (fmt_jfif(), Some(ClipboardEncodedFormat::Jpeg)),
        (fmt_image_jpeg(), Some(ClipboardEncodedFormat::Jpeg)),
    ]
}

/// Non-locking probe returning `true` when Windows clipboard currently advertises any supported
/// image format (`PNG`, `image/png`, `CF_DIBV5`, `CF_DIB`, `JFIF`, `image/jpeg`, `GIF`).
pub fn has_clipboard_image() -> bool {
    format_priority_list()
        .into_iter()
        .any(|(fmt, _)| fmt != 0 && unsafe { IsClipboardFormatAvailable(fmt) }.is_ok())
}

struct ClipboardGuard;

impl ClipboardGuard {
    fn open_with_retry() -> Result<Self, String> {
        let mut last_err = None;
        for attempt in 0..CLIPBOARD_OPEN_ATTEMPTS {
            match unsafe { OpenClipboard(None) } {
                Ok(()) => return Ok(Self),
                Err(err) => {
                    last_err = Some(err.to_string());
                    if attempt + 1 < CLIPBOARD_OPEN_ATTEMPTS {
                        std::thread::sleep(CLIPBOARD_OPEN_RETRY_DELAY);
                    }
                }
            }
        }
        Err(format!(
            "Буфер обмена сейчас занят другим приложением{}",
            last_err.map(|e| format!(": {e}")).unwrap_or_default()
        ))
    }
}

impl Drop for ClipboardGuard {
    fn drop(&mut self) {
        let _ = unsafe { CloseClipboard() };
    }
}

struct GlobalLockGuard {
    global: HGLOBAL,
    ptr: *const u8,
    size: usize,
}

impl GlobalLockGuard {
    fn lock(global: HGLOBAL) -> Result<Self, String> {
        let size = unsafe { GlobalSize(global) };
        if size == 0 {
            return Err("Буфер обмена содержит пустой блок изображения".to_string());
        }
        if size > MAX_CLIPBOARD_RAW_BYTES {
            return Err(format!(
                "Изображение в буфере обмена слишком большое ({} МБ > {} МБ)",
                size / (1024 * 1024),
                MAX_CLIPBOARD_RAW_BYTES / (1024 * 1024)
            ));
        }
        let ptr = unsafe { GlobalLock(global) };
        if ptr.is_null() {
            return Err("Не удалось заблокировать память буфера обмена".to_string());
        }
        Ok(Self {
            global,
            ptr: ptr as *const u8,
            size,
        })
    }

    fn as_slice(&self) -> &[u8] {
        unsafe { std::slice::from_raw_parts(self.ptr, self.size) }
    }
}

impl Drop for GlobalLockGuard {
    fn drop(&mut self) {
        let _ = unsafe { GlobalUnlock(self.global) };
    }
}

/// Reads an image from the native Windows clipboard in priority order:
/// `PNG` -> `image/png` -> `CF_DIBV5` -> `CF_DIB` -> `JFIF` -> `image/jpeg` -> `GIF`.
///
/// Returns `Ok(None)` when no image format is currently available in the clipboard.
pub fn read_clipboard_image() -> Result<Option<WindowsClipboardImage>, String> {
    if !has_clipboard_image() {
        return Ok(None);
    }

    let _clip = ClipboardGuard::open_with_retry()?;
    let mut last_format_err: Option<String> = None;

    for (fmt, encoded_kind) in format_priority_list() {
        if fmt == 0 || unsafe { IsClipboardFormatAvailable(fmt) }.is_err() {
            continue;
        }
        let handle = match unsafe { GetClipboardData(fmt) } {
            Ok(h) if !h.0.is_null() => h,
            Ok(_) | Err(_) => continue,
        };
        let guard = match GlobalLockGuard::lock(HGLOBAL(handle.0)) {
            Ok(g) => g,
            Err(err) => {
                if err.contains("слишком большое") {
                    return Err(err);
                }
                last_format_err = Some(err);
                continue;
            }
        };
        let bytes = guard.as_slice().to_vec();
        if bytes.is_empty() {
            last_format_err = Some("Буфер обмена содержит пустые данные изображения".to_string());
            continue;
        }
        return Ok(Some(match encoded_kind {
            Some(format) => WindowsClipboardImage::Encoded { bytes, format },
            None => WindowsClipboardImage::Dib(bytes),
        }));
    }

    match last_format_err {
        Some(err) if has_clipboard_image() => Err(err),
        _ => Ok(None),
    }
}
