use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use futures_util::StreamExt;
use livekit::options::{AudioEncoding, TrackPublishOptions, VideoCodec, VideoEncoding};
use livekit::prelude::{
    ConnectionQuality, DisconnectReason, LocalAudioTrack, LocalParticipant, LocalTrack,
    LocalTrackPublication, RemoteParticipant, RemoteTrack, Room, RoomEvent, RoomOptions, TrackKind,
    TrackSid, TrackSource,
};
use livekit::track::LocalVideoTrack;
use livekit::webrtc::audio_frame::AudioFrame;
use livekit::webrtc::audio_source::RtcAudioSource;
use livekit::webrtc::audio_source::native::NativeAudioSource;
use livekit::webrtc::audio_stream::native::NativeAudioStream;
use livekit::webrtc::peer_connection_factory::{IceServer, IceTransportsType};
use livekit::webrtc::prelude::{AudioSourceOptions, VideoBuffer, VideoFormatType};
use livekit::webrtc::video_source::native::NativeVideoSource;
use livekit::webrtc::video_source::{RtcVideoSource, VideoResolution};
use livekit::webrtc::video_stream::native::NativeVideoStream;
use nnnoiseless::FRAME_SIZE as RNNOISE_FRAME_SIZE;
use parking_lot::{Mutex, RwLock};
use tokio::sync::{broadcast, mpsc, watch};

use crate::rtc::apm::{APM_FRAME_SAMPLES, ApmReverseRingBuffer, WebRtcApmProcessor};
use crate::rtc::audio::{
    AudioDevicesSnapshot, ParticipantAudioMixer, RnnoiseVadProcessor, VOICE_SAMPLE_RATE,
    VoiceDspAtomic, VoiceDspConfig, enumerate_audio_devices, is_recoverable_cpal_stream_failure,
    spawn_cpal_input_stream_with_error_cb, spawn_cpal_output_stream_with_error_cb,
    validate_cpal_output_device,
};
use crate::rtc::{
    AudioDeviceDirection, LOCAL_CAMERA_PREVIEW_IDENTITY, ScreenShareTarget, VideoTrackKind,
    VoiceConnectionState, VoiceEngine, VoiceEngineEvent, VoiceJoinConfig, VoiceParticipantView,
    bgra_to_render_image,
};

const LIVEKIT_SIGNAL_CONNECT_TIMEOUT: Duration = Duration::from_secs(6);
const LIVEKIT_ATTEMPT_TIMEOUT: Duration = Duration::from_secs(12);
const LIVEKIT_TOTAL_JOIN_TIMEOUT: Duration = Duration::from_secs(24);
const LIVEKIT_PUBLISH_MIC_TIMEOUT: Duration = Duration::from_secs(6);
const LIVEKIT_PUBLISH_VIDEO_TIMEOUT: Duration = Duration::from_secs(8);
const LIVEKIT_UNPUBLISH_TIMEOUT: Duration = Duration::from_secs(4);
const AUDIO_FALLBACK_RETRY_DELAY: Duration = Duration::from_millis(250);

const CAMERA_MAX_WIDTH: u32 = 1280;
const CAMERA_MAX_HEIGHT: u32 = 720;
const CAMERA_PREVIEW_MAX_WIDTH: u32 = 640;
const CAMERA_MAX_FPS: u32 = 30;
const CAMERA_MAX_BITRATE_BPS: u64 = 1_500_000;

#[derive(Debug, Clone)]
struct AudioStreamFailure {
    direction: AudioDeviceDirection,
    stream_id: u64,
    reason: String,
}

#[derive(Default)]
struct SessionActivationMeta {
    active_config: Option<VoiceJoinConfig>,
    mic_unavailable_reason: Option<String>,
    input_stream_id: u64,
    output_stream_id: u64,
    reconnect_timeouts: Option<(Duration, Duration, Duration)>,
    audio_fail_channel: Option<(
        mpsc::UnboundedSender<AudioStreamFailure>,
        mpsc::UnboundedReceiver<AudioStreamFailure>,
    )>,
}

struct ActiveSession {
    room: Option<Room>,
    room_id: String,
    local_identity: String,
    connected_token: String,
    active_config: Option<VoiceJoinConfig>,
    pending_refresh_config: Option<VoiceJoinConfig>,
    mic_publication: Option<LocalTrackPublication>,
    mic_unavailable_reason: Option<String>,
    camera_track_sid: Option<TrackSid>,
    camera_source: Option<NativeVideoSource>,
    camera_capture_stop: Option<Arc<AtomicBool>>,
    #[allow(dead_code)]
    camera_guard: Option<SendStreamGuard>,
    screen_track_sid: Option<TrackSid>,
    screen_audio_track_sid: Option<TrackSid>,
    screen_capture_stop: Option<Arc<AtomicBool>>,
    #[allow(dead_code)]
    screen_wgc_guard: Option<SendStreamGuard>,
    #[allow(dead_code)]
    screen_audio_guard: Option<SendStreamGuard>,
    #[allow(dead_code)]
    input_stream_handle: Option<SendStreamGuard>,
    #[allow(dead_code)]
    output_stream_handle: Option<SendStreamGuard>,
    input_stream_id: u64,
    output_stream_id: u64,
    audio_fail_tx: mpsc::UnboundedSender<AudioStreamFailure>,
    input_pcm_tx: Option<mpsc::Sender<[i16; APM_FRAME_SAMPLES]>>,
    stop_signal: Arc<AtomicBool>,
}

impl Drop for ActiveSession {
    fn drop(&mut self) {
        if let Some(flag) = self.camera_capture_stop.take() {
            flag.store(true, Ordering::SeqCst);
        }
        if let Some(flag) = self.screen_capture_stop.take() {
            flag.store(true, Ordering::SeqCst);
        }
        self.stop_signal.store(true, Ordering::SeqCst);
    }
}

/// Wrapper keeping a `cpal::Stream` or Win32 capture pump alive on a dedicated owner thread
/// and joining cleanly on drop so `ActiveSession` stays `Send + Sync` without leaking threads.
struct SendStreamGuard {
    stop_tx: Option<std::sync::mpsc::Sender<()>>,
    expected_stop: Option<Arc<AtomicBool>>,
    join_handle: Option<std::thread::JoinHandle<()>>,
}

impl Drop for SendStreamGuard {
    fn drop(&mut self) {
        if let Some(flag) = self.expected_stop.take() {
            flag.store(true, Ordering::SeqCst);
        }
        if let Some(tx) = self.stop_tx.take() {
            let _ = tx.send(());
        }
        if let Some(handle) = self.join_handle.take()
            && handle.thread().id() != std::thread::current().id()
        {
            let _ = handle.join();
        }
    }
}

fn format_mic_publish_error(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        "Не удалось опубликовать микрофон".to_string()
    } else if trimmed.starts_with("Таймаут") || trimmed.starts_with("Микрофон") {
        trimmed.to_string()
    } else {
        format!("Не удалось опубликовать микрофон: {trimmed}")
    }
}

fn should_attempt_token_refresh_reconnect(reason: DisconnectReason, has_fresh_token: bool) -> bool {
    if !has_fresh_token {
        return false;
    }
    !matches!(
        reason,
        DisconnectReason::ClientInitiated
            | DisconnectReason::DuplicateIdentity
            | DisconnectReason::ParticipantRemoved
            | DisconnectReason::RoomDeleted
            | DisconnectReason::RoomClosed
            | DisconnectReason::UserUnavailable
            | DisconnectReason::UserRejected
    )
}

fn audio_source_options_for(cfg: VoiceDspConfig) -> AudioSourceOptions {
    let cfg = cfg.sanitized();
    AudioSourceOptions {
        echo_cancellation: cfg.echo_cancellation,
        noise_suppression: cfg.noise_suppression && cfg.ns_strength_pct > 0,
        auto_gain_control: cfg.auto_gain_control,
    }
}

fn sync_remote_participant_tracks(entry: &mut VoiceParticipantView, p: &RemoteParticipant) {
    let mut audio_seen = false;
    let mut audio_muted = false;
    let mut has_video = false;
    let mut has_screen = false;
    for pub_track in p.track_publications().values() {
        if pub_track.source() == TrackSource::Microphone || pub_track.kind() == TrackKind::Audio {
            audio_seen = true;
            if pub_track.is_muted() {
                audio_muted = true;
            }
        } else if pub_track.source() == TrackSource::Screenshare {
            has_screen = !pub_track.is_muted();
        } else if pub_track.kind() == TrackKind::Video {
            has_video = !pub_track.is_muted();
        }
    }
    entry.is_muted = audio_seen && audio_muted;
    if entry.is_muted {
        entry.is_speaking = false;
    }
    entry.has_video = has_video;
    entry.has_screen = has_screen;
}

fn format_livekit_disconnect_reason(reason: DisconnectReason) -> String {
    match reason {
        DisconnectReason::DuplicateIdentity => {
            "Вы вошли в этот канал с другого устройства".to_string()
        }
        DisconnectReason::ParticipantRemoved => "Вас отключили от голосового канала".to_string(),
        DisconnectReason::RoomDeleted | DisconnectReason::RoomClosed => {
            "Голосовая комната закрыта".to_string()
        }
        DisconnectReason::ServerShutdown => "Голосовой сервер перезагружается".to_string(),
        _ => "Потеряно соединение с голосовым сервером".to_string(),
    }
}

/// Production LiveKit Rust SDK (`livekit 0.13` + `webrtc-sys` + `cpal` + `nnnoiseless` RNNoise/VAD)
/// voice and video/screen engine.
#[derive(Clone)]
pub struct LiveKitVoiceEngine {
    state: Arc<RwLock<VoiceConnectionState>>,
    participants: Arc<RwLock<HashMap<String, VoiceParticipantView>>>,
    mixer: ParticipantAudioMixer,
    reverse_ring: Arc<ApmReverseRingBuffer>,
    muted: Arc<AtomicBool>,
    dsp_config: Arc<VoiceDspAtomic>,
    active_audio_source: Arc<RwLock<Option<NativeAudioSource>>>,
    selected_input: Arc<RwLock<Option<String>>>,
    selected_output: Arc<RwLock<Option<String>>>,
    selected_camera: Arc<RwLock<Option<String>>>,
    session: Arc<tokio::sync::Mutex<Option<ActiveSession>>>,
    join_gen: Arc<AtomicU64>,
    stream_seq: Arc<AtomicU64>,
    gen_tx: Arc<watch::Sender<u64>>,
    events_tx: broadcast::Sender<VoiceEngineEvent>,
}

impl LiveKitVoiceEngine {
    pub fn new() -> Self {
        astra_core::net::tls::ensure_rustls_provider();
        let (events_tx, _) = broadcast::channel(128);
        let (gen_tx, _) = watch::channel(0u64);
        Self {
            state: Arc::new(RwLock::new(VoiceConnectionState::Disconnected)),
            participants: Arc::new(RwLock::new(HashMap::new())),
            mixer: ParticipantAudioMixer::new(),
            reverse_ring: Arc::new(ApmReverseRingBuffer::new()),
            muted: Arc::new(AtomicBool::new(false)),
            dsp_config: Arc::new(VoiceDspAtomic::new(VoiceDspConfig::default())),
            active_audio_source: Arc::new(RwLock::new(None)),
            selected_input: Arc::new(RwLock::new(None)),
            selected_output: Arc::new(RwLock::new(None)),
            selected_camera: Arc::new(RwLock::new(None)),
            session: Arc::new(tokio::sync::Mutex::new(None)),
            join_gen: Arc::new(AtomicU64::new(0)),
            stream_seq: Arc::new(AtomicU64::new(1)),
            gen_tx: Arc::new(gen_tx),
            events_tx,
        }
    }

    fn next_stream_id(&self) -> u64 {
        self.stream_seq.fetch_add(1, Ordering::Relaxed)
    }

    async fn connect_livekit_room(
        &self,
        config: &VoiceJoinConfig,
        my_gen: u64,
        gen_rx: &mut watch::Receiver<u64>,
        signal_timeout: Duration,
        attempt_timeout: Duration,
        total_timeout: Duration,
    ) -> Result<(Room, mpsc::UnboundedReceiver<RoomEvent>, u32), String> {
        let ice_servers = parse_ice_servers(&config.ice_servers_json);
        let raw_urls = if config.urls.is_empty() {
            vec![config.ws_url.clone()]
        } else {
            config.urls.clone()
        };
        let mut urls = Vec::new();
        for raw in raw_urls {
            let clean = raw.trim().trim_end_matches('/').to_string();
            if !clean.is_empty() && !urls.iter().any(|existing: &String| existing == &clean) {
                urls.push(clean);
            }
        }
        if urls.is_empty() {
            return Err("Сервер не вернул адрес LiveKit".to_string());
        }

        // Try ICE `All` first, then fall back to `Relay` (Coturn :3478/:5349) across mirror URLs.
        let transport_modes = if config.force_relay_ice {
            vec![IceTransportsType::Relay]
        } else {
            vec![IceTransportsType::All, IceTransportsType::Relay]
        };

        let mut connected_pair = None;
        let mut last_err = "no LiveKit URLs available".to_string();
        let mut attempts = 0usize;
        let mut timed_out = false;
        let connect_start = Instant::now();
        let overall_deadline = tokio::time::Instant::now() + total_timeout;

        'outer: for transport in transport_modes {
            for ws_url in &urls {
                if !self.is_generation_current(my_gen) {
                    return Err("Подключение отменено".into());
                }
                let remaining =
                    overall_deadline.saturating_duration_since(tokio::time::Instant::now());
                if remaining.is_zero() {
                    timed_out = true;
                    break 'outer;
                }
                attempts += 1;
                let per_attempt = remaining.min(attempt_timeout);

                let mut opts = RoomOptions::default();
                opts.auto_subscribe = true;
                opts.join_retries = 0;
                opts.connect_timeout = signal_timeout.min(per_attempt);
                opts.rtc_config.ice_servers = ice_servers.clone();
                opts.rtc_config.ice_transport_type = transport;

                let connect_res = tokio::select! {
                    biased;
                    _ = wait_generation_changed(gen_rx, my_gen) => {
                        return Err("Подключение отменено".into());
                    }
                    res = tokio::time::timeout(
                        per_attempt,
                        Room::connect(ws_url, &config.jwt_token, opts),
                    ) => res,
                };
                match connect_res {
                    Ok(Ok(pair)) => {
                        connected_pair = Some(pair);
                        break 'outer;
                    }
                    Ok(Err(err)) => {
                        let err_str = err.to_string();
                        tracing::warn!(ws_url, ?transport, %err, "LiveKit connect attempt failed");
                        last_err = err_str.clone();
                        if is_auth_rejection(&err_str) {
                            break 'outer;
                        }
                    }
                    Err(_elapsed) => {
                        timed_out = true;
                        tracing::warn!(ws_url, ?transport, "LiveKit connect attempt timed out");
                        last_err = format!("таймаут подключения к {ws_url}");
                    }
                }
            }
        }

        let Some((room, room_events)) = connected_pair else {
            return Err(format_livekit_connect_error(
                &last_err,
                timed_out,
                attempts,
                total_timeout,
            ));
        };

        if !self.is_generation_current(my_gen) {
            let _ = room.close().await;
            return Err("Подключение отменено".into());
        }

