#![forbid(unsafe_code)]

//! Native Linux PipeWire voice microphone, call playback, and soundboard output (`pipewire` 0.10).
//!
//! Runs each stream on a dedicated OS thread with its own single-threaded `MainLoopRc` and
//! `StreamRc` (`v0_3_44`-compatible, zero `pw_stream_get_time` calls).
//!
//! Routing contract:
//! - `System Default` (`target_node_name == None`): omits `target.object`, `node.dont-fallback`,
//!   and `node.dont-reconnect` so PipeWire/WirePlumber binds directly to live
//!   `default.audio.source` / `default.audio.sink` (e.g., `easyeffects_source` / `easyeffects_sink`)
//!   and follows live default switches without stream rebuilds.
//! - Explicit pin (`target_node_name == Some(node)`): sets `target.object = node`,
//!   `node.dont-fallback = "true"`, and `node.dont-reconnect = "true"` so unplug/restart errors
//!   cleanly instead of silently routing onto the wrong device.

use std::{
    cell::{Cell, RefCell},
    io::Cursor,
    rc::Rc,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc, Arc,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use pipewire as pw;
use pw::{
    context::ContextRc,
    main_loop::MainLoopRc,
    properties::properties,
    spa::{
        param::{
            audio::{AudioFormat, AudioInfoRaw},
            format::{MediaSubtype, MediaType},
            format_utils, ParamType,
        },
        pod::{serialize::PodSerializer, Pod, Value as SpaValue},
        sys as spa_sys,
        utils::SpaTypes,
    },
    stream::{StreamFlags, StreamRc, StreamState},
};

use crate::{
    audio::{AudioChannels, LinearResampler, CANONICAL_AUDIO_SAMPLE_RATE_HZ},
    audio_watch::next_reconnect_attempt,
    hardware::AudioDeviceInfo,
    linux::pipewire_capture::ensure_pipewire_init,
};

/// PipeWire `node.name` for Ratrix voice microphone capture.
pub const PW_VOICE_MIC_NODE_NAME: &str = "ratrix-voice-mic";
/// PipeWire `node.name` for Ratrix voice/screenshare-audio playback.
pub const PW_VOICE_OUT_NODE_NAME: &str = "ratrix-voice-out";
/// PipeWire `node.name` for Ratrix soundboard playback.
pub const PW_SOUNDBOARD_OUT_NODE_NAME: &str = "ratrix-soundboard-out";
/// Target 10 ms call latency hint (WirePlumber/PipeWire may negotiate a different quantum).
pub const PW_CALL_NODE_LATENCY: &str = "480/48000";

const PW_STARTUP_TIMEOUT: Duration = Duration::from_secs(3);
/// Bounded per-callback output/capture frame cap (4096 frames ≈ 85.3 ms @ 48 kHz) so 1024/2048/4096
/// PipeWire quantums never truncate buffers or allocate on the RT thread.
pub const PW_PLAYBACK_MAX_CHUNK_FRAMES: usize = 4096;
/// Maximum capture source channels accommodated in the pre-allocated RT decode scratch buffer.
const PW_CAPTURE_MAX_SRC_CHANNELS: usize = 8;
const PW_REOPEN_POLL_MS: u64 = 25;
/// A connected (at least `Paused`) stream surviving this long restores the reconnect budget even
/// if it never reached `Streaming`.
const PW_HEALTHY_AFTER: Duration = Duration::from_secs(5);
/// Reconnect schedule totaling 14.75 s (~15 s) to survive `systemctl --user restart pipewire wireplumber`.
pub const PW_REOPEN_SCHEDULE_MS: [u64; 8] = [150, 300, 600, 1_200, 2_000, 3_000, 3_500, 4_000];
pub const PW_REOPEN_MAX_ATTEMPTS: usize = PW_REOPEN_SCHEDULE_MS.len();

/// Returns the bounded exponential backoff delay (ms) for 1-based reconnect `attempt`.
#[inline]
pub fn pw_reopen_backoff_ms(attempt: usize) -> u64 {
    let idx = attempt
        .saturating_sub(1)
        .min(PW_REOPEN_SCHEDULE_MS.len() - 1);
    PW_REOPEN_SCHEDULE_MS[idx]
}

/// PipeWire stream role determining `node.name`, `media.category`, and `media.role`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PwAudioRole {
    VoiceMic,
    VoiceOutput,
    SoundboardOutput,
}

impl PwAudioRole {
    #[inline]
    pub const fn node_name(self) -> &'static str {
        match self {
            Self::VoiceMic => PW_VOICE_MIC_NODE_NAME,
            Self::VoiceOutput => PW_VOICE_OUT_NODE_NAME,
            Self::SoundboardOutput => PW_SOUNDBOARD_OUT_NODE_NAME,
        }
    }

    #[inline]
    pub const fn media_category(self) -> &'static str {
        match self {
            Self::VoiceMic => "Capture",
            Self::VoiceOutput | Self::SoundboardOutput => "Playback",
        }
    }

    #[inline]
    pub const fn media_role(self) -> &'static str {
        match self {
            Self::VoiceMic | Self::VoiceOutput => "Communication",
            Self::SoundboardOutput => "Notification",
        }
    }

    #[inline]
    const fn thread_name(self) -> &'static str {
        match self {
            Self::VoiceMic => "ratrix-pw-voice-mic",
            Self::VoiceOutput => "ratrix-pw-voice-out",
            Self::SoundboardOutput => "ratrix-pw-sb-out",
        }
    }
}

/// Result of resolving a requested audio endpoint label to a PipeWire `node.name`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PwTargetResolution {
    SystemDefault,
    Pinned(String),
    Missing(String),
}

