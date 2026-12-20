use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;
use std::time::Instant;

use gpui::{
    App, Context, FontWeight, ImageSource, ObjectFit, PathBuilder, RenderImage, SharedString, div,
    img, point, prelude::*, px, rgba,
};

use astra_core::models::{E2eeAttachmentMetaItem, NexusAttachment};

use crate::rtc::voice_notes::{
    MediaAudioPcm, MediaNotePlaybackEngine, PlaybackSnapshot, VIDEO_NOTE_MAX_SECS,
    VOICE_NOTE_MAX_SECS, VOICE_WAVEFORM_BAR_COUNT, VOICE_WAVEFORM_PLACEHOLDER_HEIGHT,
    VideoNoteRecorder, VoiceNoteRecorder, compute_rms_waveform_bars, format_mm_ss,
    parse_duration_hint_secs, video_note_progress_fraction,
};
use crate::ui::theme::AstraTheme;
use crate::ui::workspace::{AppScreen, AstraWorkspaceView};

pub const MAX_CACHED_VOICE_NOTES: usize = 30;
pub const MAX_CACHED_VOICE_WAVEFORMS: usize = 512;
pub const MAX_CACHED_VIDEO_NOTES: usize = 12;

pub struct CachedVideoNote {
    pub duration_sec: f32,
    pub frames: Vec<(u32, Arc<RenderImage>)>,
    pub audio: Option<Arc<MediaAudioPcm>>,
}

#[derive(Debug, Clone)]
pub struct SilentVideoPlayback {
    pub key: String,
    pub started_at: Instant,
    pub offset_sec: f32,
    pub duration_sec: f32,
    pub rate: f32,
    pub paused: bool,
}

impl SilentVideoPlayback {
    pub fn current_sec(&self) -> f32 {
        if self.paused {
            self.offset_sec.clamp(0.0, self.duration_sec)
        } else {
            let elapsed = self.started_at.elapsed().as_secs_f32() * self.rate;
            (self.offset_sec + elapsed).clamp(0.0, self.duration_sec)
        }
    }

    pub fn is_finished(&self) -> bool {
        !self.paused && self.current_sec() + 0.02 >= self.duration_sec
    }
}

/// UI state & bounded RAM caches for voice messages, video notes, recording, and active playback.
#[derive(Default)]
pub struct MediaNotesUiState {
    pub voice_recorder: Option<VoiceNoteRecorder>,
    pub voice_record_tick_stop: Option<tokio::sync::oneshot::Sender<()>>,
    pub voice_sending: bool,
    pub voice_view_once: bool,
    pub last_voice_rec_secs: f32,
    pub video_note_modal_open: bool,
    pub video_note_picking: bool,
    pub video_note_sending: bool,
    pub video_note_view_once: bool,
    pub video_recorder: Option<VideoNoteRecorder>,
    pub video_record_tick_stop: Option<tokio::sync::oneshot::Sender<()>>,
    pub video_note_preview_frame: Option<Arc<RenderImage>>,
    pub video_note_initializing: bool,
    pub video_note_error: Option<String>,
    pub video_note_session_gen: u64,
    pub last_video_rec_secs: f32,
    pub playback: MediaNotePlaybackEngine,
    pub playback_tick_stop: Option<tokio::sync::oneshot::Sender<()>>,
    pub playback_rates: HashMap<String, f32>,
    pub pending_autoplay_key: Option<String>,
    pub voice_cache: HashMap<String, Arc<MediaAudioPcm>>,
    pub voice_lru: VecDeque<String>,
    pub voice_waveforms: HashMap<String, Arc<[f32]>>,
    pub voice_waveform_lru: VecDeque<String>,
    pub voice_durations_cache: HashMap<String, f32>,
    pub voice_prefetch_attempted: HashSet<String>,
    pub voice_loading: HashSet<String>,
    pub voice_failed: HashMap<String, String>,
    pub video_cache: HashMap<String, CachedVideoNote>,
    pub video_lru: VecDeque<String>,
    pub video_loading: HashSet<String>,
    pub video_failed: HashMap<String, String>,
    pub active_video_silent: Option<SilentVideoPlayback>,
}

impl MediaNotesUiState {
    pub fn next_rate_for(&mut self, key: &str) -> f32 {
        let cur = self.playback_rates.get(key).copied().unwrap_or(1.0);
        let next = if (cur - 1.0).abs() < 0.1 {
            1.5
        } else if (cur - 1.5).abs() < 0.1 {
            2.0
        } else {
            1.0
        };
        self.playback_rates.insert(key.to_string(), next);
        next
    }

    pub fn rate_for(&self, key: &str) -> f32 {
        self.playback_rates.get(key).copied().unwrap_or(1.0)
    }

    #[cfg(test)]
    pub fn insert_voice_audio(&mut self, key: String, audio: Arc<MediaAudioPcm>) {
        self.insert_voice_audio_with_waveform(key, audio, None);
    }

    pub fn insert_voice_audio_with_waveform(
        &mut self,
        key: String,
        audio: Arc<MediaAudioPcm>,
        waveform: Option<Arc<[f32]>>,
    ) {
        self.voice_loading.remove(&key);
        self.voice_failed.remove(&key);

        let bars = waveform.unwrap_or_else(|| {
            Arc::from(compute_rms_waveform_bars(&audio, VOICE_WAVEFORM_BAR_COUNT))
        });
        while self.voice_waveforms.len() >= MAX_CACHED_VOICE_WAVEFORMS {
            if let Some(oldest_wf) = self.voice_waveform_lru.pop_front() {
                self.voice_waveforms.remove(&oldest_wf);
                self.voice_durations_cache.remove(&oldest_wf);
            } else {
                break;
            }
        }
        self.voice_waveform_lru.retain(|k| k != &key);
        self.voice_waveform_lru.push_back(key.clone());
        self.voice_waveforms.insert(key.clone(), bars);
        self.voice_durations_cache
            .insert(key.clone(), audio.duration_sec);

        while self.voice_cache.len() >= MAX_CACHED_VOICE_NOTES {
            if let Some(oldest) = self.voice_lru.pop_front() {
                self.voice_cache.remove(&oldest);
            } else {
                break;
            }
        }
        self.voice_lru.retain(|k| k != &key);
        self.voice_lru.push_back(key.clone());
        self.voice_cache.insert(key, audio);
    }

