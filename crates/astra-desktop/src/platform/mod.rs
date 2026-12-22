use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
#[cfg(any(
    target_os = "windows",
    not(target_os = "macos"),
    debug_assertions,
    test
))]
use std::sync::atomic::{AtomicU64, Ordering};

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
#[cfg(any(
    target_os = "windows",
    not(target_os = "macos"),
    debug_assertions,
    test
))]
use parking_lot::Mutex;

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
    pub is_primary: bool,
    pub is_minimized: bool,
    pub process_id: u32,
    pub handle_raw: isize,
}

#[derive(Debug, Clone)]
pub struct ScreenCaptureRawFrame {
    pub width: u32,
    pub height: u32,
    pub bgra: Vec<u8>,
}

#[derive(Debug, Clone, Default)]
pub struct ScreenCaptureSourcePreview {
    pub thumbnail: Option<ScreenCaptureRawFrame>,
    pub icon: Option<ScreenCaptureRawFrame>,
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
    NetworkChanged,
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

    /// Captures a lightweight one-shot BGRA preview thumbnail (and optional window icon) for `source`.
    fn capture_source_preview(&self, _source: &ScreenCaptureSource) -> ScreenCaptureSourcePreview {
        ScreenCaptureSourcePreview::default()
    }

    /// Detects whether this build was installed via Setup installer or runs as Portable.
    fn detect_install_mode(&self) -> astra_core::updater::InstallMode {
        astra_core::updater::detect_install_mode_for_exe(
            std::env::current_exe().ok().as_deref(),
            None,
            Vec::new(),
        )
    }

    /// Validates update artifact & launch preconditions before stopping active calls/DB handles.
    fn validate_verified_update(&self, _installer_path: &Path) -> Result<(), String> {
        Ok(())
    }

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

    /// Displays an incoming call OS notification, falling back to a standard notification.
    fn show_incoming_call_notification(&self, caller_name: &str, with_video: bool) {
        let label = if with_video {
            "Входящий видеозвонок"
        } else {
            "Входящий аудиозвонок"
        };
        self.show_desktop_notification(caller_name, label);
    }

    /// Dismisses any lingering incoming-call OS notification from the notification center/history.
    fn dismiss_incoming_call_notification(&self) {}

    /// Returns `Some(true)` when this app's window is actively focused, visible, and not minimized.
    fn is_app_window_focused(&self) -> Option<bool> {
        None
    }

    /// Opens an allow-listed external Telegram URL (`https://t.me/...` or `tg://proxy?...`).
    fn open_external_url(&self, url: &str) -> Result<(), String>;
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

#[cfg(any(
    target_os = "windows",
    not(target_os = "macos"),
    debug_assertions,
    test
))]
static SECRET_STORE_IO_LOCK: Mutex<()> = Mutex::new(());
#[cfg(any(
    target_os = "windows",
    not(target_os = "macos"),
    debug_assertions,
    test
))]
static SECRET_TMP_SEQ: AtomicU64 = AtomicU64::new(0);

#[cfg(any(
    target_os = "windows",
    not(target_os = "macos"),
    debug_assertions,
    test
))]
fn unique_secret_tmp_path(path: &Path) -> PathBuf {
    let pid = std::process::id();
    let ts_nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let seq = SECRET_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("secrets");
    path.with_file_name(format!("{file_name}.{pid}.{ts_nanos}.{seq}.tmp"))
}

/// Shared 0600-permission atomic JSON dev-fallback store used only in debug builds or non-Windows/
/// non-macOS test environments when OS Keychain/DPAPI is unavailable.
#[cfg(any(
    not(any(target_os = "windows", target_os = "macos")),
    all(target_os = "macos", debug_assertions),
    test
))]
pub(crate) fn read_dev_secret_file(path: &Path, key: &str) -> Option<Vec<u8>> {
    let raw = {
        let _guard = SECRET_STORE_IO_LOCK.lock();
        std::fs::read_to_string(path).ok()?
    };
    let map: HashMap<String, String> = serde_json::from_str(&raw).ok()?;
    let b64 = map.get(key)?;
    BASE64.decode(b64.as_bytes()).ok()
}

