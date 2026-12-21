#![cfg_attr(
    all(target_os = "windows", not(debug_assertions)),
    windows_subsystem = "windows"
)]

mod platform;
mod rtc;
mod runtime;
mod ui;

use gpui::{App, Bounds, TitlebarOptions, WindowBounds, WindowOptions, prelude::*, px, size};
use gpui_platform::application;
use tracing_subscriber::EnvFilter;

use crate::runtime::TokioBridge;
use crate::ui::AstraWorkspaceView;

const APP_WINDOW_TITLE: &str = "Astra Nexus";

fn panic_log_path() -> std::path::PathBuf {
    #[cfg(target_os = "windows")]
    let base = std::env::var_os("APPDATA")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
        .join("AstraNexusRust");
    #[cfg(not(target_os = "windows"))]
    let base = std::env::var_os("HOME")
        .map(|h| std::path::PathBuf::from(h).join(".astra-nexus-rust"))
        .unwrap_or_else(std::env::temp_dir);
    base.join("astra-panic.log")
}

fn install_panic_hook() {
    let prev = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let thread = std::thread::current()
            .name()
            .unwrap_or("<unnamed>")
            .to_string();
        let location = info
            .location()
            .map(|l| format!("{}:{}:{}", l.file(), l.line(), l.column()))
            .unwrap_or_else(|| "<unknown>".to_string());
        let payload = if let Some(s) = info.payload().downcast_ref::<&str>() {
            (*s).to_string()
        } else if let Some(s) = info.payload().downcast_ref::<String>() {
            s.clone()
        } else {
            "<non-string panic payload>".to_string()
        };
        let bt = std::backtrace::Backtrace::force_capture();
        tracing::error!(thread = %thread, location = %location, payload = %payload, "Unhandled panic\n{bt}");
        let log_path = panic_log_path();
        if let Some(parent) = log_path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if let Ok(mut file) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&log_path)
        {
            use std::io::Write;
            let _ = writeln!(
                file,
                "[thread={thread} location={location}] {payload}\n{bt}\n---"
            );
        }
        prev(info);
    }));
}

fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();
    install_panic_hook();

    #[cfg(target_os = "windows")]
    let _single_instance_guard = match astra_win32::single_instance::acquire_or_focus_existing(
        astra_win32::SINGLE_INSTANCE_MUTEX_NAME,
        APP_WINDOW_TITLE,
    ) {
        Ok(Some(guard)) => Some(guard),
        Ok(None) => {
            tracing::info!("Another Astra Nexus instance is already running; exiting.");
            return;
        }
        Err(err) => {
            tracing::warn!(%err, "Single-instance mutex check failed; continuing launch");
            None
        }
    };

    #[cfg(target_os = "windows")]
    if let Err(err) = astra_win32::toast::ensure_aumid_registered() {
        tracing::warn!(%err, "Windows HKCU AUMID registration skipped");
    }

    application().run(|cx: &mut App| {
        cx.set_global(TokioBridge::new());

        // Quit cleanly when the last desktop window closes so macOS never leaves background
        // session/realtime tasks running after the UI view drops.
        cx.on_window_closed(|cx, _window_id| {
            if cx.windows().is_empty() {
                cx.quit();
            }
        })
        .detach();

        let bounds = Bounds::centered(None, size(px(1160.0), px(740.0)), cx);
        let options = WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(bounds)),
            titlebar: Some(TitlebarOptions {
                title: Some(APP_WINDOW_TITLE.into()),
                ..Default::default()
            }),
            ..Default::default()
        };

        cx.open_window(options, |window, cx| {
            cx.new(|cx| AstraWorkspaceView::new(window, cx))
        })
        .detach_and_log_err(cx);

        cx.activate(true);
    });

    #[cfg(target_os = "windows")]
    drop(_single_instance_guard);
}