    pub fn insert_video_note(&mut self, key: String, note: CachedVideoNote, cx: &mut App) {
        self.video_loading.remove(&key);
        self.video_failed.remove(&key);
        while self.video_cache.len() >= MAX_CACHED_VIDEO_NOTES {
            if let Some(oldest) = self.video_lru.pop_front() {
                if let Some(evicted) = self.video_cache.remove(&oldest) {
                    for (_, frame) in evicted.frames {
                        cx.drop_image(frame, None);
                    }
                }
            } else {
                break;
            }
        }
        self.video_lru.retain(|k| k != &key);
        self.video_lru.push_back(key.clone());
        if let Some(prev) = self.video_cache.insert(key, note) {
            for (_, frame) in prev.frames {
                cx.drop_image(frame, None);
            }
        }
    }

    pub fn set_video_note_preview_frame(&mut self, frame: Option<Arc<RenderImage>>, cx: &mut App) {
        let prev = self.video_note_preview_frame.take();
        self.video_note_preview_frame = frame;
        if let Some(old) = prev {
            cx.drop_image(old, None);
        }
    }

    pub fn is_any_playing(&self) -> bool {
        self.playback.snapshot().is_some_and(|s| s.is_playing)
            || self
                .active_video_silent
                .as_ref()
                .is_some_and(|v| !v.paused && !v.is_finished())
    }

    pub fn clear_gpu_and_streams(&mut self, cx: &mut App) {
        if let Some(rec) = self.voice_recorder.take() {
            rec.cancel();
        }
        if let Some(tx) = self.voice_record_tick_stop.take() {
            let _ = tx.send(());
        }
        if let Some(tx) = self.video_record_tick_stop.take() {
            let _ = tx.send(());
        }
        if let Some(rec) = self.video_recorder.take() {
            rec.cancel();
        }
        self.video_note_initializing = false;
        self.video_note_error = None;
        self.voice_view_once = false;
        self.video_note_view_once = false;
        self.set_video_note_preview_frame(None, cx);
        if let Some(tx) = self.playback_tick_stop.take() {
            let _ = tx.send(());
        }
        self.playback.stop();
        self.active_video_silent = None;
        self.pending_autoplay_key = None;
        self.voice_cache.clear();
        self.voice_lru.clear();
        self.voice_waveforms.clear();
        self.voice_waveform_lru.clear();
        self.voice_durations_cache.clear();
        self.voice_prefetch_attempted.clear();
        self.voice_loading.clear();
        self.voice_failed.clear();
        for (_, note) in self.video_cache.drain() {
            for (_, frame) in note.frames {
                cx.drop_image(frame, None);
            }
        }
        self.video_lru.clear();
        self.video_loading.clear();
        self.video_failed.clear();
    }

    pub fn snapshot(&self) -> MediaNotesRenderSnapshot {
        let playback = self.playback.snapshot();
        let silent_video = self.active_video_silent.as_ref().map(|v| {
            (
                v.key.clone(),
                v.current_sec(),
                v.duration_sec,
                !v.paused && !v.is_finished(),
                v.rate,
            )
        });
        let mut voice_durations = self.voice_durations_cache.clone();
        for (k, a) in &self.voice_cache {
            voice_durations.insert(k.clone(), a.duration_sec);
        }

        let mut video_frames_current = HashMap::new();
        for (key, note) in &self.video_cache {
            if let Some((_, first)) = note.frames.first() {
                let active_sec = if playback.as_ref().is_some_and(|p| p.key == *key) {
                    playback.as_ref().map(|p| p.current_sec).unwrap_or(0.0)
                } else if silent_video.as_ref().is_some_and(|s| s.0 == *key) {
                    silent_video.as_ref().map(|s| s.1).unwrap_or(0.0)
                } else {
                    0.0
                };
                let chosen = pick_video_frame_for_time(&note.frames, active_sec)
                    .unwrap_or_else(|| first.clone());
                video_frames_current.insert(key.clone(), (note.duration_sec, chosen));
            }
        }

        let recording_bar = self
            .voice_recorder
            .as_ref()
            .map(|rec| VoiceRecSnapshot {
                elapsed_secs: rec.elapsed_secs(),
                paused: rec.is_paused(),
                live_bars: rec.live_bars(),
                sending: self.voice_sending,
                view_once: self.voice_view_once,
            })
            .or_else(|| {
                self.voice_sending.then(|| VoiceRecSnapshot {
                    elapsed_secs: self.last_voice_rec_secs,
                    paused: false,
                    live_bars: vec![0.25; VOICE_WAVEFORM_BAR_COUNT],
                    sending: true,
                    view_once: self.voice_view_once,
                })
            });

        let video_note_recording = self
            .video_recorder
            .as_ref()
            .is_some_and(VideoNoteRecorder::is_recording);
        let video_note_has_camera = self.video_recorder.is_some();
        let video_note_elapsed_secs = if let Some(ref rec) = self.video_recorder {
            rec.elapsed_secs()
        } else if self.video_note_sending {
            self.last_video_rec_secs
        } else {
            0.0
        };

        MediaNotesRenderSnapshot {
            playback,
            silent_video,
            rates: self.playback_rates.clone(),
            voice_durations,
            voice_waveforms: self.voice_waveforms.clone(),
            voice_pending_autoplay: self.pending_autoplay_key.clone(),
            voice_loading: self.voice_loading.clone(),
            voice_failed: self.voice_failed.clone(),
            video_loading: self.video_loading.clone(),
            video_failed: self.video_failed.clone(),
            video_frames_current,
            recording_bar,
            video_note_modal_open: self.video_note_modal_open,
            video_note_picking: self.video_note_picking,
            video_note_sending: self.video_note_sending,
            video_note_view_once: self.video_note_view_once,
            video_note_initializing: self.video_note_initializing,
            video_note_recording,
            video_note_has_camera,
            video_note_elapsed_secs,
            video_note_preview_frame: self.video_note_preview_frame.clone(),
            video_note_error: self.video_note_error.clone(),
        }
    }
}

pub(crate) fn pick_video_frame_for_time(
    frames: &[(u32, Arc<RenderImage>)],
    current_sec: f32,
) -> Option<Arc<RenderImage>> {
    if frames.is_empty() {
        return None;
    }
    let target_ms = (current_sec.max(0.0) * 1000.0).round() as u32;
    let idx = frames.partition_point(|(ts_ms, _)| *ts_ms <= target_ms);
    if idx == 0 {
        Some(frames[0].1.clone())
    } else {
        Some(frames[(idx - 1).min(frames.len() - 1)].1.clone())
    }
}

