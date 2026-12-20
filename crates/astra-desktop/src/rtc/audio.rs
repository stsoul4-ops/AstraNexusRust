#![cfg_attr(not(feature = "livekit-rtc"), allow(dead_code))]

use std::collections::{HashMap, VecDeque};
use std::f64::consts::TAU;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Instant;

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use nnnoiseless::{DenoiseState, FRAME_SIZE as RNNOISE_FRAME_SIZE};
use parking_lot::Mutex;

pub const VOICE_SAMPLE_RATE: u32 = 48_000;
const MAX_MIXER_BUFFER_SAMPLES: usize = (VOICE_SAMPLE_RATE as usize) / 4; // 250 ms jitter ceiling
const VOICE_GATE_HOLD_SAMPLES: usize = (VOICE_SAMPLE_RATE as usize * 140) / 1000; // 140 ms hold

/// Live microphone & WebRTC DSP configuration mapped from user preferences (`VoiceDspPrefs`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VoiceDspConfig {
    pub noise_suppression: bool,
    pub ns_strength_pct: u8,
    pub voice_gate_pct: u8,
    pub echo_cancellation: bool,
    pub auto_gain_control: bool,
    pub eq_low_db: i8,
    pub eq_mid_db: i8,
    pub eq_high_db: i8,
}

impl Default for VoiceDspConfig {
    fn default() -> Self {
        Self {
            noise_suppression: true,
            ns_strength_pct: 85,
            voice_gate_pct: 22,
            echo_cancellation: true,
            auto_gain_control: true,
            eq_low_db: 0,
            eq_mid_db: 0,
            eq_high_db: 0,
        }
    }
}

impl VoiceDspConfig {
    /// Clamps every field to valid DSP bounds so out-of-range persisted JSON stays safe.
    pub fn sanitized(self) -> Self {
        Self {
            noise_suppression: self.noise_suppression,
            ns_strength_pct: self.ns_strength_pct.min(100),
            voice_gate_pct: self.voice_gate_pct.min(80),
            echo_cancellation: self.echo_cancellation,
            auto_gain_control: self.auto_gain_control,
            eq_low_db: self.eq_low_db.clamp(-12, 12),
            eq_mid_db: self.eq_mid_db.clamp(-12, 12),
            eq_high_db: self.eq_high_db.clamp(-12, 12),
        }
    }
}

/// Lock-free atomic store for [`VoiceDspConfig`] read on every 10 ms `cpal` capture frame.
pub struct VoiceDspAtomic(AtomicU64);

impl VoiceDspAtomic {
    pub fn new(config: VoiceDspConfig) -> Self {
        Self(AtomicU64::new(Self::pack(config.sanitized())))
    }

    pub fn load(&self) -> VoiceDspConfig {
        Self::unpack(self.0.load(Ordering::Acquire)).sanitized()
    }

    pub fn store(&self, config: VoiceDspConfig) {
        self.0
            .store(Self::pack(config.sanitized()), Ordering::Release);
    }

    fn pack(cfg: VoiceDspConfig) -> u64 {
        let mut bits = 0u64;
        if cfg.noise_suppression {
            bits |= 1 << 0;
        }
        if cfg.echo_cancellation {
            bits |= 1 << 1;
        }
        if cfg.auto_gain_control {
            bits |= 1 << 2;
        }
        bits |= u64::from(cfg.ns_strength_pct) << 8;
        bits |= u64::from(cfg.voice_gate_pct) << 16;
        bits |= u64::from(cfg.eq_low_db as u8) << 24;
        bits |= u64::from(cfg.eq_mid_db as u8) << 32;
        bits |= u64::from(cfg.eq_high_db as u8) << 40;
        bits
    }

    fn unpack(bits: u64) -> VoiceDspConfig {
        VoiceDspConfig {
            noise_suppression: (bits & (1 << 0)) != 0,
            echo_cancellation: (bits & (1 << 1)) != 0,
            auto_gain_control: (bits & (1 << 2)) != 0,
            ns_strength_pct: ((bits >> 8) & 0xff) as u8,
            voice_gate_pct: ((bits >> 16) & 0xff) as u8,
            eq_low_db: (((bits >> 24) & 0xff) as u8) as i8,
            eq_mid_db: (((bits >> 32) & 0xff) as u8) as i8,
            eq_high_db: (((bits >> 40) & 0xff) as u8) as i8,
        }
    }
}

/// Converts the 0..=80% Voice Gate UI slider value into an RMS open threshold (`-60 dBFS..=-12 dBFS`).
pub fn voice_gate_threshold_rms(gate_pct: u8) -> f32 {
    if gate_pct == 0 {
        return 0.0;
    }
    let norm = f32::from(gate_pct.clamp(1, 80)) / 80.0;
    let db = -60.0 + norm * 48.0;
    10.0_f32.powf(db / 20.0)
}

