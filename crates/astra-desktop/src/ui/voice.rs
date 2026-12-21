use std::cell::RefCell;
use std::collections::HashMap;
use std::f64::consts::TAU;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Instant;

use astra_core::models::{DmCallBanner, NexusUser};
use gpui::{
    AnyElement, App, BoxShadow, Context, Corners, ElementId, FontWeight, Image, ImageSource,
    MouseButton, Pixels, Point, RenderImage, Rgba, SharedString, div, img, linear_color_stop,
    linear_gradient, prelude::*, px, rgb, rgba,
};

use crate::platform::ScreenCaptureSource;
use crate::rtc::audio::AudioDevicesSnapshot;
use crate::rtc::voice_notes::CameraDeviceEntry;
use crate::rtc::{
    LOCAL_CAMERA_PREVIEW_IDENTITY, VideoTrackKind, VoiceConnectionState, VoiceParticipantView,
};
use crate::ui::avatar::render_nexus_avatar;
use crate::ui::settings_modal::{i32_to_slider_ratio, slider_ratio_to_i32};
use crate::ui::theme::AstraTheme;
use crate::ui::workspace::{AppScreen, AstraWorkspaceView, lookup_cached_avatar};

const CALL_ACCENT_OUTGOING: u32 = 0x7c3aed;
const CALL_ACCENT_VIDEO: u32 = 0x8b5cf6;
const CALL_ACCENT_ACTIVE: u32 = 0x10b981;
const CALL_ACCENT_WARN: u32 = 0xf59e0b;
const CALL_ACCENT_DANGER: u32 = 0xef4444;
const CALL_RING_CYCLE_SECS: f64 = 1.7;

/// Optional UI-only call screen preview activated explicitly via `ASTRA_CALL_UI_PREVIEW`.
#[cfg_attr(not(any(debug_assertions, test)), allow(dead_code))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CallUiPreviewMode {
    Outgoing,
    Incoming,
    Active,
    Stage,
}

impl CallUiPreviewMode {
    #[cfg(any(debug_assertions, test))]
    pub fn from_env_str(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "outgoing" | "out" => Some(Self::Outgoing),
            "incoming" | "in" => Some(Self::Incoming),
            "active" | "dock" | "connected" => Some(Self::Active),
            "stage" | "room" | "fullscreen" => Some(Self::Stage),
            _ => None,
        }
    }

    pub fn from_env() -> Option<Self> {
        #[cfg(any(debug_assertions, test))]
        {
            #[cfg(debug_assertions)]
            {
                std::env::var("ASTRA_CALL_UI_PREVIEW")
                    .ok()
                    .and_then(|v| Self::from_env_str(&v))
            }
            #[cfg(not(debug_assertions))]
            {
                None
            }
        }
        #[cfg(not(any(debug_assertions, test)))]
        {
            None
        }
    }
}

/// State for the floating Liquid Glass per-user playback volume menu opened via right-click
/// on voice channel members or call participant tiles.
#[derive(Debug, Clone)]
pub struct PeerVolumeContextMenuState {
    pub user_id: String,
    pub display_name: String,
    pub handle: String,
    pub anchor_pos: Point<Pixels>,
    pub dragging_slider: bool,
    pub track_left_px: f32,
    pub track_width_px: f32,
    pub suppress_next_backdrop_close: bool,
    pub slider_bounds: Rc<RefCell<Option<(f32, f32)>>>,
}

impl PeerVolumeContextMenuState {
    pub fn new(
        user_id: String,
        display_name: String,
        handle: String,
        anchor_pos: Point<Pixels>,
    ) -> Self {
        Self {
            user_id,
            display_name,
            handle,
            anchor_pos,
            dragging_slider: false,
            track_left_px: 0.0,
            track_width_px: 200.0,
            suppress_next_backdrop_close: false,
            slider_bounds: Rc::new(RefCell::new(None)),
        }
    }
}

/// UI state for the active LiveKit voice channel, video/screen streams, PTT mode, and pickers.
pub struct VoiceUiState {
    pub connection: VoiceConnectionState,
    pub participants: Vec<VoiceParticipantView>,
    pub local_speaking: bool,
    pub ping_ms: u32,
    pub ptt_mode: bool,
    pub ptt_active: bool,
    pub show_voice_stage: bool,
    pub show_audio_picker: bool,
    pub show_screen_picker: bool,
    pub peer_volume_menu: Option<PeerVolumeContextMenuState>,
    pub last_room_id: Option<String>,
    pub last_enable_camera: bool,
    pub capture_sources: Vec<ScreenCaptureSource>,
    pub selected_capture_source_id: Option<String>,
    pub capture_process_audio: bool,
    pub audio_devices: AudioDevicesSnapshot,
    pub camera_devices: Vec<CameraDeviceEntry>,
    pub camera_devices_loaded: bool,
    pub camera_devices_refreshing: bool,
    pub camera_devices_error: Option<String>,
    pub mic_unavailable_reason: Option<String>,
    pub video_frames: HashMap<(String, VideoTrackKind), Arc<RenderImage>>,
    // UI-only call presentation state (timers, animation phase, minimize toggle, preview)
    pub connected_at: Option<Instant>,
    pub ringing_started_at: Option<Instant>,
    pub ringing_call_key: Option<String>,
    pub outgoing_call_in_flight: bool,
    pub call_card_minimized: bool,
    pub call_pulse_phase_secs: f64,
    pub call_timer_active: bool,
    pub preview_mode: Option<CallUiPreviewMode>,
}

impl Default for VoiceUiState {
    fn default() -> Self {
        Self {
            connection: VoiceConnectionState::Disconnected,
            participants: Vec::new(),
            local_speaking: false,
            ping_ms: 0,
            ptt_mode: false,
            ptt_active: false,
            show_voice_stage: false,
            show_audio_picker: false,
            show_screen_picker: false,
            peer_volume_menu: None,
            last_room_id: None,
            last_enable_camera: false,
            capture_sources: Vec::new(),
            selected_capture_source_id: None,
            capture_process_audio: true,
            audio_devices: AudioDevicesSnapshot::default(),
            camera_devices: Vec::new(),
            camera_devices_loaded: false,
            camera_devices_refreshing: false,
            camera_devices_error: None,
            mic_unavailable_reason: None,
            video_frames: HashMap::new(),
            connected_at: None,
            ringing_started_at: None,
            ringing_call_key: None,
            outgoing_call_in_flight: false,
            call_card_minimized: false,
            call_pulse_phase_secs: 0.0,
            call_timer_active: false,
            preview_mode: None,
        }
    }
}

impl VoiceUiState {
    pub fn is_active(&self) -> bool {
        !matches!(self.connection, VoiceConnectionState::Disconnected)
    }

    pub fn connected_room_id(&self) -> Option<&str> {
        match &self.connection {
            VoiceConnectionState::Connecting { room_id }
            | VoiceConnectionState::Reconnecting { room_id, .. }
            | VoiceConnectionState::Connected { room_id, .. } => Some(room_id.as_str()),
            _ => None,
        }
    }

    pub fn active_or_failed_room_id(&self) -> Option<&str> {
        self.connected_room_id().or(self.last_room_id.as_deref())
    }

    /// Replaces the frame for `(identity, kind)` and immediately frees the previous `RenderImage`
    /// via `cx.drop_image(old, None)` — works even when the window is minimized/hidden/cloaked so
    /// VRAM/RAM never leaks at 30 FPS!
    pub fn push_video_frame(
        &mut self,
        identity: String,
        kind: VideoTrackKind,
        frame: Arc<RenderImage>,
        cx: &mut App,
    ) {
        if let Some(old) = self.video_frames.insert((identity, kind), frame) {
            cx.drop_image(old, None);
        }
    }

    pub fn remove_video_frame(&mut self, identity: &str, kind: VideoTrackKind, cx: &mut App) {
        if let Some(old) = self.video_frames.remove(&(identity.to_string(), kind)) {
            cx.drop_image(old, None);
        }
    }

    pub fn clear_all_video_frames(&mut self, cx: &mut App) {
        for (_, old) in self.video_frames.drain() {
            cx.drop_image(old, None);
        }
    }
}

pub fn format_call_duration(total_secs: u64) -> String {
    let hrs = total_secs / 3_600;
    let mins = (total_secs % 3_600) / 60;
    let secs = total_secs % 60;
    if hrs > 0 {
        format!("{hrs}:{mins:02}:{secs:02}")
    } else {
        format!("{mins:02}:{secs:02}")
    }
}

/// Computes `(diameter_px, alpha)` for concentric call halo ripples (`1.7s` period matching Electron `.ringing-violet-glow`).
pub fn call_ring_pulse_sample(phase_secs: f64, ring_offset: f32) -> (f32, f32) {
    let normalized = ((phase_secs.max(0.0) / CALL_RING_CYCLE_SECS) as f32 + ring_offset).fract();
    let t = if normalized < 0.0 {
        normalized + 1.0
    } else {
        normalized
    };
    let eased = 1.0 - (1.0 - t) * (1.0 - t);
    let diameter = 96.0 + 50.0 * eased;
    let fade = (1.0 - t).powf(1.35);
    let intro = (t * 6.0).min(1.0);
    let alpha = (0.50 * fade * intro).clamp(0.0, 0.52);
    (diameter, alpha)
}

/// Computes bar height (`px`) for the 12-bar live audio equalizer matching `CallOverlayView.tsx`.
pub fn equalizer_bar_height(index: usize, phase_secs: f64, active: bool) -> f32 {
    if !active {
        return 4.0;
    }
    let idx = index as f64;
    let wave_a = (phase_secs * 6.4 + idx * 0.72).sin() * 0.5 + 0.5;
    let wave_b = (phase_secs * 9.8 + ((index * 37) % 10) as f64 * 0.65).cos() * 0.5 + 0.5;
    let envelope = (wave_a * 0.62 + wave_b * 0.38).clamp(0.0, 1.0) as f32;
    6.0 + envelope * 16.0
}

pub fn resolve_voice_participant_user<'a>(
    identity: &str,
    display_name: &str,
    users: &'a HashMap<String, NexusUser>,
) -> Option<&'a NexusUser> {
    users.get(identity).or_else(|| {
        users.values().find(|u| {
            u.id == identity
                || u.username.eq_ignore_ascii_case(identity)
                || (!display_name.is_empty() && u.effective_display_name() == display_name)
        })
    })
}

/// Resolves `(peer_seed, display_name, handle_text, Option<&NexusUser>)` for an incoming or outgoing DM call.
pub fn resolve_dm_call_peer<'a>(
    banner: &DmCallBanner,
    users: &'a HashMap<String, NexusUser>,
) -> (String, String, String, Option<&'a NexusUser>) {
    let target_id = if banner.incoming {
        banner.caller_id.trim()
    } else {
        banner.target_user_id.trim()
    };
    let user = if !target_id.is_empty() {
        resolve_voice_participant_user(target_id, "", users)
    } else if banner.incoming && !banner.caller_name.trim().is_empty() {
        resolve_voice_participant_user("", banner.caller_name.trim(), users)
    } else {
        None
    };

    let seed = user
        .map(|u| u.id.clone())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| {
            if !target_id.is_empty() {
                target_id.to_string()
            } else {
                banner.channel_id.clone()
            }
        });

    let display_name = user
        .map(|u| u.effective_display_name().trim().to_string())
        .filter(|s| !s.is_empty())
        .or_else(|| {
            if banner.incoming && !banner.caller_name.trim().is_empty() {
                Some(banner.caller_name.trim().to_string())
            } else if !target_id.is_empty() {
                Some(target_id.to_string())
            } else {
                None
            }
        })
        .unwrap_or_else(|| "Собеседник".to_string());

    let handle = user
        .map(|u| u.username.trim())
        .filter(|u| !u.is_empty())
        .map(|u| format!("@{u}"))
        .unwrap_or_default();

    (seed, display_name, handle, user)
}

fn rgba_u32(hex_rgb: u32, alpha: f32) -> Rgba {
    let base = rgb(hex_rgb);
    Rgba {
        r: base.r,
        g: base.g,
        b: base.b,
        a: alpha.clamp(0.0, 1.0),
    }
}

fn glow_shadow(hex_rgb: u32, alpha: f32, blur: f32) -> Vec<BoxShadow> {
    vec![BoxShadow::new(px(0.0), px(0.0), rgba_u32(hex_rgb, alpha).into()).blur_radius(px(blur))]
}

fn voice_speaking_glow() -> Vec<BoxShadow> {
    glow_shadow(CALL_ACCENT_ACTIVE, 0.42, 16.0)
}

fn extract_user_avatar_raw(user: Option<&NexusUser>) -> &str {
    user.and_then(|u| {
        u.custom_avatar_url
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .or(Some(u.avatar.as_str()))
    })
    .unwrap_or("")
}

#[allow(clippy::too_many_arguments)]
fn render_animated_avatar_stage(
    size_px: f32,
    seed: &str,
    raw_avatar: &str,
    display_name: &str,
    cached_avatar: Option<Arc<Image>>,
    accent_hex: u32,
    pulse_phase_secs: f64,
    is_pulsing: bool,
    is_speaking: bool,
) -> gpui::Div {
    let stage_box = (size_px + 56.0).max(140.0);
    let (d1, a1) = call_ring_pulse_sample(pulse_phase_secs, 0.0);
    let (d2, a2) = call_ring_pulse_sample(pulse_phase_secs, 0.5);
    let ring_scale = size_px / 92.0;

    let mut stage = div()
        .relative()
        .size(px(stage_box))
        .flex_shrink_0()
        .flex()
        .items_center()
        .justify_center();

    if is_pulsing {
        for (diam, alpha) in [(d1 * ring_scale, a1), (d2 * ring_scale, a2)] {
            stage = stage.child(
                div()
                    .absolute()
                    .inset_0()
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(
                        div()
                            .size(px(diam.min(stage_box)))
                            .rounded_full()
                            .bg(rgba_u32(accent_hex, alpha * 0.14))
                            .border(px(1.5))
                            .border_color(rgba_u32(accent_hex, alpha)),
                    ),
            );
        }
    }

    let halo_border = if is_speaking {
        AstraTheme::online()
    } else if is_pulsing {
        rgba_u32(accent_hex, 0.62)
    } else {
        rgba(0xffffff2e)
    };

    stage.child(
        div()
            .p(px(4.0))
            .rounded_full()
            .bg(rgba(0x0b08167a))
            .border_2()
            .border_color(halo_border)
            .when(is_pulsing, |d| {
                let pulse_glow = 0.25
                    + 0.15
                        * ((pulse_phase_secs * TAU / CALL_RING_CYCLE_SECS).sin() as f32 * 0.5
                            + 0.5);
                d.shadow(glow_shadow(accent_hex, pulse_glow, 22.0))
            })
            .when(!is_pulsing && is_speaking, |d| {
                d.shadow(voice_speaking_glow())
            })
            .child(render_nexus_avatar(
                size_px,
                seed,
                raw_avatar,
                display_name,
                cached_avatar,
                false,
                true,
                is_speaking,
            )),
    )
}

