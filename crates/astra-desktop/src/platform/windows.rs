use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc::RecvTimeoutError;
use std::time::{Duration, Instant};

use astra_core::auth::SecretReadResult;
use astra_win32::dpapi;
use astra_win32::hotkeys::WindowsGlobalHotkeyHook;
use astra_win32::network::{
    DEFAULT_NETWORK_CHANGE_DEBOUNCE, NetworkChangeDebouncer, WindowsNetworkChangeWatcher,
};
use astra_win32::toast;
use astra_win32::tray::WindowsTrayController;
use astra_win32::wgc;
use astra_win32::{GlobalHotkeyEvent, HotkeyBindings, TrayCommand, parse_virtual_key_label};
use parking_lot::Mutex;
use tokio::sync::broadcast;

#[cfg(debug_assertions)]
use crate::platform::delete_dev_secret_file;
use crate::platform::{
    DesktopPlatformHooks, PlatformEvent, ScreenCaptureCapability, ScreenCaptureRawFrame,
    ScreenCaptureSource, ScreenCaptureSourcePreview, WINDOWS_PORTABLE_UPDATE_SCRIPT,
    WINDOWS_SETUP_SILENT_UPDATE_ARGS, build_windows_self_update_raw_arg,
    delete_encrypted_secret_map, is_windows_setup_installer, read_encrypted_secret_map_status,
    save_encrypted_secret_map_with_optional_dev_fallback, verify_windows_pe_executable,
};

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;

/// Native Windows desktop integration powered by `crates/astra-win32`:
/// - DPAPI (`CryptProtectData` / `CryptUnprotectData`) + Mark-of-the-Web (`:Zone.Identifier`)
/// - System Tray (`tray-icon` + Show / Mute / Deafen / Quit menu + unread badge)
/// - Native Windows 10/11 Toast notifications (messages + `incomingCall` scenario)
/// - Global `WH_KEYBOARD_LL` Push-to-Talk + Mute/Deafen hotkeys over fullscreen games
/// - Windows Graphics Capture (WGC) + WASAPI Process Loopback (game-only audio capture)
pub struct WindowsPlatformHooks {
    data_dir: PathBuf,
    dpapi_store_path: PathBuf,
    #[cfg(debug_assertions)]
    dev_fallback_path: PathBuf,
    tray: Mutex<Option<WindowsTrayController>>,
    hotkey_hook: Mutex<Option<WindowsGlobalHotkeyHook>>,
    network_watcher: Mutex<Option<WindowsNetworkChangeWatcher>>,
    tray_bridge: Mutex<Option<std::thread::JoinHandle<()>>>,
    hotkey_bridge: Mutex<Option<std::thread::JoinHandle<()>>>,
    network_bridge: Mutex<Option<std::thread::JoinHandle<()>>>,
    events_tx: broadcast::Sender<PlatformEvent>,
}

impl Drop for WindowsPlatformHooks {
    fn drop(&mut self) {
        self.stop_tray_and_hotkeys();
    }
}

impl WindowsPlatformHooks {
    fn stop_tray_and_hotkeys(&self) {
        if let Some(mut tray) = self.tray.lock().take() {
            tray.stop();
        }
        if let Some(mut hook) = self.hotkey_hook.lock().take() {
            hook.stop();
        }
        if let Some(mut watcher) = self.network_watcher.lock().take() {
            watcher.stop();
        }
        if let Some(h) = self.tray_bridge.lock().take() {
            let _ = h.join();
        }
        if let Some(h) = self.hotkey_bridge.lock().take() {
            let _ = h.join();
        }
        if let Some(h) = self.network_bridge.lock().take() {
            let _ = h.join();
        }
    }

