use async_trait::async_trait;
use parking_lot::RwLock;

use astra_core::models::LivekitTokenResponse;

#[allow(dead_code)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VoiceConnectionState {
    Disconnected,
    Connecting {
        room_id: String,
    },
    Connected {
        room_id: String,
        muted: bool,
        camera_on: bool,
        screen_share_on: bool,
    },
    Failed(String),
}

#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct VoiceJoinConfig {
    pub room_id: String,
    pub ws_url: String,
    pub jwt_token: String,
    pub force_relay_ice: bool,
    pub opus_bitrate_bps: u32,
}

#[allow(dead_code)]
impl VoiceJoinConfig {
    pub fn from_token_response(room_id: String, resp: &LivekitTokenResponse) -> Option<Self> {
        let ws_url = resp
            .ws_url
            .clone()
            .or_else(|| resp.url.clone())
            .or_else(|| resp.urls.first().cloned())?;
        Some(Self {
            room_id,
            ws_url,
            jwt_token: resp.token.clone(),
            force_relay_ice: false,
            opus_bitrate_bps: 96_000,
        })
    }
}

/// Unified desktop voice/video engine abstraction.
/// Backed by `StubVoiceEngine` in Stage 1 default builds, and by `LiveKitVoiceEngine`
/// when compiled with `--features livekit-rtc` (requires `cmake` + `protoc` for `webrtc-sys`).
#[allow(dead_code)]
#[async_trait]
pub trait VoiceEngine: Send + Sync {
    fn backend_label(&self) -> &'static str;
    fn state(&self) -> VoiceConnectionState;
    async fn join_room(&self, config: VoiceJoinConfig) -> Result<(), String>;
    async fn leave_room(&self) -> Result<(), String>;
    async fn set_microphone_muted(&self, muted: bool) -> Result<(), String>;
    async fn set_camera_enabled(&self, enabled: bool) -> Result<(), String>;
    async fn set_screen_share_enabled(&self, enabled: bool) -> Result<(), String>;
}

/// Lightweight default engine for Stage 1 builds without `livekit-rtc` (`cmake`/`protoc`).
pub struct StubVoiceEngine {
    state: RwLock<VoiceConnectionState>,
}

impl StubVoiceEngine {
    pub fn new() -> Self {
        Self {
            state: RwLock::new(VoiceConnectionState::Disconnected),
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
        "Voice Stub (включите --features livekit-rtc для LiveKit SFU)"
    }

    fn state(&self) -> VoiceConnectionState {
        self.state.read().clone()
    }

    async fn join_room(&self, config: VoiceJoinConfig) -> Result<(), String> {
        *self.state.write() = VoiceConnectionState::Connected {
            room_id: config.room_id,
            muted: false,
            camera_on: false,
            screen_share_on: false,
        };
        Ok(())
    }

    async fn leave_room(&self) -> Result<(), String> {
        *self.state.write() = VoiceConnectionState::Disconnected;
        Ok(())
    }

    async fn set_microphone_muted(&self, muted: bool) -> Result<(), String> {
        if let VoiceConnectionState::Connected { muted: m, .. } = &mut *self.state.write() {
            *m = muted;
        }
        Ok(())
    }

    async fn set_camera_enabled(&self, enabled: bool) -> Result<(), String> {
        if let VoiceConnectionState::Connected { camera_on, .. } = &mut *self.state.write() {
            *camera_on = enabled;
        }
        Ok(())
    }

    async fn set_screen_share_enabled(&self, enabled: bool) -> Result<(), String> {
        if let VoiceConnectionState::Connected {
            screen_share_on, ..
        } = &mut *self.state.write()
        {
            *screen_share_on = enabled;
        }
        Ok(())
    }
}

/// Official LiveKit Rust SDK engine behind optional feature flag `livekit-rtc`.
#[cfg(feature = "livekit-rtc")]
pub struct LiveKitVoiceEngine {
    state: RwLock<VoiceConnectionState>,
    room: tokio::sync::Mutex<Option<livekit::Room>>,
}

#[cfg(feature = "livekit-rtc")]
impl LiveKitVoiceEngine {
    pub fn new() -> Self {
        Self {
            state: RwLock::new(VoiceConnectionState::Disconnected),
            room: tokio::sync::Mutex::new(None),
        }
    }
}

#[cfg(feature = "livekit-rtc")]
#[async_trait]
impl VoiceEngine for LiveKitVoiceEngine {
    fn backend_label(&self) -> &'static str {
        "LiveKit Rust SFU (libwebrtc)"
    }