        let initial_ping_ms = (connect_start.elapsed().as_millis() as u32).clamp(4, 999);
        Ok((room, room_events, initial_ping_ms))
    }

    async fn publish_local_microphone(
        &self,
        room: &Room,
        opus_bitrate_bps: u32,
        start_muted: bool,
        my_gen: u64,
        gen_rx: &mut watch::Receiver<u64>,
    ) -> Result<
        (
            NativeAudioSource,
            Option<LocalTrackPublication>,
            Option<String>,
        ),
        String,
    > {
        let audio_source = NativeAudioSource::new(
            audio_source_options_for(self.dsp_config.load()),
            VOICE_SAMPLE_RATE,
            1,
            100,
        );
        let local_mic = LocalAudioTrack::create_audio_track(
            "mic",
            RtcAudioSource::Native(audio_source.clone()),
        );
        let pub_opts = TrackPublishOptions {
            source: TrackSource::Microphone,
            audio_encoding: Some(AudioEncoding {
                max_bitrate: u64::from(opus_bitrate_bps),
            }),
            dtx: true,
            red: true,
            ..Default::default()
        };
        let local_participant = room.local_participant();
        let pub_res = tokio::select! {
            biased;
            _ = wait_generation_changed(gen_rx, my_gen) => {
                return Err("Подключение отменено".into());
            }
            res = tokio::time::timeout(
                LIVEKIT_PUBLISH_MIC_TIMEOUT,
                local_participant.publish_track(LocalTrack::Audio(local_mic), pub_opts),
            ) => res,
        };
        let (mic_publication, mic_err) = match pub_res {
            Ok(Ok(pub_track)) => {
                if start_muted {
                    pub_track.mute();
                }
                (Some(pub_track), None)
            }
            Ok(Err(err)) => {
                let msg = format_mic_publish_error(&err.to_string());
                tracing::warn!(%err, "Failed to publish local microphone track");
                (None, Some(msg))
            }
            Err(_elapsed) => {
                let msg = "Таймаут публикации микрофона (6 с)".to_string();
                tracing::warn!("Timed out publishing local microphone track");
                (None, Some(msg))
            }
        };
        Ok((audio_source, mic_publication, mic_err))
    }

    fn seed_remote_participants(&self, room: &Room) {
        let mut map = self.participants.write();
        map.clear();
        for (_sid, p) in room.remote_participants() {
            let id = p.identity().to_string();
            let name = if p.name().is_empty() {
                id.clone()
            } else {
                p.name()
            };
            let mut view = VoiceParticipantView {
                identity: id.clone(),
                display_name: name,
                is_speaking: p.is_speaking(),
                is_muted: false,
                has_video: false,
                has_screen: false,
                volume: self.mixer.participant_volume(&id),
            };
            sync_remote_participant_tracks(&mut view, &p);
            map.insert(id, view);
        }
    }

    async fn join_room_with_timeouts(
        &self,
        config: VoiceJoinConfig,
        signal_timeout: Duration,
        attempt_timeout: Duration,
        total_timeout: Duration,
    ) -> Result<(), String> {
        astra_core::net::tls::ensure_rustls_provider();
        let my_gen = self.bump_generation();
        let mut gen_rx = self.gen_tx.subscribe();
        self.teardown_active_session().await;
        self.muted.store(config.start_muted, Ordering::SeqCst);
        self.mixer.set_deafened(false);
        self.participants.write().clear();
        self.mixer.clear();
        if !self.is_generation_current(my_gen) {
            return Err("Подключение отменено".into());
        }

        let connecting = VoiceConnectionState::Connecting {
            room_id: config.room_id.clone(),
        };
        *self.state.write() = connecting.clone();
        self.emit_event(VoiceEngineEvent::StateChanged(connecting));

        let (room, room_events, initial_ping_ms) = match self
            .connect_livekit_room(
                &config,
                my_gen,
                &mut gen_rx,
                signal_timeout,
                attempt_timeout,
                total_timeout,
            )
            .await
        {
            Ok(res) => res,
            Err(msg) => {
                if self.is_generation_current(my_gen) {
                    let failed = VoiceConnectionState::Failed(msg.clone());
                    *self.state.write() = failed.clone();
                    self.emit_event(VoiceEngineEvent::StateChanged(failed));
                }
                return Err(msg);
            }
        };

        let stop_signal = Arc::new(AtomicBool::new(false));
        self.seed_remote_participants(&room);

        let (audio_source, mic_publication, mut mic_unavailable_reason) = match self
            .publish_local_microphone(
                &room,
                config.opus_bitrate_bps,
                config.start_muted,
                my_gen,
                &mut gen_rx,
            )
            .await
        {
            Ok(res) => res,
            Err(cancel_err) => {
                let _ = room.close().await;
                return Err(cancel_err);
            }
        };

        if !self.is_generation_current(my_gen) {
            let _ = room.close().await;
            return Err("Подключение отменено".into());
        }

        self.reverse_ring.drain_discard();
        let (audio_fail_tx, audio_fail_rx) = mpsc::unbounded_channel::<AudioStreamFailure>();
        let (pcm_tx, mut pcm_rx) = mpsc::channel::<[i16; APM_FRAME_SAMPLES]>(32);
        let initial_in_name = self.selected_input.read().clone();
        let (input_guard, input_stream_id) = match self
            .start_input_device_thread_checked_for_name(
                initial_in_name,
                pcm_tx.clone(),
                true,
                Some(audio_fail_tx.clone()),
            )
            .await
        {
            Ok((guard, id, _resolved)) => (Some(guard), id),
            Err(err) => {
                tracing::warn!(%err, "cpal microphone stream unavailable");
                if mic_unavailable_reason.is_none() {
                    mic_unavailable_reason = Some(format!("Микрофон недоступен: {err}"));
                }
                (None, 0)
            }
        };
        let (output_guard, output_stream_id) =
            self.start_output_device_thread(true, Some(audio_fail_tx.clone()));
        let session_audio_source = audio_source.clone();
        *self.active_audio_source.write() = Some(session_audio_source.clone());

        // Pump captured 10 ms 48 kHz frames through WebRTC APM (AEC3 + AGC2 + HPF) -> RNNoise/Gate/EQ -> LiveKit
        let stop_mic = stop_signal.clone();
        let ev_tx_mic = self.events_tx.clone();
        let dsp_cfg_mic = self.dsp_config.clone();
        let muted_mic = self.muted.clone();
        let reverse_ring_mic = self.reverse_ring.clone();
        let active_audio_src_mic = self.active_audio_source.clone();
        tokio::spawn(async move {
            let mut prev_speaking = false;
            let mut apm = WebRtcApmProcessor::new();
            let mut rnnoise_vad = RnnoiseVadProcessor::new();
            let mut f32_frame = [0.0f32; RNNOISE_FRAME_SIZE];
            while !stop_mic.load(Ordering::Relaxed) {
                let Some(mut raw_frame) = pcm_rx.recv().await else {
                    break;
                };
                let cfg = dsp_cfg_mic.load();
                let is_muted = muted_mic.load(Ordering::Relaxed);
                apm.sync_config(cfg);
                // Always drain buffered speaker audio so AEC3 keeps adapting during mute/PTT pauses.
                apm.drain_reverse_ring(&reverse_ring_mic);

                let (pcm, speaking) = if is_muted {
                    rnnoise_vad.reset_speaking();
                    ([0i16; APM_FRAME_SAMPLES], false)
                } else {
                    if let Err(err) = apm.process_capture_frame(&mut raw_frame, cfg) {
                        tracing::warn!(%err, "WebRTC APM capture frame error");
                    }
                    for (dst, &s) in f32_frame.iter_mut().zip(raw_frame.iter()) {
                        *dst = f32::from(s) / 32_768.0;
                    }
                    rnnoise_vad.process_single_frame_with_dsp(&f32_frame, cfg)
                };

                if speaking != prev_speaking {
                    prev_speaking = speaking;
                    let _ = ev_tx_mic.send(VoiceEngineEvent::LocalSpeakingChanged(speaking));
                }
                let frame = AudioFrame {
                    data: Cow::Borrowed(&pcm),
                    sample_rate: VOICE_SAMPLE_RATE,
                    num_channels: 1,
                    samples_per_channel: APM_FRAME_SAMPLES as u32,
                };
                let live_src = active_audio_src_mic.read().clone();
                if let Some(src) = live_src {
                    let _ = src.capture_frame(&frame).await;
                }
            }
        });

        let room_id = config.room_id.clone();
        self.activate_session_and_spawn_events(
            Some(my_gen),
            Some(room),
            mic_publication,
            room_events,
            room_id,
            initial_ping_ms,
            input_guard,
            output_guard,
            Some(session_audio_source),
            Some(pcm_tx),
            stop_signal,
            SessionActivationMeta {
                active_config: Some(config),
                mic_unavailable_reason,
                input_stream_id,
                output_stream_id,
                reconnect_timeouts: None,
                audio_fail_channel: Some((audio_fail_tx, audio_fail_rx)),
            },
        )
        .await
    }

    fn bump_generation(&self) -> u64 {
        let next = self.join_gen.fetch_add(1, Ordering::SeqCst) + 1;
        let _ = self.gen_tx.send_replace(next);
        next
    }

    fn is_generation_current(&self, expected: u64) -> bool {
        self.join_gen.load(Ordering::Acquire) == expected
    }

    async fn teardown_active_session(&self) {
        *self.active_audio_source.write() = None;
        self.muted.store(false, Ordering::SeqCst);
        self.mixer.set_deafened(false);
        self.reverse_ring.drain_discard();
        let maybe_sess = self.session.lock().await.take();
        if let Some(mut sess) = maybe_sess {
            sess.stop_signal.store(true, Ordering::SeqCst);
            let cam_parts = detach_session_camera_parts(&mut sess);
            let screen_parts = detach_session_screen_share_parts(&mut sess);
            let in_guard = sess.input_stream_handle.take();
            let out_guard = sess.output_stream_handle.take();
            sess.input_pcm_tx = None;
            let room = sess.room.take();
            let room_id = sess.room_id.clone();

            finish_detached_camera_parts(cam_parts, &self.events_tx, false).await;
            finish_detached_screen_share_parts(screen_parts, false).await;
            if in_guard.is_some() || out_guard.is_some() {
                let _ = tokio::task::spawn_blocking(move || drop((in_guard, out_guard))).await;
            }
            if let Some(room) = room {
                let _ = room.close().await;
            }
            tracing::info!(room_id = %room_id, "Left LiveKit voice room");
        }
    }

    fn emit_event(&self, ev: VoiceEngineEvent) {
        let _ = self.events_tx.send(ev);
    }

    fn snapshot_participants(&self) -> Vec<VoiceParticipantView> {
        let mut list: Vec<VoiceParticipantView> =
            self.participants.read().values().cloned().collect();
        list.sort_by(|a, b| a.display_name.cmp(&b.display_name));
        list
    }

    fn start_output_device_thread(
        &self,
        allow_default_fallback: bool,
        fail_tx: Option<mpsc::UnboundedSender<AudioStreamFailure>>,
    ) -> (Option<SendStreamGuard>, u64) {
        let out_name = self.selected_output.read().clone();
        let mixer = self.mixer.clone();
        let reverse_ring = self.reverse_ring.clone();
        let stream_id = self.next_stream_id();
        let expected_stop = Arc::new(AtomicBool::new(false));
        let expected_stop_t = expected_stop.clone();
        let notified = Arc::new(AtomicBool::new(false));
        let notified_t = notified.clone();
        let fail_tx_t = fail_tx.clone();
        let (stop_tx, stop_rx) = std::sync::mpsc::channel();
        let spawned = std::thread::Builder::new()
            .name("astra-cpal-out".into())
            .spawn(move || {
                let err_expected = expected_stop_t.clone();
                let err_notified = notified_t.clone();
                let err_tx = fail_tx_t.clone();
                match spawn_cpal_output_stream_with_error_cb(
                    out_name.as_deref(),
                    mixer,
                    allow_default_fallback,
                    Some(reverse_ring),
                    move |err| {
                        if is_recoverable_cpal_stream_failure(err.kind())
                            && !err_expected.load(Ordering::Acquire)
                            && !err_notified.swap(true, Ordering::AcqRel)
                            && let Some(ref tx) = err_tx
                        {
                            let _ = tx.send(AudioStreamFailure {
                                direction: AudioDeviceDirection::Output,
                                stream_id,
                                reason: err.to_string(),
                            });
                        }
                    },
                ) {
                    Ok((_stream, _resolved)) => {
                        let _ = stop_rx.recv();
                        if !expected_stop_t.load(Ordering::Acquire)
                            && !notified_t.swap(true, Ordering::AcqRel)
                            && let Some(ref tx) = fail_tx_t
                        {
                            let _ = tx.send(AudioStreamFailure {
                                direction: AudioDeviceDirection::Output,
                                stream_id,
                                reason: "Поток вывода звука завершился неожиданно".into(),
                            });
                        }
                    }
                    Err(err) => {
                        tracing::warn!(%err, "cpal speaker stream unavailable");
                    }
                }
            });
        match spawned {
            Ok(handle) => (
                Some(SendStreamGuard {
                    stop_tx: Some(stop_tx),
                    expected_stop: Some(expected_stop),
                    join_handle: Some(handle),
                }),
                stream_id,
            ),
            Err(_) => (None, 0),
        }
    }

    async fn start_output_device_thread_checked_for_name(
        &self,
        out_name: Option<String>,
        allow_default_fallback: bool,
        fail_tx: Option<mpsc::UnboundedSender<AudioStreamFailure>>,
    ) -> Result<(SendStreamGuard, u64, String), String> {
        let mixer = self.mixer.clone();
        let reverse_ring = self.reverse_ring.clone();
        let stream_id = self.next_stream_id();
        let expected_stop = Arc::new(AtomicBool::new(false));
        let expected_stop_t = expected_stop.clone();
        let notified = Arc::new(AtomicBool::new(false));
        let notified_t = notified.clone();
        let fail_tx_t = fail_tx.clone();
        let (stop_tx, stop_rx) = std::sync::mpsc::channel();
        let (init_tx, init_rx) = tokio::sync::oneshot::channel();

        let spawned = std::thread::Builder::new()
            .name("astra-cpal-out".into())
            .spawn(move || {
                let err_expected = expected_stop_t.clone();
                let err_notified = notified_t.clone();
                let err_tx = fail_tx_t.clone();
                match spawn_cpal_output_stream_with_error_cb(
                    out_name.as_deref(),
                    mixer,
                    allow_default_fallback,
                    Some(reverse_ring),
                    move |err| {
                        if is_recoverable_cpal_stream_failure(err.kind())
                            && !err_expected.load(Ordering::Acquire)
                            && !err_notified.swap(true, Ordering::AcqRel)
                            && let Some(ref tx) = err_tx
                        {
                            let _ = tx.send(AudioStreamFailure {
                                direction: AudioDeviceDirection::Output,
                                stream_id,
                                reason: err.to_string(),
                            });
                        }
                    },
                ) {
                    Ok((_stream, resolved_name)) => {
                        let _ = init_tx.send(Ok(resolved_name));
                        let _ = stop_rx.recv();
                        if !expected_stop_t.load(Ordering::Acquire)
                            && !notified_t.swap(true, Ordering::AcqRel)
                            && let Some(ref tx) = fail_tx_t
                        {
                            let _ = tx.send(AudioStreamFailure {
                                direction: AudioDeviceDirection::Output,
                                stream_id,
                                reason: "Поток вывода звука завершился неожиданно".into(),
                            });
                        }
                    }
                    Err(err) => {
                        tracing::warn!(%err, "cpal speaker stream unavailable");
                        let _ = init_tx.send(Err(err));
                    }
                }
            });
        let handle = spawned.map_err(|e| format!("Не удалось создать поток аудиовыхода: {e}"))?;
        let mut guard = SendStreamGuard {
            stop_tx: Some(stop_tx),
            expected_stop: Some(expected_stop),
            join_handle: Some(handle),
        };
        match tokio::time::timeout(Duration::from_secs(3), init_rx).await {
            Ok(Ok(Ok(resolved_name))) => Ok((guard, stream_id, resolved_name)),
            Ok(Ok(Err(err))) => {
                let _ = tokio::task::spawn_blocking(move || drop(guard)).await;
                Err(err)
            }
            Ok(Err(_)) => {
                let _ = tokio::task::spawn_blocking(move || drop(guard)).await;
                Err("Поток аудиовыхода завершился неожиданно".into())
            }
            Err(_) => {
                if let Some(flag) = guard.expected_stop.take() {
                    flag.store(true, Ordering::SeqCst);
                }
                if let Some(tx) = guard.stop_tx.take() {
                    let _ = tx.send(());
                }
                guard.join_handle = None;
                Err("Таймаут инициализации динамиков (3 с)".into())
            }
        }
    }

    async fn start_input_device_thread_checked_for_name(
        &self,
        in_name: Option<String>,
        pcm_tx: mpsc::Sender<[i16; APM_FRAME_SAMPLES]>,
        allow_default_fallback: bool,
        fail_tx: Option<mpsc::UnboundedSender<AudioStreamFailure>>,
    ) -> Result<(SendStreamGuard, u64, String), String> {
        let stream_id = self.next_stream_id();
        let expected_stop = Arc::new(AtomicBool::new(false));
        let expected_stop_t = expected_stop.clone();
        let notified = Arc::new(AtomicBool::new(false));
        let notified_t = notified.clone();
        let fail_tx_t = fail_tx.clone();
        let (stop_tx, stop_rx) = std::sync::mpsc::channel();
        let (init_tx, init_rx) = tokio::sync::oneshot::channel();

        let spawned = std::thread::Builder::new()
            .name("astra-cpal-in".into())
            .spawn(move || {
                let err_expected = expected_stop_t.clone();
                let err_notified = notified_t.clone();
                let err_tx = fail_tx_t.clone();
                match spawn_cpal_input_stream_with_error_cb(
                    in_name.as_deref(),
                    allow_default_fallback,
                    move |frame| {
                        let _ = pcm_tx.try_send(frame);
                    },
                    move |err| {
                        if is_recoverable_cpal_stream_failure(err.kind())
                            && !err_expected.load(Ordering::Acquire)
                            && !err_notified.swap(true, Ordering::AcqRel)
                            && let Some(ref tx) = err_tx
                        {
                            let _ = tx.send(AudioStreamFailure {
                                direction: AudioDeviceDirection::Input,
                                stream_id,
                                reason: err.to_string(),
                            });
                        }
                    },
                ) {
                    Ok((_stream, resolved_name)) => {
                        let _ = init_tx.send(Ok(resolved_name));
                        let _ = stop_rx.recv();
                        if !expected_stop_t.load(Ordering::Acquire)
                            && !notified_t.swap(true, Ordering::AcqRel)
                            && let Some(ref tx) = fail_tx_t
                        {
                            let _ = tx.send(AudioStreamFailure {
                                direction: AudioDeviceDirection::Input,
                                stream_id,
                                reason: "Поток захвата микрофона завершился неожиданно".into(),
                            });
                        }
                    }
                    Err(err) => {
                        tracing::warn!(%err, "cpal microphone stream unavailable");
                        let _ = init_tx.send(Err(err));
                    }
                }
            });
        let handle = spawned.map_err(|e| format!("failed to spawn microphone thread: {e}"))?;
        let mut guard = SendStreamGuard {
            stop_tx: Some(stop_tx),
            expected_stop: Some(expected_stop),
            join_handle: Some(handle),
        };
        match tokio::time::timeout(Duration::from_secs(3), init_rx).await {
            Ok(Ok(Ok(resolved_name))) => Ok((guard, stream_id, resolved_name)),
            Ok(Ok(Err(err))) => {
                let _ = tokio::task::spawn_blocking(move || drop(guard)).await;
                Err(err)
            }
            Ok(Err(_)) => {
                let _ = tokio::task::spawn_blocking(move || drop(guard)).await;
                Err("Поток захвата микрофона завершился неожиданно".into())
            }
            Err(_) => {
                if let Some(flag) = guard.expected_stop.take() {
                    flag.store(true, Ordering::SeqCst);
                }
                if let Some(tx) = guard.stop_tx.take() {
                    let _ = tx.send(());
                }
                guard.join_handle = None;
                Err("Таймаут инициализации микрофона (3 с)".into())
            }
        }
    }

    async fn handle_audio_stream_failure(
        &self,
        failure: AudioStreamFailure,
        session_stop: &Arc<AtomicBool>,
    ) {
        let (old_guard, pcm_tx, fail_tx, has_mic_pub, previous_device) = {
            let mut guard = self.session.lock().await;
            let Some(ref mut sess) = *guard else {
                return;
            };
            if !Arc::ptr_eq(&sess.stop_signal, session_stop) || session_stop.load(Ordering::Relaxed)
            {
                return;
            }
            let current_id = match failure.direction {
                AudioDeviceDirection::Input => &mut sess.input_stream_id,
                AudioDeviceDirection::Output => &mut sess.output_stream_id,
            };
            if failure.stream_id == 0 || *current_id != failure.stream_id {
                return;
            }
            *current_id = 0;
            let (old_guard, previous_device) = match failure.direction {
                AudioDeviceDirection::Input => (
                    sess.input_stream_handle.take(),
                    self.selected_input.read().clone(),
                ),
                AudioDeviceDirection::Output => (
                    sess.output_stream_handle.take(),
                    self.selected_output.read().clone(),
                ),
            };
            (
                old_guard,
                sess.input_pcm_tx.clone(),
                sess.audio_fail_tx.clone(),
                sess.mic_publication.is_some(),
                previous_device,
            )
        };

        if let Some(g) = old_guard {
            let _ = tokio::task::spawn_blocking(move || drop(g)).await;
        }
        match failure.direction {
            AudioDeviceDirection::Input => *self.selected_input.write() = None,
            AudioDeviceDirection::Output => *self.selected_output.write() = None,
        }

        let mut restart_res: Result<(SendStreamGuard, u64, String), String> = Err(String::new());
        for attempt in 0..2 {
            if session_stop.load(Ordering::Relaxed) {
                return;
            }
            restart_res = match failure.direction {
                AudioDeviceDirection::Input => {
                    if let Some(tx) = pcm_tx.clone() {
                        self.start_input_device_thread_checked_for_name(
                            None,
                            tx,
                            true,
                            Some(fail_tx.clone()),
                        )
                        .await
                    } else {
                        Err("Буфер захвата микрофона не инициализирован".into())
                    }
                }
                AudioDeviceDirection::Output => {
                    self.start_output_device_thread_checked_for_name(
                        None,
                        true,
                        Some(fail_tx.clone()),
                    )
                    .await
                }
            };
            if restart_res.is_ok() || attempt > 0 || session_stop.load(Ordering::Relaxed) {
                break;
            }
            tokio::time::sleep(AUDIO_FALLBACK_RETRY_DELAY).await;
        }

        let mut mic_cleared_emit = false;
        let mut mic_failed_emit: Option<String> = None;
        let fallback_event = {
            let mut guard = self.session.lock().await;
            let Some(ref mut sess) = *guard else {
                drop(guard);
                if let Ok((new_guard, _, _)) = restart_res {
                    let _ = tokio::task::spawn_blocking(move || drop(new_guard)).await;
                }
                return;
            };
            let current_id = match failure.direction {
                AudioDeviceDirection::Input => sess.input_stream_id,
                AudioDeviceDirection::Output => sess.output_stream_id,
            };
            if !Arc::ptr_eq(&sess.stop_signal, session_stop)
                || session_stop.load(Ordering::Relaxed)
                || current_id != 0
            {
                drop(guard);
                if let Ok((new_guard, _, _)) = restart_res {
                    let _ = tokio::task::spawn_blocking(move || drop(new_guard)).await;
                }
                return;
            }

            match restart_res {
                Ok((new_guard, new_id, resolved_name)) => {
                    match failure.direction {
                        AudioDeviceDirection::Input => {
                            sess.input_stream_handle = Some(new_guard);
                            sess.input_stream_id = new_id;
                            if has_mic_pub && sess.mic_unavailable_reason.take().is_some() {
                                mic_cleared_emit = true;
                            }
                        }
                        AudioDeviceDirection::Output => {
                            sess.output_stream_handle = Some(new_guard);
                            sess.output_stream_id = new_id;
                        }
                    }
                    VoiceEngineEvent::AudioDeviceFallback {
                        direction: failure.direction,
                        previous_device,
                        new_device: Some(resolved_name),
                        reason: failure.reason,
                    }
                }
                Err(fallback_err) => {
                    if failure.direction == AudioDeviceDirection::Input {
                        let msg = "Микрофон отключён — доступное устройство не найдено".to_string();
                        sess.mic_unavailable_reason = Some(msg.clone());
                        mic_failed_emit = Some(msg);
                    }
                    VoiceEngineEvent::AudioDeviceFallback {
                        direction: failure.direction,
                        previous_device,
                        new_device: None,
                        reason: format!("{} ({fallback_err})", failure.reason),
                    }
                }
            }
        };

        self.emit_event(fallback_event);
        if mic_cleared_emit {
            self.emit_event(VoiceEngineEvent::MicrophoneStatusChanged {
                unavailable_reason: None,
            });
        } else if let Some(msg) = mic_failed_emit {
            self.emit_event(VoiceEngineEvent::MicrophoneStatusChanged {
                unavailable_reason: Some(msg),
            });
        }
    }

    async fn reconnect_room_with_fresh_config(
        &self,
        expected_gen: Option<u64>,
        stop_ev: &Arc<AtomicBool>,
        mut fresh_cfg: VoiceJoinConfig,
        signal_timeout: Duration,
        attempt_timeout: Duration,
        total_timeout: Duration,
    ) -> Result<mpsc::UnboundedReceiver<RoomEvent>, String> {
        if stop_ev.load(Ordering::Relaxed) {
            return Err("Подключение отменено".into());
        }
        let watch_gen = expected_gen.unwrap_or_else(|| self.join_gen.load(Ordering::Acquire));
        let mut gen_rx = self.gen_tx.subscribe();
        let (new_room, new_events, ping_ms) = self
            .connect_livekit_room(
                &fresh_cfg,
                watch_gen,
                &mut gen_rx,
                signal_timeout,
                attempt_timeout,
                total_timeout,
            )
            .await?;

        if stop_ev.load(Ordering::Relaxed) {
            let _ = new_room.close().await;
            return Err("Подключение отменено".into());
        }

        let current_muted = self.muted.load(Ordering::Relaxed);
        fresh_cfg.start_muted = current_muted;
        let (new_audio_src, new_mic_pub, mut new_mic_err) = match self
            .publish_local_microphone(
                &new_room,
                fresh_cfg.opus_bitrate_bps,
                current_muted,
                watch_gen,
                &mut gen_rx,
            )
            .await
        {
            Ok(res) => res,
            Err(cancel_err) => {
                let _ = new_room.close().await;
                return Err(cancel_err);
            }
        };

        let connected_state_out = {
            let mut guard = self.session.lock().await;
            let Some(ref mut sess) = *guard else {
                drop(guard);
                let _ = new_room.close().await;
                return Err("Подключение отменено".into());
            };
            if !Arc::ptr_eq(&sess.stop_signal, stop_ev) || stop_ev.load(Ordering::Relaxed) {
                drop(guard);
                let _ = new_room.close().await;
                return Err("Подключение отменено".into());
            }

            if new_mic_err.is_none() && sess.input_stream_handle.is_none() {
                new_mic_err = Some("Локальный поток микрофона недоступен".to_string());
            }

            self.seed_remote_participants(&new_room);
            *self.active_audio_source.write() = Some(new_audio_src);
            sess.room = Some(new_room);
            sess.mic_publication = new_mic_pub;
            sess.connected_token = fresh_cfg.jwt_token.clone();
            sess.active_config = Some(fresh_cfg);
            sess.mic_unavailable_reason = new_mic_err.clone();

            let next_connected = VoiceConnectionState::Connected {
                room_id: sess.room_id.clone(),
                muted: self.muted.load(Ordering::Relaxed),
                deafened: self.mixer.is_deafened(),
                camera_on: false,
                screen_share_on: false,
                noise_suppression: self.dsp_config.load().noise_suppression,
                ping_ms,
            };
            *self.state.write() = next_connected.clone();
            next_connected
        };

        self.emit_event(VoiceEngineEvent::StateChanged(connected_state_out));
        self.emit_event(VoiceEngineEvent::ParticipantsChanged(
            self.snapshot_participants(),
        ));
        self.emit_event(VoiceEngineEvent::MicrophoneStatusChanged {
            unavailable_reason: new_mic_err,
        });
        tracing::info!("LiveKit room reconnected seamlessly using refreshed JWT");
        Ok(new_events)
    }

    #[allow(clippy::too_many_arguments)]
    async fn activate_session_and_spawn_events(
        &self,
        expected_gen: Option<u64>,
        mut room: Option<Room>,
        mic_publication: Option<LocalTrackPublication>,
        mut room_events: mpsc::UnboundedReceiver<RoomEvent>,
        room_id: String,
        initial_ping_ms: u32,
        input_guard: Option<SendStreamGuard>,
        output_guard: Option<SendStreamGuard>,
        audio_source: Option<NativeAudioSource>,
        input_pcm_tx: Option<mpsc::Sender<[i16; APM_FRAME_SAMPLES]>>,
        stop_signal: Arc<AtomicBool>,
        mut meta: SessionActivationMeta,
    ) -> Result<(), String> {
        let (audio_fail_tx, mut audio_fail_rx) = meta
            .audio_fail_channel
            .take()
            .unwrap_or_else(mpsc::unbounded_channel);
        let (rc_sig_timeout, rc_att_timeout, rc_tot_timeout) = meta.reconnect_timeouts.unwrap_or((
            LIVEKIT_SIGNAL_CONNECT_TIMEOUT,
            LIVEKIT_ATTEMPT_TIMEOUT,
            LIVEKIT_TOTAL_JOIN_TIMEOUT,
        ));
        let mic_unavailable_on_join = meta.mic_unavailable_reason.take();

        let connected_state = VoiceConnectionState::Connected {
            room_id: room_id.clone(),
            muted: self.muted.load(Ordering::Relaxed),
            deafened: self.mixer.is_deafened(),
            camera_on: false,
            screen_share_on: false,
            noise_suppression: self.dsp_config.load().noise_suppression,
            ping_ms: initial_ping_ms,
        };

        let local_identity = room
            .as_ref()
            .map(|r| r.local_participant().identity().to_string())
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| LOCAL_CAMERA_PREVIEW_IDENTITY.to_string());
        let connected_token = meta
            .active_config
            .as_ref()
            .map(|c| c.jwt_token.clone())
            .unwrap_or_default();

        // Commit `ActiveSession` and `Connected` state strictly BEFORE spawning the RoomEvent loop
        // so an immediate `RoomEvent::Disconnected` always finds the session and tears it down.
        let prev_session_to_close = {
            let mut guard = self.session.lock().await;
            if let Some(gen_id) = expected_gen
                && !self.is_generation_current(gen_id)
            {
                drop(guard);
                stop_signal.store(true, Ordering::SeqCst);
                if input_guard.is_some() || output_guard.is_some() {
                    let _ = tokio::task::spawn_blocking(move || drop((input_guard, output_guard)))
                        .await;
                }
                if let Some(r) = room.take() {
                    let _ = r.close().await;
                }
                return Err("Подключение отменено".into());
            }
            let prev = guard.take();
            *self.active_audio_source.write() = audio_source;
            *self.state.write() = connected_state.clone();
            *guard = Some(ActiveSession {
                room,
                room_id,
                local_identity,
                connected_token,
                active_config: meta.active_config,
                pending_refresh_config: None,
                mic_publication,
                mic_unavailable_reason: mic_unavailable_on_join.clone(),
                camera_track_sid: None,
                camera_source: None,
                camera_capture_stop: None,
                camera_guard: None,
                screen_track_sid: None,
                screen_audio_track_sid: None,
                screen_capture_stop: None,
                screen_wgc_guard: None,
                screen_audio_guard: None,
                input_stream_handle: input_guard,
                output_stream_handle: output_guard,
                input_stream_id: meta.input_stream_id,
                output_stream_id: meta.output_stream_id,
                audio_fail_tx,
                input_pcm_tx,
                stop_signal: stop_signal.clone(),
            });
            prev
        };
        if let Some(mut old) = prev_session_to_close {
            old.stop_signal.store(true, Ordering::SeqCst);
            let cam_parts = detach_session_camera_parts(&mut old);
            let screen_parts = detach_session_screen_share_parts(&mut old);
            let in_guard = old.input_stream_handle.take();
            let out_guard = old.output_stream_handle.take();
            old.input_pcm_tx = None;
            let prev_room = old.room.take();
            finish_detached_camera_parts(cam_parts, &self.events_tx, false).await;
            finish_detached_screen_share_parts(screen_parts, false).await;
            if in_guard.is_some() || out_guard.is_some() {
                let _ = tokio::task::spawn_blocking(move || drop((in_guard, out_guard))).await;
            }
            if let Some(prev_room) = prev_room {
                let _ = prev_room.close().await;
            }
        }

        self.emit_event(VoiceEngineEvent::StateChanged(connected_state));
        self.emit_event(VoiceEngineEvent::ParticipantsChanged(
            self.snapshot_participants(),
        ));
        if let Some(reason) = mic_unavailable_on_join {
            self.emit_event(VoiceEngineEvent::MicrophoneStatusChanged {
                unavailable_reason: Some(reason),
            });
        }

        let engine_audio_watch = self.clone();
        let stop_audio_watch = stop_signal.clone();
        tokio::spawn(async move {
            while let Some(failure) = audio_fail_rx.recv().await {
                if stop_audio_watch.load(Ordering::Relaxed) {
                    break;
                }
                engine_audio_watch
                    .handle_audio_stream_failure(failure, &stop_audio_watch)
                    .await;
            }
        });

        // RoomEvent consumer loop (ActiveSpeakers, TrackSubscribed Audio/Video, Mute, Reconnecting, Participants, TokenRefreshed)
        let engine_ref = self.clone();
        let stop_ev = stop_signal;
        let parts_ref = self.participants.clone();
        let mixer_ref = self.mixer.clone();
        let muted_ref = self.muted.clone();
        let state_ref = self.state.clone();
        let active_audio_source_ref = self.active_audio_source.clone();
        let session_ref = self.session.clone();
        let ev_tx = self.events_tx.clone();
        type ActiveVideoStoppers = Arc<Mutex<HashMap<(String, VideoTrackKind), Arc<AtomicBool>>>>;
        let active_video_stoppers: ActiveVideoStoppers = Arc::new(Mutex::new(HashMap::new()));

        tokio::spawn(async move {
            let mut unexpected_disconnect = false;
            let mut disconnect_reason: Option<String> = None;
            while let Some(event) = room_events.recv().await {
                if stop_ev.load(Ordering::Relaxed) {
                    break;
                }
                match event {
                    RoomEvent::ParticipantConnected(p) => {
                        let id = p.identity().to_string();
                        let name = if p.name().is_empty() {
                            id.clone()
                        } else {
                            p.name()
                        };
                        let mut view = VoiceParticipantView {
                            identity: id.clone(),
                            display_name: name,
                            is_speaking: false,
                            is_muted: false,
                            has_video: false,
                            has_screen: false,
                            volume: mixer_ref.participant_volume(&id),
                        };
                        sync_remote_participant_tracks(&mut view, &p);
                        parts_ref.write().insert(id, view);
                        let mut list: Vec<_> = parts_ref.read().values().cloned().collect();
                        list.sort_by(|a, b| a.display_name.cmp(&b.display_name));
                        let _ = ev_tx.send(VoiceEngineEvent::ParticipantsChanged(list));
                    }
                    RoomEvent::ParticipantDisconnected(p) => {
                        let id = p.identity().to_string();
                        parts_ref.write().remove(&id);
                        mixer_ref.remove_participant(&id);
                        // Stop & clean any active video/screen renderers for the departing peer.
                        let removed: Vec<(String, VideoTrackKind, Arc<AtomicBool>)> = {
                            let mut map = active_video_stoppers.lock();
                            let keys: Vec<(String, VideoTrackKind)> =
                                map.keys().filter(|(pid, _)| pid == &id).cloned().collect();
                            keys.into_iter()
                                .filter_map(|k| map.remove(&k).map(|f| (k.0, k.1, f)))
                                .collect()
                        };
                        for (pid, kind, flag) in removed {
                            flag.store(true, Ordering::SeqCst);
                            let _ = ev_tx.send(VoiceEngineEvent::VideoTrackClosed {
                                identity: pid,
                                kind,
                            });
                        }
                        let list: Vec<_> = parts_ref.read().values().cloned().collect();
                        let _ = ev_tx.send(VoiceEngineEvent::ParticipantsChanged(list));
                    }
                    RoomEvent::ActiveSpeakersChanged { speakers } => {
                        let speaker_ids: Vec<String> =
                            speakers.iter().map(|s| s.identity().to_string()).collect();
                        {
                            let mut map = parts_ref.write();
                            for p in map.values_mut() {
                                p.is_speaking = speaker_ids.iter().any(|s| s == &p.identity);
                            }
                        }
                        let _ = ev_tx.send(VoiceEngineEvent::ActiveSpeakersChanged(speaker_ids));
                        let list: Vec<_> = parts_ref.read().values().cloned().collect();
                        let _ = ev_tx.send(VoiceEngineEvent::ParticipantsChanged(list));
                    }
                    RoomEvent::ConnectionQualityChanged { quality, .. } => {
                        let est_ping = match quality {
                            ConnectionQuality::Excellent => 28,
                            ConnectionQuality::Good => 65,
                            ConnectionQuality::Poor => 180,
                            ConnectionQuality::Lost => 999,
                        };
                        let _ = ev_tx.send(VoiceEngineEvent::PingUpdated(est_ping));
                    }
                    RoomEvent::TrackSubscribed {
                        track,
                        publication,
                        participant,
                    } => {
                        let identity = participant.identity().to_string();
                        match track {
                            RemoteTrack::Audio(audio_track) => {
                                {
                                    let mut map = parts_ref.write();
                                    if let Some(entry) = map.get_mut(&identity) {
                                        entry.is_muted = publication.is_muted();
                                        if entry.is_muted {
                                            entry.is_speaking = false;
                                        }
                                    }
                                }
                                let mut list: Vec<_> = parts_ref.read().values().cloned().collect();
                                list.sort_by(|a, b| a.display_name.cmp(&b.display_name));
                                let _ = ev_tx.send(VoiceEngineEvent::ParticipantsChanged(list));

                                let track_sid = publication.sid().to_string();
                                let mut stream = NativeAudioStream::new(
                                    audio_track.rtc_track(),
                                    VOICE_SAMPLE_RATE as i32,
                                    1,
                                );
                                let mx = mixer_ref.clone();
                                let stop_a = stop_ev.clone();
                                tokio::spawn(async move {
                                    while !stop_a.load(Ordering::Relaxed) {
                                        let Some(frame) = stream.next().await else {
                                            break;
                                        };
                                        mx.push_track_mono_i16(&track_sid, &identity, &frame.data);
                                    }
                                    mx.remove_track(&track_sid);
                                });
                            }
                            RemoteTrack::Video(video_track) => {
                                let kind = match publication.source() {
                                    TrackSource::Screenshare => VideoTrackKind::ScreenShare,
                                    _ => VideoTrackKind::Camera,
                                };
                                {
                                    let mut map = parts_ref.write();
                                    if let Some(entry) = map.get_mut(&identity) {
                                        if kind == VideoTrackKind::ScreenShare {
                                            entry.has_screen = true;
                                        } else {
                                            entry.has_video = true;
                                        }
                                    }
                                }
                                let tile_stop = Arc::new(AtomicBool::new(false));
                                if let Some(old) = active_video_stoppers
                                    .lock()
                                    .insert((identity.clone(), kind), tile_stop.clone())
                                {
                                    old.store(true, Ordering::SeqCst);
                                }

                                let mut vstream = NativeVideoStream::new(video_track.rtc_track());
                                let tx_v = ev_tx.clone();
                                let stop_v = stop_ev.clone();
                                tokio::spawn(async move {
                                    let mut last_emit = Instant::now() - Duration::from_secs(1);
                                    while !stop_v.load(Ordering::Relaxed)
                                        && !tile_stop.load(Ordering::Relaxed)
                                    {
                                        let Some(frame) = vstream.next().await else {
                                            break;
                                        };
                                        // Cap GPU upload cadence at ~30 FPS
                                        if last_emit.elapsed() < Duration::from_millis(33) {
                                            continue;
                                        }
                                        last_emit = Instant::now();

                                        if let Some((dst_w, dst_h, bgra)) =
                                            decode_video_buffer_to_gpui_bgra(
                                                frame.buffer.as_ref(),
                                                1280,
                                            )
                                            && let Some(render_img) =
                                                bgra_to_render_image(dst_w, dst_h, bgra)
                                        {
                                            let _ = tx_v.send(VoiceEngineEvent::VideoFrameReady {
                                                identity: identity.clone(),
                                                kind,
                                                frame: render_img,
                                            });
                                        }
                                    }
                                    let _ = tx_v.send(VoiceEngineEvent::VideoTrackClosed {
                                        identity,
                                        kind,
                                    });
                                });
                            }
                        }
                    }
                    RoomEvent::TrackUnsubscribed {
                        track,
                        publication,
                        participant,
                    } => match track {
                        RemoteTrack::Audio(_) => {
                            mixer_ref.remove_track(&publication.sid().to_string());
                        }
                        RemoteTrack::Video(_) => {
                            let identity = participant.identity().to_string();
                            let kind = match publication.source() {
                                TrackSource::Screenshare => VideoTrackKind::ScreenShare,
                                _ => VideoTrackKind::Camera,
                            };
                            if let Some(flag) = active_video_stoppers
                                .lock()
                                .remove(&(identity.clone(), kind))
                            {
                                flag.store(true, Ordering::SeqCst);
                            }
                            {
                                let mut map = parts_ref.write();
                                if let Some(entry) = map.get_mut(&identity) {
                                    if kind == VideoTrackKind::ScreenShare {
                                        entry.has_screen = false;
                                    } else {
                                        entry.has_video = false;
                                    }
                                }
                            }
                            let _ =
                                ev_tx.send(VoiceEngineEvent::VideoTrackClosed { identity, kind });
                        }
                    },
                    RoomEvent::TrackMuted {
                        participant,
                        publication,
                    }
                    | RoomEvent::TrackUnmuted {
                        participant,
                        publication,
                    } => {
                        let is_muted = publication.is_muted();
                        if publication.source() == TrackSource::Microphone
                            || publication.kind() == TrackKind::Audio
                        {
                            let identity = participant.identity().to_string();
                            let changed = {
                                let mut map = parts_ref.write();
                                if let Some(entry) = map.get_mut(&identity) {
                                    let diff = entry.is_muted != is_muted;
                                    entry.is_muted = is_muted;
                                    if is_muted {
                                        entry.is_speaking = false;
                                    }
                                    diff
                                } else {
                                    false
                                }
                            };
                            if changed {
                                let mut list: Vec<_> = parts_ref.read().values().cloned().collect();
                                list.sort_by(|a, b| a.display_name.cmp(&b.display_name));
                                let _ = ev_tx.send(VoiceEngineEvent::ParticipantsChanged(list));
                            }
                        }
                    }
                    RoomEvent::TokenRefreshed { token } => {
                        let mut guard = session_ref.lock().await;
                        if let Some(ref mut sess) = *guard
                            && Arc::ptr_eq(&sess.stop_signal, &stop_ev)
                        {
                            sess.connected_token = token.clone();
                            if sess
                                .pending_refresh_config
                                .as_ref()
                                .is_some_and(|c| c.jwt_token == token)
                            {
                                sess.pending_refresh_config = None;
                            }
                            if sess.pending_refresh_config.is_none()
                                && let Some(ref mut cfg) = sess.active_config
                            {
                                cfg.jwt_token = token;
                            }
                            tracing::info!(
                                room_id = %sess.room_id,
                                "LiveKit SFU refreshed signaling token in-place"
                            );
                        }
                    }
                    RoomEvent::Reconnecting => {
                        let next = {
                            let mut st = state_ref.write();
                            if let VoiceConnectionState::Connected {
                                ref room_id,
                                muted,
                                deafened,
                                camera_on,
                                screen_share_on,
                                noise_suppression,
                                ..
                            } = *st
                            {
                                let reconnecting = VoiceConnectionState::Reconnecting {
                                    room_id: room_id.clone(),
                                    muted,
                                    deafened,
                                    camera_on,
                                    screen_share_on,
                                    noise_suppression,
                                };
                                *st = reconnecting.clone();
                                Some(reconnecting)
                            } else {
                                None
                            }
                        };
                        if let Some(next_st) = next {
                            let _ = ev_tx.send(VoiceEngineEvent::StateChanged(next_st));
                        }
                    }
                    RoomEvent::Reconnected => {
                        let next = {
                            let mut st = state_ref.write();
                            if let VoiceConnectionState::Reconnecting {
                                ref room_id,
                                muted,
                                deafened,
                                camera_on,
                                screen_share_on,
                                noise_suppression,
                            } = *st
                            {
                                let connected = VoiceConnectionState::Connected {
                                    room_id: room_id.clone(),
                                    muted,
                                    deafened,
                                    camera_on,
                                    screen_share_on,
                                    noise_suppression,
                                    ping_ms: 0,
                                };
                                *st = connected.clone();
                                Some(connected)
                            } else {
                                None
                            }
                        };
                        if let Some(next_st) = next {
                            let _ = ev_tx.send(VoiceEngineEvent::StateChanged(next_st));
                        }
                    }
                    RoomEvent::Disconnected { reason } => {
                        let dc_reason: DisconnectReason = reason.into();
                        let refresh_attempt = {
                            let mut guard = session_ref.lock().await;
                            if let Some(ref mut sess) = *guard
                                && Arc::ptr_eq(&sess.stop_signal, &stop_ev)
                                && !stop_ev.load(Ordering::Relaxed)
                                && should_attempt_token_refresh_reconnect(
                                    dc_reason,
                                    sess.pending_refresh_config.is_some(),
                                )
                            {
                                let fresh_cfg =
                                    sess.pending_refresh_config.take().expect("checked");
                                let cam_parts = detach_session_camera_parts(sess);
                                let screen_parts = detach_session_screen_share_parts(sess);
                                let dead_room = sess.room.take();
                                sess.mic_publication = None;
                                Some((
                                    sess.room_id.clone(),
                                    fresh_cfg,
                                    dead_room,
                                    cam_parts,
                                    screen_parts,
                                ))
                            } else {
                                None
                            }
                        };

                        if let Some((dc_room_id, fresh_cfg, dead_room, cam_parts, screen_parts)) =
                            refresh_attempt
                        {
                            finish_detached_camera_parts(cam_parts, &ev_tx, false).await;
                            finish_detached_screen_share_parts(screen_parts, false).await;
                            let leftover: Vec<(String, VideoTrackKind, Arc<AtomicBool>)> =
                                active_video_stoppers
                                    .lock()
                                    .drain()
                                    .map(|((id, k), f)| (id, k, f))
                                    .collect();
                            for (id, kind, flag) in leftover {
                                flag.store(true, Ordering::SeqCst);
                                let _ = ev_tx.send(VoiceEngineEvent::VideoTrackClosed {
                                    identity: id,
                                    kind,
                                });
                            }
                            parts_ref.write().clear();
                            mixer_ref.clear();
                            let _ = ev_tx.send(VoiceEngineEvent::ParticipantsChanged(Vec::new()));

                            let reconnecting = VoiceConnectionState::Reconnecting {
                                room_id: dc_room_id,
                                muted: muted_ref.load(Ordering::Relaxed),
                                deafened: mixer_ref.is_deafened(),
                                camera_on: false,
                                screen_share_on: false,
                                noise_suppression: engine_ref.dsp_config.load().noise_suppression,
                            };
                            *state_ref.write() = reconnecting.clone();
                            let _ = ev_tx.send(VoiceEngineEvent::StateChanged(reconnecting));

                            if let Some(r) = dead_room {
                                let _ = r.close().await;
                            }

                            match engine_ref
                                .reconnect_room_with_fresh_config(
                                    expected_gen,
                                    &stop_ev,
                                    fresh_cfg,
                                    rc_sig_timeout,
                                    rc_att_timeout,
                                    rc_tot_timeout,
                                )
                                .await
                            {
                                Ok(new_room_events) => {
                                    room_events = new_room_events;
                                    continue;
                                }
                                Err(err) => {
                                    disconnect_reason = Some(format!(
                                        "Не удалось переподключиться с обновлённым токеном: {err}"
                                    ));
                                    unexpected_disconnect = true;
                                    break;
                                }
                            }
                        }

                        disconnect_reason = Some(format_livekit_disconnect_reason(dc_reason));
                        unexpected_disconnect = true;
                        break;
                    }
                    _ => {}
                }
            }

            // Full cleanup on unexpected LiveKit room disconnect or event stream EOF (prevents leaking
            // cpal mic/speaker streams, WGC capture + yellow border, WASAPI Loopback, and JWT refresh!).
            if unexpected_disconnect || !stop_ev.load(Ordering::Relaxed) {
                stop_ev.store(true, Ordering::SeqCst);
                let leftover: Vec<(String, VideoTrackKind, Arc<AtomicBool>)> =
                    active_video_stoppers
                        .lock()
                        .drain()
                        .map(|((id, k), f)| (id, k, f))
                        .collect();
                for (id, kind, flag) in leftover {
                    flag.store(true, Ordering::SeqCst);
                    let _ = ev_tx.send(VoiceEngineEvent::VideoTrackClosed { identity: id, kind });
                }

                // Only tear down `session` if it is still THIS session (`Arc::ptr_eq` on `stop_signal`)
                let maybe_sess = {
                    let mut guard = session_ref.lock().await;
                    if guard
                        .as_ref()
                        .is_some_and(|s| Arc::ptr_eq(&s.stop_signal, &stop_ev))
                    {
                        guard.take()
                    } else {
                        None
                    }
                };
                if let Some(mut sess) = maybe_sess {
                    sess.stop_signal.store(true, Ordering::SeqCst);
                    let cam_parts = detach_session_camera_parts(&mut sess);
                    let screen_parts = detach_session_screen_share_parts(&mut sess);
                    let in_guard = sess.input_stream_handle.take();
                    let out_guard = sess.output_stream_handle.take();
                    sess.input_pcm_tx = None;
                    let room = sess.room.take();
                    let dc_room_id = sess.room_id.clone();

                    finish_detached_camera_parts(cam_parts, &ev_tx, false).await;
                    finish_detached_screen_share_parts(screen_parts, false).await;
                    if in_guard.is_some() || out_guard.is_some() {
                        let _ =
                            tokio::task::spawn_blocking(move || drop((in_guard, out_guard))).await;
                    }
                    *active_audio_source_ref.write() = None;
                    muted_ref.store(false, Ordering::SeqCst);
                    mixer_ref.set_deafened(false);
                    if let Some(room) = room {
                        let _ = room.close().await;
                    }
                    parts_ref.write().clear();
                    mixer_ref.clear();
                    *state_ref.write() = VoiceConnectionState::Disconnected;
                    let _ = ev_tx.send(VoiceEngineEvent::StateChanged(
                        VoiceConnectionState::Disconnected,
                    ));
                    let _ = ev_tx.send(VoiceEngineEvent::ParticipantsChanged(Vec::new()));
                    let _ = ev_tx.send(VoiceEngineEvent::UnexpectedDisconnect {
                        room_id: dc_room_id,
                        reason: disconnect_reason.unwrap_or_else(|| {
                            "Потеряно соединение с голосовым сервером".to_string()
                        }),
                    });
                }
            }
        });

        Ok(())
    }
}

