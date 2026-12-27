//! Dedicated-thread `cpal` (`0.18`) microphone capture and speaker/headphone playback I/O.
//!
//! Guard 3:
//! - `cpal::Stream` stays strictly owned on a dedicated `ratrix-audio-io` OS thread.
//! - Audio callbacks use pre-allocated, wait-free `rtrb` SPSC ring buffers so real-time callbacks
//!   NEVER allocate on the heap, NEVER lock a mutex, and NEVER drop frames on lock contention.
//! - Channel conversion and linear resampling run outside the real-time audio callback.
//! - Playback output primes a short frame-aligned jitter cushion before starting output so
//!   10 ms mixer chunks cleanly feed 512–1024-frame OS periods without crackling underruns.
//! - Shutdown is non-blocking via `AtomicBool` in `Drop` and cleanly joined via `spawn_blocking`.

use std::{
    future::Future,
    pin::Pin,
    sync::{
        atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering},
        Arc, Mutex,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use cpal::{
    traits::{DeviceTrait, HostTrait, StreamTrait},
    FromSample, SampleFormat, SizedSample, Stream, StreamConfig,
};
use ratrix_media::{
    apply_soft_limited_gain, convert_interleaved_channels, frame_channel,
    is_virtual_or_pseudo_audio_device, normalize_audio_devices,
    resolve_preferred_or_fallback_device, AudioChannels, AudioDeviceDirection, AudioDeviceInfo,
    EarProtectionLimiter, FrameReceiver, FrameSender, LinearResampler, RawAudioFrame,
    RecvTimeoutError, SmartStereoToMonoFolder, TransientDeclicker, VoiceHighPassFilter,
    CANONICAL_AUDIO_SAMPLE_RATE_HZ, DEFAULT_AUDIO_QUEUE_CAPACITY,
};

use crate::{
    error::RtcError,
    traits::{AudioDeviceStopper, LocalAudioDevice, LocalMicSession, LocalPlaybackSession},
};

const RING_CAPACITY_MS: usize = 250;
const PLAYBACK_PRE_ROLL_MS: usize = 30;
const PLAYBACK_MAX_QUEUED_MS: usize = 160;
const PLAYBACK_IDLE_WAIT: Duration = Duration::from_millis(25);
const MIC_IDLE_WAIT: Duration = Duration::from_millis(25);
/// Maximum simultaneous local UI/call cues mixed inside [`PlaybackRingReader`].
const MAX_LOCAL_CUE_SLOTS: usize = 4;
/// Bounded wait-free command ring capacity for local UI/call cues routed to call playback.
const LOCAL_CUE_CMD_RING_CAP: usize = 16;
const CAPTURE_CHUNK_FRAMES_48K: usize = CANONICAL_AUDIO_SAMPLE_RATE_HZ as usize / 100; // 10 ms
/// Mono 48 kHz 10 ms AEC3 reverse-reference frame size (480 samples).
pub(crate) const AEC_REVERSE_FRAME_SAMPLES: usize = CAPTURE_CHUNK_FRAMES_48K;
/// Bounded 250 ms mono 48 kHz reverse-reference ring capacity (`25 * 480 = 12_000` samples).
pub(crate) const AEC_REVERSE_RING_CAPACITY_SAMPLES: usize = AEC_REVERSE_FRAME_SAMPLES * 25;
/// Pre-allocated per-callback mono scratch length for post-ring AEC3 reverse folding (`4096`
/// frames covers `480`, `1024`, `2048`, and `4096` PipeWire/WASAPI quantums with zero RT alloc).
const REVERSE_REF_SCRATCH_FRAMES: usize = 4096;
/// Buffered lag above 8 frames (80 ms) counts as a stall. Kept well above the ~5-frame bursts of
/// a 2048-frame PipeWire quantum (42.7 ms).
const AEC_REVERSE_STALL_TRIGGER_FRAMES: usize = 8;
/// Target buffered depth (~2 frames / 20 ms) after stall recovery.
const AEC_REVERSE_STALL_TARGET_FRAMES: usize = 2;
/// Maximum soundboard reverse-tap lag (80 ms @ 48 kHz) before dropping oldest excess samples.
const SOUNDBOARD_TAP_MAX_LAG_SAMPLES: usize =
    AEC_REVERSE_STALL_TRIGGER_FRAMES * AEC_REVERSE_FRAME_SAMPLES;
/// Extra reverse frames AEC3 is fed per capture tick while catching up on a stall.
#[cfg(feature = "livekit-transport")]
const AEC_REVERSE_CATCHUP_FRAMES_PER_TICK: usize = 2;
/// Lag beyond 16 frames (160 ms) is discarded instead of fed to AEC3.
#[cfg(feature = "livekit-transport")]
const AEC_REVERSE_HARD_CAP_FRAMES: usize = 16;
/// Nominal seeded playback-to-capture echo delay in milliseconds (Linux PipeWire & Windows WASAPI).
pub(crate) const DEFAULT_AEC_STREAM_DELAY_MS: i32 = 60;
pub(crate) const MAX_AEC_STREAM_DELAY_MS: i32 = 500;
/// Bounded hardware DAC + ADC + acoustic propagation base offset in milliseconds.
const AEC_DELAY_BASE_OFFSET_MS: f32 = 20.0;
/// EMA smoothing factor for dynamic `set_stream_delay_ms` updates (~100 ms time constant at 10 ms ticks).
const AEC_DELAY_EMA_ALPHA: f32 = 0.1;
#[cfg(feature = "livekit-transport")]
const PCM_I16_SCALE: f32 = 32_767.0;
const STREAM_REOPEN_MAX_ATTEMPTS: usize = 8;
const STREAM_REOPEN_BASE_DELAY_MS: u64 = 150;
const STREAM_REOPEN_MAX_DELAY_MS: u64 = 1_500;
const STREAM_REOPEN_POLL_MS: u64 = 25;

static NATIVE_PW_AUDIO_ACTIVE: AtomicBool = AtomicBool::new(false);

/// Returns `true` when Linux native PipeWire voice/playback routing is active (and `false`
/// on Windows or when Linux fell back to `cpal` ALSA).
#[inline]
pub fn is_native_pipewire_audio_active() -> bool {
    NATIVE_PW_AUDIO_ACTIVE.load(Ordering::Acquire)
}

#[cfg(target_os = "linux")]
fn build_pw_target_resolver(
    selection: Arc<Mutex<AudioDeviceSelection>>,
    direction: AudioDeviceDirection,
) -> ratrix_media::linux::PwTargetResolver {
    Arc::new(move |_attempt| {
        let requested = match direction {
            AudioDeviceDirection::Input => read_selected_input(&selection),
            AudioDeviceDirection::Output => read_selected_output(&selection),
        };
        let requested = requested
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("System Default"));
        let requested = requested?;

        let (inputs, outputs) = ratrix_media::linux::probe::probe_pipewire_audio_devices();
        let list = match direction {
            AudioDeviceDirection::Input => &inputs,
            AudioDeviceDirection::Output => &outputs,
        };
        match ratrix_media::linux::resolve_pw_target_node_name(list, Some(&requested)) {
            ratrix_media::linux::PwTargetResolution::SystemDefault => None,
            ratrix_media::linux::PwTargetResolution::Pinned(node_name) => Some(node_name),
            ratrix_media::linux::PwTargetResolution::Missing(missing) => {
                tracing::warn!(
                    requested = %missing,
                    ?direction,
                    "Pinned PipeWire audio device unavailable; falling back in memory to System Default"
                );
                None
            }
        }
    })
}

#[cfg(target_os = "windows")]
fn find_windows_communications_cpal_device(
    host: &cpal::Host,
    direction: AudioDeviceDirection,
) -> Option<cpal::Device> {
    let target_name = ratrix_media::windows::get_default_communications_endpoint_name(direction)?;
    let target_trimmed = target_name.trim();
    if target_trimmed.is_empty() {
        return None;
    }
    let target_low = target_trimmed.to_ascii_lowercase();
    let devices: Vec<cpal::Device> = match direction {
        AudioDeviceDirection::Input => host.input_devices().ok()?.collect(),
        AudioDeviceDirection::Output => host.output_devices().ok()?.collect(),
    };
    let mut exact = None;
    let mut substr = None;
    for dev in devices {
        if let Ok(desc) = dev.description() {
            let name = desc.name().trim().to_owned();
            if name.eq_ignore_ascii_case(target_trimmed) {
                exact = Some(dev);
                break;
            }
            if substr.is_none() && name.to_ascii_lowercase().contains(&target_low) {
                substr = Some(dev);
            }
        }
    }
    exact.or(substr)
}

#[inline]
pub(crate) fn stream_reopen_backoff_ms(attempt: usize) -> u64 {
    let shift = attempt.saturating_sub(1).min(16) as u32;
    STREAM_REOPEN_BASE_DELAY_MS
        .saturating_mul(1u64 << shift)
        .min(STREAM_REOPEN_MAX_DELAY_MS)
}

/// Log the 1st xrun on a stream, then every Nth, so a glitchy device cannot flood the log.
const XRUN_LOG_INTERVAL: u64 = 100;
/// Number of xruns inside [`SUSTAINED_XRUN_WINDOW`] that escalate to a stream reopen.
const SUSTAINED_XRUN_THRESHOLD: usize = 12;
/// Sliding window for detecting sustained/wedged ALSA-over-PipeWire xrun storms.
const SUSTAINED_XRUN_WINDOW: Duration = Duration::from_secs(3);
/// Periodic stage level & counter telemetry interval (never logs per-callback).
const AUDIO_STAGE_TELEMETRY_INTERVAL: Duration = Duration::from_secs(5);
/// If a playback/input callback stops advancing for this long while frames are flowing, recover.
const CALLBACK_STALL_TIMEOUT: Duration = Duration::from_millis(1_500);

/// Pure sliding-window tracker that ignores isolated transient xruns but escalates to stream
/// recovery when sustained xruns indicate a wedged or misrouted backend stream.
#[derive(Debug, Clone)]
pub(crate) struct SustainedXrunTracker {
    window: Duration,
    threshold: usize,
    window_start: Option<Instant>,
    count_in_window: usize,
}

impl Default for SustainedXrunTracker {
    fn default() -> Self {
        Self::new(SUSTAINED_XRUN_THRESHOLD, SUSTAINED_XRUN_WINDOW)
    }
}

impl SustainedXrunTracker {
    pub(crate) fn new(threshold: usize, window: Duration) -> Self {
        Self {
            window,
            threshold: threshold.max(1),
            window_start: None,
            count_in_window: 0,
        }
    }

    /// Records one xrun at `now` and returns `true` when the sustained threshold is reached.
    pub(crate) fn record_xrun(&mut self, now: Instant) -> bool {
        match self.window_start {
            Some(start) if now.saturating_duration_since(start) <= self.window => {
                self.count_in_window = self.count_in_window.saturating_add(1);
            }
            _ => {
                self.window_start = Some(now);
                self.count_in_window = 1;
            }
        }
        if self.count_in_window >= self.threshold {
            self.window_start = None;
            self.count_in_window = 0;
            true
        } else {
            false
        }
    }
}

#[inline]
fn is_transient_cpal_xrun(kind: cpal::ErrorKind) -> bool {
    matches!(kind, cpal::ErrorKind::Xrun)
}

#[inline]
fn should_log_xrun(count: u64) -> bool {
    count == 1 || (count > 0 && count.is_multiple_of(XRUN_LOG_INTERVAL))
}

/// Shared policy for every `cpal` stream error callback in this crate.
///
/// An `Xrun` is a momentary glitch on a stream that is still running, so it is only counted and
/// occasionally logged. Any other kind sets `stream_errored` so the owning I/O thread tears the
/// stream down and reopens it (device unplug/hotplug recovery).
///
/// Returns `true` if recovery was scheduled, in which case the caller logs the error.
pub(crate) fn flag_stream_error_unless_xrun(
    kind: cpal::ErrorKind,
    direction: &'static str,
    xruns: &AtomicU64,
    stream_errored: &AtomicBool,
) -> bool {
    if is_transient_cpal_xrun(kind) {
        let count = xruns.fetch_add(1, Ordering::Relaxed) + 1;
        if should_log_xrun(count) {
            tracing::debug!(
                direction,
                count,
                "cpal audio stream xrun; stream left running"
            );
        }
        return false;
    }
    stream_errored.store(true, Ordering::Release);
    true
}

/// Escalating policy for active call streams: tolerates isolated xruns, recovers on fatal errors
/// OR sustained xrun storms (`>= SUSTAINED_XRUN_THRESHOLD` in `SUSTAINED_XRUN_WINDOW`).
pub(crate) fn flag_stream_error_on_fatal_or_sustained_xrun(
    kind: cpal::ErrorKind,
    direction: &'static str,
    xruns: &AtomicU64,
    sustained: &Mutex<SustainedXrunTracker>,
    stream_errored: &AtomicBool,
    now: Instant,
) -> bool {
    if is_transient_cpal_xrun(kind) {
        let count = xruns.fetch_add(1, Ordering::Relaxed) + 1;
        let escalated = sustained
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .record_xrun(now);
        if escalated {
            tracing::warn!(
                direction,
                count,
                threshold = SUSTAINED_XRUN_THRESHOLD,
                window_secs = SUSTAINED_XRUN_WINDOW.as_secs(),
                "Sustained cpal audio stream xruns detected; scheduling stream recovery"
            );
            stream_errored.store(true, Ordering::Release);
            return true;
        }
        if should_log_xrun(count) {
            tracing::debug!(
                direction,
                count,
                "cpal audio stream xrun; stream left running"
            );
        }
        return false;
    }
    stream_errored.store(true, Ordering::Release);
    true
}

#[inline]
fn read_selected_input(selection: &Mutex<AudioDeviceSelection>) -> Option<String> {
    selection
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .input_device
        .clone()
}

#[inline]
fn read_selected_output(selection: &Mutex<AudioDeviceSelection>) -> Option<String> {
    selection
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .output_device
        .clone()
}

/// Default microphone input gain multiplier (unity).
pub const DEFAULT_MIC_INPUT_GAIN: f32 = 1.0;
/// Minimum user-selectable microphone input gain multiplier.
pub const MIC_INPUT_GAIN_MIN: f32 = 0.5;
/// Maximum user-selectable microphone input gain multiplier.
pub const MIC_INPUT_GAIN_MAX: f32 = 4.0;
/// RNNoise (`nnnoiseless`) operates on `i16`-scaled `f32` samples in `[-32767.0, 32767.0]`.
const RNNOISE_SCALE: f32 = 32_767.0;
/// RNNoise VAD probability below which a frame counts toward non-speech floor attenuation.
const RNNOISE_NON_SPEECH_VAD_THRESHOLD: f32 = 0.15;
/// Consecutive low-VAD 10 ms frames (`40 ms`) before engaging extra `-12 dB` attenuation floor.
const RNNOISE_NON_SPEECH_STREAK_FRAMES: u32 = 4;
/// Extra non-speech attenuation floor (`-12.0 dB` linear ≈ `0.2512`).
const RNNOISE_NON_SPEECH_FLOOR_GAIN: f32 = 0.2512;
/// Smooth per-sample attenuation ramp down (`20 ms` across 960 samples @ 48 kHz).
const RNNOISE_FLOOR_ATTACK_STEP: f32 =
    (1.0 - RNNOISE_NON_SPEECH_FLOOR_GAIN) / (CANONICAL_AUDIO_SAMPLE_RATE_HZ as f32 * 0.020);
/// Instantaneous (`3 ms < 5 ms`) smooth release ramp back to unity on speech onset.
const RNNOISE_FLOOR_RELEASE_STEP: f32 =
    (1.0 - RNNOISE_NON_SPEECH_FLOOR_GAIN) / (CANONICAL_AUDIO_SAMPLE_RATE_HZ as f32 * 0.003);

/// Sanitizes and clamps a microphone input gain multiplier into `[0.5, 4.0]`.
#[inline]
pub fn validate_mic_input_gain(gain: f32) -> f32 {
    if !gain.is_finite() {
        return DEFAULT_MIC_INPUT_GAIN;
    }
    gain.clamp(MIC_INPUT_GAIN_MIN, MIC_INPUT_GAIN_MAX)
}

#[inline]
fn read_mic_dsp_settings(selection: &Mutex<AudioDeviceSelection>) -> (f32, bool, bool, bool) {
    let guard = selection.lock().unwrap_or_else(|p| p.into_inner());
    (
        validate_mic_input_gain(guard.mic_input_gain),
        guard.noise_suppression_enabled,
        guard.aec_enabled,
        guard.mic_testing_active,
    )
}

/// Shared audio input/output device and live mic DSP preferences (`None` = `"System Default"`).
#[derive(Debug, Clone, PartialEq)]
pub struct AudioDeviceSelection {
    pub input_device: Option<String>,
    pub output_device: Option<String>,
    /// Pre-gate microphone input gain multiplier (`0.5..=4.0`, default `1.0`).
    pub mic_input_gain: f32,
    /// Built-in pure-Rust RNNoise (`nnnoiseless`) toggle (default `true`, zero reopen).
    pub noise_suppression_enabled: bool,
    /// WebRTC AEC3 + HPF toggle derived from `VoiceProfile::params().echo_cancellation`.
    pub aec_enabled: bool,
    /// `true` while in-call `Test Mic` / `Hear Yourself` loopback is active (bypasses/resets AEC3).
    pub mic_testing_active: bool,
}

impl Default for AudioDeviceSelection {
    fn default() -> Self {
        Self {
            input_device: None,
            output_device: None,
            mic_input_gain: DEFAULT_MIC_INPUT_GAIN,
            noise_suppression_enabled: true,
            aec_enabled: false,
            mic_testing_active: false,
        }
    }
}

/// Sanitizes and mono-folds a single interleaved stereo pair (`0.5 * (L + R)`, clamped to `[-1.0, 1.0]`).
#[inline]
pub(crate) fn fold_stereo_pair_clamped(left: f32, right: f32) -> f32 {
    let l = if left.is_finite() { left } else { 0.0 };
    let r = if right.is_finite() { right } else { 0.0 };
    (0.5 * (l + r)).clamp(-1.0, 1.0)
}

/// Mono-folds interleaved stereo 48 kHz samples into `dst`, returning frames written.
#[cfg(test)]
pub(crate) fn fold_stereo_to_mono_clamped_into(stereo: &[f32], dst: &mut [f32]) -> usize {
    let (pairs, _) = stereo.as_chunks::<2>();
    let n = pairs.len().min(dst.len());
    for (out, pair) in dst[..n].iter_mut().zip(pairs[..n].iter()) {
        *out = fold_stereo_pair_clamped(pair[0], pair[1]);
    }
    n
}

/// Non-blocking wait-free push of a full mono chunk into the bounded reverse-reference ring.
/// Skips the push when the ring lacks room so playback never blocks.
pub(crate) fn push_reverse_ref_chunk(producer: &mut rtrb::Producer<f32>, mono: &[f32]) -> usize {
    if mono.is_empty() || producer.slots() < mono.len() {
        return 0;
    }
    if let Ok(mut chunk) = producer.write_chunk(mono.len()) {
        let (first, second) = chunk.as_mut_slices();
        let n1 = first.len();
        first.copy_from_slice(&mono[..n1]);
        if !second.is_empty() {
            second.copy_from_slice(&mono[n1..]);
        }
        chunk.commit_all();
        mono.len()
    } else {
        0
    }
}

/// Pops up to `dst.len()` mono samples from the reverse-reference ring.
pub(crate) fn pop_reverse_ref_samples(
    consumer: &mut rtrb::Consumer<f32>,
    dst: &mut [f32],
) -> usize {
    let to_read = consumer.slots().min(dst.len());
    if to_read == 0 {
        return 0;
    }
    if let Ok(chunk) = consumer.read_chunk(to_read) {
        let (first, second) = chunk.as_slices();
        let n1 = first.len();
        dst[..n1].copy_from_slice(first);
        if !second.is_empty() {
            dst[n1..to_read].copy_from_slice(second);
        }
        chunk.commit_all();
        to_read
    } else {
        0
    }
}

/// Stall recovery: when more than 8 frames (80 ms) are queued, discards whole oldest
/// 480-sample chunks until at most 2 frames (20 ms) remain. Returns samples discarded.
#[cfg(test)]
pub(crate) fn drain_reverse_ref_stall(consumer: &mut rtrb::Consumer<f32>) -> usize {
    drain_reverse_ref_above(consumer, AEC_REVERSE_STALL_TRIGGER_FRAMES)
}

#[cfg(any(feature = "livekit-transport", test))]
fn drain_reverse_ref_above(consumer: &mut rtrb::Consumer<f32>, trigger_frames: usize) -> usize {
    let avail = consumer.slots();
    let trigger = trigger_frames * AEC_REVERSE_FRAME_SAMPLES;
    if avail <= trigger {
        return 0;
    }
    let target = AEC_REVERSE_STALL_TARGET_FRAMES * AEC_REVERSE_FRAME_SAMPLES;
    let discard_frames = avail
        .saturating_sub(target)
        .div_ceil(AEC_REVERSE_FRAME_SAMPLES)
        .min(avail / AEC_REVERSE_FRAME_SAMPLES);
    let discard_samples = discard_frames * AEC_REVERSE_FRAME_SAMPLES;
    if discard_samples == 0 {
        return 0;
    }
    if let Ok(chunk) = consumer.read_chunk(discard_samples) {
        chunk.commit_all();
        discard_samples
    } else {
        0
    }
}

/// Discards everything queued, so audio that built up while AEC3 was not consuming never reaches it.
#[cfg(feature = "livekit-transport")]
fn drain_reverse_ref_all(consumer: &mut rtrb::Consumer<f32>) {
    let queued = consumer.slots();
    if let Ok(chunk) = consumer.read_chunk(queued) {
        chunk.commit_all();
    }
}

/// Advances AEC3's render timeline for one 10 ms capture tick.
///
/// Always feeds one frame, substituting silence on underflow so render never slips against
/// capture. Once lag passes the stall trigger, up to two extra frames are fed per tick until the
/// ring is back at its target depth; audio is only discarded past the hard cap.
#[cfg(feature = "livekit-transport")]
pub(crate) fn feed_reverse_ref_tick(
    consumer: &mut rtrb::Consumer<f32>,
    catching_up: &mut bool,
    scratch: &mut [f32; AEC_REVERSE_FRAME_SAMPLES],
    mut feed: impl FnMut(&[f32]),
) {
    let _ = drain_reverse_ref_above(consumer, AEC_REVERSE_HARD_CAP_FRAMES);
    if consumer.slots() > AEC_REVERSE_STALL_TRIGGER_FRAMES * AEC_REVERSE_FRAME_SAMPLES {
        *catching_up = true;
    }

    if consumer.slots() >= AEC_REVERSE_FRAME_SAMPLES {
        let _ = pop_reverse_ref_samples(consumer, &mut scratch[..]);
    } else {
        scratch.fill(0.0);
    }
    feed(&scratch[..]);

    if !*catching_up {
        return;
    }
    let target = AEC_REVERSE_STALL_TARGET_FRAMES * AEC_REVERSE_FRAME_SAMPLES;
    for _ in 0..AEC_REVERSE_CATCHUP_FRAMES_PER_TICK {
        if consumer.slots() <= target {
            break;
        }
        let _ = pop_reverse_ref_samples(consumer, &mut scratch[..]);
        feed(&scratch[..]);
    }
    *catching_up = consumer.slots() > target;
}

#[cfg(feature = "livekit-transport")]
#[inline]
fn sanitize_f32_to_i16(sample: f32) -> i16 {
    let clean = if sample.is_finite() {
        sample.clamp(-1.0, 1.0)
    } else {
        0.0
    };
    (clean * PCM_I16_SCALE).round() as i16
}

#[cfg(feature = "livekit-transport")]
#[inline]
fn i16_to_f32_clamped(sample: i16) -> f32 {
    (f32::from(sample) / PCM_I16_SCALE).clamp(-1.0, 1.0)
}

#[cfg(feature = "livekit-transport")]
pub(crate) struct ApmStage {
    apm: Option<livekit::webrtc::native::apm::AudioProcessingModule>,
    capture_i16: Box<[i16; CAPTURE_CHUNK_FRAMES_48K]>,
    reverse_i16: Box<[i16; CAPTURE_CHUNK_FRAMES_48K]>,
    reverse_f32_scratch: Box<[f32; CAPTURE_CHUNK_FRAMES_48K]>,
    reverse_rx: Option<rtrb::Consumer<f32>>,
    reverse_catching_up: bool,
    delay_ms: i32,
    logged_reverse_err: bool,
    logged_delay_err: bool,
    logged_process_err: bool,
}

#[cfg(feature = "livekit-transport")]
impl ApmStage {
    pub(crate) fn new() -> Self {
        Self {
            apm: None,
            capture_i16: Box::new([0; CAPTURE_CHUNK_FRAMES_48K]),
            reverse_i16: Box::new([0; CAPTURE_CHUNK_FRAMES_48K]),
            reverse_f32_scratch: Box::new([0.0; CAPTURE_CHUNK_FRAMES_48K]),
            reverse_rx: None,
            reverse_catching_up: false,
            delay_ms: DEFAULT_AEC_STREAM_DELAY_MS,
            logged_reverse_err: false,
            logged_delay_err: false,
            logged_process_err: false,
        }
    }

    pub(crate) fn set_reverse_rx(&mut self, mut rx: Option<rtrb::Consumer<f32>>) {
        if let Some(rx) = rx.as_mut() {
            drain_reverse_ref_all(rx);
        }
        self.reverse_rx = rx;
        self.reset();
    }

    pub(crate) fn take_reverse_rx(&mut self) -> Option<rtrb::Consumer<f32>> {
        self.reverse_rx.take()
    }

    #[cfg(test)]
    pub(crate) fn is_active(&self) -> bool {
        self.apm.is_some()
    }

