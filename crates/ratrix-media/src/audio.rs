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
}