    fn state(&self) -> VoiceConnectionState {
        self.state.read().clone()
    }

    async fn join_room(&self, config: VoiceJoinConfig) -> Result<(), String> {
        *self.state.write() = VoiceConnectionState::Connecting {
            room_id: config.room_id.clone(),
        };
        let mut opts = livekit::RoomOptions::default();
        opts.auto_subscribe = true;
        let (room, _events) = livekit::Room::connect(&config.ws_url, &config.jwt_token, opts)
            .await
            .map_err(|e| format!("LiveKit connect failed: {e}"))?;
        *self.room.lock().await = Some(room);
        *self.state.write() = VoiceConnectionState::Connected {
            room_id: config.room_id,
            muted: false,
            camera_on: false,
            screen_share_on: false,
        };
        Ok(())
    }

    async fn leave_room(&self) -> Result<(), String> {
        if let Some(room) = self.room.lock().await.take() {
            let _ = room.close().await;
        }
        *self.state.write() = VoiceConnectionState::Disconnected;
        Ok(())
    }

    async fn set_microphone_muted(&self, muted: bool) -> Result<(), String> {
        if let VoiceConnectionState::Connected { muted: m, .. } = &mut *self.state.write() {
            *m = muted;
        }
        Ok(())
    }

    async fn set_camera_enabled(&self, enabled: bool) -> Result<(), String> {
        if let VoiceConnectionState::Connected { camera_on, .. } = &mut *self.state.write() {
            *camera_on = enabled;
        }
        Ok(())
    }

    async fn set_screen_share_enabled(&self, enabled: bool) -> Result<(), String> {
        if let VoiceConnectionState::Connected {
            screen_share_on, ..
        } = &mut *self.state.write()
        {
            *screen_share_on = enabled;
        }
        Ok(())
    }
}

pub fn create_voice_engine() -> Box<dyn VoiceEngine> {
    #[cfg(feature = "livekit-rtc")]
    {
        Box::new(LiveKitVoiceEngine::new())
    }
    #[cfg(not(feature = "livekit-rtc"))]
    {
        Box::new(StubVoiceEngine::new())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn stub_voice_engine_lifecycle_and_token_config() {
        let token_resp = LivekitTokenResponse {
            token: "jwt_test".into(),
            ws_url: Some("wss://arlekin.com.ru:8443/livekit".into()),
            ..Default::default()
        };
        let cfg = VoiceJoinConfig::from_token_response("voice-lobby".into(), &token_resp)
            .expect("voice config");
        assert_eq!(cfg.ws_url, "wss://arlekin.com.ru:8443/livekit");

        let engine = StubVoiceEngine::new();
        assert_eq!(engine.state(), VoiceConnectionState::Disconnected);
        engine.join_room(cfg).await.unwrap();
        engine.set_microphone_muted(true).await.unwrap();
        engine.set_camera_enabled(true).await.unwrap();
        engine.set_screen_share_enabled(true).await.unwrap();
        assert_eq!(
            engine.state(),
            VoiceConnectionState::Connected {
                room_id: "voice-lobby".into(),
                muted: true,
                camera_on: true,
                screen_share_on: true,
            }
        );
        engine.leave_room().await.unwrap();
        assert_eq!(engine.state(), VoiceConnectionState::Disconnected);
    }
}
