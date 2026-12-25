//! Zam-grade voice profiles (`StudioPure` / `Balanced`) and deterministic VAD / OpenMic / PTT gating.

use ratrix_media::{compute_audio_level, AudioLevel, CANONICAL_AUDIO_SAMPLE_RATE_HZ, SILENCE_DBFS};
use serde::{Deserialize, Serialize};

use crate::error::RtcValidationError;

/// Maps raw OS/backend audio device error strings into concise, actionable user-facing messages.
pub fn classify_audio_device_error(raw: &str, is_input: bool) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return if is_input {
            "No microphone detected (joined listen-only)".to_owned()
        } else {
            "No output device detected".to_owned()
        };
    }
    let low = trimmed.to_ascii_lowercase();
    if low.contains("ebusy")
        || low.contains("device or resource busy")
        || low.contains("audclnt_e_device_in_use")
        || low.contains("devicebusy")
        || low.contains("device is busy")
    {
        return "Audio device is in use by another app".to_owned();
    }
    if low.contains("eacces")
        || low.contains("e_accessdenied")
        || low.contains("access is denied")
        || low.contains("permission denied")
        || low.contains("permissiondenied")
    {
        return if is_input {
            "Microphone access blocked by OS privacy settings".to_owned()
        } else {
            "Audio access blocked by OS privacy settings".to_owned()
        };
    }
    if low.contains("no pipewire")
        || low.contains("connection refused")
        || low.contains("host is down")
        || low.contains("server shut down")
        || low.contains("server shutdown")
        || low.contains("broken pipe")
        || low.contains("epipe")
        || low.contains("econnreset")
        || low.contains("hostunavailable")
    {
        return "Audio server unavailable or restarting — retrying".to_owned();
    }
    if low.contains("e_notfound")
        || low.contains("no input device")
        || low.contains("no default input")
        || low.contains("no output device")
        || low.contains("no default output")
        || low.contains("devicenotavailable")
        || low.contains("not found")
    {
        return if is_input {
            "No microphone detected (joined listen-only)".to_owned()
        } else {
            "No output device detected".to_owned()
        };
    }
    trimmed.to_owned()
}

/// Minimum recommended StudioPure Opus bitrate (`64 kbps`).
pub const STUDIO_PURE_MIN_BITRATE_BPS: u64 = 64_000;

/// Default StudioPure Opus bitrate (`96 kbps`, 48 kHz fullband).
pub const STUDIO_PURE_DEFAULT_BITRATE_BPS: u64 = 96_000;

/// Default Balanced Call Opus bitrate (`48 kbps`, 48 kHz fullband with AEC + light NS).
pub const BALANCED_DEFAULT_BITRATE_BPS: u64 = 48_000;

/// Default VAD activation threshold in dBFS.
pub const DEFAULT_VAD_THRESHOLD_DBFS: f32 = -42.0;

/// Default VAD release holdover in milliseconds.
pub const DEFAULT_VAD_HOLDOVER_MS: u32 = 250;

/// Default Auto Mic Sensitivity setting (ON by default).
pub const DEFAULT_VAD_AUTO_SENSITIVITY: bool = true;

/// Default Push-to-Talk release tail delay in milliseconds.
pub const DEFAULT_PTT_RELEASE_DELAY_MS: u32 = 120;

/// Consecutive 10 ms frames required to open the VAD gate (`20 ms`), rejecting single-frame slams.
pub const VAD_ONSET_CONFIRM_FRAMES: u8 = 2;

/// Fixed pre-roll buffer depth in 10 ms frames (`20 ms`) to preserve leading speech consonants.
pub const VAD_PRE_ROLL_FRAMES: usize = 2;

/// Smooth cosine fade-in / fade-out length in milliseconds on gate open/close transitions.
pub const VAD_GATE_FADE_MS: f32 = 5.0;

/// Neural RNNoise VAD probability threshold required to open the gate alongside RMS threshold.
pub const VAD_NEURAL_OPEN_PROB: f32 = 0.45;

/// Neural RNNoise VAD probability threshold to keep extending holdover while already open.
pub const VAD_NEURAL_HOLD_PROB: f32 = 0.25;

/// Holdover RMS hysteresis below `effective_threshold` (dB) to prevent choppy tails.
pub const VAD_HOLD_HYSTERESIS_DB: f32 = 3.0;

/// High-energy RMS margin (dB above `effective_threshold`) that overrides low neural VAD after 40 ms.
pub const VAD_HIGH_ENERGY_OVERRIDE_DB: f32 = 8.0;

/// Consecutive 10 ms frames (`40 ms`) required for high-energy override (e.g. loud laughter/shouting).
pub const VAD_HIGH_ENERGY_OVERRIDE_FRAMES: u8 = 4;

/// Headroom above tracked noise floor (dB) used in Auto Mic Sensitivity mode.
pub const VAD_AUTO_SENSITIVITY_MARGIN_DB: f32 = 10.0;

/// Minimum adaptive threshold in Auto Mic Sensitivity mode (dBFS).
pub const VAD_AUTO_THRESHOLD_MIN_DBFS: f32 = -55.0;

/// Maximum adaptive threshold in Auto Mic Sensitivity mode (dBFS).
pub const VAD_AUTO_THRESHOLD_MAX_DBFS: f32 = -24.0;

