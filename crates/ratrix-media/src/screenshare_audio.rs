#![forbid(unsafe_code)]

//! Desktop system/application audio loopback capture and 48 kHz stereo `i16` PCM normalization.
//!
//! Feeds LiveKit's `TrackSource::ScreenshareAudio` `NativeAudioSource` with exact 10 ms
//! (`480` frames/channel = `960` interleaved `i16` samples) packets while guaranteeing clean
//! thread shutdown and zero lingering PipeWire/WASAPI resources on stop or drop.

use std::sync::{
    atomic::{AtomicU32, Ordering},
    Arc,
};

use crate::{
    audio::{
        convert_interleaved_channels, AudioChannels, LinearResampler, RawAudioFrame,
        CANONICAL_AUDIO_SAMPLE_RATE_HZ,
    },
    channel::{FrameReceiver, DEFAULT_AUDIO_QUEUE_CAPACITY},
    error::{MediaError, MediaValidationError},
    traits::{AppAudioCaptureRequest, AppAudioCaptureSource, AppAudioTarget, AudioCaptureSession},
    PlatformAppAudioCapture,
};

/// Canonical sample rate for WebRTC screenshare audio (`48 kHz`).
pub const SCREENSHARE_AUDIO_SAMPLE_RATE_HZ: u32 = CANONICAL_AUDIO_SAMPLE_RATE_HZ;

/// Canonical channel count for screenshare audio (`2` = stereo).
pub const SCREENSHARE_AUDIO_CHANNELS: u32 = 2;

/// Canonical 10 ms frame count per channel at `48 kHz` (`480`).
pub const SCREENSHARE_AUDIO_FRAME_SAMPLES_PER_CHANNEL: usize = 480;

/// Canonical interleaved `i16` sample count per 10 ms stereo WebRTC frame (`480 * 2 = 960`).
pub const SCREENSHARE_AUDIO_FRAME_SAMPLES: usize =
    SCREENSHARE_AUDIO_FRAME_SAMPLES_PER_CHANNEL * SCREENSHARE_AUDIO_CHANNELS as usize;

/// Minimum allowed screenshare audio capture gain (`0.0` = muted).
pub const MIN_SCREENSHARE_AUDIO_GAIN: f32 = 0.0;

/// Maximum allowed screenshare audio capture gain (`2.0` = +6 dB boost).
pub const MAX_SCREENSHARE_AUDIO_GAIN: f32 = 2.0;

/// Default unity screenshare audio capture gain (`1.0`).
pub const DEFAULT_SCREENSHARE_AUDIO_GAIN: f32 = 1.0;

/// PipeWire node name registered for system audio loopback capture.
pub const SCREENSHARE_AUDIO_NODE_NAME: &str = "ratrix-screenshare-audio";

/// Default pre-allocated PCM ring buffer capacity (`500 ms` of 48 kHz stereo `i16`).
pub const DEFAULT_PCM_RING_CAPACITY_SAMPLES: usize = SCREENSHARE_AUDIO_FRAME_SAMPLES * 50;

/// Validates a screenshare audio gain scalar (`0.0..=2.0`, finite).
pub fn validate_screenshare_audio_gain(gain: f32) -> Result<f32, MediaValidationError> {
    if !gain.is_finite()
        || !(MIN_SCREENSHARE_AUDIO_GAIN..=MAX_SCREENSHARE_AUDIO_GAIN).contains(&gain)
    {
        return Err(MediaValidationError::InvalidGain {
            gain_str: format!("{gain}"),
        });
    }
    Ok(gain)
}

/// Converts normalized `f32` PCM samples into clamped `i16` samples scaled by `gain` into `dst`.
pub fn f32_to_i16_with_gain_into(src: &[f32], gain: f32, dst: &mut Vec<i16>) {
    dst.clear();
    dst.reserve(src.len());
    let safe_gain = if gain.is_finite() {
        gain.clamp(MIN_SCREENSHARE_AUDIO_GAIN, MAX_SCREENSHARE_AUDIO_GAIN)
    } else {
        0.0
    };
    for &s in src {
        let scaled = if s.is_finite() {
            (s * safe_gain).clamp(-1.0, 1.0)
        } else {
            0.0
        };
        dst.push((scaled * 32_767.0).round() as i16);
    }
}