/// Smooth Voice Gate with open/close hysteresis (~2.5 dB), 5 ms attack, 140 ms hold, and 180 ms release
/// so trailing word endings decay naturally without abrupt cutoff.
pub struct VoiceGateFilter {
    gain: f32,
    is_open: bool,
    hold_samples_left: usize,
    attack_coeff: f32,
    release_coeff: f32,
}

impl VoiceGateFilter {
    pub fn new(sample_rate: u32) -> Self {
        let sr = (sample_rate.max(8_000)) as f32;
        Self {
            gain: 0.0,
            is_open: false,
            hold_samples_left: 0,
            attack_coeff: 1.0 - (-1.0 / (0.005 * sr)).exp(),
            release_coeff: 1.0 - (-1.0 / (0.180 * sr)).exp(),
        }
    }

    pub fn process_frame(&mut self, frame: &mut [f32], frame_rms: f32, gate_pct: u8) {
        if gate_pct == 0 {
            self.gain = 1.0;
            self.is_open = true;
            self.hold_samples_left = 0;
            return;
        }

        let open_thresh = voice_gate_threshold_rms(gate_pct);
        let close_thresh = open_thresh * 0.75;
        if frame_rms.is_finite() && frame_rms >= open_thresh {
            self.is_open = true;
            self.hold_samples_left = VOICE_GATE_HOLD_SAMPLES;
        } else if self.is_open {
            if frame_rms.is_finite() && frame_rms >= close_thresh {
                self.hold_samples_left = VOICE_GATE_HOLD_SAMPLES;
            } else if self.hold_samples_left >= frame.len() {
                self.hold_samples_left -= frame.len();
            } else {
                self.hold_samples_left = 0;
                self.is_open = false;
            }
        }

        let target = if self.is_open { 1.0 } else { 0.0 };
        let coeff = if target > self.gain {
            self.attack_coeff
        } else {
            self.release_coeff
        };
        for sample in frame.iter_mut() {
            self.gain += (target - self.gain) * coeff;
            if self.gain < 1e-5 && !self.is_open {
                self.gain = 0.0;
            }
            *sample *= self.gain;
        }
    }
}

#[derive(Clone, Copy)]
struct BiquadSection {
    b0: f64,
    b1: f64,
    b2: f64,
    a1: f64,
    a2: f64,
    z1: f64,
    z2: f64,
}

impl BiquadSection {
    fn identity() -> Self {
        Self {
            b0: 1.0,
            b1: 0.0,
            b2: 0.0,
            a1: 0.0,
            a2: 0.0,
            z1: 0.0,
            z2: 0.0,
        }
    }

    fn reset(&mut self) {
        self.z1 = 0.0;
        self.z2 = 0.0;
    }

    fn set_normalized(&mut self, b: [f64; 3], a: [f64; 3]) {
        let a0 = a[0];
        if a0.abs() < 1e-12 || !a0.is_finite() {
            *self = Self::identity();
            return;
        }
        let inv_a0 = 1.0 / a0;
        self.b0 = b[0] * inv_a0;
        self.b1 = b[1] * inv_a0;
        self.b2 = b[2] * inv_a0;
        self.a1 = a[1] * inv_a0;
        self.a2 = a[2] * inv_a0;
    }

    fn set_low_shelf(&mut self, sample_rate: f64, freq_hz: f64, gain_db: f64, slope: f64) {
        if gain_db.abs() < 1e-6 {
            *self = Self::identity();
            return;
        }
        let a = 10.0_f64.powf(gain_db / 40.0);
        let w0 = TAU * freq_hz / sample_rate;
        let (sin_w0, cos_w0) = w0.sin_cos();
        let alpha = (sin_w0 * 0.5)
            * (((a + 1.0 / a) * (1.0 / slope - 1.0)) + 2.0)
                .max(0.0)
                .sqrt();
        let two_sqrt_a_alpha = 2.0 * a.sqrt() * alpha;

        let b0 = a * ((a + 1.0) - (a - 1.0) * cos_w0 + two_sqrt_a_alpha);
        let b1 = 2.0 * a * ((a - 1.0) - (a + 1.0) * cos_w0);
        let b2 = a * ((a + 1.0) - (a - 1.0) * cos_w0 - two_sqrt_a_alpha);
        let a0 = (a + 1.0) + (a - 1.0) * cos_w0 + two_sqrt_a_alpha;
        let a1 = -2.0 * ((a - 1.0) + (a + 1.0) * cos_w0);
        let a2 = (a + 1.0) + (a - 1.0) * cos_w0 - two_sqrt_a_alpha;
        self.set_normalized([b0, b1, b2], [a0, a1, a2]);
    }

