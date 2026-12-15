use std::path::{Path, PathBuf};

use astra_win32::dpapi;
use astra_win32::hotkeys::WindowsGlobalHotkeyHook;
use astra_win32::toast;
use astra_win32::tray::WindowsTrayController;
use astra_win32::wgc;
use astra_win32::{GlobalHotkeyEvent, HotkeyBindings, TrayCommand, parse_virtual_key_label};
use parking_lot::Mutex;
use tokio::sync::broadcast;

use crate::platform::{
    DesktopPlatformHooks, PlatformEvent, ScreenCaptureCapability, ScreenCaptureSource,
    delete_dev_secret_file, read_dev_secret_file, write_dev_secret_file,
};

/// Native Windows desktop integration powered by `crates/astra-win32`:
/// - DPAPI (`CryptProtectData` / `CryptUnprotectData`) + Mark-of-the-Web (`:Zone.Identifier`)
/// - System Tray (`tray-icon` + Show / Mute / Deafen / Quit menu + unread badge)
/// - Native Windows 10/11 Toast notifications (messages + `incomingCall` scenario)
/// - Global `WH_KEYBOARD_LL` Push-to-Talk + Mute/Deafen hotkeys over fullscreen games
/// - Windows Graphics Capture (WGC) + WASAPI Process Loopback (game-only audio capture)
pub struct WindowsPlatformHooks {
    data_dir: PathBuf,
    dpapi_store_path: PathBuf,
    dev_fallback_path: PathBuf,
    tray: Mutex<Option<WindowsTrayController>>,
    hotkey_hook: Mutex<Option<WindowsGlobalHotkeyHook>>,
    tray_bridge: Mutex<Option<std::thread::JoinHandle<()>>>,
    hotkey_bridge: Mutex<Option<std::thread::JoinHandle<()>>>,
    events_tx: broadcast::Sender<PlatformEvent>,
}

impl Drop for WindowsPlatformHooks {
    fn drop(&mut self) {
        if let Some(mut tray) = self.tray.lock().take() {
            tray.stop();
        }
        if let Some(mut hook) = self.hotkey_hook.lock().take() {
            hook.stop();
        }
        if let Some(h) = self.tray_bridge.lock().take() {
            let _ = h.join();
        }
        if let Some(h) = self.hotkey_bridge.lock().take() {
            let _ = h.join();
        }
    }
}

impl WindowsPlatformHooks {
    pub fn new() -> Self {
        let base = std::env::var_os("APPDATA")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("."));
        let data_dir = base.join("AstraNexusRust");
        let (events_tx, _) = broadcast::channel(64);

        let mut tray_bridge = None;
        let tray = match WindowsTrayController::create() {
            Ok((ctrl, rx)) => {
                let tx = events_tx.clone();
                tray_bridge = std::thread::Builder::new()
                    .name("astra-tray-bridge".into())
                    .spawn(move || {
                        while let Ok(cmd) = rx.recv() {
                            let ev = match cmd {
                                TrayCommand::ShowOrRestoreWindow => PlatformEvent::TrayShowWindow,
                                TrayCommand::ToggleMute => PlatformEvent::TrayToggleMute,
                                TrayCommand::ToggleDeafen => PlatformEvent::TrayToggleDeafen,
                                TrayCommand::Quit => PlatformEvent::TrayQuit,
                            };
                            let _ = tx.send(ev);
                        }
                    })
                    .ok();
                Some(ctrl)
            }
            Err(err) => {
                tracing::warn!(%err, "Windows system tray init skipped");
                None
            }
        };

        let mut hotkey_bridge = None;
        let hotkey_hook = match WindowsGlobalHotkeyHook::start(HotkeyBindings::default()) {
            Ok((hook, rx)) => {
                let tx = events_tx.clone();
                hotkey_bridge = std::thread::Builder::new()
                    .name("astra-hotkey-bridge".into())
                    .spawn(move || {
                        while let Ok(hk) = rx.recv() {
                            let ev = match hk {
                                GlobalHotkeyEvent::PushToTalk(down) => {
                                    PlatformEvent::PushToTalkPressed(down)
                                }
                                GlobalHotkeyEvent::ToggleMute => PlatformEvent::HotkeyToggleMute,
                                GlobalHotkeyEvent::ToggleDeafen => {
                                    PlatformEvent::HotkeyToggleDeafen
                                }
                            };
                            let _ = tx.send(ev);
                        }
                    })
                    .ok();
                Some(hook)
            }
            Err(err) => {
                tracing::warn!(%err, "Windows WH_KEYBOARD_LL hook init skipped");
                None
            }
        };