/// Converts normalized `f32` PCM samples into clamped `i16` samples scaled by `gain`.
pub fn f32_to_i16_stereo_clamped(src: &[f32], gain: f32) -> Vec<i16> {
    let mut out = Vec::with_capacity(src.len());
    f32_to_i16_with_gain_into(src, gain, &mut out);
    out
}

/// Exact 10 ms (`480` frames/channel = `960` samples) 48 kHz stereo `i16` PCM WebRTC audio frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScreenshareAudioPcmFrame {
    samples: Vec<i16>,
    timestamp_us: u64,
}

impl ScreenshareAudioPcmFrame {
    /// Returns the `960` interleaved stereo `i16` samples.
    #[inline]
    pub fn samples(&self) -> &[i16] {
        &self.samples
    }

    /// Consumes the frame and returns its `960` interleaved stereo `i16` samples.
    #[inline]
    pub fn into_samples(self) -> Vec<i16> {
        self.samples
    }

    #[inline]
    pub const fn sample_rate_hz(&self) -> u32 {
        SCREENSHARE_AUDIO_SAMPLE_RATE_HZ
    }

    #[inline]
    pub const fn channels(&self) -> u32 {
        SCREENSHARE_AUDIO_CHANNELS
    }

    #[inline]
    pub const fn samples_per_channel(&self) -> usize {
        SCREENSHARE_AUDIO_FRAME_SAMPLES_PER_CHANNEL
    }

    #[inline]
    pub const fn timestamp_us(&self) -> u64 {
        self.timestamp_us
    }
}

/// Fixed-capacity pre-allocated `i16` PCM ring buffer with drop-oldest overflow and underrun metrics.
#[derive(Debug, Clone)]
pub struct BoundedPcmRingBuffer {
    buf: Vec<i16>,
    cap: usize,
    read_pos: usize,
    write_pos: usize,
    len: usize,
    overflow_samples_total: u64,
    underrun_events_total: u64,
}

impl BoundedPcmRingBuffer {
    /// Allocates a fixed-capacity ring buffer (`capacity_samples` clamped to at least `1`).
    pub fn new(capacity_samples: usize) -> Self {
        let cap = capacity_samples.max(1);
        Self {
            buf: vec![0; cap],
            cap,
            read_pos: 0,
            write_pos: 0,
            len: 0,
            overflow_samples_total: 0,
            underrun_events_total: 0,
        }
    }

    /// Pushes `samples` without allocating, evicting the oldest unread samples on overflow.
    /// Returns the number of evicted samples.
    pub fn push_drop_oldest(&mut self, samples: &[i16]) -> usize {
        let mut evicted = 0usize;
        for &s in samples {
            if self.len == self.cap {
                self.read_pos = (self.read_pos + 1) % self.cap;
                self.len -= 1;
                evicted += 1;
                self.overflow_samples_total = self.overflow_samples_total.saturating_add(1);
            }
            self.buf[self.write_pos] = s;
            self.write_pos = (self.write_pos + 1) % self.cap;
            self.len += 1;
        }
        evicted
    }

    /// Pops `dst.len()` samples if available; returns `false` and records an underrun otherwise.
    pub fn pop_exact(&mut self, dst: &mut [i16]) -> bool {
        if self.len < dst.len() {
            if !dst.is_empty() {
                self.underrun_events_total = self.underrun_events_total.saturating_add(1);
            }
            return false;
        }
        for slot in dst.iter_mut() {
            *slot = self.buf[self.read_pos];
            self.read_pos = (self.read_pos + 1) % self.cap;
        }
        self.len -= dst.len();
        true
    }

