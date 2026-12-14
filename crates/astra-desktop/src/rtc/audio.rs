#![cfg_attr(not(feature = "livekit-rtc"), allow(dead_code))]

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use nnnoiseless::{DenoiseState, FRAME_SIZE as RNNOISE_FRAME_SIZE};
use parking_lot::Mutex;

pub const VOICE_SAMPLE_RATE: u32 = 48_000;
const MAX_MIXER_BUFFER_SAMPLES: usize = (VOICE_SAMPLE_RATE as usize) / 4; // 250 ms jitter ceiling

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioDeviceInfo {
    pub id: String,
    pub name: String,
    pub is_default: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AudioDevicesSnapshot {
    pub inputs: Vec<AudioDeviceInfo>,
    pub outputs: Vec<AudioDeviceInfo>,
    pub selected_input: Option<String>,
    pub selected_output: Option<String>,
}

/// Enumerates system microphones and speakers via `cpal` (CoreAudio on macOS, WASAPI on Windows).
pub fn enumerate_audio_devices(
    selected_input: Option<&str>,
    selected_output: Option<&str>,
) -> AudioDevicesSnapshot {
    let host = cpal::default_host();
    let default_in = host
        .default_input_device()
        .and_then(|d| d.description().ok().map(|desc| desc.name().to_string()));
    let default_out = host
        .default_output_device()
        .and_then(|d| d.description().ok().map(|desc| desc.name().to_string()));

    let mut inputs = Vec::new();
    if let Ok(devs) = host.input_devices() {
        for dev in devs {
            if let Ok(desc) = dev.description() {
                let name = desc.name().to_string();
                let is_default = default_in.as_deref() == Some(name.as_str());
                inputs.push(AudioDeviceInfo {
                    id: name.clone(),
                    name,
                    is_default,
                });
            }
        }
    }

    let mut outputs = Vec::new();
    if let Ok(devs) = host.output_devices() {
        for dev in devs {
            if let Ok(desc) = dev.description() {
                let name = desc.name().to_string();
                let is_default = default_out.as_deref() == Some(name.as_str());
                outputs.push(AudioDeviceInfo {
                    id: name.clone(),
                    name,
                    is_default,
                });
            }
        }
    }

    AudioDevicesSnapshot {
        inputs,
        outputs,
        selected_input: selected_input.map(ToOwned::to_owned).or(default_in),
        selected_output: selected_output.map(ToOwned::to_owned).or(default_out),
    }
}

/// Pure-Rust 48 kHz RNNoise denoiser + neural VAD processor (`nnnoiseless`, 480-sample 10 ms frames).
pub struct RnnoiseVadProcessor {
    state: Box<DenoiseState<'static>>,
    input_accum: Vec<f32>,
    speaking: bool,
    last_voice_at: Option<Instant>,
}

impl RnnoiseVadProcessor {
    pub fn new() -> Self {
        Self {
            state: DenoiseState::new(),
            input_accum: Vec::with_capacity(RNNOISE_FRAME_SIZE * 2),
            speaking: false,
            last_voice_at: None,
        }
    }

    /// Feeds 48 kHz mono normalized `f32` (`-1.0..=1.0`) samples and returns:
    /// - Complete 480-sample `i16` frames (denoised if `denoise_enabled == true`, otherwise raw PCM).
    /// - Current VAD `is_speaking` state (with 280 ms hang-over hysteresis to prevent rapid flickering).
    pub fn process_samples(
        &mut self,
        mono_f32: &[f32],
        denoise_enabled: bool,
    ) -> (Vec<[i16; RNNOISE_FRAME_SIZE]>, bool) {
        self.input_accum.extend_from_slice(mono_f32);
        let mut out_frames = Vec::new();

        while self.input_accum.len() >= RNNOISE_FRAME_SIZE {
            let chunk: Vec<f32> = self.input_accum.drain(..RNNOISE_FRAME_SIZE).collect();
            let mut in_scaled = [0.0f32; RNNOISE_FRAME_SIZE];
            let mut rms_acc = 0.0f32;
            for (dst, &s) in in_scaled.iter_mut().zip(chunk.iter()) {
                let clamped = s.clamp(-1.0, 1.0);
                rms_acc += clamped * clamped;
                *dst = clamped * 32_767.0;
            }
            let rms = (rms_acc / RNNOISE_FRAME_SIZE as f32).sqrt();

            let mut denoised = [0.0f32; RNNOISE_FRAME_SIZE];
            let vad_prob = self.state.process_frame(&mut denoised, &in_scaled);

            // Speech detected when RNNoise neural VAD > 0.55 AND signal above noise floor
            let frame_has_speech = (vad_prob >= 0.55 && rms >= 0.008) || rms >= 0.045;
            let now = Instant::now();
            if frame_has_speech {
                self.speaking = true;
                self.last_voice_at = Some(now);
            } else if self.speaking
                && self
                    .last_voice_at
                    .is_some_and(|t| now.duration_since(t).as_millis() > 280)
            {
                self.speaking = false;
            }

            let src = if denoise_enabled {
                &denoised
            } else {
                &in_scaled
            };
            let mut frame_i16 = [0i16; RNNOISE_FRAME_SIZE];
            for (dst, &sample) in frame_i16.iter_mut().zip(src.iter()) {
                *dst = sample.round().clamp(-32_768.0, 32_767.0) as i16;
            }
            out_frames.push(frame_i16);
        }

        (out_frames, self.speaking)
    }
}

impl Default for RnnoiseVadProcessor {
    fn default() -> Self {
        Self::new()
    }
}

/// Real-time multi-participant PCM mixer supporting per-participant gain (`0.0..=2.0`) and global `deafen`.
#[derive(Clone)]
pub struct ParticipantAudioMixer {
    inner: Arc<Mutex<MixerInner>>,
    deafened: Arc<AtomicBool>,
}

struct MixerInner {
    queues: HashMap<String, VecDeque<f32>>,
    volumes: HashMap<String, f32>,
}

impl ParticipantAudioMixer {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(Mutex::new(MixerInner {
                queues: HashMap::new(),
                volumes: HashMap::new(),
            })),
            deafened: Arc::new(AtomicBool::new(false)),
        }
    }

    pub fn set_deafened(&self, deafened: bool) {
        self.deafened.store(deafened, Ordering::SeqCst);
    }

    pub fn is_deafened(&self) -> bool {
        self.deafened.load(Ordering::Relaxed)
    }

    pub fn set_participant_volume(&self, identity: &str, gain: f32) {
        let clamped = gain.clamp(0.0, 2.0);
        self.inner
            .lock()
            .volumes
            .insert(identity.to_string(), clamped);
    }

    pub fn participant_volume(&self, identity: &str) -> f32 {
        self.inner
            .lock()
            .volumes
            .get(identity)
            .copied()
            .unwrap_or(1.0)
    }

    pub fn remove_participant(&self, identity: &str) {
        self.inner.lock().queues.remove(identity);
    }

    pub fn clear(&self) {
        self.inner.lock().queues.clear();
    }

    /// Pushes decoded 48 kHz mono `i16` samples for `identity` into their bounded jitter queue.
    pub fn push_mono_i16(&self, identity: &str, samples: &[i16]) {
        if self.deafened.load(Ordering::Relaxed) {
            return;
        }
        let mut guard = self.inner.lock();
        let q = guard.queues.entry(identity.to_string()).or_default();
        for &s in samples {
            if q.len() >= MAX_MIXER_BUFFER_SAMPLES {
                q.pop_front();
            }
            q.push_back(f32::from(s) / 32_768.0);
        }
    }

    /// Mixes `out_frames` mono samples across all participants (applying individual gains + soft limiter)
    /// and writes them interleaved into `out_buf` (`channels` output channels).
    pub fn mix_into_interleaved(&self, out_buf: &mut [f32], channels: usize) {
        if self.deafened.load(Ordering::Relaxed) || channels == 0 {
            out_buf.fill(0.0);
            return;
        }
        let mut guard = self.inner.lock();
        let frames = out_buf.len() / channels;
        let MixerInner { queues, volumes } = &mut *guard;

        for frame_idx in 0..frames {
            let mut sum = 0.0f32;
            for (id, q) in queues.iter_mut() {
                if let Some(sample) = q.pop_front() {
                    let gain = volumes.get(id).copied().unwrap_or(1.0);
                    sum += sample * gain;
                }
            }
            // Soft saturation preventing harsh clipping when multiple participants speak at >100%
            let limited = if sum.abs() > 0.9 { sum.tanh() } else { sum };
            let base = frame_idx * channels;
            for ch in 0..channels {
                out_buf[base + ch] = limited;
            }
        }
    }
}

