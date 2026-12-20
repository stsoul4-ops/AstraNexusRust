use std::collections::VecDeque;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc;
use std::thread::JoinHandle;
use std::time::Duration;

use cpal::SampleFormat;
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use parking_lot::Mutex;

use astra_core::models::{E2eeAttachmentMetaItem, NexusAttachment};

pub const VOICE_NOTE_EXPORT_RATE: u32 = 24_000;
pub const VOICE_NOTE_MAX_SECS: u32 = 300;
pub const VOICE_WAVEFORM_BAR_COUNT: usize = 28;
pub const VOICE_WAVEFORM_MIN_HEIGHT: f32 = 0.18;
pub const VOICE_WAVEFORM_PLACEHOLDER_HEIGHT: f32 = 0.24;
pub const VIDEO_NOTE_MAX_SECS: u32 = 60;
pub const VIDEO_NOTE_PREVIEW_DIM: u32 = 248;
const CURSOR_FP_SCALE: f64 = 1024.0;

#[derive(Debug, Clone)]
pub struct MediaAudioPcm {
    pub sample_rate: u32,
    pub channels: u16,
    pub samples_f32: Vec<f32>,
    pub duration_sec: f32,
}

#[derive(Debug, Clone)]
pub struct MediaVideoFrame {
    pub timestamp_ms: u32,
    pub width: u32,
    pub height: u32,
    pub bgra: Vec<u8>,
}

#[derive(Debug, Clone)]
pub struct MediaVideoNote {
    pub duration_sec: f32,
    pub frames: Vec<MediaVideoFrame>,
    pub audio: Option<MediaAudioPcm>,
}

fn effective_att_name<'a>(
    att: &'a NexusAttachment,
    meta: Option<&'a E2eeAttachmentMetaItem>,
) -> &'a str {
    meta.map(|m| m.name.as_str())
        .or(att.file_name.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(att.url.as_str())
}

fn effective_att_mime<'a>(
    att: &'a NexusAttachment,
    meta: Option<&'a E2eeAttachmentMetaItem>,
) -> &'a str {
    meta.map(|m| m.mime.as_str())
        .or(att.file_type.as_deref())
        .unwrap_or("")
}

pub fn is_sticker_attachment(att: &NexusAttachment, meta: Option<&E2eeAttachmentMetaItem>) -> bool {
    let lower = effective_att_name(att, meta)
        .split(['?', '#'])
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    let url_lower = att
        .url
        .split(['?', '#'])
        .next()
        .unwrap_or(&att.url)
        .to_ascii_lowercase();
    lower.contains("sticker_") || url_lower.contains("/uploads/stickers/")
}

/// Returns `true` for circular video notes (`videonote_*.mp4/.mov/.webm`, matching Electron `MessageBubble.tsx`).
pub fn is_video_note_attachment(
    att: &NexusAttachment,
    meta: Option<&E2eeAttachmentMetaItem>,
) -> bool {
    if is_sticker_attachment(att, meta) {
        return false;
    }
    let name_lower = effective_att_name(att, meta).to_ascii_lowercase();
    let url_lower = att.url.to_ascii_lowercase();
    name_lower.contains("videonote_") || url_lower.contains("videonote_")
}

/// Returns `true` for voice messages (`voice_*`, `audio/*`, or `.m4a/.mp3/.ogg/.wav/.aac/.opus`).
pub fn is_voice_note_attachment(
    att: &NexusAttachment,
    meta: Option<&E2eeAttachmentMetaItem>,
) -> bool {
    if is_sticker_attachment(att, meta) || is_video_note_attachment(att, meta) {
        return false;
    }
    let name = effective_att_name(att, meta);
    let clean_lower = name
        .split(['?', '#'])
        .next()
        .unwrap_or(name)
        .to_ascii_lowercase();
    let url_lower = att
        .url
        .split(['?', '#'])
        .next()
        .unwrap_or(&att.url)
        .to_ascii_lowercase();
    let mime_lower = effective_att_mime(att, meta)
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();

    if clean_lower.contains("voice_") || url_lower.contains("voice_") {
        return true;
    }
    if mime_lower.starts_with("audio/") {
        return true;
    }
    let ext = Path::new(&clean_lower)
        .extension()
        .and_then(|s| s.to_str())
        .or_else(|| Path::new(&url_lower).extension().and_then(|s| s.to_str()))
        .unwrap_or("");
    matches!(ext, "m4a" | "mp3" | "ogg" | "wav" | "aac" | "opus")
}

/// Extracts `<digits>` from `voice_<N>s_*` or `videonote_<N>s_*` filenames/URLs.
pub fn parse_duration_hint_secs(
    att: &NexusAttachment,
    meta: Option<&E2eeAttachmentMetaItem>,
) -> Option<u32> {
    let candidates = [
        meta.map(|m| m.name.as_str()).unwrap_or(""),
        att.file_name.as_deref().unwrap_or(""),
        att.url.as_str(),
    ];
    for raw in candidates {
        let lower = raw.to_ascii_lowercase();
        for prefix in ["videonote_", "voice_"] {
            if let Some(pos) = lower.find(prefix) {
                let tail = &lower[pos + prefix.len()..];
                let digit_end = tail.bytes().take_while(|b| b.is_ascii_digit()).count();
                if digit_end > 0
                    && tail[digit_end..].starts_with('s')
                    && let Ok(secs) = tail[..digit_end].parse::<u32>()
                    && secs > 0
                {
                    return Some(secs);
                }
            }
        }
    }
    None
}

