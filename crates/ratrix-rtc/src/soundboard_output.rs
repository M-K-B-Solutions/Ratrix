//! Dedicated, lock-free, zero-allocation `cpal` soundboard output stream (`ratrix-soundboard-io`).
//!
//! Isolated from participant voice & screenshare playback (`audio_io.rs`) and communicates
//! with the real-time audio callback exclusively over wait-free `rtrb` SPSC ring buffers
//! (`CmdRing` + deferred `RecycleRing` for off-RT `Arc<DecodedSoundClip>` deallocation).

use std::{
    collections::VecDeque,
    sync::{
        atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering},
        Arc, Mutex,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use cpal::{
    traits::{DeviceTrait, HostTrait, StreamTrait},
    FromSample, SampleFormat, SizedSample, Stream, StreamConfig,
};
use ratrix_media::{DecodedSoundClip, FixedStereoOutputResampler, SoundboardMixerEngine};

use crate::{
    audio_io::{
        find_enumerated_fallback_output_device, flag_stream_error_unless_xrun,
        fold_stereo_pair_clamped, resolve_cpal_output_device, stream_reopen_backoff_ms,
    },
    error::RtcError,
};

const CMD_RING_CAPACITY: usize = 64;
const RECYCLE_RING_CAPACITY: usize = 256;
const TAP_RETURN_RING_CAPACITY: usize = 8;
const FEEDER_POLL_INTERVAL: Duration = Duration::from_millis(20);
/// Idle feeder poll cadence while the hardware stream is paused (4 Hz instead of 50 Hz, still
/// responsive to `stop_flag` and `stream_errored`).
const IDLE_POLL_INTERVAL: Duration = Duration::from_millis(250);
/// Continuous silence after which the `cpal` stream is paused (best-effort) to stop idle audio
/// callbacks until the next clip trigger.
const IDLE_STREAM_PAUSE: Duration = Duration::from_secs(1);
const STREAM_REOPEN_MAX_ATTEMPTS: usize = 8;
const STREAM_REOPEN_POLL_MS: u64 = 25;

/// Tracks how long the soundboard engine has been continuously silent so the feeder can pause
/// the hardware stream after [`IDLE_STREAM_PAUSE`].
#[derive(Debug, Default)]
struct IdlePauseTracker {
    idle_since: Option<Instant>,
}

impl IdlePauseTracker {
    /// Observes `active_voices` at `now`. Returns `true` once continuous silence has reached
    /// [`IDLE_STREAM_PAUSE`]; any non-zero voice count restarts the window.
    fn observe(&mut self, active_voices: usize, now: Instant) -> bool {
        if active_voices > 0 {
            self.idle_since = None;
            return false;
        }
        let since = *self.idle_since.get_or_insert(now);
        now.saturating_duration_since(since) >= IDLE_STREAM_PAUSE
    }

    /// Clears the silence window (called when a new clip resumes a paused stream).
    fn mark_resumed(&mut self) {
        self.idle_since = None;
    }
}

#[derive(Default)]
struct SoundboardReverseTapInner {
    generation: u64,
    producer: Option<rtrb::Producer<f32>>,
}

/// Shared, opaque handle carrying an optional wait-free mono 48 kHz AEC3 reverse-reference tap
/// from the lazy `SoundboardPlaybackHandle` thread into the post-ring playback callback
/// (`PlaybackRingReader` in `audio_io.rs`).
///
/// Wrapping `rtrb::Producer<f32>` here keeps `ratrix` free of any direct `rtrb` dependency while
/// preserving zero locks and zero deallocations on the real-time soundboard audio callback.
#[derive(Clone, Default)]
pub struct SoundboardReverseTap {
    generation: Arc<AtomicU64>,
    inner: Arc<Mutex<SoundboardReverseTapInner>>,
}

impl std::fmt::Debug for SoundboardReverseTap {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SoundboardReverseTap")
            .field("generation", &self.generation.load(Ordering::Relaxed))
            .finish()
    }
}

impl SoundboardReverseTap {
    pub fn new() -> Self {
        Self::default()
    }

    /// Installs a fresh reverse-reference ring producer (called on call join).
    pub(crate) fn attach(&self, producer: rtrb::Producer<f32>) {
        let mut guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        guard.generation = guard.generation.wrapping_add(1);
        guard.producer = Some(producer);
        self.generation.store(guard.generation, Ordering::Release);
    }

    /// Clears the active reverse-reference tap (called on call leave/teardown).
    pub(crate) fn clear(&self) {
        let mut guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        guard.generation = guard.generation.wrapping_add(1);
        guard.producer = None;
        self.generation.store(guard.generation, Ordering::Release);
    }

    /// Returns `Some((new_gen, producer_opt))` when a newer generation has been installed since
    /// `seen_gen`. Callers only advance `seen_gen` after committing the command to the RT ring.
    fn take_if_changed(&self, seen_gen: u64) -> Option<(u64, Option<rtrb::Producer<f32>>)> {
        let current = self.generation.load(Ordering::Acquire);
        if current == seen_gen {
            return None;
        }
        let mut guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        let next_gen = guard.generation;
        if next_gen == seen_gen {
            return None;
        }
        Some((next_gen, guard.producer.take()))
    }

    /// Restores a producer reclaimed on soundboard stream teardown/reopen if no newer call
    /// generation has superseded it.
    fn return_if_current(&self, prod_gen: u64, producer: rtrb::Producer<f32>) {
        if self.generation.load(Ordering::Acquire) != prod_gen {
            return;
        }
        let mut guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        if guard.generation == prod_gen && guard.producer.is_none() {
            guard.producer = Some(producer);
            // Keep generation unchanged — caller marks `seen_gen` back to 0 on reopen so it pulls.
        }
    }
}

/// Real-time callback owner for the optional mono 48 kHz soundboard reverse-reference tap.
/// Returns displaced or dropped producers to the feeder thread over a wait-free SPSC ring so
/// the audio callback never locks or deallocates.
struct SoundboardTapGuard {
    active: Option<(u64, rtrb::Producer<f32>)>,
    return_prod: rtrb::Producer<(u64, rtrb::Producer<f32>)>,
}

impl SoundboardTapGuard {
    fn new(
        initial: Option<(u64, rtrb::Producer<f32>)>,
        return_prod: rtrb::Producer<(u64, rtrb::Producer<f32>)>,
    ) -> Self {
        Self {
            active: initial,
            return_prod,
        }
    }