#[allow(clippy::too_many_arguments)]
fn render_call_circle_button(
    id: impl Into<ElementId>,
    size_px: f32,
    bg_color: Rgba,
    hover_bg: Rgba,
    border_color: Option<Rgba>,
    shadow: Vec<BoxShadow>,
    icon_glyph: &'static str,
    caption: Option<&'static str>,
    caption_color: Rgba,
    on_click: impl Fn(&gpui::ClickEvent, &mut gpui::Window, &mut gpui::App) + 'static,
) -> gpui::Div {
    let mut btn = div()
        .id(id)
        .size(px(size_px))
        .rounded_full()
        .cursor_pointer()
        .bg(bg_color)
        .hover(move |s| s.bg(hover_bg))
        .flex()
        .items_center()
        .justify_center()
        .text_size(px((size_px * 0.36).clamp(13.0, 22.0)))
        .font_weight(FontWeight::BOLD)
        .text_color(AstraTheme::text_primary())
        .shadow(shadow)
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_click(on_click)
        .child(icon_glyph);

    if let Some(bc) = border_color {
        btn = btn.border_1().border_color(bc);
    }

    let mut col = div()
        .flex()
        .flex_col()
        .items_center()
        .gap(px(7.0))
        .child(btn);
    if let Some(label) = caption {
        col = col.child(
            div()
                .text_size(px(11.0))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(caption_color)
                .child(label),
        );
    }
    col
}

pub struct DmCallOverlayProps<'a> {
    pub banner: &'a DmCallBanner,
    pub users: &'a HashMap<String, NexusUser>,
    pub avatar_cache: &'a HashMap<String, Arc<Image>>,
    pub minimized: bool,
    pub elapsed_secs: u64,
    pub pulse_phase_secs: f64,
}

/// Renders either a centered Liquid Glass DM call card (outgoing/incoming) or a compact minimized floating pill.
pub fn render_dm_call_overlay(
    props: DmCallOverlayProps<'_>,
    cx: &mut Context<AstraWorkspaceView>,
) -> AnyElement {
    let banner = props.banner;
    let is_incoming = banner.incoming;
    let with_video = banner.with_video;
    let (peer_seed, peer_name, peer_handle, peer_user) = resolve_dm_call_peer(banner, props.users);
    let peer_raw_av = extract_user_avatar_raw(peer_user);
    let peer_cached_av = lookup_cached_avatar(peer_user, peer_raw_av, props.avatar_cache);

    let (accent_hex, border_col, badge_bg, badge_border, badge_text_col, kind_label, wait_label) =
        match (is_incoming, with_video) {
            (true, true) => (
                CALL_ACCENT_VIDEO,
                rgba(0xa78bfa78),
                rgba(0x7c3aed38),
                rgba(0xa78bfa78),
                rgb(0xede9fe),
                "Входящий видеозвонок",
                "Входящий видеовызов…",
            ),
            (true, false) => (
                CALL_ACCENT_ACTIVE,
                rgba(0x10b98170),
                AstraTheme::emerald_soft_bg(),
                rgba(0x10b98170),
                AstraTheme::emerald_text(),
                "Входящий аудиозвонок",
                "Входящий вызов…",
            ),
            (false, true) => (
                CALL_ACCENT_VIDEO,
                rgba(0xa78bfa70),
                rgba(0x7c3aed38),
                rgba(0xa78bfa70),
                rgb(0xede9fe),
                "Исходящий видеозвонок",
                "Ожидание ответа…",
            ),
            (false, false) => (
                CALL_ACCENT_OUTGOING,
                rgba(0x8b5cf670),
                rgba(0x7c3aed34),
                rgba(0x8b5cf670),
                rgb(0xddd6fe),
                "Исходящий аудиозвонок",
                "Ожидание ответа…",
            ),
        };
    let timer_label = format_call_duration(props.elapsed_secs);
    let subtitle = if peer_handle.is_empty() {
        wait_label.to_string()
    } else {
        format!("{peer_handle} • {wait_label}")
    };

    if props.minimized {
        let accept_a = banner.clone();
        let accept_v = banner.clone();
        let decline_b = banner.clone();
        let cancel_b = banner.clone();

        return div()
            .w_full()
            .px_4()
            .pt_1()
            .flex()
            .justify_center()
            .child(
                div()
                    .id("dm-call-mini-pill")
                    .relative()
                    .w_full()
                    .max_w(px(520.0))
                    .rounded(px(18.0))
                    .overflow_hidden()
                    .occlude()
                    .border_1()
                    .border_color(border_col)
                    .shadow(AstraTheme::island_shadows())
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_mouse_move(
                        cx.listener(|this, ev, _, cx| this.handle_glass_cursor_move(ev, cx)),
                    )
                    .px_3()
                    .py(px(8.0))
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_3()
                    .child(AstraTheme::glass_backdrop_layer(
                        Corners::all(px(18.0)),
                        AstraTheme::call_dock_glass_params(accent_hex),
                    ))
                    .child(
                        div()
                            .id("btn-dm-call-expand")
                            .min_w_0()
                            .flex_1()
                            .cursor_pointer()
                            .flex()
                            .items_center()
                            .gap(px(10.0))
                            .on_click(cx.listener(|this, _, _, cx| {
                                if let AppScreen::Workspace(ref mut w) = this.screen {
                                    w.voice_ui.call_card_minimized = false;
                                    cx.notify();
                                }
                            }))
                            .child(render_nexus_avatar(
                                32.0,
                                &peer_seed,
                                peer_raw_av,
                                &peer_name,
                                peer_cached_av,
                                false,
                                true,
                                false,
                            ))
                            .child(
                                div()
                                    .min_w_0()
                                    .flex_1()
                                    .flex()
                                    .flex_col()
                                    .child(
                                        div()
                                            .flex()
                                            .items_center()
                                            .gap(px(6.0))
                                            .child(
                                                div()
                                                    .size(px(7.0))
                                                    .flex_shrink_0()
                                                    .rounded_full()
                                                    .bg(rgba_u32(accent_hex, 0.95)),
                                            )
                                            .child(
                                                div()
                                                    .truncate()
                                                    .text_xs()
                                                    .font_weight(FontWeight::BOLD)
                                                    .text_color(AstraTheme::text_primary())
                                                    .child(peer_name),
                                            )
                                            .child(
                                                div()
                                                    .flex_shrink_0()
                                                    .px(px(6.0))
                                                    .py(px(1.0))
                                                    .rounded_full()
                                                    .bg(badge_bg)
                                                    .text_size(px(10.0))
                                                    .font_weight(FontWeight::BOLD)
                                                    .text_color(badge_text_col)
                                                    .child(timer_label),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .truncate()
                                            .text_size(px(11.0))
                                            .text_color(AstraTheme::text_secondary())
                                            .child(kind_label),
                                    ),
                            ),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .flex()
                            .items_center()
                            .gap(px(6.0))
                            .child(
                                div()
                                    .id("btn-dm-call-expand-icon")
                                    .size(px(30.0))
                                    .rounded_full()
                                    .cursor_pointer()
                                    .bg(AstraTheme::pill_idle())
                                    .hover(|s| s.bg(AstraTheme::pill_hover()))
                                    .border_1()
                                    .border_color(AstraTheme::divider())
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .text_xs()
                                    .text_color(AstraTheme::text_light())
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        if let AppScreen::Workspace(ref mut w) = this.screen {
                                            w.voice_ui.call_card_minimized = false;
                                            cx.notify();
                                        }
                                    }))
                                    .child("⤢"),
                            )
                            .when(is_incoming, |row| {
                                row.child(
                                    div()
                                        .id("btn-accept-audio-call")
                                        .size(px(30.0))
                                        .rounded_full()
                                        .cursor_pointer()
                                        .bg(AstraTheme::accent_e2ee())
                                        .hover(|s| s.bg(rgb(0x34d399)))
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .text_xs()
                                        .font_weight(FontWeight::BOLD)
                                        .text_color(AstraTheme::text_primary())
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.accept_incoming_call(accept_a.clone(), false, cx);
                                        }))
                                        .child("📞"),
                                )
                                .child(
                                    div()
                                        .id("btn-accept-video-call")
                                        .size(px(30.0))
                                        .rounded_full()
                                        .cursor_pointer()
                                        .bg(AstraTheme::accent_primary())
                                        .hover(|s| s.bg(AstraTheme::accent_primary_hover()))
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .text_xs()
                                        .font_weight(FontWeight::BOLD)
                                        .text_color(AstraTheme::text_primary())
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.accept_incoming_call(accept_v.clone(), true, cx);
                                        }))
                                        .child("📹"),
                                )
                                .child(
                                    div()
                                        .id("btn-decline-call")
                                        .size(px(30.0))
                                        .rounded_full()
                                        .cursor_pointer()
                                        .bg(AstraTheme::accent_danger())
                                        .hover(|s| s.bg(rgb(0xf87171)))
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .text_xs()
                                        .font_weight(FontWeight::BOLD)
                                        .text_color(AstraTheme::text_primary())
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.decline_incoming_call(decline_b.clone(), cx);
                                        }))
                                        .child("✕"),
                                )
                            })
                            .when(!is_incoming, |row| {
                                row.child(
                                    div()
                                        .id("btn-cancel-outgoing-call")
                                        .h(px(30.0))
                                        .px_3()
                                        .rounded_full()
                                        .cursor_pointer()
                                        .bg(AstraTheme::accent_danger())
                                        .hover(|s| s.bg(rgb(0xf87171)))
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .text_xs()
                                        .font_weight(FontWeight::BOLD)
                                        .text_color(AstraTheme::text_primary())
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.cancel_outgoing_call(cancel_b.clone(), cx);
                                        }))
                                        .child("✕ Отменить"),
                                )
                            }),
                    ),
            )
            .into_any_element();
    }

    let accept_a = banner.clone();
    let decline_b = banner.clone();
    let cancel_b = banner.clone();
    let dot_pulse = 0.55
        + 0.45 * ((props.pulse_phase_secs * TAU / CALL_RING_CYCLE_SECS).sin() as f32 * 0.5 + 0.5);

    div()
        .id("dm-call-overlay-scrim")
        .absolute()
        .top(px(58.0))
        .left_0()
        .right_0()
        .bottom_0()
        .px_4()
        .pb_4()
        .bg(rgba(0x05030d48))
        .on_mouse_move(cx.listener(|this, ev, _, cx| this.handle_glass_cursor_move(ev, cx)))
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .flex()
        .items_center()
        .justify_center()
        .child(
            div()
                .id("dm-call-card")
                .relative()
                .w(px(396.0))
                .max_w_full()
                .rounded(px(26.0))
                .overflow_hidden()
                .occlude()
                .border_1()
                .border_color(border_col)
                .shadow(AstraTheme::island_shadows())
                .on_mouse_move(cx.listener(|this, ev, _, cx| this.handle_glass_cursor_move(ev, cx)))
                .p_6()
                .flex()
                .flex_col()
                .items_center()
                .gap_4()
                .child(AstraTheme::glass_backdrop_layer(
                    Corners::all(px(26.0)),
                    AstraTheme::call_card_glass_params(accent_hex),
                ))
                // Top aura sheen matching inlaid faceted glass aesthetic
                .child(
                    div()
                        .absolute()
                        .inset_0()
                        .rounded(px(25.0))
                        .bg(linear_gradient(
                            180.0,
                            linear_color_stop(rgba_u32(accent_hex, 0.14), 0.0),
                            linear_color_stop(rgba(0xffffff00), 0.36),
                        )),
                )
                // Top status pill row + minimize control
                .child(
                    div()
                        .relative()
                        .w_full()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap_2()
                        .child(div().size(px(28.0)).flex_shrink_0())
                        .child(
                            div()
                                .px_3()
                                .py(px(5.0))
                                .rounded_full()
                                .bg(badge_bg)
                                .border_1()
                                .border_color(badge_border)
                                .flex()
                                .items_center()
                                .gap(px(7.0))
                                .child(
                                    div()
                                        .size(px(7.0))
                                        .flex_shrink_0()
                                        .rounded_full()
                                        .bg(rgba_u32(accent_hex, dot_pulse)),
                                )
                                .child(
                                    div()
                                        .text_xs()
                                        .font_weight(FontWeight::BOLD)
                                        .text_color(badge_text_col)
                                        .child(kind_label),
                                )
                                .child(
                                    div()
                                        .h(px(19.0))
                                        .px(px(6.0))
                                        .rounded_full()
                                        .bg(rgba(0x05030d5c))
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .text_size(px(10.5))
                                        .line_height(px(12.0))
                                        .font_weight(FontWeight::BOLD)
                                        .text_color(AstraTheme::text_light())
                                        .child(timer_label),
                                ),
                        )
                        .child(
                            div()
                                .id("btn-dm-call-minimize")
                                .size(px(28.0))
                                .flex_shrink_0()
                                .rounded_full()
                                .cursor_pointer()
                                .bg(AstraTheme::pill_idle())
                                .hover(|s| s.bg(AstraTheme::pill_hover()))
                                .border_1()
                                .border_color(AstraTheme::divider())
                                .flex()
                                .items_center()
                                .justify_center()
                                .text_xs()
                                .font_weight(FontWeight::BOLD)
                                .text_color(AstraTheme::text_secondary())
                                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                                .on_click(cx.listener(|this, _, _, cx| {
                                    if let AppScreen::Workspace(ref mut w) = this.screen {
                                        w.voice_ui.call_card_minimized = true;
                                        cx.notify();
                                    }
                                }))
                                .child("—"),
                        ),
                )
                // Animated concentric pulse rings + avatar
                .child(render_animated_avatar_stage(
                    92.0,
                    &peer_seed,
                    peer_raw_av,
                    &peer_name,
                    peer_cached_av,
                    accent_hex,
                    props.pulse_phase_secs,
                    true,
                    false,
                ))
                // Name & handle / waiting status
                .child(
                    div()
                        .relative()
                        .w_full()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .items_center()
                        .gap(px(4.0))
                        .child(
                            div()
                                .max_w_full()
                                .truncate()
                                .text_center()
                                .text_size(px(22.0))
                                .font_weight(FontWeight::BOLD)
                                .text_color(AstraTheme::text_primary())
                                .child(peer_name),
                        )
                        .child(
                            div()
                                .max_w_full()
                                .truncate()
                                .text_center()
                                .text_size(px(12.5))
                                .text_color(AstraTheme::text_secondary())
                                .child(subtitle),
                        ),
                )
                // Bottom circular action controls
                .child(
                    div()
                        .relative()
                        .mt_2()
                        .flex()
                        .items_start()
                        .justify_center()
                        .gap(px(22.0))
                        .when(is_incoming && !with_video, |row| {
                            let accept_audio = accept_a.clone();
                            let accept_video = accept_a.clone();
                            let decline = decline_b.clone();
                            row.child(render_call_circle_button(
                                "btn-accept-audio-call",
                                56.0,
                                AstraTheme::accent_e2ee(),
                                rgb(0x34d399),
                                None,
                                glow_shadow(CALL_ACCENT_ACTIVE, 0.45, 18.0),
                                "📞",
                                Some("Принять"),
                                AstraTheme::text_primary(),
                                cx.listener(move |this, _, _, cx| {
                                    this.accept_incoming_call(accept_audio.clone(), false, cx);
                                }),
                            ))
                            .child(render_call_circle_button(
                                "btn-accept-video-call",
                                56.0,
                                AstraTheme::accent_primary(),
                                AstraTheme::accent_primary_hover(),
                                None,
                                glow_shadow(CALL_ACCENT_VIDEO, 0.45, 18.0),
                                "📹",
                                Some("С видео"),
                                AstraTheme::text_primary(),
                                cx.listener(move |this, _, _, cx| {
                                    this.accept_incoming_call(accept_video.clone(), true, cx);
                                }),
                            ))
                            .child(render_call_circle_button(
                                "btn-decline-call",
                                56.0,
                                AstraTheme::accent_danger(),
                                rgb(0xf87171),
                                None,
                                glow_shadow(CALL_ACCENT_DANGER, 0.45, 18.0),
                                "✕",
                                Some("Отклонить"),
                                AstraTheme::text_primary(),
                                cx.listener(move |this, _, _, cx| {
                                    this.decline_incoming_call(decline.clone(), cx);
                                }),
                            ))
                        })
                        .when(is_incoming && with_video, |row| {
                            let accept_audio = accept_a.clone();
                            let accept_video = accept_a.clone();
                            let decline = decline_b.clone();
                            row.child(render_call_circle_button(
                                "btn-accept-audio-call",
                                56.0,
                                AstraTheme::accent_e2ee(),
                                rgb(0x34d399),
                                None,
                                glow_shadow(CALL_ACCENT_ACTIVE, 0.45, 18.0),
                                "📞",
                                Some("Принять аудио"),
                                AstraTheme::text_primary(),
                                cx.listener(move |this, _, _, cx| {
                                    this.accept_incoming_call(accept_audio.clone(), false, cx);
                                }),
                            ))
                            .child(render_call_circle_button(
                                "btn-accept-video-call",
                                56.0,
                                AstraTheme::accent_primary(),
                                AstraTheme::accent_primary_hover(),
                                None,
                                glow_shadow(CALL_ACCENT_VIDEO, 0.45, 18.0),
                                "📹",
                                Some("Принять видео"),
                                AstraTheme::text_primary(),
                                cx.listener(move |this, _, _, cx| {
                                    this.accept_incoming_call(accept_video.clone(), true, cx);
                                }),
                            ))
                            .child(render_call_circle_button(
                                "btn-decline-call",
                                56.0,
                                AstraTheme::accent_danger(),
                                rgb(0xf87171),
                                None,
                                glow_shadow(CALL_ACCENT_DANGER, 0.45, 18.0),
                                "✕",
                                Some("Отклонить"),
                                AstraTheme::text_primary(),
                                cx.listener(move |this, _, _, cx| {
                                    this.decline_incoming_call(decline.clone(), cx);
                                }),
                            ))
                        })
                        .when(!is_incoming, |row| {
                            let cancel = cancel_b.clone();
                            row.child(render_call_circle_button(
                                "btn-cancel-outgoing-call",
                                54.0,
                                AstraTheme::accent_danger(),
                                rgb(0xf87171),
                                None,
                                glow_shadow(CALL_ACCENT_DANGER, 0.48, 18.0),
                                "✕",
                                Some("Отменить"),
                                AstraTheme::text_light(),
                                cx.listener(move |this, _, _, cx| {
                                    this.cancel_outgoing_call(cancel.clone(), cx);
                                }),
                            ))
                        }),
                ),
        )
        .into_any_element()
}

