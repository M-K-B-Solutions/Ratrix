//! Independent per-participant Voice vs. ScreenShareAudio volume/mute state and soft-limited mixer.

use serde::{Deserialize, Serialize};

use crate::error::RtcValidationError;

/// Minimum per-participant gain (`0.0` = silent).
pub const MIN_PARTICIPANT_VOLUME: f32 = 0.0;

/// Maximum per-participant gain (`2.0` = +6 dB boost).
pub const MAX_PARTICIPANT_VOLUME: f32 = 2.0;

/// Unity per-participant gain (`1.0`).
pub const DEFAULT_PARTICIPANT_VOLUME: f32 = 1.0;

/// Soft-knee peak limiter threshold before saturation.
const LIMITER_THRESHOLD: f32 = 0.92;

/// Soft-knee peak limiter asymptotic ceiling (< 1.0 to avoid DAC wrap).
const LIMITER_CEILING: f32 = 0.99;

/// Distinguishes a participant's microphone track from their `SCREEN_SHARE_AUDIO` track.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum AudioTrackRole {
    Voice,
    ScreenShareAudio,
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

    /// Computes effective linear gain for `role`, returning `0.0` when muted or locally deafened.
    #[inline]
    pub fn effective_gain(&self, role: AudioTrackRole, local_deafened: bool) -> f32 {
        if local_deafened {
            return 0.0;
        }
        match role {
            AudioTrackRole::Voice => {
                if self.voice_muted {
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

/// Borrowed stereo `48 kHz` audio contribution to be summed by [`AudioMixer`].
#[derive(Debug, Clone, Copy)]
pub struct MixerInput<'a> {
    pub role: AudioTrackRole,
    pub audio_state: ParticipantAudioState,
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
    pub fn mix_into<'a>(
        &mut self,
        output_len: usize,
        local_deafened: bool,
        inputs: impl IntoIterator<Item = MixerInput<'a>>,
    ) -> &[f32] {
        self.scratch.clear();
        self.scratch.resize(output_len, 0.0);

        if local_deafened || output_len == 0 {
            return &self.scratch;
        }

        for input in inputs {
            let gain = input.audio_state.effective_gain(input.role, false);
            if gain <= 0.0 {
                continue;
            }
            let count = output_len.min(input.samples.len());
            for (dst, &src) in self.scratch[..count]
                .iter_mut()
                .zip(input.samples[..count].iter())
            {
                *dst += src * gain;
            }
        }

        for sample in &mut self.scratch {
            *sample = soft_limit_sample(*sample);
        }

        &self.scratch
    }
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

        // Local deafen silences both tracks independently of per-user toggles.
        assert_eq!(
            st.effective_gain(AudioTrackRole::ScreenShareAudio, true),
            0.0
        );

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
            [MixerInput {
                role: AudioTrackRole::Voice,
                audio_state: state,
                samples: &voice_buf,
            }],
        );
        assert_eq!(deafened, &[0.0, 0.0, 0.0, 0.0]);
    }

    #[test]
    fn f32_to_i16_clamps_extremes_and_non_finite() {
        assert_eq!(
            f32_to_i16_clamped(&[0.0, 1.5, -1.5, f32::NAN]),
            vec![0, 32767, -32767, 0]
        );
    }
}
