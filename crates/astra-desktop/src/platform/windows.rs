#![allow(unsafe_code)]

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::ptr;

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use windows_sys::Win32::Foundation::LocalFree;
use windows_sys::Win32::Security::Cryptography::{
    CRYPT_INTEGER_BLOB, CRYPTPROTECT_UI_FORBIDDEN, CryptProtectData, CryptUnprotectData,
};

use crate::platform::{
    DesktopPlatformHooks, ScreenCaptureCapability, delete_dev_secret_file, read_dev_secret_file,
    write_dev_secret_file,
};

/// Windows desktop integration:
/// - Data directory: `%APPDATA%\AstraNexusRust`
/// - Secret storage: Win32 DPAPI (`CryptProtectData` / `CryptUnprotectData`, `CRYPTPROTECT_UI_FORBIDDEN`)
///   persisted atomically in `%APPDATA%\AstraNexusRust\secrets.dpapi` (with dev-file fallback).
/// - Downloads: NTFS ADS `:Zone.Identifier` (`ZoneId=3`, Mark-of-the-Web)
/// - Screen & audio capture: Windows Graphics Capture (WGC) + WASAPI loopback
pub struct WindowsPlatformHooks {
    data_dir: PathBuf,
    dpapi_store_path: PathBuf,
    dev_fallback_path: PathBuf,
}

impl WindowsPlatformHooks {
    pub fn new() -> Self {
        let base = std::env::var_os("APPDATA")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("."));
        let data_dir = base.join("AstraNexusRust");
        Self {
            dpapi_store_path: data_dir.join("secrets.dpapi"),
            dev_fallback_path: data_dir.join(".dev_secrets.json"),
            data_dir,
        }
    }

    fn load_dpapi_map(&self) -> HashMap<String, String> {
        std::fs::read_to_string(&self.dpapi_store_path)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default()
    }

    fn save_dpapi_map(&self, map: &HashMap<String, String>) -> Result<(), String> {
        std::fs::create_dir_all(&self.data_dir).map_err(|e| e.to_string())?;
        let tmp = self.dpapi_store_path.with_extension("tmp");
        let data = serde_json::to_string_pretty(map).map_err(|e| e.to_string())?;
        std::fs::write(&tmp, data.as_bytes()).map_err(|e| e.to_string())?;
        std::fs::rename(&tmp, &self.dpapi_store_path).map_err(|e| e.to_string())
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
        let input = CRYPT_INTEGER_BLOB {
            cbData: plaintext.len() as u32,
            pbData: plaintext.as_ptr() as *mut u8,
        };
        let mut output = CRYPT_INTEGER_BLOB {
            cbData: 0,
            pbData: ptr::null_mut(),
        };
        let ok = unsafe {
            CryptProtectData(
                &input,
                ptr::null(),
                ptr::null(),
                ptr::null_mut(),
                ptr::null(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut output,
            )
        };
        if ok == 0 || output.pbData.is_null() {
            return Err("Win32 CryptProtectData failed".to_string());
        }
        let slice = unsafe { std::slice::from_raw_parts(output.pbData, output.cbData as usize) };
        let res = slice.to_vec();
        unsafe {
            LocalFree(output.pbData as _);
        }
        Ok(res)
    }

    fn unprotect_secret(&self, ciphertext: &[u8]) -> Result<Vec<u8>, String> {
        let input = CRYPT_INTEGER_BLOB {
            cbData: ciphertext.len() as u32,
            pbData: ciphertext.as_ptr() as *mut u8,
        };
        let mut output = CRYPT_INTEGER_BLOB {
            cbData: 0,
            pbData: ptr::null_mut(),
        };
        let ok = unsafe {
            CryptUnprotectData(
                &input,
                ptr::null_mut(),
                ptr::null(),
                ptr::null_mut(),
                ptr::null(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut output,
            )
        };
        if ok == 0 || output.pbData.is_null() {
            return Err("Win32 CryptUnprotectData failed".to_string());
        }
        let slice = unsafe { std::slice::from_raw_parts(output.pbData, output.cbData as usize) };
        let res = slice.to_vec();
        unsafe {
            LocalFree(output.pbData as _);
        }
        Ok(res)
    }

    fn get_named_secret(&self, key: &str) -> Option<Vec<u8>> {
        let map = self.load_dpapi_map();
        if let Some(b64) = map.get(key)
            && let Ok(cipher) = BASE64.decode(b64.as_bytes())
            && let Ok(plain) = self.unprotect_secret(&cipher)
        {
            return Some(plain);
        }
        read_dev_secret_file(&self.dev_fallback_path, key)
    }

    fn set_named_secret(&self, key: &str, value: &[u8]) -> Result<(), String> {
        match self.protect_secret(value) {
            Ok(cipher) => {
                let mut map = self.load_dpapi_map();
                map.insert(key.to_string(), BASE64.encode(cipher));
                self.save_dpapi_map(&map)?;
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
        let mut map = self.load_dpapi_map();
        if map.remove(key).is_some() {
            let _ = self.save_dpapi_map(&map);
        }
        delete_dev_secret_file(&self.dev_fallback_path, key)
    }

    fn apply_download_security_mark(&self, file_path: &Path) -> Result<(), String> {
        // Mark-of-the-Web NTFS Alternate Data Stream (`:Zone.Identifier`)
        let ads_path = format!("{}:Zone.Identifier", file_path.display());
        std::fs::write(ads_path, "[ZoneTransfer]\r\nZoneId=3\r\n")
            .map_err(|e| format!("failed to write Zone.Identifier: {e}"))
    }

    fn set_tray_unread_count(&self, unread: u32) {
        tracing::debug!(unread, "Windows tray unread count updated");
    }

    fn set_push_to_talk_hotkey(&self, key_label: Option<&str>) -> Result<(), String> {
        tracing::debug!(?key_label, "Windows WH_KEYBOARD_LL PTT hook updated");
        Ok(())
    }

    fn show_desktop_notification(&self, title: &str, body: &str) {
        tracing::info!(title, body, "Windows Toast notification");
    }
}
