#![forbid(unsafe_code)]

//! Modern 48 kHz stereo procedural harmonic cue synthesizer and playback policy gate.
//!
//! Synthesizes warm, click-free UI/call cues lazily once via `OnceLock<Arc<[f32]>>`
//! (zero external crates, zero runtime allocations after first use, zero DC offset).

use std::{
    f64::consts::TAU,
    sync::{Arc, OnceLock},
    time::{Duration, Instant},
};

use crate::{audio::CANONICAL_AUDIO_SAMPLE_RATE_HZ, soundboard_decode::DecodedSoundClip};

/// Default volume multiplier for call & UI cue sounds (`80%`).
pub const DEFAULT_CUE_SOUNDS_VOLUME: f32 = 0.8;

/// Window after local call connect during which remote `UserJoin` bursts are suppressed (`1.5 s`).
pub const CALL_CUE_JOIN_BURST_SUPPRESSION: Duration = Duration::from_millis(1_500);

/// Target peak amplitude (~`-10 dBFS` = `10^(-10/20) ≈ 0.316`).
const CUE_TARGET_PEAK_LINEAR: f32 = 0.316;

/// Target peak amplitude for soft outgoing ringback (~`-14 dBFS` = `10^(-14/20) ≈ 0.200`).
const RING_OUTGOING_TARGET_PEAK_LINEAR: f32 = 0.200;

/// Sanitizes a cue sounds volume value into `[0.0, 1.0]`, replacing non-finite inputs with default.
#[inline]
pub fn sanitize_cue_sounds_volume(volume: f32) -> f32 {
    if volume.is_finite() {
        volume.clamp(0.0, 1.0)
    } else {
        DEFAULT_CUE_SOUNDS_VOLUME
    }
}

/// Procedural call and UI cue sounds rendered at `48 kHz` interleaved stereo.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CallCue {
    UserJoin,
    UserLeave,
    MicMute,
    MicUnmute,
    DeafenOn,
    DeafenOff,
    RingIncoming,
    RingOutgoing,
}

impl CallCue {
    /// All cue variants in canonical order (useful for exhaustive tests).
    pub const ALL: [Self; 8] = [
        Self::UserJoin,
        Self::UserLeave,
        Self::MicMute,
        Self::MicUnmute,
        Self::DeafenOn,
        Self::DeafenOff,
        Self::RingIncoming,
        Self::RingOutgoing,
    ];

    /// Returns the lazily synthesized 48 kHz stereo interleaved PCM buffer for this cue.
    pub fn samples_48k_stereo(self) -> Arc<[f32]> {
        static USER_JOIN: OnceLock<Arc<[f32]>> = OnceLock::new();
        static USER_LEAVE: OnceLock<Arc<[f32]>> = OnceLock::new();
        static MIC_MUTE: OnceLock<Arc<[f32]>> = OnceLock::new();
        static MIC_UNMUTE: OnceLock<Arc<[f32]>> = OnceLock::new();
        static DEAFEN_ON: OnceLock<Arc<[f32]>> = OnceLock::new();
        static DEAFEN_OFF: OnceLock<Arc<[f32]>> = OnceLock::new();
        static RING_INCOMING: OnceLock<Arc<[f32]>> = OnceLock::new();
        static RING_OUTGOING: OnceLock<Arc<[f32]>> = OnceLock::new();

        let slot = match self {
            Self::UserJoin => &USER_JOIN,
            Self::UserLeave => &USER_LEAVE,
            Self::MicMute => &MIC_MUTE,
            Self::MicUnmute => &MIC_UNMUTE,
            Self::DeafenOn => &DEAFEN_ON,
            Self::DeafenOff => &DEAFEN_OFF,
            Self::RingIncoming => &RING_INCOMING,
            Self::RingOutgoing => &RING_OUTGOING,
        };
        Arc::clone(slot.get_or_init(|| Arc::from(synthesize_cue(self))))
    }

    /// Returns the lazily cached [`DecodedSoundClip`] view for direct lock-free playback
    /// through [`crate::SoundboardMixerEngine`].
    pub fn as_decoded_clip(self) -> Arc<DecodedSoundClip> {
        static USER_JOIN_CLIP: OnceLock<Arc<DecodedSoundClip>> = OnceLock::new();
        static USER_LEAVE_CLIP: OnceLock<Arc<DecodedSoundClip>> = OnceLock::new();
        static MIC_MUTE_CLIP: OnceLock<Arc<DecodedSoundClip>> = OnceLock::new();
        static MIC_UNMUTE_CLIP: OnceLock<Arc<DecodedSoundClip>> = OnceLock::new();
        static DEAFEN_ON_CLIP: OnceLock<Arc<DecodedSoundClip>> = OnceLock::new();
        static DEAFEN_OFF_CLIP: OnceLock<Arc<DecodedSoundClip>> = OnceLock::new();
        static RING_INCOMING_CLIP: OnceLock<Arc<DecodedSoundClip>> = OnceLock::new();
        static RING_OUTGOING_CLIP: OnceLock<Arc<DecodedSoundClip>> = OnceLock::new();

        let slot = match self {
            Self::UserJoin => &USER_JOIN_CLIP,
            Self::UserLeave => &USER_LEAVE_CLIP,
            Self::MicMute => &MIC_MUTE_CLIP,
            Self::MicUnmute => &MIC_UNMUTE_CLIP,
            Self::DeafenOn => &DEAFEN_ON_CLIP,
            Self::DeafenOff => &DEAFEN_OFF_CLIP,
            Self::RingIncoming => &RING_INCOMING_CLIP,
            Self::RingOutgoing => &RING_OUTGOING_CLIP,
        };
        Arc::clone(slot.get_or_init(|| {
            let samples_48k_stereo = self.samples_48k_stereo();
            let frames = samples_48k_stereo.len() / 2;
            let duration_ms = ((frames as u64) * 1_000) / u64::from(CANONICAL_AUDIO_SAMPLE_RATE_HZ);
            Arc::new(DecodedSoundClip {
                samples_48k_stereo,
                duration_ms,
            })
        }))
    }