impl Default for ParticipantAudioMixer {
    fn default() -> Self {
        Self::new()
    }
}

/// Linear resampler from arbitrary capture `src_rate` to 48 kHz mono.
pub fn resample_interleaved_to_48k_mono(input: &[f32], channels: usize, src_rate: u32) -> Vec<f32> {
    if input.is_empty() || channels == 0 || src_rate == 0 {
        return Vec::new();
    }
    let src_frames = input.len() / channels;
    if src_frames == 0 {
        return Vec::new();
    }
    let mut mono = Vec::with_capacity(src_frames);
    let inv_ch = 1.0 / (channels as f32);
    for f in 0..src_frames {
        let mut sum = 0.0f32;
        for c in 0..channels {
            sum += input[f * channels + c];
        }
        mono.push(sum * inv_ch);
    }
    if src_rate == VOICE_SAMPLE_RATE {
        return mono;
    }
    let ratio = (VOICE_SAMPLE_RATE as f64) / (src_rate as f64);
    let dst_len = ((mono.len() as f64) * ratio).round().max(1.0) as usize;
    let mut out = Vec::with_capacity(dst_len);
    for i in 0..dst_len {
        let pos = (i as f64) / ratio;
        let idx = (pos.floor() as usize).min(mono.len() - 1);
        let next = (idx + 1).min(mono.len() - 1);
        let frac = (pos - idx as f64) as f32;
        out.push(mono[idx] * (1.0 - frac) + mono[next] * frac);
    }
    out
}

