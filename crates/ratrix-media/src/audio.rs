#![forbid(unsafe_code)]

//! Canonical 48 kHz PCM audio frames, safe channel conversion, and linear resampling helpers.

use serde::{Deserialize, Serialize};

use crate::error::MediaValidationError;

/// Canonical Opus/WebRTC fullband sample rate required by Ratrix audio pipelines.
pub const CANONICAL_AUDIO_SAMPLE_RATE_HZ: u32 = 48_000;

/// Floor dBFS returned for digital silence.
pub const SILENCE_DBFS: f32 = -120.0;

/// Supported channel layouts for [`RawAudioFrame`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum AudioChannels {
    Mono = 1,
    Stereo = 2,
}

impl AudioChannels {
    #[inline]
    pub const fn count(self) -> usize {
        self as usize
    }
}

/// Validated `48 kHz` interleaved `f32` PCM audio packet.
#[derive(Debug, Clone, PartialEq)]
pub struct RawAudioFrame {
    sample_rate_hz: u32,
    channels: AudioChannels,
    samples: Vec<f32>,
    timestamp_us: u64,
    vad_prob: Option<f32>,
}

impl RawAudioFrame {
    /// Constructs a validated `48 kHz` audio frame.
    pub fn new_48khz(
        channels: AudioChannels,
        samples: Vec<f32>,
        timestamp_us: u64,
    ) -> Result<Self, MediaValidationError> {
        Self::new(
            CANONICAL_AUDIO_SAMPLE_RATE_HZ,
            channels,
            samples,
            timestamp_us,
        )
    }

    /// Constructs a validated audio frame enforcing `sample_rate_hz == 48_000` and frame alignment.
    pub fn new(
        sample_rate_hz: u32,
        channels: AudioChannels,
        samples: Vec<f32>,
        timestamp_us: u64,
    ) -> Result<Self, MediaValidationError> {
        if sample_rate_hz != CANONICAL_AUDIO_SAMPLE_RATE_HZ {
            return Err(MediaValidationError::UnsupportedSampleRate { sample_rate_hz });
        }
        let ch = channels.count();
        if !samples.len().is_multiple_of(ch) {
            return Err(MediaValidationError::UnalignedAudioSamples {
                len: samples.len(),
                channels: ch,
            });
        }
        Ok(Self {
            sample_rate_hz,
            channels,
            samples,
            timestamp_us,
            vad_prob: None,
        })
    }

    /// Attaches an optional neural VAD speech probability (`0.0..=1.0`, e.g. from RNNoise).
    #[inline]
    pub fn with_vad_prob(mut self, vad_prob: Option<f32>) -> Self {
        self.vad_prob = vad_prob
            .filter(|p| p.is_finite())
            .map(|p| p.clamp(0.0, 1.0));
        self
    }

    /// Optional neural VAD speech probability (`0.0..=1.0`) attached by the capture DSP stage.
    #[inline]
    pub const fn vad_prob(&self) -> Option<f32> {
        self.vad_prob
    }

    #[inline]
    pub const fn sample_rate_hz(&self) -> u32 {
        self.sample_rate_hz
    }

    #[inline]
    pub const fn channels(&self) -> AudioChannels {
        self.channels
    }

    #[inline]
    pub fn samples(&self) -> &[f32] {
        &self.samples
    }

    #[inline]
    pub fn into_samples(self) -> Vec<f32> {
        self.samples
    }

    #[inline]
    pub const fn timestamp_us(&self) -> u64 {
        self.timestamp_us
    }

    #[inline]
    pub fn frame_count(&self) -> usize {
        self.samples.len() / self.channels.count()
    }

    #[inline]
    pub fn duration_us(&self) -> u64 {
        (self.frame_count() as u64 * 1_000_000) / u64::from(self.sample_rate_hz)
    }
}

/// Duplicates mono samples into interleaved stereo `[L, R, L, R, ...]`.
pub fn mono_to_stereo(mono: &[f32]) -> Vec<f32> {
    let mut out = Vec::with_capacity(mono.len() * 2);
    for &sample in mono {
        out.push(sample);
        out.push(sample);
    }
    out
}

/// Averages interleaved stereo `[L, R, ...]` samples into mono.
pub fn stereo_to_mono(stereo: &[f32]) -> Result<Vec<f32>, MediaValidationError> {
    if !stereo.len().is_multiple_of(2) {
        return Err(MediaValidationError::UnalignedAudioSamples {
            len: stereo.len(),
            channels: 2,
        });
    }
    let mut out = Vec::with_capacity(stereo.len() / 2);
    let (pairs, _) = stereo.as_chunks::<2>();
    for pair in pairs {
        out.push(0.5 * (pair[0] + pair[1]));
    }
    Ok(out)
}

/// Stateful stereo→mono folder for USB audio interfaces and headsets that route a mono mic onto
/// only Left or Right (leaving the other channel near digital silence).
///
/// Naive `0.5 * (L + R)` drops single-sided mics by **-6 dB**. This folder tracks smoothed RMS
/// energy for both channels with hysteresis so:
/// - Balanced stereo uses standard `0.5 * (L + R)` (zero boost, zero pumping).
/// - Left-only (R near silence) folds at full `1.0 * L`.
/// - Right-only (L near silence) folds at full `1.0 * R`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StereoFoldMode {
    Balanced,
    LeftOnly,
    RightOnly,
}

#[derive(Debug, Clone)]
pub struct SmartStereoToMonoFolder {
    mode: StereoFoldMode,
    left_rms_ema: f32,
    right_rms_ema: f32,
    dominant_frames: u32,
}

impl Default for SmartStereoToMonoFolder {
    fn default() -> Self {
        Self {
            mode: StereoFoldMode::Balanced,
            left_rms_ema: 0.0,
            right_rms_ema: 0.0,
            dominant_frames: 0,
        }
    }
}

impl SmartStereoToMonoFolder {
    /// Minimum RMS (~ -54 dBFS) before an active channel is considered non-silent.
    const ACTIVE_RMS_FLOOR: f32 = 0.002;
    /// Silent channel must be at least 18 dB quieter than the active channel to latch single-sided.
    const SILENT_RATIO_ENTER: f32 = 0.125;
    /// Silent channel must rise above -12 dB of the active channel to exit single-sided mode.
    const SILENT_RATIO_EXIT: f32 = 0.25;
    /// Consecutive chunks required before switching mode (prevents transient pumping).
    const HYSTERESIS_CHUNKS: u32 = 6;

    #[inline]
    pub fn mode(&self) -> StereoFoldMode {
        self.mode
    }

    /// Folds an interleaved stereo buffer into `out` (zero allocation when `out` is pre-sized).
    pub fn fold_into(&mut self, stereo: &[f32], out: &mut Vec<f32>) {
        out.clear();
        let frame_count = stereo.len() / 2;
        if frame_count == 0 {
            return;
        }
        out.reserve(frame_count);

        let mut l_sq = 0.0_f32;
        let mut r_sq = 0.0_f32;
        for pair in stereo.as_chunks::<2>().0 {
            let l = if pair[0].is_finite() { pair[0] } else { 0.0 };
            let r = if pair[1].is_finite() { pair[1] } else { 0.0 };
            l_sq += l * l;
            r_sq += r * r;
        }
        let l_rms = (l_sq / frame_count as f32).sqrt();
        let r_rms = (r_sq / frame_count as f32).sqrt();

        // Fast attack / smooth decay EMA.
        let alpha = 0.35_f32;
        self.left_rms_ema = alpha * l_rms + (1.0 - alpha) * self.left_rms_ema;
        self.right_rms_ema = alpha * r_rms + (1.0 - alpha) * self.right_rms_ema;

        let desired = self.desired_mode();
        if desired == self.mode {
            self.dominant_frames = 0;
        } else {
            self.dominant_frames = self.dominant_frames.saturating_add(1);
            if self.dominant_frames >= Self::HYSTERESIS_CHUNKS {
                self.mode = desired;
                self.dominant_frames = 0;
            }
        }

        let (lg, rg) = match self.mode {
            StereoFoldMode::Balanced => (0.5_f32, 0.5_f32),
            StereoFoldMode::LeftOnly => (1.0_f32, 0.0_f32),
            StereoFoldMode::RightOnly => (0.0_f32, 1.0_f32),
        };
        for pair in stereo.as_chunks::<2>().0 {
            let l = if pair[0].is_finite() { pair[0] } else { 0.0 };
            let r = if pair[1].is_finite() { pair[1] } else { 0.0 };
            out.push((l * lg + r * rg).clamp(-1.0, 1.0));
        }
    }