#[cfg(any(
    not(any(target_os = "windows", target_os = "macos")),
    debug_assertions,
    test
))]
pub(crate) fn write_dev_secret_file(path: &Path, key: &str, value: &[u8]) -> Result<(), String> {
    let _guard = SECRET_STORE_IO_LOCK.lock();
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

#[cfg(any(
    not(any(target_os = "windows", target_os = "macos")),
    debug_assertions,
    test
))]
pub(crate) fn delete_dev_secret_file(path: &Path, key: &str) -> Result<(), String> {
    let _guard = SECRET_STORE_IO_LOCK.lock();
    let Ok(raw) = std::fs::read_to_string(path) else {
        return Ok(());
    };
    let mut map: HashMap<String, String> = serde_json::from_str(&raw).unwrap_or_default();
    if map.remove(key).is_some() {
        atomic_write_private_json(path, &map)?;
    }
    Ok(())
}

#[cfg(any(
    target_os = "windows",
    not(target_os = "macos"),
    debug_assertions,
    test
))]
fn atomic_write_private_json(path: &Path, map: &HashMap<String, String>) -> Result<(), String> {
    let serialized = serde_json::to_string_pretty(map).map_err(|e| e.to_string())?;
    let tmp = unique_secret_tmp_path(path);
    if let Err(err) = std::fs::write(&tmp, serialized.as_bytes()) {
        let _ = std::fs::remove_file(&tmp);
        return Err(err.to_string());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600));
    }
    if let Err(err) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(err.to_string());
    }
    Ok(())
}

#[cfg(any(all(target_os = "windows", debug_assertions), test))]
fn read_dev_secret_file_status(path: &Path, key: &str) -> SecretReadResult {
    let raw_res = {
        let _guard = SECRET_STORE_IO_LOCK.lock();
        std::fs::read_to_string(path)
    };
    let raw = match raw_res {
        Ok(raw) => raw,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return SecretReadResult::NotFound;
        }
        Err(err) => {
            return SecretReadResult::TransientError(format!(
                "failed to read dev secret file: {err}"
            ));
        }
    };
    let map: HashMap<String, String> = match serde_json::from_str(&raw) {
        Ok(map) => map,
        Err(err) => {
            return SecretReadResult::TransientError(format!(
                "failed to parse dev secret file: {err}"
            ));
        }
    };
    let Some(b64) = map.get(key) else {
        return SecretReadResult::NotFound;
    };
    match BASE64.decode(b64.as_bytes()) {
        Ok(bytes) => SecretReadResult::Found(bytes),
        Err(err) => {
            SecretReadResult::TransientError(format!("failed to decode dev secret entry: {err}"))
        }
    }
}