    /// Pops up to `dst.len()` samples, zero-filling the remainder and recording an underrun if short.
    /// Returns the number of real samples popped before any silence padding.
    pub fn pop_into_or_silence(&mut self, dst: &mut [i16]) -> usize {
        let count = dst.len().min(self.len);
        for slot in dst.iter_mut().take(count) {
            *slot = self.buf[self.read_pos];
            self.read_pos = (self.read_pos + 1) % self.cap;
        }
        self.len -= count;
        if count < dst.len() {
            dst[count..].fill(0);
            self.underrun_events_total = self.underrun_events_total.saturating_add(1);
        }
        count
    }

    #[inline]
    pub const fn len(&self) -> usize {
        self.len
    }

    #[inline]
    pub const fn capacity(&self) -> usize {
        self.cap
    }

    #[inline]
    pub const fn is_empty(&self) -> bool {
        self.len == 0
    }

    #[inline]
    pub const fn overflow_samples_total(&self) -> u64 {
        self.overflow_samples_total
    }

    #[inline]
    pub const fn underrun_events_total(&self) -> u64 {
        self.underrun_events_total
    }

    #[inline]
    pub fn clear(&mut self) {
        self.read_pos = 0;
        self.write_pos = 0;
        self.len = 0;
    }
}

/// Stateful normalizer turning arbitrary host `f32` PCM into exact 10 ms 48 kHz stereo `i16` frames.
#[derive(Debug, Clone)]
pub struct ScreenshareAudioNormalizer {
    src_rate_hz: u32,
    src_channels: usize,
    gain: f32,
    resampler: Option<LinearResampler>,
    ring: BoundedPcmRingBuffer,
    scratch_i16: Vec<i16>,
    next_timestamp_us: u64,
}

impl ScreenshareAudioNormalizer {
    /// Creates a normalizer from `(src_rate_hz, src_channels)` to `48 kHz` stereo `i16` 10 ms chunks.
    pub fn new(src_rate_hz: u32, src_channels: usize) -> Result<Self, MediaValidationError> {
        Self::with_ring_capacity(src_rate_hz, src_channels, DEFAULT_PCM_RING_CAPACITY_SAMPLES)
    }

    /// Creates a normalizer with an explicit `i16` ring buffer capacity.
    pub fn with_ring_capacity(
        src_rate_hz: u32,
        src_channels: usize,
        ring_capacity_samples: usize,
    ) -> Result<Self, MediaValidationError> {
        if src_rate_hz == 0 {
            return Err(MediaValidationError::InvalidSampleRate {
                sample_rate_hz: src_rate_hz,
            });
        }
        if src_channels == 0 {
            return Err(MediaValidationError::InvalidChannelCount {
                channels: src_channels,
            });
        }
        let resampler = if src_rate_hz != SCREENSHARE_AUDIO_SAMPLE_RATE_HZ {
            Some(LinearResampler::new(
                AudioChannels::Stereo,
                src_rate_hz,
                SCREENSHARE_AUDIO_SAMPLE_RATE_HZ,
            )?)
        } else {
            None
        };
        Ok(Self {
            src_rate_hz,
            src_channels,
            gain: DEFAULT_SCREENSHARE_AUDIO_GAIN,
            resampler,
            ring: BoundedPcmRingBuffer::new(
                ring_capacity_samples.max(SCREENSHARE_AUDIO_FRAME_SAMPLES),
            ),
            scratch_i16: Vec::with_capacity(SCREENSHARE_AUDIO_FRAME_SAMPLES * 2),
            next_timestamp_us: 0,
        })
    }

    #[inline]
    pub const fn gain(&self) -> f32 {
        self.gain
    }

    pub fn set_gain(&mut self, gain: f32) -> Result<(), MediaValidationError> {
        self.gain = validate_screenshare_audio_gain(gain)?;
        Ok(())
    }

