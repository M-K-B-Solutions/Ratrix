//! `livekit` (`0.13`) implementation of [`RtcTransport`] and [`RtcTransportSession`] with
//! per-participant AES-GCM frame + data-channel E2EE (`KeyProvider`).

use std::{
    collections::{BTreeSet, HashMap},
    future::Future,
    pin::Pin,
    sync::{
        atomic::{AtomicBool, AtomicU32, Ordering},
        Arc, Condvar,
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use futures_util::StreamExt;
use livekit::{
    e2ee::{
        key_provider::{
            KeyDerivationAlgorithm, KeyProvider, KeyProviderOptions, DEFAULT_FAILURE_TOLERANCE,
            DEFAULT_RATCHET_SALT, DEFAULT_RATCHET_WINDOW_SIZE,
        },
        E2eeOptions, EncryptionType,
    },
    id::{ParticipantIdentity, TrackSid},
    options::{
        AudioEncoding, DegradationPreference, FecProtection, TrackPublishOptions,
        VideoCodec as LkVideoCodec, VideoEncoderBackend, VideoEncoding,
    },
    prelude::{
        LocalAudioTrack, LocalTrack, LocalVideoTrack, Participant, RemoteTrack, Room, RoomEvent,
        RoomOptions, TrackDimension, TrackKind, TrackSource,
    },
    webrtc::{
        audio_frame::AudioFrame,
        audio_source::{native::NativeAudioSource, AudioSourceOptions, RtcAudioSource},
        audio_stream::native::NativeAudioStream,
        native::yuv_helper,
        stats::{QualityLimitationReason, RtcStats},
        video_frame::{BoxVideoBuffer, I420Buffer, VideoBuffer, VideoFrame, VideoRotation},
        video_source::{
            native::NativeVideoSource, RtcVideoSource, VideoResolution as WebRtcVideoResolution,
        },
        video_stream::native::NativeVideoStream,
    },
    DataPacket, DataPacketKind,
};
use ratrix_media::{
    frame_channel, AudioChannels, EncoderBackend, FrameBufferRecycler, FrameReceiver, FrameSender,
    LinearResampler, PixelFormat, RawAudioFrame, RawVideoFrame, VideoCodec,
    CANONICAL_AUDIO_SAMPLE_RATE_HZ, DEFAULT_AUDIO_QUEUE_CAPACITY, DEFAULT_VIDEO_QUEUE_CAPACITY,
};
use tokio::{sync::Mutex as TokioMutex, task::JoinHandle};
use zeroize::Zeroizing;

use crate::{
    encoder::{FrameRatePreset, ResolutionPreset, ResolvedScreensharePlan},
    error::RtcError,
    mixer::{f32_to_i16_into, AudioTrackRole},
    signalling::LIVEKIT_KEY_RING_SIZE,
    telemetry::{
        format_quality_limitation_durations, join_display, per_frame_average, CaptureWindowSummary,
        InboundVideoSummary, MediaSourceVideoSummary, OutboundVideoSummary, RawTransportStats,
        RemoteInboundSummary, ScreenshareCaptureStats, ScreenshareFrameDropSummary, StatsLogGate,
        SCREENSHARE_STATS_LOG_INTERVAL,
    },
    tls::ensure_rustls_crypto_provider,
    traits::{
        ConnectRequest, RtcTransport, RtcTransportSession, ScreenshareAudioPublishSpec,
        ScreenshareVideoPublishSpec, TransportEvent,
    },
    voice::VoiceProfile,
};

use std::sync::Mutex as StdMutex;

const SCREENSHARE_AUDIO_BITRATE_BPS: u64 = 128_000;
const AUDIO_CHUNK_FRAMES_10MS: usize = (CANONICAL_AUDIO_SAMPLE_RATE_HZ as usize) / 100; // 480 frames = 10 ms
const LIVEKIT_TEARDOWN_TIMEOUT: Duration = Duration::from_secs(3);
const REMOTE_STREAM_ABORT_TIMEOUT: Duration = Duration::from_millis(250);
const DATA_PUBLISH_TIMEOUT: Duration = Duration::from_secs(5);
const MIN_FRAME_TIMESTAMP_STEP_US: i64 = 1_000;
const SCREENSHARE_IDLE_KEEPALIVE_INTERVAL: Duration = Duration::from_millis(1_000);
const SCREENSHARE_REFRESH_MIN_GAP: Duration = Duration::from_millis(50);
const REMOTE_VIDEO_POOL_MAX_BUFFERS: usize = 3;
const REMOTE_VIDEO_POOL_MAX_BUFFER_BYTES: usize = 16 * 1024 * 1024;

/// Stream-local bounded buffer pool for decoded remote video frames.
///
/// Recycled buffers are automatically discarded once the stream task and all in-flight frames
/// carrying the `FrameBufferRecycler` handle are dropped.
struct RemoteVideoBufferPool {
    buffers: Arc<StdMutex<Vec<Vec<u8>>>>,
    recycler: FrameBufferRecycler,
}

impl RemoteVideoBufferPool {
    fn new() -> Self {
        let buffers = Arc::new(StdMutex::new(Vec::with_capacity(
            REMOTE_VIDEO_POOL_MAX_BUFFERS,
        )));
        let pool_ref = Arc::clone(&buffers);
        let recycler = FrameBufferRecycler::new(move |mut buf: Vec<u8>| {
            if buf.capacity() == 0 || buf.capacity() > REMOTE_VIDEO_POOL_MAX_BUFFER_BYTES {
                return;
            }
            buf.clear();
            let mut guard = pool_ref.lock().unwrap_or_else(|e| e.into_inner());
            if guard.len() < REMOTE_VIDEO_POOL_MAX_BUFFERS {
                guard.push(buf);
            }
        });
        Self { buffers, recycler }
    }

    fn take(&self) -> (Vec<u8>, FrameBufferRecycler) {
        let buf = self
            .buffers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .pop()
            .unwrap_or_default();
        (buf, self.recycler.clone())
    }
}

/// Queries `libwebrtc` for the video encoder backends compiled and available in this runtime.
pub fn probe_livekit_runtime_encoders() -> Vec<EncoderBackend> {
    let mut out = Vec::new();
    for backend in VideoEncoderBackend::list_available() {
        let mapped = match backend {
            VideoEncoderBackend::Nvenc => Some(EncoderBackend::Nvenc),
            VideoEncoderBackend::Vaapi => Some(EncoderBackend::Vaapi),
            VideoEncoderBackend::Software => Some(EncoderBackend::Software),
            #[cfg(target_os = "windows")]
            VideoEncoderBackend::Hardware => Some(EncoderBackend::MediaFoundation),
            #[cfg(not(target_os = "windows"))]
            VideoEncoderBackend::Hardware => None,
            _ => None,
        };
        if let Some(enc) = mapped {
            if !out.contains(&enc) {
                out.push(enc);
            }
        }
    }
    if !out.contains(&EncoderBackend::Software) {
        out.push(EncoderBackend::Software);
    }
    out
}

/// Builds LiveKit [`TrackPublishOptions`] for screenshare video publishing.
///
/// Uses single-layer encoding (`simulcast: false`) with [`DegradationPreference::MaintainFramerate`]
/// and [`FecProtection::adaptive`] across all codecs/backends so `libwebrtc` GCC pushes
/// aggressively to `max_bitrate_bps`, keeps FPS smooth (never dropping toward slideshow fps),
/// scales resolution down only under real congestion, and avoids the `libwebrtc` FlexFEC/simulcast
/// conflict and duplicate parallel CPU encoders.
pub fn build_screenshare_video_publish_options(
    plan: &ResolvedScreensharePlan,
) -> TrackPublishOptions {
    let cfg = &plan.config;
    TrackPublishOptions {
        source: TrackSource::Screenshare,
        video_codec: map_video_codec(cfg.codec),
        simulcast: false,
        video_encoding: Some(VideoEncoding {
            max_bitrate: cfg.max_bitrate_bps,
            max_framerate: cfg.fps.as_f64(),
        }),
        video_encoder: map_encoder_backend(plan.selected_encoder.backend),
        fec: FecProtection::adaptive(),
        degradation_preference: Some(if cfg.preserve_resolution {
            DegradationPreference::MaintainFramerateAndResolution
        } else {
            DegradationPreference::MaintainFramerate
        }),
        ..Default::default()
    }
}

/// Builds LiveKit [`AudioSourceOptions`] for system/desktop screenshare audio.
///
/// Explicitly disables voice-centric DSP (AEC / NS / AGC) so game, music, and desktop audio
/// is never distorted or voice-gated.
pub fn build_screenshare_audio_source_options() -> AudioSourceOptions {
    AudioSourceOptions {
        echo_cancellation: false,
        noise_suppression: false,
        auto_gain_control: false,
    }
}

/// Builds LiveKit [`AudioSourceOptions`] for the voice microphone track.
///
/// Every voice profile disables libwebrtc's source DSP: echo cancellation and noise suppression
/// already run locally (`ApmStage`, `nnnoiseless`) and must not be stacked a second time.
fn build_microphone_audio_source_options() -> AudioSourceOptions {
    AudioSourceOptions {
        echo_cancellation: false,
        noise_suppression: false,
        auto_gain_control: false,
    }
}

/// Channel count requested from LiveKit's decoder for a remote audio track. Voice is published
/// mono and upmixed by [`normalize_remote_audio_frame`]; screenshare audio stays stereo.
fn remote_audio_stream_channels(role: AudioTrackRole) -> i32 {
    match role {
        AudioTrackRole::Voice => 1,
        AudioTrackRole::ScreenShareAudio => 2,
    }
}

/// Builds LiveKit [`TrackPublishOptions`] for the dedicated `TrackSource::ScreenshareAudio` track.
pub fn build_screenshare_audio_publish_options() -> TrackPublishOptions {
    TrackPublishOptions {
        source: TrackSource::ScreenshareAudio,
        dtx: false,
        red: true,
        audio_encoding: Some(AudioEncoding {
            max_bitrate: SCREENSHARE_AUDIO_BITRATE_BPS,
        }),
        ..Default::default()
    }
}

/// Generates strictly positive, monotonically increasing microsecond timestamps anchored to the
/// `NativeVideoSource` clock epoch when the screenshare pump starts (after `publish_track().await`).
#[derive(Debug, Clone)]
struct MonotonicFrameTimestamper {
    anchor_epoch_us: i64,
    anchor_instant: Instant,
    last_ts_us: Option<i64>,
}

impl MonotonicFrameTimestamper {
    fn new() -> Self {
        let now_epoch_us = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .ok()
            .and_then(|d| i64::try_from(d.as_micros()).ok())
            .unwrap_or(1)
            .max(1);
        Self::with_anchor(now_epoch_us, Instant::now())
    }

    fn with_anchor(anchor_epoch_us: i64, anchor_instant: Instant) -> Self {
        Self {
            anchor_epoch_us: anchor_epoch_us.max(1),
            anchor_instant,
            last_ts_us: None,
        }
    }

    fn next_timestamp_us(&mut self, now: Instant) -> i64 {
        let elapsed_us = i64::try_from(
            now.saturating_duration_since(self.anchor_instant)
                .as_micros(),
        )
        .unwrap_or(i64::MAX);
        let mut candidate = self.anchor_epoch_us.saturating_add(elapsed_us).max(1);
        if let Some(prev) = self.last_ts_us {
            let min_next = prev.saturating_add(MIN_FRAME_TIMESTAMP_STEP_US);
            if candidate < min_next {
                candidate = min_next;
            }
        }
        self.last_ts_us = Some(candidate);
        candidate
    }
}

/// Fixed-interval deadline pacer for the `ratrix-screen-encode` OS thread.
///
/// Advances `next_deadline += min_interval` instead of stamping `Instant::now()` after CPU
/// I420 conversion so conversion latency never drags 30/60 FPS down to 28 FPS, while clamping
/// after static-screen stalls so resuming capture never emits a catch-up frame burst.
#[derive(Debug, Clone)]
struct FrameDeadlinePacer {
    min_interval: Duration,
    next_deadline: Option<Instant>,
}

impl FrameDeadlinePacer {
    fn new(fps: u32) -> Self {
        let min_interval = Duration::from_nanos(1_000_000_000 / u64::from(fps.max(1)));
        Self {
            min_interval,
            next_deadline: None,
        }
    }

    /// Updates the target FPS in place without resetting steady-state pacing.
    /// When raising FPS, clamps any far-out deadline to `now + new_interval` so the faster rate
    /// takes effect immediately.
    #[inline]
    fn set_fps(&mut self, fps: u32, now: Instant) {
        let new_interval = Duration::from_nanos(1_000_000_000 / u64::from(fps.max(1)));
        if self.min_interval == new_interval {
            return;
        }
        self.min_interval = new_interval;
        if let Some(deadline) = self.next_deadline {
            let cap = now + new_interval;
            if deadline > cap {
                self.next_deadline = Some(cap);
            }
        }
    }

    #[inline]
    fn sleep_until_target(&self, now: Instant) -> Option<Instant> {
        self.next_deadline.filter(|&deadline| deadline > now)
    }

    #[inline]
    fn advance_after_send(&mut self, now: Instant) {
        let next = match self.next_deadline {
            None => now + self.min_interval,
            Some(deadline) if now > deadline + self.min_interval => now + self.min_interval,
            Some(deadline) => deadline + self.min_interval,
        };
        self.next_deadline = Some(next);
    }
}

/// Deterministic idle-keepalive and late-joiner refresh scheduler for `ratrix-screen-encode`.
///
/// On Wayland/PipeWire, static windows stop emitting new damage frames. While live frames are
/// flowing faster than `idle_interval`, this scheduler never fires. Once capture goes idle, it
/// schedules a bounded ~1 Hz keepalive (or an immediate debounced refresh when a late-joining
/// viewer connects) so `libwebrtc` can emit SPS/PPS + IDR keyframes without stalling.
#[derive(Debug, Clone)]
struct ScreenVideoKeepaliveState {
    idle_interval: Duration,
    refresh_min_gap: Duration,
    last_sent: Option<Instant>,
    pending_refresh_deadline: Option<Instant>,
    has_cached_frame: bool,
    keepalive_frames_sent: u64,
    refresh_frames_sent: u64,
}

impl ScreenVideoKeepaliveState {
    fn new(idle_interval: Duration, refresh_min_gap: Duration) -> Self {
        Self {
            idle_interval,
            refresh_min_gap,
            last_sent: None,
            pending_refresh_deadline: None,
            has_cached_frame: false,
            keepalive_frames_sent: 0,
            refresh_frames_sent: 0,
        }
    }

    #[cfg(test)]
    #[inline]
    fn has_cached_frame(&self) -> bool {
        self.has_cached_frame
    }

    #[inline]
    fn on_live_frame_sent(&mut self, now: Instant) {
        self.has_cached_frame = true;
        self.last_sent = Some(now);
        // Live frame already satisfies any pending late-joiner refresh.
        self.pending_refresh_deadline = None;
    }

    /// Requests a late-joiner refresh at `now`.
    ///
    /// Returns `true` if a cached frame should be re-submitted immediately; returns `false` if
    /// no frame is cached yet or if a frame was just sent within `refresh_min_gap` (in which case
    /// `pending_refresh_deadline` is armed so the refresh still fires after the short gap if
    /// capture goes static).
    fn request_refresh(&mut self, now: Instant) -> bool {
        if !self.has_cached_frame {
            return false;
        }
        if let Some(last) = self.last_sent {
            let earliest = last + self.refresh_min_gap;
            if now < earliest {
                self.pending_refresh_deadline = Some(earliest);
                return false;
            }
        }
        self.pending_refresh_deadline = None;
        true
    }

    /// Returns the next timer deadline (`(instant, is_refresh)`), preferring a pending
    /// debounced late-joiner refresh over the slower idle keepalive.
    fn next_deadline(&self) -> Option<(Instant, bool)> {
        if !self.has_cached_frame {
            return None;
        }
        let idle = self.last_sent.map(|t| t + self.idle_interval);
        match (self.pending_refresh_deadline, idle) {
            (Some(r), Some(i)) if r <= i => Some((r, true)),
            (Some(r), None) => Some((r, true)),
            (_, Some(i)) => Some((i, false)),
            (None, None) => None,
        }
    }

    fn on_resubmit_sent(&mut self, now: Instant, is_refresh: bool) -> u64 {
        self.last_sent = Some(now);
        self.pending_refresh_deadline = None;
        if is_refresh {
            self.refresh_frames_sent = self.refresh_frames_sent.saturating_add(1);
            self.refresh_frames_sent
        } else {
            self.keepalive_frames_sent = self.keepalive_frames_sent.saturating_add(1);
            self.keepalive_frames_sent
        }
    }
}

/// Lock-free live resolution cap (`0` = native) and FPS target read by `ratrix-screen-encode`.
struct LiveScreenshareTarget {
    max_width: AtomicU32,
    max_height: AtomicU32,
    target_fps: AtomicU32,
    /// When `true` (Dual-App tight-packed canvases), bounds scaling by total pixel-area budget
    /// (`max_width * max_height`) rather than clamping width/height independently so `2560x720`
    /// or `2304x896` passes through at 1:1. Single-app screenshare keeps `false` (untouched path).
    scale_by_pixel_budget: AtomicBool,
}

impl LiveScreenshareTarget {
    fn new(
        resolution: ResolutionPreset,
        fps: FrameRatePreset,
        scale_by_pixel_budget: bool,
    ) -> Self {
        let (w, h) = resolution.max_bounds().unwrap_or((0, 0));
        Self {
            max_width: AtomicU32::new(w),
            max_height: AtomicU32::new(h),
            target_fps: AtomicU32::new(fps.as_u32()),
            scale_by_pixel_budget: AtomicBool::new(scale_by_pixel_budget),
        }
    }

    fn update(&self, resolution: ResolutionPreset, fps: FrameRatePreset) {
        let (w, h) = resolution.max_bounds().unwrap_or((0, 0));
        self.max_width.store(w, Ordering::Release);
        self.max_height.store(h, Ordering::Release);
        self.target_fps.store(fps.as_u32(), Ordering::Release);
    }

    fn load_bounds_and_fps(&self) -> (Option<(u32, u32)>, u32, bool) {
        let w = self.max_width.load(Ordering::Acquire);
        let h = self.max_height.load(Ordering::Acquire);
        let fps = self.target_fps.load(Ordering::Acquire).max(1);
        let bounds = (w > 0 && h > 0).then_some((w, h));
        let by_budget = self.scale_by_pixel_budget.load(Ordering::Acquire);
        (bounds, fps, by_budget)
    }
}

struct ScreenEncodeMailboxState {
    latest_frame: Option<Arc<RawVideoFrame>>,
    refresh_requested: bool,
    stop: bool,
    input_closed: bool,
}

/// Bounded 1-slot drop-oldest mailbox + condvar wakeup shared between Tokio producers and the
/// dedicated `ratrix-screen-encode` OS thread.
struct ScreenEncodeControl {
    target: LiveScreenshareTarget,
    state: StdMutex<ScreenEncodeMailboxState>,
    wake: Condvar,
}

impl ScreenEncodeControl {
    fn new(
        resolution: ResolutionPreset,
        fps: FrameRatePreset,
        scale_by_pixel_budget: bool,
    ) -> Self {
        Self {
            target: LiveScreenshareTarget::new(resolution, fps, scale_by_pixel_budget),
            state: StdMutex::new(ScreenEncodeMailboxState {
                latest_frame: None,
                refresh_requested: false,
                stop: false,
                input_closed: false,
            }),
            wake: Condvar::new(),
        }
    }

    /// Inserts `frame` into the 1-slot drop-oldest mailbox. Returns `false` if stop was signaled.
    fn push_frame(&self, frame: Arc<RawVideoFrame>) -> bool {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if guard.stop {
            return false;
        }
        let was_empty = guard.latest_frame.is_none();
        guard.latest_frame = Some(frame);
        drop(guard);
        if was_empty {
            self.wake.notify_one();
        }
        true
    }

    fn mark_input_closed(&self) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.input_closed = true;
        drop(guard);
        self.wake.notify_all();
    }

    fn request_refresh(&self) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if guard.stop {
            return;
        }
        guard.refresh_requested = true;
        drop(guard);
        self.wake.notify_one();
    }

    fn update_target(&self, resolution: ResolutionPreset, fps: FrameRatePreset) {
        self.target.update(resolution, fps);
        // Wake the encode thread immediately if it is parked on a slower pacer interval.
        let _guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        self.wake.notify_one();
    }

    fn signal_stop(&self) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.stop = true;
        guard.latest_frame = None;
        drop(guard);
        self.wake.notify_all();
    }
}

type SharedScreenEncodeControl = Arc<StdMutex<Option<Arc<ScreenEncodeControl>>>>;

fn request_shared_screen_refresh(slot: &SharedScreenEncodeControl) {
    let control = slot.lock().unwrap_or_else(|e| e.into_inner()).clone();
    if let Some(control) = control {
        control.request_refresh();
    }
}