#[cfg(any(target_os = "windows", test))]
pub(crate) fn read_encrypted_secret_map_status<F>(
    store_path: &Path,
    dev_fallback_path: Option<&Path>,
    key: &str,
    unprotect: F,
) -> SecretReadResult
where
    F: FnOnce(&[u8]) -> Result<Vec<u8>, String>,
{
    let raw_res = {
        let _guard = SECRET_STORE_IO_LOCK.lock();
        std::fs::read_to_string(store_path)
    };
    match raw_res {
        Ok(raw) => {
            let map: HashMap<String, String> = match serde_json::from_str(&raw) {
                Ok(map) => map,
                Err(err) => {
                    return SecretReadResult::TransientError(format!(
                        "failed to parse DPAPI secret store: {err}"
                    ));
                }
            };
            if let Some(b64) = map.get(key) {
                let cipher = match BASE64.decode(b64.as_bytes()) {
                    Ok(bytes) => bytes,
                    Err(err) => {
                        return SecretReadResult::TransientError(format!(
                            "failed to decode DPAPI secret entry: {err}"
                        ));
                    }
                };
                return match unprotect(&cipher) {
                    Ok(plain) => SecretReadResult::Found(plain),
                    Err(err) => {
                        SecretReadResult::TransientError(format!("DPAPI unprotect failed: {err}"))
                    }
                };
            }
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => {
            return SecretReadResult::TransientError(format!(
                "failed to read DPAPI secret store: {err}"
            ));
        }
    }
    #[cfg(any(all(target_os = "windows", debug_assertions), test))]
    if let Some(dev_path) = dev_fallback_path {
        return read_dev_secret_file_status(dev_path, key);
    }
    #[cfg(not(any(all(target_os = "windows", debug_assertions), test)))]
    let _ = dev_fallback_path;
    SecretReadResult::NotFound
}

#[cfg(any(target_os = "windows", test))]
pub(crate) fn write_encrypted_secret_map<F>(
    store_path: &Path,
    key: &str,
    value: &[u8],
    protect: F,
) -> Result<(), String>
where
    F: FnOnce(&[u8]) -> Result<Vec<u8>, String>,
{
    let cipher = protect(value)?;
    let _guard = SECRET_STORE_IO_LOCK.lock();
    if let Some(parent) = store_path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let mut map: HashMap<String, String> = match std::fs::read_to_string(store_path) {
        Ok(raw) => serde_json::from_str(&raw)
            .map_err(|e| format!("failed to parse DPAPI secret store: {e}"))?,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => HashMap::new(),
        Err(err) => return Err(format!("failed to read DPAPI secret store: {err}")),
    };
    map.insert(key.to_string(), BASE64.encode(cipher));
    atomic_write_private_json(store_path, &map)
}

#[cfg(any(target_os = "windows", test))]
pub(crate) fn delete_encrypted_secret_map(store_path: &Path, key: &str) -> Result<(), String> {
    let _guard = SECRET_STORE_IO_LOCK.lock();
    let raw = match std::fs::read_to_string(store_path) {
        Ok(raw) => raw,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(format!("failed to read DPAPI secret store: {err}")),
    };
    let mut map: HashMap<String, String> = serde_json::from_str(&raw)
        .map_err(|e| format!("failed to parse DPAPI secret store: {e}"))?;
    if map.remove(key).is_some() {
        atomic_write_private_json(store_path, &map)?;
    }
    Ok(())
}

#[cfg(any(target_os = "windows", test))]
pub(crate) fn save_encrypted_secret_map_with_optional_dev_fallback<F>(
    store_path: &Path,
    dev_fallback_path: Option<&Path>,
    key: &str,
    value: &[u8],
    protect: F,
) -> Result<(), String>
where
    F: FnOnce(&[u8]) -> Result<Vec<u8>, String>,
{
    match write_encrypted_secret_map(store_path, key, value, protect) {
        Ok(()) => {
            #[cfg(any(all(target_os = "windows", debug_assertions), test))]
            if let Some(dev_path) = dev_fallback_path {
                let _ = delete_dev_secret_file(dev_path, key);
            }
            #[cfg(not(any(all(target_os = "windows", debug_assertions), test)))]
            let _ = dev_fallback_path;
            Ok(())
        }
        Err(err) => {
            #[cfg(any(all(target_os = "windows", debug_assertions), test))]
            {
                if let Some(dev_path) = dev_fallback_path {
                    tracing::warn!(
                        key,
                        %err,
                        "DPAPI unavailable in debug build; falling back to local dev secret file"
                    );
                    return write_dev_secret_file(dev_path, key, value);
                }
                Err(format!(
                    "DPAPI secret storage failed (plaintext fallback disabled): {err}"
                ))
            }
            #[cfg(not(any(all(target_os = "windows", debug_assertions), test)))]
            {
                let _ = dev_fallback_path;
                tracing::error!(
                    key,
                    %err,
                    "DPAPI secret storage failed in release build; refusing plaintext fallback"
                );
                Err(format!("DPAPI secret storage failed: {err}"))
            }
        }
    }
}

#[cfg(any(target_os = "windows", test))]
pub(crate) const WINDOWS_PORTABLE_UPDATE_SCRIPT: &str = concat!(
    "@echo off\r\n",
    "setlocal DisableDelayedExpansion\r\n",
    "chcp 65001 >nul 2>&1\r\n",
    "\r\n",
    "set \"OLD_PID=%~1\"\r\n",
    "set \"TARGET=%~2\"\r\n",
    "set \"SOURCE=%~3\"\r\n",
    "set \"STAGING=%~2.new\"\r\n",
    "set \"BACKUP=%~2.bak\"\r\n",
    "\r\n",
    "if \"%OLD_PID%\"==\"\" goto :cleanup\r\n",
    "if \"%TARGET%\"==\"\" goto :cleanup\r\n",
    "if \"%SOURCE%\"==\"\" goto :cleanup\r\n",
    "if not exist \"%SOURCE%\" goto :cleanup\r\n",
    "\r\n",
    "set /a WAIT_TRIES=0\r\n",
    ":wait_pid\r\n",
    "tasklist /FI \"PID eq %OLD_PID%\" /FO CSV /NH 2>nul | find \",\"\"%OLD_PID%\"\",\" >nul\r\n",
    "if errorlevel 1 goto :replace_init\r\n",
    "set /a WAIT_TRIES+=1\r\n",
    "if %WAIT_TRIES% GEQ 30 goto :replace_init\r\n",
    "ping -n 2 127.0.0.1 >nul 2>&1\r\n",
    "goto :wait_pid\r\n",
    "\r\n",
    ":replace_init\r\n",
    "set \"MOVED_TO_BACKUP=0\"\r\n",
    "set /a COPY_TRIES=0\r\n",
    ":try_replace\r\n",
    "if exist \"%STAGING%\" del /F /Q \"%STAGING%\" >nul 2>&1\r\n",
    "copy /B /Y \"%SOURCE%\" \"%STAGING%\" >nul 2>&1\r\n",
    "if errorlevel 1 goto :cleanup_staging_and_retry\r\n",
    "if not exist \"%STAGING%\" goto :cleanup_staging_and_retry\r\n",
    "if \"%MOVED_TO_BACKUP%\"==\"0\" if exist \"%BACKUP%\" del /F /Q \"%BACKUP%\" >nul 2>&1\r\n",
    "if \"%MOVED_TO_BACKUP%\"==\"0\" if exist \"%TARGET%\" move /Y \"%TARGET%\" \"%BACKUP%\" >nul 2>&1\r\n",
    "if exist \"%TARGET%\" goto :cleanup_staging_and_retry\r\n",
    "if exist \"%BACKUP%\" set \"MOVED_TO_BACKUP=1\"\r\n",
    "move /Y \"%STAGING%\" \"%TARGET%\" >nul 2>&1\r\n",
    "if errorlevel 1 goto :restore_and_retry\r\n",
    "if not exist \"%TARGET%\" goto :restore_and_retry\r\n",
    "del /F /Q \"%SOURCE%\" >nul 2>&1\r\n",
    "del /F /Q \"%BACKUP%\" >nul 2>&1\r\n",
    "cd /D \"%~dp2\" >nul 2>&1\r\n",
    "start \"\" \"%TARGET%\"\r\n",
    "goto :cleanup\r\n",
    "\r\n",
    ":restore_and_retry\r\n",
    "if \"%MOVED_TO_BACKUP%\"==\"1\" if exist \"%BACKUP%\" if exist \"%TARGET%\" del /F /Q \"%TARGET%\" >nul 2>&1\r\n",
    "if \"%MOVED_TO_BACKUP%\"==\"1\" if exist \"%BACKUP%\" if not exist \"%TARGET%\" move /Y \"%BACKUP%\" \"%TARGET%\" >nul 2>&1\r\n",
    "if \"%MOVED_TO_BACKUP%\"==\"1\" if exist \"%TARGET%\" if not exist \"%BACKUP%\" set \"MOVED_TO_BACKUP=0\"\r\n",
    ":cleanup_staging_and_retry\r\n",
    "if exist \"%STAGING%\" del /F /Q \"%STAGING%\" >nul 2>&1\r\n",
    ":retry_replace\r\n",
    "set /a COPY_TRIES+=1\r\n",
    "if %COPY_TRIES% GEQ 20 goto :fallback_launch\r\n",
    "ping -n 2 127.0.0.1 >nul 2>&1\r\n",
    "goto :try_replace\r\n",
    "\r\n",
    ":fallback_launch\r\n",
    "if exist \"%STAGING%\" del /F /Q \"%STAGING%\" >nul 2>&1\r\n",
    "if \"%MOVED_TO_BACKUP%\"==\"1\" if exist \"%BACKUP%\" if exist \"%TARGET%\" del /F /Q \"%TARGET%\" >nul 2>&1\r\n",
    "if \"%MOVED_TO_BACKUP%\"==\"1\" if exist \"%BACKUP%\" if not exist \"%TARGET%\" move /Y \"%BACKUP%\" \"%TARGET%\" >nul 2>&1\r\n",
    "if exist \"%SOURCE%\" start \"\" \"%SOURCE%\"\r\n",
    ":cleanup\r\n",
    "(goto) 2>nul & del /F /Q \"%~f0\" >nul 2>&1\r\n",
);

#[cfg(any(target_os = "windows", test))]
pub(crate) const WINDOWS_SETUP_SILENT_UPDATE_ARGS: &[&str] = &[
    "/VERYSILENT",
    "/NORESTART",
    "/CLOSEAPPLICATIONS",
    "/RELAUNCH",
];

#[cfg(any(target_os = "windows", test))]
pub(crate) fn is_windows_setup_installer(path: &Path) -> bool {
    path.file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|name| name.to_ascii_lowercase().starts_with("astranexus-setup-"))
}