    pub(crate) fn set_delay_ms(&mut self, delay_ms: i32) {
        self.delay_ms = delay_ms.clamp(0, MAX_AEC_STREAM_DELAY_MS);
    }

    pub(crate) fn reset(&mut self) {
        self.apm = None;
        self.reverse_catching_up = false;
        self.logged_reverse_err = false;
        self.logged_delay_err = false;
        self.logged_process_err = false;
    }

    /// Runs HPF + AEC3 on a 48 kHz mono 10 ms capture chunk prior to input gain and RNNoise.
    ///
    /// Bypasses and resets filter state whenever AEC is disabled, no reverse-reference ring
    /// is attached (e.g. idle mic test), or in-call mic testing/loopback is active.
    pub(crate) fn process_capture_in_place(
        &mut self,
        samples: &mut [f32],
        aec_enabled: bool,
        mic_testing_active: bool,
    ) {
        if !aec_enabled
            || mic_testing_active
            || self.reverse_rx.is_none()
            || samples.len() != CAPTURE_CHUNK_FRAMES_48K
        {
            // The playback side keeps pushing while bypassed; don't let it pile up.
            if !aec_enabled || mic_testing_active {
                if let Some(rx) = self.reverse_rx.as_mut() {
                    drain_reverse_ref_all(rx);
                }
            }
            if self.apm.is_some() {
                self.reset();
            }
            return;
        }

        let apm = self.apm.get_or_insert_with(|| {
            if let Some(rx) = self.reverse_rx.as_mut() {
                drain_reverse_ref_all(rx);
            }
            // AEC3 ON, AGC2 OFF, HPF ON, WebRTC NS OFF so nnnoiseless stays the sole NS stage.
            livekit::webrtc::native::apm::AudioProcessingModule::new(true, false, true, false)
        });

        let sample_rate = CANONICAL_AUDIO_SAMPLE_RATE_HZ as i32;
        if let Some(rx) = self.reverse_rx.as_mut() {
            let reverse_i16 = &mut self.reverse_i16;
            let logged_reverse_err = &mut self.logged_reverse_err;
            feed_reverse_ref_tick(
                rx,
                &mut self.reverse_catching_up,
                &mut self.reverse_f32_scratch,
                |frame| {
                    for (dst, &src) in reverse_i16.iter_mut().zip(frame.iter()) {
                        *dst = sanitize_f32_to_i16(src);
                    }
                    if let Err(err) =
                        apm.process_reverse_stream(&mut reverse_i16[..], sample_rate, 1)
                    {
                        if !*logged_reverse_err {
                            tracing::warn!(
                                %err,
                                "WebRTC APM process_reverse_stream failed; suppressing repeat logs"
                            );
                            *logged_reverse_err = true;
                        }
                    }
                },
            );
        }

        for (dst, &src) in self.capture_i16.iter_mut().zip(samples.iter()) {
            *dst = sanitize_f32_to_i16(src);
        }

        if let Err(err) = apm.set_stream_delay_ms(self.delay_ms.clamp(0, MAX_AEC_STREAM_DELAY_MS)) {
            if !self.logged_delay_err {
                tracing::warn!(
                    %err,
                    delay_ms = self.delay_ms,
                    "WebRTC APM set_stream_delay_ms failed; suppressing repeat logs"
                );
                self.logged_delay_err = true;
            }
        }

        match apm.process_stream(&mut self.capture_i16[..], sample_rate, 1) {
            Ok(()) => {
                for (dst, &src) in samples.iter_mut().zip(self.capture_i16.iter()) {
                    *dst = i16_to_f32_clamped(src);
                }
            }
            Err(err) => {
                if !self.logged_process_err {
                    tracing::warn!(
                        %err,
                        "WebRTC APM process_stream failed; suppressing repeat logs"
                    );
                    self.logged_process_err = true;
                }
            }
        }
    }
}

#[cfg(not(feature = "livekit-transport"))]
pub(crate) struct ApmStage {
    reverse_rx: Option<rtrb::Consumer<f32>>,
}

#[cfg(not(feature = "livekit-transport"))]
impl ApmStage {
    pub(crate) fn new() -> Self {
        Self { reverse_rx: None }
    }

    pub(crate) fn set_reverse_rx(&mut self, rx: Option<rtrb::Consumer<f32>>) {
        self.reverse_rx = rx;
    }

    pub(crate) fn take_reverse_rx(&mut self) -> Option<rtrb::Consumer<f32>> {
        self.reverse_rx.take()
    }

    pub(crate) fn set_delay_ms(&mut self, _delay_ms: i32) {}

    pub(crate) fn reset(&mut self) {}

    pub(crate) fn process_capture_in_place(
        &mut self,
        _samples: &mut [f32],
        _aec_enabled: bool,
        _mic_testing_active: bool,
    ) {
    }
}

/// Pre-allocated microphone DSP pipeline:
/// `Always-on DC-block + 80 Hz HPF -> WebRTC APM (AEC3 + HPF) -> nnnoiseless RNNoise (pre-gain)
///  -> soft-limited mic_input_gain -> Always-on TransientDeclicker + EarProtectionLimiter`.
///
/// Zero per-frame heap allocation in the steady-state capture worker hot path.
pub(crate) struct MicDspProcessor {
    stereo_folder: SmartStereoToMonoFolder,
    mono_scratch: Vec<f32>,
    hpf: VoiceHighPassFilter,
    apm: ApmStage,
    denoiser: Box<nnnoiseless::DenoiseState<'static>>,
    rnnoise_in: Box<[f32; nnnoiseless::DenoiseState::FRAME_SIZE]>,
    rnnoise_out: Box<[f32; nnnoiseless::DenoiseState::FRAME_SIZE]>,
    ns_was_enabled: bool,
    low_vad_streak: u32,
    ns_floor_gain: f32,
    declicker: TransientDeclicker,
    ear_limiter: EarProtectionLimiter,
    #[cfg(test)]
    pub(crate) denoiser_reset_count: u32,
}

impl MicDspProcessor {
    pub(crate) fn new() -> Self {
        Self {
            stereo_folder: SmartStereoToMonoFolder::default(),
            mono_scratch: Vec::with_capacity(CAPTURE_CHUNK_FRAMES_48K * 4),
            hpf: VoiceHighPassFilter::new_48khz(AudioChannels::Mono),
            apm: ApmStage::new(),
            denoiser: nnnoiseless::DenoiseState::new(),
            rnnoise_in: Box::new([0.0; nnnoiseless::DenoiseState::FRAME_SIZE]),
            rnnoise_out: Box::new([0.0; nnnoiseless::DenoiseState::FRAME_SIZE]),
            ns_was_enabled: true,
            low_vad_streak: 0,
            ns_floor_gain: 1.0,
            declicker: TransientDeclicker::new_48khz(AudioChannels::Mono),
            ear_limiter: EarProtectionLimiter::new_48khz(AudioChannels::Mono),
            #[cfg(test)]
            denoiser_reset_count: 0,
        }
    }

    pub(crate) fn set_aec_reverse_rx(&mut self, rx: Option<rtrb::Consumer<f32>>) {
        self.apm.set_reverse_rx(rx);
    }

    pub(crate) fn take_aec_reverse_rx(&mut self) -> Option<rtrb::Consumer<f32>> {
        self.apm.take_reverse_rx()
    }

    pub(crate) fn set_aec_delay_ms(&mut self, delay_ms: i32) {
        self.apm.set_delay_ms(delay_ms);
    }

    /// Resets all stateful capture DSP stages (HPF, AEC3, RNNoise, de-clicker, ear-protection limiter)
    /// on stream reopen/reconnect so stale state never leaks across device resets.
    pub(crate) fn reset_capture_dsp(&mut self) {
        self.stereo_folder = SmartStereoToMonoFolder::default();
        self.hpf.reset();
        self.apm.reset();
        self.denoiser = nnnoiseless::DenoiseState::new();
        self.low_vad_streak = 0;
        self.ns_floor_gain = 1.0;
        self.declicker.reset();
        self.ear_limiter.reset();
        #[cfg(test)]
        {
            self.denoiser_reset_count = self.denoiser_reset_count.saturating_add(1);
        }
    }

    pub(crate) fn fold_stereo_to_mono<'a>(&'a mut self, stereo: &[f32]) -> &'a [f32] {
        self.stereo_folder.fold_into(stereo, &mut self.mono_scratch);
        self.mono_scratch.as_slice()
    }

    /// Processes a 48 kHz mono 10 ms capture chunk strictly in order:
    /// 1. Always-on `VoiceHighPassFilter` (DC-block + 80 Hz Butterworth HPF)
    /// 2. WebRTC APM (AEC3 + HPF) when `aec_enabled && !mic_testing_active && reverse_rx.is_some()`
    /// 3. RNNoise (`nnnoiseless`) BEFORE `mic_input_gain`, returning `Some(vad_prob)` and applying
    ///    a smooth `-12 dB` non-speech floor after `>= 40 ms` low-VAD with `< 5 ms` speech release
    /// 4. Soft-limited `mic_input_gain` (`0.5..=4.0`)
    /// 5. Always-on sender ear protection (`TransientDeclicker` + `EarProtectionLimiter`)
    pub(crate) fn process_chunk_in_place(
        &mut self,
        samples: &mut [f32],
        gain: f32,
        noise_suppression_enabled: bool,
        aec_enabled: bool,
        mic_testing_active: bool,
    ) -> Option<f32> {
        // 1. Always-on DC-block + 80 Hz 2nd-order Butterworth HPF in all profiles.
        self.hpf.process_in_place(samples);

        // 2. WebRTC APM (AEC3 + HPF) when enabled and reverse reference is attached.
        self.apm
            .process_capture_in_place(samples, aec_enabled, mic_testing_active);

        // 3. RNNoise strictly BEFORE mic_input_gain so RNNoise analyzes unclipped mic audio.
        let mut vad_prob = None;
        if noise_suppression_enabled {
            if !self.ns_was_enabled {
                self.denoiser = nnnoiseless::DenoiseState::new();
                self.low_vad_streak = 0;
                self.ns_floor_gain = 1.0;
                self.ns_was_enabled = true;
                #[cfg(test)]
                {
                    self.denoiser_reset_count = self.denoiser_reset_count.saturating_add(1);
                }
            }
            if samples.len() == nnnoiseless::DenoiseState::FRAME_SIZE {
                for (dst, &src) in self.rnnoise_in.iter_mut().zip(samples.iter()) {
                    *dst = if src.is_finite() {
                        (src * RNNOISE_SCALE).clamp(-RNNOISE_SCALE, RNNOISE_SCALE)
                    } else {
                        0.0
                    };
                }
                let raw_vad = self
                    .denoiser
                    .process_frame(&mut *self.rnnoise_out, &*self.rnnoise_in);
                let vad = if raw_vad.is_finite() {
                    raw_vad.clamp(0.0, 1.0)
                } else {
                    0.0
                };
                vad_prob = Some(vad);

                if vad < RNNOISE_NON_SPEECH_VAD_THRESHOLD {
                    self.low_vad_streak = self.low_vad_streak.saturating_add(1);
                } else {
                    self.low_vad_streak = 0;
                }
                let target_floor = if self.low_vad_streak >= RNNOISE_NON_SPEECH_STREAK_FRAMES {
                    RNNOISE_NON_SPEECH_FLOOR_GAIN
                } else {
                    1.0
                };

                for (dst, &src) in samples.iter_mut().zip(self.rnnoise_out.iter()) {
                    if target_floor < self.ns_floor_gain {
                        self.ns_floor_gain =
                            (self.ns_floor_gain - RNNOISE_FLOOR_ATTACK_STEP).max(target_floor);
                    } else if target_floor > self.ns_floor_gain {
                        self.ns_floor_gain =
                            (self.ns_floor_gain + RNNOISE_FLOOR_RELEASE_STEP).min(target_floor);
                    }
                    let clean = if src.is_finite() {
                        (src / RNNOISE_SCALE) * self.ns_floor_gain
                    } else {
                        0.0
                    };
                    *dst = apply_soft_limited_gain(clean, 1.0);
                }
            }
        } else {
            self.ns_was_enabled = false;
            self.low_vad_streak = 0;
            self.ns_floor_gain = 1.0;
        }

        // 4. Soft-limited mic_input_gain (0.5..=4.0), post-RNNoise.
        let clamped_gain = validate_mic_input_gain(gain);
        for s in samples.iter_mut() {
            *s = apply_soft_limited_gain(*s, clamped_gain);
        }

        // 5. Always-on sender ear protection (de-clicker + lookahead peak / short-term RMS limiter).
        self.declicker.process_in_place(samples);
        self.ear_limiter.process_in_place(samples);

        vad_prob
    }
}

/// Wait-free atomic delay metrics shared between playback/capture audio callbacks and the mic
/// worker thread (zero mutexes, zero allocations, zero `pw_stream_get_time` calls).
#[derive(Default)]
pub(crate) struct AecDelayMetrics {
    playback_period_us: AtomicU32,
    capture_period_us: AtomicU32,
}

impl AecDelayMetrics {
    #[inline]
    pub(crate) fn record_playback_period(&self, frames: usize, sample_rate_hz: u32) {
        if frames == 0 || sample_rate_hz == 0 {
            return;
        }
        let us = ((frames as u64).saturating_mul(1_000_000) / u64::from(sample_rate_hz))
            .clamp(1, u64::from(u32::MAX)) as u32;
        self.playback_period_us.store(us, Ordering::Relaxed);
    }

    #[inline]
    pub(crate) fn record_capture_period(&self, frames: usize, sample_rate_hz: u32) {
        if frames == 0 || sample_rate_hz == 0 {
            return;
        }
        let us = ((frames as u64).saturating_mul(1_000_000) / u64::from(sample_rate_hz))
            .clamp(1, u64::from(u32::MAX)) as u32;
        self.capture_period_us.store(us, Ordering::Relaxed);
    }

    #[inline]
    pub(crate) fn playback_period_ms(&self) -> Option<f32> {
        let us = self.playback_period_us.load(Ordering::Relaxed);
        (us > 0).then_some(us as f32 * 0.001)
    }

    #[inline]
    pub(crate) fn capture_period_ms(&self) -> Option<f32> {
        let us = self.capture_period_us.load(Ordering::Relaxed);
        (us > 0).then_some(us as f32 * 0.001)
    }

    #[inline]
    pub(crate) fn reset(&self) {
        self.playback_period_us.store(0, Ordering::Relaxed);
        self.capture_period_us.store(0, Ordering::Relaxed);
    }
}

/// Pure EMA-smoothed AEC3 playback-to-capture delay estimator (clamped to
/// `0..=MAX_AEC_STREAM_DELAY_MS`, falling back to `DEFAULT_AEC_STREAM_DELAY_MS = 60` before any
/// audio callback has reported a hardware period).
#[derive(Debug, Clone)]
pub(crate) struct AecDelayEstimator {
    smoothed_ms: Option<f32>,
    alpha: f32,
    base_offset_ms: f32,
}

impl Default for AecDelayEstimator {
    fn default() -> Self {
        Self::new(AEC_DELAY_EMA_ALPHA, AEC_DELAY_BASE_OFFSET_MS)
    }
}

impl AecDelayEstimator {
    pub(crate) fn new(alpha: f32, base_offset_ms: f32) -> Self {
        Self {
            smoothed_ms: None,
            alpha: if alpha.is_finite() {
                alpha.clamp(0.01, 1.0)
            } else {
                AEC_DELAY_EMA_ALPHA
            },
            base_offset_ms: if base_offset_ms.is_finite() {
                base_offset_ms.clamp(0.0, MAX_AEC_STREAM_DELAY_MS as f32)
            } else {
                AEC_DELAY_BASE_OFFSET_MS
            },
        }
    }

    pub(crate) fn reset(&mut self) {
        self.smoothed_ms = None;
    }

    #[inline]
    pub(crate) fn current_delay_ms(&self) -> i32 {
        self.smoothed_ms
            .map(|v| v.round().clamp(0.0, MAX_AEC_STREAM_DELAY_MS as f32) as i32)
            .unwrap_or(DEFAULT_AEC_STREAM_DELAY_MS)
    }

    pub(crate) fn update(
        &mut self,
        playback_period_ms: Option<f32>,
        capture_period_ms: Option<f32>,
        capture_queue_ms: f32,
    ) -> i32 {
        if playback_period_ms.is_none() && capture_period_ms.is_none() {
            return self.current_delay_ms();
        }
        let sanitize = |v: f32| if v.is_finite() && v > 0.0 { v } else { 0.0 };
        let pb = playback_period_ms.map(sanitize).unwrap_or(0.0);
        let cap = capture_period_ms.map(sanitize).unwrap_or(0.0);
        let queue = sanitize(capture_queue_ms);
        let raw =
            (self.base_offset_ms + pb + cap + queue).clamp(0.0, MAX_AEC_STREAM_DELAY_MS as f32);
        let next = match self.smoothed_ms {
            Some(prev) => prev + self.alpha * (raw - prev),
            None => raw,
        };
        self.smoothed_ms = Some(next.clamp(0.0, MAX_AEC_STREAM_DELAY_MS as f32));
        self.current_delay_ms()
    }
}

/// Pre-allocated, wait-free, zero-allocation post-ring AEC3 reverse-reference bus owned by
/// [`PlaybackRingReader`] inside the hardware playback callback.
///
/// Mono-folds the exact DAC-rendered playback buffer (already zero when `output_muted` is true),
/// mixes up to `n_frames` matching samples from `soundboard_tap_rx` (after draining backlog above
/// 80 ms), clamps to `[-1.0, 1.0]`, and pushes into `aec_reverse_prod` at exact DAC-callback phase.
pub(crate) struct PlaybackReverseBus {
    aec_reverse_prod: rtrb::Producer<f32>,
    soundboard_tap_rx: Option<rtrb::Consumer<f32>>,
    mono_scratch: Box<[f32; REVERSE_REF_SCRATCH_FRAMES]>,
    sb_scratch: Box<[f32; REVERSE_REF_SCRATCH_FRAMES]>,
    resample_scratch: Vec<f32>,
    resampler: Option<(u32, LinearResampler)>,
}

impl PlaybackReverseBus {
    pub(crate) fn new(
        aec_reverse_prod: rtrb::Producer<f32>,
        soundboard_tap_rx: Option<rtrb::Consumer<f32>>,
    ) -> Self {
        Self {
            aec_reverse_prod,
            soundboard_tap_rx,
            mono_scratch: Box::new([0.0; REVERSE_REF_SCRATCH_FRAMES]),
            sb_scratch: Box::new([0.0; REVERSE_REF_SCRATCH_FRAMES]),
            resample_scratch: Vec::with_capacity(REVERSE_REF_SCRATCH_FRAMES * 2),
            resampler: None,
        }
    }

    /// Pre-configures the mono output-to-48 kHz resampler outside the RT audio callback when the
    /// hardware playback device runs at a non-48 kHz rate (e.g. 44.1 kHz or 96 kHz WASAPI).
    pub(crate) fn configure_sample_rate(&mut self, dst_rate: u32) {
        let rate = dst_rate.max(1);
        if rate == CANONICAL_AUDIO_SAMPLE_RATE_HZ {
            self.resampler = None;
        } else if self.resampler.as_ref().is_none_or(|(r, _)| *r != rate) {
            self.resampler =
                LinearResampler::new(AudioChannels::Mono, rate, CANONICAL_AUDIO_SAMPLE_RATE_HZ)
                    .ok()
                    .map(|rs| (rate, rs));
        }
    }

    /// Pushes `total_frames` of DAC silence (mixed with any active soundboard reverse tap) at
    /// `dst_rate` into `aec_reverse_prod` without allocating.
    fn push_silence_frames(&mut self, total_frames: usize, dst_rate: u32) {
        let mut remaining = total_frames;
        while remaining > 0 {
            let chunk = remaining.min(REVERSE_REF_SCRATCH_FRAMES);
            self.mono_scratch[..chunk].fill(0.0);
            self.finalize_and_push_mono_chunk(chunk, dst_rate);
            remaining -= chunk;
        }
    }

    /// Mono-folds exact interleaved `f32` samples rendered to the DAC across ring-buffer slices
    /// `(first, second)` (with zero-fill for any underrun tail up to `total_frames`), mixes the
    /// soundboard reverse tap, and pushes into `aec_reverse_prod` without allocating.
    fn push_rendered_interleaved(
        &mut self,
        first: &[f32],
        second: &[f32],
        channels: usize,
        total_frames: usize,
        dst_rate: u32,
    ) {
        let ch = channels.max(1);
        let first_len = first.len();
        let written_frames = (first_len + second.len()) / ch;
        let sample_at = |idx: usize| -> f32 {
            if idx < first_len {
                first[idx]
            } else {
                second[idx - first_len]
            }
        };

        let mut frame_offset = 0usize;
        while frame_offset < total_frames {
            let chunk = (total_frames - frame_offset).min(REVERSE_REF_SCRATCH_FRAMES);
            for i in 0..chunk {
                let f_idx = frame_offset + i;
                self.mono_scratch[i] = if f_idx < written_frames {
                    let base = f_idx * ch;
                    if ch == 1 {
                        let s = sample_at(base);
                        if s.is_finite() {
                            s.clamp(-1.0, 1.0)
                        } else {
                            0.0
                        }
                    } else {
                        fold_stereo_pair_clamped(sample_at(base), sample_at(base + 1))
                    }
                } else {
                    0.0
                };
            }
            self.finalize_and_push_mono_chunk(chunk, dst_rate);
            frame_offset += chunk;
        }
    }

    fn finalize_and_push_mono_chunk(&mut self, n_frames: usize, dst_rate: u32) {
        if n_frames == 0 {
            return;
        }
        if dst_rate == CANONICAL_AUDIO_SAMPLE_RATE_HZ {
            Self::mix_soundboard_and_push_slice(
                &mut self.aec_reverse_prod,
                self.soundboard_tap_rx.as_mut(),
                &mut self.sb_scratch[..],
                &mut self.mono_scratch[..n_frames],
            );
        } else if let Some((rate, ref mut rs)) = self.resampler {
            if rate == dst_rate
                && rs
                    .process_into_bounded(
                        &self.mono_scratch[..n_frames],
                        &mut self.resample_scratch,
                    )
                    .is_ok()
                && !self.resample_scratch.is_empty()
            {
                Self::mix_soundboard_and_push_slice(
                    &mut self.aec_reverse_prod,
                    self.soundboard_tap_rx.as_mut(),
                    &mut self.sb_scratch[..],
                    &mut self.resample_scratch[..],
                );
            }
        }
    }

    fn mix_soundboard_and_push_slice(
        aec_reverse_prod: &mut rtrb::Producer<f32>,
        soundboard_tap_rx: Option<&mut rtrb::Consumer<f32>>,
        sb_scratch: &mut [f32],
        mono_48k: &mut [f32],
    ) {
        if mono_48k.is_empty() {
            return;
        }
        if let Some(sb_rx) = soundboard_tap_rx {
            // Drain excess backlog above 80 ms so soundboard bursts never lag behind live audio.
            let avail = sb_rx.slots();
            if avail > SOUNDBOARD_TAP_MAX_LAG_SAMPLES {
                let target = mono_48k.len().clamp(
                    AEC_REVERSE_STALL_TARGET_FRAMES * AEC_REVERSE_FRAME_SAMPLES,
                    SOUNDBOARD_TAP_MAX_LAG_SAMPLES,
                );
                let discard = avail.saturating_sub(target);
                if discard > 0 {
                    if let Ok(chunk) = sb_rx.read_chunk(discard) {
                        chunk.commit_all();
                    }
                }
            }
            let mut offset = 0usize;
            while offset < mono_48k.len() {
                let want = (mono_48k.len() - offset).min(sb_scratch.len());
                let popped = pop_reverse_ref_samples(sb_rx, &mut sb_scratch[..want]);
                if popped == 0 {
                    break;
                }
                for (dst, &src) in mono_48k[offset..offset + popped]
                    .iter_mut()
                    .zip(sb_scratch[..popped].iter())
                {
                    let clean = if src.is_finite() { src } else { 0.0 };
                    *dst = (*dst + clean).clamp(-1.0, 1.0);
                }
                offset += popped;
            }
        }
        let _ = push_reverse_ref_chunk(aec_reverse_prod, mono_48k);
    }
}

#[derive(Default)]
struct AecPlaybackBusSlot {
    generation: AtomicU64,
    bus: Mutex<Option<PlaybackReverseBus>>,
}

impl AecPlaybackBusSlot {
    fn install(&self, bus: Option<PlaybackReverseBus>) {
        let mut guard = self.bus.lock().unwrap_or_else(|p| p.into_inner());
        *guard = bus;
        self.generation.fetch_add(1, Ordering::Release);
    }

    fn take(&self) -> (u64, Option<PlaybackReverseBus>) {
        let mut guard = self.bus.lock().unwrap_or_else(|p| p.into_inner());
        let gen = self.generation.load(Ordering::Acquire);
        (gen, guard.take())
    }

    fn return_if_unchanged(&self, seen_gen: u64, bus: PlaybackReverseBus) {
        if self.generation.load(Ordering::Acquire) != seen_gen {
            return;
        }
        let mut guard = self.bus.lock().unwrap_or_else(|p| p.into_inner());
        if self.generation.load(Ordering::Acquire) == seen_gen && guard.is_none() {
            *guard = Some(bus);
        }
    }
}

#[derive(Default)]
struct AecReverseRefSlot {
    generation: AtomicU64,
    consumer: Mutex<Option<rtrb::Consumer<f32>>>,
}

impl AecReverseRefSlot {
    fn install(&self, consumer: Option<rtrb::Consumer<f32>>) {
        let mut guard = self.consumer.lock().unwrap_or_else(|p| p.into_inner());
        *guard = consumer;
        self.generation.fetch_add(1, Ordering::Release);
    }