    /// Returns a short preview slice (`Arc<DecodedSoundClip>`) suitable for Settings `[TEST]` buttons.
    /// For looping ringtones, trims the trailing silence so the preview ends cleanly after the motif.
    pub fn preview_clip(self) -> Arc<DecodedSoundClip> {
        match self {
            Self::RingIncoming => {
                static RING_PREVIEW: OnceLock<Arc<DecodedSoundClip>> = OnceLock::new();
                Arc::clone(RING_PREVIEW.get_or_init(|| {
                    let full = self.samples_48k_stereo();
                    // First ~1.18 s captures the complete 4-note motif + tail without 1.7 s silence.
                    let preview_frames =
                        ((u64::from(CANONICAL_AUDIO_SAMPLE_RATE_HZ) * 1_180) / 1_000) as usize;
                    let sample_count = (preview_frames * 2).min(full.len());
                    let mut sliced = full[..sample_count].to_vec();
                    apply_endpoint_fades(&mut sliced, 192, 480);
                    let duration_ms = ((sliced.len() / 2) as u64 * 1_000)
                        / u64::from(CANONICAL_AUDIO_SAMPLE_RATE_HZ);
                    Arc::new(DecodedSoundClip {
                        samples_48k_stereo: Arc::from(sliced),
                        duration_ms,
                    })
                }))
            }
            _ => self.as_decoded_clip(),
        }
    }
}

/// User preferences controlling call/UI cue playback.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CallCueSettings {
    pub volume: f32,
    pub join_leave_enabled: bool,
    pub mute_deafen_enabled: bool,
    pub ringtone_enabled: bool,
}

impl Default for CallCueSettings {
    fn default() -> Self {
        Self {
            volume: DEFAULT_CUE_SOUNDS_VOLUME,
            join_leave_enabled: true,
            mute_deafen_enabled: true,
            ringtone_enabled: true,
        }
    }
}

/// Concrete playback instruction produced by [`CallCueTracker`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CallCuePlaybackDecision {
    pub cue: CallCue,
    pub gain: f32,
    pub bypass_deafen: bool,
}

/// Pure, deterministic policy gate enforcing join-burst suppression and deafen/mute cue rules.
#[derive(Debug, Clone, Default)]
pub struct CallCueTracker {
    connected_at: Option<Instant>,
}

impl CallCueTracker {
    pub fn new() -> Self {
        Self { connected_at: None }
    }

    /// Records local call connect at `now` and returns the local `UserJoin` decision if enabled.
    pub fn on_local_connected(
        &mut self,
        now: Instant,
        deafened: bool,
        settings: &CallCueSettings,
    ) -> Option<CallCuePlaybackDecision> {
        self.connected_at = Some(now);
        let gain = sanitize_cue_sounds_volume(settings.volume);
        if !settings.join_leave_enabled || deafened || gain <= 0.0 {
            return None;
        }
        Some(CallCuePlaybackDecision {
            cue: CallCue::UserJoin,
            gain,
            bypass_deafen: false,
        })
    }

    /// Clears connection timestamp and returns the local `UserLeave` decision if enabled.
    pub fn on_local_disconnected(
        &mut self,
        deafened: bool,
        settings: &CallCueSettings,
    ) -> Option<CallCuePlaybackDecision> {
        let was_connected = self.connected_at.take().is_some();
        let gain = sanitize_cue_sounds_volume(settings.volume);
        if !was_connected || !settings.join_leave_enabled || deafened || gain <= 0.0 {
            return None;
        }
        Some(CallCuePlaybackDecision {
            cue: CallCue::UserLeave,
            gain,
            bypass_deafen: false,
        })
    }

    /// Evaluates a remote `ParticipantConnected` event at `now`.
    ///
    /// Suppresses remote `UserJoin` bursts during the first `1.5 s` after local connect
    /// and whenever the local user is deafened.
    pub fn on_remote_participant_joined(
        &self,
        now: Instant,
        deafened: bool,
        settings: &CallCueSettings,
    ) -> Option<CallCuePlaybackDecision> {
        let connected_at = self.connected_at?;
        let gain = sanitize_cue_sounds_volume(settings.volume);
        if !settings.join_leave_enabled || deafened || gain <= 0.0 {
            return None;
        }
        if now.saturating_duration_since(connected_at) <= CALL_CUE_JOIN_BURST_SUPPRESSION {
            return None;
        }
        Some(CallCuePlaybackDecision {
            cue: CallCue::UserJoin,
            gain,
            bypass_deafen: false,
        })
    }

