use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use futures_util::StreamExt;
use livekit::options::{AudioEncoding, TrackPublishOptions, VideoCodec};
use livekit::prelude::{
    ConnectionQuality, LocalAudioTrack, LocalTrack, RemoteTrack, Room, RoomEvent, RoomOptions,
    TrackSid, TrackSource,
};
use livekit::track::LocalVideoTrack;
use livekit::webrtc::audio_frame::AudioFrame;
use livekit::webrtc::audio_source::RtcAudioSource;
use livekit::webrtc::audio_source::native::NativeAudioSource;
use livekit::webrtc::audio_stream::native::NativeAudioStream;
use livekit::webrtc::peer_connection_factory::{IceServer, IceTransportsType};
use livekit::webrtc::prelude::{AudioSourceOptions, VideoFormatType};
use livekit::webrtc::video_source::native::NativeVideoSource;
use livekit::webrtc::video_source::{RtcVideoSource, VideoResolution};
use livekit::webrtc::video_stream::native::NativeVideoStream;
use nnnoiseless::FRAME_SIZE as RNNOISE_FRAME_SIZE;
use parking_lot::{Mutex, RwLock};
use tokio::sync::{broadcast, mpsc};

use crate::rtc::audio::{
    AudioDevicesSnapshot, ParticipantAudioMixer, VOICE_SAMPLE_RATE, enumerate_audio_devices,
    spawn_cpal_input_stream, spawn_cpal_output_stream,
};
use crate::rtc::{
    ScreenShareTarget, VideoTrackKind, VoiceConnectionState, VoiceEngine, VoiceEngineEvent,
    VoiceJoinConfig, VoiceParticipantView, bgra_to_render_image,
};

struct ActiveSession {
    room: Room,
    room_id: String,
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
    stop_signal: Arc<AtomicBool>,
}