    fn desired_mode(&self) -> StereoFoldMode {
        let l = self.left_rms_ema;
        let r = self.right_rms_ema;
        match self.mode {
            StereoFoldMode::Balanced => {
                if l >= Self::ACTIVE_RMS_FLOOR && r <= l * Self::SILENT_RATIO_ENTER {
                    StereoFoldMode::LeftOnly
                } else if r >= Self::ACTIVE_RMS_FLOOR && l <= r * Self::SILENT_RATIO_ENTER {
                    StereoFoldMode::RightOnly
                } else {
                    StereoFoldMode::Balanced
                }
            }
            StereoFoldMode::LeftOnly => {
                if r > l * Self::SILENT_RATIO_EXIT && r >= Self::ACTIVE_RMS_FLOOR {
                    StereoFoldMode::Balanced
                } else {
                    StereoFoldMode::LeftOnly
                }
            }
            StereoFoldMode::RightOnly => {
                if l > r * Self::SILENT_RATIO_EXIT && l >= Self::ACTIVE_RMS_FLOOR {
                    StereoFoldMode::Balanced
                } else {
                    StereoFoldMode::RightOnly
                }
            }
        }
    }
}

/// Cutoff frequency (Hz) for the always-on 2nd-order Butterworth voice high-pass filter.
pub const VOICE_HPF_CUTOFF_HZ: f32 = 80.0;

/// Single-sample slew threshold (`|Δx|`) triggering [`TransientDeclicker`].
pub const TRANSIENT_DECLICKER_SLEW_THRESHOLD: f32 = 0.85;

/// Default duck/interpolation duration (ms) for [`TransientDeclicker`] (`2–5 ms` range).
pub const TRANSIENT_DECLICKER_DUCK_MS: f32 = 3.0;

/// Hard lookahead peak ceiling for [`EarProtectionLimiter`] (`-3.0 dBFS` linear ≈ `0.7079`).
pub const EAR_PROTECTION_PEAK_CEILING: f32 = 0.7079;

/// Short-term sliding RMS loudness ceiling for [`EarProtectionLimiter`] (`-10.0 dBFS` linear ≈ `0.3162`).
pub const EAR_PROTECTION_RMS_CEILING: f32 = 0.3162;

/// Lookahead window (ms) for [`EarProtectionLimiter`] (`2.5 ms` = 120 samples @ 48 kHz).
pub const EAR_PROTECTION_LOOKAHEAD_MS: f32 = 2.5;

/// Short-term sliding RMS window (ms) for [`EarProtectionLimiter`] (`20 ms` = 960 samples @ 48 kHz).
pub const EAR_PROTECTION_RMS_WINDOW_MS: f32 = 20.0;

/// Fast attack time constant (ms) for [`EarProtectionLimiter`] RMS loudness clamping.
const EAR_PROTECTION_RMS_ATTACK_MS: f32 = 5.0;
/// Smooth release time constant (ms) for [`EarProtectionLimiter`] RMS loudness recovery.
const EAR_PROTECTION_RMS_RELEASE_MS: f32 = 175.0;
/// Smooth release time constant (ms) for [`EarProtectionLimiter`] peak recovery.
const EAR_PROTECTION_PEAK_RELEASE_MS: f32 = 80.0;
/// Subnormal flush threshold for `f64` IIR filter states (prevents denormal drift/CPU spikes).
const FILTER_DENORMAL_EPS: f64 = 1.0e-24;

#[inline]
fn flush_denormal(v: f64) -> f64 {
    if !v.is_finite() || v.abs() < FILTER_DENORMAL_EPS {
        0.0
    } else {
        v
    }
}

/// Zero-allocation first-order DC blocker (`y[n] = x[n] - x[n-1] + R * y[n-1]`), mono/stereo safe.
#[derive(Debug, Clone, Copy)]
pub struct DcBlocker {
    channels: AudioChannels,
    r: f64,
    prev_x: [f64; 2],
    prev_y: [f64; 2],
}

impl DcBlocker {
    /// Creates a DC blocker calibrated for `sample_rate_hz` and `channels` (~23 Hz pole at 48 kHz).
    pub fn new(sample_rate_hz: f32, channels: AudioChannels) -> Self {
        let sr = if sample_rate_hz.is_finite() && sample_rate_hz > 0.0 {
            f64::from(sample_rate_hz)
        } else {
            f64::from(CANONICAL_AUDIO_SAMPLE_RATE_HZ)
        };
        // Pole at ~22.9 Hz (R ≈ 0.997 at 48 kHz): strips DC steps rapidly while leaving 300 Hz+ flat.
        let r = (1.0 - (2.0 * std::f64::consts::PI * 22.9 / sr)).clamp(0.95, 0.9995);
        Self {
            channels,
            r,
            prev_x: [0.0; 2],
            prev_y: [0.0; 2],
        }
    }

    #[inline]
    pub fn new_48khz(channels: AudioChannels) -> Self {
        Self::new(CANONICAL_AUDIO_SAMPLE_RATE_HZ as f32, channels)
    }

    /// Resets filter memory to zero.
    #[inline]
    pub fn reset(&mut self) {
        self.prev_x = [0.0; 2];
        self.prev_y = [0.0; 2];
    }

    /// Processes a single sample for channel `ch` (`0` or `1`) with NaN/Inf sanitization.
    #[inline]
    pub fn process_sample_channel(&mut self, sample: f32, ch: usize) -> f32 {
        let idx = ch & 1;
        let x = if sample.is_finite() {
            f64::from(sample)
        } else {
            0.0
        };
        let y = flush_denormal(x - self.prev_x[idx] + self.r * self.prev_y[idx]);
        self.prev_x[idx] = flush_denormal(x);
        self.prev_y[idx] = y;
        y as f32
    }

    /// Processes a mono or interleaved stereo buffer in place with zero heap allocations.
    #[inline]
    pub fn process_in_place(&mut self, samples: &mut [f32]) {
        match self.channels {
            AudioChannels::Mono => {
                for s in samples.iter_mut() {
                    *s = self.process_sample_channel(*s, 0);
                }
            }
            AudioChannels::Stereo => {
                for pair in samples.as_chunks_mut::<2>().0 {
                    pair[0] = self.process_sample_channel(pair[0], 0);
                    pair[1] = self.process_sample_channel(pair[1], 1);
                }
            }
        }
    }
}

/// Always-on DC blocker + 80 Hz 2nd-order Butterworth high-pass filter (mono/stereo safe, zero alloc).
///
/// Strips 3.5mm jack DC steps and sub-80 Hz rumble/door-slam thumps cleanly using stable `f64`
/// Direct Form II Transposed biquad coefficients with subnormal flushing.
#[derive(Debug, Clone, Copy)]
pub struct VoiceHighPassFilter {
    channels: AudioChannels,
    dc_blocker: DcBlocker,
    b0: f64,
    b1: f64,
    b2: f64,
    a1: f64,
    a2: f64,
    z1: [f64; 2],
    z2: [f64; 2],
}

impl Default for VoiceHighPassFilter {
    fn default() -> Self {
        Self::new_48khz(AudioChannels::Mono)
    }
}

impl VoiceHighPassFilter {
    /// Creates an 80 Hz 2nd-order Butterworth HPF + DC blocker for `sample_rate_hz` and `channels`.
    pub fn new(sample_rate_hz: f32, channels: AudioChannels) -> Self {
        let sr = if sample_rate_hz.is_finite() && sample_rate_hz > 0.0 {
            f64::from(sample_rate_hz)
        } else {
            f64::from(CANONICAL_AUDIO_SAMPLE_RATE_HZ)
        };
        let fc = f64::from(VOICE_HPF_CUTOFF_HZ).clamp(10.0, sr * 0.45);
        let w0 = 2.0 * std::f64::consts::PI * fc / sr;
        let cos_w0 = w0.cos();
        let sin_w0 = w0.sin();
        // Butterworth Q = 1 / sqrt(2) -> alpha = sin(w0) / sqrt(2).
        let alpha = sin_w0 * std::f64::consts::FRAC_1_SQRT_2;

        let a0 = 1.0 + alpha;
        let b0 = (1.0 + cos_w0) * 0.5 / a0;
        let b1 = -(1.0 + cos_w0) / a0;
        let b2 = b0;
        let a1 = (-2.0 * cos_w0) / a0;
        let a2 = (1.0 - alpha) / a0;

        Self {
            channels,
            dc_blocker: DcBlocker::new(sr as f32, channels),
            b0,
            b1,
            b2,
            a1,
            a2,
            z1: [0.0; 2],
            z2: [0.0; 2],
        }
    }