    fn take_if_changed(&self, seen_gen: &mut u64) -> Option<Option<rtrb::Consumer<f32>>> {
        let current = self.generation.load(Ordering::Acquire);
        if current == *seen_gen {
            return None;
        }
        let mut guard = self.consumer.lock().unwrap_or_else(|p| p.into_inner());
        *seen_gen = self.generation.load(Ordering::Acquire);
        Some(guard.take())
    }

    fn return_if_unchanged(&self, seen_gen: u64, consumer: rtrb::Consumer<f32>) {
        if self.generation.load(Ordering::Acquire) != seen_gen {
            return;
        }
        let mut guard = self.consumer.lock().unwrap_or_else(|p| p.into_inner());
        if self.generation.load(Ordering::Acquire) == seen_gen && guard.is_none() {
            *guard = Some(consumer);
            // Bump generation so the next mic worker thread pulls the returned consumer cleanly.
            self.generation.fetch_add(1, Ordering::Release);
        }
    }
}

/// Lock-free command sent from the non-RT host to [`PlaybackRingReader`]'s [`LocalCueMixer`].
#[derive(Debug, Clone)]
pub(crate) struct LocalCueCommand {
    pub(crate) samples_48k_stereo: Arc<[f32]>,
    pub(crate) gain: f32,
    pub(crate) bypass_deafen: bool,
}

struct ActiveLocalCue {
    samples_48k_stereo: Arc<[f32]>,
    src_pos_frames: f64,
    gain: f32,
    bypass_deafen: bool,
}

/// Pre-allocated, wait-free, zero-allocation local cue mixer owned by [`PlaybackRingReader`]
/// inside the hardware playback callback.
///
/// Mixes short 48 kHz stereo UI/call cues (`CallCue`) directly into the active call playback
/// output without opening an extra PipeWire/WASAPI stream, and never feeds cues into mic capture
/// or the AEC3 reverse bus.
pub(crate) struct LocalCueMixer {
    cmd_rx: Option<rtrb::Consumer<LocalCueCommand>>,
    slots: [Option<ActiveLocalCue>; MAX_LOCAL_CUE_SLOTS],
}

impl LocalCueMixer {
    pub(crate) fn with_consumer(cmd_rx: rtrb::Consumer<LocalCueCommand>) -> Self {
        Self {
            cmd_rx: Some(cmd_rx),
            slots: [const { None }; MAX_LOCAL_CUE_SLOTS],
        }
    }

    fn drain_commands(&mut self, output_muted: bool) {
        let Some(rx) = self.cmd_rx.as_mut() else {
            return;
        };
        while let Ok(cmd) = rx.pop() {
            if !cmd.gain.is_finite() || cmd.gain <= 0.0 || cmd.samples_48k_stereo.len() < 2 {
                continue;
            }
            if output_muted && !cmd.bypass_deafen {
                continue;
            }
            let active = ActiveLocalCue {
                samples_48k_stereo: cmd.samples_48k_stereo,
                src_pos_frames: 0.0,
                gain: cmd.gain.clamp(0.0, 1.0),
                bypass_deafen: cmd.bypass_deafen,
            };
            if let Some(empty_slot) = self.slots.iter_mut().find(|s| s.is_none()) {
                *empty_slot = Some(active);
            } else {
                // Replace the furthest-progressed (oldest) active cue slot.
                let mut oldest_idx = 0usize;
                let mut oldest_pos = -1.0_f64;
                for (i, slot) in self.slots.iter().enumerate() {
                    if let Some(cue) = slot {
                        if cue.src_pos_frames > oldest_pos {
                            oldest_pos = cue.src_pos_frames;
                            oldest_idx = i;
                        }
                    }
                }
                self.slots[oldest_idx] = Some(active);
            }
        }
    }

    #[inline]
    fn clear_non_bypass_cues(&mut self) {
        for slot in &mut self.slots {
            if slot.as_ref().is_some_and(|c| !c.bypass_deafen) {
                *slot = None;
            }
        }
    }

    #[inline]
    fn has_active_cues(&self) -> bool {
        self.slots.iter().any(Option::is_some)
    }

    #[inline]
    fn has_pending_commands(&self) -> bool {
        self.cmd_rx.as_ref().is_some_and(|rx| !rx.is_empty())
    }

    #[inline]
    fn next_frame(&mut self, dst_rate: u32, output_muted: bool) -> (f32, f32) {
        let rate = dst_rate.max(1);
        let step = f64::from(CANONICAL_AUDIO_SAMPLE_RATE_HZ) / f64::from(rate);
        let mut sum_l = 0.0_f32;
        let mut sum_r = 0.0_f32;
        for slot in &mut self.slots {
            let Some(cue) = slot.as_mut() else {
                continue;
            };
            if output_muted && !cue.bypass_deafen {
                *slot = None;
                continue;
            }
            let total_src_frames = cue.samples_48k_stereo.len() / 2;
            let idx0 = cue.src_pos_frames as usize;
            if idx0 >= total_src_frames {
                *slot = None;
                continue;
            }
            let (l, r) = if rate == CANONICAL_AUDIO_SAMPLE_RATE_HZ {
                (
                    cue.samples_48k_stereo[idx0 * 2],
                    cue.samples_48k_stereo[idx0 * 2 + 1],
                )
            } else {
                let idx1 = (idx0 + 1).min(total_src_frames - 1);
                let frac = (cue.src_pos_frames - idx0 as f64) as f32;
                let l0 = cue.samples_48k_stereo[idx0 * 2];
                let r0 = cue.samples_48k_stereo[idx0 * 2 + 1];
                let l1 = cue.samples_48k_stereo[idx1 * 2];
                let r1 = cue.samples_48k_stereo[idx1 * 2 + 1];
                (l0 + (l1 - l0) * frac, r0 + (r1 - r0) * frac)
            };
            let clean_l = if l.is_finite() { l } else { 0.0 };
            let clean_r = if r.is_finite() { r } else { 0.0 };
            sum_l += clean_l * cue.gain;
            sum_r += clean_r * cue.gain;
            cue.src_pos_frames += step;
            if (cue.src_pos_frames as usize) >= total_src_frames {
                *slot = None;
            }
        }
        (sum_l, sum_r)
    }
}

struct RegisteredLocalCueProducer {
    gen: u64,
    producer: rtrb::Producer<LocalCueCommand>,
    has_active_cues: Arc<AtomicBool>,
}

#[derive(Default)]
struct LocalCueProducerSlot {
    next_gen: AtomicU64,
    producers: Mutex<Vec<RegisteredLocalCueProducer>>,
}

impl LocalCueProducerSlot {
    fn register(
        &self,
        producer: rtrb::Producer<LocalCueCommand>,
        has_active_cues: Arc<AtomicBool>,
    ) -> u64 {
        let gen = self.next_gen.fetch_add(1, Ordering::Relaxed) + 1;
        let mut guard = self.producers.lock().unwrap_or_else(|p| p.into_inner());
        guard.retain(|entry| !entry.producer.is_abandoned());
        guard.push(RegisteredLocalCueProducer {
            gen,
            producer,
            has_active_cues,
        });
        gen
    }

    fn unregister(&self, gen: u64) {
        let mut guard = self.producers.lock().unwrap_or_else(|p| p.into_inner());
        guard.retain(|entry| entry.gen != gen);
    }

    fn push(&self, cmd: LocalCueCommand) -> bool {
        let mut guard = self.producers.lock().unwrap_or_else(|p| p.into_inner());
        guard.retain(|entry| !entry.producer.is_abandoned());
        if let Some(entry) = guard.first_mut() {
            if entry.producer.push(cmd).is_ok() {
                std::sync::atomic::fence(Ordering::SeqCst);
                entry.has_active_cues.store(true, Ordering::SeqCst);
                return true;
            }
        }
        false
    }

    #[cfg(test)]
    fn registered_count(&self) -> usize {
        let mut guard = self.producers.lock().unwrap_or_else(|p| p.into_inner());
        guard.retain(|entry| !entry.producer.is_abandoned());
        guard.len()
    }
}

struct LocalCueSlotGuard {
    slot: Arc<LocalCueProducerSlot>,
    gen: u64,
}

impl Drop for LocalCueSlotGuard {
    fn drop(&mut self) {
        self.slot.unregister(self.gen);
    }
}

/// Production [`LocalAudioDevice`] using `cpal` (ALSA/PipeWire on Linux, WASAPI on Windows).
#[derive(Default, Clone)]
pub struct CpalAudioDevice {
    selection: Arc<Mutex<AudioDeviceSelection>>,
    aec_reverse_ref: Arc<AecReverseRefSlot>,
    aec_playback_bus: Arc<AecPlaybackBusSlot>,
    aec_delay_metrics: Arc<AecDelayMetrics>,
    local_cue_slot: Arc<LocalCueProducerSlot>,
}

impl std::fmt::Debug for CpalAudioDevice {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CpalAudioDevice")
            .field("selection", &self.selection)
            .finish()
    }
}

impl CpalAudioDevice {
    /// Creates a [`CpalAudioDevice`] backed by a shared runtime-updatable [`AudioDeviceSelection`].
    pub fn with_selection(selection: Arc<Mutex<AudioDeviceSelection>>) -> Self {
        Self {
            selection,
            aec_reverse_ref: Arc::new(AecReverseRefSlot::default()),
            aec_playback_bus: Arc::new(AecPlaybackBusSlot::default()),
            aec_delay_metrics: Arc::new(AecDelayMetrics::default()),
            local_cue_slot: Arc::new(LocalCueProducerSlot::default()),
        }
    }

    /// Enqueues a local UI/call cue (`48 kHz` interleaved stereo PCM) directly into the active
    /// call playback stream's lock-free cue mixer without opening any extra OS audio stream.
    ///
    /// Returns `true` if an active playback stream accepted the cue, or `false` if no call
    /// playback stream is currently running (or its bounded cue queue is full).
    pub fn play_local_cue(
        &self,
        samples_48k_stereo: Arc<[f32]>,
        gain: f32,
        bypass_deafen: bool,
    ) -> bool {
        if !gain.is_finite() || gain <= 0.0 || samples_48k_stereo.len() < 2 {
            return false;
        }
        self.local_cue_slot.push(LocalCueCommand {
            samples_48k_stereo,
            gain: gain.clamp(0.0, 1.0),
            bypass_deafen,
        })
    }

    /// Enumerates selectable host input (microphone) and output (speaker/headset) audio devices
    /// via `cpal` (ALSA/PipeWire on Linux, WASAPI on Windows).
    pub fn enumerate_audio_devices() -> (Vec<AudioDeviceInfo>, Vec<AudioDeviceInfo>) {
        enumerate_cpal_audio_devices()
    }
}

/// Enumerates host microphone inputs and speaker/headset outputs via `cpal::default_host()`.
pub fn enumerate_cpal_audio_devices() -> (Vec<AudioDeviceInfo>, Vec<AudioDeviceInfo>) {
    let host = cpal::default_host();

    let default_in = host
        .default_input_device()
        .and_then(|d| d.description().ok())
        .map(|d| d.name().to_owned());
    let mut inputs = Vec::new();
    if let Ok(devs) = host.input_devices() {
        for dev in devs {
            if let Ok(desc) = dev.description() {
                let name = desc.name().trim().to_owned();
                if is_virtual_or_pseudo_audio_device(&name) {
                    continue;
                }
                let is_default = default_in
                    .as_deref()
                    .is_some_and(|def| def.eq_ignore_ascii_case(&name));
                inputs.push(AudioDeviceInfo {
                    name,
                    direction: AudioDeviceDirection::Input,
                    is_default,
                    node_name: None,
                    is_virtual: false,
                });
            }
        }
    }

    let default_out = host
        .default_output_device()
        .and_then(|d| d.description().ok())
        .map(|d| d.name().to_owned());
    let mut outputs = Vec::new();
    if let Ok(devs) = host.output_devices() {
        for dev in devs {
            if let Ok(desc) = dev.description() {
                let name = desc.name().trim().to_owned();
                if is_virtual_or_pseudo_audio_device(&name) {
                    continue;
                }
                let is_default = default_out
                    .as_deref()
                    .is_some_and(|def| def.eq_ignore_ascii_case(&name));
                outputs.push(AudioDeviceInfo {
                    name,
                    direction: AudioDeviceDirection::Output,
                    is_default,
                    node_name: None,
                    is_virtual: false,
                });
            }
        }
    }

    (
        normalize_audio_devices(inputs),
        normalize_audio_devices(outputs),
    )
}

/// Resolves a requested `cpal` input device name:
/// - When `preferred_name` is `None` / `"System Default"`, prefers `host.default_input_device()`
///   first before falling back to enumerated non-virtual devices.
/// - When `preferred_name` specifies a device, matches exact -> case-insensitive substring ->
///   default/first valid non-virtual device.
pub(crate) fn resolve_cpal_input_device(
    host: &cpal::Host,
    preferred_name: Option<&str>,
) -> Option<cpal::Device> {
    let explicit_target = preferred_name
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("System Default"));
    if explicit_target.is_none() {
        #[cfg(target_os = "windows")]
        if let Some(comm_dev) =
            find_windows_communications_cpal_device(host, AudioDeviceDirection::Input)
        {
            return Some(comm_dev);
        }
        if let Some(default_dev) = host.default_input_device() {
            return Some(default_dev);
        }
    }

    let (inputs, _) = enumerate_cpal_audio_devices();
    let resolved = resolve_preferred_or_fallback_device(&inputs, explicit_target);
    if let Some(ref res) = resolved {
        if res.fell_back {
            if let Some(req) = explicit_target {
                tracing::warn!(
                    requested_device = %req,
                    fallback_device = %res.name,
                    "Requested audio input device missing; falling back to available input device"
                );
            }
        }
        if let Ok(devs) = host.input_devices() {
            for dev in devs {
                if let Ok(desc) = dev.description() {
                    if desc.name().trim().eq_ignore_ascii_case(&res.name) {
                        return Some(dev);
                    }
                }
            }
        }
    }
    if let Some(req) = explicit_target {
        tracing::warn!(
            device = %req,
            "Requested audio input device not found in cpal host; falling back to System Default"
        );
    }
    host.default_input_device()
}

fn find_enumerated_fallback_input_device(host: &cpal::Host) -> Option<cpal::Device> {
    let (inputs, _) = enumerate_cpal_audio_devices();
    let resolved = resolve_preferred_or_fallback_device(&inputs, None)?;
    if let Ok(devs) = host.input_devices() {
        for dev in devs {
            if let Ok(desc) = dev.description() {
                if desc.name().trim().eq_ignore_ascii_case(&resolved.name) {
                    return Some(dev);
                }
            }
        }
    }
    None
}

/// Resolves a requested `cpal` output device name:
/// - When `preferred_name` is `None` / `"System Default"`, prefers `host.default_output_device()`
///   first before falling back to enumerated non-virtual devices.
/// - When `preferred_name` specifies a device, matches exact -> case-insensitive substring ->
///   default/first valid non-virtual device.
pub(crate) fn resolve_cpal_output_device(
    host: &cpal::Host,
    preferred_name: Option<&str>,
) -> Option<cpal::Device> {
    let explicit_target = preferred_name
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("System Default"));
    if explicit_target.is_none() {
        #[cfg(target_os = "windows")]
        if let Some(comm_dev) =
            find_windows_communications_cpal_device(host, AudioDeviceDirection::Output)
        {
            return Some(comm_dev);
        }
        if let Some(default_dev) = host.default_output_device() {
            return Some(default_dev);
        }
    }

    let (_, outputs) = enumerate_cpal_audio_devices();
    let resolved = resolve_preferred_or_fallback_device(&outputs, explicit_target);
    if let Some(ref res) = resolved {
        if res.fell_back {
            if let Some(req) = explicit_target {
                tracing::warn!(
                    requested_device = %req,
                    fallback_device = %res.name,
                    "Requested audio output device missing; falling back to available output device"
                );
            }
        }
        if let Ok(devs) = host.output_devices() {
            for dev in devs {
                if let Ok(desc) = dev.description() {
                    if desc.name().trim().eq_ignore_ascii_case(&res.name) {
                        return Some(dev);
                    }
                }
            }
        }
    }
    if let Some(req) = explicit_target {
        tracing::warn!(
            device = %req,
            "Requested audio output device not found in cpal host; falling back to System Default"
        );
    }
    host.default_output_device()
}

pub(crate) fn find_enumerated_fallback_output_device(host: &cpal::Host) -> Option<cpal::Device> {
    let (_, outputs) = enumerate_cpal_audio_devices();
    let resolved = resolve_preferred_or_fallback_device(&outputs, None)?;
    if let Ok(devs) = host.output_devices() {
        for dev in devs {
            if let Ok(desc) = dev.description() {
                if desc.name().trim().eq_ignore_ascii_case(&resolved.name) {
                    return Some(dev);
                }
            }
        }
    }
    None
}

/// Computes a frame-aligned ring buffer sample capacity for `duration_ms` at `sample_rate` and `channels`.
#[inline]
pub(crate) fn aligned_ring_samples(sample_rate: u32, channels: usize, duration_ms: usize) -> usize {
    let ch = channels.max(1);
    let frames = ((u64::from(sample_rate.max(1)) * duration_ms as u64) / 1_000).max(64) as usize;
    frames * ch
}

/// Pushes only whole frame-aligned samples into an `rtrb::Producer<f32>` without ever splitting a
/// multi-channel frame across a boundary or exceeding `max_queued_samples`.
pub(crate) fn push_frame_aligned_samples(
    producer: &mut rtrb::Producer<f32>,
    samples: &[f32],
    channels: usize,
    max_queued_samples: usize,
) -> usize {
    let ch = channels.max(1);
    let aligned_in = (samples.len() / ch) * ch;
    if aligned_in == 0 {
        return 0;
    }
    let cap = producer.buffer().capacity();
    let free = producer.slots();
    let currently_queued = cap.saturating_sub(free);
    let budget = max_queued_samples
        .saturating_sub(currently_queued)
        .min(free);
    let to_write = ((aligned_in.min(budget)) / ch) * ch;
    if to_write == 0 {
        return 0;
    }
    if let Ok(mut chunk) = producer.write_chunk(to_write) {
        let (first, second) = chunk.as_mut_slices();
        let n1 = first.len();
        first.copy_from_slice(&samples[..n1]);
        if !second.is_empty() {
            second.copy_from_slice(&samples[n1..to_write]);
        }
        chunk.commit_all();
        to_write
    } else {
        0
    }
}

/// Pops up to `dst.len()` whole frame-aligned samples from an `rtrb::Consumer<f32>`.
pub(crate) fn pop_frame_aligned_samples(
    consumer: &mut rtrb::Consumer<f32>,
    dst: &mut [f32],
    channels: usize,
) -> usize {
    let ch = channels.max(1);
    let avail = consumer.slots();
    let to_read = ((avail.min(dst.len())) / ch) * ch;
    if to_read == 0 {
        return 0;
    }
    if let Ok(chunk) = consumer.read_chunk(to_read) {
        let (first, second) = chunk.as_slices();
        let n1 = first.len();
        dst[..n1].copy_from_slice(first);
        if !second.is_empty() {
            dst[n1..to_read].copy_from_slice(second);
        }
        chunk.commit_all();
        to_read
    } else {
        0
    }
}

/// Wait-free wakeup from the real-time `cpal` input callback (zero alloc, zero mutex).
///
/// Only calls `unpark` when the worker has actually parked, so the audio callback stays
/// wait-free on the common hot path while avoiding lost wakeups.
#[inline]
fn signal_mic_worker(parked: &AtomicBool, worker: &thread::Thread) {
    if parked.swap(false, Ordering::AcqRel) {
        worker.unpark();
    }
}

/// Parks the mic worker until `has_work()` becomes true, the wakeup signal fires, or `timeout`.
///
/// Stores `parked = true` before re-checking `has_work()` so a producer that signals after the
/// check either sees `parked == true` and unparks us, or already made `has_work()` true.
fn mic_worker_wait(parked: &AtomicBool, has_work: impl Fn() -> bool, timeout: Duration) {
    parked.store(true, Ordering::Release);
    if !has_work() {
        thread::park_timeout(timeout);
    }
    parked.store(false, Ordering::Relaxed);
}

/// Wait-free, frame-aligned real-time playback reader with jitter pre-roll priming and an optional
/// post-ring AEC3 reverse-reference bus.
///
/// Ensures `cpal` and PipeWire output callbacks never suffer mutex contention, never misalign
/// multi-channel frames, absorb 10 ms mixer cadence against 512–2048-frame hardware periods without
/// sawtooth underruns, and feed the exact DAC-rendered buffer (+ soundboard tap) to AEC3.
pub(crate) struct PlaybackRingReader {
    consumer: rtrb::Consumer<f32>,
    sample_rate: u32,
    channels: usize,
    pre_roll_samples: usize,
    max_pre_roll_samples: usize,
    priming: bool,
    output_muted: Arc<AtomicBool>,
    underruns: Arc<AtomicU64>,
    callback_count: Arc<AtomicU64>,
    has_active_cues: Arc<AtomicBool>,
    delay_metrics: Arc<AecDelayMetrics>,
    reverse_bus: Option<PlaybackReverseBus>,
    reverse_bus_return: Option<rtrb::Producer<PlaybackReverseBus>>,
    cue_mixer: Option<LocalCueMixer>,
    cue_mixer_return: Option<rtrb::Producer<LocalCueMixer>>,
}

impl Drop for PlaybackRingReader {
    fn drop(&mut self) {
        if let (Some(bus), Some(ret)) = (self.reverse_bus.take(), self.reverse_bus_return.as_mut())
        {
            let _ = ret.push(bus);
        }
        if let (Some(mixer), Some(ret)) = (self.cue_mixer.take(), self.cue_mixer_return.as_mut()) {
            let _ = ret.push(mixer);
        }
    }
}

