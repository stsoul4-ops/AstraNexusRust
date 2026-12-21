#![cfg_attr(not(feature = "livekit-rtc"), allow(dead_code))]

use std::sync::atomic::{AtomicI16, AtomicUsize, Ordering};

#[cfg(feature = "livekit-rtc")]
use livekit::webrtc::native::apm::AudioProcessingModule;

use crate::rtc::audio::{VOICE_SAMPLE_RATE, VoiceDspConfig};

pub const APM_SAMPLE_RATE: u32 = VOICE_SAMPLE_RATE;
pub const APM_FRAME_SAMPLES: usize = (APM_SAMPLE_RATE as usize) / 100; // 10 ms at 48 kHz (480 samples)
pub const DEFAULT_APM_STREAM_DELAY_MS: i32 = 25;

const REVERSE_RING_CAPACITY: usize = 16_384; // power of two (~341 ms at 48 kHz mono)
const REVERSE_RING_MASK: usize = REVERSE_RING_CAPACITY - 1;
const MAX_REVERSE_BACKLOG_SAMPLES: usize = APM_FRAME_SAMPLES * 4;

/// Lock-free, zero-allocation SPSC ring buffer carrying mixed 48 kHz mono speaker playback
/// from the real-time `cpal` output callback to WebRTC APM `process_reverse_stream`.
pub struct ApmReverseRingBuffer {
    buf: Box<[AtomicI16]>,
    write_pos: AtomicUsize,
    read_pos: AtomicUsize,
}

impl ApmReverseRingBuffer {
    pub fn new() -> Self {
        let mut slots = Vec::with_capacity(REVERSE_RING_CAPACITY);
        for _ in 0..REVERSE_RING_CAPACITY {
            slots.push(AtomicI16::new(0));
        }
        Self {
            buf: slots.into_boxed_slice(),
            write_pos: AtomicUsize::new(0),
            read_pos: AtomicUsize::new(0),
        }
    }

    /// Pushes channel 0 from interleaved `f32` speaker output (`[-1.0, 1.0]`) without locks or allocations.
    pub fn push_strided_f32(&self, interleaved: &[f32], stride: usize) {
        if stride == 0 || interleaved.is_empty() {
            return;
        }
        let frames = interleaved.len() / stride;
        if frames == 0 {
            return;
        }
        let r = self.read_pos.load(Ordering::Acquire);
        let w = self.write_pos.load(Ordering::Relaxed);
        let free = REVERSE_RING_CAPACITY.saturating_sub(w.wrapping_sub(r));
        let to_write = frames.min(free);
        for i in 0..to_write {
            let raw = interleaved[i * stride];
            let clamped = if raw.is_finite() {
                raw.clamp(-1.0, 1.0)
            } else {
                0.0
            };
            let sample = (clamped * 32_767.0).round().clamp(-32_768.0, 32_767.0) as i16;
            let idx = w.wrapping_add(i) & REVERSE_RING_MASK;
            self.buf[idx].store(sample, Ordering::Relaxed);
        }
        if to_write > 0 {
            self.write_pos
                .store(w.wrapping_add(to_write), Ordering::Release);
        }
    }

    /// Pushes mono `i16` speaker reference samples into the ring buffer without locks or allocations.
    #[cfg(test)]
    pub fn push_i16_samples(&self, samples: &[i16]) {
        if samples.is_empty() {
            return;
        }
        let r = self.read_pos.load(Ordering::Acquire);
        let w = self.write_pos.load(Ordering::Relaxed);
        let free = REVERSE_RING_CAPACITY.saturating_sub(w.wrapping_sub(r));
        let to_write = samples.len().min(free);
        for (i, &sample) in samples.iter().take(to_write).enumerate() {
            let idx = w.wrapping_add(i) & REVERSE_RING_MASK;
            self.buf[idx].store(sample, Ordering::Relaxed);
        }
        if to_write > 0 {
            self.write_pos
                .store(w.wrapping_add(to_write), Ordering::Release);
        }
    }

