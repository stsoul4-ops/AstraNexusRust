use std::path::{Path, PathBuf};

#[cfg(target_os = "macos")]
mod macos;
#[cfg(not(any(target_os = "windows", target_os = "macos")))]
mod stub;
#[cfg(target_os = "windows")]
mod windows;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScreenCaptureCapability {
    pub backend_name: &'static str,
    pub supports_system_audio_loopback: bool,
    pub supports_per_window_capture: bool,
}

/// Isolated OS integration boundary keeping GPUI views 100% free of Win32 / AppKit specifics.
/// Stage 2+ fills in native Win32 (`tray-icon`, `WH_KEYBOARD_LL` PTT, DPAPI, MotW, WGC, WASAPI)
/// and macOS (`NSStatusItem`, Keychain, ScreenCaptureKit) behind these methods.
#[allow(dead_code)]
pub trait DesktopPlatformHooks: Send + Sync {
    fn platform_name(&self) -> &'static str;
    fn app_data_dir(&self) -> PathBuf;
    fn screen_capture_capability(&self) -> ScreenCaptureCapability;

    /// Encrypts/decrypts small secrets (auth token, E2EE private scalar) via OS secret store
    /// (DPAPI on Windows, Keychain on macOS).
    fn protect_secret(&self, plaintext: &[u8]) -> Result<Vec<u8>, String>;
    fn unprotect_secret(&self, ciphertext: &[u8]) -> Result<Vec<u8>, String>;

    /// Applies Windows Mark-of-the-Web (`:Zone.Identifier` ZoneId=3) on saved user downloads.
    fn apply_download_security_mark(&self, file_path: &Path) -> Result<(), String>;

    /// Updates tray icon unread counter & badge.
    fn set_tray_unread_count(&self, unread: u32);

    /// Registers or updates the global Push-to-Talk hotkey (`WH_KEYBOARD_LL` on Windows).
    fn set_push_to_talk_hotkey(&self, key_label: Option<&str>) -> Result<(), String>;

    /// Displays an OS desktop notification (Windows Toast / macOS UserNotifications).
    fn show_desktop_notification(&self, title: &str, body: &str);
}

pub fn create_platform_hooks() -> Box<dyn DesktopPlatformHooks> {
    #[cfg(target_os = "windows")]
    {
        Box::new(windows::WindowsPlatformHooks::new())
    }
    #[cfg(target_os = "macos")]
    {
        Box::new(macos::MacOsPlatformHooks::new())
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        Box::new(stub::StubPlatformHooks::new())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn creates_platform_hooks_for_current_os() {
        let hooks = create_platform_hooks();
        assert!(!hooks.platform_name().is_empty());
        assert!(!hooks.app_data_dir().as_os_str().is_empty());
        let cap = hooks.screen_capture_capability();
        assert!(cap.supports_system_audio_loopback);
    }
}