/// Computes normalized RMS amplitude bars (`VOICE_WAVEFORM_MIN_HEIGHT..=1.0`) from decoded PCM samples.
pub fn compute_rms_waveform_bars(pcm: &MediaAudioPcm, count: usize) -> Vec<f32> {
    if count == 0 {
        return Vec::new();
    }
    let channels = usize::from(pcm.channels.max(1));
    let total_frames = pcm.samples_f32.len() / channels;
    if total_frames == 0 {
        return vec![VOICE_WAVEFORM_MIN_HEIGHT; count];
    }

    let mut raw_rms = Vec::with_capacity(count);
    for bar_idx in 0..count {
        let start_frame = ((bar_idx * total_frames) / count).min(total_frames - 1);
        let end_frame = (((bar_idx + 1) * total_frames) / count)
            .max(start_frame + 1)
            .min(total_frames);
        let start_idx = start_frame * channels;
        let end_idx = (end_frame * channels).min(pcm.samples_f32.len());
        let mut sum_sq = 0.0f64;
        let mut sample_count = 0usize;
        for &s in &pcm.samples_f32[start_idx..end_idx] {
            if s.is_finite() {
                let v = f64::from(s.clamp(-1.5, 1.5));
                sum_sq += v * v;
                sample_count += 1;
            }
        }
        let rms = if sample_count > 0 {
            (sum_sq / (sample_count as f64)).sqrt() as f32
        } else {
            0.0
        };
        raw_rms.push(rms);
    }

    let max_rms = raw_rms.iter().copied().fold(0.0f32, f32::max);
    const SILENCE_FLOOR: f32 = 0.003;
    let reference = max_rms.max(0.04);
    raw_rms
        .into_iter()
        .map(|rms| {
            if !rms.is_finite() || rms <= SILENCE_FLOOR {
                VOICE_WAVEFORM_MIN_HEIGHT
            } else {
                let norm = (rms / reference).clamp(0.0, 1.0);
                (VOICE_WAVEFORM_MIN_HEIGHT + norm.powf(0.75) * (1.0 - VOICE_WAVEFORM_MIN_HEIGHT))
                    .clamp(VOICE_WAVEFORM_MIN_HEIGHT, 1.0)
            }
        })
        .collect()
}

pub fn format_mm_ss(seconds: f32) -> String {
    if !seconds.is_finite() || seconds < 0.0 {
        return "0:00".to_string();
    }
    let total = seconds.floor() as u32;
    let mins = total / 60;
    let secs = total % 60;
    format!("{mins}:{secs:02}")
}

/// Encodes mono `f32` PCM samples captured at `src_rate` into 24 kHz mono 16-bit PCM WAV bytes
/// matching Electron `ChatView.tsx` (`voice_{dur}s_{ts}.wav`), enforcing the silence guard.
pub fn encode_mono_f32_to_wav_24k(
    mono_f32: &[f32],
    src_rate: u32,
) -> Result<(Vec<u8>, u32), String> {
    if mono_f32.is_empty() || src_rate == 0 {
        return Err("Запись пустая (нет аудиосэмплов)".into());
    }
    let mut peak = 0.0f32;
    for &s in mono_f32 {
        peak = peak.max(s.abs());
    }
    if peak < 0.0005 {
        return Err(
            "Не удалось записать звук: микрофон передал тишину. Проверьте выбранный микрофон в настройках."
                .into(),
        );
    }

    let resampled: Vec<f32> = if src_rate == VOICE_NOTE_EXPORT_RATE {
        mono_f32.to_vec()
    } else {
        let ratio = f64::from(VOICE_NOTE_EXPORT_RATE) / f64::from(src_rate);
        let dst_len = ((mono_f32.len() as f64) * ratio).round().max(1.0) as usize;
        let mut out = Vec::with_capacity(dst_len);
        let last_idx = mono_f32.len() - 1;
        for i in 0..dst_len {
            let pos = (i as f64) / ratio;
            let idx = (pos.floor() as usize).min(last_idx);
            let next = (idx + 1).min(last_idx);
            let frac = (pos - idx as f64) as f32;
            out.push(mono_f32[idx] * (1.0 - frac) + mono_f32[next] * frac);
        }
        out
    };

    let dur_secs = ((resampled.len() as f32) / (VOICE_NOTE_EXPORT_RATE as f32))
        .round()
        .clamp(1.0, VOICE_NOTE_MAX_SECS as f32) as u32;

    let data_bytes = (resampled.len() * 2) as u32;
    let mut wav = Vec::with_capacity(44 + data_bytes as usize);
    wav.extend_from_slice(b"RIFF");
    wav.extend_from_slice(&36u32.saturating_add(data_bytes).to_le_bytes());
    wav.extend_from_slice(b"WAVE");
    wav.extend_from_slice(b"fmt ");
    wav.extend_from_slice(&16u32.to_le_bytes());
    wav.extend_from_slice(&1u16.to_le_bytes()); // PCM
    wav.extend_from_slice(&1u16.to_le_bytes()); // Mono
    wav.extend_from_slice(&VOICE_NOTE_EXPORT_RATE.to_le_bytes());
    wav.extend_from_slice(&(VOICE_NOTE_EXPORT_RATE * 2).to_le_bytes()); // byte rate
    wav.extend_from_slice(&2u16.to_le_bytes()); // block align
    wav.extend_from_slice(&16u16.to_le_bytes()); // bits per sample
    wav.extend_from_slice(b"data");
    wav.extend_from_slice(&data_bytes.to_le_bytes());
    for sample in resampled {
        let clamped = sample.clamp(-1.0, 1.0);
        let q = (clamped * 32_767.0).round().clamp(-32_768.0, 32_767.0) as i16;
        wav.extend_from_slice(&q.to_le_bytes());
    }
    Ok((wav, dur_secs))
}