    #[inline]
    pub fn new_48khz(channels: AudioChannels) -> Self {
        Self::new(CANONICAL_AUDIO_SAMPLE_RATE_HZ as f32, channels)
    }

    /// Resets DC blocker and biquad filter state to zero.
    #[inline]
    pub fn reset(&mut self) {
        self.dc_blocker.reset();
        self.z1 = [0.0; 2];
        self.z2 = [0.0; 2];
    }

    /// Processes a single sample for channel `ch` (`0` or `1`) with NaN/Inf/denormal protection.
    #[inline]
    pub fn process_sample_channel(&mut self, sample: f32, ch: usize) -> f32 {
        let idx = ch & 1;
        let dc_free = f64::from(self.dc_blocker.process_sample_channel(sample, idx));
        let y = self.b0 * dc_free + self.z1[idx];
        self.z1[idx] = flush_denormal(self.b1 * dc_free - self.a1 * y + self.z2[idx]);
        self.z2[idx] = flush_denormal(self.b2 * dc_free - self.a2 * y);
        flush_denormal(y) as f32
    }

    /// Filters a mono or interleaved stereo slice in place with zero heap allocations.
    #[inline]
    pub fn process_in_place(&mut self, samples: &mut [f32]) {
        match self.channels {
            AudioChannels::Mono => {
                for s in samples.iter_mut() {
                    *s = self.process_sample_channel(*s, 0);
                }
            }
            AudioChannels::Stereo => {
                for pair in samples.as_chunks_mut::<2>().0 {
                    pair[0] = self.process_sample_channel(pair[0], 0);
                    pair[1] = self.process_sample_channel(pair[1], 1);
                }
            }
        }
    }
}

#[derive(Debug, Clone, Copy, Default)]
struct DeclickChannelState {
    prev_raw: f32,
    prev_out: f32,
    hold_sample: f32,
    duck_remaining: usize,
}

/// Zero-allocation slew-rate transient de-clicker (mono/stereo safe).
///
/// Detects rail-to-rail single-sample jumps (`|Δx| > 0.85`) typical of 3.5mm jack unplugs or
/// hardware mute switches and smoothly ducks/interpolates over `3 ms` (`2–5 ms`) instead of
/// passing a harsh impulse. Normal speech passes through bit-exact.
#[derive(Debug, Clone, Copy)]
pub struct TransientDeclicker {
    channels: AudioChannels,
    slew_threshold: f32,
    duck_samples: usize,
    hold_decay: f32,
    state: [DeclickChannelState; 2],
}

impl Default for TransientDeclicker {
    fn default() -> Self {
        Self::new_48khz(AudioChannels::Mono)
    }
}

impl TransientDeclicker {
    pub fn new(sample_rate_hz: f32, channels: AudioChannels) -> Self {
        let sr = if sample_rate_hz.is_finite() && sample_rate_hz > 0.0 {
            sample_rate_hz
        } else {
            CANONICAL_AUDIO_SAMPLE_RATE_HZ as f32
        };
        let duck_samples = ((sr * TRANSIENT_DECLICKER_DUCK_MS * 0.001).round() as usize).max(16);
        // Smooth ~1 ms exponential decay on the held pre-click sample so sustained rail-to-rail
        // jack static decays cleanly toward 0 instead of holding DC.
        let hold_decay = (-1.0_f64 / (f64::from(sr) * 0.001)).exp() as f32;
        Self {
            channels,
            slew_threshold: TRANSIENT_DECLICKER_SLEW_THRESHOLD,
            duck_samples,
            hold_decay,
            state: [DeclickChannelState::default(); 2],
        }
    }

    #[inline]
    pub fn new_48khz(channels: AudioChannels) -> Self {
        Self::new(CANONICAL_AUDIO_SAMPLE_RATE_HZ as f32, channels)
    }

    #[inline]
    pub fn reset(&mut self) {
        self.state = [DeclickChannelState::default(); 2];
    }

    #[inline]
    pub fn process_sample_channel(&mut self, sample: f32, ch: usize) -> f32 {
        let st = &mut self.state[ch & 1];
        let clean = if sample.is_finite() { sample } else { 0.0 };
        if (clean - st.prev_raw).abs() > self.slew_threshold {
            st.hold_sample = st.prev_out;
            st.duck_remaining = self.duck_samples;
        }
        st.prev_raw = clean;

        let out = if st.duck_remaining > 0 {
            let elapsed = self.duck_samples - st.duck_remaining;
            let t = elapsed as f32 / self.duck_samples as f32;
            let wet = 0.5 - 0.5 * (std::f32::consts::PI * t).cos();
            st.hold_sample *= self.hold_decay;
            st.duck_remaining -= 1;
            st.hold_sample * (1.0 - wet) + clean * wet
        } else {
            clean
        };
        st.prev_out = out;
        out
    }

    #[inline]
    pub fn process_in_place(&mut self, samples: &mut [f32]) {
        match self.channels {
            AudioChannels::Mono => {
                for s in samples.iter_mut() {
                    *s = self.process_sample_channel(*s, 0);
                }
            }
            AudioChannels::Stereo => {
                for pair in samples.as_chunks_mut::<2>().0 {
                    pair[0] = self.process_sample_channel(pair[0], 0);
                    pair[1] = self.process_sample_channel(pair[1], 1);
                }
            }
        }
    }
}

/// Pre-allocated always-on ear-protection limiter combining:
/// 1. `2.5 ms` lookahead peak limiter (`120` samples @ 48 kHz) with `-3.0 dBFS` (`0.7079`) hard ceiling
///    so sample-1 transients glide smoothly without hard-clip square-wave clicks.
/// 2. `20 ms` sliding short-term RMS loudness ceiling (`-10.0 dBFS` = `0.3162`) with fast `5 ms`
///    attack and smooth `175 ms` release — normal speech (`-22` to `-14 dBFS` RMS) passes
///    transparently while sustained `0 dBFS` jack static / screams are clamped immediately.
///
/// Zero heap allocations after construction; supports mono and linked-gain stereo.
#[derive(Debug, Clone)]
pub struct EarProtectionLimiter {
    channels: AudioChannels,
    peak_ceiling: f32,
    rms_ceiling: f32,
    lookahead_frames: usize,
    delay_ring: Box<[[f32; 2]]>,
    delay_idx: usize,
    // Fixed-capacity monotonic decreasing deque of `(frame_seq, peak_abs)` for O(1) lookahead max.
    peak_deque: Box<[(u64, f32)]>,
    deque_head: usize,
    deque_len: usize,
    frame_seq: u64,
    // Fixed-capacity 20 ms sliding RMS ring buffer.
    rms_sq_ring: Box<[f64]>,
    rms_idx: usize,
    rms_sq_sum: f64,
    peak_attack_coeff: f64,
    peak_release_coeff: f64,
    rms_attack_coeff: f64,
    rms_release_coeff: f64,
    peak_gain: f64,
    rms_gain: f64,
}

impl Default for EarProtectionLimiter {
    fn default() -> Self {
        Self::new_48khz(AudioChannels::Mono)
    }
}

impl EarProtectionLimiter {
    pub fn new(sample_rate_hz: f32, channels: AudioChannels) -> Self {
        let sr = if sample_rate_hz.is_finite() && sample_rate_hz > 0.0 {
            f64::from(sample_rate_hz)
        } else {
            f64::from(CANONICAL_AUDIO_SAMPLE_RATE_HZ)
        };
        let lookahead_frames =
            ((sr * f64::from(EAR_PROTECTION_LOOKAHEAD_MS) * 0.001).round() as usize).clamp(16, 512);
        let rms_window_frames =
            ((sr * f64::from(EAR_PROTECTION_RMS_WINDOW_MS) * 0.001).round() as usize).max(16);

        let coeff = |ms: f64| -> f64 { (-1.0 / (sr * ms * 0.001)).exp() };
        // Ramp peak gain 99.75% of the way to target across the lookahead window (6 time constants).
        let peak_attack_coeff = (-6.0 / lookahead_frames as f64).exp();

        Self {
            channels,
            peak_ceiling: EAR_PROTECTION_PEAK_CEILING,
            rms_ceiling: EAR_PROTECTION_RMS_CEILING,
            lookahead_frames,
            delay_ring: vec![[0.0; 2]; lookahead_frames].into_boxed_slice(),
            delay_idx: 0,
            peak_deque: vec![(0, 0.0); lookahead_frames + 1].into_boxed_slice(),
            deque_head: 0,
            deque_len: 0,
            frame_seq: 0,
            rms_sq_ring: vec![0.0; rms_window_frames].into_boxed_slice(),
            rms_idx: 0,
            rms_sq_sum: 0.0,
            peak_attack_coeff,
            peak_release_coeff: coeff(f64::from(EAR_PROTECTION_PEAK_RELEASE_MS)),
            rms_attack_coeff: coeff(f64::from(EAR_PROTECTION_RMS_ATTACK_MS)),
            rms_release_coeff: coeff(f64::from(EAR_PROTECTION_RMS_RELEASE_MS)),
            peak_gain: 1.0,
            rms_gain: 1.0,
        }
    }

