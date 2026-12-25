//! Independent per-participant Voice vs. ScreenShareAudio volume/mute state and soft-limited mixer.

use std::sync::atomic::{AtomicU32, Ordering};

use serde::{Deserialize, Serialize};

use crate::{error::RtcValidationError, signalling::parse_sfu_identity};

/// Minimum per-participant gain (`0.0` = silent).
pub const MIN_PARTICIPANT_VOLUME: f32 = 0.0;

/// Maximum per-participant gain (`2.0` = +6 dB boost).
pub const MAX_PARTICIPANT_VOLUME: f32 = 2.0;

/// Unity per-participant gain (`1.0`).
pub const DEFAULT_PARTICIPANT_VOLUME: f32 = 1.0;

/// Tolerance used to decide whether a participant volume override has returned to defaults.
pub const VOLUME_DEFAULT_EPSILON: f32 = 1e-4;

/// Maximum number of persisted per-user volume overrides retained.
pub const MAX_PARTICIPANT_VOLUME_OVERRIDES: usize = 512;

/// Soft-knee peak limiter threshold before saturation (~ `-2.0 dBFS`).
const LIMITER_THRESHOLD: f32 = 0.794;

/// Soft-knee peak limiter asymptotic ceiling (`-1.0 dBFS` = `0.891`) so summed voice and
/// screenshare tracks never clip harshly into the output DAC.
const LIMITER_CEILING: f32 = 0.891;

/// Distinguishes a participant's microphone track from their `SCREEN_SHARE_AUDIO` track.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum AudioTrackRole {
    Voice,
    ScreenShareAudio,
}

/// Alias clarifying per-stream audio kind in volume mixer APIs.
pub type AudioStreamKind = AudioTrackRole;

/// Sanitizes any user-supplied or persisted gain into `0.0..=2.0`, mapping non-finite values to `1.0`.
#[inline]
pub fn sanitize_participant_gain(gain: f32) -> f32 {
    if gain.is_finite() {
        gain.clamp(MIN_PARTICIPANT_VOLUME, MAX_PARTICIPANT_VOLUME)
    } else {
        DEFAULT_PARTICIPANT_VOLUME
    }
}

/// Normalizes a LiveKit `participant_id` (`@user:hs:DEV`) or Matrix user ID into a stable per-user key.
#[inline]
pub fn canonical_participant_volume_key(participant_or_user_id: &str) -> String {
    let trimmed = participant_or_user_id.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    if let Some((user_id, _device_id)) = parse_sfu_identity(trimmed) {
        user_id
    } else {
        trimmed.to_owned()
    }
}

/// Per-user independent gain & local-mute override for Voice and ScreenshareAudio.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct ParticipantVolumeOverride {
    pub voice_gain: f32,
    pub voice_muted: bool,
    pub screenshare_gain: f32,
    pub screenshare_muted: bool,
}

impl Default for ParticipantVolumeOverride {
    fn default() -> Self {
        Self {
            voice_gain: DEFAULT_PARTICIPANT_VOLUME,
            voice_muted: false,
            screenshare_gain: DEFAULT_PARTICIPANT_VOLUME,
            screenshare_muted: false,
        }
    }
}

impl ParticipantVolumeOverride {
    /// Returns a sanitized copy with both gains clamped to `0.0..=2.0` and non-finite mapped to `1.0`.
    #[inline]
    pub fn sanitized(self) -> Self {
        Self {
            voice_gain: sanitize_participant_gain(self.voice_gain),
            voice_muted: self.voice_muted,
            screenshare_gain: sanitize_participant_gain(self.screenshare_gain),
            screenshare_muted: self.screenshare_muted,
        }
    }

    /// Returns `true` when both streams are unmuted and within [`VOLUME_DEFAULT_EPSILON`] of `1.0`.
    #[inline]
    pub fn is_default(&self) -> bool {
        (self.voice_gain - DEFAULT_PARTICIPANT_VOLUME).abs() < VOLUME_DEFAULT_EPSILON
            && !self.voice_muted
            && (self.screenshare_gain - DEFAULT_PARTICIPANT_VOLUME).abs() < VOLUME_DEFAULT_EPSILON
            && !self.screenshare_muted
    }

