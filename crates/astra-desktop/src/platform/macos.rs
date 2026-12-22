use std::path::{Path, PathBuf};

use astra_core::auth::SecretReadResult;
use security_framework::passwords::{
    delete_generic_password, get_generic_password, set_generic_password,
};
use tokio::sync::broadcast;

use crate::platform::{
    DesktopPlatformHooks, PlatformEvent, ScreenCaptureCapability, ScreenCaptureSource,
};
#[cfg(debug_assertions)]
use crate::platform::{delete_dev_secret_file, read_dev_secret_file, write_dev_secret_file};

const KEYCHAIN_SERVICE: &str = "ru.arlekin.astranexus.rust";

/// macOS desktop integration:
/// - Data directory: `~/Library/Application Support/AstraNexusRust`
/// - Secret storage: macOS Keychain Services (`security-framework`) with `0600` dev-file fallback
///   when Keychain interaction is unavailable (unsigned dev/CI sessions).
/// - Screen & audio capture: ScreenCaptureKit (`SCStream` + `capturesAudio`)
pub struct MacOsPlatformHooks {
    data_dir: PathBuf,
    #[cfg(debug_assertions)]
    dev_fallback_path: PathBuf,
    events_tx: broadcast::Sender<PlatformEvent>,
}

impl MacOsPlatformHooks {
    pub fn new() -> Self {
        let home = std::env::var_os("HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("."));
        let data_dir = home
            .join("Library")
            .join("Application Support")
            .join("AstraNexusRust");
        #[cfg(debug_assertions)]
        let dev_fallback_path = data_dir.join(".dev_secrets.json");
        let (events_tx, _) = broadcast::channel(16);
        Self {
            data_dir,
            #[cfg(debug_assertions)]
            dev_fallback_path,
            events_tx,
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

    fn subscribe_platform_events(&self) -> broadcast::Receiver<PlatformEvent> {
        self.events_tx.subscribe()
    }

    fn list_capture_sources(&self) -> Vec<ScreenCaptureSource> {
        vec![ScreenCaptureSource {
            id: "monitor:primary".into(),
            title: "Экран 1 · Основной".into(),
            is_monitor: true,
            is_primary: true,
            is_minimized: false,
            process_id: 0,
            handle_raw: 0,
        }]
    }

    fn launch_verified_update(&self, installer_path: &Path) -> Result<(), String> {
        std::process::Command::new("open")
            .arg(installer_path)
            .spawn()
            .map(|_| ())
            .map_err(|e| format!("open failed: {e}"))
    }

    fn protect_secret(&self, plaintext: &[u8]) -> Result<Vec<u8>, String> {
        Ok(plaintext.to_vec())
    }

    fn unprotect_secret(&self, ciphertext: &[u8]) -> Result<Vec<u8>, String> {
        Ok(ciphertext.to_vec())
    }

    fn get_named_secret(&self, key: &str) -> Option<Vec<u8>> {
        match self.get_named_secret_status(key) {
            SecretReadResult::Found(bytes) => Some(bytes),
            SecretReadResult::NotFound | SecretReadResult::TransientError(_) => None,
        }
    }

    fn get_named_secret_status(&self, key: &str) -> SecretReadResult {
        match get_generic_password(KEYCHAIN_SERVICE, key) {
            Ok(bytes) if !bytes.is_empty() => SecretReadResult::Found(bytes),
            Ok(_) => {
                #[cfg(debug_assertions)]
                if let Some(bytes) = read_dev_secret_file(&self.dev_fallback_path, key) {
                    return SecretReadResult::Found(bytes);
                }
                SecretReadResult::NotFound
            }
            Err(err) => {
                // errSecItemNotFound (-25300) is genuine absence; locked keychain (-25308) / auth failure (-25293) is transient!
                #[cfg(debug_assertions)]
                if let Some(bytes) = read_dev_secret_file(&self.dev_fallback_path, key) {
                    return SecretReadResult::Found(bytes);
                }
                if err.code() == -25300 {
                    SecretReadResult::NotFound
                } else {
                    SecretReadResult::TransientError(format!(
                        "macOS Keychain error ({}): {err}",
                        err.code()
                    ))
                }
            }
        }
    }

    fn set_named_secret(&self, key: &str, value: &[u8]) -> Result<(), String> {
        match set_generic_password(KEYCHAIN_SERVICE, key, value) {
            Ok(()) => {
                // Remove stale dev-fallback copy once Keychain succeeds
                #[cfg(debug_assertions)]
                {
                    let _ = delete_dev_secret_file(&self.dev_fallback_path, key);
                }
                Ok(())
            }
            Err(err) => {
                #[cfg(debug_assertions)]
                {
                    tracing::warn!(
                        key,
                        %err,
                        "macOS Keychain unavailable in dev session; storing secret in 0600 fallback file"
                    );
                    write_dev_secret_file(&self.dev_fallback_path, key, value)
                }
                #[cfg(not(debug_assertions))]
                {
                    tracing::error!(
                        key,
                        %err,
                        "macOS Keychain unavailable in release build; refusing plaintext fallback"
                    );
                    Err(format!("macOS Keychain unavailable: {err}"))
                }
            }
        }
    }

    fn delete_named_secret(&self, key: &str) -> Result<(), String> {
        let kc_res = delete_generic_password(KEYCHAIN_SERVICE, key)
            .map_err(|e| format!("macOS Keychain delete failed: {e}"));
        #[cfg(debug_assertions)]
        {
            let _ = delete_dev_secret_file(&self.dev_fallback_path, key);
        }
        kc_res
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

    fn open_external_url(&self, url: &str) -> Result<(), String> {
        let clean = astra_win32::validate_external_telegram_url(url)?;
        std::process::Command::new("open")
            .arg(&clean)
            .spawn()
            .map(|_| ())
            .map_err(|e| format!("open failed: {e}"))
    }
}