    #[inline]
    pub fn new_48khz(channels: AudioChannels) -> Self {
        Self::new(CANONICAL_AUDIO_SAMPLE_RATE_HZ as f32, channels)
    }

    #[inline]
    pub const fn lookahead_frames(&self) -> usize {
        self.lookahead_frames
    }

    #[inline]
    pub const fn peak_ceiling(&self) -> f32 {
        self.peak_ceiling
    }

    #[inline]
    pub const fn rms_ceiling(&self) -> f32 {
        self.rms_ceiling
    }

    #[inline]
    pub fn current_gain(&self) -> f32 {
        self.peak_gain.min(self.rms_gain) as f32
    }

    /// Resets lookahead delay line, sliding RMS window, and gain envelopes for stream reopens.
    pub fn reset(&mut self) {
        self.delay_ring.fill([0.0; 2]);
        self.delay_idx = 0;
        self.deque_head = 0;
        self.deque_len = 0;
        self.frame_seq = 0;
        self.rms_sq_ring.fill(0.0);
        self.rms_idx = 0;
        self.rms_sq_sum = 0.0;
        self.peak_gain = 1.0;
        self.rms_gain = 1.0;
    }

    #[inline]
    fn push_lookahead_peak(&mut self, peak: f32) -> f32 {
        let cap = self.peak_deque.len();
        let seq = self.frame_seq;
        self.frame_seq = self.frame_seq.wrapping_add(1);

        // Evict entries that have aged past the lookahead window.
        let min_seq = seq.saturating_sub(self.lookahead_frames as u64);
        while self.deque_len > 0 && self.peak_deque[self.deque_head].0 < min_seq {
            self.deque_head = (self.deque_head + 1) % cap;
            self.deque_len -= 1;
        }

        // Maintain strictly decreasing peak values from head to tail.
        while self.deque_len > 0 {
            let back_idx = (self.deque_head + self.deque_len - 1) % cap;
            if self.peak_deque[back_idx].1 <= peak {
                self.deque_len -= 1;
            } else {
                break;
            }
        }

        let insert_idx = (self.deque_head + self.deque_len) % cap;
        self.peak_deque[insert_idx] = (seq, peak);
        self.deque_len += 1;

        self.peak_deque[self.deque_head].1
    }

    #[inline]
    fn process_frame_pair(&mut self, in_l: f32, in_r: f32, stereo: bool) -> [f32; 2] {
        let l = if in_l.is_finite() { in_l } else { 0.0 };
        let r = if stereo && in_r.is_finite() {
            in_r
        } else {
            0.0
        };

        // 1. Update lookahead delay line and O(1) sliding peak detector.
        let delayed = self.delay_ring[self.delay_idx];
        self.delay_ring[self.delay_idx] = [l, r];
        self.delay_idx += 1;
        if self.delay_idx == self.lookahead_frames {
            self.delay_idx = 0;
        }

        let in_peak = if stereo {
            l.abs().max(r.abs())
        } else {
            l.abs()
        };
        let window_peak = self.push_lookahead_peak(in_peak);
        let target_peak_gain = if window_peak > self.peak_ceiling {
            f64::from(self.peak_ceiling) / f64::from(window_peak)
        } else {
            1.0
        };
        if target_peak_gain < self.peak_gain {
            self.peak_gain += (1.0 - self.peak_attack_coeff) * (target_peak_gain - self.peak_gain);
        } else {
            self.peak_gain += (1.0 - self.peak_release_coeff) * (target_peak_gain - self.peak_gain);
            if target_peak_gain == 1.0 && 1.0 - self.peak_gain < 1e-6 {
                self.peak_gain = 1.0;
            }
        }

        // 2. Update 20 ms sliding short-term RMS window (re-summed on wrap for zero drift).
        let frame_energy = if stereo {
            0.5 * (f64::from(l) * f64::from(l) + f64::from(r) * f64::from(r))
        } else {
            f64::from(l) * f64::from(l)
        };
        let old_energy = self.rms_sq_ring[self.rms_idx];
        self.rms_sq_ring[self.rms_idx] = frame_energy;
        self.rms_idx += 1;
        if self.rms_idx == self.rms_sq_ring.len() {
            self.rms_idx = 0;
            self.rms_sq_sum = self.rms_sq_ring.iter().copied().sum();
        } else {
            self.rms_sq_sum = (self.rms_sq_sum - old_energy + frame_energy).max(0.0);
        }

        let rms = (self.rms_sq_sum / self.rms_sq_ring.len() as f64).sqrt();
        let target_rms_gain = if rms > f64::from(self.rms_ceiling) {
            f64::from(self.rms_ceiling) / rms
        } else {
            1.0
        };
        if target_rms_gain < self.rms_gain {
            self.rms_gain += (1.0 - self.rms_attack_coeff) * (target_rms_gain - self.rms_gain);
        } else {
            self.rms_gain += (1.0 - self.rms_release_coeff) * (target_rms_gain - self.rms_gain);
            if target_rms_gain == 1.0 && 1.0 - self.rms_gain < 1e-6 {
                self.rms_gain = 1.0;
            }
        }

        // 3. Apply linked peak/RMS gain to the delayed frame with hard ceiling guarantee.
        let mut gain = self.peak_gain.min(self.rms_gain);
        let delayed_peak = if stereo {
            delayed[0].abs().max(delayed[1].abs())
        } else {
            delayed[0].abs()
        };
        if f64::from(delayed_peak) * gain > f64::from(self.peak_ceiling) && delayed_peak > 0.0 {
            let safe_gain = f64::from(self.peak_ceiling) / f64::from(delayed_peak);
            gain = gain.min(safe_gain);
            self.peak_gain = self.peak_gain.min(safe_gain);
        }
        let g = gain as f32;
        if stereo {
            [
                (delayed[0] * g).clamp(-self.peak_ceiling, self.peak_ceiling),
                (delayed[1] * g).clamp(-self.peak_ceiling, self.peak_ceiling),
            ]
        } else {
            [
                (delayed[0] * g).clamp(-self.peak_ceiling, self.peak_ceiling),
                0.0,
            ]
        }
    }

    /// Limits a mono or interleaved stereo PCM slice in place with zero heap allocations.
    pub fn process_in_place(&mut self, samples: &mut [f32]) {
        match self.channels {
            AudioChannels::Mono => {
                for s in samples.iter_mut() {
                    *s = self.process_frame_pair(*s, 0.0, false)[0];
                }
            }
            AudioChannels::Stereo => {
                for pair in samples.as_chunks_mut::<2>().0 {
                    let out = self.process_frame_pair(pair[0], pair[1], true);
                    pair[0] = out[0];
                    pair[1] = out[1];
                }
            }
        }
    }
}

/// Always-on receiver-side voice ear-protection chain:
/// `DcBlocker -> TransientDeclicker -> EarProtectionLimiter (-3.0 dBFS peak / -10.0 dBFS RMS)`.
///
/// Pre-allocated and zero-allocation per sample; intended strictly for `AudioTrackRole::Voice`
/// streams (never for `ScreenShareAudio` or soundboard).
#[derive(Debug, Clone)]
pub struct VoiceSafetyProcessor {
    dc_blocker: DcBlocker,
    declicker: TransientDeclicker,
    limiter: EarProtectionLimiter,
}

impl VoiceSafetyProcessor {
    pub fn new(sample_rate_hz: f32, channels: AudioChannels) -> Self {
        Self {
            dc_blocker: DcBlocker::new(sample_rate_hz, channels),
            declicker: TransientDeclicker::new(sample_rate_hz, channels),
            limiter: EarProtectionLimiter::new(sample_rate_hz, channels),
        }
    }