#[cfg(any(target_os = "windows", test))]
pub(crate) fn verify_windows_pe_executable(path: &Path) -> Result<(), String> {
    use std::io::Read;

    if !path.is_file() {
        return Err(format!("Файл обновления не найден: {}", path.display()));
    }
    if !path
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("exe"))
    {
        return Err(format!(
            "Файл обновления не является .exe: {}",
            path.display()
        ));
    }
    let mut file = std::fs::File::open(path)
        .map_err(|e| format!("Не удалось открыть файл обновления: {e}"))?;
    let mut magic = [0u8; 2];
    file.read_exact(&mut magic)
        .map_err(|e| format!("Не удалось прочитать заголовок PE: {e}"))?;
    if &magic != b"MZ" {
        return Err("Файл обновления не имеет валидного заголовка PE (MZ)".to_string());
    }
    Ok(())
}

#[cfg(any(target_os = "windows", test))]
pub(crate) fn sanitize_windows_cmd_path(path: &Path) -> Result<String, String> {
    let raw = path
        .to_str()
        .ok_or_else(|| "Путь к файлу обновления содержит недопустимый UTF-8".to_string())?;
    let clean = if let Some(unc) = raw.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{unc}")
    } else {
        raw.strip_prefix(r"\\?\").unwrap_or(raw).to_string()
    };
    if clean.is_empty()
        || clean.contains('"')
        || clean.contains('%')
        || clean.contains('\r')
        || clean.contains('\n')
        || clean.contains('\0')
    {
        return Err("Путь к файлу обновления содержит недопустимые символы".to_string());
    }
    Ok(clean)
}