    /// Reads one 10 ms (480-sample) mono frame from the ring buffer, returning `false` if fewer remain.
    pub fn pop_frame(&self, dst: &mut [i16; APM_FRAME_SAMPLES]) -> bool {
        let w = self.write_pos.load(Ordering::Acquire);
        let r = self.read_pos.load(Ordering::Relaxed);
        if w.wrapping_sub(r) < APM_FRAME_SAMPLES {
            return false;
        }
        for (i, slot) in dst.iter_mut().enumerate() {
            let idx = r.wrapping_add(i) & REVERSE_RING_MASK;
            *slot = self.buf[idx].load(Ordering::Relaxed);
        }
        self.read_pos
            .store(r.wrapping_add(APM_FRAME_SAMPLES), Ordering::Release);
        true
    }

    /// Drops excess queued reverse samples so AEC3 always adapts against recent speaker output.
    pub fn skip_excess_backlog(&self, max_keep_samples: usize) {
        let w = self.write_pos.load(Ordering::Acquire);
        let r = self.read_pos.load(Ordering::Relaxed);
        let avail = w.wrapping_sub(r);
        if avail > max_keep_samples {
            let drop_samples = avail - max_keep_samples;
            self.read_pos
                .store(r.wrapping_add(drop_samples), Ordering::Release);
        }
    }

    /// Discards all buffered reverse samples without locking.
    pub fn drain_discard(&self) {
        let w = self.write_pos.load(Ordering::Acquire);
        self.read_pos.store(w, Ordering::Release);
    }

    #[cfg(test)]
    pub fn available_samples(&self) -> usize {
        let w = self.write_pos.load(Ordering::Acquire);
        let r = self.read_pos.load(Ordering::Relaxed);
        w.wrapping_sub(r)
    }
}

impl Default for ApmReverseRingBuffer {
    fn default() -> Self {
        Self::new()
    }
}

/// Real-time 48 kHz mono WebRTC AudioProcessingModule manager splitting:
/// - `pre_inner`: HPF + AEC3 (runs BEFORE RNNoise so AEC subtracts speaker echo without AGC2 boosting noise);
/// - `agc_inner`: AGC2 AdaptiveDigital (runs strictly AFTER RNNoise + Voice Gate + EQ so gain control
///   levels clean speech instead of amplifying pause noise floor).
pub struct WebRtcApmProcessor {
    #[cfg(feature = "livekit-rtc")]
    pre_inner: Option<AudioProcessingModule>,
    #[cfg(feature = "livekit-rtc")]
    agc_inner: Option<AudioProcessingModule>,
    active_aec: bool,
    active_agc: bool,
    stream_delay_ms: i32,
}

impl WebRtcApmProcessor {
    pub fn new() -> Self {
        Self {
            #[cfg(feature = "livekit-rtc")]
            pre_inner: None,
            #[cfg(feature = "livekit-rtc")]
            agc_inner: None,
            active_aec: false,
            active_agc: false,
            stream_delay_ms: DEFAULT_APM_STREAM_DELAY_MS,
        }
    }

    pub fn sync_config(&mut self, cfg: VoiceDspConfig) {
        let want_aec = cfg.echo_cancellation;
        let want_agc = cfg.auto_gain_control;

        #[cfg(feature = "livekit-rtc")]
        {
            if want_aec {
                if self.pre_inner.is_none() || !self.active_aec {
                    let mut apm = AudioProcessingModule::new(true, false, true, false);
                    let _ = apm.set_stream_delay_ms(self.stream_delay_ms);
                    self.pre_inner = Some(apm);
                }
            } else {
                self.pre_inner = None;
            }

            if want_agc {
                if self.agc_inner.is_none() || !self.active_agc {
                    let apm = AudioProcessingModule::new(false, true, false, false);
                    self.agc_inner = Some(apm);
                }
            } else {
                self.agc_inner = None;
            }
        }

        self.active_aec = want_aec;
        self.active_agc = want_agc;
    }