    /// Evaluates a remote `ParticipantDisconnected` event.
    ///
    /// Suppresses when locally deafened or not connected.
    pub fn on_remote_participant_left(
        &self,
        deafened: bool,
        settings: &CallCueSettings,
    ) -> Option<CallCuePlaybackDecision> {
        self.connected_at?;
        let gain = sanitize_cue_sounds_volume(settings.volume);
        if !settings.join_leave_enabled || deafened || gain <= 0.0 {
            return None;
        }
        Some(CallCuePlaybackDecision {
            cue: CallCue::UserLeave,
            gain,
            bypass_deafen: false,
        })
    }

    /// Evaluates a local mic mute/unmute transition (always bypasses deafen).
    pub fn on_local_mic_muted_changed(
        muted: bool,
        settings: &CallCueSettings,
    ) -> Option<CallCuePlaybackDecision> {
        let gain = sanitize_cue_sounds_volume(settings.volume);
        if !settings.mute_deafen_enabled || gain <= 0.0 {
            return None;
        }
        Some(CallCuePlaybackDecision {
            cue: if muted {
                CallCue::MicMute
            } else {
                CallCue::MicUnmute
            },
            gain,
            bypass_deafen: true,
        })
    }

    /// Evaluates a local deafen on/off transition (always bypasses deafen so `DeafenOn` finishes cleanly).
    pub fn on_local_deafened_changed(
        deafened: bool,
        settings: &CallCueSettings,
    ) -> Option<CallCuePlaybackDecision> {
        let gain = sanitize_cue_sounds_volume(settings.volume);
        if !settings.mute_deafen_enabled || gain <= 0.0 {
            return None;
        }
        Some(CallCuePlaybackDecision {
            cue: if deafened {
                CallCue::DeafenOn
            } else {
                CallCue::DeafenOff
            },
            gain,
            bypass_deafen: true,
        })
    }
}

/// Parameters for a single harmonic voice mixed into a stereo cue buffer.
struct HarmonicVoice {
    start_ms: f64,
    duration_ms: f64,
    freq_start_hz: f64,
    freq_end_hz: f64,
    gain: f64,
    /// Relative amplitudes of `[1st, 2nd, 3rd]` harmonics.
    harmonics: [f64; 3],
    /// Exponential decay time constants in ms for `[1st, 2nd, 3rd]` harmonics.
    decay_ms: [f64; 3],
    attack_ms: f64,
    release_ms: f64,
    /// Stereo pan in `[-1.0, 1.0]` (`0.0` = center).
    pan: f64,
    /// Slight stereo detune in Hz to give subtle spatial warmth without chorus smear.
    stereo_detune_hz: f64,
}