impl Default for LiveKitVoiceEngine {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl VoiceEngine for LiveKitVoiceEngine {
    fn backend_label(&self) -> &'static str {
        "LiveKit Rust SFU (libwebrtc + RNNoise)"
    }

    fn state(&self) -> VoiceConnectionState {
        self.state.read().clone()
    }

    fn participants(&self) -> Vec<VoiceParticipantView> {
        self.snapshot_participants()
    }

    fn subscribe_events(&self) -> broadcast::Receiver<VoiceEngineEvent> {
        self.events_tx.subscribe()
    }

    fn list_audio_devices(&self) -> AudioDevicesSnapshot {
        let sel_in = self.selected_input.read().clone();
        let sel_out = self.selected_output.read().clone();
        enumerate_audio_devices(sel_in.as_deref(), sel_out.as_deref())
    }

    async fn select_input_device(&self, device_id: Option<String>) -> Result<(), String> {
        let normalized = device_id
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let prev_input = self.selected_input.read().clone();
        *self.selected_input.write() = normalized.clone();

        let mut mic_status_to_emit: Option<Option<String>> = None;
        let mut publish_needed_lp: Option<(LocalParticipant, u32)> = None;
        let mut publish_gen_start = 0u64;

        let active_swap = {
            let mut guard = self.session.lock().await;
            if let Some(ref mut sess) = *guard
                && let Some(pcm_tx) = sess.input_pcm_tx.clone()
            {
                let old_guard = sess.input_stream_handle.take();
                sess.input_stream_id = 0;
                Some((
                    old_guard,
                    pcm_tx,
                    sess.audio_fail_tx.clone(),
                    sess.stop_signal.clone(),
                    self.join_gen.load(Ordering::Acquire),
                ))
            } else {
                None
            }
        };

        if let Some((old_guard, pcm_tx, fail_tx, session_stop, start_gen)) = active_swap {
            if let Some(g) = old_guard {
                let _ = tokio::task::spawn_blocking(move || drop(g)).await;
            }
            let allow_fallback = normalized.is_none();
            match self
                .start_input_device_thread_checked_for_name(
                    normalized.clone(),
                    pcm_tx.clone(),
                    allow_fallback,
                    Some(fail_tx.clone()),
                )
                .await
            {
                Ok((new_guard, new_id, _resolved)) => {
                    let mut stale_guard = Some(new_guard);
                    {
                        let mut guard = self.session.lock().await;
                        if let Some(ref mut sess) = *guard
                            && Arc::ptr_eq(&sess.stop_signal, &session_stop)
                            && !session_stop.load(Ordering::Relaxed)
                            && self.is_generation_current(start_gen)
                        {
                            sess.input_stream_handle = stale_guard.take();
                            sess.input_stream_id = new_id;
                            tracing::info!(
                                device = ?normalized,
                                "Hot-swapped active microphone input stream"
                            );
                            if sess.mic_publication.is_none() {
                                if let Some(ref room) = sess.room {
                                    let bitrate = sess
                                        .active_config
                                        .as_ref()
                                        .map_or(96_000, |c| c.opus_bitrate_bps);
                                    publish_needed_lp = Some((room.local_participant(), bitrate));
                                    publish_gen_start = start_gen;
                                }
                            } else if sess.mic_unavailable_reason.take().is_some() {
                                mic_status_to_emit = Some(None);
                            }
                        }
                    }
                    if let Some(g) = stale_guard {
                        let _ = tokio::task::spawn_blocking(move || drop(g)).await;
                    }
                }
                Err(err) => {
                    *self.selected_input.write() = prev_input.clone();
                    if !session_stop.load(Ordering::Relaxed)
                        && self.is_generation_current(start_gen)
                        && let Ok((rb_guard, rb_id, _)) = self
                            .start_input_device_thread_checked_for_name(
                                prev_input,
                                pcm_tx,
                                true,
                                Some(fail_tx),
                            )
                            .await
                    {
                        let mut leftover = Some(rb_guard);
                        {
                            let mut guard = self.session.lock().await;
                            if let Some(ref mut sess) = *guard
                                && Arc::ptr_eq(&sess.stop_signal, &session_stop)
                                && !session_stop.load(Ordering::Relaxed)
                                && self.is_generation_current(start_gen)
                                && sess.input_stream_id == 0
                            {
                                sess.input_stream_handle = leftover.take();
                                sess.input_stream_id = rb_id;
                            }
                        }
                        if let Some(g) = leftover {
                            let _ = tokio::task::spawn_blocking(move || drop(g)).await;
                        }
                    }
                    return Err(err);
                }
            }
        }

        if let Some((local_participant, opus_bitrate_bps)) = publish_needed_lp {
            let audio_source = self.active_audio_source.read().clone().unwrap_or_else(|| {
                let s = NativeAudioSource::new(
                    audio_source_options_for(self.dsp_config.load()),
                    VOICE_SAMPLE_RATE,
                    1,
                    100,
                );
                *self.active_audio_source.write() = Some(s.clone());
                s
            });
            let local_mic =
                LocalAudioTrack::create_audio_track("mic", RtcAudioSource::Native(audio_source));
            let pub_opts = TrackPublishOptions {
                source: TrackSource::Microphone,
                audio_encoding: Some(AudioEncoding {
                    max_bitrate: u64::from(opus_bitrate_bps),
                }),
                dtx: true,
                red: true,
                ..Default::default()
            };
            let mut gen_rx = self.gen_tx.subscribe();
            let pub_res = tokio::select! {
                biased;
                _ = wait_generation_changed(&mut gen_rx, publish_gen_start) => None,
                res = tokio::time::timeout(
                    LIVEKIT_PUBLISH_MIC_TIMEOUT,
                    local_participant.publish_track(LocalTrack::Audio(local_mic), pub_opts),
                ) => Some(res),
            };
            if let Some(res) = pub_res {
                let mut guard = self.session.lock().await;
                if let Some(ref mut sess) = *guard
                    && self.is_generation_current(publish_gen_start)
                {
                    match res {
                        Ok(Ok(pub_track)) => {
                            if self.muted.load(Ordering::Relaxed) {
                                pub_track.mute();
                            }
                            sess.mic_publication = Some(pub_track);
                            sess.mic_unavailable_reason = None;
                            mic_status_to_emit = Some(None);
                        }
                        Ok(Err(err)) => {
                            let msg = format_mic_publish_error(&err.to_string());
                            sess.mic_unavailable_reason = Some(msg.clone());
                            mic_status_to_emit = Some(Some(msg));
                        }
                        Err(_elapsed) => {
                            let msg = "Таймаут публикации микрофона (6 с)".to_string();
                            sess.mic_unavailable_reason = Some(msg.clone());
                            mic_status_to_emit = Some(Some(msg));
                        }
                    }
                }
            }
        }

        if let Some(unavailable_reason) = mic_status_to_emit {
            self.emit_event(VoiceEngineEvent::MicrophoneStatusChanged { unavailable_reason });
        }
        Ok(())
    }