pub struct ActiveCallDockProps<'a> {
    pub room_label: &'a str,
    pub dm_peer: Option<&'a NexusUser>,
    pub avatar_cache: &'a HashMap<String, Arc<Image>>,
    pub connection: &'a VoiceConnectionState,
    pub participants_count: usize,
    pub local_speaking: bool,
    pub ping_ms: u32,
    pub elapsed_secs: u64,
    pub show_voice_stage: bool,
    pub can_retry: bool,
    pub ptt_mode: bool,
    pub ptt_active: bool,
    pub ptt_hotkey: &'a str,
    pub show_audio_picker: bool,
    pub show_screen_picker: bool,
    pub capture_sources: &'a [ScreenCaptureSource],
    pub selected_source_id: Option<&'a str>,
    pub capture_process_audio: bool,
    pub devices: &'a AudioDevicesSnapshot,
    pub mic_unavailable_reason: Option<&'a str>,
}

fn render_dock_icon_circle(
    id: impl Into<ElementId>,
    size_px: f32,
    glyph: &'static str,
    active: bool,
    danger: bool,
    on_click: impl Fn(&gpui::ClickEvent, &mut gpui::Window, &mut gpui::App) + 'static,
) -> gpui::Stateful<gpui::Div> {
    let (bg, hover_bg, border, text_col, sh) = if danger {
        (
            rgba(0xef444438),
            rgba(0xef444458),
            rgba(0xef444478),
            AstraTheme::danger_text(),
            vec![],
        )
    } else if active {
        (
            AstraTheme::accent_primary(),
            AstraTheme::accent_primary_hover(),
            rgba(0xa78bfa99),
            AstraTheme::text_primary(),
            glow_shadow(CALL_ACCENT_OUTGOING, 0.40, 12.0),
        )
    } else {
        (
            AstraTheme::pill_idle(),
            AstraTheme::pill_hover(),
            AstraTheme::divider(),
            AstraTheme::text_primary(),
            vec![],
        )
    };

    div()
        .id(id)
        .size(px(size_px))
        .flex_shrink_0()
        .rounded_full()
        .cursor_pointer()
        .bg(bg)
        .hover(move |s| s.bg(hover_bg))
        .border_1()
        .border_color(border)
        .shadow(sh)
        .flex()
        .items_center()
        .justify_center()
        .text_size(px((size_px * 0.42).clamp(12.0, 15.0)))
        .text_color(text_col)
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_click(on_click)
        .child(glyph)
}

fn render_ptt_mode_pill(
    ptt_mode: bool,
    ptt_active: bool,
    ptt_hotkey: &str,
    cx: &mut Context<AstraWorkspaceView>,
) -> gpui::Stateful<gpui::Div> {
    div()
        .id("btn-voice-ptt-mode")
        .h(px(32.0))
        .flex_shrink_0()
        .px(px(10.0))
        .rounded_full()
        .cursor_pointer()
        .bg(if ptt_active {
            AstraTheme::accent_e2ee()
        } else if ptt_mode {
            AstraTheme::active_channel_bg()
        } else {
            AstraTheme::pill_idle()
        })
        .hover(|s| s.bg(AstraTheme::pill_hover()))
        .border_1()
        .border_color(if ptt_mode {
            AstraTheme::accent_primary()
        } else {
            AstraTheme::divider()
        })
        .flex()
        .items_center()
        .justify_center()
        .text_xs()
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(if ptt_active {
            AstraTheme::bg_void()
        } else {
            AstraTheme::text_primary()
        })
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_click(cx.listener(|this, _, _, cx| {
            this.toggle_ptt_mode(cx);
        }))
        .child(if ptt_active {
            "PTT (В ЭФИРЕ)".to_string()
        } else if ptt_mode {
            format!("PTT ({ptt_hotkey})")
        } else {
            "VAD".to_string()
        })
}

fn render_rnnoise_pill(
    rnnoise_on: bool,
    cx: &mut Context<AstraWorkspaceView>,
) -> gpui::Stateful<gpui::Div> {
    div()
        .id("btn-voice-rnnoise")
        .h(px(32.0))
        .flex_shrink_0()
        .px(px(10.0))
        .rounded_full()
        .cursor_pointer()
        .bg(if rnnoise_on {
            AstraTheme::emerald_soft_bg()
        } else {
            AstraTheme::pill_idle()
        })
        .hover(|s| s.bg(AstraTheme::pill_hover()))
        .border_1()
        .border_color(if rnnoise_on {
            AstraTheme::accent_e2ee()
        } else {
            AstraTheme::divider()
        })
        .flex()
        .items_center()
        .justify_center()
        .text_xs()
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(if rnnoise_on {
            AstraTheme::emerald_text()
        } else {
            AstraTheme::text_muted()
        })
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_click(cx.listener(|this, _, _, cx| {
            this.toggle_noise_suppression(cx);
        }))
        .child("Шумодав")
}

