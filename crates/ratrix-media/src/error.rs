#![forbid(unsafe_code)]

//! Error and validation types for `ratrix-media`.

use thiserror::Error;

/// Validation failures for raw video frames, PCM audio buffers, and bounded queues.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum MediaValidationError {
    #[error("video dimensions must be non-zero (got {width}x{height})")]
    ZeroDimensions { width: u32, height: u32 },

    #[error("video dimensions {width}x{height} exceed maximum supported limit ({max})")]
    DimensionsExceedLimit { width: u32, height: u32, max: u32 },

    #[error("4:2:0 subsampled format {format} requires even dimensions (got {width}x{height})")]
    OddSubsampledDimensions {
        format: &'static str,
        width: u32,
        height: u32,
    },

    #[error("plane {plane} stride {stride} is smaller than minimum row bytes {min_stride}")]
    StrideTooSmall {
        plane: usize,
        stride: u32,
        min_stride: u32,
    },

    #[error("unused plane {plane} must have stride 0 (got {stride})")]
    NonZeroUnusedStride { plane: usize, stride: u32 },

    #[error("video buffer length {actual} is smaller than required {required} bytes")]
    BufferTooSmall { required: usize, actual: usize },

    #[error("video frame layout byte size overflowed usize")]
    LayoutOverflow,

    #[error("canonical raw audio frames require 48000 Hz sample rate (got {sample_rate_hz} Hz)")]
    UnsupportedSampleRate { sample_rate_hz: u32 },

    #[error("sample rate must be greater than zero (got {sample_rate_hz} Hz)")]
    InvalidSampleRate { sample_rate_hz: u32 },

    #[error("interleaved audio sample length {len} is not divisible by {channels} channels")]
    UnalignedAudioSamples { len: usize, channels: usize },

    #[error("little-endian f32 byte slice length {len} is not a multiple of 4")]
    UnalignedByteSlice { len: usize },

    #[error("audio channel count must be at least 1 (got {channels})")]
    InvalidChannelCount { channels: usize },

    #[error("bounded frame queue capacity must be at least 1")]
    InvalidQueueCapacity,

    #[error("screenshare audio gain must be finite and within 0.0..=2.0 (got {gain_str})")]
    InvalidGain { gain_str: String },
}

/// Runtime errors surfaced by capture, portal, hotkey, and probing backends.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum MediaError {
    #[error(transparent)]
    Validation(#[from] MediaValidationError),

    #[error("user cancelled capture or shortcut prompt")]
    Cancelled,

    #[error("feature unsupported on this host: {0}")]
    Unsupported(String),

    #[error("permission denied by OS or portal: {0}")]
    PermissionDenied(String),

    #[error("capture source is unavailable: {0}")]
    SourceUnavailable(String),

    #[error("media backend error: {0}")]
    Backend(String),

    #[error("media frame or event channel is closed")]
    ChannelClosed,
}