    #[inline]
    pub fn new_48khz(channels: AudioChannels) -> Self {
        Self::new(CANONICAL_AUDIO_SAMPLE_RATE_HZ as f32, channels)
    }

    #[inline]
    pub fn reset(&mut self) {
        self.dc_blocker.reset();
        self.declicker.reset();
        self.limiter.reset();
    }

    #[inline]
    pub fn process_in_place(&mut self, samples: &mut [f32]) {
        self.dc_blocker.process_in_place(samples);
        self.declicker.process_in_place(samples);
        self.limiter.process_in_place(samples);
    }
}

/// Hard peak safety ceiling for sender microphone limiting (`-1.5 dBFS` linear ≈ `0.8414`).
pub const MIC_SAFETY_LIMITER_CEILING: f32 = 0.8414;

/// Default attack time constant (milliseconds) for [`MicSafetyLimiter`].
const MIC_SAFETY_LIMITER_ATTACK_MS: f32 = 0.5;
/// Default release time constant (milliseconds) for [`MicSafetyLimiter`].
const MIC_SAFETY_LIMITER_RELEASE_MS: f32 = 100.0;

/// Zero-allocation fast-attack / smooth-release safety peak limiter for sender microphone audio.
///
/// Leaves normal speech below `ceiling` completely untouched (`gain == 1.0`), while clamping
/// sudden screams, mic bumps, or `4.0×` input gain spikes strictly within `[-ceiling, ceiling]`
/// from the very first sample and smoothly recovering afterward.
#[derive(Debug, Clone, Copy)]
pub struct MicSafetyLimiter {
    ceiling: f32,
    attack_coeff: f64,
    release_coeff: f64,
    gain: f64,
}

impl Default for MicSafetyLimiter {
    fn default() -> Self {
        Self::new(
            CANONICAL_AUDIO_SAMPLE_RATE_HZ as f32,
            MIC_SAFETY_LIMITER_CEILING,
            MIC_SAFETY_LIMITER_ATTACK_MS,
            MIC_SAFETY_LIMITER_RELEASE_MS,
        )
    }
}

impl MicSafetyLimiter {
    /// Creates a limiter configured for `sample_rate_hz`, linear `ceiling`, `attack_ms`, and `release_ms`.
    pub fn new(sample_rate_hz: f32, ceiling: f32, attack_ms: f32, release_ms: f32) -> Self {
        let sr = if sample_rate_hz.is_finite() && sample_rate_hz > 0.0 {
            f64::from(sample_rate_hz)
        } else {
            f64::from(CANONICAL_AUDIO_SAMPLE_RATE_HZ)
        };
        let ceil = if ceiling.is_finite() && ceiling > 0.0 {
            ceiling.clamp(0.05, 1.0)
        } else {
            MIC_SAFETY_LIMITER_CEILING
        };
        let coeff = |ms: f32| -> f64 {
            if !ms.is_finite() || ms <= 0.0 {
                0.0
            } else {
                (-1.0 / (sr * f64::from(ms) * 0.001)).exp()
            }
        };
        Self {
            ceiling: ceil,
            attack_coeff: coeff(attack_ms),
            release_coeff: coeff(release_ms),
            gain: 1.0,
        }
    }

    /// Current linear gain multiplier applied by the limiter (`(0.0, 1.0]`).
    #[inline]
    pub fn current_gain(&self) -> f32 {
        self.gain as f32
    }

    /// Configured linear ceiling.
    #[inline]
    pub fn ceiling(&self) -> f32 {
        self.ceiling
    }

    /// Resets the limiter envelope back to unity gain (`1.0`).
    #[inline]
    pub fn reset(&mut self) {
        self.gain = 1.0;
    }

    /// Processes a single PCM sample in zero allocations with NaN/Inf sanitization.
    #[inline]
    pub fn process_sample(&mut self, sample: f32) -> f32 {
        if !sample.is_finite() {
            return 0.0;
        }
        let abs = sample.abs();
        let target_gain = if abs > self.ceiling {
            f64::from(self.ceiling) / f64::from(abs)
        } else {
            1.0
        };
        if target_gain < self.gain {
            // Fast attack + instantaneous sample-1 ceiling clamp so spikes never overshoot.
            let smoothed = self.gain + (1.0 - self.attack_coeff) * (target_gain - self.gain);
            self.gain = smoothed.min(target_gain);
        } else {
            self.gain += (1.0 - self.release_coeff) * (target_gain - self.gain);
            if target_gain == 1.0 && 1.0 - self.gain < 1e-6 {
                self.gain = 1.0;
            }
        }
        (sample * self.gain as f32).clamp(-self.ceiling, self.ceiling)
    }

    /// Limits a slice of PCM samples in place with zero heap allocations.
    #[inline]
    pub fn process_in_place(&mut self, samples: &mut [f32]) {
        for s in samples.iter_mut() {
            *s = self.process_sample(*s);
        }
    }
}

/// Applies gain with NaN sanitization and smooth soft-limiting into `[-1.0, 1.0]`.
#[inline]
pub fn apply_soft_limited_gain(sample: f32, gain: f32) -> f32 {
    if !sample.is_finite() || !gain.is_finite() {
        return 0.0;
    }
    let scaled = sample * gain;
    const KNEE: f32 = 0.85;
    let abs = scaled.abs();
    if abs <= KNEE {
        scaled
    } else {
        let excess = abs - KNEE;
        let headroom = 1.0 - KNEE;
        let compressed = KNEE + headroom * (excess / (excess + headroom));
        compressed.copysign(scaled).clamp(-1.0, 1.0)
    }
}

/// Downmixes or upmixes interleaved PCM with `src_channels` into interleaved stereo `f32`.
///
/// - 1 channel -> duplicated `[L, L]`
/// - 2 channels -> direct copy
/// - 3+ channels (e.g. 5.1 / 7.1) -> ITU-style fold-down of L/R, center (`0.707`), and surrounds (`0.5`), clamped to `[-1.0, 1.0]`.
pub fn downmix_to_stereo(
    samples: &[f32],
    src_channels: usize,
) -> Result<Vec<f32>, MediaValidationError> {
    if src_channels == 0 {
        return Err(MediaValidationError::InvalidChannelCount {
            channels: src_channels,
        });
    }
    if !samples.len().is_multiple_of(src_channels) {
        return Err(MediaValidationError::UnalignedAudioSamples {
            len: samples.len(),
            channels: src_channels,
        });
    }

    match src_channels {
        1 => Ok(mono_to_stereo(samples)),
        2 => Ok(samples.to_vec()),
        _ => {
            const CENTER_GAIN: f32 = std::f32::consts::FRAC_1_SQRT_2;
            const SURROUND_GAIN: f32 = 0.5;
            let frames = samples.len() / src_channels;
            let mut out = Vec::with_capacity(frames * 2);
            for frame in samples.chunks_exact(src_channels) {
                let mut left = frame[0];
                let mut right = frame[1];
                if src_channels >= 3 {
                    let center = frame[2] * CENTER_GAIN;
                    left += center;
                    right += center;
                }
                // Channel index 3 is usually LFE; skip heavy LFE boost and fold rear/side pairs.
                let mut idx = 4;
                while idx + 1 < src_channels {
                    left += frame[idx] * SURROUND_GAIN;
                    right += frame[idx + 1] * SURROUND_GAIN;
                    idx += 2;
                }
                out.push(left.clamp(-1.0, 1.0));
                out.push(right.clamp(-1.0, 1.0));
            }
            Ok(out)
        }
    }
}

/// Converts signed 16-bit integer PCM samples to normalized `[-1.0, 1.0]` `f32`.
pub fn pcm_i16_to_f32(samples: &[i16]) -> Vec<f32> {
    samples.iter().map(|&s| f32::from(s) / 32768.0).collect()
}

/// Converts signed 32-bit integer PCM samples to normalized `[-1.0, 1.0]` `f32`.
pub fn pcm_s32_to_f32(samples: &[i32]) -> Vec<f32> {
    samples
        .iter()
        .map(|&s| (s as f64 / 2_147_483_648.0) as f32)
        .collect()
}