    fn replace(&mut self, next: Option<(u64, rtrb::Producer<f32>)>) {
        if let Some(prev) = std::mem::replace(&mut self.active, next) {
            let _ = self.return_prod.push(prev);
        }
    }

    /// Wait-free mono-fold (`0.5 * (L + R)`, clamped to `[-1.0, 1.0]`) and drop-newest push.
    fn push_stereo_f32(&mut self, stereo: &[f32]) {
        let Some((_, prod)) = self.active.as_mut() else {
            return;
        };
        let (pairs, _) = stereo.as_chunks::<2>();
        let to_write = pairs.len().min(prod.slots());
        if to_write == 0 {
            return;
        }
        if let Ok(mut chunk) = prod.write_chunk(to_write) {
            let (first, second) = chunk.as_mut_slices();
            let n1 = first.len();
            for (dst, pair) in first.iter_mut().zip(pairs[..n1].iter()) {
                *dst = fold_stereo_pair_clamped(pair[0], pair[1]);
            }
            for (dst, pair) in second.iter_mut().zip(pairs[n1..to_write].iter()) {
                *dst = fold_stereo_pair_clamped(pair[0], pair[1]);
            }
            chunk.commit_all();
        }
    }
}

impl Drop for SoundboardTapGuard {
    fn drop(&mut self) {
        if let Some(prev) = self.active.take() {
            let _ = self.return_prod.push(prev);
        }
    }
}

enum SoundboardWorkerCmd {
    Play {
        clip: Arc<DecodedSoundClip>,
        sender_key: u64,
    },
    PlayCue {
        clip: Arc<DecodedSoundClip>,
        gain: f32,
        bypass_deafen: bool,
    },
    MuteSender(u64),
    StopAll,
}

enum SoundboardRtCmd {
    Trigger {
        clip: Arc<DecodedSoundClip>,
        sender_key: u64,
    },
    TriggerCue {
        clip: Arc<DecodedSoundClip>,
        gain: f32,
        bypass_deafen: bool,
    },
    MuteSender(u64),
    StopAll,
    SetReverseTap {
        generation: u64,
        producer: Option<rtrb::Producer<f32>>,
    },
}

/// Handle to the dedicated soundboard thread and real-time `cpal::Stream`.
pub struct SoundboardPlaybackHandle {
    cmd_tx: Option<flume::Sender<SoundboardWorkerCmd>>,
    master_volume_bits: Arc<AtomicU32>,
    deafened: Arc<AtomicBool>,
    stop_flag: Arc<AtomicBool>,
    alive: Arc<AtomicBool>,
    join: Option<JoinHandle<()>>,
}

impl SoundboardPlaybackHandle {
    /// Spawns the dedicated `ratrix-soundboard-io` thread and opens an independent `cpal` output stream.
    pub fn start(initial_volume: f32, initial_deafened: bool) -> Result<Self, RtcError> {
        Self::start_with_device(initial_volume, initial_deafened, None)
    }

    /// Spawns the dedicated `ratrix-soundboard-io` thread targeting `preferred_output` (or System Default).
    pub fn start_with_device(
        initial_volume: f32,
        initial_deafened: bool,
        preferred_output: Option<String>,
    ) -> Result<Self, RtcError> {
        Self::start_with_device_and_tap(initial_volume, initial_deafened, preferred_output, None)
    }

    /// Spawns the dedicated `ratrix-soundboard-io` thread with an optional AEC3 reverse-reference tap.
    pub fn start_with_device_and_tap(
        initial_volume: f32,
        initial_deafened: bool,
        preferred_output: Option<String>,
        reverse_tap: Option<SoundboardReverseTap>,
    ) -> Result<Self, RtcError> {
        let clamped_vol = if initial_volume.is_finite() {
            initial_volume.clamp(0.0, 1.0)
        } else {
            0.8
        };
        let master_volume_bits = Arc::new(AtomicU32::new(clamped_vol.to_bits()));
        let deafened = Arc::new(AtomicBool::new(initial_deafened));
        let stop_flag = Arc::new(AtomicBool::new(false));
        let alive = Arc::new(AtomicBool::new(true));
        let (cmd_tx, cmd_rx) = flume::bounded::<SoundboardWorkerCmd>(CMD_RING_CAPACITY);
        let (init_tx, init_rx) = flume::bounded::<Result<(), String>>(1);

        let vol_worker = Arc::clone(&master_volume_bits);
        let deaf_worker = Arc::clone(&deafened);
        let stop_worker = Arc::clone(&stop_flag);
        let alive_worker = Arc::clone(&alive);

        let join = thread::Builder::new()
            .name("ratrix-soundboard-io".to_owned())
            .spawn(move || {
                run_soundboard_io_thread(
                    cmd_rx,
                    preferred_output,
                    vol_worker,
                    deaf_worker,
                    stop_worker,
                    alive_worker,
                    reverse_tap,
                    init_tx,
                );
            })
            .map_err(|e| {
                RtcError::AudioDevice(format!("failed spawning soundboard audio thread: {e}"))
            })?;

        match init_rx.recv() {
            Ok(Ok(())) => Ok(Self {
                cmd_tx: Some(cmd_tx),
                master_volume_bits,
                deafened,
                stop_flag,
                alive,
                join: Some(join),
            }),
            Ok(Err(msg)) => {
                stop_flag.store(true, Ordering::Release);
                drop(cmd_tx);
                let _ = join.join();
                Err(RtcError::AudioDevice(msg))
            }
            Err(_) => Err(RtcError::AudioDevice(
                "soundboard audio thread exited during initialization".to_owned(),
            )),
        }
    }

    pub fn play_clip(&self, clip: Arc<DecodedSoundClip>, sender_key: u64) {
        if let Some(tx) = &self.cmd_tx {
            let _ = tx.try_send(SoundboardWorkerCmd::Play { clip, sender_key });
        }
    }

    /// Plays a local UI/call cue clip through the existing lock-free mixer without spawning
    /// any additional audio stream.
    pub fn play_cue(&self, clip: Arc<DecodedSoundClip>, gain: f32, bypass_deafen: bool) {
        if let Some(tx) = &self.cmd_tx {
            let _ = tx.try_send(SoundboardWorkerCmd::PlayCue {
                clip,
                gain,
                bypass_deafen,
            });
        }
    }

    pub fn mute_sender_now(&self, sender_key: u64) {
        if let Some(tx) = &self.cmd_tx {
            let _ = tx.try_send(SoundboardWorkerCmd::MuteSender(sender_key));
        }
    }

