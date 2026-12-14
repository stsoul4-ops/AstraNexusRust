use std::path::{Path, PathBuf};

use crate::platform::{DesktopPlatformHooks, ScreenCaptureCapability};

/// macOS desktop integration boundary (used for local development & future native macOS GPUI):
/// - Data directory: `~/Library/Application Support/AstraNexusRust`
/// - Secret storage: Keychain Services (`SecItemAdd` / `SecItemCopyMatching`)
/// - Screen & audio capture: ScreenCaptureKit (`SCStream` + `capturesAudio`)
/// - Tray & notifications: `NSStatusItem` + `UNUserNotificationCenter`
pub struct MacOsPlatformHooks {
    data_dir: PathBuf,
}

impl MacOsPlatformHooks {
    pub fn new() -> Self {
        let home = std::env::var_os("HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("."));
        Self {
            data_dir: home
                .join("Library")
                .join("Application Support")
                .join("AstraNexusRust"),
        }
    }
}

impl DesktopPlatformHooks for MacOsPlatformHooks {
    fn platform_name(&self) -> &'static str {
        "macOS (Metal GPUI)"
    }

    fn app_data_dir(&self) -> PathBuf {
        self.data_dir.clone()
    }

    fn screen_capture_capability(&self) -> ScreenCaptureCapability {
        ScreenCaptureCapability {
            backend_name: "ScreenCaptureKit + CoreAudio",
            supports_system_audio_loopback: true,
            supports_per_window_capture: true,
        }
    }

    fn protect_secret(&self, plaintext: &[u8]) -> Result<Vec<u8>, String> {
        // Stage 2: wire macOS Keychain Services
        Ok(plaintext.to_vec())
    }

    fn unprotect_secret(&self, ciphertext: &[u8]) -> Result<Vec<u8>, String> {
        Ok(ciphertext.to_vec())
    }

    fn apply_download_security_mark(&self, _file_path: &Path) -> Result<(), String> {
        Ok(())
    }

    fn set_tray_unread_count(&self, unread: u32) {
        tracing::debug!(unread, "macOS NSStatusItem unread badge updated");
    }

    fn set_push_to_talk_hotkey(&self, key_label: Option<&str>) -> Result<(), String> {
        tracing::debug!(?key_label, "macOS global PTT monitor updated");
        Ok(())
    }

    fn show_desktop_notification(&self, title: &str, body: &str) {
        tracing::info!(title, body, "macOS desktop notification");
    }
}