#[derive(Clone)]
pub struct VoiceRecSnapshot {
    pub elapsed_secs: f32,
    pub paused: bool,
    pub live_bars: Vec<f32>,
    pub sending: bool,
    pub view_once: bool,
}

#[derive(Clone)]
pub struct MediaNotesRenderSnapshot {
    pub playback: Option<PlaybackSnapshot>,
    pub silent_video: Option<(String, f32, f32, bool, f32)>,
    pub rates: HashMap<String, f32>,
    pub voice_durations: HashMap<String, f32>,
    pub voice_waveforms: HashMap<String, Arc<[f32]>>,
    pub voice_pending_autoplay: Option<String>,
    pub voice_loading: HashSet<String>,
    pub voice_failed: HashMap<String, String>,
    pub video_loading: HashSet<String>,
    pub video_failed: HashMap<String, String>,
    pub video_frames_current: HashMap<String, (f32, Arc<RenderImage>)>,
    pub recording_bar: Option<VoiceRecSnapshot>,
    pub video_note_modal_open: bool,
    pub video_note_picking: bool,
    pub video_note_sending: bool,
    pub video_note_view_once: bool,
    pub video_note_initializing: bool,
    pub video_note_recording: bool,
    pub video_note_has_camera: bool,
    pub video_note_elapsed_secs: f32,
    pub video_note_preview_frame: Option<Arc<RenderImage>>,
    pub video_note_error: Option<String>,
}

#[allow(clippy::too_many_arguments)]
pub fn render_voice_note_player(
    snap: &MediaNotesRenderSnapshot,
    cache_key: &str,
    msg_idx: usize,
    msg_id: &str,
    att: &NexusAttachment,
    meta: Option<&E2eeAttachmentMetaItem>,
    transcript: Option<&str>,
    is_enc: bool,
    cx: &mut Context<AstraWorkspaceView>,
) -> gpui::Div {
    let active_pb = snap.playback.as_ref().filter(|p| p.key == cache_key);
    let is_playing = active_pb.is_some_and(|p| p.is_playing);
    let is_loading = snap.voice_loading.contains(cache_key)
        && snap.voice_pending_autoplay.as_deref() == Some(cache_key);
    let err_opt = snap.voice_failed.get(cache_key).cloned();
    let loaded_dur = snap.voice_durations.get(cache_key).copied();
    let hint_dur = parse_duration_hint_secs(att, meta).map(|s| s as f32);
    let duration_sec = active_pb
        .map(|p| p.duration_sec)
        .or(loaded_dur)
        .or(hint_dur)
        .unwrap_or(0.0);
    let current_sec = active_pb.map(|p| p.current_sec).unwrap_or(0.0);
    let progress = if duration_sec > 0.05 {
        (current_sec / duration_sec).clamp(0.0, 1.0)
    } else {
        0.0
    };
    let rate = active_pb
        .map(|p| p.rate)
        .or_else(|| snap.rates.get(cache_key).copied())
        .unwrap_or(1.0);
    let rate_label = if (rate - 1.5).abs() < 0.1 {
        "1.5x"
    } else if (rate - 2.0).abs() < 0.1 {
        "2x"
    } else {
        "1x"
    };

    let placeholder = [VOICE_WAVEFORM_PLACEHOLDER_HEIGHT; VOICE_WAVEFORM_BAR_COUNT];
    let bars: &[f32] = snap
        .voice_waveforms
        .get(cache_key)
        .map(Arc::as_ref)
        .unwrap_or(&placeholder);
    let bar_count = bars.len().max(1) as f32;
    let play_id = SharedString::from(format!("vn-play-{msg_idx}-{msg_id}"));
    let rate_id = SharedString::from(format!("vn-rate-{msg_idx}-{msg_id}"));
    let dl_id = SharedString::from(format!("vn-dl-{msg_idx}-{msg_id}"));
    let key_play = cache_key.to_string();
    let att_play = att.clone();
    let meta_play = meta.cloned();
    let key_rate = cache_key.to_string();
    let dl_att = att.clone();
    let dl_meta = meta.cloned();

    let time_text = if active_pb.is_some() && duration_sec > 0.0 {
        format!(
            "{} / {}",
            format_mm_ss(current_sec),
            format_mm_ss(duration_sec)
        )
    } else if duration_sec > 0.0 {
        format_mm_ss(duration_sec)
    } else {
        "Голосовое".to_string()
    };

    let mut wave_row = div()
        .w_full()
        .h(px(26.0))
        .flex()
        .items_center()
        .gap(px(2.5));
    for (bar_idx, height_frac) in bars.iter().copied().enumerate() {
        let bar_frac = (bar_idx as f32 + 0.5) / bar_count;
        let filled = bar_frac <= progress && progress > 0.001;
        let seek_id = SharedString::from(format!("vn-bar-{msg_idx}-{msg_id}-{bar_idx}"));
        let seek_key = cache_key.to_string();
        let seek_att = att.clone();
        let seek_meta = meta.cloned();
        wave_row = wave_row.child(
            div()
                .id(seek_id)
                .flex_1()
                .h_full()
                .cursor_pointer()
                .flex()
                .items_center()
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.seek_or_play_voice_note(
                        seek_key.clone(),
                        bar_frac,
                        seek_att.clone(),
                        seek_meta.clone(),
                        cx,
                    );
                }))
                .child(
                    div()
                        .w_full()
                        .h(px((height_frac * 22.0).max(4.0)))
                        .rounded_full()
                        .bg(if filled {
                            AstraTheme::accent_primary()
                        } else {
                            rgba(0xffffff40)
                        }),
                ),
        );
    }

    let mut card = div()
        .min_w(px(252.0))
        .max_w(px(340.0))
        .p(px(10.0))
        .rounded(px(16.0))
        .bg(AstraTheme::glass_side_bg())
        .border_1()
        .border_color(if is_playing {
            AstraTheme::accent_primary_hover()
        } else {
            AstraTheme::card_border()
        })
        .flex()
        .flex_col()
        .gap(px(6.0))
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(10.0))
                .child(
                    div()
                        .id(play_id)
                        .size(px(38.0))
                        .flex_shrink_0()
                        .rounded_full()
                        .cursor_pointer()
                        .bg(AstraTheme::accent_primary())
                        .hover(|s| s.bg(AstraTheme::accent_primary_hover()))
                        .shadow(AstraTheme::active_tab_glow())
                        .flex()
                        .items_center()
                        .justify_center()
                        .text_sm()
                        .font_weight(FontWeight::BOLD)
                        .text_color(AstraTheme::text_primary())
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.toggle_voice_note_playback(
                                key_play.clone(),
                                att_play.clone(),
                                meta_play.clone(),
                                cx,
                            );
                        }))
                        .child(if is_loading {
                            "⏳"
                        } else if is_playing {
                            "❚❚"
                        } else {
                            "▶"
                        }),
                )
                .child(
                    div()
                        .min_w_0()
                        .flex_1()
                        .flex()
                        .flex_col()
                        .gap(px(4.0))
                        .child(wave_row)
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .justify_between()
                                .gap_2()
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .gap(px(5.0))
                                        .text_size(px(11.0))
                                        .text_color(AstraTheme::text_secondary())
                                        .when(is_enc, |x| {
                                            x.child(
                                                div()
                                                    .text_color(AstraTheme::emerald_text())
                                                    .child("🔐"),
                                            )
                                        })
                                        .child(format!("{time_text} • Голосовое")),
                                )
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .gap(px(4.0))
                                        .child(
                                            div()
                                                .id(rate_id)
                                                .px(px(6.0))
                                                .py(px(1.5))
                                                .rounded_full()
                                                .cursor_pointer()
                                                .bg(AstraTheme::pill_idle())
                                                .hover(|s| s.bg(AstraTheme::pill_hover()))
                                                .text_size(px(10.0))
                                                .font_weight(FontWeight::SEMIBOLD)
                                                .text_color(AstraTheme::accent_primary_light())
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    this.cycle_media_note_rate(&key_rate, cx);
                                                }))
                                                .child(rate_label),
                                        )
                                        .when(!att.url.is_empty(), |row| {
                                            row.child(
                                                div()
                                                    .id(dl_id)
                                                    .px(px(5.0))
                                                    .py(px(1.5))
                                                    .rounded_full()
                                                    .cursor_pointer()
                                                    .bg(AstraTheme::pill_idle())
                                                    .hover(|s| s.bg(AstraTheme::pill_hover()))
                                                    .text_size(px(10.0))
                                                    .text_color(AstraTheme::text_secondary())
                                                    .on_click(cx.listener(move |this, _, _, cx| {
                                                        this.trigger_download_attachment(
                                                            dl_att.clone(),
                                                            dl_meta.clone(),
                                                            cx,
                                                        );
                                                    }))
                                                    .child("⬇"),
                                            )
                                        }),
                                ),
                        ),
                ),
        );

    if let Some(err) = err_opt {
        card = card.child(
            div()
                .px_2()
                .py(px(4.0))
                .rounded(px(8.0))
                .bg(AstraTheme::danger_soft_bg())
                .text_size(px(11.0))
                .text_color(AstraTheme::danger_text())
                .child(format!("⚠️ {err}")),
        );
    }

    if let Some(tr) = transcript.map(str::trim).filter(|s| !s.is_empty()) {
        card = card.child(
            div()
                .pt(px(5.0))
                .border_t_1()
                .border_color(AstraTheme::divider())
                .text_size(AstraTheme::scaled_px(12.0))
                .text_color(AstraTheme::text_light())
                .child(tr.to_string()),
        );
    }

    card
}