fn synthesize_cue(cue: CallCue) -> Vec<f32> {
    match cue {
        CallCue::UserJoin => {
            // Crisp uplifting 2-note fifth chime: E5 (659.25 Hz) -> B5 (987.77 Hz), 290 ms
            // (60 ms raised-cosine release tail + 25 ms trailing digital silence pad).
            let voices = [
                HarmonicVoice {
                    start_ms: 0.0,
                    duration_ms: 155.0,
                    freq_start_hz: 659.25,
                    freq_end_hz: 659.25,
                    gain: 0.85,
                    harmonics: [1.0, 0.28, 0.08],
                    decay_ms: [95.0, 48.0, 24.0],
                    attack_ms: 4.0,
                    release_ms: 35.0,
                    pan: -0.14,
                    stereo_detune_hz: 0.7,
                },
                HarmonicVoice {
                    start_ms: 72.0,
                    duration_ms: 193.0,
                    freq_start_hz: 987.77,
                    freq_end_hz: 987.77,
                    gain: 1.0,
                    harmonics: [1.0, 0.30, 0.10],
                    decay_ms: [105.0, 48.0, 24.0],
                    attack_ms: 3.5,
                    release_ms: 60.0,
                    pan: 0.14,
                    stereo_detune_hz: 0.9,
                },
            ];
            render_voices(290.0, &voices, 4_600.0, CUE_TARGET_PEAK_LINEAR)
        }
        CallCue::UserLeave => {
            // Gentle falling 2-note fourth chime: A4 (440.0 Hz) -> E4 (329.63 Hz), 280 ms
            // (60 ms raised-cosine release tail + 25 ms trailing digital silence pad).
            let voices = [
                HarmonicVoice {
                    start_ms: 0.0,
                    duration_ms: 130.0,
                    freq_start_hz: 440.0,
                    freq_end_hz: 440.0,
                    gain: 0.90,
                    harmonics: [1.0, 0.20, 0.04],
                    decay_ms: [85.0, 40.0, 20.0],
                    attack_ms: 5.0,
                    release_ms: 30.0,
                    pan: 0.12,
                    stereo_detune_hz: 0.5,
                },
                HarmonicVoice {
                    start_ms: 68.0,
                    duration_ms: 187.0,
                    freq_start_hz: 329.63,
                    freq_end_hz: 329.63,
                    gain: 0.85,
                    harmonics: [1.0, 0.18, 0.03],
                    decay_ms: [95.0, 42.0, 18.0],
                    attack_ms: 5.0,
                    release_ms: 60.0,
                    pan: -0.12,
                    stereo_detune_hz: 0.5,
                },
            ];
            render_voices(280.0, &voices, 2_900.0, CUE_TARGET_PEAK_LINEAR * 0.92)
        }
        CallCue::MicMute => {
            // Brief, tactile damped low woodblock/switch click (115 ms incl. 27 ms trailing silence pad).
            let voices = [
                HarmonicVoice {
                    start_ms: 0.0,
                    duration_ms: 88.0,
                    freq_start_hz: 385.0,
                    freq_end_hz: 225.0,
                    gain: 1.0,
                    harmonics: [1.0, 0.22, 0.06],
                    decay_ms: [28.0, 14.0, 8.0],
                    attack_ms: 2.0,
                    release_ms: 24.0,
                    pan: -0.06,
                    stereo_detune_hz: 0.4,
                },
                HarmonicVoice {
                    start_ms: 0.0,
                    duration_ms: 34.0,
                    freq_start_hz: 760.0,
                    freq_end_hz: 520.0,
                    gain: 0.24,
                    harmonics: [1.0, 0.10, 0.0],
                    decay_ms: [10.0, 6.0, 4.0],
                    attack_ms: 1.2,
                    release_ms: 10.0,
                    pan: 0.06,
                    stereo_detune_hz: 0.0,
                },
            ];
            render_voices(115.0, &voices, 2_400.0, CUE_TARGET_PEAK_LINEAR * 0.90)
        }
        CallCue::MicUnmute => {
            // Brief, crisp upward marimba/switch tap (130 ms incl. 28 ms trailing silence pad).
            let voices = [
                HarmonicVoice {
                    start_ms: 0.0,
                    duration_ms: 102.0,
                    freq_start_hz: 370.0,
                    freq_end_hz: 587.33,
                    gain: 1.0,
                    harmonics: [1.0, 0.30, 0.10],
                    decay_ms: [36.0, 18.0, 10.0],
                    attack_ms: 1.8,
                    release_ms: 28.0,
                    pan: 0.08,
                    stereo_detune_hz: 0.6,
                },
                HarmonicVoice {
                    start_ms: 14.0,
                    duration_ms: 86.0,
                    freq_start_hz: 880.0,
                    freq_end_hz: 880.0,
                    gain: 0.38,
                    harmonics: [1.0, 0.18, 0.05],
                    decay_ms: [26.0, 14.0, 8.0],
                    attack_ms: 2.0,
                    release_ms: 26.0,
                    pan: -0.08,
                    stereo_detune_hz: 0.7,
                },
            ];
            render_voices(130.0, &voices, 4_800.0, CUE_TARGET_PEAK_LINEAR * 0.95)
        }
        CallCue::DeafenOn => {
            // Warm two-step muted descending chord (230 ms: D5+A4 -> A4+E4,
            // 58 ms raised-cosine release tail + 24 ms trailing digital silence pad).
            let voices = [
                HarmonicVoice {
                    start_ms: 0.0,
                    duration_ms: 110.0,
                    freq_start_hz: 587.33, // D5
                    freq_end_hz: 587.33,
                    gain: 0.75,
                    harmonics: [1.0, 0.22, 0.05],
                    decay_ms: [68.0, 32.0, 16.0],
                    attack_ms: 4.0,
                    release_ms: 24.0,
                    pan: -0.15,
                    stereo_detune_hz: 0.5,
                },
                HarmonicVoice {
                    start_ms: 0.0,
                    duration_ms: 110.0,
                    freq_start_hz: 440.0, // A4
                    freq_end_hz: 440.0,
                    gain: 0.65,
                    harmonics: [1.0, 0.18, 0.04],
                    decay_ms: [72.0, 34.0, 16.0],
                    attack_ms: 4.0,
                    release_ms: 24.0,
                    pan: 0.15,
                    stereo_detune_hz: 0.5,
                },
                HarmonicVoice {
                    start_ms: 62.0,
                    duration_ms: 144.0,
                    freq_start_hz: 440.0, // A4
                    freq_end_hz: 440.0,
                    gain: 0.75,
                    harmonics: [1.0, 0.16, 0.03],
                    decay_ms: [72.0, 32.0, 14.0],
                    attack_ms: 4.0,
                    release_ms: 58.0,
                    pan: 0.15,
                    stereo_detune_hz: 0.4,
                },
                HarmonicVoice {
                    start_ms: 62.0,
                    duration_ms: 144.0,
                    freq_start_hz: 329.63, // E4
                    freq_end_hz: 329.63,
                    gain: 0.70,
                    harmonics: [1.0, 0.15, 0.02],
                    decay_ms: [76.0, 34.0, 14.0],
                    attack_ms: 4.0,
                    release_ms: 58.0,
                    pan: -0.15,
                    stereo_detune_hz: 0.4,
                },
            ];
            render_voices(230.0, &voices, 2_700.0, CUE_TARGET_PEAK_LINEAR * 0.94)
        }
        CallCue::DeafenOff => {
            // Warm two-step opening ascending chord (230 ms: A4+E4 -> D5+A4,
            // 58 ms raised-cosine release tail + 24 ms trailing digital silence pad).
            let voices = [
                HarmonicVoice {
                    start_ms: 0.0,
                    duration_ms: 105.0,
                    freq_start_hz: 329.63, // E4
                    freq_end_hz: 329.63,
                    gain: 0.65,
                    harmonics: [1.0, 0.22, 0.05],
                    decay_ms: [68.0, 34.0, 16.0],
                    attack_ms: 3.5,
                    release_ms: 24.0,
                    pan: -0.15,
                    stereo_detune_hz: 0.5,
                },
                HarmonicVoice {
                    start_ms: 0.0,
                    duration_ms: 105.0,
                    freq_start_hz: 440.0, // A4
                    freq_end_hz: 440.0,
                    gain: 0.70,
                    harmonics: [1.0, 0.24, 0.06],
                    decay_ms: [70.0, 34.0, 18.0],
                    attack_ms: 3.5,
                    release_ms: 24.0,
                    pan: 0.15,
                    stereo_detune_hz: 0.5,
                },
                HarmonicVoice {
                    start_ms: 60.0,
                    duration_ms: 146.0,
                    freq_start_hz: 440.0, // A4
                    freq_end_hz: 440.0,
                    gain: 0.72,
                    harmonics: [1.0, 0.26, 0.07],
                    decay_ms: [76.0, 38.0, 20.0],
                    attack_ms: 3.5,
                    release_ms: 58.0,
                    pan: -0.16,
                    stereo_detune_hz: 0.7,
                },
                HarmonicVoice {
                    start_ms: 60.0,
                    duration_ms: 146.0,
                    freq_start_hz: 587.33, // D5
                    freq_end_hz: 587.33,
                    gain: 0.85,
                    harmonics: [1.0, 0.30, 0.09],
                    decay_ms: [82.0, 40.0, 20.0],
                    attack_ms: 3.5,
                    release_ms: 58.0,
                    pan: 0.16,
                    stereo_detune_hz: 0.8,
                },
            ];
            render_voices(230.0, &voices, 4_600.0, CUE_TARGET_PEAK_LINEAR)
        }
        CallCue::RingIncoming => {
            // Modern warm 4-note arpeggiated bell/marimba motif (~1.1 s motif + ~1.7 s silence = 2.8 s loop).
            // C5 -> E5 -> G5 -> B5 (warm Cmaj7 arpeggio)
            let voices = [
                HarmonicVoice {
                    start_ms: 0.0,
                    duration_ms: 480.0,
                    freq_start_hz: 523.25, // C5
                    freq_end_hz: 523.25,
                    gain: 0.88,
                    harmonics: [1.0, 0.28, 0.08],
                    decay_ms: [240.0, 110.0, 48.0],
                    attack_ms: 5.0,
                    release_ms: 70.0,
                    pan: -0.22,
                    stereo_detune_hz: 0.6,
                },
                HarmonicVoice {
                    start_ms: 145.0,
                    duration_ms: 480.0,
                    freq_start_hz: 659.25, // E5
                    freq_end_hz: 659.25,
                    gain: 0.90,
                    harmonics: [1.0, 0.26, 0.08],
                    decay_ms: [240.0, 105.0, 45.0],
                    attack_ms: 5.0,
                    release_ms: 70.0,
                    pan: -0.07,
                    stereo_detune_hz: 0.7,
                },
                HarmonicVoice {
                    start_ms: 290.0,
                    duration_ms: 520.0,
                    freq_start_hz: 783.99, // G5
                    freq_end_hz: 783.99,
                    gain: 0.94,
                    harmonics: [1.0, 0.28, 0.09],
                    decay_ms: [260.0, 115.0, 50.0],
                    attack_ms: 5.0,
                    release_ms: 80.0,
                    pan: 0.09,
                    stereo_detune_hz: 0.8,
                },
                HarmonicVoice {
                    start_ms: 435.0,
                    duration_ms: 665.0,
                    freq_start_hz: 987.77, // B5
                    freq_end_hz: 987.77,
                    gain: 1.0,
                    harmonics: [1.0, 0.24, 0.07],
                    decay_ms: [320.0, 130.0, 55.0],
                    attack_ms: 6.0,
                    release_ms: 110.0,
                    pan: 0.22,
                    stereo_detune_hz: 0.9,
                },
            ];
            render_voices(2_800.0, &voices, 4_200.0, CUE_TARGET_PEAK_LINEAR)
        }
        CallCue::RingOutgoing => {
            // Soft, understated warm low-volume ringback harmonic pulse (~0.85 s tone + ~2.15 s silence = 3.0 s loop).
            let voices = [
                HarmonicVoice {
                    start_ms: 0.0,
                    duration_ms: 850.0,
                    freq_start_hz: 261.63, // C4
                    freq_end_hz: 261.63,
                    gain: 0.80,
                    harmonics: [1.0, 0.16, 0.03],
                    decay_ms: [520.0, 220.0, 90.0],
                    attack_ms: 55.0,
                    release_ms: 190.0,
                    pan: -0.14,
                    stereo_detune_hz: 0.35,
                },
                HarmonicVoice {
                    start_ms: 0.0,
                    duration_ms: 850.0,
                    freq_start_hz: 392.00, // G4
                    freq_end_hz: 392.00,
                    gain: 0.65,
                    harmonics: [1.0, 0.14, 0.02],
                    decay_ms: [480.0, 200.0, 80.0],
                    attack_ms: 65.0,
                    release_ms: 210.0,
                    pan: 0.14,
                    stereo_detune_hz: 0.45,
                },
                HarmonicVoice {
                    start_ms: 15.0,
                    duration_ms: 820.0,
                    freq_start_hz: 587.33, // D5 (soft ninth shimmer)
                    freq_end_hz: 587.33,
                    gain: 0.28,
                    harmonics: [1.0, 0.08, 0.0],
                    decay_ms: [400.0, 150.0, 60.0],
                    attack_ms: 80.0,
                    release_ms: 220.0,
                    pan: 0.0,
                    stereo_detune_hz: 0.5,
                },
            ];
            render_voices(3_000.0, &voices, 2_200.0, RING_OUTGOING_TARGET_PEAK_LINEAR)
        }
    }
}

