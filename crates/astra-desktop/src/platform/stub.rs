use std::path::{Path, PathBuf};

use tokio::sync::broadcast;

use crate::platform::{
    DesktopPlatformHooks, PlatformEvent, ScreenCaptureCapability, ScreenCaptureSource,
    delete_dev_secret_file, read_dev_secret_file, write_dev_secret_file,
};

#[allow(dead_code)]
pub struct StubPlatformHooks {
    data_dir: PathBuf,
    dev_fallback_path: PathBuf,
    events_tx: broadcast::Sender<PlatformEvent>,
}

#[allow(dead_code)]
impl StubPlatformHooks {
    pub fn new() -> Self {
        let base = std::env::var_os("XDG_DATA_HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("."));
        let data_dir = base.join("astra-nexus-rust");
        let dev_fallback_path = data_dir.join(".dev_secrets.json");
        let (events_tx, _) = broadcast::channel(16);
        Self {
            data_dir,
            dev_fallback_path,
            events_tx,
        }
    }
}

impl DesktopPlatformHooks for StubPlatformHooks {
    fn platform_name(&self) -> &'static str {
        "Desktop (Fallback)"
    }

    fn app_data_dir(&self) -> PathBuf {
        self.data_dir.clone()
    }

    fn screen_capture_capability(&self) -> ScreenCaptureCapability {
        ScreenCaptureCapability {
            backend_name: "Stub Capture",
            supports_system_audio_loopback: true,
            supports_per_window_capture: false,
        }
    }

    fn subscribe_platform_events(&self) -> broadcast::Receiver<PlatformEvent> {
        self.events_tx.subscribe()
    }

    fn list_capture_sources(&self) -> Vec<ScreenCaptureSource> {
        Vec::new()
    }

    fn launch_verified_update(&self, _installer_path: &Path) -> Result<(), String> {
        Err("Запуск установщика доступен на Windows/macOS".into())
    }

    fn protect_secret(&self, plaintext: &[u8]) -> Result<Vec<u8>, String> {
        Ok(plaintext.to_vec())
    }

    fn unprotect_secret(&self, ciphertext: &[u8]) -> Result<Vec<u8>, String> {
        Ok(ciphertext.to_vec())
    }

    fn get_named_secret(&self, key: &str) -> Option<Vec<u8>> {
        read_dev_secret_file(&self.dev_fallback_path, key)
    }

    fn set_named_secret(&self, key: &str, value: &[u8]) -> Result<(), String> {
        write_dev_secret_file(&self.dev_fallback_path, key, value)
    }

    fn delete_named_secret(&self, key: &str) -> Result<(), String> {
        delete_dev_secret_file(&self.dev_fallback_path, key)
    }

    fn apply_download_security_mark(&self, _file_path: &Path) -> Result<(), String> {
        Ok(())
    }

    fn set_tray_unread_count(&self, _unread: u32) {}

    fn set_push_to_talk_hotkey(&self, _key_label: Option<&str>) -> Result<(), String> {
        Ok(())
    }

    fn show_desktop_notification(&self, title: &str, body: &str) {
        tracing::info!(title, body, "Desktop notification (stub)");
    }

    fn open_external_url(&self, url: &str) -> Result<(), String> {
        let _ = astra_win32::validate_external_telegram_url(url)?;
        Err("Открытие ссылок Telegram поддерживается на Windows/macOS".into())
    }
}