/// Initial noise-floor estimate (`-52 dBFS` -> initial effective threshold `-42 dBFS`).
const VAD_INITIAL_NOISE_FLOOR_DBFS: f32 = -52.0;
const VAD_NOISE_FLOOR_MIN_DBFS: f32 = -65.0;
const VAD_NOISE_FLOOR_MAX_DBFS: f32 = -34.0;
const VAD_NOISE_FLOOR_FAST_DROP_ALPHA: f32 = 0.08;
const VAD_NOISE_FLOOR_SLOW_CLIMB_ALPHA_NEURAL: f32 = 0.015;
const VAD_NOISE_FLOOR_SLOW_CLIMB_ALPHA_FALLBACK: f32 = 0.010;
const VAD_NEURAL_NON_SPEECH_MAX_PROB: f32 = 0.20;

const fn default_auto_sensitivity() -> bool {
    DEFAULT_VAD_AUTO_SENSITIVITY
}

/// Voice fidelity profile selector (`SPEC.md` §4.4).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum VoiceProfile {
    /// 48 kHz fullband high-bitrate Opus (`64–96 kbps`), WebRTC AGC, NS, and AEC3 bypassed.
    StudioPure,
    /// Enables live WebRTC AEC3 + HPF and DTX/RED (default; pair with RNNoise toggle).
    #[default]
    Balanced,
}

impl VoiceProfile {
    /// Human-readable label for Settings UI.
    #[inline]
    pub const fn label(self) -> &'static str {
        match self {
            Self::StudioPure => "Studio / Pure",
            Self::Balanced => "Balanced Call",
        }
    }

    /// Concrete WebRTC capture & Opus encoding parameters for this profile.
    #[inline]
    pub const fn params(self) -> VoiceProfileParams {
        match self {
            Self::StudioPure => VoiceProfileParams {
                sample_rate_hz: CANONICAL_AUDIO_SAMPLE_RATE_HZ,
                opus_bitrate_bps: STUDIO_PURE_DEFAULT_BITRATE_BPS,
                echo_cancellation: false,
                noise_suppression: false,
                auto_gain_control: false,
                dtx: false,
                red: true,
            },
            Self::Balanced => VoiceProfileParams {
                sample_rate_hz: CANONICAL_AUDIO_SAMPLE_RATE_HZ,
                opus_bitrate_bps: BALANCED_DEFAULT_BITRATE_BPS,
                echo_cancellation: true,
                noise_suppression: true,
                auto_gain_control: false,
                dtx: true,
                red: true,
            },
        }
    }
}

/// Resolved WebRTC audio processing and Opus encoding parameters derived from [`VoiceProfile`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct VoiceProfileParams {
    pub sample_rate_hz: u32,
    pub opus_bitrate_bps: u64,
    pub echo_cancellation: bool,
    pub noise_suppression: bool,
    pub auto_gain_control: bool,
    pub dtx: bool,
    pub red: bool,
}

/// Microphone transmission gating mode.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub enum VoiceInputMode {
    /// Transmit when speech crosses threshold (`auto_sensitivity` adaptive or manual `threshold_dbfs`),
    /// staying open for `holdover_ms`.
    VoiceActivity {
        threshold_dbfs: f32,
        holdover_ms: u32,
        #[serde(default = "default_auto_sensitivity")]
        auto_sensitivity: bool,
    },
    /// Always transmit whenever unmuted and undeafened.
    OpenMic,
    /// Transmit only while global Push-to-Talk is held (plus `release_delay_ms` tail).
    PushToTalk { release_delay_ms: u32 },
}

impl Default for VoiceInputMode {
    fn default() -> Self {
        Self::VoiceActivity {
            threshold_dbfs: DEFAULT_VAD_THRESHOLD_DBFS,
            holdover_ms: DEFAULT_VAD_HOLDOVER_MS,
            auto_sensitivity: DEFAULT_VAD_AUTO_SENSITIVITY,
        }
    }
}

impl VoiceInputMode {
    /// Validates VAD threshold invariants (`SILENCE_DBFS..=0.0`, finite).
    pub fn validate(self) -> Result<Self, RtcValidationError> {
        if let Self::VoiceActivity { threshold_dbfs, .. } = self {
            if !threshold_dbfs.is_finite() || !(SILENCE_DBFS..=0.0).contains(&threshold_dbfs) {
                return Err(RtcValidationError::InvalidVadThreshold(threshold_dbfs));
            }
        }
        Ok(self)
    }
}

/// Output of a single deterministic [`VoiceGate::evaluate`] step.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct VoiceGateDecision {
    pub level: AudioLevel,
    pub transmit: bool,
}

/// Pure deterministic microphone gate supporting hybrid Neural + Auto-Sensitivity VAD,
/// OpenMic, and Push-to-Talk.
#[derive(Debug, Clone)]
pub struct VoiceGate {
    mode: VoiceInputMode,
    ptt_pressed: bool,
    ptt_released_at_ms: Option<u64>,
    vad_last_active_ms: Option<u64>,
    vad_gate_open: bool,
    vad_onset_frames: u8,
    vad_high_energy_frames: u8,
    noise_floor_dbfs: f32,
}