/// Pure-Rust WAV RIFF decoder supporting 8/16/24/32-bit PCM and 32-bit IEEE float.
pub fn decode_wav_to_pcm_f32(bytes: &[u8]) -> Result<MediaAudioPcm, String> {
    if bytes.len() < 44 || &bytes[..4] != b"RIFF" || &bytes[8..12] != b"WAVE" {
        return Err("невалидный заголовок RIFF/WAVE".into());
    }
    let mut pos = 12usize;
    let mut audio_format: Option<u16> = None;
    let mut channels: u16 = 1;
    let mut sample_rate: u32 = 24_000;
    let mut bits_per_sample: u16 = 16;
    let mut data_slice: Option<&[u8]> = None;

    while pos + 8 <= bytes.len() {
        let chunk_id = &bytes[pos..pos + 4];
        let chunk_size = u32::from_le_bytes([
            bytes[pos + 4],
            bytes[pos + 5],
            bytes[pos + 6],
            bytes[pos + 7],
        ]) as usize;
        let payload_start = pos + 8;
        let payload_end = payload_start.saturating_add(chunk_size).min(bytes.len());
        let chunk = &bytes[payload_start..payload_end];

        if chunk_id == b"fmt " && chunk.len() >= 16 {
            audio_format = Some(u16::from_le_bytes([chunk[0], chunk[1]]));
            channels = u16::from_le_bytes([chunk[2], chunk[3]]).max(1);
            sample_rate = u32::from_le_bytes([chunk[4], chunk[5], chunk[6], chunk[7]]).max(8_000);
            bits_per_sample = u16::from_le_bytes([chunk[14], chunk[15]]);
        } else if chunk_id == b"data" {
            data_slice = Some(chunk);
            break;
        }
        let padded = chunk_size.saturating_add(chunk_size & 1);
        pos = payload_start.saturating_add(padded);
    }

    let fmt = audio_format.ok_or_else(|| "WAV не содержит блок fmt".to_string())?;
    let data = data_slice.ok_or_else(|| "WAV не содержит блок data".to_string())?;
    let mut samples_f32 = Vec::new();

    match (fmt, bits_per_sample) {
        (1, 8) => {
            samples_f32.reserve(data.len());
            for &b in data {
                samples_f32.push((f32::from(b) - 128.0) / 128.0);
            }
        }
        (1, 16) => {
            samples_f32.reserve(data.len() / 2);
            for &pair in data.as_chunks::<2>().0 {
                let v = i16::from_le_bytes(pair);
                samples_f32.push(f32::from(v) / 32_768.0);
            }
        }
        (1, 24) => {
            samples_f32.reserve(data.len() / 3);
            for &triple in data.as_chunks::<3>().0 {
                let sign = if (triple[2] & 0x80) != 0 { 0xFF } else { 0x00 };
                let v = i32::from_le_bytes([triple[0], triple[1], triple[2], sign]);
                samples_f32.push((v as f32) / 8_388_608.0);
            }
        }
        (1, 32) => {
            samples_f32.reserve(data.len() / 4);
            for &quad in data.as_chunks::<4>().0 {
                let v = i32::from_le_bytes(quad);
                samples_f32.push((v as f32) / 2_147_483_648.0);
            }
        }
        (3, 32) => {
            samples_f32.reserve(data.len() / 4);
            for &quad in data.as_chunks::<4>().0 {
                let v = f32::from_le_bytes(quad);
                samples_f32.push(if v.is_finite() {
                    v.clamp(-1.5, 1.5)
                } else {
                    0.0
                });
            }
        }
        _ => {
            return Err(format!(
                "неподдерживаемый формат WAV: code={fmt}, bits={bits_per_sample}"
            ));
        }
    }

    if samples_f32.is_empty() {
        return Err("WAV содержит 0 аудиосэмплов".into());
    }
    let duration_sec = (samples_f32.len() as f32) / (sample_rate as f32 * f32::from(channels));
    Ok(MediaAudioPcm {
        sample_rate,
        channels,
        samples_f32,
        duration_sec,
    })
}

pub fn decode_audio_attachment_bytes(
    bytes: &[u8],
    file_hint: &str,
    mime_hint: Option<&str>,
) -> Result<MediaAudioPcm, String> {
    if bytes.len() >= 12
        && &bytes[..4] == b"RIFF"
        && &bytes[8..12] == b"WAVE"
        && let Ok(pcm) = decode_wav_to_pcm_f32(bytes)
    {
        return Ok(pcm);
    }

    #[cfg(target_os = "windows")]
    {
        let decoded =
            astra_win32::media_decode::decode_audio_bytes_mf(bytes, file_hint, mime_hint)?;
        Ok(MediaAudioPcm {
            sample_rate: decoded.sample_rate,
            channels: decoded.channels,
            samples_f32: decoded.samples_f32,
            duration_sec: decoded.duration_sec,
        })
    }

    #[cfg(not(target_os = "windows"))]
    {
        let _ = (file_hint, mime_hint);
        Err("Декодирование сжатых голосовых сообщений поддерживается только через MediaFoundation на Windows".into())
    }
}

pub fn decode_video_note_attachment_bytes(
    bytes: &[u8],
    file_hint: &str,
    mime_hint: Option<&str>,
) -> Result<MediaVideoNote, String> {
    #[cfg(target_os = "windows")]
    {
        let decoded = astra_win32::media_decode::decode_video_note_bytes_mf(
            bytes, file_hint, mime_hint, 176, 12,
        )?;
        Ok(MediaVideoNote {
            duration_sec: decoded.duration_sec,
            frames: decoded
                .frames
                .into_iter()
                .map(|f| MediaVideoFrame {
                    timestamp_ms: f.timestamp_ms,
                    width: f.width,
                    height: f.height,
                    bgra: f.bgra,
                })
                .collect(),
            audio: decoded.audio.map(|a| MediaAudioPcm {
                sample_rate: a.sample_rate,
                channels: a.channels,
                samples_f32: a.samples_f32,
                duration_sec: a.duration_sec,
            }),
        })
    }

    #[cfg(not(target_os = "windows"))]
    {
        let _ = (bytes, file_hint, mime_hint);
        Err("Воспроизведение видеокружков поддерживается только на Windows MediaFoundation".into())
    }
}

pub fn probe_video_duration_secs(
    bytes: &[u8],
    file_hint: &str,
    mime_hint: Option<&str>,
) -> Option<u32> {
    #[cfg(target_os = "windows")]
    {
        astra_win32::media_decode::probe_media_duration_secs_mf(bytes, file_hint, mime_hint)
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = (bytes, file_hint, mime_hint);
        None
    }
}

struct RecorderShared {
    src_rate: AtomicU32,
    paused: AtomicBool,
    stopped: AtomicBool,
    limit_reached: AtomicBool,
    samples_mono: Mutex<Vec<f32>>,
    live_bars: Mutex<VecDeque<f32>>,
}

/// Active microphone recorder backed by `cpal` on a dedicated owner thread (so UI stays `Send`).
pub struct VoiceNoteRecorder {
    shared: Arc<RecorderShared>,
    stop_tx: Option<mpsc::Sender<()>>,
    join_handle: Option<JoinHandle<()>>,
}

