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
        atomic::{AtomicBool, AtomicU64, Ordering},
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
const PLAYBACK_MAX_QUEUED_MS: usize = 120;
const PLAYBACK_IDLE_WAIT: Duration = Duration::from_millis(25);
const MIC_IDLE_WAIT: Duration = Duration::from_millis(25);
const CAPTURE_CHUNK_FRAMES_48K: usize = CANONICAL_AUDIO_SAMPLE_RATE_HZ as usize / 100; // 10 ms
/// Mono 48 kHz 10 ms AEC3 reverse-reference frame size (480 samples).
pub(crate) const AEC_REVERSE_FRAME_SAMPLES: usize = CAPTURE_CHUNK_FRAMES_48K;
/// Bounded 250 ms mono 48 kHz reverse-reference ring capacity (`25 * 480 = 12_000` samples).
pub(crate) const AEC_REVERSE_RING_CAPACITY_SAMPLES: usize = AEC_REVERSE_FRAME_SAMPLES * 25;
/// Buffered lag above 8 frames (80 ms) counts as a stall. Kept well above the ~5-frame bursts of
/// a 2048-frame PipeWire quantum (42.7 ms).
const AEC_REVERSE_STALL_TRIGGER_FRAMES: usize = 8;
/// Target buffered depth (~2 frames / 20 ms) after stall recovery.
const AEC_REVERSE_STALL_TARGET_FRAMES: usize = 2;
/// Extra reverse frames AEC3 is fed per capture tick while catching up on a stall.
#[cfg(feature = "livekit-transport")]
const AEC_REVERSE_CATCHUP_FRAMES_PER_TICK: usize = 2;
/// Lag beyond 16 frames (160 ms) is discarded instead of fed to AEC3.
#[cfg(feature = "livekit-transport")]
const AEC_REVERSE_HARD_CAP_FRAMES: usize = 16;
/// Nominal seeded playback-to-capture echo delay in milliseconds (Linux PipeWire & Windows WASAPI).
#[cfg(feature = "livekit-transport")]
pub(crate) const DEFAULT_AEC_STREAM_DELAY_MS: i32 = 60;
#[cfg(feature = "livekit-transport")]
const MAX_AEC_STREAM_DELAY_MS: i32 = 500;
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
pub(crate) fn drain_reverse_ref_stall(consumer: &mut rtrb::Consumer<f32>) -> usize {
    drain_reverse_ref_above(consumer, AEC_REVERSE_STALL_TRIGGER_FRAMES)
}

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

    #[cfg(test)]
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

    /// Resets all stateful capture DSP stages (HPF, AEC3, RNNoise, de-clicker, ear-protection limiter)
    /// on stream reopen/reconnect so stale state never leaks across device resets.
    pub(crate) fn reset_capture_dsp(&mut self) {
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

/// Production [`LocalAudioDevice`] using `cpal` (ALSA/PipeWire on Linux, WASAPI on Windows).
#[derive(Default, Clone)]
pub struct CpalAudioDevice {
    selection: Arc<Mutex<AudioDeviceSelection>>,
    aec_reverse_ref: Arc<AecReverseRefSlot>,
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
        }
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

/// Wait-free, frame-aligned real-time playback reader with jitter pre-roll priming.
///
/// Ensures `cpal` output callbacks never suffer mutex contention, never misalign multi-channel
/// frames, and smoothly absorb 10 ms mixer cadence against larger (512–1024 frame) PipeWire/ALSA
/// hardware periods without half-filled period crackling.
pub(crate) struct PlaybackRingReader {
    consumer: rtrb::Consumer<f32>,
    channels: usize,
    pre_roll_samples: usize,
    max_pre_roll_samples: usize,
    priming: bool,
    underruns: Arc<AtomicU64>,
    callback_count: Arc<AtomicU64>,
}

impl PlaybackRingReader {
    #[cfg(test)]
    pub(crate) fn new(consumer: rtrb::Consumer<f32>, sample_rate: u32, channels: usize) -> Self {
        Self::with_counters(
            consumer,
            sample_rate,
            channels,
            Arc::new(AtomicU64::new(0)),
            Arc::new(AtomicU64::new(0)),
        )
    }

    pub(crate) fn with_counters(
        consumer: rtrb::Consumer<f32>,
        sample_rate: u32,
        channels: usize,
        underruns: Arc<AtomicU64>,
        callback_count: Arc<AtomicU64>,
    ) -> Self {
        let ch = channels.max(1);
        let cap = consumer.buffer().capacity();
        let target_pre_roll = aligned_ring_samples(sample_rate, ch, PLAYBACK_PRE_ROLL_MS);
        let max_pre_roll = ((cap / 2) / ch) * ch;
        let max_pre_roll_samples = max_pre_roll.max(ch);
        Self {
            consumer,
            channels: ch,
            pre_roll_samples: target_pre_roll.min(max_pre_roll_samples),
            max_pre_roll_samples,
            priming: true,
            underruns,
            callback_count,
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

    /// Fills `dst` with frame-aligned PCM samples from the wait-free ring buffer.
    ///
    /// Returns the number of live audio samples written (remainder filled with `T::EQUILIBRIUM`).
    pub(crate) fn fill_output<T>(&mut self, dst: &mut [T]) -> usize
    where
        T: SizedSample + FromSample<f32>,
    {
        self.callback_count.fetch_add(1, Ordering::Relaxed);
        let ch = self.channels;
        let aligned_dst = (dst.len() / ch) * ch;
        if aligned_dst == 0 {
            dst.fill(T::EQUILIBRIUM);
            return 0;
        }

        let avail = self.consumer.slots();
        if self.priming {
            // Guard large hardware periods (>= 30 ms): require at least one full callback period
            // (capped to half the ring) so we don't immediately underrun and re-prime in a loop.
            let required = self
                .pre_roll_samples
                .max(aligned_dst)
                .min(self.max_pre_roll_samples);
            if avail < required {
                dst.fill(T::EQUILIBRIUM);
                return 0;
            }
            self.priming = false;
        }

        let to_read = ((avail.min(aligned_dst)) / ch) * ch;
        let mut written = 0usize;
        if to_read > 0 {
            if let Ok(chunk) = self.consumer.read_chunk(to_read) {
                let (first, second) = chunk.as_slices();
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
                chunk.commit_all();
                written = to_read;
            }
        }

        if written < dst.len() {
            dst[written..].fill(T::EQUILIBRIUM);
        }
        if written < aligned_dst {
            self.underruns.fetch_add(1, Ordering::Relaxed);
            // Re-prime cleanly after an underrun so playback recovers a smooth cushion instead of
            // repeatedly outputting half-filled periods.
            self.priming = true;
        }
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

    async fn start_mic_capture(
        &self,
        target_channels: AudioChannels,
    ) -> Result<LocalMicSession, RtcError> {
        let selection = Arc::clone(&self.selection);
        let aec_reverse_ref = Arc::clone(&self.aec_reverse_ref);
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
        let selection = Arc::clone(&self.selection);
        let (tx, rx) = frame_channel::<RawAudioFrame>(DEFAULT_AUDIO_QUEUE_CAPACITY);
        let stop_flag = Arc::new(AtomicBool::new(false));
        let stop_worker = Arc::clone(&stop_flag);
        let output_muted = Arc::new(AtomicBool::new(false));
        let output_muted_worker = Arc::clone(&output_muted);
        let (init_tx, init_rx) = flume::bounded::<Result<(), String>>(1);

        let join = thread::Builder::new()
            .name("ratrix-audio-io-out".to_owned())
            .spawn(move || {
                run_playback_thread(rx, selection, stop_worker, output_muted_worker, init_tx);
            })
            .map_err(|e| {
                RtcError::AudioDevice(format!("failed spawning playback audio thread: {e}"))
            })?;

        match init_rx.recv_async().await {
            Ok(Ok(())) => Ok(LocalPlaybackSession::with_output_mute_flag(
                tx,
                Box::new(ThreadAudioStopper {
                    stop_flag,
                    join: Some(join),
                }),
                output_muted,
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
    callback_count: Arc<AtomicU64>,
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
        src_channels,
        producer,
        Arc::clone(stream_errored),
        Arc::clone(mic_worker_parked),
        worker_thread.clone(),
        Arc::clone(&xruns),
        Arc::clone(&callback_count),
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
) -> Result<OpenedInputStream, String> {
    if let Some(preferred_dev) = resolve_cpal_input_device(host, preferred_input) {
        let dev_name = device_display_name(&preferred_dev);
        match try_open_input_device(
            &preferred_dev,
            stream_errored,
            mic_worker_parked,
            worker_thread,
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

fn try_open_output_device(
    device: &cpal::Device,
    output_muted: &Arc<AtomicBool>,
    stream_errored: &Arc<AtomicBool>,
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
    let underruns = Arc::new(AtomicU64::new(0));
    let xruns = Arc::new(AtomicU64::new(0));
    let callback_count = Arc::new(AtomicU64::new(0));
    let reader = PlaybackRingReader::with_counters(
        consumer,
        dst_rate,
        dst_channels,
        Arc::clone(&underruns),
        Arc::clone(&callback_count),
    );

    let stream = build_typed_output_stream(
        device,
        stream_cfg,
        sample_format,
        reader,
        Arc::clone(output_muted),
        Arc::clone(stream_errored),
        Arc::clone(&xruns),
    )?;
    stream
        .play()
        .map_err(|e| format!("failed starting output stream: {e}"))?;
    Ok(OpenedOutputStream {
        stream,
        producer,
        dst_channels,
        dst_rate,
        sample_format,
        max_queued_samples,
        underruns,
        xruns,
        callback_count,
    })
}

fn open_output_stream_with_fallback(
    host: &cpal::Host,
    preferred_output: Option<&str>,
    output_muted: &Arc<AtomicBool>,
    stream_errored: &Arc<AtomicBool>,
) -> Result<OpenedOutputStream, String> {
    if let Some(preferred_dev) = resolve_cpal_output_device(host, preferred_output) {
        let dev_name = device_display_name(&preferred_dev);
        match try_open_output_device(&preferred_dev, output_muted, stream_errored) {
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
        if let Ok(opened) = try_open_output_device(&default_dev, output_muted, stream_errored) {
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
        let opened = try_open_output_device(&first_valid, output_muted, stream_errored)?;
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

fn run_mic_thread(
    tx: FrameSender<RawAudioFrame>,
    target_channels: AudioChannels,
    selection: Arc<Mutex<AudioDeviceSelection>>,
    aec_reverse_ref: Arc<AecReverseRefSlot>,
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
    stop_flag: &Arc<AtomicBool>,
    init_tx: &flume::Sender<Result<(), String>>,
) -> bool {
    let ch = target_channels.count().max(1);
    let cap = aligned_ring_samples(CANONICAL_AUDIO_SAMPLE_RATE_HZ, ch, RING_CAPACITY_MS);
    let (mut producer, mut consumer) = rtrb::RingBuffer::<f32>::new(cap);
    let mic_worker_parked = Arc::new(AtomicBool::new(false));
    let parked_cb = Arc::clone(&mic_worker_parked);
    let worker_thread = thread::current();
    let resolver = build_pw_target_resolver(Arc::clone(&selection), AudioDeviceDirection::Input);

    let on_pcm = Box::new(move |samples: &[f32]| {
        if push_frame_aligned_samples(&mut producer, samples, ch, cap) > 0 {
            signal_mic_worker(&parked_cb, &worker_thread);
        }
    });

    let mut pw_handle =
        match ratrix_media::linux::start_pipewire_mic_capture(target_channels, resolver, on_pcm) {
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

    let chunk_len = CAPTURE_CHUNK_FRAMES_48K * ch;
    let mut raw_scratch = vec![0.0_f32; chunk_len * 2];
    let mut accum_48k = Vec::<f32>::with_capacity(chunk_len * 2);
    let mut mic_dsp = MicDspProcessor::new();
    let mut seen_rev_gen = u64::MAX;
    let mut seen_reconnect_gen = 0u64;
    let mut logged_first_frame = false;
    let mut last_telemetry = Instant::now();
    let mut ts_us = 0u64;

    while !stop_flag.load(Ordering::Acquire) && !tx.is_closed() && pw_handle.is_alive() {
        let popped = pop_frame_aligned_samples(&mut consumer, &mut raw_scratch, ch);
        if popped > 0 {
            // An internal reconnect invalidates the echo canceller, RNNoise, and any partial frame.
            let reconnect_gen = pw_handle.reconnect_generation();
            if reconnect_gen != seen_reconnect_gen {
                seen_reconnect_gen = reconnect_gen;
                accum_48k.clear();
                mic_dsp.reset_capture_dsp();
            }
            accum_48k.extend_from_slice(&raw_scratch[..popped]);
            while accum_48k.len() >= chunk_len {
                if let Some(new_rev) = aec_reverse_ref.take_if_changed(&mut seen_rev_gen) {
                    mic_dsp.set_aec_reverse_rx(new_rev);
                }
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
                            channels = ch,
                            mic_gain,
                            noise_suppression_enabled = ns_enabled,
                            aec_enabled,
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
                    consumer.slots() >= ch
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
                }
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

fn run_playback_thread(
    rx: FrameReceiver<RawAudioFrame>,
    selection: Arc<Mutex<AudioDeviceSelection>>,
    stop_flag: Arc<AtomicBool>,
    output_muted: Arc<AtomicBool>,
    init_tx: flume::Sender<Result<(), String>>,
) {
    #[cfg(target_os = "linux")]
    {
        if run_playback_thread_pipewire(
            &rx,
            Arc::clone(&selection),
            &stop_flag,
            &output_muted,
            &init_tx,
        ) {
            return;
        }
    }
    run_playback_thread_cpal(rx, selection, stop_flag, output_muted, init_tx);
}

#[cfg(target_os = "linux")]
fn run_playback_thread_pipewire(
    rx: &FrameReceiver<RawAudioFrame>,
    selection: Arc<Mutex<AudioDeviceSelection>>,
    stop_flag: &Arc<AtomicBool>,
    output_muted: &Arc<AtomicBool>,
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
    let underruns = Arc::new(AtomicU64::new(0));
    let callback_count = Arc::new(AtomicU64::new(0));
    let mut reader = PlaybackRingReader::with_counters(
        consumer,
        CANONICAL_AUDIO_SAMPLE_RATE_HZ,
        dst_channels,
        Arc::clone(&underruns),
        Arc::clone(&callback_count),
    );
    let muted_cb = Arc::clone(output_muted);
    let resolver = build_pw_target_resolver(selection, AudioDeviceDirection::Output);

    let fill_pcm = Box::new(move |dst: &mut [f32]| {
        if muted_cb.load(Ordering::Acquire) {
            reader.clear();
            dst.fill(0.0);
            return;
        }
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
            tracing::warn!(
                %err,
                "PipeWire daemon unavailable; falling back to cpal ALSA for playback output"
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
    true
}

fn run_playback_thread_cpal(
    rx: FrameReceiver<RawAudioFrame>,
    selection: Arc<Mutex<AudioDeviceSelection>>,
    stop_flag: Arc<AtomicBool>,
    output_muted: Arc<AtomicBool>,
    init_tx: flume::Sender<Result<(), String>>,
) {
    let host = cpal::default_host();
    let stream_errored = Arc::new(AtomicBool::new(false));

    let initial_output = read_selected_output(&selection);
    let opened = match open_output_stream_with_fallback(
        &host,
        initial_output.as_deref(),
        &output_muted,
        &stream_errored,
    ) {
        Ok(o) => o,
        Err(msg) => {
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
    let mut callback_count = opened.callback_count;
    let mut last_cb_seen = 0u64;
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
                    callback_count = o.callback_count;
                    last_cb_seen = 0;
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
}

#[allow(clippy::too_many_arguments)]
fn build_typed_input_stream(
    device: &cpal::Device,
    config: StreamConfig,
    sample_format: SampleFormat,
    src_channels: usize,
    producer: rtrb::Producer<f32>,
    stream_errored: Arc<AtomicBool>,
    mic_worker_parked: Arc<AtomicBool>,
    worker_thread: thread::Thread,
    xruns: Arc<AtomicU64>,
    callback_count: Arc<AtomicU64>,
) -> Result<Stream, String> {
    match sample_format {
        SampleFormat::F32 => build_input_for::<f32>(
            device,
            config,
            src_channels,
            producer,
            stream_errored,
            mic_worker_parked,
            worker_thread,
            xruns,
            callback_count,
        ),
        SampleFormat::I16 => build_input_for::<i16>(
            device,
            config,
            src_channels,
            producer,
            stream_errored,
            mic_worker_parked,
            worker_thread,
            xruns,
            callback_count,
        ),
        SampleFormat::I32 => build_input_for::<i32>(
            device,
            config,
            src_channels,
            producer,
            stream_errored,
            mic_worker_parked,
            worker_thread,
            xruns,
            callback_count,
        ),
        SampleFormat::U16 => build_input_for::<u16>(
            device,
            config,
            src_channels,
            producer,
            stream_errored,
            mic_worker_parked,
            worker_thread,
            xruns,
            callback_count,
        ),
        other => Err(format!("unsupported cpal input sample format: {other:?}")),
    }
}

#[allow(clippy::too_many_arguments)]
fn build_input_for<T>(
    device: &cpal::Device,
    config: StreamConfig,
    src_channels: usize,
    mut producer: rtrb::Producer<f32>,
    stream_errored: Arc<AtomicBool>,
    mic_worker_parked: Arc<AtomicBool>,
    worker_thread: thread::Thread,
    xruns: Arc<AtomicU64>,
    callback_count: Arc<AtomicU64>,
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
    output_muted: Arc<AtomicBool>,
    stream_errored: Arc<AtomicBool>,
    xruns: Arc<AtomicU64>,
) -> Result<Stream, String> {
    match sample_format {
        SampleFormat::F32 => {
            build_output_for::<f32>(device, config, reader, output_muted, stream_errored, xruns)
        }
        SampleFormat::I16 => {
            build_output_for::<i16>(device, config, reader, output_muted, stream_errored, xruns)
        }
        SampleFormat::I32 => {
            build_output_for::<i32>(device, config, reader, output_muted, stream_errored, xruns)
        }
        SampleFormat::U16 => {
            build_output_for::<u16>(device, config, reader, output_muted, stream_errored, xruns)
        }
        other => Err(format!("unsupported cpal output sample format: {other:?}")),
    }
}

fn build_output_for<T>(
    device: &cpal::Device,
    config: StreamConfig,
    mut reader: PlaybackRingReader,
    output_muted: Arc<AtomicBool>,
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
                if output_muted.load(Ordering::Acquire) {
                    reader.clear();
                    data.fill(T::EQUILIBRIUM);
                    return;
                }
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

        // Large 42.6 ms period (2048 frames = 4096 samples) > 30 ms pre-roll (2880 samples).
        let large_period = vec![0.0_f32; 2048 * channels];
        // Push only 32 ms (3072 samples) — enough for old 30 ms pre-roll, NOT enough for full period.
        assert_eq!(
            push_frame_aligned_samples(&mut prod, &vec![0.25_f32; 3072], channels, max_q),
            3072
        );
        let mut out = large_period.clone();
        assert_eq!(
            reader.fill_output(&mut out),
            0,
            "must stay priming until full period ready"
        );
        assert!(reader.priming);

        // Push another 15 ms (1440 samples) -> 4512 >= 4096 -> serves full clean period with zero underrun.
        assert_eq!(
            push_frame_aligned_samples(&mut prod, &vec![0.25_f32; 1440], channels, max_q),
            1440
        );
        assert_eq!(reader.fill_output(&mut out), 4096);
        assert!(!reader.priming);
        assert_eq!(reader.underruns.load(Ordering::Relaxed), 0);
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
}