impl VoiceGate {
    pub fn new(mode: VoiceInputMode) -> Self {
        Self {
            mode,
            ptt_pressed: false,
            ptt_released_at_ms: None,
            vad_last_active_ms: None,
            vad_gate_open: false,
            vad_onset_frames: 0,
            vad_high_energy_frames: 0,
            noise_floor_dbfs: VAD_INITIAL_NOISE_FLOOR_DBFS,
        }
    }

    #[inline]
    pub const fn mode(&self) -> VoiceInputMode {
        self.mode
    }

    /// Current asymmetric background noise-floor estimate in dBFS.
    #[inline]
    pub const fn noise_floor_dbfs(&self) -> f32 {
        self.noise_floor_dbfs
    }

    /// Active VAD threshold in dBFS (adaptive `clamp(noise_floor + 10, -55, -24)` when Auto
    /// Sensitivity is enabled, or the configured manual `threshold_dbfs`).
    #[inline]
    pub fn effective_threshold_dbfs(&self) -> f32 {
        match self.mode {
            VoiceInputMode::VoiceActivity {
                threshold_dbfs,
                auto_sensitivity,
                ..
            } => {
                if auto_sensitivity {
                    (self.noise_floor_dbfs + VAD_AUTO_SENSITIVITY_MARGIN_DB)
                        .clamp(VAD_AUTO_THRESHOLD_MIN_DBFS, VAD_AUTO_THRESHOLD_MAX_DBFS)
                } else {
                    threshold_dbfs
                }
            }
            _ => DEFAULT_VAD_THRESHOLD_DBFS,
        }
    }

    pub fn set_mode(&mut self, mode: VoiceInputMode) {
        self.mode = mode;
        if !matches!(mode, VoiceInputMode::VoiceActivity { .. }) {
            self.vad_last_active_ms = None;
            self.vad_gate_open = false;
            self.vad_onset_frames = 0;
            self.vad_high_energy_frames = 0;
        }
        if !matches!(mode, VoiceInputMode::PushToTalk { .. }) {
            self.ptt_pressed = false;
            self.ptt_released_at_ms = None;
        }
    }

    #[inline]
    pub const fn is_ptt_pressed(&self) -> bool {
        self.ptt_pressed
    }

    /// Updates global Push-to-Talk state from [`ratrix_media::PttEvent`].
    pub fn set_ptt_pressed(&mut self, pressed: bool, now_ms: u64) {
        if pressed {
            self.ptt_pressed = true;
            self.ptt_released_at_ms = None;
        } else if self.ptt_pressed {
            self.ptt_pressed = false;
            self.ptt_released_at_ms = Some(now_ms);
        }
    }

    /// Evaluates live RMS level without neural VAD probability (RNNoise-off fallback).
    pub fn evaluate(
        &mut self,
        samples: &[f32],
        now_ms: u64,
        local_muted: bool,
        local_deafened: bool,
    ) -> VoiceGateDecision {
        self.evaluate_with_vad(samples, None, now_ms, local_muted, local_deafened)
    }