    fn set_peaking(&mut self, sample_rate: f64, freq_hz: f64, gain_db: f64, q: f64) {
        if gain_db.abs() < 1e-6 {
            *self = Self::identity();
            return;
        }
        let a = 10.0_f64.powf(gain_db / 40.0);
        let w0 = TAU * freq_hz / sample_rate;
        let (sin_w0, cos_w0) = w0.sin_cos();
        let alpha = sin_w0 / (2.0 * q);

        let b0 = 1.0 + alpha * a;
        let b1 = -2.0 * cos_w0;
        let b2 = 1.0 - alpha * a;
        let a0 = 1.0 + alpha / a;
        let a1 = -2.0 * cos_w0;
        let a2 = 1.0 - alpha / a;
        self.set_normalized([b0, b1, b2], [a0, a1, a2]);
    }

    fn set_high_shelf(&mut self, sample_rate: f64, freq_hz: f64, gain_db: f64, slope: f64) {
        if gain_db.abs() < 1e-6 {
            *self = Self::identity();
            return;
        }
        let a = 10.0_f64.powf(gain_db / 40.0);
        let w0 = TAU * freq_hz / sample_rate;
        let (sin_w0, cos_w0) = w0.sin_cos();
        let alpha = (sin_w0 * 0.5)
            * (((a + 1.0 / a) * (1.0 / slope - 1.0)) + 2.0)
                .max(0.0)
                .sqrt();
        let two_sqrt_a_alpha = 2.0 * a.sqrt() * alpha;

        let b0 = a * ((a + 1.0) + (a - 1.0) * cos_w0 + two_sqrt_a_alpha);
        let b1 = -2.0 * a * ((a - 1.0) + (a + 1.0) * cos_w0);
        let b2 = a * ((a + 1.0) + (a - 1.0) * cos_w0 - two_sqrt_a_alpha);
        let a0 = (a + 1.0) - (a - 1.0) * cos_w0 + two_sqrt_a_alpha;
        let a1 = 2.0 * ((a - 1.0) - (a + 1.0) * cos_w0);
        let a2 = (a + 1.0) - (a - 1.0) * cos_w0 - two_sqrt_a_alpha;
        self.set_normalized([b0, b1, b2], [a0, a1, a2]);
    }

    fn process_sample(&mut self, raw_x: f64) -> f64 {
        let x = if raw_x.is_finite() { raw_x } else { 0.0 };
        let y = self.b0 * x + self.z1;
        self.z1 = self.b1 * x - self.a1 * y + self.z2;
        self.z2 = self.b2 * x - self.a2 * y;
        if self.z1.abs() < 1e-24 {
            self.z1 = 0.0;
        }
        if self.z2.abs() < 1e-24 {
            self.z2 = 0.0;
        }
        if !y.is_finite() || !self.z1.is_finite() || !self.z2.is_finite() {
            self.reset();
            return 0.0;
        }
        y
    }
}

/// 3-band voice tone equalizer (Bass 150 Hz low-shelf, Mid 1 kHz peaking Q=1.0, Treble 5.5 kHz high-shelf)
/// with `f64` DF2T internal state and fast bypass at `0 dB`.
pub struct ThreeBandEq {
    sample_rate: f64,
    low_db: i8,
    mid_db: i8,
    high_db: i8,
    low: BiquadSection,
    mid: BiquadSection,
    high: BiquadSection,
}

impl ThreeBandEq {
    pub fn new(sample_rate: u32) -> Self {
        Self {
            sample_rate: f64::from(sample_rate.max(8_000)),
            low_db: 0,
            mid_db: 0,
            high_db: 0,
            low: BiquadSection::identity(),
            mid: BiquadSection::identity(),
            high: BiquadSection::identity(),
        }
    }

    pub fn process_frame(&mut self, frame: &mut [f32], low_db: i8, mid_db: i8, high_db: i8) {
        let low_db = low_db.clamp(-12, 12);
        let mid_db = mid_db.clamp(-12, 12);
        let high_db = high_db.clamp(-12, 12);

        if low_db == 0 && mid_db == 0 && high_db == 0 {
            if self.low_db != 0 || self.mid_db != 0 || self.high_db != 0 {
                self.low = BiquadSection::identity();
                self.mid = BiquadSection::identity();
                self.high = BiquadSection::identity();
                self.low_db = 0;
                self.mid_db = 0;
                self.high_db = 0;
            }
            return;
        }

        if self.low_db != low_db {
            self.low_db = low_db;
            self.low
                .set_low_shelf(self.sample_rate, 150.0, f64::from(low_db), 0.707);
        }
        if self.mid_db != mid_db {
            self.mid_db = mid_db;
            self.mid
                .set_peaking(self.sample_rate, 1000.0, f64::from(mid_db), 1.0);
        }
        if self.high_db != high_db {
            self.high_db = high_db;
            self.high
                .set_high_shelf(self.sample_rate, 5500.0, f64::from(high_db), 0.707);
        }

        for sample in frame.iter_mut() {
            let mut y = if sample.is_finite() {
                f64::from(*sample)
            } else {
                0.0
            };
            if low_db != 0 {
                y = self.low.process_sample(y);
            }
            if mid_db != 0 {
                y = self.mid.process_sample(y);
            }
            if high_db != 0 {
                y = self.high.process_sample(y);
            }
            let y_f32 = y as f32;
            let limited = if !y_f32.is_finite() {
                0.0
            } else if y_f32.abs() > 0.98 {
                let excess = y_f32.abs() - 0.98;
                y_f32.signum() * (0.98 + 0.02 * (excess / 0.02).tanh())
            } else {
                y_f32
            };
            *sample = limited.clamp(-1.0, 1.0);
        }
    }
}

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