    /// Pushes interleaved `f32` samples at `(src_rate_hz, src_channels)` and emits all ready 10 ms
    /// (`480` frames/ch = `960` stereo `i16` samples) packets.
    pub fn push_f32(
        &mut self,
        samples: &[f32],
    ) -> Result<Vec<ScreenshareAudioPcmFrame>, MediaValidationError> {
        if samples.is_empty() {
            return Ok(Vec::new());
        }
        let stereo_f32 =
            convert_interleaved_channels(samples, self.src_channels, AudioChannels::Stereo)?;
        let canonical = if self.src_rate_hz == SCREENSHARE_AUDIO_SAMPLE_RATE_HZ {
            stereo_f32
        } else if let Some(rs) = self.resampler.as_mut() {
            rs.process(&stereo_f32)?
        } else {
            stereo_f32
        };

        f32_to_i16_with_gain_into(&canonical, self.gain, &mut self.scratch_i16);
        let _ = self.ring.push_drop_oldest(&self.scratch_i16);

        let mut frames = Vec::with_capacity(self.ring.len() / SCREENSHARE_AUDIO_FRAME_SAMPLES);
        while self.ring.len() >= SCREENSHARE_AUDIO_FRAME_SAMPLES {
            let mut chunk = vec![0i16; SCREENSHARE_AUDIO_FRAME_SAMPLES];
            if !self.ring.pop_exact(&mut chunk) {
                break;
            }
            frames.push(ScreenshareAudioPcmFrame {
                samples: chunk,
                timestamp_us: self.next_timestamp_us,
            });
            self.next_timestamp_us = self.next_timestamp_us.saturating_add(10_000);
        }
        Ok(frames)
    }

    #[inline]
    pub const fn ring_len(&self) -> usize {
        self.ring.len()
    }

    #[inline]
    pub const fn overflow_samples_total(&self) -> u64 {
        self.ring.overflow_samples_total()
    }

    #[inline]
    pub const fn underrun_events_total(&self) -> u64 {
        self.ring.underrun_events_total()
    }
}

/// Configuration for [`ScreenshareAudioCapturer`].
#[derive(Debug, Clone, PartialEq)]
pub struct ScreenshareAudioConfig {
    pub target: AppAudioTarget,
    pub gain: f32,
    pub queue_capacity: usize,
}

impl Default for ScreenshareAudioConfig {
    fn default() -> Self {
        Self {
            target: AppAudioTarget::SystemLoopback,
            gain: DEFAULT_SCREENSHARE_AUDIO_GAIN,
            queue_capacity: DEFAULT_AUDIO_QUEUE_CAPACITY,
        }
    }
}

/// Desktop system/application loopback audio capturer targeting 48 kHz stereo frames.
#[derive(Debug, Default, Clone, Copy)]
pub struct ScreenshareAudioCapturer;

impl ScreenshareAudioCapturer {
    /// Starts desktop/application audio loopback capture using the default system loopback target.
    pub async fn start_system_loopback() -> Result<ScreenshareAudioHandle, MediaError> {
        Self::start(ScreenshareAudioConfig::default()).await
    }

    /// Starts desktop/application audio loopback capture with explicit [`ScreenshareAudioConfig`].
    pub async fn start(
        config: ScreenshareAudioConfig,
    ) -> Result<ScreenshareAudioHandle, MediaError> {
        let gain = validate_screenshare_audio_gain(config.gain)?;
        let session = PlatformAppAudioCapture
            .start_capture(AppAudioCaptureRequest {
                target: config.target,
                channels: AudioChannels::Stereo,
                queue_capacity: config.queue_capacity,
            })
            .await?;

        Ok(ScreenshareAudioHandle {
            session,
            gain_bits: Arc::new(AtomicU32::new(gain.to_bits())),
        })
    }
}

/// Owned handle/guard for an active screenshare desktop audio capture stream.
///
/// Calling [`stop`](Self::stop) disconnects the OS stream, quits the PipeWire/WASAPI loop, and
/// joins the worker thread. Dropping outside a Tokio runtime synchronously joins via
/// [`stop_blocking`](Self::stop_blocking); dropping inside Tokio immediately signals non-blocking
/// stream teardown so the worker exits without stalling the reactor.
pub struct ScreenshareAudioHandle {
    session: AudioCaptureSession,
    gain_bits: Arc<AtomicU32>,
}

