use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use tray_icon::menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem};
use tray_icon::{Icon, MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use windows_sys::Win32::Foundation::HWND;
use windows_sys::Win32::System::Threading::GetCurrentThreadId;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, GetMessageW, MSG, PM_NOREMOVE, PeekMessageW, PostThreadMessageW, SW_HIDE,
    SW_RESTORE, SW_SHOW, SetForegroundWindow, ShowWindow, TranslateMessage, WM_QUIT, WM_USER,
};

use crate::TrayCommand;

const WM_ASTRA_UPDATE_UNREAD: u32 = WM_USER + 101;

/// Thread-safe (`Send + Sync`) native Windows System Tray controller running `tray-icon`
/// on a dedicated Win32 message-pump thread (`GetMessageW`) so context menu clicks and
/// unread badge updates work reliably alongside GPUI's window thread.
///
/// Uses `MenuEvent::set_event_handler` & `TrayIconEvent::set_event_handler` (zero leaked threads,
/// zero unbounded static `TRAY_CHANNEL` accumulation) and drops its `Sender<TrayCommand>` cleanly on `stop()`.
pub struct WindowsTrayController {
    thread_id: u32,
    unread_count: Arc<AtomicU32>,
    cmd_tx_slot: Arc<Mutex<Option<Sender<TrayCommand>>>>,
    join_handle: Option<JoinHandle<()>>,
}

impl WindowsTrayController {
    /// Creates the Windows notification area icon on a dedicated Win32 message-pump thread
    /// and returns a channel delivering `TrayCommand` menu activations.
    pub fn create() -> Result<(Self, Receiver<TrayCommand>), String> {
        let (ev_tx, ev_rx) = mpsc::channel();
        let cmd_tx_slot = Arc::new(Mutex::new(Some(ev_tx)));
        let cmd_tx_for_menu = cmd_tx_slot.clone();
        let cmd_tx_for_tray = cmd_tx_slot.clone();

        let (init_tx, init_rx) = mpsc::channel::<Result<u32, String>>();
        let unread_count = Arc::new(AtomicU32::new(0));
        let unread_for_thread = unread_count.clone();

        let join_handle = std::thread::Builder::new()
            .name("astra-win32-tray".into())
            .spawn(move || {
                let tid = unsafe { GetCurrentThreadId() };
                // Force creation of Win32 message queue before signaling ready.
                let mut msg: MSG = unsafe { std::mem::zeroed() };
                unsafe {
                    PeekMessageW(
                        &mut msg,
                        std::ptr::null_mut(),
                        WM_USER,
                        WM_USER,
                        PM_NOREMOVE,
                    );
                }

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

                // Direct non-blocking callbacks eliminate the leaked detached menu thread
                // and stop `TRAY_CHANNEL` from accumulating unbounded mouse-hover events.
                MenuEvent::set_event_handler(Some(move |ev: MenuEvent| {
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
                        && let Ok(guard) = cmd_tx_for_menu.lock()
                        && let Some(ref tx) = *guard
                    {
                        let _ = tx.send(c);
                    }
                }));

                TrayIconEvent::set_event_handler(Some(move |ev: TrayIconEvent| {
                    if let TrayIconEvent::Click {
                        button: MouseButton::Left,
                        button_state: MouseButtonState::Up,
                        ..
                    } = ev
                        && let Ok(guard) = cmd_tx_for_tray.lock()
                        && let Some(ref tx) = *guard
                    {
                        let _ = tx.send(TrayCommand::ShowOrRestoreWindow);
                    }
                }));

                let _ = init_tx.send(Ok(tid));
                let mut last_has_unread = false;

                unsafe {
                    while GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) > 0 {
                        if msg.message == WM_ASTRA_UPDATE_UNREAD {
                            let unread = unread_for_thread.load(Ordering::Relaxed);
                            let tip = if unread == 0 {
                                "Astra Nexus".to_string()
                            } else {
                                format!("Astra Nexus ({unread} непрочит.)")
                            };
                            let _ = tray.set_tooltip(Some(tip));
                            let has_unread = unread > 0;
                            if has_unread != last_has_unread {
                                last_has_unread = has_unread;
                                if let Ok(ic) = build_astra_tray_icon(has_unread) {
                                    let _ = tray.set_icon(Some(ic));
                                }
                            }
                            continue;
                        }
                        TranslateMessage(&msg);
                        DispatchMessageW(&msg);
                    }
                }
                MenuEvent::set_event_handler(None::<fn(MenuEvent)>);
                TrayIconEvent::set_event_handler(None::<fn(TrayIconEvent)>);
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
                cmd_tx_slot,
                join_handle: Some(join_handle),
            },
            ev_rx,
        ))
    }

    pub fn set_unread_count(&self, unread: u32) {
        let prev = self.unread_count.swap(unread, Ordering::Relaxed);
        if prev == unread {
            return;
        }
        if self.thread_id != 0 {
            unsafe {
                PostThreadMessageW(self.thread_id, WM_ASTRA_UPDATE_UNREAD, 0, 0);
            }
        }
    }

    pub fn stop(&mut self) {
        // Release cmd_tx immediately so downstream tray bridge thread & tokio forwarder exit cleanly.
        if let Ok(mut guard) = self.cmd_tx_slot.lock() {
            *guard = None;
        }
        MenuEvent::set_event_handler(None::<fn(MenuEvent)>);
        TrayIconEvent::set_event_handler(None::<fn(TrayIconEvent)>);
        if self.thread_id != 0 {
            for _ in 0..10 {
                let ok = unsafe { PostThreadMessageW(self.thread_id, WM_QUIT, 0, 0) };
                if ok != 0 {
                    break;
                }
                std::thread::sleep(Duration::from_millis(10));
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
