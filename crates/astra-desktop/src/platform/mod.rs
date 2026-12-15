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

#[cfg(any(target_os = "windows", test))]
pub(crate) const WINDOWS_PORTABLE_UPDATE_SCRIPT: &str = concat!(
    "@echo off\r\n",
    "setlocal DisableDelayedExpansion\r\n",
    "chcp 65001 >nul 2>&1\r\n",
    "\r\n",
    "set \"OLD_PID=%~1\"\r\n",
    "set \"TARGET=%~2\"\r\n",
    "set \"SOURCE=%~3\"\r\n",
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
    "set /a COPY_TRIES=0\r\n",
    ":try_replace\r\n",
    "if exist \"%BACKUP%\" del /F /Q \"%BACKUP%\" >nul 2>&1\r\n",
    "if exist \"%TARGET%\" move /Y \"%TARGET%\" \"%BACKUP%\" >nul 2>&1\r\n",
    "if exist \"%TARGET%\" goto :retry_replace\r\n",
    "copy /B /Y \"%SOURCE%\" \"%TARGET%\" >nul 2>&1\r\n",
    "if errorlevel 1 goto :restore_and_retry\r\n",
    "if not exist \"%TARGET%\" goto :restore_and_retry\r\n",
    "del /F /Q \"%SOURCE%\" >nul 2>&1\r\n",
    "del /F /Q \"%BACKUP%\" >nul 2>&1\r\n",
    "cd /D \"%~dp2\" >nul 2>&1\r\n",
    "start \"\" \"%TARGET%\"\r\n",
    "goto :cleanup\r\n",
    "\r\n",
    ":restore_and_retry\r\n",
    "if exist \"%BACKUP%\" if not exist \"%TARGET%\" move /Y \"%BACKUP%\" \"%TARGET%\" >nul 2>&1\r\n",
    ":retry_replace\r\n",
    "set /a COPY_TRIES+=1\r\n",
    "if %COPY_TRIES% GEQ 20 goto :fallback_launch\r\n",
    "ping -n 2 127.0.0.1 >nul 2>&1\r\n",
    "goto :try_replace\r\n",
    "\r\n",
    ":fallback_launch\r\n",
    "if exist \"%BACKUP%\" if not exist \"%TARGET%\" move /Y \"%BACKUP%\" \"%TARGET%\" >nul 2>&1\r\n",
    "if exist \"%SOURCE%\" start \"\" \"%SOURCE%\"\r\n",
    ":cleanup\r\n",
    "(goto) 2>nul & del /F /Q \"%~f0\" >nul 2>&1\r\n",
);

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
        assert!(WINDOWS_PORTABLE_UPDATE_SCRIPT.contains("copy /B /Y \"%SOURCE%\" \"%TARGET%\""));
        assert!(WINDOWS_PORTABLE_UPDATE_SCRIPT.contains("del /F /Q \"%~f0\""));

        assert!(is_windows_setup_installer(Path::new(
            "AstraNexus-Setup-2.0.2.exe"
        )));
        assert!(!is_windows_setup_installer(Path::new(
            "AstraNexus-Portable-2.0.2.exe"
        )));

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
}