impl VoiceNoteRecorder {
    pub fn start(preferred_input_id: Option<&str>) -> Result<Self, String> {
        let shared = Arc::new(RecorderShared {
            src_rate: AtomicU32::new(48_000),
            paused: AtomicBool::new(false),
            stopped: AtomicBool::new(false),
            limit_reached: AtomicBool::new(false),
            samples_mono: Mutex::new(Vec::with_capacity(48_000 * 10)),
            live_bars: Mutex::new(VecDeque::from(vec![0.18f32; VOICE_WAVEFORM_BAR_COUNT])),
        });
        let (init_tx, init_rx) = mpsc::channel::<Result<(), String>>();
        let (stop_tx, stop_rx) = mpsc::channel::<()>();
        let preferred = preferred_input_id.map(ToOwned::to_owned);
        let shared_c = shared.clone();

        let join_handle = std::thread::Builder::new()
            .name("astra-voice-note-rec".into())
            .spawn(move || {
                let res = (|| -> Result<cpal::Stream, String> {
                    let host = cpal::default_host();
                    let device = preferred
                        .as_deref()
                        .and_then(|target| {
                            host.input_devices().ok()?.find(|d| {
                                d.description()
                                    .ok()
                                    .is_some_and(|desc| desc.name() == target)
                            })
                        })
                        .or_else(|| host.default_input_device())
                        .ok_or_else(|| "Микрофон не найден".to_string())?;

                    let default_cfg = device
                        .default_input_config()
                        .map_err(|e| format!("Ошибка конфигурации микрофона: {e}"))?;
                    let channels = usize::from(default_cfg.channels()).max(1);
                    let src_rate = default_cfg.sample_rate().max(8_000);
                    let sample_format = default_cfg.sample_format();
                    let stream_cfg: cpal::StreamConfig = default_cfg.into();
                    shared_c.src_rate.store(src_rate, Ordering::Release);

                    let max_samples =
                        (src_rate as usize).saturating_mul(VOICE_NOTE_MAX_SECS as usize);
                    let s1 = shared_c.clone();
                    let push_mono_chunk = move |mono_slice: &[f32]| {
                        if s1.stopped.load(Ordering::Acquire) || s1.paused.load(Ordering::Acquire) {
                            return;
                        }
                        if mono_slice.is_empty() {
                            return;
                        }
                        let mut sum_sq = 0.0f32;
                        for &v in mono_slice {
                            sum_sq += v * v;
                        }
                        let rms = (sum_sq / mono_slice.len() as f32).sqrt();
                        let bar = (0.16 + (rms * 5.0).min(0.84)).clamp(0.16, 1.0);
                        {
                            let mut bars = s1.live_bars.lock();
                            bars.push_back(bar);
                            while bars.len() > VOICE_WAVEFORM_BAR_COUNT {
                                bars.pop_front();
                            }
                        }
                        let mut buf = s1.samples_mono.lock();
                        let remaining = max_samples.saturating_sub(buf.len());
                        if remaining == 0 {
                            s1.limit_reached.store(true, Ordering::Release);
                            return;
                        }
                        let take = remaining.min(mono_slice.len());
                        buf.extend_from_slice(&mono_slice[..take]);
                        if buf.len() >= max_samples {
                            s1.limit_reached.store(true, Ordering::Release);
                        }
                    };

                    let stream = match sample_format {
                        SampleFormat::F32 => device.build_input_stream(
                            stream_cfg,
                            move |data: &[f32], _| {
                                let mono = downmix_f32_to_mono(data, channels);
                                push_mono_chunk(&mono);
                            },
                            |err| tracing::warn!(%err, "voice recorder cpal f32 stream error"),
                            None,
                        ),
                        SampleFormat::I16 => device.build_input_stream(
                            stream_cfg,
                            move |data: &[i16], _| {
                                let f32_buf: Vec<f32> =
                                    data.iter().map(|&s| f32::from(s) / 32_768.0).collect();
                                let mono = downmix_f32_to_mono(&f32_buf, channels);
                                push_mono_chunk(&mono);
                            },
                            |err| tracing::warn!(%err, "voice recorder cpal i16 stream error"),
                            None,
                        ),
                        SampleFormat::U16 => device.build_input_stream(
                            stream_cfg,
                            move |data: &[u16], _| {
                                let f32_buf: Vec<f32> = data
                                    .iter()
                                    .map(|&s| (f32::from(s) - 32_768.0) / 32_768.0)
                                    .collect();
                                let mono = downmix_f32_to_mono(&f32_buf, channels);
                                push_mono_chunk(&mono);
                            },
                            |err| tracing::warn!(%err, "voice recorder cpal u16 stream error"),
                            None,
                        ),
                        other => {
                            return Err(format!("Неподдерживаемый формат входа cpal: {other:?}"));
                        }
                    }
                    .map_err(|e| format!("Не удалось открыть запись микрофона: {e}"))?;

                    stream
                        .play()
                        .map_err(|e| format!("Не удалось запустить поток записи: {e}"))?;
                    Ok(stream)
                })();

                match res {
                    Ok(stream) => {
                        let _ = init_tx.send(Ok(()));
                        let _ = stop_rx.recv();
                        drop(stream);
                    }
                    Err(err) => {
                        let _ = init_tx.send(Err(err));
                    }
                }
            })
            .map_err(|e| format!("Не удалось создать поток записи: {e}"))?;

        match init_rx.recv_timeout(Duration::from_secs(4)) {
            Ok(Ok(())) => Ok(Self {
                shared,
                stop_tx: Some(stop_tx),
                join_handle: Some(join_handle),
            }),
            Ok(Err(err)) => {
                let _ = join_handle.join();
                Err(err)
            }
            Err(_) => {
                let _ = stop_tx.send(());
                Err("Таймаут инициализации микрофона".into())
            }
        }
    }

    pub fn toggle_pause(&self) -> bool {
        let next = !self.shared.paused.load(Ordering::Acquire);
        self.shared.paused.store(next, Ordering::Release);
        next
    }

    pub fn is_paused(&self) -> bool {
        self.shared.paused.load(Ordering::Acquire)
    }

    pub fn reached_limit(&self) -> bool {
        self.shared.limit_reached.load(Ordering::Acquire)
    }

    pub fn elapsed_secs(&self) -> f32 {
        let rate = self.shared.src_rate.load(Ordering::Acquire).max(1) as f32;
        let len = self.shared.samples_mono.lock().len() as f32;
        len / rate
    }

    pub fn live_bars(&self) -> Vec<f32> {
        self.shared.live_bars.lock().iter().copied().collect()
    }

    fn shutdown(&mut self) {
        self.shared.stopped.store(true, Ordering::Release);
        if let Some(tx) = self.stop_tx.take() {
            let _ = tx.send(());
        }
        if let Some(jh) = self.join_handle.take() {
            let _ = jh.join();
        }
    }