/// Floating centered Liquid Glass call dock (and screen/audio pickers) replacing the old flat bar.
pub fn render_active_call_dock(
    props: ActiveCallDockProps<'_>,
    cx: &mut Context<AstraWorkspaceView>,
) -> gpui::Div {
    let is_connected = matches!(props.connection, VoiceConnectionState::Connected { .. });
    let is_reconnecting = matches!(props.connection, VoiceConnectionState::Reconnecting { .. });
    let can_control_media = is_connected || is_reconnecting;
    let is_failed = matches!(props.connection, VoiceConnectionState::Failed(_));
    let mic_broken = can_control_media && props.mic_unavailable_reason.is_some();

    let (
        status_text,
        status_color,
        accent_hex,
        border_col,
        muted,
        deafened,
        camera_on,
        screen_on,
        rnnoise_on,
    ) = match props.connection {
        VoiceConnectionState::Connecting { .. } => (
            "Подключение к голосу…".to_string(),
            AstraTheme::warn_text(),
            CALL_ACCENT_OUTGOING,
            rgba(0xa78bfa66),
            false,
            false,
            false,
            false,
            false,
        ),
        VoiceConnectionState::Reconnecting {
            muted,
            deafened,
            camera_on,
            screen_share_on,
            noise_suppression,
            ..
        } => (
            format!(
                "Переподключение… • Участников: {}",
                props.participants_count
            ),
            AstraTheme::warn_text(),
            CALL_ACCENT_WARN,
            rgba(0xf59e0b78),
            *muted,
            *deafened,
            *camera_on,
            *screen_share_on,
            *noise_suppression,
        ),
        VoiceConnectionState::Connected {
            muted,
            deafened,
            camera_on,
            screen_share_on,
            noise_suppression,
            ..
        } => (
            if props.local_speaking && !muted {
                format!("Говорит • Участников: {}", props.participants_count)
            } else {
                format!("В эфире • Участников: {}", props.participants_count)
            },
            AstraTheme::emerald_text(),
            CALL_ACCENT_ACTIVE,
            rgba(0x10b98166),
            *muted,
            *deafened,
            *camera_on,
            *screen_share_on,
            *noise_suppression,
        ),
        VoiceConnectionState::Failed(err) => (
            format!("Ошибка: {err}"),
            AstraTheme::danger_text(),
            CALL_ACCENT_DANGER,
            rgba(0xef444478),
            false,
            false,
            false,
            false,
            false,
        ),
        VoiceConnectionState::Disconnected => (
            "Отключено".to_string(),
            AstraTheme::text_muted(),
            CALL_ACCENT_OUTGOING,
            AstraTheme::glass_bar_contour(),
            false,
            false,
            false,
            false,
            false,
        ),
    };

    let leave_label = if can_control_media {
        "✕ Выйти"
    } else if is_failed {
        "Закрыть"
    } else {
        "Отмена"
    };

    let duration_label = format_call_duration(props.elapsed_secs);

    let mut wrapper = div()
        .w_full()
        .px_4()
        .pb_3()
        .pt_1()
        .flex()
        .flex_col()
        .items_center()
        .gap_2();

    // Floating WGC screen / window picker popover above the dock
    if props.show_screen_picker {
        let selected_src = props
            .selected_source_id
            .and_then(|id| props.capture_sources.iter().find(|s| s.id == id));
        let selected_is_monitor = selected_src.is_some_and(|s| s.is_monitor);
        let selected_supports_audio =
            selected_src.is_some_and(|s| s.is_monitor || s.process_id > 0);
        wrapper = wrapper.child(
            div()
                .id("voice-screen-picker-glass")
                .relative()
                .w_full()
                .max_w(px(680.0))
                .rounded(px(20.0))
                .overflow_hidden()
                .occlude()
                .border_1()
                .border_color(rgba(0xa78bfa60))
                .shadow(AstraTheme::island_shadows())
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_mouse_move(cx.listener(|this, ev, _, cx| this.handle_glass_cursor_move(ev, cx)))
                .px_4()
                .py_3()
                .flex()
                .flex_col()
                .gap_2()
                .child(AstraTheme::glass_backdrop_layer(
                    Corners::all(px(20.0)),
                    AstraTheme::call_card_glass_params(CALL_ACCENT_OUTGOING),
                ))
                .child(
                    div()
                        .relative()
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .justify_between()
                        .gap_2()
                        .child(
                            div()
                                .text_xs()
                                .font_weight(FontWeight::BOLD)
                                .text_color(AstraTheme::text_primary())
                                .child("🖥️ Выберите экран или окно (WGC + WASAPI звук)"),
                        )
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap_2()
                                .child(
                                    div()
                                        .id("btn-start-screen-capture")
                                        .px_3()
                                        .py(px(5.0))
                                        .rounded_full()
                                        .cursor_pointer()
                                        .bg(AstraTheme::accent_primary())
                                        .hover(|s| s.bg(AstraTheme::accent_primary_hover()))
                                        .text_xs()
                                        .font_weight(FontWeight::BOLD)
                                        .text_color(AstraTheme::text_primary())
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.start_selected_screen_share(cx);
                                        }))
                                        .child("▶ Начать"),
                                )
                                .child(
                                    div()
                                        .id("btn-cancel-screen-picker")
                                        .size(px(26.0))
                                        .rounded_full()
                                        .cursor_pointer()
                                        .bg(AstraTheme::danger_soft_bg())
                                        .hover(|s| s.bg(AstraTheme::pill_hover()))
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .text_xs()
                                        .text_color(AstraTheme::danger_text())
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            if let AppScreen::Workspace(ref mut w) = this.screen {
                                                w.voice_ui.show_screen_picker = false;
                                                cx.notify();
                                            }
                                        }))
                                        .child("✕"),
                                ),
                        ),
                )
                .child(
                    div().relative().flex().flex_wrap().gap_2().children(
                        props
                            .capture_sources
                            .iter()
                            .take(12)
                            .enumerate()
                            .map(|(idx, src)| {
                                let src_id = src.id.clone();
                                let selected = props.selected_source_id == Some(src.id.as_str());
                                let label = if src.is_monitor {
                                    format!("🖥️ {}", src.title)
                                } else {
                                    format!("🪟 {} (PID {})", src.title, src.process_id)
                                };
                                div()
                                    .id(SharedString::from(format!("cap-src-{idx}")))
                                    .px_2()
                                    .py_1()
                                    .rounded(px(8.0))
                                    .cursor_pointer()
                                    .bg(if selected {
                                        AstraTheme::emerald_soft_bg()
                                    } else {
                                        AstraTheme::input_recessed()
                                    })
                                    .hover(|s| s.bg(AstraTheme::hover_row()))
                                    .border_1()
                                    .border_color(if selected {
                                        AstraTheme::accent_e2ee()
                                    } else {
                                        AstraTheme::divider()
                                    })
                                    .text_xs()
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        if let AppScreen::Workspace(ref mut w) = this.screen {
                                            w.voice_ui.selected_capture_source_id =
                                                Some(src_id.clone());
                                            cx.notify();
                                        }
                                    }))
                                    .child(label)
                            }),
                    ),
                )
                .child(
                    div()
                        .id("btn-toggle-wasapi-loopback")
                        .relative()
                        .px_3()
                        .py(px(5.0))
                        .rounded(px(8.0))
                        .cursor_pointer()
                        .bg(AstraTheme::input_recessed())
                        .border_1()
                        .border_color(if props.capture_process_audio && selected_supports_audio {
                            AstraTheme::accent_e2ee()
                        } else {
                            AstraTheme::divider()
                        })
                        .text_xs()
                        .text_color(if selected_supports_audio {
                            AstraTheme::text_primary()
                        } else {
                            AstraTheme::text_muted()
                        })
                        .on_click(cx.listener(|this, _, _, cx| {
                            if let AppScreen::Workspace(ref mut w) = this.screen {
                                w.voice_ui.capture_process_audio =
                                    !w.voice_ui.capture_process_audio;
                                cx.notify();
                            }
                        }))
                        .child(if !props.capture_process_audio {
                            if selected_is_monitor {
                                "☐ 🔇 Без системного звука (только видео экрана)"
                            } else {
                                "☐ 🔇 Без звука приложения (только видео)"
                            }
                        } else if selected_is_monitor {
                            "☑ 🔊 Захватывать системный звук монитора (без эха голосов Astra)"
                        } else {
                            "☑ 🔊 Захватывать звук выбранного окна/игры (без эха голосов)"
                        }),
                ),
        );
    }

    // Floating audio input/output selector popover above the dock
    if props.show_audio_picker {
        wrapper = wrapper.child(
            div()
                .id("voice-audio-picker-glass")
                .relative()
                .w_full()
                .max_w(px(620.0))
                .rounded(px(20.0))
                .overflow_hidden()
                .occlude()
                .border_1()
                .border_color(border_col)
                .shadow(AstraTheme::island_shadows())
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_mouse_move(cx.listener(|this, ev, _, cx| this.handle_glass_cursor_move(ev, cx)))
                .px_4()
                .py_3()
                .flex()
                .flex_col()
                .gap_2()
                .child(AstraTheme::glass_backdrop_layer(
                    Corners::all(px(20.0)),
                    AstraTheme::call_card_glass_params(accent_hex),
                ))
                .child(
                    div()
                        .relative()
                        .flex()
                        .items_center()
                        .justify_between()
                        .child(
                            div()
                                .text_xs()
                                .font_weight(FontWeight::BOLD)
                                .text_color(AstraTheme::text_primary())
                                .child("🎛️ Устройства звонка"),
                        )
                        .child(
                            div()
                                .id("btn-close-audio-picker")
                                .size(px(24.0))
                                .rounded_full()
                                .cursor_pointer()
                                .bg(AstraTheme::pill_idle())
                                .hover(|s| s.bg(AstraTheme::pill_hover()))
                                .flex()
                                .items_center()
                                .justify_center()
                                .text_xs()
                                .text_color(AstraTheme::text_secondary())
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.toggle_audio_picker(cx);
                                }))
                                .child("✕"),
                        ),
                )
                .child(
                    div()
                        .relative()
                        .flex()
                        .gap_4()
                        .child(
                            div()
                                .min_w_0()
                                .flex_1()
                                .flex()
                                .flex_col()
                                .gap_1()
                                .child(
                                    div()
                                        .text_xs()
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(AstraTheme::text_secondary())
                                        .child("🎙️ Микрофон"),
                                )
                                .children(props.devices.inputs.iter().enumerate().map(
                                    |(idx, dev)| {
                                        let dev_id = dev.id.clone();
                                        let selected = props.devices.selected_input.as_deref()
                                            == Some(dev.id.as_str());
                                        div()
                                            .id(SharedString::from(format!("mic-dev-{idx}")))
                                            .truncate()
                                            .px_2()
                                            .py_1()
                                            .rounded(px(8.0))
                                            .cursor_pointer()
                                            .bg(if selected {
                                                AstraTheme::emerald_soft_bg()
                                            } else {
                                                AstraTheme::input_recessed()
                                            })
                                            .hover(|s| s.bg(AstraTheme::hover_row()))
                                            .text_xs()
                                            .text_color(if selected {
                                                AstraTheme::emerald_text()
                                            } else {
                                                AstraTheme::text_primary()
                                            })
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.select_audio_input(dev_id.clone(), cx);
                                            }))
                                            .child(if selected {
                                                format!("✓ {}", dev.name)
                                            } else {
                                                dev.name.clone()
                                            })
                                    },
                                )),
                        )
                        .child(
                            div()
                                .min_w_0()
                                .flex_1()
                                .flex()
                                .flex_col()
                                .gap_1()
                                .child(
                                    div()
                                        .text_xs()
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(AstraTheme::text_secondary())
                                        .child("🔊 Динамики / наушники"),
                                )
                                .children(props.devices.outputs.iter().enumerate().map(
                                    |(idx, dev)| {
                                        let dev_id = dev.id.clone();
                                        let selected = props.devices.selected_output.as_deref()
                                            == Some(dev.id.as_str());
                                        div()
                                            .id(SharedString::from(format!("spk-dev-{idx}")))
                                            .truncate()
                                            .px_2()
                                            .py_1()
                                            .rounded(px(8.0))
                                            .cursor_pointer()
                                            .bg(if selected {
                                                AstraTheme::emerald_soft_bg()
                                            } else {
                                                AstraTheme::input_recessed()
                                            })
                                            .hover(|s| s.bg(AstraTheme::hover_row()))
                                            .text_xs()
                                            .text_color(if selected {
                                                AstraTheme::emerald_text()
                                            } else {
                                                AstraTheme::text_primary()
                                            })
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.select_audio_output(dev_id.clone(), cx);
                                            }))
                                            .child(if selected {
                                                format!("✓ {}", dev.name)
                                            } else {
                                                dev.name.clone()
                                            })
                                    },
                                )),
                        ),
                )
                .when(!props.show_voice_stage && can_control_media, |pop| {
                    pop.child(
                        div()
                            .relative()
                            .pt_2()
                            .border_t_1()
                            .border_color(AstraTheme::divider())
                            .flex()
                            .flex_wrap()
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .child(
                                div()
                                    .text_xs()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(AstraTheme::text_secondary())
                                    .child("Режим микрофона и шумодав:"),
                            )
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap_2()
                                    .child(render_ptt_mode_pill(
                                        props.ptt_mode,
                                        props.ptt_active,
                                        props.ptt_hotkey,
                                        cx,
                                    ))
                                    .child(render_rnnoise_pill(rnnoise_on, cx)),
                            ),
                    )
                }),
        );
    }

    if props.show_voice_stage {
        // Sleek centered floating Liquid Glass capsule dock for the expanded Voice Stage
        return wrapper.child(
            div()
                .id("active-call-dock")
                .relative()
                .max_w_full()
                .rounded(px(26.0))
                .overflow_hidden()
                .occlude()
                .border_1()
                .border_color(border_col)
                .shadow(AstraTheme::island_shadows())
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_mouse_move(cx.listener(|this, ev, _, cx| this.handle_glass_cursor_move(ev, cx)))
                .px_4()
                .py(px(8.0))
                .flex()
                .flex_wrap()
                .items_center()
                .justify_center()
                .gap(px(7.0))
                .child(AstraTheme::glass_backdrop_layer(
                    Corners::all(px(26.0)),
                    AstraTheme::call_dock_glass_params(accent_hex),
                ))
                .when(mic_broken, |row| {
                    row.child(
                        div()
                            .id("voice-dock-mic-unavailable")
                            .relative()
                            .h(px(32.0))
                            .px(px(10.0))
                            .flex_shrink_0()
                            .rounded_full()
                            .bg(AstraTheme::danger_soft_bg())
                            .border_1()
                            .border_color(rgba(0xef444478))
                            .flex()
                            .items_center()
                            .text_xs()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(AstraTheme::danger_text())
                            .child("⚠ Микрофон не подключён"),
                    )
                })
                .when(can_control_media, |row| {
                    row.child(render_dock_icon_circle(
                        "btn-voice-mute",
                        36.0,
                        if muted || mic_broken {
                            "🔇"
                        } else {
                            "🎙️"
                        },
                        false,
                        muted || mic_broken,
                        cx.listener(|this, _, _, cx| {
                            this.toggle_voice_mute(cx);
                        }),
                    ))
                    .child(render_dock_icon_circle(
                        "btn-voice-deafen",
                        36.0,
                        if deafened { "🔕" } else { "🎧" },
                        false,
                        deafened,
                        cx.listener(|this, _, _, cx| {
                            this.toggle_voice_deafen(cx);
                        }),
                    ))
                    .child(render_dock_icon_circle(
                        "btn-voice-camera",
                        36.0,
                        "📹",
                        camera_on,
                        false,
                        cx.listener(|this, _, _, cx| {
                            this.toggle_voice_camera(cx);
                        }),
                    ))
                    .child(render_dock_icon_circle(
                        "btn-voice-screen",
                        36.0,
                        "🖥️",
                        screen_on,
                        false,
                        cx.listener(|this, _, _, cx| {
                            this.toggle_screen_share(cx);
                        }),
                    ))
                    .child(render_ptt_mode_pill(
                        props.ptt_mode,
                        props.ptt_active,
                        props.ptt_hotkey,
                        cx,
                    ))
                    .child(render_rnnoise_pill(rnnoise_on, cx))
                })
                .when(props.can_retry, |row| {
                    row.child(
                        div()
                            .id("btn-voice-retry-bar")
                            .relative()
                            .h(px(34.0))
                            .px_3()
                            .rounded_full()
                            .cursor_pointer()
                            .bg(AstraTheme::accent_primary())
                            .hover(|s| s.bg(AstraTheme::accent_primary_hover()))
                            .shadow(AstraTheme::active_tab_glow())
                            .flex()
                            .items_center()
                            .text_xs()
                            .font_weight(FontWeight::BOLD)
                            .text_color(AstraTheme::text_primary())
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.retry_voice_channel(cx);
                            }))
                            .child("↻ Повторить"),
                    )
                })
                .child(render_dock_icon_circle(
                    "btn-voice-devices",
                    36.0,
                    "🎛️",
                    props.show_audio_picker,
                    false,
                    cx.listener(|this, _, _, cx| {
                        this.toggle_audio_picker(cx);
                    }),
                ))
                .child(render_dock_icon_circle(
                    "btn-dock-expand-stage",
                    36.0,
                    "💬",
                    true,
                    false,
                    cx.listener(|this, _, _, cx| {
                        if let AppScreen::Workspace(ref mut w) = this.screen {
                            w.voice_ui.show_voice_stage = false;
                            cx.notify();
                        }
                    }),
                ))
                .child(
                    div()
                        .id("btn-voice-leave")
                        .relative()
                        .h(px(36.0))
                        .px(px(14.0))
                        .flex_shrink_0()
                        .rounded_full()
                        .cursor_pointer()
                        .bg(AstraTheme::accent_danger())
                        .hover(|s| s.bg(rgb(0xf87171)))
                        .shadow(glow_shadow(CALL_ACCENT_DANGER, 0.42, 14.0))
                        .flex()
                        .items_center()
                        .justify_center()
                        .text_xs()
                        .font_weight(FontWeight::BOLD)
                        .text_color(AstraTheme::text_primary())
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.leave_voice_channel(cx);
                        }))
                        .child(leave_label),
                ),
        );
    }

    let leading_orb = if let Some(peer) = props.dm_peer {
        let raw_av = extract_user_avatar_raw(Some(peer));
        let cached = lookup_cached_avatar(Some(peer), raw_av, props.avatar_cache);
        render_nexus_avatar(
            32.0,
            &peer.id,
            raw_av,
            peer.effective_display_name(),
            cached,
            false,
            true,
            props.local_speaking && !muted,
        )
    } else {
        div()
            .size(px(32.0))
            .flex_shrink_0()
            .rounded_full()
            .bg(rgba_u32(accent_hex, 0.20))
            .border_1()
            .border_color(rgba_u32(accent_hex, 0.60))
            .flex()
            .items_center()
            .justify_center()
            .text_xs()
            .child(if is_failed {
                "⚠"
            } else if is_reconnecting {
                "↻"
            } else if is_connected {
                "🔊"
            } else {
                "⏳"
            })
    };

    // Single-row centered floating Liquid Glass mini-bar while browsing chat
    wrapper.child(
        div()
            .id("active-call-dock")
            .relative()
            .w_full()
            .max_w(px(680.0))
            .rounded(px(22.0))
            .overflow_hidden()
            .occlude()
            .border_1()
            .border_color(border_col)
            .shadow(AstraTheme::island_shadows())
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .when_some(props.dm_peer, |card, peer| {
                let uid = peer.id.clone();
                if uid.is_empty() {
                    return card;
                }
                let name = peer.effective_display_name().to_string();
                let handle = if peer.username.trim().is_empty() {
                    String::new()
                } else {
                    format!("@{}", peer.username.trim())
                };
                card.on_mouse_down(
                    MouseButton::Right,
                    cx.listener(move |this, ev: &gpui::MouseDownEvent, _, cx| {
                        cx.stop_propagation();
                        this.open_peer_volume_context_menu(
                            uid.clone(),
                            name.clone(),
                            handle.clone(),
                            ev.position,
                            cx,
                        );
                    }),
                )
            })
            .on_mouse_move(cx.listener(|this, ev, _, cx| this.handle_glass_cursor_move(ev, cx)))
            .px_3()
            .py(px(8.0))
            .flex()
            .items_center()
            .justify_between()
            .gap_3()
            .child(AstraTheme::glass_backdrop_layer(
                Corners::all(px(22.0)),
                AstraTheme::call_dock_glass_params(accent_hex),
            ))
            // Left identity + non-clipped duration & ping pills + status line
            .child(
                div()
                    .id("btn-call-dock-stage-toggle")
                    .relative()
                    .min_w_0()
                    .flex_1()
                    .cursor_pointer()
                    .flex()
                    .items_center()
                    .gap(px(10.0))
                    .on_click(cx.listener(|this, _, _, cx| {
                        if let AppScreen::Workspace(ref mut w) = this.screen {
                            w.voice_ui.show_voice_stage = true;
                            cx.notify();
                        }
                    }))
                    .child(leading_orb)
                    .child(
                        div()
                            .min_w_0()
                            .flex_1()
                            .flex()
                            .flex_col()
                            .gap(px(3.0))
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(6.0))
                                    .child(
                                        div()
                                            .truncate()
                                            .text_size(px(13.0))
                                            .font_weight(FontWeight::BOLD)
                                            .text_color(AstraTheme::text_primary())
                                            .child(props.room_label.to_string()),
                                    )
                                    .when(can_control_media, |row| {
                                        row.child(
                                            div()
                                                .flex_shrink_0()
                                                .h(px(20.0))
                                                .px(px(7.0))
                                                .rounded_full()
                                                .bg(rgba(0x10b98126))
                                                .border_1()
                                                .border_color(rgba(0x10b98155))
                                                .flex()
                                                .items_center()
                                                .justify_center()
                                                .text_size(px(10.5))
                                                .line_height(px(12.0))
                                                .font_weight(FontWeight::BOLD)
                                                .text_color(AstraTheme::emerald_text())
                                                .child(duration_label),
                                        )
                                    })
                                    .when(props.ping_ms > 0, |row| {
                                        let ping_col = if props.ping_ms < 120 {
                                            AstraTheme::emerald_text()
                                        } else {
                                            AstraTheme::warn_text()
                                        };
                                        row.child(
                                            div()
                                                .flex_shrink_0()
                                                .h(px(20.0))
                                                .px(px(6.0))
                                                .rounded_full()
                                                .bg(AstraTheme::input_recessed())
                                                .flex()
                                                .items_center()
                                                .justify_center()
                                                .text_size(px(10.0))
                                                .line_height(px(12.0))
                                                .font_weight(FontWeight::BOLD)
                                                .text_color(ping_col)
                                                .child(format!("{} мс", props.ping_ms)),
                                        )
                                    }),
                            )
                            .child(
                                div()
                                    .truncate()
                                    .text_size(px(11.0))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(if mic_broken {
                                        AstraTheme::danger_text()
                                    } else {
                                        status_color
                                    })
                                    .child(if mic_broken {
                                        format!(
                                            "⚠ Микрофон не подключён • Участников: {}",
                                            props.participants_count
                                        )
                                    } else {
                                        status_text
                                    }),
                            ),
                    ),
            )
            // Right single-row compact circular controls
            .child(
                div()
                    .relative()
                    .flex_shrink_0()
                    .flex()
                    .items_center()
                    .gap(px(5.0))
                    .when(can_control_media, |row| {
                        row.child(render_dock_icon_circle(
                            "btn-voice-mute",
                            32.0,
                            if muted || mic_broken {
                                "🔇"
                            } else {
                                "🎙️"
                            },
                            false,
                            muted || mic_broken,
                            cx.listener(|this, _, _, cx| {
                                this.toggle_voice_mute(cx);
                            }),
                        ))
                        .child(render_dock_icon_circle(
                            "btn-voice-deafen",
                            32.0,
                            if deafened { "🔕" } else { "🎧" },
                            false,
                            deafened,
                            cx.listener(|this, _, _, cx| {
                                this.toggle_voice_deafen(cx);
                            }),
                        ))
                        .child(render_dock_icon_circle(
                            "btn-voice-camera",
                            32.0,
                            "📹",
                            camera_on,
                            false,
                            cx.listener(|this, _, _, cx| {
                                this.toggle_voice_camera(cx);
                            }),
                        ))
                        .child(render_dock_icon_circle(
                            "btn-voice-screen",
                            32.0,
                            "🖥️",
                            screen_on,
                            false,
                            cx.listener(|this, _, _, cx| {
                                this.toggle_screen_share(cx);
                            }),
                        ))
                    })
                    .when(props.can_retry, |row| {
                        row.child(
                            div()
                                .id("btn-voice-retry-bar")
                                .h(px(32.0))
                                .px_3()
                                .rounded_full()
                                .cursor_pointer()
                                .bg(AstraTheme::accent_primary())
                                .hover(|s| s.bg(AstraTheme::accent_primary_hover()))
                                .shadow(AstraTheme::active_tab_glow())
                                .flex()
                                .items_center()
                                .text_xs()
                                .font_weight(FontWeight::BOLD)
                                .text_color(AstraTheme::text_primary())
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.retry_voice_channel(cx);
                                }))
                                .child("↻ Повторить"),
                        )
                    })
                    .child(render_dock_icon_circle(
                        "btn-voice-devices",
                        32.0,
                        "🎛️",
                        props.show_audio_picker,
                        false,
                        cx.listener(|this, _, _, cx| {
                            this.toggle_audio_picker(cx);
                        }),
                    ))
                    .child(render_dock_icon_circle(
                        "btn-dock-expand-stage",
                        32.0,
                        "⤢",
                        false,
                        false,
                        cx.listener(|this, _, _, cx| {
                            if let AppScreen::Workspace(ref mut w) = this.screen {
                                w.voice_ui.show_voice_stage = true;
                                cx.notify();
                            }
                        }),
                    ))
                    .child(
                        div()
                            .id("btn-voice-leave")
                            .h(px(32.0))
                            .px(px(12.0))
                            .flex_shrink_0()
                            .rounded_full()
                            .cursor_pointer()
                            .bg(AstraTheme::accent_danger())
                            .hover(|s| s.bg(rgb(0xf87171)))
                            .shadow(glow_shadow(CALL_ACCENT_DANGER, 0.42, 12.0))
                            .flex()
                            .items_center()
                            .justify_center()
                            .text_xs()
                            .font_weight(FontWeight::BOLD)
                            .text_color(AstraTheme::text_primary())
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.leave_voice_channel(cx);
                            }))
                            .child(leave_label),
                    ),
            ),
    )
}

