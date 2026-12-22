use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::f64::consts::TAU;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use astra_core::models::{DmCallBanner, NexusUser};
use gpui::{
    AnyElement, App, Bounds, BoxShadow, Context, Corners, ElementId, FontWeight, Image,
    ImageSource, MouseButton, ObjectFit, Pixels, Point, RenderImage, Rgba, SharedString, div, img,
    linear_color_stop, linear_gradient, prelude::*, px, rgb, rgba,
};

use crate::platform::ScreenCaptureSource;
use crate::rtc::audio::AudioDevicesSnapshot;
use crate::rtc::voice_notes::CameraDeviceEntry;
use crate::rtc::{
    ActiveCameraStreamInfo, CameraFps, ScreenShareFps, ScreenShareResolution, VideoTrackKind,
    VoiceConnectionState, VoiceParticipantView, is_local_video_identity,
    screen_share_max_bitrate_bps,
};

fn current_process_pid() -> u32 {
    #[cfg(target_os = "windows")]
    {
        astra_win32::current_process_id()
    }
    #[cfg(not(target_os = "windows"))]
    {
        std::process::id()
    }
}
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
pub const FULLSCREEN_CONTROLS_IDLE_SECS: u64 = 3;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScreenShareFullscreenAction {
    None,
    EnterOsFullscreen,
    ExitOsFullscreen { restore_maximized: bool },
}

#[derive(Debug, Clone)]
pub struct ScreenShareFullscreenState {
    pub identity: String,
    pub entered_os_fullscreen: bool,
    pub window_was_maximized: bool,
    pub last_interaction_at: Instant,
    pub dragging_volume_slider: bool,
    pub volume_slider_left_px: f32,
    pub volume_slider_width_px: f32,
    pub volume_slider_bounds: Rc<RefCell<Option<Bounds<Pixels>>>>,
    pub last_nonzero_volume_pct: u8,
}

impl ScreenShareFullscreenState {
    pub fn new(
        identity: String,
        entered_os_fullscreen: bool,
        window_was_maximized: bool,
        now: Instant,
    ) -> Self {
        Self {
            identity,
            entered_os_fullscreen,
            window_was_maximized,
            last_interaction_at: now,
            dragging_volume_slider: false,
            volume_slider_left_px: 0.0,
            volume_slider_width_px: 140.0,
            volume_slider_bounds: Rc::new(RefCell::new(None)),
            last_nonzero_volume_pct: 100,
        }
    }
}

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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ScreenPickerTab {
    #[default]
    Applications,
    Screens,
}

