#![forbid(unsafe_code)]

//! Microphone voice-note capture, WAV encoding, and Matrix MSC3245 waveform generation.
//!
//! Encodes captured mono `16_000 Hz` 16-bit signed PCM into standard RIFF/WAVE (`audio/wav`)
//! using `hound` (the audio container encoder already locked in `Cargo.lock`, with `opus-decoder`
//! being decode-only). Ratrix's inline audio player (`decode_chat_audio_attachment`) and standard
//! Matrix clients both decode `audio/wav` natively.

use std::{
    collections::VecDeque,
    io::Cursor,
    sync::{Arc, Mutex},
};

use thiserror::Error;

/// Canonical voice-note recording sample rate (`16 kHz` mono — compact ~32 KB/s, max 9.6 MB at 300s).
pub const VOICE_NOTE_SAMPLE_RATE_HZ: u32 = 16_000;

/// Minimum voice-note duration (`250 ms`) so accidental taps are rejected cleanly.
pub const VOICE_NOTE_MIN_DURATION_MS: u64 = 250;

/// Hard maximum voice-note duration (`300 s` / 5 minutes).
pub const VOICE_NOTE_MAX_DURATION_MS: u64 = 300_000;

/// Hard sample cap at `VOICE_NOTE_SAMPLE_RATE_HZ` for 300 seconds.
pub const VOICE_NOTE_MAX_SAMPLES: usize = (VOICE_NOTE_SAMPLE_RATE_HZ as usize) * 300;

/// Minimum MSC3245 waveform sample count.
pub const VOICE_NOTE_WAVEFORM_MIN_BUCKETS: usize = 40;

/// Maximum MSC3245 waveform sample count.
pub const VOICE_NOTE_WAVEFORM_MAX_BUCKETS: usize = 64;

/// Default MSC3245 waveform sample count emitted by `VoiceNoteRecorder`.
pub const VOICE_NOTE_WAVEFORM_SAMPLES: usize = 48;

/// Maximum MSC3245 waveform amplitude (`0..=1024`).
pub const VOICE_NOTE_WAVEFORM_MAX_AMPLITUDE: u16 = 1024;

/// Number of rolling live preview amplitude bars emitted during recording.
pub const VOICE_NOTE_PREVIEW_BARS: usize = 32;

/// PipeWire stream `node.name` used for Linux voice-note microphone capture.
pub const VOICE_NOTE_PIPEWIRE_NODE_NAME: &str = "ratrix-voice-note-mic";

/// Canonical MIME type produced by `VoiceNoteRecorder`.
pub const VOICE_NOTE_MIME_TYPE: &str = "audio/wav";

/// Errors produced during voice-note capture, validation, or encoding.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum VoiceNoteError {
    #[error("voice note is too short ({duration_ms} ms; minimum is {min_ms} ms)")]
    TooShort { duration_ms: u64, min_ms: u64 },
    #[error("voice note exceeded maximum duration ({duration_ms} ms; maximum is {max_ms} ms)")]
    MaxDurationExceeded { duration_ms: u64, max_ms: u64 },
    #[error("failed to encode voice note: {0}")]
    EncodeFailed(String),
    #[error("microphone capture failed: {0}")]
    CaptureFailed(String),
}

/// Live recording telemetry snapshot polled by the desktop host.
#[derive(Debug, Clone, PartialEq)]
pub struct VoiceNoteTelemetry {
    pub elapsed_ms: u64,
    pub peak_level: f32,
    pub preview_bars: Vec<f32>,
    pub reached_max_duration: bool,
}

/// Finalized voice-note recording ready for Matrix MSC3245 upload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecordedVoiceNote {
    pub mime_type: String,
    pub duration_ms: u64,
    pub waveform: Vec<u16>,
    pub data: Vec<u8>,
}

/// Shared capture buffer updated by the platform OS audio thread.
#[derive(Debug, Default)]
pub(crate) struct VoiceNoteCaptureBuffer {
    samples: Vec<i16>,
    peak_level: f32,
    preview_bars: VecDeque<f32>,
    reached_max_duration: bool,
}

