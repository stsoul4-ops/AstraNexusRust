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
pub mod dpapi;
#[cfg(target_os = "windows")]
pub mod hotkeys;
#[cfg(target_os = "windows")]
pub mod media_decode;
#[cfg(target_os = "windows")]
pub mod toast;
#[cfg(target_os = "windows")]
pub mod tray;
#[cfg(target_os = "windows")]
pub mod wasapi_loopback;
#[cfg(target_os = "windows")]
pub mod wgc;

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
    /// Target Win32 Process ID (for pairing WGC window capture with WASAPI Process Loopback!).
    pub process_id: u32,
    pub hwnd_raw: isize,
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
}