impl PlaybackRingReader {
    #[cfg(test)]
    pub(crate) fn new(consumer: rtrb::Consumer<f32>, sample_rate: u32, channels: usize) -> Self {
        Self::with_counters(
            consumer,
            sample_rate,
            channels,
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicU64::new(0)),
            Arc::new(AtomicU64::new(0)),
            Arc::new(AecDelayMetrics::default()),
            None,
            None,
        )
    }

    #[cfg(test)]
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn with_counters(
        consumer: rtrb::Consumer<f32>,
        sample_rate: u32,
        channels: usize,
        output_muted: Arc<AtomicBool>,
        underruns: Arc<AtomicU64>,
        callback_count: Arc<AtomicU64>,
        delay_metrics: Arc<AecDelayMetrics>,
        reverse_bus: Option<PlaybackReverseBus>,
        reverse_bus_return: Option<rtrb::Producer<PlaybackReverseBus>>,
    ) -> Self {
        Self::with_counters_and_cues(
            consumer,
            sample_rate,
            channels,
            output_muted,
            underruns,
            callback_count,
            Arc::new(AtomicBool::new(false)),
            delay_metrics,
            reverse_bus,
            reverse_bus_return,
            None,
            None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn with_counters_and_cues(
        consumer: rtrb::Consumer<f32>,
        sample_rate: u32,
        channels: usize,
        output_muted: Arc<AtomicBool>,
        underruns: Arc<AtomicU64>,
        callback_count: Arc<AtomicU64>,
        has_active_cues: Arc<AtomicBool>,
        delay_metrics: Arc<AecDelayMetrics>,
        mut reverse_bus: Option<PlaybackReverseBus>,
        reverse_bus_return: Option<rtrb::Producer<PlaybackReverseBus>>,
        cue_mixer: Option<LocalCueMixer>,
        cue_mixer_return: Option<rtrb::Producer<LocalCueMixer>>,
    ) -> Self {
        let ch = channels.max(1);
        let rate = sample_rate.max(1);
        let cap = consumer.buffer().capacity();
        let target_pre_roll = aligned_ring_samples(rate, ch, PLAYBACK_PRE_ROLL_MS);
        let max_pre_roll = ((cap / 2) / ch) * ch;
        let max_pre_roll_samples = max_pre_roll.max(ch);
        if let Some(bus) = reverse_bus.as_mut() {
            bus.configure_sample_rate(rate);
        }
        Self {
            consumer,
            sample_rate: rate,
            channels: ch,
            pre_roll_samples: target_pre_roll.min(max_pre_roll_samples),
            max_pre_roll_samples,
            priming: true,
            output_muted,
            underruns,
            callback_count,
            has_active_cues,
            delay_metrics,
            reverse_bus,
            reverse_bus_return,
            cue_mixer,
            cue_mixer_return,
        }
    }

    /// Wait-free Dekker sync publishing whether any cue is still active or queued.
    #[inline]
    fn sync_has_active_cues(&self) {
        let Some(mixer) = self.cue_mixer.as_ref() else {
            self.has_active_cues.store(false, Ordering::Release);
            return;
        };
        if mixer.has_active_cues() || mixer.has_pending_commands() {
            self.has_active_cues.store(true, Ordering::Release);
        } else {
            self.has_active_cues.store(false, Ordering::SeqCst);
            std::sync::atomic::fence(Ordering::SeqCst);
            if mixer.has_pending_commands() {
                self.has_active_cues.store(true, Ordering::Release);
            }
        }
    }

    pub(crate) fn clear(&mut self) {
        let avail = self.consumer.slots();
        if avail > 0 {
            if let Ok(chunk) = self.consumer.read_chunk(avail) {
                chunk.commit_all();
            }
        }
        self.priming = true;
    }

    #[inline]
    fn render_cues_only<T>(
        mixer: &mut LocalCueMixer,
        dst: &mut [T],
        aligned_dst: usize,
        ch: usize,
        sample_rate: u32,
        muted: bool,
    ) where
        T: SizedSample + FromSample<f32>,
    {
        let total_frames = aligned_dst / ch;
        for f in 0..total_frames {
            let (cue_l, cue_r) = mixer.next_frame(sample_rate, muted);
            let base = f * ch;
            if ch == 1 {
                dst[base] = T::from_sample((0.5 * (cue_l + cue_r)).clamp(-1.0, 1.0));
            } else {
                dst[base] = T::from_sample(cue_l.clamp(-1.0, 1.0));
                dst[base + 1] = T::from_sample(cue_r.clamp(-1.0, 1.0));
                for c in 2..ch {
                    dst[base + c] = T::EQUILIBRIUM;
                }
            }
        }
        if aligned_dst < dst.len() {
            dst[aligned_dst..].fill(T::EQUILIBRIUM);
        }
    }

    /// Fills `dst` with frame-aligned PCM samples from the wait-free ring buffer, mixes any
    /// active local UI/call cues (honoring `output_muted` vs `bypass_deafen`), and pushes the
    /// exact post-mute DAC-rendered remote voice mono fold (+ optional soundboard tap) into the
    /// AEC3 reverse bus without polluting the reverse bus with local UI cues.
    ///
    /// Returns the number of live remote voice audio samples written (remainder filled with
    /// `T::EQUILIBRIUM` or local cue samples).
    pub(crate) fn fill_output<T>(&mut self, dst: &mut [T]) -> usize
    where
        T: SizedSample + FromSample<f32>,
    {
        self.callback_count.fetch_add(1, Ordering::Release);
        let ch = self.channels;
        let aligned_dst = (dst.len() / ch) * ch;
        if aligned_dst == 0 {
            dst.fill(T::EQUILIBRIUM);
            self.sync_has_active_cues();
            return 0;
        }
        let total_frames = aligned_dst / ch;
        self.delay_metrics
            .record_playback_period(total_frames, self.sample_rate);

        let muted = self.output_muted.load(Ordering::Acquire);
        if let Some(mixer) = self.cue_mixer.as_mut() {
            mixer.drain_commands(muted);
            if muted {
                mixer.clear_non_bypass_cues();
            }
        }
        let has_cues = self
            .cue_mixer
            .as_ref()
            .is_some_and(LocalCueMixer::has_active_cues);

        if muted {
            self.clear();
            if let Some(bus) = self.reverse_bus.as_mut() {
                bus.push_silence_frames(total_frames, self.sample_rate);
            }
            if has_cues {
                if let Some(mixer) = self.cue_mixer.as_mut() {
                    Self::render_cues_only(mixer, dst, aligned_dst, ch, self.sample_rate, true);
                }
            } else {
                dst.fill(T::EQUILIBRIUM);
            }
            self.sync_has_active_cues();
            return 0;
        }

        let avail = self.consumer.slots();
        if self.priming {
            // Require a full callback period PLUS the 30 ms pre-roll cushion (capped to half the
            // ring) so releasing priming on a 1024/2048-frame quantum leaves a cushion instead of
            // draining straight to 0 and immediately underrunning.
            let required = aligned_dst
                .saturating_add(self.pre_roll_samples)
                .min(self.max_pre_roll_samples);
            if avail < required {
                if let Some(bus) = self.reverse_bus.as_mut() {
                    bus.push_silence_frames(total_frames, self.sample_rate);
                }
                if has_cues {
                    if let Some(mixer) = self.cue_mixer.as_mut() {
                        Self::render_cues_only(
                            mixer,
                            dst,
                            aligned_dst,
                            ch,
                            self.sample_rate,
                            false,
                        );
                    }
                } else {
                    dst.fill(T::EQUILIBRIUM);
                }
                self.sync_has_active_cues();
                return 0;
            }
            self.priming = false;
        }

        let to_read = ((avail.min(aligned_dst)) / ch) * ch;
        let mut written = 0usize;
        if to_read > 0 {
            if let Ok(chunk) = self.consumer.read_chunk(to_read) {
                let (first, second) = chunk.as_slices();
                if let Some(bus) = self.reverse_bus.as_mut() {
                    bus.push_rendered_interleaved(
                        first,
                        second,
                        ch,
                        total_frames,
                        self.sample_rate,
                    );
                }
                if has_cues {
                    if let Some(mixer) = self.cue_mixer.as_mut() {
                        let first_len = first.len();
                        let sample_at = |idx: usize| -> f32 {
                            let s = if idx < first_len {
                                first[idx]
                            } else if idx < to_read {
                                second[idx - first_len]
                            } else {
                                0.0
                            };
                            if s.is_finite() {
                                s.clamp(-1.0, 1.0)
                            } else {
                                0.0
                            }
                        };
                        for f in 0..total_frames {
                            let (cue_l, cue_r) = mixer.next_frame(self.sample_rate, false);
                            let base = f * ch;
                            if ch == 1 {
                                let remote = sample_at(base);
                                let mixed = (remote + 0.5 * (cue_l + cue_r)).clamp(-1.0, 1.0);
                                dst[base] = T::from_sample(mixed);
                            } else {
                                let r0 = sample_at(base);
                                let r1 = sample_at(base + 1);
                                dst[base] = T::from_sample((r0 + cue_l).clamp(-1.0, 1.0));
                                dst[base + 1] = T::from_sample((r1 + cue_r).clamp(-1.0, 1.0));
                                for c in 2..ch {
                                    dst[base + c] = T::from_sample(sample_at(base + c));
                                }
                            }
                        }
                    }
                } else {
                    for (out, &src) in dst[..first.len()].iter_mut().zip(first.iter()) {
                        let clean = if src.is_finite() {
                            src.clamp(-1.0, 1.0)
                        } else {
                            0.0
                        };
                        *out = T::from_sample(clean);
                    }
                    let mid = first.len();
                    for (out, &src) in dst[mid..mid + second.len()].iter_mut().zip(second.iter()) {
                        let clean = if src.is_finite() {
                            src.clamp(-1.0, 1.0)
                        } else {
                            0.0
                        };
                        *out = T::from_sample(clean);
                    }
                }
                chunk.commit_all();
                written = to_read;
            }
        }
        if written == 0 {
            if let Some(bus) = self.reverse_bus.as_mut() {
                bus.push_silence_frames(total_frames, self.sample_rate);
            }
            if has_cues {
                if let Some(mixer) = self.cue_mixer.as_mut() {
                    Self::render_cues_only(mixer, dst, aligned_dst, ch, self.sample_rate, false);
                }
            } else {
                dst.fill(T::EQUILIBRIUM);
            }
        } else if has_cues {
            if aligned_dst < dst.len() {
                dst[aligned_dst..].fill(T::EQUILIBRIUM);
            }
        } else if written < dst.len() {
            dst[written..].fill(T::EQUILIBRIUM);
        }
        if written < aligned_dst {
            self.underruns.fetch_add(1, Ordering::Relaxed);
            // Re-prime cleanly after an underrun so playback recovers a smooth cushion instead of
            // repeatedly outputting half-filled periods.
            self.priming = true;
        }
        self.sync_has_active_cues();
        written
    }
}

struct ThreadAudioStopper {
    stop_flag: Arc<AtomicBool>,
    join: Option<JoinHandle<()>>,
}

impl AudioDeviceStopper for ThreadAudioStopper {
    fn signal_stop(&self) {
        self.stop_flag.store(true, Ordering::Release);
    }

    fn stop_async(&mut self) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
        self.stop_flag.store(true, Ordering::Release);
        let handle = self.join.take();
        Box::pin(async move {
            if let Some(h) = handle {
                match tokio::time::timeout(
                    Duration::from_millis(1_000),
                    tokio::task::spawn_blocking(move || {
                        let _ = h.join();
                    }),
                )
                .await
                {
                    Ok(_) => {}
                    Err(_) => {
                        tracing::warn!(
                            "Timed out waiting for audio I/O thread to join after stop signal"
                        );
                    }
                }
            }
        })
    }
}

impl Drop for ThreadAudioStopper {
    fn drop(&mut self) {
        self.signal_stop();
    }
}

impl LocalAudioDevice for CpalAudioDevice {
    fn reports_device_loss(&self) -> bool {
        true
    }

    fn set_input_device(&self, device: Option<String>) {
        self.selection
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .input_device = device
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty());
    }

    fn set_output_device(&self, device: Option<String>) {
        self.selection
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .output_device = device
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty());
    }

    fn set_aec_enabled(&self, enabled: bool) {
        self.selection
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .aec_enabled = enabled;
    }

    fn set_mic_testing_active(&self, active: bool) {
        self.selection
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .mic_testing_active = active;
    }

    fn set_aec_reverse_ref(&self, consumer: Option<rtrb::Consumer<f32>>) {
        self.aec_reverse_ref.install(consumer);
    }

    fn set_aec_playback_reverse_bus(
        &self,
        reverse_prod: Option<rtrb::Producer<f32>>,
        soundboard_tap_rx: Option<rtrb::Consumer<f32>>,
    ) {
        self.aec_delay_metrics.reset();
        self.aec_playback_bus
            .install(reverse_prod.map(|prod| PlaybackReverseBus::new(prod, soundboard_tap_rx)));
    }

    async fn start_mic_capture(
        &self,
        target_channels: AudioChannels,
    ) -> Result<LocalMicSession, RtcError> {
        let selection = Arc::clone(&self.selection);
        let aec_reverse_ref = Arc::clone(&self.aec_reverse_ref);
        let aec_delay_metrics = Arc::clone(&self.aec_delay_metrics);
        let (tx, rx) = frame_channel::<RawAudioFrame>(DEFAULT_AUDIO_QUEUE_CAPACITY);
        let stop_flag = Arc::new(AtomicBool::new(false));
        let stop_worker = Arc::clone(&stop_flag);
        let (init_tx, init_rx) = flume::bounded::<Result<(), String>>(1);

        let join = thread::Builder::new()
            .name("ratrix-audio-io-mic".to_owned())
            .spawn(move || {
                run_mic_thread(
                    tx,
                    target_channels,
                    selection,
                    aec_reverse_ref,
                    aec_delay_metrics,
                    stop_worker,
                    init_tx,
                );
            })
            .map_err(|e| RtcError::AudioDevice(format!("failed spawning mic audio thread: {e}")))?;

        match init_rx.recv_async().await {
            Ok(Ok(())) => Ok(LocalMicSession::new(
                rx,
                Box::new(ThreadAudioStopper {
                    stop_flag,
                    join: Some(join),
                }),
            )),
            Ok(Err(msg)) => {
                stop_flag.store(true, Ordering::Release);
                let _ = tokio::task::spawn_blocking(move || {
                    let _ = join.join();
                })
                .await;
                Err(RtcError::AudioDevice(msg))
            }
            Err(_) => Err(RtcError::AudioDevice(
                "audio capture thread exited during initialization".to_owned(),
            )),
        }
    }

    async fn start_playback_output(&self) -> Result<LocalPlaybackSession, RtcError> {
        self.start_playback_output_inner(true).await
    }

    async fn start_playback_output_unregistered(&self) -> Result<LocalPlaybackSession, RtcError> {
        self.start_playback_output_inner(false).await
    }
}

impl CpalAudioDevice {
    fn prepare_local_cue_registration(
        &self,
        register_local_cues: bool,
        has_active_cues: &Arc<AtomicBool>,
    ) -> (Option<LocalCueSlotGuard>, Option<LocalCueMixer>) {
        if register_local_cues {
            let local_cue_slot = Arc::clone(&self.local_cue_slot);
            let (cue_prod, cue_cons) =
                rtrb::RingBuffer::<LocalCueCommand>::new(LOCAL_CUE_CMD_RING_CAP);
            let cue_gen = local_cue_slot.register(cue_prod, Arc::clone(has_active_cues));
            (
                Some(LocalCueSlotGuard {
                    slot: local_cue_slot,
                    gen: cue_gen,
                }),
                Some(LocalCueMixer::with_consumer(cue_cons)),
            )
        } else {
            (None, None)
        }
    }

    async fn start_playback_output_inner(
        &self,
        register_local_cues: bool,
    ) -> Result<LocalPlaybackSession, RtcError> {
        let selection = Arc::clone(&self.selection);
        let aec_playback_bus = Arc::clone(&self.aec_playback_bus);
        let aec_delay_metrics = Arc::clone(&self.aec_delay_metrics);
        let callback_count = Arc::new(AtomicU64::new(0));
        let callback_count_worker = Arc::clone(&callback_count);
        let has_active_cues = Arc::new(AtomicBool::new(false));
        let has_active_cues_worker = Arc::clone(&has_active_cues);
        let (cue_guard, cue_mixer) =
            self.prepare_local_cue_registration(register_local_cues, &has_active_cues);
        let (tx, rx) = frame_channel::<RawAudioFrame>(DEFAULT_AUDIO_QUEUE_CAPACITY);
        let stop_flag = Arc::new(AtomicBool::new(false));
        let stop_worker = Arc::clone(&stop_flag);
        let output_muted = Arc::new(AtomicBool::new(false));
        let output_muted_worker = Arc::clone(&output_muted);
        let (init_tx, init_rx) = flume::bounded::<Result<(), String>>(1);

        let join = thread::Builder::new()
            .name("ratrix-audio-io-out".to_owned())
            .spawn(move || {
                let _cue_guard = cue_guard;
                run_playback_thread(
                    rx,
                    selection,
                    aec_playback_bus,
                    aec_delay_metrics,
                    stop_worker,
                    output_muted_worker,
                    callback_count_worker,
                    has_active_cues_worker,
                    cue_mixer,
                    init_tx,
                );
            })
            .map_err(|e| {
                RtcError::AudioDevice(format!("failed spawning playback audio thread: {e}"))
            })?;

        match init_rx.recv_async().await {
            Ok(Ok(())) => Ok(LocalPlaybackSession::with_telemetry(
                tx,
                Box::new(ThreadAudioStopper {
                    stop_flag,
                    join: Some(join),
                }),
                output_muted,
                callback_count,
                has_active_cues,
            )),
            Ok(Err(msg)) => {
                stop_flag.store(true, Ordering::Release);
                let _ = tokio::task::spawn_blocking(move || {
                    let _ = join.join();
                })
                .await;
                Err(RtcError::AudioDevice(msg))
            }
            Err(_) => Err(RtcError::AudioDevice(
                "audio playback thread exited during initialization".to_owned(),
            )),
        }
    }
}

struct OpenedInputStream {
    stream: Stream,
    consumer: rtrb::Consumer<f32>,
    src_channels: usize,
    src_rate: u32,
    sample_format: SampleFormat,
    xruns: Arc<AtomicU64>,
    callback_count: Arc<AtomicU64>,
}

struct OpenedOutputStream {
    stream: Stream,
    producer: rtrb::Producer<f32>,
    dst_channels: usize,
    dst_rate: u32,
    sample_format: SampleFormat,
    max_queued_samples: usize,
    underruns: Arc<AtomicU64>,
    xruns: Arc<AtomicU64>,
    reverse_bus_return: rtrb::Consumer<PlaybackReverseBus>,
    cue_mixer_return: rtrb::Consumer<LocalCueMixer>,
}

fn sleep_interruptible(stop_flag: &AtomicBool, total_ms: u64) -> bool {
    let mut waited = 0u64;
    while waited < total_ms {
        if stop_flag.load(Ordering::Acquire) {
            return false;
        }
        let step = STREAM_REOPEN_POLL_MS.min(total_ms - waited);
        thread::sleep(Duration::from_millis(step));
        waited += step;
    }
    !stop_flag.load(Ordering::Acquire)
}

fn try_open_input_device(
    device: &cpal::Device,
    stream_errored: &Arc<AtomicBool>,
    mic_worker_parked: &Arc<AtomicBool>,
    worker_thread: &thread::Thread,
    delay_metrics: &Arc<AecDelayMetrics>,
) -> Result<OpenedInputStream, String> {
    let supported = device
        .default_input_config()
        .map_err(|e| format!("default_input_config failed: {e}"))?;
    let src_channels = usize::from(supported.channels()).max(1);
    let src_rate = supported.sample_rate().max(1);
    let sample_format = supported.sample_format();
    let stream_cfg = supported.config();

    let cap = aligned_ring_samples(src_rate, src_channels, RING_CAPACITY_MS);
    let (producer, consumer) = rtrb::RingBuffer::<f32>::new(cap);
    let xruns = Arc::new(AtomicU64::new(0));
    let callback_count = Arc::new(AtomicU64::new(0));

    let stream = build_typed_input_stream(
        device,
        stream_cfg,
        sample_format,
        src_rate,
        src_channels,
        producer,
        Arc::clone(stream_errored),
        Arc::clone(mic_worker_parked),
        worker_thread.clone(),
        Arc::clone(&xruns),
        Arc::clone(&callback_count),
        Arc::clone(delay_metrics),
    )?;
    stream
        .play()
        .map_err(|e| format!("failed starting input stream: {e}"))?;
    Ok(OpenedInputStream {
        stream,
        consumer,
        src_channels,
        src_rate,
        sample_format,
        xruns,
        callback_count,
    })
}

fn device_display_name(device: &cpal::Device) -> String {
    device
        .description()
        .ok()
        .map(|d| d.name().to_owned())
        .unwrap_or_else(|| "<unknown>".to_owned())
}

fn open_input_stream_with_fallback(
    host: &cpal::Host,
    preferred_input: Option<&str>,
    stream_errored: &Arc<AtomicBool>,
    mic_worker_parked: &Arc<AtomicBool>,
    worker_thread: &thread::Thread,
    delay_metrics: &Arc<AecDelayMetrics>,
) -> Result<OpenedInputStream, String> {
    if let Some(preferred_dev) = resolve_cpal_input_device(host, preferred_input) {
        let dev_name = device_display_name(&preferred_dev);
        match try_open_input_device(
            &preferred_dev,
            stream_errored,
            mic_worker_parked,
            worker_thread,
            delay_metrics,
        ) {
            Ok(opened) => {
                tracing::info!(
                    requested = ?preferred_input,
                    selected = %dev_name,
                    sample_rate_hz = opened.src_rate,
                    channels = opened.src_channels,
                    sample_format = ?opened.sample_format,
                    fallback = false,
                    "Opened audio input stream"
                );
                return Ok(opened);
            }
            Err(err) => {
                tracing::warn!(
                    device = %dev_name,
                    %err,
                    "Failed opening selected input audio device; falling back to System Default"
                );
            }
        }
    }

    if let Some(default_dev) = host.default_input_device() {
        let dev_name = device_display_name(&default_dev);
        if let Ok(opened) = try_open_input_device(
            &default_dev,
            stream_errored,
            mic_worker_parked,
            worker_thread,
            delay_metrics,
        ) {
            tracing::warn!(
                requested = ?preferred_input,
                selected = %dev_name,
                sample_rate_hz = opened.src_rate,
                channels = opened.src_channels,
                sample_format = ?opened.sample_format,
                fallback = true,
                "Opened fallback System Default audio input stream"
            );
            return Ok(opened);
        }
    }

    if let Some(first_valid) = find_enumerated_fallback_input_device(host) {
        let dev_name = device_display_name(&first_valid);
        let opened = try_open_input_device(
            &first_valid,
            stream_errored,
            mic_worker_parked,
            worker_thread,
            delay_metrics,
        )?;
        tracing::warn!(
            requested = ?preferred_input,
            selected = %dev_name,
            sample_rate_hz = opened.src_rate,
            channels = opened.src_channels,
            sample_format = ?opened.sample_format,
            fallback = true,
            "Opened enumerated fallback audio input stream"
        );
        return Ok(opened);
    }

    Err("no default input audio device available".to_owned())
}

#[allow(clippy::too_many_arguments)]
fn try_open_output_device(
    device: &cpal::Device,
    output_muted: &Arc<AtomicBool>,
    stream_errored: &Arc<AtomicBool>,
    callback_count: &Arc<AtomicU64>,
    has_active_cues: &Arc<AtomicBool>,
    delay_metrics: &Arc<AecDelayMetrics>,
    reverse_bus: &mut Option<PlaybackReverseBus>,
    cue_mixer: &mut Option<LocalCueMixer>,
) -> Result<OpenedOutputStream, String> {
    let supported = device
        .default_output_config()
        .map_err(|e| format!("default_output_config failed: {e}"))?;
    let dst_channels = usize::from(supported.channels()).max(1);
    let dst_rate = supported.sample_rate().max(1);
    let sample_format = supported.sample_format();
    let stream_cfg = supported.config();

    let cap = aligned_ring_samples(dst_rate, dst_channels, RING_CAPACITY_MS);
    let max_queued_samples =
        aligned_ring_samples(dst_rate, dst_channels, PLAYBACK_MAX_QUEUED_MS).min(cap);
    let (producer, consumer) = rtrb::RingBuffer::<f32>::new(cap);
    let (ret_prod, mut ret_cons) = rtrb::RingBuffer::<PlaybackReverseBus>::new(2);
    let (cue_ret_prod, mut cue_ret_cons) = rtrb::RingBuffer::<LocalCueMixer>::new(2);
    let underruns = Arc::new(AtomicU64::new(0));
    let xruns = Arc::new(AtomicU64::new(0));
    let reader = PlaybackRingReader::with_counters_and_cues(
        consumer,
        dst_rate,
        dst_channels,
        Arc::clone(output_muted),
        Arc::clone(&underruns),
        Arc::clone(callback_count),
        Arc::clone(has_active_cues),
        Arc::clone(delay_metrics),
        reverse_bus.take(),
        Some(ret_prod),
        cue_mixer.take(),
        Some(cue_ret_prod),
    );

    let stream = match build_typed_output_stream(
        device,
        stream_cfg,
        sample_format,
        reader,
        Arc::clone(stream_errored),
        Arc::clone(&xruns),
    ) {
        Ok(s) => s,
        Err(err) => {
            if let Ok(bus) = ret_cons.pop() {
                *reverse_bus = Some(bus);
            }
            if let Ok(mixer) = cue_ret_cons.pop() {
                *cue_mixer = Some(mixer);
            }
            return Err(err);
        }
    };
    if let Err(err) = stream.play() {
        drop(stream);
        if let Ok(bus) = ret_cons.pop() {
            *reverse_bus = Some(bus);
        }
        if let Ok(mixer) = cue_ret_cons.pop() {
            *cue_mixer = Some(mixer);
        }
        return Err(format!("failed starting output stream: {err}"));
    }
    Ok(OpenedOutputStream {
        stream,
        producer,
        dst_channels,
        dst_rate,
        sample_format,
        max_queued_samples,
        underruns,
        xruns,
        reverse_bus_return: ret_cons,
        cue_mixer_return: cue_ret_cons,
    })
}

#[allow(clippy::too_many_arguments)]
fn open_output_stream_with_fallback(
    host: &cpal::Host,
    preferred_output: Option<&str>,
    output_muted: &Arc<AtomicBool>,
    stream_errored: &Arc<AtomicBool>,
    callback_count: &Arc<AtomicU64>,
    has_active_cues: &Arc<AtomicBool>,
    delay_metrics: &Arc<AecDelayMetrics>,
    reverse_bus: &mut Option<PlaybackReverseBus>,
    cue_mixer: &mut Option<LocalCueMixer>,
) -> Result<OpenedOutputStream, String> {
    if let Some(preferred_dev) = resolve_cpal_output_device(host, preferred_output) {
        let dev_name = device_display_name(&preferred_dev);
        match try_open_output_device(
            &preferred_dev,
            output_muted,
            stream_errored,
            callback_count,
            has_active_cues,
            delay_metrics,
            reverse_bus,
            cue_mixer,
        ) {
            Ok(opened) => {
                tracing::info!(
                    requested = ?preferred_output,
                    selected = %dev_name,
                    sample_rate_hz = opened.dst_rate,
                    channels = opened.dst_channels,
                    sample_format = ?opened.sample_format,
                    fallback = false,
                    "Opened audio output stream"
                );
                return Ok(opened);
            }
            Err(err) => {
                tracing::warn!(
                    device = %dev_name,
                    %err,
                    "Failed opening selected output audio device; falling back to System Default"
                );
            }
        }
    }

    if let Some(default_dev) = host.default_output_device() {
        let dev_name = device_display_name(&default_dev);
        if let Ok(opened) = try_open_output_device(
            &default_dev,
            output_muted,
            stream_errored,
            callback_count,
            has_active_cues,
            delay_metrics,
            reverse_bus,
            cue_mixer,
        ) {
            tracing::warn!(
                requested = ?preferred_output,
                selected = %dev_name,
                sample_rate_hz = opened.dst_rate,
                channels = opened.dst_channels,
                sample_format = ?opened.sample_format,
                fallback = true,
                "Opened fallback System Default audio output stream"
            );
            return Ok(opened);
        }
    }

    if let Some(first_valid) = find_enumerated_fallback_output_device(host) {
        let dev_name = device_display_name(&first_valid);
        let opened = try_open_output_device(
            &first_valid,
            output_muted,
            stream_errored,
            callback_count,
            has_active_cues,
            delay_metrics,
            reverse_bus,
            cue_mixer,
        )?;
        tracing::warn!(
            requested = ?preferred_output,
            selected = %dev_name,
            sample_rate_hz = opened.dst_rate,
            channels = opened.dst_channels,
            sample_format = ?opened.sample_format,
            fallback = true,
            "Opened enumerated fallback audio output stream"
        );
        return Ok(opened);
    }

    Err("no default output audio device available".to_owned())
}

/// PipeWire mic capture always requests Stereo (`FL`/`FR`) when `target_channels == Mono` so
/// PipeWire's SPA channelmix does not apply naive `0.5 * (L + R)` (-6 dB) downmixing to
/// single-sided USB audio interfaces before [`SmartStereoToMonoFolder`] sees the channels.
#[cfg(any(target_os = "linux", test))]
#[inline]
pub(crate) const fn pipewire_mic_capture_channels(target_channels: AudioChannels) -> AudioChannels {
    match target_channels {
        AudioChannels::Mono => AudioChannels::Stereo,
        AudioChannels::Stereo => AudioChannels::Stereo,
    }
}