#[allow(clippy::too_many_arguments)]
pub fn render_video_note_player(
    snap: &MediaNotesRenderSnapshot,
    cache_key: &str,
    msg_idx: usize,
    msg_id: &str,
    att: &NexusAttachment,
    meta: Option<&E2eeAttachmentMetaItem>,
    is_enc: bool,
    cx: &mut Context<AstraWorkspaceView>,
) -> gpui::Div {
    let active_audio = snap.playback.as_ref().filter(|p| p.key == cache_key);
    let active_silent = snap.silent_video.as_ref().filter(|s| s.0 == cache_key);
    let is_playing =
        active_audio.is_some_and(|p| p.is_playing) || active_silent.is_some_and(|s| s.3);
    let is_loading = snap.video_loading.contains(cache_key);
    let err_opt = snap.video_failed.get(cache_key).cloned();
    let frame_entry = snap.video_frames_current.get(cache_key);
    let hint_dur = parse_duration_hint_secs(att, meta).map(|s| s as f32);
    let duration_sec = active_audio
        .map(|p| p.duration_sec)
        .or_else(|| active_silent.map(|s| s.2))
        .or_else(|| frame_entry.map(|(d, _)| *d))
        .or(hint_dur)
        .unwrap_or(0.0);
    let current_sec = active_audio
        .map(|p| p.current_sec)
        .or_else(|| active_silent.map(|s| s.1))
        .unwrap_or(0.0);
    let rate = active_audio
        .map(|p| p.rate)
        .or_else(|| active_silent.map(|s| s.4))
        .or_else(|| snap.rates.get(cache_key).copied())
        .unwrap_or(1.0);
    let rate_label = if (rate - 1.5).abs() < 0.1 {
        "1.5x"
    } else if (rate - 2.0).abs() < 0.1 {
        "2x"
    } else {
        "1x"
    };
    let time_badge = if is_playing && duration_sec > 0.0 {
        format_mm_ss((duration_sec - current_sec).max(0.0))
    } else if duration_sec > 0.0 {
        format_mm_ss(duration_sec)
    } else {
        "Кружок".to_string()
    };

    let group_name = SharedString::from(format!("vidnote-grp-{msg_idx}-{msg_id}"));
    let toggle_id = SharedString::from(format!("vidnote-play-{msg_idx}-{msg_id}"));
    let rate_id = SharedString::from(format!("vidnote-rate-{msg_idx}-{msg_id}"));
    let dl_id = SharedString::from(format!("vidnote-dl-{msg_idx}-{msg_id}"));
    let key_play = cache_key.to_string();
    let att_play = att.clone();
    let meta_play = meta.cloned();
    let key_rate = cache_key.to_string();
    let dl_att = att.clone();
    let dl_meta = meta.cloned();

    let mut inner = div()
        .id(toggle_id)
        .relative()
        .size(px(208.0))
        .rounded_full()
        .overflow_hidden()
        .cursor_pointer()
        .bg(rgba(0x0b0916e0))
        .border_2()
        .border_color(if is_playing {
            AstraTheme::accent_info()
        } else {
            AstraTheme::accent_primary_hover()
        })
        .when(is_playing, |el| el.shadow(AstraTheme::active_tab_glow()))
        .flex()
        .items_center()
        .justify_center()
        .on_click(cx.listener(move |this, _, _, cx| {
            this.toggle_video_note_playback(
                key_play.clone(),
                att_play.clone(),
                meta_play.clone(),
                cx,
            );
        }));

    if let Some((_, frame)) = frame_entry {
        inner = inner.child(
            img(ImageSource::Render(frame.clone()))
                .size(px(208.0))
                .object_fit(ObjectFit::Cover)
                .rounded_full(),
        );
    } else if is_loading {
        inner = inner.child(
            div()
                .flex()
                .flex_col()
                .items_center()
                .gap_1()
                .text_xs()
                .text_color(AstraTheme::text_secondary())
                .child("⏳ Загрузка кружка..."),
        );
    } else if let Some(ref err) = err_opt {
        inner = inner.child(
            div()
                .px_4()
                .flex()
                .flex_col()
                .items_center()
                .gap_1()
                .text_center()
                .text_size(px(11.0))
                .text_color(AstraTheme::danger_text())
                .child("🎥 Кружок")
                .child(err.clone()),
        );
    } else {
        inner = inner.child(
            div()
                .flex()
                .flex_col()
                .items_center()
                .gap_1()
                .text_xs()
                .text_color(AstraTheme::text_secondary())
                .child("🎥 Видеокружок")
                .child("Нажмите для запуска"),
        );
    }

    if !is_playing && !is_loading && err_opt.is_none() {
        inner = inner.child(
            div()
                .absolute()
                .inset_0()
                .flex()
                .items_center()
                .justify_center()
                .child(
                    div()
                        .size(px(46.0))
                        .rounded_full()
                        .bg(rgba(0x0b09169e))
                        .border_1()
                        .border_color(rgba(0xffffff38))
                        .flex()
                        .items_center()
                        .justify_center()
                        .text_base()
                        .text_color(AstraTheme::text_primary())
                        .child("▶"),
                ),
        );
    }

    div()
        .relative()
        .group(group_name.clone())
        .size(px(214.0))
        .p(px(3.0))
        .rounded_full()
        .flex()
        .items_center()
        .justify_center()
        .child(inner)
        .when(is_enc, |card| {
            card.child(
                div()
                    .absolute()
                    .top(px(10.0))
                    .left(px(10.0))
                    .px(px(6.0))
                    .py(px(2.0))
                    .rounded_full()
                    .bg(rgba(0x0b0916c4))
                    .text_size(px(10.0))
                    .text_color(AstraTheme::emerald_text())
                    .child("🔐"),
            )
        })
        .child(
            div()
                .id(rate_id)
                .absolute()
                .bottom(px(8.0))
                .left(px(12.0))
                .px(px(7.0))
                .py(px(2.0))
                .rounded_full()
                .cursor_pointer()
                .bg(rgba(0x0b0916cc))
                .border_1()
                .border_color(rgba(0xffffff29))
                .hover(|s| s.bg(AstraTheme::accent_primary()))
                .text_size(px(10.0))
                .font_weight(FontWeight::BOLD)
                .text_color(AstraTheme::text_primary())
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.cycle_media_note_rate(&key_rate, cx);
                }))
                .child(rate_label),
        )
        .child(
            div()
                .absolute()
                .bottom(px(8.0))
                .right(px(12.0))
                .px(px(7.0))
                .py(px(2.0))
                .rounded_full()
                .bg(rgba(0x0b0916cc))
                .text_size(px(10.0))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(AstraTheme::text_primary())
                .child(time_badge),
        )
        .when(!att.url.is_empty(), |card| {
            card.child(
                div()
                    .id(dl_id)
                    .absolute()
                    .top(px(10.0))
                    .right(px(10.0))
                    .size(px(26.0))
                    .rounded_full()
                    .cursor_pointer()
                    .bg(rgba(0x0b0916c4))
                    .border_1()
                    .border_color(rgba(0xffffff2e))
                    .hover(|s| s.bg(AstraTheme::accent_primary()))
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_xs()
                    .text_color(AstraTheme::text_primary())
                    .opacity(0.0)
                    .group_hover(group_name, |s| s.opacity(1.0))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.trigger_download_attachment(dl_att.clone(), dl_meta.clone(), cx);
                    }))
                    .child("⬇"),
            )
        })
}