/// Manages active `cpal` speaker playback stream reading from `ParticipantAudioMixer`.
pub fn spawn_cpal_output_stream(
    device_name: Option<&str>,
    mixer: ParticipantAudioMixer,
) -> Result<cpal::Stream, String> {
    let host = cpal::default_host();
    let device = device_name
        .and_then(|target| {
            host.output_devices().ok()?.find(|d| {
                d.description()
                    .ok()
                    .is_some_and(|desc| desc.name() == target)
            })
        })
        .or_else(|| host.default_output_device())
        .ok_or_else(|| "no audio output device available".to_string())?;

    let default_cfg = device
        .default_output_config()
        .map_err(|e| format!("default_output_config failed: {e}"))?;
    let channels = usize::from(default_cfg.channels());
    let stream_cfg = cpal::StreamConfig {
        channels: default_cfg.channels(),
        sample_rate: VOICE_SAMPLE_RATE,
        buffer_size: cpal::BufferSize::Default,
    };

    let build_res = device
        .build_output_stream(
            stream_cfg,
            move |data: &mut [f32], _| {
                mixer.mix_into_interleaved(data, channels);
            },
            |err| tracing::warn!(%err, "cpal output stream error"),
            None,
        )
        .map_err(|e| format!("build_output_stream failed: {e}"))?;
    build_res
        .play()
        .map_err(|e| format!("output stream play failed: {e}"))?;
    Ok(build_res)
}