/// Pure-Rust 48 kHz RNNoise denoiser, Voice Gate, 3-band biquad EQ, and neural VAD processor
/// (`nnnoiseless`, 480-sample 10 ms frames).
pub struct RnnoiseVadProcessor {
    state: Box<DenoiseState<'static>>,
    input_accum: Vec<f32>,
    prev_dry_frame: [f32; RNNOISE_FRAME_SIZE],
    gate: VoiceGateFilter,
    eq: ThreeBandEq,
    speaking: bool,
    last_voice_at: Option<Instant>,
}

impl RnnoiseVadProcessor {
    pub fn new() -> Self {
        Self {
            state: DenoiseState::new(),
            input_accum: Vec::with_capacity(RNNOISE_FRAME_SIZE * 2),
            prev_dry_frame: [0.0; RNNOISE_FRAME_SIZE],
            gate: VoiceGateFilter::new(VOICE_SAMPLE_RATE),
            eq: ThreeBandEq::new(VOICE_SAMPLE_RATE),
            speaking: false,
            last_voice_at: None,
        }
    }

    /// Feeds 48 kHz mono normalized `f32` (`-1.0..=1.0`) samples with default gate/EQ bypass
    /// and 100% NS when `denoise_enabled == true`.
    #[allow(dead_code)]
    pub fn process_samples(
        &mut self,
        mono_f32: &[f32],
        denoise_enabled: bool,
    ) -> (Vec<[i16; RNNOISE_FRAME_SIZE]>, bool) {
        self.process_samples_with_dsp(
            mono_f32,
            VoiceDspConfig {
                noise_suppression: denoise_enabled,
                ns_strength_pct: if denoise_enabled { 100 } else { 0 },
                voice_gate_pct: 0,
                ..VoiceDspConfig::default()
            },
        )
    }