pub fn render_voice_recording_bar(
    rec: &VoiceRecSnapshot,
    cx: &mut Context<AstraWorkspaceView>,
) -> gpui::Div {
    let elapsed_lbl = format!(
        "{} / {}",
        format_mm_ss(rec.elapsed_secs),
        format_mm_ss(VOICE_NOTE_MAX_SECS as f32)
    );
    let mut wave = div()
        .min_w_0()
        .flex_1()
        .h(px(28.0))
        .px_2()
        .flex()
        .items_center()
        .gap(px(2.5));
    for bar in rec.live_bars.iter().copied() {
        wave = wave.child(
            div()
                .flex_1()
                .h(px((bar * 24.0).max(4.0)))
                .rounded_full()
                .bg(if rec.paused {
                    AstraTheme::accent_tspu_warn()
                } else {
                    AstraTheme::accent_danger()
                }),
        );
    }

    div()
        .rounded(px(22.0))
        .bg(AstraTheme::glass_bar_bg())
        .border_1()
        .border_color(if rec.paused {
            AstraTheme::accent_tspu_warn()
        } else {
            AstraTheme::accent_danger()
        })
        .px_3()
        .py_2()
        .flex()
        .items_center()
        .gap_2()
        .child(
            div()
                .id("btn-voice-rec-cancel")
                .flex_shrink_0()
                .h(px(32.0))
                .px_3()
                .rounded_full()
                .cursor_pointer()
                .bg(AstraTheme::danger_soft_bg())
                .hover(|s| s.bg(AstraTheme::pill_hover()))
                .flex()
                .items_center()
                .justify_center()
                .text_xs()
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(AstraTheme::danger_text())
                .on_click(cx.listener(|this, _, _, cx| {
                    this.cancel_voice_note_recording(cx);
                }))
                .child("✕ Отмена"),
        )
        .child(
            div()
                .flex_shrink_0()
                .flex()
                .items_center()
                .gap(px(6.0))
                .child(div().size(px(8.0)).rounded_full().bg(if rec.paused {
                    AstraTheme::accent_tspu_warn()
                } else {
                    AstraTheme::accent_danger()
                }))
                .child(
                    div()
                        .text_xs()
                        .font_weight(FontWeight::BOLD)
                        .text_color(AstraTheme::text_primary())
                        .child(elapsed_lbl),
                ),
        )
        .child(wave)
        .child(
            div()
                .id("btn-toggle-voice-view-once")
                .flex_shrink_0()
                .h(px(32.0))
                .px_3()
                .rounded_full()
                .when(!rec.sending, |el| {
                    el.cursor_pointer()
                        .hover(|s| s.bg(AstraTheme::pill_hover()))
                        .on_click(cx.listener(|this, _, _, cx| {
                            if let AppScreen::Workspace(ref mut w) = this.screen {
                                w.media_notes.voice_view_once = !w.media_notes.voice_view_once;
                                cx.notify();
                            }
                        }))
                })
                .bg(if rec.view_once {
                    rgba(0xf9731638)
                } else {
                    AstraTheme::pill_idle()
                })
                .border_1()
                .border_color(if rec.view_once {
                    AstraTheme::accent_view_once()
                } else {
                    AstraTheme::divider()
                })
                .flex()
                .items_center()
                .justify_center()
                .text_xs()
                .font_weight(FontWeight::BOLD)
                .text_color(if rec.view_once {
                    rgba(0xfed7aaff)
                } else {
                    AstraTheme::text_secondary()
                })
                .child("🔥 1×"),
        )
        .child(
            div()
                .id("btn-voice-rec-pause")
                .flex_shrink_0()
                .size(px(32.0))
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
                .text_color(AstraTheme::text_primary())
                .on_click(cx.listener(|this, _, _, cx| {
                    this.toggle_voice_note_pause(cx);
                }))
                .child(if rec.paused { "▶" } else { "❚❚" }),
        )
        .child(
            div()
                .id("btn-voice-rec-send")
                .flex_shrink_0()
                .h(px(32.0))
                .px_4()
                .rounded_full()
                .cursor_pointer()
                .bg(AstraTheme::accent_primary())
                .hover(|s| s.bg(AstraTheme::accent_primary_hover()))
                .shadow(AstraTheme::active_tab_glow())
                .flex()
                .items_center()
                .justify_center()
                .text_xs()
                .font_weight(FontWeight::BOLD)
                .text_color(AstraTheme::text_primary())
                .on_click(cx.listener(|this, _, _, cx| {
                    this.finish_and_send_voice_note(cx);
                }))
                .child(if rec.sending {
                    "Отправка..."
                } else {
                    "Отправить ГС"
                }),
        )
}

