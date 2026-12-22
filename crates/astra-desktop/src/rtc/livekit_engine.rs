use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::net::{IpAddr, UdpSocket};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use futures_util::StreamExt;
use livekit::options::{
    AudioEncoding, DegradationPreference, TrackPublishOptions, VideoCodec, VideoEncoding,
};
use livekit::prelude::{
    ConnectionQuality, ConnectionState, DisconnectReason, LocalAudioTrack, LocalParticipant,
    LocalTrack, LocalTrackPublication, Participant, RemoteParticipant, RemoteTrack, Room,
    RoomEvent, RoomOptions, TrackKind, TrackSid, TrackSource,
};
use livekit::rtc_engine::SessionStats;
use livekit::track::LocalVideoTrack;
use livekit::webrtc::audio_frame::AudioFrame;
use livekit::webrtc::audio_source::RtcAudioSource;
use livekit::webrtc::audio_source::native::NativeAudioSource;
use livekit::webrtc::audio_stream::native::NativeAudioStream;
use livekit::webrtc::peer_connection_factory::{IceServer, IceTransportsType};
use livekit::webrtc::prelude::{AudioSourceOptions, VideoBuffer, VideoFormatType};
use livekit::webrtc::stats::dictionaries::IceCandidateStats;
use livekit::webrtc::stats::{
    CandidatePairStats, IceCandidateType, IceServerTransportProtocol, RtcStats, TransportStats,
};
use livekit::webrtc::video_source::native::NativeVideoSource;
use livekit::webrtc::video_source::{RtcVideoSource, VideoResolution};
use livekit::webrtc::video_stream::native::NativeVideoStream;
use nnnoiseless::FRAME_SIZE as RNNOISE_FRAME_SIZE;
use parking_lot::{Mutex, RwLock};
use tokio::sync::{broadcast, mpsc, watch};

use crate::rtc::apm::{APM_FRAME_SAMPLES, ApmReverseRingBuffer, WebRtcApmProcessor};
use crate::rtc::audio::{
    AudioDevicesSnapshot, ParticipantAudioMixer, RnnoiseVadProcessor, VOICE_SAMPLE_RATE,
    VoiceDspAtomic, VoiceDspConfig, apply_input_gain_to_i16_frame, enumerate_audio_devices,
    is_recoverable_cpal_stream_failure, spawn_cpal_input_stream_with_error_cb,
    spawn_cpal_output_stream_with_error_cb, validate_cpal_output_device,
};
use crate::rtc::{
    ActiveCameraStreamInfo, AudioDeviceDirection, CameraFps, LOCAL_CAMERA_PREVIEW_IDENTITY,
    ScreenShareFps, ScreenShareResolution, ScreenShareTarget, VideoTrackKind, VoiceConnectionState,
    VoiceEngine, VoiceEngineEvent, VoiceJoinConfig, VoiceParticipantView, bgra_to_render_image,
    camera_frame_pacing_interval, camera_max_bitrate_bps_for_fps,
    compute_screen_share_frame_dimensions, screen_share_frame_pacing_interval,
    screen_share_max_bitrate_bps,
};

const LIVEKIT_SIGNAL_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const LIVEKIT_ATTEMPT_TIMEOUT: Duration = Duration::from_secs(12);
const LIVEKIT_TOTAL_JOIN_TIMEOUT: Duration = Duration::from_secs(36);
const DEVICE_CACHE_TTL: Duration = Duration::from_secs(30);
const LIVEKIT_PUBLISH_MIC_TIMEOUT: Duration = Duration::from_secs(6);
const LIVEKIT_PUBLISH_VIDEO_TIMEOUT: Duration = Duration::from_secs(8);
const LIVEKIT_UNPUBLISH_TIMEOUT: Duration = Duration::from_secs(4);
const SCREEN_SHARE_JOIN_TIMEOUT: Duration = Duration::from_secs(3);
const AUDIO_FALLBACK_RETRY_DELAY: Duration = Duration::from_millis(250);
const LIVEKIT_ROOM_CLOSE_TIMEOUT: Duration = Duration::from_secs(3);
const LIVEKIT_RECONNECTING_STALL_TIMEOUT: Duration = Duration::from_secs(25);

const CAMERA_MAX_WIDTH: u32 = 1280;
const CAMERA_MAX_HEIGHT: u32 = 720;
const CAMERA_PREVIEW_MAX_WIDTH: u32 = 640;
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
const SCREEN_PREVIEW_MAX_WIDTH: u32 = 960;
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
const SCREEN_PREVIEW_MAX_HEIGHT: u32 = 540;
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
const SCREEN_PREVIEW_MIN_INTERVAL: Duration = Duration::from_millis(66);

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
    reconnecting_stall_timeout: Option<Duration>,
    join_origin: Option<Instant>,
    connected_at: Option<Instant>,
    audio_fail_channel: Option<(
        mpsc::UnboundedSender<AudioStreamFailure>,
        mpsc::UnboundedReceiver<AudioStreamFailure>,
    )>,
}

struct OpenedAudioStreams {
    pcm_tx: mpsc::Sender<[i16; APM_FRAME_SAMPLES]>,
    pcm_rx: mpsc::Receiver<[i16; APM_FRAME_SAMPLES]>,
    audio_fail_tx: mpsc::UnboundedSender<AudioStreamFailure>,
    audio_fail_rx: mpsc::UnboundedReceiver<AudioStreamFailure>,
    input_guard: Option<SendStreamGuard>,
    input_stream_id: u64,
    input_err: Option<String>,
    output_guard: Option<SendStreamGuard>,
    output_stream_id: u64,
    mic_open_ms: u64,
    speaker_open_ms: u64,
    warmed_before_join: bool,
}

struct PendingAudioWarmup {
    room_id: String,
    cancel: Arc<AtomicBool>,
    handle: tokio::task::JoinHandle<OpenedAudioStreams>,
}

struct CachedAudioDevices {
    cached_at: Instant,
    selected_input: Option<String>,
    selected_output: Option<String>,
    snapshot: AudioDevicesSnapshot,
}

#[derive(Clone, Copy)]
struct RoomConnectTimeouts {
    signal: Duration,
    attempt: Duration,
    total: Duration,
}

fn discard_audio_open_handle(
    handle: tokio::task::JoinHandle<OpenedAudioStreams>,
    cancel: Arc<AtomicBool>,
) {
    cancel.store(true, Ordering::SeqCst);
    if let Ok(rt) = tokio::runtime::Handle::try_current() {
        rt.spawn(async move {
            if let Ok(streams) = handle.await
                && (streams.input_guard.is_some() || streams.output_guard.is_some())
            {
                let in_guard = streams.input_guard;
                let out_guard = streams.output_guard;
                let _ = tokio::task::spawn_blocking(move || drop((in_guard, out_guard))).await;
            }
        });
    } else {
        handle.abort();
    }
}