impl Drop for ActiveSession {
    fn drop(&mut self) {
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
    join_handle: Option<std::thread::JoinHandle<()>>,
}

impl Drop for SendStreamGuard {
    fn drop(&mut self) {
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

/// Production LiveKit Rust SDK (`livekit 0.13` + `webrtc-sys` + `cpal` + `nnnoiseless` RNNoise/VAD)
/// voice and video/screen engine.
pub struct LiveKitVoiceEngine {
    state: Arc<RwLock<VoiceConnectionState>>,
    participants: Arc<RwLock<HashMap<String, VoiceParticipantView>>>,
    mixer: ParticipantAudioMixer,
    muted: Arc<AtomicBool>,
    denoise_enabled: Arc<AtomicBool>,
    selected_input: RwLock<Option<String>>,
    selected_output: RwLock<Option<String>>,
    session: Arc<tokio::sync::Mutex<Option<ActiveSession>>>,
    events_tx: broadcast::Sender<VoiceEngineEvent>,
}

impl LiveKitVoiceEngine {
    pub fn new() -> Self {
        let (events_tx, _) = broadcast::channel(128);
        Self {
            state: Arc::new(RwLock::new(VoiceConnectionState::Disconnected)),
            participants: Arc::new(RwLock::new(HashMap::new())),
            mixer: ParticipantAudioMixer::new(),
            muted: Arc::new(AtomicBool::new(false)),
            denoise_enabled: Arc::new(AtomicBool::new(true)),
            selected_input: RwLock::new(None),
            selected_output: RwLock::new(None),
            session: Arc::new(tokio::sync::Mutex::new(None)),
            events_tx,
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

    fn start_output_device_thread(&self) -> Option<SendStreamGuard> {
        let out_name = self.selected_output.read().clone();
        let mixer = self.mixer.clone();
        let (stop_tx, stop_rx) = std::sync::mpsc::channel();
        let spawned = std::thread::Builder::new()
            .name("astra-cpal-out".into())
            .spawn(
                move || match spawn_cpal_output_stream(out_name.as_deref(), mixer) {
                    Ok(_stream) => {
                        let _ = stop_rx.recv();
                    }
                    Err(err) => {
                        tracing::warn!(%err, "cpal speaker stream unavailable");
                    }
                },
            );
        match spawned {
            Ok(handle) => Some(SendStreamGuard {
                stop_tx: Some(stop_tx),
                join_handle: Some(handle),
            }),
            Err(_) => None,
        }
    }

    fn start_input_device_thread(
        &self,
        pcm_tx: mpsc::Sender<([i16; RNNOISE_FRAME_SIZE], bool)>,
    ) -> Option<SendStreamGuard> {
        let in_name = self.selected_input.read().clone();
        let muted = self.muted.clone();
        let denoise = self.denoise_enabled.clone();
        let (stop_tx, stop_rx) = std::sync::mpsc::channel();

        let spawned = std::thread::Builder::new()
            .name("astra-cpal-in".into())
            .spawn(move || {
                match spawn_cpal_input_stream(
                    in_name.as_deref(),
                    muted,
                    denoise,
                    move |frame, speaking| {
                        let _ = pcm_tx.try_send((frame, speaking));
                    },
                ) {
                    Ok(_stream) => {
                        let _ = stop_rx.recv();
                    }
                    Err(err) => {
                        tracing::warn!(%err, "cpal microphone stream unavailable");
                    }
                }
            });
        match spawned {
            Ok(handle) => Some(SendStreamGuard {
                stop_tx: Some(stop_tx),
                join_handle: Some(handle),
            }),
            Err(_) => None,
        }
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
        *self.selected_input.write() = device_id;
        Ok(())
    }

    async fn select_output_device(&self, device_id: Option<String>) -> Result<(), String> {
        *self.selected_output.write() = device_id;
        let mut guard = self.session.lock().await;
        if let Some(ref mut sess) = *guard {
            sess.output_stream_handle = None;
            sess.output_stream_handle = self.start_output_device_thread();
        }
        Ok(())
    }

    fn set_participant_volume(&self, identity: &str, gain: f32) {
        self.mixer.set_participant_volume(identity, gain);
        if let Some(p) = self.participants.write().get_mut(identity) {
            p.volume = gain.clamp(0.0, 2.0);
        }
        self.emit_event(VoiceEngineEvent::ParticipantsChanged(
            self.snapshot_participants(),
        ));
    }

    fn participant_volume(&self, identity: &str) -> f32 {
        self.mixer.participant_volume(identity)
    }

    fn is_noise_suppression_enabled(&self) -> bool {
        self.denoise_enabled.load(Ordering::Relaxed)
    }

    fn set_noise_suppression_enabled(&self, enabled: bool) {
        self.denoise_enabled.store(enabled, Ordering::SeqCst);
        self.emit_event(VoiceEngineEvent::StateChanged(self.state()));
    }

    async fn join_room(&self, config: VoiceJoinConfig) -> Result<(), String> {
        self.leave_room().await?;
        let connecting = VoiceConnectionState::Connecting {
            room_id: config.room_id.clone(),
        };
        *self.state.write() = connecting.clone();
        self.emit_event(VoiceEngineEvent::StateChanged(connecting));

        let ice_servers = parse_ice_servers(&config.ice_servers_json);
        let urls = if config.urls.is_empty() {
            vec![config.ws_url.clone()]
        } else {
            config.urls.clone()
        };

        // Try ICE `All` first, then immediately fall back to `Relay` (Coturn :3478/:5349) across mirror URLs.
        let transport_modes = if config.force_relay_ice {
            vec![IceTransportsType::Relay]
        } else {
            vec![IceTransportsType::All, IceTransportsType::Relay]
        };

        let mut connected_pair = None;
        let mut last_err = "no LiveKit URLs available".to_string();
        let connect_start = Instant::now();

        'outer: for transport in transport_modes {
            for ws_url in &urls {
                let mut opts = RoomOptions::default();
                opts.auto_subscribe = true;
                opts.connect_timeout = Duration::from_secs(10);
                opts.rtc_config.ice_servers = ice_servers.clone();
                opts.rtc_config.ice_transport_type = transport;
                match Room::connect(ws_url, &config.jwt_token, opts).await {
                    Ok(pair) => {
                        connected_pair = Some(pair);
                        break 'outer;
                    }
                    Err(err) => {
                        tracing::warn!(ws_url, ?transport, %err, "LiveKit connect attempt failed");
                        last_err = err.to_string();
                    }
                }
            }
        }

        let Some((room, mut room_events)) = connected_pair else {
            let failed = VoiceConnectionState::Failed(last_err.clone());
            *self.state.write() = failed.clone();
            self.emit_event(VoiceEngineEvent::StateChanged(failed));
            return Err(last_err);
        };

        let initial_ping_ms = (connect_start.elapsed().as_millis() as u32).clamp(4, 999);
        let stop_signal = Arc::new(AtomicBool::new(false));

        // Seed existing remote participants
        {
            let mut map = self.participants.write();
            map.clear();
            for (_sid, p) in room.remote_participants() {
                let id = p.identity().to_string();
                let name = if p.name().is_empty() {
                    id.clone()
                } else {
                    p.name()
                };
                map.insert(
                    id.clone(),
                    VoiceParticipantView {
                        identity: id.clone(),
                        display_name: name,
                        is_speaking: p.is_speaking(),
                        is_muted: false,
                        has_video: false,
                        has_screen: false,
                        volume: self.mixer.participant_volume(&id),
                    },
                );
            }
        }

        // Publish local microphone track backed by NativeAudioSource + cpal + nnnoiseless RNNoise/VAD
        let audio_source = NativeAudioSource::new(
            AudioSourceOptions {
                echo_cancellation: true,
                noise_suppression: true,
                auto_gain_control: true,
            },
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
                max_bitrate: u64::from(config.opus_bitrate_bps),
            }),
            dtx: true,
            red: true,
            ..Default::default()
        };
        if let Err(err) = room
            .local_participant()
            .publish_track(LocalTrack::Audio(local_mic), pub_opts)
            .await
        {
            tracing::warn!(%err, "Failed to publish local microphone track");
        }

        let (pcm_tx, mut pcm_rx) = mpsc::channel::<([i16; RNNOISE_FRAME_SIZE], bool)>(32);
        let input_guard = self.start_input_device_thread(pcm_tx);
        let output_guard = self.start_output_device_thread();

        // Pump captured 10 ms 48 kHz RNNoise frames into LiveKit NativeAudioSource + emit VAD speaking events
        let stop_mic = stop_signal.clone();
        let ev_tx_mic = self.events_tx.clone();
        tokio::spawn(async move {
            let mut prev_speaking = false;
            while !stop_mic.load(Ordering::Relaxed) {
                let Some((pcm, speaking)) = pcm_rx.recv().await else {
                    break;
                };
                if speaking != prev_speaking {
                    prev_speaking = speaking;
                    let _ = ev_tx_mic.send(VoiceEngineEvent::LocalSpeakingChanged(speaking));
                }
                let frame = AudioFrame {
                    data: Cow::Borrowed(&pcm),
                    sample_rate: VOICE_SAMPLE_RATE,
                    num_channels: 1,
                    samples_per_channel: RNNOISE_FRAME_SIZE as u32,
                };
                let _ = audio_source.capture_frame(&frame).await;
            }
        });

        // RoomEvent consumer loop (ActiveSpeakers, TrackSubscribed Audio/Video, Quality/Ping, Participants)
        let stop_ev = stop_signal.clone();
        let parts_ref = self.participants.clone();
        let mixer_ref = self.mixer.clone();
        let state_ref = self.state.clone();
        let session_ref = self.session.clone();
        let ev_tx = self.events_tx.clone();
        let active_video_stoppers: Arc<Mutex<HashMap<(String, VideoTrackKind), Arc<AtomicBool>>>> =
            Arc::new(Mutex::new(HashMap::new()));

        tokio::spawn(async move {
            let mut unexpected_disconnect = false;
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
                        parts_ref.write().insert(
                            id.clone(),
                            VoiceParticipantView {
                                identity: id.clone(),
                                display_name: name,
                                is_speaking: false,
                                is_muted: false,
                                has_video: false,
                                has_screen: false,
                                volume: mixer_ref.participant_volume(&id),
                            },
                        );
                        let list: Vec<_> = parts_ref.read().values().cloned().collect();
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
                                        mx.push_mono_i16(&identity, &frame.data);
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

                                        let src_w = frame.buffer.width();
                                        let src_h = frame.buffer.height();
                                        if src_w == 0 || src_h == 0 {
                                            continue;
                                        }
                                        let (dst_w, dst_h) =
                                            clamp_video_dimensions(src_w, src_h, 1280);
                                        let stride = dst_w * 4;
                                        let mut bgra = vec![0u8; (stride * dst_h) as usize];
                                        frame.buffer.to_argb(
                                            VideoFormatType::BGRA,
                                            &mut bgra,
                                            stride,
                                            dst_w as i32,
                                            dst_h as i32,
                                        );
                                        if let Some(render_img) =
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
                    } => {
                        // Only close video tiles when a VIDEO track unsubscribes (never on audio unsubscribe!).
                        if matches!(track, RemoteTrack::Video(_)) {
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
                    }
                    RoomEvent::Disconnected { .. } => {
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
                    if let Some(flag) = sess.screen_capture_stop.take() {
                        flag.store(true, Ordering::SeqCst);
                    }
                    sess.screen_wgc_guard = None;
                    sess.screen_audio_guard = None;
                    sess.input_stream_handle = None;
                    sess.output_stream_handle = None;
                    let _ = sess.room.close().await;
                    parts_ref.write().clear();
                    mixer_ref.clear();
                    *state_ref.write() = VoiceConnectionState::Disconnected;
                    let _ = ev_tx.send(VoiceEngineEvent::StateChanged(
                        VoiceConnectionState::Disconnected,
                    ));
                    let _ = ev_tx.send(VoiceEngineEvent::ParticipantsChanged(Vec::new()));
                }
            }
        });

        let connected_state = VoiceConnectionState::Connected {
            room_id: config.room_id.clone(),
            muted: self.muted.load(Ordering::Relaxed),
            deafened: self.mixer.is_deafened(),
            camera_on: false,
            screen_share_on: false,
            noise_suppression: self.denoise_enabled.load(Ordering::Relaxed),
            ping_ms: initial_ping_ms,
        };
        *self.state.write() = connected_state.clone();
        *self.session.lock().await = Some(ActiveSession {
            room,
            room_id: config.room_id,
            screen_track_sid: None,
            screen_audio_track_sid: None,
            screen_capture_stop: None,
            screen_wgc_guard: None,
            screen_audio_guard: None,
            input_stream_handle: input_guard,
            output_stream_handle: output_guard,
            stop_signal,
        });

        self.emit_event(VoiceEngineEvent::StateChanged(connected_state));
        self.emit_event(VoiceEngineEvent::ParticipantsChanged(
            self.snapshot_participants(),
        ));
        Ok(())
    }

