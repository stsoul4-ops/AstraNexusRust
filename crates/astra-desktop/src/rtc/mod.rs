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
use smallvec::smallvec;
use tokio::sync::broadcast;

use astra_core::models::LivekitTokenResponse;

pub use crate::rtc::audio::VoiceDspConfig;
use crate::rtc::audio::{AudioDevicesSnapshot, ParticipantAudioMixer, enumerate_audio_devices};

#[cfg_attr(not(feature = "livekit-rtc"), allow(dead_code))]
pub const LOCAL_CAMERA_PREVIEW_IDENTITY: &str = "__local__";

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
}

#[cfg_attr(not(feature = "livekit-rtc"), allow(dead_code))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScreenShareTarget {
    pub is_monitor: bool,
    pub handle_raw: isize,
    pub process_id: u32,
    pub capture_process_audio: bool,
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
}
