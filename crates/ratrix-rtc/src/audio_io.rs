//! Dedicated-thread `cpal` (`0.18`) microphone capture and speaker/headphone playback I/O.
//!
//! Guard 3:
//! - `cpal::Stream` stays strictly owned on a dedicated `ratrix-audio-io` OS thread.
//! - Audio callbacks use pre-allocated fixed-capacity ring buffers via `try_lock()` so callbacks
//!   NEVER allocate on the heap and NEVER block.
//! - Channel conversion and linear resampling run outside the real-time audio callback.
//! - Shutdown is non-blocking via `AtomicBool` in `Drop` and cleanly joined via `spawn_blocking`.

use std::{
    future::Future,
    pin::Pin,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    thread::{self, JoinHandle},
    time::Duration,
};

use cpal::{
    traits::{DeviceTrait, HostTrait, StreamTrait},
    FromSample, SampleFormat, SizedSample, Stream, StreamConfig,
};
use ratrix_media::{
    convert_interleaved_channels, frame_channel, is_virtual_or_pseudo_audio_device,
    normalize_audio_devices, resolve_preferred_or_fallback_device, AudioChannels,
    AudioDeviceDirection, AudioDeviceInfo, FrameReceiver, FrameSender, LinearResampler,
    RawAudioFrame, CANONICAL_AUDIO_SAMPLE_RATE_HZ, DEFAULT_AUDIO_QUEUE_CAPACITY,
};

use crate::{
    error::RtcError,
    traits::{AudioDeviceStopper, LocalAudioDevice, LocalMicSession, LocalPlaybackSession},
};

const RING_CAPACITY_FRAMES_48K: usize = CANONICAL_AUDIO_SAMPLE_RATE_HZ as usize / 2; // 500 ms
const IO_POLL_SLEEP: Duration = Duration::from_millis(4);
const CAPTURE_CHUNK_FRAMES_48K: usize = CANONICAL_AUDIO_SAMPLE_RATE_HZ as usize / 100; // 10 ms
const STREAM_REOPEN_MAX_ATTEMPTS: usize = 8;
const STREAM_REOPEN_BASE_DELAY_MS: u64 = 150;
const STREAM_REOPEN_MAX_DELAY_MS: u64 = 1_500;
const STREAM_REOPEN_POLL_MS: u64 = 25;

#[inline]
pub(crate) fn stream_reopen_backoff_ms(attempt: usize) -> u64 {
    let shift = attempt.saturating_sub(1).min(16) as u32;
    STREAM_REOPEN_BASE_DELAY_MS
        .saturating_mul(1u64 << shift)
        .min(STREAM_REOPEN_MAX_DELAY_MS)
}

/// Shared audio input/output device preference (`None` = `"System Default"`).
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct AudioDeviceSelection {
    pub input_device: Option<String>,
    pub output_device: Option<String>,
}

/// Production [`LocalAudioDevice`] using `cpal` (ALSA/PipeWire on Linux, WASAPI on Windows).
#[derive(Debug, Default, Clone)]
pub struct CpalAudioDevice {
    selection: Arc<Mutex<AudioDeviceSelection>>,
}

impl CpalAudioDevice {
    /// Creates a [`CpalAudioDevice`] backed by a shared runtime-updatable [`AudioDeviceSelection`].
    pub fn with_selection(selection: Arc<Mutex<AudioDeviceSelection>>) -> Self {
        Self { selection }
    }

    fn selected_input_name(&self) -> Option<String> {
        self.selection
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .input_device
            .clone()
    }

