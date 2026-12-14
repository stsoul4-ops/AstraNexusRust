use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::thread::JoinHandle;

use tray_icon::menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem};
use tray_icon::{Icon, TrayIconBuilder};
use windows_sys::Win32::Foundation::HWND;
use windows_sys::Win32::System::Threading::GetCurrentThreadId;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, GetMessageW, MSG, PostThreadMessageW, SW_HIDE, SW_RESTORE, SW_SHOW,
    SetForegroundWindow, ShowWindow, TranslateMessage, WM_QUIT, WM_USER,
};

use crate::TrayCommand;

const WM_ASTRA_UPDATE_UNREAD: u32 = WM_USER + 101;

/// Thread-safe (`Send + Sync`) native Windows System Tray controller running `tray-icon`
/// on a dedicated Win32 message-pump thread (`GetMessageW`) so context menu clicks and
/// unread badge updates work reliably alongside GPUI's window thread.
pub struct WindowsTrayController {
    thread_id: u32,
    unread_count: std::sync::Arc<AtomicU32>,
    join_handle: Option<JoinHandle<()>>,
}

impl WindowsTrayController {
    /// Creates the Windows notification area icon on a dedicated Win32 message-pump thread
    /// and returns a channel delivering `TrayCommand` menu activations.
    pub fn create() -> Result<(Self, Receiver<TrayCommand>), String> {
        let (ev_tx, ev_rx) = mpsc::channel();
        let (init_tx, init_rx) = mpsc::channel::<Result<u32, String>>();
        let unread_count = std::sync::Arc::new(AtomicU32::new(0));
        let unread_for_thread = unread_count.clone();

        let join_handle = std::thread::Builder::new()
            .name("astra-win32-tray".into())
            .spawn(move || {
                let tid = unsafe { GetCurrentThreadId() };

                let menu = Menu::new();
                let item_show = MenuItem::new("Открыть Astra Nexus", true, None);
                let item_mute = MenuItem::new("Микрофон (Mute / Unmute)", true, None);
                let item_deafen = MenuItem::new("Звук (Deafen / Undeafen)", true, None);
                let item_quit = MenuItem::new("Выйти из Astra Nexus", true, None);

                let id_show = item_show.id().clone();
                let id_mute = item_mute.id().clone();
                let id_deafen = item_deafen.id().clone();
                let id_quit = item_quit.id().clone();

                if let Err(e) = menu.append_items(&[
                    &item_show,
                    &PredefinedMenuItem::separator(),
                    &item_mute,
                    &item_deafen,
                    &PredefinedMenuItem::separator(),
                    &item_quit,
                ]) {
                    let _ = init_tx.send(Err(format!("tray menu build failed: {e}")));
                    return;
                }

                let icon = match build_astra_tray_icon(false) {
                    Ok(ic) => ic,
                    Err(e) => {
                        let _ = init_tx.send(Err(e));
                        return;
                    }
                };
                let tray = match TrayIconBuilder::new()
                    .with_menu(Box::new(menu))
                    .with_tooltip("Astra Nexus")
                    .with_icon(icon)
                    .build()
                {
                    Ok(t) => t,
                    Err(e) => {
                        let _ = init_tx.send(Err(format!("TrayIconBuilder failed: {e}")));
                        return;
                    }
                };

                // Forward menu activations cleanly from muda's crossbeam receiver
                let _ = std::thread::Builder::new()
                    .name("astra-win32-tray-menu".into())
                    .spawn(move || {
                        let menu_rx = MenuEvent::receiver();
                        while let Ok(ev) = menu_rx.recv() {
                            let cmd = if ev.id == id_show {
                                Some(TrayCommand::ShowOrRestoreWindow)
                            } else if ev.id == id_mute {
                                Some(TrayCommand::ToggleMute)
                            } else if ev.id == id_deafen {
                                Some(TrayCommand::ToggleDeafen)
                            } else if ev.id == id_quit {
                                Some(TrayCommand::Quit)
                            } else {
                                None
                            };
                            if let Some(c) = cmd
                                && ev_tx.send(c).is_err()
                            {
                                break;
                            }
                        }
                    });

                let _ = init_tx.send(Ok(tid));

                unsafe {
                    let mut msg: MSG = std::mem::zeroed();
                    while GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) > 0 {
                        if msg.message == WM_ASTRA_UPDATE_UNREAD {
                            let unread = unread_for_thread.load(Ordering::Relaxed);
                            let tip = if unread == 0 {
                                "Astra Nexus".to_string()
                            } else {
                                format!("Astra Nexus ({unread} непрочит.)")
                            };
                            let _ = tray.set_tooltip(Some(tip));
                            if let Ok(ic) = build_astra_tray_icon(unread > 0) {
                                let _ = tray.set_icon(Some(ic));
                            }
                            continue;
                        }
                        TranslateMessage(&msg);
                        DispatchMessageW(&msg);
                    }
                }
                drop(tray);
            })
            .map_err(|e| format!("failed to spawn tray thread: {e}"))?;