/// Resolves a user preference (`None`, `"System Default"`, display name, or `node.name`)
/// against probed PipeWire [`AudioDeviceInfo`] entries.
pub fn resolve_pw_target_node_name(
    devices: &[AudioDeviceInfo],
    requested: Option<&str>,
) -> PwTargetResolution {
    let Some(trimmed) = requested
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("System Default"))
    else {
        return PwTargetResolution::SystemDefault;
    };

    let matched = devices
        .iter()
        .find(|d| {
            d.node_name
                .as_deref()
                .is_some_and(|n| n.eq_ignore_ascii_case(trimmed))
        })
        .or_else(|| {
            devices
                .iter()
                .find(|d| d.name.eq_ignore_ascii_case(trimmed))
        })
        .or_else(|| {
            let low = trimmed.to_ascii_lowercase();
            devices
                .iter()
                .find(|d| d.name.to_ascii_lowercase().contains(&low))
        });

    match matched {
        Some(dev) => {
            PwTargetResolution::Pinned(dev.node_name.clone().unwrap_or_else(|| dev.name.clone()))
        }
        None => PwTargetResolution::Missing(trimmed.to_owned()),
    }
}

/// Builds PipeWire stream properties for voice capture, voice playback, or soundboard output.
///
/// Omits `target.object`, `node.dont-fallback`, and `node.dont-reconnect` when
/// `target_node_name` is `None` so PipeWire tracks live OS defaults automatically.
pub fn build_pw_audio_properties(
    role: PwAudioRole,
    target_node_name: Option<&str>,
) -> (&'static str, pw::properties::PropertiesBox) {
    let node_name = role.node_name();
    let mut props = properties! {
        *pw::keys::APP_NAME => "Ratrix",
        *pw::keys::MEDIA_TYPE => "Audio",
        *pw::keys::MEDIA_CATEGORY => role.media_category(),
        *pw::keys::MEDIA_ROLE => role.media_role(),
        *pw::keys::NODE_NAME => node_name,
        *pw::keys::NODE_LATENCY => PW_CALL_NODE_LATENCY,
    };
    if let Some(target) = target_node_name
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("System Default"))
    {
        props.insert(*pw::keys::TARGET_OBJECT, target);
        props.insert("node.dont-fallback", "true");
        props.insert("node.dont-reconnect", "true");
    }
    (node_name, props)
}

/// Serializes an `SPA_PARAM_EnumFormat` Pod requesting canonical 48 kHz `F32LE` PCM.
pub fn build_pw_audio_enum_format_pod(channels: AudioChannels) -> Result<Vec<u8>, String> {
    let mut audio_info = AudioInfoRaw::new();
    audio_info.set_format(AudioFormat::F32LE);
    audio_info.set_rate(CANONICAL_AUDIO_SAMPLE_RATE_HZ);
    audio_info.set_channels(channels.count() as u32);
    let mut position = [0u32; spa_sys::SPA_AUDIO_MAX_CHANNELS as usize];
    match channels {
        AudioChannels::Mono => {
            position[0] = spa_sys::SPA_AUDIO_CHANNEL_MONO;
        }
        AudioChannels::Stereo => {
            position[0] = spa_sys::SPA_AUDIO_CHANNEL_FL;
            position[1] = spa_sys::SPA_AUDIO_CHANNEL_FR;
        }
    }
    audio_info.set_position(position);
    let obj = pw::spa::pod::Object {
        type_: SpaTypes::ObjectParamFormat.as_raw(),
        id: ParamType::EnumFormat.as_raw(),
        properties: audio_info.into(),
    };
    let (cursor, _) = PodSerializer::serialize(Cursor::new(Vec::new()), &SpaValue::Object(obj))
        .map_err(|err| format!("Failed serializing PipeWire audio format Pod: {err}"))?;
    Ok(cursor.into_inner())
}

/// Startup failure classification allowing callers to fall back to `cpal` ALSA only when the
/// PipeWire daemon itself is unreachable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PwAudioOpenError {
    DaemonUnavailable(String),
    DeviceError(String),
}

impl std::fmt::Display for PwAudioOpenError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::DaemonUnavailable(msg) | Self::DeviceError(msg) => f.write_str(msg),
        }
    }
}

/// Dynamic target resolver invoked during initial connect and daemon-restart / unplug reopens.
///
/// Returns `(target_node_name, fallback_to_default)` where `allow_fallback` is `true` on later
/// retry attempts if a pinned device remains unplugged.
pub type PwTargetResolver = Arc<dyn Fn(usize) -> Option<String> + Send + Sync + 'static>;

enum PwAudioControl {
    Stop,
    SetActive(bool),
}

fn send_stop_once(
    ctrl_tx: &pw::channel::Sender<PwAudioControl>,
    stop_flag: &AtomicBool,
    stop_sent: &AtomicBool,
) {
    stop_flag.store(true, Ordering::Release);
    if !stop_sent.swap(true, Ordering::AcqRel) {
        let _ = ctrl_tx.send(PwAudioControl::Stop);
    }
}

/// Handle controlling a running native PipeWire voice or soundboard stream thread.
pub struct PwAudioStreamHandle {
    ctrl_tx: Arc<pw::channel::Sender<PwAudioControl>>,
    stop_flag: Arc<AtomicBool>,
    stop_sent: Arc<AtomicBool>,
    alive: Arc<AtomicBool>,
    reconnects: Arc<AtomicU64>,
    join_handle: Option<JoinHandle<()>>,
}

impl PwAudioStreamHandle {
    /// Monotonic count of internal reconnects. Consumers compare it between reads to discard
    /// state (echo canceller, partial frames) that belongs to the previous stream.
    #[inline]
    pub fn reconnect_generation(&self) -> u64 {
        self.reconnects.load(Ordering::Acquire)
    }

    #[inline]
    pub fn signal_stop(&self) {
        send_stop_once(&self.ctrl_tx, &self.stop_flag, &self.stop_sent);
    }

    #[inline]
    pub fn set_active(&self, active: bool) -> Result<(), String> {
        if !self.is_alive() {
            return Err("PipeWire stream worker is no longer running".to_owned());
        }
        self.ctrl_tx
            .send(PwAudioControl::SetActive(active))
            .map_err(|_| "PipeWire stream control channel closed".to_owned())
    }

    #[inline]
    pub fn is_alive(&self) -> bool {
        self.alive.load(Ordering::Acquire)
    }