    #[inline]
    pub fn gain_for(&self, role: AudioTrackRole) -> f32 {
        match role {
            AudioTrackRole::Voice => sanitize_participant_gain(self.voice_gain),
            AudioTrackRole::ScreenShareAudio => sanitize_participant_gain(self.screenshare_gain),
        }
    }

    #[inline]
    pub const fn is_muted(&self, role: AudioTrackRole) -> bool {
        match role {
            AudioTrackRole::Voice => self.voice_muted,
            AudioTrackRole::ScreenShareAudio => self.screenshare_muted,
        }
    }

    /// Updates stored gain for `role` after sanitization without altering mute state.
    #[inline]
    pub fn set_gain(&mut self, role: AudioTrackRole, gain: f32) {
        let clean = sanitize_participant_gain(gain);
        match role {
            AudioTrackRole::Voice => self.voice_gain = clean,
            AudioTrackRole::ScreenShareAudio => self.screenshare_gain = clean,
        }
    }

    /// Updates local mute state for `role` while preserving the stored gain slider value.
    #[inline]
    pub fn set_muted(&mut self, role: AudioTrackRole, muted: bool) {
        match role {
            AudioTrackRole::Voice => self.voice_muted = muted,
            AudioTrackRole::ScreenShareAudio => self.screenshare_muted = muted,
        }
    }

    /// Computes effective linear gain for `role`, silencing `Voice` when locally deafened
    /// while preserving `ScreenShareAudio`.
    #[inline]
    pub fn effective_gain(&self, role: AudioTrackRole, local_deafened: bool) -> f32 {
        if (local_deafened && role == AudioTrackRole::Voice) || self.is_muted(role) {
            0.0
        } else {
            self.gain_for(role)
        }
    }
}

/// Lock-free atomic `f32` gain slot read by the real-time playback mixer without mutex contention.
#[derive(Debug)]
pub struct AtomicGainSlot {
    bits: AtomicU32,
}

impl Default for AtomicGainSlot {
    fn default() -> Self {
        Self::new(DEFAULT_PARTICIPANT_VOLUME)
    }
}

impl AtomicGainSlot {
    #[inline]
    pub fn new(gain: f32) -> Self {
        Self {
            bits: AtomicU32::new(sanitize_participant_gain(gain).to_bits()),
        }
    }

    #[inline]
    pub fn store(&self, gain: f32) {
        self.bits
            .store(sanitize_participant_gain(gain).to_bits(), Ordering::Release);
    }

    #[inline]
    pub fn load(&self) -> f32 {
        sanitize_participant_gain(f32::from_bits(self.bits.load(Ordering::Acquire)))
    }
}

/// Lock-free per-participant Voice & ScreenshareAudio gain slots shared with the playback mixer.
#[derive(Debug, Default)]
pub struct ParticipantGainSlots {
    pub voice: AtomicGainSlot,
    pub screenshare_audio: AtomicGainSlot,
}

impl ParticipantGainSlots {
    #[inline]
    pub fn new(ov: ParticipantVolumeOverride, local_deafened: bool) -> Self {
        Self {
            voice: AtomicGainSlot::new(ov.effective_gain(AudioTrackRole::Voice, local_deafened)),
            screenshare_audio: AtomicGainSlot::new(
                ov.effective_gain(AudioTrackRole::ScreenShareAudio, local_deafened),
            ),
        }
    }

    #[inline]
    pub fn update(&self, ov: ParticipantVolumeOverride, local_deafened: bool) {
        self.voice
            .store(ov.effective_gain(AudioTrackRole::Voice, local_deafened));
        self.screenshare_audio
            .store(ov.effective_gain(AudioTrackRole::ScreenShareAudio, local_deafened));
    }

    #[inline]
    pub fn load(&self, role: AudioTrackRole) -> f32 {
        match role {
            AudioTrackRole::Voice => self.voice.load(),
            AudioTrackRole::ScreenShareAudio => self.screenshare_audio.load(),
        }
    }
}

/// Independent local playback gain and mute state for a single remote participant (`SPEC.md` §4.4).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct ParticipantAudioState {
    pub voice_volume: f32,
    pub voice_muted: bool,
    pub stream_volume: f32,
    pub stream_muted: bool,
}