    #[cfg(test)]
    pub fn set_stream_delay_ms(&mut self, delay_ms: i32) {
        self.stream_delay_ms = delay_ms.clamp(0, 500);
        #[cfg(feature = "livekit-rtc")]
        if self.active_aec
            && let Some(ref mut apm) = self.pre_inner
        {
            let _ = apm.set_stream_delay_ms(self.stream_delay_ms);
        }
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub fn is_active(&self) -> bool {
        self.active_aec || self.active_agc
    }

    #[cfg(test)]
    pub fn active_flags(&self) -> (bool, bool) {
        (self.active_aec, self.active_agc)
    }

    pub fn process_reverse_frame(
        &mut self,
        frame: &mut [i16; APM_FRAME_SAMPLES],
    ) -> Result<bool, String> {
        if !self.active_aec {
            return Ok(false);
        }
        #[cfg(feature = "livekit-rtc")]
        {
            if let Some(ref mut apm) = self.pre_inner {
                apm.process_reverse_stream(frame, APM_SAMPLE_RATE as i32, 1)
                    .map_err(|e| format!("APM process_reverse_stream failed: {e}"))?;
                return Ok(true);
            }
        }
        #[cfg(not(feature = "livekit-rtc"))]
        let _ = frame;
        Ok(false)
    }

    /// Feeds buffered 10 ms speaker frames from `ring` into WebRTC APM reverse stream.
    pub fn drain_reverse_ring(&mut self, ring: &ApmReverseRingBuffer) -> usize {
        if !self.active_aec {
            ring.drain_discard();
            return 0;
        }
        ring.skip_excess_backlog(MAX_REVERSE_BACKLOG_SAMPLES);
        let mut count = 0usize;
        let mut rev_frame = [0i16; APM_FRAME_SAMPLES];
        while ring.pop_frame(&mut rev_frame) {
            if let Err(err) = self.process_reverse_frame(&mut rev_frame) {
                tracing::warn!(%err, "WebRTC APM reverse stream error");
                break;
            }
            count += 1;
        }
        count
    }

    /// Stage 1 (pre-RNNoise): runs HPF + AEC3 only (without AGC2).
    /// Returns `Ok(false)` and leaves `frame` bit-identical when AEC is disabled.
    pub fn process_pre_frame(
        &mut self,
        frame: &mut [i16; APM_FRAME_SAMPLES],
        cfg: VoiceDspConfig,
    ) -> Result<bool, String> {
        self.sync_config(cfg);
        if !self.active_aec {
            return Ok(false);
        }
        #[cfg(feature = "livekit-rtc")]
        {
            if let Some(ref mut apm) = self.pre_inner {
                let _ = apm.set_stream_delay_ms(self.stream_delay_ms);
                apm.process_stream(frame, APM_SAMPLE_RATE as i32, 1)
                    .map_err(|e| format!("APM pre process_stream failed: {e}"))?;
                return Ok(true);
            }
        }
        #[cfg(not(feature = "livekit-rtc"))]
        let _ = frame;
        Ok(false)
    }

    /// Stage 3 (post-RNNoise & post-Gate): runs AGC2 only on denoised speech frames.
    /// Returns `Ok(false)` and leaves `frame` bit-identical when AGC is disabled.
    pub fn process_post_agc_frame(
        &mut self,
        frame: &mut [i16; APM_FRAME_SAMPLES],
        cfg: VoiceDspConfig,
    ) -> Result<bool, String> {
        self.sync_config(cfg);
        if !self.active_agc {
            return Ok(false);
        }
        #[cfg(feature = "livekit-rtc")]
        {
            if let Some(ref mut apm) = self.agc_inner {
                apm.process_stream(frame, APM_SAMPLE_RATE as i32, 1)
                    .map_err(|e| format!("APM post AGC process_stream failed: {e}"))?;
                return Ok(true);
            }
        }
        #[cfg(not(feature = "livekit-rtc"))]
        let _ = frame;
        Ok(false)
    }

    /// Processes one 10 ms 48 kHz mono capture frame sequentially through pre (HPF+AEC3) and post (AGC2).
    /// Returns `Ok(false)` and leaves `frame` bit-identical when both flags are disabled.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn process_capture_frame(
        &mut self,
        frame: &mut [i16; APM_FRAME_SAMPLES],
        cfg: VoiceDspConfig,
    ) -> Result<bool, String> {
        let ran_pre = self.process_pre_frame(frame, cfg)?;
        let ran_agc = self.process_post_agc_frame(frame, cfg)?;
        Ok(ran_pre || ran_agc)
    }
}

impl Default for WebRtcApmProcessor {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::f64::consts::TAU;

    fn frame_rms_i16(samples: &[i16]) -> f64 {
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
    }

    fn speech_band_sample(sample_idx: usize, seed: &mut u32) -> f32 {
        *seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        let noise = ((*seed >> 16) as f32 / 32_767.5 - 1.0) * 0.14;
        let t = (sample_idx as f64) / f64::from(APM_SAMPLE_RATE);
        let env = 0.55 + 0.45 * (TAU * 3.5 * t).sin();
        let tonal = 0.42 * (TAU * 280.0 * t).sin()
            + 0.34 * (TAU * 690.0 * t).sin()
            + 0.24 * (TAU * 1_430.0 * t).sin()
            + 0.14 * (TAU * 2_410.0 * t).sin();
        ((tonal * env) as f32 + noise).clamp(-0.95, 0.95)
    }

