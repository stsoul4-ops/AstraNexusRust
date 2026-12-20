use std::path::PathBuf;

use windows_sys::Win32::Foundation::ERROR_SUCCESS;
use windows_sys::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, KEY_READ, KEY_WRITE, REG_EXPAND_SZ,
    REG_OPTION_NON_VOLATILE, REG_SZ, REG_VALUE_TYPE, RegCloseKey, RegCreateKeyExW, RegOpenKeyExW,
    RegQueryValueExW, RegSetValueExW,
};

struct RegKeyGuard(HKEY);

impl Drop for RegKeyGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                RegCloseKey(self.0);
            }
        }
    }
}

pub(crate) fn to_wide_null(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

pub(crate) fn read_reg_string(root: HKEY, subkey: &str, value_name: &str) -> Option<String> {
    let subkey_w = to_wide_null(subkey);
    let mut hkey: HKEY = std::ptr::null_mut();
    let open_rc = unsafe { RegOpenKeyExW(root, subkey_w.as_ptr(), 0, KEY_READ, &mut hkey) };
    if open_rc != ERROR_SUCCESS || hkey.is_null() {
        return None;
    }
    let _guard = RegKeyGuard(hkey);
    read_open_key_string(hkey, value_name)
}

fn read_open_key_string(hkey: HKEY, value_name: &str) -> Option<String> {
    let val_w = to_wide_null(value_name);
    let mut reg_type: REG_VALUE_TYPE = 0;
    let mut byte_len: u32 = 0;
    let size_rc = unsafe {
        RegQueryValueExW(
            hkey,
            val_w.as_ptr(),
            std::ptr::null_mut(),
            &mut reg_type,
            std::ptr::null_mut(),
            &mut byte_len,
        )
    };
    if size_rc != ERROR_SUCCESS || byte_len == 0 {
        return None;
    }
    if reg_type != REG_SZ && reg_type != REG_EXPAND_SZ {
        return None;
    }

    let word_len = (byte_len as usize).div_ceil(2);
    let mut buf = vec![0u16; word_len];
    let mut read_bytes: u32 = (buf.len() * 2) as u32;
    let read_rc = unsafe {
        RegQueryValueExW(
            hkey,
            val_w.as_ptr(),
            std::ptr::null_mut(),
            &mut reg_type,
            buf.as_mut_ptr().cast::<u8>(),
            &mut read_bytes,
        )
    };
    if read_rc != ERROR_SUCCESS {
        return None;
    }
    let actual_words = (read_bytes as usize / 2).min(buf.len());
    let slice = &buf[..actual_words];
    let nul_pos = slice.iter().position(|&c| c == 0).unwrap_or(slice.len());
    let decoded = String::from_utf16_lossy(&slice[..nul_pos]);
    let trimmed = decoded.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

/// Idempotently creates `HKCU\<subkey>` and writes `<value_name> = expected` as `REG_SZ`
/// without requiring administrator privileges.
pub(crate) fn ensure_hkcu_reg_sz(
    subkey: &str,
    value_name: &str,
    expected: &str,
) -> Result<(), String> {
    let subkey_w = to_wide_null(subkey);
    let mut hkey: HKEY = std::ptr::null_mut();
    let create_rc = unsafe {
        RegCreateKeyExW(
            HKEY_CURRENT_USER,
            subkey_w.as_ptr(),
            0,
            std::ptr::null(),
            REG_OPTION_NON_VOLATILE,
            KEY_READ | KEY_WRITE,
            std::ptr::null(),
            &mut hkey,
            std::ptr::null_mut(),
        )
    };
    if create_rc != ERROR_SUCCESS || hkey.is_null() {
        return Err(format!(
            "RegCreateKeyExW(HKCU\\{subkey}) failed: win32={create_rc}"
        ));
    }
    let _guard = RegKeyGuard(hkey);

    if let Some(current) = read_open_key_string(hkey, value_name)
        && current == expected
    {
        return Ok(());
    }

    let val_w = to_wide_null(value_name);
    let data_w = to_wide_null(expected);
    let byte_len = std::mem::size_of_val(data_w.as_slice()) as u32;
    let set_rc = unsafe {
        RegSetValueExW(
            hkey,
            val_w.as_ptr(),
            0,
            REG_SZ,
            data_w.as_ptr().cast::<u8>(),
            byte_len,
        )
    };
    if set_rc != ERROR_SUCCESS {
        return Err(format!(
            "RegSetValueExW(HKCU\\{subkey}\\{value_name}) failed: win32={set_rc}"
        ));
    }
    Ok(())
}

#[cfg(test)]
pub(crate) fn delete_hkcu_key(subkey: &str) {
    let subkey_w = to_wide_null(subkey);
    unsafe {
        let _ = windows_sys::Win32::System::Registry::RegDeleteKeyW(
            HKEY_CURRENT_USER,
            subkey_w.as_ptr(),
        );
    }
}

pub(crate) fn extract_dir_from_uninstall_string(raw: &str) -> Option<PathBuf> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let exe_str = if let Some(after_quote) = trimmed.strip_prefix('"') {
        let end_quote = after_quote.find('"')?;
        after_quote[..end_quote].trim()
    } else if let Some(exe_idx) = trimmed.to_ascii_lowercase().find(".exe") {
        let end = exe_idx + 4;
        trimmed[..end].trim()
    } else {
        trimmed.split_whitespace().next()?
    };
    let clean = exe_str.trim().trim_matches('"');
    if clean.is_empty() {
        return None;
    }
    let p = PathBuf::from(clean);
    p.parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .map(PathBuf::from)
}

/// Queries targeted per-user (`HKCU`) and machine-wide (`HKLM`) Windows installer keys for
/// an explicit `InstallMode` marker and known Setup installation directories (`InstallLocation` / `UninstallString`).
pub fn query_installer_registry_hints() -> (Option<String>, Vec<PathBuf>) {
    const ROOT_KEYS: [HKEY; 2] = [HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE];
    const APP_SUBKEY: &str = r"Software\AstraNexusRust";
    const INSTALLER_SUBKEYS: &[&str] = &[
        r"Software\AstraNexusRust",
        r"Software\Microsoft\Windows\CurrentVersion\Uninstall\ru.arlekin.AstraNexus.Rust_is1",
        r"Software\Microsoft\Windows\CurrentVersion\Uninstall\ru.arlekin.AstraNexus.Rust",
        r"Software\Microsoft\Windows\CurrentVersion\Uninstall\AstraNexusRust",
        r"Software\Microsoft\Windows\CurrentVersion\Uninstall\AstraNexus",
        r"Software\WOW6432Node\Microsoft\Windows\CurrentVersion\Uninstall\ru.arlekin.AstraNexus.Rust_is1",
        r"Software\WOW6432Node\Microsoft\Windows\CurrentVersion\Uninstall\ru.arlekin.AstraNexus.Rust",
        r"Software\WOW6432Node\Microsoft\Windows\CurrentVersion\Uninstall\AstraNexusRust",
    ];

    let mut reg_mode: Option<String> = None;
    for root in ROOT_KEYS {
        if let Some(m) = read_reg_string(root, APP_SUBKEY, "InstallMode") {
            reg_mode = Some(m);
            break;
        }
    }

    let mut dirs = Vec::new();
    for root in ROOT_KEYS {
        for subkey in INSTALLER_SUBKEYS {
            if let Some(loc) = read_reg_string(root, subkey, "InstallLocation") {
                let p = PathBuf::from(loc);
                if !p.as_os_str().is_empty() && !dirs.iter().any(|d| d == &p) {
                    dirs.push(p);
                }
            } else if let Some(uninst) = read_reg_string(root, subkey, "UninstallString")
                && let Some(dir) = extract_dir_from_uninstall_string(&uninst)
                && !dirs.iter().any(|d| d == &dir)
            {
                dirs.push(dir);
            }
        }
    }

    (reg_mode, dirs)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_directory_from_quoted_and_unquoted_uninstall_strings() {
        assert_eq!(
            extract_dir_from_uninstall_string(
                r#""C:\Program Files\Astra Nexus\Uninstall Astra Nexus.exe" /allusers /S"#
            ),
            Some(PathBuf::from(r"C:\Program Files\Astra Nexus"))
        );
        assert_eq!(
            extract_dir_from_uninstall_string(
                r"C:\Users\Arlekin\AppData\Local\Programs\AstraNexus\unins000.exe /SILENT"
            ),
            Some(PathBuf::from(
                r"C:\Users\Arlekin\AppData\Local\Programs\AstraNexus"
            ))
        );
        assert_eq!(extract_dir_from_uninstall_string("   "), None);
    }
}
