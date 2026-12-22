pub mod apm;
pub mod audio;
#[cfg(feature = "livekit-rtc")]
pub mod livekit_engine;
pub mod voice_notes;

use std::sync::Arc;

use async_trait::async_trait;
use gpui::RenderImage;
use image::{Frame, RgbaImage};
use parking_lot::RwLock;
use serde::{Deserialize, Serialize};
use smallvec::smallvec;
use tokio::sync::broadcast;

use astra_core::models::LivekitTokenResponse;

pub use crate::rtc::audio::VoiceDspConfig;
use crate::rtc::audio::{AudioDevicesSnapshot, ParticipantAudioMixer, enumerate_audio_devices};

#[cfg_attr(not(feature = "livekit-rtc"), allow(dead_code))]
pub const LOCAL_CAMERA_PREVIEW_IDENTITY: &str = "__local__";

#[cfg_attr(not(feature = "livekit-rtc"), allow(dead_code))]
pub fn is_local_video_identity(identity: &str, me_user_id: &str) -> bool {
    (!me_user_id.is_empty() && identity == me_user_id) || identity == LOCAL_CAMERA_PREVIEW_IDENTITY
}

#[cfg_attr(not(feature = "livekit-rtc"), allow(dead_code))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudioDeviceDirection {
    Input,
    Output,
}

#[cfg_attr(not(feature = "livekit-rtc"), allow(dead_code))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum VideoTrackKind {
    Camera,
    ScreenShare,
}

#[allow(dead_code)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VoiceConnectionState {
    Disconnected,
    Connecting {
        room_id: String,
    },
    Reconnecting {
        room_id: String,
        muted: bool,
        deafened: bool,
        camera_on: bool,
        screen_share_on: bool,
        noise_suppression: bool,
    },
    Connected {
        room_id: String,
        muted: bool,
        deafened: bool,
        camera_on: bool,
        screen_share_on: bool,
        noise_suppression: bool,
        ping_ms: u32,
    },
    Failed(String),
}

#[derive(Debug, Clone, PartialEq)]
pub struct VoiceParticipantView {
    pub identity: String,
    pub display_name: String,
    pub is_speaking: bool,
    pub is_muted: bool,
    pub has_video: bool,
    pub has_screen: bool,
    pub volume: f32,
}