pub struct VoiceStageProps<'a> {
    pub room_id: Option<&'a str>,
    pub room_label: &'a str,
    pub dm_peer: Option<&'a NexusUser>,
    pub me_user_id: &'a str,
    pub me_name: &'a str,
    pub me_avatar_raw: &'a str,
    pub me_cached_avatar: Option<Arc<Image>>,
    pub users: &'a HashMap<String, NexusUser>,
    pub avatar_cache: &'a HashMap<String, Arc<Image>>,
    pub connection: &'a VoiceConnectionState,
    pub local_speaking: bool,
    pub ping_ms: u32,
    pub elapsed_secs: u64,
    pub pulse_phase_secs: f64,
    pub can_retry: bool,
    pub participants: &'a [VoiceParticipantView],
    pub video_frames: &'a [(String, VideoTrackKind, Arc<RenderImage>)],
    pub mic_unavailable_reason: Option<&'a str>,
}

/// Full-stage Liquid Glass view for an active DM call or voice room inside the Center Island.
pub fn render_voice_stage_view(
    props: VoiceStageProps<'_>,
    cx: &mut Context<AstraWorkspaceView>,
) -> gpui::Stateful<gpui::Div> {
    let duration_label = format_call_duration(props.elapsed_secs);
    let (stage_badge_text, stage_badge_bg, stage_badge_border, stage_badge_color) =
        match props.connection {
            VoiceConnectionState::Connecting { .. } => (
                "⏳ Подключение…".to_string(),
                AstraTheme::input_recessed(),
                AstraTheme::accent_tspu_warn(),
                AstraTheme::warn_text(),
            ),
            VoiceConnectionState::Reconnecting { .. } => (
                "↻ Переподключение…".to_string(),
                AstraTheme::input_recessed(),
                AstraTheme::accent_tspu_warn(),
                AstraTheme::warn_text(),
            ),
            VoiceConnectionState::Connected { .. } => {
                let txt = if props.ping_ms > 0 {
                    format!("● В эфире • {duration_label} • {} мс", props.ping_ms)
                } else {
                    format!("● В эфире • {duration_label}")
                };
                (
                    txt,
                    AstraTheme::emerald_soft_bg(),
                    AstraTheme::online(),
                    AstraTheme::emerald_text(),
                )
            }
            VoiceConnectionState::Failed(_) => (
                "⚠️ Ошибка подключения".to_string(),
                AstraTheme::danger_soft_bg(),
                AstraTheme::accent_danger(),
                AstraTheme::danger_text(),
            ),
            VoiceConnectionState::Disconnected => (
                "Отключено".to_string(),
                AstraTheme::input_recessed(),
                AstraTheme::divider(),
                AstraTheme::text_muted(),
            ),
        };

    let (local_muted, local_deafened, local_camera, local_screen) = match props.connection {
        VoiceConnectionState::Connected {
            muted,
            deafened,
            camera_on,
            screen_share_on,
            ..
        }
        | VoiceConnectionState::Reconnecting {
            muted,
            deafened,
            camera_on,
            screen_share_on,
            ..
        } => (*muted, *deafened, *camera_on, *screen_share_on),
        _ => (false, false, false, false),
    };
    let local_is_speaking =
        props.local_speaking && !local_muted && props.mic_unavailable_reason.is_none();
    let is_dm_call_stage = props.room_id.is_some_and(|id| id.starts_with("dm:"))
        && props.video_frames.is_empty()
        && props.participants.len() <= 1;

    let mut stage_inner = div()
        .w_full()
        .max_w(px(900.0))
        .mx_auto()
        .flex_1()
        .flex()
        .flex_col()
        .gap_4()
        // Seamless stage header
        .child(
            div()
                .flex()
                .flex_wrap()
                .items_center()
                .justify_between()
                .gap_2()
                .child(
                    div()
                        .min_w_0()
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .gap_2()
                        .child(
                            div()
                                .truncate()
                                .text_base()
                                .font_weight(FontWeight::BOLD)
                                .text_color(AstraTheme::text_primary())
                                .child(if props.dm_peer.is_some() {
                                    props.room_label.to_string()
                                } else {
                                    format!("🔊 {}", props.room_label)
                                }),
                        )
                        .child(
                            div()
                                .flex_shrink_0()
                                .px_3()
                                .py(px(3.5))
                                .rounded_full()
                                .bg(stage_badge_bg)
                                .border_1()
                                .border_color(stage_badge_border)
                                .text_xs()
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(stage_badge_color)
                                .child(stage_badge_text),
                        )
                        .when(
                            props.mic_unavailable_reason.is_some()
                                && matches!(
                                    props.connection,
                                    VoiceConnectionState::Connected { .. }
                                        | VoiceConnectionState::Reconnecting { .. }
                                ),
                            |row| {
                                row.child(
                                    div()
                                        .flex_shrink_0()
                                        .px_3()
                                        .py(px(3.5))
                                        .rounded_full()
                                        .bg(AstraTheme::danger_soft_bg())
                                        .border_1()
                                        .border_color(AstraTheme::accent_danger())
                                        .text_xs()
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(AstraTheme::danger_text())
                                        .child("⚠ Микрофон не подключён"),
                                )
                            },
                        ),
                )
                .child(
                    div()
                        .flex_shrink_0()
                        .flex()
                        .items_center()
                        .gap_2()
                        .when(
                            matches!(props.connection, VoiceConnectionState::Connected { .. }),
                            |hdr| {
                                hdr.child(
                                    div()
                                        .px(px(9.0))
                                        .py(px(4.0))
                                        .rounded_full()
                                        .bg(AstraTheme::pill_idle())
                                        .border_1()
                                        .border_color(AstraTheme::divider())
                                        .text_xs()
                                        .text_color(AstraTheme::text_secondary())
                                        .child(format!(
                                            "Участников: {}",
                                            props.participants.len() + 1
                                        )),
                                )
                            },
                        )
                        .child(
                            div()
                                .id("btn-stage-back-to-chat")
                                .px_3()
                                .py(px(5.0))
                                .rounded_full()
                                .cursor_pointer()
                                .bg(AstraTheme::pill_idle())
                                .hover(|s| s.bg(AstraTheme::pill_hover()))
                                .border_1()
                                .border_color(AstraTheme::divider())
                                .text_xs()
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(AstraTheme::text_primary())
                                .on_click(cx.listener(|this, _, _, cx| {
                                    if let AppScreen::Workspace(ref mut w) = this.screen {
                                        w.voice_ui.show_voice_stage = false;
                                        cx.notify();
                                    }
                                }))
                                .child("💬 К чату"),
                        ),
                ),
        );

    stage_inner = match props.connection {
        VoiceConnectionState::Connecting { .. } => stage_inner.child(
            div()
                .flex_1()
                .flex()
                .items_center()
                .justify_center()
                .py_6()
                .child(
                    div()
                        .id("voice-stage-connecting-card")
                        .relative()
                        .w(px(410.0))
                        .max_w_full()
                        .rounded(px(26.0))
                        .overflow_hidden()
                        .occlude()
                        .border_1()
                        .border_color(rgba(0xa78bfa68))
                        .shadow(AstraTheme::island_shadows())
                        .on_mouse_move(
                            cx.listener(|this, ev, _, cx| this.handle_glass_cursor_move(ev, cx)),
                        )
                        .p_6()
                        .flex()
                        .flex_col()
                        .items_center()
                        .gap_4()
                        .child(AstraTheme::glass_backdrop_layer(
                            Corners::all(px(26.0)),
                            AstraTheme::call_card_glass_params(CALL_ACCENT_OUTGOING),
                        ))
                        .child(if let Some(peer) = props.dm_peer {
                            let raw_av = extract_user_avatar_raw(Some(peer));
                            let cached =
                                lookup_cached_avatar(Some(peer), raw_av, props.avatar_cache);
                            render_animated_avatar_stage(
                                88.0,
                                &peer.id,
                                raw_av,
                                peer.effective_display_name(),
                                cached,
                                CALL_ACCENT_OUTGOING,
                                props.pulse_phase_secs,
                                true,
                                false,
                            )
                        } else {
                            render_animated_avatar_stage(
                                84.0,
                                props.room_label,
                                "🎙️",
                                props.room_label,
                                None,
                                CALL_ACCENT_OUTGOING,
                                props.pulse_phase_secs,
                                true,
                                false,
                            )
                        })
                        .child(
                            div()
                                .relative()
                                .w_full()
                                .min_w_0()
                                .text_center()
                                .text_base()
                                .font_weight(FontWeight::BOLD)
                                .text_color(AstraTheme::text_primary())
                                .child(format!("Подключение к «{}»…", props.room_label)),
                        )
                        .child(
                            div()
                                .relative()
                                .w_full()
                                .min_w_0()
                                .text_center()
                                .text_xs()
                                .text_color(AstraTheme::text_secondary())
                                .child("Устанавливаем защищённое аудиосоединение с сервером."),
                        )
                        .child(
                            div()
                                .id("btn-voice-cancel-connecting")
                                .relative()
                                .mt_1()
                                .px_4()
                                .py(px(7.0))
                                .rounded_full()
                                .cursor_pointer()
                                .bg(AstraTheme::danger_soft_bg())
                                .hover(|s| s.bg(rgba(0xef444452)))
                                .border_1()
                                .border_color(AstraTheme::accent_danger())
                                .text_xs()
                                .font_weight(FontWeight::BOLD)
                                .text_color(AstraTheme::danger_text())
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.leave_voice_channel(cx);
                                }))
                                .child("Отмена"),
                        ),
                ),
        ),
        VoiceConnectionState::Reconnecting { .. } => stage_inner.child(
            div()
                .flex_1()
                .flex()
                .items_center()
                .justify_center()
                .py_6()
                .child(
                    div()
                        .id("voice-stage-reconnecting-card")
                        .relative()
                        .w(px(410.0))
                        .max_w_full()
                        .rounded(px(26.0))
                        .overflow_hidden()
                        .occlude()
                        .border_1()
                        .border_color(rgba(0xf59e0b78))
                        .shadow(AstraTheme::island_shadows())
                        .on_mouse_move(
                            cx.listener(|this, ev, _, cx| this.handle_glass_cursor_move(ev, cx)),
                        )
                        .p_6()
                        .flex()
                        .flex_col()
                        .items_center()
                        .gap_4()
                        .child(AstraTheme::glass_backdrop_layer(
                            Corners::all(px(26.0)),
                            AstraTheme::call_card_glass_params(CALL_ACCENT_WARN),
                        ))
                        .child(if let Some(peer) = props.dm_peer {
                            let raw_av = extract_user_avatar_raw(Some(peer));
                            let cached =
                                lookup_cached_avatar(Some(peer), raw_av, props.avatar_cache);
                            render_animated_avatar_stage(
                                88.0,
                                &peer.id,
                                raw_av,
                                peer.effective_display_name(),
                                cached,
                                CALL_ACCENT_WARN,
                                props.pulse_phase_secs,
                                true,
                                false,
                            )
                        } else {
                            render_animated_avatar_stage(
                                84.0,
                                props.room_label,
                                "↻",
                                props.room_label,
                                None,
                                CALL_ACCENT_WARN,
                                props.pulse_phase_secs,
                                true,
                                false,
                            )
                        })
                        .child(
                            div()
                                .relative()
                                .w_full()
                                .min_w_0()
                                .text_center()
                                .text_base()
                                .font_weight(FontWeight::BOLD)
                                .text_color(AstraTheme::warn_text())
                                .child(format!("Переподключение к «{}»…", props.room_label)),
                        )
                        .child(
                            div()
                                .relative()
                                .w_full()
                                .min_w_0()
                                .text_center()
                                .text_xs()
                                .text_color(AstraTheme::text_secondary())
                                .child("Связь с голосовым сервером прервалась — пытаемся восстановить соединение."),
                        )
                        .child(
                            div()
                                .id("btn-voice-cancel-reconnecting")
                                .relative()
                                .mt_1()
                                .px_4()
                                .py(px(7.0))
                                .rounded_full()
                                .cursor_pointer()
                                .bg(AstraTheme::danger_soft_bg())
                                .hover(|s| s.bg(rgba(0xef444452)))
                                .border_1()
                                .border_color(AstraTheme::accent_danger())
                                .text_xs()
                                .font_weight(FontWeight::BOLD)
                                .text_color(AstraTheme::danger_text())
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.leave_voice_channel(cx);
                                }))
                                .child("Выйти"),
                        ),
                ),
        ),
        VoiceConnectionState::Failed(err) => stage_inner.child(
            div()
                .flex_1()
                .flex()
                .items_center()
                .justify_center()
                .py_6()
                .child(
                    div()
                        .id("voice-stage-failed-card")
                        .relative()
                        .w(px(460.0))
                        .max_w_full()
                        .rounded(px(26.0))
                        .overflow_hidden()
                        .occlude()
                        .border_1()
                        .border_color(rgba(0xef444480))
                        .shadow(AstraTheme::island_shadows())
                        .on_mouse_move(
                            cx.listener(|this, ev, _, cx| this.handle_glass_cursor_move(ev, cx)),
                        )
                        .p_6()
                        .flex()
                        .flex_col()
                        .items_center()
                        .gap_3()
                        .child(AstraTheme::glass_backdrop_layer(
                            Corners::all(px(26.0)),
                            AstraTheme::call_card_glass_params(CALL_ACCENT_DANGER),
                        ))
                        .child(
                            div()
                                .relative()
                                .w_full()
                                .min_w_0()
                                .text_center()
                                .text_sm()
                                .font_weight(FontWeight::BOLD)
                                .text_color(AstraTheme::danger_text())
                                .child("Не удалось подключиться к голосовому каналу"),
                        )
                        .child(
                            div()
                                .relative()
                                .w_full()
                                .min_w_0()
                                .p_3()
                                .rounded_xl()
                                .bg(AstraTheme::input_recessed())
                                .border_1()
                                .border_color(AstraTheme::divider())
                                .text_xs()
                                .text_color(AstraTheme::text_secondary())
                                .child(err.clone()),
                        )
                        .child(
                            div()
                                .relative()
                                .mt_1()
                                .flex()
                                .items_center()
                                .justify_center()
                                .gap_2()
                                .when(props.can_retry, |row| {
                                    row.child(
                                        div()
                                            .id("btn-voice-retry-stage")
                                            .px_4()
                                            .py(px(7.0))
                                            .rounded_full()
                                            .cursor_pointer()
                                            .bg(AstraTheme::accent_primary())
                                            .hover(|s| s.bg(AstraTheme::accent_primary_hover()))
                                            .shadow(AstraTheme::active_tab_glow())
                                            .text_xs()
                                            .font_weight(FontWeight::BOLD)
                                            .text_color(AstraTheme::text_primary())
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.retry_voice_channel(cx);
                                            }))
                                            .child("Повторить"),
                                    )
                                })
                                .child(
                                    div()
                                        .id("btn-voice-close-error")
                                        .px_4()
                                        .py(px(7.0))
                                        .rounded_full()
                                        .cursor_pointer()
                                        .bg(AstraTheme::pill_idle())
                                        .hover(|s| s.bg(AstraTheme::pill_hover()))
                                        .border_1()
                                        .border_color(AstraTheme::divider())
                                        .text_xs()
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(AstraTheme::text_secondary())
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.leave_voice_channel(cx);
                                        }))
                                        .child("Закрыть"),
                                ),
                        ),
                ),
        ),
        _ if is_dm_call_stage => {
            let remote_p = props.participants.first();
            let remote_user = props.dm_peer.or_else(|| {
                remote_p.and_then(|p| {
                    resolve_voice_participant_user(&p.identity, &p.display_name, props.users)
                })
            });
            let peer_seed = remote_user
                .map(|u| u.id.as_str())
                .or_else(|| remote_p.map(|p| p.identity.as_str()))
                .unwrap_or(props.room_label);
            let peer_name = remote_user
                .map(|u| u.effective_display_name())
                .or_else(|| remote_p.map(|p| p.display_name.as_str()))
                .unwrap_or(props.room_label);
            let peer_handle = remote_user
                .map(|u| format!("@{}", u.username))
                .unwrap_or_default();
            let peer_raw_av = extract_user_avatar_raw(remote_user);
            let peer_cached_av = lookup_cached_avatar(remote_user, peer_raw_av, props.avatar_cache);
            let remote_speaking = remote_p.is_some_and(|p| p.is_speaking && !p.is_muted);
            let remote_muted = remote_p.is_some_and(|p| p.is_muted);
            let either_speaking = remote_speaking || local_is_speaking;

            stage_inner.child(
                div()
                    .flex_1()
                    .flex()
                    .items_center()
                    .justify_center()
                    .py_3()
                    .child(
                        div()
                            .id("dm-active-call-stage-card")
                            .relative()
                            .w(px(420.0))
                            .max_w_full()
                            .rounded(px(28.0))
                            .overflow_hidden()
                            .occlude()
                            .border_1()
                            .border_color(if either_speaking {
                                rgba(0x10b98188)
                            } else {
                                rgba(0x10b98155)
                            })
                            .shadow(AstraTheme::island_shadows())
                            .when_some(
                                remote_p
                                    .map(|p| p.identity.clone())
                                    .or_else(|| remote_user.map(|u| u.id.clone()))
                                    .filter(|id| !id.is_empty() && id != props.me_user_id),
                                |card, ctx_uid| {
                                    let ctx_name = peer_name.to_string();
                                    let ctx_handle = peer_handle.clone();
                                    card.on_mouse_down(
                                        MouseButton::Right,
                                        cx.listener(move |this, ev: &gpui::MouseDownEvent, _, cx| {
                                            cx.stop_propagation();
                                            this.open_peer_volume_context_menu(
                                                ctx_uid.clone(),
                                                ctx_name.clone(),
                                                ctx_handle.clone(),
                                                ev.position,
                                                cx,
                                            );
                                        }),
                                    )
                                },
                            )
                            .on_mouse_move(
                                cx.listener(|this, ev, _, cx| {
                                    this.handle_glass_cursor_move(ev, cx)
                                }),
                            )
                            .p_6()
                            .flex()
                            .flex_col()
                            .items_center()
                            .gap_4()
                            .child(AstraTheme::glass_backdrop_layer(
                                Corners::all(px(28.0)),
                                AstraTheme::call_card_glass_params(CALL_ACCENT_ACTIVE),
                            ))
                            // Status + Timer pill
                            .child(
                                div()
                                    .relative()
                                    .px_3()
                                    .py(px(5.0))
                                    .rounded_full()
                                    .bg(AstraTheme::emerald_soft_bg())
                                    .border_1()
                                    .border_color(rgba(0x10b98166))
                                    .flex()
                                    .items_center()
                                    .gap(px(7.0))
                                    .child(
                                        div().size(px(7.0)).rounded_full().bg(AstraTheme::online()),
                                    )
                                    .child(
                                        div()
                                            .text_xs()
                                            .font_weight(FontWeight::BOLD)
                                            .text_color(AstraTheme::emerald_text())
                                            .child(format!("Astra Voice • {duration_label}")),
                                    ),
                            )
                            // Center avatar with animated pulse/speaking halo
                            .child(render_animated_avatar_stage(
                                100.0,
                                peer_seed,
                                peer_raw_av,
                                peer_name,
                                peer_cached_av,
                                CALL_ACCENT_ACTIVE,
                                props.pulse_phase_secs,
                                false,
                                remote_speaking,
                            ))
                            // Name + handle/state
                            .child(
                                div()
                                    .relative()
                                    .w_full()
                                    .min_w_0()
                                    .flex()
                                    .flex_col()
                                    .items_center()
                                    .gap(px(3.0))
                                    .child(
                                        div()
                                            .max_w_full()
                                            .truncate()
                                            .text_size(px(22.0))
                                            .font_weight(FontWeight::BOLD)
                                            .text_color(AstraTheme::text_primary())
                                            .child(peer_name.to_string()),
                                    )
                                    .child(
                                        div()
                                            .max_w_full()
                                            .truncate()
                                            .text_xs()
                                            .text_color(if remote_muted {
                                                AstraTheme::danger_text()
                                            } else if remote_speaking {
                                                AstraTheme::emerald_text()
                                            } else {
                                                AstraTheme::text_secondary()
                                            })
                                            .child(if remote_muted {
                                                "Собеседник выключил микрофон".to_string()
                                            } else if remote_speaking {
                                                "Собеседник говорит…".to_string()
                                            } else if !peer_handle.is_empty() {
                                                peer_handle
                                            } else {
                                                "Аудиосоединение установлено".to_string()
                                            }),
                                    ),
                            )
                            // 12-Bar Audio Equalizer row matching CallOverlayView.tsx
                            .child(
                                div()
                                    .relative()
                                    .h(px(24.0))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .gap(px(4.0))
                                    .children((0..12).map(|bar_idx| {
                                        let h = equalizer_bar_height(
                                            bar_idx,
                                            props.pulse_phase_secs,
                                            either_speaking,
                                        );
                                        div().w(px(4.0)).h(px(h)).rounded_full().bg(
                                            if either_speaking {
                                                AstraTheme::online()
                                            } else {
                                                rgba(0xffffff36)
                                            },
                                        )
                                    })),
                            )
                            // Optional peer volume presets + self mic status
                            .when_some(remote_p, |card, p| {
                                let identity_base = p.identity.clone();
                                let vol_pct = (p.volume * 100.0).round() as u32;
                                let presets: [(f32, &str); 5] = [
                                    (0.0, "🔇"),
                                    (0.5, "50%"),
                                    (1.0, "100%"),
                                    (1.5, "150%"),
                                    (2.0, "200%"),
                                ];
                                card.child(
                                    div()
                                        .relative()
                                        .flex()
                                        .flex_col()
                                        .items_center()
                                        .gap(px(6.0))
                                        .child(
                                            div()
                                                .text_size(px(11.0))
                                                .text_color(AstraTheme::text_muted())
                                                .child(format!(
                                                    "Громкость собеседника: {vol_pct}%"
                                                )),
                                        )
                                        .child(
                                            div()
                                                .flex()
                                                .flex_wrap()
                                                .justify_center()
                                                .gap(px(5.0))
                                                .children(presets.into_iter().map(
                                                    |(gain, label)| {
                                                        let id_clone = identity_base.clone();
                                                        let is_active =
                                                            (p.volume - gain).abs() < 0.08;
                                                        let pill_id = SharedString::from(format!(
                                                            "dm-vol-{}-{}",
                                                            identity_base,
                                                            (gain * 100.0) as u32
                                                        ));
                                                        div()
                                                            .id(pill_id)
                                                            .px_2()
                                                            .py(px(3.0))
                                                            .rounded_full()
                                                            .cursor_pointer()
                                                            .bg(if is_active {
                                                                AstraTheme::accent_primary()
                                                            } else {
                                                                AstraTheme::pill_idle()
                                                            })
                                                            .hover(|s| {
                                                                s.bg(AstraTheme::pill_hover())
                                                            })
                                                            .border_1()
                                                            .border_color(if is_active {
                                                                rgba(0xa78bfa88)
                                                            } else {
                                                                AstraTheme::divider()
                                                            })
                                                            .text_xs()
                                                            .text_color(AstraTheme::text_primary())
                                                            .on_click(cx.listener(
                                                                move |this, _, _, cx| {
                                                                    let pct = (gain * 100.0).round()
                                                                        as u8;
                                                                    this.set_remote_peer_volume_pct(
                                                                        &id_clone,
                                                                        pct,
                                                                        true,
                                                                        cx,
                                                                    );
                                                                },
                                                            ))
                                                            .child(label)
                                                    },
                                                )),
                                        ),
                                )
                            })
                            .child(
                                div()
                                    .relative()
                                    .flex()
                                    .flex_wrap()
                                    .justify_center()
                                    .gap_2()
                                    .child(render_voice_mic_badge(
                                        local_is_speaking,
                                        local_muted,
                                        "🎙️ Ваш микрофон вкл.",
                                    ))
                                    .when(local_deafened, |row| {
                                        row.child(
                                            div()
                                                .px_2()
                                                .py(px(2.0))
                                                .rounded_full()
                                                .bg(AstraTheme::danger_soft_bg())
                                                .border_1()
                                                .border_color(AstraTheme::accent_danger())
                                                .text_xs()
                                                .text_color(AstraTheme::danger_text())
                                                .child("🔕 Звук выкл."),
                                        )
                                    }),
                            ),
                    ),
            )
        }
        _ => stage_inner
            // Live video / screen share tiles wrapped in Liquid Glass cards
            .when(!props.video_frames.is_empty(), |el| {
                el.child(div().flex().flex_wrap().justify_center().gap_4().children(
                    props.video_frames.iter().enumerate().map(
                        |(v_idx, (identity, kind, frame))| {
                            let is_local_tile = identity == props.me_user_id
                                || identity == LOCAL_CAMERA_PREVIEW_IDENTITY;
                            let badge = match kind {
                                VideoTrackKind::ScreenShare => "🖥️ Демонстрация экрана",
                                VideoTrackKind::Camera if is_local_tile => "📹 Ваша камера",
                                VideoTrackKind::Camera => "📹 Камера",
                            };
                            let resolved_video_user = (!is_local_tile).then(|| {
                                resolve_voice_participant_user(identity, "", props.users)
                            });
                            let owner_name = if is_local_tile {
                                format!("{} (Вы)", props.me_name)
                            } else {
                                resolved_video_user
                                    .flatten()
                                    .map(|u| u.effective_display_name().to_string())
                                    .unwrap_or_else(|| identity.clone())
                            };
                            let remote_video_ctx = (!is_local_tile
                                && !identity.is_empty()
                                && identity != props.me_user_id)
                                .then(|| {
                                    let handle = resolved_video_user
                                        .flatten()
                                        .map(|u| u.username.trim())
                                        .filter(|u| !u.is_empty())
                                        .map(|u| format!("@{u}"))
                                        .unwrap_or_default();
                                    (identity.clone(), owner_name.clone(), handle)
                                });
                            div()
                                .id(SharedString::from(format!("voice-video-tile-{v_idx}")))
                                .relative()
                                .p_2()
                                .rounded(px(18.0))
                                .overflow_hidden()
                                .border_1()
                                .border_color(rgba(0xa78bfa66))
                                .shadow(AstraTheme::island_shadows())
                                .when_some(remote_video_ctx, |tile, (ctx_uid, ctx_name, ctx_handle)| {
                                    tile.on_mouse_down(
                                        MouseButton::Right,
                                        cx.listener(move |this, ev: &gpui::MouseDownEvent, _, cx| {
                                            cx.stop_propagation();
                                            this.open_peer_volume_context_menu(
                                                ctx_uid.clone(),
                                                ctx_name.clone(),
                                                ctx_handle.clone(),
                                                ev.position,
                                                cx,
                                            );
                                        }),
                                    )
                                })
                                .on_mouse_move(cx.listener(|this, ev, _, cx| {
                                    this.handle_glass_cursor_move(ev, cx)
                                }))
                                .flex()
                                .flex_col()
                                .gap_2()
                                .child(AstraTheme::glass_backdrop_layer(
                                    Corners::all(px(18.0)),
                                    AstraTheme::call_card_glass_params(CALL_ACCENT_OUTGOING),
                                ))
                                .child(
                                    img(ImageSource::Render(frame.clone()))
                                        .relative()
                                        .max_w(px(640.0))
                                        .max_h(px(360.0))
                                        .rounded(px(12.0)),
                                )
                                .child(
                                    div()
                                        .relative()
                                        .px_2()
                                        .py_1()
                                        .rounded(px(10.0))
                                        .bg(rgba(0x0907148c))
                                        .flex()
                                        .items_center()
                                        .justify_between()
                                        .text_xs()
                                        .child(
                                            div()
                                                .font_weight(FontWeight::BOLD)
                                                .text_color(AstraTheme::text_primary())
                                                .child(owner_name),
                                        )
                                        .child(
                                            div()
                                                .text_color(AstraTheme::accent_primary_light())
                                                .child(badge),
                                        ),
                                )
                        },
                    ),
                ))
            })
            // Liquid Glass Participant Grid (VoiceRoomView.tsx parity)
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .justify_center()
                    .gap(px(14.0))
                    // Local user tile
                    .child(
                        div()
                            .id("voice-tile-local")
                            .relative()
                            .w(px(244.0))
                            .p_4()
                            .rounded(px(20.0))
                            .overflow_hidden()
                            .border_1()
                            .border_color(if local_is_speaking {
                                AstraTheme::online()
                            } else {
                                rgba(0xffffff26)
                            })
                            .when(local_is_speaking, |card| card.shadow(voice_speaking_glow()))
                            .when(!local_is_speaking, |card| {
                                card.shadow(AstraTheme::island_shadows())
                            })
                            .on_mouse_move(
                                cx.listener(|this, ev, _, cx| {
                                    this.handle_glass_cursor_move(ev, cx)
                                }),
                            )
                            .flex()
                            .flex_col()
                            .items_center()
                            .gap_3()
                            .child(AstraTheme::glass_backdrop_layer(
                                Corners::all(px(20.0)),
                                AstraTheme::call_card_glass_params(if local_is_speaking {
                                    CALL_ACCENT_ACTIVE
                                } else {
                                    CALL_ACCENT_OUTGOING
                                }),
                            ))
                            .child(div().relative().child(render_voice_avatar_halo(
                                props.me_user_id,
                                props.me_avatar_raw,
                                props.me_name,
                                props.me_cached_avatar,
                                local_is_speaking,
                            )))
                            // Frosted nameplate matching VoiceRoomView.tsx
                            .child(
                                div()
                                    .relative()
                                    .w_full()
                                    .min_w_0()
                                    .px_3()
                                    .py(px(7.0))
                                    .rounded(px(12.0))
                                    .bg(rgba(0x09071485))
                                    .border_1()
                                    .border_color(rgba(0xffffff1a))
                                    .flex()
                                    .flex_col()
                                    .items_center()
                                    .gap(px(4.0))
                                    .child(
                                        div()
                                            .max_w_full()
                                            .truncate()
                                            .text_sm()
                                            .font_weight(FontWeight::BOLD)
                                            .text_color(AstraTheme::text_primary())
                                            .child(format!("{} (Вы)", props.me_name)),
                                    )
                                    .child(render_voice_mic_badge(
                                        local_is_speaking,
                                        local_muted,
                                        "🎙️ Микрофон вкл.",
                                    )),
                            )
                            .when(local_deafened || local_screen || local_camera, |chips| {
                                chips.child(
                                    div()
                                        .relative()
                                        .flex()
                                        .flex_wrap()
                                        .justify_center()
                                        .gap_2()
                                        .text_xs()
                                        .text_color(AstraTheme::text_secondary())
                                        .when(local_deafened, |x| x.child("🔕 Звук выкл."))
                                        .when(local_camera, |x| x.child("📹 Камера"))
                                        .when(local_screen, |x| x.child("🖥️ Экран")),
                                )
                            }),
                    )
                    // Remote participant Liquid Glass tiles
                    .children(props.participants.iter().enumerate().map(|(p_idx, p)| {
                        let vol_pct = (p.volume * 100.0).round() as u32;
                        let identity_base = p.identity.clone();
                        let remote_speaking = p.is_speaking && !p.is_muted;
                        let remote_user = resolve_voice_participant_user(
                            &p.identity,
                            &p.display_name,
                            props.users,
                        );
                        let remote_seed = remote_user.map(|u| u.id.as_str()).unwrap_or(&p.identity);
                        let remote_raw_av = extract_user_avatar_raw(remote_user);
                        let remote_cached_av =
                            lookup_cached_avatar(remote_user, remote_raw_av, props.avatar_cache);
                        let remote_handle = remote_user
                            .map(|u| u.username.trim())
                            .filter(|u| !u.is_empty())
                            .map(|u| format!("@{u}"))
                            .unwrap_or_default();
                        let ctx_uid = identity_base.clone();
                        let ctx_name = remote_user
                            .map(|u| u.effective_display_name().to_string())
                            .filter(|s| !s.trim().is_empty())
                            .unwrap_or_else(|| p.display_name.clone());
                        let presets: [(f32, &str); 5] = [
                            (0.0, "🔇"),
                            (0.5, "50%"),
                            (1.0, "100%"),
                            (1.5, "150%"),
                            (2.0, "200%"),
                        ];
                        div()
                            .id(SharedString::from(format!("voice-tile-peer-{p_idx}")))
                            .relative()
                            .w(px(244.0))
                            .p_4()
                            .rounded(px(20.0))
                            .overflow_hidden()
                            .border_1()
                            .border_color(if remote_speaking {
                                AstraTheme::online()
                            } else {
                                rgba(0xffffff26)
                            })
                            .when(remote_speaking, |card| card.shadow(voice_speaking_glow()))
                            .when(!remote_speaking, |card| {
                                card.shadow(AstraTheme::island_shadows())
                            })
                            .on_mouse_down(
                                MouseButton::Right,
                                cx.listener(move |this, ev: &gpui::MouseDownEvent, _, cx| {
                                    cx.stop_propagation();
                                    this.open_peer_volume_context_menu(
                                        ctx_uid.clone(),
                                        ctx_name.clone(),
                                        remote_handle.clone(),
                                        ev.position,
                                        cx,
                                    );
                                }),
                            )
                            .on_mouse_move(
                                cx.listener(|this, ev, _, cx| {
                                    this.handle_glass_cursor_move(ev, cx)
                                }),
                            )
                            .flex()
                            .flex_col()
                            .items_center()
                            .gap_3()
                            .child(AstraTheme::glass_backdrop_layer(
                                Corners::all(px(20.0)),
                                AstraTheme::call_card_glass_params(if remote_speaking {
                                    CALL_ACCENT_ACTIVE
                                } else {
                                    CALL_ACCENT_OUTGOING
                                }),
                            ))
                            .child(div().relative().child(render_voice_avatar_halo(
                                remote_seed,
                                remote_raw_av,
                                &p.display_name,
                                remote_cached_av,
                                remote_speaking,
                            )))
                            .child(
                                div()
                                    .relative()
                                    .w_full()
                                    .min_w_0()
                                    .px_3()
                                    .py(px(7.0))
                                    .rounded(px(12.0))
                                    .bg(rgba(0x09071485))
                                    .border_1()
                                    .border_color(rgba(0xffffff1a))
                                    .flex()
                                    .flex_col()
                                    .items_center()
                                    .gap(px(4.0))
                                    .child(
                                        div()
                                            .max_w_full()
                                            .truncate()
                                            .text_sm()
                                            .font_weight(FontWeight::BOLD)
                                            .text_color(AstraTheme::text_primary())
                                            .child(p.display_name.clone()),
                                    )
                                    .child(
                                        div()
                                            .flex()
                                            .items_center()
                                            .gap_1()
                                            .child(render_voice_mic_badge(
                                                remote_speaking,
                                                p.is_muted,
                                                "🎙️ В эфире",
                                            ))
                                            .when(p.has_screen, |x| x.child("🖥️"))
                                            .when(p.has_video, |x| x.child("📹")),
                                    ),
                            )
                            .child(
                                div()
                                    .relative()
                                    .w_full()
                                    .flex()
                                    .flex_col()
                                    .items_center()
                                    .gap_1()
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(AstraTheme::text_muted())
                                            .child(format!("Громкость: {vol_pct}%")),
                                    )
                                    .child(
                                        div().flex().flex_wrap().justify_center().gap_1().children(
                                            presets.into_iter().map(|(gain, label)| {
                                                let id_clone = identity_base.clone();
                                                let is_active = (p.volume - gain).abs() < 0.08;
                                                let pill_id = SharedString::from(format!(
                                                    "vol-{}-{}",
                                                    identity_base,
                                                    (gain * 100.0) as u32
                                                ));
                                                div()
                                                    .id(pill_id)
                                                    .px(px(6.0))
                                                    .py(px(2.0))
                                                    .rounded_full()
                                                    .cursor_pointer()
                                                    .bg(if is_active {
                                                        AstraTheme::accent_primary()
                                                    } else {
                                                        AstraTheme::pill_idle()
                                                    })
                                                    .hover(|s| s.bg(AstraTheme::pill_hover()))
                                                    .text_xs()
                                                    .text_color(AstraTheme::text_primary())
                                                    .on_click(cx.listener(move |this, _, _, cx| {
                                                        let pct = (gain * 100.0).round() as u8;
                                                        this.set_remote_peer_volume_pct(
                                                            &id_clone, pct, true, cx,
                                                        );
                                                    }))
                                                    .child(label)
                                            }),
                                        ),
                                    ),
                            )
                    })),
            ),
    };

    div()
        .id("voice-stage-scroll")
        .flex_1()
        .overflow_y_scroll()
        .px_5()
        .pt(px(58.0))
        .pb_4()
        .flex()
        .flex_col()
        .child(stage_inner)
}