/// Appends canonical 48 kHz PipeWire mic capture samples into `accum_48k`, routing Stereo→Mono
/// through [`MicDspProcessor::fold_stereo_to_mono`] (`SmartStereoToMonoFolder`) identically to
/// `run_mic_thread_cpal`.
#[cfg(any(target_os = "linux", test))]
pub(crate) fn append_pipewire_mic_capture_samples(
    mic_dsp: &mut MicDspProcessor,
    raw_interleaved: &[f32],
    capture_channels: AudioChannels,
    target_channels: AudioChannels,
    accum_48k: &mut Vec<f32>,
) {
    if capture_channels == AudioChannels::Stereo && target_channels == AudioChannels::Mono {
        let folded = mic_dsp.fold_stereo_to_mono(raw_interleaved);
        accum_48k.extend_from_slice(folded);
    } else {
        accum_48k.extend_from_slice(raw_interleaved);
    }
}

fn run_mic_thread(
    tx: FrameSender<RawAudioFrame>,
    target_channels: AudioChannels,
    selection: Arc<Mutex<AudioDeviceSelection>>,
    aec_reverse_ref: Arc<AecReverseRefSlot>,
    delay_metrics: Arc<AecDelayMetrics>,
    stop_flag: Arc<AtomicBool>,
    init_tx: flume::Sender<Result<(), String>>,
) {
    #[cfg(target_os = "linux")]
    {
        if run_mic_thread_pipewire(
            &tx,
            target_channels,
            Arc::clone(&selection),
            Arc::clone(&aec_reverse_ref),
            Arc::clone(&delay_metrics),
            &stop_flag,
            &init_tx,
        ) {
            return;
        }
    }
    run_mic_thread_cpal(
        tx,
        target_channels,
        selection,
        aec_reverse_ref,
        delay_metrics,
        stop_flag,
        init_tx,
    );
}

#[cfg(target_os = "linux")]
fn run_mic_thread_pipewire(
    tx: &FrameSender<RawAudioFrame>,
    target_channels: AudioChannels,
    selection: Arc<Mutex<AudioDeviceSelection>>,
    aec_reverse_ref: Arc<AecReverseRefSlot>,
    delay_metrics: Arc<AecDelayMetrics>,
    stop_flag: &Arc<AtomicBool>,
    init_tx: &flume::Sender<Result<(), String>>,
) -> bool {
    let capture_channels = pipewire_mic_capture_channels(target_channels);
    let capture_ch = capture_channels.count().max(1);
    let target_ch = target_channels.count().max(1);
    let cap = aligned_ring_samples(CANONICAL_AUDIO_SAMPLE_RATE_HZ, capture_ch, RING_CAPACITY_MS);
    let (mut producer, mut consumer) = rtrb::RingBuffer::<f32>::new(cap);
    let mic_worker_parked = Arc::new(AtomicBool::new(false));
    let parked_cb = Arc::clone(&mic_worker_parked);
    let delay_cb = Arc::clone(&delay_metrics);
    let worker_thread = thread::current();
    let resolver = build_pw_target_resolver(Arc::clone(&selection), AudioDeviceDirection::Input);

    let on_pcm = Box::new(move |samples: &[f32]| {
        delay_cb.record_capture_period(samples.len() / capture_ch, CANONICAL_AUDIO_SAMPLE_RATE_HZ);
        if push_frame_aligned_samples(&mut producer, samples, capture_ch, cap) > 0 {
            signal_mic_worker(&parked_cb, &worker_thread);
        }
    });

    let mut pw_handle =
        match ratrix_media::linux::start_pipewire_mic_capture(capture_channels, resolver, on_pcm) {
            Ok(h) => {
                NATIVE_PW_AUDIO_ACTIVE.store(true, Ordering::Release);
                h
            }
            Err(ratrix_media::linux::PwAudioOpenError::DaemonUnavailable(err)) => {
                tracing::warn!(
                    %err,
                    "PipeWire daemon unavailable; falling back to cpal ALSA for microphone capture"
                );
                NATIVE_PW_AUDIO_ACTIVE.store(false, Ordering::Release);
                return false;
            }
            Err(ratrix_media::linux::PwAudioOpenError::DeviceError(err)) => {
                let _ = init_tx.send(Err(err));
                return true;
            }
        };

    let _ = init_tx.send(Ok(()));

    let chunk_len = CAPTURE_CHUNK_FRAMES_48K * target_ch;
    let mut raw_scratch = vec![0.0_f32; CAPTURE_CHUNK_FRAMES_48K * capture_ch * 8];
    let mut accum_48k = Vec::<f32>::with_capacity(chunk_len * 8);
    let mut mic_dsp = MicDspProcessor::new();
    let mut delay_estimator = AecDelayEstimator::default();
    let mut seen_rev_gen = u64::MAX;
    let mut seen_reconnect_gen = 0u64;
    let mut logged_first_frame = false;
    let mut last_telemetry = Instant::now();
    let mut ts_us = 0u64;

    while !stop_flag.load(Ordering::Acquire) && !tx.is_closed() && pw_handle.is_alive() {
        let popped = pop_frame_aligned_samples(&mut consumer, &mut raw_scratch, capture_ch);
        if popped > 0 {
            // An internal reconnect invalidates the echo canceller, RNNoise, and any partial frame.
            let reconnect_gen = pw_handle.reconnect_generation();
            if reconnect_gen != seen_reconnect_gen {
                seen_reconnect_gen = reconnect_gen;
                accum_48k.clear();
                mic_dsp.reset_capture_dsp();
                delay_estimator.reset();
            }
            append_pipewire_mic_capture_samples(
                &mut mic_dsp,
                &raw_scratch[..popped],
                capture_channels,
                target_channels,
                &mut accum_48k,
            );
            while accum_48k.len() >= chunk_len {
                if let Some(new_rev) = aec_reverse_ref.take_if_changed(&mut seen_rev_gen) {
                    mic_dsp.set_aec_reverse_rx(new_rev);
                    delay_estimator.reset();
                }
                let capture_queue_ms = ((consumer.slots() / capture_ch)
                    + (accum_48k.len() / target_ch)) as f32
                    * 1_000.0
                    / CANONICAL_AUDIO_SAMPLE_RATE_HZ as f32;
                let estimated_delay_ms = delay_estimator.update(
                    delay_metrics.playback_period_ms(),
                    delay_metrics.capture_period_ms(),
                    capture_queue_ms,
                );
                mic_dsp.set_aec_delay_ms(estimated_delay_ms);

                let mut pkt: Vec<f32> = accum_48k.drain(..chunk_len).collect();
                let (mic_gain, ns_enabled, aec_enabled, mic_testing_active) =
                    read_mic_dsp_settings(&selection);
                let vad_prob = mic_dsp.process_chunk_in_place(
                    &mut pkt,
                    mic_gain,
                    ns_enabled,
                    aec_enabled,
                    mic_testing_active,
                );
                if !logged_first_frame || last_telemetry.elapsed() >= AUDIO_STAGE_TELEMETRY_INTERVAL
                {
                    let lvl = ratrix_media::compute_audio_level(&pkt);
                    if !logged_first_frame {
                        tracing::info!(
                            backend = "pipewire",
                            sample_rate_hz = CANONICAL_AUDIO_SAMPLE_RATE_HZ,
                            capture_channels = capture_ch,
                            channels = target_ch,
                            mic_gain,
                            noise_suppression_enabled = ns_enabled,
                            aec_enabled,
                            aec_delay_ms = estimated_delay_ms,
                            rms_dbfs = lvl.rms_dbfs,
                            peak_dbfs = lvl.peak_dbfs,
                            "First raw microphone frame captured"
                        );
                        logged_first_frame = true;
                    } else {
                        tracing::debug!(
                            backend = "pipewire",
                            rms_dbfs = lvl.rms_dbfs,
                            peak_dbfs = lvl.peak_dbfs,
                            mic_gain,
                            noise_suppression_enabled = ns_enabled,
                            aec_enabled,
                            aec_delay_ms = estimated_delay_ms,
                            "Audio mic stage telemetry"
                        );
                    }
                    last_telemetry = Instant::now();
                }
                if let Ok(frame) = RawAudioFrame::new_48khz(target_channels, pkt, ts_us) {
                    let frame = frame.with_vad_prob(vad_prob);
                    ts_us = ts_us.saturating_add(frame.duration_us());
                    if tx.send_drop_oldest(frame).is_err() {
                        break;
                    }
                }
            }
        } else {
            mic_worker_wait(
                &mic_worker_parked,
                || {
                    consumer.slots() >= capture_ch
                        || stop_flag.load(Ordering::Acquire)
                        || !pw_handle.is_alive()
                },
                MIC_IDLE_WAIT,
            );
        }
    }

    if let Some(rev) = mic_dsp.take_aec_reverse_rx() {
        aec_reverse_ref.return_if_unchanged(seen_rev_gen, rev);
    }
    pw_handle.stop_blocking();
    true
}

fn run_mic_thread_cpal(
    tx: FrameSender<RawAudioFrame>,
    target_channels: AudioChannels,
    selection: Arc<Mutex<AudioDeviceSelection>>,
    aec_reverse_ref: Arc<AecReverseRefSlot>,
    delay_metrics: Arc<AecDelayMetrics>,
    stop_flag: Arc<AtomicBool>,
    init_tx: flume::Sender<Result<(), String>>,
) {
    let host = cpal::default_host();
    let stream_errored = Arc::new(AtomicBool::new(false));
    let mic_worker_parked = Arc::new(AtomicBool::new(false));
    let worker_thread = thread::current();

    let initial_input = read_selected_input(&selection);
    let opened = match open_input_stream_with_fallback(
        &host,
        initial_input.as_deref(),
        &stream_errored,
        &mic_worker_parked,
        &worker_thread,
        &delay_metrics,
    ) {
        Ok(o) => o,
        Err(msg) => {
            let _ = init_tx.send(Err(msg));
            return;
        }
    };
    let _ = init_tx.send(Ok(()));

    let mut stream = Some(opened.stream);
    let mut consumer = opened.consumer;
    let mut src_channels = opened.src_channels;
    let mut src_rate = opened.src_rate;
    let mut xruns = opened.xruns;
    let mut callback_count = opened.callback_count;
    let mut last_cb_seen = 0u64;
    let mut last_cb_progress = Instant::now();
    let mut last_telemetry = Instant::now();
    let mut logged_first_frame = false;
    let mut resampler =
        LinearResampler::new(target_channels, src_rate, CANONICAL_AUDIO_SAMPLE_RATE_HZ).ok();
    let pop_samples = ((src_rate as usize / 100).max(64)) * src_channels;
    let mut raw_scratch = vec![0.0_f32; pop_samples];
    let mut accum_48k =
        Vec::<f32>::with_capacity(CAPTURE_CHUNK_FRAMES_48K * target_channels.count() * 2);
    let chunk_len = CAPTURE_CHUNK_FRAMES_48K * target_channels.count();
    let mut mic_dsp = MicDspProcessor::new();
    let mut delay_estimator = AecDelayEstimator::default();
    let mut seen_rev_gen = u64::MAX;
    let mut ts_us = 0u64;

    while !stop_flag.load(Ordering::Acquire) && !tx.is_closed() {
        let cb_now = callback_count.load(Ordering::Relaxed);
        if cb_now != last_cb_seen {
            last_cb_seen = cb_now;
            last_cb_progress = Instant::now();
        } else if last_cb_progress.elapsed() >= CALLBACK_STALL_TIMEOUT {
            tracing::warn!(
                callbacks = cb_now,
                stall_ms = last_cb_progress.elapsed().as_millis() as u64,
                "Input audio callback stalled; scheduling stream reopen"
            );
            last_cb_progress = Instant::now();
            stream_errored.store(true, Ordering::Release);
        }

        if stream_errored.swap(false, Ordering::AcqRel) {
            drop(stream.take());
            accum_48k.clear();
            mic_dsp.reset_capture_dsp();
            delay_estimator.reset();

            let mut reopened = None;
            for attempt in 1..=STREAM_REOPEN_MAX_ATTEMPTS {
                let delay_ms = stream_reopen_backoff_ms(attempt);
                if !sleep_interruptible(&stop_flag, delay_ms) || tx.is_closed() {
                    break;
                }
                let live_input = read_selected_input(&selection);
                match open_input_stream_with_fallback(
                    &host,
                    live_input.as_deref(),
                    &stream_errored,
                    &mic_worker_parked,
                    &worker_thread,
                    &delay_metrics,
                ) {
                    Ok(o) => {
                        tracing::warn!(
                            attempt,
                            requested = ?live_input,
                            src_channels = o.src_channels,
                            src_rate = o.src_rate,
                            sample_format = ?o.sample_format,
                            "Recovered input audio stream after stream error"
                        );
                        reopened = Some(o);
                        break;
                    }
                    Err(err) => {
                        tracing::warn!(
                            attempt,
                            %err,
                            "Input audio stream reopen attempt failed"
                        );
                    }
                }
            }
            match reopened {
                Some(o) => {
                    src_channels = o.src_channels;
                    src_rate = o.src_rate;
                    xruns = o.xruns;
                    callback_count = o.callback_count;
                    last_cb_seen = 0;
                    last_cb_progress = Instant::now();
                    resampler = LinearResampler::new(
                        target_channels,
                        src_rate,
                        CANONICAL_AUDIO_SAMPLE_RATE_HZ,
                    )
                    .ok();
                    raw_scratch.resize(((src_rate as usize / 100).max(64)) * src_channels, 0.0);
                    consumer = o.consumer;
                    stream = Some(o.stream);
                }
                None => {
                    tracing::warn!(
                        "Input audio stream could not recover; exiting mic capture thread"
                    );
                    break;
                }
            }
        }

        let popped = pop_frame_aligned_samples(&mut consumer, &mut raw_scratch, src_channels);

        if popped > 0 {
            if src_rate == CANONICAL_AUDIO_SAMPLE_RATE_HZ && src_channels == target_channels.count()
            {
                accum_48k.extend_from_slice(&raw_scratch[..popped]);
            } else if src_channels == 2 && target_channels == AudioChannels::Mono {
                // Smart single-sided stereo→mono fold avoids -6 dB drop on L-only or R-only mics.
                let folded = mic_dsp.fold_stereo_to_mono(&raw_scratch[..popped]);
                if src_rate == CANONICAL_AUDIO_SAMPLE_RATE_HZ {
                    accum_48k.extend_from_slice(folded);
                } else if let Some(r) = resampler.as_mut() {
                    match r.process(folded) {
                        Ok(resampled) => accum_48k.extend_from_slice(&resampled),
                        Err(_) => accum_48k.extend_from_slice(folded),
                    }
                } else {
                    accum_48k.extend_from_slice(folded);
                }
            } else if let Ok(ch_converted) =
                convert_interleaved_channels(&raw_scratch[..popped], src_channels, target_channels)
            {
                let resampled = if src_rate == CANONICAL_AUDIO_SAMPLE_RATE_HZ {
                    ch_converted
                } else if let Some(r) = resampler.as_mut() {
                    r.process(&ch_converted).unwrap_or(ch_converted)
                } else {
                    ch_converted
                };
                accum_48k.extend_from_slice(&resampled);
            }

            while accum_48k.len() >= chunk_len {
                if let Some(new_rev) = aec_reverse_ref.take_if_changed(&mut seen_rev_gen) {
                    mic_dsp.set_aec_reverse_rx(new_rev);
                    delay_estimator.reset();
                }
                let ring_ms = (consumer.slots() / src_channels.max(1)) as f32 * 1_000.0
                    / src_rate.max(1) as f32;
                let accum_ms = (accum_48k.len() / target_channels.count().max(1)) as f32 * 1_000.0
                    / CANONICAL_AUDIO_SAMPLE_RATE_HZ as f32;
                let estimated_delay_ms = delay_estimator.update(
                    delay_metrics.playback_period_ms(),
                    delay_metrics.capture_period_ms(),
                    ring_ms + accum_ms,
                );
                mic_dsp.set_aec_delay_ms(estimated_delay_ms);

                let mut pkt: Vec<f32> = accum_48k.drain(..chunk_len).collect();
                let (mic_gain, ns_enabled, aec_enabled, mic_testing_active) =
                    read_mic_dsp_settings(&selection);
                let vad_prob = mic_dsp.process_chunk_in_place(
                    &mut pkt,
                    mic_gain,
                    ns_enabled,
                    aec_enabled,
                    mic_testing_active,
                );
                if !logged_first_frame || last_telemetry.elapsed() >= AUDIO_STAGE_TELEMETRY_INTERVAL
                {
                    let lvl = ratrix_media::compute_audio_level(&pkt);
                    if !logged_first_frame {
                        tracing::info!(
                            sample_rate_hz = src_rate,
                            channels = src_channels,
                            mic_gain,
                            noise_suppression_enabled = ns_enabled,
                            aec_enabled,
                            aec_delay_ms = estimated_delay_ms,
                            rms_dbfs = lvl.rms_dbfs,
                            peak_dbfs = lvl.peak_dbfs,
                            "First raw microphone frame captured"
                        );
                        logged_first_frame = true;
                    } else {
                        tracing::debug!(
                            rms_dbfs = lvl.rms_dbfs,
                            peak_dbfs = lvl.peak_dbfs,
                            mic_gain,
                            noise_suppression_enabled = ns_enabled,
                            aec_enabled,
                            aec_delay_ms = estimated_delay_ms,
                            xruns = xruns.load(Ordering::Relaxed),
                            callbacks = callback_count.load(Ordering::Relaxed),
                            "Audio mic stage telemetry"
                        );
                    }
                    last_telemetry = Instant::now();
                }
                if let Ok(frame) = RawAudioFrame::new_48khz(target_channels, pkt, ts_us) {
                    let frame = frame.with_vad_prob(vad_prob);
                    ts_us = ts_us.saturating_add(frame.duration_us());
                    if tx.send_drop_oldest(frame).is_err() {
                        break;
                    }
                }
            }
        } else {
            mic_worker_wait(
                &mic_worker_parked,
                || {
                    consumer.slots() >= src_channels
                        || stop_flag.load(Ordering::Acquire)
                        || stream_errored.load(Ordering::Acquire)
                },
                MIC_IDLE_WAIT,
            );
        }
    }

    if let Some(rev) = mic_dsp.take_aec_reverse_rx() {
        aec_reverse_ref.return_if_unchanged(seen_rev_gen, rev);
    }
    drop(stream.take());
}

#[allow(clippy::too_many_arguments)]
fn run_playback_thread(
    rx: FrameReceiver<RawAudioFrame>,
    selection: Arc<Mutex<AudioDeviceSelection>>,
    aec_playback_bus: Arc<AecPlaybackBusSlot>,
    delay_metrics: Arc<AecDelayMetrics>,
    stop_flag: Arc<AtomicBool>,
    output_muted: Arc<AtomicBool>,
    callback_count: Arc<AtomicU64>,
    has_active_cues: Arc<AtomicBool>,
    cue_mixer: Option<LocalCueMixer>,
    init_tx: flume::Sender<Result<(), String>>,
) {
    #[cfg_attr(target_os = "windows", allow(unused_mut))]
    let mut held_cue_mixer = cue_mixer;
    #[cfg(target_os = "linux")]
    {
        if run_playback_thread_pipewire(
            &rx,
            Arc::clone(&selection),
            Arc::clone(&aec_playback_bus),
            Arc::clone(&delay_metrics),
            &stop_flag,
            &output_muted,
            &callback_count,
            &has_active_cues,
            &mut held_cue_mixer,
            &init_tx,
        ) {
            return;
        }
    }
    run_playback_thread_cpal(
        rx,
        selection,
        aec_playback_bus,
        delay_metrics,
        stop_flag,
        output_muted,
        callback_count,
        has_active_cues,
        held_cue_mixer,
        init_tx,
    );
}

#[cfg(target_os = "linux")]
#[allow(clippy::too_many_arguments)]
fn run_playback_thread_pipewire(
    rx: &FrameReceiver<RawAudioFrame>,
    selection: Arc<Mutex<AudioDeviceSelection>>,
    aec_playback_bus: Arc<AecPlaybackBusSlot>,
    delay_metrics: Arc<AecDelayMetrics>,
    stop_flag: &Arc<AtomicBool>,
    output_muted: &Arc<AtomicBool>,
    callback_count: &Arc<AtomicU64>,
    has_active_cues: &Arc<AtomicBool>,
    cue_mixer: &mut Option<LocalCueMixer>,
    init_tx: &flume::Sender<Result<(), String>>,
) -> bool {
    let dst_layout = AudioChannels::Stereo;
    let dst_channels = dst_layout.count();
    let cap = aligned_ring_samples(
        CANONICAL_AUDIO_SAMPLE_RATE_HZ,
        dst_channels,
        RING_CAPACITY_MS,
    );
    let max_queued_samples = aligned_ring_samples(
        CANONICAL_AUDIO_SAMPLE_RATE_HZ,
        dst_channels,
        PLAYBACK_MAX_QUEUED_MS,
    )
    .min(cap);
    let (mut producer, consumer) = rtrb::RingBuffer::<f32>::new(cap);
    let (bus_gen, reverse_bus) = aec_playback_bus.take();
    let (ret_prod, mut ret_cons) = rtrb::RingBuffer::<PlaybackReverseBus>::new(2);
    let (cue_ret_prod, mut cue_ret_cons) = rtrb::RingBuffer::<LocalCueMixer>::new(2);
    let underruns = Arc::new(AtomicU64::new(0));
    let mut reader = PlaybackRingReader::with_counters_and_cues(
        consumer,
        CANONICAL_AUDIO_SAMPLE_RATE_HZ,
        dst_channels,
        Arc::clone(output_muted),
        Arc::clone(&underruns),
        Arc::clone(callback_count),
        Arc::clone(has_active_cues),
        delay_metrics,
        reverse_bus,
        Some(ret_prod),
        cue_mixer.take(),
        Some(cue_ret_prod),
    );
    let resolver = build_pw_target_resolver(selection, AudioDeviceDirection::Output);

    let fill_pcm = Box::new(move |dst: &mut [f32]| {
        let _ = reader.fill_output(dst);
    });

    let mut pw_handle = match ratrix_media::linux::start_pipewire_audio_output(
        ratrix_media::linux::PwAudioRole::VoiceOutput,
        dst_layout,
        resolver,
        fill_pcm,
    ) {
        Ok(h) => {
            NATIVE_PW_AUDIO_ACTIVE.store(true, Ordering::Release);
            h
        }
        Err(ratrix_media::linux::PwAudioOpenError::DaemonUnavailable(err)) => {
            if let Ok(bus) = ret_cons.pop() {
                aec_playback_bus.return_if_unchanged(bus_gen, bus);
            }
            if let Ok(mixer) = cue_ret_cons.pop() {
                *cue_mixer = Some(mixer);
            }
            tracing::warn!(
                %err,
                "PipeWire daemon unavailable; falling back to cpal ALSA for playback output"
            );
            NATIVE_PW_AUDIO_ACTIVE.store(false, Ordering::Release);
            return false;
        }
        Err(ratrix_media::linux::PwAudioOpenError::DeviceError(err)) => {
            if let Ok(bus) = ret_cons.pop() {
                aec_playback_bus.return_if_unchanged(bus_gen, bus);
            }
            if let Ok(mixer) = cue_ret_cons.pop() {
                *cue_mixer = Some(mixer);
            }
            let _ = init_tx.send(Err(err));
            return true;
        }
    };

    let _ = init_tx.send(Ok(()));

    let mut last_telemetry = Instant::now();
    let mut frames_received_in_window = 0u64;
    while !stop_flag.load(Ordering::Acquire) && pw_handle.is_alive() {
        let first_frame = match rx.recv_timeout(PLAYBACK_IDLE_WAIT) {
            Ok(frame) => Some(frame),
            Err(RecvTimeoutError::Timeout) => None,
            Err(RecvTimeoutError::Disconnected) => break,
        };
        if let Some(frame) = first_frame {
            let mut next = Some(frame);
            loop {
                let frame = match next.take() {
                    Some(f) => f,
                    None => match rx.try_recv() {
                        Ok(f) => f,
                        Err(
                            ratrix_media::TryRecvError::Disconnected
                            | ratrix_media::TryRecvError::Empty,
                        ) => break,
                    },
                };
                frames_received_in_window = frames_received_in_window.saturating_add(1);
                if output_muted.load(Ordering::Acquire) {
                    continue;
                }
                let src_ch = frame.channels().count();
                let layout_samples = if src_ch == dst_channels {
                    frame.into_samples()
                } else {
                    match convert_interleaved_channels(frame.samples(), src_ch, dst_layout) {
                        Ok(v) => v,
                        Err(_) => continue,
                    }
                };
                let _ = push_frame_aligned_samples(
                    &mut producer,
                    &layout_samples,
                    dst_channels,
                    max_queued_samples,
                );
            }
        }
        if last_telemetry.elapsed() >= AUDIO_STAGE_TELEMETRY_INTERVAL {
            tracing::debug!(
                backend = "pipewire",
                output_muted = output_muted.load(Ordering::Acquire),
                underruns = underruns.load(Ordering::Relaxed),
                callbacks = callback_count.load(Ordering::Relaxed),
                frames_rx = frames_received_in_window,
                "Audio playback stage telemetry"
            );
            last_telemetry = Instant::now();
            frames_received_in_window = 0;
        }
    }

    pw_handle.stop_blocking();
    if let Ok(bus) = ret_cons.pop() {
        aec_playback_bus.return_if_unchanged(bus_gen, bus);
    }
    true
}

