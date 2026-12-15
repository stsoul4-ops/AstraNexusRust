use std::collections::HashMap;
use std::sync::Arc;

use gpui::{App, RenderImage};

use crate::platform::ScreenCaptureSource;
use crate::rtc::audio::AudioDevicesSnapshot;
use crate::rtc::{VideoTrackKind, VoiceConnectionState, VoiceParticipantView};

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
    pub capture_sources: Vec<ScreenCaptureSource>,
    pub selected_capture_source_id: Option<String>,
    pub capture_process_audio: bool,
    pub audio_devices: AudioDevicesSnapshot,
    pub video_frames: HashMap<(String, VideoTrackKind), Arc<RenderImage>>,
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
            capture_sources: Vec::new(),
            selected_capture_source_id: None,
            capture_process_audio: true,
            audio_devices: AudioDevicesSnapshot::default(),
            video_frames: HashMap::new(),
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
            | VoiceConnectionState::Connected { room_id, .. } => Some(room_id.as_str()),
            _ => None,
        }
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