    #[test]
    fn reverse_ring_buffer_is_lock_free_fifo_handles_wraparound_and_backlog_skip() {
        let ring = ApmReverseRingBuffer::new();
        assert_eq!(ring.available_samples(), 0);
        let mut out = [0i16; APM_FRAME_SAMPLES];
        assert!(!ring.pop_frame(&mut out));

        // Wrap around capacity (16_384) via repeated push/pop cycles
        let mut expected_val: i16 = 1;
        for _ in 0..45 {
            let mut stereo = Vec::with_capacity(APM_FRAME_SAMPLES * 2);
            for _ in 0..APM_FRAME_SAMPLES {
                let s = f32::from(expected_val) / 32_767.0;
                stereo.push(s);
                stereo.push(0.0); // channel 1 ignored by stride=2
                expected_val = expected_val.wrapping_add(1);
                if expected_val > 10_000 {
                    expected_val = 1;
                }
            }
            ring.push_strided_f32(&stereo, 2);
            assert_eq!(ring.available_samples(), APM_FRAME_SAMPLES);
            assert!(ring.pop_frame(&mut out));
            assert_eq!(ring.available_samples(), 0);
        }

        // Verify backlog skip retains only the newest `max_keep_samples`
        let frame_a = [111i16; APM_FRAME_SAMPLES];
        let frame_b = [222i16; APM_FRAME_SAMPLES];
        let frame_c = [333i16; APM_FRAME_SAMPLES];
        ring.push_i16_samples(&frame_a);
        ring.push_i16_samples(&frame_b);
        ring.push_i16_samples(&frame_c);
        assert_eq!(ring.available_samples(), APM_FRAME_SAMPLES * 3);

        ring.skip_excess_backlog(APM_FRAME_SAMPLES);
        assert_eq!(ring.available_samples(), APM_FRAME_SAMPLES);
        assert!(ring.pop_frame(&mut out));
        assert!(out.iter().all(|&s| s == 333));

        ring.push_i16_samples(&frame_a);
        assert_eq!(ring.available_samples(), APM_FRAME_SAMPLES);
        ring.drain_discard();
        assert_eq!(ring.available_samples(), 0);
    }

    #[test]
    fn apm_bypasses_bit_identically_when_aec_and_agc_disabled() {
        let mut apm = WebRtcApmProcessor::new();
        let ring = ApmReverseRingBuffer::new();
        ring.push_i16_samples(&[1_500i16; APM_FRAME_SAMPLES]);

        let mut frame = [0i16; APM_FRAME_SAMPLES];
        for (i, slot) in frame.iter_mut().enumerate() {
            let phase = (i as f64) * TAU * 440.0 / f64::from(APM_SAMPLE_RATE);
            *slot = (phase.sin() * 12_000.0).round() as i16;
        }
        let original = frame;
        let cfg = VoiceDspConfig {
            echo_cancellation: false,
            auto_gain_control: false,
            ..VoiceDspConfig::default()
        };

        apm.sync_config(cfg);
        assert!(!apm.is_active());
        assert_eq!(apm.active_flags(), (false, false));
        assert_eq!(apm.drain_reverse_ring(&ring), 0);
        assert_eq!(ring.available_samples(), 0);

        let ran = apm.process_capture_frame(&mut frame, cfg).unwrap();
        assert!(!ran);
        assert_eq!(frame, original);
    }