struct ScreenEncodeWorker {
    control: Arc<ScreenEncodeControl>,
    forwarder: Option<JoinHandle<()>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl ScreenEncodeWorker {
    fn signal_stop(&mut self) {
        if let Some(fwd) = self.forwarder.take() {
            fwd.abort();
        }
        self.control.signal_stop();
    }

    async fn stop_and_join(mut self) {
        self.control.signal_stop();
        if let Some(fwd) = self.forwarder.take() {
            fwd.abort();
            let _ = tokio::time::timeout(Duration::from_millis(250), fwd).await;
        }
        if let Some(handle) = self.thread.take() {
            let join_task = tokio::task::spawn_blocking(move || {
                let _ = handle.join();
            });
            if tokio::time::timeout(LIVEKIT_TEARDOWN_TIMEOUT, join_task)
                .await
                .is_err()
            {
                tracing::warn!("Timed out joining ratrix-screen-encode thread during teardown");
            }
        }
    }
}

impl Drop for ScreenEncodeWorker {
    fn drop(&mut self) {
        self.signal_stop();
    }
}

fn run_screen_encode_thread(
    control: Arc<ScreenEncodeControl>,
    source: NativeVideoSource,
    capture_stats: Arc<ScreenshareCaptureStats>,
) {
    let (_, initial_fps, _) = control.target.load_bounds_and_fps();
    let mut pacer = FrameDeadlinePacer::new(initial_fps);
    let mut timestamper = MonotonicFrameTimestamper::new();
    let mut keepalive = ScreenVideoKeepaliveState::new(
        SCREENSHARE_IDLE_KEEPALIVE_INTERVAL,
        SCREENSHARE_REFRESH_MIN_GAP,
    );
    let mut last_frame: Option<VideoFrame<I420Buffer>> = None;
    let mut last_dims: Option<(u32, u32, u32, u32)> = None;

    let mut guard = control.state.lock().unwrap_or_else(|e| e.into_inner());
    loop {
        if guard.stop {
            break;
        }

        let now = Instant::now();
        let (target_bounds, target_fps, scale_by_pixel_budget) =
            control.target.load_bounds_and_fps();
        pacer.set_fps(target_fps, now);

        if guard.latest_frame.is_some() {
            if let Some(pacer_target) = pacer.sleep_until_target(now) {
                let wait_dur = pacer_target.saturating_duration_since(now);
                let (next_guard, _) = control
                    .wake
                    .wait_timeout(guard, wait_dur)
                    .unwrap_or_else(|e| e.into_inner());
                guard = next_guard;
                continue;
            }

            let Some(latest) = guard.latest_frame.take() else {
                continue;
            };
            // A live frame satisfies any pending late-joiner refresh request.
            guard.refresh_requested = false;
            // Capture timestamp BEFORE CPU conversion/scaling so conversion latency never injects
            // jitter into WebRTC BWE/pacer timestamps.
            let frame_instant = Instant::now();
            drop(guard);

            let src_w = latest.width();
            let src_h = latest.height();
            let src_fmt = latest.format().as_str();
            let convert_started = Instant::now();
            let i420_opt =
                convert_raw_frame_to_i420_for_target(&latest, target_bounds, scale_by_pixel_budget);
            capture_stats.record_convert(convert_started.elapsed(), i420_opt.is_some());
            drop(latest);

            if let Some(i420) = i420_opt {
                let out_w = i420.width();
                let out_h = i420.height();
                let dims = (src_w, src_h, out_w, out_h);
                match last_dims {
                    None => {
                        tracing::info!(
                            src_width = src_w,
                            src_height = src_h,
                            width = out_w,
                            height = out_h,
                            format = src_fmt,
                            "Local screenshare first video frame encoded"
                        );
                        last_dims = Some(dims);
                    }
                    Some((prev_sw, prev_sh, prev_ow, prev_oh))
                        if dims != (prev_sw, prev_sh, prev_ow, prev_oh) =>
                    {
                        tracing::info!(
                            old_src_width = prev_sw,
                            old_src_height = prev_sh,
                            old_width = prev_ow,
                            old_height = prev_oh,
                            src_width = src_w,
                            src_height = src_h,
                            width = out_w,
                            height = out_h,
                            format = src_fmt,
                            "Local screenshare video resolution changed mid-stream"
                        );
                        last_dims = Some(dims);
                    }
                    _ => {}
                }
                let ts = timestamper.next_timestamp_us(frame_instant);
                let vf = VideoFrame {
                    rotation: VideoRotation::VideoRotation0,
                    timestamp_us: ts,
                    frame_metadata: None,
                    buffer: i420,
                };
                capture_stats.record_capture(false, source.capture_frame(&vf));
                last_frame = Some(vf);
                let now_after = Instant::now();
                pacer.advance_after_send(now_after);
                keepalive.on_live_frame_sent(now_after);
            }

            guard = control.state.lock().unwrap_or_else(|e| e.into_inner());
            continue;
        }

        if guard.input_closed {
            break;
        }

        if guard.refresh_requested {
            guard.refresh_requested = false;
            if keepalive.request_refresh(now) {
                drop(guard);
                if let Some(ref mut vf) = last_frame {
                    let send_now = Instant::now();
                    vf.timestamp_us = timestamper.next_timestamp_us(send_now);
                    capture_stats.record_capture(true, source.capture_frame(vf));
                    let count = keepalive.on_resubmit_sent(send_now, true);
                    tracing::debug!(
                        refresh_count = count,
                        width = vf.buffer.width(),
                        height = vf.buffer.height(),
                        timestamp_us = vf.timestamp_us,
                        "Re-submitted cached screenshare frame for late-joiner refresh"
                    );
                }
                guard = control.state.lock().unwrap_or_else(|e| e.into_inner());
                continue;
            }
        }

        if let Some((deadline, is_refresh)) = keepalive.next_deadline() {
            if now >= deadline {
                drop(guard);
                if let Some(ref mut vf) = last_frame {
                    let send_now = Instant::now();
                    vf.timestamp_us = timestamper.next_timestamp_us(send_now);
                    capture_stats.record_capture(true, source.capture_frame(vf));
                    let count = keepalive.on_resubmit_sent(send_now, is_refresh);
                    if is_refresh || count == 1 || count.is_multiple_of(30) {
                        tracing::debug!(
                            is_refresh,
                            count,
                            width = vf.buffer.width(),
                            height = vf.buffer.height(),
                            timestamp_us = vf.timestamp_us,
                            "Re-submitted cached screenshare frame (idle keepalive / late-joiner refresh)"
                        );
                    }
                }
                guard = control.state.lock().unwrap_or_else(|e| e.into_inner());
                continue;
            }
            let wait_dur = deadline.saturating_duration_since(now);
            let (next_guard, _) = control
                .wake
                .wait_timeout(guard, wait_dur)
                .unwrap_or_else(|e| e.into_inner());
            guard = next_guard;
        } else {
            guard = control.wake.wait(guard).unwrap_or_else(|e| e.into_inner());
        }
    }
    drop(guard);
    drop(last_frame);
}

type RemoteStreamTaskMap = Arc<StdMutex<HashMap<(String, String), JoinHandle<()>>>>;

/// Computes speaking-state transitions between `previous` and `current` remote speaker sets,
/// emitting `(participant_id, false)` for participants that stopped speaking and `(participant_id, true)`
/// for participants that started speaking.
fn diff_active_speakers(
    previous: &mut BTreeSet<String>,
    current: BTreeSet<String>,
) -> Vec<(String, bool)> {
    let mut transitions = Vec::new();
    for pid in previous.iter() {
        if !current.contains(pid) {
            transitions.push((pid.clone(), false));
        }
    }
    for pid in &current {
        if !previous.contains(pid) {
            transitions.push((pid.clone(), true));
        }
    }
    *previous = current;
    transitions
}

/// Builds LiveKit [`KeyProviderOptions`] aligned with MatrixRTC / Element Call (`livekit-client`
/// JS raw-key `ArrayBuffer` import).
///
/// `livekit 0.13` defaults `key_derivation_algorithm` to `PBKDF2`, whereas Element Call derives
/// per-participant AES-GCM frame keys from raw 32-byte media keys using `HKDF` (HKDF-SHA256 with
/// salt `"LKFrameEncryptionKey"`). Using `HKDF` explicitly ensures cryptographic interoperability
/// on both send and receive.
pub(crate) fn build_livekit_key_provider_options() -> KeyProviderOptions {
    KeyProviderOptions {
        ratchet_window_size: DEFAULT_RATCHET_WINDOW_SIZE,
        ratchet_salt: DEFAULT_RATCHET_SALT.as_bytes().to_vec(),
        failure_tolerance: DEFAULT_FAILURE_TOLERANCE,
        key_ring_size: i32::from(LIVEKIT_KEY_RING_SIZE),
        key_derivation_algorithm: KeyDerivationAlgorithm::HKDF,
    }
}

/// Builds LiveKit [`RoomOptions`] matching the Matrix room's encryption state.
///
/// - When `enable_e2ee` is `true` (encrypted Matrix room), attaches AES-GCM frame + data-channel
///   encryption using `key_provider`.
/// - When `enable_e2ee` is `false` (unencrypted Matrix room), leaves `encryption = None` so
///   Ratrix interoperates cleanly with Element Web / Element Call without `FrameCryptor` mismatch.
pub(crate) fn build_livekit_room_options(
    enable_e2ee: bool,
    key_provider: Option<KeyProvider>,
) -> RoomOptions {
    let mut options = RoomOptions::default();
    options.auto_subscribe = false;
    // `adaptive_stream` pauses / downgrades remote video layers unless the viewer reports its
    // rendered viewport via `update_video_dimensions`, which Ratrix does not do yet (v0.4.7+).
    // Keep it off so simulcast peers never stall on low/paused layers.
    options.adaptive_stream = false;
    options.dynacast = true;
    options.encryption = if enable_e2ee {
        key_provider.map(|kp| E2eeOptions {
            encryption_type: EncryptionType::Gcm,
            key_provider: kp,
        })
    } else {
        None
    };
    options
}

/// Server-assigned SIDs of our own published tracks.
///
/// Shared (`Arc<StdMutex<_>>`, never held across `.await`) between the session (publish /
/// unpublish / stats) and the LiveKit event task. After a full reconnect LiveKit unpublishes and
/// republishes every local track with a *fresh* SID (`RoomEvent::LocalTrackRepublished`), so the
/// event task rewrites the matching slot; otherwise later unpublishes target a dead SID and leave
/// the republished track orphaned on the SFU.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
struct LocalPublicationSids {
    mic: Option<TrackSid>,
    screen_video: Option<TrackSid>,
    screen_audio: Option<TrackSid>,
}

type SharedLocalSids = Arc<StdMutex<LocalPublicationSids>>;

/// Result of reconciling one `LocalTrackRepublished` event against [`LocalPublicationSids`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LocalRepublishOutcome {
    /// Slot pointed at `previous_sid` and now holds the new SID.
    Updated(&'static str),
    /// Slot was already cleared (concurrent unpublish) or replaced by a newer publish: the
    /// republished track is orphaned and must be unpublished.
    Orphaned(&'static str),
    /// Source Ratrix never publishes (e.g. camera); ignore.
    Untracked,
}

impl LocalPublicationSids {
    fn slot_mut(&mut self, source: TrackSource) -> Option<(&'static str, &mut Option<TrackSid>)> {
        match source {
            TrackSource::Microphone => Some(("microphone", &mut self.mic)),
            TrackSource::Screenshare => Some(("screenshare_video", &mut self.screen_video)),
            TrackSource::ScreenshareAudio => Some(("screenshare_audio", &mut self.screen_audio)),
            _ => None,
        }
    }

    fn apply_republish(
        &mut self,
        source: TrackSource,
        previous_sid: &TrackSid,
        new_sid: TrackSid,
    ) -> LocalRepublishOutcome {
        let Some((track_kind, slot)) = self.slot_mut(source) else {
            return LocalRepublishOutcome::Untracked;
        };
        if slot.as_ref() == Some(previous_sid) {
            *slot = Some(new_sid);
            LocalRepublishOutcome::Updated(track_kind)
        } else {
            LocalRepublishOutcome::Orphaned(track_kind)
        }
    }
}

fn lock_sids(
    sids: &StdMutex<LocalPublicationSids>,
) -> std::sync::MutexGuard<'_, LocalPublicationSids> {
    sids.lock().unwrap_or_else(|e| e.into_inner())
}

/// Local sender E2EE key state, shared between the session and the LiveKit event task so a
/// republished track's new `FrameCryptor` can be re-synced to the *current* (possibly ratcheted)
/// local key index instead of the index-0 default.
struct LocalSenderE2ee {
    key_provider: Option<KeyProvider>,
    local_identity: String,
    /// Serializes `KeyProvider::set_key`, `reassert_local_key_index`, local `FrameCryptor`
    /// key-index updates, and `publish_data` so remote key installs never race data-channel
    /// encryption's read of `KeyProvider::latest_key_index`.
    key_lock: TokioMutex<(i32, Zeroizing<Vec<u8>>)>,
}

impl LocalSenderE2ee {
    fn reassert_local_key_index_locked(
        &self,
        local_idx: i32,
        local_key: &[u8],
    ) -> Result<(), RtcError> {
        let Some(ref key_provider) = self.key_provider else {
            return Ok(());
        };
        let prev_latest_key_index = key_provider.get_latest_key_index();
        if prev_latest_key_index != local_idx {
            let ok = key_provider.set_key(
                &ParticipantIdentity(self.local_identity.clone()),
                local_idx,
                local_key.to_vec(),
            );
            if !ok {
                tracing::error!(
                    local_identity = %self.local_identity,
                    local_idx,
                    prev_latest_key_index,
                    "Failed to reassert local E2EE key index on LiveKit KeyProvider"
                );
                return Err(RtcError::E2ee(format!(
                    "KeyProvider failed to reassert local key index {local_idx}"
                )));
            }
            tracing::debug!(
                local_identity = %self.local_identity,
                prev_latest_key_index,
                local_idx,
                "Reasserted KeyProvider latest_key_index back to local sender index"
            );
        }
        Ok(())
    }

    /// Reasserts the local key index and pushes it onto every local `FrameCryptor` via
    /// `sync_cryptors`. Returns `(key_index, cryptors_updated)`.
    async fn sync_sender_key<S>(
        &self,
        track_kind: &'static str,
        track_sid: &str,
        room_encrypted: bool,
        mut sync_cryptors: S,
    ) -> Result<(i32, usize), RtcError>
    where
        S: FnMut(i32) -> usize,
    {
        let guard = self.key_lock.lock().await;
        let key_index = guard.0;
        match reassert_then_sync_local_key(
            || self.reassert_local_key_index_locked(guard.0, &guard.1),
            || {
                if self.key_provider.is_none() {
                    0
                } else {
                    sync_cryptors(key_index)
                }
            },
        ) {
            Ok(updated) => {
                let latest_key_index = self
                    .key_provider
                    .as_ref()
                    .map(KeyProvider::get_latest_key_index);
                tracing::info!(
                    track_kind,
                    track_sid,
                    local_identity = %self.local_identity,
                    key_index,
                    ?latest_key_index,
                    local_frame_cryptors_updated = updated,
                    room_encrypted,
                    "Reasserted local E2EE key index and synced FrameCryptor"
                );
                Ok((key_index, updated))
            }
            Err(err) => {
                tracing::warn!(
                    %err,
                    track_kind,
                    track_sid,
                    key_index,
                    room_encrypted,
                    "Failed reasserting local E2EE key index after track publish"
                );
                Err(err)
            }
        }
    }
}

/// Pushes `key_index` onto every local-sender `FrameCryptor` of `room`.
fn sync_room_local_frame_cryptors(room: &Room, local_identity: &str, key_index: i32) -> usize {
    let cryptors = room.e2ee_manager().frame_cryptors();
    apply_local_key_index_to_cryptors(
        local_identity,
        key_index,
        cryptors
            .into_iter()
            .map(|((pid, _sid), cryptor)| (pid.to_string(), cryptor)),
        |cryptor, idx| cryptor.set_key_index(idx),
    )
}

/// Handles `RoomEvent::LocalTrackRepublished`: rewrites the stored SID for the track's source and,
/// when it was a track we still own, re-syncs its sender `FrameCryptor` to the current local key
/// index (peers otherwise fail to decrypt once the room key ratcheted past index `0`).
async fn reconcile_local_track_republished<S>(
    sids: &StdMutex<LocalPublicationSids>,
    e2ee: &LocalSenderE2ee,
    source: TrackSource,
    previous_sid: &TrackSid,
    new_sid: TrackSid,
    room_encrypted: bool,
    sync_cryptors: S,
) -> LocalRepublishOutcome
where
    S: FnMut(i32) -> usize,
{
    let new_sid_str = new_sid.to_string();
    let outcome = lock_sids(sids).apply_republish(source, previous_sid, new_sid);
    match outcome {
        LocalRepublishOutcome::Updated(track_kind) => {
            tracing::info!(
                track_kind,
                previous_sid = %previous_sid,
                track_sid = %new_sid_str,
                "LiveKit republished local track after full reconnect; updated stored SID"
            );
            let _ = e2ee
                .sync_sender_key(track_kind, &new_sid_str, room_encrypted, sync_cryptors)
                .await;
        }
        LocalRepublishOutcome::Orphaned(track_kind) => {
            tracing::warn!(
                track_kind,
                previous_sid = %previous_sid,
                track_sid = %new_sid_str,
                "LiveKit republished a local track Ratrix no longer owns; unpublishing orphan"
            );
        }
        LocalRepublishOutcome::Untracked => {}
    }
    outcome
}

/// Production [`RtcTransport`] backed by `livekit` (`0.13`, Apache-2.0).
#[derive(Debug, Default, Clone, Copy)]
pub struct LiveKitTransport;

impl RtcTransport for LiveKitTransport {
    async fn connect(
        &self,
        mut req: ConnectRequest,
    ) -> Result<
        (
            Box<dyn RtcTransportSession>,
            flume::Receiver<TransportEvent>,
        ),
        RtcError,
    > {
        ensure_rustls_crypto_provider();

        let enable_e2ee = req.enable_e2ee;
        let local_key_index = req.local_key_index;
        let local_key = Zeroizing::new(std::mem::take(&mut req.local_key));
        let key_provider = if enable_e2ee {
            let kp = KeyProvider::new(build_livekit_key_provider_options());
            let local_identity = ParticipantIdentity(req.local_sfu_identity.clone());
            if !kp.set_key(
                &local_identity,
                i32::from(local_key_index),
                (*local_key).clone(),
            ) {
                return Err(RtcError::E2ee(format!(
                    "KeyProvider rejected initial local key index {local_key_index} for `{}`",
                    req.local_sfu_identity
                )));
            }
            Some(kp)
        } else {
            None
        };

        let options = build_livekit_room_options(enable_e2ee, key_provider.clone());

        let (room, mut lk_events) = Room::connect(&req.sfu_url, &req.jwt, options)
            .await
            .map_err(|e| RtcError::Transport(format!("LiveKit connect failed: {e}")))?;
        let req_local_identity = req.local_sfu_identity.clone();
        drop(req);

        if enable_e2ee && !room.e2ee_manager().is_dc_encryption_enabled() {
            let _ = room.close().await;
            return Err(RtcError::E2ee(
                "LiveKit room-level data-channel encryption failed to initialize".to_owned(),
            ));
        }

        let actual_identity = room.local_participant().identity().to_string();
        let identity_mismatch = actual_identity != req_local_identity;
        if identity_mismatch {
            tracing::warn!(
                req_local_identity = %req_local_identity,
                actual_identity = %actual_identity,
                e2ee_enabled = enable_e2ee,
                local_key_index,
                "LiveKit JWT participant identity differed from requested local SFU identity"
            );
        }
        if let Some(ref kp) = key_provider {
            if identity_mismatch {
                // Re-install our local E2EE key under the server-confirmed participant identity too.
                if !kp.set_key(
                    &ParticipantIdentity(actual_identity.clone()),
                    i32::from(local_key_index),
                    (*local_key).clone(),
                ) {
                    let _ = room.close().await;
                    return Err(RtcError::E2ee(format!(
                        "KeyProvider rejected local key index {local_key_index} for confirmed identity `{actual_identity}`"
                    )));
                }
            }
        }
        let latest_key_index = key_provider.as_ref().map(KeyProvider::get_latest_key_index);
        let e2ee = Arc::new(LocalSenderE2ee {
            key_provider,
            local_identity: actual_identity.clone(),
            key_lock: TokioMutex::new((i32::from(local_key_index), local_key)),
        });
        let room = Arc::new(room);
        let local_sids: SharedLocalSids = Arc::new(StdMutex::new(LocalPublicationSids::default()));
        tracing::info!(
            participant_id = %actual_identity,
            req_local_identity = %req_local_identity,
            identity_mismatch,
            e2ee_enabled = enable_e2ee,
            e2ee_kdf = if enable_e2ee { "HKDF" } else { "None" },
            ?latest_key_index,
            "LiveKit room connected"
        );

        let (evt_tx, evt_rx) = flume::bounded::<TransportEvent>(256);
        let remote_stream_tasks: RemoteStreamTaskMap = Arc::new(StdMutex::new(HashMap::new()));
        let screen_video_control: SharedScreenEncodeControl = Arc::new(StdMutex::new(None));

        // Emit participants that were already connected before we joined.
        for (pid, participant) in room.remote_participants() {
            let _ = evt_tx.try_send(TransportEvent::ParticipantConnected {
                participant_id: pid.to_string(),
                display_name: non_empty(participant.name()),
            });
            for (sid, pub_entry) in participant.track_publications() {
                if pub_entry.kind() == TrackKind::Audio
                    && pub_entry.source() == TrackSource::Microphone
                {
                    pub_entry.set_subscribed(true);
                } else if pub_entry.kind() == TrackKind::Video
                    && pub_entry.source() == TrackSource::Screenshare
                {
                    let _ = evt_tx.try_send(TransportEvent::RemoteVideoTrackPublished {
                        participant_id: pid.to_string(),
                        track_id: sid.to_string(),
                    });
                } else if pub_entry.kind() == TrackKind::Audio
                    && pub_entry.source() == TrackSource::ScreenshareAudio
                {
                    let _ = evt_tx.try_send(TransportEvent::RemoteAudioTrackPublished {
                        participant_id: pid.to_string(),
                        track_id: sid.to_string(),
                        role: AudioTrackRole::ScreenShareAudio,
                    });
                } else {
                    tracing::debug!(
                        participant_id = %pid,
                        track_id = %sid,
                        kind = ?pub_entry.kind(),
                        source = ?pub_entry.source(),
                        "Skipping unsupported remote track source at join time"
                    );
                }
                if let Some(track) = pub_entry.track() {
                    forward_subscribed_track(
                        pid.to_string(),
                        sid.to_string(),
                        pub_entry.source(),
                        track,
                        &evt_tx,
                        &remote_stream_tasks,
                    );
                }
            }
        }

        let remote_stream_tasks_ev = Arc::clone(&remote_stream_tasks);
        let screen_video_control_ev = Arc::clone(&screen_video_control);
        let local_sids_ev = Arc::clone(&local_sids);
        let e2ee_ev = Arc::clone(&e2ee);
        // Weak so the event task never keeps the `Room` alive past session teardown.
        let room_ev = Arc::downgrade(&room);
        let session_evt_tx = evt_tx.clone();
        let event_task = tokio::spawn(async move {
            let mut sent_disconnected = false;
            let mut active_speakers = BTreeSet::<String>::new();
            while let Some(ev) = lk_events.recv().await {
                match ev {
                    RoomEvent::ParticipantConnected(p) => {
                        let pid = p.identity().to_string();
                        tracing::info!(participant_id = %pid, "LiveKit remote participant connected");
                        request_shared_screen_refresh(&screen_video_control_ev);
                        let _ = evt_tx
                            .send_async(TransportEvent::ParticipantConnected {
                                participant_id: pid,
                                display_name: non_empty(p.name()),
                            })
                            .await;
                    }
                    RoomEvent::ParticipantDisconnected(p) => {
                        let pid = p.identity().to_string();
                        tracing::info!(participant_id = %pid, "LiveKit remote participant disconnected");
                        active_speakers.remove(&pid);
                        abort_and_await_participant_remote_streams(&remote_stream_tasks_ev, &pid)
                            .await;
                        let _ = evt_tx
                            .send_async(TransportEvent::ParticipantDisconnected {
                                participant_id: pid,
                            })
                            .await;
                    }
                    RoomEvent::TrackPublished {
                        publication,
                        participant,
                    } => {
                        if publication.kind() == TrackKind::Audio
                            && publication.source() == TrackSource::Microphone
                        {
                            publication.set_subscribed(true);
                        } else if publication.kind() == TrackKind::Video
                            && publication.source() == TrackSource::Screenshare
                        {
                            let pid = participant.identity().to_string();
                            let tid = publication.sid().to_string();
                            tracing::info!(
                                participant_id = %pid,
                                track_id = %tid,
                                source = ?publication.source(),
                                "LiveKit remote screenshare video published"
                            );
                            let _ = evt_tx
                                .send_async(TransportEvent::RemoteVideoTrackPublished {
                                    participant_id: pid,
                                    track_id: tid,
                                })
                                .await;
                        } else if publication.kind() == TrackKind::Audio
                            && publication.source() == TrackSource::ScreenshareAudio
                        {
                            let pid = participant.identity().to_string();
                            let tid = publication.sid().to_string();
                            tracing::info!(
                                participant_id = %pid,
                                track_id = %tid,
                                source = ?publication.source(),
                                "LiveKit remote screenshare audio published"
                            );
                            let _ = evt_tx
                                .send_async(TransportEvent::RemoteAudioTrackPublished {
                                    participant_id: pid,
                                    track_id: tid,
                                    role: AudioTrackRole::ScreenShareAudio,
                                })
                                .await;
                        } else {
                            tracing::debug!(
                                participant_id = %participant.identity(),
                                track_id = %publication.sid(),
                                kind = ?publication.kind(),
                                source = ?publication.source(),
                                "Skipping unsupported remote track source"
                            );
                        }
                    }
                    RoomEvent::TrackUnpublished {
                        publication,
                        participant,
                    } => {
                        if publication.kind() == TrackKind::Video
                            && publication.source() == TrackSource::Screenshare
                        {
                            let pid = participant.identity().to_string();
                            let tid = publication.sid().to_string();
                            tracing::info!(
                                participant_id = %pid,
                                track_id = %tid,
                                source = ?publication.source(),
                                "LiveKit remote screenshare video unpublished"
                            );
                            abort_and_await_remote_stream_task(&remote_stream_tasks_ev, &pid, &tid)
                                .await;
                            let _ = evt_tx
                                .send_async(TransportEvent::RemoteVideoTrackUnpublished {
                                    participant_id: pid,
                                    track_id: tid,
                                })
                                .await;
                        } else if publication.kind() == TrackKind::Audio
                            && publication.source() == TrackSource::ScreenshareAudio
                        {
                            let pid = participant.identity().to_string();
                            let tid = publication.sid().to_string();
                            tracing::info!(
                                participant_id = %pid,
                                track_id = %tid,
                                source = ?publication.source(),
                                "LiveKit remote screenshare audio unpublished"
                            );
                            abort_and_await_remote_stream_task(&remote_stream_tasks_ev, &pid, &tid)
                                .await;
                            let _ = evt_tx
                                .send_async(TransportEvent::RemoteAudioTrackUnpublished {
                                    participant_id: pid,
                                    track_id: tid,
                                    role: AudioTrackRole::ScreenShareAudio,
                                })
                                .await;
                        }
                    }
                    RoomEvent::TrackSubscribed {
                        track,
                        publication,
                        participant,
                    } => {
                        let pid = participant.identity().to_string();
                        let tid = publication.sid().to_string();
                        let source = publication.source();
                        tracing::info!(
                            participant_id = %pid,
                            track_id = %tid,
                            source = ?source,
                            encryption_type = ?publication.encryption_type(),
                            "LiveKit remote track subscribed"
                        );
                        forward_subscribed_track_async(
                            pid,
                            tid,
                            source,
                            track,
                            &evt_tx,
                            &remote_stream_tasks_ev,
                        )
                        .await;
                    }
                    RoomEvent::TrackUnsubscribed {
                        track,
                        publication,
                        participant,
                    } => {
                        let pid = participant.identity().to_string();
                        let tid = publication.sid().to_string();
                        tracing::info!(
                            participant_id = %pid,
                            track_id = %tid,
                            source = ?publication.source(),
                            "LiveKit remote track unsubscribed"
                        );
                        abort_and_await_remote_stream_task(&remote_stream_tasks_ev, &pid, &tid)
                            .await;
                        match track {
                            RemoteTrack::Audio(_) => {
                                let role = map_audio_role(publication.source());
                                let _ = evt_tx
                                    .send_async(TransportEvent::RemoteAudioTrackUnsubscribed {
                                        participant_id: pid,
                                        track_id: tid,
                                        role,
                                    })
                                    .await;
                            }
                            RemoteTrack::Video(_) => {
                                let _ = evt_tx
                                    .send_async(TransportEvent::RemoteVideoTrackUnsubscribed {
                                        participant_id: pid,
                                        track_id: tid,
                                    })
                                    .await;
                            }
                        }
                    }
                    RoomEvent::TrackMuted {
                        participant: Participant::Remote(remote),
                        publication,
                    } => {
                        let _ = evt_tx
                            .send_async(TransportEvent::TrackMuteChanged {
                                participant_id: remote.identity().to_string(),
                                role: map_audio_role(publication.source()),
                                muted: true,
                            })
                            .await;
                    }
                    RoomEvent::TrackUnmuted {
                        participant: Participant::Remote(remote),
                        publication,
                    } => {
                        let _ = evt_tx
                            .send_async(TransportEvent::TrackMuteChanged {
                                participant_id: remote.identity().to_string(),
                                role: map_audio_role(publication.source()),
                                muted: false,
                            })
                            .await;
                    }
                    RoomEvent::ActiveSpeakersChanged { speakers } => {
                        let current: BTreeSet<String> = speakers
                            .into_iter()
                            .filter_map(|speaker| match speaker {
                                Participant::Remote(remote) => Some(remote.identity().to_string()),
                                Participant::Local(_) => None,
                            })
                            .collect();
                        for (participant_id, speaking) in
                            diff_active_speakers(&mut active_speakers, current)
                        {
                            let _ = evt_tx
                                .send_async(TransportEvent::ParticipantSpeakingChanged {
                                    participant_id,
                                    speaking,
                                })
                                .await;
                        }
                    }
                    RoomEvent::E2eeStateChanged { participant, state } => {
                        let pid = participant.identity().to_string();
                        let state_label = format!("{state:?}");
                        let encrypted_ok = state_label == "Ok" || state_label == "KeyRatcheted";
                        if encrypted_ok {
                            tracing::info!(
                                participant_id = %pid,
                                state = %state_label,
                                "LiveKit E2EE frame cryptor state OK"
                            );
                        } else {
                            tracing::warn!(
                                participant_id = %pid,
                                state = %state_label,
                                "LiveKit E2EE frame cryptor error or missing key"
                            );
                        }
                        let _ = evt_tx
                            .send_async(TransportEvent::E2eeTrackStateChanged {
                                participant_id: pid,
                                track_id: String::new(),
                                encrypted_ok,
                                state_label,
                            })
                            .await;
                    }
                    RoomEvent::DataReceived {
                        payload,
                        topic,
                        kind,
                        participant,
                    } => {
                        let reliable = kind == DataPacketKind::Reliable;
                        let participant_id = participant.as_ref().map(|p| p.identity().to_string());
                        // Fail-closed: LiveKit synchronously updates `is_data_encrypted` before
                        // dispatching `DataReceived`, so any unencrypted packet makes `is_encrypted()`
                        // return `false`. Anonymous (`None`) packets are also rejected as unencrypted.
                        let was_encrypted = participant.as_ref().is_some_and(|p| p.is_encrypted());
                        let _ = evt_tx
                            .send_async(TransportEvent::DataPacketReceived {
                                participant_id,
                                topic,
                                payload: (*payload).clone(),
                                reliable,
                                was_encrypted,
                            })
                            .await;
                    }
                    RoomEvent::Reconnecting => {
                        let _ = evt_tx.send_async(TransportEvent::Reconnecting).await;
                    }
                    RoomEvent::Reconnected => {
                        if lock_sids(&local_sids_ev).screen_video.is_some() {
                            request_shared_screen_refresh(&screen_video_control_ev);
                            tracing::info!(
                                "LiveKit reconnected with active local screenshare; requested keyframe refresh"
                            );
                        }
                        let _ = evt_tx.send_async(TransportEvent::Reconnected).await;
                    }
                    RoomEvent::LocalTrackRepublished {
                        previous_sid,
                        publication,
                        ..
                    } => {
                        let Some(room) = room_ev.upgrade() else {
                            continue;
                        };
                        let new_sid = publication.sid();
                        let room_encrypted = room.e2ee_manager().enabled();
                        let local_identity = e2ee_ev.local_identity.clone();
                        let outcome = reconcile_local_track_republished(
                            &local_sids_ev,
                            &e2ee_ev,
                            publication.source(),
                            &previous_sid,
                            new_sid.clone(),
                            room_encrypted,
                            |idx| sync_room_local_frame_cryptors(&room, &local_identity, idx),
                        )
                        .await;
                        if let LocalRepublishOutcome::Orphaned(_) = outcome {
                            match tokio::time::timeout(
                                LIVEKIT_TEARDOWN_TIMEOUT,
                                room.local_participant().unpublish_track(&new_sid),
                            )
                            .await
                            {
                                Ok(Ok(_)) => {}
                                Ok(Err(err)) => tracing::warn!(
                                    %err,
                                    track_sid = %new_sid,
                                    "Failed unpublishing orphaned republished local track"
                                ),
                                Err(_) => tracing::warn!(
                                    track_sid = %new_sid,
                                    "Timed out unpublishing orphaned republished local track"
                                ),
                            }
                        }
                    }
                    RoomEvent::TrackSubscriptionFailed {
                        participant,
                        error,
                        track_sid,
                    } => {
                        tracing::warn!(
                            participant_id = %participant.identity(),
                            track_id = %track_sid,
                            %error,
                            "LiveKit remote track subscription failed"
                        );
                    }
                    RoomEvent::Disconnected { reason } => {
                        tracing::info!(reason = ?reason, "LiveKit room disconnected");
                        abort_all_remote_streams(&remote_stream_tasks_ev);
                        let _ = evt_tx
                            .send_async(TransportEvent::Disconnected {
                                reason: Some(format!("{reason:?}")),
                            })
                            .await;
                        sent_disconnected = true;
                        break;
                    }
                    _ => {}
                }
            }
            if !sent_disconnected {
                abort_all_remote_streams(&remote_stream_tasks_ev);
                let _ = evt_tx
                    .send_async(TransportEvent::Disconnected {
                        reason: Some("LiveKit event stream closed".to_owned()),
                    })
                    .await;
            }
        });

        let session = LiveKitSession {
            room,
            e2ee,
            local_identity: actual_identity,
            local_sids,
            evt_tx: session_evt_tx,
            mic_track: None,
            mic_pump: None,
            screen_video_track: None,
            screen_video_worker: None,
            screen_video_control,
            screen_audio_track: None,
            screen_audio_pump: None,
            remote_stream_tasks,
            event_task: Some(event_task),
            inbound_video_stats_enabled: AtomicBool::new(false),
            last_logged_decoder_implementation: StdMutex::new(None),
            screenshare_capture_stats: Arc::new(ScreenshareCaptureStats::default()),
            screenshare_stats_gate: StdMutex::new(StatsLogGate::new(
                SCREENSHARE_STATS_LOG_INTERVAL,
            )),
        };

        Ok((Box::new(session), evt_rx))
    }
}

struct LiveKitSession {
    room: Arc<Room>,
    /// Shared with the event task for `LocalTrackRepublished` sender-key re-sync.
    e2ee: Arc<LocalSenderE2ee>,
    local_identity: String,
    /// Shared with the event task, which rewrites SIDs on `LocalTrackRepublished`.
    local_sids: SharedLocalSids,
    /// Lets local pumps surface failures (e.g. screenshare audio `capture_frame` errors).
    evt_tx: flume::Sender<TransportEvent>,
    mic_track: Option<LocalAudioTrack>,
    mic_pump: Option<JoinHandle<()>>,
    screen_video_track: Option<LocalVideoTrack>,
    screen_video_worker: Option<ScreenEncodeWorker>,
    screen_video_control: SharedScreenEncodeControl,
    screen_audio_track: Option<LocalAudioTrack>,
    screen_audio_pump: Option<JoinHandle<()>>,
    remote_stream_tasks: RemoteStreamTaskMap,
    event_task: Option<JoinHandle<()>>,
    /// Skips inbound video `InboundRtp` extraction while no remote video track is subscribed.
    inbound_video_stats_enabled: AtomicBool,
    /// Last `decoder_implementation` logged for inbound remote video stats; used to emit a
    /// single `tracing::info!` when it first appears or changes.
    last_logged_decoder_implementation: StdMutex<Option<String>>,
    /// Capture-side counters written by the screenshare video pump, drained every summary.
    screenshare_capture_stats: Arc<ScreenshareCaptureStats>,
    /// Rate-limits the structured screenshare frame-drop summary to one line every ~5 s.
    screenshare_stats_gate: StdMutex<StatsLogGate>,
}

impl Drop for LiveKitSession {
    fn drop(&mut self) {
        if let Some(t) = self.mic_pump.take() {
            t.abort();
        }
        if let Some(mut w) = self.screen_video_worker.take() {
            w.signal_stop();
        }
        if let Ok(mut guard) = self.screen_video_control.lock() {
            *guard = None;
        }
        if let Some(t) = self.screen_audio_pump.take() {
            t.abort();
        }
        if let Some(t) = self.event_task.take() {
            t.abort();
        }
        if let Ok(mut guard) = self.remote_stream_tasks.lock() {
            for (_, task) in guard.drain() {
                task.abort();
            }
        }
    }
}

impl RtcTransportSession for LiveKitSession {
    fn local_identity(&self) -> &str {
        &self.local_identity
    }

