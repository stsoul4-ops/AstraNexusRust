use std::collections::HashMap;
use std::sync::Arc;

use gpui::{RenderImage, Window};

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
    /// Previous video frames queued for `window.drop_image(...)` on the next GPUI frame so VRAM never leaks.
    stale_frames: Vec<Arc<RenderImage>>,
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
            stale_frames: Vec::new(),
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

    pub fn push_video_frame(
        &mut self,
        identity: String,
        kind: VideoTrackKind,
        frame: Arc<RenderImage>,
    ) {
        if let Some(old) = self.video_frames.insert((identity, kind), frame) {
            self.stale_frames.push(old);
        }
    }

    pub fn remove_video_frame(&mut self, identity: &str, kind: VideoTrackKind) {
        if let Some(old) = self.video_frames.remove(&(identity.to_string(), kind)) {
            self.stale_frames.push(old);
        }
    }

    pub fn clear_all_video_frames(&mut self) {
        for (_, old) in self.video_frames.drain() {
            self.stale_frames.push(old);
        }
    }

    /// Releases replaced GPU video textures via `window.drop_image(...)` to keep VRAM bounded at 30 FPS.
    pub fn drop_stale_textures(&mut self, window: &mut Window) {
        for frame in self.stale_frames.drain(..) {
            let _ = window.drop_image(frame);
        }
    }
}
