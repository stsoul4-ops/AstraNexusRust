#![cfg_attr(target_os = "windows", allow(unsafe_code))]

//! Native Windows (Win32 / WinRT) integration crate for Astra Nexus Desktop:
//! - DPAPI (`CryptProtectData`/`CryptUnprotectData`) + Mark-of-the-Web (`:Zone.Identifier`)
//! - System Tray (`tray-icon` + quick mute/deafen/show/quit menu + hide-on-close)
//! - Native Windows 10/11 Toast notifications (`ToastNotificationManager` + `incomingCall` scenario)
//! - Global `WH_KEYBOARD_LL` hook (Push-to-Talk over fullscreen DirectX/Vulkan games + Mute/Deafen)
//! - Windows Graphics Capture (WGC) window & monitor capture (`BGRA` frames for LiveKit)
//! - WASAPI Process Loopback (`AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK`) capturing ONLY a
//!   specific game process tree so friends in voice never hear themselves!
//!
//! All Win32/WinRT implementations are gated strictly behind `#[cfg(target_os = "windows")]`,
//! while shared descriptor/event types compile on every platform.

#[cfg(target_os = "windows")]
pub mod clipboard;
#[cfg(target_os = "windows")]
pub mod dpapi;
pub mod external_url;
#[cfg(target_os = "windows")]
pub mod hotkeys;
#[cfg(target_os = "windows")]
pub mod media_decode;
pub mod network;
#[cfg(target_os = "windows")]
pub mod registry;
#[cfg(target_os = "windows")]
pub mod single_instance;
#[cfg(target_os = "windows")]
pub mod toast;
#[cfg(target_os = "windows")]
pub mod tray;
#[cfg(target_os = "windows")]
pub mod video_note_capture;
#[cfg(target_os = "windows")]
pub mod wasapi_loopback;
#[cfg(target_os = "windows")]
pub mod wgc;

pub use external_url::{open_external_url, validate_external_telegram_url};

#[cfg(target_os = "windows")]
pub use video_note_capture::{
    CameraStreamSession, VideoNoteCaptureSession, list_camera_devices_mf,
};
#[cfg(target_os = "windows")]
pub use wasapi_loopback::{ProcessLoopbackMode, WasapiProcessLoopbackCapture, current_process_id};

#[cfg(not(target_os = "windows"))]
pub fn current_process_id() -> u32 {
    std::process::id()
}

pub const SINGLE_INSTANCE_MUTEX_NAME: &str = "Local\\AstraNexusRust_SingleInstance";