fn render_voice_avatar_halo(
    seed: &str,
    raw_avatar: &str,
    display_name: &str,
    cached_avatar: Option<Arc<Image>>,
    speaking: bool,
) -> gpui::Div {
    div()
        .p(px(3.0))
        .rounded_full()
        .border_2()
        .border_color(if speaking {
            AstraTheme::online()
        } else {
            rgba(0xffffff22)
        })
        .when(speaking, |ring| ring.shadow(voice_speaking_glow()))
        .child(render_nexus_avatar(
            72.0,
            seed,
            raw_avatar,
            display_name,
            cached_avatar,
            false,
            true,
            speaking,
        ))
}

fn render_voice_mic_badge(speaking: bool, muted: bool, idle_label: &'static str) -> gpui::Div {
    let (bg, border, text_color, label) = if muted {
        (
            AstraTheme::danger_soft_bg(),
            AstraTheme::accent_danger(),
            AstraTheme::danger_text(),
            "🔇 Микрофон выкл.",
        )
    } else if speaking {
        (
            AstraTheme::emerald_soft_bg(),
            AstraTheme::online(),
            AstraTheme::emerald_text(),
            "🎙️ Говорит",
        )
    } else {
        (
            AstraTheme::input_recessed(),
            AstraTheme::divider(),
            AstraTheme::text_muted(),
            idle_label,
        )
    };
    div()
        .px_2()
        .py(px(2.0))
        .rounded_full()
        .bg(bg)
        .border_1()
        .border_color(border)
        .flex()
        .items_center()
        .gap(px(5.0))
        .text_xs()
        .font_weight(if speaking {
            FontWeight::BOLD
        } else {
            FontWeight::NORMAL
        })
        .text_color(text_color)
        .when(speaking && !muted, |el| {
            el.child(div().size(px(7.0)).rounded_full().bg(AstraTheme::online()))
        })
        .child(label)
}