    fn is_e2ee_enabled(&self) -> bool {
        self.room.e2ee_manager().enabled()
    }

    fn is_data_encryption_enabled(&self) -> bool {
        self.room.e2ee_manager().is_dc_encryption_enabled()
    }

    fn set_participant_key<'a>(
        &'a self,
        participant_identity: &'a str,
        key_index: u8,
        key: &'a [u8],
    ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + 'a>> {
        Box::pin(async move {
            let Some(ref key_provider) = self.e2ee.key_provider else {
                return Ok(());
            };
            let mut guard = self.e2ee.key_lock.lock().await;
            let ok = key_provider.set_key(
                &ParticipantIdentity(participant_identity.to_owned()),
                i32::from(key_index),
                key.to_vec(),
            );
            if !ok {
                tracing::warn!(
                    participant_identity,
                    key_index,
                    "LiveKit KeyProvider rejected participant E2EE key"
                );
                return Err(RtcError::E2ee(format!(
                    "KeyProvider rejected key index {key_index} for `{participant_identity}`"
                )));
            }
            if participant_identity == self.local_identity {
                *guard = (i32::from(key_index), Zeroizing::new(key.to_vec()));
            } else {
                self.e2ee
                    .reassert_local_key_index_locked(guard.0, &guard.1)?;
            }
            tracing::debug!(
                participant_identity,
                key_index,
                is_local = (participant_identity == self.local_identity),
                "Installed participant E2EE key into LiveKit KeyProvider"
            );
            Ok(())
        })
    }

    fn ratchet_local_key<'a>(
        &'a self,
        key_index: u8,
        new_key: &'a [u8],
    ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + 'a>> {
        Box::pin(async move {
            let Some(ref key_provider) = self.e2ee.key_provider else {
                return Ok(());
            };
            let mut guard = self.e2ee.key_lock.lock().await;
            let idx = i32::from(key_index);
            let ok = key_provider.set_key(
                &ParticipantIdentity(self.local_identity.clone()),
                idx,
                new_key.to_vec(),
            );
            if !ok {
                tracing::error!(
                    local_identity = %self.local_identity,
                    key_index,
                    "LiveKit KeyProvider rejected ratcheted local E2EE key"
                );
                return Err(RtcError::E2ee(format!(
                    "KeyProvider rejected ratcheted local key index {key_index}"
                )));
            }
            *guard = (idx, Zeroizing::new(new_key.to_vec()));
            let updated = self.sync_local_frame_cryptors_key_index(idx);
            tracing::debug!(
                key_index,
                local_frame_cryptors_updated = updated,
                "Propagated ratcheted E2EE key index across local RTP sender FrameCryptors"
            );
            Ok(())
        })
    }

    fn publish_microphone(
        &mut self,
        profile: VoiceProfile,
    ) -> Pin<Box<dyn Future<Output = Result<FrameSender<RawAudioFrame>, RtcError>> + Send + '_>>
    {
        Box::pin(async move {
            self.unpublish_microphone().await?;

            let params = profile.params();
            let audio_opts = build_microphone_audio_source_options();
            let source = NativeAudioSource::new(audio_opts, CANONICAL_AUDIO_SAMPLE_RATE_HZ, 1, 100);
            let track = LocalAudioTrack::create_audio_track(
                "ratrix-mic",
                RtcAudioSource::Native(source.clone()),
            );

            let pub_opts = TrackPublishOptions {
                source: TrackSource::Microphone,
                dtx: params.dtx,
                red: params.red,
                audio_encoding: Some(AudioEncoding {
                    max_bitrate: params.opus_bitrate_bps,
                }),
                ..Default::default()
            };
            // LiveKit disables Opus RED on E2EE rooms, whatever was requested.
            let red_active = !self.is_e2ee_enabled() && pub_opts.red;

            let pub_handle = self
                .room
                .local_participant()
                .publish_track(LocalTrack::Audio(track.clone()), pub_opts)
                .await
                .map_err(|e| RtcError::Transport(format!("publish_microphone failed: {e}")))?;
            lock_sids(&self.local_sids).mic = Some(pub_handle.sid());
            self.sync_local_sender_e2ee_key("microphone", &pub_handle.sid().to_string())
                .await;

            let (tx, rx) = frame_channel::<RawAudioFrame>(DEFAULT_AUDIO_QUEUE_CAPACITY);
            let pump = spawn_audio_frame_pump(rx, source, 1, "microphone", None);

            tracing::info!(
                track_sid = %pub_handle.sid(),
                profile = ?profile,
                bitrate_bps = params.opus_bitrate_bps,
                red_active,
                "Published LiveKit microphone track"
            );

            self.mic_track = Some(track);
            self.mic_pump = Some(pump);
            Ok(tx)
        })
    }

    fn set_microphone_muted(
        &mut self,
        muted: bool,
    ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + '_>> {
        Box::pin(async move {
            if let Some(track) = &self.mic_track {
                if muted {
                    track.mute();
                } else {
                    track.unmute();
                }
            }
            Ok(())
        })
    }

    fn unpublish_microphone(
        &mut self,
    ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + '_>> {
        Box::pin(async move {
            if let Some(track) = &self.mic_track {
                track.mute();
            }
            if let Some(pump) = self.mic_pump.take() {
                pump.abort();
                let _ = tokio::time::timeout(LIVEKIT_TEARDOWN_TIMEOUT, pump).await;
            }
            self.mic_track = None;
            let mic_sid = lock_sids(&self.local_sids).mic.take();
            if let Some(sid) = mic_sid {
                match tokio::time::timeout(
                    LIVEKIT_TEARDOWN_TIMEOUT,
                    self.room.local_participant().unpublish_track(&sid),
                )
                .await
                {
                    Ok(Ok(_)) => {}
                    Ok(Err(err)) => {
                        tracing::warn!(%err, "unpublish_microphone failed during teardown");
                    }
                    Err(_) => {
                        tracing::warn!("Timed out waiting for LiveKit unpublish_microphone");
                    }
                }
            }
            Ok(())
        })
    }

    fn publish_screenshare_video(
        &mut self,
        spec: ScreenshareVideoPublishSpec,
    ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + '_>> {
        Box::pin(async move {
            self.unpublish_screenshare_video().await?;

            let cfg = &spec.plan.config;
            let (base_w, base_h) = cfg.resolution.max_bounds().unwrap_or((1920, 1080));
            let (init_w, init_h) = if cfg.dual_share.enabled {
                ratrix_media::compute_tight_dual_canvas_size(
                    base_w,
                    base_h,
                    cfg.dual_share.layout,
                    cfg.dual_share.focus_mode,
                    cfg.dual_share.swapped,
                    None,
                    None,
                )
            } else {
                (base_w, base_h)
            };
            let source = NativeVideoSource::new(
                WebRtcVideoResolution {
                    width: init_w,
                    height: init_h,
                },
                true,
            );

            let track = LocalVideoTrack::create_video_track(
                "ratrix-screen",
                RtcVideoSource::Native(source.clone()),
            );

            let pub_opts = build_screenshare_video_publish_options(&spec.plan);
            let room_encrypted = self.is_e2ee_enabled();

            tracing::info!(
                backend = ?spec.plan.selected_encoder.backend,
                codec = cfg.codec.label(),
                width = init_w,
                height = init_h,
                fps = cfg.fps.as_u32(),
                bitrate_bps = cfg.max_bitrate_bps,
                simulcast = pub_opts.simulcast,
                room_encrypted,
                fallback_reason = ?spec.plan.fallback_reason,
                "Publishing LiveKit screenshare video track"
            );

            let pub_handle = match self
                .room
                .local_participant()
                .publish_track(LocalTrack::Video(track.clone()), pub_opts)
                .await
            {
                Ok(handle) => handle,
                Err(e) => {
                    track.disable();
                    drop(track);
                    return Err(RtcError::Transport(format!(
                        "publish_screenshare_video failed: {e}"
                    )));
                }
            };
            lock_sids(&self.local_sids).screen_video = Some(pub_handle.sid());
            self.sync_local_sender_e2ee_key("screenshare_video", &pub_handle.sid().to_string())
                .await;

            let resolution = cfg.resolution;
            let fps = cfg.fps;
            let frames = spec.frames;
            self.screenshare_capture_stats.reset();
            let capture_stats = Arc::clone(&self.screenshare_capture_stats);
            let control = Arc::new(ScreenEncodeControl::new(
                resolution,
                fps,
                cfg.dual_share.enabled,
            ));

            let thread_control = Arc::clone(&control);
            let thread_handle = match std::thread::Builder::new()
                .name("ratrix-screen-encode".into())
                .spawn(move || {
                    run_screen_encode_thread(thread_control, source, capture_stats);
                }) {
                Ok(handle) => handle,
                Err(err) => {
                    track.disable();
                    drop(track);
                    let sid = lock_sids(&self.local_sids).screen_video.take();
                    if let Some(sid) = sid {
                        let _ = tokio::time::timeout(
                            LIVEKIT_TEARDOWN_TIMEOUT,
                            self.room.local_participant().unpublish_track(&sid),
                        )
                        .await;
                    }
                    return Err(RtcError::Transport(format!(
                        "failed spawning ratrix-screen-encode thread: {err}"
                    )));
                }
            };

            let fwd_control = Arc::clone(&control);
            let forwarder = tokio::spawn(async move {
                while let Some(raw) = frames.recv().await {
                    let latest = match frames.recv_latest() {
                        Ok(newer) => newer,
                        Err(_) => raw,
                    };
                    if !fwd_control.push_frame(latest) {
                        break;
                    }
                }
                fwd_control.mark_input_closed();
            });

            *self
                .screen_video_control
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = Some(Arc::clone(&control));
            self.screen_video_track = Some(track);
            self.screen_video_worker = Some(ScreenEncodeWorker {
                control,
                forwarder: Some(forwarder),
                thread: Some(thread_handle),
            });
            Ok(())
        })
    }

    fn update_screenshare_video_params(&self, resolution: ResolutionPreset, fps: FrameRatePreset) {
        let control = self
            .screen_video_control
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if let Some(control) = control {
            control.update_target(resolution, fps);
        }
    }

    fn trigger_screenshare_keyframe_refresh(&self) {
        request_shared_screen_refresh(&self.screen_video_control);
    }

    fn unpublish_screenshare_video(
        &mut self,
    ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + '_>> {
        Box::pin(async move {
            let started = Instant::now();
            let had_track = self.screen_video_track.is_some();
            let had_sid = lock_sids(&self.local_sids).screen_video.is_some();
            if had_track || had_sid || self.screen_video_worker.is_some() {
                tracing::info!(
                    "LiveKit unpublish_screenshare_video started (had_track={}, had_sid={})",
                    had_track,
                    had_sid
                );
            }
            *self
                .screen_video_control
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = None;
            if let Some(worker) = self.screen_video_worker.take() {
                worker.stop_and_join().await;
                tracing::info!("LiveKit ratrix-screen-encode worker stopped and joined");
            }
            if let Some(track) = self.screen_video_track.take() {
                track.disable();
                drop(track);
                tracing::info!("LiveKit local screenshare video track disabled and dropped");
            }
            let screen_video_sid = lock_sids(&self.local_sids).screen_video.take();
            if let Some(sid) = screen_video_sid {
                match tokio::time::timeout(
                    LIVEKIT_TEARDOWN_TIMEOUT,
                    self.room.local_participant().unpublish_track(&sid),
                )
                .await
                {
                    Ok(Ok(pub_handle)) => {
                        drop(pub_handle);
                        tracing::info!(
                            elapsed_ms = started.elapsed().as_millis() as u64,
                            "LiveKit unpublish_screenshare_video completed"
                        );
                    }
                    Ok(Err(err)) => {
                        tracing::warn!(%err, "unpublish_screenshare_video failed during teardown");
                    }
                    Err(_) => {
                        tracing::warn!("Timed out waiting for LiveKit unpublish_screenshare_video");
                    }
                }
            }
            Ok(())
        })
    }

    fn publish_screenshare_audio(
        &mut self,
        spec: ScreenshareAudioPublishSpec,
    ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + '_>> {
        Box::pin(async move {
            self.unpublish_screenshare_audio().await?;

            let source = NativeAudioSource::new(
                build_screenshare_audio_source_options(),
                CANONICAL_AUDIO_SAMPLE_RATE_HZ,
                2,
                120,
            );
            let track = LocalAudioTrack::create_audio_track(
                "ratrix-screen-audio",
                RtcAudioSource::Native(source.clone()),
            );

            let pub_opts = build_screenshare_audio_publish_options();
            let red_active = !self.is_e2ee_enabled() && pub_opts.red;

            let pub_handle = self
                .room
                .local_participant()
                .publish_track(LocalTrack::Audio(track.clone()), pub_opts)
                .await
                .map_err(|e| {
                    RtcError::Transport(format!("publish_screenshare_audio failed: {e}"))
                })?;
            lock_sids(&self.local_sids).screen_audio = Some(pub_handle.sid());
            self.sync_local_sender_e2ee_key("screenshare_audio", &pub_handle.sid().to_string())
                .await;

            tracing::info!(
                track_sid = %pub_handle.sid(),
                red_active,
                "Published LiveKit screenshare audio track"
            );

            let pump = spawn_audio_frame_pump(
                spec.frames,
                source,
                2,
                "screenshare_audio",
                Some(self.evt_tx.clone()),
            );
            self.screen_audio_track = Some(track);
            self.screen_audio_pump = Some(pump);
            Ok(())
        })
    }

    fn unpublish_screenshare_audio(
        &mut self,
    ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + '_>> {
        Box::pin(async move {
            let started = Instant::now();
            let had_track = self.screen_audio_track.is_some();
            let had_sid = lock_sids(&self.local_sids).screen_audio.is_some();
            if had_track || had_sid || self.screen_audio_pump.is_some() {
                tracing::info!(
                    "LiveKit unpublish_screenshare_audio started (had_track={}, had_sid={})",
                    had_track,
                    had_sid
                );
            }
            if let Some(pump) = self.screen_audio_pump.take() {
                pump.abort();
                let _ = tokio::time::timeout(LIVEKIT_TEARDOWN_TIMEOUT, pump).await;
                tracing::info!("LiveKit screenshare audio pump aborted");
            }
            if let Some(track) = self.screen_audio_track.take() {
                track.disable();
                drop(track);
                tracing::info!("LiveKit local screenshare audio track disabled and dropped");
            }
            let screen_audio_sid = lock_sids(&self.local_sids).screen_audio.take();
            if let Some(sid) = screen_audio_sid {
                match tokio::time::timeout(
                    LIVEKIT_TEARDOWN_TIMEOUT,
                    self.room.local_participant().unpublish_track(&sid),
                )
                .await
                {
                    Ok(Ok(pub_handle)) => {
                        drop(pub_handle);
                        tracing::info!(
                            elapsed_ms = started.elapsed().as_millis() as u64,
                            "LiveKit unpublish_screenshare_audio completed"
                        );
                    }
                    Ok(Err(err)) => {
                        tracing::warn!(%err, "unpublish_screenshare_audio failed during teardown");
                    }
                    Err(_) => {
                        tracing::warn!("Timed out waiting for LiveKit unpublish_screenshare_audio");
                    }
                }
            }
            Ok(())
        })
    }

    fn set_inbound_video_stats_enabled(&self, enabled: bool) {
        self.inbound_video_stats_enabled
            .store(enabled, Ordering::Release);
    }

    fn collect_stats(
        &self,
    ) -> Pin<Box<dyn Future<Output = Result<RawTransportStats, RtcError>> + Send + '_>> {
        Box::pin(async move {
            let stats = self
                .room
                .get_stats()
                .await
                .map_err(|e| RtcError::Transport(format!("get_stats failed: {e}")))?;

            let now_ms = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_millis() as u64)
                .unwrap_or(0);

            let include_inbound_video = self.inbound_video_stats_enabled.load(Ordering::Acquire);
            let local_video_active = lock_sids(&self.local_sids).screen_video.is_some();
            let raw = extract_raw_stats_inner(
                now_ms,
                &stats.publisher_stats,
                &stats.subscriber_stats,
                local_video_active,
                include_inbound_video,
            );
            log_decoder_implementation_change(&self.last_logged_decoder_implementation, &raw);

            if local_video_active || include_inbound_video {
                let due = self
                    .screenshare_stats_gate
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .should_emit(Instant::now());
                if due {
                    let summary = build_screenshare_frame_drop_summary(
                        &stats.publisher_stats,
                        &stats.subscriber_stats,
                        local_video_active.then(|| self.screenshare_capture_stats.take_window()),
                        local_video_active,
                        include_inbound_video,
                    );
                    log_screenshare_frame_drop_summary(&summary);
                }
            }

            Ok(raw)
        })
    }

    fn send_encrypted_data(
        &self,
        topic: String,
        payload: Vec<u8>,
    ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + '_>> {
        Box::pin(async move {
            if !self.is_data_encryption_enabled() {
                return Err(RtcError::E2ee(
                    "refusing to send data packet while LiveKit data encryption is disabled"
                        .to_owned(),
                ));
            }
            let guard = self.e2ee.key_lock.lock().await;
            self.e2ee
                .reassert_local_key_index_locked(guard.0, &guard.1)?;
            let res = tokio::time::timeout(
                DATA_PUBLISH_TIMEOUT,
                self.room.local_participant().publish_data(DataPacket {
                    payload,
                    topic: Some(topic),
                    reliable: true,
                    destination_identities: Vec::new(),
                }),
            )
            .await;
            drop(guard);
            match res {
                Ok(Ok(())) => Ok(()),
                Ok(Err(e)) => Err(RtcError::Transport(format!("publish_data failed: {e}"))),
                Err(_) => Err(RtcError::Transport("publish_data timed out".to_owned())),
            }
        })
    }

    fn send_ephemeral_data(
        &self,
        topic: String,
        payload: Vec<u8>,
    ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + '_>> {
        if self.is_e2ee_enabled() {
            return self.send_encrypted_data(topic, payload);
        }
        Box::pin(async move {
            let res = tokio::time::timeout(
                DATA_PUBLISH_TIMEOUT,
                self.room.local_participant().publish_data(DataPacket {
                    payload,
                    topic: Some(topic),
                    reliable: true,
                    destination_identities: Vec::new(),
                }),
            )
            .await;
            match res {
                Ok(Ok(())) => Ok(()),
                Ok(Err(e)) => Err(RtcError::Transport(format!("publish_data failed: {e}"))),
                Err(_) => Err(RtcError::Transport("publish_data timed out".to_owned())),
            }
        })
    }

    fn set_remote_track_subscribed<'a>(
        &'a self,
        participant_id: &'a str,
        track_id: &'a str,
        subscribed: bool,
    ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + 'a>> {
        Box::pin(async move {
            let pid = ParticipantIdentity(participant_id.to_owned());
            let sid = TrackSid::try_from(track_id.to_owned()).map_err(|err| {
                RtcError::Transport(format!("Invalid remote track SID `{track_id}`: {err:?}"))
            })?;
            let Some(participant) = self.room.remote_participants().get(&pid).cloned() else {
                tracing::debug!(
                    participant_id,
                    track_id,
                    subscribed,
                    "Ignoring set_remote_track_subscribed for absent participant"
                );
                return Ok(());
            };
            let Some(publication) = participant.get_track_publication(&sid) else {
                tracing::debug!(
                    participant_id,
                    track_id,
                    subscribed,
                    "Ignoring set_remote_track_subscribed for absent publication"
                );
                return Ok(());
            };
            tracing::info!(
                participant_id,
                track_id,
                subscribed,
                "Updating remote screenshare track subscription"
            );
            publication.set_subscribed(subscribed);
            Ok(())
        })
    }

    fn update_remote_video_viewport<'a>(
        &'a self,
        participant_id: &'a str,
        track_id: &'a str,
        visible: bool,
        width: u32,
        height: u32,
    ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + 'a>> {
        Box::pin(async move {
            let pid = ParticipantIdentity(participant_id.to_owned());
            let sid = TrackSid::try_from(track_id.to_owned()).map_err(|err| {
                RtcError::Transport(format!("Invalid remote track SID `{track_id}`: {err:?}"))
            })?;
            let Some(participant) = self.room.remote_participants().get(&pid).cloned() else {
                tracing::debug!(
                    participant_id,
                    track_id,
                    visible,
                    width,
                    height,
                    "Ignoring update_remote_video_viewport for absent participant"
                );
                return Ok(());
            };
            let Some(publication) = participant.get_track_publication(&sid) else {
                tracing::debug!(
                    participant_id,
                    track_id,
                    visible,
                    width,
                    height,
                    "Ignoring update_remote_video_viewport for absent publication"
                );
                return Ok(());
            };
            if publication.is_enabled() != visible {
                tracing::debug!(
                    participant_id,
                    track_id,
                    visible,
                    "Updating remote video publication enabled state"
                );
                publication.set_enabled(visible);
            }
            if visible && width > 0 && height > 0 {
                tracing::debug!(
                    participant_id,
                    track_id,
                    width,
                    height,
                    "Reporting remote video viewport dimensions to SFU"
                );
                publication.update_video_dimensions(TrackDimension(width, height));
            }
            Ok(())
        })
    }

    fn disconnect(&mut self) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + '_>> {
        Box::pin(async move {
            tracing::info!(participant_id = %self.local_identity, "Disconnecting LiveKit room");
            let deadline = tokio::time::Instant::now() + LIVEKIT_TEARDOWN_TIMEOUT;

            let mut aborted: Vec<JoinHandle<()>> = Vec::new();
            if let Some(t) = self.event_task.take() {
                t.abort();
                aborted.push(t);
            }
            {
                let mut guard = self
                    .remote_stream_tasks
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                let tasks = std::mem::take(&mut *guard);
                for (_, handle) in tasks {
                    handle.abort();
                    aborted.push(handle);
                }
            }
            if tokio::time::timeout_at(deadline, futures_util::future::join_all(aborted))
                .await
                .is_err()
            {
                tracing::warn!(
                    "Timed out waiting for LiveKit teardown tasks; all task handles were aborted"
                );
            }

            let cleanup = async {
                let _ = self.unpublish_screenshare_audio().await;
                let _ = self.unpublish_screenshare_video().await;
                let _ = self.unpublish_microphone().await;
                self.room.close().await
            };
            match tokio::time::timeout_at(deadline, cleanup).await {
                Ok(res) => res.map_err(|e| RtcError::Transport(format!("room close failed: {e}"))),
                Err(_) => {
                    tracing::warn!("Timed out waiting for LiveKit room close and track unpublish");
                    Ok(())
                }
            }
        })
    }
}

