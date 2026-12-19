use std::collections::HashMap;
use std::path::Path;
use std::ptr;

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use windows_sys::Win32::Foundation::LocalFree;
use windows_sys::Win32::Security::Cryptography::{
    CRYPT_INTEGER_BLOB, CRYPTPROTECT_UI_FORBIDDEN, CryptProtectData, CryptUnprotectData,
};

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
    let raw = match std::fs::read_to_string(store_path) {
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
    let tmp = store_path.with_extension("tmp");
    let data = serde_json::to_string_pretty(&map).map_err(|e| e.to_string())?;
    std::fs::write(&tmp, data.as_bytes()).map_err(|e| e.to_string())?;
    std::fs::rename(&tmp, store_path).map_err(|e| e.to_string())
}

pub fn delete_dpapi_map_secret(store_path: &Path, key: &str) -> Result<(), String> {
    let Ok(raw) = std::fs::read_to_string(store_path) else {
        return Ok(());
    };
    let mut map: HashMap<String, String> = serde_json::from_str(&raw).unwrap_or_default();
    if map.remove(key).is_some() {
        let tmp = store_path.with_extension("tmp");
        let data = serde_json::to_string_pretty(&map).map_err(|e| e.to_string())?;
        std::fs::write(&tmp, data.as_bytes()).map_err(|e| e.to_string())?;
        std::fs::rename(&tmp, store_path).map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// Applies Windows Mark-of-the-Web NTFS Alternate Data Stream (`:Zone.Identifier`, ZoneId=3).
pub fn apply_mark_of_the_web(file_path: &Path) -> Result<(), String> {
    let ads_path = format!("{}:Zone.Identifier", file_path.display());
    std::fs::write(ads_path, "[ZoneTransfer]\r\nZoneId=3\r\n")
        .map_err(|e| format!("failed to write Zone.Identifier: {e}"))
}