    pub fn new() -> Self {
        let _ = toast::ensure_aumid_registered();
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
        let hotkey_hook = match WindowsGlobalHotkeyHook::start(HotkeyBindings {
            ptt_vk: None,
            ..HotkeyBindings::default()
        }) {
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

        let mut network_bridge = None;
        let network_watcher = match WindowsNetworkChangeWatcher::start() {
            Ok((watcher, rx)) => {
                let tx = events_tx.clone();
                network_bridge = std::thread::Builder::new()
                    .name("astra-network-bridge".into())
                    .spawn(move || {
                        let mut debouncer =
                            NetworkChangeDebouncer::new(DEFAULT_NETWORK_CHANGE_DEBOUNCE);
                        while rx.recv().is_ok() {
                            // Coalesce multi-step Windows link/DHCP notifications (and exit at once
                            // if the watcher channel closes on shutdown).
                            let settle_deadline = Instant::now() + Duration::from_millis(250);
                            loop {
                                let wait =
                                    settle_deadline.saturating_duration_since(Instant::now());
                                if wait.is_zero() {
                                    break;
                                }
                                match rx.recv_timeout(wait) {
                                    Ok(()) => continue,
                                    Err(RecvTimeoutError::Timeout) => break,
                                    Err(RecvTimeoutError::Disconnected) => return,
                                }
                            }
                            if debouncer.should_emit(Instant::now()) {
                                let _ = tx.send(PlatformEvent::NetworkChanged);
                            }
                        }
                    })
                    .ok();
                Some(watcher)
            }
            Err(err) => {
                tracing::warn!(%err, "Windows IP interface change watcher skipped");
                None
            }
        };

        Self {
            dpapi_store_path: data_dir.join("secrets.dpapi"),
            #[cfg(debug_assertions)]
            dev_fallback_path: data_dir.join(".dev_secrets.json"),
            data_dir,
            tray: Mutex::new(tray),
            hotkey_hook: Mutex::new(hotkey_hook),
            network_watcher: Mutex::new(network_watcher),
            tray_bridge: Mutex::new(tray_bridge),
            hotkey_bridge: Mutex::new(hotkey_bridge),
            network_bridge: Mutex::new(network_bridge),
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
                is_primary: s.is_primary,
                is_minimized: s.is_minimized,
                process_id: s.process_id,
                handle_raw: s.hwnd_raw,
            })
            .collect()
    }

    fn capture_source_preview(&self, source: &ScreenCaptureSource) -> ScreenCaptureSourcePreview {
        let snap = wgc::capture_source_preview_bgra(source.is_monitor, source.handle_raw);
        ScreenCaptureSourcePreview {
            thumbnail: snap.thumbnail.map(|f| ScreenCaptureRawFrame {
                width: f.width,
                height: f.height,
                bgra: f.bgra,
            }),
            icon: snap.icon.map(|f| ScreenCaptureRawFrame {
                width: f.width,
                height: f.height,
                bgra: f.bgra,
            }),
        }
    }

    fn detect_install_mode(&self) -> astra_core::updater::InstallMode {
        let (reg_mode, reg_dirs) = astra_win32::registry::query_installer_registry_hints();
        let exe_path = std::env::current_exe().ok();
        astra_core::updater::detect_install_mode_for_exe(exe_path.as_deref(), reg_mode, reg_dirs)
    }

    fn validate_verified_update(&self, installer_path: &Path) -> Result<(), String> {
        verify_windows_pe_executable(installer_path)?;
        if !is_windows_setup_installer(installer_path) {
            let current_exe = std::env::current_exe()
                .map_err(|e| format!("Не удалось определить путь текущего .exe: {e}"))?;
            build_windows_self_update_raw_arg(
                &std::env::temp_dir().join("astra_update_probe.cmd"),
                std::process::id(),
                &current_exe,
                installer_path,
            )?;
        }
        Ok(())
    }