    /// Consumes the join handle for async teardown (`spawn_blocking` join).
    pub fn take_join_handle(&mut self) -> Option<JoinHandle<()>> {
        self.join_handle.take()
    }

    pub fn stop_blocking(&mut self) {
        self.signal_stop();
        if let Some(handle) = self.join_handle.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for PwAudioStreamHandle {
    fn drop(&mut self) {
        self.signal_stop();
    }
}

struct AliveGuard(Arc<AtomicBool>);

impl Drop for AliveGuard {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

fn sleep_interruptible(stop_flag: &AtomicBool, total_ms: u64) -> bool {
    let mut waited = 0u64;
    while waited < total_ms {
        if stop_flag.load(Ordering::Acquire) {
            return false;
        }
        let step = PW_REOPEN_POLL_MS.min(total_ms - waited);
        thread::sleep(Duration::from_millis(step));
        waited += step;
    }
    !stop_flag.load(Ordering::Acquire)
}

/// Callback receiving canonical 48 kHz `f32` interleaved capture samples.
pub type PwCaptureCallback = Box<dyn FnMut(&[f32]) + Send + 'static>;
/// Callback filling canonical 48 kHz `f32` interleaved playback samples.
pub type PwPlaybackCallback = Box<dyn FnMut(&mut [f32]) + Send + 'static>;

/// Starts a native PipeWire voice microphone capture stream (`ratrix-voice-mic`).
///
/// `on_pcm` receives canonical 48 kHz `f32` interleaved samples in the requested `channels`
/// layout on the dedicated `ratrix-pw-voice-mic` OS thread.
pub fn start_pipewire_mic_capture(
    channels: AudioChannels,
    target_resolver: PwTargetResolver,
    on_pcm: PwCaptureCallback,
) -> Result<PwAudioStreamHandle, PwAudioOpenError> {
    spawn_pw_audio_thread(
        PwAudioRole::VoiceMic,
        channels,
        target_resolver,
        PwStreamMode::Capture(on_pcm),
    )
}

/// Starts a native PipeWire audio playback stream (`ratrix-voice-out` or `ratrix-soundboard-out`).
///
/// `fill_pcm` fills canonical 48 kHz `f32` interleaved samples in the requested `channels` layout
/// on the dedicated PipeWire OS thread.
pub fn start_pipewire_audio_output(
    role: PwAudioRole,
    channels: AudioChannels,
    target_resolver: PwTargetResolver,
    fill_pcm: PwPlaybackCallback,
) -> Result<PwAudioStreamHandle, PwAudioOpenError> {
    debug_assert_ne!(role, PwAudioRole::VoiceMic);
    spawn_pw_audio_thread(
        role,
        channels,
        target_resolver,
        PwStreamMode::Playback(fill_pcm),
    )
}

enum PwStreamMode {
    Capture(PwCaptureCallback),
    Playback(PwPlaybackCallback),
}

fn spawn_pw_audio_thread(
    role: PwAudioRole,
    channels: AudioChannels,
    target_resolver: PwTargetResolver,
    mode: PwStreamMode,
) -> Result<PwAudioStreamHandle, PwAudioOpenError> {
    let (ctrl_tx, ctrl_rx) = pw::channel::channel::<PwAudioControl>();
    let ctrl_tx = Arc::new(ctrl_tx);
    let stop_flag = Arc::new(AtomicBool::new(false));
    let stop_sent = Arc::new(AtomicBool::new(false));
    let alive = Arc::new(AtomicBool::new(true));
    let reconnects = Arc::new(AtomicU64::new(0));
    let (ready_tx, ready_rx) = mpsc::sync_channel::<Result<(), PwAudioOpenError>>(1);

    let stop_worker = Arc::clone(&stop_flag);
    let alive_worker = Arc::clone(&alive);
    let reconnects_worker = Arc::clone(&reconnects);
    let join_handle = thread::Builder::new()
        .name(role.thread_name().to_owned())
        .spawn(move || {
            run_pw_audio_worker(
                role,
                channels,
                target_resolver,
                mode,
                ctrl_rx,
                stop_worker,
                alive_worker,
                reconnects_worker,
                ready_tx,
            );
        })
        .map_err(|err| {
            PwAudioOpenError::DeviceError(format!(
                "failed spawning {} thread: {err}",
                role.thread_name()
            ))
        })?;

    match ready_rx.recv_timeout(PW_STARTUP_TIMEOUT) {
        Ok(Ok(())) => Ok(PwAudioStreamHandle {
            ctrl_tx,
            stop_flag,
            stop_sent,
            alive,
            reconnects,
            join_handle: Some(join_handle),
        }),
        Ok(Err(err)) => {
            send_stop_once(&ctrl_tx, &stop_flag, &stop_sent);
            let _ = join_handle.join();
            Err(err)
        }
        Err(_) => {
            send_stop_once(&ctrl_tx, &stop_flag, &stop_sent);
            let _ = join_handle.join();
            Err(PwAudioOpenError::DaemonUnavailable(format!(
                "{} timed out connecting to PipeWire",
                role.node_name()
            )))
        }
    }
}

struct PwCaptureState {
    info: AudioInfoRaw,
    negotiated: bool,
    resampler: Option<LinearResampler>,
    last_rate: u32,
    decode_scratch: Vec<f32>,
    convert_scratch: Vec<f32>,
    resample_scratch: Vec<f32>,
    on_pcm: PwCaptureCallback,
}

/// Zero-allocation PipeWire PCM byte decoder writing into a pre-allocated `out` buffer capped to
/// `out.capacity()`.
fn decode_pw_audio_bytes_into_bounded(
    format: AudioFormat,
    bytes: &[u8],
    out: &mut Vec<f32>,
) -> bool {
    out.clear();
    let cap = out.capacity();
    if cap == 0 || bytes.is_empty() {
        return false;
    }
    match format {
        AudioFormat::S16LE => {
            if !bytes.len().is_multiple_of(2) {
                return false;
            }
            let (chunks, _) = bytes.as_chunks::<2>();
            let n = chunks.len().min(cap);
            for &c in &chunks[..n] {
                let s = i16::from_le_bytes(c);
                out.push((f32::from(s) / 32_768.0).clamp(-1.0, 1.0));
            }
            true
        }
        AudioFormat::S32LE => {
            if !bytes.len().is_multiple_of(4) {
                return false;
            }
            let (chunks, _) = bytes.as_chunks::<4>();
            let n = chunks.len().min(cap);
            for &c in &chunks[..n] {
                let s = i32::from_le_bytes(c);
                out.push((s as f64 / 2_147_483_648.0).clamp(-1.0, 1.0) as f32);
            }
            true
        }
        // Default / `AudioFormat::F32LE`
        _ => {
            if !bytes.len().is_multiple_of(4) {
                return false;
            }
            let (chunks, _) = bytes.as_chunks::<4>();
            let n = chunks.len().min(cap);
            for &c in &chunks[..n] {
                out.push(f32::from_le_bytes(c));
            }
            true
        }
    }
}

/// Zero-allocation channel converter writing into pre-allocated `out` capped to `out.capacity()`.
///
/// Preserves 2-channel Stereo PCM completely intact without downmixing when `AudioChannels::Stereo`
/// is requested, and duplicates 1-channel mono inputs identically onto `[L, R]` (`x -> [x, x]`).
pub(crate) fn convert_pw_channels_into_bounded(
    samples: &[f32],
    src_channels: usize,
    dst_channels: AudioChannels,
    out: &mut Vec<f32>,
) -> bool {
    out.clear();
    if src_channels == 0 || !samples.len().is_multiple_of(src_channels) {
        return false;
    }
    let dst_ch = dst_channels.count();
    let max_frames = out.capacity() / dst_ch;
    let frames = (samples.len() / src_channels).min(max_frames);
    if frames == 0 {
        return false;
    }
    match dst_channels {
        AudioChannels::Stereo => match src_channels {
            2 => {
                out.extend_from_slice(&samples[..frames * 2]);
            }
            1 => {
                for &s in &samples[..frames] {
                    out.push(s);
                    out.push(s);
                }
            }
            _ => {
                for frame in samples[..frames * src_channels].chunks_exact(src_channels) {
                    out.push(frame[0]);
                    out.push(frame[1]);
                }
            }
        },
        AudioChannels::Mono => match src_channels {
            1 => {
                out.extend_from_slice(&samples[..frames]);
            }
            2 => {
                for pair in samples[..frames * 2].as_chunks::<2>().0 {
                    out.push(0.5 * (pair[0] + pair[1]));
                }
            }
            _ => {
                for frame in samples[..frames * src_channels].chunks_exact(src_channels) {
                    out.push(0.5 * (frame[0] + frame[1]));
                }
            }
        },
    }
    true
}

struct PwPlaybackState {
    scratch: Vec<f32>,
    fill_pcm: PwPlaybackCallback,
}

enum PwWorkerRunResult {
    Stopped,
    StreamLost {
        daemon_lost: bool,
        was_healthy: bool,
        reason: String,
    },
}

/// Health of one stream attempt, read after its main loop exits to decide the reconnect budget.
#[derive(Default)]
struct PwAttemptHealth {
    streamed: Cell<bool>,
    connected_since: Cell<Option<Instant>>,
}

impl PwAttemptHealth {
    fn note_state(&self, state: &StreamState) {
        if !matches!(state, StreamState::Paused | StreamState::Streaming) {
            return;
        }
        if self.connected_since.get().is_none() {
            self.connected_since.set(Some(Instant::now()));
        }
        if matches!(state, StreamState::Streaming) {
            self.streamed.set(true);
        }
    }

    fn is_healthy(&self) -> bool {
        self.streamed.get()
            || self
                .connected_since
                .get()
                .is_some_and(|since| since.elapsed() > PW_HEALTHY_AFTER)
    }
}

#[allow(clippy::too_many_arguments)]
fn run_pw_audio_worker(
    role: PwAudioRole,
    channels: AudioChannels,
    target_resolver: PwTargetResolver,
    mut mode: PwStreamMode,
    ctrl_rx: pw::channel::Receiver<PwAudioControl>,
    stop_flag: Arc<AtomicBool>,
    alive: Arc<AtomicBool>,
    reconnects: Arc<AtomicU64>,
    ready_tx: mpsc::SyncSender<Result<(), PwAudioOpenError>>,
) {
    let _alive_guard = AliveGuard(alive);
    ensure_pipewire_init();

    let format_bytes = match build_pw_audio_enum_format_pod(channels) {
        Ok(b) => b,
        Err(err) => {
            let _ = ready_tx.send(Err(PwAudioOpenError::DeviceError(err)));
            return;
        }
    };

    let mainloop = match MainLoopRc::new(None) {
        Ok(m) => m,
        Err(err) => {
            let _ = ready_tx.send(Err(PwAudioOpenError::DaemonUnavailable(format!(
                "PipeWire MainLoop unavailable: {err}"
            ))));
            return;
        }
    };
    let context = match ContextRc::new(&mainloop, None) {
        Ok(c) => c,
        Err(err) => {
            let _ = ready_tx.send(Err(PwAudioOpenError::DaemonUnavailable(format!(
                "PipeWire Context unavailable: {err}"
            ))));
            return;
        }
    };

    let active_stream_cell: Rc<RefCell<Option<StreamRc>>> = Rc::new(RefCell::new(None));
    let active_ctrl = Rc::clone(&active_stream_cell);
    let ml_ctrl = mainloop.clone();
    let stop_ctrl = Arc::clone(&stop_flag);
    let _ctrl_listener = ctrl_rx.attach(mainloop.loop_(), move |msg| match msg {
        PwAudioControl::Stop => {
            stop_ctrl.store(true, Ordering::Release);
            ml_ctrl.quit();
        }
        PwAudioControl::SetActive(active) => {
            if let Some(ref stream) = *active_ctrl.borrow() {
                let _ = stream.set_active(active);
            }
        }
    });

    let mut ready_tx = Some(ready_tx);
    let mut attempt = 0usize;

    while !stop_flag.load(Ordering::Acquire) {
        let target_node = target_resolver(attempt);
        let run_res = run_single_pw_stream_attempt(
            role,
            channels,
            &mainloop,
            &context,
            &format_bytes,
            target_node.as_deref(),
            &mut mode,
            &active_stream_cell,
            &stop_flag,
            &reconnects,
            &mut ready_tx,
        );

        match run_res {
            PwWorkerRunResult::Stopped => break,
            PwWorkerRunResult::StreamLost {
                daemon_lost,
                was_healthy,
                reason,
            } => {
                if let Some(tx) = ready_tx.take() {
                    let err = if daemon_lost {
                        PwAudioOpenError::DaemonUnavailable(reason)
                    } else {
                        PwAudioOpenError::DeviceError(reason)
                    };
                    let _ = tx.send(Err(err));
                    break;
                }
                if stop_flag.load(Ordering::Acquire) {
                    break;
                }
                attempt = next_reconnect_attempt(attempt, was_healthy);
                if attempt > PW_REOPEN_MAX_ATTEMPTS {
                    tracing::warn!(
                        node = role.node_name(),
                        attempts = PW_REOPEN_MAX_ATTEMPTS,
                        %reason,
                        "PipeWire audio stream exhausted reconnect budget; exiting worker"
                    );
                    break;
                }
                let delay_ms = pw_reopen_backoff_ms(attempt);
                tracing::warn!(
                    node = role.node_name(),
                    attempt,
                    delay_ms,
                    daemon_lost,
                    %reason,
                    "PipeWire audio stream lost; scheduling bounded reconnect"
                );
                if !sleep_interruptible(&stop_flag, delay_ms) {
                    break;
                }
            }
        }
    }

    drop(active_stream_cell.borrow_mut().take());
    drop(_ctrl_listener);
    drop(context);
    drop(mainloop);
}

#[allow(clippy::too_many_arguments)]
fn run_single_pw_stream_attempt(
    role: PwAudioRole,
    channels: AudioChannels,
    mainloop: &MainLoopRc,
    context: &ContextRc,
    format_bytes: &[u8],
    target_node_name: Option<&str>,
    mode: &mut PwStreamMode,
    active_stream_cell: &Rc<RefCell<Option<StreamRc>>>,
    stop_flag: &Arc<AtomicBool>,
    reconnects: &AtomicU64,
    ready_tx: &mut Option<mpsc::SyncSender<Result<(), PwAudioOpenError>>>,
) -> PwWorkerRunResult {
    let core = match context.connect_rc(None) {
        Ok(c) => c,
        Err(err) => {
            return PwWorkerRunResult::StreamLost {
                daemon_lost: true,
                was_healthy: false,
                reason: format!("no pipewire daemon connection: {err}"),
            };
        }
    };

    let daemon_lost = Rc::new(RefCell::new(None::<String>));
    let daemon_lost_cb = Rc::clone(&daemon_lost);
    let ml_core_err = mainloop.clone();
    let _core_listener = core
        .add_listener_local()
        .error(move |id, _seq, res, message| {
            // Fatal server disconnect (`-EPIPE`, `-ECONNRESET`, `-EIO`).
            if id == pw::core::PW_ID_CORE && matches!(res, -32 | -104 | -5) {
                *daemon_lost_cb.borrow_mut() =
                    Some(format!("PipeWire server shut down ({res}): {message}"));
                ml_core_err.quit();
            }
        })
        .register();

    let (stream_name, props) = build_pw_audio_properties(role, target_node_name);
    let stream = match StreamRc::new(core.clone(), stream_name, props) {
        Ok(s) => s,
        Err(err) => {
            return PwWorkerRunResult::StreamLost {
                daemon_lost: false,
                was_healthy: false,
                reason: format!("PipeWire StreamRc failed for {stream_name}: {err}"),
            };
        }
    };

    let stream_exit = Rc::new(RefCell::new(None::<String>));
    let exit_state = Rc::clone(&stream_exit);
    let ml_state = mainloop.clone();
    let stop_state = Arc::clone(stop_flag);
    let health = Rc::new(PwAttemptHealth::default());
    let health_state = Rc::clone(&health);

    // Move callback closure out temporarily and restore it after the listener drops so reconnects
    // reuse the exact same ring consumer/producer state with zero dropped setup.
    match mode {
        PwStreamMode::Capture(on_pcm_slot) => {
            let on_pcm = std::mem::replace(on_pcm_slot, Box::new(|_| {}));
            let dst_ch = channels.count();
            let state = Rc::new(RefCell::new(PwCaptureState {
                info: AudioInfoRaw::new(),
                negotiated: false,
                resampler: None,
                last_rate: 0,
                decode_scratch: Vec::with_capacity(
                    PW_PLAYBACK_MAX_CHUNK_FRAMES * PW_CAPTURE_MAX_SRC_CHANNELS,
                ),
                convert_scratch: Vec::with_capacity(PW_PLAYBACK_MAX_CHUNK_FRAMES * dst_ch),
                resample_scratch: Vec::with_capacity(PW_PLAYBACK_MAX_CHUNK_FRAMES * dst_ch * 2),
                on_pcm,
            }));
            let state_out = Rc::clone(&state);
            let reg = stream
                .add_local_listener_with_user_data(state)
                .state_changed(move |_, _, old, new| {
                    health_state.note_state(&new);
                    match new {
                        StreamState::Error(ref err) => {
                            if !stop_state.load(Ordering::Acquire) {
                                *exit_state.borrow_mut() = Some(err.clone());
                            }
                            ml_state.quit();
                        }
                        StreamState::Unconnected
                            if matches!(old, StreamState::Streaming | StreamState::Paused) =>
                        {
                            if !stop_state.load(Ordering::Acquire) {
                                *exit_state.borrow_mut() =
                                    Some("PipeWire input stream disconnected".to_owned());
                            }
                            ml_state.quit();
                        }
                        _ => {}
                    }
                })
                .param_changed(move |_, user_data, id, param| {
                    let Some(param) = param else {
                        return;
                    };
                    if id != ParamType::Format.as_raw() {
                        return;
                    }
                    let Ok((media_type, media_subtype)) = format_utils::parse_format(param) else {
                        return;
                    };
                    if media_type != MediaType::Audio || media_subtype != MediaSubtype::Raw {
                        return;
                    }
                    let mut st = user_data.borrow_mut();
                    if st.info.parse(param).is_err() {
                        return;
                    }
                    let rate = st.info.rate().max(1);
                    if rate != CANONICAL_AUDIO_SAMPLE_RATE_HZ && rate != st.last_rate {
                        st.resampler =
                            LinearResampler::new(channels, rate, CANONICAL_AUDIO_SAMPLE_RATE_HZ)
                                .ok();
                        st.last_rate = rate;
                    } else if rate == CANONICAL_AUDIO_SAMPLE_RATE_HZ {
                        st.resampler = None;
                        st.last_rate = rate;
                    }
                    st.negotiated = true;
                })
                .process(move |stream, user_data| {
                    let mut st = user_data.borrow_mut();
                    if !st.negotiated {
                        return;
                    }
                    let src_channels = st.info.channels() as usize;
                    let src_rate = st.info.rate();
                    if src_channels == 0 || src_rate == 0 {
                        return;
                    }
                    let Some(mut buffer) = stream.dequeue_buffer() else {
                        return;
                    };
                    let Some(data) = buffer.datas_mut().first_mut() else {
                        return;
                    };
                    let offset = data.chunk().offset() as usize;
                    let size = data.chunk().size() as usize;
                    if size == 0 {
                        return;
                    }
                    let Some(raw) = data.data() else {
                        return;
                    };
                    let Some(end) = offset.checked_add(size) else {
                        return;
                    };
                    let Some(bytes) = raw.get(offset..end) else {
                        return;
                    };
                    let fmt = st.info.format();
                    let PwCaptureState {
                        decode_scratch,
                        convert_scratch,
                        resample_scratch,
                        resampler,
                        on_pcm,
                        ..
                    } = &mut *st;
                    if !decode_pw_audio_bytes_into_bounded(fmt, bytes, decode_scratch) {
                        return;
                    }
                    if !convert_pw_channels_into_bounded(
                        decode_scratch,
                        src_channels,
                        channels,
                        convert_scratch,
                    ) {
                        return;
                    }
                    let canonical: &[f32] = if src_rate == CANONICAL_AUDIO_SAMPLE_RATE_HZ {
                        convert_scratch.as_slice()
                    } else if let Some(rs) = resampler.as_mut() {
                        if rs
                            .process_into_bounded(convert_scratch, resample_scratch)
                            .is_err()
                        {
                            return;
                        }
                        resample_scratch.as_slice()
                    } else {
                        return;
                    };
                    if !canonical.is_empty() {
                        (on_pcm)(canonical);
                    }
                })
                .register();
            match reg {
                Ok(listener) => {
                    let res = connect_and_run_pw_stream(
                        role,
                        pw::spa::utils::Direction::Input,
                        stream,
                        format_bytes,
                        target_node_name,
                        mainloop,
                        active_stream_cell,
                        stop_flag,
                        reconnects,
                        ready_tx,
                    );
                    drop(listener);
                    let restored =
                        std::mem::replace(&mut state_out.borrow_mut().on_pcm, Box::new(|_| {}));
                    *on_pcm_slot = restored;
                    drop(state_out);
                    finish_pw_attempt(res, &daemon_lost, &stream_exit, &health, stop_flag)
                }
                Err(err) => {
                    let restored =
                        std::mem::replace(&mut state_out.borrow_mut().on_pcm, Box::new(|_| {}));
                    *on_pcm_slot = restored;
                    PwWorkerRunResult::StreamLost {
                        daemon_lost: false,
                        was_healthy: false,
                        reason: format!("PipeWire listener registration failed: {err}"),
                    }
                }
            }
        }
        PwStreamMode::Playback(fill_pcm_slot) => {
            let fill_pcm = std::mem::replace(fill_pcm_slot, Box::new(|_| {}));
            let ch_count = channels.count();
            let stride = ch_count * std::mem::size_of::<f32>();
            let state = Rc::new(RefCell::new(PwPlaybackState {
                scratch: vec![0.0_f32; PW_PLAYBACK_MAX_CHUNK_FRAMES * ch_count],
                fill_pcm,
            }));
            let state_out = Rc::clone(&state);
            let reg = stream
                .add_local_listener_with_user_data(state)
                .state_changed(move |_, _, old, new| {
                    health_state.note_state(&new);
                    match new {
                        StreamState::Error(ref err) => {
                            if !stop_state.load(Ordering::Acquire) {
                                *exit_state.borrow_mut() = Some(err.clone());
                            }
                            ml_state.quit();
                        }
                        StreamState::Unconnected
                            if matches!(old, StreamState::Streaming | StreamState::Paused) =>
                        {
                            if !stop_state.load(Ordering::Acquire) {
                                *exit_state.borrow_mut() =
                                    Some("PipeWire output stream disconnected".to_owned());
                            }
                            ml_state.quit();
                        }
                        _ => {}
                    }
                })
                .process(move |stream, user_data| {
                    let Some(mut buffer) = stream.dequeue_buffer() else {
                        return;
                    };
                    let Some(data) = buffer.datas_mut().first_mut() else {
                        return;
                    };
                    let n_frames = if let Some(slice) = data.data() {
                        let mut st = user_data.borrow_mut();
                        let scratch_max_frames = st.scratch.len() / ch_count;
                        let max_frames = (slice.len() / stride)
                            .min(PW_PLAYBACK_MAX_CHUNK_FRAMES)
                            .min(scratch_max_frames);
                        let n_samples = max_frames * ch_count;
                        let PwPlaybackState { scratch, fill_pcm } = &mut *st;
                        fill_pcm(&mut scratch[..n_samples]);
                        for (dst, &sample) in slice[..n_frames_bytes(max_frames, stride)]
                            .as_chunks_mut::<4>()
                            .0
                            .iter_mut()
                            .zip(scratch[..n_samples].iter())
                        {
                            let clean = if sample.is_finite() {
                                sample.clamp(-1.0, 1.0)
                            } else {
                                0.0
                            };
                            *dst = clean.to_le_bytes();
                        }
                        max_frames
                    } else {
                        0
                    };
                    let chunk = data.chunk_mut();
                    *chunk.offset_mut() = 0;
                    *chunk.stride_mut() = stride as i32;
                    *chunk.size_mut() = n_frames_bytes(n_frames, stride) as u32;
                })
                .register();
            match reg {
                Ok(listener) => {
                    let res = connect_and_run_pw_stream(
                        role,
                        pw::spa::utils::Direction::Output,
                        stream,
                        format_bytes,
                        target_node_name,
                        mainloop,
                        active_stream_cell,
                        stop_flag,
                        reconnects,
                        ready_tx,
                    );
                    drop(listener);
                    let restored =
                        std::mem::replace(&mut state_out.borrow_mut().fill_pcm, Box::new(|_| {}));
                    *fill_pcm_slot = restored;
                    drop(state_out);
                    finish_pw_attempt(res, &daemon_lost, &stream_exit, &health, stop_flag)
                }
                Err(err) => {
                    let restored =
                        std::mem::replace(&mut state_out.borrow_mut().fill_pcm, Box::new(|_| {}));
                    *fill_pcm_slot = restored;
                    PwWorkerRunResult::StreamLost {
                        daemon_lost: false,
                        was_healthy: false,
                        reason: format!("PipeWire listener registration failed: {err}"),
                    }
                }
            }
        }
    }
}

#[inline]
const fn n_frames_bytes(frames: usize, stride: usize) -> usize {
    frames * stride
}

#[allow(clippy::too_many_arguments)]
fn connect_and_run_pw_stream(
    role: PwAudioRole,
    direction: pw::spa::utils::Direction,
    stream: StreamRc,
    format_bytes: &[u8],
    target_node_name: Option<&str>,
    mainloop: &MainLoopRc,
    active_stream_cell: &Rc<RefCell<Option<StreamRc>>>,
    stop_flag: &AtomicBool,
    reconnects: &AtomicU64,
    ready_tx: &mut Option<mpsc::SyncSender<Result<(), PwAudioOpenError>>>,
) -> Result<(), String> {
    let Some(pod) = Pod::from_bytes(format_bytes) else {
        return Err("Invalid PipeWire audio format Pod".to_owned());
    };
    let mut params = [pod];
    stream
        .connect(
            direction,
            None,
            StreamFlags::AUTOCONNECT | StreamFlags::MAP_BUFFERS,
            &mut params,
        )
        .map_err(|err| {
            format!(
                "PipeWire stream.connect failed for {}: {err}",
                role.node_name()
            )
        })?;

    tracing::info!(
        node = role.node_name(),
        role = role.media_role(),
        target = ?target_node_name,
        follows_default = target_node_name.is_none(),
        "Opened native PipeWire audio stream"
    );

    if let Some(tx) = ready_tx.take() {
        let _ = tx.send(Ok(()));
    } else {
        // Bumped before the main loop runs, so no new-stream samples precede the new value.
        reconnects.fetch_add(1, Ordering::Release);
    }

    *active_stream_cell.borrow_mut() = Some(stream);
    if !stop_flag.load(Ordering::Acquire) {
        mainloop.run();
    }
    if let Some(stream) = active_stream_cell.borrow_mut().take() {
        let _ = stream.set_active(false);
        let _ = stream.disconnect();
        drop(stream);
    }
    Ok(())
}

fn finish_pw_attempt(
    connect_res: Result<(), String>,
    daemon_lost: &RefCell<Option<String>>,
    stream_exit: &RefCell<Option<String>>,
    health: &PwAttemptHealth,
    stop_flag: &AtomicBool,
) -> PwWorkerRunResult {
    if stop_flag.load(Ordering::Acquire) {
        return PwWorkerRunResult::Stopped;
    }
    let was_healthy = health.is_healthy();
    if let Err(err) = connect_res {
        return PwWorkerRunResult::StreamLost {
            daemon_lost: false,
            was_healthy,
            reason: err,
        };
    }
    if let Some(reason) = daemon_lost.borrow().clone() {
        return PwWorkerRunResult::StreamLost {
            daemon_lost: true,
            was_healthy,
            reason,
        };
    }
    if let Some(reason) = stream_exit.borrow().clone() {
        return PwWorkerRunResult::StreamLost {
            daemon_lost: false,
            was_healthy,
            reason,
        };
    }
    PwWorkerRunResult::Stopped
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hardware::AudioDeviceDirection;

    #[test]
    fn pw_audio_properties_omit_target_for_default_and_pin_strictly_when_specified() {
        let (mic_name, mic_default) = build_pw_audio_properties(PwAudioRole::VoiceMic, None);
        assert_eq!(mic_name, PW_VOICE_MIC_NODE_NAME);
        assert_eq!(
            mic_default.get(*pw::keys::NODE_NAME),
            Some("ratrix-voice-mic")
        );
        assert_eq!(mic_default.get(*pw::keys::MEDIA_CATEGORY), Some("Capture"));
        assert_eq!(
            mic_default.get(*pw::keys::MEDIA_ROLE),
            Some("Communication")
        );
        assert_eq!(mic_default.get(*pw::keys::NODE_LATENCY), Some("480/48000"));
        assert_eq!(mic_default.get(*pw::keys::TARGET_OBJECT), None);
        assert_eq!(mic_default.get("node.dont-fallback"), None);
        assert_eq!(mic_default.get("node.dont-reconnect"), None);

        let (out_name, out_pinned) =
            build_pw_audio_properties(PwAudioRole::VoiceOutput, Some("easyeffects_sink"));
        assert_eq!(out_name, PW_VOICE_OUT_NODE_NAME);
        assert_eq!(out_pinned.get(*pw::keys::MEDIA_CATEGORY), Some("Playback"));
        assert_eq!(out_pinned.get(*pw::keys::MEDIA_ROLE), Some("Communication"));
        assert_eq!(
            out_pinned.get(*pw::keys::TARGET_OBJECT),
            Some("easyeffects_sink")
        );
        assert_eq!(out_pinned.get("node.dont-fallback"), Some("true"));
        assert_eq!(out_pinned.get("node.dont-reconnect"), Some("true"));

        let (sb_name, sb_default) =
            build_pw_audio_properties(PwAudioRole::SoundboardOutput, Some("System Default"));
        assert_eq!(sb_name, PW_SOUNDBOARD_OUT_NODE_NAME);
        assert_eq!(sb_default.get(*pw::keys::MEDIA_CATEGORY), Some("Playback"));
        assert_eq!(sb_default.get(*pw::keys::MEDIA_ROLE), Some("Notification"));
        assert_eq!(sb_default.get(*pw::keys::TARGET_OBJECT), None);
        assert_eq!(sb_default.get("node.dont-fallback"), None);
    }

    #[test]
    fn resolve_pw_target_node_name_handles_default_exact_description_and_missing() {
        let devices = vec![
            AudioDeviceInfo {
                name: "EasyEffects Source".to_owned(),
                direction: AudioDeviceDirection::Input,
                is_default: true,
                node_name: Some("easyeffects_source".to_owned()),
                is_virtual: true,
            },
            AudioDeviceInfo {
                name: "USB Studio Mic".to_owned(),
                direction: AudioDeviceDirection::Input,
                is_default: false,
                node_name: Some("alsa_input.usb-studio-mic".to_owned()),
                is_virtual: false,
            },
        ];

        assert_eq!(
            resolve_pw_target_node_name(&devices, None),
            PwTargetResolution::SystemDefault
        );
        assert_eq!(
            resolve_pw_target_node_name(&devices, Some("System Default")),
            PwTargetResolution::SystemDefault
        );
        assert_eq!(
            resolve_pw_target_node_name(&devices, Some("EasyEffects Source")),
            PwTargetResolution::Pinned("easyeffects_source".to_owned())
        );
        assert_eq!(
            resolve_pw_target_node_name(&devices, Some("alsa_input.usb-studio-mic")),
            PwTargetResolution::Pinned("alsa_input.usb-studio-mic".to_owned())
        );
        assert_eq!(
            resolve_pw_target_node_name(&devices, Some("Unplugged Headset")),
            PwTargetResolution::Missing("Unplugged Headset".to_owned())
        );
    }

    #[test]
    fn pw_audio_enum_format_pod_serializes_48k_f32le_mono_and_stereo() {
        let mono_bytes =
            build_pw_audio_enum_format_pod(AudioChannels::Mono).expect("mono pod serializes");
        let mono_pod = Pod::from_bytes(&mono_bytes).expect("valid mono pod");
        let mut mono_info = AudioInfoRaw::new();
        mono_info.parse(mono_pod).expect("parse mono pod");
        assert_eq!(mono_info.format(), AudioFormat::F32LE);
        assert_eq!(mono_info.rate(), CANONICAL_AUDIO_SAMPLE_RATE_HZ);
        assert_eq!(mono_info.channels(), 1);
        assert_eq!(mono_info.position()[0], spa_sys::SPA_AUDIO_CHANNEL_MONO);

        let stereo_bytes =
            build_pw_audio_enum_format_pod(AudioChannels::Stereo).expect("stereo pod serializes");
        let stereo_pod = Pod::from_bytes(&stereo_bytes).expect("valid stereo pod");
        let mut stereo_info = AudioInfoRaw::new();
        stereo_info.parse(stereo_pod).expect("parse stereo pod");
        assert_eq!(stereo_info.channels(), 2);
        assert_eq!(stereo_info.position()[0], spa_sys::SPA_AUDIO_CHANNEL_FL);
        assert_eq!(stereo_info.position()[1], spa_sys::SPA_AUDIO_CHANNEL_FR);
    }

    #[test]
    fn pw_reopen_backoff_covers_pipewire_restart_window() {
        let seq: Vec<u64> = (1..=PW_REOPEN_MAX_ATTEMPTS)
            .map(pw_reopen_backoff_ms)
            .collect();
        let total_ms: u64 = seq.iter().sum();
        assert!(
            (14_000..=16_000).contains(&total_ms),
            "expected ~15 s restart budget, got {total_ms} ms"
        );
        assert_eq!(
            pw_reopen_backoff_ms(99),
            *PW_REOPEN_SCHEDULE_MS.last().unwrap()
        );
    }

    #[test]
    fn pw_playback_max_chunk_frames_covers_2048_and_stereo_passthrough_avoids_downmix() {
        const {
            assert!(
                PW_PLAYBACK_MAX_CHUNK_FRAMES >= 2048,
                "PipeWire playback chunk cap must accommodate 2048+ frame quantums"
            );
        }

        let mut out = Vec::with_capacity(2048 * 2);
        let cap_before = out.capacity();
        // L-only 2-channel stereo stays intact (zero naive 0.5*(L+R) downmix).
        let l_only = [0.8_f32, 0.0, -0.6, 0.0];
        assert!(convert_pw_channels_into_bounded(
            &l_only,
            2,
            AudioChannels::Stereo,
            &mut out
        ));
        assert_eq!(out, l_only);
        assert_eq!(out.capacity(), cap_before);

        // True 1-channel mono duplicates cleanly onto [L, R] at 0 dB.
        let mono = [0.5_f32, -0.25];
        assert!(convert_pw_channels_into_bounded(
            &mono,
            1,
            AudioChannels::Stereo,
            &mut out
        ));
        assert_eq!(out, [0.5_f32, 0.5, -0.25, -0.25]);
        assert_eq!(out.capacity(), cap_before);
    }
}