/// Manages active `cpal` microphone capture stream piping 48 kHz denoised/VAD frames to `on_frame`.
pub fn spawn_cpal_input_stream<F>(
    device_name: Option<&str>,
    muted: Arc<AtomicBool>,
    denoise_enabled: Arc<AtomicBool>,
    mut on_frame: F,
) -> Result<cpal::Stream, String>
where
    F: FnMut([i16; RNNOISE_FRAME_SIZE], bool) + Send + 'static,
{
    let host = cpal::default_host();
    let device = device_name
        .and_then(|target| {
            host.input_devices().ok()?.find(|d| {
                d.description()
                    .ok()
                    .is_some_and(|desc| desc.name() == target)
            })
        })
        .or_else(|| host.default_input_device())
        .ok_or_else(|| "no audio input device available".to_string())?;

    let default_cfg = device
        .default_input_config()
        .map_err(|e| format!("default_input_config failed: {e}"))?;
    let channels = usize::from(default_cfg.channels());
    let src_rate = default_cfg.sample_rate();
    let stream_cfg: cpal::StreamConfig = default_cfg.into();
    let mut processor = RnnoiseVadProcessor::new();

    let stream = device
        .build_input_stream(
            stream_cfg,
            move |data: &[f32], _| {
                let mono = resample_interleaved_to_48k_mono(data, channels, src_rate);
                let use_denoise = denoise_enabled.load(Ordering::Relaxed);
                let is_muted = muted.load(Ordering::Relaxed);
                let (frames, speaking) = processor.process_samples(&mono, use_denoise);
                for frame in frames {
                    if is_muted {
                        on_frame([0i16; RNNOISE_FRAME_SIZE], false);
                    } else {
                        on_frame(frame, speaking);
                    }
                }
            },
            |err| tracing::warn!(%err, "cpal input stream error"),
            None,
        )
        .map_err(|e| format!("build_input_stream failed: {e}"))?;
    stream
        .play()
        .map_err(|e| format!("input stream play failed: {e}"))?;
    Ok(stream)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rnnoise_vad_detects_silence_vs_signal() {
        let mut proc = RnnoiseVadProcessor::new();
        let silence = vec![0.0f32; RNNOISE_FRAME_SIZE * 2];
        let (frames, speaking) = proc.process_samples(&silence, true);
        assert_eq!(frames.len(), 2);
        assert!(!speaking);

        // Loud 440 Hz tone above speech threshold triggers speaking flag
        let loud: Vec<f32> = (0..RNNOISE_FRAME_SIZE * 2)
            .map(|i| 0.35 * ((i as f32) * 440.0 * std::f32::consts::TAU / 48_000.0).sin())
            .collect();
        let (frames2, speaking2) = proc.process_samples(&loud, true);
        assert_eq!(frames2.len(), 2);
        assert!(speaking2);
    }

    #[test]
    fn mixer_scales_per_participant_volume_and_respects_deafen() {
        let mixer = ParticipantAudioMixer::new();
        mixer.set_participant_volume("alice", 0.5);
        mixer.set_participant_volume("bob", 1.5);
        mixer.push_mono_i16("alice", &[16_384, 16_384]);
        mixer.push_mono_i16("bob", &[8_192, 8_192]);

        let mut stereo = [0.0f32; 4];
        mixer.mix_into_interleaved(&mut stereo, 2);
        // 0.5 * 0.5 + 0.25 * 1.5 = 0.25 + 0.375 = 0.625
        assert!((stereo[0] - 0.625).abs() < 0.01);
        assert!((stereo[1] - 0.625).abs() < 0.01);

        mixer.set_deafened(true);
        mixer.push_mono_i16("alice", &[20_000, 20_000]);
        let mut muted_out = [1.0f32; 4];
        mixer.mix_into_interleaved(&mut muted_out, 2);
        assert_eq!(muted_out, [0.0; 4]);
    }
}