/// Safely decodes little-endian `f32` PCM bytes without `unsafe` pointer casts.
pub fn pcm_le_f32_bytes_to_vec(bytes: &[u8]) -> Result<Vec<f32>, MediaValidationError> {
    if !bytes.len().is_multiple_of(4) {
        return Err(MediaValidationError::UnalignedByteSlice { len: bytes.len() });
    }
    let mut out = Vec::with_capacity(bytes.len() / 4);
    let (chunks, _) = bytes.as_chunks::<4>();
    for &chunk in chunks {
        out.push(f32::from_le_bytes(chunk));
    }
    Ok(out)
}

/// Converts interleaved `f32` PCM to the requested [`AudioChannels`] layout.
pub fn convert_interleaved_channels(
    samples: &[f32],
    src_channels: usize,
    dst_channels: AudioChannels,
) -> Result<Vec<f32>, MediaValidationError> {
    if src_channels == 0 {
        return Err(MediaValidationError::InvalidChannelCount {
            channels: src_channels,
        });
    }
    if !samples.len().is_multiple_of(src_channels) {
        return Err(MediaValidationError::UnalignedAudioSamples {
            len: samples.len(),
            channels: src_channels,
        });
    }

    match dst_channels {
        AudioChannels::Stereo => downmix_to_stereo(samples, src_channels),
        AudioChannels::Mono => {
            if src_channels == 1 {
                Ok(samples.to_vec())
            } else {
                let stereo = downmix_to_stereo(samples, src_channels)?;
                stereo_to_mono(&stereo)
            }
        }
    }
}

/// One-shot linear resampler for interleaved `f32` PCM buffers.
pub fn resample_interleaved_linear(
    samples: &[f32],
    channels: AudioChannels,
    from_hz: u32,
    to_hz: u32,
) -> Result<Vec<f32>, MediaValidationError> {
    if from_hz == 0 {
        return Err(MediaValidationError::InvalidSampleRate {
            sample_rate_hz: from_hz,
        });
    }
    if to_hz == 0 {
        return Err(MediaValidationError::InvalidSampleRate {
            sample_rate_hz: to_hz,
        });
    }
    let ch = channels.count();
    if !samples.len().is_multiple_of(ch) {
        return Err(MediaValidationError::UnalignedAudioSamples {
            len: samples.len(),
            channels: ch,
        });
    }
    if samples.is_empty() || from_hz == to_hz {
        return Ok(samples.to_vec());
    }

    let in_frames = samples.len() / ch;
    let out_frames =
        ((in_frames as u128 * u128::from(to_hz)) / u128::from(from_hz)).max(1) as usize;
    let step = f64::from(from_hz) / f64::from(to_hz);

    let mut out = Vec::with_capacity(out_frames * ch);
    for out_idx in 0..out_frames {
        let pos = out_idx as f64 * step;
        let idx0 = (pos.floor() as usize).min(in_frames - 1);
        let idx1 = (idx0 + 1).min(in_frames - 1);
        let frac = (pos - idx0 as f64) as f32;
        for c in 0..ch {
            let s0 = samples[idx0 * ch + c];
            let s1 = samples[idx1 * ch + c];
            out.push(s0 + (s1 - s0) * frac);
        }
    }
    Ok(out)
}

/// Stateful linear resampler preserving fractional cursor and boundary frame across chunks.
#[derive(Debug, Clone)]
pub struct LinearResampler {
    channels: AudioChannels,
    from_hz: u32,
    to_hz: u32,
    prev_frame: Vec<f32>,
    has_prev: bool,
    phase: f64,
}

impl LinearResampler {
    pub fn new(
        channels: AudioChannels,
        from_hz: u32,
        to_hz: u32,
    ) -> Result<Self, MediaValidationError> {
        if from_hz == 0 {
            return Err(MediaValidationError::InvalidSampleRate {
                sample_rate_hz: from_hz,
            });
        }
        if to_hz == 0 {
            return Err(MediaValidationError::InvalidSampleRate {
                sample_rate_hz: to_hz,
            });
        }
        Ok(Self {
            channels,
            from_hz,
            to_hz,
            prev_frame: vec![0.0; channels.count()],
            has_prev: false,
            phase: 0.0,
        })
    }

    /// Resamples the next contiguous interleaved chunk, returning `to_hz` samples.
    pub fn process(&mut self, input: &[f32]) -> Result<Vec<f32>, MediaValidationError> {
        let ch = self.channels.count();
        if !input.len().is_multiple_of(ch) {
            return Err(MediaValidationError::UnalignedAudioSamples {
                len: input.len(),
                channels: ch,
            });
        }
        if input.is_empty() {
            return Ok(Vec::new());
        }
        if self.from_hz == self.to_hz {
            return Ok(input.to_vec());
        }

        let in_frames = input.len() / ch;
        let mut out = Vec::with_capacity(
            ((in_frames as u128 * u128::from(self.to_hz)) / u128::from(self.from_hz) + 2) as usize
                * ch,
        );
        self.process_into_bounded(input, &mut out)?;
        Ok(out)
    }

    /// Resamples the next contiguous interleaved chunk into a pre-allocated `out` buffer without
    /// reallocating past `out.capacity()`.
    pub fn process_into_bounded(
        &mut self,
        input: &[f32],
        out: &mut Vec<f32>,
    ) -> Result<(), MediaValidationError> {
        out.clear();
        let ch = self.channels.count();
        if !input.len().is_multiple_of(ch) {
            return Err(MediaValidationError::UnalignedAudioSamples {
                len: input.len(),
                channels: ch,
            });
        }
        if input.is_empty() {
            return Ok(());
        }
        if self.from_hz == self.to_hz {
            let max_samples = ((out.capacity() / ch) * ch).min(input.len());
            out.extend_from_slice(&input[..max_samples]);
            return Ok(());
        }

        let in_frames = input.len() / ch;
        let step = f64::from(self.from_hz) / f64::from(self.to_hz);
        let max_out_samples = (out.capacity() / ch) * ch;

        // Index space: if `has_prev`, index -1 refers to `self.prev_frame`, 0..in_frames refers to `input`.
        while self.phase < (in_frames as f64 - 1.0) {
            let idx0_f = self.phase.floor();
            let idx0 = idx0_f as isize;
            let idx1 = idx0 + 1;
            let frac = (self.phase - idx0_f) as f32;

            if out.len() + ch <= max_out_samples {
                for c in 0..ch {
                    let s0 = if idx0 < 0 {
                        if self.has_prev {
                            self.prev_frame[c]
                        } else {
                            input[c]
                        }
                    } else {
                        input[idx0 as usize * ch + c]
                    };
                    let s1 = if idx1 < 0 {
                        if self.has_prev {
                            self.prev_frame[c]
                        } else {
                            input[c]
                        }
                    } else {
                        input[idx1 as usize * ch + c]
                    };
                    out.push(s0 + (s1 - s0) * frac);
                }
            }

            self.phase += step;
        }

        self.phase -= in_frames as f64;
        self.prev_frame
            .copy_from_slice(&input[(in_frames - 1) * ch..]);
        self.has_prev = true;
        Ok(())
    }
}

/// Measured RMS and peak amplitude levels for VAD meters and soundboard peak limiting.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AudioLevel {
    pub rms: f32,
    pub peak: f32,
    pub rms_dbfs: f32,
    pub peak_dbfs: f32,
}

/// Computes linear RMS/peak and dBFS meters for an interleaved PCM slice.
pub fn compute_audio_level(samples: &[f32]) -> AudioLevel {
    if samples.is_empty() {
        return AudioLevel {
            rms: 0.0,
            peak: 0.0,
            rms_dbfs: SILENCE_DBFS,
            peak_dbfs: SILENCE_DBFS,
        };
    }

    let mut sum_sq = 0.0f64;
    let mut peak = 0.0f32;
    for &s in samples {
        let abs = s.abs();
        if abs > peak {
            peak = abs;
        }
        sum_sq += f64::from(s) * f64::from(s);
    }

    let rms = (sum_sq / samples.len() as f64).sqrt() as f32;
    AudioLevel {
        rms,
        peak,
        rms_dbfs: linear_to_dbfs(rms),
        peak_dbfs: linear_to_dbfs(peak),
    }
}