impl Default for ParticipantAudioState {
    fn default() -> Self {
        Self {
            voice_volume: DEFAULT_PARTICIPANT_VOLUME,
            voice_muted: false,
            stream_volume: DEFAULT_PARTICIPANT_VOLUME,
            stream_muted: false,
        }
    }
}

impl ParticipantAudioState {
    /// Validates a user-supplied volume scalar (`0.0..=2.0`, finite).
    pub fn validate_volume(volume: f32) -> Result<f32, RtcValidationError> {
        if !volume.is_finite()
            || !(MIN_PARTICIPANT_VOLUME..=MAX_PARTICIPANT_VOLUME).contains(&volume)
        {
            return Err(RtcValidationError::InvalidVolume(volume));
        }
        Ok(volume)
    }

    pub fn set_voice_volume(&mut self, volume: f32) -> Result<(), RtcValidationError> {
        self.voice_volume = Self::validate_volume(volume)?;
        Ok(())
    }

    pub fn set_stream_volume(&mut self, volume: f32) -> Result<(), RtcValidationError> {
        self.stream_volume = Self::validate_volume(volume)?;
        Ok(())
    }

    /// Computes effective linear gain for `role`, silencing `Voice` when locally deafened
    /// while preserving `ScreenShareAudio`.
    #[inline]
    pub fn effective_gain(&self, role: AudioTrackRole, local_deafened: bool) -> f32 {
        match role {
            AudioTrackRole::Voice => {
                if local_deafened || self.voice_muted {
                    0.0
                } else {
                    self.voice_volume
                        .clamp(MIN_PARTICIPANT_VOLUME, MAX_PARTICIPANT_VOLUME)
                }
            }
            AudioTrackRole::ScreenShareAudio => {
                if self.stream_muted {
                    0.0
                } else {
                    self.stream_volume
                        .clamp(MIN_PARTICIPANT_VOLUME, MAX_PARTICIPANT_VOLUME)
                }
            }
        }
    }
}

impl From<ParticipantVolumeOverride> for ParticipantAudioState {
    #[inline]
    fn from(ov: ParticipantVolumeOverride) -> Self {
        let clean = ov.sanitized();
        Self {
            voice_volume: clean.voice_gain,
            voice_muted: clean.voice_muted,
            stream_volume: clean.screenshare_gain,
            stream_muted: clean.screenshare_muted,
        }
    }
}

impl From<ParticipantAudioState> for ParticipantVolumeOverride {
    #[inline]
    fn from(a: ParticipantAudioState) -> Self {
        Self {
            voice_gain: sanitize_participant_gain(a.voice_volume),
            voice_muted: a.voice_muted,
            screenshare_gain: sanitize_participant_gain(a.stream_volume),
            screenshare_muted: a.stream_muted,
        }
    }
}

/// Borrowed stereo `48 kHz` audio contribution to be summed by [`AudioMixer`].
#[derive(Debug, Clone, Copy)]
pub struct MixerInput<'a> {
    pub role: AudioTrackRole,
    pub audio_state: ParticipantAudioState,
    pub samples: &'a [f32],
}

/// Borrowed stereo `48 kHz` audio contribution with pre-resolved linear gain.
#[derive(Debug, Clone, Copy)]
pub struct MixerGainInput<'a> {
    pub gain: f32,
    pub samples: &'a [f32],
}

/// Pure deterministic `48 kHz` stereo PCM mixer with soft-knee peak limiting.
#[derive(Debug, Default, Clone)]
pub struct AudioMixer {
    scratch: Vec<f32>,
}

impl AudioMixer {
    pub fn new() -> Self {
        Self {
            scratch: Vec::with_capacity(960 * 2),
        }
    }

