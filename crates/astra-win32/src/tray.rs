use std::sync::mpsc::{self, Receiver};

use tray_icon::menu::{Menu, MenuEvent, MenuId, MenuItem, PredefinedMenuItem};
use tray_icon::{Icon, TrayIcon, TrayIconBuilder};
use windows_sys::Win32::Foundation::HWND;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    SW_HIDE, SW_RESTORE, SW_SHOW, SetForegroundWindow, ShowWindow,
};

use crate::TrayCommand;

/// Native Windows System Tray controller (`tray-icon` + context menu with Show, Mute, Deafen, Quit)
/// and window hide/restore helpers so closing the window minimizes to tray cleanly.
pub struct WindowsTrayController {
    tray: TrayIcon,
    id_show: MenuId,
    id_mute: MenuId,
    id_deafen: MenuId,
    id_quit: MenuId,
}

impl WindowsTrayController {
    /// Creates the Windows notification area icon and spawns a lightweight menu event forwarder.
    pub fn create() -> Result<(Self, Receiver<TrayCommand>), String> {
        let menu = Menu::new();
        let item_show = MenuItem::new("Открыть Astra Nexus", true, None);
        let item_mute = MenuItem::new("Микрофон (Mute / Unmute)", true, None);
        let item_deafen = MenuItem::new("Звук (Deafen / Undeafen)", true, None);
        let item_quit = MenuItem::new("Выйти из Astra Nexus", true, None);

        let id_show = item_show.id().clone();
        let id_mute = item_mute.id().clone();
        let id_deafen = item_deafen.id().clone();
        let id_quit = item_quit.id().clone();

        menu.append_items(&[
            &item_show,
            &PredefinedMenuItem::separator(),
            &item_mute,
            &item_deafen,
            &PredefinedMenuItem::separator(),
            &item_quit,
        ])
        .map_err(|e| format!("tray menu build failed: {e}"))?;

        let icon = build_astra_tray_icon(false)?;
        let tray = TrayIconBuilder::new()
            .with_menu(Box::new(menu))
            .with_tooltip("Astra Nexus")
            .with_icon(icon)
            .build()
            .map_err(|e| format!("TrayIconBuilder failed: {e}"))?;

        let (tx, rx) = mpsc::channel();
        let s_id = id_show.clone();
        let m_id = id_mute.clone();
        let d_id = id_deafen.clone();
        let q_id = id_quit.clone();

        std::thread::Builder::new()
            .name("astra-win32-tray-events".into())
            .spawn(move || {
                let menu_rx = MenuEvent::receiver();
                while let Ok(ev) = menu_rx.recv() {
                    let cmd = if ev.id == s_id {
                        Some(TrayCommand::ShowOrRestoreWindow)
                    } else if ev.id == m_id {
                        Some(TrayCommand::ToggleMute)
                    } else if ev.id == d_id {
                        Some(TrayCommand::ToggleDeafen)
                    } else if ev.id == q_id {
                        Some(TrayCommand::Quit)
                    } else {
                        None
                    };
                    if let Some(c) = cmd
                        && tx.send(c).is_err()
                    {
                        break;
                    }
                }
            })
            .map_err(|e| format!("tray event thread failed: {e}"))?;

        Ok((
            Self {
                tray,
                id_show,
                id_mute,
                id_deafen,
                id_quit,
            },
            rx,
        ))
    }

    pub fn set_unread_count(&self, unread: u32) {
        let tip = if unread == 0 {
            "Astra Nexus".to_string()
        } else {
            format!("Astra Nexus ({unread} непрочит.)")
        };
        let _ = self.tray.set_tooltip(Some(tip));
        if let Ok(icon) = build_astra_tray_icon(unread > 0) {
            let _ = self.tray.set_icon(Some(icon));
        }
    }

    pub fn menu_ids(&self) -> (&MenuId, &MenuId, &MenuId, &MenuId) {
        (&self.id_show, &self.id_mute, &self.id_deafen, &self.id_quit)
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