fn apply_local_key_index_to_cryptors<T, I, F>(
    local_identity: &str,
    key_index: i32,
    entries: I,
    mut set_index: F,
) -> usize
where
    I: IntoIterator<Item = (String, T)>,
    F: FnMut(&T, i32),
{
    let mut updated = 0usize;
    for (participant_identity, cryptor) in entries {
        if participant_identity == local_identity {
            set_index(&cryptor, key_index);
            updated += 1;
        }
    }
    updated
}

fn reassert_then_sync_local_key<E, R, S>(mut reassert: R, mut sync_cryptors: S) -> Result<usize, E>
where
    R: FnMut() -> Result<(), E>,
    S: FnMut() -> usize,
{
    reassert()?;
    Ok(sync_cryptors())
}

impl LiveKitSession {
    async fn sync_local_sender_e2ee_key(&self, track_kind: &'static str, track_sid: &str) {
        let room_encrypted = self.is_e2ee_enabled();
        let room = &self.room;
        let local_identity = self.local_identity.as_str();
        let _ = self
            .e2ee
            .sync_sender_key(track_kind, track_sid, room_encrypted, |idx| {
                sync_room_local_frame_cryptors(room, local_identity, idx)
            })
            .await;
    }

    fn sync_local_frame_cryptors_key_index(&self, key_index: i32) -> usize {
        if self.e2ee.key_provider.is_none() {
            return 0;
        }
        sync_room_local_frame_cryptors(&self.room, &self.local_identity, key_index)
    }
}

/// Builds the transport event that ends local screenshare audio after a `capture_frame` failure.
fn screenshare_audio_capture_failed_event(track_label: &str) -> TransportEvent {
    TransportEvent::LocalScreenshareAudioEnded {
        reason: Some(format!(
            "LiveKit {track_label} source rejected an audio frame (capture_frame failed)"
        )),
    }
}

fn spawn_audio_frame_pump(
    rx: FrameReceiver<RawAudioFrame>,
    source: NativeAudioSource,
    target_channels: usize,
    track_label: &'static str,
    on_capture_error: Option<flume::Sender<TransportEvent>>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut pending_i16 =
            Vec::<i16>::with_capacity(AUDIO_CHUNK_FRAMES_10MS * target_channels * 2);
        let mut scratch_i16 = Vec::<i16>::with_capacity(AUDIO_CHUNK_FRAMES_10MS * target_channels);
        let chunk_samples = AUDIO_CHUNK_FRAMES_10MS * target_channels;
        let mut logged_first = false;

        while let Some(frame) = rx.recv().await {
            let src_ch = frame.channels().count();
            let converted;
            let f32_slice = if src_ch == target_channels {
                frame.samples()
            } else {
                let dst_layout = if target_channels == 1 {
                    AudioChannels::Mono
                } else {
                    AudioChannels::Stereo
                };
                match ratrix_media::convert_interleaved_channels(
                    frame.samples(),
                    src_ch,
                    dst_layout,
                ) {
                    Ok(v) => {
                        converted = v;
                        converted.as_slice()
                    }
                    Err(_) => continue,
                }
            };

            f32_to_i16_into(f32_slice, &mut scratch_i16);
            pending_i16.extend_from_slice(&scratch_i16);

            while pending_i16.len() >= chunk_samples {
                let chunk: Vec<i16> = pending_i16.drain(..chunk_samples).collect();
                if !logged_first {
                    let level = ratrix_media::compute_audio_level(f32_slice);
                    tracing::info!(
                        track_kind = track_label,
                        sample_rate_hz = CANONICAL_AUDIO_SAMPLE_RATE_HZ,
                        channels = target_channels,
                        samples_per_channel = AUDIO_CHUNK_FRAMES_10MS,
                        rms_dbfs = level.rms_dbfs,
                        peak_dbfs = level.peak_dbfs,
                        "First outbound LiveKit audio frame captured"
                    );
                    logged_first = true;
                }
                let audio_frame = AudioFrame {
                    data: chunk.into(),
                    sample_rate: CANONICAL_AUDIO_SAMPLE_RATE_HZ,
                    num_channels: target_channels as u32,
                    samples_per_channel: AUDIO_CHUNK_FRAMES_10MS as u32,
                };
                if let Err(err) = source.capture_frame(&audio_frame).await {
                    tracing::warn!(
                        track_kind = track_label,
                        ?err,
                        "LiveKit NativeAudioSource::capture_frame failed; stopping outbound audio pump"
                    );
                    if let Some(tx) = on_capture_error.as_ref() {
                        let _ = tx
                            .send_async(screenshare_audio_capture_failed_event(track_label))
                            .await;
                    }
                    return;
                }
            }
        }
    })
}

fn abort_all_remote_streams(tasks: &RemoteStreamTaskMap) {
    let drained: Vec<JoinHandle<()>> = {
        let mut guard = tasks.lock().unwrap_or_else(|e| e.into_inner());
        guard.drain().map(|(_, h)| h).collect()
    };
    for handle in drained {
        handle.abort();
    }
}

fn abort_remote_stream_task(
    tasks: &RemoteStreamTaskMap,
    participant_id: &str,
    track_id: &str,
) -> Option<JoinHandle<()>> {
    let key = (participant_id.to_owned(), track_id.to_owned());
    let removed = {
        let mut guard = tasks.lock().unwrap_or_else(|e| e.into_inner());
        guard.remove(&key)
    };
    if let Some(handle) = removed {
        handle.abort();
        Some(handle)
    } else {
        None
    }
}

async fn abort_and_await_remote_stream_task(
    tasks: &RemoteStreamTaskMap,
    participant_id: &str,
    track_id: &str,
) {
    if let Some(handle) = abort_remote_stream_task(tasks, participant_id, track_id) {
        if tokio::time::timeout(REMOTE_STREAM_ABORT_TIMEOUT, handle)
            .await
            .is_err()
        {
            tracing::warn!(
                participant_id,
                track_id,
                timeout_ms = REMOTE_STREAM_ABORT_TIMEOUT.as_millis() as u64,
                "Timed out waiting for aborted remote stream task to drop"
            );
        }
    }
}

fn abort_participant_remote_streams(
    tasks: &RemoteStreamTaskMap,
    participant_id: &str,
) -> Vec<JoinHandle<()>> {
    let removed: Vec<JoinHandle<()>> = {
        let mut guard = tasks.lock().unwrap_or_else(|e| e.into_inner());
        let keys: Vec<(String, String)> = guard
            .keys()
            .filter(|(pid, _)| pid == participant_id)
            .cloned()
            .collect();
        keys.into_iter().filter_map(|k| guard.remove(&k)).collect()
    };
    for handle in &removed {
        handle.abort();
    }
    removed
}

async fn abort_and_await_participant_remote_streams(
    tasks: &RemoteStreamTaskMap,
    participant_id: &str,
) {
    let handles = abort_participant_remote_streams(tasks, participant_id);
    if handles.is_empty() {
        return;
    }
    if tokio::time::timeout(
        REMOTE_STREAM_ABORT_TIMEOUT,
        futures_util::future::join_all(handles),
    )
    .await
    .is_err()
    {
        tracing::warn!(
            participant_id,
            timeout_ms = REMOTE_STREAM_ABORT_TIMEOUT.as_millis() as u64,
            "Timed out waiting for aborted participant remote stream tasks to drop"
        );
    }
}

/// Normalizes a decoded remote LiveKit `AudioFrame` (`i16`, arbitrary channel count and sample
/// rate) into a canonical `48 kHz` interleaved stereo [`RawAudioFrame`].
///
/// - Enforces channel/sample alignment (`samples_per_channel * num_channels`).
/// - Upmixes mono to stereo, passes stereo directly, and folds 3+ channels to stereo.
/// - Resamples non-`48 kHz` frames via a stateful [`LinearResampler`] so sample-rate mismatches
///   never pitch-shift or distort playback.
pub(crate) fn normalize_remote_audio_frame(
    data: &[i16],
    sample_rate: u32,
    num_channels: u32,
    samples_per_channel: u32,
    resampler: &mut Option<(u32, LinearResampler)>,
    ts_us: &mut u64,
) -> Option<RawAudioFrame> {
    let ch = usize::try_from(num_channels).ok().filter(|&c| c > 0)?;
    if sample_rate == 0 || data.is_empty() {
        return None;
    }
    let expected = usize::try_from(samples_per_channel)
        .ok()
        .and_then(|n| n.checked_mul(ch))
        .filter(|&n| n > 0)
        .map_or(data.len(), |n| n.min(data.len()));
    let aligned_len = (expected / ch) * ch;
    if aligned_len == 0 {
        return None;
    }

    let f32_samples = ratrix_media::pcm_i16_to_f32(&data[..aligned_len]);
    let stereo_samples = match ch {
        1 => ratrix_media::mono_to_stereo(&f32_samples),
        2 => f32_samples,
        _ => ratrix_media::downmix_to_stereo(&f32_samples, ch).ok()?,
    };

    let stereo_48k = if sample_rate == CANONICAL_AUDIO_SAMPLE_RATE_HZ {
        *resampler = None;
        stereo_samples
    } else {
        let needs_new = !matches!(resampler, Some((rate, _)) if *rate == sample_rate);
        if needs_new {
            let r = LinearResampler::new(
                AudioChannels::Stereo,
                sample_rate,
                CANONICAL_AUDIO_SAMPLE_RATE_HZ,
            )
            .ok()?;
            *resampler = Some((sample_rate, r));
        }
        let (_, r) = resampler.as_mut()?;
        let out = r.process(&stereo_samples).ok()?;
        if out.is_empty() {
            return None;
        }
        out
    };

    let raw = RawAudioFrame::new_48khz(AudioChannels::Stereo, stereo_48k, *ts_us).ok()?;
    *ts_us = ts_us.saturating_add(raw.duration_us());
    Some(raw)
}

fn build_subscribed_track_event(
    participant_id: String,
    track_id: String,
    source: TrackSource,
    track: RemoteTrack,
    remote_stream_tasks: &RemoteStreamTaskMap,
) -> TransportEvent {
    let _ = abort_remote_stream_task(remote_stream_tasks, &participant_id, &track_id);
    let key = (participant_id.clone(), track_id.clone());

    match track {
        RemoteTrack::Audio(audio_track) => {
            let role = map_audio_role(source);
            let (tx, rx) = frame_channel::<RawAudioFrame>(DEFAULT_AUDIO_QUEUE_CAPACITY);
            let mut stream = NativeAudioStream::new(
                audio_track.rtc_track(),
                CANONICAL_AUDIO_SAMPLE_RATE_HZ as i32,
                remote_audio_stream_channels(role),
            );
            let log_pid = participant_id.clone();
            let log_tid = track_id.clone();
            let handle = tokio::spawn(async move {
                let mut ts_us = 0u64;
                let mut resampler: Option<(u32, LinearResampler)> = None;
                let mut logged_first = false;
                while let Some(frame) = stream.next().await {
                    if let Some(raw) = normalize_remote_audio_frame(
                        &frame.data,
                        frame.sample_rate,
                        frame.num_channels,
                        frame.samples_per_channel,
                        &mut resampler,
                        &mut ts_us,
                    ) {
                        if !logged_first {
                            let level = ratrix_media::compute_audio_level(raw.samples());
                            tracing::info!(
                                participant_id = %log_pid,
                                track_id = %log_tid,
                                role = ?role,
                                source = ?source,
                                src_sample_rate_hz = frame.sample_rate,
                                src_channels = frame.num_channels,
                                samples_per_channel = frame.samples_per_channel,
                                rms_dbfs = level.rms_dbfs,
                                peak_dbfs = level.peak_dbfs,
                                "First inbound remote audio frame decoded"
                            );
                            logged_first = true;
                        }
                        if tx.send_drop_oldest(raw).is_err() {
                            break;
                        }
                    }
                }
            });
            remote_stream_tasks
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(key, handle);
            TransportEvent::RemoteAudioTrackSubscribed {
                participant_id,
                track_id,
                role,
                frames: rx,
            }
        }
        RemoteTrack::Video(video_track) => {
            let (tx, rx) = frame_channel::<RawVideoFrame>(DEFAULT_VIDEO_QUEUE_CAPACITY);
            let mut stream = NativeVideoStream::new(video_track.rtc_track());
            let log_pid = participant_id.clone();
            let log_tid = track_id.clone();
            let handle = tokio::spawn(async move {
                let pool = RemoteVideoBufferPool::new();
                let mut last_dims: Option<(u32, u32)> = None;
                let mut dropped_invalid: u64 = 0;
                while let Some(frame) = stream.next().await {
                    if let Some(raw) = convert_livekit_video_to_raw_with_pool(&frame, Some(&pool)) {
                        let dims = (raw.width(), raw.height());
                        match last_dims {
                            None => {
                                tracing::info!(
                                    participant_id = %log_pid,
                                    track_id = %log_tid,
                                    source = ?source,
                                    width = dims.0,
                                    height = dims.1,
                                    format = raw.format().as_str(),
                                    "Decoded first remote video frame"
                                );
                                last_dims = Some(dims);
                            }
                            Some(prev) if prev != dims => {
                                tracing::info!(
                                    participant_id = %log_pid,
                                    track_id = %log_tid,
                                    source = ?source,
                                    old_width = prev.0,
                                    old_height = prev.1,
                                    width = dims.0,
                                    height = dims.1,
                                    "Remote video resolution changed mid-stream"
                                );
                                last_dims = Some(dims);
                            }
                            _ => {}
                        }
                        if tx.send_drop_oldest(raw).is_err() {
                            break;
                        }
                    } else {
                        dropped_invalid = dropped_invalid.saturating_add(1);
                        if dropped_invalid == 1 || dropped_invalid.is_multiple_of(60) {
                            tracing::debug!(
                                participant_id = %log_pid,
                                track_id = %log_tid,
                                dropped_invalid,
                                "Skipped unconvertible remote video frame"
                            );
                        }
                    }
                }
            });
            remote_stream_tasks
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(key, handle);
            TransportEvent::RemoteVideoTrackSubscribed {
                participant_id,
                track_id,
                frames: rx,
            }
        }
    }
}

fn forward_subscribed_track(
    participant_id: String,
    track_id: String,
    source: TrackSource,
    track: RemoteTrack,
    evt_tx: &flume::Sender<TransportEvent>,
    remote_stream_tasks: &RemoteStreamTaskMap,
) {
    let ev =
        build_subscribed_track_event(participant_id, track_id, source, track, remote_stream_tasks);
    if let Err(err) = evt_tx.try_send(ev) {
        tracing::warn!(%err, "Dropped initial remote subscribed track event (channel full/closed)");
    }
}

async fn forward_subscribed_track_async(
    participant_id: String,
    track_id: String,
    source: TrackSource,
    track: RemoteTrack,
    evt_tx: &flume::Sender<TransportEvent>,
    remote_stream_tasks: &RemoteStreamTaskMap,
) {
    abort_and_await_remote_stream_task(remote_stream_tasks, &participant_id, &track_id).await;
    let ev =
        build_subscribed_track_event(participant_id, track_id, source, track, remote_stream_tasks);
    let _ = evt_tx.send_async(ev).await;
}

#[cfg(test)]
fn convert_raw_frame_to_i420(raw: &RawVideoFrame, preset: ResolutionPreset) -> Option<I420Buffer> {
    convert_raw_frame_to_i420_for_target(raw, preset.max_bounds(), false)
}

#[cfg(test)]
fn convert_raw_frame_to_i420_dual_budget(
    raw: &RawVideoFrame,
    preset: ResolutionPreset,
) -> Option<I420Buffer> {
    convert_raw_frame_to_i420_for_target(raw, preset.max_bounds(), true)
}