impl ScreenshareAudioHandle {
    /// Takes ownership of the canonical `48 kHz` stereo [`RawAudioFrame`] receiver.
    #[inline]
    pub fn take_receiver(&mut self) -> Option<FrameReceiver<RawAudioFrame>> {
        self.session.take_receiver()
    }

    /// Takes ownership of the optional unexpected-end/error notification receiver.
    #[inline]
    pub fn take_ended_receiver(&mut self) -> Option<flume::Receiver<Option<String>>> {
        self.session.take_ended_receiver()
    }

    /// Returns any non-fatal degraded-mode startup warning (e.g. Windows `< 20348` full loopback).
    #[inline]
    pub fn startup_warning(&self) -> Option<&str> {
        self.session.startup_warning()
    }

    #[inline]
    pub fn target(&self) -> &AppAudioTarget {
        self.session.target()
    }

    #[inline]
    pub fn gain(&self) -> f32 {
        f32::from_bits(self.gain_bits.load(Ordering::Acquire))
    }

    pub fn set_gain(&self, gain: f32) -> Result<(), MediaValidationError> {
        let valid = validate_screenshare_audio_gain(gain)?;
        self.gain_bits.store(valid.to_bits(), Ordering::Release);
        Ok(())
    }

    /// Gracefully disconnects the capture stream, quits its mainloop, and awaits thread join.
    pub async fn stop(&mut self) -> Result<(), MediaError> {
        self.session.stop().await
    }

    /// Synchronously disconnects the capture stream and joins its worker thread.
    pub fn stop_blocking(&mut self) {
        self.session.stop_blocking();
    }
}

