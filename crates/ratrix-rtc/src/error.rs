//! Structured validation and runtime errors for `ratrix-rtc`.

use ratrix_media::MediaError;
use thiserror::Error;

/// Deterministic validation errors for voice, screenshare encoder, and mixer settings.
#[derive(Debug, Error, Clone, PartialEq)]
pub enum RtcValidationError {
    #[error("screenshare max bitrate {bitrate_bps} bps is outside [{min_bps}, {max_bps}]")]
    InvalidBitrate {
        bitrate_bps: u64,
        min_bps: u64,
        max_bps: u64,
    },
    #[error("encoder backend `{backend}` does not support codec `{codec}`")]
    UnsupportedCodecForBackend { codec: String, backend: String },
    #[error("no available encoder backend supports codec `{codec}`")]
    NoCompatibleEncoder { codec: String },
    #[error("participant volume {0} must be a finite value in 0.0..=2.0")]
    InvalidVolume(f32),
    #[error("soundboard volume {0} must be a finite value in 0.0..=1.0")]
    InvalidSoundboardVolume(f32),
    #[error("invalid soundboard payload: {0}")]
    InvalidSoundboardPayload(String),
    #[error("VAD threshold {0} dBFS must be finite and within -120.0..=0.0")]
    InvalidVadThreshold(f32),
    #[error("audio sample rate {0} Hz is invalid")]
    InvalidSampleRate(u32),
    #[error("invalid E2EE media key payload: {0}")]
    InvalidMediaKey(String),
}

/// Runtime errors surfaced by `ratrix-rtc` signalling, JWT exchange, LiveKit transport, or audio I/O.
#[derive(Debug, Error)]
pub enum RtcError {
    #[error("RTC validation failed: {0}")]
    Validation(#[from] RtcValidationError),
    #[error("not currently connected to an RTC call")]
    NotConnected,
    #[error("already connected or joining call in room `{0}`")]
    AlreadyInCall(String),
    #[error("MatrixRTC signalling failed: {0}")]
    Signalling(String),
    #[error("lk-jwt-service OpenID exchange failed: {0}")]
    JwtExchange(String),
    #[error("LiveKit transport error: {0}")]
    Transport(String),
    #[error("RTC end-to-end encryption error: {0}")]
    E2ee(String),
    #[error("local audio device error: {0}")]
    AudioDevice(String),
    #[error("media pipeline error: {0}")]
    Media(#[from] MediaError),
}