    pub fn cancel(mut self) {
        self.shutdown();
    }

    pub fn stop_and_encode(mut self) -> Result<(Vec<u8>, u32), String> {
        self.shutdown();
        let src_rate = self.shared.src_rate.load(Ordering::Acquire).max(8_000);
        let mono = std::mem::take(&mut *self.shared.samples_mono.lock());
        encode_mono_f32_to_wav_24k(&mono, src_rate)
    }
}

impl Drop for VoiceNoteRecorder {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn downmix_f32_to_mono(input: &[f32], channels: usize) -> Vec<f32> {
    if channels <= 1 {
        return input.to_vec();
    }
    let frames = input.len() / channels;
    let mut out = Vec::with_capacity(frames);
    let inv = 1.0 / (channels as f32);
    for f in 0..frames {
        let base = f * channels;
        let mut sum = 0.0f32;
        for c in 0..channels {
            sum += input[base + c];
        }
        out.push(sum * inv);
    }
    out
}

#[derive(Debug, Clone)]
pub struct PlaybackSnapshot {
    pub key: String,
    pub current_sec: f32,
    pub duration_sec: f32,
    pub is_playing: bool,
    pub rate: f32,
}

struct PlaybackShared {
    pcm: Arc<MediaAudioPcm>,
    src_frames: usize,
    cursor_fp: AtomicU64,
    paused: AtomicBool,
    finished: AtomicBool,
    stopped: AtomicBool,
    rate_x100: AtomicU32,
}

struct ActivePlayback {
    key: String,
    shared: Arc<PlaybackShared>,
    stop_tx: Option<mpsc::Sender<()>>,
    join_handle: Option<JoinHandle<()>>,
}

impl ActivePlayback {
    fn shutdown(&mut self) {
        self.shared.stopped.store(true, Ordering::Release);
        if let Some(tx) = self.stop_tx.take() {
            let _ = tx.send(());
        }
        if let Some(jh) = self.join_handle.take() {
            let _ = jh.join();
        }
    }
}

impl Drop for ActivePlayback {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// Plays one active voice note or video note audio track at a time via `cpal` on an owner thread.
#[derive(Default)]
pub struct MediaNotePlaybackEngine {
    active: Option<ActivePlayback>,
}

impl MediaNotePlaybackEngine {
    pub fn active_key(&self) -> Option<&str> {
        self.active.as_ref().map(|a| a.key.as_str())
    }

    pub fn stop(&mut self) {
        if let Some(mut act) = self.active.take() {
            act.shutdown();
        }
    }

    pub fn start(
        &mut self,
        key: String,
        pcm: Arc<MediaAudioPcm>,
        rate: f32,
        preferred_output_id: Option<&str>,
    ) -> Result<(), String> {
        self.stop();
        let src_channels = usize::from(pcm.channels.max(1));
        let src_frames = pcm.samples_f32.len() / src_channels;
        if src_frames == 0 {
            return Err("Аудио не содержит сэмплов".into());
        }

        let rate_clamped = match (rate * 100.0).round() as u32 {
            140..=165 => 150,
            190..=210 => 200,
            _ => 100,
        };
        let shared = Arc::new(PlaybackShared {
            pcm,
            src_frames,
            cursor_fp: AtomicU64::new(0),
            paused: AtomicBool::new(false),
            finished: AtomicBool::new(false),
            stopped: AtomicBool::new(false),
            rate_x100: AtomicU32::new(rate_clamped),
        });

        let (init_tx, init_rx) = mpsc::channel::<Result<(), String>>();
        let (stop_tx, stop_rx) = mpsc::channel::<()>();
        let preferred = preferred_output_id.map(ToOwned::to_owned);
        let sh_c = shared.clone();

        let join_handle = std::thread::Builder::new()
            .name("astra-media-note-play".into())
            .spawn(move || {
                let res = (|| -> Result<cpal::Stream, String> {
                    let host = cpal::default_host();
                    let device = preferred
                        .as_deref()
                        .and_then(|target| {
                            host.output_devices().ok()?.find(|d| {
                                d.description()
                                    .ok()
                                    .is_some_and(|desc| desc.name() == target)
                            })
                        })
                        .or_else(|| host.default_output_device())
                        .ok_or_else(|| "Устройство воспроизведения не найдено".to_string())?;

                    let default_cfg = device
                        .default_output_config()
                        .map_err(|e| format!("Ошибка конфигурации вывода: {e}"))?;
                    let dst_channels = usize::from(default_cfg.channels()).max(1);
                    let dst_rate = default_cfg.sample_rate().max(8_000);
                    let stream_cfg = cpal::StreamConfig {
                        channels: default_cfg.channels(),
                        sample_rate: dst_rate,
                        buffer_size: cpal::BufferSize::Default,
                    };

                    let stream = device
                        .build_output_stream(
                            stream_cfg,
                            move |out_buf: &mut [f32], _| {
                                if sh_c.stopped.load(Ordering::Acquire)
                                    || sh_c.paused.load(Ordering::Acquire)
                                    || sh_c.finished.load(Ordering::Acquire)
                                {
                                    out_buf.fill(0.0);
                                    return;
                                }
                                let src_rate = sh_c.pcm.sample_rate.max(8_000);
                                let src_ch = usize::from(sh_c.pcm.channels.max(1));
                                let total_frames = sh_c.src_frames;
                                let rate_mul =
                                    f64::from(sh_c.rate_x100.load(Ordering::Relaxed)) / 100.0;
                                let step_fp = ((f64::from(src_rate) / f64::from(dst_rate))
                                    * rate_mul
                                    * CURSOR_FP_SCALE)
                                    .round()
                                    .max(1.0) as u64;
                                let limit_fp = (total_frames as f64 * CURSOR_FP_SCALE) as u64;
                                let mut cur_fp = sh_c.cursor_fp.load(Ordering::Acquire);
                                let out_frames = out_buf.len() / dst_channels;

                                for f in 0..out_frames {
                                    if cur_fp >= limit_fp {
                                        for c in 0..dst_channels {
                                            out_buf[f * dst_channels + c] = 0.0;
                                        }
                                        sh_c.finished.store(true, Ordering::Release);
                                        sh_c.paused.store(true, Ordering::Release);
                                        continue;
                                    }
                                    let idx = (cur_fp >> 10) as usize;
                                    let frac = ((cur_fp & 1023) as f32) / 1024.0;
                                    let next_idx = (idx + 1).min(total_frames - 1);

                                    let sample_for_ch = |ch: usize| -> f32 {
                                        let a = sh_c.pcm.samples_f32[idx * src_ch + ch];
                                        let b = sh_c.pcm.samples_f32[next_idx * src_ch + ch];
                                        (a * (1.0 - frac) + b * frac).clamp(-1.0, 1.0)
                                    };

                                    if src_ch == 1 {
                                        let s = sample_for_ch(0);
                                        for c in 0..dst_channels {
                                            out_buf[f * dst_channels + c] = s;
                                        }
                                    } else {
                                        for c in 0..dst_channels {
                                            let mapped_ch = c.min(src_ch - 1);
                                            out_buf[f * dst_channels + c] =
                                                sample_for_ch(mapped_ch);
                                        }
                                    }
                                    cur_fp = cur_fp.saturating_add(step_fp);
                                }
                                sh_c.cursor_fp
                                    .store(cur_fp.min(limit_fp), Ordering::Release);
                            },
                            |err| tracing::warn!(%err, "media note playback stream error"),
                            None,
                        )
                        .map_err(|e| format!("Не удалось открыть аудиопоток: {e}"))?;

                    stream
                        .play()
                        .map_err(|e| format!("Не удалось запустить воспроизведение: {e}"))?;
                    Ok(stream)
                })();

                match res {
                    Ok(stream) => {
                        let _ = init_tx.send(Ok(()));
                        let _ = stop_rx.recv();
                        drop(stream);
                    }
                    Err(err) => {
                        let _ = init_tx.send(Err(err));
                    }
                }
            })
            .map_err(|e| format!("Не удалось создать поток воспроизведения: {e}"))?;

        match init_rx.recv_timeout(Duration::from_secs(4)) {
            Ok(Ok(())) => {
                self.active = Some(ActivePlayback {
                    key,
                    shared,
                    stop_tx: Some(stop_tx),
                    join_handle: Some(join_handle),
                });
                Ok(())
            }
            Ok(Err(err)) => {
                let _ = join_handle.join();
                Err(err)
            }
            Err(_) => {
                let _ = stop_tx.send(());
                Err("Таймаут инициализации аудиовывода".into())
            }
        }
    }