    #[cfg(feature = "livekit-rtc")]
    #[test]
    fn apm_aec3_cancels_correlated_speaker_echo_from_reverse_ring() {
        let ring = ApmReverseRingBuffer::new();
        let mut apm = WebRtcApmProcessor::new();
        apm.set_stream_delay_ms(20);
        let cfg = VoiceDspConfig {
            echo_cancellation: true,
            auto_gain_control: false,
            noise_suppression: false,
            ..VoiceDspConfig::default()
        };
        apm.sync_config(cfg);
        assert_eq!(apm.active_flags(), (true, false));

        // 150 frames (1.5 s) broadband speech-band audio with 20 ms (2-frame) echo path delay at 0.55x gain.
        let total_frames = 150usize;
        let mut seed = 0x1234_5678u32;
        let mut far_history: Vec<[f32; APM_FRAME_SAMPLES]> = Vec::with_capacity(total_frames);
        let mut sample_idx = 0usize;
        for _ in 0..total_frames {
            let mut f = [0.0f32; APM_FRAME_SAMPLES];
            for slot in &mut f {
                *slot = speech_band_sample(sample_idx, &mut seed) * 0.65;
                sample_idx += 1;
            }
            far_history.push(f);
        }

        let mut raw_echo_tail: Vec<i16> = Vec::new();
        let mut residual_tail: Vec<i16> = Vec::new();

        for idx in 0..total_frames {
            let far = &far_history[idx];
            let mut stereo = Vec::with_capacity(APM_FRAME_SAMPLES * 2);
            for &s in far {
                stereo.push(s);
                stereo.push(s);
            }
            ring.push_strided_f32(&stereo, 2);
            let drained = apm.drain_reverse_ring(&ring);
            assert_eq!(drained, 1);

            let mut mic = [0i16; APM_FRAME_SAMPLES];
            if idx >= 2 {
                let delayed = &far_history[idx - 2];
                for (dst, &s) in mic.iter_mut().zip(delayed.iter()) {
                    *dst = (s * 0.55 * 32_767.0).round() as i16;
                }
            }
            if idx >= total_frames - 40 {
                raw_echo_tail.extend_from_slice(&mic);
            }

            let ran = apm.process_capture_frame(&mut mic, cfg).unwrap();
            assert!(ran);
            if idx >= total_frames - 40 {
                residual_tail.extend_from_slice(&mic);
            }
        }

        let echo_rms = frame_rms_i16(&raw_echo_tail);
        let residual_rms = frame_rms_i16(&residual_tail);
        assert!(
            echo_rms > 0.05 && residual_rms < echo_rms * 0.35,
            "AEC3 should strongly attenuate correlated echo: echo_rms={echo_rms:.4}, residual_rms={residual_rms:.4}"
        );
    }

    #[cfg(feature = "livekit-rtc")]
    #[test]
    fn apm_agc2_boosts_quiet_speech_and_toggles_live_to_bypass() {
        let mut apm = WebRtcApmProcessor::new();
        let agc_cfg = VoiceDspConfig {
            echo_cancellation: false,
            auto_gain_control: true,
            noise_suppression: false,
            ..VoiceDspConfig::default()
        };

        let total_frames = 140usize;
        let mut seed = 0xDEAD_BEEFu32;
        let mut sample_idx = 0usize;
        let mut input_tail: Vec<i16> = Vec::new();
        let mut output_tail: Vec<i16> = Vec::new();

        for idx in 0..total_frames {
            let mut frame = [0i16; APM_FRAME_SAMPLES];
            for slot in &mut frame {
                // Quiet speech-band input around ~1000 i16 (~-30 dBFS)
                *slot = (speech_band_sample(sample_idx, &mut seed) * 1_100.0).round() as i16;
                sample_idx += 1;
            }
            if idx >= total_frames - 30 {
                input_tail.extend_from_slice(&frame);
            }
            let ran = apm.process_capture_frame(&mut frame, agc_cfg).unwrap();
            assert!(ran);
            if idx >= total_frames - 30 {
                output_tail.extend_from_slice(&frame);
            }
        }

        assert_eq!(apm.active_flags(), (false, true));
        let in_rms = frame_rms_i16(&input_tail);
        let out_rms = frame_rms_i16(&output_tail);
        assert!(
            out_rms > in_rms * 1.3,
            "AGC2 should boost quiet speech-band audio: in_rms={in_rms:.4}, out_rms={out_rms:.4}"
        );

        // Live toggle off -> immediate bit-exact bypass on the same processor instance
        let off_cfg = VoiceDspConfig {
            echo_cancellation: false,
            auto_gain_control: false,
            ..agc_cfg
        };
        let mut bypass_frame = [0i16; APM_FRAME_SAMPLES];
        for (i, slot) in bypass_frame.iter_mut().enumerate() {
            *slot = ((i % 97) as i16 - 48) * 100;
        }
        let orig = bypass_frame;
        assert!(
            !apm.process_capture_frame(&mut bypass_frame, off_cfg)
                .unwrap()
        );
        assert!(!apm.is_active());
        assert_eq!(bypass_frame, orig);
    }
}