fn render_voices(
    total_duration_ms: f64,
    voices: &[HarmonicVoice],
    lpf_cutoff_hz: f64,
    target_peak: f32,
) -> Vec<f32> {
    let sr = f64::from(CANONICAL_AUDIO_SAMPLE_RATE_HZ);
    let total_frames = ((total_duration_ms / 1_000.0) * sr).round().max(1.0) as usize;
    let mut left = vec![0.0_f64; total_frames];
    let mut right = vec![0.0_f64; total_frames];

    for v in voices {
        let start_frame = ((v.start_ms / 1_000.0) * sr).round().max(0.0) as usize;
        let voice_frames = ((v.duration_ms / 1_000.0) * sr).round().max(1.0) as usize;
        let end_frame = (start_frame + voice_frames).min(total_frames);
        if start_frame >= end_frame {
            continue;
        }

        // Equal-power stereo pan.
        let pan_angle = (v.pan.clamp(-1.0, 1.0) + 1.0) * std::f64::consts::FRAC_PI_4;
        let pan_l = pan_angle.cos();
        let pan_r = pan_angle.sin();

        let attack_frames = ((v.attack_ms / 1_000.0) * sr).max(1.0);
        let release_frames = ((v.release_ms / 1_000.0) * sr).max(1.0);
        let total_v_frames = (end_frame - start_frame) as f64;

        let mut phase_l = [0.0_f64; 3];
        let mut phase_r = [0.0_f64; 3];

        for (i, frame_idx) in (start_frame..end_frame).enumerate() {
            let fi = i as f64;
            let t_ms = (fi / sr) * 1_000.0;
            let frac = (fi / total_v_frames.max(1.0)).clamp(0.0, 1.0);

            // Smooth raised-cosine attack & release envelope.
            let atk = if fi < attack_frames {
                0.5 * (1.0 - (std::f64::consts::PI * fi / attack_frames).cos())
            } else {
                1.0
            };
            let rem = total_v_frames - 1.0 - fi;
            let rel = if rem < release_frames {
                0.5 * (1.0 - (std::f64::consts::PI * rem.max(0.0) / release_frames).cos())
            } else {
                1.0
            };
            let env = atk * rel;

            // Exponential frequency glide when freq_start_hz != freq_end_hz.
            let base_freq = if (v.freq_start_hz - v.freq_end_hz).abs() > 1e-6 {
                v.freq_start_hz * (v.freq_end_hz / v.freq_start_hz).powf(frac)
            } else {
                v.freq_start_hz
            };

            let mut sample_l = 0.0_f64;
            let mut sample_r = 0.0_f64;
            for h in 0..3 {
                let harmonic_mult = (h + 1) as f64;
                let h_amp = v.harmonics[h];
                if h_amp <= 0.0 {
                    continue;
                }
                let h_decay = (-t_ms / v.decay_ms[h].max(1.0)).exp();
                let freq_l = (base_freq - v.stereo_detune_hz * 0.5) * harmonic_mult;
                let freq_r = (base_freq + v.stereo_detune_hz * 0.5) * harmonic_mult;
                phase_l[h] = (phase_l[h] + TAU * freq_l / sr) % TAU;
                phase_r[h] = (phase_r[h] + TAU * freq_r / sr) % TAU;
                sample_l += phase_l[h].sin() * h_amp * h_decay;
                sample_r += phase_r[h].sin() * h_amp * h_decay;
            }

            left[frame_idx] += sample_l * env * v.gain * pan_l;
            right[frame_idx] += sample_r * env * v.gain * pan_r;
        }
    }

    // Gentle 1-pole low-pass filter for warm modern tone.
    let alpha = 1.0 - (-TAU * lpf_cutoff_hz / sr).exp();
    let mut lp_l = 0.0_f64;
    let mut lp_r = 0.0_f64;
    for i in 0..total_frames {
        lp_l += alpha * (left[i] - lp_l);
        lp_r += alpha * (right[i] - lp_r);
        left[i] = lp_l;
        right[i] = lp_r;
    }

    // Remove any residual DC offset across the rendered buffer.
    let mean_l = left.iter().sum::<f64>() / total_frames as f64;
    let mean_r = right.iter().sum::<f64>() / total_frames as f64;
    for i in 0..total_frames {
        left[i] -= mean_l;
        right[i] -= mean_r;
    }

    // Peak-normalize to target_peak (<= -10 dBFS).
    let mut peak = 0.0_f64;
    for i in 0..total_frames {
        peak = peak.max(left[i].abs()).max(right[i].abs());
    }
    let norm_gain = if peak > 1e-9 {
        f64::from(target_peak) / peak
    } else {
        0.0
    };

    let mut out = Vec::with_capacity(total_frames * 2);
    for i in 0..total_frames {
        out.push((left[i] * norm_gain) as f32);
        out.push((right[i] * norm_gain) as f32);
    }

    // Smooth click-free fade-in (3 ms = 144 frames) and fade-out (5 ms = 240 frames).
    apply_endpoint_fades(&mut out, 144, 240);
    out
}