    async fn leave_room(&self) -> Result<(), String> {
        if let Some(mut sess) = self.session.lock().await.take() {
            if let Some(flag) = sess.screen_capture_stop.take() {
                flag.store(true, Ordering::SeqCst);
            }
            sess.screen_wgc_guard = None;
            sess.screen_audio_guard = None;
            sess.stop_signal.store(true, Ordering::SeqCst);
            let _ = sess.room.close().await;
            tracing::info!(room_id = %sess.room_id, "Left LiveKit voice room");
        }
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
        if let VoiceConnectionState::Connected {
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
        }
        if let VoiceConnectionState::Connected {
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
        if let VoiceConnectionState::Connected {
            camera_on: ref mut c,
            ..
        } = *self.state.write()
        {
            *c = enabled;
        }
        self.emit_event(VoiceEngineEvent::StateChanged(self.state()));
        Ok(())
    }

    async fn set_screen_share_enabled(
        &self,
        enabled: bool,
        target: Option<ScreenShareTarget>,
    ) -> Result<(), String> {
        let mut guard = self.session.lock().await;
        if let Some(ref mut sess) = *guard {
            if enabled {
                // Stop any existing screen capture first before starting a new target
                if let Some(flag) = sess.screen_capture_stop.take() {
                    flag.store(true, Ordering::SeqCst);
                }
                sess.screen_wgc_guard = None;
                sess.screen_audio_guard = None;
                if let Some(sid) = sess.screen_track_sid.take() {
                    let _ = sess.room.local_participant().unpublish_track(&sid).await;
                }
                if let Some(sid) = sess.screen_audio_track_sid.take() {
                    let _ = sess.room.local_participant().unpublish_track(&sid).await;
                }

                let video_source = NativeVideoSource::new(
                    VideoResolution {
                        width: 1920,
                        height: 1080,
                    },
                    true,
                );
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
                match sess
                    .room
                    .local_participant()
                    .publish_track(LocalTrack::Video(track), opts)
                    .await
                {
                    Ok(pub_track) => {
                        sess.screen_track_sid = Some(pub_track.sid());
                    }
                    Err(err) => {
                        return Err(format!("ScreenShare publish failed: {err}"));
                    }
                }

                let cap_stop = Arc::new(AtomicBool::new(false));
                sess.screen_capture_stop = Some(cap_stop.clone());

                // On Windows: start native WGC (window or monitor) -> SIMD BGRA->I420 -> LiveKit,
                // and optionally pair WASAPI Process Loopback (48 kHz stereo game audio, zero voice echo!)
                #[cfg(target_os = "windows")]
                if let Some(ref tgt) = target {
                    if tgt.handle_raw != 0 {
                        match spawn_windows_wgc_pump(
                            tgt.is_monitor,
                            tgt.handle_raw,
                            video_source,
                            cap_stop.clone(),
                        ) {
                            Ok(wgc_guard) => {
                                sess.screen_wgc_guard = Some(wgc_guard);
                            }
                            Err(err) => {
                                tracing::warn!(%err, "Windows WGC capture start failed");
                            }
                        }
                    }

                    if tgt.capture_process_audio && tgt.process_id > 0 {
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
                        let screen_audio_track = LocalAudioTrack::create_audio_track(
                            "screen-audio",
                            RtcAudioSource::Native(screen_audio_src.clone()),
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
                        match sess
                            .room
                            .local_participant()
                            .publish_track(LocalTrack::Audio(screen_audio_track), audio_opts)
                            .await
                        {
                            Ok(pub_audio) => {
                                sess.screen_audio_track_sid = Some(pub_audio.sid());
                                match spawn_windows_wasapi_loopback_pump(
                                    tgt.process_id,
                                    screen_audio_src,
                                    cap_stop,
                                ) {
                                    Ok(aud_guard) => {
                                        sess.screen_audio_guard = Some(aud_guard);
                                    }
                                    Err(err) => {
                                        tracing::warn!(
                                            pid = tgt.process_id,
                                            %err,
                                            "WASAPI Process Loopback start failed"
                                        );
                                    }
                                }
                            }
                            Err(err) => {
                                tracing::warn!(%err, "ScreenshareAudio publish failed");
                            }
                        }
                    }
                }
                #[cfg(not(target_os = "windows"))]
                let _ = (&target, &video_source, &cap_stop);
            } else {
                if let Some(flag) = sess.screen_capture_stop.take() {
                    flag.store(true, Ordering::SeqCst);
                }
                sess.screen_wgc_guard = None;
                sess.screen_audio_guard = None;
                if let Some(sid) = sess.screen_track_sid.take() {
                    let _ = sess.room.local_participant().unpublish_track(&sid).await;
                }
                if let Some(sid) = sess.screen_audio_track_sid.take() {
                    let _ = sess.room.local_participant().unpublish_track(&sid).await;
                }
            }
        }

        if let VoiceConnectionState::Connected {
            screen_share_on: ref mut s,
            ..
        } = *self.state.write()
        {
            *s = enabled;
        }
        self.emit_event(VoiceEngineEvent::StateChanged(self.state()));
        Ok(())
    }
}

#[cfg(target_os = "windows")]
fn spawn_windows_wgc_pump(
    is_monitor: bool,
    handle_raw: isize,
    video_source: NativeVideoSource,
    stop_flag: Arc<AtomicBool>,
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
                            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
                        }
                    }
                    capture.stop();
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
    audio_source: NativeAudioSource,
    stop_flag: Arc<AtomicBool>,
) -> Result<SendStreamGuard, String> {
    let (mut loopback, audio_rx) =
        astra_win32::wasapi_loopback::WasapiProcessLoopbackCapture::start(process_id)?;
    let (stop_tx, stop_rx) = std::sync::mpsc::channel::<()>();
    let rt_handle = tokio::runtime::Handle::current();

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
        join_handle: Some(join_handle),
    })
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

fn clamp_video_dimensions(w: u32, h: u32, max_w: u32) -> (u32, u32) {
    if w <= max_w {
        return (w, h);
    }
    let scale = (max_w as f64) / (w as f64);
    let nw = max_w & !1;
    let nh = (((h as f64) * scale).round() as u32).max(2) & !1;
    (nw, nh)
}