    async fn select_output_device(&self, device_id: Option<String>) -> Result<(), String> {
        let normalized = device_id
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let prev_output = self.selected_output.read().clone();

        let active_swap = {
            let mut guard = self.session.lock().await;
            if let Some(ref mut sess) = *guard {
                *self.selected_output.write() = normalized.clone();
                let old_guard = sess.output_stream_handle.take();
                sess.output_stream_id = 0;
                Some((
                    old_guard,
                    sess.audio_fail_tx.clone(),
                    sess.stop_signal.clone(),
                    self.join_gen.load(Ordering::Acquire),
                ))
            } else {
                None
            }
        };

        if let Some((old_guard, fail_tx, session_stop, start_gen)) = active_swap {
            if let Some(g) = old_guard {
                let _ = tokio::task::spawn_blocking(move || drop(g)).await;
            }
            let allow_fallback = normalized.is_none();
            match self
                .start_output_device_thread_checked_for_name(
                    normalized.clone(),
                    allow_fallback,
                    Some(fail_tx.clone()),
                )
                .await
            {
                Ok((new_guard, new_id, _resolved)) => {
                    let mut stale_guard = Some(new_guard);
                    {
                        let mut guard = self.session.lock().await;
                        if let Some(ref mut sess) = *guard
                            && Arc::ptr_eq(&sess.stop_signal, &session_stop)
                            && !session_stop.load(Ordering::Relaxed)
                            && self.is_generation_current(start_gen)
                        {
                            sess.output_stream_handle = stale_guard.take();
                            sess.output_stream_id = new_id;
                            tracing::info!(
                                device = ?normalized,
                                "Hot-swapped active speaker output stream"
                            );
                        }
                    }
                    if let Some(g) = stale_guard {
                        let _ = tokio::task::spawn_blocking(move || drop(g)).await;
                    }
                }
                Err(err) => {
                    *self.selected_output.write() = prev_output.clone();
                    if !session_stop.load(Ordering::Relaxed)
                        && self.is_generation_current(start_gen)
                        && let Ok((rb_guard, rb_id, _)) = self
                            .start_output_device_thread_checked_for_name(
                                prev_output,
                                true,
                                Some(fail_tx),
                            )
                            .await
                    {
                        let mut leftover = Some(rb_guard);
                        {
                            let mut guard = self.session.lock().await;
                            if let Some(ref mut sess) = *guard
                                && Arc::ptr_eq(&sess.stop_signal, &session_stop)
                                && !session_stop.load(Ordering::Relaxed)
                                && self.is_generation_current(start_gen)
                                && sess.output_stream_id == 0
                            {
                                sess.output_stream_handle = leftover.take();
                                sess.output_stream_id = rb_id;
                            }
                        }
                        if let Some(g) = leftover {
                            let _ = tokio::task::spawn_blocking(move || drop(g)).await;
                        }
                    }
                    return Err(err);
                }
            }
        } else {
            let check_name = normalized.clone();
            let allow_fallback = normalized.is_none();
            let validated = tokio::task::spawn_blocking(move || {
                validate_cpal_output_device(check_name.as_deref(), allow_fallback)
            })
            .await
            .map_err(|e| format!("Ошибка проверки аудиовыхода: {e}"))?;
            validated?;
            *self.selected_output.write() = normalized;
        }
        Ok(())
    }

    async fn update_refresh_config(&self, config: VoiceJoinConfig) -> Result<(), String> {
        let clean_token = config.jwt_token.trim().to_string();
        if clean_token.is_empty() {
            return Err("Пустой LiveKit JWT при обновлении токена".into());
        }
        if config.urls.is_empty() && config.ws_url.trim().is_empty() {
            return Err("Пустой URL LiveKit при обновлении токена".into());
        }
        let mut guard = self.session.lock().await;
        let Some(ref mut sess) = *guard else {
            return Ok(());
        };
        if sess.room_id != config.room_id {
            return Ok(());
        }
        let mut normalized = config;
        normalized.jwt_token = clean_token;
        sess.active_config = Some(normalized.clone());
        if normalized.jwt_token != sess.connected_token {
            tracing::info!(
                room_id = %sess.room_id,
                "Stored freshly HTTP-refreshed LiveKit JWT for active session reconnect"
            );
            sess.pending_refresh_config = Some(normalized);
        }
        Ok(())
    }

    async fn select_camera_device(&self, device_id: Option<String>) -> Result<(), String> {
        let normalized = device_id
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let is_disabled = normalized
            .as_deref()
            .is_some_and(|s| s.eq_ignore_ascii_case("none"));
        let prev_cam = self.selected_camera.read().clone();
        *self.selected_camera.write() = normalized.clone();

        enum CameraSwapAction {
            Disable(DetachedCameraParts),
            Replace {
                session_stop: Arc<AtomicBool>,
                start_gen: u64,
                video_source: NativeVideoSource,
                local_identity: String,
                old_flag: Option<Arc<AtomicBool>>,
                old_guard: Option<SendStreamGuard>,
            },
        }

        let action = {
            let mut guard = self.session.lock().await;
            if let Some(ref mut sess) = *guard
                && sess.camera_source.is_some()
            {
                if is_disabled {
                    Some(CameraSwapAction::Disable(detach_session_camera_parts(sess)))
                } else {
                    Some(CameraSwapAction::Replace {
                        session_stop: sess.stop_signal.clone(),
                        start_gen: self.join_gen.load(Ordering::Acquire),
                        video_source: sess
                            .camera_source
                            .clone()
                            .expect("checked camera_source.is_some()"),
                        local_identity: sess.local_identity.clone(),
                        old_flag: sess.camera_capture_stop.take(),
                        old_guard: sess.camera_guard.take(),
                    })
                }
            } else {
                None
            }
        };

        match action {
            Some(CameraSwapAction::Disable(parts)) => {
                finish_detached_camera_parts(parts, &self.events_tx, true).await;
                set_state_camera_on(&self.state, &self.events_tx, false);
                return Ok(());
            }
            Some(CameraSwapAction::Replace {
                session_stop,
                start_gen,
                video_source,
                local_identity,
                old_flag,
                old_guard,
            }) => {
                // Stop existing camera capture outside the mutex so drivers release cleanly.
                if let Some(f) = old_flag {
                    f.store(true, Ordering::SeqCst);
                }
                if let Some(g) = old_guard {
                    let _ = tokio::task::spawn_blocking(move || drop(g)).await;
                }

                let cap_stop = Arc::new(AtomicBool::new(false));
                let strict = normalized.is_some();
                match spawn_platform_camera_pump(
                    normalized.clone(),
                    strict,
                    video_source.clone(),
                    local_identity.clone(),
                    self.session.clone(),
                    self.state.clone(),
                    self.events_tx.clone(),
                    cap_stop.clone(),
                )
                .await
                {
                    Ok(new_guard) => {
                        let mut stale_guard = Some(new_guard);
                        {
                            let mut guard = self.session.lock().await;
                            if let Some(ref mut sess) = *guard
                                && Arc::ptr_eq(&sess.stop_signal, &session_stop)
                                && !session_stop.load(Ordering::Relaxed)
                                && self.is_generation_current(start_gen)
                                && sess.camera_source.is_some()
                            {
                                sess.camera_capture_stop = Some(cap_stop.clone());
                                sess.camera_guard = stale_guard.take();
                                tracing::info!(camera = ?normalized, "Hot-swapped active webcam stream");
                            }
                        }
                        if let Some(g) = stale_guard {
                            cap_stop.store(true, Ordering::SeqCst);
                            let _ = tokio::task::spawn_blocking(move || drop(g)).await;
                        }
                    }
                    Err(err) => {
                        *self.selected_camera.write() = prev_cam.clone();
                        let rollback_stop = Arc::new(AtomicBool::new(false));
                        let mut rolled_back = false;
                        if !prev_cam
                            .as_deref()
                            .is_some_and(|s| s.eq_ignore_ascii_case("none"))
                            && !session_stop.load(Ordering::Relaxed)
                            && self.is_generation_current(start_gen)
                            && let Ok(fallback_guard) = spawn_platform_camera_pump(
                                prev_cam,
                                false,
                                video_source,
                                local_identity,
                                self.session.clone(),
                                self.state.clone(),
                                self.events_tx.clone(),
                                rollback_stop.clone(),
                            )
                            .await
                        {
                            let mut stale_fb = Some(fallback_guard);
                            {
                                let mut guard = self.session.lock().await;
                                if let Some(ref mut sess) = *guard
                                    && Arc::ptr_eq(&sess.stop_signal, &session_stop)
                                    && !session_stop.load(Ordering::Relaxed)
                                    && self.is_generation_current(start_gen)
                                    && sess.camera_source.is_some()
                                {
                                    sess.camera_capture_stop = Some(rollback_stop.clone());
                                    sess.camera_guard = stale_fb.take();
                                    rolled_back = true;
                                }
                            }
                            if let Some(g) = stale_fb {
                                rollback_stop.store(true, Ordering::SeqCst);
                                let _ = tokio::task::spawn_blocking(move || drop(g)).await;
                            }
                        }
                        if !rolled_back {
                            let leftover_parts = {
                                let mut guard = self.session.lock().await;
                                guard
                                    .as_mut()
                                    .filter(|s| Arc::ptr_eq(&s.stop_signal, &session_stop))
                                    .map(detach_session_camera_parts)
                            };
                            if let Some(parts) = leftover_parts {
                                finish_detached_camera_parts(parts, &self.events_tx, true).await;
                            }
                            set_state_camera_on(&self.state, &self.events_tx, false);
                        }
                        return Err(err);
                    }
                }
            }
            None => {}
        }
        Ok(())
    }

    fn set_participant_volume(&self, identity: &str, gain: f32) {
        let clamped = if gain.is_finite() {
            gain.clamp(0.0, 2.0)
        } else {
            1.0
        };
        self.mixer.set_participant_volume(identity, clamped);
        if let Some(p) = self.participants.write().get_mut(identity) {
            p.volume = clamped;
        }
        self.emit_event(VoiceEngineEvent::ParticipantsChanged(
            self.snapshot_participants(),
        ));
    }

    fn participant_volume(&self, identity: &str) -> f32 {
        self.mixer.participant_volume(identity)
    }

    fn seed_participant_volumes(&self, volumes_pct: &std::collections::BTreeMap<String, u8>) {
        self.mixer.seed_participant_volumes(volumes_pct);
        let mut changed = false;
        {
            let mut map = self.participants.write();
            for p in map.values_mut() {
                let next_vol = self.mixer.participant_volume(&p.identity);
                if (p.volume - next_vol).abs() > 0.001 {
                    p.volume = next_vol;
                    changed = true;
                }
            }
        }
        if changed {
            self.emit_event(VoiceEngineEvent::ParticipantsChanged(
                self.snapshot_participants(),
            ));
        }
    }

    fn is_noise_suppression_enabled(&self) -> bool {
        self.dsp_config.load().noise_suppression
    }

    fn set_noise_suppression_enabled(&self, enabled: bool) {
        let mut cfg = self.dsp_config();
        cfg.noise_suppression = enabled;
        self.set_dsp_config(cfg);
    }

    fn dsp_config(&self) -> VoiceDspConfig {
        self.dsp_config.load()
    }

    fn set_dsp_config(&self, config: VoiceDspConfig) {
        let cfg = config.sanitized();
        self.dsp_config.store(cfg);
        if let Some(src) = self.active_audio_source.read().clone() {
            src.set_audio_options(audio_source_options_for(cfg));
        }
        let mut state_changed = false;
        {
            let mut st = self.state.write();
            if let VoiceConnectionState::Connected {
                noise_suppression, ..
            }
            | VoiceConnectionState::Reconnecting {
                noise_suppression, ..
            } = &mut *st
                && *noise_suppression != cfg.noise_suppression
            {
                *noise_suppression = cfg.noise_suppression;
                state_changed = true;
            }
        }
        if state_changed {
            self.emit_event(VoiceEngineEvent::StateChanged(self.state()));
        }
    }

    async fn prepare_room_switch(&self, next_room_id: &str) -> Result<(), String> {
        self.bump_generation();
        self.teardown_active_session().await;
        self.participants.write().clear();
        self.mixer.clear();
        let next = VoiceConnectionState::Connecting {
            room_id: next_room_id.to_string(),
        };
        *self.state.write() = next.clone();
        self.emit_event(VoiceEngineEvent::StateChanged(next));
        self.emit_event(VoiceEngineEvent::ParticipantsChanged(Vec::new()));
        Ok(())
    }

    async fn join_room(&self, config: VoiceJoinConfig) -> Result<(), String> {
        self.join_room_with_timeouts(
            config,
            LIVEKIT_SIGNAL_CONNECT_TIMEOUT,
            LIVEKIT_ATTEMPT_TIMEOUT,
            LIVEKIT_TOTAL_JOIN_TIMEOUT,
        )
        .await
    }

    async fn leave_room(&self) -> Result<(), String> {
        self.bump_generation();
        self.teardown_active_session().await;
        self.participants.write().clear();
        self.mixer.clear();
        *self.state.write() = VoiceConnectionState::Disconnected;
        self.emit_event(VoiceEngineEvent::StateChanged(
            VoiceConnectionState::Disconnected,
        ));
        self.emit_event(VoiceEngineEvent::ParticipantsChanged(Vec::new()));
        Ok(())
    }