    pub fn toggle_pause(&mut self) -> Option<bool> {
        let act = self.active.as_ref()?;
        if act.shared.finished.swap(false, Ordering::AcqRel) {
            act.shared.cursor_fp.store(0, Ordering::Release);
            act.shared.paused.store(false, Ordering::Release);
            return Some(true);
        }
        let was_paused = act.shared.paused.fetch_xor(true, Ordering::AcqRel);
        Some(was_paused) // returns true if now playing
    }

    pub fn seek_fraction(&mut self, frac: f32) {
        let Some(ref act) = self.active else {
            return;
        };
        let clamped = frac.clamp(0.0, 0.999);
        let target_frame = (f64::from(clamped) * (act.shared.src_frames as f64)).floor();
        let fp = (target_frame * CURSOR_FP_SCALE) as u64;
        act.shared.cursor_fp.store(fp, Ordering::Release);
        act.shared.finished.store(false, Ordering::Release);
    }

    pub fn set_rate(&mut self, rate: f32) {
        let Some(ref act) = self.active else {
            return;
        };
        let rate_clamped = match (rate * 100.0).round() as u32 {
            140..=165 => 150,
            190..=210 => 200,
            _ => 100,
        };
        act.shared.rate_x100.store(rate_clamped, Ordering::Release);
    }

