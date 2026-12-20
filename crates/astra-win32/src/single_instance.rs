use std::ptr;

use windows_sys::Win32::Foundation::{
    BOOL, CloseHandle, ERROR_ALREADY_EXISTS, GetLastError, HANDLE, HWND, LPARAM,
};
use windows_sys::Win32::System::Threading::{CreateMutexW, GetCurrentProcessId};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    AllowSetForegroundWindow, BringWindowToTop, EnumWindows, FindWindowW, GetForegroundWindow,
    GetWindowTextLengthW, GetWindowTextW, GetWindowThreadProcessId, IsIconic, IsWindowVisible,
    SW_RESTORE, SW_SHOW, SetForegroundWindow, ShowWindow,
};

use crate::window_title_matches_existing_instance;

/// Process-lifetime Win32 named mutex handle ensuring only one instance runs at a time.
pub struct SingleInstanceGuard {
    handle: HANDLE,
}

unsafe impl Send for SingleInstanceGuard {}

impl Drop for SingleInstanceGuard {
    fn drop(&mut self) {
        if !self.handle.is_null() {
            unsafe {
                CloseHandle(self.handle);
            }
            self.handle = ptr::null_mut();
        }
    }
}

fn to_wide_null(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Acquires the named Win32 mutex (`CreateMutexW`).
///
/// Returns `Ok(Some(guard))` when this process is the primary instance, or `Ok(None)` when
/// another instance already holds `mutex_name` (`ERROR_ALREADY_EXISTS`).
pub fn acquire_single_instance(mutex_name: &str) -> Result<Option<SingleInstanceGuard>, String> {
    let wide = to_wide_null(mutex_name);
    let handle = unsafe { CreateMutexW(ptr::null(), 0, wide.as_ptr()) };
    let last_err = unsafe { GetLastError() };
    if handle.is_null() {
        return Err(format!("CreateMutexW failed with Win32 error {last_err}"));
    }
    if last_err == ERROR_ALREADY_EXISTS {
        unsafe {
            CloseHandle(handle);
        }
        return Ok(None);
    }
    Ok(Some(SingleInstanceGuard { handle }))
}

struct EnumWindowSearch<'a> {
    title_prefix: &'a str,
    current_pid: u32,
    visible_match: Option<(HWND, u32)>,
    hidden_match: Option<(HWND, u32)>,
}

unsafe extern "system" fn enum_matching_window_cb(hwnd: HWND, lparam: LPARAM) -> BOOL {
    let search = unsafe { &mut *(lparam as *mut EnumWindowSearch<'_>) };
    let mut pid = 0u32;
    unsafe {
        GetWindowThreadProcessId(hwnd, &mut pid);
    }
    if pid == 0 || pid == search.current_pid {
        return 1;
    }

    let title_len = unsafe { GetWindowTextLengthW(hwnd) };
    if title_len <= 0 {
        return 1;
    }
    let mut buf = vec![0u16; (title_len as usize) + 1];
    let copied = unsafe { GetWindowTextW(hwnd, buf.as_mut_ptr(), buf.len() as i32) };
    if copied <= 0 {
        return 1;
    }
    let title = String::from_utf16_lossy(&buf[..copied as usize]);
    if !window_title_matches_existing_instance(&title, search.title_prefix) {
        return 1;
    }

    let visible = unsafe { IsWindowVisible(hwnd) != 0 };
    if visible {
        search.visible_match = Some((hwnd, pid));
        return 0;
    } else if search.hidden_match.is_none() {
        search.hidden_match = Some((hwnd, pid));
    }
    1
}

/// Finds an existing instance's top-level window and brings it to the foreground.
pub fn focus_existing_window(title_prefix: &str) -> bool {
    let current_pid = unsafe { GetCurrentProcessId() };
    let wide_exact = to_wide_null(title_prefix);
    let exact_hwnd = unsafe { FindWindowW(ptr::null(), wide_exact.as_ptr()) };

    let target = if !exact_hwnd.is_null() {
        let mut pid = 0u32;
        unsafe {
            GetWindowThreadProcessId(exact_hwnd, &mut pid);
        }
        if pid != 0 && pid != current_pid {
            Some((exact_hwnd, pid))
        } else {
            None
        }
    } else {
        None
    }
    .or_else(|| {
        let mut state = EnumWindowSearch {
            title_prefix,
            current_pid,
            visible_match: None,
            hidden_match: None,
        };
        unsafe {
            EnumWindows(
                Some(enum_matching_window_cb),
                (&mut state as *mut EnumWindowSearch<'_>) as LPARAM,
            );
        }
        state.visible_match.or(state.hidden_match)
    });

    let Some((hwnd, pid)) = target else {
        return false;
    };

    unsafe {
        let _ = AllowSetForegroundWindow(pid);
        let cmd = if IsIconic(hwnd) != 0 {
            SW_RESTORE
        } else {
            SW_SHOW
        };
        ShowWindow(hwnd, cmd);
        BringWindowToTop(hwnd);
        SetForegroundWindow(hwnd);
    }
    true
}

/// Enforces single-instance execution via `CreateMutexW`, focusing the already-running window
/// before returning `Ok(None)` so the caller can exit cleanly.
pub fn acquire_or_focus_existing(
    mutex_name: &str,
    window_title: &str,
) -> Result<Option<SingleInstanceGuard>, String> {
    match acquire_single_instance(mutex_name)? {
        Some(guard) => Ok(Some(guard)),
        None => {
            let _ = focus_existing_window(window_title);
            Ok(None)
        }
    }
}

/// Returns `true` when the active foreground OS window belongs to the current process,
/// is visible, and is not minimized (`IsIconic == 0`).
pub fn is_current_process_window_foreground_and_visible() -> bool {
    let fg = unsafe { GetForegroundWindow() };
    if fg.is_null() {
        return false;
    }
    if unsafe { IsWindowVisible(fg) } == 0 || unsafe { IsIconic(fg) } != 0 {
        return false;
    }
    let mut pid = 0u32;
    unsafe {
        GetWindowThreadProcessId(fg, &mut pid);
    }
    pid != 0 && pid == unsafe { GetCurrentProcessId() }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn named_mutex_allows_single_holder_until_dropped() {
        let mutex_name = format!(
            "Local\\AstraNexusRust_TestSingleInstance_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        );
        let first = acquire_single_instance(&mutex_name)
            .expect("first acquire")
            .expect("first holder must acquire mutex");
        let second = acquire_single_instance(&mutex_name).expect("second acquire");
        assert!(
            second.is_none(),
            "second acquire while mutex is held must return None"
        );
        drop(first);

        let third = acquire_single_instance(&mutex_name)
            .expect("third acquire after drop")
            .expect("must re-acquire mutex once previous guard is dropped");
        drop(third);
    }
}