/// Converts a captured [`RawVideoFrame`] into an `I420Buffer` capped to `max_bounds` (or
/// `max_bounds` total pixel-area budget when `scale_by_pixel_budget` is `true` for tight-packed
/// Dual-App canvases) using SIMD `libyuv` helpers (`argb_to_i420` / `nv12_to_i420`) followed by
/// SIMD `I420Buffer::scale` (`libyuv::I420Scale`) whenever downscaling is required.
///
/// A fresh `I420Buffer` is allocated per frame because `NativeVideoSource::capture_frame` passes
/// the C++ `scoped_refptr` to `libwebrtc` asynchronously.
fn convert_raw_frame_to_i420_for_target(
    raw: &RawVideoFrame,
    max_bounds: Option<(u32, u32)>,
    scale_by_pixel_budget: bool,
) -> Option<I420Buffer> {
    let src_w = raw.width();
    let src_h = raw.height();
    let even_w = src_w & !1;
    let even_h = src_h & !1;
    if even_w < 2 || even_h < 2 {
        return None;
    }
    let (target_w, target_h) = if scale_by_pixel_budget {
        let max_pixels = max_bounds.map(|(w, h)| u64::from(w).saturating_mul(u64::from(h)));
        ResolutionPreset::compute_output_dimensions_for_pixel_budget(even_w, even_h, max_pixels)
    } else {
        ResolutionPreset::compute_output_dimensions_for_bounds(even_w, even_h, max_bounds)
    };

    let mut i420 = I420Buffer::new(even_w, even_h);
    let (dst_sy, dst_su, dst_sv) = i420.strides();
    let (dst_y, dst_u, dst_v) = i420.data_mut();

    match raw.format() {
        PixelFormat::Bgra => {
            let src = raw.plane(0)?;
            let src_stride = raw.stride(0);
            let min_bytes = (src_stride as usize).checked_mul(even_h as usize)?;
            if src_stride < even_w.checked_mul(4)? || src.len() < min_bytes {
                return None;
            }
            yuv_helper::argb_to_i420(
                src,
                src_stride,
                dst_y,
                dst_sy,
                dst_u,
                dst_su,
                dst_v,
                dst_sv,
                even_w as i32,
                even_h as i32,
            );
        }
        PixelFormat::Nv12 => {
            let src_y = raw.plane(0)?;
            let src_uv = raw.plane(1)?;
            let sy = raw.stride(0);
            let suv = raw.stride(1);
            let min_y = (sy as usize).checked_mul(even_h as usize)?;
            let min_uv = (suv as usize).checked_mul((even_h / 2) as usize)?;
            if sy < even_w || suv < even_w || src_y.len() < min_y || src_uv.len() < min_uv {
                return None;
            }
            yuv_helper::nv12_to_i420(
                src_y,
                sy,
                src_uv,
                suv,
                dst_y,
                dst_sy,
                dst_u,
                dst_su,
                dst_v,
                dst_sv,
                even_w as i32,
                even_h as i32,
            );
        }
        PixelFormat::I420 => {
            let src_y = raw.plane(0)?;
            let src_u = raw.plane(1)?;
            let src_v = raw.plane(2)?;
            copy_plane(
                src_y,
                raw.stride(0) as usize,
                dst_y,
                dst_sy as usize,
                even_w as usize,
                even_h as usize,
            );
            let cw = (even_w as usize) / 2;
            let ch = (even_h as usize) / 2;
            copy_plane(
                src_u,
                raw.stride(1) as usize,
                dst_u,
                dst_su as usize,
                cw,
                ch,
            );
            copy_plane(
                src_v,
                raw.stride(2) as usize,
                dst_v,
                dst_sv as usize,
                cw,
                ch,
            );
        }
    }

    if target_w < even_w || target_h < even_h {
        Some(i420.scale(target_w as i32, target_h as i32))
    } else {
        Some(i420)
    }
}

fn copy_plane(
    src: &[u8],
    src_stride: usize,
    dst: &mut [u8],
    dst_stride: usize,
    row_bytes: usize,
    rows: usize,
) {
    for r in 0..rows {
        let s_off = r * src_stride;
        let d_off = r * dst_stride;
        if s_off + row_bytes <= src.len() && d_off + row_bytes <= dst.len() {
            dst[d_off..d_off + row_bytes].copy_from_slice(&src[s_off..s_off + row_bytes]);
        }
    }
}

/// Packs decoded WebRTC I420 planes into a validated even-aligned [`RawVideoFrame`].
///
/// Remote browser/window shares (e.g., Element Web / Chromium tab capture) can deliver odd
/// dimensions (`1279x720`, `1365x767`) or padded plane strides; clamping downward to even
/// dimensions (`w & !1`, `h & !1`, rejecting `< 2`) guarantees valid 4:2:0 output without
/// dropping every frame or reading past plane bounds.
#[allow(clippy::too_many_arguments)]
fn pack_i420_planes_to_raw_video_frame_with_buffer(
    width: u32,
    height: u32,
    y: &[u8],
    sy: u32,
    u: &[u8],
    su: u32,
    v: &[u8],
    sv: u32,
    ts_us: u64,
    buf: Vec<u8>,
    recycler: Option<FrameBufferRecycler>,
) -> Option<RawVideoFrame> {
    let even_w = width & !1;
    let even_h = height & !1;
    if even_w < 2 || even_h < 2 {
        if let Some(r) = recycler {
            if buf.capacity() > 0 {
                r.recycle(buf);
            }
        }
        return None;
    }
    RawVideoFrame::from_planes_with_buffer(
        PixelFormat::I420,
        even_w,
        even_h,
        &[(y, sy), (u, su), (v, sv)],
        ts_us,
        buf,
        recycler,
    )
    .ok()
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
fn pack_i420_planes_to_raw_video_frame(
    width: u32,
    height: u32,
    y: &[u8],
    sy: u32,
    u: &[u8],
    su: u32,
    v: &[u8],
    sv: u32,
    ts_us: u64,
) -> Option<RawVideoFrame> {
    pack_i420_planes_to_raw_video_frame_with_buffer(
        width,
        height,
        y,
        sy,
        u,
        su,
        v,
        sv,
        ts_us,
        Vec::new(),
        None,
    )
}

#[allow(clippy::too_many_arguments)]
fn pack_nv12_planes_to_raw_video_frame_with_buffer(
    width: u32,
    height: u32,
    y: &[u8],
    sy: u32,
    uv: &[u8],
    suv: u32,
    ts_us: u64,
    buf: Vec<u8>,
    recycler: Option<FrameBufferRecycler>,
) -> Option<RawVideoFrame> {
    let even_w = width & !1;
    let even_h = height & !1;
    if even_w < 2 || even_h < 2 {
        if let Some(r) = recycler {
            if buf.capacity() > 0 {
                r.recycle(buf);
            }
        }
        return None;
    }
    RawVideoFrame::from_planes_with_buffer(
        PixelFormat::Nv12,
        even_w,
        even_h,
        &[(y, sy), (uv, suv)],
        ts_us,
        buf,
        recycler,
    )
    .ok()
}

fn convert_livekit_video_to_raw_with_pool(
    frame: &VideoFrame<BoxVideoBuffer>,
    pool: Option<&RemoteVideoBufferPool>,
) -> Option<RawVideoFrame> {
    let ts_us = u64::try_from(frame.timestamp_us).unwrap_or(0);
    let (buf, recycler) = match pool {
        Some(pool) => {
            let (b, r) = pool.take();
            (b, Some(r))
        }
        None => (Vec::new(), None),
    };

    if let Some(i420) = frame.buffer.as_i420() {
        let w = i420.width();
        let h = i420.height();
        let (sy, su, sv) = i420.strides();
        let (y, u, v) = i420.data();
        return pack_i420_planes_to_raw_video_frame_with_buffer(
            w, h, y, sy, u, su, v, sv, ts_us, buf, recycler,
        );
    }

    if let Some(nv12) = frame.buffer.as_nv12() {
        let w = nv12.width();
        let h = nv12.height();
        let (sy, suv) = nv12.strides();
        let (y, uv) = nv12.data();
        return pack_nv12_planes_to_raw_video_frame_with_buffer(
            w, h, y, sy, uv, suv, ts_us, buf, recycler,
        );
    }

    let i420 = frame.buffer.to_i420();
    let w = i420.width();
    let h = i420.height();
    let (sy, su, sv) = i420.strides();
    let (y, u, v) = i420.data();
    pack_i420_planes_to_raw_video_frame_with_buffer(w, h, y, sy, u, su, v, sv, ts_us, buf, recycler)
}

const fn quality_limitation_label(reason: QualityLimitationReason) -> &'static str {
    match reason {
        QualityLimitationReason::None => "none",
        QualityLimitationReason::Bandwidth => "bandwidth",
        QualityLimitationReason::Cpu => "cpu",
        QualityLimitationReason::Other => "other",
    }
}

/// Builds the structured ~5 s screenshare frame-drop summary from raw `libwebrtc` stats.
///
/// Outbound / media-source / BWE sections are filled only while a local screenshare video track
/// is published; inbound sections only while a remote video track is subscribed. Remote-inbound
/// reports stay split per SSRC and kind so audio and video loss are never summed together.
fn build_screenshare_frame_drop_summary(
    publisher_stats: &[RtcStats],
    subscriber_stats: &[RtcStats],
    capture: Option<CaptureWindowSummary>,
    local_video_active: bool,
    include_inbound_video: bool,
) -> ScreenshareFrameDropSummary {
    let mut out = ScreenshareFrameDropSummary {
        capture,
        ..Default::default()
    };
    // Single-PC mode carries inbound stats in `publisher_stats` (see `extract_raw_stats_inner`).
    let subscriber_has_inbound = subscriber_stats
        .iter()
        .any(|s| matches!(s, RtcStats::InboundRtp(_)));
    let inbound_src: &[RtcStats] = if subscriber_has_inbound {
        subscriber_stats
    } else {
        publisher_stats
    };

    if local_video_active {
        for stat in publisher_stats {
            match stat {
                RtcStats::MediaSource(ms) if ms.source.kind == "video" => {
                    out.media_source = Some(MediaSourceVideoSummary {
                        frames: ms.video.frames,
                        frames_per_second: ms.video.frames_per_second,
                        width: ms.video.width,
                        height: ms.video.height,
                    });
                }
                RtcStats::OutboundRtp(o) if o.stream.kind == "video" && o.outbound.active => {
                    let frames_encoded = u64::from(o.outbound.frames_encoded);
                    out.outbound_video.push(OutboundVideoSummary {
                        ssrc: o.stream.ssrc,
                        rid: o.outbound.rid.clone(),
                        width: o.outbound.frame_width,
                        height: o.outbound.frame_height,
                        frames_per_second: o.outbound.frames_per_second,
                        frames_encoded: o.outbound.frames_encoded,
                        frames_sent: o.outbound.frames_sent,
                        key_frames_encoded: o.outbound.key_frames_encoded,
                        huge_frames_sent: o.outbound.huge_frames_sent,
                        avg_qp: per_frame_average(o.outbound.qp_sum as f64, frames_encoded),
                        avg_encode_ms: per_frame_average(
                            o.outbound.total_encode_time * 1_000.0,
                            frames_encoded,
                        ),
                        target_bitrate_bps: o.outbound.target_bitrate,
                        quality_limitation_reason: quality_limitation_label(
                            o.outbound.quality_limitation_reason,
                        ),
                        quality_limitation_durations: format_quality_limitation_durations(
                            &o.outbound.quality_limitation_durations,
                        ),
                        quality_limitation_resolution_changes: o
                            .outbound
                            .quality_limitation_resolution_changes,
                        retransmitted_packets_sent: o.outbound.retransmitted_packets_sent,
                        nack_count: o.outbound.nack_count,
                        pli_count: o.outbound.pli_count,
                        fir_count: o.outbound.fir_count,
                        encoder_implementation: o.outbound.encoder_implementation.clone(),
                    });
                }
                RtcStats::CandidatePair(cp)
                    if cp.candidate_pair.nominated
                        && cp.candidate_pair.available_outgoing_bitrate > 0.0 =>
                {
                    out.available_outgoing_bitrate_bps =
                        Some(cp.candidate_pair.available_outgoing_bitrate);
                }
                RtcStats::RemoteInboundRtp(ri) => {
                    out.remote_inbound.push(RemoteInboundSummary {
                        ssrc: ri.stream.ssrc,
                        kind: ri.stream.kind.clone(),
                        packets_lost: ri.received.packets_lost,
                        fraction_lost: ri.remote_inbound.fraction_lost,
                        rtt_ms: (ri.remote_inbound.round_trip_time > 0.0)
                            .then(|| (ri.remote_inbound.round_trip_time * 1_000.0).round() as u32),
                    });
                }
                _ => {}
            }
        }
        out.outbound_video.sort_by_key(|o| o.ssrc);
        out.remote_inbound
            .sort_by(|a, b| a.kind.cmp(&b.kind).then(a.ssrc.cmp(&b.ssrc)));
    }

    if include_inbound_video {
        for stat in inbound_src {
            if let RtcStats::InboundRtp(i) = stat {
                if i.stream.kind != "video" {
                    continue;
                }
                out.inbound_video.push(InboundVideoSummary {
                    ssrc: i.stream.ssrc,
                    frames_received: i.inbound.frames_received,
                    frames_decoded: i.inbound.frames_decoded,
                    frames_dropped: i.inbound.frames_dropped,
                    frames_rendered: i.inbound.frames_rendered,
                    key_frames_decoded: i.inbound.key_frames_decoded,
                    pli_count: i.inbound.pli_count,
                    nack_count: i.inbound.nack_count,
                    fec_packets_received: i.inbound.fec_packets_received,
                    freeze_count: i.inbound.freeze_count,
                    total_freeze_duration_s: i.inbound.total_freeze_duration,
                    avg_decode_ms: per_frame_average(
                        i.inbound.total_decode_time * 1_000.0,
                        u64::from(i.inbound.frames_decoded),
                    ),
                    decoder_implementation: i.inbound.decoder_implementation.clone(),
                });
            }
        }
        out.inbound_video.sort_by_key(|i| i.ssrc);
    }
    out
}

fn log_screenshare_frame_drop_summary(summary: &ScreenshareFrameDropSummary) {
    let primary = summary.outbound_video.first();
    let ms = summary.media_source.as_ref();
    tracing::info!(
        event = "screenshare_frame_stats",
        source_frames = ms.map(|m| m.frames),
        source_fps = ms.map(|m| m.frames_per_second),
        source_width = ms.map(|m| m.width),
        source_height = ms.map(|m| m.height),
        capture = %summary
            .capture
            .as_ref()
            .map_or_else(|| "-".to_owned(), ToString::to_string),
        quality_limitation_reason = primary.map(|o| o.quality_limitation_reason),
        available_outgoing_bitrate_bps = summary.available_outgoing_bitrate_bps,
        outbound_video = %join_display(&summary.outbound_video),
        remote_inbound = %join_display(&summary.remote_inbound),
        inbound_video = %join_display(&summary.inbound_video),
        "Screenshare frame-drop telemetry (5 s window)"
    );
}

#[cfg(test)]
fn extract_raw_stats(
    timestamp_ms: u64,
    publisher_stats: &[RtcStats],
    subscriber_stats: &[RtcStats],
    local_video_active: bool,
) -> RawTransportStats {
    extract_raw_stats_inner(
        timestamp_ms,
        publisher_stats,
        subscriber_stats,
        local_video_active,
        true,
    )
}

fn extract_raw_stats_inner(
    timestamp_ms: u64,
    publisher_stats: &[RtcStats],
    subscriber_stats: &[RtcStats],
    local_video_active: bool,
    include_inbound_video: bool,
) -> RawTransportStats {
    let mut out = RawTransportStats {
        timestamp_ms,
        ..Default::default()
    };
    let mut codecs_by_id = std::collections::HashMap::<&str, VideoCodec>::new();

    for stat in publisher_stats.iter().chain(subscriber_stats.iter()) {
        if let RtcStats::Codec(c) = stat {
            if let Some(vc) = parse_mime_video_codec(&c.codec.mime_type) {
                codecs_by_id.insert(c.rtc.id.as_str(), vc);
            }
        }
    }

    let mut has_outbound_packets = false;
    for stat in publisher_stats {
        match stat {
            RtcStats::OutboundRtp(o) => {
                if o.stream.kind == "video" {
                    if !local_video_active || !o.outbound.active {
                        continue;
                    }
                    has_outbound_packets = true;
                    out.video_bytes_total = out.video_bytes_total.saturating_add(o.sent.bytes_sent);
                    out.video_frames_total = out
                        .video_frames_total
                        .saturating_add(u64::from(o.outbound.frames_sent));
                    out.packets_received_or_sent_total = out
                        .packets_received_or_sent_total
                        .saturating_add(o.sent.packets_sent);
                    if o.outbound.frame_width > 0 && o.outbound.frame_height > 0 {
                        out.active_resolution =
                            Some((o.outbound.frame_width, o.outbound.frame_height));
                    }
                    if o.outbound.frames_per_second > 0.0 {
                        out.reported_fps = Some(o.outbound.frames_per_second as f32);
                    }
                    if !o.outbound.encoder_implementation.is_empty() {
                        out.encoder_implementation =
                            Some(o.outbound.encoder_implementation.clone());
                    }
                    if let Some(&vc) = codecs_by_id.get(o.stream.codec_id.as_str()) {
                        out.active_video_codec = Some(vc);
                    }
                    if o.outbound.quality_limitation_reason == QualityLimitationReason::Bandwidth {
                        out.bandwidth_limited = true;
                    }
                } else if o.stream.kind == "audio" {
                    has_outbound_packets = true;
                    out.audio_bytes_total = out.audio_bytes_total.saturating_add(o.sent.bytes_sent);
                    out.packets_received_or_sent_total = out
                        .packets_received_or_sent_total
                        .saturating_add(o.sent.packets_sent);
                }
            }
            RtcStats::RemoteInboundRtp(ri) => {
                has_outbound_packets = true;
                if ri.remote_inbound.round_trip_time > 0.0 && out.rtt_ms.is_none() {
                    out.rtt_ms = Some((ri.remote_inbound.round_trip_time * 1000.0).round() as u32);
                }
                if ri.received.packets_lost > 0 {
                    out.packets_lost_total = out
                        .packets_lost_total
                        .saturating_add(ri.received.packets_lost as u64);
                }
            }
            RtcStats::CandidatePair(cp)
                if cp.candidate_pair.nominated
                    && cp.candidate_pair.current_round_trip_time > 0.0 =>
            {
                out.rtt_ms =
                    Some((cp.candidate_pair.current_round_trip_time * 1000.0).round() as u32);
            }
            _ => {}
        }
    }

    // `livekit 0.13` defaults to `single_peer_connection: true` (and falls back to dual PC when
    // the server doesn't support single PC). In single-PC mode there is no separate subscriber
    // peer connection, so inbound `InboundRtp` stats arrive in `publisher_stats`. Prefer
    // `subscriber_stats` whenever it carries `InboundRtp` entries so dual-PC behavior is
    // unchanged, and only fall back to `publisher_stats` otherwise (no double-counting).
    let subscriber_has_inbound = subscriber_stats
        .iter()
        .any(|stat| matches!(stat, RtcStats::InboundRtp(_)));

    for stat in subscriber_stats {
        match stat {
            RtcStats::InboundRtp(i) if subscriber_has_inbound => {
                apply_inbound_rtp(&mut out, i, &codecs_by_id, true, include_inbound_video);
            }
            RtcStats::CandidatePair(cp)
                if out.rtt_ms.is_none()
                    && cp.candidate_pair.nominated
                    && cp.candidate_pair.current_round_trip_time > 0.0 =>
            {
                out.rtt_ms =
                    Some((cp.candidate_pair.current_round_trip_time * 1000.0).round() as u32);
            }
            _ => {}
        }
    }

    if !subscriber_has_inbound {
        let add_packet_counters = !has_outbound_packets;
        for stat in publisher_stats {
            if let RtcStats::InboundRtp(i) = stat {
                apply_inbound_rtp(
                    &mut out,
                    i,
                    &codecs_by_id,
                    add_packet_counters,
                    include_inbound_video,
                );
            }
        }
    }

    out
}

fn apply_inbound_rtp(
    out: &mut RawTransportStats,
    i: &livekit::webrtc::stats::InboundRtpStats,
    codecs_by_id: &HashMap<&str, VideoCodec>,
    add_packet_counters: bool,
    include_inbound_video: bool,
) {
    if i.stream.kind == "video" {
        if !include_inbound_video {
            return;
        }
        out.freeze_count_total = out
            .freeze_count_total
            .saturating_add(i.inbound.freeze_count);
        if i.inbound.total_freeze_duration.is_finite() && i.inbound.total_freeze_duration > 0.0 {
            out.total_freeze_duration_ms_total = out
                .total_freeze_duration_ms_total
                .saturating_add((i.inbound.total_freeze_duration * 1000.0).round() as u64);
        }
        if out.video_bytes_total == 0 {
            out.video_bytes_total = out
                .video_bytes_total
                .saturating_add(i.inbound.bytes_received);
            out.video_frames_total = out
                .video_frames_total
                .saturating_add(u64::from(i.inbound.frames_decoded));
        }
        if out.active_resolution.is_none()
            && i.inbound.frame_width > 0
            && i.inbound.frame_height > 0
        {
            out.active_resolution = Some((i.inbound.frame_width, i.inbound.frame_height));
        }
        if out.reported_fps.is_none() && i.inbound.frames_per_second > 0.0 {
            out.reported_fps = Some(i.inbound.frames_per_second as f32);
        }
        if out.active_video_codec.is_none() {
            if let Some(&vc) = codecs_by_id.get(i.stream.codec_id.as_str()) {
                out.active_video_codec = Some(vc);
            }
        }
        if out.decoder_implementation.is_none() && !i.inbound.decoder_implementation.is_empty() {
            out.decoder_implementation = Some(i.inbound.decoder_implementation.clone());
        }
        if out.inbound_video_resolution.is_none()
            && i.inbound.frame_width > 0
            && i.inbound.frame_height > 0
        {
            out.inbound_video_resolution = Some((i.inbound.frame_width, i.inbound.frame_height));
        }
        if out.inbound_video_codec.is_none() {
            if let Some(&vc) = codecs_by_id.get(i.stream.codec_id.as_str()) {
                out.inbound_video_codec = Some(vc);
            }
        }
    } else if i.stream.kind == "audio" && out.audio_bytes_total == 0 {
        out.audio_bytes_total = out
            .audio_bytes_total
            .saturating_add(i.inbound.bytes_received);
    }
    if add_packet_counters {
        out.packets_received_or_sent_total = out
            .packets_received_or_sent_total
            .saturating_add(i.received.packets_received);
        if i.received.packets_lost > 0 {
            out.packets_lost_total = out
                .packets_lost_total
                .saturating_add(i.received.packets_lost as u64);
        }
    }
}

/// Emits one `tracing::info!` the first time an inbound remote video `decoder_implementation`
/// appears and again only when it changes, avoiding per-second log spam.
fn log_decoder_implementation_change(
    last_logged: &StdMutex<Option<String>>,
    stats: &RawTransportStats,
) {
    let Some(decoder) = stats
        .decoder_implementation
        .as_deref()
        .filter(|s| !s.is_empty())
    else {
        return;
    };
    let mut guard = last_logged.lock().unwrap_or_else(|e| e.into_inner());
    if guard.as_deref() == Some(decoder) {
        return;
    }
    *guard = Some(decoder.to_owned());
    tracing::info!(
        decoder_implementation = %decoder,
        resolution = ?stats.inbound_video_resolution,
        codec = ?stats.inbound_video_codec,
        "Remote inbound video decoder implementation"
    );
}

fn parse_mime_video_codec(mime: &str) -> Option<VideoCodec> {
    let lower = mime.to_ascii_lowercase();
    if lower.contains("h264") {
        Some(VideoCodec::H264)
    } else if lower.contains("vp8") {
        Some(VideoCodec::Vp8)
    } else if lower.contains("vp9") {
        Some(VideoCodec::Vp9)
    } else if lower.contains("av1") {
        Some(VideoCodec::Av1)
    } else {
        None
    }
}

fn map_video_codec(codec: VideoCodec) -> LkVideoCodec {
    match codec {
        VideoCodec::H264 => LkVideoCodec::H264,
        VideoCodec::Vp8 => LkVideoCodec::VP8,
        VideoCodec::Vp9 => LkVideoCodec::VP9,
        VideoCodec::Av1 => LkVideoCodec::AV1,
    }
}

fn map_encoder_backend(backend: EncoderBackend) -> VideoEncoderBackend {
    match backend {
        EncoderBackend::Nvenc => VideoEncoderBackend::Nvenc,
        EncoderBackend::Vaapi => VideoEncoderBackend::Vaapi,
        #[cfg(target_os = "windows")]
        EncoderBackend::MediaFoundation => VideoEncoderBackend::Hardware,
        #[cfg(not(target_os = "windows"))]
        EncoderBackend::MediaFoundation => VideoEncoderBackend::Auto,
        EncoderBackend::Software => VideoEncoderBackend::Software,
    }
}

fn map_audio_role(source: TrackSource) -> AudioTrackRole {
    match source {
        TrackSource::ScreenshareAudio => AudioTrackRole::ScreenShareAudio,
        _ => AudioTrackRole::Voice,
    }
}

fn non_empty(s: String) -> Option<String> {
    if s.trim().is_empty() {
        None
    } else {
        Some(s)
    }
}