/// Clamps a floating context menu origin inside the viewport with automatic upward flip near the bottom edge.
pub fn clamp_context_menu_origin(
    anchor_x: f32,
    anchor_y: f32,
    menu_w: f32,
    menu_h: f32,
    viewport_w: f32,
    viewport_h: f32,
) -> (f32, f32) {
    let pad = 12.0;
    let max_x = (viewport_w - menu_w - pad).max(pad);
    let max_y = (viewport_h - menu_h - pad).max(pad);
    let left = anchor_x.clamp(pad, max_x);
    let top = if anchor_y + menu_h + pad > viewport_h && anchor_y - menu_h - 6.0 >= pad {
        (anchor_y - menu_h - 6.0).clamp(pad, max_y)
    } else {
        anchor_y.clamp(pad, max_y)
    };
    (left, top)
}

/// Floating Liquid Glass context menu allowing live `0–200%` per-user volume adjustment + `100%` reset.
pub fn render_peer_volume_context_menu(
    menu: &PeerVolumeContextMenuState,
    current_vol_pct: u8,
    has_profile_user: bool,
    viewport_width: Pixels,
    viewport_height: Pixels,
    cx: &mut Context<AstraWorkspaceView>,
) -> AnyElement {
    let menu_w = 280.0;
    let menu_h = if menu.handle.is_empty() { 214.0 } else { 230.0 };
    let (left_px, top_px) = clamp_context_menu_origin(
        f32::from(menu.anchor_pos.x),
        f32::from(menu.anchor_pos.y),
        menu_w,
        menu_h,
        f32::from(viewport_width),
        f32::from(viewport_height),
    );
    let vol_pct = current_vol_pct.min(crate::rtc::audio::MAX_VOLUME_PCT);
    let ratio = i32_to_slider_ratio(i32::from(vol_pct), 0, 200);
    let is_dragging = menu.dragging_slider;
    let is_muted = vol_pct == 0;
    let is_boosted = vol_pct > 100;

    let badge_bg = if is_muted {
        AstraTheme::danger_soft_bg()
    } else if is_boosted {
        rgba(0x7c3aed3d)
    } else if vol_pct == 100 {
        AstraTheme::pill_idle()
    } else {
        AstraTheme::emerald_soft_bg()
    };
    let badge_fg = if is_muted {
        AstraTheme::danger_text()
    } else if is_boosted {
        AstraTheme::accent_primary_light()
    } else if vol_pct == 100 {
        AstraTheme::text_light()
    } else {
        AstraTheme::emerald_text()
    };
    let fill_color = if is_muted {
        AstraTheme::accent_danger()
    } else if is_boosted {
        AstraTheme::accent_primary_hover()
    } else {
        AstraTheme::accent_primary()
    };

    let capture_bounds = menu.slider_bounds.clone();
    let read_bounds = menu.slider_bounds.clone();
    let uid_drag = menu.user_id.clone();
    let uid_mute = menu.user_id.clone();
    let uid_reset = menu.user_id.clone();
    let uid_profile = menu.user_id.clone();
    let anchor_fallback_left = (left_px + 20.0).max(16.0);

    div()
        .id("peer-volume-menu-root")
        .absolute()
        .inset_0()
        .child(
            div()
                .id("peer-volume-menu-backdrop")
                .absolute()
                .inset_0()
                .occlude()
                .on_mouse_move(
                    cx.listener(|this, ev, _window, cx| this.handle_glass_cursor_move(ev, cx)),
                )
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _, _, _| {
                        if let AppScreen::Workspace(ref mut w) = this.screen
                            && let Some(ref mut m) = w.voice_ui.peer_volume_menu
                        {
                            m.suppress_next_backdrop_close = false;
                        }
                    }),
                )
                .on_mouse_up(
                    MouseButton::Left,
                    cx.listener(|this, _, _, cx| this.finish_peer_volume_slider_drag(true, cx)),
                )
                .on_mouse_down(
                    MouseButton::Right,
                    cx.listener(|this, _, _, cx| {
                        cx.stop_propagation();
                        if let AppScreen::Workspace(ref mut w) = this.screen {
                            w.voice_ui.peer_volume_menu = None;
                            cx.notify();
                        }
                    }),
                )
                .on_click(cx.listener(|this, _, _, cx| {
                    if let AppScreen::Workspace(ref mut w) = this.screen {
                        if let Some(ref mut m) = w.voice_ui.peer_volume_menu
                            && m.suppress_next_backdrop_close
                        {
                            m.suppress_next_backdrop_close = false;
                            cx.notify();
                            return;
                        }
                        w.voice_ui.peer_volume_menu = None;
                        cx.notify();
                    }
                })),
        )
        .child(
            div()
                .id("peer-volume-menu-card")
                .absolute()
                .left(px(left_px))
                .top(px(top_px))
                .w(px(menu_w))
                .rounded(px(18.0))
                .overflow_hidden()
                .occlude()
                .border_1()
                .border_color(AstraTheme::glass_contour())
                .shadow(AstraTheme::center_island_shadows())
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_mouse_down(MouseButton::Right, |_, _, cx| cx.stop_propagation())
                .on_mouse_up(
                    MouseButton::Left,
                    cx.listener(|this, _, _, cx| this.finish_peer_volume_slider_drag(false, cx)),
                )
                .on_mouse_move(
                    cx.listener(|this, ev, _window, cx| this.handle_glass_cursor_move(ev, cx)),
                )
                .p(px(13.0))
                .flex()
                .flex_col()
                .gap(px(10.0))
                .child(AstraTheme::glass_backdrop_layer(
                    Corners::all(px(18.0)),
                    AstraTheme::modal_glass_params(),
                ))
                // Header
                .child(
                    div()
                        .relative()
                        .w_full()
                        .min_w_0()
                        .flex()
                        .items_start()
                        .justify_between()
                        .gap_2()
                        .child(
                            div()
                                .min_w_0()
                                .flex_1()
                                .flex()
                                .flex_col()
                                .gap(px(1.5))
                                .child(
                                    div()
                                        .truncate()
                                        .text_xs()
                                        .font_weight(FontWeight::EXTRA_BOLD)
                                        .text_color(AstraTheme::text_primary())
                                        .child(menu.display_name.clone()),
                                )
                                .when(!menu.handle.is_empty(), |col| {
                                    col.child(
                                        div()
                                            .truncate()
                                            .text_size(px(10.5))
                                            .text_color(AstraTheme::text_muted())
                                            .child(menu.handle.clone()),
                                    )
                                }),
                        )
                        .child(
                            div()
                                .id("btn-peer-vol-menu-close")
                                .size(px(22.0))
                                .flex_shrink_0()
                                .rounded_full()
                                .cursor_pointer()
                                .bg(AstraTheme::pill_idle())
                                .hover(|s| s.bg(AstraTheme::pill_hover()))
                                .flex()
                                .items_center()
                                .justify_center()
                                .text_size(px(10.5))
                                .text_color(AstraTheme::text_secondary())
                                .on_click(cx.listener(|this, _, _, cx| {
                                    if let AppScreen::Workspace(ref mut w) = this.screen {
                                        w.voice_ui.peer_volume_menu = None;
                                        cx.notify();
                                    }
                                }))
                                .child("✕"),
                        ),
                )
                // Continuous 0–200% Volume Slider Section
                .child(
                    div()
                        .relative()
                        .w_full()
                        .px(px(10.0))
                        .py(px(8.0))
                        .rounded(px(12.0))
                        .bg(AstraTheme::input_recessed())
                        .border_1()
                        .border_color(if is_dragging {
                            AstraTheme::accent_primary()
                        } else {
                            AstraTheme::divider()
                        })
                        .flex()
                        .flex_col()
                        .gap(px(5.0))
                        .child(
                            div()
                                .w_full()
                                .flex()
                                .items_center()
                                .justify_between()
                                .gap_2()
                                .child(
                                    div()
                                        .text_xs()
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(AstraTheme::text_light())
                                        .child("Громкость участника"),
                                )
                                .child(
                                    div()
                                        .px(px(8.0))
                                        .py(px(2.0))
                                        .rounded_full()
                                        .bg(badge_bg)
                                        .text_size(px(11.0))
                                        .font_weight(FontWeight::BOLD)
                                        .text_color(badge_fg)
                                        .child(format!("{vol_pct}%")),
                                ),
                        )
                        .child(
                            div()
                                .id("peer-volume-slider-track")
                                .w_full()
                                .h(px(22.0))
                                .px(px(7.0))
                                .cursor_pointer()
                                .flex()
                                .items_center()
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(move |this, ev: &gpui::MouseDownEvent, _, cx| {
                                        cx.stop_propagation();
                                        let (left, width) = read_bounds
                                            .borrow()
                                            .unwrap_or((anchor_fallback_left, menu_w - 60.0));
                                        let safe_w = width.max(1.0);
                                        if let AppScreen::Workspace(ref mut w) = this.screen
                                            && let Some(ref mut m) = w.voice_ui.peer_volume_menu
                                        {
                                            m.dragging_slider = true;
                                            m.track_left_px = left;
                                            m.track_width_px = safe_w;
                                        }
                                        let initial_ratio = ((f32::from(ev.position.x) - left)
                                            / safe_w)
                                            .clamp(0.0, 1.0);
                                        let next_pct =
                                            slider_ratio_to_i32(initial_ratio, 0, 200) as u8;
                                        this.set_remote_peer_volume_pct(
                                            &uid_drag, next_pct, false, cx,
                                        );
                                    }),
                                )
                                .child(
                                    div()
                                        .relative()
                                        .w_full()
                                        .h(px(6.0))
                                        .rounded_full()
                                        .bg(rgba(0xffffff22))
                                        // Unity 100% midpoint notch
                                        .child(
                                            div()
                                                .absolute()
                                                .left(gpui::relative(0.5))
                                                .top(px(-2.0))
                                                .w(px(2.0))
                                                .h(px(10.0))
                                                .rounded_full()
                                                .bg(rgba(0xffffff55)),
                                        )
                                        .child(
                                            gpui::canvas(
                                                move |bounds, _, _| {
                                                    *capture_bounds.borrow_mut() = Some((
                                                        f32::from(bounds.origin.x),
                                                        f32::from(bounds.size.width),
                                                    ));
                                                },
                                                |_, _, _, _| {},
                                            )
                                            .absolute()
                                            .inset_0(),
                                        )
                                        .child(
                                            div()
                                                .relative()
                                                .h_full()
                                                .w(gpui::relative(ratio))
                                                .rounded_full()
                                                .bg(fill_color)
                                                .child(
                                                    div()
                                                        .absolute()
                                                        .right(px(-7.0))
                                                        .top(px(-4.5))
                                                        .size(px(15.0))
                                                        .rounded_full()
                                                        .bg(rgb(0xffffff))
                                                        .border_2()
                                                        .border_color(if is_dragging {
                                                            AstraTheme::accent_primary_light()
                                                        } else {
                                                            AstraTheme::accent_primary()
                                                        })
                                                        .shadow(vec![
                                                            BoxShadow::new(
                                                                px(0.0),
                                                                px(1.0),
                                                                rgba(0x00000088).into(),
                                                            )
                                                            .blur_radius(px(5.0)),
                                                        ]),
                                                ),
                                        ),
                                ),
                        )
                        .child(
                            div()
                                .w_full()
                                .flex()
                                .items_center()
                                .justify_between()
                                .text_size(px(10.0))
                                .text_color(AstraTheme::text_muted())
                                .child("0%")
                                .child(if is_boosted {
                                    "Мягкий лимитер (>100%)"
                                } else {
                                    "100%"
                                })
                                .child("200%"),
                        ),
                )
                // Quick Actions: Mute + Reset to 100% + Profile
                .child(
                    div()
                        .relative()
                        .w_full()
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .gap(px(6.0))
                        .child(
                            div()
                                .id("btn-peer-vol-mute-toggle")
                                .flex_1()
                                .px(px(9.0))
                                .py(px(6.0))
                                .rounded(px(10.0))
                                .cursor_pointer()
                                .bg(if is_muted {
                                    AstraTheme::emerald_soft_bg()
                                } else {
                                    AstraTheme::danger_soft_bg()
                                })
                                .hover(|s| s.bg(AstraTheme::pill_hover()))
                                .border_1()
                                .border_color(if is_muted {
                                    rgba(0x10b98166)
                                } else {
                                    rgba(0xef444466)
                                })
                                .flex()
                                .items_center()
                                .justify_center()
                                .whitespace_nowrap()
                                .text_size(px(11.0))
                                .font_weight(FontWeight::BOLD)
                                .text_color(if is_muted {
                                    AstraTheme::emerald_text()
                                } else {
                                    AstraTheme::danger_text()
                                })
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    let target_pct = if is_muted { 100 } else { 0 };
                                    this.set_remote_peer_volume_pct(
                                        &uid_mute, target_pct, true, cx,
                                    );
                                }))
                                .child(if is_muted {
                                    "🔊 Включить"
                                } else {
                                    "🔇 Заглушить"
                                }),
                        )
                        .child(
                            div()
                                .id("btn-peer-vol-reset-100")
                                .flex_1()
                                .px(px(9.0))
                                .py(px(6.0))
                                .rounded(px(10.0))
                                .cursor_pointer()
                                .bg(if vol_pct != 100 {
                                    AstraTheme::active_channel_bg()
                                } else {
                                    AstraTheme::pill_idle()
                                })
                                .hover(|s| s.bg(AstraTheme::pill_hover()))
                                .border_1()
                                .border_color(if vol_pct != 100 {
                                    rgba(0xa78bfa78)
                                } else {
                                    AstraTheme::divider()
                                })
                                .flex()
                                .items_center()
                                .justify_center()
                                .whitespace_nowrap()
                                .text_size(px(11.0))
                                .font_weight(FontWeight::BOLD)
                                .text_color(if vol_pct != 100 {
                                    AstraTheme::text_primary()
                                } else {
                                    AstraTheme::text_secondary()
                                })
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.set_remote_peer_volume_pct(&uid_reset, 100, true, cx);
                                }))
                                .child("↺ Сбросить 100%"),
                        )
                        .when(has_profile_user, |row| {
                            row.child(
                                div()
                                    .id("btn-peer-vol-open-profile")
                                    .px(px(9.0))
                                    .py(px(6.0))
                                    .rounded(px(10.0))
                                    .cursor_pointer()
                                    .bg(AstraTheme::pill_idle())
                                    .hover(|s| s.bg(AstraTheme::pill_hover()))
                                    .border_1()
                                    .border_color(AstraTheme::divider())
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .text_size(px(11.0))
                                    .text_color(AstraTheme::text_light())
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        let target_user =
                                            if let AppScreen::Workspace(ref mut w) = this.screen {
                                                w.voice_ui.peer_volume_menu = None;
                                                w.snapshot.users.get(&uid_profile).cloned()
                                            } else {
                                                None
                                            };
                                        if let Some(u) = target_user {
                                            this.open_user_profile(u, cx);
                                        } else {
                                            cx.notify();
                                        }
                                    }))
                                    .child("👤"),
                            )
                        }),
                ),
        )
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn active_or_failed_room_id_persists_across_connecting_connected_and_failed() {
        let mut ui = VoiceUiState::default();
        assert!(!ui.is_active());
        assert_eq!(ui.active_or_failed_room_id(), None);

        ui.last_room_id = Some("voice-lobby".into());
        ui.connection = VoiceConnectionState::Connecting {
            room_id: "voice-lobby".into(),
        };
        assert!(ui.is_active());
        assert_eq!(ui.active_or_failed_room_id(), Some("voice-lobby"));

        ui.connection = VoiceConnectionState::Reconnecting {
            room_id: "voice-lobby".into(),
            muted: true,
            deafened: false,
            camera_on: false,
            screen_share_on: false,
            noise_suppression: true,
        };
        assert!(ui.is_active());
        assert_eq!(ui.connected_room_id(), Some("voice-lobby"));
        assert_eq!(ui.active_or_failed_room_id(), Some("voice-lobby"));

        ui.connection = VoiceConnectionState::Connected {
            room_id: "voice-lobby".into(),
            muted: false,
            deafened: false,
            camera_on: false,
            screen_share_on: false,
            noise_suppression: true,
            ping_ms: 25,
        };
        assert!(ui.is_active());
        assert_eq!(ui.active_or_failed_room_id(), Some("voice-lobby"));

        ui.connection = VoiceConnectionState::Failed("timeout".into());
        assert!(ui.is_active());
        assert_eq!(ui.connected_room_id(), None);
        assert_eq!(ui.active_or_failed_room_id(), Some("voice-lobby"));
    }

    #[test]
    fn call_duration_ring_pulse_equalizer_and_preview_parse_work_cleanly() {
        assert_eq!(format_call_duration(0), "00:00");
        assert_eq!(format_call_duration(84), "01:24");
        assert_eq!(format_call_duration(3_665), "1:01:05");

        for offset in [0.0f32, 0.5] {
            for step in 0..10 {
                let (d, a) = call_ring_pulse_sample(step as f64 * 0.25, offset);
                assert!((96.0..=146.5).contains(&d), "diameter out of bounds: {d}");
                assert!((0.0..=0.52).contains(&a), "alpha out of bounds: {a}");
            }
        }

        assert_eq!(equalizer_bar_height(0, 0.5, false), 4.0);
        for i in 0..12 {
            let h = equalizer_bar_height(i, 1.25, true);
            assert!((6.0..=22.1).contains(&h), "bar height out of bounds: {h}");
        }

        assert_eq!(
            CallUiPreviewMode::from_env_str("outgoing"),
            Some(CallUiPreviewMode::Outgoing)
        );
        assert_eq!(
            CallUiPreviewMode::from_env_str("INCOMING"),
            Some(CallUiPreviewMode::Incoming)
        );
        assert_eq!(
            CallUiPreviewMode::from_env_str("active"),
            Some(CallUiPreviewMode::Active)
        );
        assert_eq!(
            CallUiPreviewMode::from_env_str("stage"),
            Some(CallUiPreviewMode::Stage)
        );
        assert_eq!(CallUiPreviewMode::from_env_str("unknown"), None);
    }

    #[test]
    fn resolve_dm_call_peer_uses_target_for_outgoing_and_caller_for_incoming() {
        let mut users = HashMap::new();
        users.insert(
            "usr_me".into(),
            NexusUser {
                id: "usr_me".into(),
                username: "arlekin".into(),
                display_name: "Arlekin".into(),
                ..Default::default()
            },
        );
        users.insert(
            "usr_peer".into(),
            NexusUser {
                id: "usr_peer".into(),
                username: "oksana70".into(),
                display_name: "Оксана".into(),
                ..Default::default()
            },
        );

        let outgoing = DmCallBanner {
            call_id: "c1".into(),
            channel_id: "dm:usr_me_usr_peer".into(),
            caller_id: "usr_me".into(),
            caller_name: "Arlekin".into(),
            target_user_id: "usr_peer".into(),
            with_video: false,
            started_at: 1000,
            incoming: false,
        };
        let (seed, name, handle, u) = resolve_dm_call_peer(&outgoing, &users);
        assert_eq!(seed, "usr_peer");
        assert_eq!(name, "Оксана");
        assert_eq!(handle, "@oksana70");
        assert!(u.is_some());

        let incoming = DmCallBanner {
            call_id: "c2".into(),
            channel_id: "dm:usr_me_usr_peer".into(),
            caller_id: "usr_peer".into(),
            caller_name: "Оксана".into(),
            target_user_id: "usr_me".into(),
            with_video: true,
            started_at: 2000,
            incoming: true,
        };
        let (seed2, name2, handle2, u2) = resolve_dm_call_peer(&incoming, &users);
        assert_eq!(seed2, "usr_peer");
        assert_eq!(name2, "Оксана");
        assert_eq!(handle2, "@oksana70");
        assert!(u2.is_some());

        // Missing user in cache on outgoing must NEVER fall back to caller_name (local user's name)
        let missing_out = DmCallBanner {
            target_user_id: "usr_unknown".into(),
            ..outgoing
        };
        let empty_users = HashMap::new();
        let (seed3, name3, handle3, u3) = resolve_dm_call_peer(&missing_out, &empty_users);
        assert_eq!(seed3, "usr_unknown");
        assert_ne!(name3, "Arlekin");
        assert!(handle3.is_empty());
        assert!(u3.is_none());
    }

    #[test]
    fn clamp_context_menu_origin_keeps_menu_inside_viewport() {
        // Normal placement fits directly at anchor
        assert_eq!(
            clamp_context_menu_origin(320.0, 200.0, 280.0, 220.0, 1280.0, 800.0),
            (320.0, 200.0)
        );
        // Near right edge clamps inward with 12 px margin
        assert_eq!(
            clamp_context_menu_origin(1220.0, 200.0, 280.0, 220.0, 1280.0, 800.0),
            (988.0, 200.0)
        );
        // Near bottom edge flips upward cleanly above cursor
        assert_eq!(
            clamp_context_menu_origin(320.0, 760.0, 280.0, 220.0, 1280.0, 800.0),
            (320.0, 534.0)
        );
        // Top/left boundary never goes negative or inside padding
        assert_eq!(
            clamp_context_menu_origin(-20.0, -10.0, 280.0, 220.0, 1280.0, 800.0),
            (12.0, 12.0)
        );
    }
}
