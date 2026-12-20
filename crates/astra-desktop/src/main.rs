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

fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();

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