    /// Evaluates live RMS level + optional RNNoise neural `vad_prob` (`0.0..=1.0`) and returns
    /// whether the frame should be transmitted over LiveKit (respecting local mute/deafen).
    pub fn evaluate_with_vad(
        &mut self,
        samples: &[f32],
        vad_prob: Option<f32>,
        now_ms: u64,
        local_muted: bool,
        local_deafened: bool,
    ) -> VoiceGateDecision {
        let level = compute_audio_level(samples);
        let vad_prob = vad_prob
            .filter(|p| p.is_finite())
            .map(|p| p.clamp(0.0, 1.0));

        // Update asymmetric background noise-floor EMA while live audio is present.
        if matches!(self.mode, VoiceInputMode::VoiceActivity { .. })
            && level.rms_dbfs > SILENCE_DBFS + 0.5
        {
            let target_floor = level
                .rms_dbfs
                .clamp(VAD_NOISE_FLOOR_MIN_DBFS, VAD_NOISE_FLOOR_MAX_DBFS);
            if target_floor < self.noise_floor_dbfs {
                // Fast drop toward quieter room floor.
                self.noise_floor_dbfs +=
                    VAD_NOISE_FLOOR_FAST_DROP_ALPHA * (target_floor - self.noise_floor_dbfs);
            } else {
                // Slow climb only on non-speech / low neural VAD frames.
                let is_non_speech = match vad_prob {
                    Some(p) => p < VAD_NEURAL_NON_SPEECH_MAX_PROB,
                    None => !self.vad_gate_open || level.rms_dbfs < -28.0,
                };
                if is_non_speech {
                    let alpha = if vad_prob.is_some() {
                        VAD_NOISE_FLOOR_SLOW_CLIMB_ALPHA_NEURAL
                    } else {
                        VAD_NOISE_FLOOR_SLOW_CLIMB_ALPHA_FALLBACK
                    };
                    self.noise_floor_dbfs += alpha * (target_floor - self.noise_floor_dbfs);
                }
            }
            self.noise_floor_dbfs = self
                .noise_floor_dbfs
                .clamp(VAD_NOISE_FLOOR_MIN_DBFS, VAD_NOISE_FLOOR_MAX_DBFS);
        }

        if local_muted || local_deafened {
            self.vad_gate_open = false;
            self.vad_onset_frames = 0;
            self.vad_high_energy_frames = 0;
            self.vad_last_active_ms = None;
            return VoiceGateDecision {
                level,
                transmit: false,
            };
        }

        let transmit = match self.mode {
            VoiceInputMode::OpenMic => true,
            VoiceInputMode::VoiceActivity {
                threshold_dbfs,
                holdover_ms,
                auto_sensitivity,
            } => {
                let effective_threshold = if auto_sensitivity {
                    (self.noise_floor_dbfs + VAD_AUTO_SENSITIVITY_MARGIN_DB)
                        .clamp(VAD_AUTO_THRESHOLD_MIN_DBFS, VAD_AUTO_THRESHOLD_MAX_DBFS)
                } else {
                    threshold_dbfs
                };

                if level.rms_dbfs >= effective_threshold + VAD_HIGH_ENERGY_OVERRIDE_DB {
                    self.vad_high_energy_frames = self.vad_high_energy_frames.saturating_add(1);
                } else {
                    self.vad_high_energy_frames = 0;
                }
                let high_energy_override =
                    self.vad_high_energy_frames >= VAD_HIGH_ENERGY_OVERRIDE_FRAMES;

                if !self.vad_gate_open {
                    let onset_qualifies = match vad_prob {
                        Some(p) => {
                            level.rms_dbfs >= effective_threshold
                                && (p >= VAD_NEURAL_OPEN_PROB || high_energy_override)
                        }
                        None => level.rms_dbfs >= effective_threshold,
                    };
                    if onset_qualifies {
                        self.vad_onset_frames = self.vad_onset_frames.saturating_add(1);
                    } else {
                        self.vad_onset_frames = 0;
                    }
                    if self.vad_onset_frames >= VAD_ONSET_CONFIRM_FRAMES
                        || (vad_prob.is_some() && high_energy_override)
                    {
                        self.vad_gate_open = true;
                        self.vad_last_active_ms = Some(now_ms);
                        true
                    } else {
                        false
                    }
                } else {
                    let hold_qualifies = match vad_prob {
                        Some(p) => {
                            (level.rms_dbfs >= effective_threshold - VAD_HOLD_HYSTERESIS_DB
                                && p >= VAD_NEURAL_HOLD_PROB)
                                || high_energy_override
                        }
                        None => level.rms_dbfs >= effective_threshold - VAD_HOLD_HYSTERESIS_DB,
                    };
                    if hold_qualifies {
                        self.vad_last_active_ms = Some(now_ms);
                        true
                    } else if let Some(last_active) = self.vad_last_active_ms {
                        if now_ms.saturating_sub(last_active) <= u64::from(holdover_ms) {
                            true
                        } else {
                            self.vad_gate_open = false;
                            self.vad_onset_frames = 0;
                            self.vad_last_active_ms = None;
                            false
                        }
                    } else {
                        self.vad_gate_open = false;
                        self.vad_onset_frames = 0;
                        false
                    }
                }
            }
            VoiceInputMode::PushToTalk { release_delay_ms } => {
                if self.ptt_pressed {
                    true
                } else if let Some(released_ms) = self.ptt_released_at_ms {
                    now_ms.saturating_sub(released_ms) <= u64::from(release_delay_ms)
                } else {
                    false
                }
            }
        };

        VoiceGateDecision { level, transmit }
    }
}

/// Pre-allocated fixed 2-frame (`20 ms`) pre-roll ring buffer and `5 ms` cosine fade-in/fade-out
/// processor for clickless microphone gating in `spawn_mic_gate_pump`.
#[derive(Debug, Clone)]
pub struct SmoothGateProcessor {
    pre_roll: [Vec<f32>; VAD_PRE_ROLL_FRAMES],
    pre_roll_ts: [u64; VAD_PRE_ROLL_FRAMES],
    head: usize,
    len: usize,
    was_open: bool,
    fade_samples: usize,
}

impl Default for SmoothGateProcessor {
    fn default() -> Self {
        Self::new_48khz()
    }
}

impl SmoothGateProcessor {
    pub fn new(sample_rate_hz: u32) -> Self {
        let sr = if sample_rate_hz == 0 {
            CANONICAL_AUDIO_SAMPLE_RATE_HZ
        } else {
            sample_rate_hz
        };
        let frame_cap = (sr as usize / 100).max(480);
        let fade_samples = ((sr as f32 * VAD_GATE_FADE_MS * 0.001).round() as usize).max(16);
        Self {
            pre_roll: [Vec::with_capacity(frame_cap), Vec::with_capacity(frame_cap)],
            pre_roll_ts: [0; VAD_PRE_ROLL_FRAMES],
            head: 0,
            len: 0,
            was_open: false,
            fade_samples,
        }
    }

    #[inline]
    pub fn new_48khz() -> Self {
        Self::new(CANONICAL_AUDIO_SAMPLE_RATE_HZ)
    }

    #[inline]
    pub const fn fade_samples(&self) -> usize {
        self.fade_samples
    }

    pub fn reset(&mut self) {
        self.head = 0;
        self.len = 0;
        self.was_open = false;
    }

