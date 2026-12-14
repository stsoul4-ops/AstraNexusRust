use std::path::{Path, PathBuf};

use crate::platform::{DesktopPlatformHooks, ScreenCaptureCapability};

/// Windows desktop integration boundary:
/// - Data directory: `%APPDATA%\AstraNexusRust`
/// - Secret storage: DPAPI (`CryptProtectData` / `CryptUnprotectData`) — Stage 2 Win32 binding
/// - Downloads: NTFS ADS `:Zone.Identifier` (`ZoneId=3`, MotW)
/// - Screen & audio capture: Windows Graphics Capture (WGC) + WASAPI loopback
/// - Global Push-to-Talk & Tray: `WH_KEYBOARD_LL` + Win32 `Shell_NotifyIconW`
pub struct WindowsPlatformHooks {
    data_dir: PathBuf,
}

impl WindowsPlatformHooks {
    pub fn new() -> Self {
        let base = std::env::var_os("APPDATA")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("."));
        Self {
            data_dir: base.join("AstraNexusRust"),
        }
    }
}

impl DesktopPlatformHooks for WindowsPlatformHooks {
    fn platform_name(&self) -> &'static str {
        "Windows (Win32 / DirectX 11 GPUI)"
    }

    fn app_data_dir(&self) -> PathBuf {
        self.data_dir.clone()
    }

    fn screen_capture_capability(&self) -> ScreenCaptureCapability {
        ScreenCaptureCapability {
            backend_name: "Windows Graphics Capture + WASAPI Loopback",
            supports_system_audio_loopback: true,
            supports_per_window_capture: true,
        }
    }

    fn protect_secret(&self, plaintext: &[u8]) -> Result<Vec<u8>, String> {
        // Stage 2: wire `windows::Win32::Security::Cryptography::CryptProtectData`
        Ok(plaintext.to_vec())
    }

    fn unprotect_secret(&self, ciphertext: &[u8]) -> Result<Vec<u8>, String> {
        // Stage 2: wire `windows::Win32::Security::Cryptography::CryptUnprotectData`
        Ok(ciphertext.to_vec())
    }

    fn apply_download_security_mark(&self, file_path: &Path) -> Result<(), String> {
        // Mark-of-the-Web NTFS Alternate Data Stream (`:Zone.Identifier`)
        let ads_path = format!("{}:Zone.Identifier", file_path.display());
        std::fs::write(ads_path, "[ZoneTransfer]\r\nZoneId=3\r\n")
            .map_err(|e| format!("failed to write Zone.Identifier: {e}"))
    }

    fn set_tray_unread_count(&self, unread: u32) {
        tracing::debug!(
            unread,
            "Windows tray unread count updated (Stage 2 Win32 hook)"
        );
    }

    fn set_push_to_talk_hotkey(&self, key_label: Option<&str>) -> Result<(), String> {
        tracing::debug!(?key_label, "Windows WH_KEYBOARD_LL PTT hook updated");
        Ok(())
    }

    fn show_desktop_notification(&self, title: &str, body: &str) {
        tracing::info!(title, body, "Windows Toast notification");
    }
}