#[allow(clippy::too_many_arguments)]
fn run_playback_thread_cpal(
    rx: FrameReceiver<RawAudioFrame>,
    selection: Arc<Mutex<AudioDeviceSelection>>,
    aec_playback_bus: Arc<AecPlaybackBusSlot>,
    delay_metrics: Arc<AecDelayMetrics>,
    stop_flag: Arc<AtomicBool>,
    output_muted: Arc<AtomicBool>,
    callback_count: Arc<AtomicU64>,
    has_active_cues: Arc<AtomicBool>,
    mut held_cue_mixer: Option<LocalCueMixer>,
    init_tx: flume::Sender<Result<(), String>>,
) {
    let host = cpal::default_host();
    let stream_errored = Arc::new(AtomicBool::new(false));
    let (bus_gen, mut held_reverse_bus) = aec_playback_bus.take();

    let initial_output = read_selected_output(&selection);
    let opened = match open_output_stream_with_fallback(
        &host,
        initial_output.as_deref(),
        &output_muted,
        &stream_errored,
        &callback_count,
        &has_active_cues,
        &delay_metrics,
        &mut held_reverse_bus,
        &mut held_cue_mixer,
    ) {
        Ok(o) => o,
        Err(msg) => {
            if let Some(bus) = held_reverse_bus.take() {
                aec_playback_bus.return_if_unchanged(bus_gen, bus);
            }
            let _ = init_tx.send(Err(msg));
            return;
        }
    };
    let _ = init_tx.send(Ok(()));

    let mut stream = Some(opened.stream);
    let mut producer = opened.producer;
    let mut dst_channels_usize = opened.dst_channels;
    let mut dst_rate = opened.dst_rate;
    let mut max_queued_samples = opened.max_queued_samples;
    let mut underruns = opened.underruns;
    let mut xruns = opened.xruns;
    let mut reverse_bus_return = opened.reverse_bus_return;
    let mut cue_mixer_return = opened.cue_mixer_return;
    let mut last_cb_seen = callback_count.load(Ordering::Relaxed);
    let mut last_cb_progress = Instant::now();
    let mut last_telemetry = Instant::now();
    let mut last_playback_level = ratrix_media::AudioLevel {
        rms: 0.0,
        peak: 0.0,
        rms_dbfs: ratrix_media::SILENCE_DBFS,
        peak_dbfs: ratrix_media::SILENCE_DBFS,
    };
    let mut frames_received_in_window = 0u64;
    let mut dst_layout = if dst_channels_usize == 1 {
        AudioChannels::Mono
    } else {
        AudioChannels::Stereo
    };
    let mut resampler =
        LinearResampler::new(dst_layout, CANONICAL_AUDIO_SAMPLE_RATE_HZ, dst_rate).ok();
    let mut expand_scratch = Vec::<f32>::new();

    while !stop_flag.load(Ordering::Acquire) {
        let cb_now = callback_count.load(Ordering::Relaxed);
        if cb_now != last_cb_seen {
            last_cb_seen = cb_now;
            last_cb_progress = Instant::now();
        } else if frames_received_in_window > 0
            && last_cb_progress.elapsed() >= CALLBACK_STALL_TIMEOUT
        {
            tracing::warn!(
                callbacks = cb_now,
                stall_ms = last_cb_progress.elapsed().as_millis() as u64,
                "Output audio callback stalled while frames queued; scheduling stream reopen"
            );
            last_cb_progress = Instant::now();
            stream_errored.store(true, Ordering::Release);
        }

        if stream_errored.swap(false, Ordering::AcqRel) {
            drop(stream.take());
            if let Ok(bus) = reverse_bus_return.pop() {
                held_reverse_bus = Some(bus);
            }
            if let Ok(mixer) = cue_mixer_return.pop() {
                held_cue_mixer = Some(mixer);
            }

            let mut reopened = None;
            for attempt in 1..=STREAM_REOPEN_MAX_ATTEMPTS {
                let delay_ms = stream_reopen_backoff_ms(attempt);
                if !sleep_interruptible(&stop_flag, delay_ms) {
                    break;
                }
                let live_output = read_selected_output(&selection);
                match open_output_stream_with_fallback(
                    &host,
                    live_output.as_deref(),
                    &output_muted,
                    &stream_errored,
                    &callback_count,
                    &has_active_cues,
                    &delay_metrics,
                    &mut held_reverse_bus,
                    &mut held_cue_mixer,
                ) {
                    Ok(o) => {
                        tracing::warn!(
                            attempt,
                            requested = ?live_output,
                            dst_channels = o.dst_channels,
                            dst_rate = o.dst_rate,
                            sample_format = ?o.sample_format,
                            "Recovered output audio stream after stream error"
                        );
                        reopened = Some(o);
                        break;
                    }
                    Err(err) => {
                        tracing::warn!(
                            attempt,
                            %err,
                            "Output audio stream reopen attempt failed"
                        );
                    }
                }
            }
            match reopened {
                Some(o) => {
                    dst_channels_usize = o.dst_channels;
                    dst_rate = o.dst_rate;
                    max_queued_samples = o.max_queued_samples;
                    underruns = o.underruns;
                    xruns = o.xruns;
                    reverse_bus_return = o.reverse_bus_return;
                    cue_mixer_return = o.cue_mixer_return;
                    last_cb_seen = callback_count.load(Ordering::Relaxed);
                    last_cb_progress = Instant::now();
                    dst_layout = if dst_channels_usize == 1 {
                        AudioChannels::Mono
                    } else {
                        AudioChannels::Stereo
                    };
                    resampler =
                        LinearResampler::new(dst_layout, CANONICAL_AUDIO_SAMPLE_RATE_HZ, dst_rate)
                            .ok();
                    producer = o.producer;
                    stream = Some(o.stream);
                }
                None => {
                    tracing::warn!(
                        "Output audio stream could not recover; exiting playback thread"
                    );
                    break;
                }
            }
        }

        // Block for the first frame (event-driven, zero polling lag on 10 ms mixer cadence),
        // then drain any additional already-queued frames without blocking.
        let first_frame = match rx.recv_timeout(PLAYBACK_IDLE_WAIT) {
            Ok(frame) => Some(frame),
            Err(RecvTimeoutError::Timeout) => None,
            Err(RecvTimeoutError::Disconnected) => break,
        };
        if let Some(frame) = first_frame {
            let mut next = Some(frame);
            loop {
                let frame = match next.take() {
                    Some(f) => f,
                    None => match rx.try_recv() {
                        Ok(f) => f,
                        Err(ratrix_media::TryRecvError::Disconnected) => break,
                        Err(ratrix_media::TryRecvError::Empty) => break,
                    },
                };
                frames_received_in_window = frames_received_in_window.saturating_add(1);
                if output_muted.load(Ordering::Acquire) {
                    continue;
                }
                let src_ch = frame.channels().count();
                let layout_samples = if src_ch == dst_layout.count() {
                    frame.into_samples()
                } else {
                    match convert_interleaved_channels(frame.samples(), src_ch, dst_layout) {
                        Ok(v) => v,
                        Err(_) => continue,
                    }
                };

                let resampled = if dst_rate == CANONICAL_AUDIO_SAMPLE_RATE_HZ {
                    layout_samples
                } else if let Some(r) = resampler.as_mut() {
                    r.process(&layout_samples).unwrap_or(layout_samples)
                } else {
                    layout_samples
                };

                let lvl = ratrix_media::compute_audio_level(&resampled);
                if lvl.peak >= last_playback_level.peak {
                    last_playback_level = lvl;
                }

                if dst_channels_usize == dst_layout.count() {
                    let _ = push_frame_aligned_samples(
                        &mut producer,
                        &resampled,
                        dst_channels_usize,
                        max_queued_samples,
                    );
                } else {
                    // Expand stereo -> multi-channel (e.g. 5.1/7.1) on L/R using a persistent
                    // scratch buffer so playback never allocates per frame.
                    let frames = resampled.len() / dst_layout.count();
                    let out_len = frames * dst_channels_usize;
                    expand_scratch.clear();
                    expand_scratch.resize(out_len, 0.0);
                    for (idx, chunk) in resampled.chunks_exact(dst_layout.count()).enumerate() {
                        let base = idx * dst_channels_usize;
                        expand_scratch[base] = chunk[0];
                        if dst_channels_usize > 1 && chunk.len() > 1 {
                            expand_scratch[base + 1] = chunk[1];
                        }
                    }
                    let _ = push_frame_aligned_samples(
                        &mut producer,
                        &expand_scratch,
                        dst_channels_usize,
                        max_queued_samples,
                    );
                }
            }
        }

        if last_telemetry.elapsed() >= AUDIO_STAGE_TELEMETRY_INTERVAL {
            tracing::debug!(
                rms_dbfs = last_playback_level.rms_dbfs,
                peak_dbfs = last_playback_level.peak_dbfs,
                output_muted = output_muted.load(Ordering::Acquire),
                underruns = underruns.load(Ordering::Relaxed),
                xruns = xruns.load(Ordering::Relaxed),
                callbacks = callback_count.load(Ordering::Relaxed),
                frames_rx = frames_received_in_window,
                "Audio playback stage telemetry"
            );
            last_telemetry = Instant::now();
            frames_received_in_window = 0;
            last_playback_level = ratrix_media::AudioLevel {
                rms: 0.0,
                peak: 0.0,
                rms_dbfs: ratrix_media::SILENCE_DBFS,
                peak_dbfs: ratrix_media::SILENCE_DBFS,
            };
        }
    }

    drop(stream.take());
    if let Ok(bus) = reverse_bus_return.pop() {
        held_reverse_bus = Some(bus);
    }
    if let Some(bus) = held_reverse_bus.take() {
        aec_playback_bus.return_if_unchanged(bus_gen, bus);
    }
}

#[allow(clippy::too_many_arguments)]
fn build_typed_input_stream(
    device: &cpal::Device,
    config: StreamConfig,
    sample_format: SampleFormat,
    src_rate: u32,
    src_channels: usize,
    producer: rtrb::Producer<f32>,
    stream_errored: Arc<AtomicBool>,
    mic_worker_parked: Arc<AtomicBool>,
    worker_thread: thread::Thread,
    xruns: Arc<AtomicU64>,
    callback_count: Arc<AtomicU64>,
    delay_metrics: Arc<AecDelayMetrics>,
) -> Result<Stream, String> {
    match sample_format {
        SampleFormat::F32 => build_input_for::<f32>(
            device,
            config,
            src_rate,
            src_channels,
            producer,
            stream_errored,
            mic_worker_parked,
            worker_thread,
            xruns,
            callback_count,
            delay_metrics,
        ),
        SampleFormat::I16 => build_input_for::<i16>(
            device,
            config,
            src_rate,
            src_channels,
            producer,
            stream_errored,
            mic_worker_parked,
            worker_thread,
            xruns,
            callback_count,
            delay_metrics,
        ),
        SampleFormat::I32 => build_input_for::<i32>(
            device,
            config,
            src_rate,
            src_channels,
            producer,
            stream_errored,
            mic_worker_parked,
            worker_thread,
            xruns,
            callback_count,
            delay_metrics,
        ),
        SampleFormat::U16 => build_input_for::<u16>(
            device,
            config,
            src_rate,
            src_channels,
            producer,
            stream_errored,
            mic_worker_parked,
            worker_thread,
            xruns,
            callback_count,
            delay_metrics,
        ),
        other => Err(format!("unsupported cpal input sample format: {other:?}")),
    }
}

#[allow(clippy::too_many_arguments)]
fn build_input_for<T>(
    device: &cpal::Device,
    config: StreamConfig,
    src_rate: u32,
    src_channels: usize,
    mut producer: rtrb::Producer<f32>,
    stream_errored: Arc<AtomicBool>,
    mic_worker_parked: Arc<AtomicBool>,
    worker_thread: thread::Thread,
    xruns: Arc<AtomicU64>,
    callback_count: Arc<AtomicU64>,
    delay_metrics: Arc<AecDelayMetrics>,
) -> Result<Stream, String>
where
    T: SizedSample,
    f32: FromSample<T>,
{
    let ch = src_channels.max(1);
    let sustained = Mutex::new(SustainedXrunTracker::default());
    device
        .build_input_stream(
            config,
            move |data: &[T], _info| {
                // Guard 3: Zero heap allocation, zero mutexes (wait-free SPSC ring buffer).
                callback_count.fetch_add(1, Ordering::Relaxed);
                let aligned = (data.len() / ch) * ch;
                delay_metrics.record_capture_period(aligned / ch, src_rate);
                let to_write = ((aligned.min(producer.slots())) / ch) * ch;
                if to_write == 0 {
                    return;
                }
                if let Ok(mut chunk) = producer.write_chunk(to_write) {
                    let (first, second) = chunk.as_mut_slices();
                    let n1 = first.len();
                    for (dst, &src) in first.iter_mut().zip(data[..n1].iter()) {
                        *dst = src.to_sample::<f32>();
                    }
                    for (dst, &src) in second.iter_mut().zip(data[n1..to_write].iter()) {
                        *dst = src.to_sample::<f32>();
                    }
                    chunk.commit_all();
                    signal_mic_worker(&mic_worker_parked, &worker_thread);
                }
            },
            move |err| {
                if flag_stream_error_on_fatal_or_sustained_xrun(
                    err.kind(),
                    "input",
                    &xruns,
                    &sustained,
                    &stream_errored,
                    Instant::now(),
                ) {
                    tracing::warn!(
                        ?err,
                        "cpal input audio stream error; scheduling live-selection reopen"
                    );
                }
            },
            None,
        )
        .map_err(|e| format!("build_input_stream failed: {e}"))
}

fn build_typed_output_stream(
    device: &cpal::Device,
    config: StreamConfig,
    sample_format: SampleFormat,
    reader: PlaybackRingReader,
    stream_errored: Arc<AtomicBool>,
    xruns: Arc<AtomicU64>,
) -> Result<Stream, String> {
    match sample_format {
        SampleFormat::F32 => build_output_for::<f32>(device, config, reader, stream_errored, xruns),
        SampleFormat::I16 => build_output_for::<i16>(device, config, reader, stream_errored, xruns),
        SampleFormat::I32 => build_output_for::<i32>(device, config, reader, stream_errored, xruns),
        SampleFormat::U16 => build_output_for::<u16>(device, config, reader, stream_errored, xruns),
        other => Err(format!("unsupported cpal output sample format: {other:?}")),
    }
}

fn build_output_for<T>(
    device: &cpal::Device,
    config: StreamConfig,
    mut reader: PlaybackRingReader,
    stream_errored: Arc<AtomicBool>,
    xruns: Arc<AtomicU64>,
) -> Result<Stream, String>
where
    T: SizedSample + FromSample<f32>,
{
    let sustained = Mutex::new(SustainedXrunTracker::default());
    device
        .build_output_stream(
            config,
            move |data: &mut [T], _info| {
                // Guard 3: Zero heap allocation, zero mutexes (wait-free SPSC ring buffer).
                // `fill_output` enforces `output_muted` internally and still feeds silence (+
                // optional soundboard tap) to the post-ring AEC3 reverse bus at exact DAC phase.
                let _ = reader.fill_output(data);
            },
            move |err| {
                if flag_stream_error_on_fatal_or_sustained_xrun(
                    err.kind(),
                    "output",
                    &xruns,
                    &sustained,
                    &stream_errored,
                    Instant::now(),
                ) {
                    tracing::warn!(
                        ?err,
                        "cpal output audio stream error; scheduling live-selection reopen"
                    );
                }
            },
            None,
        )
        .map_err(|e| format!("build_output_stream failed: {e}"))
}

#[cfg(test)]
mod tests {
    use super::{
        aligned_ring_samples, flag_stream_error_unless_xrun, is_transient_cpal_xrun,
        mic_worker_wait, push_frame_aligned_samples, should_log_xrun, signal_mic_worker,
        stream_reopen_backoff_ms, PlaybackRingReader, PLAYBACK_MAX_QUEUED_MS, RING_CAPACITY_MS,
    };
    use cpal::ErrorKind;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::time::{Duration, Instant};

    #[test]
    fn mic_worker_unpark_wakes_parked_consumer_without_lost_wakeups() {
        let parked = std::sync::Arc::new(AtomicBool::new(false));
        let ready = std::sync::Arc::new(AtomicBool::new(false));
        let stop = std::sync::Arc::new(AtomicBool::new(false));
        let (tx, rx) = std::sync::mpsc::channel::<()>();

        let parked_worker = std::sync::Arc::clone(&parked);
        let ready_worker = std::sync::Arc::clone(&ready);
        let stop_worker = std::sync::Arc::clone(&stop);
        let worker = std::thread::spawn(move || {
            while !stop_worker.load(Ordering::Acquire) {
                if !ready_worker.load(Ordering::Acquire) {
                    mic_worker_wait(
                        &parked_worker,
                        || {
                            ready_worker.load(Ordering::Acquire)
                                || stop_worker.load(Ordering::Acquire)
                        },
                        Duration::from_millis(250),
                    );
                } else {
                    let _ = tx.send(());
                    ready_worker.store(false, Ordering::Release);
                    if stop_worker.load(Ordering::Acquire) {
                        break;
                    }
                    // Return to idle; next producer signal must wake us.
                }
            }
        });
        let thread_handle = worker.thread().clone();

        // Wait until the worker is parked, then signal like the cpal callback would.
        let deadline = Instant::now() + Duration::from_secs(2);
        while !parked.load(Ordering::Acquire) && Instant::now() < deadline {
            std::thread::yield_now();
        }
        ready.store(true, Ordering::Release);
        signal_mic_worker(&parked, &thread_handle);
        rx.recv_timeout(Duration::from_secs(2))
            .expect("unparked worker must observe ready flag");

        // Clean shutdown while parked: stop flag is visible after the bounded idle wait.
        stop.store(true, Ordering::Release);
        signal_mic_worker(&parked, &thread_handle);
        let join_deadline = Instant::now() + Duration::from_secs(2);
        while !worker.is_finished() && Instant::now() < join_deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        worker.join().expect("mic worker thread must exit cleanly");
    }

    #[test]
    fn xrun_is_transient_and_does_not_schedule_stream_recovery() {
        assert!(is_transient_cpal_xrun(ErrorKind::Xrun));
        for direction in ["input", "output", "soundboard-output"] {
            let xruns = AtomicU64::new(0);
            let stream_errored = AtomicBool::new(false);
            for _ in 0..689 {
                assert!(!flag_stream_error_unless_xrun(
                    ErrorKind::Xrun,
                    direction,
                    &xruns,
                    &stream_errored,
                ));
            }
            assert!(!stream_errored.load(Ordering::Acquire));
            assert_eq!(xruns.load(Ordering::Relaxed), 689);
        }
    }

    #[test]
    fn fatal_cpal_error_kinds_schedule_stream_recovery() {
        for kind in [
            ErrorKind::DeviceBusy,
            ErrorKind::DeviceChanged,
            ErrorKind::DeviceNotAvailable,
            ErrorKind::HostUnavailable,
            ErrorKind::InvalidInput,
            ErrorKind::PermissionDenied,
            ErrorKind::RealtimeDenied,
            ErrorKind::ResourceExhausted,
            ErrorKind::StreamInvalidated,
            ErrorKind::UnsupportedConfig,
            ErrorKind::UnsupportedOperation,
            ErrorKind::BackendError,
            ErrorKind::Other,
        ] {
            assert!(!is_transient_cpal_xrun(kind), "{kind:?}");
            let xruns = AtomicU64::new(0);
            let stream_errored = AtomicBool::new(false);
            assert!(
                flag_stream_error_unless_xrun(kind, "input", &xruns, &stream_errored),
                "{kind:?}"
            );
            assert!(stream_errored.load(Ordering::Acquire), "{kind:?}");
            assert_eq!(xruns.load(Ordering::Relaxed), 0, "{kind:?}");
        }
    }

    #[test]
    fn xrun_log_rate_limit_fires_on_first_and_every_hundredth() {
        assert!(should_log_xrun(1));
        for count in 2..=99 {
            assert!(!should_log_xrun(count), "count {count}");
        }
        assert!(should_log_xrun(100));
        for count in 101..=199 {
            assert!(!should_log_xrun(count), "count {count}");
        }
        assert!(should_log_xrun(200));
        assert!(should_log_xrun(600));
        assert!(!should_log_xrun(689));
    }

    #[test]
    fn stream_reopen_backoff_is_monotonic_and_bounded() {
        let seq: Vec<u64> = (1..=8).map(stream_reopen_backoff_ms).collect();
        assert_eq!(seq, vec![150, 300, 600, 1_200, 1_500, 1_500, 1_500, 1_500]);
    }

    #[test]
    fn playback_ring_reader_primes_cleanly_and_preserves_stereo_across_1024_frame_periods() {
        let sample_rate = 48_000u32;
        let channels = 2usize;
        let cap = aligned_ring_samples(sample_rate, channels, RING_CAPACITY_MS);
        let max_q = aligned_ring_samples(sample_rate, channels, PLAYBACK_MAX_QUEUED_MS);
        let (mut prod, cons) = rtrb::RingBuffer::<f32>::new(cap);
        let mut reader = PlaybackRingReader::new(cons, sample_rate, channels);

        // Generate 8 consecutive 10 ms stereo frames (480 frames = 960 samples each) of a clean
        // 440 Hz sine on L and inverted phase on R so any L/R swap or zero-drop is caught immediately.
        let mut expected_stream = Vec::<f32>::new();
        for chunk_idx in 0..8 {
            let mut chunk = Vec::with_capacity(960);
            for i in 0..480 {
                let n = chunk_idx * 480 + i;
                let s = (2.0 * std::f32::consts::PI * 440.0 * (n as f32 / 48_000.0)).sin() * 0.5;
                chunk.push(s);
                chunk.push(-s);
            }
            expected_stream.extend_from_slice(&chunk);
            let pushed = push_frame_aligned_samples(&mut prod, &chunk, channels, max_q);
            assert_eq!(pushed, 960);
        }

        // Pull 3 consecutive 1024-frame (2048-sample) PipeWire/ALSA periods.
        let mut observed = Vec::<f32>::new();
        for _ in 0..3 {
            let mut out = vec![0.0_f32; 1024 * channels];
            let written = reader.fill_output(&mut out);
            assert_eq!(written, 1024 * channels);
            observed.extend_from_slice(&out);
        }

        assert_eq!(observed.len(), 3 * 2048);
        for (idx, (&actual, &exp)) in observed.iter().zip(expected_stream.iter()).enumerate() {
            assert!(
                (actual - exp).abs() < 1e-6,
                "sample mismatch at index {idx}: actual={actual} expected={exp}"
            );
        }
    }

    #[test]
    fn playback_ring_reader_sanitizes_nan_and_out_of_range_without_i16_wraparound() {
        let (mut prod, cons) = rtrb::RingBuffer::<f32>::new(4096);
        let mut reader = PlaybackRingReader::new(cons, 48_000, 2);
        reader.priming = false;

        let dirty = [1.8_f32, -1.8, f32::NAN, f32::INFINITY, 0.5, -0.5];
        let pushed = push_frame_aligned_samples(&mut prod, &dirty, 2, 4096);
        assert_eq!(pushed, dirty.len());

        let mut out_i16 = vec![0_i16; 6];
        let written = reader.fill_output(&mut out_i16);
        assert_eq!(written, 6);
        assert_eq!(out_i16[0], i16::MAX);
        assert!(out_i16[1] <= -32_767);
        assert_eq!(out_i16[2], 0);
        assert_eq!(out_i16[3], 0);
        assert!(out_i16[4] > 16_000 && out_i16[4] < 16_500);
        assert!(out_i16[5] < -16_000 && out_i16[5] > -16_500);
    }

    #[test]
    fn sustained_xrun_tracker_escalates_in_window_and_resets_after_quiet_gap() {
        use super::{
            flag_stream_error_on_fatal_or_sustained_xrun, read_selected_input,
            read_selected_output, AudioDeviceSelection, SustainedXrunTracker,
            SUSTAINED_XRUN_THRESHOLD,
        };
        use std::sync::Mutex;

        let base = Instant::now();
        let xruns = AtomicU64::new(0);
        let stream_errored = AtomicBool::new(false);
        let sustained = Mutex::new(SustainedXrunTracker::default());

        // Fewer than threshold inside window stays calm.
        for i in 0..(SUSTAINED_XRUN_THRESHOLD - 1) {
            assert!(!flag_stream_error_on_fatal_or_sustained_xrun(
                ErrorKind::Xrun,
                "output",
                &xruns,
                &sustained,
                &stream_errored,
                base + Duration::from_millis(i as u64 * 100),
            ));
        }
        assert!(!stream_errored.load(Ordering::Acquire));

        // Reaching threshold inside window escalates to stream reopen.
        assert!(flag_stream_error_on_fatal_or_sustained_xrun(
            ErrorKind::Xrun,
            "output",
            &xruns,
            &sustained,
            &stream_errored,
            base + Duration::from_millis(1_500),
        ));
        assert!(stream_errored.load(Ordering::Acquire));

        // Quiet gap resets the sliding window.
        stream_errored.store(false, Ordering::Release);
        assert!(!flag_stream_error_on_fatal_or_sustained_xrun(
            ErrorKind::Xrun,
            "output",
            &xruns,
            &sustained,
            &stream_errored,
            base + Duration::from_secs(10),
        ));
        assert!(!stream_errored.load(Ordering::Acquire));

        // Live AudioDeviceSelection reflects runtime updates immediately on reopen.
        let sel = Mutex::new(AudioDeviceSelection::default());
        assert_eq!(read_selected_input(&sel), None);
        assert_eq!(read_selected_output(&sel), None);
        {
            let mut g = sel.lock().unwrap();
            g.input_device = Some("USB Mic".to_owned());
            g.output_device = Some("Headset".to_owned());
        }
        assert_eq!(read_selected_input(&sel).as_deref(), Some("USB Mic"));
        assert_eq!(read_selected_output(&sel).as_deref(), Some("Headset"));
    }