    /// Sums all active inputs into `output_len` stereo `f32` samples, applying independent
    /// voice/stream gains and a branchless soft-knee peak limiter to prevent clipping at `2.0x`.
    ///
    /// When `local_deafened` is `true`, silences `Voice` while preserving `ScreenShareAudio`.
    pub fn mix_into<'a>(
        &mut self,
        output_len: usize,
        local_deafened: bool,
        inputs: impl IntoIterator<Item = MixerInput<'a>>,
    ) -> &[f32] {
        self.mix_gains_into(
            output_len,
            false,
            inputs.into_iter().map(|input| MixerGainInput {
                gain: input.audio_state.effective_gain(input.role, local_deafened),
                samples: input.samples,
            }),
        )
    }

    /// Sums all active inputs with pre-resolved per-stream gains into `output_len` stereo `f32`
    /// samples and applies a branchless soft-knee peak limiter.
    pub fn mix_gains_into<'a>(
        &mut self,
        output_len: usize,
        local_deafened: bool,
        inputs: impl IntoIterator<Item = MixerGainInput<'a>>,
    ) -> &[f32] {
        self.scratch.clear();
        self.scratch.resize(output_len, 0.0);

        if local_deafened || output_len == 0 {
            return &self.scratch;
        }

        for input in inputs {
            let gain = sanitize_participant_gain(input.gain);
            if gain <= 0.0 {
                continue;
            }
            let count = output_len.min(input.samples.len());
            for (dst, &src) in self.scratch[..count]
                .iter_mut()
                .zip(input.samples[..count].iter())
            {
                if src.is_finite() {
                    *dst += src * gain;
                }
            }
        }

        for sample in &mut self.scratch {
            *sample = soft_limit_sample(*sample);
        }

        &self.scratch
    }
}

/// Applies sanitized gain (`0.0..=2.0`) to `f32` PCM in-place, clamping cleanly to `[-1.0, 1.0]`.
pub fn apply_gain_f32(samples: &mut [f32], gain: f32) {
    let clean = sanitize_participant_gain(gain);
    for sample in samples {
        if !sample.is_finite() || clean <= 0.0 {
            *sample = 0.0;
        } else {
            *sample = (*sample * clean).clamp(-1.0, 1.0);
        }
    }
}

/// Applies sanitized gain (`0.0..=2.0`) to `i16` PCM in-place, saturating cleanly to `i16::MIN..=i16::MAX`.
pub fn scale_pcm_i16_in_place(samples: &mut [i16], gain: f32) {
    let clean = sanitize_participant_gain(gain);
    if clean <= 0.0 {
        samples.fill(0);
        return;
    }
    if (clean - DEFAULT_PARTICIPANT_VOLUME).abs() <= f32::EPSILON {
        return;
    }
    for sample in samples {
        let scaled = (f32::from(*sample) * clean).round();
        *sample = scaled.clamp(f32::from(i16::MIN), f32::from(i16::MAX)) as i16;
    }
}

/// Returns a new `i16` PCM buffer scaled by sanitized `gain` (`0.0..=2.0`) with zero wraparound.
pub fn scale_pcm_i16_saturating(samples: &[i16], gain: f32) -> Vec<i16> {
    let mut out = samples.to_vec();
    scale_pcm_i16_in_place(&mut out, gain);
    out
}

/// Soft-knee asymptotic peak limiter keeping output strictly inside `[-LIMITER_CEILING, LIMITER_CEILING]`.
#[inline]
pub fn soft_limit_sample(x: f32) -> f32 {
    if !x.is_finite() {
        return 0.0;
    }
    let abs = x.abs();
    if abs <= LIMITER_THRESHOLD {
        return x;
    }
    let headroom = LIMITER_CEILING - LIMITER_THRESHOLD;
    let excess = abs - LIMITER_THRESHOLD;
    let compressed = LIMITER_THRESHOLD + headroom * (excess / (excess + headroom));
    compressed.copysign(x)
}

/// Safely converts normalized `f32` PCM samples to signed 16-bit integer PCM with clamping.
pub fn f32_to_i16_clamped(samples: &[f32]) -> Vec<i16> {
    samples
        .iter()
        .map(|&s| {
            let clamped = if s.is_finite() {
                s.clamp(-1.0, 1.0)
            } else {
                0.0
            };
            (clamped * 32767.0).round() as i16
        })
        .collect()
}