#[cfg(test)]
mod tests {
    use livekit::webrtc::stats::{dictionaries, CodecStats, OutboundRtpStats};
    use ratrix_media::software_fallback_encoder;

    use super::*;
    use crate::encoder::{FrameRatePreset, ResolutionPreset, ScreenshareConfig};

    fn tsid(s: &str) -> TrackSid {
        TrackSid::try_from(s.to_owned()).expect("valid TR_ sid")
    }

    #[tokio::test]
    async fn local_track_republished_after_ratchet_to_index_2_updates_sids_and_resyncs_sender_key()
    {
        let local = "@alice:matrix.org:ADEV";
        let kp = KeyProvider::new(build_livekit_key_provider_options());
        let local_id = ParticipantIdentity(local.to_owned());
        assert!(kp.set_key(&local_id, 0, vec![0x10; 32]));
        // Local key ratcheted to index 2 before the full reconnect.
        assert!(kp.set_key(&local_id, 2, vec![0x12; 32]));
        // A remote key install moves the provider's latest index off our sender index.
        assert!(kp.set_key(
            &ParticipantIdentity("@bob:matrix.org:BDEV".to_owned()),
            0,
            vec![0x20; 32]
        ));
        assert_ne!(kp.get_latest_key_index(), 2);

        let e2ee = LocalSenderE2ee {
            key_provider: Some(kp.clone()),
            local_identity: local.to_owned(),
            key_lock: TokioMutex::new((2, Zeroizing::new(vec![0x12; 32]))),
        };
        let sids = StdMutex::new(LocalPublicationSids {
            mic: Some(tsid("TR_MIC_OLD")),
            screen_video: Some(tsid("TR_SV_OLD")),
            screen_audio: Some(tsid("TR_SA_OLD")),
        });
        let synced = StdMutex::new(Vec::<i32>::new());

        for (source, prev, new, kind) in [
            (
                TrackSource::Microphone,
                "TR_MIC_OLD",
                "TR_MIC_NEW",
                "microphone",
            ),
            (
                TrackSource::Screenshare,
                "TR_SV_OLD",
                "TR_SV_NEW",
                "screenshare_video",
            ),
            (
                TrackSource::ScreenshareAudio,
                "TR_SA_OLD",
                "TR_SA_NEW",
                "screenshare_audio",
            ),
        ] {
            let outcome = reconcile_local_track_republished(
                &sids,
                &e2ee,
                source,
                &tsid(prev),
                tsid(new),
                true,
                |idx| {
                    synced.lock().unwrap().push(idx);
                    1
                },
            )
            .await;
            assert_eq!(outcome, LocalRepublishOutcome::Updated(kind));
        }

        assert_eq!(
            *sids.lock().unwrap(),
            LocalPublicationSids {
                mic: Some(tsid("TR_MIC_NEW")),
                screen_video: Some(tsid("TR_SV_NEW")),
                screen_audio: Some(tsid("TR_SA_NEW")),
            }
        );
        assert_eq!(
            *synced.lock().unwrap(),
            vec![2, 2, 2],
            "every republished sender FrameCryptor must be re-synced to ratcheted index 2"
        );
        assert_eq!(
            kp.get_latest_key_index(),
            2,
            "local sender index reasserted"
        );

        // A republish for a SID we no longer own (concurrent unpublish / newer publish) is an
        // orphan: stored SIDs stay intact and no key re-sync happens.
        let outcome = reconcile_local_track_republished(
            &sids,
            &e2ee,
            TrackSource::Microphone,
            &tsid("TR_MIC_OLD"),
            tsid("TR_MIC_ZOMBIE"),
            true,
            |idx| {
                synced.lock().unwrap().push(idx);
                1
            },
        )
        .await;
        assert_eq!(outcome, LocalRepublishOutcome::Orphaned("microphone"));
        assert_eq!(sids.lock().unwrap().mic, Some(tsid("TR_MIC_NEW")));
        assert_eq!(synced.lock().unwrap().len(), 3);

        // Sources Ratrix never publishes are ignored.
        assert_eq!(
            lock_sids(&sids).apply_republish(
                TrackSource::Camera,
                &tsid("TR_CAM"),
                tsid("TR_CAM_2")
            ),
            LocalRepublishOutcome::Untracked
        );
    }

    #[test]
    fn livekit_room_options_disable_adaptive_stream_until_viewport_dimensions_are_reported() {
        let options = build_livekit_room_options(false, None);
        assert!(!options.adaptive_stream);
        assert!(options.dynacast);
        assert!(!options.auto_subscribe);
    }

    #[test]
    fn screenshare_frame_drop_summary_splits_remote_inbound_by_kind_and_derives_averages() {
        use livekit::webrtc::stats::{InboundRtpStats, MediaSourceStats, RemoteInboundRtpStats};

        let mut ob = OutboundRtpStats::default();
        ob.stream.kind = "video".to_owned();
        ob.stream.ssrc = 111;
        ob.outbound.active = true;
        ob.outbound.frames_encoded = 100;
        ob.outbound.frames_sent = 98;
        ob.outbound.qp_sum = 2_500;
        ob.outbound.total_encode_time = 0.5;
        ob.outbound.quality_limitation_reason = QualityLimitationReason::Cpu;
        ob.outbound
            .quality_limitation_durations
            .insert("cpu".to_owned(), 1.5);

        let mut ms = MediaSourceStats::default();
        ms.source.kind = "video".to_owned();
        ms.video.frames = 300;
        ms.video.frames_per_second = 60.0;

        let mut ri_video = RemoteInboundRtpStats::default();
        ri_video.stream.kind = "video".to_owned();
        ri_video.stream.ssrc = 111;
        ri_video.received.packets_lost = 7;
        let mut ri_audio = RemoteInboundRtpStats::default();
        ri_audio.stream.kind = "audio".to_owned();
        ri_audio.stream.ssrc = 222;
        ri_audio.received.packets_lost = 3;

        let mut inbound = InboundRtpStats::default();
        inbound.stream.kind = "video".to_owned();
        inbound.stream.ssrc = 333;
        inbound.inbound.frames_decoded = 50;
        inbound.inbound.frames_dropped = 4;
        inbound.inbound.total_decode_time = 0.25;

        let publisher = vec![
            RtcStats::OutboundRtp(ob),
            RtcStats::MediaSource(ms),
            RtcStats::RemoteInboundRtp(ri_video),
            RtcStats::RemoteInboundRtp(ri_audio),
        ];
        let subscriber = vec![RtcStats::InboundRtp(inbound)];

        let s = build_screenshare_frame_drop_summary(&publisher, &subscriber, None, true, true);
        assert_eq!(s.media_source.as_ref().map(|m| m.frames), Some(300));
        let o = &s.outbound_video[0];
        assert_eq!(o.quality_limitation_reason, "cpu");
        assert_eq!(o.quality_limitation_durations, "cpu=1.50");
        assert_eq!(o.avg_qp, Some(25.0));
        assert_eq!(o.avg_encode_ms, Some(5.0));
        assert_eq!(
            s.remote_inbound.len(),
            2,
            "audio and video loss stay separate"
        );
        assert_eq!(
            (
                s.remote_inbound[0].kind.as_str(),
                s.remote_inbound[0].packets_lost
            ),
            ("audio", 3)
        );
        assert_eq!(
            (
                s.remote_inbound[1].kind.as_str(),
                s.remote_inbound[1].packets_lost
            ),
            ("video", 7)
        );
        assert_eq!(s.inbound_video[0].frames_dropped, 4);
        assert_eq!(s.inbound_video[0].avg_decode_ms, Some(5.0));

        // Viewer-only: no local share -> no outbound / BWE sections.
        let viewer =
            build_screenshare_frame_drop_summary(&publisher, &subscriber, None, false, true);
        assert!(viewer.outbound_video.is_empty() && viewer.remote_inbound.is_empty());
        assert_eq!(viewer.inbound_video.len(), 1);
    }

    #[test]
    fn reassert_then_sync_local_key_enforces_ordering_and_short_circuits_on_error() {
        use std::cell::RefCell;

        let trace = RefCell::new(Vec::new());
        let res: Result<usize, &str> = reassert_then_sync_local_key(
            || {
                trace.borrow_mut().push("reassert");
                Ok(())
            },
            || {
                trace.borrow_mut().push("sync");
                2
            },
        );
        assert_eq!(res, Ok(2));
        assert_eq!(*trace.borrow(), vec!["reassert", "sync"]);

        let trace_err = RefCell::new(Vec::new());
        let err_res = reassert_then_sync_local_key(
            || {
                trace_err.borrow_mut().push("reassert_err");
                Err("key rejected")
            },
            || {
                trace_err.borrow_mut().push("sync");
                1
            },
        );
        assert_eq!(err_res, Err("key rejected"));
        assert_eq!(*trace_err.borrow(), vec!["reassert_err"]);
    }

    #[test]
    fn screenshare_publish_options_disables_simulcast() {
        let plan = ResolvedScreensharePlan {
            config: ScreenshareConfig {
                codec: VideoCodec::H264,
                resolution: ResolutionPreset::P1080,
                fps: FrameRatePreset::Fps60,
                max_bitrate_bps: 6_500_000,
                simulcast: true,
                preferred_backend: Some(EncoderBackend::Software),
                include_system_audio: true,
                ..Default::default()
            },
            selected_encoder: software_fallback_encoder(),
            fallback_reason: None,
        };

        let opts = build_screenshare_video_publish_options(&plan);
        assert!(!opts.simulcast);
        assert_eq!(opts.source, TrackSource::Screenshare);
        assert_eq!(opts.video_codec, LkVideoCodec::H264);
        assert_eq!(opts.video_encoder, VideoEncoderBackend::Software);
        assert_eq!(
            opts.degradation_preference,
            Some(DegradationPreference::MaintainFramerate)
        );
        assert_eq!(opts.fec, FecProtection::adaptive());
        let enc = opts.video_encoding.expect("video encoding present");
        assert_eq!(enc.max_bitrate, 6_500_000);
        assert!((enc.max_framerate - 60.0).abs() < f64::EPSILON);

        // Hardware encoder backend also uses MaintainFramerate + single-layer + adaptive FlexFEC.
        let mut hw_plan = plan.clone();
        hw_plan.selected_encoder.backend = EncoderBackend::Nvenc;
        let hw_opts = build_screenshare_video_publish_options(&hw_plan);
        assert!(!hw_opts.simulcast);
        assert_eq!(
            hw_opts.degradation_preference,
            Some(DegradationPreference::MaintainFramerate)
        );
        assert_eq!(hw_opts.fec, FecProtection::adaptive());

        // Synthetic perf-benchmark shares set preserve_resolution so libwebrtc never scales
        // 1920x1080@60 down to 1280x720 under transient BWE / quality-limitation probes.
        let mut synth_plan = plan;
        synth_plan.config.preserve_resolution = true;
        let synth_opts = build_screenshare_video_publish_options(&synth_plan);
        assert!(!synth_opts.simulcast);
        assert_eq!(
            synth_opts.degradation_preference,
            Some(DegradationPreference::MaintainFramerateAndResolution)
        );
        let synth_enc = synth_opts.video_encoding.expect("video encoding present");
        assert_eq!(synth_enc.max_bitrate, 6_500_000);
        assert!((synth_enc.max_framerate - 60.0).abs() < f64::EPSILON);
    }

    #[test]
    fn screenshare_audio_publish_options_disable_voice_dsp_and_dtx_with_screenshare_source() {
        let src_opts = build_screenshare_audio_source_options();
        assert!(!src_opts.echo_cancellation);
        assert!(!src_opts.noise_suppression);
        assert!(!src_opts.auto_gain_control);

        let pub_opts = build_screenshare_audio_publish_options();
        assert_eq!(pub_opts.source, TrackSource::ScreenshareAudio);
        assert!(!pub_opts.dtx);
        assert!(pub_opts.red);
        let enc = pub_opts
            .audio_encoding
            .expect("screenshare audio encoding present");
        assert_eq!(enc.max_bitrate, SCREENSHARE_AUDIO_BITRATE_BPS);

        assert_eq!(
            map_audio_role(TrackSource::ScreenshareAudio),
            AudioTrackRole::ScreenShareAudio
        );
        assert_eq!(
            map_audio_role(TrackSource::Microphone),
            AudioTrackRole::Voice
        );
    }

    #[test]
    fn microphone_source_disables_webrtc_dsp_for_every_voice_profile() {
        let opts = build_microphone_audio_source_options();
        assert!(!opts.echo_cancellation);
        assert!(!opts.noise_suppression);
        assert!(!opts.auto_gain_control);
    }

    #[test]
    fn remote_voice_decodes_mono_and_screenshare_audio_stays_stereo() {
        assert_eq!(remote_audio_stream_channels(AudioTrackRole::Voice), 1);
        assert_eq!(
            remote_audio_stream_channels(AudioTrackRole::ScreenShareAudio),
            2
        );
    }

    #[test]
    fn monotonic_frame_timestamper_is_strictly_positive_and_monotonic() {
        let t0 = Instant::now();
        let mut ts = MonotonicFrameTimestamper::with_anchor(0, t0);
        let first = ts.next_timestamp_us(t0);
        assert!(first >= 1);

        // Same instant still advances by at least 1_000 us for libwebrtc TimestampAligner.
        let second = ts.next_timestamp_us(t0);
        assert!(second >= first + MIN_FRAME_TIMESTAMP_STEP_US);

        // Elapsed time advances past minimum step cleanly.
        let third = ts.next_timestamp_us(t0 + Duration::from_millis(33));
        assert!(third >= first + 33_000);
        assert!(third >= second + MIN_FRAME_TIMESTAMP_STEP_US);
    }

    #[test]
    fn extract_raw_stats_handles_single_pc_inbound_stats_in_publisher_stats() {
        use livekit::webrtc::stats::InboundRtpStats;

        let codec_stat = RtcStats::Codec(CodecStats {
            rtc: dictionaries::RtcStats {
                id: "codec-h264".to_owned(),
                ..Default::default()
            },
            codec: dictionaries::CodecStats {
                mime_type: "video/H264".to_owned(),
                ..Default::default()
            },
        });
        let inbound_video = RtcStats::InboundRtp(InboundRtpStats {
            stream: dictionaries::RtpStreamStats {
                kind: "video".to_owned(),
                codec_id: "codec-h264".to_owned(),
                ..Default::default()
            },
            received: dictionaries::ReceivedRtpStreamStats {
                packets_received: 400,
                packets_lost: 3,
                ..Default::default()
            },
            inbound: dictionaries::InboundRtpStreamStats {
                bytes_received: 250_000,
                frames_decoded: 120,
                frame_width: 1920,
                frame_height: 1080,
                frames_per_second: 30.0,
                decoder_implementation: "NVDEC".to_owned(),
                ..Default::default()
            },
            ..Default::default()
        });

        // Single-PC mode: subscriber_stats is empty; inbound stats arrive in publisher_stats.
        let single_pc = extract_raw_stats(
            1_000,
            &[codec_stat.clone(), inbound_video.clone()],
            &[],
            false,
        );
        assert_eq!(single_pc.decoder_implementation.as_deref(), Some("NVDEC"));
        assert_eq!(single_pc.inbound_video_resolution, Some((1920, 1080)));
        assert_eq!(single_pc.inbound_video_codec, Some(VideoCodec::H264));
        assert_eq!(single_pc.active_resolution, Some((1920, 1080)));
        assert_eq!(single_pc.active_video_codec, Some(VideoCodec::H264));
        assert_eq!(single_pc.video_bytes_total, 250_000);
        assert_eq!(single_pc.video_frames_total, 120);
        assert_eq!(single_pc.reported_fps, Some(30.0));
        assert_eq!(single_pc.packets_received_or_sent_total, 400);
        assert_eq!(single_pc.packets_lost_total, 3);

        // Dual-PC mode: subscriber_stats carries InboundRtp, so the same publisher_stats entry
        // is not counted a second time.
        let dual_pc = extract_raw_stats(
            2_000,
            &[codec_stat, inbound_video.clone()],
            &[inbound_video],
            false,
        );
        assert_eq!(dual_pc.video_bytes_total, 250_000);
        assert_eq!(dual_pc.video_frames_total, 120);
        assert_eq!(dual_pc.packets_received_or_sent_total, 400);
        assert_eq!(dual_pc.packets_lost_total, 3);
        assert_eq!(dual_pc.decoder_implementation.as_deref(), Some("NVDEC"));
    }

    #[test]
    fn extract_raw_stats_single_pc_does_not_blend_inbound_packet_counters_onto_outbound() {
        use livekit::webrtc::stats::{InboundRtpStats, OutboundRtpStats, RemoteInboundRtpStats};

        let codec_stat = RtcStats::Codec(CodecStats {
            rtc: dictionaries::RtcStats {
                id: "codec-h264".to_owned(),
                ..Default::default()
            },
            codec: dictionaries::CodecStats {
                mime_type: "video/H264".to_owned(),
                ..Default::default()
            },
        });
        let outbound_video = RtcStats::OutboundRtp(OutboundRtpStats {
            stream: dictionaries::RtpStreamStats {
                kind: "video".to_owned(),
                codec_id: "codec-h264".to_owned(),
                ..Default::default()
            },
            sent: dictionaries::SentRtpStreamStats {
                packets_sent: 1_000,
                bytes_sent: 500_000,
            },
            outbound: dictionaries::OutboundRtpStreamStats {
                active: true,
                frames_sent: 60,
                frame_width: 1920,
                frame_height: 1080,
                frames_per_second: 60.0,
                encoder_implementation: "NVIDIA H264 Encoder".to_owned(),
                ..Default::default()
            },
            ..Default::default()
        });
        let remote_inbound = RtcStats::RemoteInboundRtp(RemoteInboundRtpStats {
            received: dictionaries::ReceivedRtpStreamStats {
                packets_lost: 2,
                ..Default::default()
            },
            remote_inbound: dictionaries::RemoteInboundRtpStreamStats {
                round_trip_time: 0.02,
                ..Default::default()
            },
            ..Default::default()
        });
        let inbound_audio = RtcStats::InboundRtp(InboundRtpStats {
            stream: dictionaries::RtpStreamStats {
                kind: "audio".to_owned(),
                ..Default::default()
            },
            received: dictionaries::ReceivedRtpStreamStats {
                packets_received: 500,
                packets_lost: 25,
                ..Default::default()
            },
            inbound: dictionaries::InboundRtpStreamStats {
                bytes_received: 40_000,
                ..Default::default()
            },
            ..Default::default()
        });

        let stats = extract_raw_stats(
            1_000,
            &[codec_stat, outbound_video, remote_inbound, inbound_audio],
            &[],
            true,
        );
        assert_eq!(stats.packets_received_or_sent_total, 1_000);
        assert_eq!(stats.packets_lost_total, 2);
        assert_eq!(stats.active_resolution, Some((1920, 1080)));
        assert_eq!(stats.active_video_codec, Some(VideoCodec::H264));
    }

    #[test]
    fn extract_raw_stats_extracts_inbound_decoder_implementation_and_tracks_changes_only() {
        use livekit::webrtc::stats::InboundRtpStats;

        let codec_stat = RtcStats::Codec(CodecStats {
            rtc: dictionaries::RtcStats {
                id: "codec-h264".to_owned(),
                ..Default::default()
            },
            codec: dictionaries::CodecStats {
                mime_type: "video/H264".to_owned(),
                ..Default::default()
            },
        });
        let inbound = RtcStats::InboundRtp(InboundRtpStats {
            stream: dictionaries::RtpStreamStats {
                kind: "video".to_owned(),
                codec_id: "codec-h264".to_owned(),
                ..Default::default()
            },
            inbound: dictionaries::InboundRtpStreamStats {
                frame_width: 1280,
                frame_height: 720,
                decoder_implementation: "NVDEC".to_owned(),
                ..Default::default()
            },
            ..Default::default()
        });

        let stats = extract_raw_stats(1_000, &[], &[codec_stat.clone(), inbound.clone()], false);
        assert_eq!(stats.decoder_implementation.as_deref(), Some("NVDEC"));
        assert_eq!(stats.inbound_video_resolution, Some((1280, 720)));
        assert_eq!(stats.inbound_video_codec, Some(VideoCodec::H264));

        // Empty decoder_implementation yields None rather than Some("").
        let empty_inbound = RtcStats::InboundRtp(InboundRtpStats {
            stream: dictionaries::RtpStreamStats {
                kind: "video".to_owned(),
                codec_id: "codec-h264".to_owned(),
                ..Default::default()
            },
            inbound: dictionaries::InboundRtpStreamStats {
                frame_width: 1280,
                frame_height: 720,
                decoder_implementation: String::new(),
                ..Default::default()
            },
            ..Default::default()
        });
        let empty_stats = extract_raw_stats(1_500, &[], &[codec_stat, empty_inbound], false);
        assert_eq!(empty_stats.decoder_implementation, None);

        // Change-only tracking: logs once for a new value, stays silent on repeats and
        // empty values, and logs again only when the implementation changes.
        let last = StdMutex::new(None);
        log_decoder_implementation_change(&last, &stats);
        assert_eq!(last.lock().unwrap().as_deref(), Some("NVDEC"));
        // Same implementation -> no change (state remains "NVDEC").
        log_decoder_implementation_change(&last, &stats);
        assert_eq!(last.lock().unwrap().as_deref(), Some("NVDEC"));
        // Empty implementation is ignored and does not clear the tracked value.
        log_decoder_implementation_change(&last, &empty_stats);
        assert_eq!(last.lock().unwrap().as_deref(), Some("NVDEC"));
        // Changed implementation updates the tracked value.
        let switched = RawTransportStats {
            decoder_implementation: Some("libvpx".to_owned()),
            ..stats
        };
        log_decoder_implementation_change(&last, &switched);
        assert_eq!(last.lock().unwrap().as_deref(), Some("libvpx"));
    }

    #[test]
    fn extract_raw_stats_ignores_inactive_or_unpublished_outbound_video_and_never_fabricates_fps() {
        let codec_stat = RtcStats::Codec(CodecStats {
            rtc: dictionaries::RtcStats {
                id: "codec-h264".to_owned(),
                ..Default::default()
            },
            codec: dictionaries::CodecStats {
                mime_type: "video/H264".to_owned(),
                ..Default::default()
            },
        });
        let inactive_outbound = RtcStats::OutboundRtp(OutboundRtpStats {
            stream: dictionaries::RtpStreamStats {
                kind: "video".to_owned(),
                codec_id: "codec-h264".to_owned(),
                ..Default::default()
            },
            outbound: dictionaries::OutboundRtpStreamStats {
                frame_width: 1920,
                frame_height: 1080,
                frames_per_second: 0.0,
                encoder_implementation: "OpenH264".to_owned(),
                active: false,
                ..Default::default()
            },
            ..Default::default()
        });

        let stats_inactive =
            extract_raw_stats(1_000, &[codec_stat.clone(), inactive_outbound], &[], true);
        assert_eq!(stats_inactive.active_video_codec, None);
        assert_eq!(stats_inactive.active_resolution, None);
        assert_eq!(stats_inactive.reported_fps, None);
        assert_eq!(stats_inactive.encoder_implementation, None);

        // Even if outbound.active is still true briefly while screen_video_pub_sid was cleared,
        // local_video_active == false suppresses stale historical outbound stats and never fakes 30fps.
        let stale_active_outbound = RtcStats::OutboundRtp(OutboundRtpStats {
            stream: dictionaries::RtpStreamStats {
                kind: "video".to_owned(),
                codec_id: "codec-h264".to_owned(),
                ..Default::default()
            },
            outbound: dictionaries::OutboundRtpStreamStats {
                frame_width: 1920,
                frame_height: 1080,
                frames_per_second: 0.0,
                encoder_implementation: "OpenH264".to_owned(),
                active: true,
                ..Default::default()
            },
            ..Default::default()
        });
        let stats_unpublished = extract_raw_stats(
            2_000,
            &[codec_stat.clone(), stale_active_outbound.clone()],
            &[],
            false,
        );
        assert_eq!(stats_unpublished.active_video_codec, None);
        assert_eq!(stats_unpublished.active_resolution, None);
        assert_eq!(stats_unpublished.reported_fps, None);

        // While published and active with frames_per_second == 0.0, reported_fps stays None (not faked 30.0).
        let stats_live_idle =
            extract_raw_stats(3_000, &[codec_stat, stale_active_outbound], &[], true);
        assert_eq!(stats_live_idle.active_video_codec, Some(VideoCodec::H264));
        assert_eq!(stats_live_idle.active_resolution, Some((1920, 1080)));
        assert_eq!(stats_live_idle.reported_fps, None);
    }