    async fn set_microphone_muted(&self, muted: bool) -> Result<(), String> {
        self.muted.store(muted, Ordering::SeqCst);
        {
            let guard = self.session.lock().await;
            if let Some(ref sess) = *guard
                && let Some(ref mic_pub) = sess.mic_publication
            {
                if muted {
                    mic_pub.mute();
                } else {
                    mic_pub.unmute();
                }
            }
        }
        if let VoiceConnectionState::Connected {
            muted: ref mut m, ..
        }
        | VoiceConnectionState::Reconnecting {
            muted: ref mut m, ..
        } = *self.state.write()
        {
            *m = muted;
        }
        self.emit_event(VoiceEngineEvent::StateChanged(self.state()));
        Ok(())
    }

    async fn set_deafened(&self, deafened: bool) -> Result<(), String> {
        self.mixer.set_deafened(deafened);
        if deafened {
            self.muted.store(true, Ordering::SeqCst);
            let guard = self.session.lock().await;
            if let Some(ref sess) = *guard
                && let Some(ref mic_pub) = sess.mic_publication
            {
                mic_pub.mute();
            }
        }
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
        self.emit_event(VoiceEngineEvent::StateChanged(self.state()));
        Ok(())
    }

    async fn set_camera_enabled(&self, enabled: bool) -> Result<(), String> {
        if !enabled {
            let detached = {
                let mut guard = self.session.lock().await;
                guard.as_mut().map(detach_session_camera_parts)
            };
            if let Some(parts) = detached {
                finish_detached_camera_parts(parts, &self.events_tx, true).await;
            }
            set_state_camera_on(&self.state, &self.events_tx, false);
            return Ok(());
        }

        let selected_cam = self.selected_camera.read().clone();
        if selected_cam
            .as_deref()
            .is_some_and(|s| s.eq_ignore_ascii_case("none"))
        {
            return Err("Видеокамера отключена в настройках".into());
        }

        let start_gen = self.join_gen.load(Ordering::Acquire);
        let mut gen_rx = self.gen_tx.subscribe();
        let (prev_parts, session_stop, local_identity, local_participant) = {
            let mut guard = self.session.lock().await;
            let Some(ref mut sess) = *guard else {
                return Err(
                    "Подключитесь к голосовому каналу или звонку, чтобы включить камеру".into(),
                );
            };
            let Some(room) = sess.room.as_ref() else {
                return Err(
                    "Подключитесь к голосовому каналу или звонку, чтобы включить камеру".into(),
                );
            };
            let lp = room.local_participant();
            let stop = sess.stop_signal.clone();
            let id = sess.local_identity.clone();
            let prev = detach_session_camera_parts(sess);
            (prev, stop, id, lp)
        };

        // Release any prior camera track cleanly outside the session mutex.
        finish_detached_camera_parts(prev_parts, &self.events_tx, true).await;
        if !self.is_generation_current(start_gen) || session_stop.load(Ordering::Relaxed) {
            set_state_camera_on(&self.state, &self.events_tx, false);
            return Err("Подключение прервано".into());
        }

        let video_source = NativeVideoSource::new(
            VideoResolution {
                width: CAMERA_MAX_WIDTH,
                height: CAMERA_MAX_HEIGHT,
            },
            false,
        );
        let cap_stop = Arc::new(AtomicBool::new(false));
        let cam_guard = tokio::select! {
            biased;
            _ = wait_generation_changed(&mut gen_rx, start_gen) => {
                cap_stop.store(true, Ordering::SeqCst);
                return Err("Подключение прервано".into());
            }
            res = spawn_platform_camera_pump(
                selected_cam,
                false,
                video_source.clone(),
                local_identity.clone(),
                self.session.clone(),
                self.state.clone(),
                self.events_tx.clone(),
                cap_stop.clone(),
            ) => res?,
        };

        if !self.is_generation_current(start_gen) || session_stop.load(Ordering::Relaxed) {
            cap_stop.store(true, Ordering::SeqCst);
            let _ = tokio::task::spawn_blocking(move || drop(cam_guard)).await;
            let _ = self.events_tx.send(VoiceEngineEvent::VideoTrackClosed {
                identity: local_identity,
                kind: VideoTrackKind::Camera,
            });
            return Err("Подключение прервано".into());
        }

        let track = LocalVideoTrack::create_video_track(
            "camera",
            RtcVideoSource::Native(video_source.clone()),
        );
        let opts = TrackPublishOptions {
            source: TrackSource::Camera,
            video_codec: VideoCodec::H264,
            video_encoding: Some(VideoEncoding {
                max_bitrate: CAMERA_MAX_BITRATE_BPS,
                max_framerate: f64::from(CAMERA_MAX_FPS),
            }),
            simulcast: false,
            ..Default::default()
        };
        let pub_res = tokio::select! {
            biased;
            _ = wait_generation_changed(&mut gen_rx, start_gen) => None,
            res = tokio::time::timeout(
                LIVEKIT_PUBLISH_VIDEO_TIMEOUT,
                local_participant.publish_track(LocalTrack::Video(track), opts),
            ) => Some(res),
        };
        match pub_res {
            Some(Ok(Ok(pub_track))) => {
                let mut concurrent_prev = None;
                let mut committed = false;
                let mut stale_cam = Some(cam_guard);
                {
                    let mut guard = self.session.lock().await;
                    if let Some(ref mut sess) = *guard
                        && Arc::ptr_eq(&sess.stop_signal, &session_stop)
                        && !session_stop.load(Ordering::Relaxed)
                        && self.is_generation_current(start_gen)
                        && sess.room.is_some()
                    {
                        let prev = detach_session_camera_parts(sess);
                        if prev.had_camera {
                            concurrent_prev = Some(prev);
                        }
                        sess.camera_track_sid = Some(pub_track.sid());
                        sess.camera_source = Some(video_source);
                        sess.camera_capture_stop = Some(cap_stop.clone());
                        sess.camera_guard = stale_cam.take();
                        committed = true;
                    }
                }
                if let Some(g) = stale_cam {
                    cap_stop.store(true, Ordering::SeqCst);
                    let _ = tokio::task::spawn_blocking(move || drop(g)).await;
                }
                if let Some(prev) = concurrent_prev {
                    finish_detached_camera_parts(prev, &self.events_tx, true).await;
                }
                if !committed {
                    let sid = pub_track.sid();
                    let _ = tokio::time::timeout(
                        LIVEKIT_UNPUBLISH_TIMEOUT,
                        local_participant.unpublish_track(&sid),
                    )
                    .await;
                    let _ = self.events_tx.send(VoiceEngineEvent::VideoTrackClosed {
                        identity: local_identity,
                        kind: VideoTrackKind::Camera,
                    });
                    return Err("Подключение прервано".into());
                }
                set_state_camera_on(&self.state, &self.events_tx, true);
                Ok(())
            }
            Some(Ok(Err(err))) => {
                cap_stop.store(true, Ordering::SeqCst);
                let _ = tokio::task::spawn_blocking(move || drop(cam_guard)).await;
                let _ = self.events_tx.send(VoiceEngineEvent::VideoTrackClosed {
                    identity: local_identity,
                    kind: VideoTrackKind::Camera,
                });
                Err(format!("Не удалось опубликовать видеопоток камеры: {err}"))
            }
            Some(Err(_elapsed)) => {
                cap_stop.store(true, Ordering::SeqCst);
                let _ = tokio::task::spawn_blocking(move || drop(cam_guard)).await;
                let _ = self.events_tx.send(VoiceEngineEvent::VideoTrackClosed {
                    identity: local_identity,
                    kind: VideoTrackKind::Camera,
                });
                Err("Таймаут публикации видеопотока камеры (8 с)".into())
            }
            None => {
                cap_stop.store(true, Ordering::SeqCst);
                let _ = tokio::task::spawn_blocking(move || drop(cam_guard)).await;
                let _ = self.events_tx.send(VoiceEngineEvent::VideoTrackClosed {
                    identity: local_identity,
                    kind: VideoTrackKind::Camera,
                });
                Err("Подключение прервано".into())
            }
        }
    }

    async fn set_screen_share_enabled(
        &self,
        enabled: bool,
        target: Option<ScreenShareTarget>,
    ) -> Result<(), String> {
        if !enabled {
            let detached = {
                let mut guard = self.session.lock().await;
                guard.as_mut().map(detach_session_screen_share_parts)
            };
            if let Some(parts) = detached {
                finish_detached_screen_share_parts(parts, true).await;
            }
            set_state_screen_share_on(&self.state, &self.events_tx, false);
            return Ok(());
        }

        let start_gen = self.join_gen.load(Ordering::Acquire);
        let mut gen_rx = self.gen_tx.subscribe();
        let (prev_parts, session_stop, local_participant) = {
            let mut guard = self.session.lock().await;
            let Some(ref mut sess) = *guard else {
                return Err("Голосовая сессия не активна".into());
            };
            let prev = detach_session_screen_share_parts(sess);
            let stop = sess.stop_signal.clone();
            let lp = sess.room.as_ref().map(|r| r.local_participant());
            (prev, stop, lp)
        };

        finish_detached_screen_share_parts(prev_parts, true).await;

        #[cfg(target_os = "windows")]
        let tgt = match validate_windows_screen_share_target(target.as_ref()) {
            Ok(t) => t.clone(),
            Err(err) => {
                set_state_screen_share_on(&self.state, &self.events_tx, false);
                return Err(err);
            }
        };

        let Some(local_participant) = local_participant else {
            set_state_screen_share_on(&self.state, &self.events_tx, false);
            return Err("LiveKit room not active".into());
        };
        if !self.is_generation_current(start_gen) || session_stop.load(Ordering::Relaxed) {
            set_state_screen_share_on(&self.state, &self.events_tx, false);
            return Err("Подключение прервано".into());
        }

        let video_source = NativeVideoSource::new(
            VideoResolution {
                width: 1920,
                height: 1080,
            },
            true,
        );
        let cap_stop = Arc::new(AtomicBool::new(false));
        let mut audio_guard: Option<SendStreamGuard> = None;
        let mut video_sid: Option<TrackSid> = None;
        let mut audio_sid: Option<TrackSid> = None;

        #[cfg(target_os = "windows")]
        let wgc_guard: Option<SendStreamGuard> = {
            let rt_handle = tokio::runtime::Handle::current();
            let sess_ref = self.session.clone();
            let state_ref = self.state.clone();
            let ev_tx = self.events_tx.clone();
            let vid_src_wgc = video_source.clone();
            let stop_wgc = cap_stop.clone();
            let is_monitor = tgt.is_monitor;
            let handle_raw = tgt.handle_raw;
            let wgc_res = tokio::task::spawn_blocking(move || {
                spawn_windows_wgc_pump(
                    is_monitor,
                    handle_raw,
                    vid_src_wgc,
                    sess_ref,
                    state_ref,
                    ev_tx,
                    stop_wgc,
                    rt_handle,
                )
            })
            .await
            .map_err(|e| format!("WGC capture task failed: {e}"))
            .and_then(|r| r);

            match wgc_res {
                Ok(g) => Some(g),
                Err(err) => {
                    cap_stop.store(true, Ordering::SeqCst);
                    set_state_screen_share_on(&self.state, &self.events_tx, false);
                    return Err(format!("Не удалось начать захват экрана (WGC): {err}"));
                }
            }
        };
        #[cfg(not(target_os = "windows"))]
        let wgc_guard: Option<SendStreamGuard> = None;

        let track = LocalVideoTrack::create_video_track(
            "screen",
            RtcVideoSource::Native(video_source.clone()),
        );
        let opts = TrackPublishOptions {
            source: TrackSource::Screenshare,
            video_codec: VideoCodec::H264,
            simulcast: false,
            ..Default::default()
        };
        let pub_video_res = tokio::select! {
            biased;
            _ = wait_generation_changed(&mut gen_rx, start_gen) => None,
            res = tokio::time::timeout(
                LIVEKIT_PUBLISH_VIDEO_TIMEOUT,
                local_participant.publish_track(LocalTrack::Video(track), opts),
            ) => Some(res),
        };
        match pub_video_res {
            Some(Ok(Ok(pub_track))) => {
                video_sid = Some(pub_track.sid());
            }
            Some(Ok(Err(err))) => {
                cleanup_screen_share_setup(
                    cap_stop,
                    wgc_guard,
                    audio_guard,
                    video_sid,
                    audio_sid,
                    &local_participant,
                )
                .await;
                set_state_screen_share_on(&self.state, &self.events_tx, false);
                return Err(format!("Не удалось опубликовать видеопоток экрана: {err}"));
            }
            Some(Err(_elapsed)) => {
                cleanup_screen_share_setup(
                    cap_stop,
                    wgc_guard,
                    audio_guard,
                    video_sid,
                    audio_sid,
                    &local_participant,
                )
                .await;
                set_state_screen_share_on(&self.state, &self.events_tx, false);
                return Err("Таймаут публикации видеопотока экрана (8 с)".into());
            }
            None => {
                cleanup_screen_share_setup(
                    cap_stop,
                    wgc_guard,
                    audio_guard,
                    video_sid,
                    audio_sid,
                    &local_participant,
                )
                .await;
                set_state_screen_share_on(&self.state, &self.events_tx, false);
                return Err("Подключение прервано".into());
            }
        }

        #[cfg(target_os = "windows")]
        {
            let loopback_target = if tgt.capture_process_audio {
                if tgt.is_monitor {
                    Some((std::process::id(), true))
                } else if tgt.process_id > 0 {
                    Some((tgt.process_id, false))
                } else {
                    None
                }
            } else {
                None
            };

            if let Some((pid, exclude_pid)) = loopback_target {
                let screen_audio_src = NativeAudioSource::new(
                    AudioSourceOptions {
                        echo_cancellation: false,
                        noise_suppression: false,
                        auto_gain_control: false,
                    },
                    VOICE_SAMPLE_RATE,
                    2,
                    100,
                );
                let rt_handle = tokio::runtime::Handle::current();
                let aud_src_loop = screen_audio_src.clone();
                let stop_aud = cap_stop.clone();
                let loopback_res = tokio::task::spawn_blocking(move || {
                    spawn_windows_wasapi_loopback_pump(
                        pid,
                        exclude_pid,
                        aud_src_loop,
                        stop_aud,
                        rt_handle,
                    )
                })
                .await
                .map_err(|e| format!("WASAPI loopback task failed: {e}"))
                .and_then(|r| r);

                match loopback_res {
                    Ok(aud_g) => {
                        audio_guard = Some(aud_g);
                    }
                    Err(err) => {
                        tracing::warn!(
                            pid,
                            exclude_pid,
                            %err,
                            "WASAPI Process Loopback start failed; rolling back screen share"
                        );
                        cleanup_screen_share_setup(
                            cap_stop,
                            wgc_guard,
                            audio_guard,
                            video_sid,
                            audio_sid,
                            &local_participant,
                        )
                        .await;
                        set_state_screen_share_on(&self.state, &self.events_tx, false);
                        return Err(format!(
                            "Не удалось запустить захват звука (WASAPI loopback): {err}"
                        ));
                    }
                }

                let screen_audio_track = LocalAudioTrack::create_audio_track(
                    "screen-audio",
                    RtcAudioSource::Native(screen_audio_src),
                );
                let audio_opts = TrackPublishOptions {
                    source: TrackSource::ScreenshareAudio,
                    audio_encoding: Some(AudioEncoding {
                        max_bitrate: 128_000,
                    }),
                    dtx: false,
                    red: true,
                    ..Default::default()
                };
                let pub_audio_res = tokio::select! {
                    biased;
                    _ = wait_generation_changed(&mut gen_rx, start_gen) => None,
                    res = tokio::time::timeout(
                        LIVEKIT_PUBLISH_VIDEO_TIMEOUT,
                        local_participant.publish_track(LocalTrack::Audio(screen_audio_track), audio_opts),
                    ) => Some(res),
                };
                match pub_audio_res {
                    Some(Ok(Ok(pub_audio))) => {
                        audio_sid = Some(pub_audio.sid());
                    }
                    Some(Ok(Err(err))) => {
                        tracing::warn!(%err, "ScreenshareAudio publish failed; rolling back screen share");
                        cleanup_screen_share_setup(
                            cap_stop,
                            wgc_guard,
                            audio_guard,
                            video_sid,
                            audio_sid,
                            &local_participant,
                        )
                        .await;
                        set_state_screen_share_on(&self.state, &self.events_tx, false);
                        return Err(format!(
                            "Не удалось опубликовать звук демонстрации экрана: {err}"
                        ));
                    }
                    Some(Err(_elapsed)) => {
                        cleanup_screen_share_setup(
                            cap_stop,
                            wgc_guard,
                            audio_guard,
                            video_sid,
                            audio_sid,
                            &local_participant,
                        )
                        .await;
                        set_state_screen_share_on(&self.state, &self.events_tx, false);
                        return Err("Таймаут публикации звука демонстрации экрана (8 с)".into());
                    }
                    None => {
                        cleanup_screen_share_setup(
                            cap_stop,
                            wgc_guard,
                            audio_guard,
                            video_sid,
                            audio_sid,
                            &local_participant,
                        )
                        .await;
                        set_state_screen_share_on(&self.state, &self.events_tx, false);
                        return Err("Подключение прервано".into());
                    }
                }
            }
        }
        #[cfg(not(target_os = "windows"))]
        let _ = (&target, &video_source);

        let mut committed = false;
        let mut stale_wgc = wgc_guard;
        let mut stale_aud = audio_guard;
        let mut stale_vs = video_sid;
        let mut stale_as = audio_sid;
        {
            let mut guard = self.session.lock().await;
            if let Some(ref mut sess) = *guard
                && Arc::ptr_eq(&sess.stop_signal, &session_stop)
                && !session_stop.load(Ordering::Relaxed)
                && self.is_generation_current(start_gen)
                && sess.room.is_some()
            {
                sess.screen_track_sid = stale_vs.take();
                sess.screen_audio_track_sid = stale_as.take();
                sess.screen_capture_stop = Some(cap_stop.clone());
                sess.screen_wgc_guard = stale_wgc.take();
                sess.screen_audio_guard = stale_aud.take();
                committed = true;
            }
        }
        if !committed {
            cleanup_screen_share_setup(
                cap_stop,
                stale_wgc,
                stale_aud,
                stale_vs,
                stale_as,
                &local_participant,
            )
            .await;
            set_state_screen_share_on(&self.state, &self.events_tx, false);
            return Err("Подключение прервано".into());
        }

        set_state_screen_share_on(&self.state, &self.events_tx, true);
        Ok(())
    }
}

#[cfg(any(target_os = "windows", test))]
fn validate_windows_screen_share_target(
    target: Option<&ScreenShareTarget>,
) -> Result<&ScreenShareTarget, String> {
    let Some(tgt) = target else {
        return Err("Не выбран источник для захвата экрана (окно или монитор)".into());
    };
    if tgt.handle_raw == 0 {
        return Err("Выбран недоступный источник для захвата экрана".into());
    }
    Ok(tgt)
}

async fn unpublish_sids<T, F, Fut>(
    video_sid: &mut Option<T>,
    audio_sid: &mut Option<T>,
    mut unpublish: F,
) where
    F: FnMut(T) -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    if let Some(sid) = video_sid.take() {
        unpublish(sid).await;
    }
    if let Some(sid) = audio_sid.take() {
        unpublish(sid).await;
    }
}

struct DetachedScreenShareParts {
    stop_flag: Option<Arc<AtomicBool>>,
    wgc_guard: Option<SendStreamGuard>,
    audio_guard: Option<SendStreamGuard>,
    video_sid: Option<TrackSid>,
    audio_sid: Option<TrackSid>,
    local_participant: Option<LocalParticipant>,
}

fn detach_session_screen_share_parts(sess: &mut ActiveSession) -> DetachedScreenShareParts {
    DetachedScreenShareParts {
        stop_flag: sess.screen_capture_stop.take(),
        wgc_guard: sess.screen_wgc_guard.take(),
        audio_guard: sess.screen_audio_guard.take(),
        video_sid: sess.screen_track_sid.take(),
        audio_sid: sess.screen_audio_track_sid.take(),
        local_participant: sess.room.as_ref().map(|r| r.local_participant()),
    }
}

async fn finish_detached_screen_share_parts(mut parts: DetachedScreenShareParts, unpublish: bool) {
    if let Some(flag) = parts.stop_flag.take() {
        flag.store(true, Ordering::SeqCst);
    }
    let wgc_guard = parts.wgc_guard.take();
    let audio_guard = parts.audio_guard.take();
    if wgc_guard.is_some() || audio_guard.is_some() {
        let _ = tokio::task::spawn_blocking(move || drop((wgc_guard, audio_guard))).await;
    }
    if unpublish && let Some(lp) = parts.local_participant.take() {
        unpublish_sids(&mut parts.video_sid, &mut parts.audio_sid, |sid| {
            let lp_c = lp.clone();
            async move {
                let _ = tokio::time::timeout(LIVEKIT_UNPUBLISH_TIMEOUT, lp_c.unpublish_track(&sid))
                    .await;
            }
        })
        .await;
    } else {
        parts.video_sid = None;
        parts.audio_sid = None;
    }
}

async fn cleanup_screen_share_setup(
    cap_stop: Arc<AtomicBool>,
    wgc_guard: Option<SendStreamGuard>,
    audio_guard: Option<SendStreamGuard>,
    video_sid: Option<TrackSid>,
    audio_sid: Option<TrackSid>,
    local_participant: &LocalParticipant,
) {
    finish_detached_screen_share_parts(
        DetachedScreenShareParts {
            stop_flag: Some(cap_stop),
            wgc_guard,
            audio_guard,
            video_sid,
            audio_sid,
            local_participant: Some(local_participant.clone()),
        },
        true,
    )
    .await;
}