    pub fn stop_all(&self) {
        if let Some(tx) = &self.cmd_tx {
            let _ = tx.try_send(SoundboardWorkerCmd::StopAll);
        }
    }

    pub fn set_master_volume(&self, volume: f32) {
        let clamped = if volume.is_finite() {
            volume.clamp(0.0, 1.0)
        } else {
            0.0
        };
        self.master_volume_bits
            .store(clamped.to_bits(), Ordering::Relaxed);
    }

    pub fn set_deafened(&self, deafened: bool) {
        self.deafened.store(deafened, Ordering::Relaxed);
    }

    /// Returns `false` once the soundboard audio I/O thread has exited (e.g. unrecoverable device loss).
    #[inline]
    pub fn is_alive(&self) -> bool {
        self.alive.load(Ordering::Acquire)
    }

    /// Signals non-blocking shutdown and joins the OS thread via `spawn_blocking`.
    pub async fn stop_async(&mut self) {
        self.stop_flag.store(true, Ordering::Release);
        self.cmd_tx.take();
        if let Some(join) = self.join.take() {
            match tokio::time::timeout(
                Duration::from_millis(1_000),
                tokio::task::spawn_blocking(move || {
                    let _ = join.join();
                }),
            )
            .await
            {
                Ok(_) => {}
                Err(_) => {
                    tracing::warn!(
                        "Timed out waiting for soundboard I/O thread to join after stop signal"
                    );
                }
            }
        }
    }
}

impl Drop for SoundboardPlaybackHandle {
    fn drop(&mut self) {
        self.stop_flag.store(true, Ordering::Release);
        self.cmd_tx.take();
    }
}

/// Feeder-side end of the ring a tap guard uses to hand reverse-tap producers back.
type TapReturnConsumer = rtrb::Consumer<(u64, rtrb::Producer<f32>)>;