    /// Feeds 48 kHz mono normalized `f32` (`-1.0..=1.0`) samples through:
    /// RNNoise (phase-aligned wet/dry blend) -> smooth Voice Gate -> 3-band RBJ biquad EQ -> `i16`.
    pub fn process_samples_with_dsp(
        &mut self,
        mono_f32: &[f32],
        cfg: VoiceDspConfig,
    ) -> (Vec<[i16; RNNOISE_FRAME_SIZE]>, bool) {
        let cfg = cfg.sanitized();
        self.input_accum.extend_from_slice(mono_f32);
        let mut out_frames = Vec::new();

        while self.input_accum.len() >= RNNOISE_FRAME_SIZE {
            let chunk: Vec<f32> = self.input_accum.drain(..RNNOISE_FRAME_SIZE).collect();
            let mut curr_dry = [0.0f32; RNNOISE_FRAME_SIZE];
            let mut in_scaled = [0.0f32; RNNOISE_FRAME_SIZE];
            let mut rms_acc = 0.0f32;
            for (i, &s) in chunk.iter().enumerate() {
                let clean = if s.is_finite() {
                    s.clamp(-1.0, 1.0)
                } else {
                    0.0
                };
                curr_dry[i] = clean;
                rms_acc += clean * clean;
                in_scaled[i] = clean * 32_767.0;
            }
            let raw_rms = (rms_acc / RNNOISE_FRAME_SIZE as f32).sqrt();

            let mut denoised_scaled = [0.0f32; RNNOISE_FRAME_SIZE];
            let vad_prob = self.state.process_frame(&mut denoised_scaled, &in_scaled);

            // `nnnoiseless::DenoiseState::process_frame` outputs overlap-add aligned with `prev_dry_frame`
            // (1 frame = 10 ms delay), so partial wet/dry mixes must align with `prev_dry_frame`.
            let mut work = [0.0f32; RNNOISE_FRAME_SIZE];
            if !cfg.noise_suppression || cfg.ns_strength_pct == 0 {
                work = curr_dry;
            } else if cfg.ns_strength_pct >= 100 {
                for (dst, &s) in work.iter_mut().zip(denoised_scaled.iter()) {
                    *dst = if s.is_finite() {
                        (s / 32_767.0).clamp(-1.0, 1.0)
                    } else {
                        0.0
                    };
                }
            } else {
                let wet_mix = f32::from(cfg.ns_strength_pct) / 100.0;
                let dry_mix = 1.0 - wet_mix;
                for (i, &s) in denoised_scaled.iter().enumerate() {
                    let wet = if s.is_finite() {
                        (s / 32_767.0).clamp(-1.0, 1.0)
                    } else {
                        0.0
                    };
                    work[i] = (self.prev_dry_frame[i] * dry_mix + wet * wet_mix).clamp(-1.0, 1.0);
                }
            }
            self.prev_dry_frame = curr_dry;

            let mut post_ns_rms_acc = 0.0f32;
            for &s in &work {
                post_ns_rms_acc += s * s;
            }
            let post_ns_rms = (post_ns_rms_acc / RNNOISE_FRAME_SIZE as f32).sqrt();

            self.gate
                .process_frame(&mut work, post_ns_rms, cfg.voice_gate_pct);
            self.eq
                .process_frame(&mut work, cfg.eq_low_db, cfg.eq_mid_db, cfg.eq_high_db);

            // Speech detected when RNNoise neural VAD > 0.55 AND signal above noise floor,
            // suppressed while Voice Gate is actively closed.
            let gate_blocks = cfg.voice_gate_pct > 0 && !self.gate.is_open && self.gate.gain < 0.05;
            let frame_has_speech =
                !gate_blocks && ((vad_prob >= 0.55 && raw_rms >= 0.008) || raw_rms >= 0.045);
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

            let mut frame_i16 = [0i16; RNNOISE_FRAME_SIZE];
            for (dst, &sample) in frame_i16.iter_mut().zip(work.iter()) {
                let clamped = if sample.is_finite() {
                    sample.clamp(-1.0, 1.0)
                } else {
                    0.0
                };
                *dst = (clamped * 32_767.0).round().clamp(-32_768.0, 32_767.0) as i16;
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

struct TrackQueue {
    identity: String,
    samples: VecDeque<f32>,
}

struct MixerInner {
    queues: HashMap<String, TrackQueue>,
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

    pub fn remove_track(&self, track_key: &str) {
        self.inner.lock().queues.remove(track_key);
    }

    pub fn remove_participant(&self, identity: &str) {
        self.inner
            .lock()
            .queues
            .retain(|_, tq| tq.identity != identity);
    }

    pub fn clear(&self) {
        self.inner.lock().queues.clear();
    }

    /// Pushes decoded 48 kHz mono `i16` samples for a specific audio track owned by `identity`.
    pub fn push_track_mono_i16(&self, track_key: &str, identity: &str, samples: &[i16]) {
        if self.deafened.load(Ordering::Relaxed) {
            return;
        }
        let mut guard = self.inner.lock();
        let tq = guard
            .queues
            .entry(track_key.to_string())
            .or_insert_with(|| TrackQueue {
                identity: identity.to_string(),
                samples: VecDeque::new(),
            });
        if tq.identity != identity {
            tq.identity.clear();
            tq.identity.push_str(identity);
        }
        for &s in samples {
            if tq.samples.len() >= MAX_MIXER_BUFFER_SAMPLES {
                tq.samples.pop_front();
            }
            tq.samples.push_back(f32::from(s) / 32_768.0);
        }
    }

    /// Convenience wrapper pushing a single default track for `identity` in tests.
    #[cfg(test)]
    pub fn push_mono_i16(&self, identity: &str, samples: &[i16]) {
        self.push_track_mono_i16(identity, identity, samples);
    }

    /// Mixes `out_frames` mono samples across all participants' tracks (applying per-participant gains + soft limiter)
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
            for tq in queues.values_mut() {
                if let Some(sample) = tq.samples.pop_front() {
                    let gain = volumes.get(&tq.identity).copied().unwrap_or(1.0);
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

fn resolve_input_device(
    host: &cpal::Host,
    device_name: Option<&str>,
    allow_default_fallback: bool,
) -> Result<cpal::Device, String> {
    let target = device_name.map(str::trim).filter(|s| !s.is_empty());
    if let Some(target_name) = target {
        if let Ok(mut devs) = host.input_devices()
            && let Some(matched) = devs.find(|d| {
                d.description()
                    .ok()
                    .is_some_and(|desc| desc.name() == target_name)
            })
        {
            return Ok(matched);
        }
        if !allow_default_fallback {
            return Err(format!("Микрофон «{target_name}» не найден"));
        }
        tracing::warn!(
            requested_mic = target_name,
            "Saved microphone not found; falling back to default input device"
        );
    }
    host.default_input_device()
        .ok_or_else(|| "no audio input device available".to_string())
}

/// Manages active `cpal` microphone capture stream piping 48 kHz DSP-processed/VAD frames to `on_frame`.
pub fn spawn_cpal_input_stream<F>(
    device_name: Option<&str>,
    muted: Arc<AtomicBool>,
    dsp_config: Arc<VoiceDspAtomic>,
    allow_default_fallback: bool,
    mut on_frame: F,
) -> Result<cpal::Stream, String>
where
    F: FnMut([i16; RNNOISE_FRAME_SIZE], bool) + Send + 'static,
{
    let host = cpal::default_host();
    let device = resolve_input_device(&host, device_name, allow_default_fallback)?;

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
                let cfg = dsp_config.load();
                let is_muted = muted.load(Ordering::Relaxed);
                let (frames, speaking) = processor.process_samples_with_dsp(&mono, cfg);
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

    #[test]
    fn mixer_sums_dual_tracks_for_same_identity_without_overflow() {
        let mixer = ParticipantAudioMixer::new();
        mixer.set_participant_volume("alice", 0.5);

        let mic_chunk = [16_384i16; 480]; // 0.5
        let screen_chunk = [8_192i16; 480]; // 0.25
        mixer.push_track_mono_i16("TR_mic_alice", "alice", &mic_chunk);
        mixer.push_track_mono_i16("TR_screen_alice", "alice", &screen_chunk);

        let mut stereo = vec![0.0f32; 480 * 2];
        mixer.mix_into_interleaved(&mut stereo, 2);
        // Both tracks must be summed simultaneously: (0.5 + 0.25) * 0.5 = 0.375
        for frame in stereo.as_chunks::<2>().0 {
            assert!(
                (frame[0] - 0.375).abs() < 0.01 && (frame[1] - 0.375).abs() < 0.01,
                "expected summed dual-track output ~0.375, got {frame:?}"
            );
        }

        // Queues must be drained cleanly after mixing 480 frames (not backed up sequentially).
        let mut tail = [1.0f32; 4];
        mixer.mix_into_interleaved(&mut tail, 2);
        assert_eq!(tail, [0.0; 4]);

        // Removing one track keeps the other track intact; removing participant drops all their tracks.
        mixer.push_track_mono_i16("TR_mic_alice", "alice", &[16_384; 2]);
        mixer.push_track_mono_i16("TR_screen_alice", "alice", &[8_192; 2]);
        mixer.remove_track("TR_screen_alice");
        let mut only_mic = [0.0f32; 4];
        mixer.mix_into_interleaved(&mut only_mic, 2);
        assert!((only_mic[0] - 0.25).abs() < 0.01);

        mixer.push_track_mono_i16("TR_mic_alice", "alice", &[16_384; 2]);
        mixer.push_track_mono_i16("TR_screen_alice", "alice", &[8_192; 2]);
        mixer.remove_participant("alice");
        let mut after_leave = [1.0f32; 4];
        mixer.mix_into_interleaved(&mut after_leave, 2);
        assert_eq!(after_leave, [0.0; 4]);
    }

    fn sine_wave(freq_hz: f32, amp: f32, len: usize) -> Vec<f32> {
        (0..len)
            .map(|i| amp * ((i as f32) * freq_hz * std::f32::consts::TAU / 48_000.0).sin())
            .collect()
    }

    fn rms_i16(samples: &[i16]) -> f32 {
        if samples.is_empty() {
            return 0.0;
        }
        let sum: f64 = samples
            .iter()
            .map(|&s| {
                let f = f64::from(s) / 32_767.0;
                f * f
            })
            .sum();
        (sum / (samples.len() as f64)).sqrt() as f32
    }

    #[test]
    fn voice_dsp_atomic_roundtrips_all_fields_and_clamps_bounds() {
        let atomic = VoiceDspAtomic::new(VoiceDspConfig {
            noise_suppression: false,
            ns_strength_pct: 250,
            voice_gate_pct: 120,
            echo_cancellation: true,
            auto_gain_control: false,
            eq_low_db: -40,
            eq_mid_db: 7,
            eq_high_db: 35,
        });
        assert_eq!(
            atomic.load(),
            VoiceDspConfig {
                noise_suppression: false,
                ns_strength_pct: 100,
                voice_gate_pct: 80,
                echo_cancellation: true,
                auto_gain_control: false,
                eq_low_db: -12,
                eq_mid_db: 7,
                eq_high_db: 12,
            }
        );

        let updated = VoiceDspConfig {
            noise_suppression: true,
            ns_strength_pct: 65,
            voice_gate_pct: 15,
            echo_cancellation: false,
            auto_gain_control: true,
            eq_low_db: -3,
            eq_mid_db: 4,
            eq_high_db: -12,
        };
        atomic.store(updated);
        assert_eq!(atomic.load(), updated);
    }

    #[test]
    fn dsp_bypass_is_bit_transparent_when_ns_off_gate_zero_and_eq_flat() {
        let mut proc = RnnoiseVadProcessor::new();
        let input = sine_wave(440.0, 0.5, RNNOISE_FRAME_SIZE * 4);
        let cfg = VoiceDspConfig {
            noise_suppression: false,
            ns_strength_pct: 85,
            voice_gate_pct: 0,
            echo_cancellation: false,
            auto_gain_control: false,
            eq_low_db: 0,
            eq_mid_db: 0,
            eq_high_db: 0,
        };
        let (frames, _) = proc.process_samples_with_dsp(&input, cfg);
        assert_eq!(frames.len(), 4);
        let flattened: Vec<i16> = frames.into_iter().flatten().collect();
        for (idx, (&actual, &orig)) in flattened.iter().zip(input.iter()).enumerate() {
            let expected = (orig * 32_767.0).round() as i16;
            assert_eq!(actual, expected, "mismatch at sample {idx}");
        }
    }

    #[test]
    fn voice_gate_suppresses_quiet_noise_and_holds_word_endings() {
        let mut proc = RnnoiseVadProcessor::new();
        let gate_cfg = VoiceDspConfig {
            noise_suppression: false,
            ns_strength_pct: 0,
            voice_gate_pct: 50, // thresh ~ -30 dBFS (~0.0316 RMS)
            echo_cancellation: false,
            auto_gain_control: false,
            eq_low_db: 0,
            eq_mid_db: 0,
            eq_high_db: 0,
        };

        // Quiet background hum (amp 0.01 -> RMS 0.00707 << 0.0316) stays suppressed
        let quiet = sine_wave(180.0, 0.01, RNNOISE_FRAME_SIZE * 4);
        let (quiet_frames, speaking_quiet) = proc.process_samples_with_dsp(&quiet, gate_cfg);
        assert!(!speaking_quiet);
        let quiet_flat: Vec<i16> = quiet_frames.into_iter().flatten().collect();
        assert!(
            rms_i16(&quiet_flat) < 1e-4,
            "expected gated quiet noise ~0, got {}",
            rms_i16(&quiet_flat)
        );

        // Loud speech (amp 0.4 -> RMS 0.283) opens quickly
        let loud = sine_wave(440.0, 0.4, RNNOISE_FRAME_SIZE * 3);
        let (loud_frames, speaking_loud) = proc.process_samples_with_dsp(&loud, gate_cfg);
        assert!(speaking_loud);
        let loud_tail_rms = rms_i16(&loud_frames[2]);
        assert!(
            loud_tail_rms > 0.22,
            "expected open gate on speech frame, got RMS {loud_tail_rms}"
        );

        // Trailing quiet word ending within 140 ms hold (< 14 frames) stays audible at full level
        let quiet_tail = sine_wave(440.0, 0.01, RNNOISE_FRAME_SIZE * 8); // 80 ms < 140 ms
        let (hold_frames, _) = proc.process_samples_with_dsp(&quiet_tail, gate_cfg);
        let held_rms = rms_i16(&hold_frames[7]);
        assert!(
            held_rms > 0.005,
            "expected trailing word ending held open at 80 ms, got RMS {held_rms}"
        );

        // After exhausting the rest of hold (>60 ms) + release (~700 ms total silence), gate closes smoothly
        let long_silence = sine_wave(440.0, 0.01, RNNOISE_FRAME_SIZE * 80);
        let (closed_frames, _) = proc.process_samples_with_dsp(&long_silence, gate_cfg);
        let closed_tail_rms = rms_i16(closed_frames.last().unwrap());
        assert!(
            closed_tail_rms < 5e-4,
            "expected gate smoothly closed after hold+release, got RMS {closed_tail_rms}"
        );
    }

    #[test]
    fn ns_strength_zero_bypasses_and_scales_wet_dry_blend() {
        let speech = sine_wave(300.0, 0.3, RNNOISE_FRAME_SIZE * 6);
        // Add deterministic high-frequency hiss
        let noisy: Vec<f32> = speech
            .iter()
            .enumerate()
            .map(|(i, &s)| s + 0.04 * if (i * 13) % 5 < 2 { 1.0 } else { -1.0 })
            .collect();

        let mut proc_off = RnnoiseVadProcessor::new();
        let (frames_off, _) = proc_off.process_samples_with_dsp(
            &noisy,
            VoiceDspConfig {
                noise_suppression: false,
                ns_strength_pct: 85,
                voice_gate_pct: 0,
                ..VoiceDspConfig::default()
            },
        );

        let mut proc_zero = RnnoiseVadProcessor::new();
        let (frames_zero, _) = proc_zero.process_samples_with_dsp(
            &noisy,
            VoiceDspConfig {
                noise_suppression: true,
                ns_strength_pct: 0,
                voice_gate_pct: 0,
                ..VoiceDspConfig::default()
            },
        );
        assert_eq!(
            frames_off, frames_zero,
            "ns_strength_pct == 0 must behave identically to noise_suppression == false"
        );

        let mut proc_half = RnnoiseVadProcessor::new();
        let (frames_half, _) = proc_half.process_samples_with_dsp(
            &noisy,
            VoiceDspConfig {
                noise_suppression: true,
                ns_strength_pct: 50,
                voice_gate_pct: 0,
                ..VoiceDspConfig::default()
            },
        );

        let mut proc_full = RnnoiseVadProcessor::new();
        let (frames_full, _) = proc_full.process_samples_with_dsp(
            &noisy,
            VoiceDspConfig {
                noise_suppression: true,
                ns_strength_pct: 100,
                voice_gate_pct: 0,
                ..VoiceDspConfig::default()
            },
        );

        assert_ne!(frames_half[4], frames_off[3]);
        assert_ne!(frames_half[4], frames_full[4]);
    }

    #[test]
    fn three_band_eq_boosts_and_cuts_target_bands_and_bypasses_at_zero() {
        let len = RNNOISE_FRAME_SIZE * 20; // 200 ms to reach steady state

        let measure = |freq: f32, low: i8, mid: i8, high: i8| -> (Vec<i16>, f32) {
            let mut proc = RnnoiseVadProcessor::new();
            let input = sine_wave(freq, 0.2, len);
            let cfg = VoiceDspConfig {
                noise_suppression: false,
                ns_strength_pct: 0,
                voice_gate_pct: 0,
                echo_cancellation: false,
                auto_gain_control: false,
                eq_low_db: low,
                eq_mid_db: mid,
                eq_high_db: high,
            };
            let (frames, _) = proc.process_samples_with_dsp(&input, cfg);
            let steady: Vec<i16> = frames[10..].iter().flatten().copied().collect();
            let rms = rms_i16(&steady);
            (steady, rms)
        };

        // Low band (100 Hz)
        let (_, bass_flat) = measure(100.0, 0, 0, 0);
        let (_, bass_boost) = measure(100.0, 12, 0, 0);
        let (_, bass_cut) = measure(100.0, -12, 0, 0);
        assert!(
            bass_boost > bass_flat * 2.5,
            "bass boost={bass_boost} flat={bass_flat}"
        );
        assert!(
            bass_cut < bass_flat * 0.45,
            "bass cut={bass_cut} flat={bass_flat}"
        );

        // Mid band (1000 Hz)
        let (_, mid_flat) = measure(1000.0, 0, 0, 0);
        let (_, mid_boost) = measure(1000.0, 0, 12, 0);
        let (_, mid_cut) = measure(1000.0, 0, -12, 0);
        assert!(
            mid_boost > mid_flat * 3.5,
            "mid boost={mid_boost} flat={mid_flat}"
        );
        assert!(
            mid_cut < mid_flat * 0.30,
            "mid cut={mid_cut} flat={mid_flat}"
        );

        // High band (8000 Hz)
        let (_, high_flat) = measure(8000.0, 0, 0, 0);
        let (_, high_boost) = measure(8000.0, 0, 0, 12);
        let (_, high_cut) = measure(8000.0, 0, 0, -12);
        assert!(
            high_boost > high_flat * 2.5,
            "high boost={high_boost} flat={high_flat}"
        );
        assert!(
            high_cut < high_flat * 0.45,
            "high cut={high_cut} flat={high_flat}"
        );
    }

    #[test]
    fn dsp_pipeline_is_stable_with_nan_inf_and_extreme_bounds() {
        let mut proc = RnnoiseVadProcessor::new();
        let mut bad = vec![0.2f32; RNNOISE_FRAME_SIZE * 2];
        bad[10] = f32::NAN;
        bad[42] = f32::INFINITY;
        bad[100] = f32::NEG_INFINITY;
        bad[500] = 999.0;
        bad[600] = -999.0;

        let extreme_cfg = VoiceDspConfig {
            noise_suppression: true,
            ns_strength_pct: 255,
            voice_gate_pct: 200,
            echo_cancellation: true,
            auto_gain_control: true,
            eq_low_db: 99,
            eq_mid_db: -99,
            eq_high_db: 99,
        };
        let (frames_bad, _) = proc.process_samples_with_dsp(&bad, extreme_cfg);
        assert_eq!(frames_bad.len(), 2);

        // Subsequent normal speech frames with gate open and ±12 dB EQ must recover
        // cleanly without NaN-poisoned biquad or envelope state.
        let clean = sine_wave(150.0, 0.4, RNNOISE_FRAME_SIZE * 4);
        let recovery_cfg = VoiceDspConfig {
            noise_suppression: false,
            ns_strength_pct: 100,
            voice_gate_pct: 20, // ~-48 dBFS (< 0.28 RMS), verifies envelope + EQ recovery
            echo_cancellation: true,
            auto_gain_control: true,
            eq_low_db: 12,
            eq_mid_db: -12,
            eq_high_db: 12,
        };
        let (frames_clean, _) = proc.process_samples_with_dsp(&clean, recovery_cfg);
        assert_eq!(frames_clean.len(), 4);
        let recovery_rms = rms_i16(&frames_clean[3]);
        assert!(
            recovery_rms > 0.05 && recovery_rms <= 1.0,
            "recovery RMS={recovery_rms}"
        );
    }
}