impl VoiceNoteCaptureBuffer {
    pub(crate) fn new() -> Self {
        Self {
            samples: Vec::with_capacity(VOICE_NOTE_SAMPLE_RATE_HZ as usize * 4),
            peak_level: 0.0,
            preview_bars: VecDeque::with_capacity(VOICE_NOTE_PREVIEW_BARS),
            reached_max_duration: false,
        }
    }

    /// Appends mono `16 kHz` `f32` PCM samples, updating live peak/bars and enforcing the 300s cap.
    /// Returns `true` when the hard max duration cap has been reached.
    pub(crate) fn push_mono_16k_f32(&mut self, samples: &[f32]) -> bool {
        if self.reached_max_duration {
            return true;
        }
        let remaining = VOICE_NOTE_MAX_SAMPLES.saturating_sub(self.samples.len());
        if remaining == 0 {
            self.reached_max_duration = true;
            return true;
        }
        let take = samples.len().min(remaining);
        let mut chunk_peak = 0.0_f32;
        for &raw in &samples[..take] {
            let clamped = if raw.is_finite() {
                raw.clamp(-1.0, 1.0)
            } else {
                0.0
            };
            let abs = clamped.abs();
            if abs > chunk_peak {
                chunk_peak = abs;
            }
            let scaled = (clamped * 32767.0).round() as i16;
            self.samples.push(scaled);
        }

        if take > 0 {
            self.peak_level = chunk_peak;
            if self.preview_bars.len() >= VOICE_NOTE_PREVIEW_BARS {
                self.preview_bars.pop_front();
            }
            self.preview_bars.push_back(chunk_peak);
        }

        if self.samples.len() >= VOICE_NOTE_MAX_SAMPLES {
            self.reached_max_duration = true;
        }
        self.reached_max_duration
    }

    pub(crate) fn telemetry(&self) -> VoiceNoteTelemetry {
        let elapsed_ms =
            ((self.samples.len() as u64) * 1_000) / u64::from(VOICE_NOTE_SAMPLE_RATE_HZ);
        VoiceNoteTelemetry {
            elapsed_ms,
            peak_level: self.peak_level,
            preview_bars: self.preview_bars.iter().copied().collect(),
            reached_max_duration: self.reached_max_duration,
        }
    }

    pub(crate) fn take_samples(&mut self) -> Vec<i16> {
        std::mem::take(&mut self.samples)
    }

    pub(crate) fn clear(&mut self) {
        self.samples.clear();
        self.preview_bars.clear();
        self.peak_level = 0.0;
        self.reached_max_duration = false;
    }
}

/// Platform capture thread teardown contract.
pub(crate) trait VoiceNoteCaptureStopper: Send {
    fn signal_stop(&self);
    fn join(&mut self);
}

/// Active microphone voice-note recorder with deterministic OS stream & thread teardown.
pub struct VoiceNoteRecorder {
    shared: Arc<Mutex<VoiceNoteCaptureBuffer>>,
    stopper: Option<Box<dyn VoiceNoteCaptureStopper>>,
}

impl VoiceNoteRecorder {
    /// Starts capturing mono microphone audio for a voice note on the current platform.
    pub fn start() -> Result<Self, VoiceNoteError> {
        let shared = Arc::new(Mutex::new(VoiceNoteCaptureBuffer::new()));
        let stopper = start_platform_voice_note_capture(Arc::clone(&shared))?;
        Ok(Self {
            shared,
            stopper: Some(stopper),
        })
    }

    #[cfg(test)]
    pub(crate) fn from_parts(
        shared: Arc<Mutex<VoiceNoteCaptureBuffer>>,
        stopper: Box<dyn VoiceNoteCaptureStopper>,
    ) -> Self {
        Self {
            shared,
            stopper: Some(stopper),
        }
    }

    /// Returns a live snapshot of elapsed duration, peak level, and rolling preview bars.
    pub fn telemetry(&self) -> VoiceNoteTelemetry {
        self.shared
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .telemetry()
    }