#[allow(dead_code)]
#[derive(Clone)]
pub enum VoiceEngineEvent {
    StateChanged(VoiceConnectionState),
    UnexpectedDisconnect {
        room_id: String,
        reason: String,
    },
    ParticipantsChanged(Vec<VoiceParticipantView>),
    ActiveSpeakersChanged(Vec<String>),
    LocalSpeakingChanged(bool),
    PingUpdated(u32),
    VideoFrameReady {
        identity: String,
        kind: VideoTrackKind,
        frame: Arc<RenderImage>,
    },
    VideoTrackClosed {
        identity: String,
        kind: VideoTrackKind,
    },
    ScreenShareEnded {
        reason: String,
    },
    MicrophoneStatusChanged {
        unavailable_reason: Option<String>,
    },
    AudioDeviceFallback {
        direction: AudioDeviceDirection,
        previous_device: Option<String>,
        new_device: Option<String>,
        reason: String,
    },
    CameraStreamInfoChanged(Option<ActiveCameraStreamInfo>),
    Warning(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ScreenShareResolution {
    #[default]
    #[serde(alias = "1080p", alias = "fullHd", alias = "1920x1080")]
    FullHd1080,
    #[serde(alias = "1440p", alias = "2k", alias = "2K", alias = "2560x1440")]
    Qhd1440,
    #[serde(alias = "2160p", alias = "4k", alias = "4K", alias = "3840x2160")]
    Uhd2160,
}

impl ScreenShareResolution {
    pub const ALL: [Self; 3] = [Self::FullHd1080, Self::Qhd1440, Self::Uhd2160];

    pub const fn dimensions(self) -> (u32, u32) {
        match self {
            Self::FullHd1080 => (1920, 1080),
            Self::Qhd1440 => (2560, 1440),
            Self::Uhd2160 => (3840, 2160),
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::FullHd1080 => "Full HD (1920×1080)",
            Self::Qhd1440 => "2K (2560×1440)",
            Self::Uhd2160 => "4K (3840×2160)",
        }
    }

    pub const fn short_label(self) -> &'static str {
        match self {
            Self::FullHd1080 => "Full HD",
            Self::Qhd1440 => "2K",
            Self::Uhd2160 => "4K",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ScreenShareFps {
    #[serde(alias = "30")]
    Fps30,
    #[default]
    #[serde(alias = "60")]
    Fps60,
    #[serde(alias = "120")]
    Fps120,
    #[serde(alias = "180")]
    Fps180,
}

impl ScreenShareFps {
    pub const ALL: [Self; 4] = [Self::Fps30, Self::Fps60, Self::Fps120, Self::Fps180];

    pub const fn as_u32(self) -> u32 {
        match self {
            Self::Fps30 => 30,
            Self::Fps60 => 60,
            Self::Fps120 => 120,
            Self::Fps180 => 180,
        }
    }

    pub const fn as_f64(self) -> f64 {
        match self {
            Self::Fps30 => 30.0,
            Self::Fps60 => 60.0,
            Self::Fps120 => 120.0,
            Self::Fps180 => 180.0,
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Fps30 => "30 FPS",
            Self::Fps60 => "60 FPS",
            Self::Fps120 => "120 FPS",
            Self::Fps180 => "180 FPS",
        }
    }
}

pub const fn screen_share_max_bitrate_bps(
    resolution: ScreenShareResolution,
    fps: ScreenShareFps,
) -> u64 {
    match (resolution, fps) {
        (ScreenShareResolution::FullHd1080, ScreenShareFps::Fps30) => 5_000_000,
        (ScreenShareResolution::FullHd1080, ScreenShareFps::Fps60) => 8_000_000,
        (ScreenShareResolution::FullHd1080, ScreenShareFps::Fps120) => 12_000_000,
        (ScreenShareResolution::FullHd1080, ScreenShareFps::Fps180) => 16_000_000,
        (ScreenShareResolution::Qhd1440, ScreenShareFps::Fps30) => 8_000_000,
        (ScreenShareResolution::Qhd1440, ScreenShareFps::Fps60) => 14_000_000,
        (ScreenShareResolution::Qhd1440, ScreenShareFps::Fps120) => 20_000_000,
        (ScreenShareResolution::Qhd1440, ScreenShareFps::Fps180) => 26_000_000,
        (ScreenShareResolution::Uhd2160, ScreenShareFps::Fps30) => 14_000_000,
        (ScreenShareResolution::Uhd2160, ScreenShareFps::Fps60) => 24_000_000,
        (ScreenShareResolution::Uhd2160, ScreenShareFps::Fps120) => 35_000_000,
        (ScreenShareResolution::Uhd2160, ScreenShareFps::Fps180) => 45_000_000,
    }
}

/// Computes capture loop pacing interval from target FPS.
/// Uses 85% of the nominal frame period so DWM vsync jitter at 60/120/180 Hz does not drop alternating frames.
pub fn screen_share_frame_pacing_interval(fps: u32) -> std::time::Duration {
    let clamped = u64::from(fps.clamp(1, 240));
    let nominal_ns = 1_000_000_000u64 / clamped;
    let paced_ns = ((nominal_ns as u128 * 85) / 100) as u64;
    std::time::Duration::from_nanos(paced_ns.max(1_000_000))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum CameraFps {
    #[default]
    #[serde(alias = "30")]
    Fps30,
    #[serde(alias = "60")]
    Fps60,
    #[serde(alias = "120")]
    Fps120,
}

impl CameraFps {
    pub const ALL: [Self; 3] = [Self::Fps30, Self::Fps60, Self::Fps120];

    pub const fn as_u32(self) -> u32 {
        match self {
            Self::Fps30 => 30,
            Self::Fps60 => 60,
            Self::Fps120 => 120,
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Fps30 => "30 FPS",
            Self::Fps60 => "60 FPS",
            Self::Fps120 => "120 FPS",
        }
    }
}

pub const fn camera_max_bitrate_bps_for_fps(effective_fps: u32) -> u64 {
    if effective_fps <= 35 {
        2_000_000
    } else if effective_fps <= 75 {
        4_000_000
    } else {
        7_500_000
    }
}

pub const fn camera_max_bitrate_bps(fps: CameraFps) -> u64 {
    camera_max_bitrate_bps_for_fps(fps.as_u32())
}

/// Computes camera pump pacing interval from target FPS.
/// Uses 85% of the nominal frame period so capture jitter never drops alternating frames.
pub fn camera_frame_pacing_interval(fps: u32) -> std::time::Duration {
    screen_share_frame_pacing_interval(fps)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ActiveCameraStreamInfo {
    pub width: u32,
    pub height: u32,
    pub requested_fps: u32,
    pub actual_fps: u32,
}

/// Computes aspect-preserving even dimensions bounded by `(max_w, max_h)` (orientation-aware for portrait screens)
/// without upscaling or downscaling frames that already fit inside the selected resolution profile.
#[cfg_attr(not(feature = "livekit-rtc"), allow(dead_code))]
pub fn compute_screen_share_frame_dimensions(
    src_w: u32,
    src_h: u32,
    max_w: u32,
    max_h: u32,
) -> Option<(u32, u32)> {
    if src_w < 2 || src_h < 2 || max_w < 2 || max_h < 2 {
        return None;
    }
    let (box_w, box_h) = if src_h > src_w {
        (max_w.min(max_h) & !1, max_w.max(max_h) & !1)
    } else {
        (max_w.max(max_h) & !1, max_w.min(max_h) & !1)
    };
    if box_w < 2 || box_h < 2 {
        return None;
    }
    if src_w <= box_w && src_h <= box_h {
        return Some(((src_w & !1).max(2), (src_h & !1).max(2)));
    }
    let scale = (f64::from(box_w) / f64::from(src_w))
        .min(f64::from(box_h) / f64::from(src_h))
        .min(1.0);
    let dst_w = (((f64::from(src_w) * scale).round() as u32) & !1).clamp(2, box_w);
    let dst_h = (((f64::from(src_h) * scale).round() as u32) & !1).clamp(2, box_h);
    Some((dst_w, dst_h))
}

#[cfg_attr(not(feature = "livekit-rtc"), allow(dead_code))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScreenShareTarget {
    pub is_monitor: bool,
    pub handle_raw: isize,
    pub process_id: u32,
    pub capture_process_audio: bool,
    pub resolution: ScreenShareResolution,
    pub fps: ScreenShareFps,
}

#[cfg_attr(not(feature = "livekit-rtc"), allow(dead_code))]
#[derive(Debug, Clone)]
pub struct VoiceJoinConfig {
    pub room_id: String,
    pub ws_url: String,
    pub urls: Vec<String>,
    pub jwt_token: String,
    pub ice_servers_json: Vec<serde_json::Value>,
    pub force_relay_ice: bool,
    pub opus_bitrate_bps: u32,
    pub start_muted: bool,
}

impl VoiceJoinConfig {
    pub fn from_token_response(room_id: String, resp: &LivekitTokenResponse) -> Option<Self> {
        let jwt_token = resp.token.trim().to_string();
        if jwt_token.is_empty() {
            return None;
        }
        let mut urls = Vec::new();
        for raw in resp.all_ws_urls() {
            let clean = raw.trim().trim_end_matches('/').to_string();
            if !clean.is_empty() && !urls.iter().any(|existing: &String| existing == &clean) {
                urls.push(clean);
            }
        }
        let ws_url = urls.first()?.clone();
        Some(Self {
            room_id,
            ws_url,
            urls,
            jwt_token,
            ice_servers_json: resp.ice_servers.clone(),
            force_relay_ice: false,
            opus_bitrate_bps: 96_000,
            start_muted: false,
        })
    }

    /// Reorders `urls` and `ws_url` so the active working direct backend origin is tried first
    /// for LiveKit WebSocket signaling (avoiding wasted timeouts on blocked ports), while keeping
    /// Cloudflare-proxied origins at the end as a last-resort fallback.
    pub fn prioritize_ws_urls_for_origin(&mut self, active_origin: &str) {
        let mut normalized = Vec::new();
        for raw in std::iter::once(self.ws_url.as_str()).chain(self.urls.iter().map(String::as_str))
        {
            let clean = raw.trim().trim_end_matches('/').to_string();
            if !clean.is_empty()
                && !normalized
                    .iter()
                    .any(|e: &String| e.eq_ignore_ascii_case(&clean))
            {
                normalized.push(clean);
            }
        }
        if let Ok(parsed) = url::Url::parse(active_origin.trim())
            && parsed.scheme().eq_ignore_ascii_case("https")
            && let Some(host) = parsed.host_str()
        {
            let host_lower = host.trim().to_ascii_lowercase();
            let candidate = match parsed.port() {
                Some(port) => format!("wss://{host_lower}:{port}/livekit"),
                None => format!("wss://{host_lower}/livekit"),
            };
            let is_direct_static = host_lower == "arlekin.com.ru"
                || host_lower == "pampuganaramon.twilightparadox.com";
            if is_direct_static {
                normalized.retain(|u| !u.eq_ignore_ascii_case(&candidate));
                normalized.insert(0, candidate);
            } else if !normalized
                .iter()
                .any(|u| u.eq_ignore_ascii_case(&candidate))
            {
                normalized.push(candidate);
            }
        }
        if let Some(first) = normalized.first() {
            self.ws_url = first.clone();
        }
        self.urls = normalized;
    }
}

/// Converts raw BGRA pixels (e.g. from LiveKit `to_argb(VideoFormatType::BGRA)` or Windows WGC)
/// directly into a GPU-uploadable `gpui::RenderImage` with zero PNG/JPEG re-encoding!
#[cfg_attr(not(feature = "livekit-rtc"), allow(dead_code))]
pub fn bgra_to_render_image(width: u32, height: u32, bgra: Vec<u8>) -> Option<Arc<RenderImage>> {
    let rgba_container = RgbaImage::from_raw(width, height, bgra)?;
    let frame = Frame::new(rgba_container);
    Some(Arc::new(RenderImage::new(smallvec![frame])))
}

/// Unified desktop voice/video/screen engine abstraction.
/// Backed by `LiveKitVoiceEngine` (`livekit 0.13` + `cpal` + `nnnoiseless`) by default,
/// or `StubVoiceEngine` when built with `--no-default-features`.
#[allow(dead_code)]
#[async_trait]
pub trait VoiceEngine: Send + Sync {
    fn backend_label(&self) -> &'static str;
    fn state(&self) -> VoiceConnectionState;
    fn participants(&self) -> Vec<VoiceParticipantView>;
    fn subscribe_events(&self) -> broadcast::Receiver<VoiceEngineEvent>;

    fn list_audio_devices(&self) -> AudioDevicesSnapshot;
    async fn select_input_device(&self, device_id: Option<String>) -> Result<(), String>;
    async fn select_output_device(&self, device_id: Option<String>) -> Result<(), String>;
    async fn select_camera_device(&self, device_id: Option<String>) -> Result<(), String>;

    fn set_participant_volume(&self, identity: &str, gain: f32);
    fn participant_volume(&self, identity: &str) -> f32;
    fn seed_participant_volumes(&self, volumes_pct: &std::collections::BTreeMap<String, u8>);

    fn is_noise_suppression_enabled(&self) -> bool;
    fn set_noise_suppression_enabled(&self, enabled: bool);
    fn dsp_config(&self) -> VoiceDspConfig;
    fn set_dsp_config(&self, config: VoiceDspConfig);

    fn camera_fps(&self) -> CameraFps {
        CameraFps::default()
    }
    async fn set_camera_fps(&self, _fps: CameraFps) -> Result<(), String> {
        Ok(())
    }

    /// Passively warms the audio device list and RTC runtime without opening capture hardware.
    fn prewarm_passive(&self) {}
    /// Returns a recently cached snapshot of system microphones and speakers, if available.
    fn cached_audio_devices(&self) -> Option<AudioDevicesSnapshot> {
        None
    }
    /// Starts opening local audio input/output streams concurrently with token fetch and room connect.
    fn begin_join_audio_warmup(&self, _room_id: &str, _click_started_at: std::time::Instant) {}
    /// Stops and discards any in-flight local audio warmup streams when a join is cancelled or fails.
    fn cancel_join_audio_warmup(&self) {}

    /// Enables or pauses emitting local screen-share preview frames to the UI
    /// directly from the active local capture pump (without affecting LiveKit publication).
    fn set_local_screen_preview_enabled(&self, _enabled: bool) {}

    async fn prepare_room_switch(&self, _next_room_id: &str) -> Result<(), String> {
        self.leave_room().await
    }
    /// Stores freshly HTTP-refreshed LiveKit join credentials (JWT, ICE/TURN servers, URLs)
    /// for the active room so reconnects use the latest token without interrupting a healthy call.
    async fn update_refresh_config(&self, _config: VoiceJoinConfig) -> Result<(), String> {
        Ok(())
    }
    async fn join_room(&self, config: VoiceJoinConfig) -> Result<(), String>;
    async fn leave_room(&self) -> Result<(), String>;
    async fn set_microphone_muted(&self, muted: bool) -> Result<(), String>;
    async fn set_deafened(&self, deafened: bool) -> Result<(), String>;
    async fn set_camera_enabled(&self, enabled: bool) -> Result<(), String>;
    async fn set_screen_share_enabled(
        &self,
        enabled: bool,
        target: Option<ScreenShareTarget>,
    ) -> Result<(), String>;
}

/// Lightweight fallback engine for `--no-default-features` builds & unit tests.
#[allow(dead_code)]
pub struct StubVoiceEngine {
    state: RwLock<VoiceConnectionState>,
    mixer: ParticipantAudioMixer,
    dsp_config: RwLock<VoiceDspConfig>,
    selected_camera: RwLock<Option<String>>,
    camera_fps: RwLock<CameraFps>,
    events_tx: broadcast::Sender<VoiceEngineEvent>,
}

#[allow(dead_code)]
impl StubVoiceEngine {
    pub fn new() -> Self {
        let (events_tx, _) = broadcast::channel(64);
        Self {
            state: RwLock::new(VoiceConnectionState::Disconnected),
            mixer: ParticipantAudioMixer::new(),
            dsp_config: RwLock::new(VoiceDspConfig::default()),
            selected_camera: RwLock::new(None),
            camera_fps: RwLock::new(CameraFps::default()),
            events_tx,
        }
    }
}

impl Default for StubVoiceEngine {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl VoiceEngine for StubVoiceEngine {
    fn backend_label(&self) -> &'static str {
        "Voice Stub (--no-default-features)"
    }

    fn state(&self) -> VoiceConnectionState {
        self.state.read().clone()
    }

    fn participants(&self) -> Vec<VoiceParticipantView> {
        Vec::new()
    }

    fn subscribe_events(&self) -> broadcast::Receiver<VoiceEngineEvent> {
        self.events_tx.subscribe()
    }

    fn list_audio_devices(&self) -> AudioDevicesSnapshot {
        enumerate_audio_devices(None, None)
    }

    async fn select_input_device(&self, _device_id: Option<String>) -> Result<(), String> {
        Ok(())
    }

    async fn select_output_device(&self, _device_id: Option<String>) -> Result<(), String> {
        Ok(())
    }

    async fn select_camera_device(&self, device_id: Option<String>) -> Result<(), String> {
        let normalized = device_id
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let is_disabled = normalized
            .as_deref()
            .is_some_and(|s| s.eq_ignore_ascii_case("none"));
        *self.selected_camera.write() = normalized;
        if is_disabled {
            let mut changed = false;
            {
                let mut st = self.state.write();
                if let VoiceConnectionState::Connected { camera_on, .. }
                | VoiceConnectionState::Reconnecting { camera_on, .. } = &mut *st
                    && *camera_on
                {
                    *camera_on = false;
                    changed = true;
                }
            }
            if changed {
                let _ = self
                    .events_tx
                    .send(VoiceEngineEvent::StateChanged(self.state()));
            }
        }
        Ok(())
    }

    fn set_participant_volume(&self, identity: &str, gain: f32) {
        self.mixer.set_participant_volume(identity, gain);
    }

    fn participant_volume(&self, identity: &str) -> f32 {
        self.mixer.participant_volume(identity)
    }

    fn seed_participant_volumes(&self, volumes_pct: &std::collections::BTreeMap<String, u8>) {
        self.mixer.seed_participant_volumes(volumes_pct);
    }

    fn is_noise_suppression_enabled(&self) -> bool {
        self.dsp_config.read().noise_suppression
    }

    fn set_noise_suppression_enabled(&self, enabled: bool) {
        let mut cfg = self.dsp_config();
        cfg.noise_suppression = enabled;
        if enabled && cfg.ns_strength_pct == 0 {
            cfg.ns_strength_pct = 85;
        }
        self.set_dsp_config(cfg);
    }

    fn dsp_config(&self) -> VoiceDspConfig {
        *self.dsp_config.read()
    }

    fn set_dsp_config(&self, config: VoiceDspConfig) {
        let cfg = config.sanitized();
        *self.dsp_config.write() = cfg;
        let mut changed = false;
        {
            let mut st = self.state.write();
            if let VoiceConnectionState::Connected {
                noise_suppression, ..
            } = &mut *st
                && *noise_suppression != cfg.noise_suppression
            {
                *noise_suppression = cfg.noise_suppression;
                changed = true;
            }
        }
        if changed {
            let _ = self
                .events_tx
                .send(VoiceEngineEvent::StateChanged(self.state()));
        }
    }

    fn camera_fps(&self) -> CameraFps {
        *self.camera_fps.read()
    }

    async fn set_camera_fps(&self, fps: CameraFps) -> Result<(), String> {
        *self.camera_fps.write() = fps;
        Ok(())
    }

    async fn prepare_room_switch(&self, next_room_id: &str) -> Result<(), String> {
        self.mixer.set_deafened(false);
        let next = VoiceConnectionState::Connecting {
            room_id: next_room_id.to_string(),
        };
        *self.state.write() = next.clone();
        let _ = self.events_tx.send(VoiceEngineEvent::StateChanged(next));
        Ok(())
    }

    async fn join_room(&self, config: VoiceJoinConfig) -> Result<(), String> {
        self.mixer.set_deafened(false);
        let next = VoiceConnectionState::Connected {
            room_id: config.room_id,
            muted: config.start_muted,
            deafened: false,
            camera_on: false,
            screen_share_on: false,
            noise_suppression: self.dsp_config.read().noise_suppression,
            ping_ms: 24,
        };
        *self.state.write() = next.clone();
        let _ = self.events_tx.send(VoiceEngineEvent::StateChanged(next));
        Ok(())
    }

    async fn leave_room(&self) -> Result<(), String> {
        self.mixer.set_deafened(false);
        *self.state.write() = VoiceConnectionState::Disconnected;
        let _ = self.events_tx.send(VoiceEngineEvent::StateChanged(
            VoiceConnectionState::Disconnected,
        ));
        Ok(())
    }

    async fn set_microphone_muted(&self, muted: bool) -> Result<(), String> {
        if let VoiceConnectionState::Connected {
            muted: ref mut m, ..
        }
        | VoiceConnectionState::Reconnecting {
            muted: ref mut m, ..
        } = *self.state.write()
        {
            *m = muted;
        }
        let _ = self
            .events_tx
            .send(VoiceEngineEvent::StateChanged(self.state()));
        Ok(())
    }

    async fn set_deafened(&self, deafened: bool) -> Result<(), String> {
        self.mixer.set_deafened(deafened);
        if let VoiceConnectionState::Connected {
            deafened: ref mut d,
            muted: ref mut m,
            ..
        }
        | VoiceConnectionState::Reconnecting {
            deafened: ref mut d,
            muted: ref mut m,
            ..
        } = *self.state.write()
        {
            *d = deafened;
            if deafened {
                *m = true;
            }
        }
        let _ = self
            .events_tx
            .send(VoiceEngineEvent::StateChanged(self.state()));
        Ok(())
    }

    async fn set_camera_enabled(&self, enabled: bool) -> Result<(), String> {
        if enabled
            && self
                .selected_camera
                .read()
                .as_deref()
                .is_some_and(|s| s.eq_ignore_ascii_case("none"))
        {
            return Err("Видеокамера отключена в настройках".into());
        }
        if let VoiceConnectionState::Connected { camera_on, .. }
        | VoiceConnectionState::Reconnecting { camera_on, .. } = &mut *self.state.write()
        {
            *camera_on = enabled;
        } else if enabled {
            return Err(
                "Подключитесь к голосовому каналу или звонку, чтобы включить камеру".into(),
            );
        }
        let _ = self
            .events_tx
            .send(VoiceEngineEvent::StateChanged(self.state()));
        Ok(())
    }

    async fn set_screen_share_enabled(
        &self,
        enabled: bool,
        _target: Option<ScreenShareTarget>,
    ) -> Result<(), String> {
        if let VoiceConnectionState::Connected {
            screen_share_on, ..
        } = &mut *self.state.write()
        {
            *screen_share_on = enabled;
        }
        Ok(())
    }
}

pub fn create_voice_engine() -> Arc<dyn VoiceEngine> {
    #[cfg(feature = "livekit-rtc")]
    {
        Arc::new(livekit_engine::LiveKitVoiceEngine::new())
    }
    #[cfg(not(feature = "livekit-rtc"))]
    {
        Arc::new(StubVoiceEngine::new())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn stub_voice_engine_lifecycle_token_urls_and_render_image() {
        let token_resp = LivekitTokenResponse {
            enabled: Some(true),
            token: "jwt_test".into(),
            url: Some("wss://arlekin.com.ru:8443/livekit".into()),
            urls: vec!["wss://pampuganaramon.twilightparadox.com:8443/livekit".into()],
            ttl_seconds: Some(1800),
            ..Default::default()
        };
        let cfg = VoiceJoinConfig::from_token_response("voice-lobby".into(), &token_resp)
            .expect("voice config");
        assert_eq!(cfg.urls.len(), 2);

        let engine = StubVoiceEngine::new();
        assert_eq!(engine.state(), VoiceConnectionState::Disconnected);
        engine.join_room(cfg).await.unwrap();
        engine.set_microphone_muted(true).await.unwrap();
        engine.set_deafened(true).await.unwrap();
        engine.set_camera_enabled(true).await.unwrap();
        engine
            .select_camera_device(Some("none".into()))
            .await
            .unwrap();
        assert!(matches!(
            engine.state(),
            VoiceConnectionState::Connected {
                camera_on: false,
                ..
            }
        ));
        assert!(engine.set_camera_enabled(true).await.is_err());
        engine.select_camera_device(None).await.unwrap();
        engine.set_camera_enabled(false).await.unwrap();
        engine.set_screen_share_enabled(true, None).await.unwrap();
        engine.set_participant_volume("peer_1", 1.5);
        assert!((engine.participant_volume("peer_1") - 1.5).abs() < 0.001);

        let custom_dsp = VoiceDspConfig {
            noise_suppression: false,
            ns_strength_pct: 40,
            voice_gate_pct: 35,
            echo_cancellation: false,
            auto_gain_control: true,
            eq_low_db: 4,
            eq_mid_db: -2,
            eq_high_db: 6,
            input_gain_pct: 135,
        };
        engine.set_dsp_config(custom_dsp);
        assert_eq!(engine.dsp_config(), custom_dsp);
        assert!(!engine.is_noise_suppression_enabled());

        assert!(matches!(
            engine.state(),
            VoiceConnectionState::Connected {
                muted: true,
                deafened: true,
                screen_share_on: true,
                noise_suppression: false,
                ..
            }
        ));
        engine.leave_room().await.unwrap();
        assert_eq!(engine.state(), VoiceConnectionState::Disconnected);

        // Starting with start_muted (e.g. Push-to-Talk) must enter Connected { muted: true }
        // and clean reset after leave/rejoin without leaking prior deafened state.
        let mut ptt_cfg = VoiceJoinConfig::from_token_response("voice-ptt".into(), &token_resp)
            .expect("ptt voice config");
        ptt_cfg.start_muted = true;
        engine.join_room(ptt_cfg).await.unwrap();
        assert!(matches!(
            engine.state(),
            VoiceConnectionState::Connected {
                muted: true,
                deafened: false,
                ..
            }
        ));
        engine.leave_room().await.unwrap();
        assert_eq!(engine.state(), VoiceConnectionState::Disconnected);

        // Zero-encode BGRA -> GPUI RenderImage check
        let bgra = vec![255u8; 4 * 4 * 4];
        let img = bgra_to_render_image(4, 4, bgra).expect("render image");
        assert_eq!(img.id, img.id);
    }

    #[test]
    fn voice_join_config_rejects_empty_token_and_normalizes_trailing_slashes() {
        let empty_tok = LivekitTokenResponse {
            enabled: Some(true),
            token: "   ".into(),
            url: Some("wss://arlekin.com.ru:8443/livekit".into()),
            ..Default::default()
        };
        assert!(VoiceJoinConfig::from_token_response("voice-1".into(), &empty_tok).is_none());

        let resp = LivekitTokenResponse {
            enabled: Some(true),
            token: " jwt_abc ".into(),
            url: Some("wss://arlekin.com.ru:8443/livekit/".into()),
            urls: vec![
                "wss://arlekin.com.ru:8443/livekit".into(),
                "  wss://www.arlekin.com.ru/livekit/// ".into(),
            ],
            ..Default::default()
        };
        let cfg = VoiceJoinConfig::from_token_response("voice-1".into(), &resp).expect("valid cfg");
        assert_eq!(cfg.jwt_token, "jwt_abc");
        assert_eq!(
            cfg.urls,
            vec![
                "wss://arlekin.com.ru:8443/livekit".to_string(),
                "wss://www.arlekin.com.ru/livekit".to_string(),
            ]
        );
    }

    #[test]
    fn screen_share_profiles_bitrates_pacing_and_dimensions_do_not_clamp_high_fps() {
        assert_eq!(ScreenShareResolution::FullHd1080.dimensions(), (1920, 1080));
        assert_eq!(ScreenShareResolution::Qhd1440.dimensions(), (2560, 1440));
        assert_eq!(ScreenShareResolution::Uhd2160.dimensions(), (3840, 2160));

        // Bitrates scale monotonically across both FPS and resolution, starting >= 5 Mbps for 1080p30.
        assert!(
            screen_share_max_bitrate_bps(ScreenShareResolution::FullHd1080, ScreenShareFps::Fps30,)
                >= 5_000_000
        );
        for res in ScreenShareResolution::ALL {
            let b30 = screen_share_max_bitrate_bps(res, ScreenShareFps::Fps30);
            let b60 = screen_share_max_bitrate_bps(res, ScreenShareFps::Fps60);
            let b120 = screen_share_max_bitrate_bps(res, ScreenShareFps::Fps120);
            let b180 = screen_share_max_bitrate_bps(res, ScreenShareFps::Fps180);
            assert!(
                b30 < b60 && b60 < b120 && b120 < b180,
                "non-monotonic FPS bitrates for {res:?}"
            );
        }
        for fps in ScreenShareFps::ALL {
            let hd = screen_share_max_bitrate_bps(ScreenShareResolution::FullHd1080, fps);
            let qhd = screen_share_max_bitrate_bps(ScreenShareResolution::Qhd1440, fps);
            let uhd = screen_share_max_bitrate_bps(ScreenShareResolution::Uhd2160, fps);
            assert!(
                hd < qhd && qhd < uhd,
                "non-monotonic resolution bitrates for {fps:?}"
            );
        }

        // Capture pacing interval must NOT clamp 120/180 FPS down to 30/60 FPS (~16.6ms / ~32ms).
        let p30 = screen_share_frame_pacing_interval(30);
        let p60 = screen_share_frame_pacing_interval(60);
        let p120 = screen_share_frame_pacing_interval(120);
        let p180 = screen_share_frame_pacing_interval(180);
        assert!(p30 > p60 && p60 > p120 && p120 > p180);
        assert!(
            p120 <= std::time::Duration::from_millis(8),
            "120 FPS interval too slow: {p120:?}"
        );
        assert!(
            p180 <= std::time::Duration::from_millis(5),
            "180 FPS interval too slow: {p180:?}"
        );

        // No hidden downscale when source already fits chosen profile; no fake upscaling.
        assert_eq!(
            compute_screen_share_frame_dimensions(1920, 1080, 1920, 1080),
            Some((1920, 1080))
        );
        assert_eq!(
            compute_screen_share_frame_dimensions(2560, 1440, 2560, 1440),
            Some((2560, 1440))
        );
        assert_eq!(
            compute_screen_share_frame_dimensions(2560, 1440, 3840, 2160),
            Some((2560, 1440))
        );
        assert_eq!(
            compute_screen_share_frame_dimensions(3840, 2160, 2560, 1440),
            Some((2560, 1440))
        );
        assert_eq!(
            compute_screen_share_frame_dimensions(3840, 2160, 1920, 1080),
            Some((1920, 1080))
        );
        assert_eq!(
            compute_screen_share_frame_dimensions(1080, 1920, 1920, 1080),
            Some((1080, 1920))
        );
    }

    #[test]
    fn voice_join_config_prioritize_ws_urls_prefers_direct_active_origin_and_defers_cloudflare() {
        let resp = LivekitTokenResponse {
            token: "jwt_1".into(),
            url: Some("wss://arlekin.com.ru:8443/livekit".into()),
            urls: vec![
                "wss://arlekin.com.ru:2053/livekit".into(),
                "wss://arlekin.com.ru/livekit".into(),
                "wss://pampuganaramon.twilightparadox.com:8443/livekit".into(),
            ],
            ..Default::default()
        };

        let mut cfg_alt = VoiceJoinConfig::from_token_response("room_1".into(), &resp).unwrap();
        cfg_alt.prioritize_ws_urls_for_origin("https://arlekin.com.ru:2053");
        assert_eq!(cfg_alt.ws_url, "wss://arlekin.com.ru:2053/livekit");
        assert_eq!(cfg_alt.urls[0], "wss://arlekin.com.ru:2053/livekit");
        assert_eq!(cfg_alt.urls.len(), 4);

        let mut cfg_443 = VoiceJoinConfig::from_token_response("room_1".into(), &resp).unwrap();
        cfg_443.prioritize_ws_urls_for_origin("https://arlekin.com.ru");
        assert_eq!(cfg_443.ws_url, "wss://arlekin.com.ru/livekit");
        assert_eq!(cfg_443.urls[0], "wss://arlekin.com.ru/livekit");

        let mut cfg_cf = VoiceJoinConfig::from_token_response("room_1".into(), &resp).unwrap();
        cfg_cf.prioritize_ws_urls_for_origin("https://www.arlekin.com.ru");
        assert_eq!(cfg_cf.ws_url, "wss://arlekin.com.ru:8443/livekit");
        assert_eq!(
            cfg_cf.urls.last().map(String::as_str),
            Some("wss://www.arlekin.com.ru/livekit")
        );
    }

    #[test]
    fn camera_fps_profiles_bitrates_and_pacing_work_for_30_60_120() {
        assert_eq!(CameraFps::default(), CameraFps::Fps30);
        assert_eq!(CameraFps::Fps30.as_u32(), 30);
        assert_eq!(CameraFps::Fps60.as_u32(), 60);
        assert_eq!(CameraFps::Fps120.as_u32(), 120);

        assert_eq!(camera_max_bitrate_bps(CameraFps::Fps30), 2_000_000);
        assert_eq!(camera_max_bitrate_bps(CameraFps::Fps60), 4_000_000);
        assert_eq!(camera_max_bitrate_bps(CameraFps::Fps120), 7_500_000);

        for (raw, expected) in [
            ("\"30\"", CameraFps::Fps30),
            ("\"60\"", CameraFps::Fps60),
            ("\"120\"", CameraFps::Fps120),
            ("\"fps60\"", CameraFps::Fps60),
        ] {
            let parsed: CameraFps = serde_json::from_str(raw).expect("parse CameraFps");
            assert_eq!(parsed, expected);
            let rt: CameraFps =
                serde_json::from_str(&serde_json::to_string(&parsed).unwrap()).unwrap();
            assert_eq!(rt, expected);
        }

        assert!(camera_frame_pacing_interval(120) < std::time::Duration::from_millis(8));
        assert!(camera_frame_pacing_interval(60) < std::time::Duration::from_millis(16));
        assert!(camera_frame_pacing_interval(30) < std::time::Duration::from_millis(32));
    }
}