#[inline]
fn linear_to_dbfs(amp: f32) -> f32 {
    if amp <= 1.0e-6 {
        SILENCE_DBFS
    } else {
        (20.0 * amp.log10()).max(SILENCE_DBFS)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn raw_audio_frame_validates_rate_and_alignment() {
        let ok = RawAudioFrame::new_48khz(AudioChannels::Stereo, vec![0.1, -0.1, 0.2, -0.2], 42)
            .expect("aligned 48 kHz stereo frame");
        assert_eq!(ok.frame_count(), 2);
        assert_eq!(ok.duration_us(), 41);

        assert_eq!(
            RawAudioFrame::new(44_100, AudioChannels::Stereo, vec![0.0, 0.0], 0).unwrap_err(),
            MediaValidationError::UnsupportedSampleRate {
                sample_rate_hz: 44_100
            }
        );
        assert_eq!(
            RawAudioFrame::new_48khz(AudioChannels::Stereo, vec![0.1, 0.2, 0.3], 0).unwrap_err(),
            MediaValidationError::UnalignedAudioSamples {
                len: 3,
                channels: 2
            }
        );
    }

    #[test]
    fn channel_conversion_and_downmix_work() {
        assert_eq!(mono_to_stereo(&[0.25, -0.5]), vec![0.25, 0.25, -0.5, -0.5]);
        assert_eq!(
            stereo_to_mono(&[0.2, 0.6, -0.4, 0.4]).unwrap(),
            vec![0.4, 0.0]
        );
        assert_eq!(
            stereo_to_mono(&[0.1]).unwrap_err(),
            MediaValidationError::UnalignedAudioSamples {
                len: 1,
                channels: 2
            }
        );

        // 5.1 surround: [FL, FR, FC, LFE, RL, RR]
        let surround = [0.2, 0.4, 0.5, 0.9, 0.2, -0.2];
        let stereo = downmix_to_stereo(&surround, 6).expect("5.1 downmix");
        assert_eq!(stereo.len(), 2);
        assert!((stereo[0] - (0.2 + 0.5 * std::f32::consts::FRAC_1_SQRT_2 + 0.1)).abs() < 1e-5);
        assert!((stereo[1] - (0.4 + 0.5 * std::f32::consts::FRAC_1_SQRT_2 - 0.1)).abs() < 1e-5);

        assert_eq!(
            downmix_to_stereo(&[0.0], 0).unwrap_err(),
            MediaValidationError::InvalidChannelCount { channels: 0 }
        );
    }

    #[test]
    fn pcm_sample_decoders_work() {
        let f = pcm_i16_to_f32(&[0, i16::MAX, i16::MIN]);
        assert_eq!(f[0], 0.0);
        assert!(f[1] > 0.999);
        assert_eq!(f[2], -1.0);

        let s32 = pcm_s32_to_f32(&[0, i32::MIN]);
        assert_eq!(s32[0], 0.0);
        assert_eq!(s32[1], -1.0);

        let mut bytes = Vec::new();
        bytes.extend_from_slice(&0.5f32.to_le_bytes());
        bytes.extend_from_slice(&(-0.25f32).to_le_bytes());
        assert_eq!(pcm_le_f32_bytes_to_vec(&bytes).unwrap(), vec![0.5, -0.25]);
        assert_eq!(
            pcm_le_f32_bytes_to_vec(&[1, 2, 3]).unwrap_err(),
            MediaValidationError::UnalignedByteSlice { len: 3 }
        );
    }

    #[test]
    fn linear_resampler_one_shot_and_stateful_streaming() {
        // Identity passthrough
        let passthrough = resample_interleaved_linear(
            &[0.1, -0.1, 0.2, -0.2],
            AudioChannels::Stereo,
            48_000,
            48_000,
        )
        .unwrap();
        assert_eq!(passthrough, vec![0.1, -0.1, 0.2, -0.2]);

        // 44.1 kHz -> 48 kHz 100ms ramp
        let in_frames = 4410usize;
        let ramp: Vec<f32> = (0..in_frames)
            .flat_map(|i| {
                let v = i as f32 / in_frames as f32;
                [v, -v]
            })
            .collect();
        let resampled =
            resample_interleaved_linear(&ramp, AudioChannels::Stereo, 44_100, 48_000).unwrap();
        assert_eq!(resampled.len(), 4800 * 2);
        assert!(resampled[0].abs() < 1e-6);
        assert!(resampled[resampled.len() - 2] > 0.99);

        // Stateful resampler preserves continuity across chunk splits
        let mut streaming = LinearResampler::new(AudioChannels::Mono, 24_000, 48_000).unwrap();
        let chunk_a: Vec<f32> = (0..10).map(|i| i as f32 * 0.1).collect();
        let chunk_b: Vec<f32> = (10..20).map(|i| i as f32 * 0.1).collect();
        let mut out_a = streaming.process(&chunk_a).unwrap();
        let out_b = streaming.process(&chunk_b).unwrap();
        out_a.extend_from_slice(&out_b);
        assert!(out_a.len() >= 37);
        for w in out_a.windows(2) {
            assert!(w[1] >= w[0] - 1e-6, "monotonic across chunk boundary");
        }

        assert_eq!(
            LinearResampler::new(AudioChannels::Mono, 0, 48_000).unwrap_err(),
            MediaValidationError::InvalidSampleRate { sample_rate_hz: 0 }
        );
    }

    #[test]
    fn audio_level_measures_silence_and_full_scale() {
        let silent = compute_audio_level(&[0.0, 0.0, 0.0, 0.0]);
        assert_eq!(silent.rms, 0.0);
        assert_eq!(silent.peak, 0.0);
        assert_eq!(silent.rms_dbfs, SILENCE_DBFS);

        let full = compute_audio_level(&[1.0, -1.0]);
        assert!((full.rms - 1.0).abs() < 1e-6);
        assert!((full.peak - 1.0).abs() < 1e-6);
        assert!(full.rms_dbfs.abs() < 1e-4);
    }

    #[test]
    fn smart_stereo_folder_avoids_single_sided_drop_and_preserves_balanced_stereo() {
        let mut out = Vec::new();

        // 1. Left-only mic (R silent) stays at full amplitude after hysteresis (no -6 dB drop).
        let mut folder = SmartStereoToMonoFolder::default();
        let left_only: Vec<f32> = (0..480).flat_map(|_| [0.4_f32, 0.0_f32]).collect();
        for _ in 0..8 {
            folder.fold_into(&left_only, &mut out);
        }
        assert_eq!(folder.mode(), StereoFoldMode::LeftOnly);
        assert!((out[0] - 0.4).abs() < 1e-4);

        // 2. Right-only mic (L silent) latches RightOnly without -6 dB drop.
        let mut r_folder = SmartStereoToMonoFolder::default();
        let right_only: Vec<f32> = (0..480).flat_map(|_| [0.0_f32, 0.35_f32]).collect();
        for _ in 0..8 {
            r_folder.fold_into(&right_only, &mut out);
        }
        assert_eq!(r_folder.mode(), StereoFoldMode::RightOnly);
        assert!((out[0] - 0.35).abs() < 1e-4);

        // 3. Balanced stereo stays in Balanced mode using 0.5 * (L + R) with zero boost.
        let mut b_folder = SmartStereoToMonoFolder::default();
        let balanced: Vec<f32> = (0..480).flat_map(|_| [0.3_f32, 0.3_f32]).collect();
        for _ in 0..8 {
            b_folder.fold_into(&balanced, &mut out);
        }
        assert_eq!(b_folder.mode(), StereoFoldMode::Balanced);
        assert!((out[0] - 0.3).abs() < 1e-4);
    }

    #[test]
    fn soft_limited_gain_clamps_peaks_and_sanitizes_non_finite() {
        assert_eq!(apply_soft_limited_gain(f32::NAN, 1.0), 0.0);
        assert_eq!(apply_soft_limited_gain(0.5, f32::INFINITY), 0.0);
        assert!((apply_soft_limited_gain(0.2, 2.0) - 0.4).abs() < 1e-6);
        let loud = apply_soft_limited_gain(0.95, 4.0);
        assert!(loud > 0.85 && loud <= 1.0);
        let neg_loud = apply_soft_limited_gain(-0.95, 4.0);
        assert!((-1.0..-0.85).contains(&neg_loud));
    }

    #[test]
    fn mic_safety_limiter_protects_ears_and_leaves_normal_speech_untouched() {
        let mut limiter = MicSafetyLimiter::default();
        assert!((limiter.ceiling() - MIC_SAFETY_LIMITER_CEILING).abs() < 1e-6);

        // 1. Normal speech below -1.5 dBFS passes through untouched at unity gain.
        let mut speech = [0.0_f32, 0.15, -0.32, 0.55, -0.7, 0.8];
        let expected = speech;
        limiter.process_in_place(&mut speech);
        assert_eq!(speech, expected);
        assert_eq!(limiter.current_gain(), 1.0);

        // 2. Sudden scream/bump at 4.0x gain is capped strictly <= ceiling from sample 1.
        let mut yell = [3.8_f32; 480];
        yell[0] = -3.9;
        limiter.process_in_place(&mut yell);
        for &s in &yell {
            assert!(
                s.is_finite() && s.abs() <= MIC_SAFETY_LIMITER_CEILING,
                "sample {s} exceeded safety ceiling {}",
                MIC_SAFETY_LIMITER_CEILING
            );
        }
        assert!(limiter.current_gain() < 0.25);

        // 3. Smooth release recovers toward unity gain without abrupt snap.
        let gain_after_yell = limiter.current_gain();
        let mut tail = vec![0.0_f32; 480]; // 10 ms at 48 kHz
        limiter.process_in_place(&mut tail);
        assert!(limiter.current_gain() > gain_after_yell);
        assert!(limiter.current_gain() < 1.0);

        // 4. Long quiet period fully recovers to unity gain.
        let mut silence = vec![0.0_f32; 48_000 * 2];
        limiter.process_in_place(&mut silence);
        assert!((limiter.current_gain() - 1.0).abs() < 1e-4);

        // 5. NaN / Inf sanitized cleanly to 0.0.
        assert_eq!(limiter.process_sample(f32::NAN), 0.0);
        assert_eq!(limiter.process_sample(f32::INFINITY), 0.0);
        assert_eq!(limiter.process_sample(f32::NEG_INFINITY), 0.0);
    }

    #[test]
    fn voice_high_pass_filter_strips_dc_and_sub_80hz_while_passing_voice_band() {
        let sr = CANONICAL_AUDIO_SAMPLE_RATE_HZ as f32;

        // 1. +1.0 DC step decays cleanly to ~0 with zero NaN/Inf/denormal drift.
        let mut hpf = VoiceHighPassFilter::new_48khz(AudioChannels::Mono);
        let mut dc_step = vec![1.0_f32; 4_800]; // 100 ms
        hpf.process_in_place(&mut dc_step);
        assert!(dc_step.iter().all(|s| s.is_finite()));
        let tail_rms = compute_audio_level(&dc_step[3_600..]).rms;
        assert!(
            tail_rms < 0.01,
            "expected +1.0 DC step to decay near zero, got tail_rms={tail_rms}"
        );

        // NaN/Inf sanitization + silent tail denormal safety.
        let mut nasty = [f32::NAN, f32::INFINITY, f32::NEG_INFINITY, 0.0, 0.0];
        hpf.process_in_place(&mut nasty);
        assert!(nasty.iter().all(|s| s.is_finite()));

        // Helper: measure steady-state gain in dB at a given frequency (Hz).
        let measure_gain_db = |freq_hz: f32| -> f32 {
            let mut f = VoiceHighPassFilter::new_48khz(AudioChannels::Mono);
            let total = 24_000; // 500 ms
            let mut sig: Vec<f32> = (0..total)
                .map(|i| 0.5 * (2.0 * std::f32::consts::PI * freq_hz * (i as f32) / sr).sin())
                .collect();
            let in_rms = compute_audio_level(&sig[12_000..]).rms;
            f.process_in_place(&mut sig);
            assert!(sig.iter().all(|s| s.is_finite()));
            let out_rms = compute_audio_level(&sig[12_000..]).rms;
            20.0 * (out_rms / in_rms).log10()
        };

        // 2. Heavy attenuation at 20 Hz and 40 Hz sub-80 Hz thumps.
        let g20 = measure_gain_db(20.0);
        let g40 = measure_gain_db(40.0);
        assert!(g20 <= -22.0, "expected <= -22 dB at 20 Hz, got {g20:.2} dB");
        assert!(g40 <= -11.0, "expected <= -11 dB at 40 Hz, got {g40:.2} dB");

        // 3. Clean transparent passband across 300 Hz - 4 kHz voice band.
        for freq in [300.0_f32, 1_000.0, 4_000.0] {
            let g = measure_gain_db(freq);
            assert!(
                g > -0.5 && g < 0.2,
                "expected voice band {freq} Hz within [-0.5, 0.2] dB, got {g:.2} dB"
            );
        }
    }

    #[test]
    fn transient_declicker_and_ear_protection_limiter_clamp_bursts_and_preserve_speech() {
        let sr = CANONICAL_AUDIO_SAMPLE_RATE_HZ as f32;

        // 1. Rail-to-rail 0 dBFS jack-unplug burst / square wave is clamped to <= -3.0 dBFS peak
        //    and <= -10.0 dBFS short-term RMS with zero NaN/Inf.
        let mut declicker = TransientDeclicker::new_48khz(AudioChannels::Mono);
        let mut limiter = EarProtectionLimiter::new_48khz(AudioChannels::Mono);
        assert!((96..=144).contains(&limiter.lookahead_frames()));

        // Alternating 1 kHz 0 dBFS square wave (rail-to-rail jumps + sustained 0 dBFS energy).
        let mut burst: Vec<f32> = (0..9_600)
            .map(|i| if (i / 24) % 2 == 0 { 1.0_f32 } else { -1.0_f32 })
            .collect();
        burst[0] = f32::NAN;
        burst[1] = f32::INFINITY;
        declicker.process_in_place(&mut burst);
        limiter.process_in_place(&mut burst);

        assert!(burst.iter().all(|s| s.is_finite()));
        let peak = burst.iter().fold(0.0_f32, |a, &s| a.max(s.abs()));
        assert!(
            peak <= EAR_PROTECTION_PEAK_CEILING + 1e-5,
            "peak {peak} exceeded -3.0 dBFS ceiling ({EAR_PROTECTION_PEAK_CEILING})"
        );

        // Sustained 0 dBFS sine wave directly into EarProtectionLimiter (bypasses slew declicker
        // since 1 kHz sine slew is < 0.85) verifies both -3.0 dBFS peak AND -10.0 dBFS RMS clamp.
        limiter.reset();
        let mut scream: Vec<f32> = (0..9_600) // 200 ms
            .map(|i| (2.0 * std::f32::consts::PI * 1_000.0 * (i as f32) / sr).sin())
            .collect();
        limiter.process_in_place(&mut scream);
        assert!(scream.iter().all(|s| s.is_finite()));
        let scream_peak = scream.iter().fold(0.0_f32, |a, &s| a.max(s.abs()));
        assert!(
            scream_peak <= EAR_PROTECTION_PEAK_CEILING + 1e-5,
            "scream peak {scream_peak} exceeded -3.0 dBFS ceiling"
        );
        // After 5 ms attack + 20 ms window settle (~50 ms = 2400 samples), short-term 20 ms RMS <= -10 dBFS.
        let tail_rms = compute_audio_level(&scream[4_800..5_760]).rms;
        assert!(
            tail_rms <= EAR_PROTECTION_RMS_CEILING + 0.015,
            "sustained 0 dBFS scream RMS {tail_rms:.4} exceeded -10.0 dBFS ceiling ({EAR_PROTECTION_RMS_CEILING})"
        );

        // 2. Normal -18 dBFS speech passes transparently (unity gain after 2.5 ms lookahead).
        declicker.reset();
        limiter.reset();
        let amp = 0.12589_f32 * std::f32::consts::SQRT_2; // -18.0 dBFS RMS sine (~0.178 peak)
        let speech_orig: Vec<f32> = (0..4_800)
            .map(|i| amp * (2.0 * std::f32::consts::PI * 600.0 * (i as f32) / sr).sin())
            .collect();
        let mut speech = speech_orig.clone();
        declicker.process_in_place(&mut speech);
        limiter.process_in_place(&mut speech);
        let in_rms = compute_audio_level(&speech_orig[1_000..4_000]).rms;
        let out_rms = compute_audio_level(&speech[1_000..4_000]).rms;
        let diff_db = (20.0 * (out_rms / in_rms).log10()).abs();
        assert!(
            diff_db < 0.05 && (limiter.current_gain() - 1.0).abs() < 1e-5,
            "normal -18 dBFS speech must pass transparently: diff_db={diff_db:.4} gain={}",
            limiter.current_gain()
        );

        // 3. Single-sample rail-to-rail click (0 -> +1.0 -> 0) is suppressed by TransientDeclicker.
        declicker.reset();
        let mut click = vec![0.0_f32; 480];
        click[100] = 1.0;
        declicker.process_in_place(&mut click);
        assert!(
            click[100].abs() < 0.05,
            "single-sample +1.0 click must be ducked, got {}",
            click[100]
        );
    }
}