struct OpenedSoundboardStream {
    stream: Stream,
    cmd_prod: rtrb::Producer<SoundboardRtCmd>,
    recycle_cons: rtrb::Consumer<Arc<DecodedSoundClip>>,
    tap_return_cons: TapReturnConsumer,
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

#[allow(clippy::too_many_arguments)]
fn try_open_soundboard_device(
    device: &cpal::Device,
    volume_bits: &Arc<AtomicU32>,
    deafened: &Arc<AtomicBool>,
    stream_errored: &Arc<AtomicBool>,
    active_voices: &Arc<AtomicUsize>,
    reverse_tap: Option<&SoundboardReverseTap>,
    seen_tap_gen: &mut u64,
) -> Result<OpenedSoundboardStream, String> {
    let supported = device
        .default_output_config()
        .map_err(|e| format!("soundboard output config failed: {e}"))?;
    let dst_channels = usize::from(supported.channels()).max(1);
    let dst_rate = supported.sample_rate().max(1);
    let sample_format = supported.sample_format();
    let stream_cfg = supported.config();

    let (cmd_prod, cmd_cons) = rtrb::RingBuffer::<SoundboardRtCmd>::new(CMD_RING_CAPACITY);
    let (recycle_prod, recycle_cons) =
        rtrb::RingBuffer::<Arc<DecodedSoundClip>>::new(RECYCLE_RING_CAPACITY);
    let (stream, tap_return_cons) =
        open_with_reverse_tap(reverse_tap, seen_tap_gen, |tap_guard| {
            let stream = build_typed_soundboard_stream(
                device,
                stream_cfg,
                sample_format,
                dst_rate,
                dst_channels,
                cmd_cons,
                recycle_prod,
                tap_guard,
                Arc::clone(volume_bits),
                Arc::clone(deafened),
                Arc::clone(stream_errored),
                Arc::clone(active_voices),
            )?;
            stream
                .play()
                .map_err(|e| format!("failed starting soundboard stream: {e}"))?;
            Ok(stream)
        })?;
    Ok(OpenedSoundboardStream {
        stream,
        cmd_prod,
        recycle_cons,
        tap_return_cons,
    })
}

/// Runs one device-open attempt with a tap guard built from any newly attached reverse tap.
fn open_with_reverse_tap<T>(
    reverse_tap: Option<&SoundboardReverseTap>,
    seen_tap_gen: &mut u64,
    open: impl FnOnce(SoundboardTapGuard) -> Result<T, String>,
) -> Result<(T, TapReturnConsumer), String> {
    let (tap_return_prod, mut tap_return_cons) =
        rtrb::RingBuffer::<(u64, rtrb::Producer<f32>)>::new(TAP_RETURN_RING_CAPACITY);
    let previous_gen = *seen_tap_gen;
    let initial_tap = reverse_tap.and_then(|tap| {
        let (gen, prod_opt) = tap.take_if_changed(*seen_tap_gen)?;
        *seen_tap_gen = gen;
        prod_opt.map(|p| (gen, p))
    });
    match open(SoundboardTapGuard::new(initial_tap, tap_return_prod)) {
        Ok(opened) => Ok((opened, tap_return_cons)),
        Err(err) => {
            // The failed open dropped the guard, which sent the producer back over the ring.
            // Restore it and rewind so the next candidate takes it again.
            drain_tap_returns(&mut tap_return_cons, reverse_tap);
            *seen_tap_gen = previous_gen;
            Err(err)
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn open_soundboard_stream_with_fallback(
    host: &cpal::Host,
    preferred_output: Option<&str>,
    volume_bits: &Arc<AtomicU32>,
    deafened: &Arc<AtomicBool>,
    stream_errored: &Arc<AtomicBool>,
    active_voices: &Arc<AtomicUsize>,
    reverse_tap: Option<&SoundboardReverseTap>,
    seen_tap_gen: &mut u64,
) -> Result<OpenedSoundboardStream, String> {
    if let Some(preferred_dev) = resolve_cpal_output_device(host, preferred_output) {
        match try_open_soundboard_device(
            &preferred_dev,
            volume_bits,
            deafened,
            stream_errored,
            active_voices,
            reverse_tap,
            seen_tap_gen,
        ) {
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
                    "Failed opening selected soundboard output device; falling back to System Default"
                );
            }
        }
    }

    if let Some(default_dev) = host.default_output_device() {
        if let Ok(opened) = try_open_soundboard_device(
            &default_dev,
            volume_bits,
            deafened,
            stream_errored,
            active_voices,
            reverse_tap,
            seen_tap_gen,
        ) {
            return Ok(opened);
        }
    }

    if let Some(first_valid) = find_enumerated_fallback_output_device(host) {
        return try_open_soundboard_device(
            &first_valid,
            volume_bits,
            deafened,
            stream_errored,
            active_voices,
            reverse_tap,
            seen_tap_gen,
        );
    }

    Err("no default output device for soundboard".to_owned())
}

struct AliveExitGuard(Arc<AtomicBool>);

impl Drop for AliveExitGuard {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

/// Handles resuming a paused soundboard stream before pushing a command.
///
/// If `resume()` returns `Err`, the command is pushed into `deferred` (bounded by `cap`) so it
/// replays cleanly after stream reopen instead of being silently dropped.
fn resume_or_defer_cmd<T, E>(
    paused: &mut bool,
    is_play: bool,
    cmd: T,
    deferred: &mut VecDeque<T>,
    cap: usize,
    mut resume: impl FnMut() -> Result<(), E>,
) -> Result<Option<T>, E> {
    if !is_play || !*paused {
        return Ok(Some(cmd));
    }
    match resume() {
        Ok(()) => {
            *paused = false;
            Ok(Some(cmd))
        }
        Err(err) => {
            if deferred.len() >= cap {
                deferred.pop_front();
            }
            deferred.push_back(cmd);
            *paused = false;
            Err(err)
        }
    }
}

fn drain_deferred_cmds(
    deferred: &mut VecDeque<SoundboardRtCmd>,
    cmd_prod: &mut rtrb::Producer<SoundboardRtCmd>,
) {
    while let Some(cmd) = deferred.pop_front() {
        if let Err(rtrb::PushError::Full(rejected)) = cmd_prod.push(cmd) {
            deferred.push_front(rejected);
            break;
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn run_soundboard_io_thread(
    worker_rx: flume::Receiver<SoundboardWorkerCmd>,
    preferred_output: Option<String>,
    volume_bits: Arc<AtomicU32>,
    deafened: Arc<AtomicBool>,
    stop_flag: Arc<AtomicBool>,
    alive: Arc<AtomicBool>,
    reverse_tap: Option<SoundboardReverseTap>,
    init_tx: flume::Sender<Result<(), String>>,
) {
    #[cfg(target_os = "linux")]
    {
        if run_soundboard_io_thread_pipewire(
            &worker_rx,
            preferred_output.clone(),
            Arc::clone(&volume_bits),
            Arc::clone(&deafened),
            Arc::clone(&stop_flag),
            Arc::clone(&alive),
            reverse_tap.as_ref(),
            &init_tx,
        ) {
            return;
        }
    }
    run_soundboard_io_thread_cpal(
        worker_rx,
        preferred_output,
        volume_bits,
        deafened,
        stop_flag,
        alive,
        reverse_tap,
        init_tx,
    );
}

#[cfg(target_os = "linux")]
#[allow(clippy::too_many_arguments)]
fn run_soundboard_io_thread_pipewire(
    worker_rx: &flume::Receiver<SoundboardWorkerCmd>,
    preferred_output: Option<String>,
    volume_bits: Arc<AtomicU32>,
    deafened: Arc<AtomicBool>,
    stop_flag: Arc<AtomicBool>,
    alive: Arc<AtomicBool>,
    reverse_tap: Option<&SoundboardReverseTap>,
    init_tx: &flume::Sender<Result<(), String>>,
) -> bool {
    let (mut cmd_prod, mut cmd_cons) = rtrb::RingBuffer::<SoundboardRtCmd>::new(CMD_RING_CAPACITY);
    let (mut recycle_prod, mut recycle_cons) =
        rtrb::RingBuffer::<Arc<DecodedSoundClip>>::new(RECYCLE_RING_CAPACITY);
    let (tap_return_prod, mut tap_return_cons) =
        rtrb::RingBuffer::<(u64, rtrb::Producer<f32>)>::new(TAP_RETURN_RING_CAPACITY);
    let mut seen_tap_gen = 0u64;
    let initial_tap = reverse_tap.and_then(|tap| {
        let (gen, prod_opt) = tap.take_if_changed(seen_tap_gen)?;
        seen_tap_gen = gen;
        prod_opt.map(|p| (gen, p))
    });
    let mut tap_guard = SoundboardTapGuard::new(initial_tap, tap_return_prod);
    let active_voices = Arc::new(AtomicUsize::new(0));
    let active_voices_cb = Arc::clone(&active_voices);
    let volume_cb = Arc::clone(&volume_bits);
    let deaf_cb = Arc::clone(&deafened);
    let mut engine = SoundboardMixerEngine::new();

    let resolver: ratrix_media::linux::PwTargetResolver = Arc::new(move |_attempt| {
        let req = preferred_output
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("System Default"))?;
        let (_, outputs) = ratrix_media::linux::probe::probe_pipewire_audio_devices();
        match ratrix_media::linux::resolve_pw_target_node_name(&outputs, Some(req)) {
            ratrix_media::linux::PwTargetResolution::SystemDefault => None,
            ratrix_media::linux::PwTargetResolution::Pinned(node_name) => Some(node_name),
            ratrix_media::linux::PwTargetResolution::Missing(missing) => {
                tracing::warn!(
                    requested = %missing,
                    "Pinned PipeWire soundboard output unavailable; falling back in memory to System Default"
                );
                None
            }
        }
    });

    let fill_pcm = Box::new(move |dst: &mut [f32]| {
        // ZERO locks, ZERO heap allocations, ZERO deallocations on the audio thread.
        while let Ok(cmd) = cmd_cons.pop() {
            match cmd {
                SoundboardRtCmd::Trigger { clip, sender_key } => {
                    if let Some(evicted) = engine.trigger_voice(clip, sender_key) {
                        let _ = recycle_prod.push(evicted);
                    }
                }
                SoundboardRtCmd::TriggerCue {
                    clip,
                    gain,
                    bypass_deafen,
                } => {
                    if let Some(evicted) = engine.trigger_local_cue(clip, gain, bypass_deafen) {
                        let _ = recycle_prod.push(evicted);
                    }
                }
                SoundboardRtCmd::MuteSender(sender_key) => {
                    engine.mute_sender(sender_key, |clip| {
                        let _ = recycle_prod.push(clip);
                    });
                }
                SoundboardRtCmd::StopAll => {
                    engine.stop_all(|clip| {
                        let _ = recycle_prod.push(clip);
                    });
                }
                SoundboardRtCmd::SetReverseTap {
                    generation,
                    producer,
                } => {
                    tap_guard.replace(producer.map(|p| (generation, p)));
                }
            }
        }
        let master_vol = f32::from_bits(volume_cb.load(Ordering::Relaxed));
        let is_deaf = deaf_cb.load(Ordering::Relaxed);
        engine.render_stereo_48k(dst, master_vol, is_deaf, |done| {
            let _ = recycle_prod.push(done);
        });
        tap_guard.push_stereo_f32(dst);
        active_voices_cb.store(engine.active_voice_count(), Ordering::Relaxed);
    });

    let mut pw_handle = match ratrix_media::linux::start_pipewire_audio_output(
        ratrix_media::linux::PwAudioRole::SoundboardOutput,
        ratrix_media::AudioChannels::Stereo,
        resolver,
        fill_pcm,
    ) {
        Ok(h) => h,
        Err(ratrix_media::linux::PwAudioOpenError::DaemonUnavailable(err)) => {
            tracing::warn!(
                %err,
                "PipeWire daemon unavailable; falling back to cpal ALSA for soundboard output"
            );
            return false;
        }
        Err(ratrix_media::linux::PwAudioOpenError::DeviceError(err)) => {
            let _ = init_tx.send(Err(err));
            return true;
        }
    };

    let _alive_guard = AliveExitGuard(alive);
    let _ = init_tx.send(Ok(()));

    let mut deferred_cmds: VecDeque<SoundboardRtCmd> = VecDeque::with_capacity(8);
    let mut idle = IdlePauseTracker::default();
    let mut paused = false;

    while !stop_flag.load(Ordering::Acquire) && pw_handle.is_alive() {
        let active = active_voices.load(Ordering::Relaxed);
        if idle.observe(active, Instant::now()) {
            if !paused && pw_handle.set_active(false).is_ok() {
                paused = true;
            }
        } else {
            paused = false;
        }

        drain_recycle_ring(&mut recycle_cons);
        drain_tap_returns(&mut tap_return_cons, None);
        sync_reverse_tap(reverse_tap, &mut seen_tap_gen, &mut cmd_prod);
        drain_deferred_cmds(&mut deferred_cmds, &mut cmd_prod);

        let wait = if paused {
            IDLE_POLL_INTERVAL
        } else {
            FEEDER_POLL_INTERVAL
        };
        let cmd = match worker_rx.recv_timeout(wait) {
            Ok(cmd) => cmd,
            Err(flume::RecvTimeoutError::Timeout) => continue,
            Err(flume::RecvTimeoutError::Disconnected) => break,
        };

        drain_recycle_ring(&mut recycle_cons);
        drain_tap_returns(&mut tap_return_cons, None);
        sync_reverse_tap(reverse_tap, &mut seen_tap_gen, &mut cmd_prod);
        let is_play = matches!(
            cmd,
            SoundboardWorkerCmd::Play { .. } | SoundboardWorkerCmd::PlayCue { .. }
        );
        let rt_cmd = match cmd {
            SoundboardWorkerCmd::Play { clip, sender_key } => {
                SoundboardRtCmd::Trigger { clip, sender_key }
            }
            SoundboardWorkerCmd::PlayCue {
                clip,
                gain,
                bypass_deafen,
            } => SoundboardRtCmd::TriggerCue {
                clip,
                gain,
                bypass_deafen,
            },
            SoundboardWorkerCmd::MuteSender(sender_key) => SoundboardRtCmd::MuteSender(sender_key),
            SoundboardWorkerCmd::StopAll => SoundboardRtCmd::StopAll,
        };
        if is_play && paused {
            idle.mark_resumed();
        }
        match resume_or_defer_cmd(
            &mut paused,
            is_play,
            rt_cmd,
            &mut deferred_cmds,
            CMD_RING_CAPACITY,
            || pw_handle.set_active(true),
        ) {
            Ok(Some(cmd_to_push)) => {
                if let Err(rtrb::PushError::Full(rejected)) = cmd_prod.push(cmd_to_push) {
                    tracing::debug!("Soundboard SPSC command ring full; dropping trigger");
                    drop(rejected);
                }
            }
            Ok(None) => {}
            Err(err) => {
                tracing::warn!(%err, "Failed resuming PipeWire soundboard output stream");
            }
        }
    }

    pw_handle.stop_blocking();
    drain_recycle_ring(&mut recycle_cons);
    drain_tap_returns(&mut tap_return_cons, reverse_tap);
    true
}

#[allow(clippy::too_many_arguments)]
fn run_soundboard_io_thread_cpal(
    worker_rx: flume::Receiver<SoundboardWorkerCmd>,
    preferred_output: Option<String>,
    volume_bits: Arc<AtomicU32>,
    deafened: Arc<AtomicBool>,
    stop_flag: Arc<AtomicBool>,
    alive: Arc<AtomicBool>,
    reverse_tap: Option<SoundboardReverseTap>,
    init_tx: flume::Sender<Result<(), String>>,
) {
    let _alive_guard = AliveExitGuard(alive);
    let host = cpal::default_host();
    let stream_errored = Arc::new(AtomicBool::new(false));
    let active_voices = Arc::new(AtomicUsize::new(0));
    let mut seen_tap_gen = 0u64;
    let opened = match open_soundboard_stream_with_fallback(
        &host,
        preferred_output.as_deref(),
        &volume_bits,
        &deafened,
        &stream_errored,
        &active_voices,
        reverse_tap.as_ref(),
        &mut seen_tap_gen,
    ) {
        Ok(o) => o,
        Err(msg) => {
            let _ = init_tx.send(Err(msg));
            return;
        }
    };
    let _ = init_tx.send(Ok(()));

    let mut stream = Some(opened.stream);
    let mut cmd_prod = opened.cmd_prod;
    let mut recycle_cons = opened.recycle_cons;
    let mut tap_return_cons = opened.tap_return_cons;
    let mut deferred_cmds: VecDeque<SoundboardRtCmd> = VecDeque::with_capacity(8);
    let mut idle = IdlePauseTracker::default();
    let mut paused = false;

    while !stop_flag.load(Ordering::Acquire) {
        if stream_errored.swap(false, Ordering::AcqRel) {
            drop(stream.take());
            idle = IdlePauseTracker::default();
            paused = false;
            drain_recycle_ring(&mut recycle_cons);
            drain_tap_returns(&mut tap_return_cons, reverse_tap.as_ref());
            seen_tap_gen = 0;

            let mut reopened = None;
            for attempt in 1..=STREAM_REOPEN_MAX_ATTEMPTS {
                let delay_ms = stream_reopen_backoff_ms(attempt);
                if !sleep_interruptible(&stop_flag, delay_ms) {
                    break;
                }
                match open_soundboard_stream_with_fallback(
                    &host,
                    preferred_output.as_deref(),
                    &volume_bits,
                    &deafened,
                    &stream_errored,
                    &active_voices,
                    reverse_tap.as_ref(),
                    &mut seen_tap_gen,
                ) {
                    Ok(o) => {
                        tracing::warn!(
                            attempt,
                            deferred_replayed = deferred_cmds.len(),
                            "Recovered soundboard output stream onto fallback device after stream error"
                        );
                        reopened = Some(o);
                        break;
                    }
                    Err(err) => {
                        tracing::warn!(
                            attempt,
                            %err,
                            "Soundboard output stream reopen attempt failed"
                        );
                    }
                }
            }
            match reopened {
                Some(o) => {
                    stream = Some(o.stream);
                    cmd_prod = o.cmd_prod;
                    recycle_cons = o.recycle_cons;
                    tap_return_cons = o.tap_return_cons;
                    drain_deferred_cmds(&mut deferred_cmds, &mut cmd_prod);
                }
                None => {
                    tracing::warn!(
                        "Soundboard output stream could not recover; exiting soundboard thread"
                    );
                    break;
                }
            }
        }

        // Pause the hardware stream once the engine has been silent for `IDLE_STREAM_PAUSE`.
        // `pause()` is best-effort: backends that reject it keep running at the feeder cadence.
        let active = active_voices.load(Ordering::Relaxed);
        if idle.observe(active, Instant::now()) {
            if !paused {
                match stream.as_ref().map(StreamTrait::pause) {
                    Some(Ok(())) => {
                        paused = true;
                    }
                    Some(Err(err)) => {
                        tracing::warn!(
                            %err,
                            "Failed pausing idle soundboard output stream; leaving running"
                        );
                        paused = false;
                        idle.mark_resumed();
                    }
                    None => {
                        paused = false;
                    }
                }
            }
        } else {
            paused = false;
        }

        // Guard #2: Always drain RecycleRing before waiting or pushing any new command so the
        // real-time callback never encounters a full recycle ring.
        drain_recycle_ring(&mut recycle_cons);
        drain_tap_returns(&mut tap_return_cons, None);
        sync_reverse_tap(reverse_tap.as_ref(), &mut seen_tap_gen, &mut cmd_prod);
        drain_deferred_cmds(&mut deferred_cmds, &mut cmd_prod);

        let wait = if paused {
            IDLE_POLL_INTERVAL
        } else {
            FEEDER_POLL_INTERVAL
        };
        let cmd = match worker_rx.recv_timeout(wait) {
            Ok(cmd) => cmd,
            Err(flume::RecvTimeoutError::Timeout) => continue,
            Err(flume::RecvTimeoutError::Disconnected) => break,
        };

        drain_recycle_ring(&mut recycle_cons);
        drain_tap_returns(&mut tap_return_cons, None);
        sync_reverse_tap(reverse_tap.as_ref(), &mut seen_tap_gen, &mut cmd_prod);
        let is_play = matches!(
            cmd,
            SoundboardWorkerCmd::Play { .. } | SoundboardWorkerCmd::PlayCue { .. }
        );
        let rt_cmd = match cmd {
            SoundboardWorkerCmd::Play { clip, sender_key } => {
                SoundboardRtCmd::Trigger { clip, sender_key }
            }
            SoundboardWorkerCmd::PlayCue {
                clip,
                gain,
                bypass_deafen,
            } => SoundboardRtCmd::TriggerCue {
                clip,
                gain,
                bypass_deafen,
            },
            SoundboardWorkerCmd::MuteSender(sender_key) => SoundboardRtCmd::MuteSender(sender_key),
            SoundboardWorkerCmd::StopAll => SoundboardRtCmd::StopAll,
        };
        if is_play && paused {
            idle.mark_resumed();
        }
        let maybe_cmd = match resume_or_defer_cmd(
            &mut paused,
            is_play,
            rt_cmd,
            &mut deferred_cmds,
            CMD_RING_CAPACITY,
            || match stream.as_ref() {
                Some(s) => s.play().map_err(|e| e.to_string()),
                None => Err("soundboard stream missing".to_owned()),
            },
        ) {
            Ok(cmd_opt) => cmd_opt,
            Err(err) => {
                tracing::warn!(
                    %err,
                    deferred = deferred_cmds.len(),
                    "Failed resuming paused soundboard output stream; scheduling reopen and deferring trigger"
                );
                stream_errored.store(true, Ordering::Release);
                continue;
            }
        };
        if let Some(cmd_to_push) = maybe_cmd {
            if let Err(rtrb::PushError::Full(rejected)) = cmd_prod.push(cmd_to_push) {
                tracing::debug!("Soundboard SPSC command ring full; dropping trigger");
                drop(rejected);
            }
        }
    }

    drop(stream.take());
    drain_recycle_ring(&mut recycle_cons);
    drain_tap_returns(&mut tap_return_cons, reverse_tap.as_ref());
}

#[inline]
fn drain_recycle_ring(recycle_cons: &mut rtrb::Consumer<Arc<DecodedSoundClip>>) {
    while let Ok(recycled) = recycle_cons.pop() {
        drop(recycled);
    }
}

#[inline]
fn drain_tap_returns(
    tap_return_cons: &mut rtrb::Consumer<(u64, rtrb::Producer<f32>)>,
    restore_to: Option<&SoundboardReverseTap>,
) {
    while let Ok((prod_gen, prod)) = tap_return_cons.pop() {
        if let Some(tap) = restore_to {
            tap.return_if_current(prod_gen, prod);
        }
    }
}

#[inline]
fn sync_reverse_tap(
    reverse_tap: Option<&SoundboardReverseTap>,
    seen_tap_gen: &mut u64,
    cmd_prod: &mut rtrb::Producer<SoundboardRtCmd>,
) {
    let Some(tap) = reverse_tap else {
        return;
    };
    if let Some((next_gen, producer)) = tap.take_if_changed(*seen_tap_gen) {
        match cmd_prod.push(SoundboardRtCmd::SetReverseTap {
            generation: next_gen,
            producer,
        }) {
            Ok(()) => {
                *seen_tap_gen = next_gen;
            }
            Err(rtrb::PushError::Full(SoundboardRtCmd::SetReverseTap {
                generation,
                producer: Some(prod),
            })) => {
                tap.return_if_current(generation, prod);
            }
            Err(rtrb::PushError::Full(_)) => {}
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn build_typed_soundboard_stream(
    device: &cpal::Device,
    config: StreamConfig,
    sample_format: SampleFormat,
    dst_rate: u32,
    dst_channels: usize,
    cmd_cons: rtrb::Consumer<SoundboardRtCmd>,
    recycle_prod: rtrb::Producer<Arc<DecodedSoundClip>>,
    tap_guard: SoundboardTapGuard,
    volume_bits: Arc<AtomicU32>,
    deafened: Arc<AtomicBool>,
    stream_errored: Arc<AtomicBool>,
    active_voices: Arc<AtomicUsize>,
) -> Result<Stream, String> {
    match sample_format {
        SampleFormat::F32 => build_output_for::<f32>(
            device,
            config,
            dst_rate,
            dst_channels,
            cmd_cons,
            recycle_prod,
            tap_guard,
            volume_bits,
            deafened,
            stream_errored,
            active_voices,
        ),
        SampleFormat::I16 => build_output_for::<i16>(
            device,
            config,
            dst_rate,
            dst_channels,
            cmd_cons,
            recycle_prod,
            tap_guard,
            volume_bits,
            deafened,
            stream_errored,
            active_voices,
        ),
        SampleFormat::I32 => build_output_for::<i32>(
            device,
            config,
            dst_rate,
            dst_channels,
            cmd_cons,
            recycle_prod,
            tap_guard,
            volume_bits,
            deafened,
            stream_errored,
            active_voices,
        ),
        SampleFormat::U16 => build_output_for::<u16>(
            device,
            config,
            dst_rate,
            dst_channels,
            cmd_cons,
            recycle_prod,
            tap_guard,
            volume_bits,
            deafened,
            stream_errored,
            active_voices,
        ),
        other => Err(format!(
            "unsupported cpal soundboard output sample format: {other:?}"
        )),
    }
}

#[allow(clippy::too_many_arguments)]
fn build_output_for<T>(
    device: &cpal::Device,
    config: StreamConfig,
    dst_rate: u32,
    dst_channels: usize,
    mut cmd_cons: rtrb::Consumer<SoundboardRtCmd>,
    mut recycle_prod: rtrb::Producer<Arc<DecodedSoundClip>>,
    mut tap_guard: SoundboardTapGuard,
    volume_bits: Arc<AtomicU32>,
    deafened: Arc<AtomicBool>,
    stream_errored: Arc<AtomicBool>,
    active_voices: Arc<AtomicUsize>,
) -> Result<Stream, String>
where
    T: SizedSample + FromSample<f32>,
{
    let mut engine = SoundboardMixerEngine::new();
    let mut resampler = FixedStereoOutputResampler::new(dst_rate);
    let xruns = AtomicU64::new(0);

    device
        .build_output_stream(
            config,
            move |data: &mut [T], _info| {
                // ZERO locks, ZERO heap allocations, ZERO deallocations on RT thread.
                while let Ok(cmd) = cmd_cons.pop() {
                    match cmd {
                        SoundboardRtCmd::Trigger { clip, sender_key } => {
                            if let Some(evicted) = engine.trigger_voice(clip, sender_key) {
                                let _ = recycle_prod.push(evicted);
                            }
                        }
                        SoundboardRtCmd::TriggerCue {
                            clip,
                            gain,
                            bypass_deafen,
                        } => {
                            if let Some(evicted) =
                                engine.trigger_local_cue(clip, gain, bypass_deafen)
                            {
                                let _ = recycle_prod.push(evicted);
                            }
                        }
                        SoundboardRtCmd::MuteSender(sender_key) => {
                            engine.mute_sender(sender_key, |clip| {
                                let _ = recycle_prod.push(clip);
                            });
                        }
                        SoundboardRtCmd::StopAll => {
                            engine.stop_all(|clip| {
                                let _ = recycle_prod.push(clip);
                            });
                        }
                        SoundboardRtCmd::SetReverseTap {
                            generation,
                            producer,
                        } => {
                            tap_guard.replace(producer.map(|p| (generation, p)));
                        }
                    }
                }

                let master_vol = f32::from_bits(volume_bits.load(Ordering::Relaxed));
                let is_deaf = deafened.load(Ordering::Relaxed);
                let out_frames = data.len() / dst_channels;

                resampler.render_frames(
                    out_frames,
                    dst_channels,
                    |stereo_buf| {
                        engine.render_stereo_48k(stereo_buf, master_vol, is_deaf, |done| {
                            let _ = recycle_prod.push(done);
                        });
                        tap_guard.push_stereo_f32(stereo_buf);
                    },
                    |idx, sample| {
                        data[idx] = T::from_sample(sample);
                    },
                );

                active_voices.store(engine.active_voice_count(), Ordering::Relaxed);

                // Zero any unaligned trailing slot if device buffer wasn't frame-aligned.
                let aligned = out_frames * dst_channels;
                for slot in &mut data[aligned..] {
                    *slot = T::EQUILIBRIUM;
                }
            },
            move |err| {
                if flag_stream_error_unless_xrun(
                    err.kind(),
                    "soundboard-output",
                    &xruns,
                    &stream_errored,
                ) {
                    tracing::warn!(
                        ?err,
                        "cpal soundboard output audio stream error; scheduling fallback reopen"
                    );
                }
            },
            None,
        )
        .map_err(|e| format!("build soundboard output stream failed: {e}"))
}

#[cfg(test)]
mod tests {
    use super::{resume_or_defer_cmd, IdlePauseTracker, IDLE_STREAM_PAUSE};
    use std::collections::VecDeque;
    use std::time::{Duration, Instant};

    #[test]
    fn resume_failure_defers_play_trigger_instead_of_dropping() {
        let mut paused = true;
        let mut deferred = VecDeque::new();
        let err_res =
            resume_or_defer_cmd(&mut paused, true, "play-clip-1", &mut deferred, 4, || {
                Err("alsa resume failed")
            });
        assert_eq!(err_res, Err("alsa resume failed"));
        assert!(!paused);
        assert_eq!(deferred.len(), 1);
        assert_eq!(deferred.front().copied(), Some("play-clip-1"));

        // Successful resume returns the command immediately without enqueueing into deferred.
        paused = true;
        let ok_res: Result<Option<&str>, &str> = resume_or_defer_cmd(
            &mut paused,
            true,
            "play-clip-2",
            &mut deferred,
            4,
            || Ok(()),
        );
        assert_eq!(ok_res, Ok(Some("play-clip-2")));
        assert!(!paused);
        assert_eq!(deferred.len(), 1);
    }

    #[test]
    fn idle_pause_tracker_requires_continuous_silence_and_resets_on_activity() {
        let mut tracker = IdlePauseTracker::default();
        let base = Instant::now();

        // First silent observation starts the clock; not paused yet.
        assert!(!tracker.observe(0, base));
        assert!(!tracker.observe(0, base + Duration::from_millis(999)));

        // Any active voice resets the silence window.
        assert!(!tracker.observe(2, base + Duration::from_millis(999)));
        assert!(!tracker.observe(0, base + Duration::from_secs(2)));

        // A full `IDLE_STREAM_PAUSE` of uninterrupted silence pauses the stream.
        let almost = base + Duration::from_secs(2) + (IDLE_STREAM_PAUSE - Duration::from_millis(1));
        assert!(!tracker.observe(0, almost));
        let full = base + Duration::from_secs(2) + IDLE_STREAM_PAUSE;
        assert!(tracker.observe(0, full));

        // Resuming on a new Play clears the tracker so the next silence window starts fresh.
        tracker.mark_resumed();
        assert!(!tracker.observe(0, base + Duration::from_secs(5)));
        assert!(tracker.observe(0, base + Duration::from_secs(5) + IDLE_STREAM_PAUSE));
    }

    #[test]
    fn failed_preferred_device_open_keeps_reverse_tap_for_the_fallback() {
        use super::{open_with_reverse_tap, SoundboardReverseTap, SoundboardTapGuard};
        use crate::audio_io::AEC_REVERSE_RING_CAPACITY_SAMPLES;

        let tap = SoundboardReverseTap::new();
        let (prod, mut cons) = rtrb::RingBuffer::<f32>::new(AEC_REVERSE_RING_CAPACITY_SAMPLES);
        tap.attach(prod);
        let mut seen = 0u64;

        // Preferred device: the guard is built, then the open fails and drops it.
        let failed = open_with_reverse_tap(Some(&tap), &mut seen, |guard| {
            drop(guard);
            Err::<SoundboardTapGuard, _>("preferred device open failed".to_owned())
        });
        assert!(failed.is_err());

        // Fallback device: must receive the same ring and feed it.
        let (mut guard, _returns) =
            open_with_reverse_tap(Some(&tap), &mut seen, Ok).expect("fallback opens");
        guard.push_stereo_f32(&[0.5, 0.5]);
        assert_eq!(
            cons.slots(),
            1,
            "fallback stream lost the soundboard reverse tap"
        );
        assert_eq!(cons.pop(), Ok(0.5));
    }

    #[test]
    fn soundboard_reverse_tap_folds_arbitrary_chunks_and_drops_newest_when_full() {
        use super::{SoundboardReverseTap, SoundboardTapGuard, TAP_RETURN_RING_CAPACITY};
        use crate::audio_io::{pop_reverse_ref_samples, AEC_REVERSE_RING_CAPACITY_SAMPLES};

        let tap = SoundboardReverseTap::new();
        let (prod, mut cons) = rtrb::RingBuffer::<f32>::new(AEC_REVERSE_RING_CAPACITY_SAMPLES);
        tap.attach(prod);

        let (gen1, taken) = tap.take_if_changed(0).expect("initial attach visible");
        assert!(taken.is_some());
        assert!(tap.take_if_changed(gen1).is_none());

        let (ret_prod, mut ret_cons) = rtrb::RingBuffer::new(TAP_RETURN_RING_CAPACITY);
        let mut guard = SoundboardTapGuard::new(taken.map(|p| (gen1, p)), ret_prod);

        // Push arbitrary callback chunk sizes: 256, 512, 1024 stereo frames.
        let mut expected = Vec::new();
        for frames in [256usize, 512, 1024] {
            let mut stereo = Vec::with_capacity(frames * 2);
            for i in 0..frames {
                let l = if i == 3 && frames == 256 {
                    f32::NAN
                } else {
                    0.6
                };
                let r = if i == 3 && frames == 256 {
                    f32::INFINITY
                } else {
                    -0.2
                };
                stereo.push(l);
                stereo.push(r);
                let exp_l = if l.is_finite() { l } else { 0.0 };
                let exp_r = if r.is_finite() { r } else { 0.0 };
                expected.push((0.5 * (exp_l + exp_r)).clamp(-1.0, 1.0));
            }
            guard.push_stereo_f32(&stereo);
        }

        let mut got = vec![0.0_f32; expected.len()];
        let popped = pop_reverse_ref_samples(&mut cons, &mut got);
        assert_eq!(popped, expected.len());
        for (idx, (&a, &e)) in got.iter().zip(expected.iter()).enumerate() {
            assert!(
                (a - e).abs() < 1e-6,
                "sample {idx}: actual={a} expected={e}"
            );
        }

        // Fill ring to capacity, then verify additional writes drop newest without blocking.
        let big = vec![0.5_f32; (AEC_REVERSE_RING_CAPACITY_SAMPLES + 512) * 2];
        guard.push_stereo_f32(&big);
        assert_eq!(cons.slots(), AEC_REVERSE_RING_CAPACITY_SAMPLES);

        // Dropping the guard returns the producer over the wait-free ring.
        drop(guard);
        let (ret_gen, ret_p) = ret_cons.pop().expect("producer returned on drop");
        assert_eq!(ret_gen, gen1);
        tap.return_if_current(ret_gen, ret_p);

        // Re-taking with seen_gen=0 (simulating stream reopen) recovers the same ring producer.
        let (gen_reopen, recovered) = tap.take_if_changed(0).expect("recovered producer");
        assert_eq!(gen_reopen, gen1);
        assert!(recovered.is_some());

        // Clearing bumps generation and discards any stale returned producer.
        tap.clear();
        let (gen_clear, cleared_opt) = tap.take_if_changed(gen1).expect("clear visible");
        assert!(cleared_opt.is_none());
        tap.return_if_current(gen1, recovered.unwrap());
        assert!(tap.take_if_changed(gen_clear).is_none());
    }
}