    #[test]
    fn frame_deadline_pacer_holds_true_30_and_60_fps_under_conversion_latency_and_clamps_stalls() {
        for fps in [30u32, 60u32] {
            let mut pacer = FrameDeadlinePacer::new(fps);
            let t0 = Instant::now();
            let conversion_latency = Duration::from_millis(3);
            let mut sim_now = t0;
            let mut send_times = Vec::with_capacity(60);

            for _ in 0..60 {
                if let Some(target) = pacer.sleep_until_target(sim_now) {
                    sim_now = target;
                }
                sim_now += conversion_latency;
                send_times.push(sim_now);
                pacer.advance_after_send(sim_now);
            }

            let steady_elapsed = send_times.last().unwrap().duration_since(send_times[1]);
            let expected = pacer.min_interval * 58;
            // Conversion latency only offsets the initial frame; steady-state pacing has zero drift.
            assert_eq!(steady_elapsed, expected, "zero drift expected at {fps} fps");

            // Simulate a 3-second static screen idle pause: deadline must clamp to now + min_interval.
            let after_idle = sim_now + Duration::from_secs(3);
            assert!(pacer.sleep_until_target(after_idle).is_none());
            pacer.advance_after_send(after_idle + conversion_latency);
            let next_target = pacer
                .sleep_until_target(after_idle + conversion_latency)
                .expect("stall clamp must schedule next frame one interval ahead");
            assert_eq!(
                next_target,
                after_idle + conversion_latency + pacer.min_interval
            );
        }
    }

    #[test]
    fn key_provider_ring_aligns_with_255_slots_and_ratchet_wraparound_past_index_16() {
        use crate::signalling::ParticipantKeyRing;
        use livekit::e2ee::key_provider::MAX_KEY_RING_SIZE;

        assert_eq!(i32::from(LIVEKIT_KEY_RING_SIZE), MAX_KEY_RING_SIZE);
        let kp = KeyProvider::new(KeyProviderOptions {
            ratchet_window_size: 16,
            key_ring_size: i32::from(LIVEKIT_KEY_RING_SIZE),
            ..Default::default()
        });
        assert_eq!(kp.key_ring_size(), 255);

        let local_id = ParticipantIdentity("@alice:matrix.org:ADEV".to_owned());
        let mut ring = ParticipantKeyRing::with_seed(
            "@alice:matrix.org".to_owned(),
            "ADEV".to_owned(),
            [0x11; 32],
        );
        assert!(kp.set_key(
            &local_id,
            i32::from(ring.local_key_index()),
            ring.local_key_bytes().to_vec(),
        ));

        // Rotate 24 times (well past index 15/16) — every rotation must install cleanly.
        for _ in 0..24 {
            let idx = ring.ratchet_local_key().expect("ratchet");
            assert!(
                kp.set_key(&local_id, i32::from(idx), ring.local_key_bytes().to_vec()),
                "KeyProvider must accept wrapped local key index {idx}"
            );
            assert_eq!(kp.get_latest_key_index(), i32::from(idx));
        }

        // Remote peers using key indices up to 254 are accepted; 255 is rejected.
        let bob_id = ParticipantIdentity("@bob:matrix.org:BDEV".to_owned());
        assert!(kp.set_key(&bob_id, 16, vec![0x22; 32]));
        assert!(kp.set_key(&bob_id, 254, vec![0x33; 32]));
        assert!(!kp.set_key(&bob_id, 255, vec![0x44; 32]));
    }

    #[test]
    fn apply_local_key_index_updates_all_local_senders_and_skips_remotes() {
        use std::cell::Cell;
        let mic = Cell::new(0);
        let screen_v = Cell::new(0);
        let screen_a = Cell::new(0);
        let remote = Cell::new(0);
        let count = apply_local_key_index_to_cryptors(
            "@alice:matrix.org:ADEV",
            5,
            vec![
                ("@alice:matrix.org:ADEV".to_owned(), &mic),
                ("@alice:matrix.org:ADEV".to_owned(), &screen_v),
                ("@alice:matrix.org:ADEV".to_owned(), &screen_a),
                ("@bob:matrix.org:BDEV".to_owned(), &remote),
            ],
            |cell, idx| cell.set(idx),
        );
        assert_eq!(count, 3);
        assert_eq!(mic.get(), 5);
        assert_eq!(screen_v.get(), 5);
        assert_eq!(screen_a.get(), 5);
        assert_eq!(remote.get(), 0);
    }

    #[tokio::test]
    async fn e2ee_key_lock_serializes_remote_set_key_against_async_data_publish() {
        let kp = Arc::new(KeyProvider::new(KeyProviderOptions {
            ratchet_window_size: 16,
            key_ring_size: i32::from(LIVEKIT_KEY_RING_SIZE),
            ..Default::default()
        }));
        let local_id = ParticipantIdentity("@alice:matrix.org:ADEV".to_owned());
        let remote_id = ParticipantIdentity("@bob:matrix.org:BDEV".to_owned());
        assert!(kp.set_key(&local_id, 3, vec![0x11; 32]));

        let key_lock = Arc::new(TokioMutex::new((3i32, vec![0x11u8; 32])));

        // Task A simulates send_encrypted_data: locks, reasserts 3, yields across an await,
        // and verifies latest_key_index stayed 3 across the entire critical section!
        let lock_a = Arc::clone(&key_lock);
        let kp_a = Arc::clone(&kp);
        let local_a = local_id.clone();
        let task_a = tokio::spawn(async move {
            for _ in 0..20 {
                let guard = lock_a.lock().await;
                if kp_a.get_latest_key_index() != guard.0 {
                    assert!(kp_a.set_key(&local_a, guard.0, guard.1.clone()));
                }
                tokio::task::yield_now().await;
                assert_eq!(kp_a.get_latest_key_index(), 3);
            }
        });

        // Task B simulates concurrent remote set_participant_key(idx=9) + reassert_local_key_index.
        let lock_b = Arc::clone(&key_lock);
        let kp_b = Arc::clone(&kp);
        let local_b = local_id;
        let task_b = tokio::spawn(async move {
            for _ in 0..20 {
                let guard = lock_b.lock().await;
                assert!(kp_b.set_key(&remote_id, 9, vec![0x22; 32]));
                if kp_b.get_latest_key_index() != guard.0 {
                    assert!(kp_b.set_key(&local_b, guard.0, guard.1.clone()));
                }
            }
        });

        let (ra, rb) = tokio::join!(task_a, task_b);
        ra.expect("task A");
        rb.expect("task B");
    }

    #[test]
    fn active_speakers_diff_clears_stopped_speakers() {
        let mut active = BTreeSet::new();

        let step1 = diff_active_speakers(&mut active, BTreeSet::from(["peer-a".to_owned()]));
        assert_eq!(step1, vec![("peer-a".to_owned(), true)]);

        let step2 = diff_active_speakers(&mut active, BTreeSet::from(["peer-b".to_owned()]));
        assert_eq!(
            step2,
            vec![("peer-a".to_owned(), false), ("peer-b".to_owned(), true),]
        );

        let step3 = diff_active_speakers(&mut active, BTreeSet::new());
        assert_eq!(step3, vec![("peer-b".to_owned(), false)]);
    }

    #[test]
    fn livekit_room_options_gate_e2ee_on_room_encryption_flag() {
        let kp = KeyProvider::new(KeyProviderOptions {
            ratchet_window_size: 16,
            key_ring_size: i32::from(LIVEKIT_KEY_RING_SIZE),
            ..Default::default()
        });

        let encrypted_opts = build_livekit_room_options(true, Some(kp.clone()));
        assert!(!encrypted_opts.auto_subscribe);
        let e2ee = encrypted_opts
            .encryption
            .expect("encrypted room must enable LiveKit E2EE");
        assert_eq!(e2ee.encryption_type, EncryptionType::Gcm);

        let unencrypted_opts = build_livekit_room_options(false, Some(kp));
        assert!(!unencrypted_opts.auto_subscribe);
        assert!(
            unencrypted_opts.encryption.is_none(),
            "unencrypted room must disable LiveKit FrameCryptor for Element Web interop"
        );
    }

    #[test]
    fn livekit_key_provider_options_use_hkdf_and_element_call_interop_defaults() {
        let opts = build_livekit_key_provider_options();
        assert!(
            matches!(opts.key_derivation_algorithm, KeyDerivationAlgorithm::HKDF),
            "MatrixRTC / Element Call interop requires HKDF (livekit default PBKDF2 causes two-way silence)"
        );
        assert_eq!(opts.ratchet_salt, b"LKFrameEncryptionKey");
        assert_eq!(opts.key_ring_size, i32::from(LIVEKIT_KEY_RING_SIZE));
        assert_eq!(opts.ratchet_window_size, 16);
        assert_eq!(opts.failure_tolerance, -1);

        let kp = KeyProvider::new(opts);
        let room_opts = build_livekit_room_options(true, Some(kp.clone()));
        let e2ee = room_opts
            .encryption
            .expect("encrypted room must attach E2eeOptions");
        assert_eq!(e2ee.encryption_type, EncryptionType::Gcm);

        // Verify local sender + remote subscriber identities and key indices match LiveKit JWT `sub`.
        let local_id = ParticipantIdentity("@alice:localhost:bzkkkyEsqF".to_owned());
        let remote_id = ParticipantIdentity("@bob:localhost:LTf4g1Mn1I".to_owned());
        let local_key = vec![0xA5u8; 32];
        let remote_key = vec![0x5Au8; 32];

        assert!(kp.set_key(&local_id, 0, local_key.clone()));
        assert_eq!(kp.get_key(&local_id, 0), Some(local_key.clone()));
        assert_eq!(kp.get_latest_key_index(), 0);

        assert!(kp.set_key(&remote_id, 0, remote_key.clone()));
        assert_eq!(kp.get_key(&remote_id, 0), Some(remote_key));

        // Ratcheting local key to index 1 keeps remote index 0 intact and advances latest index.
        let local_key_v1 = vec![0xC3u8; 32];
        assert!(kp.set_key(&local_id, 1, local_key_v1.clone()));
        assert_eq!(kp.get_key(&local_id, 1), Some(local_key_v1));
        assert_eq!(kp.get_latest_key_index(), 1);
        assert_eq!(kp.get_key(&remote_id, 0), Some(vec![0x5Au8; 32]));
    }

    #[test]
    fn normalize_remote_audio_frame_handles_mono_stereo_and_non_48khz_cleanly() {
        let mut resampler = None;
        let mut ts_us = 0u64;

        // 1. Mono 48 kHz -> stereo 48 kHz with exact L == R upmix and no stride corruption.
        let mono_48k: Vec<i16> = (0..480)
            .map(|i| {
                let phase = 2.0 * std::f32::consts::PI * 440.0 * (i as f32 / 48_000.0);
                (phase.sin() * 16_000.0).round() as i16
            })
            .collect();
        let frame_mono =
            normalize_remote_audio_frame(&mono_48k, 48_000, 1, 480, &mut resampler, &mut ts_us)
                .expect("mono 48k frame");
        assert_eq!(frame_mono.channels(), AudioChannels::Stereo);
        assert_eq!(frame_mono.frame_count(), 480);
        assert_eq!(frame_mono.samples().len(), 960);
        for (i, pair) in frame_mono.samples().as_chunks::<2>().0.iter().enumerate() {
            let expected = f32::from(mono_48k[i]) / 32_768.0;
            assert!((pair[0] - expected).abs() < 1e-6);
            assert!((pair[1] - expected).abs() < 1e-6);
        }

        // 2. Stereo 48 kHz -> preserves distinct L and R channels without swapping or clamping.
        let mut stereo_48k = Vec::with_capacity(960);
        for i in 0..480 {
            let l = ((i as f32 / 480.0) * 16_000.0).round() as i16;
            let r = -l;
            stereo_48k.push(l);
            stereo_48k.push(r);
        }
        let frame_stereo =
            normalize_remote_audio_frame(&stereo_48k, 48_000, 2, 480, &mut resampler, &mut ts_us)
                .expect("stereo 48k frame");
        assert_eq!(frame_stereo.frame_count(), 480);
        for (i, pair) in frame_stereo.samples().as_chunks::<2>().0.iter().enumerate() {
            let exp_l = f32::from(stereo_48k[i * 2]) / 32_768.0;
            let exp_r = f32::from(stereo_48k[i * 2 + 1]) / 32_768.0;
            assert!((pair[0] - exp_l).abs() < 1e-6);
            assert!((pair[1] - exp_r).abs() < 1e-6);
        }

        // 3. Non-48 kHz (16 kHz mono, 10 ms = 160 samples) -> cleanly resampled to ~480 stereo frames at 48 kHz.
        let mut total_48k_frames = 0usize;
        for chunk_idx in 0..4 {
            let mono_16k: Vec<i16> = (0..160)
                .map(|i| {
                    let t = (chunk_idx * 160 + i) as f32 / 16_000.0;
                    ((2.0 * std::f32::consts::PI * 440.0 * t).sin() * 12_000.0).round() as i16
                })
                .collect();
            let resampled =
                normalize_remote_audio_frame(&mono_16k, 16_000, 1, 160, &mut resampler, &mut ts_us)
                    .expect("resampled 16k->48k frame");
            assert_eq!(resampled.sample_rate_hz(), 48_000);
            assert_eq!(resampled.channels(), AudioChannels::Stereo);
            total_48k_frames += resampled.frame_count();
            for pair in resampled.samples().as_chunks::<2>().0 {
                assert!(pair[0].is_finite() && pair[0].abs() <= 0.5);
                assert!((pair[0] - pair[1]).abs() < 1e-6);
            }
        }
        // 40 ms at 16 kHz -> ~1920 frames at 48 kHz (within 1 boundary frame of linear resampler).
        assert!(
            (1915..=1925).contains(&total_48k_frames),
            "expected ~1920 resampled 48k frames, got {total_48k_frames}"
        );

        // 4. Degenerate 0-channel or empty frames safely return None.
        assert!(normalize_remote_audio_frame(
            &mono_48k,
            48_000,
            0,
            480,
            &mut resampler,
            &mut ts_us
        )
        .is_none());
        assert!(
            normalize_remote_audio_frame(&[], 48_000, 2, 0, &mut resampler, &mut ts_us).is_none()
        );
    }

    #[test]
    fn screen_video_keepalive_and_late_joiner_refresh_monotonic_without_duplicating_live_frames() {
        let mut keepalive = ScreenVideoKeepaliveState::new(
            SCREENSHARE_IDLE_KEEPALIVE_INTERVAL,
            SCREENSHARE_REFRESH_MIN_GAP,
        );
        let t0_std = Instant::now();
        let t0_tk = t0_std;
        let mut timestamper = MonotonicFrameTimestamper::with_anchor(1_000_000, t0_std);

        // Before first live frame: no idle keepalive deadline and refresh is a no-op.
        assert!(!keepalive.has_cached_frame());
        assert!(keepalive.next_deadline().is_none());
        assert!(!keepalive.request_refresh(t0_tk));

        // During active 30 FPS flow (10 frames), idle deadline stays 1000ms ahead -> zero duplicates.
        let mut timestamps = Vec::new();
        for i in 0..10u64 {
            let delta = Duration::from_millis(33 * i);
            let ts = timestamper.next_timestamp_us(t0_std + delta);
            timestamps.push(ts);
            keepalive.on_live_frame_sent(t0_tk + delta);
            let (deadline, is_refresh) = keepalive
                .next_deadline()
                .expect("idle deadline armed after first frame");
            assert!(!is_refresh);
            assert_eq!(
                deadline,
                t0_tk + delta + SCREENSHARE_IDLE_KEEPALIVE_INTERVAL
            );
        }

        // Late joiner arrives 10ms after the last live frame -> debounced to +50ms (no burst).
        let last_live_delta = Duration::from_millis(33 * 9);
        let join_delta = last_live_delta + Duration::from_millis(10);
        assert!(!keepalive.request_refresh(t0_tk + join_delta));
        let (refresh_deadline, is_refresh) = keepalive
            .next_deadline()
            .expect("debounced refresh deadline armed");
        assert!(is_refresh);
        assert_eq!(
            refresh_deadline,
            t0_tk + last_live_delta + SCREENSHARE_REFRESH_MIN_GAP
        );

        // Debounced refresh fires at +50ms with strictly monotonic timestamp.
        let refresh_delta = last_live_delta + SCREENSHARE_REFRESH_MIN_GAP;
        let ts_refresh = timestamper.next_timestamp_us(t0_std + refresh_delta);
        timestamps.push(ts_refresh);
        assert_eq!(keepalive.on_resubmit_sent(t0_tk + refresh_delta, true), 1);

        // Screen stays static for 1000ms -> idle keepalive fires with strictly monotonic timestamp.
        let (idle_deadline, idle_is_refresh) = keepalive.next_deadline().unwrap();
        assert!(!idle_is_refresh);
        assert_eq!(
            idle_deadline,
            t0_tk + refresh_delta + SCREENSHARE_IDLE_KEEPALIVE_INTERVAL
        );
        let idle_delta = refresh_delta + SCREENSHARE_IDLE_KEEPALIVE_INTERVAL;
        let ts_idle = timestamper.next_timestamp_us(t0_std + idle_delta);
        timestamps.push(ts_idle);
        assert_eq!(keepalive.on_resubmit_sent(t0_tk + idle_delta, false), 1);

        // Another late joiner arrives 200ms after idle keepalive -> fires immediately!
        let immediate_delta = idle_delta + Duration::from_millis(200);
        assert!(keepalive.request_refresh(t0_tk + immediate_delta));
        let ts_immediate = timestamper.next_timestamp_us(t0_std + immediate_delta);
        timestamps.push(ts_immediate);
        assert_eq!(keepalive.on_resubmit_sent(t0_tk + immediate_delta, true), 2);

        // Every emitted timestamp must be strictly positive and monotonic by >= MIN_FRAME_TIMESTAMP_STEP_US.
        for pair in timestamps.windows(2) {
            assert!(
                pair[1] >= pair[0] + MIN_FRAME_TIMESTAMP_STEP_US,
                "timestamps must stay strictly monotonic: {} -> {}",
                pair[0],
                pair[1]
            );
        }
    }

    #[test]
    fn convert_raw_frame_to_i420_and_remote_pack_handle_midstream_resize_odd_dims_and_padded_strides(
    ) {
        // 1. Mid-stream BGRA window resize including odd dimensions and padded stride.
        struct BgraCase {
            w: u32,
            h: u32,
            stride: u32,
            preset: ResolutionPreset,
            expected: (u32, u32),
        }
        let bgra_cases = [
            BgraCase {
                w: 1920,
                h: 1080,
                stride: 1920 * 4 + 64,
                preset: ResolutionPreset::P1080,
                expected: (1920, 1080),
            },
            BgraCase {
                w: 1279,
                h: 719,
                stride: 1280 * 4 + 64,
                preset: ResolutionPreset::P1080,
                expected: (1278, 718),
            },
            BgraCase {
                w: 643,
                h: 361,
                stride: 656 * 4,
                preset: ResolutionPreset::P720,
                expected: (642, 360),
            },
            BgraCase {
                w: 2561,
                h: 1441,
                stride: 2564 * 4,
                preset: ResolutionPreset::P1080,
                expected: (1920, 1080),
            },
        ];
        for BgraCase {
            w,
            h,
            stride,
            preset,
            expected,
        } in bgra_cases
        {
            let mut pixels = vec![0u8; (stride * h) as usize];
            for row in 0..h as usize {
                let row_start = row * stride as usize;
                for px in 0..w as usize {
                    let off = row_start + px * 4;
                    pixels[off] = 40;
                    pixels[off + 1] = 180;
                    pixels[off + 2] = 220;
                    pixels[off + 3] = 255;
                }
            }
            let raw = RawVideoFrame::new(PixelFormat::Bgra, w, h, [stride, 0, 0], pixels, 1)
                .expect("valid padded BGRA");
            let i420 = convert_raw_frame_to_i420(&raw, preset).expect("BGRA -> I420");
            assert_eq!((i420.width(), i420.height()), expected);
            assert_eq!(i420.width() % 2, 0);
            assert_eq!(i420.height() % 2, 0);
        }

        // 2. Degenerate 1-pixel BGRA window resize must return None (never read past buffer).
        let tiny_w = RawVideoFrame::new(PixelFormat::Bgra, 1, 100, [4, 0, 0], vec![0xFF; 400], 2)
            .expect("1x100 BGRA");
        assert!(convert_raw_frame_to_i420(&tiny_w, ResolutionPreset::Native).is_none());
        let tiny_h = RawVideoFrame::new(PixelFormat::Bgra, 100, 1, [400, 0, 0], vec![0xFF; 400], 3)
            .expect("100x1 BGRA");
        assert!(convert_raw_frame_to_i420(&tiny_h, ResolutionPreset::Native).is_none());

        // 3. Padded NV12 and I420 frames convert and downscale cleanly.
        let nv12_y = vec![120u8; 192 * 100];
        let nv12_uv = vec![128u8; 192 * 50];
        let nv12_raw = RawVideoFrame::from_planes(
            PixelFormat::Nv12,
            160,
            100,
            &[(&nv12_y, 192), (&nv12_uv, 192)],
            4,
        )
        .expect("padded NV12");
        let nv12_out =
            convert_raw_frame_to_i420(&nv12_raw, ResolutionPreset::Native).expect("NV12 -> I420");
        assert_eq!((nv12_out.width(), nv12_out.height()), (160, 100));

        let i420_y = vec![90u8; 256 * 120];
        let i420_u = vec![110u8; 128 * 60];
        let i420_v = vec![140u8; 128 * 60];
        let i420_raw = RawVideoFrame::from_planes(
            PixelFormat::I420,
            200,
            120,
            &[(&i420_y, 256), (&i420_u, 128), (&i420_v, 128)],
            5,
        )
        .expect("padded I420");
        let i420_out =
            convert_raw_frame_to_i420(&i420_raw, ResolutionPreset::Native).expect("I420 copy");
        assert_eq!((i420_out.width(), i420_out.height()), (200, 120));
        assert_eq!(i420_out.data().0[0], 90);
        assert_eq!(i420_out.data().1[0], 110);
        assert_eq!(i420_out.data().2[0], 140);

        // 4. Remote browser screenshare with odd dimensions (e.g. Element Web 1279x720 / 1365x767)
        //    and padded strides packs cleanly into even I420 RawVideoFrame instead of dropping!
        let rw = 1279u32;
        let rh = 719u32;
        let rsy = 1280u32;
        let rsuv = 640u32;
        let ry = vec![77u8; (rsy * rh) as usize];
        let ru = vec![111u8; (rsuv * rh.div_ceil(2)) as usize];
        let rv = vec![144u8; (rsuv * rh.div_ceil(2)) as usize];
        let packed =
            pack_i420_planes_to_raw_video_frame(rw, rh, &ry, rsy, &ru, rsuv, &rv, rsuv, 999)
                .expect("odd remote I420 must clamp to even cleanly");
        assert_eq!((packed.width(), packed.height()), (1278, 718));
        assert_eq!(packed.plane(0).unwrap()[0], 77);
        assert_eq!(packed.plane(1).unwrap()[0], 111);
        assert_eq!(packed.plane(2).unwrap()[0], 144);
        assert!(
            pack_i420_planes_to_raw_video_frame(1, 10, &ry, 16, &ru, 8, &rv, 8, 1000).is_none()
        );
    }