fn apply_endpoint_fades(stereo: &mut [f32], fade_in_frames: usize, fade_out_frames: usize) {
    let total_frames = stereo.len() / 2;
    if total_frames == 0 {
        return;
    }
    let fin = fade_in_frames.min(total_frames / 2);
    for i in 0..fin {
        let g = i as f32 / fin.max(1) as f32;
        stereo[i * 2] *= g;
        stereo[i * 2 + 1] *= g;
    }
    let fout = fade_out_frames.min(total_frames / 2);
    for i in 0..fout {
        let frame_idx = total_frames - 1 - i;
        let g = i as f32 / fout.max(1) as f32;
        stereo[frame_idx * 2] *= g;
        stereo[frame_idx * 2 + 1] *= g;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_cues_render_finite_stereo_bounded_click_free_with_zero_dc() {
        for cue in CallCue::ALL {
            let buf = cue.samples_48k_stereo();
            assert!(!buf.is_empty(), "{cue:?} rendered empty buffer");
            assert_eq!(buf.len() % 2, 0, "{cue:?} must be stereo interleaved");
            assert!(
                buf.iter().all(|s| s.is_finite()),
                "{cue:?} contains non-finite sample"
            );

            let peak = buf.iter().fold(0.0_f32, |acc, &s| acc.max(s.abs()));
            assert!(
                peak > 0.05 && peak <= 0.5,
                "{cue:?} peak {peak} out of expected (0.05, 0.5] bounds"
            );

            // Click-free endpoints.
            assert!(
                buf[0].abs() < 0.01 && buf[1].abs() < 0.01,
                "{cue:?} non-silent start samples: {}, {}",
                buf[0],
                buf[1]
            );
            let n = buf.len();
            assert!(
                buf[n - 2].abs() < 0.01 && buf[n - 1].abs() < 0.01,
                "{cue:?} non-silent end samples: {}, {}",
                buf[n - 2],
                buf[n - 1]
            );

            // Near-zero DC offset per channel.
            let frames = n / 2;
            let dc_l: f64 =
                buf.iter().step_by(2).map(|&s| f64::from(s)).sum::<f64>() / frames as f64;
            let dc_r: f64 = buf
                .iter()
                .skip(1)
                .step_by(2)
                .map(|&s| f64::from(s))
                .sum::<f64>()
                / frames as f64;
            assert!(
                dc_l.abs() < 1e-3 && dc_r.abs() < 1e-3,
                "{cue:?} DC offset too high: L={dc_l}, R={dc_r}"
            );

            // Lazy OnceLock returns the exact same Arc allocation on subsequent calls.
            let buf2 = cue.samples_48k_stereo();
            assert!(Arc::ptr_eq(&buf, &buf2), "{cue:?} must reuse OnceLock Arc");
        }
    }

    #[test]
    fn mute_vs_unmute_and_join_vs_leave_waveforms_are_distinct() {
        let mute = CallCue::MicMute.samples_48k_stereo();
        let unmute = CallCue::MicUnmute.samples_48k_stereo();
        assert_ne!(mute.as_ref(), unmute.as_ref());

        let join = CallCue::UserJoin.samples_48k_stereo();
        let leave = CallCue::UserLeave.samples_48k_stereo();
        assert_ne!(join.as_ref(), leave.as_ref());

        let deaf_on = CallCue::DeafenOn.samples_48k_stereo();
        let deaf_off = CallCue::DeafenOff.samples_48k_stereo();
        assert_ne!(deaf_on.as_ref(), deaf_off.as_ref());
    }

    #[test]
    fn join_burst_suppression_blocks_first_1500ms_and_allows_after() {
        let settings = CallCueSettings::default();
        let mut tracker = CallCueTracker::new();
        let t0 = Instant::now();

        let local_join = tracker.on_local_connected(t0, false, &settings);
        assert_eq!(
            local_join.map(|d| d.cue),
            Some(CallCue::UserJoin),
            "local connect should play 1 join chime"
        );

        // Remote joins at 0 ms, 500 ms, and exact 1500 ms boundary are suppressed.
        assert!(tracker
            .on_remote_participant_joined(t0, false, &settings)
            .is_none());
        assert!(tracker
            .on_remote_participant_joined(t0 + Duration::from_millis(500), false, &settings)
            .is_none());
        assert!(tracker
            .on_remote_participant_joined(t0 + Duration::from_millis(1_500), false, &settings)
            .is_none());

        // Remote join at 1501 ms plays normally.
        let after = tracker.on_remote_participant_joined(
            t0 + Duration::from_millis(1_501),
            false,
            &settings,
        );
        assert_eq!(after.map(|d| d.cue), Some(CallCue::UserJoin));
    }

    #[test]
    fn deafen_suppresses_join_leave_while_still_allowing_mute_unmute() {
        let settings = CallCueSettings::default();
        let mut tracker = CallCueTracker::new();
        let t0 = Instant::now();

        // Local join while deafened is suppressed.
        assert!(tracker.on_local_connected(t0, true, &settings).is_none());

        // Remote join/leave after burst window are still suppressed while deafened.
        assert!(tracker
            .on_remote_participant_joined(t0 + Duration::from_secs(3), true, &settings)
            .is_none());
        assert!(tracker
            .on_remote_participant_left(true, &settings)
            .is_none());

        // MicMute / MicUnmute ALWAYS play locally with bypass_deafen = true.
        let mute = CallCueTracker::on_local_mic_muted_changed(true, &settings)
            .expect("mute cue should play");
        assert_eq!(mute.cue, CallCue::MicMute);
        assert!(mute.bypass_deafen);

        let unmute = CallCueTracker::on_local_mic_muted_changed(false, &settings)
            .expect("unmute cue should play");
        assert_eq!(unmute.cue, CallCue::MicUnmute);
        assert!(unmute.bypass_deafen);

        // DeafenOn / DeafenOff also bypass deafen so they finish cleanly.
        let deaf_on = CallCueTracker::on_local_deafened_changed(true, &settings)
            .expect("deafen on cue should play");
        assert_eq!(deaf_on.cue, CallCue::DeafenOn);
        assert!(deaf_on.bypass_deafen);

        let deaf_off = CallCueTracker::on_local_deafened_changed(false, &settings)
            .expect("deafen off cue should play");
        assert_eq!(deaf_off.cue, CallCue::DeafenOff);
        assert!(deaf_off.bypass_deafen);

        // Local disconnect while deafened is suppressed; while undeafened it plays UserLeave.
        assert!(tracker.on_local_disconnected(true, &settings).is_none());
        let _ = tracker.on_local_connected(t0, false, &settings);
        let leave = tracker
            .on_local_disconnected(false, &settings)
            .expect("local leave should play when undeafened");
        assert_eq!(leave.cue, CallCue::UserLeave);
    }

    #[test]
    fn non_looping_chime_cues_have_trailing_silence_pad_and_smooth_decay_floor() {
        let expected_durations_ms = [
            (CallCue::UserJoin, 290u64),
            (CallCue::UserLeave, 280u64),
            (CallCue::DeafenOn, 230u64),
            (CallCue::DeafenOff, 230u64),
            (CallCue::MicMute, 115u64),
            (CallCue::MicUnmute, 130u64),
        ];
        let silence_pad_frames = (CANONICAL_AUDIO_SAMPLE_RATE_HZ as usize * 20) / 1_000; // 20 ms
        let decay_window_frames = (CANONICAL_AUDIO_SAMPLE_RATE_HZ as usize * 10) / 1_000; // 10 ms before pad

        for (cue, expected_ms) in expected_durations_ms {
            let clip = cue.as_decoded_clip();
            assert_eq!(
                clip.duration_ms, expected_ms,
                "{cue:?} duration mismatch (expected {expected_ms} ms)"
            );
            let buf = &clip.samples_48k_stereo;
            let total_frames = buf.len() / 2;
            assert!(
                total_frames > silence_pad_frames + decay_window_frames,
                "{cue:?} too short for decay + silence check"
            );

            let overall_peak = buf.iter().fold(0.0_f32, |acc, &s| acc.max(s.abs()));
            assert!(overall_peak > 0.05, "{cue:?} peak too low: {overall_peak}");

            // Trailing >= 20 ms digital silence pad must be near-zero (no abrupt clipped tail).
            let pad_start_sample = (total_frames - silence_pad_frames) * 2;
            let trailing_peak = buf[pad_start_sample..]
                .iter()
                .fold(0.0_f32, |acc, &s| acc.max(s.abs()));
            assert!(
                trailing_peak < 1e-3,
                "{cue:?} trailing 20 ms silence pad peak too high: {trailing_peak}"
            );

            // Final 10 ms immediately before the trailing silence pad must have decayed <= -20 dB
            // (<= 0.1 * overall_peak) before reaching silence.
            let decay_start_sample = (total_frames - silence_pad_frames - decay_window_frames) * 2;
            let pre_pad_peak = buf[decay_start_sample..pad_start_sample]
                .iter()
                .fold(0.0_f32, |acc, &s| acc.max(s.abs()));
            let floor_linear = overall_peak * 0.1; // -20 dB relative to cue peak
            assert!(
                pre_pad_peak <= floor_linear,
                "{cue:?} pre-pad decay peak {pre_pad_peak} exceeds -20 dB floor {floor_linear} (overall_peak={overall_peak})"
            );
        }
    }
}