    pub fn snapshot(&self) -> Option<PlaybackSnapshot> {
        let act = self.active.as_ref()?;
        let cur_frames = (act.shared.cursor_fp.load(Ordering::Acquire) as f64) / CURSOR_FP_SCALE;
        let current_sec = (cur_frames as f32) / (act.shared.pcm.sample_rate.max(1) as f32);
        let finished = act.shared.finished.load(Ordering::Acquire);
        let is_playing = !act.shared.paused.load(Ordering::Acquire) && !finished;
        let rate = f32::from(act.shared.rate_x100.load(Ordering::Relaxed) as u16) / 100.0;
        Some(PlaybackSnapshot {
            key: act.key.clone(),
            current_sec: current_sec.min(act.shared.pcm.duration_sec),
            duration_sec: act.shared.pcm.duration_sec,
            is_playing,
            rate,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CameraDeviceEntry {
    pub id: String,
    pub name: String,
}

#[derive(Debug, Clone)]
pub struct VideoNotePreviewFrame {
    pub width: u32,
    pub height: u32,
    pub bgra: Vec<u8>,
}

/// Enumerates video capture cameras via Windows MediaFoundation (empty list on non-Windows).
pub fn list_camera_devices() -> Result<Vec<CameraDeviceEntry>, String> {
    #[cfg(target_os = "windows")]
    {
        astra_win32::list_camera_devices_mf().map(|devs| {
            devs.into_iter()
                .map(|d| CameraDeviceEntry {
                    id: d.id,
                    name: d.name,
                })
                .collect()
        })
    }
    #[cfg(not(target_os = "windows"))]
    {
        Ok(Vec::new())
    }
}

pub fn video_note_progress_fraction(elapsed_secs: f32) -> f32 {
    if !elapsed_secs.is_finite() || elapsed_secs <= 0.0 {
        0.0
    } else {
        (elapsed_secs / (VIDEO_NOTE_MAX_SECS as f32)).clamp(0.0, 1.0)
    }
}

/// Native Windows webcam + microphone circular MP4 (`H.264 + AAC`) recorder wrapper.
pub struct VideoNoteRecorder {
    #[cfg(target_os = "windows")]
    session: Option<astra_win32::VideoNoteCaptureSession>,
    #[cfg(not(target_os = "windows"))]
    _phantom: (),
}

impl VideoNoteRecorder {
    pub fn start_preview(
        selected_camera_id: Option<&str>,
        selected_input_id: Option<&str>,
    ) -> Result<Self, String> {
        #[cfg(target_os = "windows")]
        {
            let clean_opt = |opt: Option<&str>| {
                opt.map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToOwned::to_owned)
            };
            let cfg = astra_win32::VideoNoteCaptureConfig {
                selected_camera_id: clean_opt(selected_camera_id),
                selected_input_id: clean_opt(selected_input_id),
                preview_dim: VIDEO_NOTE_PREVIEW_DIM,
                max_duration_secs: VIDEO_NOTE_MAX_SECS,
                ..Default::default()
            };
            let session = astra_win32::VideoNoteCaptureSession::start_preview(cfg)?;
            Ok(Self {
                session: Some(session),
            })
        }
        #[cfg(not(target_os = "windows"))]
        {
            let _ = (selected_camera_id, selected_input_id);
            Err("Запись видеокружков поддерживается только на Windows MediaFoundation".into())
        }
    }

    pub fn begin_recording(&self) {
        #[cfg(target_os = "windows")]
        if let Some(ref s) = self.session {
            s.begin_recording();
        }
    }

    pub fn is_recording(&self) -> bool {
        #[cfg(target_os = "windows")]
        {
            self.session
                .as_ref()
                .is_some_and(astra_win32::VideoNoteCaptureSession::is_recording)
        }
        #[cfg(not(target_os = "windows"))]
        {
            false
        }
    }

    pub fn take_latest_preview_frame(&self) -> Option<VideoNotePreviewFrame> {
        #[cfg(target_os = "windows")]
        {
            let f = self.session.as_ref()?.take_latest_preview_frame()?;
            Some(VideoNotePreviewFrame {
                width: f.width,
                height: f.height,
                bgra: f.bgra,
            })
        }
        #[cfg(not(target_os = "windows"))]
        {
            None
        }
    }

    pub fn elapsed_secs(&self) -> f32 {
        #[cfg(target_os = "windows")]
        {
            self.session
                .as_ref()
                .map_or(0.0, astra_win32::VideoNoteCaptureSession::elapsed_secs)
        }
        #[cfg(not(target_os = "windows"))]
        {
            0.0
        }
    }

    pub fn reached_limit(&self) -> bool {
        #[cfg(target_os = "windows")]
        {
            self.session
                .as_ref()
                .is_some_and(astra_win32::VideoNoteCaptureSession::reached_limit)
        }
        #[cfg(not(target_os = "windows"))]
        {
            false
        }
    }

    pub fn stop_and_encode(mut self) -> Result<(Vec<u8>, u32), String> {
        #[cfg(target_os = "windows")]
        {
            let session = self
                .session
                .take()
                .ok_or_else(|| "Сессия записи кружка уже завершена".to_string())?;
            let encoded = session.stop_and_encode_detailed()?;
            Ok((
                encoded.mp4_bytes,
                encoded.duration_secs.clamp(1, VIDEO_NOTE_MAX_SECS),
            ))
        }
        #[cfg(not(target_os = "windows"))]
        {
            let _ = &mut self;
            Err("Запись видеокружков поддерживается только на Windows MediaFoundation".into())
        }
    }

    pub fn cancel(mut self) {
        #[cfg(target_os = "windows")]
        if let Some(session) = self.session.take() {
            session.cancel();
        }
        #[cfg(not(target_os = "windows"))]
        let _ = &mut self;
    }
}

impl Drop for VideoNoteRecorder {
    fn drop(&mut self) {
        #[cfg(target_os = "windows")]
        if let Some(session) = self.session.take() {
            session.cancel();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wav_encode_and_decode_roundtrip_preserves_duration_and_signal() {
        let rate = 48_000u32;
        let samples: Vec<f32> = (0..(rate * 2))
            .map(|i| 0.35 * ((i as f32) * 330.0 * std::f32::consts::TAU / (rate as f32)).sin())
            .collect();
        let (wav, dur) = encode_mono_f32_to_wav_24k(&samples, rate).expect("encode wav");
        assert_eq!(dur, 2);
        assert_eq!(&wav[..4], b"RIFF");
        assert_eq!(&wav[8..12], b"WAVE");

        let decoded = decode_wav_to_pcm_f32(&wav).expect("decode wav");
        assert_eq!(decoded.sample_rate, 24_000);
        assert_eq!(decoded.channels, 1);
        assert!((decoded.duration_sec - 2.0).abs() < 0.05);
        let peak = decoded
            .samples_f32
            .iter()
            .fold(0.0f32, |acc, &s| acc.max(s.abs()));
        assert!(peak > 0.25 && peak <= 0.5);
    }

    #[test]
    fn wav_encoder_rejects_silence() {
        let silent = vec![0.00001f32; 24_000];
        let err = encode_mono_f32_to_wav_24k(&silent, 24_000).unwrap_err();
        assert!(err.contains("тишину"), "unexpected err={err}");
    }

    #[test]
    fn classifies_voice_and_video_notes_and_parses_duration_hints() {
        let voice_m4a = NexusAttachment {
            url: "/uploads/file_1797063114465.m4a".into(),
            file_name: Some("voice_5s_1797063114465.m4a".into()),
            file_type: Some("audio/mp4;codecs=mp4a.402".into()),
            ..Default::default()
        };
        assert!(is_voice_note_attachment(&voice_m4a, None));
        assert!(!is_video_note_attachment(&voice_m4a, None));
        assert_eq!(parse_duration_hint_secs(&voice_m4a, None), Some(5));

        let video_note = NexusAttachment {
            url: "/uploads/videonote_14s_1797069999.mp4".into(),
            file_name: Some("videonote_14s_1797069999.mp4".into()),
            file_type: Some("video/mp4".into()),
            ..Default::default()
        };
        assert!(is_video_note_attachment(&video_note, None));
        assert!(!is_voice_note_attachment(&video_note, None));
        assert_eq!(parse_duration_hint_secs(&video_note, None), Some(14));

        let e2ee_meta = E2eeAttachmentMetaItem {
            k: "k_test".into(),
            iv: "iv_test".into(),
            mime: "audio/mp4".into(),
            name: "voice_33s_1794733057929.m4a".into(),
            w: None,
            h: None,
            blur: None,
            spoiler: None,
        };
        let e2ee_att = NexusAttachment {
            url: "/uploads/enc_blob.bin".into(),
            file_name: Some("encrypted.bin".into()),
            encrypted: Some(true),
            ..Default::default()
        };
        assert!(is_voice_note_attachment(&e2ee_att, Some(&e2ee_meta)));
        assert_eq!(
            parse_duration_hint_secs(&e2ee_att, Some(&e2ee_meta)),
            Some(33)
        );

        let sticker_by_url = NexusAttachment {
            url: "/uploads/stickers/stk_voice.webp?v=2".into(),
            file_type: Some("image/webp".into()),
            ..Default::default()
        };
        assert!(is_sticker_attachment(&sticker_by_url, None));
        assert!(!is_voice_note_attachment(&sticker_by_url, None));
        assert!(!is_video_note_attachment(&sticker_by_url, None));

        let sticker_by_name = NexusAttachment {
            url: "/uploads/enc_stk.bin".into(),
            file_name: Some("encrypted.bin".into()),
            encrypted: Some(true),
            ..Default::default()
        };
        let sticker_meta = E2eeAttachmentMetaItem {
            k: "k_s".into(),
            iv: "iv_s".into(),
            mime: "image/webp".into(),
            name: "sticker_stk_fire.webp".into(),
            w: Some(512),
            h: Some(512),
            blur: None,
            spoiler: None,
        };
        assert!(is_sticker_attachment(&sticker_by_name, Some(&sticker_meta)));
    }

    #[test]
    fn compute_rms_waveform_bars_reflects_signal_envelope_and_handles_edge_cases() {
        // Empty PCM falls back cleanly to flat minimum bars
        let empty = MediaAudioPcm {
            sample_rate: 24_000,
            channels: 1,
            samples_f32: Vec::new(),
            duration_sec: 0.0,
        };
        assert_eq!(compute_rms_waveform_bars(&empty, 0), Vec::<f32>::new());
        let empty_bars = compute_rms_waveform_bars(&empty, VOICE_WAVEFORM_BAR_COUNT);
        assert_eq!(empty_bars.len(), VOICE_WAVEFORM_BAR_COUNT);
        assert!(
            empty_bars
                .iter()
                .all(|&v| (v - VOICE_WAVEFORM_MIN_HEIGHT).abs() < 1e-6)
        );

        // Near-zero silence stays flat at VOICE_WAVEFORM_MIN_HEIGHT
        let silent = MediaAudioPcm {
            sample_rate: 24_000,
            channels: 1,
            samples_f32: vec![0.0005; 24_000],
            duration_sec: 1.0,
        };
        let silent_bars = compute_rms_waveform_bars(&silent, VOICE_WAVEFORM_BAR_COUNT);
        assert!(
            silent_bars
                .iter()
                .all(|&v| (v - VOICE_WAVEFORM_MIN_HEIGHT).abs() < 1e-6)
        );

        // First half silence, second half sine wave -> right bars strictly higher than left bars
        let total = 24_000usize;
        let half = total / 2;
        let mut split_samples = Vec::with_capacity(total);
        split_samples.extend(std::iter::repeat_n(0.0f32, half));
        for i in 0..half {
            split_samples.push(0.6 * ((i as f32) * 440.0 * std::f32::consts::TAU / 24_000.0).sin());
        }
        let split_pcm = MediaAudioPcm {
            sample_rate: 24_000,
            channels: 1,
            samples_f32: split_samples,
            duration_sec: 1.0,
        };
        let split_bars = compute_rms_waveform_bars(&split_pcm, VOICE_WAVEFORM_BAR_COUNT);
        assert_eq!(split_bars.len(), VOICE_WAVEFORM_BAR_COUNT);
        assert!(
            split_bars[..VOICE_WAVEFORM_BAR_COUNT / 2]
                .iter()
                .all(|&v| (v - VOICE_WAVEFORM_MIN_HEIGHT).abs() < 1e-6)
        );
        assert!(
            split_bars[VOICE_WAVEFORM_BAR_COUNT / 2..]
                .iter()
                .all(|&v| v > 0.85 && v <= 1.0)
        );

        // Stereo multi-channel, short clip (< count), and non-finite sample guard
        let short_stereo = MediaAudioPcm {
            sample_rate: 48_000,
            channels: 2,
            samples_f32: vec![
                0.0,
                0.0,
                f32::NAN,
                0.5,
                f32::INFINITY,
                f32::NEG_INFINITY,
                0.25,
                -0.25,
            ],
            duration_sec: 0.01,
        };
        let short_bars = compute_rms_waveform_bars(&short_stereo, VOICE_WAVEFORM_BAR_COUNT);
        assert_eq!(short_bars.len(), VOICE_WAVEFORM_BAR_COUNT);
        assert!(
            short_bars
                .iter()
                .all(|&v| v.is_finite() && (VOICE_WAVEFORM_MIN_HEIGHT..=1.0).contains(&v))
        );

        // Encode -> decode WAV round-trip with quiet first half and loud second half
        let rate = 24_000u32;
        let mut dynamic_samples = Vec::with_capacity(rate as usize);
        for i in 0..rate {
            let amp = if i < rate / 2 { 0.08 } else { 0.80 };
            dynamic_samples
                .push(amp * ((i as f32) * 330.0 * std::f32::consts::TAU / (rate as f32)).sin());
        }
        let (wav, _) = encode_mono_f32_to_wav_24k(&dynamic_samples, rate).expect("encode wav");
        let decoded = decode_wav_to_pcm_f32(&wav).expect("decode wav");
        let wav_bars = compute_rms_waveform_bars(&decoded, VOICE_WAVEFORM_BAR_COUNT);
        let left_avg: f32 = wav_bars[..12].iter().sum::<f32>() / 12.0;
        let right_avg: f32 = wav_bars[16..].iter().sum::<f32>() / 12.0;
        assert!(
            right_avg > left_avg + 0.35,
            "loud second half ({right_avg}) should noticeably exceed quiet first half ({left_avg})"
        );
    }

    #[test]
    fn video_note_recorder_handles_disabled_camera_and_clamps_progress() {
        let err = VideoNoteRecorder::start_preview(Some("none"), None)
            .err()
            .expect("disabled camera must return error");
        assert!(err.contains("отключена"), "unexpected err={err}");

        assert_eq!(video_note_progress_fraction(-1.0), 0.0);
        assert_eq!(video_note_progress_fraction(f32::NAN), 0.0);
        assert!((video_note_progress_fraction(30.0) - 0.5).abs() < 0.001);
        assert_eq!(video_note_progress_fraction(120.0), 1.0);
    }
}