impl ScreenPickerTab {
    pub fn matches_source(self, src: &ScreenCaptureSource) -> bool {
        match self {
            Self::Applications => !src.is_monitor,
            Self::Screens => src.is_monitor,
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
    pub screen_picker_tab: ScreenPickerTab,
    pub show_screen_quality_menu: bool,
    pub screen_picker_gen: u64,
    pub screen_picker_thumbnails: HashMap<String, Arc<RenderImage>>,
    pub screen_picker_icons: HashMap<String, Arc<RenderImage>>,
    pub screen_picker_loading_ids: HashSet<String>,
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
    pub active_camera_info: Option<ActiveCameraStreamInfo>,
    pub mic_unavailable_reason: Option<String>,
    pub video_frames: HashMap<(String, VideoTrackKind), Arc<RenderImage>>,
    pub local_screen_preview_hidden: bool,
    pub local_screen_share_stopping: bool,
    pub screen_share_fullscreen: Option<ScreenShareFullscreenState>,
    pub fullscreen_controls_gen: u64,
    // UI-only call presentation state (timers, animation phase, minimize toggle, preview)
    pub connected_at: Option<Instant>,
    pub connecting_started_at: Option<Instant>,
    pub ringing_started_at: Option<Instant>,
    pub ringing_call_key: Option<String>,
    pub outgoing_call_in_flight: bool,
    pub outgoing_in_flight_since: Option<Instant>,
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
            screen_picker_tab: ScreenPickerTab::Applications,
            show_screen_quality_menu: false,
            screen_picker_gen: 0,
            screen_picker_thumbnails: HashMap::new(),
            screen_picker_icons: HashMap::new(),
            screen_picker_loading_ids: HashSet::new(),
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
            active_camera_info: None,
            mic_unavailable_reason: None,
            video_frames: HashMap::new(),
            local_screen_preview_hidden: false,
            local_screen_share_stopping: false,
            screen_share_fullscreen: None,
            fullscreen_controls_gen: 0,
            connected_at: None,
            connecting_started_at: None,
            ringing_started_at: None,
            ringing_call_key: None,
            outgoing_call_in_flight: false,
            outgoing_in_flight_since: None,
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

    pub fn is_live_or_connecting(&self) -> bool {
        matches!(
            self.connection,
            VoiceConnectionState::Connecting { .. }
                | VoiceConnectionState::Connected { .. }
                | VoiceConnectionState::Reconnecting { .. }
        )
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

    pub fn remove_video_frame(
        &mut self,
        identity: &str,
        kind: VideoTrackKind,
        cx: &mut App,
    ) -> ScreenShareFullscreenAction {
        if let Some(old) = self.video_frames.remove(&(identity.to_string(), kind)) {
            cx.drop_image(old, None);
        }
        self.sync_screen_share_fullscreen_with_state()
    }

    pub fn remove_local_screen_share_preview(
        &mut self,
        me_user_id: &str,
        cx: &mut App,
    ) -> ScreenShareFullscreenAction {
        let keys: Vec<(String, VideoTrackKind)> = self
            .video_frames
            .keys()
            .filter(|(id, kind)| {
                *kind == VideoTrackKind::ScreenShare && is_local_video_identity(id, me_user_id)
            })
            .cloned()
            .collect();
        for key in keys {
            if let Some(old) = self.video_frames.remove(&key) {
                cx.drop_image(old, None);
            }
        }
        self.sync_screen_share_fullscreen_with_state()
    }

    pub fn clear_screen_picker_previews(&mut self, cx: &mut App) {
        self.screen_picker_loading_ids.clear();
        for (_, old) in self.screen_picker_thumbnails.drain() {
            cx.drop_image(old, None);
        }
        for (_, old) in self.screen_picker_icons.drain() {
            cx.drop_image(old, None);
        }
    }

    pub fn close_screen_picker(&mut self, cx: &mut App) {
        self.show_screen_picker = false;
        self.show_screen_quality_menu = false;
        self.screen_picker_gen = self.screen_picker_gen.wrapping_add(1);
        self.capture_sources.clear();
        self.clear_screen_picker_previews(cx);
    }

    pub fn put_screen_picker_preview(
        &mut self,
        source_id: String,
        thumbnail: Option<Arc<RenderImage>>,
        icon: Option<Arc<RenderImage>>,
        cx: &mut App,
    ) {
        self.screen_picker_loading_ids.remove(&source_id);
        if let Some(thumb) = thumbnail
            && let Some(old) = self
                .screen_picker_thumbnails
                .insert(source_id.clone(), thumb)
        {
            cx.drop_image(old, None);
        }
        if let Some(ic) = icon
            && let Some(old) = self.screen_picker_icons.insert(source_id, ic)
        {
            cx.drop_image(old, None);
        }
    }

    pub fn prune_inactive_video_frames(
        &mut self,
        me_user_id: &str,
        camera_on: bool,
        screen_share_on: bool,
        participants: &[VoiceParticipantView],
        cx: &mut App,
    ) -> ScreenShareFullscreenAction {
        let allow_local_screen = screen_share_on
            && !self.local_screen_preview_hidden
            && !self.local_screen_share_stopping;
        let stale_keys: Vec<(String, VideoTrackKind)> = self
            .video_frames
            .keys()
            .filter(|(id, kind)| {
                if is_local_video_identity(id, me_user_id) {
                    match kind {
                        VideoTrackKind::Camera => !camera_on,
                        VideoTrackKind::ScreenShare => !allow_local_screen,
                    }
                } else {
                    let peer = participants.iter().find(|p| &p.identity == id);
                    match kind {
                        VideoTrackKind::Camera => !peer.is_some_and(|p| p.has_video),
                        VideoTrackKind::ScreenShare => !peer.is_some_and(|p| p.has_screen),
                    }
                }
            })
            .cloned()
            .collect();
        for key in stale_keys {
            if let Some(old) = self.video_frames.remove(&key) {
                cx.drop_image(old, None);
            }
        }
        self.sync_screen_share_fullscreen_with_state()
    }

    pub fn clear_all_video_frames(&mut self, cx: &mut App) -> ScreenShareFullscreenAction {
        self.close_screen_picker(cx);
        for (_, old) in self.video_frames.drain() {
            cx.drop_image(old, None);
        }
        self.exit_screen_share_fullscreen()
    }

    pub fn enter_screen_share_fullscreen(
        &mut self,
        identity: String,
        window_already_fullscreen: bool,
        window_was_maximized: bool,
        now: Instant,
    ) -> ScreenShareFullscreenAction {
        let prev = self.screen_share_fullscreen.take();
        let (entered_os_fullscreen, saved_maximized, action) = match prev {
            Some(ref old) => {
                if old.entered_os_fullscreen || window_already_fullscreen {
                    (
                        old.entered_os_fullscreen,
                        old.window_was_maximized,
                        ScreenShareFullscreenAction::None,
                    )
                } else {
                    (
                        true,
                        window_was_maximized,
                        ScreenShareFullscreenAction::EnterOsFullscreen,
                    )
                }
            }
            None => {
                if window_already_fullscreen {
                    (false, false, ScreenShareFullscreenAction::None)
                } else {
                    (
                        true,
                        window_was_maximized,
                        ScreenShareFullscreenAction::EnterOsFullscreen,
                    )
                }
            }
        };
        let mut next =
            ScreenShareFullscreenState::new(identity, entered_os_fullscreen, saved_maximized, now);
        if let Some(prev_vol) = prev.as_ref().map(|p| p.last_nonzero_volume_pct)
            && prev_vol > 0
        {
            next.last_nonzero_volume_pct = prev_vol;
        }
        self.screen_share_fullscreen = Some(next);
        action
    }

    pub fn exit_screen_share_fullscreen(&mut self) -> ScreenShareFullscreenAction {
        let Some(prev) = self.screen_share_fullscreen.take() else {
            return ScreenShareFullscreenAction::None;
        };
        if prev.entered_os_fullscreen {
            ScreenShareFullscreenAction::ExitOsFullscreen {
                restore_maximized: prev.window_was_maximized,
            }
        } else {
            ScreenShareFullscreenAction::None
        }
    }

    pub fn toggle_screen_share_fullscreen(
        &mut self,
        identity: String,
        window_already_fullscreen: bool,
        window_was_maximized: bool,
        now: Instant,
    ) -> ScreenShareFullscreenAction {
        if self
            .screen_share_fullscreen
            .as_ref()
            .is_some_and(|fs| fs.identity == identity)
        {
            self.exit_screen_share_fullscreen()
        } else {
            self.enter_screen_share_fullscreen(
                identity,
                window_already_fullscreen,
                window_was_maximized,
                now,
            )
        }
    }

    pub fn sync_screen_share_fullscreen_with_state(&mut self) -> ScreenShareFullscreenAction {
        let Some(ref fs) = self.screen_share_fullscreen else {
            return ScreenShareFullscreenAction::None;
        };
        let conn_broken = matches!(
            self.connection,
            VoiceConnectionState::Disconnected | VoiceConnectionState::Failed(_)
        );
        let has_frame = self
            .video_frames
            .contains_key(&(fs.identity.clone(), VideoTrackKind::ScreenShare));
        if conn_broken || !has_frame {
            self.exit_screen_share_fullscreen()
        } else {
            ScreenShareFullscreenAction::None
        }
    }
}

pub fn fullscreen_controls_visible(
    last_interaction_at: Instant,
    dragging_slider: bool,
    now: Instant,
) -> bool {
    dragging_slider
        || now.saturating_duration_since(last_interaction_at)
            < Duration::from_secs(FULLSCREEN_CONTROLS_IDLE_SECS)
}

pub fn compute_fullscreen_media_size(
    viewport_w: f32,
    viewport_h: f32,
    frame_w: u32,
    frame_h: u32,
) -> (f32, f32) {
    let ar = if frame_w > 0 && frame_h > 0 {
        frame_w as f32 / frame_h as f32
    } else {
        16.0 / 9.0
    };
    fit_aspect_box_strict(viewport_w.max(1.0), viewport_h.max(1.0), ar)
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
    pub camera_fps: CameraFps,
    pub active_camera_info: Option<ActiveCameraStreamInfo>,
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
    let is_connecting = matches!(props.connection, VoiceConnectionState::Connecting { .. });
    let can_control_media = is_connected || is_reconnecting;
    let is_failed = matches!(props.connection, VoiceConnectionState::Failed(_));
    let show_connecting_elapsed = is_connecting && props.elapsed_secs > 0;
    let show_force_reset = is_failed || (is_connecting && props.elapsed_secs >= 8);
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
        .flex_shrink_0()
        .px_4()
        .pb_3()
        .pt_1()
        .flex()
        .flex_col()
        .items_center()
        .gap_2();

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
                .child(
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
                                .child("📹 Частота камеры:"),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_wrap()
                                .items_center()
                                .gap(px(6.0))
                                .children(CameraFps::ALL.into_iter().enumerate().map(
                                    |(idx, fps)| {
                                        let active = props.camera_fps == fps;
                                        div()
                                            .id(SharedString::from(format!("dock-cam-fps-{idx}")))
                                            .px_2()
                                            .py(px(4.0))
                                            .rounded(px(8.0))
                                            .cursor_pointer()
                                            .bg(if active {
                                                AstraTheme::active_channel_bg()
                                            } else {
                                                AstraTheme::input_recessed()
                                            })
                                            .border_1()
                                            .border_color(if active {
                                                AstraTheme::accent_primary()
                                            } else {
                                                AstraTheme::divider()
                                            })
                                            .text_size(px(11.0))
                                            .font_weight(if active {
                                                FontWeight::BOLD
                                            } else {
                                                FontWeight::MEDIUM
                                            })
                                            .text_color(AstraTheme::text_primary())
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.set_camera_fps(fps, cx);
                                            }))
                                            .child(fps.label())
                                    },
                                ))
                                .when_some(
                                    props
                                        .active_camera_info
                                        .filter(|i| i.actual_fps < i.requested_fps),
                                    |row, info| {
                                        row.child(
                                            div()
                                                .px_2()
                                                .py(px(3.0))
                                                .rounded(px(7.0))
                                                .bg(AstraTheme::warn_soft_bg())
                                                .border_1()
                                                .border_color(AstraTheme::accent_tspu_warn())
                                                .text_size(px(10.0))
                                                .text_color(AstraTheme::warn_text())
                                                .child(format!(
                                                    "Факт: {} FPS ({}×{})",
                                                    info.actual_fps, info.width, info.height
                                                )),
                                        )
                                    },
                                ),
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
                                    .when(can_control_media || show_connecting_elapsed, |row| {
                                        let badge_bg = if can_control_media {
                                            rgba(0x10b98126)
                                        } else {
                                            rgba(0xf59e0b26)
                                        };
                                        let badge_border = if can_control_media {
                                            rgba(0x10b98155)
                                        } else {
                                            rgba(0xf59e0b55)
                                        };
                                        let badge_fg = if can_control_media {
                                            AstraTheme::emerald_text()
                                        } else {
                                            AstraTheme::warn_text()
                                        };
                                        row.child(
                                            div()
                                                .flex_shrink_0()
                                                .h(px(20.0))
                                                .px(px(7.0))
                                                .rounded_full()
                                                .bg(badge_bg)
                                                .border_1()
                                                .border_color(badge_border)
                                                .flex()
                                                .items_center()
                                                .justify_center()
                                                .text_size(px(10.5))
                                                .line_height(px(12.0))
                                                .font_weight(FontWeight::BOLD)
                                                .text_color(badge_fg)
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
                    .when(show_force_reset, |row| {
                        row.child(
                            div()
                                .id("btn-voice-force-reset")
                                .h(px(32.0))
                                .px_3()
                                .rounded_full()
                                .cursor_pointer()
                                .bg(AstraTheme::pill_idle())
                                .hover(|s| s.bg(AstraTheme::pill_hover()))
                                .border_1()
                                .border_color(rgba(0xf59e0b66))
                                .flex()
                                .items_center()
                                .text_xs()
                                .font_weight(FontWeight::BOLD)
                                .text_color(AstraTheme::warn_text())
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.force_reset_call_session(cx);
                                }))
                                .child("Сбросить"),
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

const VIDEO_TILE_CHROME_W: f32 = 14.0;
const VIDEO_TILE_CHROME_H: f32 = 44.0;
const VIDEO_MIN_TILE_WIDTH: f32 = 216.0;
const VIDEO_MIN_SCROLL_TILE_HEIGHT: f32 = 156.0;

/// Available dimensions inside the Center Island voice stage derived from window viewport metrics.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct VoiceStageViewportMetrics {
    pub center_width_px: f32,
    pub center_height_px: f32,
    pub top_clearance_px: f32,
    pub dock_height_px: f32,
    pub stage_inner_width_px: f32,
    pub video_area_height_px: f32,
}

impl Default for VoiceStageViewportMetrics {
    fn default() -> Self {
        estimate_voice_stage_metrics(1160.0, 740.0, false, true)
    }
}

/// Computes stage layout clearances and usable video grid budget for a window viewport.
pub fn estimate_voice_stage_metrics(
    viewport_width_px: f32,
    viewport_height_px: f32,
    is_staff: bool,
    voice_active: bool,
) -> VoiceStageViewportMetrics {
    let center_width_px = (viewport_width_px - 520.0).max(400.0);
    let center_height_px = (viewport_height_px - 20.0).max(320.0);
    let top_nav_wraps = (is_staff && voice_active && center_width_px < 700.0)
        || (is_staff && center_width_px < 570.0)
        || center_width_px < 470.0;
    let top_clearance_px = if top_nav_wraps { 92.0 } else { 60.0 };
    let dock_height_px = if center_width_px < 540.0 { 114.0 } else { 72.0 };
    let stage_inner_width_px = (center_width_px - 32.0).clamp(320.0, 1360.0);
    let header_and_strip_chrome = if stage_inner_width_px < 520.0 {
        134.0
    } else {
        118.0
    };
    let stage_content_height =
        (center_height_px - dock_height_px - top_clearance_px - 12.0).max(200.0);
    let video_area_height_px = (stage_content_height - header_and_strip_chrome).max(160.0);

    VoiceStageViewportMetrics {
        center_width_px,
        center_height_px,
        top_clearance_px,
        dock_height_px,
        stage_inner_width_px,
        video_area_height_px,
    }
}

/// Calculated outer card and inner media dimensions (`px`) for a single voice video stream tile.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct VoiceVideoTileLayout {
    pub tile_w: f32,
    pub tile_h: f32,
    pub media_w: f32,
    pub media_h: f32,
}

/// Responsive row/column layout for `N >= 0` live video streams inside the call stage.
#[derive(Debug, Clone, PartialEq)]
pub struct VoiceVideoGridLayout {
    pub cols: usize,
    pub rows: usize,
    pub gap_px: f32,
    pub tiles: Vec<VoiceVideoTileLayout>,
    pub total_width_px: f32,
    pub total_height_px: f32,
}

/// Fits a media rectangle inside `(max_w, max_h)` preserving `aspect_ratio` while guaranteeing
/// `w / aspect_ratio <= h` so Taffy's intrinsic aspect-ratio leaf calculation never expands height.
fn fit_aspect_box_strict(max_w: f32, max_h: f32, aspect_ratio: f32) -> (f32, f32) {
    let ar = if aspect_ratio.is_finite() && aspect_ratio > 0.0 {
        aspect_ratio
    } else {
        16.0 / 9.0
    };
    let mw = max_w.floor().max(1.0);
    let mh = max_h.floor().max(1.0);
    let (mut w, h) = if mw / mh >= ar {
        let h = mh;
        let w = (h * ar).floor().clamp(1.0, mw);
        (w, h)
    } else {
        let h = (mw / ar).floor().clamp(1.0, mh);
        let w = (h * ar).floor().clamp(1.0, mw);
        (w, h)
    };
    if w > 1.0 && (w / ar) > h {
        w = (w - 1.0).max(1.0);
    }
    (w, h)
}

/// Computes responsive grid geometry so 1–4 streams fit cleanly inside `(avail_w, avail_h)`
/// without vertical clipping, and 5+ streams remain legible inside the stage scroll container.
pub fn compute_voice_video_grid_layout(
    frame_sizes: &[(u32, u32)],
    avail_w: f32,
    avail_h: f32,
) -> VoiceVideoGridLayout {
    let n = frame_sizes.len();
    if n == 0 {
        return VoiceVideoGridLayout {
            cols: 0,
            rows: 0,
            gap_px: 0.0,
            tiles: Vec::new(),
            total_width_px: 0.0,
            total_height_px: 0.0,
        };
    }

    let avail_w = avail_w.max(240.0);
    let avail_h = avail_h.max(160.0);

    let (cols, gap_px) = match n {
        1 => (1, 0.0),
        2 => {
            if avail_w >= 480.0 {
                (2, 12.0)
            } else {
                (1, 10.0)
            }
        }
        3 | 4 => {
            if avail_w >= 460.0 {
                (2, 10.0)
            } else {
                (1, 10.0)
            }
        }
        _ => {
            if avail_w >= 720.0 {
                (3, 10.0)
            } else if avail_w >= 460.0 {
                (2, 10.0)
            } else {
                (1, 10.0)
            }
        }
    };

    let rows = n.div_ceil(cols);
    let raw_cell_w =
        ((avail_w - gap_px * (cols.saturating_sub(1) as f32)) / (cols as f32)).max(160.0);
    let cell_w = if n == 1 {
        raw_cell_w.min(920.0)
    } else {
        raw_cell_w
    };

    let raw_cell_h = (avail_h - gap_px * (rows.saturating_sub(1) as f32)) / (rows.max(1) as f32);
    let cell_h = if n == 1 {
        avail_h.min(600.0)
    } else if rows <= 2 {
        raw_cell_h.max(120.0)
    } else {
        raw_cell_h.max(VIDEO_MIN_SCROLL_TILE_HEIGHT)
    };

    let max_mw = (cell_w - VIDEO_TILE_CHROME_W).max(80.0);
    let max_mh = (cell_h - VIDEO_TILE_CHROME_H).max(60.0);
    let min_tw = VIDEO_MIN_TILE_WIDTH.min(cell_w);

    let mut tiles = Vec::with_capacity(n);
    for &(src_w, src_h) in frame_sizes {
        let ar = if src_w > 0 && src_h > 0 {
            (src_w as f32 / src_h as f32).clamp(0.45, 2.4)
        } else {
            16.0 / 9.0
        };
        let (media_w, media_h) = fit_aspect_box_strict(max_mw, max_mh, ar);
        let tile_w = (media_w + VIDEO_TILE_CHROME_W).clamp(min_tw, cell_w);
        let tile_h = (media_h + VIDEO_TILE_CHROME_H)
            .min(cell_h)
            .max(VIDEO_TILE_CHROME_H + 1.0);
        tiles.push(VoiceVideoTileLayout {
            tile_w,
            tile_h,
            media_w,
            media_h,
        });
    }

    let mut total_width_px: f32 = 0.0;
    let mut total_height_px: f32 = 0.0;
    let row_count = tiles.chunks(cols).len();
    for (row_idx, row_tiles) in tiles.chunks(cols).enumerate() {
        let row_w = row_tiles.iter().map(|t| t.tile_w).sum::<f32>()
            + gap_px * (row_tiles.len().saturating_sub(1) as f32);
        let row_h = row_tiles.iter().map(|t| t.tile_h).fold(0.0f32, f32::max);
        total_width_px = total_width_px.max(row_w);
        total_height_px += row_h;
        if row_idx + 1 < row_count {
            total_height_px += gap_px;
        }
    }

    VoiceVideoGridLayout {
        cols,
        rows,
        gap_px,
        tiles,
        total_width_px,
        total_height_px,
    }
}

pub struct VoiceStageProps<'a> {
    pub room_id: Option<&'a str>,
    pub room_label: &'a str,
    pub dm_peer: Option<&'a NexusUser>,
    pub me_user_id: &'a str,
    pub me_name: &'a str,
    pub me_username: &'a str,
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
    pub local_screen_preview_hidden: bool,
    pub camera_fps: CameraFps,
    pub active_camera_info: Option<ActiveCameraStreamInfo>,
    pub mic_unavailable_reason: Option<&'a str>,
    pub stage_metrics: VoiceStageViewportMetrics,
}

pub fn should_accept_video_frame(
    is_active: bool,
    is_local: bool,
    kind: VideoTrackKind,
    preview_hidden: bool,
    stopping_local_screen: bool,
) -> bool {
    is_active
        && !(is_local
            && kind == VideoTrackKind::ScreenShare
            && (preview_hidden || stopping_local_screen))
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
    let has_video = !props.video_frames.is_empty();
    let is_dm_call_stage = props.room_id.is_some_and(|id| id.starts_with("dm:"))
        && !has_video
        && props.participants.len() <= 1;
    let is_centered_single_card = matches!(
        props.connection,
        VoiceConnectionState::Connecting { .. }
            | VoiceConnectionState::Reconnecting { .. }
            | VoiceConnectionState::Failed(_)
    ) || is_dm_call_stage;

    let mut stage_inner = div()
        .w_full()
        .max_w(px(if has_video { 1360.0 } else { 900.0 }))
        .mx_auto()
        .when(is_centered_single_card, |d| d.flex_1())
        .when(!is_centered_single_card, |d| d.flex_shrink_0())
        .flex()
        .flex_col()
        .gap(px(if has_video { 12.0 } else { 16.0 }))
        // Seamless stage header
        .child(
            div()
                .flex_shrink_0()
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
        )
        .when(local_screen && props.local_screen_preview_hidden, |stage| {
            stage.child(
                div()
                    .id("local-screen-preview-hidden-bar")
                    .w_full()
                    .flex_shrink_0()
                    .px_4()
                    .py(px(9.0))
                    .rounded(px(16.0))
                    .bg(rgba(0x0c0a18b8))
                    .border_1()
                    .border_color(rgba(0x34d39955))
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .justify_between()
                    .gap_3()
                    .child(
                        div()
                            .min_w_0()
                            .flex()
                            .items_center()
                            .gap_2()
                            .text_xs()
                            .text_color(AstraTheme::text_secondary())
                            .child(
                                div()
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(AstraTheme::emerald_text())
                                    .child("🖥️ Вы демонстрируете экран"),
                            )
                            .child("• превью скрыто (защита от «туннеля»)"),
                    )
                    .child(
                        div()
                            .id("btn-local-screen-show-preview")
                            .px_3()
                            .py(px(5.0))
                            .rounded_full()
                            .cursor_pointer()
                            .bg(rgba(0x34d39926))
                            .hover(|s| s.bg(rgba(0x34d3993d)))
                            .border_1()
                            .border_color(rgba(0x34d39966))
                            .text_xs()
                            .font_weight(FontWeight::BOLD)
                            .text_color(AstraTheme::emerald_text())
                            .whitespace_nowrap()
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.set_local_screen_share_preview_hidden(false, None, cx);
                            }))
                            .child("👁 Показать превью"),
                    ),
            )
        });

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
                .map(|u| u.username.trim())
                .filter(|u| !u.is_empty())
                .map(|u| format!("@{u}"))
                .unwrap_or_default();
            let peer_raw_av = extract_user_avatar_raw(remote_user);
            let peer_cached_av = lookup_cached_avatar(remote_user, peer_raw_av, props.avatar_cache);
            let remote_speaking = remote_p.is_some_and(|p| p.is_speaking && !p.is_muted);
            let remote_muted = remote_p.is_some_and(|p| p.is_muted);
            let remote_camera = remote_p.is_some_and(|p| p.has_video);
            let remote_screen = remote_p.is_some_and(|p| p.has_screen);

            let me_handle = if props.me_username.trim().is_empty() {
                String::new()
            } else {
                format!("@{}", props.me_username.trim())
            };
            let mic_unavailable = props.mic_unavailable_reason.is_some();

            let local_card = div()
                .id("dm-local-call-stage-card")
                .relative()
                .w(px(340.0))
                .max_w_full()
                .rounded(px(26.0))
                .overflow_hidden()
                .occlude()
                .border_1()
                .border_color(if local_is_speaking {
                    rgba(0x10b981cc)
                } else if mic_unavailable {
                    rgba(0xf43f5e66)
                } else {
                    rgba(0xffffff28)
                })
                .when(local_is_speaking, |card| card.shadow(voice_speaking_glow()))
                .when(!local_is_speaking, |card| {
                    card.shadow(AstraTheme::island_shadows())
                })
                .on_mouse_move(
                    cx.listener(|this, ev, _, cx| this.handle_glass_cursor_move(ev, cx)),
                )
                .p_5()
                .flex()
                .flex_col()
                .items_center()
                .gap(px(14.0))
                .child(AstraTheme::glass_backdrop_layer(
                    Corners::all(px(26.0)),
                    AstraTheme::call_card_glass_params(if local_is_speaking {
                        CALL_ACCENT_ACTIVE
                    } else {
                        CALL_ACCENT_OUTGOING
                    }),
                ))
                // Local avatar with live speaking halo
                .child(render_animated_avatar_stage(
                    92.0,
                    props.me_user_id,
                    props.me_avatar_raw,
                    props.me_name,
                    props.me_cached_avatar.clone(),
                    if local_is_speaking {
                        CALL_ACCENT_ACTIVE
                    } else {
                        CALL_ACCENT_OUTGOING
                    },
                    props.pulse_phase_secs,
                    false,
                    local_is_speaking,
                ))
                // Display name + @username + mic status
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
                                .text_size(px(20.0))
                                .font_weight(FontWeight::BOLD)
                                .text_color(AstraTheme::text_primary())
                                .child(format!("{} (Вы)", props.me_name)),
                        )
                        .when(!me_handle.is_empty(), |col| {
                            col.child(
                                div()
                                    .max_w_full()
                                    .truncate()
                                    .text_xs()
                                    .text_color(AstraTheme::text_muted())
                                    .child(me_handle),
                            )
                        })
                        .child(
                            div()
                                .max_w_full()
                                .truncate()
                                .text_xs()
                                .text_color(if mic_unavailable || local_muted {
                                    AstraTheme::danger_text()
                                } else if local_is_speaking {
                                    AstraTheme::emerald_text()
                                } else {
                                    AstraTheme::text_secondary()
                                })
                                .child(if mic_unavailable {
                                    "Микрофон недоступен"
                                } else if local_muted {
                                    "Микрофон выключен"
                                } else if local_is_speaking {
                                    "Вы говорите…"
                                } else {
                                    "Микрофон включён"
                                }),
                        ),
                )
                // 12-Bar Audio Equalizer driven purely by `local_is_speaking`
                .child(
                    div()
                        .relative()
                        .h(px(22.0))
                        .flex()
                        .items_center()
                        .justify_center()
                        .gap(px(4.0))
                        .children((0..12).map(|bar_idx| {
                            let h = equalizer_bar_height(
                                bar_idx,
                                props.pulse_phase_secs,
                                local_is_speaking,
                            );
                            div().w(px(4.0)).h(px(h)).rounded_full().bg(
                                if local_is_speaking {
                                    AstraTheme::online()
                                } else {
                                    rgba(0xffffff36)
                                },
                            )
                        })),
                )
                // Status chips: mic / deafen / camera / screen share
                .child(
                    div()
                        .relative()
                        .flex()
                        .flex_wrap()
                        .justify_center()
                        .gap(px(6.0))
                        .child(if mic_unavailable {
                            render_voice_status_chip(
                                "⚠️ Нет микрофона",
                                AstraTheme::danger_soft_bg(),
                                AstraTheme::accent_danger(),
                                AstraTheme::danger_text(),
                            )
                        } else {
                            render_voice_mic_badge(
                                local_is_speaking,
                                local_muted,
                                "🎙️ Микрофон вкл.",
                            )
                        })
                        .when(local_deafened, |row| {
                            row.child(render_voice_status_chip(
                                "🔕 Звук выкл.",
                                AstraTheme::danger_soft_bg(),
                                AstraTheme::accent_danger(),
                                AstraTheme::danger_text(),
                            ))
                        })
                        .when(local_camera, |row| {
                            row.child(render_voice_status_chip(
                                "📹 Камера",
                                rgba(0x8b5cf624),
                                rgba(0x8b5cf666),
                                AstraTheme::accent_primary_light(),
                            ))
                        })
                        .when(local_screen, |row| {
                            row.child(render_voice_status_chip(
                                "🖥️ Демонстрация",
                                AstraTheme::emerald_soft_bg(),
                                rgba(0x10b98166),
                                AstraTheme::emerald_text(),
                            ))
                        }),
                );

            let peer_card = div()
                .id("dm-active-call-stage-card")
                .relative()
                .w(px(340.0))
                .max_w_full()
                .rounded(px(26.0))
                .overflow_hidden()
                .occlude()
                .border_1()
                .border_color(if remote_speaking {
                    rgba(0x10b981cc)
                } else {
                    rgba(0x10b98155)
                })
                .when(remote_speaking, |card| card.shadow(voice_speaking_glow()))
                .when(!remote_speaking, |card| {
                    card.shadow(AstraTheme::island_shadows())
                })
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
                    cx.listener(|this, ev, _, cx| this.handle_glass_cursor_move(ev, cx)),
                )
                .p_5()
                .flex()
                .flex_col()
                .items_center()
                .gap(px(14.0))
                .child(AstraTheme::glass_backdrop_layer(
                    Corners::all(px(26.0)),
                    AstraTheme::call_card_glass_params(CALL_ACCENT_ACTIVE),
                ))
                // Peer avatar with animated speaking halo
                .child(render_animated_avatar_stage(
                    92.0,
                    peer_seed,
                    peer_raw_av,
                    peer_name,
                    peer_cached_av,
                    CALL_ACCENT_ACTIVE,
                    props.pulse_phase_secs,
                    false,
                    remote_speaking,
                ))
                // Name + @username + peer speaking/muted state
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
                                .text_size(px(20.0))
                                .font_weight(FontWeight::BOLD)
                                .text_color(AstraTheme::text_primary())
                                .child(peer_name.to_string()),
                        )
                        .when(!peer_handle.is_empty(), |col| {
                            col.child(
                                div()
                                    .max_w_full()
                                    .truncate()
                                    .text_xs()
                                    .text_color(AstraTheme::text_muted())
                                    .child(peer_handle.clone()),
                            )
                        })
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
                                } else if remote_p.is_some() {
                                    "В звонке".to_string()
                                } else {
                                    "Ожидание собеседника…".to_string()
                                }),
                        ),
                )
                // 12-Bar Audio Equalizer driven purely by `remote_speaking`
                .child(
                    div()
                        .relative()
                        .h(px(22.0))
                        .flex()
                        .items_center()
                        .justify_center()
                        .gap(px(4.0))
                        .children((0..12).map(|bar_idx| {
                            let h = equalizer_bar_height(
                                bar_idx,
                                props.pulse_phase_secs,
                                remote_speaking,
                            );
                            div().w(px(4.0)).h(px(h)).rounded_full().bg(
                                if remote_speaking {
                                    AstraTheme::online()
                                } else {
                                    rgba(0xffffff36)
                                },
                            )
                        })),
                )
                .when(remote_camera || remote_screen, |card| {
                    card.child(
                        div()
                            .relative()
                            .flex()
                            .flex_wrap()
                            .justify_center()
                            .gap(px(6.0))
                            .when(remote_camera, |row| {
                                row.child(render_voice_status_chip(
                                    "📹 Камера",
                                    rgba(0x8b5cf624),
                                    rgba(0x8b5cf666),
                                    AstraTheme::accent_primary_light(),
                                ))
                            })
                            .when(remote_screen, |row| {
                                row.child(render_voice_status_chip(
                                    "🖥️ Экран",
                                    AstraTheme::emerald_soft_bg(),
                                    rgba(0x10b98166),
                                    AstraTheme::emerald_text(),
                                ))
                            }),
                    )
                })
                // Peer volume controls (`🔇`, `50%`, `100%`, `150%`, `200%`)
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
                                    .child(format!("Громкость собеседника: {vol_pct}%")),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_wrap()
                                    .justify_center()
                                    .gap(px(5.0))
                                    .children(presets.into_iter().map(|(gain, label)| {
                                        let id_clone = identity_base.clone();
                                        let is_active = (p.volume - gain).abs() < 0.08;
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
                                            .hover(|s| s.bg(AstraTheme::pill_hover()))
                                            .border_1()
                                            .border_color(if is_active {
                                                rgba(0xa78bfa88)
                                            } else {
                                                AstraTheme::divider()
                                            })
                                            .text_xs()
                                            .text_color(AstraTheme::text_primary())
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                let pct = (gain * 100.0).round() as u8;
                                                this.set_remote_peer_volume_pct(
                                                    &id_clone, pct, true, cx,
                                                );
                                            }))
                                            .child(label)
                                    })),
                            ),
                    )
                });

            stage_inner.child(
                div()
                    .flex_1()
                    .w_full()
                    .flex()
                    .flex_col()
                    .items_center()
                    .justify_center()
                    .gap_4()
                    .py_3()
                    .child(
                        div()
                            .px_3()
                            .py(px(5.0))
                            .rounded_full()
                            .bg(AstraTheme::emerald_soft_bg())
                            .border_1()
                            .border_color(rgba(0x10b98166))
                            .flex()
                            .items_center()
                            .gap(px(7.0))
                            .child(div().size(px(7.0)).rounded_full().bg(AstraTheme::online()))
                            .child(
                                div()
                                    .text_xs()
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(AstraTheme::emerald_text())
                                    .child(format!("Astra Voice • {duration_label}")),
                            ),
                    )
                    .child(
                        div()
                            .id("dm-call-participants-grid")
                            .w_full()
                            .flex()
                            .flex_wrap()
                            .items_stretch()
                            .justify_center()
                            .gap(px(16.0))
                            .child(local_card)
                            .child(peer_card),
                    ),
            )
        }
        _ => stage_inner
            // Responsive Liquid Glass video / screen share grid
            .when(has_video, |el| {
                let frame_sizes: Vec<(u32, u32)> = props
                    .video_frames
                    .iter()
                    .map(|(_, _, frame)| {
                        let s = frame.size(0);
                        (s.width.0.max(0) as u32, s.height.0.max(0) as u32)
                    })
                    .collect();
                let grid_layout = compute_voice_video_grid_layout(
                    &frame_sizes,
                    props.stage_metrics.stage_inner_width_px,
                    props.stage_metrics.video_area_height_px,
                );
                el.child(
                    div()
                        .id("voice-video-grid")
                        .w_full()
                        .flex_shrink_0()
                        .flex()
                        .flex_col()
                        .items_center()
                        .gap(px(grid_layout.gap_px))
                        .children(props.video_frames.chunks(grid_layout.cols).enumerate().map(
                            |(row_idx, row_frames)| {
                                div()
                                    .w_full()
                                    .flex_shrink_0()
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .gap(px(grid_layout.gap_px))
                                    .children(row_frames.iter().enumerate().map(
                                        |(col_idx, (identity, kind, frame))| {
                                            let v_idx = row_idx * grid_layout.cols + col_idx;
                                            let tile = grid_layout.tiles[v_idx];
                                            let raw_size = frame.size(0);
                                            let raw_w = raw_size.width.0.max(0) as u32;
                                            let raw_h = raw_size.height.0.max(0) as u32;
                                            let (img_w, img_h) = if raw_w > 0 && raw_h > 0 {
                                                let inner_box_w =
                                                    (tile.tile_w - VIDEO_TILE_CHROME_W).max(1.0);
                                                fit_aspect_box_strict(
                                                    inner_box_w,
                                                    tile.media_h,
                                                    raw_w as f32 / raw_h as f32,
                                                )
                                            } else {
                                                (tile.media_w, tile.media_h)
                                            };

                                            let is_local_tile =
                                                is_local_video_identity(identity, props.me_user_id);
                                            let badge = match kind {
                                                VideoTrackKind::ScreenShare if is_local_tile => {
                                                    "🖥️ Ваша демонстрация".to_string()
                                                }
                                                VideoTrackKind::ScreenShare => {
                                                    "🖥️ Демонстрация экрана".to_string()
                                                }
                                                VideoTrackKind::Camera if is_local_tile => {
                                                    if let Some(info) = props.active_camera_info {
                                                        if info.actual_fps < info.requested_fps {
                                                            format!(
                                                                "📹 Ваша камера • {} FPS (выбрано {})",
                                                                info.actual_fps, info.requested_fps
                                                            )
                                                        } else {
                                                            format!(
                                                                "📹 Ваша камера • {} FPS",
                                                                info.actual_fps
                                                            )
                                                        }
                                                    } else {
                                                        format!(
                                                            "📹 Ваша камера • {}",
                                                            props.camera_fps.label()
                                                        )
                                                    }
                                                }
                                                VideoTrackKind::Camera => "📹 Камера".to_string(),
                                            };
                                            let resolved_video_user = (!is_local_tile).then(|| {
                                                resolve_voice_participant_user(
                                                    identity,
                                                    "",
                                                    props.users,
                                                )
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
                                                .id(SharedString::from(format!(
                                                    "voice-video-tile-{v_idx}"
                                                )))
                                                .relative()
                                                .w(px(tile.tile_w))
                                                .h(px(tile.tile_h))
                                                .flex_shrink_0()
                                                .p(px(6.0))
                                                .rounded(px(16.0))
                                                .overflow_hidden()
                                                .border_1()
                                                .border_color(if is_local_tile {
                                                    rgba(0x34d39966)
                                                } else {
                                                    rgba(0xa78bfa66)
                                                })
                                                .shadow(AstraTheme::island_shadows())
                                                .when_some(
                                                    remote_video_ctx,
                                                    |tile_el, (ctx_uid, ctx_name, ctx_handle)| {
                                                        tile_el.on_mouse_down(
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
                                                .on_mouse_move(cx.listener(|this, ev, _, cx| {
                                                    this.handle_glass_cursor_move(ev, cx)
                                                }))
                                                .flex()
                                                .flex_col()
                                                .gap(px(6.0))
                                                .child(AstraTheme::glass_backdrop_layer(
                                                    Corners::all(px(16.0)),
                                                    AstraTheme::call_card_glass_params(
                                                        CALL_ACCENT_OUTGOING,
                                                    ),
                                                ))
                                                .child({
                                                    let is_screen_tile =
                                                        *kind == VideoTrackKind::ScreenShare;
                                                    let fs_id_dbl = identity.clone();
                                                    let mut media_box = div()
                                                        .relative()
                                                        .w_full()
                                                        .h(px(tile.media_h))
                                                        .flex_shrink_0()
                                                        .rounded(px(11.0))
                                                        .overflow_hidden()
                                                        .bg(rgba(0x05040c88))
                                                        .flex()
                                                        .items_center()
                                                        .justify_center();
                                                    if is_screen_tile {
                                                        media_box = media_box
                                                            .cursor_pointer()
                                                            .on_mouse_down(
                                                                MouseButton::Left,
                                                                cx.listener(move |this, ev: &gpui::MouseDownEvent, window, cx| {
                                                                    if ev.click_count >= 2 {
                                                                        cx.stop_propagation();
                                                                        this.toggle_screen_share_fullscreen(
                                                                            fs_id_dbl.clone(),
                                                                            window,
                                                                            cx,
                                                                        );
                                                                    }
                                                                }),
                                                            );
                                                    }
                                                    media_box.child(
                                                        img(ImageSource::Render(frame.clone()))
                                                            .w(px(img_w))
                                                            .h(px(img_h))
                                                            .flex_shrink_0()
                                                            .object_fit(ObjectFit::Contain)
                                                            .rounded(px(11.0)),
                                                    )
                                                })
                                                .child({
                                                    let is_screen_tile =
                                                        *kind == VideoTrackKind::ScreenShare;
                                                    let fs_id_btn = identity.clone();
                                                    div()
                                                        .relative()
                                                        .w_full()
                                                        .h(px(24.0))
                                                        .flex_shrink_0()
                                                        .px_2()
                                                        .rounded(px(9.0))
                                                        .bg(rgba(0x0907148c))
                                                        .flex()
                                                        .items_center()
                                                        .justify_between()
                                                        .gap_2()
                                                        .text_xs()
                                                        .child(
                                                            div()
                                                                .min_w_0()
                                                                .truncate()
                                                                .font_weight(FontWeight::BOLD)
                                                                .text_color(
                                                                    AstraTheme::text_primary(),
                                                                )
                                                                .child(owner_name),
                                                        )
                                                        .child(
                                                            div()
                                                                .flex_shrink_0()
                                                                .flex()
                                                                .items_center()
                                                                .gap_2()
                                                                .child(
                                                                    div()
                                                                        .whitespace_nowrap()
                                                                        .text_color(
                                                                            AstraTheme::accent_primary_light(),
                                                                        )
                                                                        .child(badge),
                                                                )
                                                                .when(is_screen_tile, |bar| {
                                                                    bar.when(is_local_tile, |b| {
                                                                        b.child(
                                                                            div()
                                                                                .id(SharedString::from(format!(
                                                                                    "btn-local-screen-hide-preview-{v_idx}"
                                                                                )))
                                                                                .px(px(7.0))
                                                                                .py(px(2.0))
                                                                                .rounded(px(6.0))
                                                                                .cursor_pointer()
                                                                                .bg(rgba(0xffffff14))
                                                                                .border_1()
                                                                                .border_color(rgba(0xffffff24))
                                                                                .hover(|s| s.bg(rgba(0xffffff28)))
                                                                                .text_color(AstraTheme::text_secondary())
                                                                                .font_weight(FontWeight::SEMIBOLD)
                                                                                .whitespace_nowrap()
                                                                                .on_mouse_down(
                                                                                    MouseButton::Left,
                                                                                    |_, _, cx| cx.stop_propagation(),
                                                                                )
                                                                                .on_click(cx.listener(
                                                                                    move |this, _, window, cx| {
                                                                                        cx.stop_propagation();
                                                                                        this.set_local_screen_share_preview_hidden(
                                                                                            true,
                                                                                            Some(window),
                                                                                            cx,
                                                                                        );
                                                                                    },
                                                                                ))
                                                                                .child("🙈 Скрыть превью"),
                                                                        )
                                                                    })
                                                                    .child(
                                                                        div()
                                                                            .id(SharedString::from(format!(
                                                                                "btn-screen-fullscreen-{v_idx}"
                                                                            )))
                                                                            .px(px(7.0))
                                                                            .py(px(2.0))
                                                                            .rounded(px(6.0))
                                                                            .cursor_pointer()
                                                                            .bg(rgba(0xffffff18))
                                                                            .border_1()
                                                                            .border_color(rgba(0xffffff2c))
                                                                            .hover(|s| s.bg(rgba(0xffffff2a)))
                                                                            .text_color(AstraTheme::text_primary())
                                                                            .font_weight(FontWeight::SEMIBOLD)
                                                                            .whitespace_nowrap()
                                                                            .on_mouse_down(
                                                                                MouseButton::Left,
                                                                                |_, _, cx| cx.stop_propagation(),
                                                                            )
                                                                            .on_click(cx.listener(
                                                                                move |this, _, window, cx| {
                                                                                    cx.stop_propagation();
                                                                                    this.enter_screen_share_fullscreen(
                                                                                        fs_id_btn.clone(),
                                                                                        window,
                                                                                        cx,
                                                                                    );
                                                                                },
                                                                            ))
                                                                            .child("⛶ Во весь экран"),
                                                                    )
                                                                }),
                                                        )
                                                })
                                        },
                                    ))
                            },
                        )),
                )
            })
            // Compact participant strip while video/screen share streams are visible
            .when(has_video, |el| {
                el.child(render_voice_compact_participant_strip(
                    &props,
                    local_is_speaking,
                    local_muted,
                    local_deafened,
                    local_camera,
                    local_screen,
                    cx,
                ))
            })
            // Liquid Glass Participant Grid (audio-only rooms with 2+ peers)
            .when(!has_video, |el| {
                el.child(
                    div()
                        .w_full()
                        .flex_shrink_0()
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
                                .flex_shrink_0()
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
                                        .when(!props.me_username.trim().is_empty(), |col| {
                                            col.child(
                                                div()
                                                    .max_w_full()
                                                    .truncate()
                                                    .text_size(px(11.0))
                                                    .text_color(AstraTheme::text_muted())
                                                    .child(format!("@{}", props.me_username.trim())),
                                            )
                                        })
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
                            let resolved =
                                resolve_voice_peer_display_info(p, props.users, props.avatar_cache);
                            let remote_speaking = p.is_speaking && !p.is_muted;
                            let ctx_uid = p.identity.clone();
                            let ctx_name = resolved.ctx_name.clone();
                            let remote_handle = resolved.handle.clone();
                            let identity_base = p.identity.clone();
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
                                .flex_shrink_0()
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
                                    &resolved.seed,
                                    &resolved.raw_avatar,
                                    &p.display_name,
                                    resolved.cached_avatar,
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
                                                .child(format!("Громкость: {}%", resolved.vol_pct)),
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
                )
            }),
    };

    div()
        .id("voice-stage-scroll")
        .flex_1()
        .min_h_0()
        .w_full()
        .overflow_y_scroll()
        .px_4()
        .pt(px(props.stage_metrics.top_clearance_px))
        .pb_3()
        .flex()
        .flex_col()
        .child(stage_inner)
}

struct ResolvedVoicePeerDisplayInfo {
    seed: String,
    raw_avatar: String,
    cached_avatar: Option<Arc<Image>>,
    handle: String,
    ctx_name: String,
    vol_pct: u32,
}

fn resolve_voice_peer_display_info(
    p: &VoiceParticipantView,
    users: &HashMap<String, NexusUser>,
    avatar_cache: &HashMap<String, Arc<Image>>,
) -> ResolvedVoicePeerDisplayInfo {
    let remote_user = resolve_voice_participant_user(&p.identity, &p.display_name, users);
    let seed = remote_user
        .map(|u| u.id.clone())
        .unwrap_or_else(|| p.identity.clone());
    let raw_av = extract_user_avatar_raw(remote_user);
    let cached_avatar = lookup_cached_avatar(remote_user, raw_av, avatar_cache);
    let handle = remote_user
        .map(|u| u.username.trim())
        .filter(|u| !u.is_empty())
        .map(|u| format!("@{u}"))
        .unwrap_or_default();
    let ctx_name = remote_user
        .map(|u| u.effective_display_name().to_string())
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| p.display_name.clone());
    ResolvedVoicePeerDisplayInfo {
        seed,
        raw_avatar: raw_av.to_string(),
        cached_avatar,
        handle,
        ctx_name,
        vol_pct: (p.volume * 100.0).round() as u32,
    }
}

#[allow(clippy::too_many_arguments)]
fn render_voice_compact_participant_strip(
    props: &VoiceStageProps<'_>,
    local_is_speaking: bool,
    local_muted: bool,
    local_deafened: bool,
    local_camera: bool,
    local_screen: bool,
    cx: &mut Context<AstraWorkspaceView>,
) -> gpui::Stateful<gpui::Div> {
    div()
        .id("voice-compact-participant-strip")
        .w_full()
        .flex_shrink_0()
        .flex()
        .flex_wrap()
        .items_center()
        .justify_center()
        .gap_2()
        .child(
            div()
                .id("voice-tile-local")
                .relative()
                .h(px(38.0))
                .px_3()
                .flex_shrink_0()
                .rounded_full()
                .bg(rgba(0x0c0a18b8))
                .border_1()
                .border_color(if local_is_speaking {
                    AstraTheme::online()
                } else {
                    rgba(0xffffff26)
                })
                .when(local_is_speaking, |pill| pill.shadow(voice_speaking_glow()))
                .flex()
                .items_center()
                .gap_2()
                .child(render_nexus_avatar(
                    22.0,
                    props.me_user_id,
                    props.me_avatar_raw,
                    props.me_name,
                    props.me_cached_avatar.clone(),
                    false,
                    true,
                    local_is_speaking,
                ))
                .child(
                    div()
                        .max_w(px(150.0))
                        .truncate()
                        .text_xs()
                        .font_weight(FontWeight::BOLD)
                        .text_color(AstraTheme::text_primary())
                        .child(format!("{} (Вы)", props.me_name)),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(if local_muted {
                            AstraTheme::danger_text()
                        } else if local_is_speaking {
                            AstraTheme::emerald_text()
                        } else {
                            AstraTheme::text_muted()
                        })
                        .child(if local_muted { "🔇" } else { "🎙️" }),
                )
                .when(local_deafened, |row| row.child(div().text_xs().child("🔕")))
                .when(local_camera, |row| row.child(div().text_xs().child("📹")))
                .when(local_screen, |row| row.child(div().text_xs().child("🖥️"))),
        )
        .children(props.participants.iter().enumerate().map(|(p_idx, p)| {
            let resolved = resolve_voice_peer_display_info(p, props.users, props.avatar_cache);
            let remote_speaking = p.is_speaking && !p.is_muted;
            let ctx_uid = p.identity.clone();
            let ctx_name = resolved.ctx_name.clone();
            let remote_handle = resolved.handle.clone();
            div()
                .id(SharedString::from(format!("voice-tile-peer-{p_idx}")))
                .relative()
                .h(px(38.0))
                .px_3()
                .flex_shrink_0()
                .rounded_full()
                .cursor_pointer()
                .bg(rgba(0x0c0a18b8))
                .border_1()
                .border_color(if remote_speaking {
                    AstraTheme::online()
                } else {
                    rgba(0xffffff26)
                })
                .when(remote_speaking, |pill| pill.shadow(voice_speaking_glow()))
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
                .flex()
                .items_center()
                .gap_2()
                .child(render_nexus_avatar(
                    22.0,
                    &resolved.seed,
                    &resolved.raw_avatar,
                    &p.display_name,
                    resolved.cached_avatar,
                    false,
                    true,
                    remote_speaking,
                ))
                .child(
                    div()
                        .max_w(px(140.0))
                        .truncate()
                        .text_xs()
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(AstraTheme::text_primary())
                        .child(p.display_name.clone()),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(if p.is_muted {
                            AstraTheme::danger_text()
                        } else if remote_speaking {
                            AstraTheme::emerald_text()
                        } else {
                            AstraTheme::text_muted()
                        })
                        .child(if p.is_muted { "🔇" } else { "🎙️" }),
                )
                .when(p.has_video, |row| row.child(div().text_xs().child("📹")))
                .when(p.has_screen, |row| row.child(div().text_xs().child("🖥️")))
                .child(
                    div()
                        .px(px(6.0))
                        .py(px(2.0))
                        .rounded_full()
                        .bg(AstraTheme::pill_idle())
                        .text_size(px(10.0))
                        .text_color(AstraTheme::text_secondary())
                        .child(format!("{}%", resolved.vol_pct)),
                )
        }))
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

fn render_voice_status_chip(
    label: &'static str,
    bg: Rgba,
    border: Rgba,
    text_color: Rgba,
) -> gpui::Div {
    div()
        .px_2()
        .py(px(2.0))
        .rounded_full()
        .bg(bg)
        .border_1()
        .border_color(border)
        .text_xs()
        .text_color(text_color)
        .child(label)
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

pub struct ScreenShareFullscreenProps<'a> {
    pub owner_name: &'a str,
    pub frame: &'a Arc<RenderImage>,
    pub is_local_tile: bool,
    pub local_deafened: bool,
    pub sharer_volume_pct: u8,
    pub ping_ms: u32,
    pub viewport_w: f32,
    pub viewport_h: f32,
    pub controls_visible: bool,
    pub dragging_slider: bool,
    pub slider_bounds: Rc<RefCell<Option<Bounds<Pixels>>>>,
}

/// Renders an aspect-preserved fullscreen view of an active screen share track on a dark backdrop
/// with compact auto-hiding top/bottom overlay controls (exit, sharer volume 0–200%, mute/deafen).
pub fn render_screen_share_fullscreen_overlay(
    props: ScreenShareFullscreenProps<'_>,
    cx: &mut Context<AstraWorkspaceView>,
) -> AnyElement {
    let raw_size = props.frame.size(0);
    let raw_w = raw_size.width.0.max(0) as u32;
    let raw_h = raw_size.height.0.max(0) as u32;
    let (img_w, img_h) =
        compute_fullscreen_media_size(props.viewport_w, props.viewport_h, raw_w, raw_h);
    let vol_pct = props
        .sharer_volume_pct
        .min(crate::rtc::audio::MAX_VOLUME_PCT);
    let ratio = i32_to_slider_ratio(i32::from(vol_pct), 0, 200);
    let sharer_muted = vol_pct == 0;
    let slider_fill = if sharer_muted {
        AstraTheme::accent_danger()
    } else if vol_pct > 100 {
        AstraTheme::accent_primary_hover()
    } else {
        AstraTheme::accent_primary()
    };
    let capture_bounds = props.slider_bounds.clone();

    div()
        .id("screen-share-fullscreen-root")
        .relative()
        .size_full()
        .overflow_hidden()
        .bg(rgba(0x05070cff))
        .flex()
        .items_center()
        .justify_center()
        .on_mouse_move(
            cx.listener(|this, ev, _window, cx| this.handle_fullscreen_mouse_move(ev, cx)),
        )
        .on_mouse_up(
            MouseButton::Left,
            cx.listener(|this, _, _, cx| this.finish_fullscreen_volume_slider_drag(cx)),
        )
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(|this, ev: &gpui::MouseDownEvent, window, cx| {
                if ev.click_count >= 2 {
                    cx.stop_propagation();
                    this.exit_screen_share_fullscreen(Some(window), cx);
                } else {
                    this.touch_fullscreen_controls(cx);
                }
            }),
        )
        .child(
            img(ImageSource::Render(props.frame.clone()))
                .w(px(img_w))
                .h(px(img_h))
                .flex_shrink_0()
                .object_fit(ObjectFit::Contain),
        )
        .when(props.controls_visible, |root| {
            root.child(
                // Top compact control bar
                div()
                    .id("screen-fullscreen-top-bar")
                    .absolute()
                    .top(px(16.0))
                    .left(px(20.0))
                    .right(px(20.0))
                    .px(px(14.0))
                    .py(px(10.0))
                    .rounded(px(14.0))
                    .bg(rgba(0x0b0a14cc))
                    .border_1()
                    .border_color(rgba(0xffffff24))
                    .shadow(AstraTheme::island_shadows())
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_3()
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .child(
                        div()
                            .min_w_0()
                            .flex_1()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .px_2()
                                    .py(px(3.0))
                                    .rounded_full()
                                    .bg(rgba(0x8b5cf629))
                                    .border_1()
                                    .border_color(rgba(0x8b5cf666))
                                    .text_xs()
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(AstraTheme::accent_primary_light())
                                    .whitespace_nowrap()
                                    .child("🖥️ Демонстрация экрана"),
                            )
                            .child(
                                div()
                                    .min_w_0()
                                    .truncate()
                                    .text_sm()
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(AstraTheme::text_primary())
                                    .child(props.owner_name.to_string()),
                            )
                            .when(raw_w > 0 && raw_h > 0, |row| {
                                row.child(
                                    div()
                                        .flex_shrink_0()
                                        .px_2()
                                        .py(px(2.0))
                                        .rounded_full()
                                        .bg(rgba(0xffffff14))
                                        .text_xs()
                                        .text_color(AstraTheme::text_secondary())
                                        .whitespace_nowrap()
                                        .child(format!("{raw_w}×{raw_h}")),
                                )
                            })
                            .when(props.ping_ms > 0, |row| {
                                row.child(
                                    div()
                                        .flex_shrink_0()
                                        .px_2()
                                        .py(px(2.0))
                                        .rounded_full()
                                        .bg(rgba(0xffffff14))
                                        .text_xs()
                                        .text_color(AstraTheme::text_muted())
                                        .whitespace_nowrap()
                                        .child(format!("{} мс", props.ping_ms)),
                                )
                            }),
                    )
                    .child(
                        div()
                            .id("btn-exit-screen-fullscreen-top")
                            .flex_shrink_0()
                            .px_3()
                            .py(px(6.0))
                            .rounded(px(10.0))
                            .cursor_pointer()
                            .bg(rgba(0xffffff1a))
                            .border_1()
                            .border_color(rgba(0xffffff2e))
                            .hover(|s| s.bg(rgba(0xffffff2e)))
                            .text_xs()
                            .font_weight(FontWeight::BOLD)
                            .text_color(AstraTheme::text_primary())
                            .whitespace_nowrap()
                            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                            .on_click(cx.listener(|this, _, window, cx| {
                                cx.stop_propagation();
                                this.exit_screen_share_fullscreen(Some(window), cx);
                            }))
                            .child("✕ Выйти из полного экрана (Esc)"),
                    ),
            )
            .child(
                // Bottom compact floating audio & exit capsule
                div()
                    .absolute()
                    .bottom(px(22.0))
                    .left_0()
                    .right_0()
                    .flex()
                    .justify_center()
                    .child(
                        div()
                            .id("screen-fullscreen-bottom-bar")
                            .px(px(14.0))
                            .py(px(9.0))
                            .rounded_full()
                            .bg(rgba(0x0b0a14d4))
                            .border_1()
                            .border_color(rgba(0xffffff24))
                            .shadow(AstraTheme::center_island_shadows())
                            .flex()
                            .items_center()
                            .gap_3()
                            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                            .when(!props.is_local_tile, |bar| {
                                bar.child(
                                    div()
                                        .id("btn-fullscreen-sharer-mute")
                                        .px(px(10.0))
                                        .py(px(5.0))
                                        .rounded_full()
                                        .cursor_pointer()
                                        .bg(if sharer_muted {
                                            AstraTheme::danger_soft_bg()
                                        } else {
                                            rgba(0xffffff16)
                                        })
                                        .border_1()
                                        .border_color(if sharer_muted {
                                            rgba(0xef444466)
                                        } else {
                                            rgba(0xffffff28)
                                        })
                                        .hover(|s| s.bg(rgba(0xffffff26)))
                                        .text_xs()
                                        .font_weight(FontWeight::BOLD)
                                        .text_color(if sharer_muted {
                                            AstraTheme::danger_text()
                                        } else {
                                            AstraTheme::text_primary()
                                        })
                                        .whitespace_nowrap()
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            cx.stop_propagation();
                                            this.toggle_fullscreen_sharer_mute(cx);
                                        }))
                                        .child(if sharer_muted {
                                            "🔇 Звук демки выкл."
                                        } else {
                                            "🔊 Звук демки"
                                        }),
                                )
                                .child(
                                    div()
                                        .id("screen-fullscreen-volume-slider")
                                        .w(px(140.0))
                                        .h(px(22.0))
                                        .px(px(6.0))
                                        .cursor_pointer()
                                        .flex()
                                        .items_center()
                                        .on_mouse_down(
                                            MouseButton::Left,
                                            cx.listener(|this, ev: &gpui::MouseDownEvent, _, cx| {
                                                cx.stop_propagation();
                                                this.begin_fullscreen_volume_slider_drag(
                                                    f32::from(ev.position.x),
                                                    cx,
                                                );
                                            }),
                                        )
                                        .child(
                                            div()
                                                .relative()
                                                .w_full()
                                                .h(px(6.0))
                                                .rounded_full()
                                                .bg(rgba(0xffffff26))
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
                                                            *capture_bounds.borrow_mut() =
                                                                Some(bounds);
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
                                                        .bg(slider_fill)
                                                        .child(
                                                            div()
                                                                .absolute()
                                                                .right(px(-6.5))
                                                                .top(px(-4.0))
                                                                .size(px(14.0))
                                                                .rounded_full()
                                                                .bg(rgb(0xffffff))
                                                                .border_2()
                                                                .border_color(
                                                                    if props.dragging_slider {
                                                                        AstraTheme::accent_primary_light()
                                                                    } else {
                                                                        slider_fill
                                                                    },
                                                                ),
                                                        ),
                                                ),
                                        ),
                                )
                                .child(
                                    div()
                                        .min_w(px(44.0))
                                        .text_xs()
                                        .font_weight(FontWeight::BOLD)
                                        .text_color(AstraTheme::text_light())
                                        .child(format!("{vol_pct}%")),
                                )
                            })
                            .child(
                                div()
                                    .id("btn-fullscreen-local-deafen")
                                    .px(px(10.0))
                                    .py(px(5.0))
                                    .rounded_full()
                                    .cursor_pointer()
                                    .bg(if props.local_deafened {
                                        AstraTheme::danger_soft_bg()
                                    } else {
                                        rgba(0xffffff16)
                                    })
                                    .border_1()
                                    .border_color(if props.local_deafened {
                                        rgba(0xef444466)
                                    } else {
                                        rgba(0xffffff28)
                                    })
                                    .hover(|s| s.bg(rgba(0xffffff26)))
                                    .text_xs()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(if props.local_deafened {
                                        AstraTheme::danger_text()
                                    } else {
                                        AstraTheme::text_secondary()
                                    })
                                    .whitespace_nowrap()
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        cx.stop_propagation();
                                        this.toggle_voice_deafen(cx);
                                    }))
                                    .child(if props.local_deafened {
                                        "🔇 Наушники выкл."
                                    } else {
                                        "🎧 Наушники"
                                    }),
                            )
                            .child(
                                div()
                                    .id("btn-exit-screen-fullscreen-bottom")
                                    .px(px(12.0))
                                    .py(px(5.0))
                                    .rounded_full()
                                    .cursor_pointer()
                                    .bg(rgba(0xef444430))
                                    .border_1()
                                    .border_color(rgba(0xef444478))
                                    .hover(|s| s.bg(rgba(0xef444448)))
                                    .text_xs()
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(AstraTheme::danger_text())
                                    .whitespace_nowrap()
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        cx.stop_propagation();
                                        this.exit_screen_share_fullscreen(Some(window), cx);
                                    }))
                                    .child("⛶ Выйти"),
                            ),
                    ),
            )
        })
        .into_any_element()
}

