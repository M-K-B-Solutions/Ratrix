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
        })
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
        let step = f64::from(self.from_hz) / f64::from(self.to_hz);
        let mut out = Vec::with_capacity(
            ((in_frames as u128 * u128::from(self.to_hz)) / u128::from(self.from_hz) + 2) as usize
                * ch,
        );

        // Index space: if `has_prev`, index -1 refers to `self.prev_frame`, 0..in_frames refers to `input`.
        while self.phase < (in_frames as f64 - 1.0) {
            let idx0_f = self.phase.floor();
            let idx0 = idx0_f as isize;
            let idx1 = idx0 + 1;
            let frac = (self.phase - idx0_f) as f32;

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

            self.phase += step;
        }

        self.phase -= in_frames as f64;
        self.prev_frame
            .copy_from_slice(&input[(in_frames - 1) * ch..]);
        self.has_prev = true;
        Ok(out)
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
}