        let thread_id = init_rx
            .recv()
            .map_err(|_| "tray thread exited before initialization".to_string())??;

        Ok((
            Self {
                thread_id,
                unread_count,
                join_handle: Some(join_handle),
            },
            ev_rx,
        ))
    }

    pub fn set_unread_count(&self, unread: u32) {
        self.unread_count.store(unread, Ordering::Relaxed);
        if self.thread_id != 0 {
            unsafe {
                PostThreadMessageW(self.thread_id, WM_ASTRA_UPDATE_UNREAD, 0, 0);
            }
        }
    }

    pub fn stop(&mut self) {
        if self.thread_id != 0 {
            unsafe {
                PostThreadMessageW(self.thread_id, WM_QUIT, 0, 0);
            }
            self.thread_id = 0;
        }
        if let Some(handle) = self.join_handle.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for WindowsTrayController {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Hides a Win32 top-level window to tray (`SW_HIDE`) instead of terminating the process.
pub fn hide_window_to_tray(hwnd_raw: isize) {
    if hwnd_raw != 0 {
        unsafe {
            ShowWindow(hwnd_raw as HWND, SW_HIDE);
        }
    }
}

/// Restores and foregrounds a hidden Win32 window from the system tray.
pub fn restore_window_from_tray(hwnd_raw: isize) {
    if hwnd_raw != 0 {
        unsafe {
            let hwnd = hwnd_raw as HWND;
            ShowWindow(hwnd, SW_SHOW);
            ShowWindow(hwnd, SW_RESTORE);
            SetForegroundWindow(hwnd);
        }
    }
}

/// Generates a crisp 32x32 RGBA indigo Astra Nexus tray icon (with optional red unread dot).
fn build_astra_tray_icon(has_unread: bool) -> Result<Icon, String> {
    const W: usize = 32;
    const H: usize = 32;
    let mut rgba = vec![0u8; W * H * 4];
    for y in 0..H {
        for x in 0..W {
            let dx = x as f32 - 15.5;
            let dy = y as f32 - 15.5;
            let dist = (dx * dx + dy * dy).sqrt();
            let idx = (y * W + x) * 4;
            if dist <= 14.0 {
                // Cosmic indigo badge (#6366f1) with white star center
                let star = dx.abs() + dy.abs() <= 6.5;
                if star {
                    rgba[idx..idx + 4].copy_from_slice(&[248, 250, 252, 255]);
                } else {
                    rgba[idx..idx + 4].copy_from_slice(&[99, 102, 241, 255]);
                }
            }
            if has_unread {
                let bdx = x as f32 - 25.0;
                let bdy = y as f32 - 7.0;
                if (bdx * bdx + bdy * bdy).sqrt() <= 5.5 {
                    rgba[idx..idx + 4].copy_from_slice(&[239, 68, 68, 255]);
                }
            }
        }
    }
    Icon::from_rgba(rgba, W as u32, H as u32).map_err(|e| format!("tray icon rgba failed: {e}"))
}