impl Drop for ScreenshareAudioHandle {
    fn drop(&mut self) {
        if tokio::runtime::Handle::try_current().is_err() {
            self.session.stop_blocking();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn f32_to_i16_stereo_clamping_non_finite_and_gain_scaling() {
        assert_eq!(
            f32_to_i16_stereo_clamped(&[0.0, 0.5, -0.5, 1.5, -1.5, f32::NAN, f32::INFINITY], 1.0),
            vec![0, 16384, -16384, 32767, -32767, 0, 0]
        );
        assert_eq!(
            f32_to_i16_stereo_clamped(&[0.25, -0.5, 0.8], 2.0),
            vec![16384, -32767, 32767]
        );
        assert_eq!(f32_to_i16_stereo_clamped(&[0.5, -0.5], 0.0), vec![0, 0]);

        assert!(validate_screenshare_audio_gain(0.0).is_ok());
        assert!(validate_screenshare_audio_gain(1.0).is_ok());
        assert!(validate_screenshare_audio_gain(2.0).is_ok());
        assert!(matches!(
            validate_screenshare_audio_gain(-0.1),
            Err(MediaValidationError::InvalidGain { .. })
        ));
        assert!(matches!(
            validate_screenshare_audio_gain(2.1),
            Err(MediaValidationError::InvalidGain { .. })
        ));
        assert!(matches!(
            validate_screenshare_audio_gain(f32::NAN),
            Err(MediaValidationError::InvalidGain { .. })
        ));
    }

    #[test]
    fn normalizer_mono_to_stereo_upmix_and_exact_10ms_chunking() {
        let mut norm = ScreenshareAudioNormalizer::new(48_000, 1).unwrap();

        let part1 = vec![0.25_f32; 200];
        let part2 = vec![-0.5_f32; 280];
        assert!(norm.push_f32(&part1).unwrap().is_empty());
        assert_eq!(norm.ring_len(), 400);

        let frames = norm.push_f32(&part2).unwrap();
        assert_eq!(frames.len(), 1);
        assert_eq!(norm.ring_len(), 0);

        let f = &frames[0];
        assert_eq!(f.sample_rate_hz(), 48_000);
        assert_eq!(f.channels(), 2);
        assert_eq!(f.samples_per_channel(), 480);
        assert_eq!(f.samples().len(), 960);
        assert_eq!(f.timestamp_us(), 0);
        // First 200 frames duplicated to L == R == 0.25 * 32767 = 8192
        assert_eq!(f.samples()[0], 8192);
        assert_eq!(f.samples()[1], 8192);
        // Last frame duplicated to L == R == -0.5 * 32767 = -16384
        assert_eq!(f.samples()[958], -16384);
        assert_eq!(f.samples()[959], -16384);

        let frames2 = norm.push_f32(&vec![0.1_f32; 480]).unwrap();
        assert_eq!(frames2.len(), 1);
        assert_eq!(frames2[0].timestamp_us(), 10_000);
    }

    #[test]
    fn normalizer_resamples_44100_to_48000_into_exact_10ms_stereo_chunks() {
        let mut norm = ScreenshareAudioNormalizer::new(44_100, 2).unwrap();
        let in_frames = 4_410usize; // 100 ms at 44.1 kHz
        let ramp: Vec<f32> = (0..in_frames)
            .flat_map(|i| {
                let v = (i as f32 / in_frames as f32) * 0.8;
                [v, -v]
            })
            .collect();

        let frames = norm.push_f32(&ramp).unwrap();
        assert_eq!(frames.len(), 9);
        for (idx, frame) in frames.iter().enumerate() {
            assert_eq!(frame.samples().len(), SCREENSHARE_AUDIO_FRAME_SAMPLES);
            assert_eq!(frame.samples_per_channel(), 480);
            assert_eq!(frame.timestamp_us(), idx as u64 * 10_000);
        }
        // Left ramps upward monotonically; right ramps downward monotonically.
        assert!(frames[0].samples()[0] >= 0);
        assert!(frames[8].samples()[958] > frames[0].samples()[0]);
        assert!(frames[8].samples()[959] < frames[0].samples()[1]);
    }

    #[test]
    fn ring_buffer_overflow_evicts_oldest_and_underrun_tracks_and_zero_pads() {
        let mut ring = BoundedPcmRingBuffer::new(4);
        assert_eq!(ring.push_drop_oldest(&[10, 20, 30]), 0);
        assert_eq!(ring.push_drop_oldest(&[40, 50, 60]), 2);
        assert_eq!(ring.overflow_samples_total(), 2);
        assert_eq!(ring.len(), 4);

        let mut five = [0i16; 5];
        assert!(!ring.pop_exact(&mut five));
        assert_eq!(ring.underrun_events_total(), 1);

        let mut two = [0i16; 2];
        assert!(ring.pop_exact(&mut two));
        assert_eq!(two, [30, 40]);

        let mut padded = [99i16; 4];
        let real = ring.pop_into_or_silence(&mut padded);
        assert_eq!(real, 2);
        assert_eq!(padded, [50, 60, 0, 0]);
        assert_eq!(ring.underrun_events_total(), 2);
        assert!(ring.is_empty());
    }

    #[test]
    fn normalizer_gain_scaling_unity_silence_and_boost_clamping() {
        let mut norm = ScreenshareAudioNormalizer::new(48_000, 2).unwrap();
        assert_eq!(norm.gain(), 1.0);
        assert!(matches!(
            norm.set_gain(3.0),
            Err(MediaValidationError::InvalidGain { .. })
        ));

        norm.set_gain(0.0).unwrap();
        let silence_frames = norm.push_f32(&vec![0.75_f32; 960]).unwrap();
        assert_eq!(silence_frames.len(), 1);
        assert!(silence_frames[0].samples().iter().all(|&s| s == 0));

        norm.set_gain(2.0).unwrap();
        let mut boosted_in = Vec::with_capacity(960);
        for i in 0..480 {
            if i % 2 == 0 {
                boosted_in.extend_from_slice(&[0.25, -0.25]);
            } else {
                boosted_in.extend_from_slice(&[0.8, -0.8]);
            }
        }
        let boosted = norm.push_f32(&boosted_in).unwrap();
        assert_eq!(boosted.len(), 1);
        assert_eq!(boosted[0].samples()[0], 16384);
        assert_eq!(boosted[0].samples()[1], -16384);
        assert_eq!(boosted[0].samples()[2], 32767);
        assert_eq!(boosted[0].samples()[3], -32767);
    }
}