fn set_state_screen_share_on(
    state: &RwLock<VoiceConnectionState>,
    ev_tx: &broadcast::Sender<VoiceEngineEvent>,
    on: bool,
) {
    let mut changed = false;
    {
        let mut st = state.write();
        if let VoiceConnectionState::Connected {
            screen_share_on, ..
        }
        | VoiceConnectionState::Reconnecting {
            screen_share_on, ..
        } = &mut *st
        {
            changed = *screen_share_on != on;
            *screen_share_on = on;
        }
    }
    if changed {
        let _ = ev_tx.send(VoiceEngineEvent::StateChanged(state.read().clone()));
    }
}

struct DetachedCameraParts {
    stop_flag: Option<Arc<AtomicBool>>,
    guard: Option<SendStreamGuard>,
    track_sid: Option<TrackSid>,
    local_participant: Option<LocalParticipant>,
    local_identity: String,
    had_camera: bool,
}

fn detach_session_camera_parts(sess: &mut ActiveSession) -> DetachedCameraParts {
    let had_camera = sess.camera_guard.is_some()
        || sess.camera_track_sid.is_some()
        || sess.camera_source.is_some();
    sess.camera_source = None;
    DetachedCameraParts {
        stop_flag: sess.camera_capture_stop.take(),
        guard: sess.camera_guard.take(),
        track_sid: sess.camera_track_sid.take(),
        local_participant: sess.room.as_ref().map(|r| r.local_participant()),
        local_identity: sess.local_identity.clone(),
        had_camera,
    }
}

async fn finish_detached_camera_parts(
    mut parts: DetachedCameraParts,
    ev_tx: &broadcast::Sender<VoiceEngineEvent>,
    unpublish: bool,
) {
    if let Some(flag) = parts.stop_flag.take() {
        flag.store(true, Ordering::SeqCst);
    }
    if let Some(guard) = parts.guard.take() {
        let _ = tokio::task::spawn_blocking(move || drop(guard)).await;
    }
    if unpublish && let (Some(sid), Some(lp)) = (parts.track_sid.take(), parts.local_participant) {
        let _ = tokio::time::timeout(LIVEKIT_UNPUBLISH_TIMEOUT, lp.unpublish_track(&sid)).await;
    } else {
        parts.track_sid = None;
    }
    if parts.had_camera {
        let _ = ev_tx.send(VoiceEngineEvent::VideoTrackClosed {
            identity: parts.local_identity,
            kind: VideoTrackKind::Camera,
        });
    }
}

fn set_state_camera_on(
    state: &RwLock<VoiceConnectionState>,
    ev_tx: &broadcast::Sender<VoiceEngineEvent>,
    on: bool,
) {
    let mut changed = false;
    {
        let mut st = state.write();
        if let VoiceConnectionState::Connected { camera_on, .. }
        | VoiceConnectionState::Reconnecting { camera_on, .. } = &mut *st
        {
            changed = *camera_on != on;
            *camera_on = on;
        }
    }
    if changed {
        let _ = ev_tx.send(VoiceEngineEvent::StateChanged(state.read().clone()));
    }
}

#[allow(clippy::too_many_arguments)]
async fn spawn_platform_camera_pump(
    selected_camera_id: Option<String>,
    strict_device_match: bool,
    video_source: NativeVideoSource,
    local_identity: String,
    session_ref: Arc<tokio::sync::Mutex<Option<ActiveSession>>>,
    state_ref: Arc<RwLock<VoiceConnectionState>>,
    events_tx: broadcast::Sender<VoiceEngineEvent>,
    stop_flag: Arc<AtomicBool>,
) -> Result<SendStreamGuard, String> {
    #[cfg(target_os = "windows")]
    {
        spawn_windows_camera_pump(
            selected_camera_id,
            strict_device_match,
            video_source,
            local_identity,
            session_ref,
            state_ref,
            events_tx,
            stop_flag,
        )
        .await
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = (
            selected_camera_id,
            strict_device_match,
            video_source,
            local_identity,
            session_ref,
            state_ref,
            events_tx,
            stop_flag,
        );
        Err("Захват веб-камеры поддерживается только на Windows".into())
    }
}

#[cfg(target_os = "windows")]
#[allow(clippy::too_many_arguments)]
async fn spawn_windows_camera_pump(
    selected_camera_id: Option<String>,
    strict_device_match: bool,
    video_source: NativeVideoSource,
    local_identity: String,
    session_ref: Arc<tokio::sync::Mutex<Option<ActiveSession>>>,
    state_ref: Arc<RwLock<VoiceConnectionState>>,
    events_tx: broadcast::Sender<VoiceEngineEvent>,
    stop_flag: Arc<AtomicBool>,
) -> Result<SendStreamGuard, String> {
    use livekit::webrtc::native::yuv_helper;
    use livekit::webrtc::video_frame::{I420Buffer, VideoFrame, VideoRotation};

    let (stop_tx, stop_rx) = std::sync::mpsc::channel::<()>();
    let (init_tx, init_rx) = tokio::sync::oneshot::channel::<Result<(), String>>();
    let local_stop = Arc::new(AtomicBool::new(false));
    let local_stop_t = local_stop.clone();
    let stop_flag_t = stop_flag.clone();
    let ev_tx_t = events_tx.clone();
    let local_id_t = local_identity.clone();
    let rt_handle = tokio::runtime::Handle::current();

    let join_handle =
        std::thread::Builder::new()
            .name("astra-cam-livekit-pump".into())
            .spawn(move || {
                let cfg = astra_win32::CameraStreamConfig {
                    selected_camera_id,
                    max_width: CAMERA_MAX_WIDTH,
                    max_height: CAMERA_MAX_HEIGHT,
                    fps: CAMERA_MAX_FPS,
                    strict_device_match,
                };
                let started = astra_win32::CameraStreamSession::start(cfg);
                match started {
                    Ok((mut capture, frame_rx)) => {
                        let _ = init_tx.send(Ok(()));
                        let mut last_sent = Instant::now() - Duration::from_millis(40);
                        let mut disconnected_unexpectedly = false;
                        while !stop_flag_t.load(Ordering::Relaxed)
                            && !local_stop_t.load(Ordering::Relaxed)
                            && matches!(
                                stop_rx.try_recv(),
                                Err(std::sync::mpsc::TryRecvError::Empty)
                            )
                        {
                            match frame_rx.recv_timeout(Duration::from_millis(25)) {
                                Ok(mut frame) => {
                                    while let Ok(newer) = frame_rx.try_recv() {
                                        frame = newer;
                                    }
                                    if stop_flag_t.load(Ordering::Relaxed)
                                        || local_stop_t.load(Ordering::Relaxed)
                                        || !matches!(
                                            stop_rx.try_recv(),
                                            Err(std::sync::mpsc::TryRecvError::Empty)
                                        )
                                    {
                                        break;
                                    }
                                    if last_sent.elapsed() < Duration::from_millis(32) {
                                        continue;
                                    }
                                    let w = frame.width & !1;
                                    let h = frame.height & !1;
                                    if w < 2 || h < 2 {
                                        continue;
                                    }
                                    let src_stride = frame.width * 4;
                                    if frame.bgra.len() < (src_stride as usize) * (h as usize) {
                                        continue;
                                    }
                                    let mut i420 = I420Buffer::new(w, h);
                                    let (sy, su, sv) = i420.strides();
                                    let (dy, du, dv) = i420.data_mut();
                                    yuv_helper::argb_to_i420(
                                        &frame.bgra,
                                        src_stride,
                                        dy,
                                        sy,
                                        du,
                                        su,
                                        dv,
                                        sv,
                                        w as i32,
                                        h as i32,
                                    );
                                    video_source.capture_frame(&VideoFrame {
                                        rotation: VideoRotation::VideoRotation0,
                                        buffer: i420,
                                        timestamp_us: 0,
                                        frame_metadata: None,
                                    });

                                    if let Some((pw, ph)) =
                                        astra_win32::compute_camera_stream_dimensions(
                                            frame.width,
                                            frame.height,
                                            CAMERA_PREVIEW_MAX_WIDTH,
                                            CAMERA_PREVIEW_MAX_WIDTH,
                                        )
                                        && let Some(preview_bgra) =
                                            astra_win32::normalize_rgb32_to_bgra(
                                                &frame.bgra,
                                                frame.width,
                                                frame.height,
                                                src_stride as i32,
                                                pw,
                                                ph,
                                                true,
                                            )
                                        && let Some(render_img) =
                                            bgra_to_render_image(pw, ph, preview_bgra)
                                    {
                                        let _ = ev_tx_t.send(VoiceEngineEvent::VideoFrameReady {
                                            identity: local_id_t.clone(),
                                            kind: VideoTrackKind::Camera,
                                            frame: render_img,
                                        });
                                    }

                                    last_sent = Instant::now();
                                }
                                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                                    disconnected_unexpectedly = true;
                                    break;
                                }
                            }
                        }
                        capture.stop();
                        drop(capture);

                        if disconnected_unexpectedly
                            && !stop_flag_t.load(Ordering::Relaxed)
                            && !local_stop_t.load(Ordering::Relaxed)
                            && matches!(
                                stop_rx.try_recv(),
                                Err(std::sync::mpsc::TryRecvError::Empty)
                            )
                        {
                            let _ = ev_tx_t.send(VoiceEngineEvent::VideoTrackClosed {
                                identity: local_id_t,
                                kind: VideoTrackKind::Camera,
                            });
                            let flag_match = stop_flag_t;
                            rt_handle.spawn(async move {
                                let detached = {
                                    let mut guard = session_ref.lock().await;
                                    if let Some(ref mut sess) = *guard
                                        && sess
                                            .camera_capture_stop
                                            .as_ref()
                                            .is_some_and(|f| Arc::ptr_eq(f, &flag_match))
                                    {
                                        Some(detach_session_camera_parts(sess))
                                    } else {
                                        None
                                    }
                                };
                                if let Some(parts) = detached {
                                    finish_detached_camera_parts(parts, &ev_tx_t, true).await;
                                    set_state_camera_on(&state_ref, &ev_tx_t, false);
                                }
                            });
                        }
                    }
                    Err(err) => {
                        let _ = init_tx.send(Err(err));
                    }
                }
            })
            .map_err(|e| format!("Не удалось создать поток камеры: {e}"))?;

    let mut guard = SendStreamGuard {
        stop_tx: Some(stop_tx),
        expected_stop: None,
        join_handle: Some(join_handle),
    };
    match tokio::time::timeout(Duration::from_secs(6), init_rx).await {
        Ok(Ok(Ok(()))) => Ok(guard),
        Ok(Ok(Err(err))) => {
            local_stop.store(true, Ordering::SeqCst);
            let _ = tokio::task::spawn_blocking(move || drop(guard)).await;
            Err(err)
        }
        Ok(Err(_)) => {
            local_stop.store(true, Ordering::SeqCst);
            let _ = tokio::task::spawn_blocking(move || drop(guard)).await;
            Err("Поток веб-камеры завершился неожиданно".into())
        }
        Err(_) => {
            local_stop.store(true, Ordering::SeqCst);
            if let Some(tx) = guard.stop_tx.take() {
                let _ = tx.send(());
            }
            guard.join_handle = None;
            Err("Таймаут инициализации веб-камеры (6 с)".into())
        }
    }
}

#[cfg(target_os = "windows")]
#[allow(clippy::too_many_arguments)]
fn spawn_windows_wgc_pump(
    is_monitor: bool,
    handle_raw: isize,
    video_source: NativeVideoSource,
    session_ref: Arc<tokio::sync::Mutex<Option<ActiveSession>>>,
    state_ref: Arc<RwLock<VoiceConnectionState>>,
    events_tx: broadcast::Sender<VoiceEngineEvent>,
    stop_flag: Arc<AtomicBool>,
    rt_handle: tokio::runtime::Handle,
) -> Result<SendStreamGuard, String> {
    use livekit::webrtc::native::yuv_helper;
    use livekit::webrtc::video_frame::{I420Buffer, VideoFrame, VideoRotation};

    let (stop_tx, stop_rx) = std::sync::mpsc::channel::<()>();
    let (init_tx, init_rx) = std::sync::mpsc::channel::<Result<(), String>>();
    let local_stop = Arc::new(AtomicBool::new(false));
    let local_stop_t = local_stop.clone();

    let join_handle = std::thread::Builder::new()
        .name("astra-wgc-livekit-pump".into())
        .spawn(move || {
            let started = if is_monitor {
                astra_win32::wgc::WgcWindowCapture::start_for_monitor(handle_raw)
            } else {
                astra_win32::wgc::WgcWindowCapture::start_for_window(handle_raw)
            };
            match started {
                Ok((capture, frame_rx)) => {
                    let _ = init_tx.send(Ok(()));
                    let mut last_sent = Instant::now() - Duration::from_millis(40);
                    let mut disconnected_unexpectedly = false;
                    while !stop_flag.load(Ordering::Relaxed)
                        && !local_stop_t.load(Ordering::Relaxed)
                        && matches!(
                            stop_rx.try_recv(),
                            Err(std::sync::mpsc::TryRecvError::Empty)
                        )
                    {
                        match frame_rx.recv_timeout(Duration::from_millis(25)) {
                            Ok(mut frame) => {
                                // Drain queued frames so we always encode the freshest screen frame (low latency!)
                                while let Ok(newer) = frame_rx.try_recv() {
                                    frame = newer;
                                }
                                if last_sent.elapsed() < Duration::from_millis(32) {
                                    continue;
                                }
                                let w = frame.width & !1;
                                let h = frame.height & !1;
                                if w < 2 || h < 2 {
                                    continue;
                                }
                                let src_stride = frame.width * 4;
                                if frame.bgra.len() < (src_stride as usize) * (h as usize) {
                                    continue;
                                }
                                let mut i420 = I420Buffer::new(w, h);
                                let (sy, su, sv) = i420.strides();
                                let (dy, du, dv) = i420.data_mut();
                                yuv_helper::argb_to_i420(
                                    &frame.bgra,
                                    src_stride,
                                    dy,
                                    sy,
                                    du,
                                    su,
                                    dv,
                                    sv,
                                    w as i32,
                                    h as i32,
                                );
                                video_source.capture_frame(&VideoFrame {
                                    rotation: VideoRotation::VideoRotation0,
                                    buffer: i420,
                                    timestamp_us: 0,
                                    frame_metadata: None,
                                });
                                last_sent = Instant::now();
                            }
                            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                                disconnected_unexpectedly = true;
                                break;
                            }
                        }
                    }
                    capture.stop();
                    drop(capture);

                    if disconnected_unexpectedly
                        && !stop_flag.load(Ordering::Relaxed)
                        && !local_stop_t.load(Ordering::Relaxed)
                        && matches!(
                            stop_rx.try_recv(),
                            Err(std::sync::mpsc::TryRecvError::Empty)
                        )
                    {
                        let reason = if is_monitor {
                            "Захваченный монитор стал недоступен — демонстрация экрана остановлена"
                                .to_string()
                        } else {
                            "Захваченное окно закрыто — демонстрация экрана остановлена".to_string()
                        };
                        let flag_match = stop_flag;
                        rt_handle.spawn(async move {
                            let detached = {
                                let mut guard = session_ref.lock().await;
                                if let Some(ref mut sess) = *guard
                                    && sess
                                        .screen_capture_stop
                                        .as_ref()
                                        .is_some_and(|f| Arc::ptr_eq(f, &flag_match))
                                {
                                    Some(detach_session_screen_share_parts(sess))
                                } else {
                                    None
                                }
                            };
                            if let Some(parts) = detached {
                                finish_detached_screen_share_parts(parts, true).await;
                                set_state_screen_share_on(&state_ref, &events_tx, false);
                                let _ =
                                    events_tx.send(VoiceEngineEvent::ScreenShareEnded { reason });
                            }
                        });
                    }
                }
                Err(err) => {
                    let _ = init_tx.send(Err(err));
                }
            }
        })
        .map_err(|e| format!("failed to spawn WGC pump thread: {e}"))?;

    match init_rx.recv_timeout(Duration::from_secs(5)) {
        Ok(Ok(())) => Ok(SendStreamGuard {
            stop_tx: Some(stop_tx),
            expected_stop: None,
            join_handle: Some(join_handle),
        }),
        Ok(Err(err)) => {
            local_stop.store(true, Ordering::SeqCst);
            let _ = stop_tx.send(());
            let _ = join_handle.join();
            Err(err)
        }
        Err(_) => {
            local_stop.store(true, Ordering::SeqCst);
            let _ = stop_tx.send(());
            Err("WGC init timed out".to_string())
        }
    }
}

#[cfg(target_os = "windows")]
fn spawn_windows_wasapi_loopback_pump(
    process_id: u32,
    exclude_pid: bool,
    audio_source: NativeAudioSource,
    stop_flag: Arc<AtomicBool>,
    rt_handle: tokio::runtime::Handle,
) -> Result<SendStreamGuard, String> {
    let (mut loopback, audio_rx) = if exclude_pid {
        astra_win32::wasapi_loopback::WasapiProcessLoopbackCapture::start_system_excluding_pid(
            process_id,
        )?
    } else {
        astra_win32::wasapi_loopback::WasapiProcessLoopbackCapture::start(process_id)?
    };
    let (stop_tx, stop_rx) = std::sync::mpsc::channel::<()>();

    let join_handle = std::thread::Builder::new()
        .name(format!("astra-wasapi-livekit-pump-{process_id}"))
        .spawn(move || {
            let mut accum: Vec<i16> = Vec::with_capacity(1920);
            while !stop_flag.load(Ordering::Relaxed)
                && matches!(
                    stop_rx.try_recv(),
                    Err(std::sync::mpsc::TryRecvError::Empty)
                )
            {
                match audio_rx.recv_timeout(Duration::from_millis(15)) {
                    Ok(chunk) => {
                        let ch = usize::from(chunk.channels.max(1));
                        let frame_samples = (VOICE_SAMPLE_RATE as usize / 100) * ch;
                        accum.extend_from_slice(&chunk.pcm_i16);
                        while accum.len() >= frame_samples {
                            let slice: Vec<i16> = accum.drain(..frame_samples).collect();
                            let samples_per_channel = (frame_samples / ch) as u32;
                            let frame = AudioFrame {
                                data: Cow::Owned(slice),
                                sample_rate: VOICE_SAMPLE_RATE,
                                num_channels: chunk.channels.into(),
                                samples_per_channel,
                            };
                            let _ = rt_handle.block_on(audio_source.capture_frame(&frame));
                        }
                    }
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                    Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
                }
            }
            loopback.stop();
        })
        .map_err(|e| format!("failed to spawn WASAPI loopback pump thread: {e}"))?;

    Ok(SendStreamGuard {
        stop_tx: Some(stop_tx),
        expected_stop: None,
        join_handle: Some(join_handle),
    })
}

async fn wait_generation_changed(rx: &mut watch::Receiver<u64>, expected: u64) {
    while *rx.borrow_and_update() == expected {
        if rx.changed().await.is_err() {
            break;
        }
    }
}

fn is_auth_rejection(err: &str) -> bool {
    let lower = err.to_ascii_lowercase();
    lower.contains("401")
        || lower.contains("403")
        || lower.contains("unauthorized")
        || lower.contains("no permissions")
        || lower.contains("invalid token")
        || lower.contains("tokenformat")
        || lower.contains("access token has invalid")
}

fn truncate_char_safe(s: &str, max_chars: usize) -> String {
    if s.chars().count() > max_chars {
        let truncated: String = s.chars().take(max_chars).collect();
        format!("{truncated}...")
    } else {
        s.to_string()
    }
}

fn format_livekit_connect_error(
    last_err: &str,
    timed_out: bool,
    attempts: usize,
    total_timeout: Duration,
) -> String {
    let detail = truncate_char_safe(last_err.trim(), 160);
    if is_auth_rejection(last_err) {
        format!("Сервер отклонил токен голосового канала: {detail}")
    } else if timed_out {
        let secs = total_timeout.as_secs().max(1);
        format!(
            "Таймаут подключения к голосовому серверу ({secs} с, попыток: {attempts}): {detail}"
        )
    } else {
        format!("Не удалось подключиться к голосовому серверу: {detail}")
    }
}

fn parse_ice_servers(raw: &[serde_json::Value]) -> Vec<IceServer> {
    let mut out = Vec::new();
    for item in raw {
        let urls: Vec<String> = match item.get("urls") {
            Some(serde_json::Value::String(s)) => vec![s.clone()],
            Some(serde_json::Value::Array(arr)) => arr
                .iter()
                .filter_map(|v| v.as_str().map(ToOwned::to_owned))
                .collect(),
            _ => continue,
        };
        if urls.is_empty() {
            continue;
        }
        let username = item
            .get("username")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let password = item
            .get("credential")
            .or_else(|| item.get("password"))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        out.push(IceServer {
            urls,
            username,
            password,
        });
    }
    out
}

fn decode_video_buffer_to_gpui_bgra(
    buffer: &dyn VideoBuffer,
    max_width: u32,
) -> Option<(u32, u32, Vec<u8>)> {
    let src_w = buffer.width();
    let src_h = buffer.height();
    if src_w == 0 || src_h == 0 {
        return None;
    }
    let (dst_w, dst_h) = clamp_video_dimensions(src_w, src_h, max_width);
    let stride = dst_w * 4;
    let mut bgra = vec![0u8; (stride * dst_h) as usize];
    let mut i420 = buffer.to_i420();
    let scaled = if src_w != dst_w || src_h != dst_h {
        i420.scale(dst_w as i32, dst_h as i32)
    } else {
        i420
    };
    // `libyuv::I420ToARGB` (`VideoFormatType::ARGB`) writes `[B, G, R, A]` bytes in memory,
    // matching `gpui::RenderImage`'s BGRA byte order.
    scaled.as_ref().to_argb(
        VideoFormatType::ARGB,
        &mut bgra,
        stride,
        dst_w as i32,
        dst_h as i32,
    );
    Some((dst_w, dst_h, bgra))
}