fn discard_pending_audio_warmup(warmup: PendingAudioWarmup) {
    discard_audio_open_handle(warmup.handle, warmup.cancel);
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
    screen_video_source: Option<NativeVideoSource>,
    screen_audio_source: Option<NativeAudioSource>,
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

impl SendStreamGuard {
    fn signal_stop(&mut self) {
        if let Some(flag) = self.expected_stop.take() {
            flag.store(true, Ordering::SeqCst);
        }
        if let Some(tx) = self.stop_tx.take() {
            let _ = tx.send(());
        }
    }

    fn join_blocking(mut self) {
        self.signal_stop();
        if let Some(handle) = self.join_handle.take()
            && handle.thread().id() != std::thread::current().id()
        {
            let _ = handle.join();
        }
    }
}

impl Drop for SendStreamGuard {
    fn drop(&mut self) {
        self.signal_stop();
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

/// Runs the 4-stage live capture DSP pipeline on a 10 ms 48 kHz mono frame:
/// 1) `APM_pre` (HPF + AEC3, without AGC2);
/// 2) `RnnoiseVadProcessor` (RNNoise -> hybrid Voice Gate -> 3-Band EQ);
/// 3) `APM_agc` (AGC2 strictly AFTER RNNoise + Gate so pause noise is never amplified);
/// 4) manual `input_gain_pct` (0..=200% with soft limiter) strictly AFTER AGC2.
pub(crate) fn process_voice_capture_frame(
    raw_frame: &mut [i16; APM_FRAME_SAMPLES],
    cfg: VoiceDspConfig,
    apm: &mut WebRtcApmProcessor,
    rnnoise_vad: &mut RnnoiseVadProcessor,
    f32_frame: &mut [f32; RNNOISE_FRAME_SIZE],
) -> ([i16; APM_FRAME_SAMPLES], bool) {
    if let Err(err) = apm.process_pre_frame(raw_frame, cfg) {
        tracing::warn!(%err, "WebRTC APM pre capture frame error");
    }
    for (dst, &s) in f32_frame.iter_mut().zip(raw_frame.iter()) {
        *dst = f32::from(s) / 32_768.0;
    }
    let (mut pcm, speaking) = rnnoise_vad.process_single_frame_pre_gain(f32_frame, cfg);
    if cfg.input_gain_pct > 0 {
        if let Err(err) = apm.process_post_agc_frame(&mut pcm, cfg) {
            tracing::warn!(%err, "WebRTC APM post AGC2 capture frame error");
        }
        apply_input_gain_to_i16_frame(&mut pcm, cfg.input_gain_pct);
    }
    (pcm, speaking)
}

fn audio_source_options_for(_cfg: VoiceDspConfig) -> AudioSourceOptions {
    // Disable libwebrtc's internal APM on NativeAudioSource because Astra runs its own
    // 4-stage DSP pipeline (AEC3 -> RNNoise/Gate/EQ -> post-AGC2 -> gain) upstream.
    AudioSourceOptions {
        echo_cancellation: false,
        noise_suppression: false,
        auto_gain_control: false,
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

async fn close_room_bounded(room: Room) {
    if tokio::time::timeout(LIVEKIT_ROOM_CLOSE_TIMEOUT, room.close())
        .await
        .is_err()
    {
        tracing::warn!("Timed out closing LiveKit room; detaching stalled session");
    }
}

fn stop_all_remote_video_tasks(
    active_video_stoppers: &Mutex<HashMap<(String, VideoTrackKind), Arc<AtomicBool>>>,
    ev_tx: &broadcast::Sender<VoiceEngineEvent>,
) {
    let leftover: Vec<(String, VideoTrackKind, Arc<AtomicBool>)> = active_video_stoppers
        .lock()
        .drain()
        .map(|((id, k), f)| (id, k, f))
        .collect();
    for (id, kind, flag) in leftover {
        flag.store(true, Ordering::SeqCst);
        let _ = ev_tx.send(VoiceEngineEvent::VideoTrackClosed { identity: id, kind });
    }
}

fn stop_all_remote_audio_tasks(
    active_audio_stoppers: &Mutex<HashMap<String, (String, Arc<AtomicBool>)>>,
) {
    let leftover: Vec<Arc<AtomicBool>> = active_audio_stoppers
        .lock()
        .drain()
        .map(|(_, (_, f))| f)
        .collect();
    for flag in leftover {
        flag.store(true, Ordering::SeqCst);
    }
}

#[allow(clippy::too_many_arguments)]
async fn prepare_detached_room_for_reconnect(
    dc_room_id: String,
    dead_room: Option<Room>,
    cam_parts: DetachedCameraParts,
    screen_parts: DetachedScreenShareParts,
    active_video_stoppers: &Mutex<HashMap<(String, VideoTrackKind), Arc<AtomicBool>>>,
    active_audio_stoppers: &Mutex<HashMap<String, (String, Arc<AtomicBool>)>>,
    parts_ref: &RwLock<HashMap<String, VoiceParticipantView>>,
    mixer_ref: &ParticipantAudioMixer,
    muted_ref: &AtomicBool,
    dsp_config: &VoiceDspAtomic,
    state_ref: &RwLock<VoiceConnectionState>,
    ev_tx: &broadcast::Sender<VoiceEngineEvent>,
) {
    let had_screen_share = screen_parts.had_screen_share;
    finish_detached_camera_parts(cam_parts, ev_tx, false).await;
    finish_detached_screen_share_parts(screen_parts, ev_tx, false).await;
    if had_screen_share {
        let _ = ev_tx.send(VoiceEngineEvent::ScreenShareEnded {
            reason: "Демонстрация экрана остановлена из-за переподключения к голосовому серверу"
                .to_string(),
        });
    }
    stop_all_remote_video_tasks(active_video_stoppers, ev_tx);
    stop_all_remote_audio_tasks(active_audio_stoppers);
    parts_ref.write().clear();
    mixer_ref.clear();
    let _ = ev_tx.send(VoiceEngineEvent::ParticipantsChanged(Vec::new()));

    let reconnecting = VoiceConnectionState::Reconnecting {
        room_id: dc_room_id,
        muted: muted_ref.load(Ordering::Relaxed),
        deafened: mixer_ref.is_deafened(),
        camera_on: false,
        screen_share_on: false,
        noise_suppression: dsp_config.load().noise_suppression,
    };
    *state_ref.write() = reconnecting.clone();
    let _ = ev_tx.send(VoiceEngineEvent::StateChanged(reconnecting));

    if let Some(r) = dead_room {
        close_room_bounded(r).await;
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
    camera_fps: Arc<RwLock<CameraFps>>,
    screen_preview_enabled: Arc<AtomicBool>,
    warm_runtime: Arc<RwLock<Option<Arc<livekit::rtc_engine::lk_runtime::LkRuntime>>>>,
    cached_devices: Arc<RwLock<Option<CachedAudioDevices>>>,
    prewarm_in_flight: Arc<AtomicBool>,
    pending_audio_warmup: Arc<Mutex<Option<PendingAudioWarmup>>>,
    join_clock: Arc<Mutex<Option<(String, Instant)>>>,
    session: Arc<tokio::sync::Mutex<Option<ActiveSession>>>,
    join_gen: Arc<AtomicU64>,
    stream_seq: Arc<AtomicU64>,
    gen_tx: Arc<watch::Sender<u64>>,
    events_tx: broadcast::Sender<VoiceEngineEvent>,
}

struct ConnectedLivekitRoom {
    room: Room,
    events: mpsc::UnboundedReceiver<RoomEvent>,
    initial_ping_ms: u32,
    published_with_join: bool,
    connect_ms: u64,
    ws_url: String,
    transport: IceTransportsType,
}

impl LiveKitVoiceEngine {
    pub fn new() -> Self {
        astra_core::net::tls::ensure_rustls_provider();
        let (events_tx, _) = broadcast::channel(1024);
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
            camera_fps: Arc::new(RwLock::new(CameraFps::default())),
            screen_preview_enabled: Arc::new(AtomicBool::new(true)),
            warm_runtime: Arc::new(RwLock::new(None)),
            cached_devices: Arc::new(RwLock::new(None)),
            prewarm_in_flight: Arc::new(AtomicBool::new(false)),
            pending_audio_warmup: Arc::new(Mutex::new(None)),
            join_clock: Arc::new(Mutex::new(None)),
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

    fn ensure_warm_runtime_sync(&self) {
        if self.warm_runtime.read().is_none() {
            let rt = livekit::rtc_engine::lk_runtime::LkRuntime::instance();
            *self.warm_runtime.write() = Some(rt);
        }
    }

    fn take_or_start_join_clock(&self, room_id: &str) -> (Instant, bool) {
        let mut guard = self.join_clock.lock();
        if let Some((stored_room, started)) = guard.take()
            && stored_room == room_id
            && started.elapsed() < Duration::from_secs(30)
        {
            return (started, true);
        }
        (Instant::now(), false)
    }

    async fn prewarm_passive_now(&self) {
        let runtime_missing = self.warm_runtime.read().is_none();
        let sel_in_now = self.selected_input.read().clone();
        let sel_out_now = self.selected_output.read().clone();
        let devices_stale = self.cached_devices.read().as_ref().is_none_or(|entry| {
            entry.cached_at.elapsed() >= DEVICE_CACHE_TTL
                || entry.selected_input != sel_in_now
                || entry.selected_output != sel_out_now
        });
        if !runtime_missing && !devices_stale {
            return;
        }
        if self.prewarm_in_flight.swap(true, Ordering::AcqRel) {
            return;
        }
        let engine = self.clone();
        let started = Instant::now();
        let _ = tokio::task::spawn_blocking(move || {
            engine.ensure_warm_runtime_sync();
            let sel_in = engine.selected_input.read().clone();
            let sel_out = engine.selected_output.read().clone();
            let snap = enumerate_audio_devices(sel_in.as_deref(), sel_out.as_deref());
            *engine.cached_devices.write() = Some(CachedAudioDevices {
                cached_at: Instant::now(),
                selected_input: sel_in,
                selected_output: sel_out,
                snapshot: snap,
            });
            engine.prewarm_in_flight.store(false, Ordering::Release);
            tracing::debug!(
                target: "astra_voice_perf",
                stage = "prewarm_passive",
                elapsed_ms = started.elapsed().as_millis() as u64,
                "Warmed LkRuntime and audio device cache (mic-free)"
            );
        })
        .await;
        self.prewarm_in_flight.store(false, Ordering::Release);
    }

    fn spawn_parallel_audio_open(
        &self,
        cancel: Arc<AtomicBool>,
        warmed_before_join: bool,
    ) -> tokio::task::JoinHandle<OpenedAudioStreams> {
        let eng = self.clone();
        let in_name = self.selected_input.read().clone();
        let out_name = self.selected_output.read().clone();
        self.reverse_ring.drain_discard();
        tokio::spawn(async move {
            let (audio_fail_tx, audio_fail_rx) = mpsc::unbounded_channel::<AudioStreamFailure>();
            let (pcm_tx, pcm_rx) = mpsc::channel::<[i16; APM_FRAME_SAMPLES]>(32);

            let in_fut = async {
                let t0 = Instant::now();
                let res = eng
                    .start_input_device_thread_checked_for_name(
                        in_name,
                        pcm_tx.clone(),
                        true,
                        Some(audio_fail_tx.clone()),
                    )
                    .await;
                (res, t0.elapsed().as_millis() as u64)
            };
            let out_fut = async {
                let t0 = Instant::now();
                let res = eng
                    .start_output_device_thread_checked_for_name(
                        out_name,
                        true,
                        Some(audio_fail_tx.clone()),
                    )
                    .await;
                (res, t0.elapsed().as_millis() as u64)
            };
            let ((in_res, mic_open_ms), (out_res, speaker_open_ms)) = tokio::join!(in_fut, out_fut);

            if cancel.load(Ordering::Acquire) {
                let in_g = in_res.ok().map(|(g, _, _)| g);
                let out_g = out_res.ok().map(|(g, _, _)| g);
                if in_g.is_some() || out_g.is_some() {
                    let _ = tokio::task::spawn_blocking(move || drop((in_g, out_g))).await;
                }
                return OpenedAudioStreams {
                    pcm_tx,
                    pcm_rx,
                    audio_fail_tx,
                    audio_fail_rx,
                    input_guard: None,
                    input_stream_id: 0,
                    input_err: None,
                    output_guard: None,
                    output_stream_id: 0,
                    mic_open_ms,
                    speaker_open_ms,
                    warmed_before_join,
                };
            }

            let (input_guard, input_stream_id, input_err) = match in_res {
                Ok((guard, id, _resolved)) => (Some(guard), id, None),
                Err(err) => {
                    tracing::warn!(%err, "cpal microphone stream unavailable");
                    (None, 0, Some(format!("Микрофон недоступен: {err}")))
                }
            };
            let (output_guard, output_stream_id) = match out_res {
                Ok((guard, id, _resolved)) => (Some(guard), id),
                Err(err) => {
                    tracing::warn!(%err, "cpal speaker stream unavailable");
                    (None, 0)
                }
            };

            OpenedAudioStreams {
                pcm_tx,
                pcm_rx,
                audio_fail_tx,
                audio_fail_rx,
                input_guard,
                input_stream_id,
                input_err,
                output_guard,
                output_stream_id,
                mic_open_ms,
                speaker_open_ms,
                warmed_before_join,
            }
        })
    }

    async fn connect_livekit_room(
        &self,
        config: &VoiceJoinConfig,
        my_gen: u64,
        gen_rx: &mut watch::Receiver<u64>,
        timeouts: RoomConnectTimeouts,
        prepublish_audio_source: Option<&NativeAudioSource>,
        join_origin: Instant,
    ) -> Result<ConnectedLivekitRoom, String> {
        self.ensure_warm_runtime_sync();
        let allow_ipv6 = detect_local_ipv6_route();
        let ice_all = filter_ice_servers_for_transport(
            &config.ice_servers_json,
            IceTransportsType::All,
            allow_ipv6,
        );
        let ice_relay = filter_ice_servers_for_transport(
            &config.ice_servers_json,
            IceTransportsType::Relay,
            allow_ipv6,
        );
        let can_relay_fallback = has_relay_ice_server(&ice_relay);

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

        let mut connected_res: Option<(
            Room,
            mpsc::UnboundedReceiver<RoomEvent>,
            bool,
            String,
            IceTransportsType,
        )> = None;
        let mut last_err = "no LiveKit URLs available".to_string();
        let mut attempts = 0usize;
        let mut timed_out = false;
        let connect_start = Instant::now();
        let overall_deadline = tokio::time::Instant::now() + timeouts.total;

        'outer: for ws_url in &urls {
            let mut transport_queue = if config.force_relay_ice {
                vec![IceTransportsType::Relay]
            } else {
                vec![IceTransportsType::All]
            };
            let mut t_idx = 0usize;
            while t_idx < transport_queue.len() {
                let transport = transport_queue[t_idx];
                t_idx += 1;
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
                let per_attempt = remaining.min(timeouts.attempt);
                let ice_for_attempt = if transport == IceTransportsType::Relay {
                    ice_relay.clone()
                } else {
                    ice_all.clone()
                };
                let ice_urls_summary = summarize_ice_server_urls(&ice_for_attempt);

                let mut allow_prepublish = prepublish_audio_source.is_some();
                loop {
                    let rem_now =
                        overall_deadline.saturating_duration_since(tokio::time::Instant::now());
                    if rem_now.is_zero() {
                        timed_out = true;
                        break 'outer;
                    }
                    let attempt_budget = rem_now.min(per_attempt);
                    let signal_budget = timeouts.signal.min(attempt_budget);
                    let mut opts = RoomOptions::default();
                    opts.auto_subscribe = true;
                    opts.adaptive_stream = false;
                    opts.dynacast = false;
                    opts.single_peer_connection = true;
                    opts.join_retries = 0;
                    opts.connect_timeout = signal_budget;
                    opts.rtc_config.ice_servers = ice_for_attempt.clone();
                    opts.rtc_config.ice_transport_type = transport;
                    if allow_prepublish && let Some(src) = prepublish_audio_source {
                        let local_mic = LocalAudioTrack::create_audio_track(
                            "mic",
                            RtcAudioSource::Native(src.clone()),
                        );
                        if config.start_muted {
                            local_mic.mute();
                        }
                        opts.publish_tracks = vec![(
                            LocalTrack::Audio(local_mic),
                            mic_publish_options(config.opus_bitrate_bps),
                        )];
                    }

                    tracing::info!(
                        target: "astra_voice_ice",
                        stage = "attempt_start",
                        attempt = attempts,
                        ws_url = %ws_url,
                        transport = ?transport,
                        publish_with_join = allow_prepublish,
                        allow_ipv6,
                        signal_timeout_ms = signal_budget.as_millis() as u64,
                        attempt_timeout_ms = attempt_budget.as_millis() as u64,
                        ice_urls = ?ice_urls_summary,
                        "Starting LiveKit Room::connect attempt"
                    );

                    let attempt_started = Instant::now();
                    let connect_res = tokio::select! {
                        biased;
                        _ = wait_generation_changed(gen_rx, my_gen) => {
                            return Err("Подключение отменено".into());
                        }
                        res = tokio::time::timeout(
                            attempt_budget,
                            Room::connect(ws_url, &config.jwt_token, opts),
                        ) => res,
                    };
                    let attempt_elapsed = attempt_started.elapsed();
                    let attempt_ms = attempt_elapsed.as_millis() as u64;
                    let t_plus_ms = join_origin.elapsed().as_millis() as u64;

                    match connect_res {
                        Ok(Ok((room, room_events))) => {
                            tracing::info!(
                                target: "astra_voice_perf",
                                stage = "room_connect_attempt",
                                ws_url = %ws_url,
                                transport = ?transport,
                                publish_with_join = allow_prepublish,
                                allow_ipv6,
                                ice_servers = ice_for_attempt.len(),
                                attempt_ms,
                                t_plus_ms,
                                ok = true,
                                "Room::connect succeeded"
                            );
                            tracing::info!(
                                target: "astra_voice_ice",
                                stage = "attempt_connected",
                                attempt = attempts,
                                ws_url = %ws_url,
                                transport = ?transport,
                                attempt_ms,
                                t_plus_ms,
                                ice_urls = ?ice_urls_summary,
                                "LiveKit Room::connect established signaling and ICE"
                            );
                            connected_res = Some((
                                room,
                                room_events,
                                allow_prepublish,
                                ws_url.clone(),
                                transport,
                            ));
                            break 'outer;
                        }
                        Ok(Err(err)) => {
                            let err_str = err.to_string();
                            let failure_kind =
                                classify_livekit_connect_failure(&err_str, false, attempt_elapsed);
                            tracing::warn!(
                                target: "astra_voice_perf",
                                stage = "room_connect_attempt",
                                ws_url = %ws_url,
                                transport = ?transport,
                                publish_with_join = allow_prepublish,
                                allow_ipv6,
                                attempt_ms,
                                t_plus_ms,
                                ok = false,
                                %err,
                                "Room::connect attempt failed"
                            );
                            tracing::warn!(
                                target: "astra_voice_ice",
                                stage = "attempt_failed",
                                attempt = attempts,
                                ?failure_kind,
                                ws_url = %ws_url,
                                transport = ?transport,
                                attempt_ms,
                                t_plus_ms,
                                ice_urls = ?ice_urls_summary,
                                error = %err_str,
                                "LiveKit Room::connect attempt failed"
                            );
                            if allow_prepublish && is_publish_with_join_fallback_error(&err_str) {
                                allow_prepublish = false;
                                continue;
                            }
                            last_err = err_str.clone();
                            if is_auth_rejection(&err_str) {
                                break 'outer;
                            }
                            if transport == IceTransportsType::All
                                && can_relay_fallback
                                && !is_fast_signaling_failure(&err_str, attempt_elapsed)
                                && !transport_queue.contains(&IceTransportsType::Relay)
                            {
                                transport_queue.push(IceTransportsType::Relay);
                            }
                            break;
                        }
                        Err(_elapsed) => {
                            timed_out = true;
                            tracing::warn!(
                                target: "astra_voice_perf",
                                stage = "room_connect_attempt",
                                ws_url = %ws_url,
                                transport = ?transport,
                                publish_with_join = allow_prepublish,
                                allow_ipv6,
                                attempt_ms,
                                t_plus_ms,
                                ok = false,
                                timeout = true,
                                "Room::connect attempt timed out"
                            );
                            tracing::warn!(
                                target: "astra_voice_ice",
                                stage = "attempt_failed",
                                attempt = attempts,
                                failure_kind = ?LivekitConnectFailureKind::IceOrDtlsTimeout,
                                ws_url = %ws_url,
                                transport = ?transport,
                                attempt_ms,
                                t_plus_ms,
                                ice_urls = ?ice_urls_summary,
                                "LiveKit Room::connect timed out waiting for ICE/DTLS"
                            );
                            last_err = format!("таймаут подключения к {ws_url}");
                            if transport == IceTransportsType::All
                                && can_relay_fallback
                                && !transport_queue.contains(&IceTransportsType::Relay)
                            {
                                transport_queue.push(IceTransportsType::Relay);
                            }
                            break;
                        }
                    }
                }
            }
        }

        let Some((room, room_events, published_with_join, connected_ws_url, connected_transport)) =
            connected_res
        else {
            return Err(format_livekit_connect_error(
                &last_err,
                timed_out,
                attempts,
                timeouts.total,
            ));
        };

        if !self.is_generation_current(my_gen) {
            close_room_bounded(room).await;
            return Err("Подключение отменено".into());
        }

        let connect_ms = connect_start.elapsed().as_millis() as u64;
        let initial_ping_ms = (connect_ms as u32).clamp(4, 999);
        Ok(ConnectedLivekitRoom {
            room,
            events: room_events,
            initial_ping_ms,
            published_with_join,
            connect_ms,
            ws_url: connected_ws_url,
            transport: connected_transport,
        })
    }

    async fn publish_local_microphone_with_source(
        &self,
        room: &Room,
        audio_source: NativeAudioSource,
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
        let local_mic = LocalAudioTrack::create_audio_track(
            "mic",
            RtcAudioSource::Native(audio_source.clone()),
        );
        let pub_opts = mic_publish_options(opus_bitrate_bps);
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

    async fn ensure_room_microphone_published(
        &self,
        room: &Room,
        audio_source: NativeAudioSource,
        opus_bitrate_bps: u32,
        start_muted: bool,
        my_gen: u64,
        gen_rx: &mut watch::Receiver<u64>,
    ) -> Result<
        (
            NativeAudioSource,
            Option<LocalTrackPublication>,
            Option<String>,
            bool,
            u64,
        ),
        String,
    > {
        if let Some(pub_track) = room
            .local_participant()
            .track_publications()
            .into_values()
            .find(|p| p.source() == TrackSource::Microphone)
        {
            if start_muted && !pub_track.is_muted() {
                pub_track.mute();
            } else if !start_muted && pub_track.is_muted() {
                pub_track.unmute();
            }
            return Ok((audio_source, Some(pub_track), None, true, 0));
        }
        let pub_started = Instant::now();
        let (src, pub_track, err) = self
            .publish_local_microphone_with_source(
                room,
                audio_source,
                opus_bitrate_bps,
                start_muted,
                my_gen,
                gen_rx,
            )
            .await?;
        let pub_ms = pub_started.elapsed().as_millis() as u64;
        Ok((src, pub_track, err, false, pub_ms))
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
        let (join_origin, warmed_clock) = self.take_or_start_join_clock(&config.room_id);
        self.teardown_active_session_internal(false).await;
        self.muted.store(config.start_muted, Ordering::SeqCst);
        self.mixer.set_deafened(false);
        self.participants.write().clear();
        self.mixer.clear();
        if !self.is_generation_current(my_gen) {
            self.cancel_join_audio_warmup();
            return Err("Подключение отменено".into());
        }

        let connecting = VoiceConnectionState::Connecting {
            room_id: config.room_id.clone(),
        };
        *self.state.write() = connecting.clone();
        self.emit_event(VoiceEngineEvent::StateChanged(connecting));

        struct JoinAttemptRollbackGuard {
            state: Arc<RwLock<VoiceConnectionState>>,
            active_audio_source: Arc<RwLock<Option<NativeAudioSource>>>,
            events_tx: broadcast::Sender<VoiceEngineEvent>,
            join_gen: Arc<AtomicU64>,
            expected_gen: u64,
            audio_cancel: Option<Arc<AtomicBool>>,
            audio_handle: Option<tokio::task::JoinHandle<OpenedAudioStreams>>,
            stop_signal: Option<Arc<AtomicBool>>,
            room: Option<Room>,
            input_guard: Option<SendStreamGuard>,
            output_guard: Option<SendStreamGuard>,
            armed: bool,
        }

        impl JoinAttemptRollbackGuard {
            fn disarm(&mut self) {
                self.armed = false;
            }

            async fn rollback_now(&mut self, update_disconnected_state: bool) {
                if !self.armed {
                    return;
                }
                self.armed = false;
                if let Some(flag) = self.stop_signal.take() {
                    flag.store(true, Ordering::SeqCst);
                }
                if self.join_gen.load(Ordering::Acquire) == self.expected_gen {
                    *self.active_audio_source.write() = None;
                }
                let audio_cancel = self.audio_cancel.take();
                if let Some(ref cancel) = audio_cancel {
                    cancel.store(true, Ordering::Release);
                }
                if let Some(handle) = self.audio_handle.take() {
                    discard_audio_open_handle(
                        handle,
                        audio_cancel.unwrap_or_else(|| Arc::new(AtomicBool::new(true))),
                    );
                }
                let in_g = self.input_guard.take();
                let out_g = self.output_guard.take();
                if in_g.is_some() || out_g.is_some() {
                    let _ = tokio::task::spawn_blocking(move || drop((in_g, out_g))).await;
                }
                if let Some(room) = self.room.take() {
                    close_room_bounded(room).await;
                }
                if update_disconnected_state
                    && self.join_gen.load(Ordering::Acquire) == self.expected_gen
                    && matches!(*self.state.read(), VoiceConnectionState::Connecting { .. })
                {
                    *self.state.write() = VoiceConnectionState::Disconnected;
                    let _ = self.events_tx.send(VoiceEngineEvent::StateChanged(
                        VoiceConnectionState::Disconnected,
                    ));
                }
            }
        }

        impl Drop for JoinAttemptRollbackGuard {
            fn drop(&mut self) {
                if !self.armed {
                    return;
                }
                self.armed = false;
                if let Some(flag) = self.stop_signal.take() {
                    flag.store(true, Ordering::SeqCst);
                }
                if self.join_gen.load(Ordering::Acquire) == self.expected_gen {
                    *self.active_audio_source.write() = None;
                }
                let audio_cancel = self.audio_cancel.take();
                if let Some(ref cancel) = audio_cancel {
                    cancel.store(true, Ordering::Release);
                }
                if let Some(handle) = self.audio_handle.take() {
                    discard_audio_open_handle(
                        handle,
                        audio_cancel.unwrap_or_else(|| Arc::new(AtomicBool::new(true))),
                    );
                }
                let in_g = self.input_guard.take();
                let out_g = self.output_guard.take();
                if in_g.is_some() || out_g.is_some() {
                    if let Ok(rt) = tokio::runtime::Handle::try_current() {
                        rt.spawn_blocking(move || drop((in_g, out_g)));
                    } else {
                        drop((in_g, out_g));
                    }
                }
                if let Some(room) = self.room.take()
                    && let Ok(rt) = tokio::runtime::Handle::try_current()
                {
                    rt.spawn(async move {
                        close_room_bounded(room).await;
                    });
                }
                if self.join_gen.load(Ordering::Acquire) == self.expected_gen
                    && matches!(*self.state.read(), VoiceConnectionState::Connecting { .. })
                {
                    *self.state.write() = VoiceConnectionState::Disconnected;
                    let _ = self.events_tx.send(VoiceEngineEvent::StateChanged(
                        VoiceConnectionState::Disconnected,
                    ));
                }
            }
        }

        let mut join_rollback = JoinAttemptRollbackGuard {
            state: self.state.clone(),
            active_audio_source: self.active_audio_source.clone(),
            events_tx: self.events_tx.clone(),
            join_gen: self.join_gen.clone(),
            expected_gen: my_gen,
            audio_cancel: None,
            audio_handle: None,
            stop_signal: None,
            room: None,
            input_guard: None,
            output_guard: None,
            armed: true,
        };

        let audio_source = NativeAudioSource::new(
            audio_source_options_for(self.dsp_config.load()),
            VOICE_SAMPLE_RATE,
            1,
            0,
        );

        let maybe_warmup = {
            let mut w_guard = self.pending_audio_warmup.lock();
            w_guard.take()
        };
        let (audio_cancel, audio_handle, warmed_before_join) = match maybe_warmup {
            Some(w) if w.room_id == config.room_id && !w.cancel.load(Ordering::Acquire) => {
                (w.cancel, w.handle, true)
            }
            Some(other) => {
                discard_pending_audio_warmup(other);
                let cancel = Arc::new(AtomicBool::new(false));
                let handle = self.spawn_parallel_audio_open(cancel.clone(), false);
                (cancel, handle, warmed_clock)
            }
            None => {
                let cancel = Arc::new(AtomicBool::new(false));
                let handle = self.spawn_parallel_audio_open(cancel.clone(), false);
                (cancel, handle, warmed_clock)
            }
        };
        join_rollback.audio_cancel = Some(audio_cancel);
        join_rollback.audio_handle = Some(audio_handle);

        let ConnectedLivekitRoom {
            room,
            events: room_events,
            initial_ping_ms,
            published_with_join: _prepub_ok,
            connect_ms,
            ws_url: connected_ws_url,
            transport: connected_transport,
        } = match self
            .connect_livekit_room(
                &config,
                my_gen,
                &mut gen_rx,
                RoomConnectTimeouts {
                    signal: signal_timeout,
                    attempt: attempt_timeout,
                    total: total_timeout,
                },
                Some(&audio_source),
                join_origin,
            )
            .await
        {
            Ok(res) => res,
            Err(msg) => {
                join_rollback.rollback_now(false).await;
                if self.is_generation_current(my_gen) {
                    let failed = VoiceConnectionState::Failed(msg.clone());
                    *self.state.write() = failed.clone();
                    self.emit_event(VoiceEngineEvent::StateChanged(failed));
                }
                return Err(msg);
            }
        };

        let connected_at = Instant::now();
        let stop_signal = Arc::new(AtomicBool::new(false));
        join_rollback.stop_signal = Some(stop_signal.clone());
        join_rollback.room = Some(room);
        {
            let room_ref = join_rollback.room.as_ref().expect("connected room");
            self.seed_remote_participants(room_ref);
        }

        let (audio_source, mic_publication, mic_pub_err, via_join, mic_publish_ms) = {
            let room_ref = join_rollback.room.as_ref().expect("connected room");
            match self
                .ensure_room_microphone_published(
                    room_ref,
                    audio_source,
                    config.opus_bitrate_bps,
                    config.start_muted,
                    my_gen,
                    &mut gen_rx,
                )
                .await
            {
                Ok(res) => res,
                Err(cancel_err) => {
                    join_rollback.rollback_now(true).await;
                    return Err(cancel_err);
                }
            }
        };

        tracing::info!(
            target: "astra_voice_perf",
            stage = "mic_published",
            room_id = %config.room_id,
            via_join,
            mic_publish_ms,
            t_plus_ms = join_origin.elapsed().as_millis() as u64,
            "Microphone track ready"
        );

        if !self.is_generation_current(my_gen) {
            join_rollback.rollback_now(true).await;
            return Err("Подключение отменено".into());
        }

        let audio_open_res = match join_rollback.audio_handle.take() {
            Some(h) => h.await.map_err(|e| e.to_string()),
            None => Err("audio open handle missing".to_string()),
        };
        let streams = match audio_open_res {
            Ok(s) => s,
            Err(join_err) => {
                tracing::warn!(%join_err, "Parallel audio stream open task failed");
                let (audio_fail_tx, audio_fail_rx) = mpsc::unbounded_channel();
                let (pcm_tx, pcm_rx) = mpsc::channel(32);
                OpenedAudioStreams {
                    pcm_tx,
                    pcm_rx,
                    audio_fail_tx,
                    audio_fail_rx,
                    input_guard: None,
                    input_stream_id: 0,
                    input_err: Some("Поток микрофона завершился с ошибкой".into()),
                    output_guard: None,
                    output_stream_id: 0,
                    mic_open_ms: 0,
                    speaker_open_ms: 0,
                    warmed_before_join,
                }
            }
        };
        join_rollback.input_guard = streams.input_guard;
        join_rollback.output_guard = streams.output_guard;

        if !self.is_generation_current(my_gen) {
            join_rollback.rollback_now(true).await;
            return Err("Подключение отменено".into());
        }

        tracing::info!(
            target: "astra_voice_perf",
            stage = "audio_streams_ready",
            room_id = %config.room_id,
            mic_open_ms = streams.mic_open_ms,
            speaker_open_ms = streams.speaker_open_ms,
            warmed_before_join = warmed_before_join || streams.warmed_before_join,
            mic_ok = join_rollback.input_guard.is_some(),
            speaker_ok = join_rollback.output_guard.is_some(),
            t_plus_ms = join_origin.elapsed().as_millis() as u64,
            "Local cpal input/output streams ready"
        );

        let mic_unavailable_reason = mic_pub_err.or(streams.input_err);
        let input_stream_id = streams.input_stream_id;
        let output_stream_id = streams.output_stream_id;
        let audio_fail_tx = streams.audio_fail_tx;
        let audio_fail_rx = streams.audio_fail_rx;
        let pcm_tx = streams.pcm_tx;
        let mut pcm_rx = streams.pcm_rx;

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
                let (pcm, speaking) = if is_muted {
                    apm.sync_config(cfg);
                    // Always drain buffered speaker audio and feed real mic frames into AEC3 pre-filter
                    // so echo/delay adaptation stays warm during mute/PTT pauses while transmitting zeros.
                    apm.drain_reverse_ring(&reverse_ring_mic);
                    if let Err(err) = apm.process_pre_frame(&mut raw_frame, cfg) {
                        tracing::warn!(%err, "WebRTC APM pre capture frame error (muted)");
                    }
                    rnnoise_vad.reset_speaking();
                    ([0i16; APM_FRAME_SAMPLES], false)
                } else {
                    apm.sync_config(cfg);
                    apm.drain_reverse_ring(&reverse_ring_mic);
                    process_voice_capture_frame(
                        &mut raw_frame,
                        cfg,
                        &mut apm,
                        &mut rnnoise_vad,
                        &mut f32_frame,
                    )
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

        {
            let room_ref = join_rollback.room.as_ref().expect("connected room");
            let remote_participants = room_ref.remote_participants().len();
            tracing::info!(
                target: "astra_voice_perf",
                stage = "connected_summary",
                room_id = %config.room_id,
                ws_url = %connected_ws_url,
                transport = ?connected_transport,
                total_ms = join_origin.elapsed().as_millis() as u64,
                connect_ms,
                mic_publish_ms,
                mic_open_ms = streams.mic_open_ms,
                speaker_open_ms = streams.speaker_open_ms,
                via_join,
                remote_participants,
                ping_ms = initial_ping_ms,
                "Voice room connected"
            );
            log_room_ice_diagnostics(
                room_ref,
                &config.room_id,
                &connected_ws_url,
                connected_transport,
                "post_mic_publish",
            )
            .await;
        }

        let room = join_rollback.room.take();
        let input_guard = join_rollback.input_guard.take();
        let output_guard = join_rollback.output_guard.take();
        let room_id = config.room_id.clone();
        let res = self
            .activate_session_and_spawn_events(
                Some(my_gen),
                room,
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
                    join_origin: Some(join_origin),
                    connected_at: Some(connected_at),
                    audio_fail_channel: Some((audio_fail_tx, audio_fail_rx)),
                    ..Default::default()
                },
            )
            .await;
        if res.is_ok() {
            join_rollback.disarm();
        }
        res
    }

    fn bump_generation(&self) -> u64 {
        let next = self.join_gen.fetch_add(1, Ordering::SeqCst) + 1;
        let _ = self.gen_tx.send_replace(next);
        next
    }

    fn is_generation_current(&self, expected: u64) -> bool {
        self.join_gen.load(Ordering::Acquire) == expected
    }

    async fn teardown_active_session_internal(&self, cancel_warmup: bool) {
        if cancel_warmup {
            self.cancel_join_audio_warmup();
        }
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
            finish_detached_screen_share_parts(screen_parts, &self.events_tx, false).await;
            if in_guard.is_some() || out_guard.is_some() {
                let _ = tokio::task::spawn_blocking(move || drop((in_guard, out_guard))).await;
            }
            if let Some(room) = room {
                close_room_bounded(room).await;
            }
            tracing::info!(room_id = %room_id, "Left LiveKit voice room");
        }
    }

    async fn teardown_active_session(&self) {
        self.teardown_active_session_internal(true).await;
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
        let current_muted = self.muted.load(Ordering::Relaxed);
        fresh_cfg.start_muted = current_muted;
        let prepublish_src = NativeAudioSource::new(
            audio_source_options_for(self.dsp_config.load()),
            VOICE_SAMPLE_RATE,
            1,
            0,
        );
        let reconnect_origin = Instant::now();
        let ConnectedLivekitRoom {
            room: new_room,
            events: new_events,
            initial_ping_ms: ping_ms,
            published_with_join: _prepub_ok,
            connect_ms: _connect_ms,
            ws_url: reconnect_ws_url,
            transport: reconnect_transport,
        } = self
            .connect_livekit_room(
                &fresh_cfg,
                watch_gen,
                &mut gen_rx,
                RoomConnectTimeouts {
                    signal: signal_timeout,
                    attempt: attempt_timeout,
                    total: total_timeout,
                },
                Some(&prepublish_src),
                reconnect_origin,
            )
            .await?;

        if stop_ev.load(Ordering::Relaxed) {
            close_room_bounded(new_room).await;
            return Err("Подключение отменено".into());
        }

        let (new_audio_src, new_mic_pub, mut new_mic_err, _via_join, _pub_ms) = match self
            .ensure_room_microphone_published(
                &new_room,
                prepublish_src,
                fresh_cfg.opus_bitrate_bps,
                current_muted,
                watch_gen,
                &mut gen_rx,
            )
            .await
        {
            Ok(res) => res,
            Err(cancel_err) => {
                close_room_bounded(new_room).await;
                return Err(cancel_err);
            }
        };

        log_room_ice_diagnostics(
            &new_room,
            &fresh_cfg.room_id,
            &reconnect_ws_url,
            reconnect_transport,
            "token_refresh_reconnect",
        )
        .await;

        let connected_state_out = {
            let mut guard = self.session.lock().await;
            let Some(ref mut sess) = *guard else {
                drop(guard);
                close_room_bounded(new_room).await;
                return Err("Подключение отменено".into());
            };
            if !Arc::ptr_eq(&sess.stop_signal, stop_ev) || stop_ev.load(Ordering::Relaxed) {
                drop(guard);
                close_room_bounded(new_room).await;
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
        let rc_stall_timeout = meta
            .reconnecting_stall_timeout
            .unwrap_or(LIVEKIT_RECONNECTING_STALL_TIMEOUT);
        let mic_unavailable_on_join = meta.mic_unavailable_reason.take();
        let join_origin = meta.join_origin.take();
        let connected_at = meta.connected_at.take();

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
                    close_room_bounded(r).await;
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
                screen_video_source: None,
                screen_audio_source: None,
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
            finish_detached_screen_share_parts(screen_parts, &self.events_tx, false).await;
            if in_guard.is_some() || out_guard.is_some() {
                let _ = tokio::task::spawn_blocking(move || drop((in_guard, out_guard))).await;
            }
            if let Some(prev_room) = prev_room {
                close_room_bounded(prev_room).await;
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
        type ActiveAudioStoppers = Arc<Mutex<HashMap<String, (String, Arc<AtomicBool>)>>>;
        let active_video_stoppers: ActiveVideoStoppers = Arc::new(Mutex::new(HashMap::new()));
        let active_audio_stoppers: ActiveAudioStoppers = Arc::new(Mutex::new(HashMap::new()));

        tokio::spawn(async move {
            let mut unexpected_disconnect = false;
            let mut disconnect_reason: Option<String> = None;
            let mut last_ping_ms: u32 = initial_ping_ms;
            let mut reconnecting_deadline: Option<tokio::time::Instant> = None;
            let mut stall_reconnect_attempted = false;
            let first_remote_audio_sub_logged = Arc::new(AtomicBool::new(false));
            let first_remote_audio_frame_logged = Arc::new(AtomicBool::new(false));
            loop {
                if stop_ev.load(Ordering::Relaxed) {
                    break;
                }
                let next_event = tokio::select! {
                    maybe_ev = room_events.recv() => match maybe_ev {
                        Some(ev) => Some(ev),
                        None => break,
                    },
                    _ = async {
                        if let Some(deadline) = reconnecting_deadline {
                            tokio::time::sleep_until(deadline).await;
                        } else {
                            std::future::pending::<()>().await;
                        }
                    } => None,
                };
                if stop_ev.load(Ordering::Relaxed) {
                    break;
                }
                let Some(event) = next_event else {
                    reconnecting_deadline = None;
                    let reconnect_attempt = if !stall_reconnect_attempted {
                        let mut guard = session_ref.lock().await;
                        if let Some(ref mut sess) = *guard
                            && Arc::ptr_eq(&sess.stop_signal, &stop_ev)
                            && !stop_ev.load(Ordering::Relaxed)
                        {
                            let candidate_cfg = sess
                                .pending_refresh_config
                                .take()
                                .or_else(|| sess.active_config.clone());
                            if let Some(cfg) = candidate_cfg {
                                let cam_parts = detach_session_camera_parts(sess);
                                let screen_parts = detach_session_screen_share_parts(sess);
                                let dead_room = sess.room.take();
                                sess.mic_publication = None;
                                Some((
                                    sess.room_id.clone(),
                                    cfg,
                                    dead_room,
                                    cam_parts,
                                    screen_parts,
                                ))
                            } else {
                                None
                            }
                        } else {
                            None
                        }
                    } else {
                        None
                    };
                    if let Some((dc_room_id, cfg, dead_room, cam_parts, screen_parts)) =
                        reconnect_attempt
                    {
                        stall_reconnect_attempted = true;
                        prepare_detached_room_for_reconnect(
                            dc_room_id,
                            dead_room,
                            cam_parts,
                            screen_parts,
                            &active_video_stoppers,
                            &active_audio_stoppers,
                            &parts_ref,
                            &mixer_ref,
                            &muted_ref,
                            &engine_ref.dsp_config,
                            &state_ref,
                            &ev_tx,
                        )
                        .await;
                        match engine_ref
                            .reconnect_room_with_fresh_config(
                                expected_gen,
                                &stop_ev,
                                cfg,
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
                                    "Таймаут переподключения к голосовому серверу: {err}"
                                ));
                                unexpected_disconnect = true;
                                break;
                            }
                        }
                    } else {
                        disconnect_reason =
                            Some("Таймаут переподключения к голосовому серверу".to_string());
                        unexpected_disconnect = true;
                        break;
                    }
                };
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
                        let removed_audio: Vec<Arc<AtomicBool>> = {
                            let mut amap = active_audio_stoppers.lock();
                            let akeys: Vec<String> = amap
                                .iter()
                                .filter(|(_, (pid, _))| pid == &id)
                                .map(|(sid, _)| sid.clone())
                                .collect();
                            akeys
                                .into_iter()
                                .filter_map(|sid| amap.remove(&sid).map(|(_, f)| f))
                                .collect()
                        };
                        for flag in removed_audio {
                            flag.store(true, Ordering::SeqCst);
                        }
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
                    RoomEvent::ConnectionQualityChanged {
                        quality,
                        participant,
                    } => {
                        if matches!(participant, Participant::Local(_)) {
                            let est_ping = match quality {
                                ConnectionQuality::Excellent => 28,
                                ConnectionQuality::Good => 65,
                                ConnectionQuality::Poor => 180,
                                ConnectionQuality::Lost => 999,
                            };
                            last_ping_ms = est_ping;
                            let _ = ev_tx.send(VoiceEngineEvent::PingUpdated(est_ping));
                        }
                    }
                    RoomEvent::TrackSubscribed {
                        track,
                        publication,
                        participant,
                    } => {
                        let identity = participant.identity().to_string();
                        match track {
                            RemoteTrack::Audio(audio_track) => {
                                if publication.source() != TrackSource::ScreenshareAudio {
                                    if !first_remote_audio_sub_logged.swap(true, Ordering::AcqRel) {
                                        tracing::info!(
                                            target: "astra_voice_perf",
                                            stage = "first_remote_audio_subscribed",
                                            participant = %identity,
                                            since_join_ms = join_origin.map(|t| t.elapsed().as_millis() as u64).unwrap_or(0),
                                            since_connected_ms = connected_at.map(|t| t.elapsed().as_millis() as u64).unwrap_or(0),
                                            "Subscribed to first remote audio track"
                                        );
                                    }
                                    let mut map = parts_ref.write();
                                    if let Some(entry) = map.get_mut(&identity) {
                                        entry.is_muted = publication.is_muted();
                                        if entry.is_muted {
                                            entry.is_speaking = false;
                                        }
                                    }
                                    let mut list: Vec<_> =
                                        parts_ref.read().values().cloned().collect();
                                    list.sort_by(|a, b| a.display_name.cmp(&b.display_name));
                                    let _ = ev_tx.send(VoiceEngineEvent::ParticipantsChanged(list));
                                }

                                let track_sid = publication.sid().to_string();
                                let track_stop = Arc::new(AtomicBool::new(false));
                                if let Some((_, old_stop)) = active_audio_stoppers.lock().insert(
                                    track_sid.clone(),
                                    (identity.clone(), track_stop.clone()),
                                ) {
                                    old_stop.store(true, Ordering::SeqCst);
                                }
                                let mut stream = NativeAudioStream::new(
                                    audio_track.rtc_track(),
                                    VOICE_SAMPLE_RATE as i32,
                                    1,
                                );
                                let mx = mixer_ref.clone();
                                let stop_a = stop_ev.clone();
                                let audio_stoppers_c = active_audio_stoppers.clone();
                                let first_frame_flag = first_remote_audio_frame_logged.clone();
                                let is_mic_audio =
                                    publication.source() != TrackSource::ScreenshareAudio;
                                tokio::spawn(async move {
                                    while !stop_a.load(Ordering::Relaxed)
                                        && !track_stop.load(Ordering::Relaxed)
                                    {
                                        let Some(frame) = stream.next().await else {
                                            break;
                                        };
                                        if track_stop.load(Ordering::Relaxed) {
                                            break;
                                        }
                                        if is_mic_audio
                                            && !first_frame_flag.load(Ordering::Relaxed)
                                            && !first_frame_flag.swap(true, Ordering::AcqRel)
                                        {
                                            tracing::info!(
                                                target: "astra_voice_perf",
                                                stage = "first_remote_audio_frame",
                                                participant = %identity,
                                                since_join_ms = join_origin.map(|t| t.elapsed().as_millis() as u64).unwrap_or(0),
                                                since_connected_ms = connected_at.map(|t| t.elapsed().as_millis() as u64).unwrap_or(0),
                                                samples = frame.data.len(),
                                                "Received first remote audio PCM frame"
                                            );
                                        }
                                        mx.push_track_mono_i16(&track_sid, &identity, &frame.data);
                                    }
                                    let should_remove_mixer = {
                                        let mut amap = audio_stoppers_c.lock();
                                        let is_current = amap
                                            .get(&track_sid)
                                            .is_some_and(|(_, cur)| Arc::ptr_eq(cur, &track_stop));
                                        if is_current {
                                            amap.remove(&track_sid);
                                        }
                                        is_current
                                    };
                                    if should_remove_mixer {
                                        mx.remove_track(&track_sid);
                                    }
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
                                let min_emit = if kind == VideoTrackKind::ScreenShare {
                                    Duration::from_millis(5)
                                } else {
                                    Duration::from_millis(7)
                                };
                                let max_decode_w = if kind == VideoTrackKind::ScreenShare {
                                    3840
                                } else {
                                    1280
                                };
                                tokio::spawn(async move {
                                    let mut last_emit = Instant::now() - Duration::from_secs(1);
                                    while !stop_v.load(Ordering::Relaxed)
                                        && !tile_stop.load(Ordering::Relaxed)
                                    {
                                        let Some(frame) = vstream.next().await else {
                                            break;
                                        };
                                        if last_emit.elapsed() < min_emit {
                                            continue;
                                        }
                                        last_emit = Instant::now();

                                        if let Some((dst_w, dst_h, bgra)) =
                                            decode_video_buffer_to_gpui_bgra(
                                                frame.buffer.as_ref(),
                                                max_decode_w,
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
                            let track_sid = publication.sid().to_string();
                            if let Some((_, flag)) = active_audio_stoppers.lock().remove(&track_sid)
                            {
                                flag.store(true, Ordering::SeqCst);
                            }
                            mixer_ref.remove_track(&track_sid);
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
                        let identity = participant.identity().to_string();
                        if publication.source() == TrackSource::Microphone
                            || (publication.kind() == TrackKind::Audio
                                && publication.source() != TrackSource::ScreenshareAudio)
                        {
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
                        } else if publication.kind() == TrackKind::Video
                            || matches!(
                                publication.source(),
                                TrackSource::Camera | TrackSource::Screenshare
                            )
                        {
                            let kind = if publication.source() == TrackSource::Screenshare {
                                VideoTrackKind::ScreenShare
                            } else {
                                VideoTrackKind::Camera
                            };
                            let changed = {
                                let mut map = parts_ref.write();
                                if let Some(entry) = map.get_mut(&identity) {
                                    let active = !is_muted;
                                    if kind == VideoTrackKind::ScreenShare {
                                        let diff = entry.has_screen != active;
                                        entry.has_screen = active;
                                        diff
                                    } else {
                                        let diff = entry.has_video != active;
                                        entry.has_video = active;
                                        diff
                                    }
                                } else {
                                    false
                                }
                            };
                            if is_muted {
                                let _ = ev_tx
                                    .send(VoiceEngineEvent::VideoTrackClosed { identity, kind });
                            }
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
                        tracing::warn!(
                            target: "astra_voice_ice",
                            stage = "room_reconnecting",
                            "LiveKit ICE/signaling reconnecting"
                        );
                        reconnecting_deadline
                            .get_or_insert_with(|| tokio::time::Instant::now() + rc_stall_timeout);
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
                        tracing::info!(
                            target: "astra_voice_ice",
                            stage = "room_reconnected",
                            "LiveKit room reconnected"
                        );
                        reconnecting_deadline = None;
                        stall_reconnect_attempted = false;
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
                                    ping_ms: last_ping_ms,
                                };
                                *st = connected.clone();
                                Some(connected)
                            } else {
                                None
                            }
                        };
                        if let Some(next_st) = next {
                            let has_room = {
                                let guard = session_ref.lock().await;
                                if let Some(sess) = guard.as_ref()
                                    && Arc::ptr_eq(&sess.stop_signal, &stop_ev)
                                    && let Some(ref room) = sess.room
                                {
                                    engine_ref.seed_remote_participants(room);
                                    true
                                } else {
                                    false
                                }
                            };
                            let _ = ev_tx.send(VoiceEngineEvent::StateChanged(next_st));
                            if has_room {
                                let _ = ev_tx.send(VoiceEngineEvent::ParticipantsChanged(
                                    engine_ref.snapshot_participants(),
                                ));
                            }
                        }
                    }
                    RoomEvent::Disconnected { reason } => {
                        let dc_reason: DisconnectReason = reason.into();
                        tracing::warn!(
                            target: "astra_voice_ice",
                            stage = "room_disconnected",
                            reason = ?dc_reason,
                            "LiveKit room disconnected"
                        );
                        let refresh_attempt = {
                            let mut guard = session_ref.lock().await;
                            if let Some(ref mut sess) = *guard
                                && Arc::ptr_eq(&sess.stop_signal, &stop_ev)
                                && !stop_ev.load(Ordering::Relaxed)
                                && should_attempt_token_refresh_reconnect(
                                    dc_reason,
                                    sess.pending_refresh_config.is_some(),
                                )
                                && let Some(fresh_cfg) = sess.pending_refresh_config.take()
                            {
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
                            reconnecting_deadline = None;
                            prepare_detached_room_for_reconnect(
                                dc_room_id,
                                dead_room,
                                cam_parts,
                                screen_parts,
                                &active_video_stoppers,
                                &active_audio_stoppers,
                                &parts_ref,
                                &mixer_ref,
                                &muted_ref,
                                &engine_ref.dsp_config,
                                &state_ref,
                                &ev_tx,
                            )
                            .await;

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
                                    stall_reconnect_attempted = false;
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
                stop_all_remote_video_tasks(&active_video_stoppers, &ev_tx);
                stop_all_remote_audio_tasks(&active_audio_stoppers);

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
                    finish_detached_screen_share_parts(screen_parts, &ev_tx, false).await;
                    if in_guard.is_some() || out_guard.is_some() {
                        let _ =
                            tokio::task::spawn_blocking(move || drop((in_guard, out_guard))).await;
                    }
                    *active_audio_source_ref.write() = None;
                    muted_ref.store(false, Ordering::SeqCst);
                    mixer_ref.set_deafened(false);
                    if let Some(room) = room {
                        close_room_bounded(room).await;
                    }
                    parts_ref.write().clear();
                    mixer_ref.clear();
                    *state_ref.write() = VoiceConnectionState::Disconnected;
                    // Emit UnexpectedDisconnect before StateChanged(Disconnected) so UI cleanup
                    // still sees `last_room_id == Some(dc_room_id)` when running `leave_voice_signaling`.
                    let _ = ev_tx.send(VoiceEngineEvent::UnexpectedDisconnect {
                        room_id: dc_room_id,
                        reason: disconnect_reason.unwrap_or_else(|| {
                            "Потеряно соединение с голосовым сервером".to_string()
                        }),
                    });
                    let _ = ev_tx.send(VoiceEngineEvent::StateChanged(
                        VoiceConnectionState::Disconnected,
                    ));
                    let _ = ev_tx.send(VoiceEngineEvent::ParticipantsChanged(Vec::new()));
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

    fn set_local_screen_preview_enabled(&self, enabled: bool) {
        self.screen_preview_enabled
            .store(enabled, Ordering::Release);
    }

    fn list_audio_devices(&self) -> AudioDevicesSnapshot {
        let sel_in = self.selected_input.read().clone();
        let sel_out = self.selected_output.read().clone();
        let snap = enumerate_audio_devices(sel_in.as_deref(), sel_out.as_deref());
        *self.cached_devices.write() = Some(CachedAudioDevices {
            cached_at: Instant::now(),
            selected_input: sel_in,
            selected_output: sel_out,
            snapshot: snap.clone(),
        });
        snap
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
                    0,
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
                && let Some(video_source) = sess.camera_source.clone()
            {
                if is_disabled {
                    Some(CameraSwapAction::Disable(detach_session_camera_parts(sess)))
                } else {
                    Some(CameraSwapAction::Replace {
                        session_stop: sess.stop_signal.clone(),
                        start_gen: self.join_gen.load(Ordering::Acquire),
                        video_source,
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
                let target_fps = self.camera_fps.read().as_u32();
                match spawn_platform_camera_pump(
                    normalized.clone(),
                    strict,
                    target_fps,
                    video_source.clone(),
                    local_identity.clone(),
                    self.session.clone(),
                    self.state.clone(),
                    self.events_tx.clone(),
                    cap_stop.clone(),
                )
                .await
                {
                    Ok((new_guard, cam_info)) => {
                        let mut stale_guard = Some(new_guard);
                        let mut committed = false;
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
                                committed = true;
                                tracing::info!(
                                    camera = ?normalized,
                                    width = cam_info.width,
                                    height = cam_info.height,
                                    requested_fps = cam_info.requested_fps,
                                    actual_fps = cam_info.actual_fps,
                                    "Hot-swapped active webcam stream"
                                );
                            }
                        }
                        if committed {
                            self.emit_event(VoiceEngineEvent::CameraStreamInfoChanged(Some(
                                cam_info,
                            )));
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
                            && let Ok((fallback_guard, rb_info)) = spawn_platform_camera_pump(
                                prev_cam,
                                false,
                                target_fps,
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
                            if rolled_back {
                                self.emit_event(VoiceEngineEvent::CameraStreamInfoChanged(Some(
                                    rb_info,
                                )));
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
        if enabled && cfg.ns_strength_pct == 0 {
            cfg.ns_strength_pct = 85;
        }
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

    fn camera_fps(&self) -> CameraFps {
        *self.camera_fps.read()
    }

    async fn set_camera_fps(&self, fps: CameraFps) -> Result<(), String> {
        let prev = {
            let mut guard = self.camera_fps.write();
            let prev = *guard;
            *guard = fps;
            prev
        };
        if prev == fps {
            return Ok(());
        }
        let camera_live = {
            let guard = self.session.lock().await;
            guard
                .as_ref()
                .is_some_and(|s| s.room.is_some() && s.camera_source.is_some())
        };
        if !camera_live {
            return Ok(());
        }
        if let Err(err) = self.set_camera_enabled(true).await {
            *self.camera_fps.write() = prev;
            let _ = self.set_camera_enabled(true).await;
            return Err(err);
        }
        Ok(())
    }

    fn prewarm_passive(&self) {
        if let Ok(rt) = tokio::runtime::Handle::try_current() {
            let engine = self.clone();
            rt.spawn(async move {
                engine.prewarm_passive_now().await;
            });
        } else {
            self.ensure_warm_runtime_sync();
        }
    }

    fn cached_audio_devices(&self) -> Option<AudioDevicesSnapshot> {
        let sel_in = self.selected_input.read().clone();
        let sel_out = self.selected_output.read().clone();
        let guard = self.cached_devices.read();
        let entry = guard.as_ref()?;
        if entry.cached_at.elapsed() >= DEVICE_CACHE_TTL
            || entry.selected_input != sel_in
            || entry.selected_output != sel_out
        {
            return None;
        }
        Some(entry.snapshot.clone())
    }

    fn begin_join_audio_warmup(&self, room_id: &str, click_started_at: Instant) {
        self.ensure_warm_runtime_sync();
        *self.join_clock.lock() = Some((room_id.to_string(), click_started_at));
        let mut guard = self.pending_audio_warmup.lock();
        if let Some(ref existing) = *guard
            && existing.room_id == room_id
            && !existing.cancel.load(Ordering::Acquire)
        {
            return;
        }
        if let Some(prev) = guard.take() {
            discard_pending_audio_warmup(prev);
        }
        if tokio::runtime::Handle::try_current().is_err() {
            return;
        }
        let cancel = Arc::new(AtomicBool::new(false));
        let handle = self.spawn_parallel_audio_open(cancel.clone(), true);
        *guard = Some(PendingAudioWarmup {
            room_id: room_id.to_string(),
            cancel,
            handle,
        });
    }

    fn cancel_join_audio_warmup(&self) {
        self.join_clock.lock().take();
        let prev = self.pending_audio_warmup.lock().take();
        if let Some(warmup) = prev {
            discard_pending_audio_warmup(warmup);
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

        let requested_fps = *self.camera_fps.read();
        let video_source = NativeVideoSource::new(
            VideoResolution {
                width: CAMERA_MAX_WIDTH,
                height: CAMERA_MAX_HEIGHT,
            },
            false,
        );
        let cap_stop = Arc::new(AtomicBool::new(false));
        let (cam_guard, cam_info) = tokio::select! {
            biased;
            _ = wait_generation_changed(&mut gen_rx, start_gen) => {
                cap_stop.store(true, Ordering::SeqCst);
                return Err("Подключение прервано".into());
            }
            res = spawn_platform_camera_pump(
                selected_cam,
                false,
                requested_fps.as_u32(),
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
        let opts = build_camera_publish_options(requested_fps, Some(cam_info.actual_fps));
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
                let _ = self
                    .events_tx
                    .send(VoiceEngineEvent::CameraStreamInfoChanged(Some(cam_info)));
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
                finish_detached_screen_share_parts(parts, &self.events_tx, true).await;
            }
            set_state_screen_share_on(&self.state, &self.events_tx, false);
            return Ok(());
        }

        let start_gen = self.join_gen.load(Ordering::Acquire);
        let mut gen_rx = self.gen_tx.subscribe();
        let (prev_parts, session_stop, local_identity, local_participant) = {
            let mut guard = self.session.lock().await;
            let Some(ref mut sess) = *guard else {
                return Err("Голосовая сессия не активна".into());
            };
            let prev = detach_session_screen_share_parts(sess);
            let stop = sess.stop_signal.clone();
            let id = if sess.local_identity.trim().is_empty() {
                LOCAL_CAMERA_PREVIEW_IDENTITY.to_string()
            } else {
                sess.local_identity.clone()
            };
            let lp = sess.room.as_ref().map(|r| r.local_participant());
            (prev, stop, id, lp)
        };

        finish_detached_screen_share_parts(prev_parts, &self.events_tx, true).await;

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

        let (max_w, max_h, target_fps, share_res, share_fps) = {
            #[cfg(target_os = "windows")]
            {
                let (w, h) = tgt.resolution.dimensions();
                (w, h, tgt.fps.as_u32(), tgt.resolution, tgt.fps)
            }
            #[cfg(not(target_os = "windows"))]
            {
                let res = target
                    .as_ref()
                    .map(|t| t.resolution)
                    .unwrap_or(ScreenShareResolution::FullHd1080);
                let fps = target
                    .as_ref()
                    .map(|t| t.fps)
                    .unwrap_or(ScreenShareFps::Fps60);
                let (w, h) = res.dimensions();
                (w, h, fps.as_u32(), res, fps)
            }
        };

        let video_source = NativeVideoSource::new(
            VideoResolution {
                width: max_w,
                height: max_h,
            },
            true,
        );
        let cap_stop = Arc::new(AtomicBool::new(false));
        let mut video_source_opt = Some(video_source.clone());
        let mut audio_source_opt: Option<NativeAudioSource> = None;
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
            let local_id_wgc = local_identity.clone();
            let preview_enabled_wgc = self.screen_preview_enabled.clone();
            let is_monitor = tgt.is_monitor;
            let handle_raw = tgt.handle_raw;
            let wgc_res = tokio::task::spawn_blocking(move || {
                spawn_windows_wgc_pump(
                    is_monitor,
                    handle_raw,
                    max_w,
                    max_h,
                    target_fps,
                    vid_src_wgc,
                    local_id_wgc,
                    preview_enabled_wgc,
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
                    drop(video_source_opt.take());
                    set_state_screen_share_on(&self.state, &self.events_tx, false);
                    return Err(format!("Не удалось начать захват экрана (WGC): {err}"));
                }
            }
        };
        #[cfg(not(target_os = "windows"))]
        let wgc_guard: Option<SendStreamGuard> = {
            let _ = target_fps;
            None
        };

        let track = LocalVideoTrack::create_video_track(
            "screen",
            RtcVideoSource::Native(video_source.clone()),
        );
        let opts = build_screen_share_publish_options(share_res, share_fps);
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
                    video_source_opt.take(),
                    audio_source_opt.take(),
                    &local_participant,
                    &local_identity,
                    &self.events_tx,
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
                    video_source_opt.take(),
                    audio_source_opt.take(),
                    &local_participant,
                    &local_identity,
                    &self.events_tx,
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
                    video_source_opt.take(),
                    audio_source_opt.take(),
                    &local_participant,
                    &local_identity,
                    &self.events_tx,
                )
                .await;
                set_state_screen_share_on(&self.state, &self.events_tx, false);
                return Err("Подключение прервано".into());
            }
        }

        #[cfg(target_os = "windows")]
        {
            let loopback_target =
                resolve_screen_share_loopback_target(&tgt, astra_win32::current_process_id());

            if let Some((pid, exclude_pid)) = loopback_target {
                let screen_audio_src = NativeAudioSource::new(
                    AudioSourceOptions {
                        echo_cancellation: false,
                        noise_suppression: false,
                        auto_gain_control: false,
                    },
                    VOICE_SAMPLE_RATE,
                    2,
                    0,
                );
                audio_source_opt = Some(screen_audio_src.clone());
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
                                tracing::warn!(
                                    %err,
                                    "ScreenshareAudio publish failed; continuing screen share without system audio"
                                );
                                if let Some(g) = audio_guard.take() {
                                    let _ = tokio::task::spawn_blocking(move || g.join_blocking())
                                        .await;
                                }
                                audio_source_opt = None;
                                self.emit_event(VoiceEngineEvent::Warning(format!(
                                    "Демонстрация экрана запущена без звука: не удалось опубликовать аудиодорожку ({err})"
                                )));
                            }
                            Some(Err(_elapsed)) => {
                                tracing::warn!(
                                    "ScreenshareAudio publish timed out; continuing screen share without system audio"
                                );
                                if let Some(g) = audio_guard.take() {
                                    let _ = tokio::task::spawn_blocking(move || g.join_blocking())
                                        .await;
                                }
                                audio_source_opt = None;
                                self.emit_event(VoiceEngineEvent::Warning(
                                    "Демонстрация экрана запущена без звука (таймаут публикации аудио)"
                                        .into(),
                                ));
                            }
                            None => {
                                cleanup_screen_share_setup(
                                    cap_stop,
                                    wgc_guard,
                                    audio_guard,
                                    video_sid,
                                    audio_sid,
                                    video_source_opt.take(),
                                    audio_source_opt.take(),
                                    &local_participant,
                                    &local_identity,
                                    &self.events_tx,
                                )
                                .await;
                                set_state_screen_share_on(&self.state, &self.events_tx, false);
                                return Err("Подключение прервано".into());
                            }
                        }
                    }
                    Err(err) => {
                        tracing::warn!(
                            pid,
                            exclude_pid,
                            %err,
                            "WASAPI Process Loopback start failed; continuing screen share without system audio"
                        );
                        audio_source_opt = None;
                        self.emit_event(VoiceEngineEvent::Warning(format!(
                            "Демонстрация экрана работает без системного звука: {err}"
                        )));
                    }
                }
            }
        }
        #[cfg(not(target_os = "windows"))]
        let _ = (&target, &video_source, &local_identity);

        let mut committed = false;
        let mut stale_wgc = wgc_guard;
        let mut stale_aud = audio_guard;
        let mut stale_vs = video_sid;
        let mut stale_as = audio_sid;
        let mut stale_vid_src = video_source_opt;
        let mut stale_aud_src = audio_source_opt;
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
                sess.screen_video_source = stale_vid_src.take();
                sess.screen_audio_source = stale_aud_src.take();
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
                stale_vid_src,
                stale_aud_src,
                &local_participant,
                &local_identity,
                &self.events_tx,
            )
            .await;
            set_state_screen_share_on(&self.state, &self.events_tx, false);
            return Err("Подключение прервано".into());
        }

        set_state_screen_share_on(&self.state, &self.events_tx, true);
        Ok(())
    }
}

pub(crate) fn build_camera_publish_options(
    requested_fps: CameraFps,
    actual_fps: Option<u32>,
) -> TrackPublishOptions {
    let effective_fps = actual_fps
        .filter(|&f| f > 0)
        .map(|f| f.min(requested_fps.as_u32()))
        .unwrap_or_else(|| requested_fps.as_u32());
    TrackPublishOptions {
        source: TrackSource::Camera,
        video_codec: VideoCodec::H264,
        simulcast: false,
        video_encoding: Some(VideoEncoding {
            max_bitrate: camera_max_bitrate_bps_for_fps(effective_fps),
            max_framerate: f64::from(effective_fps),
        }),
        degradation_preference: Some(if effective_fps >= 60 {
            DegradationPreference::MaintainFramerate
        } else {
            DegradationPreference::Balanced
        }),
        ..Default::default()
    }
}

pub(crate) fn build_screen_share_publish_options(
    resolution: ScreenShareResolution,
    fps: ScreenShareFps,
) -> TrackPublishOptions {
    TrackPublishOptions {
        source: TrackSource::Screenshare,
        video_codec: VideoCodec::H264,
        simulcast: false,
        video_encoding: Some(VideoEncoding {
            max_bitrate: screen_share_max_bitrate_bps(resolution, fps),
            max_framerate: fps.as_f64(),
        }),
        degradation_preference: Some(DegradationPreference::MaintainResolution),
        ..Default::default()
    }
}

#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub(crate) fn resolve_screen_share_loopback_target(
    target: &ScreenShareTarget,
    current_pid: u32,
) -> Option<(u32, bool)> {
    if !target.capture_process_audio {
        return None;
    }
    if target.is_monitor {
        (current_pid > 0).then_some((current_pid, true))
    } else if target.process_id > 0 && target.process_id != current_pid {
        Some((target.process_id, false))
    } else {
        None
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

struct ScreenShareShutdownItems<Sid, VGuard, AGuard, VSrc, ASrc> {
    stop_flag: Option<Arc<AtomicBool>>,
    wgc_guard: Option<VGuard>,
    audio_guard: Option<AGuard>,
    video_sid: Option<Sid>,
    audio_sid: Option<Sid>,
    video_source: Option<VSrc>,
    audio_source: Option<ASrc>,
    unpublish: bool,
    room_connected: bool,
}

#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
fn compute_local_screen_preview_dimensions(src_w: u32, src_h: u32) -> Option<(u32, u32)> {
    compute_screen_share_frame_dimensions(
        src_w,
        src_h,
        SCREEN_PREVIEW_MAX_WIDTH,
        SCREEN_PREVIEW_MAX_HEIGHT,
    )
}

#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
fn should_emit_local_screen_preview(preview_enabled: bool, elapsed_since_last: Duration) -> bool {
    preview_enabled && elapsed_since_last >= SCREEN_PREVIEW_MIN_INTERVAL
}

#[allow(clippy::too_many_arguments)]
async fn execute_screen_share_shutdown<Sid, VGuard, AGuard, VSrc, ASrc, J, JFut, U, UFut, D>(
    items: ScreenShareShutdownItems<Sid, VGuard, AGuard, VSrc, ASrc>,
    signal_v: impl FnOnce(&mut VGuard),
    signal_a: impl FnOnce(&mut AGuard),
    join_threads: J,
    on_preview_cleanup: impl FnOnce(),
    unpublish_fn: U,
    drop_sources: D,
) where
    J: FnOnce(Option<VGuard>, Option<AGuard>) -> JFut,
    JFut: std::future::Future<Output = bool>,
    U: FnMut(Sid) -> UFut,
    UFut: std::future::Future<Output = ()>,
    D: FnOnce(Option<VSrc>, Option<ASrc>),
{
    let ScreenShareShutdownItems {
        stop_flag,
        mut wgc_guard,
        mut audio_guard,
        mut video_sid,
        mut audio_sid,
        mut video_source,
        mut audio_source,
        unpublish,
        room_connected,
    } = items;
    if let Some(flag) = stop_flag {
        flag.store(true, Ordering::SeqCst);
    }
    if let Some(ref mut g) = wgc_guard {
        signal_v(g);
    }
    if let Some(ref mut g) = audio_guard {
        signal_a(g);
    }
    if (wgc_guard.is_some() || audio_guard.is_some()) && !join_threads(wgc_guard, audio_guard).await
    {
        tracing::warn!("Timed out waiting for screen share capture threads to stop");
    }

    // Clear the local screen-share preview texture strictly BEFORE unpublishing / dropping capture sources.
    on_preview_cleanup();

    if unpublish && room_connected {
        unpublish_sids(&mut video_sid, &mut audio_sid, unpublish_fn).await;
    } else {
        video_sid = None;
        audio_sid = None;
    }

    let _ = (video_sid, audio_sid);
    drop_sources(video_source.take(), audio_source.take());
}

struct DetachedScreenShareParts {
    stop_flag: Option<Arc<AtomicBool>>,
    wgc_guard: Option<SendStreamGuard>,
    audio_guard: Option<SendStreamGuard>,
    video_sid: Option<TrackSid>,
    audio_sid: Option<TrackSid>,
    video_source: Option<NativeVideoSource>,
    audio_source: Option<NativeAudioSource>,
    local_participant: Option<LocalParticipant>,
    room_connected: bool,
    local_identity: String,
    had_screen_share: bool,
}

fn detach_session_screen_share_parts(sess: &mut ActiveSession) -> DetachedScreenShareParts {
    let room_connected = sess
        .room
        .as_ref()
        .is_some_and(|r| r.connection_state() == ConnectionState::Connected);
    let stop_flag = sess.screen_capture_stop.take();
    let wgc_guard = sess.screen_wgc_guard.take();
    let audio_guard = sess.screen_audio_guard.take();
    let video_sid = sess.screen_track_sid.take();
    let audio_sid = sess.screen_audio_track_sid.take();
    let video_source = sess.screen_video_source.take();
    let audio_source = sess.screen_audio_source.take();
    let had_screen_share = wgc_guard.is_some() || video_sid.is_some() || video_source.is_some();
    let local_identity = if sess.local_identity.trim().is_empty() {
        LOCAL_CAMERA_PREVIEW_IDENTITY.to_string()
    } else {
        sess.local_identity.clone()
    };
    DetachedScreenShareParts {
        stop_flag,
        wgc_guard,
        audio_guard,
        video_sid,
        audio_sid,
        video_source,
        audio_source,
        local_participant: sess.room.as_ref().map(|r| r.local_participant()),
        room_connected,
        local_identity,
        had_screen_share,
    }
}

async fn finish_detached_screen_share_parts(
    parts: DetachedScreenShareParts,
    ev_tx: &broadcast::Sender<VoiceEngineEvent>,
    unpublish: bool,
) {
    let lp_opt = parts.local_participant;
    let room_connected = parts.room_connected && lp_opt.is_some();
    let local_identity = parts.local_identity;
    let had_screen_share = parts.had_screen_share;
    execute_screen_share_shutdown(
        ScreenShareShutdownItems {
            stop_flag: parts.stop_flag,
            wgc_guard: parts.wgc_guard,
            audio_guard: parts.audio_guard,
            video_sid: parts.video_sid,
            audio_sid: parts.audio_sid,
            video_source: parts.video_source,
            audio_source: parts.audio_source,
            unpublish,
            room_connected,
        },
        SendStreamGuard::signal_stop,
        SendStreamGuard::signal_stop,
        |wgc_guard, audio_guard| async move {
            tokio::time::timeout(
                SCREEN_SHARE_JOIN_TIMEOUT,
                tokio::task::spawn_blocking(move || {
                    if let Some(g) = wgc_guard {
                        g.join_blocking();
                    }
                    if let Some(g) = audio_guard {
                        g.join_blocking();
                    }
                }),
            )
            .await
            .is_ok()
        },
        || {
            if had_screen_share {
                let _ = ev_tx.send(VoiceEngineEvent::VideoTrackClosed {
                    identity: local_identity,
                    kind: VideoTrackKind::ScreenShare,
                });
            }
        },
        |sid| {
            let lp_c = lp_opt.clone();
            async move {
                let Some(lp) = lp_c else {
                    return;
                };
                let can_unpublish = lp
                    .get_track_publication(&sid)
                    .is_some_and(|p| p.track().is_some());
                if !can_unpublish {
                    return;
                }
                let _ =
                    tokio::time::timeout(LIVEKIT_UNPUBLISH_TIMEOUT, lp.unpublish_track(&sid)).await;
            }
        },
        |video_source, audio_source| drop((video_source, audio_source)),
    )
    .await;
}

#[allow(clippy::too_many_arguments)]
async fn cleanup_screen_share_setup(
    cap_stop: Arc<AtomicBool>,
    wgc_guard: Option<SendStreamGuard>,
    audio_guard: Option<SendStreamGuard>,
    video_sid: Option<TrackSid>,
    audio_sid: Option<TrackSid>,
    video_source: Option<NativeVideoSource>,
    audio_source: Option<NativeAudioSource>,
    local_participant: &LocalParticipant,
    local_identity: &str,
    ev_tx: &broadcast::Sender<VoiceEngineEvent>,
) {
    let had_screen_share = wgc_guard.is_some() || video_sid.is_some() || video_source.is_some();
    finish_detached_screen_share_parts(
        DetachedScreenShareParts {
            stop_flag: Some(cap_stop),
            wgc_guard,
            audio_guard,
            video_sid,
            audio_sid,
            video_source,
            audio_source,
            local_participant: Some(local_participant.clone()),
            room_connected: true,
            local_identity: if local_identity.trim().is_empty() {
                LOCAL_CAMERA_PREVIEW_IDENTITY.to_string()
            } else {
                local_identity.to_string()
            },
            had_screen_share,
        },
        ev_tx,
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
        let _ = ev_tx.send(VoiceEngineEvent::CameraStreamInfoChanged(None));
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
    target_fps: u32,
    video_source: NativeVideoSource,
    local_identity: String,
    session_ref: Arc<tokio::sync::Mutex<Option<ActiveSession>>>,
    state_ref: Arc<RwLock<VoiceConnectionState>>,
    events_tx: broadcast::Sender<VoiceEngineEvent>,
    stop_flag: Arc<AtomicBool>,
) -> Result<(SendStreamGuard, ActiveCameraStreamInfo), String> {
    #[cfg(target_os = "windows")]
    {
        spawn_windows_camera_pump(
            selected_camera_id,
            strict_device_match,
            target_fps,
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
            target_fps,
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
    target_fps: u32,
    video_source: NativeVideoSource,
    local_identity: String,
    session_ref: Arc<tokio::sync::Mutex<Option<ActiveSession>>>,
    state_ref: Arc<RwLock<VoiceConnectionState>>,
    events_tx: broadcast::Sender<VoiceEngineEvent>,
    stop_flag: Arc<AtomicBool>,
) -> Result<(SendStreamGuard, ActiveCameraStreamInfo), String> {
    use livekit::webrtc::native::yuv_helper;
    use livekit::webrtc::video_frame::{I420Buffer, VideoFrame, VideoRotation};

    let (stop_tx, stop_rx) = std::sync::mpsc::channel::<()>();
    let (init_tx, init_rx) =
        tokio::sync::oneshot::channel::<Result<ActiveCameraStreamInfo, String>>();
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
                    fps: target_fps,
                    strict_device_match,
                };
                let started = astra_win32::CameraStreamSession::start(cfg);
                match started {
                    Ok((mut capture, frame_rx)) => {
                        let mode = capture.negotiated_mode();
                        let _ = init_tx.send(Ok(ActiveCameraStreamInfo {
                            width: mode.width,
                            height: mode.height,
                            requested_fps: mode.requested_fps,
                            actual_fps: mode.actual_fps,
                        }));
                        let pacing_interval = camera_frame_pacing_interval(target_fps);
                        let mut last_sent = Instant::now() - pacing_interval;
                        let mut disconnected_unexpectedly = false;
                        while !stop_flag_t.load(Ordering::Relaxed)
                            && !local_stop_t.load(Ordering::Relaxed)
                            && matches!(
                                stop_rx.try_recv(),
                                Err(std::sync::mpsc::TryRecvError::Empty)
                            )
                        {
                            match frame_rx.recv_timeout(Duration::from_millis(12)) {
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
                                    if last_sent.elapsed() < pacing_interval {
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
        Ok(Ok(Ok(info))) => Ok((guard, info)),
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
    max_width: u32,
    max_height: u32,
    target_fps: u32,
    video_source: NativeVideoSource,
    local_identity: String,
    preview_enabled: Arc<AtomicBool>,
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
    let min_frame_interval = screen_share_frame_pacing_interval(target_fps);
    let poll_timeout = min_frame_interval.min(Duration::from_millis(10));
    let events_tx_cb = events_tx.clone();

    let join_handle = std::thread::Builder::new()
        .name("astra-wgc-livekit-pump".into())
        .spawn(move || {
            let started = if is_monitor {
                astra_win32::wgc::WgcWindowCapture::start_for_monitor_with_fps(
                    handle_raw, target_fps,
                )
            } else {
                astra_win32::wgc::WgcWindowCapture::start_for_window_with_fps(
                    handle_raw, target_fps,
                )
            };
            match started {
                Ok((capture, frame_rx)) => {
                    let _ = init_tx.send(Ok(()));
                    let mut last_sent = Instant::now() - min_frame_interval;
                    let mut last_preview_sent = Instant::now() - SCREEN_PREVIEW_MIN_INTERVAL;
                    let mut disconnected_unexpectedly = false;
                    while !stop_flag.load(Ordering::Relaxed)
                        && !local_stop_t.load(Ordering::Relaxed)
                        && matches!(
                            stop_rx.try_recv(),
                            Err(std::sync::mpsc::TryRecvError::Empty)
                        )
                    {
                        match frame_rx.recv_timeout(poll_timeout) {
                            Ok(mut frame) => {
                                // Drain queued frames so we always encode the freshest screen frame (low latency!)
                                while let Ok(newer) = frame_rx.try_recv() {
                                    frame = newer;
                                }
                                if stop_flag.load(Ordering::Acquire)
                                    || local_stop_t.load(Ordering::Acquire)
                                    || !matches!(
                                        stop_rx.try_recv(),
                                        Err(std::sync::mpsc::TryRecvError::Empty)
                                    )
                                {
                                    break;
                                }
                                if last_sent.elapsed() < min_frame_interval {
                                    continue;
                                }
                                let w = frame.width & !1;
                                let h = frame.height & !1;
                                if w < 2 || h < 2 {
                                    continue;
                                }
                                let Some((dst_w, dst_h)) = compute_screen_share_frame_dimensions(
                                    w, h, max_width, max_height,
                                ) else {
                                    continue;
                                };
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
                                let out_i420 = if (dst_w, dst_h) != (w, h) {
                                    i420.scale(dst_w as i32, dst_h as i32)
                                } else {
                                    i420
                                };
                                if stop_flag.load(Ordering::Acquire)
                                    || local_stop_t.load(Ordering::Acquire)
                                    || !matches!(
                                        stop_rx.try_recv(),
                                        Err(std::sync::mpsc::TryRecvError::Empty)
                                    )
                                {
                                    break;
                                }
                                video_source.capture_frame(&VideoFrame {
                                    rotation: VideoRotation::VideoRotation0,
                                    buffer: out_i420,
                                    timestamp_us: 0,
                                    frame_metadata: None,
                                });
                                // Tap downscaled, rate-limited UI preview directly from the existing WGC frame buffer
                                // (never subscribes to the published LiveKit track or starts a duplicate capture).
                                if should_emit_local_screen_preview(
                                    preview_enabled.load(Ordering::Acquire),
                                    last_preview_sent.elapsed(),
                                ) && !stop_flag.load(Ordering::Acquire)
                                    && !local_stop_t.load(Ordering::Acquire)
                                    && matches!(
                                        stop_rx.try_recv(),
                                        Err(std::sync::mpsc::TryRecvError::Empty)
                                    )
                                    && let Some((pw, ph)) = compute_local_screen_preview_dimensions(
                                        frame.width,
                                        frame.height,
                                    )
                                    && let Some(preview_bgra) = astra_win32::normalize_rgb32_to_bgra(
                                        &frame.bgra,
                                        frame.width,
                                        frame.height,
                                        src_stride as i32,
                                        pw,
                                        ph,
                                        false,
                                    )
                                    && let Some(render_img) =
                                        bgra_to_render_image(pw, ph, preview_bgra)
                                {
                                    let _ = events_tx.send(VoiceEngineEvent::VideoFrameReady {
                                        identity: local_identity.clone(),
                                        kind: VideoTrackKind::ScreenShare,
                                        frame: render_img,
                                    });
                                    last_preview_sent = Instant::now();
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
                                finish_detached_screen_share_parts(parts, &events_tx_cb, true).await;
                                set_state_screen_share_on(&state_ref, &events_tx_cb, false);
                                let _ =
                                    events_tx_cb.send(VoiceEngineEvent::ScreenShareEnded { reason });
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
            'pump: while !stop_flag.load(Ordering::Acquire)
                && matches!(
                    stop_rx.try_recv(),
                    Err(std::sync::mpsc::TryRecvError::Empty)
                )
            {
                match audio_rx.recv_timeout(Duration::from_millis(15)) {
                    Ok(chunk) => {
                        let ch = usize::from(chunk.channels.max(1));
                        if chunk.sample_rate != VOICE_SAMPLE_RATE || ch != 2 {
                            continue;
                        }
                        let frame_samples = (VOICE_SAMPLE_RATE as usize / 100) * ch;
                        accum.extend_from_slice(&chunk.pcm_i16);
                        while accum.len() >= frame_samples {
                            if stop_flag.load(Ordering::Acquire)
                                || !matches!(
                                    stop_rx.try_recv(),
                                    Err(std::sync::mpsc::TryRecvError::Empty)
                                )
                            {
                                break 'pump;
                            }
                            let slice: Vec<i16> = accum.drain(..frame_samples).collect();
                            let samples_per_channel = (frame_samples / ch) as u32;
                            let frame = AudioFrame {
                                data: Cow::Owned(slice),
                                sample_rate: VOICE_SAMPLE_RATE,
                                num_channels: 2,
                                samples_per_channel,
                            };
                            if let Err(err) = rt_handle.block_on(audio_source.capture_frame(&frame))
                            {
                                tracing::debug!(%err, "WASAPI loopback capture_frame stopped");
                                break 'pump;
                            }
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

fn mic_publish_options(opus_bitrate_bps: u32) -> TrackPublishOptions {
    TrackPublishOptions {
        source: TrackSource::Microphone,
        audio_encoding: Some(AudioEncoding {
            max_bitrate: u64::from(opus_bitrate_bps),
        }),
        dtx: true,
        red: true,
        ..Default::default()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LivekitConnectFailureKind {
    AuthRejected,
    SignalingDns,
    SignalingTls,
    SignalingHttpStatus,
    SignalingTimeout,
    SignalingTransport,
    IceOrDtlsFailed,
    IceOrDtlsTimeout,
}

fn classify_livekit_connect_failure(
    err: &str,
    outer_timed_out: bool,
    elapsed: Duration,
) -> LivekitConnectFailureKind {
    if is_auth_rejection(err) {
        return LivekitConnectFailureKind::AuthRejected;
    }
    let lower = err.to_ascii_lowercase();
    let is_ice_or_media = lower.contains("ice")
        || lower.contains("stun")
        || lower.contains("turn")
        || lower.contains("relay")
        || lower.contains("peerconnection")
        || lower.contains("peer connection")
        || lower.contains("dtls")
        || lower.contains("negotiation");

    if lower.contains("signal failure") || lower.contains("signal:") || lower.contains("signal ") {
        if lower.contains("timed out") || lower.contains("timeout") {
            return LivekitConnectFailureKind::SignalingTimeout;
        }
        if lower.contains("dns") || lower.contains("resolve") || lower.contains("lookup address") {
            return LivekitConnectFailureKind::SignalingDns;
        }
        if lower.contains("certificate") || lower.contains("tls") || lower.contains("handshake") {
            return LivekitConnectFailureKind::SignalingTls;
        }
        if lower.contains("unexpected status")
            || lower.contains("502")
            || lower.contains("503")
            || lower.contains("404")
        {
            return LivekitConnectFailureKind::SignalingHttpStatus;
        }
        return LivekitConnectFailureKind::SignalingTransport;
    }

    if is_ice_or_media {
        return if outer_timed_out || lower.contains("timed out") || lower.contains("timeout") {
            LivekitConnectFailureKind::IceOrDtlsTimeout
        } else {
            LivekitConnectFailureKind::IceOrDtlsFailed
        };
    }

    if lower.contains("dns")
        || lower.contains("resolve")
        || lower.contains("lookup address")
        || lower.contains("11001")
    {
        return LivekitConnectFailureKind::SignalingDns;
    }
    if lower.contains("certificate") || lower.contains("tls") || lower.contains("handshake") {
        return LivekitConnectFailureKind::SignalingTls;
    }
    if lower.contains("unexpected status")
        || lower.contains("bad gateway")
        || lower.contains("502")
        || lower.contains("503")
        || lower.contains("404")
    {
        return LivekitConnectFailureKind::SignalingHttpStatus;
    }
    if lower.contains("connection refused")
        || lower.contains("websocket")
        || lower.contains("invalid url")
        || lower.contains("http")
        || lower.contains("10061")
    {
        return LivekitConnectFailureKind::SignalingTransport;
    }
    if outer_timed_out || lower.contains("timed out") || lower.contains("timeout") {
        return LivekitConnectFailureKind::IceOrDtlsTimeout;
    }
    if elapsed < Duration::from_millis(2500) {
        LivekitConnectFailureKind::SignalingTransport
    } else {
        LivekitConnectFailureKind::IceOrDtlsFailed
    }
}

fn is_fast_signaling_failure(err: &str, elapsed: Duration) -> bool {
    matches!(
        classify_livekit_connect_failure(err, false, elapsed),
        LivekitConnectFailureKind::AuthRejected
            | LivekitConnectFailureKind::SignalingDns
            | LivekitConnectFailureKind::SignalingTls
            | LivekitConnectFailureKind::SignalingHttpStatus
            | LivekitConnectFailureKind::SignalingTimeout
            | LivekitConnectFailureKind::SignalingTransport
    )
}

fn is_publish_with_join_fallback_error(err: &str) -> bool {
    if is_auth_rejection(err) {
        return false;
    }
    let lower = err.to_ascii_lowercase();
    if lower.contains("timed out") || lower.contains("таймаут") {
        return false;
    }
    lower.contains("join_request")
        || lower.contains("publish_with_join")
        || lower.contains("not implemented")
        || lower.contains("unsupported")
        || lower.contains("status: 404")
        || lower.contains("status: 405")
        || lower.contains("status: 501")
        || lower.contains("404 not found")
        || lower.contains("405 method")
        || lower.contains("501 not")
}

fn detect_local_ipv6_route() -> bool {
    let Ok(sock) = UdpSocket::bind("[::]:0") else {
        return false;
    };
    if sock.connect("[2001:4860:4860::8888]:443").is_err() {
        return false;
    }
    let Ok(local) = sock.local_addr() else {
        return false;
    };
    match local.ip() {
        IpAddr::V6(v6) => {
            let seg0 = v6.segments()[0];
            let is_link_local = (seg0 & 0xffc0) == 0xfe80;
            let is_ula = (seg0 & 0xfe00) == 0xfc00;
            !v6.is_unspecified()
                && !v6.is_loopback()
                && !v6.is_multicast()
                && !is_link_local
                && !is_ula
        }
        IpAddr::V4(_) => false,
    }
}

fn extract_ice_scheme_and_host(url: &str) -> Option<(String, &str)> {
    let (scheme_raw, rest_raw) = url.trim().split_once(':')?;
    let scheme = scheme_raw.trim().to_ascii_lowercase();
    let rest = rest_raw.strip_prefix("//").unwrap_or(rest_raw).trim();
    let authority = rest.split(['?', ';']).next().unwrap_or("").trim();
    if authority.is_empty() {
        return None;
    }
    let authority = authority
        .rsplit_once('@')
        .map(|(_, host_port)| host_port)
        .unwrap_or(authority);
    let host = if let Some(inner) = authority.strip_prefix('[') {
        inner.split(']').next().unwrap_or("").trim()
    } else if authority.matches(':').count() > 1 {
        authority
    } else {
        authority.split(':').next().unwrap_or("").trim()
    };
    (!host.is_empty()).then_some((scheme, host))
}

fn is_ipv6_ice_url(url: &str, host: &str) -> bool {
    let lower = url.to_ascii_lowercase();
    host.contains(':')
        || host.parse::<IpAddr>().is_ok_and(|ip| ip.is_ipv6())
        || lower.contains(":[")
        || lower.contains("/[")
}

fn is_third_party_stun_host(host: &str) -> bool {
    let h = host.trim_end_matches('.').to_ascii_lowercase();
    h == "stun.cloudflare.com"
        || h.ends_with(".cloudflare.com")
        || h == "stun.l.google.com"
        || h.ends_with(".l.google.com")
        || h == "stun.stunprotocol.org"
        || h == "global.stun.twilio.com"
}

fn ice_url_priority(url: &str, transport: IceTransportsType) -> u8 {
    let lower = url.trim().to_ascii_lowercase();
    let Some((scheme, rest)) = lower.split_once(':') else {
        return 9;
    };
    let rest_no_query = rest.split(['?', ';']).next().unwrap_or(rest);
    let is_port_443 = rest_no_query.ends_with(":443");
    let is_tcp = lower.contains("transport=tcp");
    let is_udp = lower.contains("transport=udp") || (!is_tcp && scheme == "turn");

    if transport == IceTransportsType::Relay {
        match scheme {
            "turns" if is_port_443 => 0,
            "turns" => 1,
            "turn" if is_tcp => 2,
            "turn" if is_udp => 3,
            _ => 4,
        }
    } else {
        match scheme {
            "stun" => 0,
            "turn" if is_udp => 1,
            "turn" if is_tcp => 2,
            "turns" if is_port_443 => 3,
            "turns" => 4,
            _ => 5,
        }
    }
}

fn summarize_ice_server_urls(servers: &[IceServer]) -> Vec<String> {
    let mut urls = Vec::new();
    for s in servers {
        for u in &s.urls {
            if !urls.iter().any(|e| e == u) {
                urls.push(u.clone());
            }
        }
    }
    urls
}

#[derive(Debug, Default, Clone, PartialEq)]
pub(crate) struct SelectedCandidatePairSummary {
    pub local: String,
    pub remote: String,
    pub state: Option<String>,
    pub nominated: bool,
    pub rtt_ms: Option<u64>,
    pub bytes_sent: u64,
    pub bytes_received: u64,
    pub requests_sent: u64,
    pub responses_received: u64,
}

#[derive(Debug, Default, Clone, PartialEq)]
pub(crate) struct IceSessionDiagnostics {
    pub pc_role: Option<&'static str>,
    pub ice_state: Option<String>,
    pub dtls_state: Option<String>,
    pub tls_version: Option<String>,
    pub srtp_cipher: Option<String>,
    pub local_candidates: Vec<String>,
    pub remote_candidates: Vec<String>,
    pub selected_pair: Option<SelectedCandidatePairSummary>,
}

fn format_ice_candidate_summary(c: &IceCandidateStats) -> String {
    let kind = match c.candidate_type {
        Some(IceCandidateType::Host) => "host",
        Some(IceCandidateType::Srflx) => "srflx",
        Some(IceCandidateType::Prflx) => "prflx",
        Some(IceCandidateType::Relay) => "relay",
        None => "unknown",
    };
    let proto = if c.protocol.trim().is_empty() {
        "?".to_string()
    } else {
        c.protocol.trim().to_ascii_lowercase()
    };
    let relay_suffix = match c.relay_protocol {
        Some(IceServerTransportProtocol::Tls) => "(tls)".to_string(),
        Some(IceServerTransportProtocol::Tcp) => "(tcp)".to_string(),
        Some(IceServerTransportProtocol::Udp) => "(udp)".to_string(),
        None => String::new(),
    };
    let addr = if c.address.trim().is_empty() {
        if c.port > 0 {
            format!(":{}", c.port)
        } else {
            String::new()
        }
    } else if c.port > 0 {
        format!("@{}:{}", c.address.trim(), c.port)
    } else {
        format!("@{}", c.address.trim())
    };
    format!("{kind}/{proto}{relay_suffix}{addr}")
}

fn collect_diagnostics_from_rtc_stats(
    pc_role: &'static str,
    stats: &[RtcStats],
) -> IceSessionDiagnostics {
    let mut transports: Vec<&TransportStats> = Vec::new();
    let mut pairs: HashMap<&str, &CandidatePairStats> = HashMap::new();
    let mut locals: HashMap<&str, &IceCandidateStats> = HashMap::new();
    let mut remotes: HashMap<&str, &IceCandidateStats> = HashMap::new();
    let mut local_summaries = Vec::new();
    let mut remote_summaries = Vec::new();

    for entry in stats {
        match entry {
            RtcStats::Transport(t) => transports.push(t),
            RtcStats::CandidatePair(p) => {
                pairs.insert(p.rtc.id.as_str(), p);
            }
            RtcStats::LocalCandidate(lc) => {
                locals.insert(lc.rtc.id.as_str(), &lc.local_candidate);
                let summary = format_ice_candidate_summary(&lc.local_candidate);
                if !local_summaries.iter().any(|s| s == &summary) {
                    local_summaries.push(summary);
                }
            }
            RtcStats::RemoteCandidate(rc) => {
                remotes.insert(rc.rtc.id.as_str(), &rc.remote_candidate);
                let summary = format_ice_candidate_summary(&rc.remote_candidate);
                if !remote_summaries.iter().any(|s| s == &summary) {
                    remote_summaries.push(summary);
                }
            }
            _ => {}
        }
    }

    let primary_transport = transports
        .iter()
        .find(|t| !t.transport.selected_candidate_pair_id.is_empty())
        .or_else(|| transports.first())
        .copied();

    let selected_pair_stats = primary_transport
        .and_then(|t| {
            pairs
                .get(t.transport.selected_candidate_pair_id.as_str())
                .copied()
        })
        .or_else(|| pairs.values().find(|p| p.candidate_pair.nominated).copied());

    let selected_pair = selected_pair_stats.map(|p| {
        let local = locals
            .get(p.candidate_pair.local_candidate_id.as_str())
            .map(|c| format_ice_candidate_summary(c))
            .unwrap_or_else(|| p.candidate_pair.local_candidate_id.clone());
        let remote = remotes
            .get(p.candidate_pair.remote_candidate_id.as_str())
            .map(|c| format_ice_candidate_summary(c))
            .unwrap_or_else(|| p.candidate_pair.remote_candidate_id.clone());
        let rtt_ms = (p.candidate_pair.current_round_trip_time.is_finite()
            && p.candidate_pair.current_round_trip_time > 0.0)
            .then_some((p.candidate_pair.current_round_trip_time * 1000.0).round() as u64);
        SelectedCandidatePairSummary {
            local,
            remote,
            state: p.candidate_pair.state.map(|s| format!("{s:?}")),
            nominated: p.candidate_pair.nominated,
            rtt_ms,
            bytes_sent: p.candidate_pair.bytes_sent,
            bytes_received: p.candidate_pair.bytes_received,
            requests_sent: p.candidate_pair.requests_sent,
            responses_received: p.candidate_pair.responses_received,
        }
    });

    IceSessionDiagnostics {
        pc_role: Some(pc_role),
        ice_state: primary_transport
            .and_then(|t| t.transport.ice_state)
            .map(|s| format!("{s:?}")),
        dtls_state: primary_transport
            .and_then(|t| t.transport.dtls_state)
            .map(|s| format!("{s:?}")),
        tls_version: primary_transport
            .map(|t| t.transport.tls_version.clone())
            .filter(|s| !s.is_empty()),
        srtp_cipher: primary_transport
            .map(|t| t.transport.srtp_cipher.clone())
            .filter(|s| !s.is_empty()),
        local_candidates: local_summaries,
        remote_candidates: remote_summaries,
        selected_pair,
    }
}

pub(crate) fn extract_ice_diagnostics_from_stats(stats: &SessionStats) -> IceSessionDiagnostics {
    let pub_diag = collect_diagnostics_from_rtc_stats("publisher", &stats.publisher_stats);
    if pub_diag.selected_pair.is_some()
        || !pub_diag.local_candidates.is_empty()
        || stats.subscriber_stats.is_empty()
    {
        return pub_diag;
    }
    collect_diagnostics_from_rtc_stats("subscriber", &stats.subscriber_stats)
}

async fn log_room_ice_diagnostics(
    room: &Room,
    room_id: &str,
    ws_url: &str,
    transport: IceTransportsType,
    phase: &str,
) {
    match tokio::time::timeout(Duration::from_secs(2), room.get_stats()).await {
        Ok(Ok(stats)) => {
            let diag = extract_ice_diagnostics_from_stats(&stats);
            if let Some(pair) = diag.selected_pair {
                tracing::info!(
                    target: "astra_voice_ice",
                    stage = "ice_selected_pair",
                    phase,
                    room_id = %room_id,
                    ws_url = %ws_url,
                    policy = ?transport,
                    pc_role = diag.pc_role.unwrap_or("unknown"),
                    ice_state = ?diag.ice_state,
                    dtls_state = ?diag.dtls_state,
                    tls_version = ?diag.tls_version,
                    srtp_cipher = ?diag.srtp_cipher,
                    selected_local = %pair.local,
                    selected_remote = %pair.remote,
                    pair_state = ?pair.state,
                    nominated = pair.nominated,
                    rtt_ms = ?pair.rtt_ms,
                    bytes_sent = pair.bytes_sent,
                    bytes_received = pair.bytes_received,
                    requests_sent = pair.requests_sent,
                    responses_received = pair.responses_received,
                    local_candidates = ?diag.local_candidates,
                    remote_candidates = ?diag.remote_candidates,
                    "Active LiveKit ICE candidate pair"
                );
            } else {
                tracing::info!(
                    target: "astra_voice_ice",
                    stage = "ice_stats_snapshot",
                    phase,
                    room_id = %room_id,
                    ws_url = %ws_url,
                    policy = ?transport,
                    pc_role = diag.pc_role.unwrap_or("unknown"),
                    ice_state = ?diag.ice_state,
                    dtls_state = ?diag.dtls_state,
                    local_candidates = ?diag.local_candidates,
                    remote_candidates = ?diag.remote_candidates,
                    "LiveKit ICE diagnostics snapshot (no selected candidate pair yet)"
                );
            }
        }
        Ok(Err(err)) => {
            tracing::debug!(
                target: "astra_voice_ice",
                stage = "ice_stats_error",
                phase,
                room_id = %room_id,
                %err,
                "Failed to read LiveKit WebRTC stats"
            );
        }
        Err(_) => {
            tracing::debug!(
                target: "astra_voice_ice",
                stage = "ice_stats_timeout",
                phase,
                room_id = %room_id,
                "Timed out reading LiveKit WebRTC stats"
            );
        }
    }
}

fn filter_ice_servers_for_transport(
    raw: &[serde_json::Value],
    transport: IceTransportsType,
    allow_ipv6: bool,
) -> Vec<IceServer> {
    struct ParsedEntry {
        urls: Vec<(String, String, String)>, // (original_url, scheme, host)
        username: String,
        password: String,
    }

    let mut entries = Vec::new();
    let mut has_first_party_all_candidate = false;

    for item in raw {
        let raw_urls: Vec<String> = match item.get("urls") {
            Some(serde_json::Value::String(s)) => vec![s.clone()],
            Some(serde_json::Value::Array(arr)) => arr
                .iter()
                .filter_map(|v| v.as_str().map(ToOwned::to_owned))
                .collect(),
            _ => continue,
        };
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

        let mut parsed_urls = Vec::new();
        for raw_u in raw_urls {
            let trimmed = raw_u.trim();
            if trimmed.is_empty() {
                continue;
            }
            let lower = trimmed.to_ascii_lowercase();
            if lower.contains("transport=dtls") {
                continue;
            }
            let Some((scheme, host)) = extract_ice_scheme_and_host(trimmed) else {
                continue;
            };
            if !allow_ipv6 && is_ipv6_ice_url(trimmed, host) {
                continue;
            }
            let host_owned = host.to_string();
            if scheme == "turn"
                || scheme == "turns"
                || (scheme == "stun" && !is_third_party_stun_host(&host_owned))
            {
                has_first_party_all_candidate = true;
            }
            parsed_urls.push((trimmed.to_string(), scheme, host_owned));
        }
        if !parsed_urls.is_empty() {
            entries.push(ParsedEntry {
                urls: parsed_urls,
                username,
                password,
            });
        }
    }

    let mut seen_urls = HashSet::<String>::new();
    let mut kept_fallback_stun = false;
    let mut out = Vec::new();

    for entry in entries {
        let mut urls_for_entry = Vec::new();
        for (url, scheme, host) in entry.urls {
            let keep = match transport {
                IceTransportsType::Relay => scheme == "turn" || scheme == "turns",
                _ => match scheme.as_str() {
                    // Keep first-party STUN, TURN (UDP/TCP), and TURNS (TLS/443 & TLS/5349) in
                    // `All` mode so WebRTC seamlessly falls back UDP -> TCP -> TURN/UDP -> TURN/TLS
                    // during the initial attempt instead of timing out before trying 443.
                    "turn" | "turns" => true,
                    "stuns" => false,
                    "stun" => {
                        if !is_third_party_stun_host(&host) {
                            true
                        } else if !has_first_party_all_candidate && !kept_fallback_stun {
                            kept_fallback_stun = true;
                            true
                        } else {
                            false
                        }
                    }
                    _ => false,
                },
            };
            if !keep {
                continue;
            }
            let dedup_key = url.to_ascii_lowercase();
            if seen_urls.insert(dedup_key) {
                urls_for_entry.push(url);
            }
        }
        if !urls_for_entry.is_empty() {
            urls_for_entry.sort_by_key(|u| ice_url_priority(u, transport));
            out.push(IceServer {
                urls: urls_for_entry,
                username: entry.username,
                password: entry.password,
            });
        }
    }

    out.sort_by_key(|srv| {
        srv.urls
            .iter()
            .map(|u| ice_url_priority(u, transport))
            .min()
            .unwrap_or(9)
    });

    out
}

fn has_relay_ice_server(servers: &[IceServer]) -> bool {
    servers.iter().any(|s| {
        s.urls.iter().any(|u| {
            let l = u.trim().to_ascii_lowercase();
            l.starts_with("turn:") || l.starts_with("turns:")
        })
    })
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

fn clamp_video_dimensions(w: u32, h: u32, max_dim: u32) -> (u32, u32) {
    let longest = w.max(h);
    if longest <= max_dim {
        return (w, h);
    }
    let capped_max = (max_dim & !1).max(2);
    let scale = (max_dim as f64) / (longest as f64);
    let nw = (((w as f64) * scale).round() as u32).clamp(2, capped_max) & !1;
    let nh = (((h as f64) * scale).round() as u32).clamp(2, capped_max) & !1;
    (nw.max(2), nh.max(2))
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

    #[test]
    fn clamp_video_dimensions_clamps_both_landscape_and_portrait_frames() {
        assert_eq!(clamp_video_dimensions(1920, 1080, 1280), (1280, 720));
        assert_eq!(clamp_video_dimensions(1080, 1920, 1280), (720, 1280));
        assert_eq!(clamp_video_dimensions(720, 1280, 1280), (720, 1280));
        assert_eq!(clamp_video_dimensions(640, 480, 1280), (640, 480));
        assert_eq!(clamp_video_dimensions(1920, 1, 1280), (1280, 2));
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
            ns_strength_pct: 85,
            voice_gate_pct: 10,
            echo_cancellation: true,
            auto_gain_control: true,
            eq_low_db: 0,
            eq_mid_db: 0,
            eq_high_db: 0,
            input_gain_pct: 100,
        });
        assert!(
            !initial.echo_cancellation && !initial.noise_suppression && !initial.auto_gain_control,
            "NativeAudioSource must always disable libwebrtc APM to avoid double-processing after custom DSP"
        );

        let engine = LiveKitVoiceEngine::new();
        let src = NativeAudioSource::new(initial, VOICE_SAMPLE_RATE, 1, 0);
        *engine.active_audio_source.write() = Some(src.clone());

        let updated = VoiceDspConfig {
            noise_suppression: true,
            ns_strength_pct: 75,
            voice_gate_pct: 25,
            echo_cancellation: true,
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
        assert!(!live_opts.noise_suppression);
        assert!(!live_opts.auto_gain_control);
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
                resolution: ScreenShareResolution::FullHd1080,
                fps: ScreenShareFps::Fps60,
            }))
            .is_err()
        );
        assert!(
            validate_windows_screen_share_target(Some(&ScreenShareTarget {
                is_monitor: true,
                handle_raw: 0x1234,
                process_id: 0,
                capture_process_audio: false,
                resolution: ScreenShareResolution::Uhd2160,
                fps: ScreenShareFps::Fps180,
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
                    resolution: ScreenShareResolution::FullHd1080,
                    fps: ScreenShareFps::Fps60,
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

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn reconnecting_stall_watchdog_breaks_out_of_frozen_reconnecting_state_and_emits_unexpected_before_disconnected()
     {
        let engine = Arc::new(LiveKitVoiceEngine::new());
        let mut rx = engine.subscribe_events();
        let (ev_tx, ev_rx) = mpsc::unbounded_channel::<RoomEvent>();
        engine
            .activate_session_and_spawn_events(
                None,
                None,
                None,
                ev_rx,
                "voice-stall-room".into(),
                25,
                None,
                None,
                None,
                None,
                Arc::new(AtomicBool::new(false)),
                SessionActivationMeta {
                    reconnecting_stall_timeout: Some(Duration::from_millis(80)),
                    ..Default::default()
                },
            )
            .await
            .unwrap();

        while rx.try_recv().is_ok() {}
        ev_tx.send(RoomEvent::Reconnecting).unwrap();

        let mut events = Vec::new();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while tokio::time::Instant::now() < deadline {
            if let Ok(Ok(ev)) = tokio::time::timeout(Duration::from_millis(50), rx.recv()).await {
                let done = matches!(
                    ev,
                    VoiceEngineEvent::StateChanged(VoiceConnectionState::Disconnected)
                );
                events.push(ev);
                if done {
                    break;
                }
            }
        }
        drop(ev_tx);

        let reconnecting_idx = events.iter().position(|e| {
            matches!(
                e,
                VoiceEngineEvent::StateChanged(VoiceConnectionState::Reconnecting { .. })
            )
        });
        let unexpected_idx = events.iter().position(|e| {
            matches!(
                e,
                VoiceEngineEvent::UnexpectedDisconnect { room_id, reason }
                    if room_id == "voice-stall-room" && reason.contains("Таймаут")
            )
        });
        let disconnected_idx = events.iter().position(|e| {
            matches!(
                e,
                VoiceEngineEvent::StateChanged(VoiceConnectionState::Disconnected)
            )
        });

        assert!(reconnecting_idx.is_some(), "must enter Reconnecting first");
        let u_idx = unexpected_idx.expect("stalled Reconnecting must emit UnexpectedDisconnect");
        let d_idx = disconnected_idx.expect("stalled Reconnecting must finish Disconnected");
        assert!(
            u_idx < d_idx,
            "UnexpectedDisconnect must be emitted before StateChanged(Disconnected)"
        );
        assert_eq!(engine.state(), VoiceConnectionState::Disconnected);
    }

    #[test]
    fn capture_pipeline_agc_and_ns_strongly_attenuate_stationary_noise_during_pauses() {
        let calc_rms_i16 = |samples: &[i16]| -> f64 {
            if samples.is_empty() {
                return 0.0;
            }
            let sum_sq: f64 = samples
                .iter()
                .map(|&s| {
                    let f = f64::from(s) / 32_768.0;
                    f * f
                })
                .sum();
            (sum_sq / (samples.len() as f64)).sqrt()
        };

        // Stationary broadband noise (~-30 dBFS, RMS ~0.032) plus realistic multi-formant speech.
        let total_frames = 300usize; // 1.5 s speech+noise, then 1.5 s noise-only pause
        let speech_frames = 150usize;
        let mut seed = 0x51A7_E9C3u32;
        let mut sample_idx = 0usize;
        let mut input_frames: Vec<[i16; APM_FRAME_SAMPLES]> = Vec::with_capacity(total_frames);
        let mut raw_pause_noise: Vec<i16> = Vec::new();

        for f_idx in 0..total_frames {
            let mut frame = [0i16; APM_FRAME_SAMPLES];
            for slot in &mut frame {
                seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                // Uniform[-1, 1] * 0.055 gives stationary RMS ~= 0.055 / sqrt(3) ~= 0.0318 (~-30 dBFS)
                let noise = ((seed >> 16) as f32 / 32_767.5 - 1.0) * 0.055;
                let speech = if f_idx < speech_frames {
                    let t = (sample_idx as f64) / f64::from(VOICE_SAMPLE_RATE);
                    let env = 0.55 + 0.45 * (std::f64::consts::TAU * 3.6 * t).sin();
                    let tonal = 0.16 * (std::f64::consts::TAU * 220.0 * t).sin()
                        + 0.13 * (std::f64::consts::TAU * 580.0 * t).sin()
                        + 0.09 * (std::f64::consts::TAU * 1_240.0 * t).sin()
                        + 0.05 * (std::f64::consts::TAU * 2_380.0 * t).sin();
                    (tonal * env) as f32
                } else {
                    0.0
                };
                sample_idx += 1;
                *slot = ((speech + noise).clamp(-0.95, 0.95) * 32_767.0).round() as i16;
            }
            if f_idx >= speech_frames + 70 {
                raw_pause_noise.extend_from_slice(&frame);
            }
            input_frames.push(frame);
        }
        let raw_noise_rms = calc_rms_i16(&raw_pause_noise);
        assert!(
            raw_noise_rms > 0.025 && raw_noise_rms < 0.040,
            "unexpected raw stationary noise RMS: {raw_noise_rms:.5}"
        );

        let run_scenario = |gate_pct: u8| -> (f64, f64, f64, bool) {
            let cfg = VoiceDspConfig {
                noise_suppression: true,
                ns_strength_pct: 90,
                voice_gate_pct: gate_pct,
                echo_cancellation: true,
                auto_gain_control: true,
                eq_low_db: 0,
                eq_mid_db: 0,
                eq_high_db: 0,
                input_gain_pct: 100,
            };
            let mut apm = WebRtcApmProcessor::new();
            let mut rnnoise_vad = RnnoiseVadProcessor::new();
            let mut f32_buf = [0.0f32; RNNOISE_FRAME_SIZE];
            let mut speech_out = Vec::new();
            let mut pause_out = Vec::new();
            let mut saw_speech = false;

            for (f_idx, src_frame) in input_frames.iter().enumerate() {
                let mut raw = *src_frame;
                let (pcm, speaking) = process_voice_capture_frame(
                    &mut raw,
                    cfg,
                    &mut apm,
                    &mut rnnoise_vad,
                    &mut f32_buf,
                );
                if (20..speech_frames).contains(&f_idx) {
                    speech_out.extend_from_slice(&pcm);
                    saw_speech |= speaking;
                } else if f_idx >= speech_frames + 70 {
                    pause_out.extend_from_slice(&pcm);
                }
            }
            let speech_rms = calc_rms_i16(&speech_out);
            let pause_rms = calc_rms_i16(&pause_out);
            let att_db = 20.0 * (pause_rms.max(1e-7) / raw_noise_rms).log10();
            (speech_rms, pause_rms, att_db, saw_speech)
        };

        // 1) Default profile: AEC3 + RNNoise 90% + hybrid Voice Gate 20% + post-AGC2
        let (speech_gated, pause_gated, att_gated_db, saw_speech_gated) = run_scenario(20);
        // 2) Gate disabled: AEC3 + RNNoise 90% + post-AGC2 (proves RNNoise + post-AGC2 alone do not amplify pause noise)
        let (speech_nogate, pause_nogate, att_nogate_db, saw_speech_nogate) = run_scenario(0);

        eprintln!(
            "NOISE_TEST_METRICS raw_noise_rms={raw_noise_rms:.5} \
             gated(gate=20%): speech_rms={speech_gated:.4} pause_rms={pause_gated:.5} att_db={att_gated_db:.2} saw_speech={saw_speech_gated} | \
             nogate(gate=0%): speech_rms={speech_nogate:.4} pause_rms={pause_nogate:.5} att_db={att_nogate_db:.2} saw_speech={saw_speech_nogate}"
        );

        assert!(
            saw_speech_gated,
            "speech must trigger local speaking indicator"
        );
        assert!(
            speech_gated > 0.04,
            "speech must remain clear and audible with gate=20%: speech_rms={speech_gated:.4}"
        );
        assert!(
            pause_gated < raw_noise_rms * 0.10 && att_gated_db <= -20.0,
            "with AGC+NS+Gate(20%), pause noise must attenuate by >= 20 dB: raw={raw_noise_rms:.5}, out={pause_gated:.5}, att_db={att_gated_db:.2}"
        );

        assert!(
            saw_speech_nogate,
            "speech must trigger speaking with gate=0%"
        );
        assert!(
            speech_nogate > 0.04,
            "speech must remain clear with gate=0%: speech_rms={speech_nogate:.4}"
        );
        assert!(
            pause_nogate < raw_noise_rms && att_nogate_db <= -15.0,
            "with AGC+NS(90%) and gate=0%, pause noise must never be amplified and must attenuate >= 15 dB: raw={raw_noise_rms:.5}, out={pause_nogate:.5}, att_db={att_nogate_db:.2}"
        );
    }

    #[test]
    fn screen_share_publish_options_propagate_bitrate_fps_and_maintain_resolution() {
        let opts_1080_30 = build_screen_share_publish_options(
            ScreenShareResolution::FullHd1080,
            ScreenShareFps::Fps30,
        );
        assert_eq!(opts_1080_30.source, TrackSource::Screenshare);
        assert_eq!(opts_1080_30.video_codec, VideoCodec::H264);
        assert!(!opts_1080_30.simulcast);
        assert_eq!(
            opts_1080_30.degradation_preference,
            Some(DegradationPreference::MaintainResolution)
        );
        let enc_1080_30 = opts_1080_30.video_encoding.expect("encoding 1080p30");
        assert_eq!(enc_1080_30.max_bitrate, 5_000_000);
        assert!((enc_1080_30.max_framerate - 30.0).abs() < 0.01);

        let opts_2k_120 = build_screen_share_publish_options(
            ScreenShareResolution::Qhd1440,
            ScreenShareFps::Fps120,
        );
        let enc_2k_120 = opts_2k_120.video_encoding.expect("encoding 2K120");
        assert_eq!(enc_2k_120.max_bitrate, 20_000_000);
        assert!((enc_2k_120.max_framerate - 120.0).abs() < 0.01);

        let opts_4k_180 = build_screen_share_publish_options(
            ScreenShareResolution::Uhd2160,
            ScreenShareFps::Fps180,
        );
        let enc_4k_180 = opts_4k_180.video_encoding.expect("encoding 4K180");
        assert_eq!(enc_4k_180.max_bitrate, 45_000_000);
        assert!((enc_4k_180.max_framerate - 180.0).abs() < 0.01);
        assert!(!opts_4k_180.simulcast);
        assert_eq!(
            opts_4k_180.degradation_preference,
            Some(DegradationPreference::MaintainResolution)
        );
    }

    #[test]
    fn camera_publish_options_reflect_requested_and_fallback_actual_fps() {
        let opts_30 = build_camera_publish_options(CameraFps::Fps30, None);
        assert_eq!(opts_30.source, TrackSource::Camera);
        assert_eq!(opts_30.video_codec, VideoCodec::H264);
        assert!(!opts_30.simulcast);
        assert_eq!(
            opts_30.degradation_preference,
            Some(DegradationPreference::Balanced)
        );
        let enc_30 = opts_30.video_encoding.expect("encoding 30");
        assert_eq!(enc_30.max_bitrate, 2_000_000);
        assert!((enc_30.max_framerate - 30.0).abs() < 0.01);

        let opts_60 = build_camera_publish_options(CameraFps::Fps60, Some(60));
        assert_eq!(
            opts_60.degradation_preference,
            Some(DegradationPreference::MaintainFramerate)
        );
        let enc_60 = opts_60.video_encoding.expect("encoding 60");
        assert_eq!(enc_60.max_bitrate, 4_000_000);
        assert!((enc_60.max_framerate - 60.0).abs() < 0.01);

        let opts_120 = build_camera_publish_options(CameraFps::Fps120, Some(120));
        assert_eq!(
            opts_120.degradation_preference,
            Some(DegradationPreference::MaintainFramerate)
        );
        let enc_120 = opts_120.video_encoding.expect("encoding 120");
        assert_eq!(enc_120.max_bitrate, 7_500_000);
        assert!((enc_120.max_framerate - 120.0).abs() < 0.01);

        // Fallback: requested 120, hardware negotiated 60 -> publish caps at 60 FPS / 4.0 Mbps
        let opts_fb_60 = build_camera_publish_options(CameraFps::Fps120, Some(60));
        let enc_fb_60 = opts_fb_60.video_encoding.expect("encoding fallback 60");
        assert_eq!(enc_fb_60.max_bitrate, 4_000_000);
        assert!((enc_fb_60.max_framerate - 60.0).abs() < 0.01);

        // Fallback: requested 60, hardware negotiated 30 -> publish caps at 30 FPS / 2.0 Mbps
        let opts_fb_30 = build_camera_publish_options(CameraFps::Fps60, Some(30));
        assert_eq!(
            opts_fb_30.degradation_preference,
            Some(DegradationPreference::Balanced)
        );
        let enc_fb_30 = opts_fb_30.video_encoding.expect("encoding fallback 30");
        assert_eq!(enc_fb_30.max_bitrate, 2_000_000);
        assert!((enc_fb_30.max_framerate - 30.0).abs() < 0.01);
    }

    #[test]
    fn resolve_screen_share_loopback_target_excludes_self_process_and_never_includes_astra() {
        let self_pid = 4242u32;
        assert_eq!(
            resolve_screen_share_loopback_target(
                &ScreenShareTarget {
                    is_monitor: true,
                    handle_raw: 0x100,
                    process_id: 0,
                    capture_process_audio: true,
                    resolution: ScreenShareResolution::FullHd1080,
                    fps: ScreenShareFps::Fps60,
                },
                self_pid
            ),
            Some((self_pid, true))
        );
        assert_eq!(
            resolve_screen_share_loopback_target(
                &ScreenShareTarget {
                    is_monitor: false,
                    handle_raw: 0x200,
                    process_id: 9999,
                    capture_process_audio: true,
                    resolution: ScreenShareResolution::Qhd1440,
                    fps: ScreenShareFps::Fps120,
                },
                self_pid
            ),
            Some((9999, false))
        );
        assert_eq!(
            resolve_screen_share_loopback_target(
                &ScreenShareTarget {
                    is_monitor: false,
                    handle_raw: 0x300,
                    process_id: self_pid,
                    capture_process_audio: true,
                    resolution: ScreenShareResolution::FullHd1080,
                    fps: ScreenShareFps::Fps60,
                },
                self_pid
            ),
            None
        );
        assert_eq!(
            resolve_screen_share_loopback_target(
                &ScreenShareTarget {
                    is_monitor: true,
                    handle_raw: 0x100,
                    process_id: 0,
                    capture_process_audio: false,
                    resolution: ScreenShareResolution::FullHd1080,
                    fps: ScreenShareFps::Fps60,
                },
                self_pid
            ),
            None
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn screen_share_shutdown_stops_and_joins_capture_before_unpublish_and_drop() {
        let log = Arc::new(parking_lot::Mutex::new(Vec::<&'static str>::new()));
        let stop_flag = Arc::new(AtomicBool::new(false));
        let log_j = log.clone();
        let stop_j = stop_flag.clone();

        execute_screen_share_shutdown(
            ScreenShareShutdownItems {
                stop_flag: Some(stop_flag.clone()),
                wgc_guard: Some("v_guard"),
                audio_guard: Some("a_guard"),
                video_sid: Some("TR_VID"),
                audio_sid: Some("TR_AUD"),
                video_source: Some("vid_src"),
                audio_source: Some("aud_src"),
                unpublish: true,
                room_connected: true,
            },
            |_| log.lock().push("signal_video"),
            |_| log.lock().push("signal_audio"),
            |vg, ag| async move {
                assert!(stop_j.load(Ordering::SeqCst));
                if vg.is_some() {
                    log_j.lock().push("join_video");
                }
                if ag.is_some() {
                    log_j.lock().push("join_audio");
                }
                true
            },
            || log.lock().push("clear_preview"),
            |sid| {
                let log_u = log.clone();
                async move {
                    match sid {
                        "TR_VID" => log_u.lock().push("unpublish_video"),
                        "TR_AUD" => log_u.lock().push("unpublish_audio"),
                        _ => {}
                    }
                }
            },
            |vs, asrc| {
                assert_eq!(vs, Some("vid_src"));
                assert_eq!(asrc, Some("aud_src"));
                log.lock().push("drop_sources");
            },
        )
        .await;

        assert_eq!(
            *log.lock(),
            vec![
                "signal_video",
                "signal_audio",
                "join_video",
                "join_audio",
                "clear_preview",
                "unpublish_video",
                "unpublish_audio",
                "drop_sources",
            ]
        );

        // Even if joining capture threads times out, clear_preview and drop still run without hanging.
        let log_timeout = Arc::new(parking_lot::Mutex::new(Vec::<&'static str>::new()));
        execute_screen_share_shutdown(
            ScreenShareShutdownItems {
                stop_flag: Some(Arc::new(AtomicBool::new(false))),
                wgc_guard: Some("v_guard"),
                audio_guard: Some("a_guard"),
                video_sid: Some("TR_VID"),
                audio_sid: None::<&str>,
                video_source: Some("vid_src"),
                audio_source: None::<&str>,
                unpublish: true,
                room_connected: false,
            },
            |_| log_timeout.lock().push("signal_video"),
            |_| log_timeout.lock().push("signal_audio"),
            |_, _| async { false },
            || log_timeout.lock().push("clear_preview"),
            |_| {
                let lu = log_timeout.clone();
                async move {
                    lu.lock().push("unpublish_unexpected");
                }
            },
            |_, _| log_timeout.lock().push("drop_sources"),
        )
        .await;

        assert_eq!(
            *log_timeout.lock(),
            vec![
                "signal_video",
                "signal_audio",
                "clear_preview",
                "drop_sources"
            ]
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn native_audio_source_zero_queue_accepts_10ms_frames_and_drops_cleanly() {
        for _ in 0..8 {
            let src_stereo = NativeAudioSource::new(
                AudioSourceOptions {
                    echo_cancellation: false,
                    noise_suppression: false,
                    auto_gain_control: false,
                },
                VOICE_SAMPLE_RATE,
                2,
                0,
            );
            let _track_stereo = LocalAudioTrack::create_audio_track(
                "screen-audio-test",
                RtcAudioSource::Native(src_stereo.clone()),
            );
            let stereo_frame = AudioFrame {
                data: Cow::Owned(vec![120i16; (VOICE_SAMPLE_RATE as usize / 100) * 2]),
                sample_rate: VOICE_SAMPLE_RATE,
                num_channels: 2,
                samples_per_channel: VOICE_SAMPLE_RATE / 100,
            };
            src_stereo
                .capture_frame(&stereo_frame)
                .await
                .expect("zero-queue stereo 10ms frame must succeed");

            let src_mono =
                NativeAudioSource::new(AudioSourceOptions::default(), VOICE_SAMPLE_RATE, 1, 0);
            let _track_mono = LocalAudioTrack::create_audio_track(
                "mic-audio-test",
                RtcAudioSource::Native(src_mono.clone()),
            );
            let mono_frame = AudioFrame {
                data: Cow::Owned(vec![-80i16; VOICE_SAMPLE_RATE as usize / 100]),
                sample_rate: VOICE_SAMPLE_RATE,
                num_channels: 1,
                samples_per_channel: VOICE_SAMPLE_RATE / 100,
            };
            src_mono
                .capture_frame(&mono_frame)
                .await
                .expect("zero-queue mono 10ms frame must succeed");
        }
    }

    #[cfg(target_os = "windows")]
    #[test]
    #[ignore = "Requires live Windows audio output endpoint (run with --ignored --nocapture)"]
    fn live_exclude_current_process_blocks_in_process_cpal_audio() {
        use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};

        let host = cpal::default_host();
        let Ok(out_dev) = host.default_output_device().ok_or(()) else {
            eprintln!("SKIP: no default output device");
            return;
        };
        let Ok(cfg) = out_dev.default_output_config() else {
            eprintln!("SKIP: no default output config");
            return;
        };
        let ch = usize::from(cfg.channels()).max(1);
        let sr = cfg.sample_rate().max(8_000) as f32;
        let stream_cfg: cpal::StreamConfig = cfg.into();
        let mut phase = 0usize;
        let Ok(stream) = out_dev.build_output_stream(
            stream_cfg,
            move |data: &mut [f32], _| {
                for frame in data.chunks_mut(ch) {
                    let s = (std::f32::consts::TAU * 440.0 * (phase as f32) / sr).sin() * 0.25;
                    phase = phase.wrapping_add(1);
                    for slot in frame {
                        *slot = s;
                    }
                }
            },
            |_| {},
            None,
        ) else {
            eprintln!("SKIP: build_output_stream failed");
            return;
        };
        if stream.play().is_err() {
            eprintln!("SKIP: output stream play failed");
            return;
        }

        let (mut cap, rx) =
            astra_win32::wasapi_loopback::WasapiProcessLoopbackCapture::start_system_excluding_current_process()
                .expect("start_system_excluding_current_process");

        let deadline = Instant::now() + Duration::from_millis(350);
        let mut samples = Vec::<i16>::new();
        while Instant::now() < deadline {
            if let Ok(chunk) = rx.recv_timeout(Duration::from_millis(25)) {
                samples.extend_from_slice(&chunk.pcm_i16);
            }
        }
        cap.stop();
        drop(stream);

        let rms = if samples.is_empty() {
            0.0
        } else {
            let sum_sq: f64 = samples
                .iter()
                .map(|&s| {
                    let f = f64::from(s) / 32_768.0;
                    f * f
                })
                .sum();
            (sum_sq / (samples.len() as f64)).sqrt()
        };
        eprintln!(
            "LIVE_LOOPBACK_SELF_EXCLUSION samples={} rms={rms:.6}",
            samples.len()
        );
        assert!(
            rms < 0.005,
            "Current-process audio leaked into ExcludeProcessTree loopback: rms={rms:.6}"
        );
    }

    #[test]
    fn filter_ice_servers_strips_ipv6_duplicates_dtls_and_third_party_stun_in_all_mode() {
        let raw = vec![
            serde_json::json!({
                "urls": [
                    "stun:31.57.13.130:3478",
                    "STUN:31.57.13.130:3478",
                    "stun:stun.l.google.com:19302",
                    "stun:stun.cloudflare.com:3478",
                    "stun:[2001:4860:4860::8888]:19302"
                ]
            }),
            serde_json::json!({
                "urls": [
                    "turn:31.57.13.130:3478?transport=udp",
                    "turn:31.57.13.130:3478?transport=udp",
                    "turn:31.57.13.130:3478?transport=tcp",
                    "turn:31.57.13.130:3478?transport=dtls",
                    "turn:[2001:db8::1]:3478?transport=udp",
                    "turns:turn.arlekin.com.ru:5349?transport=tcp"
                ],
                "username": "u1",
                "credential": "p1"
            }),
        ];

        let filtered = filter_ice_servers_for_transport(&raw, IceTransportsType::All, false);
        let all_urls: Vec<&str> = filtered
            .iter()
            .flat_map(|s| s.urls.iter().map(String::as_str))
            .collect();
        assert_eq!(
            all_urls,
            vec![
                "stun:31.57.13.130:3478",
                "turn:31.57.13.130:3478?transport=udp",
                "turn:31.57.13.130:3478?transport=tcp",
                "turns:turn.arlekin.com.ru:5349?transport=tcp",
            ]
        );
        assert!(has_relay_ice_server(&filtered));

        // When allow_ipv6 is true, IPv6 first-party ICE entries are preserved.
        let with_v6 = filter_ice_servers_for_transport(&raw, IceTransportsType::All, true);
        let v6_urls: Vec<&str> = with_v6
            .iter()
            .flat_map(|s| s.urls.iter().map(String::as_str))
            .collect();
        assert!(v6_urls.contains(&"stun:[2001:4860:4860::8888]:19302"));
        assert!(v6_urls.contains(&"turn:[2001:db8::1]:3478?transport=udp"));

        // Without first-party ICE servers, keep one fallback public STUN rather than empty list.
        let stun_only = vec![serde_json::json!({
            "urls": ["stun:stun.cloudflare.com:3478", "stun:stun.l.google.com:19302"]
        })];
        let fallback_filtered =
            filter_ice_servers_for_transport(&stun_only, IceTransportsType::All, false);
        assert_eq!(fallback_filtered.len(), 1);
        assert_eq!(
            fallback_filtered[0].urls,
            vec!["stun:stun.cloudflare.com:3478"]
        );
    }

    #[test]
    fn filter_ice_servers_keeps_turn_and_turns_tcp_in_relay_mode() {
        let raw = vec![serde_json::json!({
            "urls": [
                "stun:31.57.13.130:3478",
                "stun:stun.cloudflare.com:3478",
                "turn:31.57.13.130:3478?transport=udp",
                "turn:31.57.13.130:3478?transport=tcp",
                "turn:31.57.13.130:3478?transport=dtls",
                "turn:[2001:db8::1]:3478?transport=tcp",
                "turns:turn.arlekin.com.ru:5349?transport=tcp",
                "turns:arlekin.com.ru:443?transport=tcp"
            ],
            "username": "u2",
            "password": "p2"
        })];
        let relay = filter_ice_servers_for_transport(&raw, IceTransportsType::Relay, false);
        let urls: Vec<&str> = relay
            .iter()
            .flat_map(|s| s.urls.iter().map(String::as_str))
            .collect();
        assert_eq!(
            urls,
            vec![
                "turns:arlekin.com.ru:443?transport=tcp",
                "turns:turn.arlekin.com.ru:5349?transport=tcp",
                "turn:31.57.13.130:3478?transport=tcp",
                "turn:31.57.13.130:3478?transport=udp",
            ]
        );
        assert_eq!(relay[0].username, "u2");
        assert_eq!(relay[0].password, "p2");
        assert!(has_relay_ice_server(&relay));
    }

    #[test]
    fn is_fast_signaling_failure_classifies_transport_vs_ice_timeouts() {
        assert_eq!(
            classify_livekit_connect_failure(
                "engine: signal failure: timeout waiting for join response",
                false,
                Duration::from_secs(5)
            ),
            LivekitConnectFailureKind::SignalingTimeout
        );
        assert!(is_fast_signaling_failure(
            "engine: signal failure: timeout waiting for join response",
            Duration::from_secs(5)
        ));
        assert!(is_fast_signaling_failure(
            "signal connection failed: unexpected status 502 Bad Gateway",
            Duration::from_millis(250)
        ));
        assert!(is_fast_signaling_failure(
            "401 Unauthorized invalid token",
            Duration::from_secs(5)
        ));
        assert!(is_fast_signaling_failure(
            "dns lookup failed for rtc.invalid",
            Duration::from_secs(4)
        ));
        assert!(!is_fast_signaling_failure(
            "ICE connection timed out while waiting for candidate pair",
            Duration::from_secs(8)
        ));
        assert!(!is_fast_signaling_failure(
            "timed out establishing PeerConnection DTLS",
            Duration::from_secs(1)
        ));
        assert_eq!(
            classify_livekit_connect_failure("unknown stall", true, Duration::from_secs(12)),
            LivekitConnectFailureKind::IceOrDtlsTimeout
        );
    }

    #[test]
    fn extract_ice_diagnostics_parses_selected_pair_and_candidates() {
        use livekit::webrtc::stats::dictionaries;

        let stats = SessionStats {
            publisher_stats: vec![
                RtcStats::Transport(TransportStats {
                    rtc: dictionaries::RtcStats {
                        id: "T01".into(),
                        timestamp: 100,
                    },
                    transport: dictionaries::TransportStats {
                        selected_candidate_pair_id: "CP_relay".into(),
                        ice_state: Some(livekit::webrtc::stats::IceTransportState::Connected),
                        dtls_state: Some(livekit::webrtc::stats::DtlsTransportState::Connected),
                        tls_version: "FC13".into(),
                        srtp_cipher: "AES_CM_128_HMAC_SHA1_80".into(),
                        ..Default::default()
                    },
                }),
                RtcStats::LocalCandidate(livekit::webrtc::stats::LocalCandidateStats {
                    rtc: dictionaries::RtcStats {
                        id: "LC_host".into(),
                        timestamp: 100,
                    },
                    local_candidate: IceCandidateStats {
                        address: "192.168.1.10".into(),
                        port: 54321,
                        protocol: "udp".into(),
                        candidate_type: Some(IceCandidateType::Host),
                        ..Default::default()
                    },
                }),
                RtcStats::LocalCandidate(livekit::webrtc::stats::LocalCandidateStats {
                    rtc: dictionaries::RtcStats {
                        id: "LC_relay".into(),
                        timestamp: 100,
                    },
                    local_candidate: IceCandidateStats {
                        address: "31.57.13.130".into(),
                        port: 61234,
                        protocol: "udp".into(),
                        candidate_type: Some(IceCandidateType::Relay),
                        relay_protocol: Some(IceServerTransportProtocol::Tls),
                        ..Default::default()
                    },
                }),
                RtcStats::RemoteCandidate(livekit::webrtc::stats::RemoteCandidateStats {
                    rtc: dictionaries::RtcStats {
                        id: "RC_sfu".into(),
                        timestamp: 100,
                    },
                    remote_candidate: IceCandidateStats {
                        address: "31.57.13.130".into(),
                        port: 50002,
                        protocol: "udp".into(),
                        candidate_type: Some(IceCandidateType::Host),
                        ..Default::default()
                    },
                }),
                RtcStats::CandidatePair(CandidatePairStats {
                    rtc: dictionaries::RtcStats {
                        id: "CP_relay".into(),
                        timestamp: 100,
                    },
                    candidate_pair: dictionaries::CandidatePairStats {
                        local_candidate_id: "LC_relay".into(),
                        remote_candidate_id: "RC_sfu".into(),
                        state: Some(livekit::webrtc::stats::IceCandidatePairState::Succeeded),
                        nominated: true,
                        current_round_trip_time: 0.048,
                        bytes_sent: 1024,
                        bytes_received: 2048,
                        requests_sent: 3,
                        responses_received: 3,
                        ..Default::default()
                    },
                }),
            ],
            subscriber_stats: Vec::new(),
        };

        let diag = extract_ice_diagnostics_from_stats(&stats);
        assert_eq!(diag.pc_role, Some("publisher"));
        assert_eq!(diag.ice_state.as_deref(), Some("Connected"));
        assert_eq!(diag.dtls_state.as_deref(), Some("Connected"));
        assert_eq!(
            diag.local_candidates,
            vec![
                "host/udp@192.168.1.10:54321",
                "relay/udp(tls)@31.57.13.130:61234"
            ]
        );
        assert_eq!(diag.remote_candidates, vec!["host/udp@31.57.13.130:50002"]);
        let pair = diag.selected_pair.expect("selected pair");
        assert_eq!(pair.local, "relay/udp(tls)@31.57.13.130:61234");
        assert_eq!(pair.remote, "host/udp@31.57.13.130:50002");
        assert_eq!(pair.rtt_ms, Some(48));
        assert!(pair.nominated);
    }

    #[tokio::test]
    async fn cancel_join_audio_warmup_clears_pending_handle_cleanly() {
        let engine = LiveKitVoiceEngine::new();
        let started = Instant::now();
        engine.begin_join_audio_warmup("room-warmup-cancel", started);
        assert!(engine.pending_audio_warmup.lock().is_some());
        assert!(engine.join_clock.lock().is_some());

        engine.cancel_join_audio_warmup();
        assert!(engine.pending_audio_warmup.lock().is_none());
        assert!(engine.join_clock.lock().is_none());
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    #[tokio::test]
    async fn prewarm_passive_caches_audio_devices_and_runtime_without_opening_streams() {
        let engine = LiveKitVoiceEngine::new();
        assert!(engine.cached_audio_devices().is_none());

        let t0 = Instant::now();
        engine.prewarm_passive_now().await;
        let prewarm_ms = t0.elapsed().as_millis();
        eprintln!("PREWARM_PASSIVE_MS={prewarm_ms}");

        assert!(engine.warm_runtime.read().is_some());
        let cached = engine.cached_audio_devices();
        assert!(
            cached.is_some(),
            "prewarm_passive_now should populate device cache"
        );
        assert!(engine.pending_audio_warmup.lock().is_none());
        assert!(engine.session.lock().await.is_none());
    }

    #[test]
    fn local_screen_preview_dimensions_cap_and_preserve_aspect() {
        assert_eq!(
            compute_local_screen_preview_dimensions(3840, 2160),
            Some((960, 540))
        );
        assert_eq!(
            compute_local_screen_preview_dimensions(2560, 1440),
            Some((960, 540))
        );
        assert_eq!(
            compute_local_screen_preview_dimensions(1280, 720),
            Some((960, 540))
        );
        assert_eq!(
            compute_local_screen_preview_dimensions(640, 360),
            Some((640, 360))
        );
        let (pw, ph) = compute_local_screen_preview_dimensions(1080, 1920).unwrap();
        assert_eq!(pw % 2, 0);
        assert_eq!(ph % 2, 0);
        assert!(pw <= 540 && ph <= 960);
    }

    #[test]
    fn local_screen_preview_throttle_respects_enabled_and_interval() {
        assert!(!should_emit_local_screen_preview(
            false,
            Duration::from_millis(120)
        ));
        assert!(!should_emit_local_screen_preview(
            true,
            SCREEN_PREVIEW_MIN_INTERVAL - Duration::from_millis(1)
        ));
        assert!(should_emit_local_screen_preview(
            true,
            SCREEN_PREVIEW_MIN_INTERVAL
        ));
        assert!(should_emit_local_screen_preview(
            true,
            Duration::from_millis(200)
        ));
    }

    #[ignore = "Live VPS blocked-UDP Relay-over-TLS/443 test requiring ASTRA_LIVE_LK_URL and ASTRA_LIVE_LK_TOKEN"]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn live_turn_tls_443_relay_only_connects_without_udp() {
        astra_core::net::tls::ensure_rustls_provider();
        let ws_url = std::env::var("ASTRA_LIVE_LK_URL").expect("ASTRA_LIVE_LK_URL");
        let jwt = std::env::var("ASTRA_LIVE_LK_TOKEN").expect("ASTRA_LIVE_LK_TOKEN");
        let ice_json: Vec<serde_json::Value> = serde_json::from_str(
            &std::env::var("ASTRA_LIVE_ICE_SERVERS_JSON").expect("ASTRA_LIVE_ICE_SERVERS_JSON"),
        )
        .expect("valid iceServers JSON");
        let room_id =
            std::env::var("ASTRA_LIVE_LK_ROOM").unwrap_or_else(|_| "diag-relay-443".to_string());

        let engine = LiveKitVoiceEngine::new();
        let mut cfg = VoiceJoinConfig {
            room_id: room_id.clone(),
            ws_url: ws_url.clone(),
            urls: vec![ws_url.clone()],
            jwt_token: jwt,
            ice_servers_json: ice_json,
            force_relay_ice: true,
            opus_bitrate_bps: 64_000,
            start_muted: true,
        };
        cfg.prioritize_ws_urls_for_origin(&ws_url.replacen("wss://", "https://", 1));

        let join_gen = engine.join_gen.load(Ordering::Acquire);
        let (_tx, mut gen_rx) = watch::channel(join_gen);
        let connected = engine
            .connect_livekit_room(
                &cfg,
                join_gen,
                &mut gen_rx,
                RoomConnectTimeouts {
                    signal: Duration::from_secs(6),
                    attempt: Duration::from_secs(15),
                    total: Duration::from_secs(20),
                },
                None,
                Instant::now(),
            )
            .await
            .expect("Relay-only TLS/443 LiveKit connect should succeed");

        assert_eq!(connected.transport, IceTransportsType::Relay);
        tokio::time::sleep(Duration::from_millis(400)).await;
        let stats = connected
            .room
            .get_stats()
            .await
            .expect("get_stats after Relay connect");
        let diag = extract_ice_diagnostics_from_stats(&stats);
        eprintln!("LIVE_RELAY_DIAG={diag:?}");
        assert!(
            diag.local_candidates
                .iter()
                .any(|c| c.starts_with("relay/"))
                || diag
                    .selected_pair
                    .as_ref()
                    .is_some_and(|p| p.local.starts_with("relay/")),
            "Expected relay local candidate/pair in diagnostics: {diag:?}"
        );
        close_room_bounded(connected.room).await;
    }
}