fn render_circular_progress_ring(progress: f32, is_recording: bool) -> gpui::Canvas<()> {
    let clamped = progress.clamp(0.0, 1.0);
    gpui::canvas(
        |_, _, _| {},
        move |bounds, _, window, _| {
            let side = f32::from(bounds.size.width).min(f32::from(bounds.size.height));
            let radius = (side * 0.5 - 3.0).max(16.0);
            let cx = bounds.left() + bounds.size.width * 0.5;
            let cy = bounds.top() + bounds.size.height * 0.5;

            let mut track = PathBuilder::stroke(px(4.0));
            const TRACK_STEPS: usize = 72;
            for i in 0..=TRACK_STEPS {
                let theta = (i as f32 / TRACK_STEPS as f32) * std::f32::consts::TAU;
                let p = point(cx + px(radius * theta.cos()), cy + px(radius * theta.sin()));
                if i == 0 {
                    track.move_to(p);
                } else {
                    track.line_to(p);
                }
            }
            if let Ok(path) = track.build() {
                window.paint_path(path, rgba(0xffffff24));
            }

            if clamped > 0.002 {
                let arc_steps = ((clamped * 72.0).ceil() as usize).max(2);
                let start = -std::f32::consts::FRAC_PI_2;
                let sweep = std::f32::consts::TAU * clamped;
                let mut arc = PathBuilder::stroke(px(4.0));
                for i in 0..=arc_steps {
                    let theta = start + sweep * (i as f32 / arc_steps as f32);
                    let p = point(cx + px(radius * theta.cos()), cy + px(radius * theta.sin()));
                    if i == 0 {
                        arc.move_to(p);
                    } else {
                        arc.line_to(p);
                    }
                }
                if let Ok(path) = arc.build() {
                    let color = if is_recording {
                        rgba(0xef4444ff)
                    } else {
                        rgba(0xa855f7ff)
                    };
                    window.paint_path(path, color);
                }
            }
        },
    )
    .size_full()
}

