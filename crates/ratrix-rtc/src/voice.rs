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

/// Default Push-to-Talk release tail delay in milliseconds.
pub const DEFAULT_PTT_RELEASE_DELAY_MS: u32 = 120;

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
    /// Transmit when RMS level crosses `threshold_dbfs`, staying open for `holdover_ms`.
    VoiceActivity {
        threshold_dbfs: f32,
        holdover_ms: u32,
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

/// Pure deterministic microphone gate supporting VAD, OpenMic, and Push-to-Talk.
#[derive(Debug, Clone)]
pub struct VoiceGate {
    mode: VoiceInputMode,
    ptt_pressed: bool,
    ptt_released_at_ms: Option<u64>,
    vad_last_active_ms: Option<u64>,
}

impl VoiceGate {
    pub fn new(mode: VoiceInputMode) -> Self {
        Self {
            mode,
            ptt_pressed: false,
            ptt_released_at_ms: None,
            vad_last_active_ms: None,
        }
    }

    #[inline]
    pub const fn mode(&self) -> VoiceInputMode {
        self.mode
    }

    pub fn set_mode(&mut self, mode: VoiceInputMode) {
        self.mode = mode;
        if !matches!(mode, VoiceInputMode::VoiceActivity { .. }) {
            self.vad_last_active_ms = None;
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

    /// Evaluates live RMS level via `ratrix_media::audio::compute_audio_level` and returns
    /// whether the frame should be transmitted over LiveKit (respecting local mute/deafen).
    pub fn evaluate(
        &mut self,
        samples: &[f32],
        now_ms: u64,
        local_muted: bool,
        local_deafened: bool,
    ) -> VoiceGateDecision {
        let level = compute_audio_level(samples);

        if local_muted || local_deafened {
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
            } => {
                if level.rms_dbfs >= threshold_dbfs {
                    self.vad_last_active_ms = Some(now_ms);
                    true
                } else if let Some(last_active) = self.vad_last_active_ms {
                    now_ms.saturating_sub(last_active) <= u64::from(holdover_ms)
                } else {
                    false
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
        });

        let quiet = vec![0.001_f32; 480]; // ~ -60 dBFS
        let loud = vec![0.25_f32; 480]; // ~ -12 dBFS

        let d0 = gate.evaluate(&quiet, 100, false, false);
        assert!(!d0.transmit);
        assert!(d0.level.rms_dbfs < -30.0);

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
        }
        .validate()
        .is_ok());

        assert!(matches!(
            VoiceInputMode::VoiceActivity {
                threshold_dbfs: f32::NAN,
                holdover_ms: 250,
            }
            .validate(),
            Err(RtcValidationError::InvalidVadThreshold(_))
        ));
        assert!(matches!(
            VoiceInputMode::VoiceActivity {
                threshold_dbfs: 2.5,
                holdover_ms: 250,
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