/// Safely converts normalized `f32` PCM into an existing `i16` buffer without reallocating when sized.
pub fn f32_to_i16_into(src: &[f32], dst: &mut Vec<i16>) {
    dst.clear();
    dst.reserve(src.len());
    for &s in src {
        let clamped = if s.is_finite() {
            s.clamp(-1.0, 1.0)
        } else {
            0.0
        };
        dst.push((clamped * 32767.0).round() as i16);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn independent_voice_and_stream_volume_and_mute() {
        let mut st = ParticipantAudioState::default();
        assert_eq!(st.effective_gain(AudioTrackRole::Voice, false), 1.0);
        assert_eq!(
            st.effective_gain(AudioTrackRole::ScreenShareAudio, false),
            1.0
        );

        st.set_voice_volume(0.4).unwrap();
        st.set_stream_volume(1.8).unwrap();
        st.voice_muted = true;

        assert_eq!(st.effective_gain(AudioTrackRole::Voice, false), 0.0);
        assert_eq!(
            st.effective_gain(AudioTrackRole::ScreenShareAudio, false),
            1.8
        );

        // Local deafen silences Voice while preserving ScreenShareAudio.
        assert_eq!(
            st.effective_gain(AudioTrackRole::ScreenShareAudio, true),
            1.8
        );
        st.voice_muted = false;
        assert_eq!(st.effective_gain(AudioTrackRole::Voice, true), 0.0);

        assert!(matches!(
            ParticipantAudioState::validate_volume(-0.1),
            Err(RtcValidationError::InvalidVolume(_))
        ));
        assert!(matches!(
            ParticipantAudioState::validate_volume(2.1),
            Err(RtcValidationError::InvalidVolume(_))
        ));
        assert!(matches!(
            ParticipantAudioState::validate_volume(f32::NAN),
            Err(RtcValidationError::InvalidVolume(_))
        ));
    }

    #[test]
    fn mixer_sums_with_independent_gains_and_soft_limiter_prevents_clipping() {
        let mut mixer = AudioMixer::new();
        let voice_buf = [0.25_f32, -0.25, 0.9, -0.9];
        let stream_buf = [0.5_f32, -0.5, 0.9, -0.9];

        let state = ParticipantAudioState {
            voice_volume: 1.0,
            voice_muted: false,
            stream_volume: 2.0,
            stream_muted: false,
        };

        let out = mixer.mix_into(
            4,
            false,
            [
                MixerInput {
                    role: AudioTrackRole::Voice,
                    audio_state: state,
                    samples: &voice_buf,
                },
                MixerInput {
                    role: AudioTrackRole::ScreenShareAudio,
                    audio_state: state,
                    samples: &stream_buf,
                },
            ],
        );
        assert_eq!(out.len(), 4);
        // Sample 2/3 sum to ±(0.9 + 1.8) = ±2.7 before limiting -> strictly bounded < 0.99.
        assert!(out[2] > LIMITER_THRESHOLD && out[2] < LIMITER_CEILING);
        assert!(out[3] < -LIMITER_THRESHOLD && out[3] > -LIMITER_CEILING);

        let deafened = mixer.mix_into(
            4,
            true,
            [
                MixerInput {
                    role: AudioTrackRole::Voice,
                    audio_state: state,
                    samples: &voice_buf,
                },
                MixerInput {
                    role: AudioTrackRole::ScreenShareAudio,
                    audio_state: state,
                    samples: &stream_buf,
                },
            ],
        );
        // Voice is silenced (0.0); ScreenShareAudio (0.5 * 2.0 = 1.0) passes through soft limiter.
        assert!(deafened[0] > LIMITER_THRESHOLD && deafened[0] < LIMITER_CEILING);
        assert!(deafened[1] < -LIMITER_THRESHOLD && deafened[1] > -LIMITER_CEILING);
    }

    #[test]
    fn f32_to_i16_clamps_extremes_and_non_finite() {
        assert_eq!(
            f32_to_i16_clamped(&[0.0, 1.5, -1.5, f32::NAN]),
            vec![0, 32767, -32767, 0]
        );
    }

    #[test]
    fn sanitize_gain_clamps_out_of_range_and_non_finite() {
        assert_eq!(sanitize_participant_gain(f32::NAN), 1.0);
        assert_eq!(sanitize_participant_gain(f32::INFINITY), 1.0);
        assert_eq!(sanitize_participant_gain(f32::NEG_INFINITY), 1.0);
        assert_eq!(sanitize_participant_gain(-0.5), 0.0);
        assert_eq!(sanitize_participant_gain(0.0), 0.0);
        assert_eq!(sanitize_participant_gain(1.0), 1.0);
        assert_eq!(sanitize_participant_gain(2.0), 2.0);
        assert_eq!(sanitize_participant_gain(3.5), 2.0);
    }

    #[test]
    fn pcm_gain_scaling_saturates_at_200_percent_without_wraparound() {
        let samples = [0i16, 10_000, -10_000, 20_000, -20_000, i16::MAX, i16::MIN];
        let boosted = scale_pcm_i16_saturating(&samples, 2.0);
        assert_eq!(
            boosted,
            vec![0, 20_000, -20_000, i16::MAX, i16::MIN, i16::MAX, i16::MIN]
        );

        let muted = scale_pcm_i16_saturating(&samples, 0.0);
        assert_eq!(muted, vec![0; samples.len()]);

        let mut f32_buf = [0.6_f32, -0.8, f32::NAN, 0.25];
        apply_gain_f32(&mut f32_buf, 2.0);
        assert_eq!(f32_buf, [1.0, -1.0, 0.0, 0.5]);
    }

    #[test]
    fn participant_volume_override_isolates_voice_and_screenshare_and_preserves_gain_on_mute() {
        let mut ov = ParticipantVolumeOverride::default();
        assert!(ov.is_default());

        ov.set_gain(AudioTrackRole::Voice, 1.65);
        ov.set_gain(AudioTrackRole::ScreenShareAudio, 0.35);
        assert!(!ov.is_default());

        // Muting Voice silences Voice while preserving stored voice_gain and leaving ScreenshareAudio untouched.
        ov.set_muted(AudioTrackRole::Voice, true);
        assert_eq!(ov.effective_gain(AudioTrackRole::Voice, false), 0.0);
        assert_eq!(ov.gain_for(AudioTrackRole::Voice), 1.65);
        assert_eq!(
            ov.effective_gain(AudioTrackRole::ScreenShareAudio, false),
            0.35
        );

        // Unmuting Voice restores previous 1.65 gain.
        ov.set_muted(AudioTrackRole::Voice, false);
        assert_eq!(ov.effective_gain(AudioTrackRole::Voice, false), 1.65);

        // Local deafen silences Voice while preserving ScreenShareAudio.
        assert_eq!(ov.effective_gain(AudioTrackRole::Voice, true), 0.0);
        assert_eq!(
            ov.effective_gain(AudioTrackRole::ScreenShareAudio, true),
            0.35
        );
    }

    #[test]
    fn atomic_gain_slots_and_canonical_identity_key_normalization() {
        let mut ov = ParticipantVolumeOverride::default();
        ov.set_gain(AudioTrackRole::Voice, 1.75);
        ov.set_gain(AudioTrackRole::ScreenShareAudio, 0.4);
        ov.set_muted(AudioTrackRole::ScreenShareAudio, true);

        let slots = ParticipantGainSlots::new(ov, false);
        assert_eq!(slots.load(AudioTrackRole::Voice), 1.75);
        assert_eq!(slots.load(AudioTrackRole::ScreenShareAudio), 0.0);

        ov.set_muted(AudioTrackRole::ScreenShareAudio, false);
        slots.update(ov, false);
        assert_eq!(slots.load(AudioTrackRole::ScreenShareAudio), 0.4);

        slots.update(ov, true);
        assert_eq!(slots.load(AudioTrackRole::Voice), 0.0);
        assert_eq!(slots.load(AudioTrackRole::ScreenShareAudio), 0.4);

        assert_eq!(
            canonical_participant_volume_key("@bob:example.org:BDEV"),
            "@bob:example.org"
        );
        assert_eq!(
            canonical_participant_volume_key("@bob:localhost:8008:BDEV"),
            "@bob:localhost:8008"
        );
        assert_eq!(
            canonical_participant_volume_key("@bob:example.org_BDEV"),
            "@bob:example.org"
        );
        assert_eq!(
            canonical_participant_volume_key("  @bob:example.org  "),
            "@bob:example.org"
        );
        assert_eq!(canonical_participant_volume_key("raw-id"), "raw-id");
    }
}