    /// Processes one captured frame into `out` (reusing `out`'s buffer with zero steady-state
    /// heap allocations) and returns the timestamp associated with the emitted frame.
    ///
    /// When `use_pre_roll` is `true` (VAD mode), maintains a fixed 2-frame (`20 ms`) pre-roll FIFO
    /// so confirmed speech preserves leading consonants; applies a `5 ms` cosine fade-in on
    /// `closed -> open` and a `5 ms` cosine fade-out on `open -> closed`.
    pub fn process_into(
        &mut self,
        input: &[f32],
        timestamp_us: u64,
        gate_open: bool,
        use_pre_roll: bool,
        out: &mut Vec<f32>,
    ) -> u64 {
        let prev_open = self.was_open;
        self.was_open = gate_open;

        if !use_pre_roll {
            self.head = 0;
            self.len = 0;
            out.clear();
            if gate_open {
                out.extend_from_slice(input);
                if !prev_open {
                    apply_cosine_fade_in(out, self.fade_samples);
                }
            } else if prev_open {
                out.extend_from_slice(input);
                apply_cosine_fade_out(out, self.fade_samples);
            } else {
                out.resize(input.len(), 0.0);
            }
            return timestamp_us;
        }

        if self.len < VAD_PRE_ROLL_FRAMES {
            let tail = (self.head + self.len) % VAD_PRE_ROLL_FRAMES;
            self.pre_roll[tail].clear();
            self.pre_roll[tail].extend_from_slice(input);
            self.pre_roll_ts[tail] = timestamp_us;
            self.len += 1;

            if gate_open || prev_open {
                let slot = self.head;
                out.clear();
                out.extend_from_slice(&self.pre_roll[slot]);
                let out_ts = self.pre_roll_ts[slot];
                self.head = (self.head + 1) % VAD_PRE_ROLL_FRAMES;
                self.len -= 1;
                if gate_open && !prev_open {
                    apply_cosine_fade_in(out, self.fade_samples);
                } else if !gate_open && prev_open {
                    apply_cosine_fade_out(out, self.fade_samples);
                }
                return out_ts;
            }
            out.clear();
            out.resize(input.len(), 0.0);
            return timestamp_us;
        }

        // Steady-state 2-frame pre-roll FIFO: pop oldest slot and overwrite with current frame.
        let slot = self.head;
        let out_ts = self.pre_roll_ts[slot];
        out.clear();
        if gate_open || prev_open {
            out.extend_from_slice(&self.pre_roll[slot]);
            if gate_open && !prev_open {
                apply_cosine_fade_in(out, self.fade_samples);
            } else if !gate_open && prev_open {
                apply_cosine_fade_out(out, self.fade_samples);
            }
        } else {
            out.resize(input.len(), 0.0);
        }

        self.pre_roll[slot].clear();
        self.pre_roll[slot].extend_from_slice(input);
        self.pre_roll_ts[slot] = timestamp_us;
        self.head = (self.head + 1) % VAD_PRE_ROLL_FRAMES;

        if gate_open || prev_open {
            out_ts
        } else {
            timestamp_us
        }
    }
}

#[inline]
fn apply_cosine_fade_in(samples: &mut [f32], fade_samples: usize) {
    let n = fade_samples.min(samples.len());
    if n == 0 {
        return;
    }
    let denom = n as f32;
    for (i, s) in samples[..n].iter_mut().enumerate() {
        let w = 0.5 - 0.5 * (std::f32::consts::PI * (i as f32) / denom).cos();
        *s *= w;
    }
}

#[inline]
fn apply_cosine_fade_out(samples: &mut [f32], fade_samples: usize) {
    let n = fade_samples.min(samples.len());
    if n == 0 {
        return;
    }
    let denom = n as f32;
    for (i, s) in samples[..n].iter_mut().enumerate() {
        let w = 0.5 + 0.5 * (std::f32::consts::PI * (i as f32) / denom).cos();
        *s *= w;
    }
    samples[n..].fill(0.0);
}

/// Ephemeral LiveKit data-channel topic carrying in-call microphone test state (`testing_mic`).
pub const MIC_TEST_DATA_TOPIC: &str = "m.ratrix.mic_test";
/// Maximum accepted byte length for an incoming `m.ratrix.mic_test` payload.
pub const MAX_MIC_TEST_PAYLOAD_BYTES: usize = 64;

/// Compact ephemeral payload broadcast while a participant tests their microphone in-call.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct MicTestSignal {
    pub testing_mic: bool,
}

/// Serializes a [`MicTestSignal`] for `MIC_TEST_DATA_TOPIC`.
pub fn encode_mic_test_signal(testing_mic: bool) -> Vec<u8> {
    serde_json::to_vec(&MicTestSignal { testing_mic }).unwrap_or_default()
}