pub fn render_video_note_modal(
    snap: &MediaNotesRenderSnapshot,
    cx: &mut Context<AstraWorkspaceView>,
) -> gpui::AnyElement {
    let busy = snap.video_note_picking || snap.video_note_sending;
    let is_recording = snap.video_note_recording;
    let elapsed_secs = snap.video_note_elapsed_secs;
    let progress = if is_recording {
        video_note_progress_fraction(elapsed_secs)
    } else if snap.video_note_sending {
        1.0
    } else {
        0.0
    };
    let timer_label = if snap.video_note_sending {
        format!(
            "Кодирование • {} / {}",
            format_mm_ss(elapsed_secs),
            format_mm_ss(VIDEO_NOTE_MAX_SECS as f32)
        )
    } else if is_recording {
        format!(
            "● {} / {}",
            format_mm_ss(elapsed_secs),
            format_mm_ss(VIDEO_NOTE_MAX_SECS as f32)
        )
    } else {
        format!(
            "{} / {}",
            format_mm_ss(elapsed_secs),
            format_mm_ss(VIDEO_NOTE_MAX_SECS as f32)
        )
    };

    let mut preview_circle = div()
        .relative()
        .size(px(248.0))
        .rounded_full()
        .overflow_hidden()
        .bg(rgba(0x090714e8))
        .border_1()
        .border_color(if is_recording {
            rgba(0xef444499)
        } else {
            AstraTheme::glass_contour()
        })
        .flex()
        .flex_col()
        .items_center()
        .justify_center()
        .gap_2();

    if let Some(frame) = snap.video_note_preview_frame.clone() {
        preview_circle = preview_circle.child(
            img(ImageSource::Render(frame))
                .size(px(248.0))
                .object_fit(ObjectFit::Cover)
                .rounded_full(),
        );
        if is_recording {
            preview_circle = preview_circle.child(
                div()
                    .absolute()
                    .top(px(12.0))
                    .px(px(8.0))
                    .py(px(2.0))
                    .rounded_full()
                    .bg(rgba(0xdc2626dd))
                    .text_size(px(10.0))
                    .font_weight(FontWeight::BOLD)
                    .text_color(AstraTheme::text_primary())
                    .child("● REC"),
            );
        }
    } else if snap.video_note_sending {
        preview_circle = preview_circle
            .px_6()
            .text_center()
            .child(div().text_size(px(30.0)).child("⏳"))
            .child(
                div()
                    .text_xs()
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(AstraTheme::text_primary())
                    .child("Кодирование и отправка MP4..."),
            );
    } else if snap.video_note_initializing {
        preview_circle = preview_circle
            .px_6()
            .text_center()
            .child(div().text_size(px(30.0)).child("📷"))
            .child(
                div()
                    .text_xs()
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(AstraTheme::text_primary())
                    .child("Подключение веб-камеры..."),
            );
    } else if snap.video_note_error.is_some() {
        preview_circle = preview_circle
            .px_6()
            .text_center()
            .child(div().text_size(px(30.0)).child("📷"))
            .child(
                div()
                    .text_xs()
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(AstraTheme::text_secondary())
                    .child("Камера недоступна"),
            );
    } else {
        preview_circle = preview_circle
            .px_6()
            .text_center()
            .child(div().text_size(px(30.0)).child("🎥"))
            .child(
                div()
                    .text_xs()
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(AstraTheme::text_secondary())
                    .child("Ожидание кадра с камеры..."),
            );
    }

    let mut card = div()
        .id("video-note-modal-card")
        .relative()
        .occlude()
        .overflow_hidden()
        .on_mouse_move(cx.listener(|this, ev, _window, cx| this.handle_glass_cursor_move(ev, cx)))
        .w(px(420.0))
        .p_5()
        .rounded(px(24.0))
        .shadow(AstraTheme::center_island_shadows())
        .flex()
        .flex_col()
        .items_center()
        .gap_4()
        .child(AstraTheme::glass_backdrop_layer(
            gpui::Corners::all(px(24.0)),
            AstraTheme::modal_glass_params(),
        ))
        .child(
            div()
                .w_full()
                .flex()
                .items_center()
                .justify_between()
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .child(
                            div()
                                .text_base()
                                .font_weight(FontWeight::BOLD)
                                .text_color(AstraTheme::text_primary())
                                .child("Видеокружок"),
                        )
                        .child(
                            div()
                                .px_2()
                                .py(px(2.0))
                                .rounded_full()
                                .bg(if is_recording {
                                    rgba(0xdc262638)
                                } else {
                                    AstraTheme::pill_idle()
                                })
                                .border_1()
                                .border_color(if is_recording {
                                    rgba(0xef444499)
                                } else {
                                    AstraTheme::divider()
                                })
                                .text_size(px(11.0))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(if is_recording {
                                    rgba(0xfca5a5ff)
                                } else {
                                    AstraTheme::text_secondary()
                                })
                                .child(timer_label),
                        ),
                )
                .child(
                    div()
                        .id("btn-close-video-note-modal")
                        .size(px(28.0))
                        .rounded_full()
                        .cursor_pointer()
                        .bg(AstraTheme::pill_idle())
                        .hover(|s| s.bg(AstraTheme::pill_hover()))
                        .flex()
                        .items_center()
                        .justify_center()
                        .text_xs()
                        .text_color(AstraTheme::text_primary())
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.close_video_note_modal(cx);
                        }))
                        .child("✕"),
                ),
        )
        .child(
            div()
                .relative()
                .size(px(260.0))
                .flex()
                .items_center()
                .justify_center()
                .child(
                    div()
                        .absolute()
                        .inset_0()
                        .child(render_circular_progress_ring(progress, is_recording)),
                )
                .child(preview_circle),
        )
        .child(
            div()
                .id("btn-toggle-video-view-once")
                .w_full()
                .h(px(32.0))
                .px_3()
                .rounded_full()
                .when(!snap.video_note_sending, |el| {
                    el.cursor_pointer()
                        .hover(|s| s.bg(AstraTheme::pill_hover()))
                        .on_click(cx.listener(|this, _, _, cx| {
                            if let AppScreen::Workspace(ref mut w) = this.screen {
                                w.media_notes.video_note_view_once =
                                    !w.media_notes.video_note_view_once;
                                cx.notify();
                            }
                        }))
                })
                .bg(if snap.video_note_view_once {
                    rgba(0xf9731638)
                } else {
                    AstraTheme::pill_idle()
                })
                .border_1()
                .border_color(if snap.video_note_view_once {
                    AstraTheme::accent_view_once()
                } else {
                    AstraTheme::divider()
                })
                .flex()
                .items_center()
                .justify_center()
                .text_xs()
                .font_weight(FontWeight::BOLD)
                .text_color(if snap.video_note_view_once {
                    rgba(0xfed7aaff)
                } else {
                    AstraTheme::text_secondary()
                })
                .child(if snap.video_note_view_once {
                    "🔥 Одноразовый кружок (вкл.)"
                } else {
                    "🔥 Одноразовый кружок (1×)"
                }),
        );

    if let Some(ref err_msg) = snap.video_note_error {
        card = card.child(
            div()
                .w_full()
                .min_w_0()
                .p_3()
                .rounded(px(14.0))
                .bg(AstraTheme::warn_soft_bg())
                .border_1()
                .border_color(AstraTheme::accent_tspu_warn())
                .text_xs()
                .text_color(AstraTheme::warn_text())
                .child(err_msg.clone()),
        );
    }

    let primary_btn = if snap.video_note_sending {
        div()
            .id("btn-video-note-primary")
            .flex_1()
            .min_w_0()
            .h(px(38.0))
            .px_3()
            .rounded(px(12.0))
            .bg(AstraTheme::pill_idle())
            .flex()
            .items_center()
            .justify_center()
            .text_xs()
            .font_weight(FontWeight::BOLD)
            .text_color(AstraTheme::text_secondary())
            .child("Отправка кружка...")
    } else if is_recording {
        div()
            .id("btn-video-note-primary")
            .flex_1()
            .min_w_0()
            .h(px(38.0))
            .px_3()
            .rounded(px(12.0))
            .cursor_pointer()
            .bg(rgba(0xdc2626ff))
            .hover(|s| s.bg(rgba(0xef4444ff)))
            .flex()
            .items_center()
            .justify_center()
            .text_xs()
            .font_weight(FontWeight::BOLD)
            .text_color(AstraTheme::text_primary())
            .on_click(cx.listener(|this, _, _, cx| {
                this.finish_and_send_video_note(cx);
            }))
            .child("⏹ Остановить и отправить")
    } else if snap.video_note_has_camera {
        div()
            .id("btn-video-note-primary")
            .flex_1()
            .min_w_0()
            .h(px(38.0))
            .px_3()
            .rounded(px(12.0))
            .cursor_pointer()
            .bg(AstraTheme::accent_primary())
            .hover(|s| s.bg(AstraTheme::accent_primary_hover()))
            .flex()
            .items_center()
            .justify_center()
            .text_xs()
            .font_weight(FontWeight::BOLD)
            .text_color(AstraTheme::text_primary())
            .on_click(cx.listener(|this, _, _, cx| {
                this.begin_video_note_recording(cx);
            }))
            .child("● Начать запись")
    } else {
        let mut retry = div()
            .id("btn-video-note-primary")
            .flex_1()
            .min_w_0()
            .h(px(38.0))
            .px_3()
            .rounded(px(12.0))
            .bg(if snap.video_note_initializing {
                AstraTheme::pill_idle()
            } else {
                AstraTheme::accent_primary()
            })
            .flex()
            .items_center()
            .justify_center()
            .text_xs()
            .font_weight(FontWeight::BOLD)
            .text_color(if snap.video_note_initializing {
                AstraTheme::text_secondary()
            } else {
                AstraTheme::text_primary()
            });
        if !snap.video_note_initializing {
            retry = retry
                .cursor_pointer()
                .hover(|s| s.bg(AstraTheme::accent_primary_hover()))
                .on_click(cx.listener(|this, _, _, cx| {
                    this.retry_video_note_camera(cx);
                }));
        }
        retry.child(if snap.video_note_initializing {
            "Подключение камеры..."
        } else {
            "🔄 Повторить камеру"
        })
    };

    card = card
        .child(
            div()
                .w_full()
                .flex()
                .items_center()
                .gap_2()
                .child(primary_btn)
                .child(
                    div()
                        .id("btn-cancel-video-note-modal")
                        .flex_shrink_0()
                        .h(px(38.0))
                        .px_4()
                        .rounded(px(12.0))
                        .cursor_pointer()
                        .bg(AstraTheme::pill_idle())
                        .hover(|s| s.bg(AstraTheme::pill_hover()))
                        .flex()
                        .items_center()
                        .justify_center()
                        .text_xs()
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(AstraTheme::text_secondary())
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.close_video_note_modal(cx);
                        }))
                        .child("Отмена"),
                ),
        )
        .child(
            div()
                .id("btn-pick-video-note-file")
                .w_full()
                .h(px(32.0))
                .px_3()
                .rounded(px(10.0))
                .when(!busy, |el| {
                    el.cursor_pointer()
                        .hover(|s| s.bg(AstraTheme::pill_hover()))
                })
                .bg(AstraTheme::input_recessed())
                .border_1()
                .border_color(AstraTheme::divider())
                .flex()
                .items_center()
                .justify_center()
                .text_size(px(11.0))
                .text_color(AstraTheme::text_secondary())
                .when(!busy, |el| {
                    el.on_click(cx.listener(|this, _, _, cx| {
                        this.pick_and_send_video_note_file(cx);
                    }))
                })
                .child(if snap.video_note_picking {
                    "Открытие выбора файла..."
                } else {
                    "📁 Выбрать готовый .mp4 / .mov с диска"
                }),
        );

    div()
        .id("video-note-modal-root")
        .absolute()
        .inset_0()
        .flex()
        .items_center()
        .justify_center()
        .child(
            div()
                .id("video-note-modal-backdrop")
                .absolute()
                .inset_0()
                .bg(AstraTheme::modal_backdrop())
                .on_mouse_move(
                    cx.listener(|this, ev, _window, cx| this.handle_glass_cursor_move(ev, cx)),
                )
                .on_click(cx.listener(|this, _, _, cx| {
                    this.close_video_note_modal(cx);
                })),
        )
        .child(card)
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rtc::voice_notes::VOICE_WAVEFORM_MIN_HEIGHT;

    #[test]
    fn voice_waveform_and_duration_survive_pcm_lru_eviction() {
        let mut state = MediaNotesUiState::default();
        let mut half_samples = vec![0.0f32; 24_000];
        for (i, sample) in half_samples[12_000..].iter_mut().enumerate() {
            *sample = 0.7 * ((i as f32) * 440.0 * std::f32::consts::TAU / 24_000.0).sin();
        }
        let target_pcm = Arc::new(MediaAudioPcm {
            sample_rate: 24_000,
            channels: 1,
            samples_f32: half_samples,
            duration_sec: 1.0,
        });
        state.insert_voice_audio("msg-0:url".to_string(), target_pcm);

        // Insert enough extra entries to force LRU eviction of "msg-0:url" from voice_cache
        for idx in 1..=(MAX_CACHED_VOICE_NOTES + 5) {
            let pcm = Arc::new(MediaAudioPcm {
                sample_rate: 24_000,
                channels: 1,
                samples_f32: vec![0.25; 2_400],
                duration_sec: 0.1,
            });
            state.insert_voice_audio(format!("msg-{idx}:url"), pcm);
        }

        assert!(
            !state.voice_cache.contains_key("msg-0:url"),
            "full PCM buffer should be evicted past MAX_CACHED_VOICE_NOTES"
        );
        let snap = state.snapshot();
        let wf = snap
            .voice_waveforms
            .get("msg-0:url")
            .expect("waveform must survive PCM eviction");
        assert_eq!(wf.len(), VOICE_WAVEFORM_BAR_COUNT);
        assert!(
            wf[..VOICE_WAVEFORM_BAR_COUNT / 2]
                .iter()
                .all(|&v| (v - VOICE_WAVEFORM_MIN_HEIGHT).abs() < 1e-6)
        );
        assert!(wf[VOICE_WAVEFORM_BAR_COUNT / 2..].iter().all(|&v| v > 0.85));
        assert_eq!(snap.voice_durations.get("msg-0:url").copied(), Some(1.0));
    }
}
