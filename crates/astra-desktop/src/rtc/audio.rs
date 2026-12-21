#![cfg_attr(not(feature = "livekit-rtc"), allow(dead_code))]

use std::collections::{HashMap, VecDeque};
use std::f64::consts::TAU;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use cpal::SampleFormat;
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use nnnoiseless::{DenoiseState, FRAME_SIZE as RNNOISE_FRAME_SIZE};
use parking_lot::Mutex;

use crate::rtc::apm::ApmReverseRingBuffer;

pub const VOICE_SAMPLE_RATE: u32 = 48_000;
pub const DEFAULT_INPUT_GAIN_PCT: u8 = 100;
pub const MAX_VOLUME_PCT: u8 = 200;
const SOFT_LIMITER_KNEE: f32 = 0.85;
const MAX_MIXER_BUFFER_SAMPLES: usize = (VOICE_SAMPLE_RATE as usize) / 4; // 250 ms jitter ceiling
const VOICE_GATE_HOLD_SAMPLES: usize = (VOICE_SAMPLE_RATE as usize * 140) / 1000; // 140 ms hold

/// Converts a `0..=200` percentage slider value into a linear gain multiplier (`0.0..=2.0`).
#[inline]
pub fn volume_pct_to_gain(pct: u8) -> f32 {
    f32::from(pct.min(MAX_VOLUME_PCT)) / 100.0
}

/// C1-continuous odd-symmetric soft limiter: linear pass-through up to `0.85`, smooth `tanh`
/// shoulder above `0.85`, strictly bounded within `[-1.0, 1.0]` with NaN/Inf protection.
#[inline]
pub fn soft_limit_sample(sample: f32) -> f32 {
    if !sample.is_finite() {
        return 0.0;
    }
    let abs = sample.abs();
    if abs <= SOFT_LIMITER_KNEE {
        return sample;
    }
    let headroom = 1.0 - SOFT_LIMITER_KNEE;
    let excess = abs - SOFT_LIMITER_KNEE;
    (sample.signum() * (SOFT_LIMITER_KNEE + headroom * (excess / headroom).tanh())).clamp(-1.0, 1.0)
}

/// Applies `0.0..=2.0` gain to a normalized sample:
/// `0%` yields exact silence (`0.0`), `100%` passes `[-1.0, 1.0]` undistorted,
/// and `> 100%` engages [`soft_limit_sample`] to prevent hard clipping.
#[inline]
pub fn apply_gain_soft_limit(sample: f32, gain: f32) -> f32 {
    if !sample.is_finite() || !gain.is_finite() {
        return 0.0;
    }
    let g = gain.clamp(0.0, 2.0);
    if g <= 0.0 {
        0.0
    } else if (g - 1.0).abs() <= f32::EPSILON {
        sample.clamp(-1.0, 1.0)
    } else if g < 1.0 {
        (sample.clamp(-1.0, 1.0) * g).clamp(-1.0, 1.0)
    } else {
        soft_limit_sample(sample * g)
    }
}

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
    pub input_gain_pct: u8,
}

