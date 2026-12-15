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

fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();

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
                title: Some("Astra Nexus (Rust + GPUI)".into()),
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
}