pub fn source_is_self_window(src: &ScreenCaptureSource, self_pid: u32) -> bool {
    !src.is_monitor && src.process_id > 0 && src.process_id == self_pid
}

pub fn source_supports_audio_capture(src: &ScreenCaptureSource, self_pid: u32) -> bool {
    src.is_monitor || (src.process_id > 0 && src.process_id != self_pid)
}

pub fn pick_default_source_for_tab(
    sources: &[ScreenCaptureSource],
    tab: ScreenPickerTab,
    self_pid: u32,
) -> Option<String> {
    match tab {
        ScreenPickerTab::Applications => sources
            .iter()
            .find(|s| !s.is_monitor && s.process_id != self_pid)
            .or_else(|| sources.iter().find(|s| !s.is_monitor))
            .map(|s| s.id.clone()),
        ScreenPickerTab::Screens => sources
            .iter()
            .find(|s| s.is_monitor && s.is_primary)
            .or_else(|| sources.iter().find(|s| s.is_monitor))
            .map(|s| s.id.clone()),
    }
}

pub struct ScreenSharePickerOverlayProps<'a> {
    pub tab: ScreenPickerTab,
    pub show_quality_menu: bool,
    pub capture_sources: &'a [ScreenCaptureSource],
    pub selected_source_id: Option<&'a str>,
    pub capture_process_audio: bool,
    pub resolution: ScreenShareResolution,
    pub fps: ScreenShareFps,
    pub thumbnails: &'a HashMap<String, Arc<RenderImage>>,
    pub icons: &'a HashMap<String, Arc<RenderImage>>,
    pub viewport_height: f32,
}