    /// Stops capture deterministically, joins the capture thread, and encodes the recorded audio.
    pub fn stop(mut self) -> Result<RecordedVoiceNote, VoiceNoteError> {
        self.teardown();
        let samples = self
            .shared
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take_samples();
        finalize_voice_note_samples(&samples)
    }

    /// Cancels capture deterministically, joins the capture thread, and discards recorded audio.
    pub fn cancel(mut self) {
        self.teardown();
        self.shared
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clear();
    }

    fn teardown(&mut self) {
        if let Some(mut stopper) = self.stopper.take() {
            stopper.signal_stop();
            stopper.join();
        }
    }
}

impl Drop for VoiceNoteRecorder {
    fn drop(&mut self) {
        self.teardown();
    }
}

fn start_platform_voice_note_capture(
    shared: Arc<Mutex<VoiceNoteCaptureBuffer>>,
) -> Result<Box<dyn VoiceNoteCaptureStopper>, VoiceNoteError> {
    #[cfg(target_os = "linux")]
    {
        crate::linux::pipewire_voice_note::start_pipewire_voice_note_capture(shared)
    }
    #[cfg(target_os = "windows")]
    {
        crate::windows::wasapi_voice_note::start_wasapi_voice_note_capture(shared)
    }
}

/// Computes an MSC3245 waveform (`40..=64` samples, normalized to `0..=1024`) from RMS bucket amplitudes.
pub fn compute_msc3245_waveform(samples: &[i16], bucket_count: usize) -> Vec<u16> {
    let buckets = bucket_count.clamp(
        VOICE_NOTE_WAVEFORM_MIN_BUCKETS,
        VOICE_NOTE_WAVEFORM_MAX_BUCKETS,
    );
    if samples.is_empty() {
        return vec![0; buckets];
    }

    let mut rms_values = Vec::with_capacity(buckets);
    let mut max_rms = 0.0_f64;

    for idx in 0..buckets {
        let start = (idx * samples.len()) / buckets;
        let end = (((idx + 1) * samples.len()) / buckets).max(start + 1);
        let slice = &samples[start.min(samples.len())..end.min(samples.len())];
        if slice.is_empty() {
            rms_values.push(0.0);
            continue;
        }
        let sum_sq: f64 = slice
            .iter()
            .map(|&s| {
                let norm = f64::from(s) / 32768.0;
                norm * norm
            })
            .sum();
        let rms = (sum_sq / slice.len() as f64).sqrt();
        if rms > max_rms {
            max_rms = rms;
        }
        rms_values.push(rms);
    }

    if max_rms <= 1e-6 {
        return vec![0; buckets];
    }

    let scale = max_rms.max(0.05);
    rms_values
        .into_iter()
        .map(|rms| {
            let normalized = (rms / scale).clamp(0.0, 1.0);
            (normalized * f64::from(VOICE_NOTE_WAVEFORM_MAX_AMPLITUDE))
                .round()
                .clamp(0.0, f64::from(VOICE_NOTE_WAVEFORM_MAX_AMPLITUDE)) as u16
        })
        .collect()
}

/// Encodes mono `16 kHz` `i16` PCM samples into standard 16-bit PCM WAV (`audio/wav`),
/// enforcing min (`250 ms`) and max (`300 s`) duration guards.
pub fn encode_voice_note_wav(samples_16k_mono: &[i16]) -> Result<(Vec<u8>, u64), VoiceNoteError> {
    let duration_ms =
        ((samples_16k_mono.len() as u64) * 1_000) / u64::from(VOICE_NOTE_SAMPLE_RATE_HZ);
    if duration_ms < VOICE_NOTE_MIN_DURATION_MS {
        return Err(VoiceNoteError::TooShort {
            duration_ms,
            min_ms: VOICE_NOTE_MIN_DURATION_MS,
        });
    }
    if samples_16k_mono.len() > VOICE_NOTE_MAX_SAMPLES || duration_ms > VOICE_NOTE_MAX_DURATION_MS {
        return Err(VoiceNoteError::MaxDurationExceeded {
            duration_ms,
            max_ms: VOICE_NOTE_MAX_DURATION_MS,
        });
    }

    let mut cursor = Cursor::new(Vec::with_capacity(44 + samples_16k_mono.len() * 2));
    {
        let spec = hound::WavSpec {
            channels: 1,
            sample_rate: VOICE_NOTE_SAMPLE_RATE_HZ,
            bits_per_sample: 16,
            sample_format: hound::SampleFormat::Int,
        };
        let mut writer = hound::WavWriter::new(&mut cursor, spec)
            .map_err(|e| VoiceNoteError::EncodeFailed(e.to_string()))?;
        for &sample in samples_16k_mono {
            writer
                .write_sample(sample)
                .map_err(|e| VoiceNoteError::EncodeFailed(e.to_string()))?;
        }
        writer
            .finalize()
            .map_err(|e| VoiceNoteError::EncodeFailed(e.to_string()))?;
    }

    Ok((cursor.into_inner(), duration_ms))
}