        Self {
            dpapi_store_path: data_dir.join("secrets.dpapi"),
            dev_fallback_path: data_dir.join(".dev_secrets.json"),
            data_dir,
            tray: Mutex::new(tray),
            hotkey_hook: Mutex::new(hotkey_hook),
            tray_bridge: Mutex::new(tray_bridge),
            hotkey_bridge: Mutex::new(hotkey_bridge),
            events_tx,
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
            backend_name: "Windows Graphics Capture + WASAPI Process Loopback",
            supports_system_audio_loopback: true,
            supports_per_window_capture: true,
        }
    }

    fn subscribe_platform_events(&self) -> broadcast::Receiver<PlatformEvent> {
        self.events_tx.subscribe()
    }

    fn list_capture_sources(&self) -> Vec<ScreenCaptureSource> {
        wgc::list_all_capture_sources()
            .into_iter()
            .map(|s| ScreenCaptureSource {
                id: s.id,
                title: s.title,
                is_monitor: s.is_monitor,
                process_id: s.process_id,
                handle_raw: s.hwnd_raw,
            })
            .collect()
    }

    fn launch_verified_update(&self, installer_path: &Path) -> Result<(), String> {
        std::process::Command::new(installer_path)
            .spawn()
            .map(|_| ())
            .map_err(|e| format!("Не удалось запустить установщик: {e}"))
    }

    fn protect_secret(&self, plaintext: &[u8]) -> Result<Vec<u8>, String> {
        dpapi::protect_bytes(plaintext)
    }

    fn unprotect_secret(&self, ciphertext: &[u8]) -> Result<Vec<u8>, String> {
        dpapi::unprotect_bytes(ciphertext)
    }

    fn get_named_secret(&self, key: &str) -> Option<Vec<u8>> {
        dpapi::get_dpapi_map_secret(&self.dpapi_store_path, key)
            .or_else(|| read_dev_secret_file(&self.dev_fallback_path, key))
    }

    fn set_named_secret(&self, key: &str, value: &[u8]) -> Result<(), String> {
        match dpapi::set_dpapi_map_secret(&self.dpapi_store_path, key, value) {
            Ok(()) => {
                let _ = delete_dev_secret_file(&self.dev_fallback_path, key);
                Ok(())
            }
            Err(err) => {
                tracing::warn!(key, %err, "DPAPI unavailable; falling back to local dev secret file");
                write_dev_secret_file(&self.dev_fallback_path, key, value)
            }
        }
    }

    fn delete_named_secret(&self, key: &str) -> Result<(), String> {
        let _ = dpapi::delete_dpapi_map_secret(&self.dpapi_store_path, key);
        delete_dev_secret_file(&self.dev_fallback_path, key)
    }

    fn apply_download_security_mark(&self, file_path: &Path) -> Result<(), String> {
        dpapi::apply_mark_of_the_web(file_path)
    }

    fn set_tray_unread_count(&self, unread: u32) {
        if let Some(ref tray) = *self.tray.lock() {
            tray.set_unread_count(unread);
        }
    }

    fn set_push_to_talk_hotkey(&self, key_label: Option<&str>) -> Result<(), String> {
        let ptt_vk = key_label.and_then(parse_virtual_key_label);
        if let Some(ref hook) = *self.hotkey_hook.lock() {
            hook.update_bindings(HotkeyBindings {
                ptt_vk,
                ..HotkeyBindings::default()
            });
        }
        Ok(())
    }

    fn show_desktop_notification(&self, title: &str, body: &str) {
        if let Err(err) = toast::show_message_toast(title, body) {
            tracing::debug!(%err, title, "Windows Toast fallback log");
        }
    }
}