    #[test]
    fn remote_video_buffer_pool_reuses_caps_and_frees_on_drop() {
        let pool = RemoteVideoBufferPool::new();
        let w = 64u32;
        let h = 32u32;
        let y = vec![16u8; (w * h) as usize];
        let uv = vec![128u8; (w * (h / 2)) as usize];

        // Steady-state single-buffer reuse: pointer and capacity stay identical across frames.
        let (buf1, rec1) = pool.take();
        let f1 = pack_nv12_planes_to_raw_video_frame_with_buffer(
            w,
            h,
            &y,
            w,
            &uv,
            w,
            1,
            buf1,
            Some(rec1),
        )
        .expect("valid nv12");
        assert_eq!(f1.format(), PixelFormat::Nv12);
        let ptr1 = f1.as_bytes().as_ptr();
        let cap = w as usize * h as usize * 3 / 2;
        drop(f1);

        let (buf2, rec2) = pool.take();
        assert_eq!(buf2.as_ptr(), ptr1);
        assert!(buf2.capacity() >= cap);
        let f2 = pack_nv12_planes_to_raw_video_frame_with_buffer(
            w,
            h,
            &y,
            w,
            &uv,
            w,
            2,
            buf2,
            Some(rec2),
        )
        .expect("valid recycled nv12");
        assert_eq!(f2.as_bytes().as_ptr(), ptr1);
        drop(f2);

        // Pool caps at REMOTE_VIDEO_POOL_MAX_BUFFERS (3).
        let frames: Vec<RawVideoFrame> = (0..5)
            .map(|i| {
                let (b, r) = pool.take();
                pack_nv12_planes_to_raw_video_frame_with_buffer(w, h, &y, w, &uv, w, i, b, Some(r))
                    .unwrap()
            })
            .collect();
        drop(frames);
        assert_eq!(
            pool.buffers.lock().unwrap().len(),
            REMOTE_VIDEO_POOL_MAX_BUFFERS
        );

        // Oversized (> 16 MiB) buffers are dropped immediately rather than retained.
        let oversized = vec![0u8; REMOTE_VIDEO_POOL_MAX_BUFFER_BYTES + 1];
        pool.buffers.lock().unwrap().clear();
        pool.recycler.recycle(oversized);
        assert!(pool.buffers.lock().unwrap().is_empty());

        // Weak handle confirms pooled storage is freed once pool + frames drop.
        let weak = Arc::downgrade(&pool.buffers);
        drop(pool);
        assert!(weak.upgrade().is_none());
    }

    #[test]
    fn simd_bgra_to_i420_and_scale_downscales_to_valid_even_planes() {
        // 1440p + odd-dimension 4K BGRA frames downscaled to 1080p / 720p via SIMD
        // `yuv_helper::argb_to_i420` + `I420Buffer::scale` (`libyuv::I420Scale`).
        let cases = [
            (
                2560u32,
                1440u32,
                ResolutionPreset::P1080,
                (1920u32, 1080u32),
            ),
            (2560u32, 1440u32, ResolutionPreset::P720, (1280u32, 720u32)),
            (
                3841u32,
                2161u32,
                ResolutionPreset::P1080,
                (1920u32, 1080u32),
            ),
        ];
        for (src_w, src_h, preset, (exp_w, exp_h)) in cases {
            let stride = src_w * 4 + 32;
            let mut data = vec![0u8; (stride as usize) * (src_h as usize)];
            // Fill uniform non-zero BGRA colour (B=40, G=180, R=220, A=255) so Y/U/V planes
            // have distinct non-trivial chroma and luma values after SIMD conversion + scaling.
            for row in 0..src_h as usize {
                let row_off = row * stride as usize;
                for px in 0..src_w as usize {
                    let off = row_off + px * 4;
                    data[off] = 40;
                    data[off + 1] = 180;
                    data[off + 2] = 220;
                    data[off + 3] = 255;
                }
            }
            let raw = RawVideoFrame::new(PixelFormat::Bgra, src_w, src_h, [stride, 0, 0], data, 1)
                .expect("valid BGRA frame");
            let out = convert_raw_frame_to_i420(&raw, preset).expect("SIMD BGRA->I420 + scale");
            assert_eq!((out.width(), out.height()), (exp_w, exp_h));
            assert_eq!(out.width() % 2, 0);
            assert_eq!(out.height() % 2, 0);

            let (sy, su, sv) = out.strides();
            let (y, u, v) = out.data();
            assert!(sy >= exp_w);
            assert!(su >= exp_w / 2);
            assert!(sv >= exp_w / 2);
            assert!(y.len() >= (sy as usize) * (exp_h as usize));
            assert!(u.len() >= (su as usize) * (exp_h as usize / 2));
            assert!(v.len() >= (sv as usize) * (exp_h as usize / 2));
            // Verify non-zero luma (BT.601 Y for R=220,G=180,B=40 is ~166) and valid chroma.
            let center_y = y[(exp_h as usize / 2) * (sy as usize) + (exp_w as usize / 2)];
            assert!(
                (140..=200).contains(&center_y),
                "unexpected scaled luma value {center_y} for {src_w}x{src_h} -> {exp_w}x{exp_h}"
            );
            let center_u = u[(exp_h as usize / 4) * (su as usize) + (exp_w as usize / 4)];
            let center_v = v[(exp_h as usize / 4) * (sv as usize) + (exp_w as usize / 4)];
            assert!(
                center_u < 120,
                "expected blue-deficient U < 120, got {center_u}"
            );
            assert!(center_v > 135, "expected red-rich V > 135, got {center_v}");
        }
    }

    #[test]
    fn pre_conversion_timestamper_excludes_conversion_latency_and_stays_monotonic_across_keepalives(
    ) {
        let anchor = Instant::now();
        let mut ts = MonotonicFrameTimestamper::with_anchor(1_000_000, anchor);

        // Live frame 1 dequeued at t0, conversion takes 9ms (must NOT shift frame 1 timestamp).
        let f1_dequeue = anchor + Duration::from_millis(10);
        let ts1 = ts.next_timestamp_us(f1_dequeue);
        assert_eq!(ts1, 1_010_000);

        // Live frame 2 dequeued at t0 + 33ms, conversion takes 2ms -> exact 33_000 us delta.
        let f2_dequeue = anchor + Duration::from_millis(43);
        let ts2 = ts.next_timestamp_us(f2_dequeue);
        assert_eq!(ts2, 1_043_000);
        assert_eq!(ts2 - ts1, 33_000);

        // Keepalive / late-joiner resend fires while screen is static at t0 + 1043ms.
        let ka_instant = anchor + Duration::from_millis(1_043);
        let ts_ka = ts.next_timestamp_us(ka_instant);
        assert_eq!(ts_ka, 2_043_000);
        assert!(ts_ka >= ts2 + MIN_FRAME_TIMESTAMP_STEP_US);

        // If a live frame is dequeued very soon (or even with sub-ms gap) after a keepalive,
        // timestamp remains strictly monotonic by >= MIN_FRAME_TIMESTAMP_STEP_US.
        let f3_dequeue = ka_instant + Duration::from_micros(200);
        let ts3 = ts.next_timestamp_us(f3_dequeue);
        assert_eq!(ts3, ts_ka + MIN_FRAME_TIMESTAMP_STEP_US);

        // Subsequent keepalive at same instant still advances monotonically.
        let ts_ka2 = ts.next_timestamp_us(f3_dequeue);
        assert_eq!(ts_ka2, ts3 + MIN_FRAME_TIMESTAMP_STEP_US);
    }

    #[test]
    fn live_screenshare_target_updates_resolution_and_fps_atomically_and_clamps_pacer() {
        let target =
            LiveScreenshareTarget::new(ResolutionPreset::P1080, FrameRatePreset::Fps15, false);
        assert_eq!(
            target.load_bounds_and_fps(),
            (Some((1920, 1080)), 15, false)
        );

        target.update(ResolutionPreset::P720, FrameRatePreset::Fps60);
        assert_eq!(target.load_bounds_and_fps(), (Some((1280, 720)), 60, false));

        target.update(ResolutionPreset::Native, FrameRatePreset::Fps30);
        assert_eq!(target.load_bounds_and_fps(), (None, 30, false));

        // Raising FPS from 15 to 60 immediately clamps a slow 66ms pacer deadline down to 16.6ms.
        let t0 = Instant::now();
        let mut pacer = FrameDeadlinePacer::new(15);
        pacer.advance_after_send(t0);
        let slow_deadline = pacer.sleep_until_target(t0).unwrap();
        assert!(slow_deadline.duration_since(t0) >= Duration::from_millis(60));
        pacer.set_fps(60, t0);
        let fast_deadline = pacer.sleep_until_target(t0).unwrap();
        assert!(fast_deadline.duration_since(t0) <= Duration::from_millis(17));
    }

    #[test]
    fn extract_raw_stats_captures_freeze_counters_and_bandwidth_limitation() {
        use livekit::webrtc::stats::{InboundRtpStats, OutboundRtpStats};
        let mut outbound = OutboundRtpStats::default();
        outbound.stream.kind = "video".to_owned();
        outbound.outbound.active = true;
        outbound.outbound.quality_limitation_reason = QualityLimitationReason::Bandwidth;
        outbound.sent.bytes_sent = 100_000;

        let mut inbound = InboundRtpStats::default();
        inbound.stream.kind = "video".to_owned();
        inbound.inbound.freeze_count = 4;
        inbound.inbound.total_freeze_duration = 1.25;

        let stats = extract_raw_stats(
            5_000,
            &[RtcStats::OutboundRtp(outbound)],
            &[RtcStats::InboundRtp(inbound)],
            true,
        );
        assert!(stats.bandwidth_limited);
        assert_eq!(stats.freeze_count_total, 4);
        assert_eq!(stats.total_freeze_duration_ms_total, 1_250);
    }

    #[test]
    fn extract_raw_stats_skips_inbound_video_when_disabled() {
        use livekit::webrtc::stats::{dictionaries, InboundRtpStats};

        let mut video_in = InboundRtpStats::default();
        video_in.stream.kind = "video".to_owned();
        video_in.inbound.bytes_received = 50_000;
        video_in.inbound.frames_decoded = 120;
        video_in.inbound.freeze_count = 3;
        video_in.inbound.frame_width = 1920;
        video_in.inbound.frame_height = 1080;

        let mut audio_in = InboundRtpStats::default();
        audio_in.stream.kind = "audio".to_owned();
        audio_in.inbound = dictionaries::InboundRtpStreamStats {
            bytes_received: 1_500,
            ..audio_in.inbound
        };

        let stats = extract_raw_stats_inner(
            2_000,
            &[],
            &[
                RtcStats::InboundRtp(video_in),
                RtcStats::InboundRtp(audio_in),
            ],
            false,
            false,
        );
        assert_eq!(stats.video_bytes_total, 0);
        assert_eq!(stats.video_frames_total, 0);
        assert_eq!(stats.freeze_count_total, 0);
        assert_eq!(stats.inbound_video_resolution, None);
        assert_eq!(stats.audio_bytes_total, 1_500);
    }

    #[tokio::test]
    #[ignore = "requires disposable LiveKit SFU (RATRIX_TEST_LK_URL / TOKEN_A / TOKEN_B)"]
    async fn live_e2ee_two_peer_rejoin_and_mismatched_key_index_repro() {
        let url = std::env::var("RATRIX_TEST_LK_URL").expect("RATRIX_TEST_LK_URL");
        let token_a = std::env::var("RATRIX_TEST_LK_TOKEN_A").expect("RATRIX_TEST_LK_TOKEN_A");
        let token_b = std::env::var("RATRIX_TEST_LK_TOKEN_B").expect("RATRIX_TEST_LK_TOKEN_B");
        let id_a = "@alice:localhost:DEV_A";
        let id_b = "@bob:localhost:DEV_B";

        let key_a0 = vec![0xA0_u8; 32];
        let key_a0_rejoin = vec![0xA9_u8; 32];
        let key_b0 = vec![0xB0_u8; 32];
        let key_b1 = vec![0xB1_u8; 32];
        let key_b2 = vec![0xB2_u8; 32];
        let key_b3 = vec![0xB3_u8; 32];

        let transport = LiveKitTransport;

        let (mut sess_a, rx_a) = transport
            .connect(ConnectRequest {
                sfu_url: url.clone(),
                jwt: token_a.clone(),
                local_sfu_identity: id_a.to_owned(),
                enable_e2ee: true,
                local_key_index: 0,
                local_key: key_a0.clone(),
            })
            .await
            .expect("peer A connect");

        let (mut sess_b, rx_b) = transport
            .connect(ConnectRequest {
                sfu_url: url.clone(),
                jwt: token_b,
                local_sfu_identity: id_b.to_owned(),
                enable_e2ee: true,
                local_key_index: 0,
                local_key: key_b0.clone(),
            })
            .await
            .expect("peer B connect");

        // Peer B ratchets to key_index = 3 (matching live @abumeshal / @tabi3i at [2]/[3]).
        sess_b
            .ratchet_local_key(1, &key_b1)
            .await
            .expect("B ratchet 1");
        sess_b
            .ratchet_local_key(2, &key_b2)
            .await
            .expect("B ratchet 2");
        sess_b
            .ratchet_local_key(3, &key_b3)
            .await
            .expect("B ratchet 3");

        // Publish mic on both peers.
        let tx_a = sess_a
            .publish_microphone(VoiceProfile::default())
            .await
            .expect("A publish mic");
        let tx_b = sess_b
            .publish_microphone(VoiceProfile::default())
            .await
            .expect("B publish mic");

        // Install remote keys right after publish (matches exact 18:24:52.305780Z -> .305911Z order).
        sess_a
            .set_participant_key(id_b, 2, &key_b2)
            .await
            .expect("A set B key 2");
        sess_a
            .set_participant_key(id_b, 3, &key_b3)
            .await
            .expect("A set B key 3");
        sess_b
            .set_participant_key(id_a, 0, &key_a0)
            .await
            .expect("B set A key 0");

        let send_tone = |tx: FrameSender<RawAudioFrame>, freq_hz: f32, amp: f32| {
            tokio::spawn(async move {
                let mut sample_idx = 0usize;
                for _ in 0..250 {
                    let mut samples = Vec::with_capacity(480);
                    for _ in 0..480 {
                        let t = (sample_idx as f32) / 48_000.0;
                        samples.push((t * std::f32::consts::TAU * freq_hz).sin() * amp);
                        sample_idx += 1;
                    }
                    let frame = RawAudioFrame::new_48khz(
                        AudioChannels::Mono,
                        samples,
                        (sample_idx as u64) * 1_000_000 / 48_000,
                    )
                    .unwrap();
                    if tx.send_drop_oldest(frame).is_err() {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
        };

        let tone_a = send_tone(tx_a, 440.0, 0.25);
        let tone_b = send_tone(tx_b, 660.0, 0.25);

        async fn sample_inbound_audio(
            rx: &flume::Receiver<TransportEvent>,
            existing_audio: &mut Option<FrameReceiver<RawAudioFrame>>,
            label: &str,
            wait_ms: u64,
        ) -> (f32, f32, Vec<String>) {
            let deadline = tokio::time::Instant::now() + Duration::from_millis(wait_ms);
            let mut max_rms = -120.0_f32;
            let mut max_peak = -120.0_f32;
            let mut e2ee_events = Vec::new();
            let mut non_silent_frames = 0usize;
            let mut total_frames = 0usize;

            while tokio::time::Instant::now() < deadline {
                if let Ok(ev) = rx.try_recv() {
                    match ev {
                        TransportEvent::RemoteAudioTrackSubscribed {
                            frames,
                            participant_id,
                            ..
                        } => {
                            eprintln!("[{label}] subscribed audio from {participant_id}");
                            *existing_audio = Some(frames);
                        }
                        TransportEvent::E2eeTrackStateChanged {
                            participant_id,
                            encrypted_ok,
                            state_label,
                            ..
                        } => {
                            let line =
                                format!("{participant_id}: ok={encrypted_ok} state={state_label}");
                            eprintln!("[{label}] E2EE {line}");
                            e2ee_events.push(line);
                        }
                        TransportEvent::ParticipantDisconnected { participant_id } => {
                            eprintln!("[{label}] disconnected {participant_id}");
                        }
                        _ => {}
                    }
                }
                if let Some(ref audio_rx) = existing_audio {
                    while let Ok(frame) = audio_rx.try_recv() {
                        total_frames += 1;
                        let lvl = ratrix_media::compute_audio_level(frame.samples());
                        if lvl.rms_dbfs > max_rms {
                            max_rms = lvl.rms_dbfs;
                        }
                        if lvl.peak_dbfs > max_peak {
                            max_peak = lvl.peak_dbfs;
                        }
                        if lvl.peak_dbfs > -60.0 {
                            non_silent_frames += 1;
                        }
                    }
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            eprintln!(
                "[{label}] frames={total_frames} non_silent={non_silent_frames} max_rms_dbfs={max_rms:.2} max_peak_dbfs={max_peak:.2}"
            );
            (max_rms, max_peak, e2ee_events)
        }

        let mut b_from_a = None;
        let mut a_from_b = None;
        let (b_rms_1, b_peak_1, _) =
            sample_inbound_audio(&rx_b, &mut b_from_a, "Phase1-B<-A(idx0)", 2_000).await;
        let (a_rms_1, a_peak_1, _) =
            sample_inbound_audio(&rx_a, &mut a_from_b, "Phase1-A<-B(idx3)", 1_000).await;
        let _ = tone_a.await;
        let _ = tone_b.await;

        assert!(
            b_peak_1 > -40.0,
            "Phase 1: Peer B should hear Peer A (idx=0 while B at idx=3), got rms={b_rms_1} peak={b_peak_1}"
        );
        assert!(
            a_peak_1 > -40.0,
            "Phase 1: Peer A should hear Peer B (idx=3 while A at idx=0), got rms={a_rms_1} peak={a_peak_1}"
        );

        // Phase 2: Disconnect Peer A and rejoin with brand-new key_index=0 bytes while B stays in room.
        sess_a.disconnect().await.expect("A disconnect");
        tokio::time::sleep(Duration::from_millis(600)).await;
        b_from_a = None;

        let (mut sess_a2, rx_a2) = transport
            .connect(ConnectRequest {
                sfu_url: url,
                jwt: token_a,
                local_sfu_identity: id_a.to_owned(),
                enable_e2ee: true,
                local_key_index: 0,
                local_key: key_a0_rejoin.clone(),
            })
            .await
            .expect("peer A2 reconnect");
        let tx_a2 = sess_a2
            .publish_microphone(VoiceProfile::default())
            .await
            .expect("A2 publish mic");
        // Immediately install remote key B (idx=1) right after publish (exact 18:24:52.305911Z order).
        sess_a2
            .set_participant_key(id_b, 1, &key_b1)
            .await
            .expect("A2 set B key 1");
        sess_a2
            .set_participant_key(id_b, 3, &key_b3)
            .await
            .expect("A2 set B key 3");

        // Wait briefly so B subscribes while still holding stale key_a0, then update B's slot 0!
        tokio::time::sleep(Duration::from_millis(500)).await;
        let tone_a2 = send_tone(tx_a2, 440.0, 0.25);
        let _ = sample_inbound_audio(&rx_b, &mut b_from_a, "Phase2-pre-key-B<-A2", 600).await;

        sess_b
            .set_participant_key(id_a, 0, &key_a0_rejoin)
            .await
            .expect("B overwrite A key 0 with rejoin bytes");
        let (b_rms_2, b_peak_2, _) = sample_inbound_audio(
            &rx_b,
            &mut b_from_a,
            "Phase2-post-key-B<-A2(new_idx0)",
            2_000,
        )
        .await;
        let mut a2_from_b = None;
        let _ = sample_inbound_audio(&rx_a2, &mut a2_from_b, "Phase2-A2<-B", 400).await;
        let _ = tone_a2.await;

        sess_a2.disconnect().await.ok();
        sess_b.disconnect().await.ok();

        assert!(
            b_peak_2 > -40.0,
            "Phase 2: Peer B should decrypt Peer A2 after overwriting key_index=0 with new bytes, got rms={b_rms_2} peak={b_peak_2}"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn abort_and_await_remote_stream_task_drops_cleanly_and_bounds_stuck_tasks() {
        use std::sync::atomic::AtomicBool;
        use std::time::Instant;

        struct MarkDropped(Arc<AtomicBool>);
        impl Drop for MarkDropped {
            fn drop(&mut self) {
                self.0.store(true, Ordering::Release);
            }
        }

        // 1. Normal async task is aborted and its stream guard drops before return.
        let tasks: RemoteStreamTaskMap = Arc::new(StdMutex::new(HashMap::new()));
        let dropped = Arc::new(AtomicBool::new(false));
        let guard = MarkDropped(Arc::clone(&dropped));
        let normal = tokio::spawn(async move {
            let _keep = guard;
            std::future::pending::<()>().await;
        });
        tasks
            .lock()
            .unwrap()
            .insert(("@alice:hs".to_owned(), "TR_1".to_owned()), normal);
        abort_and_await_remote_stream_task(&tasks, "@alice:hs", "TR_1").await;
        assert!(
            dropped.load(Ordering::Acquire),
            "aborted remote stream task guard must be dropped before return"
        );
        assert!(tasks.lock().unwrap().is_empty());

        // 2. Participant batch abort drops all tracks for that participant only.
        let d_a = Arc::new(AtomicBool::new(false));
        let d_b = Arc::new(AtomicBool::new(false));
        let g_a = MarkDropped(Arc::clone(&d_a));
        let g_b = MarkDropped(Arc::clone(&d_b));
        tasks.lock().unwrap().insert(
            ("@alice:hs".to_owned(), "TR_V".to_owned()),
            tokio::spawn(async move {
                let _keep = g_a;
                std::future::pending::<()>().await;
            }),
        );
        tasks.lock().unwrap().insert(
            ("@bob:hs".to_owned(), "TR_V".to_owned()),
            tokio::spawn(async move {
                let _keep = g_b;
                std::future::pending::<()>().await;
            }),
        );
        abort_and_await_participant_remote_streams(&tasks, "@alice:hs").await;
        assert!(d_a.load(Ordering::Acquire));
        assert!(!d_b.load(Ordering::Acquire));
        assert_eq!(tasks.lock().unwrap().len(), 1);
        abort_and_await_remote_stream_task(&tasks, "@bob:hs", "TR_V").await;
        assert!(d_b.load(Ordering::Acquire));

        // 3. An in-flight non-yielding task returns cleanly at the bounded ~250 ms timeout.
        let (started_tx, started_rx) = tokio::sync::oneshot::channel::<()>();
        let stuck_sync = tokio::spawn(async move {
            let _ = started_tx.send(());
            std::thread::sleep(Duration::from_millis(450));
        });
        started_rx.await.expect("stuck task started");
        // Ensure the worker thread has entered the blocking sleep before aborting.
        tokio::time::sleep(Duration::from_millis(20)).await;
        tasks
            .lock()
            .unwrap()
            .insert(("@stuck:hs".to_owned(), "TR_S".to_owned()), stuck_sync);
        let start = Instant::now();
        abort_and_await_remote_stream_task(&tasks, "@stuck:hs", "TR_S").await;
        let elapsed = start.elapsed();
        assert!(
            elapsed >= Duration::from_millis(200) && elapsed < Duration::from_millis(420),
            "expected bounded ~250ms timeout on stuck task, elapsed={elapsed:?}"
        );
    }

    #[test]
    fn livekit_nv12_buffer_type_and_conversion_succeed_without_panic() {
        use livekit::webrtc::video_frame::{
            NV12Buffer, VideoBuffer, VideoBufferType, VideoRotation,
        };

        let mut nv12 = NV12Buffer::new(16, 16);
        let (y, uv) = nv12.data_mut();
        y.fill(80);
        uv.fill(128);
        assert_eq!(nv12.buffer_type(), VideoBufferType::NV12);

        let boxed: BoxVideoBuffer = Box::new(nv12);
        let frame = VideoFrame {
            rotation: VideoRotation::VideoRotation0,
            timestamp_us: 42_000,
            frame_metadata: None,
            buffer: boxed,
        };
        let raw = convert_livekit_video_to_raw_with_pool(&frame, None).expect("nv12 raw frame");
        assert_eq!(raw.format(), PixelFormat::Nv12);
        assert_eq!((raw.width(), raw.height()), (16, 16));
        assert_eq!(raw.timestamp_us(), 42_000);
    }

    #[test]
    fn dual_budget_i420_conversion_preserves_2560x720_and_2304x896_at_1080p() {
        for (w, h) in [(2560u32, 720u32), (2304u32, 896u32), (1280u32, 1440u32)] {
            let bgra = vec![0x80u8; (w as usize) * (h as usize) * 4];
            let raw = RawVideoFrame::new(PixelFormat::Bgra, w, h, [w * 4, 0, 0], bgra, 1).unwrap();
            let dual_i420 = convert_raw_frame_to_i420_dual_budget(&raw, ResolutionPreset::P1080)
                .expect("dual budget conversion");
            assert_eq!(
                (dual_i420.width(), dual_i420.height()),
                (w, h),
                "dual budget conversion must preserve {w}x{h} without squashing"
            );
        }

        // Single-app direct path remains untouched (2560x720 clamps width to 1920 -> 1920x540).
        let bgra = vec![0x80u8; 2560 * 720 * 4];
        let raw =
            RawVideoFrame::new(PixelFormat::Bgra, 2560, 720, [2560 * 4, 0, 0], bgra, 1).unwrap();
        let single_i420 = convert_raw_frame_to_i420(&raw, ResolutionPreset::P1080)
            .expect("single bounds conversion");
        assert_eq!((single_i420.width(), single_i420.height()), (1920, 540));
    }
}