pub fn window_title_matches_existing_instance(window_title: &str, expected_title: &str) -> bool {
    let title = window_title.trim();
    let expected = expected_title.trim();
    if title.is_empty() || expected.is_empty() {
        return false;
    }
    if title.eq_ignore_ascii_case(expected) {
        return true;
    }
    if title.len() > expected.len()
        && title.is_char_boundary(expected.len())
        && title[..expected.len()].eq_ignore_ascii_case(expected)
    {
        return matches!(
            title[expected.len()..].chars().next(),
            Some(' ' | '-' | '—' | '–' | '(' | '•')
        );
    }
    false
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayCommand {
    ShowOrRestoreWindow,
    ToggleMute,
    ToggleDeafen,
    Quit,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GlobalHotkeyEvent {
    PushToTalk(bool),
    ToggleMute,
    ToggleDeafen,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HotkeyBindings {
    /// Win32 Virtual-Key code for Push-to-Talk (e.g., `0x56` = `'V'`, `0x14` = CapsLock, `0xC0` = `` ` ``).
    pub ptt_vk: Option<u32>,
    /// Optional Win32 Virtual-Key code for global Mute toggle (e.g., `0x78` = F9).
    pub mute_vk: Option<u32>,
    /// Optional Win32 Virtual-Key code for global Deafen toggle (e.g., `0x79` = F10).
    pub deafen_vk: Option<u32>,
}

impl Default for HotkeyBindings {
    fn default() -> Self {
        Self {
            ptt_vk: Some(0x56),    // 'V'
            mute_vk: Some(0x78),   // F9
            deafen_vk: Some(0x79), // F10
        }
    }
}

/// Parses human-readable key labels (`"V"`, `"CapsLock"`, `"F9"`, `"Alt"`, `"Mouse4"`, etc.)
/// into Win32 Virtual-Key codes.
pub fn parse_virtual_key_label(label: &str) -> Option<u32> {
    let clean = label.trim().to_ascii_uppercase();
    if clean.is_empty() {
        return None;
    }
    match clean.as_str() {
        "CAPSLOCK" | "CAPS" => Some(0x14),
        "SPACE" => Some(0x20),
        "TAB" => Some(0x09),
        "TILDE" | "`" => Some(0xC0),
        "LCTRL" | "CTRL" => Some(0xA2),
        "RCTRL" => Some(0xA3),
        "LALT" | "ALT" => Some(0xA4),
        "RALT" => Some(0xA5),
        "LSHIFT" | "SHIFT" => Some(0xA0),
        "RSHIFT" => Some(0xA1),
        "F1" => Some(0x70),
        "F2" => Some(0x71),
        "F3" => Some(0x72),
        "F4" => Some(0x73),
        "F5" => Some(0x74),
        "F6" => Some(0x75),
        "F7" => Some(0x76),
        "F8" => Some(0x77),
        "F9" => Some(0x78),
        "F10" => Some(0x79),
        "F11" => Some(0x7A),
        "F12" => Some(0x7B),
        s if s.len() == 1 => {
            let b = s.as_bytes()[0];
            if b.is_ascii_uppercase() || b.is_ascii_digit() {
                Some(u32::from(b))
            } else {
                None
            }
        }
        _ => None,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CaptureSourceInfo {
    pub id: String,
    pub title: String,
    pub is_monitor: bool,
    pub is_primary: bool,
    pub is_minimized: bool,
    /// Target Win32 Process ID (for pairing WGC window capture with WASAPI Process Loopback!).
    pub process_id: u32,
    pub hwnd_raw: isize,
}

#[derive(Debug, Clone, Default)]
pub struct CapturedSourcePreviewBgra {
    pub thumbnail: Option<CapturedVideoFrame>,
    pub icon: Option<CapturedVideoFrame>,
}

#[derive(Debug, Clone, Copy)]
pub struct WindowFilterCandidate<'a> {
    pub title: &'a str,
    pub class_name: &'a str,
    pub is_visible: bool,
    pub is_cloaked: bool,
    pub is_minimized: bool,
    pub is_child: bool,
    pub is_tool_window: bool,
    pub is_app_window: bool,
    pub is_no_activate: bool,
    pub has_owner: bool,
    pub width: i32,
    pub height: i32,
    pub process_id: u32,
}

/// Formats a clean human-readable monitor title (`"Экран 1 · Основной"`, `"Экран 2"`).
pub fn format_monitor_display_title(index_one_based: usize, is_primary: bool) -> String {
    let idx = index_one_based.max(1);
    if is_primary {
        format!("Экран {idx} · Основной")
    } else {
        format!("Экран {idx}")
    }
}

/// Cleans a raw Win32 window title for UI presentation:
/// - strips control chars and outer whitespace;
/// - strips trailing `(PID ...)` annotations;
/// - if the title is a bare executable path or ends in `.exe`, removes path prefixes and `.exe`.
pub fn clean_window_display_title(raw_title: &str) -> String {
    let cleaned_ctrl: String = raw_title
        .chars()
        .filter(|c| !c.is_control())
        .collect::<String>();
    let mut s = cleaned_ctrl.trim();
    if s.is_empty() {
        return String::new();
    }

    // Strip trailing `(PID 1234)` if present.
    if s.ends_with(')')
        && let Some(open_idx) = s.rfind(" (PID ")
        && s[open_idx + 6..s.len() - 1]
            .bytes()
            .all(|b| b.is_ascii_digit())
    {
        s = s[..open_idx].trim_end();
    }

    // If the whole title looks like a filesystem path to an `.exe`, keep only the stem.
    if s.len() > 4 && s[s.len() - 4..].eq_ignore_ascii_case(".exe") {
        let base = if (s.contains('\\') || s.contains('/')) && !s.contains(" - ") {
            s.rsplit(['\\', '/']).next().unwrap_or(s)
        } else {
            s
        };
        if base.len() > 4 && base[base.len() - 4..].eq_ignore_ascii_case(".exe") {
            let stem = base[..base.len() - 4].trim();
            if !stem.is_empty() {
                return stem.to_string();
            }
        }
    }

    s.to_string()
}

/// Filters out Windows shell surfaces, DWM-cloaked background UWP frames, NVIDIA/GameBar overlays,
/// input/IME helpers, unactivated toolwindows, and tiny hidden helper windows.
pub fn should_include_capturable_window(c: &WindowFilterCandidate<'_>) -> bool {
    if !c.is_visible || c.is_cloaked || c.is_child || c.process_id == 0 {
        return false;
    }

    let clean_title = clean_window_display_title(c.title);
    if clean_title.is_empty() {
        return false;
    }

    let class_lower = c.class_name.trim().to_ascii_lowercase();
    if matches!(
        class_lower.as_str(),
        "progman"
            | "workerw"
            | "shell_traywnd"
            | "shell_secondarytraywnd"
            | "windows.ui.core.corewindow"
            | "applicationframeinputinkwindow"
            | "ime"
            | "msctfime ui"
            | "cef-osc-widget"
            | "narratorhelperwindow"
            | "xamlexplorerhostislandwindow"
            | "toplevelwindowforoverflowxamlisland"
            | "foregroundstaging"
            | "tooltips_class32"
    ) {
        return false;
    }

    let title_lower = clean_title.to_ascii_lowercase();
    if matches!(
        title_lower.as_str(),
        "program manager"
            | "nvidia geforce overlay"
            | "nvidia geforce overlay dt"
            | "nvidia share"
            | "microsoft text input application"
            | "windows input experience"
            | "windows shell experience host"
            | "default ime"
            | "msctfime ui"
            | "desktopwindowxamlsource"
    ) || title_lower.starts_with("nvidia geforce overlay")
    {
        return false;
    }

    // Standard Windows Alt-Tab visibility rule: exclude toolwindows, owned helper popups, and
    // non-activating HUD overlays unless they explicitly opt into `WS_EX_APPWINDOW`.
    if !c.is_app_window && (c.is_tool_window || c.is_no_activate || c.has_owner) {
        return false;
    }

    if !c.is_minimized && (c.width < 80 || c.height < 60) {
        return false;
    }

    true
}

/// Computes an aspect-ratio-preserving destination rectangle `(x, y, width, height)` centered
/// inside a target canvas `(canvas_w, canvas_h)`.
pub fn fit_aspect_rect(
    src_w: u32,
    src_h: u32,
    canvas_w: u32,
    canvas_h: u32,
) -> Option<(i32, i32, i32, i32)> {
    if src_w == 0 || src_h == 0 || canvas_w == 0 || canvas_h == 0 {
        return None;
    }
    let scale =
        (f64::from(canvas_w) / f64::from(src_w)).min(f64::from(canvas_h) / f64::from(src_h));
    let fit_w = ((f64::from(src_w) * scale).round() as u32).clamp(1, canvas_w);
    let fit_h = ((f64::from(src_h) * scale).round() as u32).clamp(1, canvas_h);
    let x = ((canvas_w - fit_w) / 2) as i32;
    let y = ((canvas_h - fit_h) / 2) as i32;
    Some((x, y, fit_w as i32, fit_h as i32))
}

#[derive(Debug, Clone)]
pub struct CapturedVideoFrame {
    pub width: u32,
    pub height: u32,
    pub bgra: Vec<u8>,
}

#[derive(Debug, Clone)]
pub struct CapturedAudioFrame {
    pub sample_rate: u32,
    pub channels: u16,
    pub pcm_i16: Vec<i16>,
}

#[derive(Debug, Clone)]
pub struct DecodedAudioPcm {
    pub sample_rate: u32,
    pub channels: u16,
    /// Interleaved normalized PCM samples in `[-1.0, 1.0]`.
    pub samples_f32: Vec<f32>,
    pub duration_sec: f32,
}

#[derive(Debug, Clone)]
pub struct DecodedVideoFrameBgra {
    pub timestamp_ms: u32,
    pub width: u32,
    pub height: u32,
    pub bgra: Vec<u8>,
}

#[derive(Debug, Clone)]
pub struct DecodedVideoNote {
    pub width: u32,
    pub height: u32,
    pub duration_sec: f32,
    pub frames: Vec<DecodedVideoFrameBgra>,
    pub audio: Option<DecodedAudioPcm>,
}

pub const VIDEO_NOTE_ENCODE_DIM: u32 = 384;
pub const VIDEO_NOTE_PREVIEW_DIM: u32 = 248;
pub const VIDEO_NOTE_FPS: u32 = 24;
pub const VIDEO_NOTE_BITRATE_BPS: u32 = 700_000;
pub const VIDEO_NOTE_AUDIO_RATE: u32 = 48_000;
pub const VIDEO_NOTE_MAX_DURATION_SECS: u32 = 60;
pub const HNS_PER_SEC: i64 = 10_000_000;

pub const CAMERA_STREAM_MAX_WIDTH: u32 = 1280;
pub const CAMERA_STREAM_MAX_HEIGHT: u32 = 720;
pub const CAMERA_STREAM_FPS: u32 = 30;
pub const CAMERA_STREAM_MIN_FPS: u32 = 5;
pub const CAMERA_STREAM_MAX_FPS: u32 = 120;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct CameraStreamNegotiatedMode {
    pub width: u32,
    pub height: u32,
    pub requested_fps: u32,
    pub actual_fps: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CameraNativeFormatCandidate {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub subtype_bonus: i32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CameraStreamConfig {
    pub selected_camera_id: Option<String>,
    pub max_width: u32,
    pub max_height: u32,
    pub fps: u32,
    pub strict_device_match: bool,
}

impl Default for CameraStreamConfig {
    fn default() -> Self {
        Self {
            selected_camera_id: None,
            max_width: CAMERA_STREAM_MAX_WIDTH,
            max_height: CAMERA_STREAM_MAX_HEIGHT,
            fps: CAMERA_STREAM_FPS,
            strict_device_match: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CameraDeviceInfo {
    pub id: String,
    pub name: String,
}

#[derive(Debug, Clone)]
pub struct VideoNoteCaptureConfig {
    pub selected_camera_id: Option<String>,
    pub selected_input_id: Option<String>,
    pub encode_dim: u32,
    pub preview_dim: u32,
    pub fps: u32,
    pub video_bitrate_bps: u32,
    pub max_duration_secs: u32,
}

impl Default for VideoNoteCaptureConfig {
    fn default() -> Self {
        Self {
            selected_camera_id: None,
            selected_input_id: None,
            encode_dim: VIDEO_NOTE_ENCODE_DIM,
            preview_dim: VIDEO_NOTE_PREVIEW_DIM,
            fps: VIDEO_NOTE_FPS,
            video_bitrate_bps: VIDEO_NOTE_BITRATE_BPS,
            max_duration_secs: VIDEO_NOTE_MAX_DURATION_SECS,
        }
    }
}

#[derive(Debug, Clone)]
pub struct EncodedVideoNoteMp4 {
    pub mp4_bytes: Vec<u8>,
    pub duration_secs: u32,
    pub frame_count: u32,
}

fn resolve_rgb32_effective_stride(
    src_len: usize,
    src_w: u32,
    src_h: u32,
    stride: i32,
) -> Option<usize> {
    if src_w == 0 || src_h == 0 || stride == 0 {
        return None;
    }
    let min_row_bytes = (src_w as usize).checked_mul(4)?;
    let abs_stride = stride.unsigned_abs() as usize;
    if abs_stride < min_row_bytes {
        return None;
    }
    let padded_needed = abs_stride.checked_mul(src_h as usize)?;
    if src_len >= padded_needed {
        return Some(abs_stride);
    }
    let tight_needed = min_row_bytes.checked_mul(src_h as usize)?;
    if src_len >= tight_needed {
        Some(min_row_bytes)
    } else {
        None
    }
}

/// Computes largest aspect-preserving even `(dst_w, dst_h)` within `(max_w, max_h)`
/// without upscaling `src_w × src_h`.
pub fn compute_camera_stream_dimensions(
    src_w: u32,
    src_h: u32,
    max_w: u32,
    max_h: u32,
) -> Option<(u32, u32)> {
    if src_w < 2 || src_h < 2 || max_w < 2 || max_h < 2 {
        return None;
    }
    let scale = (f64::from(max_w) / f64::from(src_w))
        .min(f64::from(max_h) / f64::from(src_h))
        .min(1.0);
    let mut dst_w = (((f64::from(src_w) * scale).round() as u32) & !1)
        .max(2)
        .min(src_w & !1)
        .min(max_w & !1);
    let mut dst_h = (((f64::from(src_h) * scale).round() as u32) & !1)
        .max(2)
        .min(src_h & !1)
        .min(max_h & !1);
    if dst_w < 2 || dst_h < 2 {
        dst_w = dst_w.max(2);
        dst_h = dst_h.max(2);
    }
    Some((dst_w, dst_h))
}

/// Rounds a fractional MediaFoundation frame rate (`num / den`, e.g. `59940 / 1000`)
/// to the nearest integer Hz value (`60`), returning `0` if unknown (`num == 0`).
pub fn round_fps_ratio(num: u32, den: u32) -> u32 {
    if num == 0 {
        return 0;
    }
    let den = u64::from(den.max(1));
    ((u64::from(num) + den / 2) / den) as u32
}

/// Computes camera capture loop pacing interval from target FPS.
/// Uses 85% of the nominal frame period so USB / MediaFoundation jitter at 60/120 Hz does not drop alternating frames.
pub fn camera_capture_pacing_interval(fps: u32) -> std::time::Duration {
    let clamped = u64::from(fps.clamp(1, 240));
    let nominal_ns = 1_000_000_000u64 / clamped;
    let paced_ns = ((u128::from(nominal_ns) * 85) / 100) as u64;
    std::time::Duration::from_nanos(paced_ns.max(1_000_000))
}

/// Scores a native MediaFoundation webcam format for live video streaming at `(max_w, max_h, target_fps)`.
/// Strongly prefers usable resolution (`>= 640x360`), picks the nearest supported FPS up to `target_fps`,
/// and never lets tiny thumbnail streams (`e.g. 320x240@120`) outscore HD formats.
pub fn score_camera_stream_format(
    cand: CameraNativeFormatCandidate,
    max_w: u32,
    max_h: u32,
    target_fps: u32,
) -> Option<i32> {
    if cand.width == 0 || cand.height == 0 || cand.width > 3840 || cand.height > 2160 {
        return None;
    }
    let is_usable = cand.width >= 640 && cand.height >= 360;
    let tier = if is_usable && cand.width <= max_w && cand.height <= max_h {
        10_000
    } else if is_usable {
        let overshoot =
            (cand.width.saturating_sub(max_w) + cand.height.saturating_sub(max_h)) as i32;
        9_200 - (overshoot / 8).min(800)
    } else {
        1_000
    };

    let target = target_fps.max(1) as i32;
    let f = cand.fps as i32;
    let fps_score = if f == 0 {
        0
    } else if f <= target {
        (f * 3_000) / target
    } else {
        2_900 - ((f - target) * 4).min(600)
    };

    let target_area = u64::from(max_w.max(1)) * u64::from(max_h.max(1));
    let area = u64::from(cand.width) * u64::from(cand.height);
    let area_score = ((area * 600) / target_area).min(600) as i32;

    Some(tier + fps_score + area_score + cand.subtype_bonus)
}

/// Returns candidate indices sorted descending by `score_camera_stream_format`.
pub fn rank_camera_stream_formats(
    candidates: &[CameraNativeFormatCandidate],
    max_w: u32,
    max_h: u32,
    target_fps: u32,
) -> Vec<usize> {
    let mut scored: Vec<(i32, usize)> = candidates
        .iter()
        .enumerate()
        .filter_map(|(idx, &cand)| {
            score_camera_stream_format(cand, max_w, max_h, target_fps).map(|s| (s, idx))
        })
        .collect();
    scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    scored.into_iter().map(|(_, idx)| idx).collect()
}

/// Normalizes an incoming `RGB32` (`BGRA` / `BGRX`) video frame into tightly-packed top-down `BGRA`
/// at `dst_w × dst_h` with opaque alpha (`0xFF`). Supports positive and negative `stride`
/// (bottom-up DIB) and optional horizontal mirroring (`mirror_x`).
pub fn normalize_rgb32_to_bgra(
    src: &[u8],
    src_w: u32,
    src_h: u32,
    stride: i32,
    dst_w: u32,
    dst_h: u32,
    mirror_x: bool,
) -> Option<Vec<u8>> {
    if dst_w == 0 || dst_h == 0 {
        return None;
    }
    let effective_stride = resolve_rgb32_effective_stride(src.len(), src_w, src_h, stride)?;
    let dst_w_usize = dst_w as usize;
    let dst_h_usize = dst_h as usize;
    let dst_row_bytes = dst_w_usize.checked_mul(4)?;
    let total_bytes = dst_row_bytes.checked_mul(dst_h_usize)?;
    let mut dst = vec![0u8; total_bytes];

    if src_w == dst_w && src_h == dst_h && !mirror_x {
        for dy in 0..dst_h {
            let mem_row = if stride < 0 {
                (src_h - 1 - dy) as usize
            } else {
                dy as usize
            };
            let src_row_off = mem_row * effective_stride;
            let dst_row_off = (dy as usize) * dst_row_bytes;
            let src_row = &src[src_row_off..src_row_off + dst_row_bytes];
            let dst_row = &mut dst[dst_row_off..dst_row_off + dst_row_bytes];
            dst_row.copy_from_slice(src_row);
            for px in dst_row.as_chunks_mut::<4>().0 {
                px[3] = 0xFF;
            }
        }
        return Some(dst);
    }

    for dy in 0..dst_h {
        let sy = ((u64::from(dy) * u64::from(src_h)) / u64::from(dst_h)) as u32;
        let mem_row = if stride < 0 {
            (src_h - 1 - sy) as usize
        } else {
            sy as usize
        };
        let src_row_off = mem_row * effective_stride;
        let dst_row_off = (dy as usize) * dst_row_bytes;
        for dx in 0..dst_w {
            let sample_dx = if mirror_x { dst_w - 1 - dx } else { dx };
            let sx = ((u64::from(sample_dx) * u64::from(src_w)) / u64::from(dst_w)) as u32;
            let s_off = src_row_off + (sx as usize) * 4;
            let d_off = dst_row_off + (dx as usize) * 4;
            dst[d_off] = src[s_off];
            dst[d_off + 1] = src[s_off + 1];
            dst[d_off + 2] = src[s_off + 2];
            dst[d_off + 3] = 0xFF;
        }
    }
    Some(dst)
}

/// Center-crops an incoming `RGB32` (`BGRA` / `BGRX`) video frame to a centered square and resizes
/// it to `out_dim × out_dim` top-down `BGRA` with opaque alpha (`0xFF`).
/// Handles both positive and negative `stride` (bottom-up DIB) and tightly packed contiguous buffers,
/// with optional horizontal mirroring (`mirror_x`) for self-view UI previews.
pub fn crop_resize_rgb32_square_bgra(
    src: &[u8],
    src_w: u32,
    src_h: u32,
    stride: i32,
    out_dim: u32,
    mirror_x: bool,
) -> Option<Vec<u8>> {
    if out_dim == 0 {
        return None;
    }
    let effective_stride = resolve_rgb32_effective_stride(src.len(), src_w, src_h, stride)?;

    let crop = src_w.min(src_h) as u64;
    let x0 = (src_w - crop as u32) / 2;
    let y0 = (src_h - crop as u32) / 2;
    let out_usize = out_dim as usize;
    let mut dst = vec![0u8; out_usize.checked_mul(out_usize)?.checked_mul(4)?];

    for dy in 0..out_dim {
        let sy = y0 + ((u64::from(dy) * crop) / u64::from(out_dim)) as u32;
        let mem_row = if stride < 0 {
            (src_h - 1 - sy) as usize
        } else {
            sy as usize
        };
        let src_row_off = mem_row * effective_stride;
        let dst_row_off = (dy as usize) * out_usize * 4;
        for dx in 0..out_dim {
            let sample_dx = if mirror_x { out_dim - 1 - dx } else { dx };
            let sx = x0 + ((u64::from(sample_dx) * crop) / u64::from(out_dim)) as u32;
            let s_off = src_row_off + (sx as usize) * 4;
            let d_off = dst_row_off + (dx as usize) * 4;
            dst[d_off] = src[s_off];
            dst[d_off + 1] = src[s_off + 1];
            dst[d_off + 2] = src[s_off + 2];
            dst[d_off + 3] = 0xFF;
        }
    }
    Some(dst)
}

/// Converts a top-down `BGRA` buffer (4 bytes/pixel) with even dimensions into planar `NV12`
/// (`Y` plane followed by interleaved `UV` 4:2:0 plane) using studio-swing BT.601 coefficients.
pub fn bgra_to_nv12_bt601(bgra: &[u8], width: u32, height: u32) -> Option<Vec<u8>> {
    if width < 2 || height < 2 || (width & 1) != 0 || (height & 1) != 0 {
        return None;
    }
    let w = width as usize;
    let h = height as usize;
    let expected_bgra = w.checked_mul(h)?.checked_mul(4)?;
    if bgra.len() < expected_bgra {
        return None;
    }

    let y_len = w.checked_mul(h)?;
    let uv_len = y_len / 2;
    let mut nv12 = vec![0u8; y_len.checked_add(uv_len)?];
    let (y_plane, uv_plane) = nv12.split_at_mut(y_len);

    for y in 0..h {
        let src_row = y * w * 4;
        let y_row = y * w;
        for x in 0..w {
            let p = src_row + x * 4;
            let b = i32::from(bgra[p]);
            let g = i32::from(bgra[p + 1]);
            let r = i32::from(bgra[p + 2]);
            let luma = ((66 * r + 129 * g + 25 * b + 128) >> 8) + 16;
            y_plane[y_row + x] = luma.clamp(16, 235) as u8;
        }
    }

    let uv_rows = h / 2;
    let uv_cols = w / 2;
    for by in 0..uv_rows {
        let row0 = (by * 2) * w * 4;
        let row1 = (by * 2 + 1) * w * 4;
        let uv_row = by * w;
        for bx in 0..uv_cols {
            let p00 = row0 + (bx * 2) * 4;
            let p01 = p00 + 4;
            let p10 = row1 + (bx * 2) * 4;
            let p11 = p10 + 4;

            let b_sum = i32::from(bgra[p00])
                + i32::from(bgra[p01])
                + i32::from(bgra[p10])
                + i32::from(bgra[p11]);
            let g_sum = i32::from(bgra[p00 + 1])
                + i32::from(bgra[p01 + 1])
                + i32::from(bgra[p10 + 1])
                + i32::from(bgra[p11 + 1]);
            let r_sum = i32::from(bgra[p00 + 2])
                + i32::from(bgra[p01 + 2])
                + i32::from(bgra[p10 + 2])
                + i32::from(bgra[p11 + 2]);

            let b = (b_sum + 2) >> 2;
            let g = (g_sum + 2) >> 2;
            let r = (r_sum + 2) >> 2;

            let u = ((-38 * r - 74 * g + 112 * b + 128) >> 8) + 128;
            let v = ((112 * r - 94 * g - 18 * b + 128) >> 8) + 128;
            uv_plane[uv_row + bx * 2] = u.clamp(16, 240) as u8;
            uv_plane[uv_row + bx * 2 + 1] = v.clamp(16, 240) as u8;
        }
    }

    Some(nv12)
}

/// Ensures non-negative, strictly monotonic 100-ns (`hns`) timestamps for a MediaFoundation stream.
#[derive(Debug, Clone)]
pub struct MonotonicStreamTimestamp {
    last_ts_hns: Option<i64>,
    min_step_hns: i64,
}

impl MonotonicStreamTimestamp {
    pub fn new(min_step_hns: i64) -> Self {
        Self {
            last_ts_hns: None,
            min_step_hns: min_step_hns.max(1),
        }
    }

    pub fn next_hns(&mut self, raw_elapsed_hns: i64) -> i64 {
        let clamped = raw_elapsed_hns.max(0);
        let ts = match self.last_ts_hns {
            None => clamped,
            Some(prev) => clamped.max(prev.saturating_add(self.min_step_hns)),
        };
        self.last_ts_hns = Some(ts);
        ts
    }
}

pub fn audio_frames_duration_hns(frames: usize, sample_rate: u32) -> i64 {
    if frames == 0 || sample_rate == 0 {
        return 0;
    }
    let dur = (i128::try_from(frames).unwrap_or(i128::MAX) * i128::from(HNS_PER_SEC))
        / i128::from(sample_rate);
    i64::try_from(dur).unwrap_or(i64::MAX).max(1)
}

/// Downmixes multi-channel `f32` audio and resamples linearly to mono 16-bit PCM (`dst_rate`).
pub fn downmix_and_resample_to_mono_i16(
    samples_f32: &[f32],
    channels: u16,
    src_rate: u32,
    dst_rate: u32,
) -> Vec<i16> {
    let ch = usize::from(channels.max(1));
    if samples_f32.is_empty() || src_rate == 0 || dst_rate == 0 {
        return Vec::new();
    }
    let src_frames = samples_f32.len() / ch;
    if src_frames == 0 {
        return Vec::new();
    }

    let mut mono = Vec::with_capacity(src_frames);
    if ch == 1 {
        for &s in &samples_f32[..src_frames] {
            mono.push(if s.is_finite() {
                s.clamp(-1.0, 1.0)
            } else {
                0.0
            });
        }
    } else {
        let inv = 1.0 / (ch as f32);
        for f in 0..src_frames {
            let base = f * ch;
            let mut sum = 0.0f32;
            for c in 0..ch {
                let s = samples_f32[base + c];
                if s.is_finite() {
                    sum += s;
                }
            }
            mono.push((sum * inv).clamp(-1.0, 1.0));
        }
    }

    let to_i16 = |s: f32| -> i16 {
        (s.clamp(-1.0, 1.0) * 32_767.0)
            .round()
            .clamp(-32_768.0, 32_767.0) as i16
    };

    if src_rate == dst_rate {
        return mono.into_iter().map(to_i16).collect();
    }

    let ratio = f64::from(dst_rate) / f64::from(src_rate);
    let dst_len = ((mono.len() as f64) * ratio).round().max(1.0) as usize;
    let last_idx = mono.len() - 1;
    let mut out = Vec::with_capacity(dst_len);
    for i in 0..dst_len {
        let pos = (i as f64) / ratio;
        let idx = (pos.floor() as usize).min(last_idx);
        let next = (idx + 1).min(last_idx);
        let frac = (pos - idx as f64) as f32;
        let v = mono[idx] * (1.0 - frac) + mono[next] * frac;
        out.push(to_i16(v));
    }
    out
}

#[cfg(not(target_os = "windows"))]
pub fn list_camera_devices_mf() -> Result<Vec<CameraDeviceInfo>, String> {
    Ok(Vec::new())
}

#[cfg(not(target_os = "windows"))]
pub struct CameraStreamSession;

#[cfg(not(target_os = "windows"))]
impl CameraStreamSession {
    pub fn start(
        _config: CameraStreamConfig,
    ) -> Result<(Self, std::sync::mpsc::Receiver<CapturedVideoFrame>), String> {
        Err("Захват веб-камеры через MediaFoundation поддерживается только на Windows".into())
    }

    pub fn negotiated_mode(&self) -> CameraStreamNegotiatedMode {
        CameraStreamNegotiatedMode::default()
    }

    pub fn stop(&mut self) {}
}

#[cfg(not(target_os = "windows"))]
pub struct VideoNoteCaptureSession;

#[cfg(not(target_os = "windows"))]
impl VideoNoteCaptureSession {
    pub fn start(_config: VideoNoteCaptureConfig) -> Result<Self, String> {
        Err("Запись видеокружков через MediaFoundation поддерживается только на Windows".into())
    }

    pub fn start_preview(_config: VideoNoteCaptureConfig) -> Result<Self, String> {
        Err("Запись видеокружков через MediaFoundation поддерживается только на Windows".into())
    }

    pub fn begin_recording(&self) {}

    pub fn is_recording(&self) -> bool {
        false
    }

    pub fn take_latest_preview_frame(&self) -> Option<CapturedVideoFrame> {
        None
    }

    pub fn preview_sequence(&self) -> u64 {
        0
    }

    pub fn elapsed_secs(&self) -> f32 {
        0.0
    }

    pub fn reached_limit(&self) -> bool {
        false
    }

    pub fn stop_and_encode(self) -> Result<Vec<u8>, String> {
        Err("Запись видеокружков через MediaFoundation поддерживается только на Windows".into())
    }

    pub fn stop_and_encode_detailed(self) -> Result<EncodedVideoNoteMp4, String> {
        Err("Запись видеокружков через MediaFoundation поддерживается только на Windows".into())
    }

    pub fn cancel(self) {}
}

/// Escapes XML special characters for WinRT Toast XML templates.
pub fn escape_toast_xml(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            _ => out.push(ch),
        }
    }
    out
}

pub const COM_HR_S_OK: i32 = 0x0000_0000;
pub const COM_HR_S_FALSE: i32 = 0x0000_0001;
pub const COM_HR_RPC_E_CHANGED_MODE: i32 = 0x8001_0106_u32 as i32;
pub const WASAPI_BUFFERFLAG_SILENT: u32 = 0x2;

/// Enables and verifies D3D11 multithread protection via caller-supplied callbacks
/// (`set_enabled(true)` followed by `is_enabled()`).
pub fn enable_and_verify_d3d11_multithread<S, G>(
    set_enabled: S,
    is_enabled: G,
) -> Result<(), String>
where
    S: FnOnce(bool),
    G: FnOnce() -> bool,
{
    set_enabled(true);
    if !is_enabled() {
        return Err("ID3D11Multithread::SetMultithreadProtected(true) did not take effect".into());
    }
    Ok(())
}

/// RAII guard for COM/WinRT MTA initialization (`CoInitializeEx(None, COINIT_MULTITHREADED)`).
/// Calls `uninit` on `Drop` only when initialization returned `S_OK`/`S_FALSE` and `Drop` runs on
/// the same OS thread.
pub struct ComApartmentGuard<T, U>
where
    T: Fn() -> u32,
    U: FnOnce(),
{
    init_thread_id: u32,
    should_uninit: bool,
    current_thread_id: T,
    uninit: Option<U>,
}

impl<T, U> ComApartmentGuard<T, U>
where
    T: Fn() -> u32,
    U: FnOnce(),
{
    pub fn init_with<I>(init: I, current_thread_id: T, uninit: U) -> Result<Self, String>
    where
        I: FnOnce() -> i32,
    {
        let hr = init();
        let should_uninit = match hr {
            COM_HR_S_OK | COM_HR_S_FALSE => true,
            COM_HR_RPC_E_CHANGED_MODE => false,
            other if other >= 0 => true,
            other => {
                return Err(format!("CoInitializeEx failed: 0x{:08X}", other as u32));
            }
        };
        let init_thread_id = current_thread_id();
        Ok(Self {
            init_thread_id,
            should_uninit,
            current_thread_id,
            uninit: if should_uninit { Some(uninit) } else { None },
        })
    }
}

impl<T, U> Drop for ComApartmentGuard<T, U>
where
    T: Fn() -> u32,
    U: FnOnce(),
{
    fn drop(&mut self) {
        if self.should_uninit
            && (self.current_thread_id)() == self.init_thread_id
            && let Some(uninit) = self.uninit.take()
        {
            uninit();
        }
    }
}

/// Decodes a WASAPI 16-bit little-endian PCM packet safely, honoring `WASAPI_BUFFERFLAG_SILENT`
/// without reading raw buffer bytes and avoiding unaligned `*const i16` casts.
pub fn decode_wasapi_pcm_packet(
    raw_bytes: Option<&[u8]>,
    flags: u32,
    sample_count: usize,
) -> Option<Vec<i16>> {
    if sample_count == 0 {
        return Some(Vec::new());
    }
    if (flags & WASAPI_BUFFERFLAG_SILENT) != 0 {
        return Some(vec![0i16; sample_count]);
    }
    let bytes = raw_bytes?;
    let needed = sample_count.checked_mul(2)?;
    if bytes.len() < needed {
        return None;
    }
    let mut out = Vec::with_capacity(sample_count);
    for &pair in bytes[..needed].as_chunks::<2>().0 {
        out.push(i16::from_le_bytes(pair));
    }
    Some(out)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WgcFrameSize {
    pub width: i32,
    pub height: i32,
}

/// Clamps initial WGC frame-pool dimensions to at least `1×1`.
pub fn clamp_wgc_pool_size(width: i32, height: i32) -> WgcFrameSize {
    WgcFrameSize {
        width: width.max(1),
        height: height.max(1),
    }
}

/// Returns `Some(new_size)` when `Direct3D11CaptureFramePool::Recreate` must be called.
pub fn wgc_recreate_size_needed(
    last_size: WgcFrameSize,
    content_size: WgcFrameSize,
) -> Option<WgcFrameSize> {
    if content_size.width > 0 && content_size.height > 0 && content_size != last_size {
        Some(content_size)
    } else {
        None
    }
}

/// Computes the exact pixel dimensions to copy from a D3D11 WGC texture.
pub fn compute_wgc_copy_region(
    tex_width: u32,
    tex_height: u32,
    content_size: WgcFrameSize,
) -> Option<(u32, u32)> {
    if tex_width == 0 || tex_height == 0 || content_size.width <= 0 || content_size.height <= 0 {
        return None;
    }
    let w = (content_size.width as u32).min(tex_width);
    let h = (content_size.height as u32).min(tex_height);
    if w == 0 || h == 0 { None } else { Some((w, h)) }
}

pub type FrameSenderSlot<T> =
    std::sync::Arc<std::sync::Mutex<Option<std::sync::mpsc::SyncSender<T>>>>;

pub fn new_frame_tx_slot<T>(tx: std::sync::mpsc::SyncSender<T>) -> FrameSenderSlot<T> {
    std::sync::Arc::new(std::sync::Mutex::new(Some(tx)))
}

pub fn try_send_frame_on_slot<T>(slot: &FrameSenderSlot<T>, frame: T) -> bool {
    let Ok(guard) = slot.lock() else {
        return false;
    };
    let Some(ref tx) = *guard else {
        return false;
    };
    match tx.try_send(frame) {
        Ok(()) | Err(std::sync::mpsc::TrySendError::Full(_)) => true,
        Err(std::sync::mpsc::TrySendError::Disconnected(_)) => false,
    }
}

pub fn close_frame_tx_slot<T>(slot: &FrameSenderSlot<T>) {
    if let Ok(mut guard) = slot.lock() {
        *guard = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
    use std::sync::mpsc::{self, RecvTimeoutError};
    use std::time::Duration;

    #[test]
    fn parses_vk_labels_and_escapes_toast_xml() {
        assert_eq!(parse_virtual_key_label("v"), Some(0x56));
        assert_eq!(parse_virtual_key_label("CapsLock"), Some(0x14));
        assert_eq!(parse_virtual_key_label("RShift"), Some(0xA1));
        assert_eq!(parse_virtual_key_label("`"), Some(0xC0));
        assert_eq!(parse_virtual_key_label("F9"), Some(0x78));
        assert_eq!(parse_virtual_key_label(""), None);
        assert_eq!(
            escape_toast_xml("Alice <dev> & \"Bob\""),
            "Alice &lt;dev&gt; &amp; &quot;Bob&quot;"
        );
    }

    #[test]
    fn d3d11_multithread_protection_must_be_enabled_and_verified() {
        let protected = AtomicBool::new(false);
        enable_and_verify_d3d11_multithread(
            |v| protected.store(v, Ordering::SeqCst),
            || protected.load(Ordering::SeqCst),
        )
        .expect("enabling multithread protection must succeed");
        assert!(
            protected.load(Ordering::SeqCst),
            "ID3D11Multithread::SetMultithreadProtected(true) must have been called"
        );
        assert!(
            enable_and_verify_d3d11_multithread(|_| {}, || false).is_err(),
            "must fail if driver leaves multithread protection disabled"
        );
    }

    #[test]
    fn com_apartment_guard_balances_uninit_and_handles_changed_mode_and_foreign_thread() {
        let uninit_calls = Arc::new(AtomicUsize::new(0));
        let cur_tid = Arc::new(AtomicU32::new(101));

        // 1. S_OK on same thread -> calls uninit once
        {
            let u = uninit_calls.clone();
            let t = cur_tid.clone();
            let _guard = ComApartmentGuard::init_with(
                || COM_HR_S_OK,
                move || t.load(Ordering::SeqCst),
                move || {
                    u.fetch_add(1, Ordering::SeqCst);
                },
            )
            .expect("S_OK must succeed");
        }
        assert_eq!(uninit_calls.load(Ordering::SeqCst), 1);

        // 2. S_FALSE on same thread -> calls uninit once
        {
            let u = uninit_calls.clone();
            let t = cur_tid.clone();
            let _guard = ComApartmentGuard::init_with(
                || COM_HR_S_FALSE,
                move || t.load(Ordering::SeqCst),
                move || {
                    u.fetch_add(1, Ordering::SeqCst);
                },
            )
            .expect("S_FALSE must succeed");
        }
        assert_eq!(uninit_calls.load(Ordering::SeqCst), 2);

        // 3. RPC_E_CHANGED_MODE (caller thread already STA) -> succeeds, MUST NOT call uninit
        {
            let u = uninit_calls.clone();
            let t = cur_tid.clone();
            let _guard = ComApartmentGuard::init_with(
                || COM_HR_RPC_E_CHANGED_MODE,
                move || t.load(Ordering::SeqCst),
                move || {
                    u.fetch_add(1, Ordering::SeqCst);
                },
            )
            .expect("RPC_E_CHANGED_MODE must be tolerated");
        }
        assert_eq!(uninit_calls.load(Ordering::SeqCst), 2);

        // 4. Dropped on a different thread -> MUST NOT call uninit on foreign thread
        {
            let u = uninit_calls.clone();
            let t = cur_tid.clone();
            let guard = ComApartmentGuard::init_with(
                || COM_HR_S_OK,
                move || t.load(Ordering::SeqCst),
                move || {
                    u.fetch_add(1, Ordering::SeqCst);
                },
            )
            .unwrap();
            cur_tid.store(202, Ordering::SeqCst);
            drop(guard);
        }
        assert_eq!(uninit_calls.load(Ordering::SeqCst), 2);

        // 5. Real COM error -> returns Err without calling uninit
        let u = uninit_calls.clone();
        let t = cur_tid.clone();
        let err = ComApartmentGuard::init_with(
            || 0x8007_000E_u32 as i32,
            move || t.load(Ordering::SeqCst),
            move || {
                u.fetch_add(1, Ordering::SeqCst);
            },
        );
        assert!(err.is_err());
        assert_eq!(uninit_calls.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn wasapi_pcm_decoder_honors_silent_flag_and_handles_unaligned_bytes() {
        // Non-zero garbage bytes with SILENT flag MUST produce exact silence (zeros),
        // and SILENT with None raw_bytes (null pointer) MUST also produce exact silence.
        let garbage = [0x7Fu8, 0xFF, 0x80, 0x12, 0xAB, 0xCD, 0xEF, 0x01];
        assert_eq!(
            decode_wasapi_pcm_packet(Some(&garbage), WASAPI_BUFFERFLAG_SILENT, 4),
            Some(vec![0i16; 4])
        );
        assert_eq!(
            decode_wasapi_pcm_packet(None, WASAPI_BUFFERFLAG_SILENT, 4),
            Some(vec![0i16; 4])
        );

        // Unaligned slice (offset +1) with little-endian i16 samples must decode accurately without UB
        let mut backing = vec![0xAAu8];
        let expected = [1234i16, -5678, i16::MAX, i16::MIN];
        for s in expected {
            backing.extend_from_slice(&s.to_le_bytes());
        }
        let unaligned = &backing[1..];
        assert_eq!(
            decode_wasapi_pcm_packet(Some(unaligned), 0, expected.len()),
            Some(expected.to_vec())
        );
    }

    #[test]
    fn wgc_resize_and_copy_region_handle_grow_shrink_and_minimized_window() {
        // Minimized 0x0 window clamps initial pool size to 1x1
        assert_eq!(
            clamp_wgc_pool_size(0, 0),
            WgcFrameSize {
                width: 1,
                height: 1
            }
        );

        let initial = WgcFrameSize {
            width: 800,
            height: 600,
        };
        // Window grows -> must recreate pool
        assert_eq!(
            wgc_recreate_size_needed(
                initial,
                WgcFrameSize {
                    width: 1920,
                    height: 1080
                }
            ),
            Some(WgcFrameSize {
                width: 1920,
                height: 1080
            })
        );
        // Window shrinks -> must recreate pool
        assert_eq!(
            wgc_recreate_size_needed(
                initial,
                WgcFrameSize {
                    width: 640,
                    height: 480
                }
            ),
            Some(WgcFrameSize {
                width: 640,
                height: 480
            })
        );
        // Same size or minimized 0x0 -> no recreate
        assert_eq!(wgc_recreate_size_needed(initial, initial), None);
        assert_eq!(
            wgc_recreate_size_needed(
                initial,
                WgcFrameSize {
                    width: 0,
                    height: 0
                }
            ),
            None
        );

        // Copy region is clamped to min(content, texture) and rejects 0x0
        assert_eq!(
            compute_wgc_copy_region(
                1920,
                1080,
                WgcFrameSize {
                    width: 640,
                    height: 480
                }
            ),
            Some((640, 480))
        );
        assert_eq!(
            compute_wgc_copy_region(
                800,
                600,
                WgcFrameSize {
                    width: 1920,
                    height: 1080
                }
            ),
            Some((800, 600))
        );
        assert_eq!(
            compute_wgc_copy_region(
                1920,
                1080,
                WgcFrameSize {
                    width: 0,
                    height: 0
                }
            ),
            None
        );
    }

    #[test]
    fn wgc_frame_tx_slot_disconnects_receiver_immediately_on_close() {
        let (tx, rx) = mpsc::sync_channel::<u32>(2);
        let slot = new_frame_tx_slot(tx);
        let slot_for_closed = slot.clone();

        assert!(try_send_frame_on_slot(&slot, 42));
        assert_eq!(rx.recv_timeout(Duration::from_millis(20)), Ok(42));

        // Simulating item.Closed must drop sender immediately even while FrameArrived slot stays alive
        close_frame_tx_slot(&slot_for_closed);
        assert_eq!(
            rx.recv_timeout(Duration::from_millis(20)),
            Err(RecvTimeoutError::Disconnected)
        );
        // Repeated close is idempotent and subsequent sends return false
        close_frame_tx_slot(&slot);
        assert!(!try_send_frame_on_slot(&slot, 99));
    }

    #[test]
    fn compute_camera_stream_dimensions_scales_without_upscaling_to_even_dims() {
        assert_eq!(
            compute_camera_stream_dimensions(1920, 1080, 1280, 720),
            Some((1280, 720))
        );
        assert_eq!(
            compute_camera_stream_dimensions(640, 480, 1280, 720),
            Some((640, 480))
        );
        assert_eq!(
            compute_camera_stream_dimensions(1281, 721, 1280, 720),
            Some((1278, 720))
        );
        assert_eq!(
            compute_camera_stream_dimensions(1282, 721, 1280, 720),
            Some((1280, 720))
        );
        assert_eq!(
            compute_camera_stream_dimensions(643, 481, 1280, 720),
            Some((642, 480))
        );
        assert_eq!(compute_camera_stream_dimensions(1, 720, 1280, 720), None);
        assert_eq!(compute_camera_stream_dimensions(640, 480, 0, 720), None);
    }

    #[test]
    fn normalize_rgb32_to_bgra_handles_fast_path_negative_stride_mirror_and_downscale() {
        // 1. Same-size fast path with padded stride and zeroed alpha -> opaque 0xFF BGRA
        let src_w = 4u32;
        let src_h = 2u32;
        let stride_bytes = 20usize; // > 4 * 4 = 16
        let mut src = vec![0xAAu8; stride_bytes * (src_h as usize)];
        for y in 0..src_h {
            for x in 0..src_w {
                let off = (y as usize) * stride_bytes + (x as usize) * 4;
                src[off] = (x * 50) as u8;
                src[off + 1] = (y * 100) as u8;
                src[off + 2] = 210;
                src[off + 3] = 0;
            }
        }
        let fast = normalize_rgb32_to_bgra(&src, src_w, src_h, stride_bytes as i32, 4, 2, false)
            .expect("fast path");
        assert_eq!(fast.len(), 4 * 2 * 4);
        assert_eq!(&fast[0..4], &[0, 0, 210, 0xFF]);
        assert_eq!(&fast[12..16], &[150, 0, 210, 0xFF]);
        assert_eq!(&fast[16..20], &[0, 100, 210, 0xFF]);

        // 2. Negative stride (bottom-up DIB) + horizontal mirror
        let mirrored_bottom_up =
            normalize_rgb32_to_bgra(&src, src_w, src_h, -(stride_bytes as i32), 4, 2, true)
                .expect("mirrored bottom-up");
        // Row dy=0 comes from mem_row=1 (y=1 -> G=100), mirror dx=0 reads x=3 (B=150)
        assert_eq!(&mirrored_bottom_up[0..4], &[150, 100, 210, 0xFF]);
        // Row dy=1 comes from mem_row=0 (y=0 -> G=0), mirror dx=3 reads x=0 (B=0)
        assert_eq!(&mirrored_bottom_up[28..32], &[0, 0, 210, 0xFF]);

        // 3. Downscale 4x2 -> 2x2
        let scaled = normalize_rgb32_to_bgra(&src, src_w, src_h, stride_bytes as i32, 2, 2, false)
            .expect("downscale");
        assert_eq!(scaled.len(), 2 * 2 * 4);
        assert_eq!(&scaled[0..4], &[0, 0, 210, 0xFF]);
        assert_eq!(&scaled[4..8], &[100, 0, 210, 0xFF]);
    }

    #[test]
    fn crop_resize_handles_landscape_portrait_negative_stride_and_mirror() {
        // 1. 6x4 landscape positive stride -> central 4x4 square cropped to 4x4
        let src_w = 6u32;
        let src_h = 4u32;
        let mut src = vec![0u8; (src_w * src_h * 4) as usize];
        for y in 0..src_h {
            for x in 0..src_w {
                let off = ((y * src_w + x) * 4) as usize;
                src[off] = (x * 40) as u8; // B
                src[off + 1] = (y * 60) as u8; // G
                src[off + 2] = 123; // R
                src[off + 3] = 0; // simulate zeroed X channel from RGB32
            }
        }
        // Central 4x4 covers x = 1..5, y = 0..4
        let normal =
            crop_resize_rgb32_square_bgra(&src, src_w, src_h, (src_w * 4) as i32, 4, false)
                .expect("landscape normal crop");
        assert_eq!(normal.len(), 4 * 4 * 4);
        assert_eq!(&normal[0..4], &[40, 0, 123, 0xFF]); // (dx=0 -> sx=1)
        assert_eq!(&normal[12..16], &[160, 0, 123, 0xFF]); // (dx=3 -> sx=4)

        let mirrored =
            crop_resize_rgb32_square_bgra(&src, src_w, src_h, (src_w * 4) as i32, 4, true)
                .expect("landscape mirrored crop");
        assert_eq!(&mirrored[0..4], &[160, 0, 123, 0xFF]);
        assert_eq!(&mirrored[12..16], &[40, 0, 123, 0xFF]);

        // 2. Portrait 4x6 with padded negative stride (-20 bytes/row) -> bottom-up flipped upright
        let pw = 4u32;
        let ph = 6u32;
        let p_stride = 20usize; // > 4*4 = 16
        let mut p_src = vec![0u8; p_stride * (ph as usize)];
        for visual_y in 0..ph {
            let mem_y = (ph - 1 - visual_y) as usize;
            for x in 0..pw {
                let off = mem_y * p_stride + (x as usize) * 4;
                p_src[off] = (visual_y * 30) as u8;
                p_src[off + 1] = (x * 50) as u8;
                p_src[off + 2] = 200;
            }
        }
        // Central 4x4 covers visual_y = 1..5
        let portrait = crop_resize_rgb32_square_bgra(&p_src, pw, ph, -(p_stride as i32), 4, false)
            .expect("portrait negative stride crop");
        assert_eq!(&portrait[0..4], &[30, 0, 200, 0xFF]); // visual_y = 1 at dy = 0
        let last_row = (3 * 4) * 4;
        assert_eq!(&portrait[last_row..last_row + 4], &[120, 0, 200, 0xFF]); // visual_y = 4 at dy = 3

        assert!(crop_resize_rgb32_square_bgra(&p_src, 0, ph, 16, 4, false).is_none());
        assert!(crop_resize_rgb32_square_bgra(&p_src[..10], pw, ph, 16, 4, false).is_none());
    }

    #[test]
    fn bgra_to_nv12_validates_even_dims_and_bt601_planes() {
        assert!(bgra_to_nv12_bt601(&[0u8; 4 * 3 * 4], 3, 4).is_none());
        assert!(bgra_to_nv12_bt601(&[], 0, 0).is_none());

        let w = VIDEO_NOTE_ENCODE_DIM;
        let h = VIDEO_NOTE_ENCODE_DIM;
        let white_bgra = vec![255u8; (w * h * 4) as usize];
        let white_nv12 = bgra_to_nv12_bt601(&white_bgra, w, h).expect("white NV12");
        assert_eq!(white_nv12.len(), (w * h * 3 / 2) as usize);
        let y_end = (w * h) as usize;
        assert!(white_nv12[..y_end].iter().all(|&y| y == 235));
        assert!(
            white_nv12[y_end..]
                .as_chunks::<2>()
                .0
                .iter()
                .all(|uv| (127..=129).contains(&uv[0]) && (127..=129).contains(&uv[1]))
        );

        let black_bgra: Vec<u8> = [0u8, 0, 0, 255]
            .into_iter()
            .cycle()
            .take(4 * 4 * 4)
            .collect();
        let black_nv12 = bgra_to_nv12_bt601(&black_bgra, 4, 4).expect("black NV12");
        assert!(black_nv12[..16].iter().all(|&y| y == 16));
        assert!(black_nv12[16..].iter().all(|&uv| uv == 128));
    }

    #[test]
    fn monotonic_timestamps_and_pcm_resampler_stay_ordered() {
        let mut ts = MonotonicStreamTimestamp::new(1);
        assert_eq!(ts.next_hns(-500), 0);
        assert_eq!(ts.next_hns(0), 1);
        assert_eq!(ts.next_hns(416_667), 416_667);
        assert_eq!(ts.next_hns(200_000), 416_668);

        assert_eq!(audio_frames_duration_hns(480, 48_000), 100_000);
        assert_eq!(audio_frames_duration_hns(0, 48_000), 0);

        // Stereo 16 kHz (0.5f32 + 0.5f32 -> 0.5 avg) resampled to mono 48 kHz (3x frames)
        let stereo_16k = vec![0.5f32; 160 * 2];
        let resampled = downmix_and_resample_to_mono_i16(&stereo_16k, 2, 16_000, 48_000);
        assert_eq!(resampled.len(), 480);
        assert!(resampled.iter().all(|&s| (s - 16_384).abs() <= 2));
    }

    #[test]
    fn single_instance_window_title_matcher_avoids_substring_false_positives() {
        assert!(window_title_matches_existing_instance(
            "Astra Nexus",
            "Astra Nexus"
        ));
        assert!(window_title_matches_existing_instance(
            "  astra nexus — Чат  ",
            "Astra Nexus"
        ));
        assert!(window_title_matches_existing_instance(
            "Astra Nexus (Dev)",
            "Astra Nexus"
        ));
        assert!(!window_title_matches_existing_instance(
            "Astra NexusPro",
            "Astra Nexus"
        ));
        assert!(!window_title_matches_existing_instance("", "Astra Nexus"));
        assert!(!window_title_matches_existing_instance(
            "Notepad",
            "Astra Nexus"
        ));
    }

    #[test]
    fn round_fps_ratio_handles_ntsc_and_integer_rates() {
        assert_eq!(round_fps_ratio(0, 1), 0);
        assert_eq!(round_fps_ratio(29_970, 1_000), 30);
        assert_eq!(round_fps_ratio(59_940, 1_000), 60);
        assert_eq!(round_fps_ratio(119_880, 1_000), 120);
        assert_eq!(round_fps_ratio(60, 1), 60);
    }

    #[test]
    fn camera_capture_pacing_interval_supports_30_60_120_without_30fps_cap() {
        assert!(camera_capture_pacing_interval(120) < std::time::Duration::from_millis(8));
        assert!(camera_capture_pacing_interval(60) < std::time::Duration::from_millis(16));
        assert!(camera_capture_pacing_interval(30) < std::time::Duration::from_millis(32));
    }

    #[test]
    fn camera_format_selection_picks_nearest_supported_fps_and_avoids_tiny_thumbnails() {
        let mk = |width, height, fps, subtype_bonus| CameraNativeFormatCandidate {
            width,
            height,
            fps,
            subtype_bonus,
        };

        // 1. Target 120 on [720p@30, 720p@60] -> picks nearest supported 60 FPS (not 30 FPS)
        let c1 = [mk(1280, 720, 30, 40), mk(1280, 720, 60, 25)];
        assert_eq!(rank_camera_stream_formats(&c1, 1280, 720, 120)[0], 1);

        // 2. Target 60 on [720p@30 NV12, 720p@60 MJPG] -> picks 720p@60 MJPG
        let c2 = [mk(1280, 720, 30, 40), mk(1280, 720, 60, 25)];
        assert_eq!(rank_camera_stream_formats(&c2, 1280, 720, 60)[0], 1);

        // 3. Target 60 on [720p@30, 640x480@60] -> picks 640x480@60
        let c3 = [mk(1280, 720, 30, 40), mk(640, 480, 60, 25)];
        assert_eq!(rank_camera_stream_formats(&c3, 1280, 720, 60)[0], 1);

        // 4. Target 120 on [720p@30, 320x240@120] -> picks 720p@30 (never tiny thumbnail)
        let c4 = [mk(1280, 720, 30, 40), mk(320, 240, 120, 40)];
        assert_eq!(rank_camera_stream_formats(&c4, 1280, 720, 120)[0], 0);

        // 5. Target 30 on [720p@30, 720p@60] -> prefers exact 30 FPS
        let c5 = [mk(1280, 720, 30, 25), mk(1280, 720, 60, 40)];
        assert_eq!(rank_camera_stream_formats(&c5, 1280, 720, 30)[0], 0);
    }

    #[test]
    fn window_filter_excludes_nvidia_overlays_shell_cloaked_and_cleans_titles() {
        let base = WindowFilterCandidate {
            title: "Discord - Brave",
            class_name: "Chrome_WidgetWin_1",
            is_visible: true,
            is_cloaked: false,
            is_minimized: false,
            is_child: false,
            is_tool_window: false,
            is_app_window: false,
            is_no_activate: false,
            has_owner: false,
            width: 1280,
            height: 800,
            process_id: 4242,
        };
        assert!(should_include_capturable_window(&base));

        // Minimized normal application window MUST stay selectable (shows placeholder in UI).
        assert!(should_include_capturable_window(&WindowFilterCandidate {
            is_minimized: true,
            width: 0,
            height: 0,
            ..base
        }));

        // NVIDIA overlays, Program Manager, Microsoft Text Input Application, cloaked UWP & toolwindows -> excluded!
        for junk_title in [
            "NVIDIA GeForce Overlay DT",
            "NVIDIA GeForce Overlay",
            "NVIDIA Share",
            "Program Manager",
            "Microsoft Text Input Application",
            "Windows Input Experience",
            "   ",
        ] {
            assert!(
                !should_include_capturable_window(&WindowFilterCandidate {
                    title: junk_title,
                    ..base
                }),
                "junk title must be filtered out: {junk_title}"
            );
        }

        assert!(!should_include_capturable_window(&WindowFilterCandidate {
            is_cloaked: true,
            ..base
        }));
        assert!(!should_include_capturable_window(&WindowFilterCandidate {
            is_tool_window: true,
            ..base
        }));
        assert!(!should_include_capturable_window(&WindowFilterCandidate {
            is_no_activate: true,
            ..base
        }));
        assert!(!should_include_capturable_window(&WindowFilterCandidate {
            class_name: "CEF-OSC-WIDGET",
            ..base
        }));
        assert!(!should_include_capturable_window(&WindowFilterCandidate {
            width: 32,
            height: 32,
            ..base
        }));

        // App-window override (`WS_EX_APPWINDOW`) allows owned main windows like Delphi/Qt apps.
        assert!(should_include_capturable_window(&WindowFilterCandidate {
            has_owner: true,
            is_app_window: true,
            ..base
        }));

        // Monitor & window title formatting strips PID and bare `.exe` paths cleanly.
        assert_eq!(format_monitor_display_title(1, true), "Экран 1 · Основной");
        assert_eq!(format_monitor_display_title(2, false), "Экран 2");
        assert_eq!(
            clean_window_display_title(r"C:\Windows\System32\cmd.exe"),
            "cmd"
        );
        assert_eq!(
            clean_window_display_title("Discord - Brave (PID 8192)"),
            "Discord - Brave"
        );
        assert_eq!(clean_window_display_title("notepad.exe"), "notepad");
    }
}
