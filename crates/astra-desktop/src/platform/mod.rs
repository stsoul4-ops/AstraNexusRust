use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;

use astra_core::auth::{SecretReadResult, SecretStore};
use astra_core::error::{CoreError, CoreResult};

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

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScreenCaptureSource {
    pub id: String,
    pub title: String,
    pub is_monitor: bool,
    pub process_id: u32,
    pub handle_raw: isize,
}

#[allow(dead_code)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlatformEvent {
    TrayShowWindow,
    TrayToggleMute,
    TrayToggleDeafen,
    TrayQuit,
    PushToTalkPressed(bool),
    HotkeyToggleMute,
    HotkeyToggleDeafen,
}

/// Isolated OS integration boundary keeping GPUI views 100% free of Win32 / AppKit specifics.
#[allow(dead_code)]
pub trait DesktopPlatformHooks: Send + Sync {
    fn platform_name(&self) -> &'static str;
    fn app_data_dir(&self) -> PathBuf;
    fn screen_capture_capability(&self) -> ScreenCaptureCapability;

    /// Stream of OS tray commands and global keyboard hook events (`WH_KEYBOARD_LL` PTT/Mute/Deafen).
    fn subscribe_platform_events(&self) -> tokio::sync::broadcast::Receiver<PlatformEvent>;

    /// Lists available displays and top-level windows (with `PID` for WASAPI Process Loopback).
    fn list_capture_sources(&self) -> Vec<ScreenCaptureSource>;

    /// Launches a cryptographically verified (SHA-256) update installer cleanly on the host OS.
    fn launch_verified_update(&self, installer_path: &Path) -> Result<(), String>;

    /// Encrypts/decrypts small secrets via OS secret store (Windows DPAPI / macOS Keychain).
    fn protect_secret(&self, plaintext: &[u8]) -> Result<Vec<u8>, String>;
    fn unprotect_secret(&self, ciphertext: &[u8]) -> Result<Vec<u8>, String>;

    /// Named OS secret storage for session tokens and P-256 E2EE private scalars.
    fn get_named_secret(&self, key: &str) -> Option<Vec<u8>>;
    fn get_named_secret_status(&self, key: &str) -> SecretReadResult {
        match self.get_named_secret(key) {
            Some(bytes) => SecretReadResult::Found(bytes),
            None => SecretReadResult::NotFound,
        }
    }
    fn set_named_secret(&self, key: &str, value: &[u8]) -> Result<(), String>;
    fn delete_named_secret(&self, key: &str) -> Result<(), String>;

    /// Applies Windows Mark-of-the-Web (`:Zone.Identifier` ZoneId=3) on saved user downloads.
    fn apply_download_security_mark(&self, file_path: &Path) -> Result<(), String>;

    /// Updates tray icon unread counter & badge.
    fn set_tray_unread_count(&self, unread: u32);

    /// Registers or updates the global Push-to-Talk hotkey (`WH_KEYBOARD_LL` on Windows).
    fn set_push_to_talk_hotkey(&self, key_label: Option<&str>) -> Result<(), String>;

    /// Displays an OS desktop notification (Windows Toast / macOS UserNotifications).
    fn show_desktop_notification(&self, title: &str, body: &str);
}

pub fn create_platform_hooks() -> Arc<dyn DesktopPlatformHooks> {
    #[cfg(target_os = "windows")]
    {
        Arc::new(windows::WindowsPlatformHooks::new())
    }
    #[cfg(target_os = "macos")]
    {
        Arc::new(macos::MacOsPlatformHooks::new())
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        Arc::new(stub::StubPlatformHooks::new())
    }
}

/// Bridges `DesktopPlatformHooks` into `astra_core::auth::SecretStore`.
pub struct PlatformSecretStoreAdapter {
    hooks: Arc<dyn DesktopPlatformHooks>,
}

impl PlatformSecretStoreAdapter {
    pub fn new(hooks: Arc<dyn DesktopPlatformHooks>) -> Self {
        Self { hooks }
    }
}

impl SecretStore for PlatformSecretStoreAdapter {
    fn get_secret_status(&self, key: &str) -> SecretReadResult {
        self.hooks.get_named_secret_status(key)
    }

    fn set_secret(&self, key: &str, value: &[u8]) -> CoreResult<()> {
        self.hooks
            .set_named_secret(key, value)
            .map_err(CoreError::Storage)
    }

    fn delete_secret(&self, key: &str) -> CoreResult<()> {
        self.hooks
            .delete_named_secret(key)
            .map_err(CoreError::Storage)
    }
}

/// Shared 0600-permission atomic JSON dev-fallback store used when OS Keychain/DPAPI is unavailable
/// (for instance unsigned dev builds or headless test environments).
pub(crate) fn read_dev_secret_file(path: &Path, key: &str) -> Option<Vec<u8>> {
    let raw = std::fs::read_to_string(path).ok()?;
    let map: HashMap<String, String> = serde_json::from_str(&raw).ok()?;
    let b64 = map.get(key)?;
    BASE64.decode(b64.as_bytes()).ok()
}

pub(crate) fn write_dev_secret_file(path: &Path, key: &str, value: &[u8]) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let mut map: HashMap<String, String> = std::fs::read_to_string(path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default();
    map.insert(key.to_string(), BASE64.encode(value));
    atomic_write_private_json(path, &map)
}

pub(crate) fn delete_dev_secret_file(path: &Path, key: &str) -> Result<(), String> {
    let Ok(raw) = std::fs::read_to_string(path) else {
        return Ok(());
    };
    let mut map: HashMap<String, String> = serde_json::from_str(&raw).unwrap_or_default();
    map.remove(key);
    atomic_write_private_json(path, &map)
}

fn atomic_write_private_json(path: &Path, map: &HashMap<String, String>) -> Result<(), String> {
    let serialized = serde_json::to_string_pretty(map).map_err(|e| e.to_string())?;
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, serialized.as_bytes()).map_err(|e| e.to_string())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600));
    }
    std::fs::rename(&tmp, path).map_err(|e| e.to_string())?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn creates_platform_hooks_and_roundtrips_dev_secret_file() {
        let hooks = create_platform_hooks();
        assert!(!hooks.platform_name().is_empty());
        assert!(!hooks.app_data_dir().as_os_str().is_empty());
        let cap = hooks.screen_capture_capability();
        assert!(cap.supports_system_audio_loopback);

        let tmp_file = std::env::temp_dir().join(format!(
            "astra_secret_test_{}.json",
            uuid::Uuid::new_v4().simple()
        ));
        write_dev_secret_file(&tmp_file, "tok", b"super_secret_token").unwrap();
        assert_eq!(
            read_dev_secret_file(&tmp_file, "tok").as_deref(),
            Some(b"super_secret_token".as_slice())
        );
        delete_dev_secret_file(&tmp_file, "tok").unwrap();
        assert!(read_dev_secret_file(&tmp_file, "tok").is_none());
        let _ = std::fs::remove_file(&tmp_file);
    }
}