/// Validates duration, encodes WAV, and computes the MSC3245 waveform.
pub fn finalize_voice_note_samples(
    samples_16k_mono: &[i16],
) -> Result<RecordedVoiceNote, VoiceNoteError> {
    let (data, duration_ms) = encode_voice_note_wav(samples_16k_mono)?;
    let waveform = compute_msc3245_waveform(samples_16k_mono, VOICE_NOTE_WAVEFORM_SAMPLES);
    Ok(RecordedVoiceNote {
        mime_type: VOICE_NOTE_MIME_TYPE.to_owned(),
        duration_ms,
        waveform,
        data,
    })
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, Ordering};

    use crate::decode_chat_audio_attachment;

    use super::*;

    #[test]
    fn msc3245_waveform_handles_silence_clipping_and_bucket_bounds() {
        let silent = vec![0_i16; 16_000];
        let wf_silent = compute_msc3245_waveform(&silent, 10);
        assert_eq!(wf_silent.len(), VOICE_NOTE_WAVEFORM_MIN_BUCKETS);
        assert!(wf_silent.iter().all(|&v| v == 0));

        let empty_wf = compute_msc3245_waveform(&[], 128);
        assert_eq!(empty_wf.len(), VOICE_NOTE_WAVEFORM_MAX_BUCKETS);
        assert!(empty_wf.iter().all(|&v| v == 0));

        let mut ramp = Vec::with_capacity(4_800);
        for i in 0..4_800 {
            let val = ((i as f32 / 4_799.0) * 32767.0) as i16;
            ramp.push(val);
        }
        let wf_ramp = compute_msc3245_waveform(&ramp, VOICE_NOTE_WAVEFORM_SAMPLES);
        assert_eq!(wf_ramp.len(), VOICE_NOTE_WAVEFORM_SAMPLES);
        assert!(wf_ramp
            .iter()
            .all(|&v| v <= VOICE_NOTE_WAVEFORM_MAX_AMPLITUDE));
        assert_eq!(*wf_ramp.last().unwrap(), VOICE_NOTE_WAVEFORM_MAX_AMPLITUDE);
        assert!(wf_ramp.first().unwrap() < wf_ramp.last().unwrap());

        let clipped = vec![i16::MAX; 8_000];
        let wf_clipped = compute_msc3245_waveform(&clipped, 48);
        assert!(wf_clipped
            .iter()
            .all(|&v| v == VOICE_NOTE_WAVEFORM_MAX_AMPLITUDE));
    }

    #[test]
    fn wav_encoding_roundtrips_through_inline_audio_decoder_with_accurate_duration() {
        let samples: Vec<i16> = (0..VOICE_NOTE_SAMPLE_RATE_HZ as usize)
            .map(|i| {
                let t = i as f32 / VOICE_NOTE_SAMPLE_RATE_HZ as f32;
                ((t * 440.0 * std::f32::consts::TAU).sin() * 14_000.0) as i16
            })
            .collect();

        let recorded = finalize_voice_note_samples(&samples).expect("encode voice note");
        assert_eq!(recorded.mime_type, "audio/wav");
        assert_eq!(recorded.duration_ms, 1_000);
        assert_eq!(recorded.waveform.len(), VOICE_NOTE_WAVEFORM_SAMPLES);
        assert!(recorded.data.starts_with(b"RIFF"));

        let decoded = decode_chat_audio_attachment(&recorded.data, Some(&recorded.mime_type))
            .expect("decode generated wav via Ratrix inline player");
        assert!(
            (980..=1_020).contains(&decoded.duration_ms),
            "unexpected decoded duration: {} ms",
            decoded.duration_ms
        );
    }

    #[test]
    fn min_and_max_duration_guards_enforce_bounds() {
        let too_short = vec![1_000_i16; 3_999]; // 249 ms at 16 kHz
        assert!(matches!(
            encode_voice_note_wav(&too_short),
            Err(VoiceNoteError::TooShort { .. })
        ));

        let at_min = vec![1_000_i16; 4_000]; // 250 ms at 16 kHz
        let (_, dur_ms) = encode_voice_note_wav(&at_min).expect("250ms accepted");
        assert_eq!(dur_ms, 250);

        let over_max = vec![0_i16; VOICE_NOTE_MAX_SAMPLES + 1];
        assert!(matches!(
            encode_voice_note_wav(&over_max),
            Err(VoiceNoteError::MaxDurationExceeded { .. })
        ));

        let mut buf = VoiceNoteCaptureBuffer::new();
        let half = vec![0.5_f32; VOICE_NOTE_MAX_SAMPLES / 2];
        assert!(!buf.push_mono_16k_f32(&half));
        let overflow = vec![0.5_f32; VOICE_NOTE_MAX_SAMPLES];
        assert!(buf.push_mono_16k_f32(&overflow));
        let tel = buf.telemetry();
        assert!(tel.reached_max_duration);
        assert_eq!(tel.elapsed_ms, VOICE_NOTE_MAX_DURATION_MS);
    }

    struct MockStopper {
        stopped: Arc<AtomicBool>,
        joined: Arc<AtomicBool>,
    }

    impl VoiceNoteCaptureStopper for MockStopper {
        fn signal_stop(&self) {
            self.stopped.store(true, Ordering::Release);
        }

        fn join(&mut self) {
            self.joined.store(true, Ordering::Release);
        }
    }

    #[test]
    fn recorder_stop_cancel_and_drop_always_teardown_deterministically() {
        let stopped = Arc::new(AtomicBool::new(false));
        let joined = Arc::new(AtomicBool::new(false));
        let shared = Arc::new(Mutex::new(VoiceNoteCaptureBuffer::new()));
        shared
            .lock()
            .unwrap()
            .push_mono_16k_f32(&vec![0.25_f32; 4_800]);
        let rec = VoiceNoteRecorder::from_parts(
            shared,
            Box::new(MockStopper {
                stopped: Arc::clone(&stopped),
                joined: Arc::clone(&joined),
            }),
        );
        let note = rec.stop().expect("stop valid note");
        assert_eq!(note.duration_ms, 300);
        assert!(stopped.load(Ordering::Acquire));
        assert!(joined.load(Ordering::Acquire));

        let stopped2 = Arc::new(AtomicBool::new(false));
        let joined2 = Arc::new(AtomicBool::new(false));
        let rec2 = VoiceNoteRecorder::from_parts(
            Arc::new(Mutex::new(VoiceNoteCaptureBuffer::new())),
            Box::new(MockStopper {
                stopped: Arc::clone(&stopped2),
                joined: Arc::clone(&joined2),
            }),
        );
        rec2.cancel();
        assert!(stopped2.load(Ordering::Acquire));
        assert!(joined2.load(Ordering::Acquire));

        let stopped3 = Arc::new(AtomicBool::new(false));
        let joined3 = Arc::new(AtomicBool::new(false));
        {
            let _rec3 = VoiceNoteRecorder::from_parts(
                Arc::new(Mutex::new(VoiceNoteCaptureBuffer::new())),
                Box::new(MockStopper {
                    stopped: Arc::clone(&stopped3),
                    joined: Arc::clone(&joined3),
                }),
            );
        }
        assert!(stopped3.load(Ordering::Acquire));
        assert!(joined3.load(Ordering::Acquire));
    }
}