    fn launch_verified_update(&self, installer_path: &Path) -> Result<(), String> {
        verify_windows_pe_executable(installer_path)?;

        // Dedicated Setup installers handle replacing installed files on their own.
        if is_windows_setup_installer(installer_path) {
            Command::new(installer_path)
                .args(WINDOWS_SETUP_SILENT_UPDATE_ARGS)
                .spawn()
                .map_err(|e| format!("Не удалось запустить установщик: {e}"))?;
            self.stop_tray_and_hotkeys();
            return Ok(());
        }

        // Portable build self-replacement: spawn a hidden temporary `.cmd` script that waits for
        // our PID to exit cleanly (via GPUI `cx.quit()`), swaps the verified `.exe` over
        // `current_exe()`, relaunches it, and deletes itself.
        let pid = std::process::id();
        let current_exe = std::env::current_exe()
            .map_err(|e| format!("Не удалось определить путь текущего .exe: {e}"))?;
        let script_path = std::env::temp_dir().join(format!(
            "astra_update_{pid}_{}.cmd",
            uuid::Uuid::new_v4().simple()
        ));
        let raw_arg =
            build_windows_self_update_raw_arg(&script_path, pid, &current_exe, installer_path)?;

        std::fs::write(&script_path, WINDOWS_PORTABLE_UPDATE_SCRIPT.as_bytes())
            .map_err(|e| format!("Не удалось создать временный скрипт обновления: {e}"))?;

        let comspec = std::env::var_os("ComSpec").unwrap_or_else(|| "cmd.exe".into());
        let mut cmd = Command::new(comspec);
        cmd.arg("/D")
            .arg("/S")
            .arg("/C")
            .raw_arg(&raw_arg)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP);

        if let Err(err) = cmd.spawn() {
            let _ = std::fs::remove_file(&script_path);
            return Err(format!("Не удалось запустить скрипт самообновления: {err}"));
        }

        self.stop_tray_and_hotkeys();
        Ok(())
    }

    fn protect_secret(&self, plaintext: &[u8]) -> Result<Vec<u8>, String> {
        dpapi::protect_bytes(plaintext)
    }

    fn unprotect_secret(&self, ciphertext: &[u8]) -> Result<Vec<u8>, String> {
        dpapi::unprotect_bytes(ciphertext)
    }

    fn get_named_secret(&self, key: &str) -> Option<Vec<u8>> {
        match self.get_named_secret_status(key) {
            SecretReadResult::Found(bytes) => Some(bytes),
            SecretReadResult::NotFound | SecretReadResult::TransientError(_) => None,
        }
    }

    fn get_named_secret_status(&self, key: &str) -> SecretReadResult {
        #[cfg(debug_assertions)]
        let dev_fallback = Some(self.dev_fallback_path.as_path());
        #[cfg(not(debug_assertions))]
        let dev_fallback = None;
        read_encrypted_secret_map_status(
            &self.dpapi_store_path,
            dev_fallback,
            key,
            dpapi::unprotect_bytes,
        )
    }

    fn set_named_secret(&self, key: &str, value: &[u8]) -> Result<(), String> {
        #[cfg(debug_assertions)]
        let dev_fallback = Some(self.dev_fallback_path.as_path());
        #[cfg(not(debug_assertions))]
        let dev_fallback = None;
        save_encrypted_secret_map_with_optional_dev_fallback(
            &self.dpapi_store_path,
            dev_fallback,
            key,
            value,
            dpapi::protect_bytes,
        )
    }

    fn delete_named_secret(&self, key: &str) -> Result<(), String> {
        let store_res = delete_encrypted_secret_map(&self.dpapi_store_path, key);
        #[cfg(debug_assertions)]
        {
            let _ = delete_dev_secret_file(&self.dev_fallback_path, key);
        }
        store_res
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
        let ptt_vk = match key_label {
            Some(raw) => Some(
                parse_virtual_key_label(raw)
                    .ok_or_else(|| format!("Неподдерживаемая клавиша Push-to-Talk: {raw}"))?,
            ),
            None => None,
        };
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

    fn show_incoming_call_notification(&self, caller_name: &str, with_video: bool) {
        if let Err(err) = toast::show_incoming_call_toast(caller_name, with_video) {
            tracing::debug!(%err, caller_name, "Windows incoming call Toast fallback log");
            let label = if with_video {
                "Входящий видеозвонок"
            } else {
                "Входящий аудиозвонок"
            };
            self.show_desktop_notification(caller_name, label);
        }
    }

    fn dismiss_incoming_call_notification(&self) {
        if let Err(err) = toast::dismiss_incoming_call_toast() {
            tracing::debug!(%err, "Windows incoming call Toast dismiss log");
        }
    }

    fn is_app_window_focused(&self) -> Option<bool> {
        Some(astra_win32::single_instance::is_current_process_window_foreground_and_visible())
    }

    fn open_external_url(&self, url: &str) -> Result<(), String> {
        astra_win32::open_external_url(url)
    }
}