fn clamp_video_dimensions(w: u32, h: u32, max_w: u32) -> (u32, u32) {
    if w <= max_w {
        return (w, h);
    }
    let scale = (max_w as f64) / (w as f64);
    let nw = max_w & !1;
    let nh = (((h as f64) * scale).round() as u32).max(2) & !1;
    (nw, nh)
}

#[cfg(test)]
mod tests {
    use super::*;
    use livekit::webrtc::native::yuv_helper;
    use livekit::webrtc::video_frame::I420Buffer;

    #[test]
    fn decodes_scaled_i420_to_gpui_bgra_without_cropping_or_panicking() {
        // 1920x1080 BGRA source: solid red [B=0, G=0, R=255, A=255] with a solid green marker
        // [B=0, G=255, R=0, A=255] in the bottom-right corner (outside top-left 1280x720 crop).
        let (src_w, src_h) = (1920u32, 1080u32);
        let mut src_bgra = vec![0u8; (src_w * src_h * 4) as usize];
        for y in 0..src_h {
            for x in 0..src_w {
                let idx = ((y * src_w + x) * 4) as usize;
                if x >= 1600 && y >= 900 {
                    src_bgra[idx..idx + 4].copy_from_slice(&[0, 255, 0, 255]);
                } else {
                    src_bgra[idx..idx + 4].copy_from_slice(&[0, 0, 255, 255]);
                }
            }
        }
        let mut i420 = I420Buffer::new(src_w, src_h);
        let (sy, su, sv) = i420.strides();
        let (dy, du, dv) = i420.data_mut();
        yuv_helper::argb_to_i420(
            &src_bgra,
            src_w * 4,
            dy,
            sy,
            du,
            su,
            dv,
            sv,
            src_w as i32,
            src_h as i32,
        );

        let (dst_w, dst_h, out) =
            decode_video_buffer_to_gpui_bgra(&i420, 1280).expect("decoded 1080p frame");
        assert_eq!((dst_w, dst_h), (1280, 720));

        // Top-left pixel must be red in GPUI BGRA memory order [B≈0, G≈0, R≈255, A=255].
        let tl = &out[0..4];
        assert!(
            tl[0] < 25 && tl[1] < 25 && tl[2] > 230 && tl[3] == 255,
            "expected red pixel in BGRA [B,G,R,A], got {tl:?}"
        );

        // Bottom-right pixel must reflect the scaled green corner (not a 1280x720 top-left crop).
        let br_idx = (((dst_h - 10) * dst_w + (dst_w - 10)) * 4) as usize;
        let br = &out[br_idx..br_idx + 4];
        assert!(
            br[0] < 25 && br[1] > 230 && br[2] < 25 && br[3] == 255,
            "expected scaled green bottom-right pixel in BGRA [B,G,R,A], got {br:?}"
        );

        // 1920x1 edge case where clamp_video_dimensions returns dst_h = 2 > src_h = 1 must not panic.
        let thin = I420Buffer::new_black(1920, 1);
        let (tw, th, thin_out) =
            decode_video_buffer_to_gpui_bgra(&thin, 1280).expect("decoded 1920x1 frame");
        assert_eq!((tw, th), (1280, 2));
        assert_eq!(thin_out[3], 255);
    }