    fn selected_output_name(&self) -> Option<String> {
        self.selection
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .output_device
            .clone()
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

/// Fixed-capacity pre-allocated ring buffer — zero heap allocations during push/pop.
struct FixedAudioRing {
    buf: Vec<f32>,
    cap: usize,
    read_pos: usize,
    write_pos: usize,
    len: usize,
}

impl FixedAudioRing {
    fn new(capacity_samples: usize) -> Self {
        let cap = capacity_samples.max(1);
        Self {
            buf: vec![0.0; cap],
            cap,
            read_pos: 0,
            write_pos: 0,
            len: 0,
        }
    }

    /// Non-allocating push; drops oldest samples if full.
    fn push_slice(&mut self, samples: &[f32]) {
        for &s in samples {
            if self.len == self.cap {
                self.read_pos = (self.read_pos + 1) % self.cap;
                self.len -= 1;
            }
            self.buf[self.write_pos] = s;
            self.write_pos = (self.write_pos + 1) % self.cap;
            self.len += 1;
        }
    }

    /// Non-allocating pop into `dst`; returns number of samples popped.
    fn pop_into(&mut self, dst: &mut [f32]) -> usize {
        let count = dst.len().min(self.len);
        for slot in dst.iter_mut().take(count) {
            *slot = self.buf[self.read_pos];
            self.read_pos = (self.read_pos + 1) % self.cap;
        }
        self.len -= count;
        count
    }

    #[inline]
    fn available_len(&self) -> usize {
        self.len
    }

    #[inline]
    fn clear(&mut self) {
        self.read_pos = 0;
        self.write_pos = 0;
        self.len = 0;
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
                let _ = tokio::task::spawn_blocking(move || {
                    let _ = h.join();
                })
                .await;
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

    async fn start_mic_capture(
        &self,
        target_channels: AudioChannels,
    ) -> Result<LocalMicSession, RtcError> {
        let preferred_input = self.selected_input_name();
        let (tx, rx) = frame_channel::<RawAudioFrame>(DEFAULT_AUDIO_QUEUE_CAPACITY);
        let stop_flag = Arc::new(AtomicBool::new(false));
        let stop_worker = Arc::clone(&stop_flag);
        let (init_tx, init_rx) = flume::bounded::<Result<(), String>>(1);

        let join = thread::Builder::new()
            .name("ratrix-audio-io-mic".to_owned())
            .spawn(move || {
                run_mic_thread(tx, target_channels, preferred_input, stop_worker, init_tx);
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
        let preferred_output = self.selected_output_name();
        let (tx, rx) = frame_channel::<RawAudioFrame>(DEFAULT_AUDIO_QUEUE_CAPACITY);
        let stop_flag = Arc::new(AtomicBool::new(false));
        let stop_worker = Arc::clone(&stop_flag);
        let output_muted = Arc::new(AtomicBool::new(false));
        let output_muted_worker = Arc::clone(&output_muted);
        let (init_tx, init_rx) = flume::bounded::<Result<(), String>>(1);

        let join = thread::Builder::new()
            .name("ratrix-audio-io-out".to_owned())
            .spawn(move || {
                run_playback_thread(
                    rx,
                    preferred_output,
                    stop_worker,
                    output_muted_worker,
                    init_tx,
                );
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
    src_channels: usize,
    src_rate: u32,
}

struct OpenedOutputStream {
    stream: Stream,
    dst_channels: usize,
    dst_rate: u32,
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
    ring: &Arc<Mutex<FixedAudioRing>>,
    stream_errored: &Arc<AtomicBool>,
) -> Result<OpenedInputStream, String> {
    let supported = device
        .default_input_config()
        .map_err(|e| format!("default_input_config failed: {e}"))?;
    let src_channels = usize::from(supported.channels()).max(1);
    let src_rate = supported.sample_rate().max(1);
    let sample_format = supported.sample_format();
    let stream_cfg = supported.config();

    let stream = build_typed_input_stream(
        device,
        stream_cfg,
        sample_format,
        Arc::clone(ring),
        Arc::clone(stream_errored),
    )?;
    stream
        .play()
        .map_err(|e| format!("failed starting input stream: {e}"))?;
    Ok(OpenedInputStream {
        stream,
        src_channels,
        src_rate,
    })
}

fn open_input_stream_with_fallback(
    host: &cpal::Host,
    preferred_input: Option<&str>,
    ring: &Arc<Mutex<FixedAudioRing>>,
    stream_errored: &Arc<AtomicBool>,
) -> Result<OpenedInputStream, String> {
    if let Some(preferred_dev) = resolve_cpal_input_device(host, preferred_input) {
        match try_open_input_device(&preferred_dev, ring, stream_errored) {
            Ok(opened) => return Ok(opened),
            Err(err) => {
                let dev_name = preferred_dev
                    .description()
                    .ok()
                    .map(|d| d.name().to_owned())
                    .unwrap_or_else(|| "<unknown>".to_owned());
                tracing::warn!(
                    device = %dev_name,
                    %err,
                    "Failed opening selected input audio device; falling back to System Default"
                );
            }
        }
    }

    if let Some(default_dev) = host.default_input_device() {
        if let Ok(opened) = try_open_input_device(&default_dev, ring, stream_errored) {
            return Ok(opened);
        }
    }

    if let Some(first_valid) = find_enumerated_fallback_input_device(host) {
        return try_open_input_device(&first_valid, ring, stream_errored);
    }

    Err("no default input audio device available".to_owned())
}

fn try_open_output_device(
    device: &cpal::Device,
    ring: &Arc<Mutex<FixedAudioRing>>,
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

    let stream = build_typed_output_stream(
        device,
        stream_cfg,
        sample_format,
        Arc::clone(ring),
        Arc::clone(output_muted),
        Arc::clone(stream_errored),
    )?;
    stream
        .play()
        .map_err(|e| format!("failed starting output stream: {e}"))?;
    Ok(OpenedOutputStream {
        stream,
        dst_channels,
        dst_rate,
    })
}

fn open_output_stream_with_fallback(
    host: &cpal::Host,
    preferred_output: Option<&str>,
    ring: &Arc<Mutex<FixedAudioRing>>,
    output_muted: &Arc<AtomicBool>,
    stream_errored: &Arc<AtomicBool>,
) -> Result<OpenedOutputStream, String> {
    if let Some(preferred_dev) = resolve_cpal_output_device(host, preferred_output) {
        match try_open_output_device(&preferred_dev, ring, output_muted, stream_errored) {
            Ok(opened) => return Ok(opened),
            Err(err) => {
                let dev_name = preferred_dev
                    .description()
                    .ok()
                    .map(|d| d.name().to_owned())
                    .unwrap_or_else(|| "<unknown>".to_owned());
                tracing::warn!(
                    device = %dev_name,
                    %err,
                    "Failed opening selected output audio device; falling back to System Default"
                );
            }
        }
    }

    if let Some(default_dev) = host.default_output_device() {
        if let Ok(opened) = try_open_output_device(&default_dev, ring, output_muted, stream_errored)
        {
            return Ok(opened);
        }
    }

    if let Some(first_valid) = find_enumerated_fallback_output_device(host) {
        return try_open_output_device(&first_valid, ring, output_muted, stream_errored);
    }

    Err("no default output audio device available".to_owned())
}

fn run_mic_thread(
    tx: FrameSender<RawAudioFrame>,
    target_channels: AudioChannels,
    preferred_input: Option<String>,
    stop_flag: Arc<AtomicBool>,
    init_tx: flume::Sender<Result<(), String>>,
) {
    let host = cpal::default_host();
    let ring = Arc::new(Mutex::new(FixedAudioRing::new(
        RING_CAPACITY_FRAMES_48K * 2,
    )));
    let stream_errored = Arc::new(AtomicBool::new(false));

    let opened = match open_input_stream_with_fallback(
        &host,
        preferred_input.as_deref(),
        &ring,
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
    let mut src_channels = opened.src_channels;
    let mut src_rate = opened.src_rate;
    let mut resampler =
        LinearResampler::new(target_channels, src_rate, CANONICAL_AUDIO_SAMPLE_RATE_HZ).ok();
    let pop_samples = ((src_rate as usize / 100).max(64)) * src_channels;
    let mut raw_scratch = vec![0.0_f32; pop_samples];
    let mut accum_48k =
        Vec::<f32>::with_capacity(CAPTURE_CHUNK_FRAMES_48K * target_channels.count() * 2);
    let chunk_len = CAPTURE_CHUNK_FRAMES_48K * target_channels.count();
    let mut ts_us = 0u64;

    while !stop_flag.load(Ordering::Acquire) && !tx.is_closed() {
        if stream_errored.swap(false, Ordering::AcqRel) {
            drop(stream.take());
            if let Ok(mut guard) = ring.lock() {
                guard.clear();
            }
            accum_48k.clear();

            let mut reopened = None;
            for attempt in 1..=STREAM_REOPEN_MAX_ATTEMPTS {
                let delay_ms = stream_reopen_backoff_ms(attempt);
                if !sleep_interruptible(&stop_flag, delay_ms) || tx.is_closed() {
                    break;
                }
                match open_input_stream_with_fallback(
                    &host,
                    preferred_input.as_deref(),
                    &ring,
                    &stream_errored,
                ) {
                    Ok(o) => {
                        tracing::warn!(
                            attempt,
                            src_channels = o.src_channels,
                            src_rate = o.src_rate,
                            "Recovered input audio stream onto fallback device after stream error"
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
                    resampler = LinearResampler::new(
                        target_channels,
                        src_rate,
                        CANONICAL_AUDIO_SAMPLE_RATE_HZ,
                    )
                    .ok();
                    raw_scratch.resize(((src_rate as usize / 100).max(64)) * src_channels, 0.0);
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

        let popped = {
            if let Ok(mut guard) = ring.try_lock() {
                if guard.available_len() >= src_channels {
                    let to_take = guard.available_len().min(raw_scratch.len());
                    let aligned = (to_take / src_channels) * src_channels;
                    guard.pop_into(&mut raw_scratch[..aligned])
                } else {
                    0
                }
            } else {
                0
            }
        };

        if popped > 0 {
            if let Ok(ch_converted) =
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

                while accum_48k.len() >= chunk_len {
                    let pkt: Vec<f32> = accum_48k.drain(..chunk_len).collect();
                    if let Ok(frame) = RawAudioFrame::new_48khz(target_channels, pkt, ts_us) {
                        ts_us = ts_us.saturating_add(frame.duration_us());
                        if tx.send_drop_oldest(frame).is_err() {
                            break;
                        }
                    }
                }
            }
        } else {
            thread::sleep(IO_POLL_SLEEP);
        }
    }

    drop(stream.take());
}

fn run_playback_thread(
    rx: FrameReceiver<RawAudioFrame>,
    preferred_output: Option<String>,
    stop_flag: Arc<AtomicBool>,
    output_muted: Arc<AtomicBool>,
    init_tx: flume::Sender<Result<(), String>>,
) {
    let host = cpal::default_host();
    let ring = Arc::new(Mutex::new(FixedAudioRing::new(
        RING_CAPACITY_FRAMES_48K * 2,
    )));
    let stream_errored = Arc::new(AtomicBool::new(false));

    let opened = match open_output_stream_with_fallback(
        &host,
        preferred_output.as_deref(),
        &ring,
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
    let mut dst_channels_usize = opened.dst_channels;
    let mut dst_rate = opened.dst_rate;
    let mut dst_layout = if dst_channels_usize == 1 {
        AudioChannels::Mono
    } else {
        AudioChannels::Stereo
    };
    let mut resampler =
        LinearResampler::new(dst_layout, CANONICAL_AUDIO_SAMPLE_RATE_HZ, dst_rate).ok();

    while !stop_flag.load(Ordering::Acquire) {
        if stream_errored.swap(false, Ordering::AcqRel) {
            drop(stream.take());
            if let Ok(mut guard) = ring.lock() {
                guard.clear();
            }

            let mut reopened = None;
            for attempt in 1..=STREAM_REOPEN_MAX_ATTEMPTS {
                let delay_ms = stream_reopen_backoff_ms(attempt);
                if !sleep_interruptible(&stop_flag, delay_ms) {
                    break;
                }
                match open_output_stream_with_fallback(
                    &host,
                    preferred_output.as_deref(),
                    &ring,
                    &output_muted,
                    &stream_errored,
                ) {
                    Ok(o) => {
                        tracing::warn!(
                            attempt,
                            dst_channels = o.dst_channels,
                            dst_rate = o.dst_rate,
                            "Recovered output audio stream onto fallback device after stream error"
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
                    dst_layout = if dst_channels_usize == 1 {
                        AudioChannels::Mono
                    } else {
                        AudioChannels::Stereo
                    };
                    resampler =
                        LinearResampler::new(dst_layout, CANONICAL_AUDIO_SAMPLE_RATE_HZ, dst_rate)
                            .ok();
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

        match rx.try_recv() {
            Ok(frame) => {
                if output_muted.load(Ordering::Acquire) {
                    if let Ok(mut guard) = ring.try_lock() {
                        guard.clear();
                    }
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

                let final_samples = if dst_channels_usize == dst_layout.count() {
                    resampled
                } else {
                    // Expand stereo -> multi-channel (e.g. 5.1/7.1) on L/R without allocating in callback.
                    let frames = resampled.len() / dst_layout.count();
                    let mut out = vec![0.0_f32; frames * dst_channels_usize];
                    for (idx, chunk) in resampled.chunks_exact(dst_layout.count()).enumerate() {
                        let base = idx * dst_channels_usize;
                        out[base] = chunk[0];
                        if dst_channels_usize > 1 && chunk.len() > 1 {
                            out[base + 1] = chunk[1];
                        }
                    }
                    out
                };

                if let Ok(mut guard) = ring.try_lock() {
                    guard.push_slice(&final_samples);
                }
            }
            Err(ratrix_media::TryRecvError::Disconnected) => break,
            Err(ratrix_media::TryRecvError::Empty) => thread::sleep(IO_POLL_SLEEP),
        }
    }

    drop(stream.take());
}

fn build_typed_input_stream(
    device: &cpal::Device,
    config: StreamConfig,
    sample_format: SampleFormat,
    ring: Arc<Mutex<FixedAudioRing>>,
    stream_errored: Arc<AtomicBool>,
) -> Result<Stream, String> {
    match sample_format {
        SampleFormat::F32 => build_input_for::<f32>(device, config, ring, stream_errored),
        SampleFormat::I16 => build_input_for::<i16>(device, config, ring, stream_errored),
        SampleFormat::I32 => build_input_for::<i32>(device, config, ring, stream_errored),
        SampleFormat::U16 => build_input_for::<u16>(device, config, ring, stream_errored),
        other => Err(format!("unsupported cpal input sample format: {other:?}")),
    }
}

fn build_input_for<T>(
    device: &cpal::Device,
    config: StreamConfig,
    ring: Arc<Mutex<FixedAudioRing>>,
    stream_errored: Arc<AtomicBool>,
) -> Result<Stream, String>
where
    T: SizedSample,
    f32: FromSample<T>,
{
    let mut scratch = [0.0_f32; 4096];
    device
        .build_input_stream(
            config,
            move |data: &[T], _info| {
                // Guard 3: Zero heap allocation, zero blocking (`try_lock` only).
                if let Ok(mut guard) = ring.try_lock() {
                    for chunk in data.chunks(scratch.len()) {
                        for (dst, &src) in scratch[..chunk.len()].iter_mut().zip(chunk.iter()) {
                            *dst = src.to_sample::<f32>();
                        }
                        guard.push_slice(&scratch[..chunk.len()]);
                    }
                }
            },
            move |err| {
                stream_errored.store(true, Ordering::Release);
                tracing::warn!(
                    ?err,
                    "cpal input audio stream error; scheduling fallback reopen"
                );
            },
            None,
        )
        .map_err(|e| format!("build_input_stream failed: {e}"))
}

fn build_typed_output_stream(
    device: &cpal::Device,
    config: StreamConfig,
    sample_format: SampleFormat,
    ring: Arc<Mutex<FixedAudioRing>>,
    output_muted: Arc<AtomicBool>,
    stream_errored: Arc<AtomicBool>,
) -> Result<Stream, String> {
    match sample_format {
        SampleFormat::F32 => {
            build_output_for::<f32>(device, config, ring, output_muted, stream_errored)
        }
        SampleFormat::I16 => {
            build_output_for::<i16>(device, config, ring, output_muted, stream_errored)
        }
        SampleFormat::I32 => {
            build_output_for::<i32>(device, config, ring, output_muted, stream_errored)
        }
        SampleFormat::U16 => {
            build_output_for::<u16>(device, config, ring, output_muted, stream_errored)
        }
        other => Err(format!("unsupported cpal output sample format: {other:?}")),
    }
}

fn build_output_for<T>(
    device: &cpal::Device,
    config: StreamConfig,
    ring: Arc<Mutex<FixedAudioRing>>,
    output_muted: Arc<AtomicBool>,
    stream_errored: Arc<AtomicBool>,
) -> Result<Stream, String>
where
    T: SizedSample + FromSample<f32>,
{
    let mut scratch = [0.0_f32; 4096];
    device
        .build_output_stream(
            config,
            move |data: &mut [T], _info| {
                // Guard 3: Zero heap allocation, zero blocking (`try_lock` only).
                if output_muted.load(Ordering::Acquire) {
                    if let Ok(mut guard) = ring.try_lock() {
                        guard.clear();
                    }
                    data.fill(T::EQUILIBRIUM);
                    return;
                }
                if let Ok(mut guard) = ring.try_lock() {
                    let mut offset = 0usize;
                    while offset < data.len() {
                        let batch = (data.len() - offset).min(scratch.len());
                        let popped = guard.pop_into(&mut scratch[..batch]);
                        for (dst, &src) in data[offset..offset + popped]
                            .iter_mut()
                            .zip(scratch[..popped].iter())
                        {
                            *dst = T::from_sample(src);
                        }
                        for dst in &mut data[offset + popped..offset + batch] {
                            *dst = T::EQUILIBRIUM;
                        }
                        offset += batch;
                    }
                } else {
                    data.fill(T::EQUILIBRIUM);
                }
            },
            move |err| {
                stream_errored.store(true, Ordering::Release);
                tracing::warn!(
                    ?err,
                    "cpal output audio stream error; scheduling fallback reopen"
                );
            },
            None,
        )
        .map_err(|e| format!("build_output_stream failed: {e}"))
}

#[cfg(test)]
mod tests {
    use super::stream_reopen_backoff_ms;

    #[test]
    fn stream_reopen_backoff_is_monotonic_and_bounded() {
        let seq: Vec<u64> = (1..=8).map(stream_reopen_backoff_ms).collect();
        assert_eq!(seq, vec![150, 300, 600, 1_200, 1_500, 1_500, 1_500, 1_500]);
    }
}