/// Full-viewport Liquid Glass screen-share picker popover with 2-tab segmented control
/// (`Приложения` | `Весь экран`), 2-column 16:9 thumbnail grid, and compact quality/audio bottom bar.
pub fn render_screen_share_picker_overlay(
    props: ScreenSharePickerOverlayProps<'_>,
    cx: &mut Context<AstraWorkspaceView>,
) -> AnyElement {
    let self_pid = current_process_pid();
    let app_count = props
        .capture_sources
        .iter()
        .filter(|s| !s.is_monitor)
        .count();
    let screen_count = props
        .capture_sources
        .iter()
        .filter(|s| s.is_monitor)
        .count();

    let tab_sources: Vec<&ScreenCaptureSource> = props
        .capture_sources
        .iter()
        .filter(|s| props.tab.matches_source(s))
        .collect();

    let selected_src = props
        .selected_source_id
        .and_then(|id| props.capture_sources.iter().find(|s| s.id == id))
        .filter(|s| props.tab.matches_source(s))
        .or_else(|| tab_sources.first().copied());

    let selected_is_self = selected_src.is_some_and(|s| source_is_self_window(s, self_pid));
    let selected_is_monitor = selected_src.is_some_and(|s| s.is_monitor);
    let selected_supports_audio =
        selected_src.is_some_and(|s| source_supports_audio_capture(s, self_pid));
    let effective_audio_on = props.capture_process_audio && selected_supports_audio;
    let can_start = selected_src.is_some();

    let share_mbps = screen_share_max_bitrate_bps(props.resolution, props.fps) / 1_000_000;
    let quality_headline = format!(
        "{} · {} FPS",
        props.resolution.short_label(),
        props.fps.as_u32()
    );
    let quality_subline = if selected_is_self {
        format!("до {share_mbps} Мбит/с · Без звука (защита от эха)")
    } else if effective_audio_on {
        if selected_is_monitor {
            format!("до {share_mbps} Мбит/с · Системный звук включён")
        } else {
            format!("до {share_mbps} Мбит/с · Звук приложения включён")
        }
    } else {
        format!("до {share_mbps} Мбит/с · Только видео")
    };

    let grid_max_h = (props.viewport_height - 290.0).clamp(240.0, 420.0);

    let render_tab_btn = |id: &'static str,
                          tab: ScreenPickerTab,
                          title: &'static str,
                          count: usize,
                          cx: &mut Context<AstraWorkspaceView>| {
        let active = props.tab == tab;
        div()
            .id(id)
            .flex_1()
            .h(px(36.0))
            .px_3()
            .rounded(px(11.0))
            .cursor_pointer()
            .flex()
            .items_center()
            .justify_center()
            .gap(px(8.0))
            .when(active, |d| {
                d.bg(linear_gradient(
                    135.0,
                    linear_color_stop(rgba(0x7c3aed6e), 0.0),
                    linear_color_stop(rgba(0x6d28d94d), 1.0),
                ))
                .border_1()
                .border_color(rgba(0xc4b5fd88))
                .shadow(glow_shadow(CALL_ACCENT_VIDEO, 0.34, 14.0))
            })
            .when(!active, |d| d.hover(|s| s.bg(rgba(0xffffff0c))))
            .on_click(cx.listener(move |this, _, _, cx| {
                this.set_screen_share_picker_tab(tab, cx);
            }))
            .child(
                div()
                    .text_size(px(13.0))
                    .font_weight(if active {
                        FontWeight::BOLD
                    } else {
                        FontWeight::SEMIBOLD
                    })
                    .text_color(if active {
                        AstraTheme::text_primary()
                    } else {
                        AstraTheme::text_secondary()
                    })
                    .child(title),
            )
            .child(
                div()
                    .px(px(6.0))
                    .py(px(1.0))
                    .rounded_full()
                    .bg(if active {
                        rgba(0xa78bfa40)
                    } else {
                        rgba(0xffffff12)
                    })
                    .text_size(px(10.5))
                    .font_weight(FontWeight::BOLD)
                    .text_color(if active {
                        rgb(0xede9fe)
                    } else {
                        AstraTheme::text_muted()
                    })
                    .child(count.to_string()),
            )
    };

    let grid_body: AnyElement = if tab_sources.is_empty() {
        div()
            .w_full()
            .h(px(230.0))
            .rounded(px(16.0))
            .bg(rgba(0x09071488))
            .border_1()
            .border_color(AstraTheme::divider())
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap(px(10.0))
            .child(
                div()
                    .size(px(48.0))
                    .rounded(px(14.0))
                    .bg(rgba(0x7c3aed28))
                    .border_1()
                    .border_color(rgba(0xa78bfa44))
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_size(px(22.0))
                    .child(match props.tab {
                        ScreenPickerTab::Applications => "🗔",
                        ScreenPickerTab::Screens => "🖥",
                    }),
            )
            .child(
                div()
                    .text_size(px(13.0))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(AstraTheme::text_secondary())
                    .child(match props.tab {
                        ScreenPickerTab::Applications => "Нет открытых окон приложений",
                        ScreenPickerTab::Screens => "Активные экраны не обнаружены",
                    }),
            )
            .when(
                props.tab == ScreenPickerTab::Applications && screen_count > 0,
                |d| {
                    d.child(
                        div()
                            .id("btn-empty-switch-to-screens")
                            .px_3()
                            .py(px(6.0))
                            .rounded(px(10.0))
                            .cursor_pointer()
                            .bg(rgba(0x7c3aed3d))
                            .hover(|s| s.bg(rgba(0x7c3aed5c)))
                            .border_1()
                            .border_color(rgba(0xa78bfa77))
                            .text_xs()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(rgb(0xede9fe))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.set_screen_share_picker_tab(ScreenPickerTab::Screens, cx);
                            }))
                            .child("Перейти ко вкладке «Весь экран»"),
                    )
                },
            )
            .into_any_element()
    } else {
        let mut rows: Vec<AnyElement> = Vec::with_capacity(tab_sources.len().div_ceil(2));
        for (row_idx, pair) in tab_sources.chunks(2).enumerate() {
            let mut row = div().w_full().flex().gap(px(14.0));
            for (col_idx, src) in pair.iter().copied().enumerate() {
                let card_idx = row_idx * 2 + col_idx;
                let src_id = src.id.clone();
                let is_selected = selected_src.is_some_and(|sel| sel.id == src.id);
                let is_self = source_is_self_window(src, self_pid);
                let thumb_opt = (!src.is_minimized)
                    .then(|| props.thumbnails.get(&src.id).cloned())
                    .flatten();
                let icon_opt = props.icons.get(&src.id).cloned();

                let preview_content: AnyElement = if let Some(thumb) = thumb_opt {
                    img(ImageSource::Render(thumb))
                        .w_full()
                        .h_full()
                        .object_fit(ObjectFit::Contain)
                        .into_any_element()
                } else {
                    // Neat dark Liquid Glass placeholder with large centered app/monitor icon
                    div()
                        .w_full()
                        .h_full()
                        .bg(linear_gradient(
                            160.0,
                            linear_color_stop(rgb(0x130e24), 0.0),
                            linear_color_stop(rgb(0x090713), 1.0),
                        ))
                        .flex()
                        .flex_col()
                        .items_center()
                        .justify_center()
                        .gap(px(8.0))
                        .child(
                            div()
                                .size(px(48.0))
                                .rounded(px(14.0))
                                .bg(rgba(0x7c3aed26))
                                .border_1()
                                .border_color(rgba(0xa78bfa40))
                                .flex()
                                .items_center()
                                .justify_center()
                                .overflow_hidden()
                                .child(if let Some(ref ic) = icon_opt {
                                    img(ImageSource::Render(ic.clone()))
                                        .size(px(30.0))
                                        .rounded(px(7.0))
                                        .object_fit(ObjectFit::Contain)
                                        .into_any_element()
                                } else {
                                    div()
                                        .text_size(px(22.0))
                                        .text_color(rgb(0xd8b4fe))
                                        .child(if src.is_monitor {
                                            "🖥"
                                        } else if is_self {
                                            "⚡"
                                        } else {
                                            "🗔"
                                        })
                                        .into_any_element()
                                }),
                        )
                        .when(src.is_minimized, |d| {
                            d.child(
                                div()
                                    .text_size(px(11.0))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(AstraTheme::text_muted())
                                    .child("Окно свёрнуто"),
                            )
                        })
                        .into_any_element()
                };

                let small_caption_icon: AnyElement = if let Some(ic) = icon_opt {
                    img(ImageSource::Render(ic))
                        .size(px(18.0))
                        .flex_shrink_0()
                        .rounded(px(4.0))
                        .object_fit(ObjectFit::Contain)
                        .into_any_element()
                } else {
                    div()
                        .size(px(18.0))
                        .flex_shrink_0()
                        .rounded(px(5.0))
                        .bg(if is_selected {
                            rgba(0x8b5cf644)
                        } else {
                            rgba(0xffffff12)
                        })
                        .flex()
                        .items_center()
                        .justify_center()
                        .text_size(px(10.5))
                        .text_color(if is_selected {
                            rgb(0xede9fe)
                        } else {
                            AstraTheme::text_secondary()
                        })
                        .child(if src.is_monitor {
                            "🖥"
                        } else if is_self {
                            "⚡"
                        } else {
                            "🗔"
                        })
                        .into_any_element()
                };

                let card = div()
                    .id(SharedString::from(format!("screen-picker-card-{card_idx}")))
                    .flex_1()
                    .min_w_0()
                    .cursor_pointer()
                    .flex()
                    .flex_col()
                    .gap(px(7.0))
                    .on_click(cx.listener(move |this, ev: &gpui::ClickEvent, _, cx| {
                        this.select_screen_share_source(src_id.clone(), ev.click_count() >= 2, cx);
                    }))
                    .child(
                        div()
                            .relative()
                            .w_full()
                            .h(px(166.0)) // Fixed 16:9 card preview box (~296x166)
                            .rounded(px(15.0))
                            .overflow_hidden()
                            .bg(rgb(0x090713))
                            .border_2()
                            .border_color(if is_selected {
                                rgb(0xa855f7)
                            } else {
                                rgba(0xffffff18)
                            })
                            .when(is_selected, |d| {
                                d.shadow(glow_shadow(CALL_ACCENT_VIDEO, 0.42, 16.0))
                            })
                            .when(!is_selected, |d| {
                                d.hover(|s| s.border_color(rgba(0xa78bfa88)).bg(rgb(0x100c1f)))
                            })
                            .child(preview_content)
                            .when(is_self, |d| {
                                d.child(
                                    div()
                                        .absolute()
                                        .top(px(8.0))
                                        .left(px(8.0))
                                        .px(px(8.0))
                                        .py(px(2.0))
                                        .rounded_full()
                                        .bg(rgba(0x120d24e6))
                                        .border_1()
                                        .border_color(rgba(0xa78bfa66))
                                        .text_size(px(10.0))
                                        .font_weight(FontWeight::BOLD)
                                        .text_color(rgb(0xddd6fe))
                                        .child("Astra · без звука"),
                                )
                            })
                            .when(is_selected, |d| {
                                d.child(
                                    div()
                                        .absolute()
                                        .top(px(8.0))
                                        .right(px(8.0))
                                        .size(px(22.0))
                                        .rounded_full()
                                        .bg(AstraTheme::accent_primary())
                                        .border_1()
                                        .border_color(rgba(0xede9feaa))
                                        .shadow(glow_shadow(CALL_ACCENT_OUTGOING, 0.45, 10.0))
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .text_size(px(11.0))
                                        .font_weight(FontWeight::BOLD)
                                        .text_color(AstraTheme::text_primary())
                                        .child("✓"),
                                )
                            }),
                    )
                    .child(
                        div()
                            .w_full()
                            .min_w_0()
                            .px(px(2.0))
                            .flex()
                            .items_center()
                            .gap(px(7.0))
                            .child(small_caption_icon)
                            .child(
                                div()
                                    .min_w_0()
                                    .flex_1()
                                    .truncate()
                                    .text_size(px(12.5))
                                    .font_weight(if is_selected {
                                        FontWeight::BOLD
                                    } else {
                                        FontWeight::MEDIUM
                                    })
                                    .text_color(if is_selected {
                                        AstraTheme::text_primary()
                                    } else {
                                        AstraTheme::text_light()
                                    })
                                    .child(src.title.clone()),
                            ),
                    );
                row = row.child(card);
            }
            if pair.len() == 1 {
                row = row.child(div().flex_1().min_w_0());
            }
            rows.push(row.into_any_element());
        }

        div()
            .id("screen-picker-grid-scroll")
            .w_full()
            .max_h(px(grid_max_h))
            .overflow_y_scroll()
            .pr(px(2.0))
            .flex()
            .flex_col()
            .gap(px(14.0))
            .children(rows)
            .into_any_element()
    };

    let audio_label = if selected_is_self {
        "🔇 Без эха"
    } else if selected_is_monitor {
        "Системный звук"
    } else {
        "Передавать звук"
    };

    div()
        .id("screen-share-picker-backdrop")
        .absolute()
        .inset_0()
        .bg(rgba(0x05040b8c))
        .flex()
        .flex_col()
        .items_center()
        .justify_end()
        .pb(px(84.0))
        .px_4()
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(|this, _, _, cx| {
                this.close_screen_share_picker(cx);
            }),
        )
        .child(
            div()
                .id("voice-screen-picker-glass")
                .relative()
                .w_full()
                .max_w(px(656.0))
                .rounded(px(22.0))
                .overflow_hidden()
                .occlude()
                .border_1()
                .border_color(rgba(0xa78bfa5c))
                .shadow(AstraTheme::island_shadows())
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(|_, _, cx| cx.stop_propagation())
                .on_mouse_move(cx.listener(|this, ev, _, cx| this.handle_glass_cursor_move(ev, cx)))
                .flex()
                .flex_col()
                .child(AstraTheme::glass_backdrop_layer(
                    Corners::all(px(22.0)),
                    AstraTheme::call_card_glass_params(CALL_ACCENT_OUTGOING),
                ))
                // Top Header + Segmented Tabs
                .child(
                    div()
                        .relative()
                        .px(px(18.0))
                        .pt(px(15.0))
                        .pb(px(12.0))
                        .flex()
                        .flex_col()
                        .gap(px(12.0))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .justify_between()
                                .child(
                                    div()
                                        .text_size(px(15.0))
                                        .font_weight(FontWeight::BOLD)
                                        .text_color(AstraTheme::text_primary())
                                        .child("Демонстрация экрана"),
                                )
                                .child(
                                    div()
                                        .id("btn-cancel-screen-picker")
                                        .size(px(28.0))
                                        .rounded_full()
                                        .cursor_pointer()
                                        .bg(AstraTheme::pill_idle())
                                        .hover(|s| s.bg(AstraTheme::pill_hover()))
                                        .border_1()
                                        .border_color(AstraTheme::divider())
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .text_size(px(13.0))
                                        .text_color(AstraTheme::text_secondary())
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.close_screen_share_picker(cx);
                                        }))
                                        .child("✕"),
                                ),
                        )
                        // Full-width 2-tab segmented control: Приложения | Весь экран
                        .child(
                            div()
                                .w_full()
                                .p(px(4.0))
                                .rounded(px(14.0))
                                .bg(rgba(0x080612bd))
                                .border_1()
                                .border_color(rgba(0xffffff14))
                                .flex()
                                .items_center()
                                .gap(px(4.0))
                                .child(render_tab_btn(
                                    "tab-screen-picker-apps",
                                    ScreenPickerTab::Applications,
                                    "Приложения",
                                    app_count,
                                    cx,
                                ))
                                .child(render_tab_btn(
                                    "tab-screen-picker-screens",
                                    ScreenPickerTab::Screens,
                                    "Весь экран",
                                    screen_count,
                                    cx,
                                )),
                        ),
                )
                // 2-Column Scrollable Preview Grid
                .child(div().relative().px(px(18.0)).pb(px(14.0)).child(grid_body))
                // Expandable Compact Quality Strip (toggled by ⚙ gear button)
                .when(props.show_quality_menu, |card| {
                    card.child(
                        div()
                            .relative()
                            .px(px(18.0))
                            .py(px(10.0))
                            .bg(rgba(0x080613cc))
                            .border_t_1()
                            .border_color(rgba(0xffffff12))
                            .flex()
                            .flex_wrap()
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(6.0))
                                    .child(
                                        div()
                                            .text_size(px(11.0))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(AstraTheme::text_secondary())
                                            .child("Разрешение"),
                                    )
                                    .children(
                                        ScreenShareResolution::ALL.into_iter().enumerate().map(
                                            |(idx, res)| {
                                                let active = props.resolution == res;
                                                div()
                                                    .id(SharedString::from(format!(
                                                        "dock-ss-res-{idx}"
                                                    )))
                                                    .px(px(9.0))
                                                    .py(px(4.0))
                                                    .rounded(px(8.0))
                                                    .cursor_pointer()
                                                    .bg(if active {
                                                        rgba(0x7c3aed59)
                                                    } else {
                                                        rgba(0xffffff0d)
                                                    })
                                                    .hover(|s| {
                                                        s.bg(if active {
                                                            rgba(0x7c3aed73)
                                                        } else {
                                                            rgba(0xffffff18)
                                                        })
                                                    })
                                                    .border_1()
                                                    .border_color(if active {
                                                        rgba(0xc4b5fd99)
                                                    } else {
                                                        rgba(0xffffff14)
                                                    })
                                                    .text_size(px(11.0))
                                                    .font_weight(if active {
                                                        FontWeight::BOLD
                                                    } else {
                                                        FontWeight::MEDIUM
                                                    })
                                                    .text_color(AstraTheme::text_primary())
                                                    .on_click(cx.listener(move |this, _, _, cx| {
                                                        this.set_screen_share_resolution(res, cx);
                                                    }))
                                                    .child(res.short_label())
                                            },
                                        ),
                                    ),
                            )
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(6.0))
                                    .child(
                                        div()
                                            .text_size(px(11.0))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(AstraTheme::text_secondary())
                                            .child("Частота"),
                                    )
                                    .children(ScreenShareFps::ALL.into_iter().enumerate().map(
                                        |(idx, fps)| {
                                            let active = props.fps == fps;
                                            div()
                                                .id(SharedString::from(format!(
                                                    "dock-ss-fps-{idx}"
                                                )))
                                                .px(px(8.0))
                                                .py(px(4.0))
                                                .rounded(px(8.0))
                                                .cursor_pointer()
                                                .bg(if active {
                                                    rgba(0x7c3aed59)
                                                } else {
                                                    rgba(0xffffff0d)
                                                })
                                                .hover(|s| {
                                                    s.bg(if active {
                                                        rgba(0x7c3aed73)
                                                    } else {
                                                        rgba(0xffffff18)
                                                    })
                                                })
                                                .border_1()
                                                .border_color(if active {
                                                    rgba(0xc4b5fd99)
                                                } else {
                                                    rgba(0xffffff14)
                                                })
                                                .text_size(px(11.0))
                                                .font_weight(if active {
                                                    FontWeight::BOLD
                                                } else {
                                                    FontWeight::MEDIUM
                                                })
                                                .text_color(AstraTheme::text_primary())
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    this.set_screen_share_fps(fps, cx);
                                                }))
                                                .child(fps.as_u32().to_string())
                                        },
                                    )),
                            ),
                    )
                })
                // Compact Bottom Control Bar
                .child(
                    div()
                        .relative()
                        .px(px(18.0))
                        .py(px(12.0))
                        .bg(rgba(0x070510d9))
                        .border_t_1()
                        .border_color(rgba(0xffffff14))
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(px(12.0))
                        // Left: Quality & Bitrate Status
                        .child(
                            div()
                                .min_w_0()
                                .flex_1()
                                .flex()
                                .flex_col()
                                .gap(px(1.0))
                                .child(
                                    div()
                                        .truncate()
                                        .text_size(px(12.5))
                                        .font_weight(FontWeight::BOLD)
                                        .text_color(AstraTheme::text_primary())
                                        .child(quality_headline),
                                )
                                .child(
                                    div()
                                        .truncate()
                                        .text_size(px(10.5))
                                        .text_color(AstraTheme::text_muted())
                                        .child(quality_subline),
                                ),
                        )
                        // Right: Audio Toggle + Gear Settings + Primary Purple CTA
                        .child(
                            div()
                                .flex_shrink_0()
                                .flex()
                                .items_center()
                                .gap(px(8.0))
                                // Compact Audio Toggle Switch Pill
                                .child(
                                    div()
                                        .id("btn-toggle-wasapi-loopback")
                                        .h(px(34.0))
                                        .px(px(10.0))
                                        .rounded(px(10.0))
                                        .when(!selected_is_self, |d| d.cursor_pointer())
                                        .bg(if effective_audio_on {
                                            rgba(0x7c3aed38)
                                        } else {
                                            rgba(0xffffff0c)
                                        })
                                        .when(!selected_is_self, |d| {
                                            d.hover(|s| {
                                                s.bg(if effective_audio_on {
                                                    rgba(0x7c3aed4f)
                                                } else {
                                                    rgba(0xffffff16)
                                                })
                                            })
                                        })
                                        .border_1()
                                        .border_color(if effective_audio_on {
                                            rgba(0xa78bfa80)
                                        } else {
                                            rgba(0xffffff16)
                                        })
                                        .flex()
                                        .items_center()
                                        .gap(px(7.0))
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            if !selected_is_self {
                                                this.toggle_screen_share_audio(cx);
                                            }
                                        }))
                                        .child(
                                            div()
                                                .text_size(px(11.5))
                                                .font_weight(FontWeight::SEMIBOLD)
                                                .text_color(if selected_is_self {
                                                    AstraTheme::text_muted()
                                                } else if effective_audio_on {
                                                    rgb(0xede9fe)
                                                } else {
                                                    AstraTheme::text_secondary()
                                                })
                                                .child(audio_label),
                                        )
                                        .when(!selected_is_self, |d| {
                                            d.child(
                                                div()
                                                    .w(px(28.0))
                                                    .h(px(16.0))
                                                    .p(px(2.0))
                                                    .rounded_full()
                                                    .bg(if effective_audio_on {
                                                        AstraTheme::accent_primary()
                                                    } else {
                                                        rgba(0xffffff22)
                                                    })
                                                    .flex()
                                                    .items_center()
                                                    .when(effective_audio_on, |t| t.justify_end())
                                                    .child(
                                                        div()
                                                            .size(px(12.0))
                                                            .rounded_full()
                                                            .bg(rgb(0xffffff)),
                                                    ),
                                            )
                                        }),
                                )
                                // Compact Gear Quality Toggle Button
                                .child(
                                    div()
                                        .id("btn-screen-picker-quality-gear")
                                        .size(px(34.0))
                                        .rounded(px(10.0))
                                        .cursor_pointer()
                                        .bg(if props.show_quality_menu {
                                            rgba(0x7c3aed4d)
                                        } else {
                                            rgba(0xffffff0c)
                                        })
                                        .hover(|s| {
                                            s.bg(if props.show_quality_menu {
                                                rgba(0x7c3aed66)
                                            } else {
                                                rgba(0xffffff18)
                                            })
                                        })
                                        .border_1()
                                        .border_color(if props.show_quality_menu {
                                            rgba(0xc4b5fd88)
                                        } else {
                                            rgba(0xffffff16)
                                        })
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .text_size(px(14.0))
                                        .text_color(if props.show_quality_menu {
                                            rgb(0xede9fe)
                                        } else {
                                            AstraTheme::text_secondary()
                                        })
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.toggle_screen_share_quality_menu(cx);
                                        }))
                                        .child("⚙"),
                                )
                                // Prominent Purple "Начать демонстрацию" Button
                                .child(
                                    div()
                                        .id("btn-start-screen-capture")
                                        .h(px(36.0))
                                        .px(px(16.0))
                                        .rounded(px(11.0))
                                        .when(can_start, |d| {
                                            d.cursor_pointer()
                                                .bg(AstraTheme::accent_primary())
                                                .hover(|s| s.bg(AstraTheme::accent_primary_hover()))
                                                .border_1()
                                                .border_color(rgba(0xc4b5fd80))
                                                .shadow(glow_shadow(
                                                    CALL_ACCENT_OUTGOING,
                                                    0.44,
                                                    16.0,
                                                ))
                                        })
                                        .when(!can_start, |d| {
                                            d.bg(rgba(0x7c3aed38))
                                                .border_1()
                                                .border_color(rgba(0xffffff14))
                                                .opacity(0.55)
                                        })
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .text_size(px(12.5))
                                        .font_weight(FontWeight::BOLD)
                                        .text_color(AstraTheme::text_primary())
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            if can_start {
                                                this.start_selected_screen_share(cx);
                                            }
                                        }))
                                        .child("Начать демонстрацию"),
                                ),
                        ),
                ),
        )
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rtc::LOCAL_CAMERA_PREVIEW_IDENTITY;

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

    #[test]
    fn voice_stage_metrics_adjust_top_clearance_for_wrapped_staff_nav_and_viewports() {
        let default_non_staff = estimate_voice_stage_metrics(1160.0, 740.0, false, true);
        assert_eq!(default_non_staff.center_width_px, 640.0);
        assert_eq!(default_non_staff.top_clearance_px, 60.0);
        assert_eq!(default_non_staff.dock_height_px, 72.0);
        assert!(default_non_staff.video_area_height_px >= 400.0);

        let default_staff = estimate_voice_stage_metrics(1160.0, 740.0, true, true);
        assert_eq!(default_staff.top_clearance_px, 92.0);
        assert!(default_staff.video_area_height_px >= 400.0);

        let hd = estimate_voice_stage_metrics(1280.0, 800.0, true, true);
        assert_eq!(hd.top_clearance_px, 60.0);
        assert_eq!(hd.stage_inner_width_px, 728.0);

        let fhd = estimate_voice_stage_metrics(1920.0, 1080.0, true, true);
        assert_eq!(fhd.top_clearance_px, 60.0);
        assert_eq!(fhd.stage_inner_width_px, 1360.0);

        let narrow = estimate_voice_stage_metrics(900.0, 640.0, false, true);
        assert_eq!(narrow.center_width_px, 400.0);
        assert_eq!(narrow.top_clearance_px, 92.0);
        assert_eq!(narrow.dock_height_px, 114.0);
        assert!(narrow.video_area_height_px >= 240.0);
    }

    #[test]
    fn voice_video_grid_layout_fits_1_2_3_4_and_many_streams_without_clipping() {
        let empty = compute_voice_video_grid_layout(&[], 608.0, 426.0);
        assert_eq!(empty.cols, 0);
        assert_eq!(empty.rows, 0);
        assert!(empty.tiles.is_empty());

        let viewports = [
            (1160.0, 740.0, true),
            (1160.0, 740.0, false),
            (1280.0, 800.0, true),
            (1920.0, 1080.0, true),
            (900.0, 640.0, true),
        ];
        let stream_sets: [&[(u32, u32)]; 6] = [
            &[(640, 480)],
            &[(640, 360)],
            &[(720, 1280)],
            &[(1280, 720), (640, 480)],
            &[(720, 1280), (640, 480)],
            &[(1920, 1080), (640, 480)],
        ];

        for (vw, vh, is_staff) in viewports {
            let m = estimate_voice_stage_metrics(vw, vh, is_staff, true);
            for frames in stream_sets {
                let layout = compute_voice_video_grid_layout(
                    frames,
                    m.stage_inner_width_px,
                    m.video_area_height_px,
                );
                assert_eq!(
                    layout.tiles.len(),
                    frames.len(),
                    "must preserve every video stream (including local camera)"
                );
                assert!(
                    layout.total_width_px <= m.stage_inner_width_px + 0.5,
                    "width {} exceeded {} on {vw}x{vh}",
                    layout.total_width_px,
                    m.stage_inner_width_px
                );
                assert!(
                    layout.total_height_px <= m.video_area_height_px + 0.5,
                    "height {} exceeded {} on {vw}x{vh} for {frames:?}",
                    layout.total_height_px,
                    m.video_area_height_px
                );
                for (&(sw, sh), t) in frames.iter().zip(&layout.tiles) {
                    assert!(
                        t.media_w >= 45.0 && t.media_h >= 60.0,
                        "media too small on {vw}x{vh}: {t:?} for ({sw}x{sh})"
                    );
                    if vw >= 1160.0 {
                        assert!(
                            t.media_w >= 80.0 && t.media_h >= 120.0,
                            "desktop media too small on {vw}x{vh}: {t:?} for ({sw}x{sh})"
                        );
                    }
                    assert!(t.tile_w >= t.media_w && t.tile_h >= t.media_h);
                    let ar = (sw as f32 / sh as f32).clamp(0.45, 2.4);
                    assert!(
                        t.media_w / ar <= t.media_h + 0.01,
                        "taffy aspect-ratio leaf expansion guard violated: {} / {} > {}",
                        t.media_w,
                        ar,
                        t.media_h
                    );
                }
            }

            // 3 and 4 streams on standard desktop viewports must fit 2x2 without vertical clipping
            if vw >= 1160.0 {
                for count in [3usize, 4] {
                    let frames = vec![(1280u32, 720u32); count];
                    let layout = compute_voice_video_grid_layout(
                        &frames,
                        m.stage_inner_width_px,
                        m.video_area_height_px,
                    );
                    assert_eq!(layout.cols, 2);
                    assert_eq!(layout.rows, 2);
                    assert_eq!(layout.tiles.len(), count);
                    assert!(layout.total_width_px <= m.stage_inner_width_px + 0.5);
                    assert!(layout.total_height_px <= m.video_area_height_px + 0.5);
                }
            }
        }

        // Default 1160x740 must place 2 streams side-by-side (2 cols x 1 row)
        let m_def = estimate_voice_stage_metrics(1160.0, 740.0, true, true);
        let two_def = compute_voice_video_grid_layout(
            &[(1280, 720), (640, 480)],
            m_def.stage_inner_width_px,
            m_def.video_area_height_px,
        );
        assert_eq!(two_def.cols, 2);
        assert_eq!(two_def.rows, 1);

        // Narrow 900x640 falls back cleanly to 1 column stacked for 2 streams, fitting height
        let m_narrow = estimate_voice_stage_metrics(900.0, 640.0, false, true);
        let two_narrow = compute_voice_video_grid_layout(
            &[(1280, 720), (640, 480)],
            m_narrow.stage_inner_width_px,
            m_narrow.video_area_height_px,
        );
        assert_eq!(two_narrow.cols, 1);
        assert_eq!(two_narrow.rows, 2);
        assert!(two_narrow.total_height_px <= m_narrow.video_area_height_px + 0.5);

        // 6 streams use 3 columns on HD/FHD and 9 streams maintain legible scroll height
        let m_hd = estimate_voice_stage_metrics(1280.0, 800.0, false, true);
        let six = compute_voice_video_grid_layout(
            &[(1280, 720); 6],
            m_hd.stage_inner_width_px,
            m_hd.video_area_height_px,
        );
        assert_eq!(six.cols, 3);
        assert_eq!(six.rows, 2);
        assert_eq!(six.tiles.len(), 6);

        let nine = compute_voice_video_grid_layout(
            &[(1280, 720); 9],
            m_hd.stage_inner_width_px,
            m_hd.video_area_height_px,
        );
        assert_eq!(nine.cols, 3);
        assert_eq!(nine.rows, 3);
        assert_eq!(nine.tiles.len(), 9);
        for t in &nine.tiles {
            assert!(t.tile_h >= VIDEO_MIN_SCROLL_TILE_HEIGHT);
        }

        // Zero-dimension frame safely falls back to 16:9
        let fallback = compute_voice_video_grid_layout(&[(0, 0)], 608.0, 426.0);
        assert_eq!(fallback.tiles.len(), 1);
        assert!(fallback.tiles[0].media_w > fallback.tiles[0].media_h);
    }

    #[test]
    fn screen_share_fullscreen_toggle_and_window_restore_flags() {
        let mut ui = VoiceUiState::default();
        let t0 = Instant::now();

        // Enter from maximized windowed state -> should enter OS fullscreen & remember restore_maximized = true
        let a1 = ui.enter_screen_share_fullscreen("peer-1".into(), false, true, t0);
        assert_eq!(a1, ScreenShareFullscreenAction::EnterOsFullscreen);
        assert_eq!(
            ui.screen_share_fullscreen
                .as_ref()
                .map(|s| s.identity.as_str()),
            Some("peer-1")
        );

        // Switching to another screen share while already fullscreen does not double-toggle OS fullscreen
        let a2 = ui.enter_screen_share_fullscreen("peer-2".into(), true, false, t0);
        assert_eq!(a2, ScreenShareFullscreenAction::None);

        // Toggle off restores maximized window state
        let a3 = ui.toggle_screen_share_fullscreen("peer-2".into(), true, false, t0);
        assert_eq!(
            a3,
            ScreenShareFullscreenAction::ExitOsFullscreen {
                restore_maximized: true
            }
        );
        assert!(ui.screen_share_fullscreen.is_none());

        // Enter when user was already in OS fullscreen -> exiting leaves OS fullscreen alone
        let a4 = ui.enter_screen_share_fullscreen("peer-3".into(), true, false, t0);
        assert_eq!(a4, ScreenShareFullscreenAction::None);
        let a5 = ui.exit_screen_share_fullscreen();
        assert_eq!(a5, ScreenShareFullscreenAction::None);
        assert!(ui.screen_share_fullscreen.is_none());

        // Enter from non-maximized window -> ExitOsFullscreen { restore_maximized: false }
        let a6 = ui.toggle_screen_share_fullscreen("peer-4".into(), false, false, t0);
        assert_eq!(a6, ScreenShareFullscreenAction::EnterOsFullscreen);
        let a7 = ui.toggle_screen_share_fullscreen("peer-4".into(), true, false, t0);
        assert_eq!(
            a7,
            ScreenShareFullscreenAction::ExitOsFullscreen {
                restore_maximized: false
            }
        );
    }

    #[test]
    fn screen_share_fullscreen_auto_exits_on_track_close_and_disconnect() {
        let mut ui = VoiceUiState {
            connection: VoiceConnectionState::Connected {
                room_id: "room-1".into(),
                muted: false,
                deafened: false,
                camera_on: false,
                screen_share_on: false,
                noise_suppression: true,
                ping_ms: 25,
            },
            ..Default::default()
        };
        let frame_screen = crate::rtc::bgra_to_render_image(2, 2, vec![0u8; 16]).unwrap();
        let frame_cam = crate::rtc::bgra_to_render_image(2, 2, vec![0u8; 16]).unwrap();
        ui.video_frames
            .insert(("peer-1".into(), VideoTrackKind::ScreenShare), frame_screen);
        ui.video_frames
            .insert(("peer-1".into(), VideoTrackKind::Camera), frame_cam);

        let t0 = Instant::now();
        assert_eq!(
            ui.enter_screen_share_fullscreen("peer-1".into(), false, false, t0),
            ScreenShareFullscreenAction::EnterOsFullscreen
        );
        assert_eq!(
            ui.sync_screen_share_fullscreen_with_state(),
            ScreenShareFullscreenAction::None
        );

        // Removing unrelated camera frame keeps fullscreen active
        ui.video_frames
            .remove(&("peer-1".into(), VideoTrackKind::Camera));
        assert_eq!(
            ui.sync_screen_share_fullscreen_with_state(),
            ScreenShareFullscreenAction::None
        );

        // Stopping the watched screen share auto-exits fullscreen
        ui.video_frames
            .remove(&("peer-1".into(), VideoTrackKind::ScreenShare));
        assert_eq!(
            ui.sync_screen_share_fullscreen_with_state(),
            ScreenShareFullscreenAction::ExitOsFullscreen {
                restore_maximized: false
            }
        );
        assert!(ui.screen_share_fullscreen.is_none());

        // Connection loss (Disconnected / Failed) auto-exits even if a stale frame was present
        let frame_screen2 = crate::rtc::bgra_to_render_image(2, 2, vec![0u8; 16]).unwrap();
        ui.video_frames.insert(
            ("peer-1".into(), VideoTrackKind::ScreenShare),
            frame_screen2,
        );
        ui.enter_screen_share_fullscreen("peer-1".into(), false, true, t0);
        ui.connection = VoiceConnectionState::Disconnected;
        assert_eq!(
            ui.sync_screen_share_fullscreen_with_state(),
            ScreenShareFullscreenAction::ExitOsFullscreen {
                restore_maximized: true
            }
        );
        assert!(ui.screen_share_fullscreen.is_none());
    }

    #[test]
    fn screen_share_fullscreen_controls_idle_and_aspect_fit() {
        let t0 = Instant::now();
        assert!(fullscreen_controls_visible(t0, false, t0));
        assert!(fullscreen_controls_visible(
            t0,
            false,
            t0 + Duration::from_secs(FULLSCREEN_CONTROLS_IDLE_SECS - 1)
        ));
        assert!(!fullscreen_controls_visible(
            t0,
            false,
            t0 + Duration::from_secs(FULLSCREEN_CONTROLS_IDLE_SECS)
        ));
        // Dragging volume slider keeps overlay visible past idle timeout
        assert!(fullscreen_controls_visible(
            t0,
            true,
            t0 + Duration::from_secs(10)
        ));

        // 16:9 on 1920x1080 fills cleanly without overflow
        let (w16, h16) = compute_fullscreen_media_size(1920.0, 1080.0, 2560, 1440);
        assert!((w16 - 1920.0).abs() <= 1.0 && (h16 - 1080.0).abs() <= 1.0);

        // 4:3 screen on 16:9 monitor gives pillarbox (fits height 1080, width ~1440)
        let (w43, h43) = compute_fullscreen_media_size(1920.0, 1080.0, 1600, 1200);
        assert!((h43 - 1080.0).abs() <= 1.0);
        assert!((w43 - 1440.0).abs() <= 2.0);
        assert!(w43 < 1920.0);

        // Ultrawide 21:9 on 16:9 monitor gives letterbox (fits width 1920, height < 1080)
        let (wu, hu) = compute_fullscreen_media_size(1920.0, 1080.0, 3440, 1440);
        assert!((wu - 1920.0).abs() <= 2.0);
        assert!(hu < 1080.0 && hu > 790.0);
    }

    #[test]
    fn local_screen_share_preview_gating_and_identity_matching() {
        assert!(is_local_video_identity("user_42", "user_42"));
        assert!(is_local_video_identity(
            LOCAL_CAMERA_PREVIEW_IDENTITY,
            "user_42"
        ));
        assert!(is_local_video_identity(LOCAL_CAMERA_PREVIEW_IDENTITY, ""));
        assert!(!is_local_video_identity("", ""));
        assert!(!is_local_video_identity("peer_99", "user_42"));

        // Local ScreenShare frames are dropped when preview is hidden or stopping is in progress,
        // while local Camera and remote ScreenShare remain accepted when voice is active.
        assert!(should_accept_video_frame(
            true,
            true,
            VideoTrackKind::ScreenShare,
            false,
            false
        ));
        assert!(!should_accept_video_frame(
            true,
            true,
            VideoTrackKind::ScreenShare,
            true,
            false
        ));
        assert!(!should_accept_video_frame(
            true,
            true,
            VideoTrackKind::ScreenShare,
            false,
            true
        ));
        assert!(should_accept_video_frame(
            true,
            true,
            VideoTrackKind::Camera,
            true,
            true
        ));
        assert!(should_accept_video_frame(
            true,
            false,
            VideoTrackKind::ScreenShare,
            true,
            true
        ));
        assert!(!should_accept_video_frame(
            false,
            false,
            VideoTrackKind::ScreenShare,
            false,
            false
        ));
    }

    #[test]
    fn screen_picker_tab_filtering_default_selection_and_self_window_audio_guard() {
        let self_pid = 7777u32;
        let sources = vec![
            ScreenCaptureSource {
                id: "monitor:1".into(),
                title: "Экран 1 · Основной".into(),
                is_monitor: true,
                is_primary: true,
                is_minimized: false,
                process_id: 0,
                handle_raw: 101,
            },
            ScreenCaptureSource {
                id: "hwnd:10".into(),
                title: "Discord - Brave".into(),
                is_monitor: false,
                is_primary: false,
                is_minimized: false,
                process_id: 4242,
                handle_raw: 10,
            },
            ScreenCaptureSource {
                id: "hwnd:99".into(),
                title: "Astra Nexus".into(),
                is_monitor: false,
                is_primary: false,
                is_minimized: false,
                process_id: self_pid,
                handle_raw: 99,
            },
        ];

        // 1. Applications tab skips monitors; Screens tab skips windows.
        let apps: Vec<&ScreenCaptureSource> = sources
            .iter()
            .filter(|s| ScreenPickerTab::Applications.matches_source(s))
            .collect();
        assert_eq!(apps.len(), 2);
        assert_eq!(apps[0].id, "hwnd:10");

        let screens: Vec<&ScreenCaptureSource> = sources
            .iter()
            .filter(|s| ScreenPickerTab::Screens.matches_source(s))
            .collect();
        assert_eq!(screens.len(), 1);
        assert_eq!(screens[0].id, "monitor:1");

        // 2. Default selection prefers external app window on Applications tab, primary monitor on Screens tab.
        assert_eq!(
            pick_default_source_for_tab(&sources, ScreenPickerTab::Applications, self_pid)
                .as_deref(),
            Some("hwnd:10")
        );
        assert_eq!(
            pick_default_source_for_tab(&sources, ScreenPickerTab::Screens, self_pid).as_deref(),
            Some("monitor:1")
        );

        // 3. Self-window (`process_id == self_pid`) NEVER allows audio capture (echo protection).
        assert!(!source_supports_audio_capture(&sources[2], self_pid));
        assert!(source_supports_audio_capture(&sources[1], self_pid));
        assert!(source_supports_audio_capture(&sources[0], self_pid));
    }
}