/// Parses and validates an incoming `MIC_TEST_DATA_TOPIC` packet.
///
/// In encrypted calls, unencrypted packets are rejected so spoofed plaintext cannot toggle
/// a peer's `TESTING MIC` badge.
pub fn parse_mic_test_signal(
    call_is_encrypted: bool,
    was_encrypted: bool,
    payload: &[u8],
) -> Option<bool> {
    if call_is_encrypted && !was_encrypted {
        return None;
    }
    if payload.is_empty() || payload.len() > MAX_MIC_TEST_PAYLOAD_BYTES {
        return None;
    }
    serde_json::from_slice::<MicTestSignal>(payload)
        .ok()
        .map(|s| s.testing_mic)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn voice_profile_defaults_and_dsp_flags() {
        assert_eq!(VoiceProfile::default(), VoiceProfile::Balanced);

        let pure = VoiceProfile::StudioPure.params();
        assert_eq!(pure.sample_rate_hz, 48_000);
        assert!(
            (STUDIO_PURE_MIN_BITRATE_BPS..=STUDIO_PURE_DEFAULT_BITRATE_BPS)
                .contains(&pure.opus_bitrate_bps)
        );
        assert!(!pure.echo_cancellation);
        assert!(!pure.noise_suppression);
        assert!(!pure.auto_gain_control);
        assert!(!pure.dtx);

        let balanced = VoiceProfile::Balanced.params();
        assert_eq!(balanced.sample_rate_hz, 48_000);
        assert!(balanced.echo_cancellation);
        assert!(balanced.noise_suppression);
    }

    #[test]
    fn vad_gate_triggers_and_holds_over_without_clipping_meter() {
        let mut gate = VoiceGate::new(VoiceInputMode::VoiceActivity {
            threshold_dbfs: -30.0,
            holdover_ms: 200,
            auto_sensitivity: false,
        });

        let quiet = vec![0.001_f32; 480]; // ~ -60 dBFS
        let loud = vec![0.25_f32; 480]; // ~ -12 dBFS

        let d0 = gate.evaluate(&quiet, 100, false, false);
        assert!(!d0.transmit);
        assert!(d0.level.rms_dbfs < -30.0);

        // Single 10 ms loud frame does NOT open the gate (onset requires 2 consecutive frames = 20 ms).
        let d_onset1 = gate.evaluate(&loud, 190, false, false);
        assert!(!d_onset1.transmit);
        assert!(d_onset1.level.rms_dbfs > -30.0);

        // Second consecutive loud frame confirms speech and opens the gate.
        let d1 = gate.evaluate(&loud, 200, false, false);
        assert!(d1.transmit);
        assert!(d1.level.rms_dbfs > -30.0);

        // Holdover keeps gate open for 200 ms.
        let d2 = gate.evaluate(&quiet, 350, false, false);
        assert!(d2.transmit);

        // Expires past 200 ms.
        let d3 = gate.evaluate(&quiet, 405, false, false);
        assert!(!d3.transmit);

        // Mute suppresses transmit while preserving live RMS meter.
        let d4 = gate.evaluate(&loud, 500, true, false);
        assert!(!d4.transmit);
        assert!(d4.level.rms_dbfs > -20.0);
    }

    #[test]
    fn vad_rejects_single_frame_door_slam_preserves_preroll_and_smooth_fades() {
        let mut gate = VoiceGate::new(VoiceInputMode::VoiceActivity {
            threshold_dbfs: -35.0,
            holdover_ms: 250,
            auto_sensitivity: false,
        });
        let mut smooth = SmoothGateProcessor::new_48khz();
        let mut out = Vec::with_capacity(480);

        let quiet = vec![0.001_f32; 480]; // -60 dBFS
        let door_slam = vec![0.8_f32; 480]; // -2 dBFS single 10 ms slam

        // 1. Single 10 ms door slam (both with and without neural VAD) MUST NOT open the gate.
        assert!(!gate.evaluate(&quiet, 0, false, false).transmit);
        assert!(!gate.evaluate(&door_slam, 10, false, false).transmit);
        assert!(!gate.evaluate(&quiet, 20, false, false).transmit);
        assert!(
            !gate
                .evaluate_with_vad(&door_slam, Some(0.95), 30, false, false)
                .transmit
        );
        assert!(
            !gate
                .evaluate_with_vad(&quiet, Some(0.05), 40, false, false)
                .transmit
        );

        // 2. Hybrid neural gating: loud non-speech (< 0.45 prob) rejected unless sustained >= 40 ms (+8 dB).
        let medium_clack = vec![0.05_f32; 480]; // ~ -26 dBFS (> -35, but +9 dB -> let's test +3 dB below override)
        let non_speech_above_thresh = vec![0.03_f32; 480]; // ~ -30.5 dBFS (above -35, below -27 override)
        for i in 0..6u64 {
            assert!(
                !gate
                    .evaluate_with_vad(
                        &non_speech_above_thresh,
                        Some(0.10),
                        100 + i * 10,
                        false,
                        false
                    )
                    .transmit,
                "low neural vad_prob below +8 dB override must not open gate"
            );
        }
        // Sustained >= 40 ms (4 frames) loud laughter/shouting (+8 dB override) opens even with low vad_prob.
        let mut opened_override = false;
        for i in 0..4u64 {
            let d = gate.evaluate_with_vad(&medium_clack, Some(0.10), 200 + i * 10, false, false);
            if i < 3 {
                assert!(!d.transmit);
            } else {
                opened_override = d.transmit;
            }
        }
        assert!(opened_override, "40 ms high-energy override must open gate");

        // 3. Clean >= 20 ms speech opens gate, preserves 2-frame pre-roll (leading consonant),
        //    and applies smooth 5 ms cosine fade-in on open and fade-out on close.
        let mut gate2 = VoiceGate::new(VoiceInputMode::VoiceActivity {
            threshold_dbfs: -35.0,
            holdover_ms: 20,
            auto_sensitivity: false,
        });
        let ambient = vec![0.002_f32; 480];
        let consonant = vec![0.20_f32; 480]; // Frame A (leading consonant, onset 1)
        let vowel = vec![0.30_f32; 480]; // Frame B (vowel, onset 2 -> opens gate)
        let speech_cont = vec![0.25_f32; 480]; // Frame C

        // Seed pre-roll with ambient frame.
        let d_amb = gate2.evaluate_with_vad(&ambient, Some(0.05), 0, false, false);
        assert!(!d_amb.transmit);
        smooth.process_into(&ambient, 0, d_amb.transmit, true, &mut out);
        assert!(out.iter().all(|&s| s == 0.0));

        // Onset frame 1 (consonant): gate still closed, consonant buffered in 2-frame pre-roll.
        let d_cons = gate2.evaluate_with_vad(&consonant, Some(0.85), 10, false, false);
        assert!(!d_cons.transmit);
        smooth.process_into(&consonant, 10_000, d_cons.transmit, true, &mut out);
        assert!(out.iter().all(|&s| s == 0.0));

        // Onset frame 2 (vowel): gate opens! Emits pre-rolled ambient frame with 5 ms cosine fade-in.
        let d_vow = gate2.evaluate_with_vad(&vowel, Some(0.90), 20, false, false);
        assert!(d_vow.transmit);
        let ts_open = smooth.process_into(&vowel, 20_000, d_vow.transmit, true, &mut out);
        assert_eq!(ts_open, 0);
        // Sample 0 of fade-in is 0.0; sample 240+ reaches full ambient amplitude (0.002).
        assert!(out[0].abs() < 1e-6);
        assert!((out[120] - 0.001).abs() < 1e-4);
        assert!((out[300] - 0.002).abs() < 1e-5);

        // Next tick: pre-rolled leading consonant (0.20) is emitted intact at full amplitude!
        let d_cont = gate2.evaluate_with_vad(&speech_cont, Some(0.90), 30, false, false);
        assert!(d_cont.transmit);
        let ts_cons = smooth.process_into(&speech_cont, 30_000, d_cont.transmit, true, &mut out);
        assert_eq!(ts_cons, 10_000);
        assert!(
            out.iter().all(|&s| (s - 0.20).abs() < 1e-6),
            "leading consonant from pre-roll must be preserved intact"
        );

        // Holdover expires -> gate closes -> smooth 5 ms cosine fade-out (not hard jump to 0).
        let _ = gate2.evaluate_with_vad(&ambient, Some(0.05), 40, false, false);
        let _ = gate2.evaluate_with_vad(&ambient, Some(0.05), 50, false, false);
        let d_close = gate2.evaluate_with_vad(&ambient, Some(0.05), 60, false, false);
        assert!(!d_close.transmit);
        smooth.process_into(&ambient, 60_000, d_close.transmit, true, &mut out);
        // First sample is non-zero (continuous from open signal), midpoint is half, tail >= 240 is 0.0.
        assert!(out[0] > 0.1, "fade-out must start smoothly, got {}", out[0]);
        assert!(out[120] < out[0] * 0.6 && out[120] > out[0] * 0.4);
        assert!(out[240..].iter().all(|&s| s == 0.0));
    }

    #[test]
    fn vad_auto_sensitivity_adapts_threshold_to_stationary_background_noise() {
        let mut gate = VoiceGate::new(VoiceInputMode::VoiceActivity {
            threshold_dbfs: -42.0,
            holdover_ms: 250,
            auto_sensitivity: true,
        });
        let initial_thresh = gate.effective_threshold_dbfs();
        assert!((initial_thresh - (-42.0)).abs() < 0.5);

        // Stationary -38 dBFS room fan noise (amp ≈ 0.0126) with low neural VAD probability.
        let fan_noise = vec![0.0126_f32; 480];
        for i in 0..300u64 {
            let d = gate.evaluate_with_vad(&fan_noise, Some(0.05), i * 10, false, false);
            assert!(
                !d.transmit,
                "stationary non-speech fan noise must stay gated"
            );
        }
        let adapted_thresh = gate.effective_threshold_dbfs();
        assert!(
            adapted_thresh > -31.0 && adapted_thresh <= VAD_AUTO_THRESHOLD_MAX_DBFS,
            "expected auto threshold to adapt above -38 dBFS noise floor (~ -28 dBFS), got {adapted_thresh:.2}"
        );

        // Normal speech (-18 dBFS, amp ≈ 0.126, high vad_prob) still opens cleanly on 2 frames.
        let speech = vec![0.126_f32; 480];
        assert!(
            !gate
                .evaluate_with_vad(&speech, Some(0.92), 3_010, false, false)
                .transmit
        );
        assert!(
            gate.evaluate_with_vad(&speech, Some(0.92), 3_020, false, false)
                .transmit
        );
        // Speech must NOT drag noise floor upward.
        let thresh_after_speech = gate.effective_threshold_dbfs();
        assert!(
            (thresh_after_speech - adapted_thresh).abs() < 0.2,
            "speech frames must not raise noise floor: before={adapted_thresh:.2} after={thresh_after_speech:.2}"
        );

        // Dropping back to a quiet room (-60 dBFS) rapidly lowers threshold toward -55 dBFS floor.
        let quiet = vec![0.001_f32; 480];
        for i in 0..80u64 {
            let _ = gate.evaluate_with_vad(&quiet, Some(0.02), 4_000 + i * 10, false, false);
        }
        let quiet_thresh = gate.effective_threshold_dbfs();
        assert!(
            (VAD_AUTO_THRESHOLD_MIN_DBFS..-46.0).contains(&quiet_thresh),
            "expected fast drop toward quiet floor, got {quiet_thresh:.2}"
        );
    }

    #[test]
    fn ptt_and_open_mic_gating_rules() {
        let mut gate = VoiceGate::new(VoiceInputMode::PushToTalk {
            release_delay_ms: 100,
        });
        let speech = vec![0.1_f32; 480];

        assert!(!gate.evaluate(&speech, 0, false, false).transmit);

        gate.set_ptt_pressed(true, 100);
        assert!(gate.evaluate(&speech, 110, false, false).transmit);
        // Deafen overrides even while PTT held.
        assert!(!gate.evaluate(&speech, 120, false, true).transmit);

        gate.set_ptt_pressed(false, 200);
        assert!(gate.evaluate(&speech, 280, false, false).transmit);
        assert!(!gate.evaluate(&speech, 305, false, false).transmit);

        gate.set_mode(VoiceInputMode::OpenMic);
        let silence = vec![0.0_f32; 480];
        assert!(gate.evaluate(&silence, 400, false, false).transmit);
        assert!(!gate.evaluate(&silence, 410, true, false).transmit);
    }

    #[test]
    fn vad_threshold_validation_rejects_nan_and_out_of_range() {
        assert!(VoiceInputMode::VoiceActivity {
            threshold_dbfs: -42.0,
            holdover_ms: 250,
            auto_sensitivity: true,
        }
        .validate()
        .is_ok());

        assert!(matches!(
            VoiceInputMode::VoiceActivity {
                threshold_dbfs: f32::NAN,
                holdover_ms: 250,
                auto_sensitivity: false,
            }
            .validate(),
            Err(RtcValidationError::InvalidVadThreshold(_))
        ));
        assert!(matches!(
            VoiceInputMode::VoiceActivity {
                threshold_dbfs: 2.5,
                holdover_ms: 250,
                auto_sensitivity: false,
            }
            .validate(),
            Err(RtcValidationError::InvalidVadThreshold(_))
        ));
    }

    #[test]
    fn mic_test_signal_roundtrips_and_enforces_encryption_in_e2ee_calls() {
        let on = encode_mic_test_signal(true);
        let off = encode_mic_test_signal(false);
        assert_eq!(parse_mic_test_signal(true, true, &on), Some(true));
        assert_eq!(parse_mic_test_signal(true, true, &off), Some(false));
        assert_eq!(parse_mic_test_signal(false, false, &on), Some(true));
        // Encrypted calls must reject plaintext spoofed testing_mic packets.
        assert_eq!(parse_mic_test_signal(true, false, &on), None);
        // Oversized or malformed payloads rejected safely.
        assert_eq!(parse_mic_test_signal(false, false, b""), None);
        assert_eq!(
            parse_mic_test_signal(false, false, &[b'x'; MAX_MIC_TEST_PAYLOAD_BYTES + 1]),
            None
        );
        assert_eq!(parse_mic_test_signal(false, false, b"{bad"), None);
    }

    #[test]
    fn classify_audio_device_error_maps_known_errors_and_preserves_unknown() {
        assert_eq!(
            classify_audio_device_error("EBUSY: Device or resource busy", true),
            "Audio device is in use by another app"
        );
        assert_eq!(
            classify_audio_device_error("AUDCLNT_E_DEVICE_IN_USE", false),
            "Audio device is in use by another app"
        );
        assert_eq!(
            classify_audio_device_error("E_ACCESSDENIED: Access is denied", true),
            "Microphone access blocked by OS privacy settings"
        );
        assert_eq!(
            classify_audio_device_error("Permission denied (os error 13)", false),
            "Audio access blocked by OS privacy settings"
        );
        assert_eq!(
            classify_audio_device_error("no pipewire daemon connection: connection refused", true),
            "Audio server unavailable or restarting — retrying"
        );
        assert_eq!(
            classify_audio_device_error("PipeWire server shut down (-32): Broken pipe", false),
            "Audio server unavailable or restarting — retrying"
        );
        assert_eq!(
            classify_audio_device_error("no default input audio device available", true),
            "No microphone detected (joined listen-only)"
        );
        assert_eq!(
            classify_audio_device_error("E_NOTFOUND", false),
            "No output device detected"
        );
        assert_eq!(
            classify_audio_device_error("unexpected backend fault", true),
            "unexpected backend fault"
        );
        assert_eq!(
            classify_audio_device_error("   ", true),
            "No microphone detected (joined listen-only)"
        );
    }
}