impl Default for VoiceDspConfig {
    fn default() -> Self {
        Self {
            noise_suppression: true,
            ns_strength_pct: 90,
            voice_gate_pct: 20,
            echo_cancellation: true,
            auto_gain_control: true,
            eq_low_db: 0,
            eq_mid_db: 0,
            eq_high_db: 0,
            input_gain_pct: DEFAULT_INPUT_GAIN_PCT,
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
            input_gain_pct: self.input_gain_pct.min(MAX_VOLUME_PCT),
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
        bits |= u64::from(cfg.input_gain_pct) << 48;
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
            input_gain_pct: ((bits >> 48) & 0xff) as u8,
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

    pub fn process_frame(
        &mut self,
        frame: &mut [f32],
        frame_rms: f32,
        gate_pct: u8,
        vad_prob: Option<f32>,
    ) {
        if gate_pct == 0 {
            self.gain = 1.0;
            self.is_open = true;
            self.hold_samples_left = 0;
            return;
        }

        let open_thresh = voice_gate_threshold_rms(gate_pct);
        let close_thresh = open_thresh * 0.75;
        let (effective_open_thresh, effective_close_thresh) = match vad_prob {
            // Hybrid VAD: when RNNoise classifies the frame as non-speech (< 0.35), require much
            // higher RMS so stationary background noise cannot pop or hold open the gate.
            Some(v) if v < 0.35 => ((open_thresh * 3.5).max(0.06), (open_thresh * 2.0).max(0.03)),
            _ => (open_thresh, close_thresh),
        };
        if frame_rms.is_finite() && frame_rms >= effective_open_thresh {
            self.is_open = true;
            self.hold_samples_left = VOICE_GATE_HOLD_SAMPLES;
        } else if self.is_open {
            if frame_rms.is_finite() && frame_rms >= effective_close_thresh {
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

/// Applies manual microphone gain (`0..=200%`) with soft limiting to a 10 ms `i16` frame
/// (used strictly AFTER AGC2 so user volume never gets overwritten by auto-gain).
pub fn apply_input_gain_to_i16_frame(frame: &mut [i16; RNNOISE_FRAME_SIZE], input_gain_pct: u8) {
    let clamped_pct = input_gain_pct.min(MAX_VOLUME_PCT);
    if clamped_pct == 0 {
        frame.fill(0);
        return;
    }
    if clamped_pct == DEFAULT_INPUT_GAIN_PCT {
        return;
    }
    let gain = volume_pct_to_gain(clamped_pct);
    for sample in frame.iter_mut() {
        let scaled = apply_gain_soft_limit(f32::from(*sample) / 32_768.0, gain);
        *sample = (scaled * 32_767.0).round().clamp(-32_768.0, 32_767.0) as i16;
    }
}

/// Pure-Rust 48 kHz RNNoise denoiser, Voice Gate, 3-band biquad EQ, and neural VAD processor
/// (`nnnoiseless`, 480-sample 10 ms frames).
pub struct RnnoiseVadProcessor {
    state: Box<DenoiseState<'static>>,
    input_accum: Vec<f32>,
    prev_dry_frame: [f32; RNNOISE_FRAME_SIZE],
    dry_mix_env: f32,
    dry_attack_coeff: f32,
    dry_release_coeff: f32,
    gate: VoiceGateFilter,
    eq: ThreeBandEq,
    speaking: bool,
    last_voice_at: Option<Instant>,
}

impl RnnoiseVadProcessor {
    pub fn new() -> Self {
        let sr = VOICE_SAMPLE_RATE as f32;
        Self {
            state: DenoiseState::new(),
            input_accum: Vec::with_capacity(RNNOISE_FRAME_SIZE * 2),
            prev_dry_frame: [0.0; RNNOISE_FRAME_SIZE],
            dry_mix_env: 0.0,
            dry_attack_coeff: 1.0 - (-1.0 / (0.005 * sr)).exp(),
            dry_release_coeff: 1.0 - (-1.0 / (0.040 * sr)).exp(),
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

    pub fn reset_speaking(&mut self) {
        self.speaking = false;
        self.last_voice_at = None;
        self.dry_mix_env = 0.0;
    }

    /// Processes a single 10 ms (480-sample) 48 kHz mono `f32` frame through:
    /// RNNoise (speech-gated wet/dry blend) -> hybrid Voice Gate -> 3-band RBJ biquad EQ -> `i16`,
    /// returning pre-input-gain PCM so post-AGC2 can run before final `input_gain_pct`.
    pub fn process_single_frame_pre_gain(
        &mut self,
        curr_dry_in: &[f32; RNNOISE_FRAME_SIZE],
        cfg: VoiceDspConfig,
    ) -> ([i16; RNNOISE_FRAME_SIZE], bool) {
        let cfg = cfg.sanitized();
        let mut curr_dry = [0.0f32; RNNOISE_FRAME_SIZE];
        let mut in_scaled = [0.0f32; RNNOISE_FRAME_SIZE];
        for (i, &s) in curr_dry_in.iter().enumerate() {
            let clean = if s.is_finite() {
                s.clamp(-1.0, 1.0)
            } else {
                0.0
            };
            curr_dry[i] = clean;
            in_scaled[i] = clean * 32_767.0;
        }

        let mut denoised_scaled = [0.0f32; RNNOISE_FRAME_SIZE];
        let vad_prob = self.state.process_frame(&mut denoised_scaled, &in_scaled);

        // `nnnoiseless::DenoiseState::process_frame` outputs overlap-add aligned with `prev_dry_frame`
        // (1 frame = 10 ms delay). During pauses (`vad_prob < 0.35`), smoothly suppress the raw dry
        // mix to 0.0 so background noise never leaks past wet/dry blending.
        let mut work = [0.0f32; RNNOISE_FRAME_SIZE];
        if !cfg.noise_suppression || cfg.ns_strength_pct == 0 {
            self.dry_mix_env = 0.0;
            work = curr_dry;
        } else if cfg.ns_strength_pct >= 100 {
            self.dry_mix_env = 0.0;
            for (dst, &s) in work.iter_mut().zip(denoised_scaled.iter()) {
                *dst = if s.is_finite() {
                    (s / 32_767.0).clamp(-1.0, 1.0)
                } else {
                    0.0
                };
            }
        } else {
            let user_dry = 1.0 - f32::from(cfg.ns_strength_pct) / 100.0;
            let target_dry = if vad_prob >= 0.35 { user_dry } else { 0.0 };
            let env_coeff = if target_dry > self.dry_mix_env {
                self.dry_attack_coeff
            } else {
                self.dry_release_coeff
            };
            for (i, &s) in denoised_scaled.iter().enumerate() {
                self.dry_mix_env += (target_dry - self.dry_mix_env) * env_coeff;
                if self.dry_mix_env < 1e-4 && target_dry == 0.0 {
                    self.dry_mix_env = 0.0;
                }
                let wet = if s.is_finite() {
                    (s / 32_767.0).clamp(-1.0, 1.0)
                } else {
                    0.0
                };
                let dry_mix = self.dry_mix_env.clamp(0.0, 1.0);
                let wet_mix = 1.0 - dry_mix;
                work[i] = (self.prev_dry_frame[i] * dry_mix + wet * wet_mix).clamp(-1.0, 1.0);
            }
        }
        self.prev_dry_frame = curr_dry;

        let mut post_ns_rms_acc = 0.0f32;
        for &s in &work {
            post_ns_rms_acc += s * s;
        }
        let post_ns_rms = (post_ns_rms_acc / RNNOISE_FRAME_SIZE as f32).sqrt();

        let gate_vad = if cfg.noise_suppression && cfg.ns_strength_pct > 0 {
            Some(vad_prob)
        } else {
            None
        };
        self.gate
            .process_frame(&mut work, post_ns_rms, cfg.voice_gate_pct, gate_vad);
        self.eq
            .process_frame(&mut work, cfg.eq_low_db, cfg.eq_mid_db, cfg.eq_high_db);

        let input_gain = volume_pct_to_gain(cfg.input_gain_pct);
        if cfg.input_gain_pct == 0 {
            work.fill(0.0);
        }

        // Speech detected when RNNoise neural VAD >= 0.55 AND post-NS signal exceeds floor,
        // suppressed while Voice Gate is actively closed or microphone input gain is 0%.
        let gate_blocks = cfg.voice_gate_pct > 0 && !self.gate.is_open && self.gate.gain < 0.05;
        let effective_rms = post_ns_rms * input_gain;
        let frame_has_speech = cfg.input_gain_pct > 0
            && !gate_blocks
            && ((vad_prob >= 0.55 && effective_rms >= 0.008) || effective_rms >= 0.045);
        let now = Instant::now();
        if frame_has_speech {
            self.speaking = true;
            self.last_voice_at = Some(now);
        } else if cfg.input_gain_pct == 0 {
            self.reset_speaking();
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
        (frame_i16, self.speaking)
    }

    /// Processes a single 10 ms (480-sample) 48 kHz mono `f32` frame through:
    /// RNNoise (speech-gated wet/dry blend) -> hybrid Voice Gate -> 3-band RBJ biquad EQ -> manual gain -> `i16`.
    pub fn process_single_frame_with_dsp(
        &mut self,
        curr_dry_in: &[f32; RNNOISE_FRAME_SIZE],
        cfg: VoiceDspConfig,
    ) -> ([i16; RNNOISE_FRAME_SIZE], bool) {
        let (mut frame_i16, speaking) = self.process_single_frame_pre_gain(curr_dry_in, cfg);
        apply_input_gain_to_i16_frame(&mut frame_i16, cfg.input_gain_pct);
        (frame_i16, speaking)
    }

    /// Feeds 48 kHz mono normalized `f32` (`-1.0..=1.0`) samples through:
    /// RNNoise (phase-aligned wet/dry blend) -> smooth Voice Gate -> 3-band RBJ biquad EQ -> `i16`.
    pub fn process_samples_with_dsp(
        &mut self,
        mono_f32: &[f32],
        cfg: VoiceDspConfig,
    ) -> (Vec<[i16; RNNOISE_FRAME_SIZE]>, bool) {
        self.input_accum.extend_from_slice(mono_f32);
        let mut out_frames = Vec::new();
        let mut scratch = [0.0f32; RNNOISE_FRAME_SIZE];

        while self.input_accum.len() >= RNNOISE_FRAME_SIZE {
            scratch.copy_from_slice(&self.input_accum[..RNNOISE_FRAME_SIZE]);
            self.input_accum.drain(..RNNOISE_FRAME_SIZE);
            let (frame_i16, _) = self.process_single_frame_with_dsp(&scratch, cfg);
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
        let clamped = if gain.is_finite() {
            gain.clamp(0.0, 2.0)
        } else {
            1.0
        };
        let mut guard = self.inner.lock();
        if (clamped - 1.0).abs() <= f32::EPSILON {
            guard.volumes.remove(identity);
        } else {
            guard.volumes.insert(identity.to_string(), clamped);
        }
    }

    pub fn seed_participant_volumes(&self, volumes_pct: &std::collections::BTreeMap<String, u8>) {
        let mut guard = self.inner.lock();
        guard.volumes.clear();
        for (identity, &pct) in volumes_pct {
            let trimmed = identity.trim();
            if trimmed.is_empty() {
                continue;
            }
            let clamped_pct = pct.min(MAX_VOLUME_PCT);
            if clamped_pct != DEFAULT_INPUT_GAIN_PCT {
                guard
                    .volumes
                    .insert(trimmed.to_string(), volume_pct_to_gain(clamped_pct));
            }
        }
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
            let mut active_tracks = 0usize;
            for tq in queues.values_mut() {
                if let Some(sample) = tq.samples.pop_front() {
                    let gain = volumes.get(&tq.identity).copied().unwrap_or(1.0);
                    if gain.is_finite() && gain > 0.0 {
                        sum += apply_gain_soft_limit(sample, gain);
                        active_tracks += 1;
                    }
                }
            }
            // Single-track pass-through stays clean at 100% (soft limiting already ran per-track >100%);
            // multi-track sums engage soft limiting smoothly above 0.85 to prevent harsh bus clipping.
            let limited = match active_tracks {
                0 => 0.0,
                1 => clamp_audio_sample(sum),
                _ => soft_limit_sample(sum),
            };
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

/// Allocation-free linear resampler writing 48 kHz mono samples into `out` (reusing buffers).
pub fn resample_interleaved_to_48k_mono_into(
    input: &[f32],
    channels: usize,
    src_rate: u32,
    downmix_scratch: &mut Vec<f32>,
    out: &mut Vec<f32>,
) {
    out.clear();
    if input.is_empty() || channels == 0 || src_rate == 0 {
        return;
    }
    let src_frames = input.len() / channels;
    if src_frames == 0 {
        return;
    }
    let inv_ch = 1.0 / (channels as f32);
    if src_rate == VOICE_SAMPLE_RATE {
        out.reserve(src_frames);
        for f in 0..src_frames {
            let mut sum = 0.0f32;
            for c in 0..channels {
                sum += input[f * channels + c];
            }
            out.push(sum * inv_ch);
        }
        return;
    }

    downmix_scratch.clear();
    downmix_scratch.reserve(src_frames);
    for f in 0..src_frames {
        let mut sum = 0.0f32;
        for c in 0..channels {
            sum += input[f * channels + c];
        }
        downmix_scratch.push(sum * inv_ch);
    }

    let ratio = (VOICE_SAMPLE_RATE as f64) / (src_rate as f64);
    let dst_len = ((downmix_scratch.len() as f64) * ratio).round().max(1.0) as usize;
    out.reserve(dst_len);
    let last_idx = downmix_scratch.len() - 1;
    for i in 0..dst_len {
        let pos = (i as f64) / ratio;
        let idx = (pos.floor() as usize).min(last_idx);
        let next = (idx + 1).min(last_idx);
        let frac = (pos - idx as f64) as f32;
        out.push(downmix_scratch[idx] * (1.0 - frac) + downmix_scratch[next] * frac);
    }
}

/// Converts interleaved `i16` samples into normalized `[-1.0, 1.0]` `f32` samples in `out`.
pub fn convert_i16_slice_to_f32(input: &[i16], out: &mut Vec<f32>) {
    out.clear();
    out.reserve(input.len());
    out.extend(input.iter().map(|&s| f32::from(s) / 32_768.0));
}

/// Converts unsigned `u16` PCM samples (`32_768` = center) into normalized `[-1.0, 1.0]` `f32`.
pub fn convert_u16_slice_to_f32(input: &[u16], out: &mut Vec<f32>) {
    out.clear();
    out.reserve(input.len());
    out.extend(input.iter().map(|&s| (f32::from(s) - 32_768.0) / 32_768.0));
}

/// Converts signed `i32` PCM samples into normalized `[-1.0, 1.0]` `f32`.
pub fn convert_i32_slice_to_f32(input: &[i32], out: &mut Vec<f32>) {
    out.clear();
    out.reserve(input.len());
    out.extend(
        input
            .iter()
            .map(|&s| (f64::from(s) / 2_147_483_648.0) as f32),
    );
}

#[inline]
fn clamp_audio_sample(s: f32) -> f32 {
    if s.is_finite() {
        s.clamp(-1.0, 1.0)
    } else {
        0.0
    }
}

/// Writes normalized `f32` samples into `i16` PCM destination slice.
pub fn write_f32_to_i16_slice(src: &[f32], dst: &mut [i16]) {
    for (d, &s) in dst.iter_mut().zip(src.iter()) {
        let clamped = clamp_audio_sample(s);
        *d = (clamped * 32_767.0).round().clamp(-32_768.0, 32_767.0) as i16;
    }
}

/// Writes normalized `f32` samples into unsigned `u16` PCM destination slice.
pub fn write_f32_to_u16_slice(src: &[f32], dst: &mut [u16]) {
    for (d, &s) in dst.iter_mut().zip(src.iter()) {
        let clamped = clamp_audio_sample(s);
        *d = ((clamped * 32_767.0) + 32_768.0)
            .round()
            .clamp(0.0, 65_535.0) as u16;
    }
}

/// Writes normalized `f32` samples into signed `i32` PCM destination slice.
pub fn write_f32_to_i32_slice(src: &[f32], dst: &mut [i32]) {
    for (d, &s) in dst.iter_mut().zip(src.iter()) {
        let clamped = clamp_audio_sample(s);
        *d = (f64::from(clamped) * 2_147_483_647.0)
            .round()
            .clamp(-2_147_483_648.0, 2_147_483_647.0) as i32;
    }
}

fn fill_mixer_interleaved_at_rate(
    mixer: &ParticipantAudioMixer,
    out_f32: &mut [f32],
    channels: usize,
    dst_rate: u32,
    src_mono_scratch: &mut Vec<f32>,
    reverse_ring: Option<&ApmReverseRingBuffer>,
) {
    if channels == 0 || dst_rate == 0 || out_f32.is_empty() {
        out_f32.fill(0.0);
        return;
    }
    if dst_rate == VOICE_SAMPLE_RATE {
        mixer.mix_into_interleaved(out_f32, channels);
        if let Some(ring) = reverse_ring {
            ring.push_strided_f32(out_f32, channels);
        }
        return;
    }

    let dst_frames = out_f32.len() / channels;
    if dst_frames == 0 {
        out_f32.fill(0.0);
        return;
    }
    let ratio = f64::from(VOICE_SAMPLE_RATE) / f64::from(dst_rate);
    let src_frames = ((dst_frames as f64) * ratio).round().max(1.0) as usize;
    src_mono_scratch.resize(src_frames, 0.0);
    mixer.mix_into_interleaved(&mut src_mono_scratch[..src_frames], 1);
    if let Some(ring) = reverse_ring {
        ring.push_strided_f32(&src_mono_scratch[..src_frames], 1);
    }

    let last_idx = src_frames - 1;
    for f in 0..dst_frames {
        let pos = (f as f64) * ratio;
        let idx = (pos.floor() as usize).min(last_idx);
        let next = (idx + 1).min(last_idx);
        let frac = (pos - idx as f64) as f32;
        let sample = src_mono_scratch[idx] * (1.0 - frac) + src_mono_scratch[next] * frac;
        let base = f * channels;
        for ch in 0..channels {
            out_f32[base + ch] = sample;
        }
    }
}

fn resolve_output_device(
    host: &cpal::Host,
    device_name: Option<&str>,
    allow_default_fallback: bool,
) -> Result<cpal::Device, String> {
    let target = device_name.map(str::trim).filter(|s| !s.is_empty());
    if let Some(target_name) = target {
        if let Ok(mut devs) = host.output_devices()
            && let Some(matched) = devs.find(|d| {
                d.description()
                    .ok()
                    .is_some_and(|desc| desc.name() == target_name)
            })
        {
            return Ok(matched);
        }
        if !allow_default_fallback {
            return Err(format!("Устройство вывода «{target_name}» не найдено"));
        }
        tracing::warn!(
            requested_output = target_name,
            "Saved output device not found; falling back to default output device"
        );
    }
    host.default_output_device()
        .ok_or_else(|| "Не найдено устройство вывода звука".to_string())
}

/// Classifies `cpal` stream callback errors: transient buffer xruns, thread-priority notices,
/// and backend auto-reroutes leave the stream operational and do not warrant teardown/fallback.
pub fn is_recoverable_cpal_stream_failure(kind: cpal::ErrorKind) -> bool {
    !matches!(
        kind,
        cpal::ErrorKind::Xrun | cpal::ErrorKind::RealtimeDenied | cpal::ErrorKind::DeviceChanged
    )
}

fn device_display_name(device: &cpal::Device, fallback_label: &str) -> String {
    device
        .description()
        .ok()
        .map(|d| d.name().to_string())
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| fallback_label.to_string())
}

fn build_output_stream_for_device<F>(
    device: &cpal::Device,
    sample_format: SampleFormat,
    stream_cfg: cpal::StreamConfig,
    mut fill_f32: F,
    on_error: Arc<dyn Fn(cpal::Error) + Send + Sync>,
) -> Result<cpal::Stream, String>
where
    F: FnMut(&mut [f32]) + Send + 'static,
{
    match sample_format {
        SampleFormat::F32 => {
            let err_cb = Arc::clone(&on_error);
            device
                .build_output_stream(
                    stream_cfg,
                    move |data: &mut [f32], _| fill_f32(data),
                    move |err| {
                        tracing::warn!(%err, kind = ?err.kind(), "cpal f32 output stream error");
                        err_cb(err);
                    },
                    None,
                )
                .map_err(|e| format!("Не удалось открыть аудиовыход (f32): {e}"))
        }
        SampleFormat::I16 => {
            let mut f32_scratch = Vec::<f32>::with_capacity(4_096);
            let err_cb = Arc::clone(&on_error);
            device
                .build_output_stream(
                    stream_cfg,
                    move |data: &mut [i16], _| {
                        f32_scratch.resize(data.len(), 0.0);
                        fill_f32(&mut f32_scratch[..data.len()]);
                        write_f32_to_i16_slice(&f32_scratch[..data.len()], data);
                    },
                    move |err| {
                        tracing::warn!(%err, kind = ?err.kind(), "cpal i16 output stream error");
                        err_cb(err);
                    },
                    None,
                )
                .map_err(|e| format!("Не удалось открыть аудиовыход (i16): {e}"))
        }
        SampleFormat::U16 => {
            let mut f32_scratch = Vec::<f32>::with_capacity(4_096);
            let err_cb = Arc::clone(&on_error);
            device
                .build_output_stream(
                    stream_cfg,
                    move |data: &mut [u16], _| {
                        f32_scratch.resize(data.len(), 0.0);
                        fill_f32(&mut f32_scratch[..data.len()]);
                        write_f32_to_u16_slice(&f32_scratch[..data.len()], data);
                    },
                    move |err| {
                        tracing::warn!(%err, kind = ?err.kind(), "cpal u16 output stream error");
                        err_cb(err);
                    },
                    None,
                )
                .map_err(|e| format!("Не удалось открыть аудиовыход (u16): {e}"))
        }
        SampleFormat::I32 => {
            let mut f32_scratch = Vec::<f32>::with_capacity(4_096);
            let err_cb = Arc::clone(&on_error);
            device
                .build_output_stream(
                    stream_cfg,
                    move |data: &mut [i32], _| {
                        f32_scratch.resize(data.len(), 0.0);
                        fill_f32(&mut f32_scratch[..data.len()]);
                        write_f32_to_i32_slice(&f32_scratch[..data.len()], data);
                    },
                    move |err| {
                        tracing::warn!(%err, kind = ?err.kind(), "cpal i32 output stream error");
                        err_cb(err);
                    },
                    None,
                )
                .map_err(|e| format!("Не удалось открыть аудиовыход (i32): {e}"))
        }
        other => Err(format!("Неподдерживаемый формат аудиовыхода: {other:?}")),
    }
}

/// Verifies that the requested output device exists and can actually open a playback stream.
pub fn validate_cpal_output_device(
    device_name: Option<&str>,
    allow_default_fallback: bool,
) -> Result<(), String> {
    let host = cpal::default_host();
    let device = resolve_output_device(&host, device_name, allow_default_fallback)?;
    let default_cfg = device
        .default_output_config()
        .map_err(|e| format!("Не удалось получить конфигурацию аудиовыхода: {e}"))?;
    let sample_format = default_cfg.sample_format();
    let stream_cfg = cpal::StreamConfig {
        channels: default_cfg.channels(),
        sample_rate: default_cfg.sample_rate().max(8_000),
        buffer_size: cpal::BufferSize::Default,
    };
    let stream = build_output_stream_for_device(
        &device,
        sample_format,
        stream_cfg,
        |data| data.fill(0.0),
        Arc::new(|_| {}),
    )?;
    drop(stream);
    Ok(())
}

/// Manages active `cpal` speaker playback stream reading from `ParticipantAudioMixer`,
/// pushing mixed 48 kHz mono reference frames lock-free into `reverse_ring` for WebRTC AEC3,
/// and notifying `on_error` on backend/device disconnects.
pub fn spawn_cpal_output_stream_with_error_cb<E>(
    device_name: Option<&str>,
    mixer: ParticipantAudioMixer,
    allow_default_fallback: bool,
    reverse_ring: Option<Arc<ApmReverseRingBuffer>>,
    on_error: E,
) -> Result<(cpal::Stream, String), String>
where
    E: Fn(cpal::Error) + Send + Sync + 'static,
{
    let host = cpal::default_host();
    let device = resolve_output_device(&host, device_name, allow_default_fallback)?;
    let resolved_name = device_display_name(&device, "системное устройство вывода");

    let default_cfg = device
        .default_output_config()
        .map_err(|e| format!("Не удалось получить конфигурацию аудиовыхода: {e}"))?;
    let sample_format = default_cfg.sample_format();
    let channels = usize::from(default_cfg.channels()).max(1);
    let dst_rate = default_cfg.sample_rate().max(8_000);
    let stream_cfg = cpal::StreamConfig {
        channels: default_cfg.channels(),
        sample_rate: dst_rate,
        buffer_size: cpal::BufferSize::Default,
    };

    let mut mono_scratch = Vec::<f32>::with_capacity(4_096);
    let build_res = build_output_stream_for_device(
        &device,
        sample_format,
        stream_cfg,
        move |data: &mut [f32]| {
            fill_mixer_interleaved_at_rate(
                &mixer,
                data,
                channels,
                dst_rate,
                &mut mono_scratch,
                reverse_ring.as_deref(),
            );
        },
        Arc::new(on_error),
    )?;
    build_res
        .play()
        .map_err(|e| format!("Не удалось запустить поток вывода: {e}"))?;
    Ok((build_res, resolved_name))
}

/// Manages active `cpal` speaker playback stream reading from `ParticipantAudioMixer`,
/// pushing mixed 48 kHz mono reference frames lock-free into `reverse_ring` for WebRTC AEC3.
#[allow(dead_code)]
pub fn spawn_cpal_output_stream(
    device_name: Option<&str>,
    mixer: ParticipantAudioMixer,
    allow_default_fallback: bool,
    reverse_ring: Option<Arc<ApmReverseRingBuffer>>,
) -> Result<cpal::Stream, String> {
    spawn_cpal_output_stream_with_error_cb(
        device_name,
        mixer,
        allow_default_fallback,
        reverse_ring,
        |_| {},
    )
    .map(|(stream, _)| stream)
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

/// Manages active `cpal` microphone capture stream emitting 10 ms (480-sample) 48 kHz mono
/// `i16` frames without performing locks or heavy DSP inside the real-time audio callback,
/// and notifying `on_error` when the underlying capture stream stops or loses its device.
pub fn spawn_cpal_input_stream_with_error_cb<F, E>(
    device_name: Option<&str>,
    allow_default_fallback: bool,
    mut on_frame: F,
    on_error: E,
) -> Result<(cpal::Stream, String), String>
where
    F: FnMut([i16; RNNOISE_FRAME_SIZE]) + Send + 'static,
    E: Fn(cpal::Error) + Send + Sync + 'static,
{
    let host = cpal::default_host();
    let device = resolve_input_device(&host, device_name, allow_default_fallback)?;
    let resolved_name = device_display_name(&device, "системный микрофон");

    let default_cfg = device
        .default_input_config()
        .map_err(|e| format!("default_input_config failed: {e}"))?;
    let sample_format = default_cfg.sample_format();
    let channels = usize::from(default_cfg.channels()).max(1);
    let src_rate = default_cfg.sample_rate().max(8_000);
    let stream_cfg: cpal::StreamConfig = default_cfg.into();

    let mut downmix_scratch = Vec::<f32>::with_capacity(4_096);
    let mut mono_scratch = Vec::<f32>::with_capacity(4_096);
    let mut accum = [0i16; RNNOISE_FRAME_SIZE];
    let mut accum_len = 0usize;

    let mut process_f32 = move |data: &[f32]| {
        resample_interleaved_to_48k_mono_into(
            data,
            channels,
            src_rate,
            &mut downmix_scratch,
            &mut mono_scratch,
        );
        for &s in &mono_scratch {
            let clamped = clamp_audio_sample(s);
            accum[accum_len] = (clamped * 32_767.0).round().clamp(-32_768.0, 32_767.0) as i16;
            accum_len += 1;
            if accum_len == RNNOISE_FRAME_SIZE {
                on_frame(accum);
                accum_len = 0;
            }
        }
    };

    let err_arc: Arc<dyn Fn(cpal::Error) + Send + Sync> = Arc::new(on_error);
    let stream = match sample_format {
        SampleFormat::F32 => {
            let err_cb = Arc::clone(&err_arc);
            device.build_input_stream(
                stream_cfg,
                move |data: &[f32], _| process_f32(data),
                move |err| {
                    tracing::warn!(%err, kind = ?err.kind(), "cpal f32 input stream error");
                    err_cb(err);
                },
                None,
            )
        }
        SampleFormat::I16 => {
            let mut f32_scratch = Vec::<f32>::with_capacity(4_096);
            let err_cb = Arc::clone(&err_arc);
            device.build_input_stream(
                stream_cfg,
                move |data: &[i16], _| {
                    convert_i16_slice_to_f32(data, &mut f32_scratch);
                    process_f32(&f32_scratch);
                },
                move |err| {
                    tracing::warn!(%err, kind = ?err.kind(), "cpal i16 input stream error");
                    err_cb(err);
                },
                None,
            )
        }
        SampleFormat::U16 => {
            let mut f32_scratch = Vec::<f32>::with_capacity(4_096);
            let err_cb = Arc::clone(&err_arc);
            device.build_input_stream(
                stream_cfg,
                move |data: &[u16], _| {
                    convert_u16_slice_to_f32(data, &mut f32_scratch);
                    process_f32(&f32_scratch);
                },
                move |err| {
                    tracing::warn!(%err, kind = ?err.kind(), "cpal u16 input stream error");
                    err_cb(err);
                },
                None,
            )
        }
        SampleFormat::I32 => {
            let mut f32_scratch = Vec::<f32>::with_capacity(4_096);
            let err_cb = Arc::clone(&err_arc);
            device.build_input_stream(
                stream_cfg,
                move |data: &[i32], _| {
                    convert_i32_slice_to_f32(data, &mut f32_scratch);
                    process_f32(&f32_scratch);
                },
                move |err| {
                    tracing::warn!(%err, kind = ?err.kind(), "cpal i32 input stream error");
                    err_cb(err);
                },
                None,
            )
        }
        other => {
            return Err(format!("Неподдерживаемый формат микрофона cpal: {other:?}"));
        }
    }
    .map_err(|e| format!("build_input_stream failed: {e}"))?;
    stream
        .play()
        .map_err(|e| format!("input stream play failed: {e}"))?;
    Ok((stream, resolved_name))
}

/// Manages active `cpal` microphone capture stream emitting 10 ms (480-sample) 48 kHz mono
/// `i16` frames without performing locks or heavy DSP inside the real-time audio callback.
#[allow(dead_code)]
pub fn spawn_cpal_input_stream<F>(
    device_name: Option<&str>,
    allow_default_fallback: bool,
    on_frame: F,
) -> Result<cpal::Stream, String>
where
    F: FnMut([i16; RNNOISE_FRAME_SIZE]) + Send + 'static,
{
    spawn_cpal_input_stream_with_error_cb(device_name, allow_default_fallback, on_frame, |_| {})
        .map(|(stream, _)| stream)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CallToneKind {
    IncomingRing,
    OutgoingRingback,
}

#[inline]
fn raised_cosine_window(t: f64, dur: f64, attack: f64, release: f64) -> f64 {
    if t < 0.0 || t >= dur || dur <= 0.0 {
        return 0.0;
    }
    let att = if attack > 0.0 && t < attack {
        0.5 * (1.0 - (std::f64::consts::PI * (t / attack)).cos())
    } else {
        1.0
    };
    let rem = dur - t;
    let rel = if release > 0.0 && rem < release {
        0.5 * (1.0 - (std::f64::consts::PI * (rem / release)).cos())
    } else {
        1.0
    };
    att * rel
}

/// Synthesizes one mono float sample in `[-0.25, 0.25]` for incoming call ringtones or soft
/// outgoing call ringback pulses with click-free raised-cosine envelopes.
pub fn synthesize_call_tone_sample(kind: CallToneKind, t_secs: f64) -> f32 {
    if !t_secs.is_finite() || t_secs < 0.0 {
        return 0.0;
    }
    match kind {
        CallToneKind::IncomingRing => {
            let cycle = t_secs.rem_euclid(3.2);
            if cycle < 0.42 {
                let env = raised_cosine_window(cycle, 0.42, 0.025, 0.040) * (-3.4 * cycle).exp();
                let sig = 0.55 * (TAU * 523.25 * cycle).sin()
                    + 0.35 * (TAU * 659.25 * cycle).sin()
                    + 0.10 * (TAU * 1046.50 * cycle).sin();
                ((sig * env * 0.18) as f32).clamp(-0.25, 0.25)
            } else if (0.50..1.05).contains(&cycle) {
                let local = cycle - 0.50;
                let env = raised_cosine_window(local, 0.55, 0.025, 0.045) * (-3.1 * local).exp();
                let sig = 0.55 * (TAU * 659.25 * local).sin()
                    + 0.35 * (TAU * 783.99 * local).sin()
                    + 0.10 * (TAU * 1318.51 * local).sin();
                ((sig * env * 0.18) as f32).clamp(-0.25, 0.25)
            } else {
                0.0
            }
        }
        CallToneKind::OutgoingRingback => {
            let cycle = t_secs.rem_euclid(4.0);
            if cycle < 1.0 {
                let env = raised_cosine_window(cycle, 1.0, 0.035, 0.060);
                let sig = 0.88 * (TAU * 425.0 * cycle).sin() + 0.12 * (TAU * 850.0 * cycle).sin();
                ((sig * env * 0.11) as f32).clamp(-0.20, 0.20)
            } else {
                0.0
            }
        }
    }
}

struct ActiveToneHandle {
    kind: CallToneKind,
    output_device: Option<String>,
    stop_flag: Arc<AtomicBool>,
    stop_tx: Option<mpsc::Sender<()>>,
}

/// Non-blocking call ringtone & outgoing ringback player using `cpal` on a background thread.
/// Calling [`Self::stop`] or [`Self::sync`] from the UI thread never blocks on audio device teardown.
pub struct CallTonePlayer {
    active: Mutex<Option<ActiveToneHandle>>,
}

impl CallTonePlayer {
    pub fn new() -> Self {
        Self {
            active: Mutex::new(None),
        }
    }

    pub fn stop(&self) {
        let mut guard = self.active.lock();
        if let Some(mut handle) = guard.take() {
            handle.stop_flag.store(true, Ordering::SeqCst);
            if let Some(tx) = handle.stop_tx.take() {
                let _ = tx.send(());
            }
        }
    }

    pub fn sync(&self, desired: Option<CallToneKind>, output_device: Option<&str>) {
        let normalized_out = output_device
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);

        let Some(kind) = desired else {
            self.stop();
            return;
        };

        let mut guard = self.active.lock();
        if let Some(ref cur) = *guard
            && cur.kind == kind
            && cur.output_device == normalized_out
            && !cur.stop_flag.load(Ordering::Relaxed)
        {
            return;
        }
        if let Some(mut prev) = guard.take() {
            prev.stop_flag.store(true, Ordering::SeqCst);
            if let Some(tx) = prev.stop_tx.take() {
                let _ = tx.send(());
            }
        }

        let stop_flag = Arc::new(AtomicBool::new(false));
        let stop_flag_cb = stop_flag.clone();
        let stop_flag_handle = stop_flag.clone();
        let (stop_tx, stop_rx) = mpsc::channel::<()>();
        let out_for_thread = normalized_out.clone();

        let spawned = std::thread::Builder::new()
            .name("astra-call-tone".into())
            .spawn(move || {
                let res = (|| -> Result<cpal::Stream, String> {
                    let host = cpal::default_host();
                    let device = resolve_output_device(&host, out_for_thread.as_deref(), true)?;
                    let default_cfg = device
                        .default_output_config()
                        .map_err(|e| format!("call tone default_output_config failed: {e}"))?;
                    let sample_format = default_cfg.sample_format();
                    let channels = usize::from(default_cfg.channels()).max(1);
                    let dst_rate = default_cfg.sample_rate().max(8_000);
                    let stream_cfg = cpal::StreamConfig {
                        channels: default_cfg.channels(),
                        sample_rate: dst_rate,
                        buffer_size: cpal::BufferSize::Default,
                    };
                    let mut sample_idx: u64 = 0;
                    let stream = build_output_stream_for_device(
                        &device,
                        sample_format,
                        stream_cfg,
                        move |out: &mut [f32]| {
                            if stop_flag_cb.load(Ordering::Acquire) {
                                out.fill(0.0);
                                return;
                            }
                            let frames = out.len() / channels;
                            for f in 0..frames {
                                let t_secs = (sample_idx as f64) / f64::from(dst_rate);
                                let s = synthesize_call_tone_sample(kind, t_secs);
                                sample_idx = sample_idx.wrapping_add(1);
                                let base = f * channels;
                                for ch in 0..channels {
                                    out[base + ch] = s;
                                }
                            }
                        },
                        Arc::new(|_| {}),
                    )?;
                    stream
                        .play()
                        .map_err(|e| format!("call tone play failed: {e}"))?;
                    Ok(stream)
                })();

                match res {
                    Ok(stream) => {
                        while !stop_flag.load(Ordering::Relaxed) {
                            match stop_rx.recv_timeout(Duration::from_millis(60)) {
                                Ok(()) | Err(mpsc::RecvTimeoutError::Disconnected) => break,
                                Err(mpsc::RecvTimeoutError::Timeout) => {}
                            }
                        }
                        drop(stream);
                    }
                    Err(err) => {
                        tracing::debug!(%err, "Call tone playback unavailable");
                        stop_flag.store(true, Ordering::SeqCst);
                    }
                }
            });

        if spawned.is_ok() {
            *guard = Some(ActiveToneHandle {
                kind,
                output_device: normalized_out,
                stop_flag: stop_flag_handle,
                stop_tx: Some(stop_tx),
            });
        }
    }
}

impl Default for CallTonePlayer {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for CallTonePlayer {
    fn drop(&mut self) {
        self.stop();
    }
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
            input_gain_pct: 255,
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
                input_gain_pct: 200,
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
            input_gain_pct: 145,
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
            input_gain_pct: 100,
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
            input_gain_pct: 100,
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
        // Multi-formant speech-like waveform that triggers RNNoise speech VAD (> 0.35),
        // mixed with deterministic broadband noise.
        let mut seed = 0x1357_2468u32;
        let noisy_speech: Vec<f32> = (0..RNNOISE_FRAME_SIZE * 14)
            .map(|i| {
                seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                let noise = ((seed >> 16) as f32 / 32_767.5 - 1.0) * 0.045;
                let t = (i as f32) / 48_000.0;
                let env = 0.55 + 0.45 * (std::f32::consts::TAU * 3.8 * t).sin();
                let tonal = 0.20 * (std::f32::consts::TAU * 220.0 * t).sin()
                    + 0.16 * (std::f32::consts::TAU * 540.0 * t).sin()
                    + 0.11 * (std::f32::consts::TAU * 1_280.0 * t).sin()
                    + 0.06 * (std::f32::consts::TAU * 2_450.0 * t).sin();
                (tonal * env + noise).clamp(-0.95, 0.95)
            })
            .collect();

        let mut proc_off = RnnoiseVadProcessor::new();
        let (frames_off, _) = proc_off.process_samples_with_dsp(
            &noisy_speech,
            VoiceDspConfig {
                noise_suppression: false,
                ns_strength_pct: 85,
                voice_gate_pct: 0,
                ..VoiceDspConfig::default()
            },
        );

        let mut proc_zero = RnnoiseVadProcessor::new();
        let (frames_zero, _) = proc_zero.process_samples_with_dsp(
            &noisy_speech,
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
            &noisy_speech,
            VoiceDspConfig {
                noise_suppression: true,
                ns_strength_pct: 50,
                voice_gate_pct: 0,
                ..VoiceDspConfig::default()
            },
        );

        let mut proc_full = RnnoiseVadProcessor::new();
        let (frames_full, _) = proc_full.process_samples_with_dsp(
            &noisy_speech,
            VoiceDspConfig {
                noise_suppression: true,
                ns_strength_pct: 100,
                voice_gate_pct: 0,
                ..VoiceDspConfig::default()
            },
        );

        let tail_idx = frames_half.len() - 1;
        assert_ne!(frames_half[tail_idx], frames_off[tail_idx - 1]);
        assert_ne!(frames_half[tail_idx], frames_full[tail_idx]);

        // During post-speech pause (vad_prob < 0.35), 50% NS must decay dry_mix_env to 0 and match
        // 100% NS with zero raw dry noise bleed.
        let mut noise_seed = 0xCAFE_BABEu32;
        let pure_noise: Vec<f32> = (0..RNNOISE_FRAME_SIZE * 100)
            .map(|_| {
                noise_seed = noise_seed
                    .wrapping_mul(1_664_525)
                    .wrapping_add(1_013_904_223);
                ((noise_seed >> 16) as f32 / 32_767.5 - 1.0) * 0.045
            })
            .collect();
        let raw_noise_rms = {
            let sum: f64 = pure_noise
                .iter()
                .map(|&s| f64::from(s) * f64::from(s))
                .sum();
            (sum / pure_noise.len() as f64).sqrt() as f32
        };
        let (pause_half_frames, _) = proc_half.process_samples_with_dsp(
            &pure_noise,
            VoiceDspConfig {
                noise_suppression: true,
                ns_strength_pct: 50,
                voice_gate_pct: 0,
                ..VoiceDspConfig::default()
            },
        );
        let (pause_full_frames, _) = proc_full.process_samples_with_dsp(
            &pure_noise,
            VoiceDspConfig {
                noise_suppression: true,
                ns_strength_pct: 100,
                voice_gate_pct: 0,
                ..VoiceDspConfig::default()
            },
        );
        assert_eq!(
            pause_half_frames[70..],
            pause_full_frames[70..],
            "during pauses (vad_prob < 0.35), 50% NS must decay dry_mix_env to 0 and match 100% NS with zero raw dry bleed"
        );
        let noise_tail: Vec<i16> = pause_half_frames[70..].iter().flatten().copied().collect();
        let noise_tail_rms = rms_i16(&noise_tail);
        assert!(
            noise_tail_rms < raw_noise_rms * 0.15,
            "pure noise pause with ns_strength_pct=50 leaked raw dry noise: raw_rms={raw_noise_rms:.5}, out_rms={noise_tail_rms:.5}"
        );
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
                input_gain_pct: 100,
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
            input_gain_pct: 255,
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
            input_gain_pct: 100,
        };
        let (frames_clean, _) = proc.process_samples_with_dsp(&clean, recovery_cfg);
        assert_eq!(frames_clean.len(), 4);
        let recovery_rms = rms_i16(&frames_clean[3]);
        assert!(
            recovery_rms > 0.05 && recovery_rms <= 1.0,
            "recovery RMS={recovery_rms}"
        );
    }

    #[test]
    fn cpal_sample_format_conversions_roundtrip_and_clamp() {
        let mut f32_buf = Vec::new();
        convert_i16_slice_to_f32(&[i16::MIN, 0, i16::MAX], &mut f32_buf);
        assert!((f32_buf[0] - (-1.0)).abs() < 1e-4);
        assert_eq!(f32_buf[1], 0.0);
        assert!((f32_buf[2] - 1.0).abs() < 1e-4);

        let mut i16_out = [0i16; 4];
        write_f32_to_i16_slice(&[-1.5, 0.0, 1.5, f32::NAN], &mut i16_out);
        assert_eq!(i16_out, [-32_767, 0, 32_767, 0]);

        convert_u16_slice_to_f32(&[0, 32_768, 65_535], &mut f32_buf);
        assert!((f32_buf[0] - (-1.0)).abs() < 1e-4);
        assert_eq!(f32_buf[1], 0.0);
        assert!((f32_buf[2] - 1.0).abs() < 1e-4);

        let mut u16_out = [0u16; 3];
        write_f32_to_u16_slice(&[-1.0, 0.0, 1.0], &mut u16_out);
        assert_eq!(u16_out, [1, 32_768, 65_535]);

        convert_i32_slice_to_f32(&[i32::MIN, 0, i32::MAX], &mut f32_buf);
        assert!((f32_buf[0] - (-1.0)).abs() < 1e-6);
        assert_eq!(f32_buf[1], 0.0);
        assert!((f32_buf[2] - 1.0).abs() < 1e-6);

        let mut i32_out = [0i32; 3];
        write_f32_to_i32_slice(&[-1.0, 0.0, 1.0], &mut i32_out);
        assert_eq!(i32_out, [-2_147_483_647, 0, i32::MAX]);
    }

    #[test]
    fn synthesize_call_tone_produces_bounded_enveloped_waveforms_and_silence_windows() {
        for kind in [CallToneKind::IncomingRing, CallToneKind::OutgoingRingback] {
            assert_eq!(synthesize_call_tone_sample(kind, -1.0), 0.0);
            assert_eq!(synthesize_call_tone_sample(kind, f64::NAN), 0.0);
            assert_eq!(synthesize_call_tone_sample(kind, 0.0), 0.0);

            let active_window: Vec<f32> = (0..4_800)
                .map(|i| synthesize_call_tone_sample(kind, 0.12 + f64::from(i) / 48_000.0))
                .collect();
            let max_abs = active_window.iter().map(|s| s.abs()).fold(0.0f32, f32::max);
            let sum_sq: f64 = active_window
                .iter()
                .map(|&s| f64::from(s) * f64::from(s))
                .sum();
            let rms = (sum_sq / active_window.len() as f64).sqrt();
            assert!(
                rms > 0.01 && max_abs <= 0.25,
                "kind={kind:?} rms={rms} max_abs={max_abs}"
            );

            // Quiet pause gap in the loop must be strictly silent (0.0)
            for t in [1.5, 2.5, 3.0] {
                assert_eq!(
                    synthesize_call_tone_sample(kind, t),
                    0.0,
                    "expected silence at t={t} for {kind:?}"
                );
            }
        }
    }

    #[test]
    fn cpal_stream_failure_classifier_ignores_xrun_and_flags_disconnects() {
        assert!(!is_recoverable_cpal_stream_failure(cpal::ErrorKind::Xrun));
        assert!(!is_recoverable_cpal_stream_failure(
            cpal::ErrorKind::RealtimeDenied
        ));
        assert!(!is_recoverable_cpal_stream_failure(
            cpal::ErrorKind::DeviceChanged
        ));

        assert!(is_recoverable_cpal_stream_failure(
            cpal::ErrorKind::DeviceNotAvailable
        ));
        assert!(is_recoverable_cpal_stream_failure(
            cpal::ErrorKind::StreamInvalidated
        ));
        assert!(is_recoverable_cpal_stream_failure(
            cpal::ErrorKind::BackendError
        ));
        assert!(is_recoverable_cpal_stream_failure(
            cpal::ErrorKind::DeviceBusy
        ));
    }

    #[test]
    fn apply_gain_soft_limit_handles_silence_unity_and_boost_bounds() {
        assert_eq!(volume_pct_to_gain(0), 0.0);
        assert_eq!(volume_pct_to_gain(100), 1.0);
        assert_eq!(volume_pct_to_gain(200), 2.0);
        assert_eq!(volume_pct_to_gain(255), 2.0);

        // 0% must produce strict silence regardless of input magnitude
        for s in [-1.0f32, -0.75, -0.1, 0.0, 0.1, 0.75, 1.0] {
            assert_eq!(apply_gain_soft_limit(s, 0.0), 0.0);
        }

        // 100% must pass normalized [-1.0, 1.0] through without limiter distortion
        for s in [-1.0f32, -0.95, -0.85, -0.5, 0.0, 0.5, 0.85, 0.95, 1.0] {
            assert_eq!(apply_gain_soft_limit(s, 1.0), s);
        }

        // 200% amplifies sub-knee signals linearly and keeps peaks softly bounded within [-1.0, 1.0]
        assert!((apply_gain_soft_limit(0.25, 2.0) - 0.5).abs() < 1e-6);
        assert!((apply_gain_soft_limit(-0.25, 2.0) - (-0.5)).abs() < 1e-6);
        let peak_pos = apply_gain_soft_limit(1.0, 2.0);
        let peak_neg = apply_gain_soft_limit(-1.0, 2.0);
        assert!(peak_pos > 0.95 && peak_pos <= 1.0, "peak_pos={peak_pos}");
        assert!((peak_pos + peak_neg).abs() < 1e-6);

        // Monotonic across knee up to max boost
        let mut prev = -1.1f32;
        for step in -100..=100 {
            let x = step as f32 / 100.0;
            let y = apply_gain_soft_limit(x, 2.0);
            assert!((-1.0..=1.0).contains(&y), "out of bounds at x={x}: y={y}");
            assert!(y >= prev, "non-monotonic at x={x}: {y} < {prev}");
            prev = y;
        }

        // Non-finite samples/gains fail safe to 0.0
        assert_eq!(apply_gain_soft_limit(f32::NAN, 1.5), 0.0);
        assert_eq!(apply_gain_soft_limit(f32::INFINITY, 1.0), 0.0);
        assert_eq!(apply_gain_soft_limit(0.4, f32::NAN), 0.0);
    }

    #[test]
    fn rnnoise_capture_dsp_applies_input_gain_with_soft_limiter() {
        // 0% input gain -> exact digital silence and speaking=false
        let mut proc_mute = RnnoiseVadProcessor::new();
        let tone = sine_wave(440.0, 0.45, RNNOISE_FRAME_SIZE * 3);
        let mute_cfg = VoiceDspConfig {
            noise_suppression: false,
            ns_strength_pct: 0,
            voice_gate_pct: 0,
            echo_cancellation: false,
            auto_gain_control: false,
            eq_low_db: 0,
            eq_mid_db: 0,
            eq_high_db: 0,
            input_gain_pct: 0,
        };
        let (mute_frames, mute_speaking) = proc_mute.process_samples_with_dsp(&tone, mute_cfg);
        assert!(!mute_speaking);
        assert!(
            mute_frames
                .iter()
                .all(|frame| frame.iter().all(|&sample| sample == 0))
        );

        // 100% -> undistorted bit-exact pass-through
        let mut proc_unity = RnnoiseVadProcessor::new();
        let moderate = sine_wave(440.0, 0.2, RNNOISE_FRAME_SIZE * 3);
        let unity_cfg = VoiceDspConfig {
            input_gain_pct: 100,
            ..mute_cfg
        };
        let (unity_frames, _) = proc_unity.process_samples_with_dsp(&moderate, unity_cfg);
        let unity_flat: Vec<i16> = unity_frames.into_iter().flatten().collect();
        for (&actual, &orig) in unity_flat.iter().zip(moderate.iter()) {
            assert_eq!(actual, (orig * 32_767.0).round() as i16);
        }

        // 200% on moderate signal -> ~2x RMS without hitting ceiling
        let mut proc_boost = RnnoiseVadProcessor::new();
        let boost_cfg = VoiceDspConfig {
            input_gain_pct: 200,
            ..mute_cfg
        };
        let (boost_frames, _) = proc_boost.process_samples_with_dsp(&moderate, boost_cfg);
        let boost_flat: Vec<i16> = boost_frames.into_iter().flatten().collect();
        let unity_rms = rms_i16(&unity_flat);
        let boost_rms = rms_i16(&boost_flat);
        assert!(
            (boost_rms / unity_rms - 2.0).abs() < 0.05,
            "expected ~2x boost: unity={unity_rms}, boost={boost_rms}"
        );

        // 200% on 0.60 signal (1.20x unclipped) compresses smoothly on soft-limiter shoulder under i16::MAX
        let mut proc_shoulder = RnnoiseVadProcessor::new();
        let shoulder = sine_wave(440.0, 0.60, RNNOISE_FRAME_SIZE * 2);
        let (shoulder_frames, _) = proc_shoulder.process_samples_with_dsp(&shoulder, boost_cfg);
        let shoulder_max = shoulder_frames
            .iter()
            .flatten()
            .copied()
            .map(i16::saturating_abs)
            .max()
            .unwrap_or(0);
        assert!(
            shoulder_max > 31_000 && shoulder_max < i16::MAX,
            "expected soft-limiter shoulder under i16::MAX, got {shoulder_max}"
        );

        // 200% on loud 0.95 signal -> soft limited strictly within [-i16::MAX, i16::MAX] ([-1.0, 1.0])
        let mut proc_hot = RnnoiseVadProcessor::new();
        let hot = sine_wave(440.0, 0.95, RNNOISE_FRAME_SIZE * 2);
        let (hot_frames, _) = proc_hot.process_samples_with_dsp(&hot, boost_cfg);
        let max_sample = hot_frames
            .iter()
            .flatten()
            .copied()
            .map(i16::saturating_abs)
            .max()
            .unwrap_or(0);
        assert!(
            max_sample >= shoulder_max
                && hot_frames
                    .iter()
                    .flatten()
                    .all(|&s| (-32_767..=32_767).contains(&s)),
            "expected monotonic bounded peak without wrap/overflow, got {max_sample} (shoulder={shoulder_max})"
        );
    }

    #[test]
    fn mixer_per_user_volume_handles_zero_unity_and_200pct_soft_limit() {
        let mixer = ParticipantAudioMixer::new();

        // 0% -> strict silence
        mixer.set_participant_volume("peer_a", 0.0);
        mixer.push_mono_i16("peer_a", &[32_767, -32_767]);
        let mut out_zero = [1.0f32; 4];
        mixer.mix_into_interleaved(&mut out_zero, 2);
        assert_eq!(out_zero, [0.0; 4]);

        // 100% single track above 0.9 -> clean pass-through without non-linear jump
        mixer.set_participant_volume("peer_a", 1.0);
        let hot_i16 = (0.95f32 * 32_768.0).round() as i16;
        mixer.push_mono_i16("peer_a", &[hot_i16, -hot_i16]);
        let mut out_unity = [0.0f32; 4];
        mixer.mix_into_interleaved(&mut out_unity, 2);
        assert!(
            (out_unity[0] - 0.95).abs() < 0.002 && (out_unity[2] + 0.95).abs() < 0.002,
            "expected clean 100% output ~±0.95, got {out_unity:?}"
        );

        // 200% single track at ±1.0 -> bounded in [-1.0, 1.0]
        mixer.set_participant_volume("peer_a", 2.0);
        mixer.push_mono_i16("peer_a", &[32_767, -32_767]);
        let mut out_boost = [0.0f32; 4];
        mixer.mix_into_interleaved(&mut out_boost, 2);
        for s in out_boost {
            assert!(
                (-1.0..=1.0).contains(&s),
                "boosted sample out of bounds: {s}"
            );
        }
        assert!(out_boost[0] > 0.95 && out_boost[2] < -0.95);

        // Multiple participants at 200% simultaneously -> bus soft limiter stays in [-1.0, 1.0]
        mixer.set_participant_volume("peer_b", 2.0);
        mixer.push_mono_i16("peer_a", &[25_000, -25_000]);
        mixer.push_mono_i16("peer_b", &[25_000, -25_000]);
        let mut out_multi = [0.0f32; 4];
        mixer.mix_into_interleaved(&mut out_multi, 2);
        for s in out_multi {
            assert!(
                (-1.0..=1.0).contains(&s),
                "multi-speaker sample out of bounds: {s}"
            );
        }
        assert!(out_multi[0] > 0.95 && out_multi[2] < -0.95);

        // NaN guard resets to 1.0 & seed_participant_volumes applies bounds cleanly
        mixer.set_participant_volume("peer_a", f32::NAN);
        assert_eq!(mixer.participant_volume("peer_a"), 1.0);

        let mut seeded = std::collections::BTreeMap::new();
        seeded.insert("usr_zero".to_string(), 0);
        seeded.insert("usr_unity".to_string(), 100);
        seeded.insert("usr_over".to_string(), 240);
        mixer.seed_participant_volumes(&seeded);
        assert_eq!(mixer.participant_volume("usr_zero"), 0.0);
        assert_eq!(mixer.participant_volume("usr_unity"), 1.0);
        assert_eq!(mixer.participant_volume("usr_over"), 2.0);
    }
}