    #[tokio::test]
    async fn join_room_cancelled_by_leave_room_aborts_promptly_and_stays_disconnected() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        // Accept TCP connections and hold them silent so Room::connect stays in-flight.
        let server = tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((sock, _)) = listener.accept().await {
                held.push(sock);
            }
        });

        let engine = Arc::new(LiveKitVoiceEngine::new());
        let ws_url = format!("ws://{addr}");
        let cfg = VoiceJoinConfig {
            room_id: "voice-cancel-test".into(),
            ws_url: ws_url.clone(),
            urls: vec![ws_url],
            jwt_token: "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiJ0ZXN0In0.sig".into(),
            ice_servers_json: Vec::new(),
            force_relay_ice: false,
            opus_bitrate_bps: 96_000,
            start_muted: false,
        };

        let eng_join = engine.clone();
        let join_task = tokio::spawn(async move { eng_join.join_room(cfg).await });

        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while tokio::time::Instant::now() < deadline {
            if matches!(engine.state(), VoiceConnectionState::Connecting { .. }) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(matches!(
            engine.state(),
            VoiceConnectionState::Connecting { .. }
        ));

        engine.leave_room().await.unwrap();

        let join_res = tokio::time::timeout(Duration::from_millis(800), join_task)
            .await
            .expect("join_room must abort promptly when leave_room cancels it")
            .unwrap();
        assert!(join_res.is_err());
        assert_eq!(engine.state(), VoiceConnectionState::Disconnected);
        assert!(engine.session.lock().await.is_none());
        server.abort();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn early_room_disconnect_event_cleans_up_session_and_resets_state() {
        let engine = Arc::new(LiveKitVoiceEngine::new());
        let (ev_tx, ev_rx) = mpsc::unbounded_channel::<RoomEvent>();
        ev_tx
            .send(RoomEvent::Disconnected {
                reason: livekit::DisconnectReason::ServerShutdown,
            })
            .unwrap();

        // Briefly hold `state` write lock on a background thread so an unguarded RoomEvent task
        // spawned before session commit deterministically consumes `Disconnected` while `session`
        // is still `None`.
        let state_ref = engine.state.clone();
        let (locked_tx, locked_rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _guard = state_ref.write();
            let _ = locked_tx.send(());
            std::thread::sleep(Duration::from_millis(40));
        });
        locked_rx.recv().unwrap();

        engine
            .activate_session_and_spawn_events(
                None,
                None,
                None,
                ev_rx,
                "voice-early-dc".into(),
                25,
                None,
                None,
                None,
                None,
                Arc::new(AtomicBool::new(false)),
                SessionActivationMeta::default(),
            )
            .await
            .unwrap();

        let deadline = tokio::time::Instant::now() + Duration::from_millis(500);
        while tokio::time::Instant::now() < deadline {
            if engine.state() == VoiceConnectionState::Disconnected
                && engine.session.lock().await.is_none()
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        assert_eq!(
            engine.state(),
            VoiceConnectionState::Disconnected,
            "early Disconnected event must not leave engine stuck in Connected"
        );
        assert!(
            engine.session.lock().await.is_none(),
            "early Disconnected event must tear down ActiveSession"
        );
    }

    #[tokio::test]
    async fn join_room_times_out_promptly_and_emits_failed_state() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((sock, _)) = listener.accept().await {
                held.push(sock);
            }
        });

        let engine = Arc::new(LiveKitVoiceEngine::new());
        let mut events_rx = engine.subscribe_events();
        let ws_url = format!("ws://{addr}");
        let cfg = VoiceJoinConfig {
            room_id: "voice-timeout-test".into(),
            ws_url: ws_url.clone(),
            urls: vec![ws_url.clone(), format!("{ws_url}/")],
            jwt_token: "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiJ0ZXN0In0.sig".into(),
            ice_servers_json: Vec::new(),
            force_relay_ice: false,
            opus_bitrate_bps: 96_000,
            start_muted: false,
        };

        let res = tokio::time::timeout(
            Duration::from_millis(1500),
            engine.join_room_with_timeouts(
                cfg,
                Duration::from_millis(120),
                Duration::from_millis(220),
                Duration::from_millis(550),
            ),
        )
        .await
        .expect("join_room_with_timeouts must not hang past total_timeout");
        assert!(res.is_err());

        assert!(
            matches!(engine.state(), VoiceConnectionState::Failed(_)),
            "expected Failed state after timeout (res={res:?}, gen={}), got {:?}",
            engine.join_gen.load(Ordering::SeqCst),
            engine.state()
        );

        let mut saw_failed_event = false;
        while let Ok(ev) = events_rx.try_recv() {
            if let VoiceEngineEvent::StateChanged(VoiceConnectionState::Failed(_)) = ev {
                saw_failed_event = true;
            }
        }
        assert!(saw_failed_event, "expected StateChanged(Failed) event");
        server.abort();
    }

    #[tokio::test]
    async fn audio_source_options_reflect_dsp_prefs_and_update_live_on_native_source() {
        let initial = audio_source_options_for(VoiceDspConfig {
            noise_suppression: true,
            ns_strength_pct: 0,
            voice_gate_pct: 10,
            echo_cancellation: true,
            auto_gain_control: false,
            eq_low_db: 0,
            eq_mid_db: 0,
            eq_high_db: 0,
            input_gain_pct: 100,
        });
        assert!(initial.echo_cancellation);
        assert!(
            !initial.noise_suppression,
            "ns_strength_pct == 0 must disable WebRTC NS"
        );
        assert!(!initial.auto_gain_control);

        let engine = LiveKitVoiceEngine::new();
        let src = NativeAudioSource::new(initial, VOICE_SAMPLE_RATE, 1, 100);
        *engine.active_audio_source.write() = Some(src.clone());

        let updated = VoiceDspConfig {
            noise_suppression: true,
            ns_strength_pct: 75,
            voice_gate_pct: 25,
            echo_cancellation: false,
            auto_gain_control: true,
            eq_low_db: 3,
            eq_mid_db: 0,
            eq_high_db: 2,
            input_gain_pct: 140,
        };
        engine.set_dsp_config(updated);
        assert_eq!(engine.dsp_config(), updated);

        let live_opts = src.audio_options();
        assert!(!live_opts.echo_cancellation);
        assert!(live_opts.noise_suppression);
        assert!(live_opts.auto_gain_control);
    }

    #[tokio::test]
    async fn select_input_device_rolls_back_on_missing_device_during_active_session() {
        let engine = LiveKitVoiceEngine::new();
        *engine.selected_input.write() = Some("Initial Mic".to_string());

        let (pcm_tx, _pcm_rx) = mpsc::channel::<[i16; APM_FRAME_SAMPLES]>(4);
        let (_ev_tx, ev_rx) = mpsc::unbounded_channel::<RoomEvent>();
        engine
            .activate_session_and_spawn_events(
                None,
                None,
                None,
                ev_rx,
                "voice-hotswap-test".into(),
                15,
                None,
                None,
                None,
                Some(pcm_tx),
                Arc::new(AtomicBool::new(false)),
                SessionActivationMeta::default(),
            )
            .await
            .unwrap();

        let err = engine
            .select_input_device(Some("__nonexistent_test_mic__".to_string()))
            .await
            .expect_err("selecting missing device during active session must fail");
        assert!(err.contains("не найден"), "unexpected error: {err}");
        assert_eq!(
            engine.selected_input.read().as_deref(),
            Some("Initial Mic"),
            "failed hot-swap must roll back selected_input"
        );
        {
            let guard = engine.session.lock().await;
            let sess = guard.as_ref().expect("active session must stay alive");
            assert!(sess.input_pcm_tx.is_some());
        }
        engine.teardown_active_session().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn reconnecting_and_unexpected_disconnect_reset_mute_deafen_and_emit_reason() {
        let engine = Arc::new(LiveKitVoiceEngine::new());
        let mut rx = engine.subscribe_events();
        let (ev_tx, ev_rx) = mpsc::unbounded_channel::<RoomEvent>();
        engine
            .activate_session_and_spawn_events(
                None,
                None,
                None,
                ev_rx,
                "voice-reconnect-room".into(),
                22,
                None,
                None,
                None,
                None,
                Arc::new(AtomicBool::new(false)),
                SessionActivationMeta::default(),
            )
            .await
            .unwrap();

        engine.set_deafened(true).await.unwrap();
        assert!(matches!(
            engine.state(),
            VoiceConnectionState::Connected {
                muted: true,
                deafened: true,
                ..
            }
        ));

        ev_tx.send(RoomEvent::Reconnecting).unwrap();
        let deadline = tokio::time::Instant::now() + Duration::from_millis(500);
        while tokio::time::Instant::now() < deadline {
            if matches!(
                engine.state(),
                VoiceConnectionState::Reconnecting {
                    muted: true,
                    deafened: true,
                    ..
                }
            ) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(matches!(
            engine.state(),
            VoiceConnectionState::Reconnecting {
                muted: true,
                deafened: true,
                ..
            }
        ));

        ev_tx.send(RoomEvent::Reconnected).unwrap();
        let deadline = tokio::time::Instant::now() + Duration::from_millis(500);
        while tokio::time::Instant::now() < deadline {
            if matches!(
                engine.state(),
                VoiceConnectionState::Connected {
                    muted: true,
                    deafened: true,
                    ..
                }
            ) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(matches!(
            engine.state(),
            VoiceConnectionState::Connected {
                muted: true,
                deafened: true,
                ..
            }
        ));

        ev_tx
            .send(RoomEvent::Disconnected {
                reason: DisconnectReason::DuplicateIdentity.into(),
            })
            .unwrap();

        let mut saw_unexpected = None;
        let deadline = tokio::time::Instant::now() + Duration::from_millis(800);
        while tokio::time::Instant::now() < deadline {
            if let Ok(Ok(ev)) = tokio::time::timeout(Duration::from_millis(50), rx.recv()).await
                && let VoiceEngineEvent::UnexpectedDisconnect { room_id, reason } = ev
            {
                saw_unexpected = Some((room_id, reason));
                break;
            }
        }
        let (dc_room, dc_reason) = saw_unexpected.expect("must emit UnexpectedDisconnect");
        assert_eq!(dc_room, "voice-reconnect-room");
        assert!(
            dc_reason.contains("другого устройства"),
            "reason={dc_reason}"
        );
        assert!(!engine.muted.load(Ordering::SeqCst));
        assert!(!engine.mixer.is_deafened());
        assert_eq!(engine.state(), VoiceConnectionState::Disconnected);
    }

    #[tokio::test]
    async fn leave_room_resets_mute_and_deafen_state_before_next_join() {
        let engine = LiveKitVoiceEngine::new();
        let (_ev_tx, ev_rx) = mpsc::unbounded_channel::<RoomEvent>();
        engine
            .activate_session_and_spawn_events(
                None,
                None,
                None,
                ev_rx,
                "voice-room-a".into(),
                10,
                None,
                None,
                None,
                None,
                Arc::new(AtomicBool::new(false)),
                SessionActivationMeta::default(),
            )
            .await
            .unwrap();
        engine.set_deafened(true).await.unwrap();
        assert!(engine.muted.load(Ordering::SeqCst));
        assert!(engine.mixer.is_deafened());

        engine.leave_room().await.unwrap();
        assert!(!engine.muted.load(Ordering::SeqCst));
        assert!(!engine.mixer.is_deafened());
    }

    #[tokio::test]
    async fn camera_enable_validates_disconnected_and_disabled_states() {
        let engine = LiveKitVoiceEngine::new();
        let err = engine
            .set_camera_enabled(true)
            .await
            .expect_err("camera enable while disconnected must fail cleanly");
        assert!(err.contains("Подключитесь"), "unexpected err={err}");
        assert_eq!(engine.state(), VoiceConnectionState::Disconnected);

        engine
            .select_camera_device(Some("none".into()))
            .await
            .unwrap();
        let (_ev_tx, ev_rx) = mpsc::unbounded_channel::<RoomEvent>();
        engine
            .activate_session_and_spawn_events(
                None,
                None,
                None,
                ev_rx,
                "voice-cam-disabled".into(),
                12,
                None,
                None,
                None,
                None,
                Arc::new(AtomicBool::new(false)),
                SessionActivationMeta::default(),
            )
            .await
            .unwrap();

        let err_none = engine
            .set_camera_enabled(true)
            .await
            .expect_err("camera enable with 'none' must fail cleanly");
        assert!(err_none.contains("отключена"), "unexpected err={err_none}");
        engine.leave_room().await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn camera_teardown_and_select_none_emit_track_closed_and_clear_state() {
        let engine = Arc::new(LiveKitVoiceEngine::new());
        let mut rx = engine.subscribe_events();
        let (ev_tx, ev_rx) = mpsc::unbounded_channel::<RoomEvent>();
        engine
            .activate_session_and_spawn_events(
                None,
                None,
                None,
                ev_rx,
                "voice-cam-cleanup".into(),
                18,
                None,
                None,
                None,
                None,
                Arc::new(AtomicBool::new(false)),
                SessionActivationMeta::default(),
            )
            .await
            .unwrap();

        let cam_stop = Arc::new(AtomicBool::new(false));
        {
            let mut guard = engine.session.lock().await;
            let sess = guard.as_mut().expect("active session");
            sess.camera_source = Some(NativeVideoSource::new(
                VideoResolution {
                    width: 640,
                    height: 480,
                },
                false,
            ));
            sess.camera_capture_stop = Some(cam_stop.clone());
        }
        set_state_camera_on(&engine.state, &engine.events_tx, true);

        // 1. Selecting "none" during an active stream stops capture and emits VideoTrackClosed.
        engine
            .select_camera_device(Some("none".into()))
            .await
            .unwrap();
        assert!(cam_stop.load(Ordering::SeqCst));
        let mut saw_none_closed = false;
        while let Ok(ev) = rx.try_recv() {
            if matches!(
                ev,
                VoiceEngineEvent::VideoTrackClosed {
                    kind: VideoTrackKind::Camera,
                    ..
                }
            ) {
                saw_none_closed = true;
            }
        }
        assert!(
            saw_none_closed,
            "selecting 'none' must emit VideoTrackClosed"
        );

        // 2. Switching selected camera to nonexistent device during active stream must fail cleanly
        // and roll back without touching fallback hardware when prev_cam is "none".
        let cam_stop_swap = Arc::new(AtomicBool::new(false));
        {
            let mut guard = engine.session.lock().await;
            let sess = guard.as_mut().expect("active session");
            sess.camera_source = Some(NativeVideoSource::new(
                VideoResolution {
                    width: 640,
                    height: 480,
                },
                false,
            ));
            sess.camera_capture_stop = Some(cam_stop_swap.clone());
        }
        set_state_camera_on(&engine.state, &engine.events_tx, true);
        *engine.selected_camera.write() = Some("none".into());
        let err = engine
            .select_camera_device(Some("__nonexistent_test_camera__".into()))
            .await
            .expect_err("missing target camera must error");
        assert!(
            err.contains("не найдена") || err.contains("отключена"),
            "unexpected err={err}"
        );
        assert!(cam_stop_swap.load(Ordering::SeqCst));
        assert_eq!(engine.selected_camera.read().as_deref(), Some("none"));

        let mut saw_track_closed = false;
        while let Ok(ev) = rx.try_recv() {
            if matches!(
                ev,
                VoiceEngineEvent::VideoTrackClosed {
                    kind: VideoTrackKind::Camera,
                    ..
                }
            ) {
                saw_track_closed = true;
            }
        }
        assert!(
            saw_track_closed,
            "camera cleanup must emit VideoTrackClosed"
        );

        // Re-arm active camera flag & verify UnexpectedDisconnect cleans it up too
        let cam_stop2 = Arc::new(AtomicBool::new(false));
        {
            let mut guard = engine.session.lock().await;
            let sess = guard.as_mut().expect("active session");
            sess.camera_source = Some(NativeVideoSource::new(
                VideoResolution {
                    width: 640,
                    height: 480,
                },
                false,
            ));
            sess.camera_capture_stop = Some(cam_stop2.clone());
        }
        set_state_camera_on(&engine.state, &engine.events_tx, true);
        ev_tx
            .send(RoomEvent::Disconnected {
                reason: DisconnectReason::ServerShutdown.into(),
            })
            .unwrap();

        let mut closed_on_dc = false;
        let deadline = tokio::time::Instant::now() + Duration::from_millis(800);
        while tokio::time::Instant::now() < deadline {
            if let Ok(Ok(ev)) = tokio::time::timeout(Duration::from_millis(40), rx.recv()).await
                && matches!(
                    ev,
                    VoiceEngineEvent::VideoTrackClosed {
                        kind: VideoTrackKind::Camera,
                        ..
                    }
                )
            {
                closed_on_dc = true;
                break;
            }
        }
        assert!(closed_on_dc, "disconnect must emit Camera VideoTrackClosed");
        assert!(cam_stop2.load(Ordering::SeqCst));
        assert_eq!(engine.state(), VoiceConnectionState::Disconnected);
    }

    #[tokio::test]
    async fn select_output_device_returns_error_and_preserves_previous_on_missing_device() {
        let engine = LiveKitVoiceEngine::new();
        *engine.selected_output.write() = Some("Initial Speaker".to_string());

        let err = engine
            .select_output_device(Some("__astra_missing_speaker_999__".to_string()))
            .await
            .expect_err("selecting nonexistent output device must return error");
        assert!(err.contains("не найден"), "unexpected error: {err}");
        assert_eq!(
            engine.selected_output.read().as_deref(),
            Some("Initial Speaker"),
            "failed output device switch must preserve previous selected_output"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn set_state_screen_share_on_updates_connected_and_reconnecting_and_emits_event() {
        let engine = LiveKitVoiceEngine::new();
        let mut rx = engine.subscribe_events();
        let (_ev_tx, ev_rx) = mpsc::unbounded_channel::<RoomEvent>();
        engine
            .activate_session_and_spawn_events(
                None,
                None,
                None,
                ev_rx,
                "voice-screen-state".into(),
                10,
                None,
                None,
                None,
                None,
                Arc::new(AtomicBool::new(false)),
                SessionActivationMeta::default(),
            )
            .await
            .unwrap();

        set_state_screen_share_on(&engine.state, &engine.events_tx, true);
        assert!(matches!(
            engine.state(),
            VoiceConnectionState::Connected {
                screen_share_on: true,
                ..
            }
        ));

        *engine.state.write() = VoiceConnectionState::Reconnecting {
            room_id: "voice-screen-state".into(),
            muted: false,
            deafened: false,
            camera_on: false,
            screen_share_on: true,
            noise_suppression: true,
        };
        set_state_screen_share_on(&engine.state, &engine.events_tx, false);
        assert!(matches!(
            engine.state(),
            VoiceConnectionState::Reconnecting {
                screen_share_on: false,
                ..
            }
        ));

        let mut states_seen = Vec::new();
        while let Ok(ev) = rx.try_recv() {
            if let VoiceEngineEvent::StateChanged(st) = ev {
                states_seen.push(st);
            }
        }
        assert!(states_seen.iter().any(|s| matches!(
            s,
            VoiceConnectionState::Connected {
                screen_share_on: true,
                ..
            }
        )));
        assert!(states_seen.iter().any(|s| matches!(
            s,
            VoiceConnectionState::Reconnecting {
                screen_share_on: false,
                ..
            }
        )));

        engine.leave_room().await.unwrap();
    }

    #[tokio::test]
    async fn mic_publish_failure_event_and_error_formatting() {
        assert_eq!(
            format_mic_publish_error(""),
            "Не удалось опубликовать микрофон"
        );
        assert_eq!(
            format_mic_publish_error("permission denied"),
            "Не удалось опубликовать микрофон: permission denied"
        );
        assert_eq!(
            format_mic_publish_error("Таймаут публикации микрофона (6 с)"),
            "Таймаут публикации микрофона (6 с)"
        );

        let engine = LiveKitVoiceEngine::new();
        let mut rx = engine.subscribe_events();
        let (_ev_tx, ev_rx) = mpsc::unbounded_channel::<RoomEvent>();
        engine
            .activate_session_and_spawn_events(
                None,
                None,
                None,
                ev_rx,
                "voice-mic-err".into(),
                14,
                None,
                None,
                None,
                None,
                Arc::new(AtomicBool::new(false)),
                SessionActivationMeta {
                    mic_unavailable_reason: Some("нет прав на микрофон".into()),
                    ..Default::default()
                },
            )
            .await
            .unwrap();

        let mut saw_connected_idx = None;
        let mut saw_mic_err_idx = None;
        let mut idx = 0usize;
        while let Ok(ev) = rx.try_recv() {
            match ev {
                VoiceEngineEvent::StateChanged(VoiceConnectionState::Connected { .. }) => {
                    saw_connected_idx = Some(idx);
                }
                VoiceEngineEvent::MicrophoneStatusChanged {
                    unavailable_reason: Some(reason),
                } => {
                    assert_eq!(reason, "нет прав на микрофон");
                    saw_mic_err_idx = Some(idx);
                }
                _ => {}
            }
            idx += 1;
        }
        assert!(saw_connected_idx.is_some());
        assert!(saw_mic_err_idx.is_some());
        assert!(
            saw_connected_idx < saw_mic_err_idx,
            "MicrophoneStatusChanged must fire after StateChanged(Connected)"
        );
        {
            let guard = engine.session.lock().await;
            let sess = guard.as_ref().expect("active session");
            assert_eq!(
                sess.mic_unavailable_reason.as_deref(),
                Some("нет прав на микрофон")
            );
        }

        engine.leave_room().await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn refresh_config_storage_token_refreshed_and_reconnect_eligibility() {
        for retryable in [
            DisconnectReason::JoinFailure,
            DisconnectReason::UnknownReason,
            DisconnectReason::SignalClose,
            DisconnectReason::ServerShutdown,
            DisconnectReason::Migration,
            DisconnectReason::StateMismatch,
        ] {
            assert!(should_attempt_token_refresh_reconnect(retryable, true));
            assert!(!should_attempt_token_refresh_reconnect(retryable, false));
        }
        for terminal in [
            DisconnectReason::ClientInitiated,
            DisconnectReason::DuplicateIdentity,
            DisconnectReason::ParticipantRemoved,
            DisconnectReason::RoomDeleted,
            DisconnectReason::RoomClosed,
            DisconnectReason::UserUnavailable,
            DisconnectReason::UserRejected,
        ] {
            assert!(!should_attempt_token_refresh_reconnect(terminal, true));
        }

        let engine = LiveKitVoiceEngine::new();
        let (ev_tx, ev_rx) = mpsc::unbounded_channel::<RoomEvent>();
        let initial_cfg = VoiceJoinConfig {
            room_id: "voice-jwt-room".into(),
            ws_url: "wss://lk.example.invalid".into(),
            urls: vec!["wss://lk.example.invalid".into()],
            jwt_token: "jwt-1".into(),
            ice_servers_json: Vec::new(),
            force_relay_ice: false,
            opus_bitrate_bps: 96_000,
            start_muted: false,
        };
        engine
            .activate_session_and_spawn_events(
                None,
                None,
                None,
                ev_rx,
                "voice-jwt-room".into(),
                12,
                None,
                None,
                None,
                None,
                Arc::new(AtomicBool::new(false)),
                SessionActivationMeta {
                    active_config: Some(initial_cfg.clone()),
                    ..Default::default()
                },
            )
            .await
            .unwrap();

        // Empty token errors
        let mut bad_cfg = initial_cfg.clone();
        bad_cfg.jwt_token = "  ".into();
        assert!(engine.update_refresh_config(bad_cfg).await.is_err());

        // Different room is ignored cleanly
        let mut wrong_room = initial_cfg.clone();
        wrong_room.room_id = "other-room".into();
        wrong_room.jwt_token = "jwt-other".into();
        engine.update_refresh_config(wrong_room).await.unwrap();
        assert!(
            engine
                .session
                .lock()
                .await
                .as_ref()
                .unwrap()
                .pending_refresh_config
                .is_none()
        );

        // Same token updates active_config metadata without queuing unnecessary reconnect
        let mut same_tok = initial_cfg.clone();
        same_tok.opus_bitrate_bps = 128_000;
        engine.update_refresh_config(same_tok).await.unwrap();
        {
            let guard = engine.session.lock().await;
            let sess = guard.as_ref().unwrap();
            assert!(sess.pending_refresh_config.is_none());
            assert_eq!(
                sess.active_config.as_ref().unwrap().opus_bitrate_bps,
                128_000
            );
        }

        // Newer HTTP token queues pending_refresh_config
        let mut newer_cfg = initial_cfg.clone();
        newer_cfg.jwt_token = "jwt-2".into();
        engine.update_refresh_config(newer_cfg).await.unwrap();
        {
            let guard = engine.session.lock().await;
            let sess = guard.as_ref().unwrap();
            assert_eq!(
                sess.pending_refresh_config.as_ref().unwrap().jwt_token,
                "jwt-2"
            );
        }

        // SFU TokenRefreshed updates connected_token in-place and clears matching pending_refresh_config
        let mut jwt_4_cfg = initial_cfg;
        jwt_4_cfg.jwt_token = "jwt-4".into();
        engine.update_refresh_config(jwt_4_cfg).await.unwrap();
        ev_tx
            .send(RoomEvent::TokenRefreshed {
                token: "jwt-4".into(),
            })
            .unwrap();

        let deadline = tokio::time::Instant::now() + Duration::from_millis(500);
        while tokio::time::Instant::now() < deadline {
            let guard = engine.session.lock().await;
            if guard.as_ref().is_some_and(|s| s.connected_token == "jwt-4") {
                break;
            }
            drop(guard);
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        {
            let guard = engine.session.lock().await;
            let sess = guard.as_ref().unwrap();
            assert_eq!(sess.connected_token, "jwt-4");
            assert!(sess.pending_refresh_config.is_none());
        }

        engine.leave_room().await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn disconnect_with_pending_refresh_token_transitions_to_reconnecting_and_consumes_token_once()
     {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((sock, _)) = listener.accept().await {
                held.push(sock);
            }
        });

        let engine = Arc::new(LiveKitVoiceEngine::new());
        let mut rx = engine.subscribe_events();
        let (ev_tx, ev_rx) = mpsc::unbounded_channel::<RoomEvent>();
        let ws_url = format!("ws://{addr}");

        engine
            .activate_session_and_spawn_events(
                None,
                None,
                None,
                ev_rx,
                "voice-token-dc".into(),
                18,
                None,
                None,
                None,
                None,
                Arc::new(AtomicBool::new(false)),
                SessionActivationMeta {
                    active_config: Some(VoiceJoinConfig {
                        room_id: "voice-token-dc".into(),
                        ws_url: ws_url.clone(),
                        urls: vec![ws_url.clone()],
                        jwt_token: "jwt-old".into(),
                        ice_servers_json: Vec::new(),
                        force_relay_ice: false,
                        opus_bitrate_bps: 96_000,
                        start_muted: false,
                    }),
                    reconnect_timeouts: Some((
                        Duration::from_millis(80),
                        Duration::from_millis(120),
                        Duration::from_millis(250),
                    )),
                    ..Default::default()
                },
            )
            .await
            .unwrap();

        engine
            .update_refresh_config(VoiceJoinConfig {
                room_id: "voice-token-dc".into(),
                ws_url: ws_url.clone(),
                urls: vec![ws_url],
                jwt_token: "jwt-fresh".into(),
                ice_servers_json: Vec::new(),
                force_relay_ice: false,
                opus_bitrate_bps: 96_000,
                start_muted: false,
            })
            .await
            .unwrap();

        ev_tx
            .send(RoomEvent::Disconnected {
                reason: DisconnectReason::JoinFailure.into(),
            })
            .unwrap();

        let mut saw_reconnecting = false;
        let mut unexpected_dc: Option<(String, String)> = None;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while tokio::time::Instant::now() < deadline {
            if let Ok(Ok(ev)) = tokio::time::timeout(Duration::from_millis(50), rx.recv()).await {
                match ev {
                    VoiceEngineEvent::StateChanged(VoiceConnectionState::Reconnecting {
                        ref room_id,
                        ..
                    }) if room_id == "voice-token-dc" => {
                        saw_reconnecting = true;
                    }
                    VoiceEngineEvent::UnexpectedDisconnect { room_id, reason } => {
                        unexpected_dc = Some((room_id, reason));
                        break;
                    }
                    _ => {}
                }
            }
        }
        assert!(
            saw_reconnecting,
            "disconnect with queued refreshed JWT must enter Reconnecting first"
        );
        let (dc_room, dc_reason) = unexpected_dc.expect("failed reconnect must emit disconnect");
        assert_eq!(dc_room, "voice-token-dc");
        assert!(
            dc_reason.contains("обновлённым токеном"),
            "unexpected reason: {dc_reason}"
        );
        assert_eq!(engine.state(), VoiceConnectionState::Disconnected);
        server.abort();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn audio_stream_failure_ignores_stale_id_and_falls_back_to_default() {
        let engine = Arc::new(LiveKitVoiceEngine::new());
        let mut rx = engine.subscribe_events();
        *engine.selected_input.write() = Some("USB Headset".to_string());

        let (pcm_tx, _pcm_rx) = mpsc::channel::<[i16; APM_FRAME_SAMPLES]>(4);
        let (_ev_tx, ev_rx) = mpsc::unbounded_channel::<RoomEvent>();
        let (fail_tx, fail_rx) = mpsc::unbounded_channel::<AudioStreamFailure>();
        let stop_signal = Arc::new(AtomicBool::new(false));
        engine
            .activate_session_and_spawn_events(
                None,
                None,
                None,
                ev_rx,
                "voice-fallback-test".into(),
                10,
                None,
                None,
                None,
                Some(pcm_tx),
                stop_signal.clone(),
                SessionActivationMeta {
                    input_stream_id: 42,
                    audio_fail_channel: Some((fail_tx, fail_rx)),
                    ..Default::default()
                },
            )
            .await
            .unwrap();

        // Drain initial events
        while rx.try_recv().is_ok() {}

        // 1. Stale stream ID must be ignored completely
        engine
            .handle_audio_stream_failure(
                AudioStreamFailure {
                    direction: AudioDeviceDirection::Input,
                    stream_id: 99,
                    reason: "stale callback".into(),
                },
                &stop_signal,
            )
            .await;
        assert_eq!(engine.selected_input.read().as_deref(), Some("USB Headset"));
        assert!(
            rx.try_recv().is_err(),
            "stale stream failure must not emit events"
        );

        // 2. Active stream ID resets selected_input to system default and emits AudioDeviceFallback
        engine
            .handle_audio_stream_failure(
                AudioStreamFailure {
                    direction: AudioDeviceDirection::Input,
                    stream_id: 42,
                    reason: "device disconnected".into(),
                },
                &stop_signal,
            )
            .await;

        assert_eq!(*engine.selected_input.read(), None);
        let mut fallback_ev = None;
        let mut mic_err_ev = None;
        while let Ok(ev) = rx.try_recv() {
            match ev {
                VoiceEngineEvent::AudioDeviceFallback {
                    direction,
                    previous_device,
                    new_device,
                    reason,
                } => {
                    fallback_ev = Some((direction, previous_device, new_device, reason));
                }
                VoiceEngineEvent::MicrophoneStatusChanged { unavailable_reason } => {
                    mic_err_ev = Some(unavailable_reason);
                }
                _ => {}
            }
        }
        let (dir, prev_dev, new_dev, reason) =
            fallback_ev.expect("must emit AudioDeviceFallback event");
        assert_eq!(dir, AudioDeviceDirection::Input);
        assert_eq!(prev_dev.as_deref(), Some("USB Headset"));
        assert!(reason.contains("device disconnected"), "reason={reason}");
        if let Some(resolved_name) = new_dev {
            assert!(!resolved_name.trim().is_empty());
            let guard = engine.session.lock().await;
            let sess = guard.as_ref().unwrap();
            assert_ne!(sess.input_stream_id, 0);
            assert_ne!(sess.input_stream_id, 42);
        } else {
            assert!(
                matches!(mic_err_ev, Some(Some(_))),
                "missing default input device must also emit MicrophoneStatusChanged"
            );
        }

        engine.leave_room().await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn screen_share_failure_rolls_back_tracks_stops_capture_and_resets_flag() {
        assert!(validate_windows_screen_share_target(None).is_err());
        assert!(
            validate_windows_screen_share_target(Some(&ScreenShareTarget {
                is_monitor: false,
                handle_raw: 0,
                process_id: 123,
                capture_process_audio: true,
            }))
            .is_err()
        );
        assert!(
            validate_windows_screen_share_target(Some(&ScreenShareTarget {
                is_monitor: true,
                handle_raw: 0x1234,
                process_id: 0,
                capture_process_audio: false,
            }))
            .is_ok()
        );

        let mut vid_sid = Some("TR_VS_1".to_string());
        let mut aud_sid = Some("TR_AS_1".to_string());
        let unpublished = Arc::new(parking_lot::Mutex::new(Vec::<String>::new()));
        let unpub_c = unpublished.clone();
        unpublish_sids(&mut vid_sid, &mut aud_sid, |sid| {
            let unpub = unpub_c.clone();
            async move {
                unpub.lock().push(sid);
            }
        })
        .await;
        assert_eq!(vid_sid, None);
        assert_eq!(aud_sid, None);
        assert_eq!(
            *unpublished.lock(),
            vec!["TR_VS_1".to_string(), "TR_AS_1".to_string()]
        );

        let engine = Arc::new(LiveKitVoiceEngine::new());
        let mut rx = engine.subscribe_events();
        let (_ev_tx, ev_rx) = mpsc::unbounded_channel::<RoomEvent>();
        let stop_signal = Arc::new(AtomicBool::new(false));
        engine
            .activate_session_and_spawn_events(
                None,
                None,
                None,
                ev_rx,
                "screen-rollback-test".into(),
                10,
                None,
                None,
                None,
                None,
                stop_signal,
                SessionActivationMeta::default(),
            )
            .await
            .unwrap();
        while rx.try_recv().is_ok() {}

        let active_flag = Arc::new(AtomicBool::new(false));
        {
            let mut guard = engine.session.lock().await;
            let sess = guard.as_mut().unwrap();
            sess.screen_track_sid = Some("TR_VS_2".to_string().try_into().unwrap());
            sess.screen_audio_track_sid = Some("TR_AS_2".to_string().try_into().unwrap());
            sess.screen_capture_stop = Some(active_flag.clone());
        }
        set_state_screen_share_on(&engine.state, &engine.events_tx, true);
        while rx.try_recv().is_ok() {}

        // Invalid/missing target must roll back active capture/flag before publishing or error out.
        let err = engine
            .set_screen_share_enabled(true, None)
            .await
            .expect_err("missing target must fail");
        assert!(!err.is_empty());
        assert!(active_flag.load(Ordering::SeqCst));
        {
            let guard = engine.session.lock().await;
            let sess = guard.as_ref().unwrap();
            assert!(sess.screen_track_sid.is_none());
            assert!(sess.screen_audio_track_sid.is_none());
        }
        assert!(matches!(
            engine.state(),
            VoiceConnectionState::Connected {
                screen_share_on: false,
                ..
            }
        ));
        let mut saw_false_state = false;
        while let Ok(ev) = rx.try_recv() {
            if let VoiceEngineEvent::StateChanged(VoiceConnectionState::Connected {
                screen_share_on: false,
                ..
            }) = ev
            {
                saw_false_state = true;
            }
        }
        assert!(saw_false_state);

        // Passing a valid handle without an active room must also keep screen_share_on = false.
        let no_room_err = engine
            .set_screen_share_enabled(
                true,
                Some(ScreenShareTarget {
                    is_monitor: true,
                    handle_raw: 0x100,
                    process_id: 0,
                    capture_process_audio: true,
                }),
            )
            .await
            .expect_err("no room must fail");
        assert!(no_room_err.contains("room"));
        assert!(matches!(
            engine.state(),
            VoiceConnectionState::Connected {
                screen_share_on: false,
                ..
            }
        ));

        engine.leave_room().await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn session_mutex_is_not_held_across_blocking_guard_drops_or_disable_calls() {
        let engine = Arc::new(LiveKitVoiceEngine::new());
        let (_ev_tx, ev_rx) = mpsc::unbounded_channel::<RoomEvent>();
        let stop_signal = Arc::new(AtomicBool::new(false));
        engine
            .activate_session_and_spawn_events(
                None,
                None,
                None,
                ev_rx,
                "lock-freedom-test".into(),
                10,
                None,
                None,
                None,
                None,
                stop_signal,
                SessionActivationMeta::default(),
            )
            .await
            .unwrap();

        let (cam_stop_tx, cam_stop_rx) = std::sync::mpsc::channel::<()>();
        let (in_stop_tx, in_stop_rx) = std::sync::mpsc::channel::<()>();
        let cam_flag = Arc::new(AtomicBool::new(false));
        let dropped_on_blocking_thread = Arc::new(AtomicBool::new(false));
        let dropped_flag_c = dropped_on_blocking_thread.clone();
        let worker_tid = std::thread::current().id();

        let cam_thread = std::thread::spawn(move || {
            let _ = cam_stop_rx.recv();
            std::thread::sleep(Duration::from_millis(20));
        });
        let in_thread = std::thread::spawn(move || {
            let _ = in_stop_rx.recv();
            std::thread::sleep(Duration::from_millis(40));
            dropped_flag_c.store(std::thread::current().id() != worker_tid, Ordering::SeqCst);
        });

        {
            let mut guard = engine.session.lock().await;
            let sess = guard.as_mut().unwrap();
            sess.camera_source = Some(NativeVideoSource::new(
                VideoResolution {
                    width: 640,
                    height: 480,
                },
                false,
            ));
            sess.camera_capture_stop = Some(cam_flag.clone());
            sess.camera_guard = Some(SendStreamGuard {
                stop_tx: Some(cam_stop_tx),
                expected_stop: None,
                join_handle: Some(cam_thread),
            });
            sess.input_stream_handle = Some(SendStreamGuard {
                stop_tx: Some(in_stop_tx),
                expected_stop: None,
                join_handle: Some(in_thread),
            });
        }

        // Disable camera & concurrently lock `session`: mutex acquisition must remain immediate.
        let eng_lock = engine.clone();
        let lock_probe = tokio::spawn(async move {
            let t0 = Instant::now();
            let _g = eng_lock.session.lock().await;
            t0.elapsed()
        });
        engine.set_camera_enabled(false).await.unwrap();
        let waited = lock_probe.await.unwrap();
        assert!(cam_flag.load(Ordering::SeqCst));
        assert!(waited < Duration::from_millis(50), "waited={waited:?}");

        engine.set_screen_share_enabled(false, None).await.unwrap();
        let _ = engine
            .select_output_device(Some("__nonexistent_output__".into()))
            .await;

        engine.leave_room().await.unwrap();
        assert!(dropped_on_blocking_thread.load(Ordering::SeqCst));
    }

    #[test]
    fn livekit_engine_seed_and_set_participant_volume_clamps_bounds_and_syncs_views() {
        let engine = LiveKitVoiceEngine::new();
        {
            let mut map = engine.participants.write();
            map.insert(
                "usr_1".into(),
                VoiceParticipantView {
                    identity: "usr_1".into(),
                    display_name: "Alice".into(),
                    is_speaking: false,
                    is_muted: false,
                    has_video: false,
                    has_screen: false,
                    volume: 1.0,
                },
            );
            map.insert(
                "usr_2".into(),
                VoiceParticipantView {
                    identity: "usr_2".into(),
                    display_name: "Bob".into(),
                    is_speaking: false,
                    is_muted: false,
                    has_video: false,
                    has_screen: false,
                    volume: 1.0,
                },
            );
        }

        let mut persisted = std::collections::BTreeMap::new();
        persisted.insert("usr_1".to_string(), 165u8);
        persisted.insert("usr_2".to_string(), 250u8);
        engine.seed_participant_volumes(&persisted);

        assert!((engine.participant_volume("usr_1") - 1.65).abs() < 1e-4);
        assert_eq!(engine.participant_volume("usr_2"), 2.0);
        let views = engine.participants();
        let u1 = views.iter().find(|p| p.identity == "usr_1").unwrap();
        let u2 = views.iter().find(|p| p.identity == "usr_2").unwrap();
        assert!((u1.volume - 1.65).abs() < 1e-4);
        assert_eq!(u2.volume, 2.0);

        engine.set_participant_volume("usr_1", 0.0);
        assert_eq!(engine.participant_volume("usr_1"), 0.0);
        engine.set_participant_volume("usr_2", f32::NAN);
        assert_eq!(engine.participant_volume("usr_2"), 1.0);
    }
}
