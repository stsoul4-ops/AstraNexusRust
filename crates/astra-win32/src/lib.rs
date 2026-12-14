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

#[cfg(test)]
mod tests {
    use super::*;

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
}
