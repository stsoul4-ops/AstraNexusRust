use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::ptr;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use windows_sys::Win32::Foundation::LocalFree;
use windows_sys::Win32::Security::Cryptography::{
    CRYPT_INTEGER_BLOB, CRYPTPROTECT_UI_FORBIDDEN, CryptProtectData, CryptUnprotectData,
};

static DPAPI_MAP_LOCK: Mutex<()> = Mutex::new(());
static DPAPI_TMP_SEQ: AtomicU64 = AtomicU64::new(0);

fn unique_dpapi_tmp_path(store_path: &Path) -> PathBuf {
    let pid = std::process::id();
    let ts_nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let seq = DPAPI_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let file_name = store_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("secrets.dpapi");
    store_path.with_file_name(format!("{file_name}.{pid}.{ts_nanos}.{seq}.tmp"))
}

fn atomic_write_dpapi_json(store_path: &Path, map: &HashMap<String, String>) -> Result<(), String> {
    let data = serde_json::to_string_pretty(map).map_err(|e| e.to_string())?;
    let tmp = unique_dpapi_tmp_path(store_path);
    if let Err(err) = std::fs::write(&tmp, data.as_bytes()) {
        let _ = std::fs::remove_file(&tmp);
        return Err(err.to_string());
    }
    if let Err(err) = std::fs::rename(&tmp, store_path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(err.to_string());
    }
    Ok(())
}

/// Protects arbitrary bytes with current Windows user's DPAPI master key (`CRYPTPROTECT_UI_FORBIDDEN`).
pub fn protect_bytes(plaintext: &[u8]) -> Result<Vec<u8>, String> {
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
    let res = unsafe { std::slice::from_raw_parts(output.pbData, output.cbData as usize) }.to_vec();
    unsafe {
        LocalFree(output.pbData as _);
    }
    Ok(res)
}

/// Unprotects DPAPI-encrypted bytes previously produced by `protect_bytes`.
pub fn unprotect_bytes(ciphertext: &[u8]) -> Result<Vec<u8>, String> {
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
    let res = unsafe { std::slice::from_raw_parts(output.pbData, output.cbData as usize) }.to_vec();
    unsafe {
        LocalFree(output.pbData as _);
    }
    Ok(res)
}

pub fn get_dpapi_map_secret_status(
    store_path: &Path,
    key: &str,
) -> Result<Option<Vec<u8>>, String> {
    let raw_res = {
        let _guard = DPAPI_MAP_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        std::fs::read_to_string(store_path)
    };
    let raw = match raw_res {
        Ok(raw) => raw,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(format!("failed to read DPAPI secret store: {err}")),
    };
    let map: HashMap<String, String> = serde_json::from_str(&raw)
        .map_err(|e| format!("failed to parse DPAPI secret store: {e}"))?;
    let Some(b64) = map.get(key) else {
        return Ok(None);
    };
    let cipher = BASE64
        .decode(b64.as_bytes())
        .map_err(|e| format!("failed to decode DPAPI secret entry: {e}"))?;
    unprotect_bytes(&cipher).map(Some)
}

pub fn get_dpapi_map_secret(store_path: &Path, key: &str) -> Option<Vec<u8>> {
    get_dpapi_map_secret_status(store_path, key).ok().flatten()
}

pub fn set_dpapi_map_secret(store_path: &Path, key: &str, value: &[u8]) -> Result<(), String> {
    let cipher = protect_bytes(value)?;
    let _guard = DPAPI_MAP_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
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
    atomic_write_dpapi_json(store_path, &map)
}

pub fn delete_dpapi_map_secret(store_path: &Path, key: &str) -> Result<(), String> {
    let _guard = DPAPI_MAP_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let raw = match std::fs::read_to_string(store_path) {
        Ok(raw) => raw,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(format!("failed to read DPAPI secret store: {err}")),
    };
    let mut map: HashMap<String, String> = serde_json::from_str(&raw)
        .map_err(|e| format!("failed to parse DPAPI secret store: {e}"))?;
    if map.remove(key).is_some() {
        atomic_write_dpapi_json(store_path, &map)?;
    }
    Ok(())
}

/// Applies Windows Mark-of-the-Web NTFS Alternate Data Stream (`:Zone.Identifier`, ZoneId=3).
pub fn apply_mark_of_the_web(file_path: &Path) -> Result<(), String> {
    let ads_path = format!("{}:Zone.Identifier", file_path.display());
    std::fs::write(ads_path, "[ZoneTransfer]\r\nZoneId=3\r\n")
        .map_err(|e| format!("failed to write Zone.Identifier: {e}"))
}