    #[test]
    fn playback_ring_reader_primes_full_large_period_without_underrun_loop() {
        let sample_rate = 48_000u32;
        let channels = 2usize;
        let cap = aligned_ring_samples(sample_rate, channels, RING_CAPACITY_MS);
        let max_q = aligned_ring_samples(sample_rate, channels, PLAYBACK_MAX_QUEUED_MS);
        let (mut prod, cons) = rtrb::RingBuffer::<f32>::new(cap);
        let mut reader = PlaybackRingReader::new(cons, sample_rate, channels);

        // Large 42.67 ms period (2048 frames = 4096 samples) > 30 ms pre-roll (2880 samples).
        // Priming must require `aligned_dst + pre_roll_samples` (4096 + 2880 = 6976 samples) so
        // releasing priming leaves a full 30 ms cushion instead of draining straight to 0.
        let large_period = vec![0.0_f32; 2048 * channels];
        assert_eq!(
            push_frame_aligned_samples(&mut prod, &vec![0.25_f32; 4512], channels, max_q),
            4512
        );
        let mut out = large_period.clone();
        assert_eq!(
            reader.fill_output(&mut out),
            0,
            "must stay priming until full 2048-frame period + 30 ms cushion is queued"
        );
        assert!(reader.priming);

        // Top up to 6976 samples (2048 + 1440 frames): releases priming and leaves 2880 samples.
        let needed = (4096 + 2880) - 4512;
        assert_eq!(
            push_frame_aligned_samples(&mut prod, &vec![0.25_f32; needed], channels, max_q),
            needed
        );
        assert_eq!(reader.fill_output(&mut out), 4096);
        assert!(!reader.priming);
        assert_eq!(reader.underruns.load(Ordering::Relaxed), 0);
        assert_eq!(
            reader.consumer.slots(),
            2880,
            "full 30 ms cushion must remain after releasing 2048-frame priming"
        );

        // Steady-state 2048-frame callbacks paced by 10 ms (480-frame) mixer ticks never underrun.
        // 4 ticks = 1920 frames (< 2048), absorbed cleanly by the 1440-frame cushion; 5th tick
        // restores the cushion above 2048.
        for cycle in 0..4 {
            let ticks = if cycle % 2 == 0 { 4 } else { 5 };
            for _ in 0..ticks {
                assert_eq!(
                    push_frame_aligned_samples(&mut prod, &vec![0.25_f32; 960], channels, max_q),
                    960
                );
            }
            assert_eq!(reader.fill_output(&mut out), 4096);
            assert!(!reader.priming);
        }
        assert_eq!(reader.underruns.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn post_ring_reverse_bus_respects_output_mute_sums_soundboard_and_handles_2048_bursts() {
        use super::{
            pop_reverse_ref_samples, push_reverse_ref_chunk, AecDelayMetrics, PlaybackReverseBus,
            AEC_REVERSE_RING_CAPACITY_SAMPLES, SOUNDBOARD_TAP_MAX_LAG_SAMPLES,
        };
        use std::sync::Arc;

        let sample_rate = 48_000u32;
        let channels = 2usize;
        let cap = aligned_ring_samples(sample_rate, channels, RING_CAPACITY_MS);
        let max_q = aligned_ring_samples(sample_rate, channels, PLAYBACK_MAX_QUEUED_MS);
        let (mut pb_prod, pb_cons) = rtrb::RingBuffer::<f32>::new(cap);
        let (rev_prod, mut rev_cons) =
            rtrb::RingBuffer::<f32>::new(AEC_REVERSE_RING_CAPACITY_SAMPLES);
        let (mut sb_prod, sb_cons) =
            rtrb::RingBuffer::<f32>::new(AEC_REVERSE_RING_CAPACITY_SAMPLES);
        let (ret_prod, mut ret_cons) = rtrb::RingBuffer::<PlaybackReverseBus>::new(2);

        let output_muted = Arc::new(AtomicBool::new(false));
        let delay_metrics = Arc::new(AecDelayMetrics::default());
        let mut reader = PlaybackRingReader::with_counters(
            pb_cons,
            sample_rate,
            channels,
            Arc::clone(&output_muted),
            Arc::new(AtomicU64::new(0)),
            Arc::new(AtomicU64::new(0)),
            Arc::clone(&delay_metrics),
            Some(PlaybackReverseBus::new(rev_prod, Some(sb_cons))),
            Some(ret_prod),
        );

        // 1. output_muted == true clears queued playback and pushes exact silence into AEC reverse.
        assert_eq!(
            push_frame_aligned_samples(&mut pb_prod, &vec![0.6_f32; 8192], channels, max_q),
            8192
        );
        output_muted.store(true, Ordering::Release);
        let mut out_1024 = vec![0.9_f32; 1024 * channels];
        assert_eq!(reader.fill_output(&mut out_1024), 0);
        assert!(out_1024.iter().all(|&s| s == 0.0));
        let mut rev_1024 = vec![0.5_f32; 1024];
        assert_eq!(pop_reverse_ref_samples(&mut rev_cons, &mut rev_1024), 1024);
        assert!(
            rev_1024.iter().all(|&s| s == 0.0),
            "muted output must push silence into AEC reverse reference"
        );
        let pb_ms_1024 = delay_metrics.playback_period_ms().expect("period recorded");
        assert!((pb_ms_1024 - (1024.0 * 1000.0 / 48_000.0)).abs() < 0.05);

        // 2. Unmute and render a 1024-frame burst summed with a 1024-sample soundboard burst
        //    (including NaN sanitization and +1.0 clamping).
        output_muted.store(false, Ordering::Release);
        let mut stereo_pb = Vec::with_capacity(8192 * channels);
        for _ in 0..8192 {
            stereo_pb.push(0.5);
            stereo_pb.push(0.3); // mono fold = 0.4
        }
        assert_eq!(
            push_frame_aligned_samples(&mut pb_prod, &stereo_pb, channels, max_q),
            stereo_pb.len().min(max_q)
        );
        let mut sb_1024 = vec![0.3_f32; 1024];
        sb_1024[10] = f32::NAN;
        sb_1024[20] = 0.9;
        assert_eq!(push_reverse_ref_chunk(&mut sb_prod, &sb_1024), 1024);

        assert_eq!(reader.fill_output(&mut out_1024), 1024 * channels);
        assert_eq!(pop_reverse_ref_samples(&mut rev_cons, &mut rev_1024), 1024);
        assert!((rev_1024[0] - 0.7).abs() < 1e-6);
        assert!((rev_1024[10] - 0.4).abs() < 1e-6);
        assert_eq!(rev_1024[20], 1.0);
        assert!((rev_1024[1023] - 0.7).abs() < 1e-6);

        // 3. 2048-frame burst with excess soundboard backlog (> 80 ms) drains stale soundboard
        //    lag first and sums the newest 2048 samples cleanly at exact DAC-callback length.
        let stale_sb = vec![0.1_f32; SOUNDBOARD_TAP_MAX_LAG_SAMPLES];
        let fresh_sb = vec![0.25_f32; 2048];
        assert_eq!(
            push_reverse_ref_chunk(&mut sb_prod, &stale_sb),
            stale_sb.len()
        );
        assert_eq!(
            push_reverse_ref_chunk(&mut sb_prod, &fresh_sb),
            fresh_sb.len()
        );

        let mut out_2048 = vec![0.0_f32; 2048 * channels];
        assert_eq!(reader.fill_output(&mut out_2048), 2048 * channels);
        let mut rev_2048 = vec![0.0_f32; 2048];
        assert_eq!(pop_reverse_ref_samples(&mut rev_cons, &mut rev_2048), 2048);
        assert!(
            (rev_2048[0] - 0.65).abs() < 1e-5 && (rev_2048[2047] - 0.65).abs() < 1e-5,
            "expected newest 2048 soundboard burst (0.4 + 0.25 = 0.65), got first={} last={}",
            rev_2048[0],
            rev_2048[2047]
        );
        let pb_ms_2048 = delay_metrics.playback_period_ms().expect("period recorded");
        assert!((pb_ms_2048 - (2048.0 * 1000.0 / 48_000.0)).abs() < 0.05);

        // Dropping reader returns the reverse bus wait-free for stream reopen recovery.
        drop(reader);
        assert!(ret_cons.pop().is_ok());
    }

    #[test]
    fn aec_delay_estimator_falls_back_tracks_smoothly_and_clamps() {
        use super::{AecDelayEstimator, DEFAULT_AEC_STREAM_DELAY_MS, MAX_AEC_STREAM_DELAY_MS};

        let mut est = AecDelayEstimator::default();
        // Before any callback reports, gracefully fall back to 60 ms.
        assert_eq!(est.current_delay_ms(), DEFAULT_AEC_STREAM_DELAY_MS);
        assert_eq!(est.update(None, None, 15.0), DEFAULT_AEC_STREAM_DELAY_MS);

        // First real measurement (480-frame 10 ms periods + 10 ms queue + 20 ms base = 50 ms).
        let d0 = est.update(Some(10.0), Some(10.0), 10.0);
        assert_eq!(d0, 50);

        // Jump to 2048-frame (~42.67 ms) periods + 20 ms queue (target ~125.3 ms): EMA tracks
        // smoothly rather than jumping instantaneously on a single frame.
        let d1 = est.update(Some(42.67), Some(42.67), 20.0);
        assert!(d1 > d0 && d1 < 125, "expected smooth EMA step, got {d1}");
        let mut converged = d1;
        for _ in 0..80 {
            converged = est.update(Some(42.67), Some(42.67), 20.0);
        }
        assert!(
            (124..=126).contains(&converged),
            "expected convergence near 125 ms, got {converged}"
        );

        // Extreme values clamp cleanly to [0, 500] ms; NaN/negative inputs sanitize safely.
        let mut clamped = converged;
        for _ in 0..100 {
            clamped = est.update(Some(800.0), Some(800.0), 400.0);
        }
        assert_eq!(clamped, MAX_AEC_STREAM_DELAY_MS);

        let mut zero_est = AecDelayEstimator::new(1.0, 0.0);
        assert_eq!(zero_est.update(Some(-50.0), Some(f32::NAN), -10.0), 0);

        // Reset restores the 60 ms fallback until callbacks report again.
        est.reset();
        assert_eq!(est.current_delay_ms(), DEFAULT_AEC_STREAM_DELAY_MS);
    }

    #[test]
    fn pipewire_smart_stereo_to_mono_preserves_0db_for_left_right_and_duplicated_mono() {
        use super::{
            append_pipewire_mic_capture_samples, pipewire_mic_capture_channels, MicDspProcessor,
        };
        use ratrix_media::AudioChannels;

        assert_eq!(
            pipewire_mic_capture_channels(AudioChannels::Mono),
            AudioChannels::Stereo
        );

        fn run_case(make_pair: impl Fn(usize) -> (f32, f32)) -> f32 {
            let mut dsp = MicDspProcessor::new();
            let mut accum = Vec::new();
            let mut last_rms = 0.0_f32;
            for chunk_idx in 0..16 {
                let mut stereo = Vec::with_capacity(480 * 2);
                for i in 0..480 {
                    let (l, r) = make_pair(chunk_idx * 480 + i);
                    stereo.push(l);
                    stereo.push(r);
                }
                accum.clear();
                append_pipewire_mic_capture_samples(
                    &mut dsp,
                    &stereo,
                    AudioChannels::Stereo,
                    AudioChannels::Mono,
                    &mut accum,
                );
                assert_eq!(accum.len(), 480);
                last_rms = ratrix_media::compute_audio_level(&accum).rms;
            }
            last_rms
        }

        let sine = |n: usize| -> f32 {
            0.5 * (2.0 * std::f32::consts::PI * 1_000.0 * (n as f32) / 48_000.0).sin()
        };
        let expected_rms = 0.5 / std::f32::consts::SQRT_2; // ~0.35355 (0 dB reference)

        let left_only_rms = run_case(|n| (sine(n), 0.0));
        let right_only_rms = run_case(|n| (0.0, sine(n)));
        let dup_mono_rms = run_case(|n| {
            let s = sine(n);
            (s, s)
        });

        assert!(
            (left_only_rms - expected_rms).abs() < 0.01,
            "L-only USB interface must yield 0 dB (~{expected_rms:.4}), got {left_only_rms:.4}"
        );
        assert!(
            (right_only_rms - expected_rms).abs() < 0.01,
            "R-only USB interface must yield 0 dB (~{expected_rms:.4}), got {right_only_rms:.4}"
        );
        assert!(
            (dup_mono_rms - expected_rms).abs() < 0.01,
            "Duplicated mono mic must yield 0 dB (~{expected_rms:.4}), got {dup_mono_rms:.4}"
        );
    }

    #[test]
    fn mic_input_gain_validation_clamps_and_sanitizes() {
        use super::{validate_mic_input_gain, MIC_INPUT_GAIN_MAX, MIC_INPUT_GAIN_MIN};
        assert_eq!(validate_mic_input_gain(f32::NAN), 1.0);
        assert_eq!(validate_mic_input_gain(f32::INFINITY), 1.0);
        assert_eq!(validate_mic_input_gain(0.05), MIC_INPUT_GAIN_MIN);
        assert_eq!(validate_mic_input_gain(10.0), MIC_INPUT_GAIN_MAX);
        assert_eq!(validate_mic_input_gain(2.5), 2.5);
    }

    #[test]
    fn nnnoiseless_480_frame_denoiser_handles_silence_noise_peaks_and_bypass() {
        let mut dsp = super::MicDspProcessor::new();
        let n = nnnoiseless::DenoiseState::FRAME_SIZE;
        assert_eq!(n, 480);

        // 1. Silence stays near silence with zero NaNs.
        let mut silence = vec![0.0_f32; n];
        dsp.process_chunk_in_place(&mut silence, 1.0, true, false, false);
        assert!(silence.iter().all(|s| s.is_finite() && s.abs() < 1e-3));

        // 2. Synthetic steady white noise is attenuated by RNNoise once warmed up.
        let mut state = 0x1234_5678u32;
        let mut next_noise = || {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            ((state as f32 / u32::MAX as f32) * 2.0 - 1.0) * 0.25
        };
        let mut raw_rms_last = 0.0_f32;
        let mut out_rms_last = 0.0_f32;
        for _ in 0..20 {
            let mut buf: Vec<f32> = (0..n).map(|_| next_noise()).collect();
            raw_rms_last = ratrix_media::compute_audio_level(&buf).rms;
            dsp.process_chunk_in_place(&mut buf, 1.0, true, false, false);
            assert!(buf.iter().all(|s| s.is_finite() && s.abs() <= 1.0));
            out_rms_last = ratrix_media::compute_audio_level(&buf).rms;
        }
        assert!(
            out_rms_last < raw_rms_last,
            "expected RNNoise to attenuate steady noise: raw={raw_rms_last} out={out_rms_last}"
        );

        // 3. Peak/NaN inputs remain finite and safely capped at the -3.0 dBFS ear-protection ceiling.
        let mut spikes = vec![2.5_f32; n];
        spikes[0] = f32::NAN;
        let vad = dsp.process_chunk_in_place(&mut spikes, 4.0, true, false, false);
        assert!(vad.is_some());
        assert!(spikes
            .iter()
            .all(|s| s.is_finite() && s.abs() <= ratrix_media::EAR_PROTECTION_PEAK_CEILING));

        // 3b. RNNoise-off path also enforces the -3.0 dBFS hard ceiling at 4.0x gain.
        let mut bypass_scream: Vec<f32> = (0..n)
            .map(|i| 0.95 * (2.0 * std::f32::consts::PI * 1_000.0 * (i as f32) / 48_000.0).sin())
            .collect();
        let vad_off = dsp.process_chunk_in_place(&mut bypass_scream, 4.0, false, false, false);
        assert!(vad_off.is_none());
        assert!(bypass_scream
            .iter()
            .all(|s| s.is_finite() && s.abs() <= ratrix_media::EAR_PROTECTION_PEAK_CEILING));

        // 4. Bypass (ns_enabled = false) passes voice-band speech at configured gain below ceiling.
        dsp.reset_capture_dsp();
        let mut last_out_rms = 0.0_f32;
        let mut last_in_rms = 0.0_f32;
        for frame_idx in 0..8 {
            let mut voice: Vec<f32> = (0..n)
                .map(|i| {
                    let s = (frame_idx * n + i) as f32;
                    0.1 * (2.0 * std::f32::consts::PI * 1_000.0 * s / 48_000.0).sin()
                })
                .collect();
            last_in_rms = ratrix_media::compute_audio_level(&voice).rms;
            let vad = dsp.process_chunk_in_place(&mut voice, 1.5, false, false, false);
            assert!(vad.is_none());
            last_out_rms = ratrix_media::compute_audio_level(&voice).rms;
        }
        assert!(
            ((last_out_rms / last_in_rms) - 1.5).abs() < 0.05,
            "expected ~1.5x gain on 1 kHz voice band, got ratio={}",
            last_out_rms / last_in_rms
        );
    }

    #[test]
    fn mic_dsp_always_on_hpf_ear_protection_rnnoise_pre_gain_and_denoiser_reset() {
        let mut dsp = super::MicDspProcessor::new();
        let n = nnnoiseless::DenoiseState::FRAME_SIZE;

        // 1. Always-on HPF strips +0.8 DC offset even when RNNoise and AEC are BOTH OFF.
        let mut dc = vec![0.8_f32; n];
        for _ in 0..12 {
            dc.fill(0.8);
            let vad = dsp.process_chunk_in_place(&mut dc, 1.0, false, false, false);
            assert!(vad.is_none());
        }
        let dc_tail_rms = ratrix_media::compute_audio_level(&dc).rms;
        assert!(
            dc_tail_rms < 0.01,
            "always-on HPF must strip DC even with RNNoise/AEC off, got rms={dc_tail_rms}"
        );

        // 2. Always-on ear protection clamps a loud 1 kHz 0 dBFS burst with RNNoise+AEC both OFF
        //    to <= -3.0 dBFS peak and <= -10.0 dBFS short-term RMS.
        dsp.reset_capture_dsp();
        let mut peak_max = 0.0_f32;
        let mut tail_rms = 0.0_f32;
        for frame_idx in 0..15 {
            let mut loud: Vec<f32> = (0..n)
                .map(|i| {
                    let s = (frame_idx * n + i) as f32;
                    0.95 * (2.0 * std::f32::consts::PI * 1_000.0 * s / 48_000.0).sin()
                })
                .collect();
            dsp.process_chunk_in_place(&mut loud, 2.0, false, false, false);
            assert!(loud.iter().all(|s| s.is_finite()));
            let lvl = ratrix_media::compute_audio_level(&loud);
            peak_max = peak_max.max(lvl.peak);
            tail_rms = lvl.rms;
        }
        assert!(
            peak_max <= ratrix_media::EAR_PROTECTION_PEAK_CEILING + 1e-5,
            "peak {peak_max} exceeded -3.0 dBFS ceiling with RNNoise+AEC off"
        );
        assert!(
            tail_rms <= ratrix_media::EAR_PROTECTION_RMS_CEILING + 0.015,
            "RMS {tail_rms} exceeded -10.0 dBFS ceiling with RNNoise+AEC off"
        );

        // 3. RNNoise runs BEFORE mic_input_gain and returns Some(vad_prob) invariant to gain.
        let mut dsp_unity = super::MicDspProcessor::new();
        let mut dsp_boost = super::MicDspProcessor::new();
        let mut state = 0x51A7_BEEFu32;
        let mut vads_unity = Vec::new();
        let mut vads_boost = Vec::new();
        for frame_idx in 0..8 {
            let src: Vec<f32> = (0..n)
                .map(|i| {
                    state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                    let noise = ((state as f32 / u32::MAX as f32) * 2.0 - 1.0) * 0.02;
                    let s = (frame_idx * n + i) as f32;
                    let tone = 0.2 * (2.0 * std::f32::consts::PI * 440.0 * s / 48_000.0).sin();
                    tone + noise
                })
                .collect();
            let mut a = src.clone();
            let mut b = src;
            let va = dsp_unity
                .process_chunk_in_place(&mut a, 1.0, true, false, false)
                .expect("RNNoise on must return vad_prob");
            let vb = dsp_boost
                .process_chunk_in_place(&mut b, 4.0, true, false, false)
                .expect("RNNoise on must return vad_prob");
            assert!((0.0..=1.0).contains(&va));
            vads_unity.push(va);
            vads_boost.push(vb);
        }
        // Identical pre-gain input to RNNoise produces identical vad_prob regardless of 1.0x vs 4.0x gain!
        for (va, vb) in vads_unity.iter().zip(vads_boost.iter()) {
            assert!(
                (va - vb).abs() < 1e-6,
                "RNNoise must run before mic_input_gain so vad_prob is gain-invariant: {va} vs {vb}"
            );
        }

        // 4. DenoiseState resets on false -> true toggle and on reset_capture_dsp() (reopen).
        let mut dsp_reset = super::MicDspProcessor::new();
        assert_eq!(dsp_reset.denoiser_reset_count, 0);
        let mut buf = vec![0.0_f32; n];
        // Toggling off does not reset yet.
        assert!(dsp_reset
            .process_chunk_in_place(&mut buf, 1.0, false, false, false)
            .is_none());
        assert_eq!(dsp_reset.denoiser_reset_count, 0);
        // Toggling false -> true resets DenoiseState once.
        assert!(dsp_reset
            .process_chunk_in_place(&mut buf, 1.0, true, false, false)
            .is_some());
        assert_eq!(dsp_reset.denoiser_reset_count, 1);
        // Staying enabled does not reset again.
        assert!(dsp_reset
            .process_chunk_in_place(&mut buf, 1.0, true, false, false)
            .is_some());
        assert_eq!(dsp_reset.denoiser_reset_count, 1);
        // Stream reopen path resets DenoiseState.
        dsp_reset.reset_capture_dsp();
        assert_eq!(dsp_reset.denoiser_reset_count, 2);
    }

    #[test]
    fn reverse_ref_ring_mono_fold_steady_state_overflow_and_stall_recovery() {
        use super::{
            drain_reverse_ref_stall, fold_stereo_to_mono_clamped_into, pop_reverse_ref_samples,
            push_reverse_ref_chunk, AEC_REVERSE_FRAME_SAMPLES, AEC_REVERSE_RING_CAPACITY_SAMPLES,
        };

        // 1. Mono-fold sanitizes non-finite and clamps 0.5*(L+R).
        let stereo = [0.8_f32, 0.4, f32::NAN, 0.6, 2.0, 2.0, -2.0, -2.0];
        let mut mono = [0.0_f32; 4];
        assert_eq!(fold_stereo_to_mono_clamped_into(&stereo, &mut mono), 4);
        assert!((mono[0] - 0.6).abs() < 1e-6);
        assert!((mono[1] - 0.3).abs() < 1e-6);
        assert_eq!(mono[2], 1.0);
        assert_eq!(mono[3], -1.0);

        // 2. Steady-state 1:1 push/pop drops zero frames.
        let (mut prod, mut cons) = rtrb::RingBuffer::<f32>::new(AEC_REVERSE_RING_CAPACITY_SAMPLES);
        let mut frame = vec![0.0_f32; AEC_REVERSE_FRAME_SAMPLES];
        let mut out = vec![0.0_f32; AEC_REVERSE_FRAME_SAMPLES];
        for i in 0..40 {
            frame.fill(i as f32 * 0.01);
            assert_eq!(
                push_reverse_ref_chunk(&mut prod, &frame),
                AEC_REVERSE_FRAME_SAMPLES
            );
            assert_eq!(drain_reverse_ref_stall(&mut cons), 0);
            assert_eq!(
                pop_reverse_ref_samples(&mut cons, &mut out),
                AEC_REVERSE_FRAME_SAMPLES
            );
            assert!((out[0] - i as f32 * 0.01).abs() < 1e-6);
        }

        // 3. Overfilling the 250 ms ring skips without blocking.
        for i in 0..30 {
            frame.fill(i as f32);
            let pushed = push_reverse_ref_chunk(&mut prod, &frame);
            if i < 25 {
                assert_eq!(pushed, AEC_REVERSE_FRAME_SAMPLES);
            } else {
                assert_eq!(pushed, 0);
            }
        }
        assert_eq!(cons.slots(), AEC_REVERSE_RING_CAPACITY_SAMPLES);

        // 4. Stall recovery drains excess (> 8 frames) down to <= 2 frames of newest audio.
        let discarded = drain_reverse_ref_stall(&mut cons);
        assert_eq!(discarded, 23 * AEC_REVERSE_FRAME_SAMPLES);
        assert_eq!(cons.slots(), 2 * AEC_REVERSE_FRAME_SAMPLES);
        assert_eq!(
            pop_reverse_ref_samples(&mut cons, &mut out),
            AEC_REVERSE_FRAME_SAMPLES
        );
        assert_eq!(out[0], 23.0);
        assert_eq!(
            pop_reverse_ref_samples(&mut cons, &mut out),
            AEC_REVERSE_FRAME_SAMPLES
        );
        assert_eq!(out[0], 24.0);
    }

    #[cfg(feature = "livekit-transport")]
    #[test]
    fn aec3_cancels_delayed_echo_preserves_length_and_runs_before_input_gain() {
        use super::{
            push_reverse_ref_chunk, MicDspProcessor, AEC_REVERSE_FRAME_SAMPLES,
            AEC_REVERSE_RING_CAPACITY_SAMPLES,
        };
        use std::collections::VecDeque;

        let n = AEC_REVERSE_FRAME_SAMPLES;
        let delay_frames = 6usize; // 60 ms == DEFAULT_AEC_STREAM_DELAY_MS
        let echo_gain = 0.65_f32; // Loud echo: at 4.0x gain (2.6 > 0.85 soft-knee) would clip before APM!
        let total_frames = 250usize; // 2.5 s so AEC3 delay estimator + adaptive filter converge fully

        // Amplitude-modulated broadband noise (realistic non-periodic speech-like excitation)
        // so AEC3's cross-correlation delay estimator locks unambiguously instead of triggering
        // stationary pure-tone near-end protection.
        let make_far_frame = |start_sample: usize, lfsr: &mut u32| -> Vec<f32> {
            let mut far = vec![0.0_f32; n];
            for (k, s) in far.iter_mut().enumerate() {
                *lfsr = lfsr.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                let white = (*lfsr as f32 / u32::MAX as f32) * 2.0 - 1.0;
                let t = (start_sample + k) as f32 / 48_000.0;
                let env = 0.3 + 0.7 * (2.0 * std::f32::consts::PI * 2.5 * t).sin().abs();
                *s = (white * env * 0.5).clamp(-0.95, 0.95);
            }
            far
        };

        let run_echo_pass = |mic_gain: f32, change_gain_midway: bool| -> f32 {
            let (mut rev_prod, rev_cons) =
                rtrb::RingBuffer::<f32>::new(AEC_REVERSE_RING_CAPACITY_SAMPLES);
            let mut dsp = MicDspProcessor::new();
            dsp.set_aec_reverse_rx(Some(rev_cons));
            dsp.apm.set_delay_ms(60);

            let mut delay_line: VecDeque<Vec<f32>> = VecDeque::new();
            for _ in 0..delay_frames {
                delay_line.push_back(vec![0.0_f32; n]);
            }

            let mut lfsr = 0xCAFE_BABEu32;
            let mut in_energy = 0.0_f64;
            let mut out_energy = 0.0_f64;

            for frame_idx in 0..total_frames {
                let far = make_far_frame(frame_idx * n, &mut lfsr);
                assert_eq!(push_reverse_ref_chunk(&mut rev_prod, &far), n);
                delay_line.push_back(far);

                let delayed = delay_line.pop_front().unwrap();
                let mut capture: Vec<f32> = delayed.iter().map(|&s| s * echo_gain).collect();
                let raw_in_rms_sq: f64 = capture.iter().map(|&s| f64::from(s * s)).sum();

                let gain_now = if change_gain_midway && frame_idx >= total_frames / 2 {
                    4.0
                } else {
                    mic_gain
                };
                dsp.process_chunk_in_place(&mut capture, gain_now, false, true, false);
                assert_eq!(capture.len(), n);
                assert!(capture.iter().all(|s| s.is_finite()));

                // Measure tail window (last 50 frames / 500 ms) after AEC3 converges.
                if frame_idx >= total_frames - 50 {
                    in_energy += raw_in_rms_sq;
                    let norm_out_sq: f64 = capture
                        .iter()
                        .map(|&s| {
                            let u = f64::from(s) / f64::from(gain_now);
                            u * u
                        })
                        .sum();
                    out_energy += norm_out_sq;
                }
            }

            (10.0 * (in_energy / out_energy.max(1e-12)).log10()) as f32
        };

        let erle_unity = run_echo_pass(1.0, false);
        let erle_high_gain_switch = run_echo_pass(0.75, true);
        let erle_constant_4x = run_echo_pass(4.0, false);
        eprintln!(
            "AEC3 synthetic ERLE (60 ms delay, echo_gain={echo_gain}): unity={erle_unity:.2} dB, switch_0.75_to_4.0={erle_high_gain_switch:.2} dB, constant_4.0={erle_constant_4x:.2} dB"
        );
        assert!(
            erle_unity >= 30.0,
            "expected >= 30 dB synthetic echo attenuation at unity gain, got {erle_unity:.2} dB"
        );
        assert!(
            erle_high_gain_switch >= 30.0,
            "expected >= 30 dB synthetic echo attenuation with post-APM 4.0x gain switch, got {erle_high_gain_switch:.2} dB"
        );
        assert!(
            erle_constant_4x >= 30.0,
            "expected >= 30 dB synthetic echo attenuation with constant 4.0x post-APM gain, got {erle_constant_4x:.2} dB"
        );
        // Because gain runs strictly AFTER APM, 4.0x gain and mid-call 0.75x -> 4.0x switches
        // neither soft-clip echo before AEC3 nor disturb filter convergence.
        assert!(
            (erle_unity - erle_high_gain_switch).abs() < 0.5
                && (erle_unity - erle_constant_4x).abs() < 0.5,
            "expected gain-after-APM ERLE invariance: unity={erle_unity:.2} dB switch={erle_high_gain_switch:.2} dB const4x={erle_constant_4x:.2} dB"
        );
    }

    #[cfg(feature = "livekit-transport")]
    #[test]
    fn aec3_drains_stale_reverse_audio_on_bypass_attach_and_creation() {
        use super::{
            push_reverse_ref_chunk, MicDspProcessor, AEC_REVERSE_FRAME_SAMPLES,
            AEC_REVERSE_RING_CAPACITY_SAMPLES,
        };

        let n = AEC_REVERSE_FRAME_SAMPLES;
        let capacity = AEC_REVERSE_RING_CAPACITY_SAMPLES;
        let stale = vec![0.25_f32; n];
        let fill = |prod: &mut rtrb::Producer<f32>| {
            for _ in 0..5 {
                assert_eq!(push_reverse_ref_chunk(prod, &stale), n);
            }
        };

        // Attaching a ring that filled while nobody was consuming (listen-only upgrade).
        let (mut prod, cons) = rtrb::RingBuffer::<f32>::new(capacity);
        fill(&mut prod);
        let mut dsp = MicDspProcessor::new();
        dsp.set_aec_reverse_rx(Some(cons));
        assert_eq!(prod.slots(), capacity, "attach must drain stale audio");

        // StudioPure (AEC off) keeps the ring empty so switching to Balanced starts live.
        fill(&mut prod);
        let mut capture = vec![0.1_f32; n];
        dsp.process_chunk_in_place(&mut capture, 1.0, false, false, false);
        assert_eq!(prod.slots(), capacity, "AEC-off bypass must drain");

        // Test Mic / Hear Yourself does the same.
        fill(&mut prod);
        dsp.process_chunk_in_place(&mut capture, 1.0, false, true, true);
        assert_eq!(prod.slots(), capacity, "mic-test bypass must drain");

        // Creating a fresh APM (first AEC tick after a reset) drops whatever queued meanwhile.
        fill(&mut prod);
        dsp.process_chunk_in_place(&mut capture, 1.0, false, true, false);
        assert!(dsp.apm.is_active());
        assert_eq!(prod.slots(), capacity, "APM creation must drain");
    }

    #[cfg(feature = "livekit-transport")]
    #[test]
    fn reverse_feed_substitutes_a_zero_frame_on_underflow() {
        use super::{
            feed_reverse_ref_tick, push_reverse_ref_chunk, AEC_REVERSE_FRAME_SAMPLES,
            AEC_REVERSE_RING_CAPACITY_SAMPLES,
        };

        let (mut prod, mut cons) = rtrb::RingBuffer::<f32>::new(AEC_REVERSE_RING_CAPACITY_SAMPLES);
        let mut catching_up = false;
        let mut scratch = [0.7_f32; AEC_REVERSE_FRAME_SAMPLES];
        let mut fed: Vec<Vec<f32>> = Vec::new();

        // Empty ring.
        feed_reverse_ref_tick(&mut cons, &mut catching_up, &mut scratch, |f| {
            fed.push(f.to_vec())
        });
        assert_eq!(
            fed.len(),
            1,
            "an empty ring must still advance the render timeline"
        );
        assert!(fed[0].len() == AEC_REVERSE_FRAME_SAMPLES && fed[0].iter().all(|&s| s == 0.0));

        // A partial frame stays queued and a zero frame goes out in its place.
        assert_eq!(push_reverse_ref_chunk(&mut prod, &[0.5_f32; 200]), 200);
        fed.clear();
        feed_reverse_ref_tick(&mut cons, &mut catching_up, &mut scratch, |f| {
            fed.push(f.to_vec())
        });
        assert_eq!(fed.len(), 1);
        assert!(fed[0].iter().all(|&s| s == 0.0));
        assert_eq!(cons.slots(), 200);
    }

    #[cfg(feature = "livekit-transport")]
    #[test]
    fn reverse_feed_keeps_bursts_and_catches_up_on_backlog_without_discarding() {
        use super::{
            feed_reverse_ref_tick, push_reverse_ref_chunk, AEC_REVERSE_FRAME_SAMPLES,
            AEC_REVERSE_RING_CAPACITY_SAMPLES,
        };

        let n = AEC_REVERSE_FRAME_SAMPLES;
        let run = |burst: usize, ticks: usize| -> Vec<Vec<f32>> {
            let (mut prod, mut cons) =
                rtrb::RingBuffer::<f32>::new(AEC_REVERSE_RING_CAPACITY_SAMPLES);
            for i in 1..=burst {
                assert_eq!(push_reverse_ref_chunk(&mut prod, &vec![i as f32; n]), n);
            }
            let mut catching_up = false;
            let mut scratch = [0.0_f32; AEC_REVERSE_FRAME_SAMPLES];
            (0..ticks)
                .map(|_| {
                    let mut fed = Vec::new();
                    feed_reverse_ref_tick(&mut cons, &mut catching_up, &mut scratch, |f| {
                        fed.push(f[0])
                    });
                    fed
                })
                .collect()
        };

        // A PipeWire 2048-frame quantum bursts ~5 frames: one per tick, in order, none dropped.
        assert_eq!(
            run(5, 5),
            vec![vec![1.0], vec![2.0], vec![3.0], vec![4.0], vec![5.0]]
        );

        // A 12-frame backlog is fed at up to 3 per tick until only 2 frames remain.
        let ticks = run(12, 6);
        assert_eq!(ticks[0], vec![1.0, 2.0, 3.0]);
        assert_eq!(ticks[1], vec![4.0, 5.0, 6.0]);
        assert_eq!(ticks[2], vec![7.0, 8.0, 9.0]);
        assert_eq!(ticks[3], vec![10.0]);
        assert_eq!(ticks[4], vec![11.0]);
        assert_eq!(ticks[5], vec![12.0]);

        // Only an extreme backlog (> 16 frames) is dropped, back to the newest 2 frames.
        assert_eq!(run(20, 2), vec![vec![19.0], vec![20.0]]);
    }

    #[cfg(feature = "livekit-transport")]
    #[test]
    fn aec3_bypasses_and_resets_when_disabled_unattached_or_testing_mic() {
        use super::{
            MicDspProcessor, AEC_REVERSE_FRAME_SAMPLES, AEC_REVERSE_RING_CAPACITY_SAMPLES,
        };

        let n = AEC_REVERSE_FRAME_SAMPLES;
        let mut dsp = MicDspProcessor::new();
        let make_voice_chunk = |frame_idx: usize| -> Vec<f32> {
            (0..n)
                .map(|i| {
                    let s = (frame_idx * n + i) as f32;
                    0.1 * (2.0 * std::f32::consts::PI * 1_000.0 * s / 48_000.0).sin()
                })
                .collect()
        };

        // 1. Missing reverse consumer (idle mic test) bypasses APM cleanly while keeping gain.
        let mut idle = Vec::new();
        for f in 0..6 {
            idle = make_voice_chunk(f);
            dsp.process_chunk_in_place(&mut idle, 1.5, false, true, false);
        }
        let ref_rms = ratrix_media::compute_audio_level(&make_voice_chunk(5)).rms;
        assert!(!dsp.apm.is_active());
        assert!(((ratrix_media::compute_audio_level(&idle).rms / ref_rms) - 1.5).abs() < 0.05);

        // 2. Attached consumer + aec_enabled=false bypasses APM cleanly.
        let (_prod, cons) = rtrb::RingBuffer::<f32>::new(AEC_REVERSE_RING_CAPACITY_SAMPLES);
        dsp.set_aec_reverse_rx(Some(cons));
        dsp.reset_capture_dsp();
        let mut off = Vec::new();
        for f in 0..6 {
            off = make_voice_chunk(f);
            dsp.process_chunk_in_place(&mut off, 1.5, false, false, false);
        }
        assert!(!dsp.apm.is_active());
        assert!(((ratrix_media::compute_audio_level(&off).rms / ref_rms) - 1.5).abs() < 0.05);

        // 3. Enabling AEC activates APM lazily.
        let mut active = make_voice_chunk(6);
        dsp.process_chunk_in_place(&mut active, 1.0, false, true, false);
        assert!(dsp.apm.is_active());

        // 4. Entering Test Mic / Hear Yourself bypasses AND resets APM state immediately.
        dsp.reset_capture_dsp();
        let mut testing = Vec::new();
        for f in 0..6 {
            testing = make_voice_chunk(f);
            dsp.process_chunk_in_place(&mut testing, 1.5, false, true, true);
        }
        assert!(!dsp.apm.is_active());
        assert!(((ratrix_media::compute_audio_level(&testing).rms / ref_rms) - 1.5).abs() < 0.05);

        // 5. Exiting Test Mic lazily reconstructs a clean APM instance.
        let mut resumed = make_voice_chunk(7);
        dsp.process_chunk_in_place(&mut resumed, 1.0, false, true, false);
        assert!(dsp.apm.is_active());
    }

    #[test]
    fn playback_ring_reader_mixes_user_join_when_undeafened_and_suppresses_when_muted() {
        use super::{AecDelayMetrics, LocalCueCommand, LocalCueMixer, PlaybackReverseBus};
        use ratrix_media::CallCue;

        let sample_rate = 48_000;
        let channels = 2;
        let cap = aligned_ring_samples(sample_rate, channels, RING_CAPACITY_MS);
        let (_audio_prod, audio_cons) = rtrb::RingBuffer::<f32>::new(cap);
        let (mut cue_prod, cue_cons) = rtrb::RingBuffer::<LocalCueCommand>::new(8);
        let (rev_prod, mut rev_cons) = rtrb::RingBuffer::<f32>::new(8_192);
        let output_muted = std::sync::Arc::new(AtomicBool::new(false));
        let mut reader = PlaybackRingReader::with_counters_and_cues(
            audio_cons,
            sample_rate,
            channels,
            std::sync::Arc::clone(&output_muted),
            std::sync::Arc::new(AtomicU64::new(0)),
            std::sync::Arc::new(AtomicU64::new(0)),
            std::sync::Arc::new(AtomicBool::new(false)),
            std::sync::Arc::new(AecDelayMetrics::default()),
            Some(PlaybackReverseBus::new(rev_prod, None)),
            None,
            Some(LocalCueMixer::with_consumer(cue_cons)),
            None,
        );

        let user_join = CallCue::UserJoin.samples_48k_stereo();
        cue_prod
            .push(LocalCueCommand {
                samples_48k_stereo: std::sync::Arc::clone(&user_join),
                gain: 0.8,
                bypass_deafen: false,
            })
            .expect("enqueue UserJoin");

        // Undeafened: UserJoin mixes into output even while remote voice ring is empty/priming,
        // and does NOT pollute the AEC3 reverse bus.
        let mut out = vec![0.0_f32; 960 * 2];
        let _ = reader.fill_output(&mut out);
        let peak_undeafened = out.iter().map(|s| s.abs()).fold(0.0_f32, f32::max);
        assert!(
            peak_undeafened > 0.05,
            "expected audible UserJoin cue when undeafened, got peak={peak_undeafened}"
        );
        let mut rev_peak = 0.0_f32;
        while let Ok(s) = rev_cons.pop() {
            rev_peak = rev_peak.max(s.abs());
        }
        assert_eq!(
            rev_peak, 0.0,
            "local UI cues must not pollute the AEC3 reverse bus"
        );

        // Deafened (`output_muted == true`): non-bypass UserJoin is suppressed completely.
        output_muted.store(true, Ordering::Release);
        cue_prod
            .push(LocalCueCommand {
                samples_48k_stereo: user_join,
                gain: 0.8,
                bypass_deafen: false,
            })
            .expect("enqueue UserJoin while muted");
        out.fill(0.0);
        let _ = reader.fill_output(&mut out);
        let peak_deafened = out.iter().map(|s| s.abs()).fold(0.0_f32, f32::max);
        assert_eq!(
            peak_deafened, 0.0,
            "non-bypass UserJoin cue must be suppressed when output_muted == true"
        );
    }

    #[test]
    fn playback_ring_reader_outputs_bypass_deafen_cues_when_muted_while_silencing_remote_voice() {
        use super::{AecDelayMetrics, LocalCueCommand, LocalCueMixer, PlaybackReverseBus};
        use ratrix_media::CallCue;

        let sample_rate = 48_000;
        let channels = 2;
        let cap = aligned_ring_samples(sample_rate, channels, RING_CAPACITY_MS);
        let (mut audio_prod, audio_cons) = rtrb::RingBuffer::<f32>::new(cap);
        let (mut cue_prod, cue_cons) = rtrb::RingBuffer::<LocalCueCommand>::new(8);
        let (rev_prod, mut rev_cons) = rtrb::RingBuffer::<f32>::new(8_192);
        let output_muted = std::sync::Arc::new(AtomicBool::new(true));
        let mut reader = PlaybackRingReader::with_counters_and_cues(
            audio_cons,
            sample_rate,
            channels,
            std::sync::Arc::clone(&output_muted),
            std::sync::Arc::new(AtomicU64::new(0)),
            std::sync::Arc::new(AtomicU64::new(0)),
            std::sync::Arc::new(AtomicBool::new(false)),
            std::sync::Arc::new(AecDelayMetrics::default()),
            Some(PlaybackReverseBus::new(rev_prod, None)),
            None,
            Some(LocalCueMixer::with_consumer(cue_cons)),
            None,
        );

        // Queue loud constant remote voice samples (+0.75) that MUST be silenced when muted.
        let remote_voice = vec![0.75_f32; 4_096 * 2];
        let _ = push_frame_aligned_samples(&mut audio_prod, &remote_voice, channels, cap);

        for cue in [CallCue::MicMute, CallCue::MicUnmute] {
            let expected = cue.samples_48k_stereo();
            let gain = 0.8_f32;
            cue_prod
                .push(LocalCueCommand {
                    samples_48k_stereo: std::sync::Arc::clone(&expected),
                    gain,
                    bypass_deafen: true,
                })
                .expect("enqueue bypass_deafen cue");

            let mut out = vec![0.0_f32; 960 * 2];
            let remote_written = reader.fill_output(&mut out);
            assert_eq!(
                remote_written, 0,
                "remote voice must not be written when output_muted == true"
            );

            // Output must match the scaled bypass_deafen cue exactly (zero remote +0.75 bleed).
            let peak = out.iter().map(|s| s.abs()).fold(0.0_f32, f32::max);
            assert!(
                peak > 0.05,
                "expected audible {cue:?} when output_muted == true, got peak={peak}"
            );
            for (i, &got) in out.iter().enumerate() {
                let want = expected[i] * gain;
                assert!(
                    (got - want).abs() < 1e-5,
                    "{cue:?} sample {i} mismatch: got={got}, want={want}"
                );
            }

            // Drain remaining cue frames so the next cue starts cleanly.
            let mut drain = vec![0.0_f32; 2_048 * 2];
            for _ in 0..8 {
                let _ = reader.fill_output(&mut drain);
            }
        }

        // AEC3 reverse bus must receive pure silence while output_muted == true.
        let mut rev_peak = 0.0_f32;
        while let Ok(s) = rev_cons.pop() {
            rev_peak = rev_peak.max(s.abs());
        }
        assert_eq!(
            rev_peak, 0.0,
            "bypass_deafen UI cues must not leak into AEC3 reverse bus"
        );
    }

    #[test]
    fn playback_ring_reader_telemetry_tracks_callbacks_and_clears_has_active_cues_only_after_final_sample(
    ) {
        use super::{
            AecDelayMetrics, LocalCueCommand, LocalCueMixer, LocalCueProducerSlot,
            PlaybackRingReader,
        };

        let sample_rate = 48_000;
        let channels = 2;
        let cap = aligned_ring_samples(sample_rate, channels, RING_CAPACITY_MS);
        let (_audio_prod, audio_cons) = rtrb::RingBuffer::<f32>::new(cap);
        let (cue_prod, cue_cons) = rtrb::RingBuffer::<LocalCueCommand>::new(8);
        let callback_count = std::sync::Arc::new(AtomicU64::new(0));
        let has_active_cues = std::sync::Arc::new(AtomicBool::new(false));
        let slot = LocalCueProducerSlot::default();
        let _gen = slot.register(cue_prod, std::sync::Arc::clone(&has_active_cues));

        let mut reader = PlaybackRingReader::with_counters_and_cues(
            audio_cons,
            sample_rate,
            channels,
            std::sync::Arc::new(AtomicBool::new(false)),
            std::sync::Arc::new(AtomicU64::new(0)),
            std::sync::Arc::clone(&callback_count),
            std::sync::Arc::clone(&has_active_cues),
            std::sync::Arc::new(AecDelayMetrics::default()),
            None,
            None,
            Some(LocalCueMixer::with_consumer(cue_cons)),
            None,
        );

        assert_eq!(callback_count.load(Ordering::Acquire), 0);
        assert!(!has_active_cues.load(Ordering::Acquire));

        let mut out = vec![0.0_f32; 960 * channels];
        let _ = reader.fill_output(&mut out);
        assert_eq!(callback_count.load(Ordering::Acquire), 1);
        assert!(!has_active_cues.load(Ordering::Acquire));

        // 2_400 frames (50 ms @ 48 kHz) = 2 full 960-frame callbacks + 480 frames in the 3rd callback.
        let cue_pcm: std::sync::Arc<[f32]> = std::sync::Arc::from(vec![0.25_f32; 2_400 * channels]);
        assert!(slot.push(LocalCueCommand {
            samples_48k_stereo: std::sync::Arc::clone(&cue_pcm),
            gain: 1.0,
            bypass_deafen: true,
        }));
        // Enqueue immediately publishes has_active_cues == true before any callback runs.
        assert!(has_active_cues.load(Ordering::Acquire));

        // Callback 2 consumes frames 0..960 (1440 left).
        let _ = reader.fill_output(&mut out);
        assert_eq!(callback_count.load(Ordering::Acquire), 2);
        assert!(
            has_active_cues.load(Ordering::Acquire),
            "has_active_cues must remain true while cue samples remain"
        );

        // Callback 3 consumes frames 960..1920 (480 left).
        let _ = reader.fill_output(&mut out);
        assert_eq!(callback_count.load(Ordering::Acquire), 3);
        assert!(
            has_active_cues.load(Ordering::Acquire),
            "has_active_cues must remain true until the final cue sample is consumed"
        );

        // Callback 4 consumes frames 1920..2400 (final sample consumed!).
        let _ = reader.fill_output(&mut out);
        assert_eq!(callback_count.load(Ordering::Acquire), 4);
        assert!(
            !has_active_cues.load(Ordering::Acquire),
            "has_active_cues must clear once the final cue sample is consumed"
        );

        // Overlapping cue enqueued mid-playback keeps has_active_cues true until BOTH finish.
        assert!(slot.push(LocalCueCommand {
            samples_48k_stereo: std::sync::Arc::clone(&cue_pcm),
            gain: 0.5,
            bypass_deafen: true,
        }));
        let _ = reader.fill_output(&mut out); // cue 1: 960/2400
        assert!(has_active_cues.load(Ordering::Acquire));
        assert!(slot.push(LocalCueCommand {
            samples_48k_stereo: cue_pcm,
            gain: 0.5,
            bypass_deafen: true,
        }));
        let _ = reader.fill_output(&mut out); // cue 1: 1920/2400, cue 2: 960/2400
        assert!(has_active_cues.load(Ordering::Acquire));
        let _ = reader.fill_output(&mut out); // cue 1 finishes, cue 2: 1920/2400
        assert!(
            has_active_cues.load(Ordering::Acquire),
            "has_active_cues must stay true while overlapping second cue still has samples"
        );
        let _ = reader.fill_output(&mut out); // cue 2 finishes
        assert!(!has_active_cues.load(Ordering::Acquire));
        assert_eq!(callback_count.load(Ordering::Acquire), 8);
    }

    #[test]
    fn unregistered_loopback_playback_does_not_register_or_steal_local_cue_slot() {
        use super::CpalAudioDevice;
        use ratrix_media::CallCue;

        let device = CpalAudioDevice::default();
        let pb1_active = std::sync::Arc::new(AtomicBool::new(false));
        let lb1_active = std::sync::Arc::new(AtomicBool::new(false));
        let lb2_active = std::sync::Arc::new(AtomicBool::new(false));
        let pb2_active = std::sync::Arc::new(AtomicBool::new(false));

        // 1. Main call playback registers in local_cue_slot.
        let (pb1_guard, pb1_mixer) = device.prepare_local_cue_registration(true, &pb1_active);
        assert!(pb1_guard.is_some());
        assert!(pb1_mixer.is_some());
        assert_eq!(device.local_cue_slot.registered_count(), 1);

        // 2. Starting unregistered mic loopback MUST NOT register in local_cue_slot.
        let (lb1_guard, lb1_mixer) = device.prepare_local_cue_registration(false, &lb1_active);
        assert!(lb1_guard.is_none());
        assert!(lb1_mixer.is_none());
        assert_eq!(device.local_cue_slot.registered_count(), 1);

        // 3. Simulate RebindAudioOutputDevice: loopback reopens BEFORE main playback stops/reopens.
        let (lb2_guard, lb2_mixer) = device.prepare_local_cue_registration(false, &lb2_active);
        assert!(lb2_guard.is_none());
        assert!(lb2_mixer.is_none());
        drop(pb1_guard);
        drop(pb1_mixer);
        assert_eq!(device.local_cue_slot.registered_count(), 0);

        let (pb2_guard, mut pb2_mixer) = device.prepare_local_cue_registration(true, &pb2_active);
        assert!(pb2_guard.is_some());
        assert_eq!(device.local_cue_slot.registered_count(), 1);

        // 4. In-call cue routes strictly to the rebound main playback stream, never loopback.
        let cue = CallCue::DeafenOn.samples_48k_stereo();
        assert!(device.play_local_cue(cue, 0.8, true));
        assert!(pb2_active.load(Ordering::Acquire));
        assert!(!lb1_active.load(Ordering::Acquire));
        assert!(!lb2_active.load(Ordering::Acquire));
        let mixer = pb2_mixer.as_mut().expect("pb2 mixer");
        mixer.drain_commands(false);
        assert!(mixer.has_active_cues());

        // 5. Stopping main playback leaves zero registered cue sinks even while loopback exists.
        drop(pb2_guard);
        assert_eq!(device.local_cue_slot.registered_count(), 0);
        assert!(!device.play_local_cue(CallCue::MicMute.samples_48k_stereo(), 0.8, true));
    }
}