#[cfg(any(target_os = "windows", test))]
pub(crate) fn build_windows_self_update_raw_arg(
    script_path: &Path,
    pid: u32,
    current_exe: &Path,
    installer_path: &Path,
) -> Result<String, String> {
    let script = sanitize_windows_cmd_path(script_path)?;
    let target = sanitize_windows_cmd_path(current_exe)?;
    let source = sanitize_windows_cmd_path(installer_path)?;
    if target.eq_ignore_ascii_case(&source) {
        return Err("Файл обновления совпадает с текущим исполняемым файлом".to_string());
    }
    Ok(format!(
        "\"\"{script}\" \"{pid}\" \"{target}\" \"{source}\"\""
    ))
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

    #[test]
    fn builds_safe_windows_portable_self_update_command_and_checks_pe() {
        assert!(WINDOWS_PORTABLE_UPDATE_SCRIPT.contains("\r\n"));
        assert!(WINDOWS_PORTABLE_UPDATE_SCRIPT.contains("chcp 65001"));
        assert!(WINDOWS_PORTABLE_UPDATE_SCRIPT.contains("tasklist /FI \"PID eq %OLD_PID%\""));
        assert!(WINDOWS_PORTABLE_UPDATE_SCRIPT.contains("copy /B /Y \"%SOURCE%\" \"%STAGING%\""));
        assert!(WINDOWS_PORTABLE_UPDATE_SCRIPT.contains("del /F /Q \"%~f0\""));

        assert!(is_windows_setup_installer(Path::new(
            "AstraNexus-Setup-2.0.2.exe"
        )));
        assert!(!is_windows_setup_installer(Path::new(
            "AstraNexus-Portable-2.0.2.exe"
        )));
        assert_eq!(
            WINDOWS_SETUP_SILENT_UPDATE_ARGS,
            &[
                "/VERYSILENT",
                "/NORESTART",
                "/CLOSEAPPLICATIONS",
                "/RELAUNCH"
            ]
        );

        assert_eq!(
            sanitize_windows_cmd_path(Path::new(r"\\?\C:\Apps\Astra Nexus\Astra.exe")).unwrap(),
            r"C:\Apps\Astra Nexus\Astra.exe"
        );
        assert_eq!(
            sanitize_windows_cmd_path(Path::new(r"\\?\UNC\files\share\Astra.exe")).unwrap(),
            r"\\files\share\Astra.exe"
        );
        assert!(sanitize_windows_cmd_path(Path::new(r"C:\bad%path\a.exe")).is_err());
        assert!(sanitize_windows_cmd_path(Path::new("C:\\bad\"path\\a.exe")).is_err());

        let raw = build_windows_self_update_raw_arg(
            Path::new(r"C:\Temp\astra_update.cmd"),
            4242,
            Path::new(r"\\?\C:\Users\Иван\AstraNexus-Portable-2.0.1.exe"),
            Path::new(r"C:\Users\Иван\AppData\Roaming\AstraNexusRust\updates\AstraNexus-Portable-2.0.2.exe"),
        )
        .unwrap();
        assert_eq!(
            raw,
            "\"\"C:\\Temp\\astra_update.cmd\" \"4242\" \"C:\\Users\\Иван\\AstraNexus-Portable-2.0.1.exe\" \"C:\\Users\\Иван\\AppData\\Roaming\\AstraNexusRust\\updates\\AstraNexus-Portable-2.0.2.exe\"\""
        );
        assert!(
            build_windows_self_update_raw_arg(
                Path::new(r"C:\Temp\astra_update.cmd"),
                4242,
                Path::new(r"C:\Apps\Astra.exe"),
                Path::new(r"c:\apps\astra.exe"),
            )
            .is_err()
        );

        let tmp_pe = std::env::temp_dir().join(format!(
            "astra_pe_test_{}.exe",
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::write(&tmp_pe, b"MZ\x90\x00test").unwrap();
        assert!(verify_windows_pe_executable(&tmp_pe).is_ok());
        std::fs::write(&tmp_pe, b"NOPE").unwrap();
        assert!(verify_windows_pe_executable(&tmp_pe).is_err());
        let _ = std::fs::remove_file(&tmp_pe);
    }

    #[test]
    fn windows_portable_update_script_stages_copy_and_preserves_backup_on_partial_failure() {
        let script = WINDOWS_PORTABLE_UPDATE_SCRIPT;
        let copy_staging_pos = script
            .find("copy /B /Y \"%SOURCE%\" \"%STAGING%\"")
            .expect("must stage copy into %STAGING% before touching %TARGET%");
        let move_backup_pos = script
            .find("move /Y \"%TARGET%\" \"%BACKUP%\"")
            .expect("must move %TARGET% to %BACKUP%");
        let swap_pos = script
            .find("move /Y \"%STAGING%\" \"%TARGET%\"")
            .expect("must swap %STAGING% into %TARGET%");
        assert!(
            copy_staging_pos < move_backup_pos && move_backup_pos < swap_pos,
            "staging copy must occur before moving %TARGET% to %BACKUP% and swapping into %TARGET%"
        );
        assert!(
            !script.contains("copy /B /Y \"%SOURCE%\" \"%TARGET%\""),
            "must never copy directly over %TARGET% after moving it to %BACKUP%"
        );
        assert!(
            !script.contains("\r\nif exist \"%BACKUP%\" del /F /Q \"%BACKUP%\""),
            "must not unconditionally delete %BACKUP% at top of retry loop"
        );
        let restore_section = script
            .split("\r\n:restore_and_retry\r\n")
            .nth(1)
            .expect("restore section");
        assert!(
            restore_section.contains("del /F /Q \"%TARGET%\""),
            "rollback must delete partial/corrupt %TARGET% before restoring %BACKUP%"
        );
    }

    #[test]
    fn encrypted_secret_map_reports_transient_errors_and_never_wipes_on_read_failure() {
        let base_dir = std::env::temp_dir().join(format!(
            "astra_dpapi_status_test_{}",
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&base_dir).unwrap();
        let store = base_dir.join("secrets.dpapi");
        let dev = base_dir.join(".dev_secrets.json");

        // 1. Missing store + missing dev file -> genuine NotFound.
        assert!(matches!(
            read_encrypted_secret_map_status(&store, Some(&dev), "astra_e2ee_priv_u1", |b| Ok(
                b.to_vec()
            )),
            SecretReadResult::NotFound
        ));

        // 2. Roundtrip write + read preserves sibling keys and returns NotFound for missing key.
        write_encrypted_secret_map(&store, "astra_e2ee_priv_u1", b"priv_key_bytes", |b| {
            Ok(b.to_vec())
        })
        .unwrap();
        write_encrypted_secret_map(
            &store,
            "astra_session_token",
            b"tok_123",
            |b| Ok(b.to_vec()),
        )
        .unwrap();
        assert!(matches!(
            read_encrypted_secret_map_status(&store, Some(&dev), "astra_e2ee_priv_u1", |b| Ok(
                b.to_vec()
            )),
            SecretReadResult::Found(ref bytes) if bytes == b"priv_key_bytes"
        ));
        assert!(matches!(
            read_encrypted_secret_map_status(&store, Some(&dev), "missing_key", |b| Ok(b.to_vec())),
            SecretReadResult::NotFound
        ));

        // 3. DPAPI unprotect failure MUST return TransientError (never NotFound).
        assert!(matches!(
            read_encrypted_secret_map_status(&store, Some(&dev), "astra_e2ee_priv_u1", |_| Err(
                "Win32 CryptUnprotectData failed".to_string()
            )),
            SecretReadResult::TransientError(_)
        ));

        // 4. Corrupt base64 entry MUST return TransientError (never NotFound).
        let bad_b64_store = base_dir.join("bad_b64.dpapi");
        std::fs::write(&bad_b64_store, r#"{"astra_e2ee_priv_u1":"%%%not-b64%%%"}"#).unwrap();
        assert!(matches!(
            read_encrypted_secret_map_status(
                &bad_b64_store,
                Some(&dev),
                "astra_e2ee_priv_u1",
                |b| Ok(b.to_vec())
            ),
            SecretReadResult::TransientError(_)
        ));

        // 5. Corrupt JSON in secrets.dpapi MUST return TransientError AND write MUST NOT wipe it.
        let corrupt_store = base_dir.join("corrupt.dpapi");
        std::fs::write(&corrupt_store, "{corrupt-json").unwrap();
        assert!(matches!(
            read_encrypted_secret_map_status(
                &corrupt_store,
                Some(&dev),
                "astra_e2ee_priv_u1",
                |b| Ok(b.to_vec())
            ),
            SecretReadResult::TransientError(_)
        ));
        assert!(
            write_encrypted_secret_map(&corrupt_store, "astra_session_token", b"new", |b| Ok(
                b.to_vec()
            ))
            .is_err(),
            "must refuse to overwrite corrupt DPAPI store and wipe existing keys"
        );
        assert_eq!(
            std::fs::read_to_string(&corrupt_store).unwrap(),
            "{corrupt-json"
        );

        // 6. Unreadable path (directory) MUST return TransientError (never NotFound).
        let dir_store = base_dir.join("unreadable_dir.dpapi");
        std::fs::create_dir_all(&dir_store).unwrap();
        assert!(matches!(
            read_encrypted_secret_map_status(&dir_store, Some(&dev), "astra_e2ee_priv_u1", |b| Ok(
                b.to_vec()
            )),
            SecretReadResult::TransientError(_)
        ));

        let _ = std::fs::remove_dir_all(&base_dir);
    }

    #[test]
    fn release_secret_policy_refuses_plaintext_dev_fallback_on_dpapi_error() {
        let base_dir = std::env::temp_dir().join(format!(
            "astra_dpapi_release_policy_test_{}",
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&base_dir).unwrap();
        let store = base_dir.join("secrets.dpapi");
        let dev = base_dir.join(".dev_secrets.json");

        // With plaintext fallback disabled (None -> release policy), DPAPI failure MUST return Err
        // and MUST NOT write `.dev_secrets.json`.
        let err = save_encrypted_secret_map_with_optional_dev_fallback(
            &store,
            None,
            "astra_session_token",
            b"secret_tok",
            |_| Err("Win32 CryptProtectData unavailable".to_string()),
        )
        .unwrap_err();
        assert!(err.contains("DPAPI"));
        assert!(!dev.exists());

        // Even if a legacy `.dev_secrets.json` exists on disk, `None` fallback skips reading it.
        write_dev_secret_file(&dev, "astra_session_token", b"legacy_plain_tok").unwrap();
        assert!(matches!(
            read_encrypted_secret_map_status(&store, None, "astra_session_token", |b| Ok(
                b.to_vec()
            )),
            SecretReadResult::NotFound
        ));

        // Whereas debug policy (Some(&dev)) allows fallback and cleans it up once DPAPI succeeds.
        save_encrypted_secret_map_with_optional_dev_fallback(
            &store,
            Some(&dev),
            "astra_e2ee_priv_u1",
            b"debug_key",
            |_| Err("DPAPI mocked down".to_string()),
        )
        .unwrap();
        assert!(matches!(
            read_encrypted_secret_map_status(&store, Some(&dev), "astra_e2ee_priv_u1", |b| Ok(
                b.to_vec()
            )),
            SecretReadResult::Found(ref bytes) if bytes == b"debug_key"
        ));

        save_encrypted_secret_map_with_optional_dev_fallback(
            &store,
            Some(&dev),
            "astra_e2ee_priv_u1",
            b"dpapi_key",
            |b| Ok(b.to_vec()),
        )
        .unwrap();
        assert!(read_dev_secret_file(&dev, "astra_e2ee_priv_u1").is_none());

        let _ = std::fs::remove_dir_all(&base_dir);
    }

    #[test]
    fn concurrent_encrypted_secret_writes_preserve_all_keys_without_tmp_leaks() {
        let base_dir = std::env::temp_dir().join(format!(
            "astra_dpapi_concurrency_test_{}",
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&base_dir).unwrap();
        let store = base_dir.join("secrets.dpapi");

        let mut handles = Vec::new();
        for t in 0..8usize {
            let store_c = store.clone();
            handles.push(std::thread::spawn(move || {
                for i in 0..8usize {
                    let key = format!("k_{t}_{i}");
                    let val = format!("secret_payload_{t}_{i}");
                    write_encrypted_secret_map(&store_c, &key, val.as_bytes(), |b| Ok(b.to_vec()))
                        .unwrap();
                }
            }));
        }
        for h in handles {
            h.join().unwrap();
        }

        for t in 0..8usize {
            for i in 0..8usize {
                let key = format!("k_{t}_{i}");
                let expected = format!("secret_payload_{t}_{i}");
                assert!(matches!(
                    read_encrypted_secret_map_status(&store, None, &key, |b| Ok(b.to_vec())),
                    SecretReadResult::Found(ref bytes) if bytes == expected.as_bytes()
                ));
            }
        }

        let leftover_tmps: Vec<_> = std::fs::read_dir(&base_dir)
            .unwrap()
            .filter_map(Result::ok)
            .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(
            leftover_tmps.is_empty(),
            "unexpected leftover .tmp files: {leftover_tmps:?}"
        );

        let _ = std::fs::remove_dir_all(&base_dir);
    }
}
