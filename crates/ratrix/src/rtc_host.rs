//! Thin composition adapter bridging `ratrix-ui` (`RtcViewBridge`) with `ratrix-rtc` (`run_rtc_actor`)
//! and `ratrix-media` (`PlatformScreenCapture`, `PlatformAppAudioCapture`, `PlatformGlobalPtt`).

use std::{
    collections::{BTreeMap, HashMap, VecDeque},
    future::Future,
    path::{Path, PathBuf},
    pin::Pin,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex as StdMutex,
    },
    time::{Instant, SystemTime, UNIX_EPOCH},
};

use ratrix_core::{MatrixBackend, MatrixSdkBackend, RoomDraft, SplitMediaCache};
use ratrix_media::{
    decode_soundboard_audio, is_dummy_or_null_sink, normalize_audio_devices,
    start_platform_audio_device_watcher, AppAudioCaptureSource, AppAudioTarget,
    AppAudioTargetDescriptor, AudioChannels, AudioDeviceChangeEvent, AudioDeviceChangeKind,
    AudioDeviceDirection, AudioDeviceInfo, AudioDeviceWatcherHandle, CaptureTargetDescriptor,
    CaptureTargetKind, CursorMode, DecodedSoundClip, EncoderBackend, EncoderCapability,
    FrameReceiver, GlobalPttBackend, GlobalPttSession, GpuClass, GpuInfo, GpuVendor,
    HardwareCapabilities, MediaError, PixelFormat, PlatformAppAudioCapture, PlatformGlobalPtt,
    PlatformScreenCapture, PttEvent, PttShortcutSpec, RawAudioFrame, RawVideoFrame,
    ScreenCaptureRequest, ScreenCaptureSession, ScreenCaptureSource, ScreenCaptureTarget,
    ScreenshareAudioCapturer, ScreenshareAudioConfig, ScreenshareAudioHandle, StaticHardwareProbe,
    VideoCodec, DEFAULT_AUDIO_QUEUE_CAPACITY, DEFAULT_SOUNDBOARD_MASTER_VOLUME,
    DEFAULT_VIDEO_QUEUE_CAPACITY,
};
use ratrix_rtc::{
    create_rtc_bridge, enumerate_cpal_audio_devices, probe_livekit_runtime_encoders,
    reconcile_hardware_with_runtime_encoders, run_rtc_actor, sender_audio_key,
    validate_mic_input_gain, validate_soundboard_volume, AudioDeviceSelection, AudioTrackRole,
    CallConnectionState, CallE2eeStatus, CallTelemetry, CapturedScreenshareAudio, CpalAudioDevice,
    FrameRatePreset, LiveKitTransport, LocalAudioDevice, MatrixSdkSignalling, NoopPttBackend,
    ParticipantState, ReqwestJwtExchanger, ResolutionPreset, ResolvedScreensharePlan,
    RtcActorOptions, RtcCommand, RtcError, RtcEvent, RtcState, RtcUiBridge,
    ScreenshareCaptureProvider, ScreenshareCaptureStopper, ScreenshareConfig,
    SoundboardPlaybackHandle, SoundboardReverseTap, VoiceGate, VoiceInputMode, VoiceProfile,
    DEFAULT_MIC_INPUT_GAIN,
};
use ratrix_ui::rtc_bridge::UiVideoBufferRecycler;
use ratrix_ui::{
    create_rtc_view_bridge, create_ui_video_slot,
    rtc_bridge::{UiAudioDeviceDirection, UiAudioDeviceNotice, UiAudioStreamKind},
    RtcViewBridge, RtcViewCommand, RtcViewEvent, RtcViewWorkerEndpoints, UiAppAudioTarget,
    UiAudioDeviceInfo, UiCallConnectionState, UiCallE2eeStatus, UiCallTakeoverPrompt,
    UiCallTelemetry, UiCaptureTarget, UiEncoderBackend, UiEncoderCapability, UiFrameRatePreset,
    UiGpuClass, UiGpuInfo, UiGpuVendor, UiGraphicsPrefs, UiHardwareCapabilities, UiMicMeter,
    UiParticipantAudio, UiParticipantState, UiPixelFormat, UiPttConfig, UiResolutionPreset,
    UiResolvedScreensharePlan, UiRtcState, UiScreenshareConfig, UiVideoCodec, UiVideoFrame,
    UiVideoFrameSender, UiVoiceInputMode, UiVoiceProfile,
};
use tokio::{
    sync::{mpsc, oneshot, Semaphore},
    task::JoinHandle,
};

use crate::prefs::{
    coerce_persisted_prefs_for_hardware, persist_os_gpu_preference_on_save, save_rtc_prefs,
    PersistedRtcPrefs,
};

const IDLE_MIC_METER_THROTTLE_MS: u64 = 50;
const DECODED_CLIP_LRU_MAX_ENTRIES: usize = 16;
const DECODED_CLIP_LRU_MAX_BYTES: usize = 16 * 1024 * 1024;
const SOUNDBOARD_FETCH_CONCURRENCY: usize = 4;
const MAX_PENDING_SOUNDBOARD_CLIPS: usize = 8;
const LOCAL_PREVIEW_MAX_WIDTH: u32 = 1024;
const LOCAL_PREVIEW_MAX_HEIGHT: u32 = 576;
const VOLUME_PREFS_DEBOUNCE_MS: u64 = 250;

struct DecodedPlayJob {
    url: String,
    shortcode: String,
    sender_participant_id: String,
    sender_user_id: String,
    is_local: bool,
    clip: Arc<DecodedSoundClip>,
}

struct DecodedClipEntry {
    clip: Arc<DecodedSoundClip>,
    approx_bytes: usize,
}

/// Bounded in-memory LRU cache for already-decoded 48 kHz stereo PCM soundboard clips.
struct DecodedClipLru {
    entries: HashMap<String, DecodedClipEntry>,
    order: VecDeque<String>,
    total_bytes: usize,
    max_entries: usize,
    max_bytes: usize,
}

impl DecodedClipLru {
    fn new(max_entries: usize, max_bytes: usize) -> Self {
        Self {
            entries: HashMap::new(),
            order: VecDeque::new(),
            total_bytes: 0,
            max_entries,
            max_bytes,
        }
    }

    fn get(&mut self, url: &str) -> Option<Arc<DecodedSoundClip>> {
        let clip = self.entries.get(url)?.clip.clone();
        self.touch(url);
        Some(clip)
    }

    fn insert(&mut self, url: String, clip: Arc<DecodedSoundClip>) {
        let approx_bytes = clip
            .samples_48k_stereo
            .len()
            .saturating_mul(std::mem::size_of::<f32>());
        if approx_bytes > self.max_bytes {
            return;
        }
        if let Some(old) = self.entries.remove(&url) {
            self.total_bytes = self.total_bytes.saturating_sub(old.approx_bytes);
            self.order.retain(|k| k != &url);
        }
        self.entries
            .insert(url.clone(), DecodedClipEntry { clip, approx_bytes });
        self.order.push_back(url);
        self.total_bytes = self.total_bytes.saturating_add(approx_bytes);

        while self.entries.len() > self.max_entries || self.total_bytes > self.max_bytes {
            let Some(oldest) = self.order.pop_front() else {
                break;
            };
            if let Some(evicted) = self.entries.remove(&oldest) {
                self.total_bytes = self.total_bytes.saturating_sub(evicted.approx_bytes);
            }
        }
    }

    fn touch(&mut self, url: &str) {
        self.order.retain(|k| k != url);
        self.order.push_back(url.to_owned());
    }

    fn clear(&mut self) {
        self.entries.clear();
        self.order.clear();
        self.total_bytes = 0;
    }
}

#[inline]
fn lock_unpoisoned<T>(mutex: &StdMutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

#[derive(Default)]
struct CaptureSelectionState {
    targets_discovered: bool,
    capture_target_id: Option<String>,
    audio_target_id: Option<String>,
    restore_token: Option<String>,
    reuse_restore_token_once: bool,
    capture_targets: Vec<CaptureTargetDescriptor>,
    audio_targets: Vec<AppAudioTargetDescriptor>,
}

fn clear_portal_restore_token(selection: &StdMutex<CaptureSelectionState>) {
    let mut guard = lock_unpoisoned(selection);
    guard.restore_token = None;
    guard.reuse_restore_token_once = false;
}

#[inline]
fn needs_lazy_target_discovery(selection: &StdMutex<CaptureSelectionState>) -> bool {
    !lock_unpoisoned(selection).targets_discovered
}

/// Platform `ScreenshareCaptureProvider` bridging `PlatformScreenCapture` + `ScreenshareAudioCapturer`.
struct PlatformScreenshareProvider {
    screen_capture: PlatformScreenCapture,
    selection: Arc<StdMutex<CaptureSelectionState>>,
}

struct PlatformScreenshareVideoStopper {
    video_session: Option<ScreenCaptureSession>,
}

impl ScreenshareCaptureStopper for PlatformScreenshareVideoStopper {
    fn stop_async(&mut self) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
        Box::pin(async move {
            let started = Instant::now();
            if let Some(mut video) = self.video_session.take() {
                if let Err(err) = video.stop().await {
                    tracing::warn!(%err, "Screen capture stop failed");
                }
            }
            tracing::info!(
                elapsed_ms = started.elapsed().as_millis() as u64,
                "PlatformScreenshareVideoStopper finished"
            );
        })
    }
}

struct PlatformScreenshareAudioStopper {
    audio_handle: Option<ScreenshareAudioHandle>,
}

impl ScreenshareCaptureStopper for PlatformScreenshareAudioStopper {
    fn stop_async(&mut self) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
        Box::pin(async move {
            let started = Instant::now();
            if let Some(mut audio) = self.audio_handle.take() {
                if let Err(err) = audio.stop().await {
                    tracing::warn!(%err, "Screenshare audio capture stop failed");
                }
            }
            tracing::info!(
                elapsed_ms = started.elapsed().as_millis() as u64,
                "PlatformScreenshareAudioStopper finished"
            );
        })
    }
}

impl PlatformScreenshareProvider {
    fn new(selection: Arc<StdMutex<CaptureSelectionState>>) -> Self {
        Self {
            screen_capture: PlatformScreenCapture,
            selection,
        }
    }

    async fn start_audio_capture_inner(
        &self,
    ) -> Result<(FrameReceiver<RawAudioFrame>, ScreenshareAudioHandle), MediaError> {
        let target = self.resolve_audio_target();
        let mut handle = ScreenshareAudioCapturer::start(ScreenshareAudioConfig {
            target,
            queue_capacity: DEFAULT_AUDIO_QUEUE_CAPACITY,
            ..Default::default()
        })
        .await?;
        let Some(rx) = handle.take_receiver() else {
            let _ = handle.stop().await;
            return Err(MediaError::Backend(
                "screenshare audio capture handle missing receiver".to_owned(),
            ));
        };
        Ok((rx, handle))
    }

    fn resolve_video_target(&self) -> (ScreenCaptureTarget, Option<String>) {
        let mut guard = lock_unpoisoned(&self.selection);
        let target = match guard.capture_target_id.as_deref() {
            Some(sel_id) => guard
                .capture_targets
                .iter()
                .find(|t| t.id == sel_id)
                .map(|desc| match desc.kind {
                    CaptureTargetKind::Monitor => ScreenCaptureTarget::MonitorId(desc.id.clone()),
                    CaptureTargetKind::Window => ScreenCaptureTarget::WindowId(desc.id.clone()),
                    CaptureTargetKind::PortalPicker => ScreenCaptureTarget::default(),
                })
                .unwrap_or_default(),
            None => ScreenCaptureTarget::default(),
        };
        let restore_token = if std::mem::take(&mut guard.reuse_restore_token_once) {
            guard.restore_token.clone()
        } else {
            None
        };
        (target, restore_token)
    }

    fn resolve_audio_target(&self) -> AppAudioTarget {
        let guard = lock_unpoisoned(&self.selection);
        match guard.audio_target_id.as_deref() {
            Some(sel_id) => guard
                .audio_targets
                .iter()
                .find(|a| app_audio_target_id(&a.target) == sel_id)
                .map(|a| a.target.clone())
                .unwrap_or(AppAudioTarget::SystemLoopback),
            None => AppAudioTarget::SystemLoopback,
        }
    }
}

impl ScreenshareCaptureProvider for PlatformScreenshareProvider {
    async fn start_capture(
        &self,
        plan: &ResolvedScreensharePlan,
    ) -> Result<ratrix_rtc::CapturedScreenshareStreams, RtcError> {
        let (target, restore_token) = self.resolve_video_target();
        let had_restore_token = restore_token.is_some();
        let video_req = ScreenCaptureRequest {
            target: target.clone(),
            cursor_mode: CursorMode::Embedded,
            preferred_format: PixelFormat::Nv12,
            target_fps: plan.config.fps.as_u32(),
            restore_token,
            persist_restore_token: true,
            queue_capacity: DEFAULT_VIDEO_QUEUE_CAPACITY,
        };

        let mut video_sess = match self.screen_capture.start_capture(video_req).await {
            Ok(sess) => sess,
            Err(err) if had_restore_token && !matches!(err, MediaError::Cancelled) => {
                tracing::warn!(
                    %err,
                    "Screen capture failed with cached portal restore_token; retrying with fresh picker"
                );
                clear_portal_restore_token(&self.selection);
                let retry_req = ScreenCaptureRequest {
                    target,
                    cursor_mode: CursorMode::Embedded,
                    preferred_format: PixelFormat::Nv12,
                    target_fps: plan.config.fps.as_u32(),
                    restore_token: None,
                    persist_restore_token: true,
                    queue_capacity: DEFAULT_VIDEO_QUEUE_CAPACITY,
                };
                self.screen_capture
                    .start_capture(retry_req)
                    .await
                    .map_err(|e| RtcError::Transport(format!("screen capture start failed: {e}")))?
            }
            Err(err) => {
                return Err(RtcError::Transport(format!(
                    "screen capture start failed: {err}"
                )));
            }
        };

        if let Some(tok) = video_sess.metadata().restore_token.clone() {
            lock_unpoisoned(&self.selection).restore_token = Some(tok);
        }

        let Some(vrx) = video_sess.take_receiver() else {
            let _ = video_sess.stop().await;
            return Err(RtcError::Transport(
                "screen capture session missing video receiver".to_owned(),
            ));
        };

        let (audio_rx, audio_stopper, audio_ended, audio_warning) = if plan
            .config
            .include_system_audio
        {
            match self.start_audio_capture_inner().await {
                Ok((arx, mut handle)) => {
                    let ended_rx = handle.take_ended_receiver();
                    let startup_warning = handle.startup_warning().map(str::to_owned);
                    (
                        Some(arx),
                        Some(Box::new(PlatformScreenshareAudioStopper {
                            audio_handle: Some(handle),
                        })
                            as Box<dyn ScreenshareCaptureStopper>),
                        ended_rx,
                        startup_warning,
                    )
                }
                Err(err) => {
                    tracing::warn!(
                        event = "screenshare_audio_unavailable",
                        %err,
                        "Screenshare system audio loopback unavailable; continuing video-only screenshare"
                    );
                    (
                        None,
                        None,
                        None,
                        Some(format!(
                            "System audio capture unavailable ({err}); sharing video only"
                        )),
                    )
                }
            }
        } else {
            (None, None, None, None)
        };

        Ok(ratrix_rtc::CapturedScreenshareStreams::new(
            vrx,
            audio_rx,
            Some(Box::new(PlatformScreenshareVideoStopper {
                video_session: Some(video_sess),
            })),
        )
        .with_audio_stopper(audio_stopper)
        .with_audio_ended(audio_ended)
        .with_audio_warning(audio_warning))
    }

    async fn start_audio_capture(&self) -> Result<CapturedScreenshareAudio, RtcError> {
        match self.start_audio_capture_inner().await {
            Ok((frames, mut handle)) => {
                let ended = handle.take_ended_receiver();
                let warning = handle.startup_warning().map(str::to_owned);
                Ok(CapturedScreenshareAudio {
                    frames,
                    stopper: Some(Box::new(PlatformScreenshareAudioStopper {
                        audio_handle: Some(handle),
                    })),
                    ended,
                    warning,
                })
            }
            Err(err) => {
                tracing::warn!(
                    event = "screenshare_audio_unavailable",
                    %err,
                    "Screenshare system audio loopback unavailable"
                );
                Err(RtcError::AudioDevice(format!(
                    "System audio capture unavailable: {err}"
                )))
            }
        }
    }
}

/// Runtime encoder probe signature: `libwebrtc` in production, a counting stub in tests.
pub(crate) type RuntimeEncoderProbeFn = Arc<dyn Fn() -> Vec<EncoderBackend> + Send + Sync>;

/// P01 T1-1: runs the `libwebrtc` runtime encoder probe at most once, on demand.
///
/// The probe `dlopen`s `libcuda` / `libnvidia-encode` / `libva`, calls `cuInit` (a persistent
/// `cuda…` driver thread) and briefly opens a CUDA context + NVENC session, so it must never run
/// while Ratrix sits idle. The host loop resolves it on Tokio's blocking pool (never the GPUI
/// foreground thread) the first time a call, screenshare, encoder rack, graphics settings or the
/// first-run GPU prompt needs reconciled encoder capabilities; the result is cached for the
/// process lifetime.
pub(crate) struct LazyRuntimeEncoders {
    probe: RuntimeEncoderProbeFn,
    resolved: Option<Vec<EncoderBackend>>,
}

impl LazyRuntimeEncoders {
    pub(crate) fn new(probe: RuntimeEncoderProbeFn) -> Self {
        Self {
            probe,
            resolved: None,
        }
    }

    /// Cached runtime backends, or `None` while the probe has not run yet.
    #[cfg(test)]
    pub(crate) fn resolved(&self) -> Option<&[EncoderBackend]> {
        self.resolved.as_deref()
    }

    /// Runs the probe on the blocking pool if it has not run yet. Returns the backends only on the
    /// call that performed the probe, so callers reconcile exactly once.
    pub(crate) async fn resolve_once(&mut self) -> Option<Vec<EncoderBackend>> {
        if self.resolved.is_some() {
            return None;
        }
        let probe = Arc::clone(&self.probe);
        let backends = match tokio::task::spawn_blocking(move || probe()).await {
            Ok(backends) => backends,
            Err(err) => {
                tracing::warn!(%err, "libwebrtc runtime encoder probe failed; assuming Software only");
                vec![EncoderBackend::Software]
            }
        };
        self.resolved = Some(backends.clone());
        Some(backends)
    }
}

/// Reconciles probed host capabilities against the `libwebrtc` runtime encoder list and coerces
/// persisted encoder/codec preferences to the result. Returns the reconciled capabilities and
/// whether `prefs` changed. Shared by every reconciliation path so the lazy probe yields exactly
/// what the former eager startup probe produced.
pub(crate) fn reconcile_caps_and_prefs(
    caps: HardwareCapabilities,
    prefs: &mut PersistedRtcPrefs,
    runtime_backends: &[EncoderBackend],
) -> (HardwareCapabilities, bool) {
    let reconciled = reconcile_hardware_with_runtime_encoders(caps, runtime_backends);
    let prefs_changed = coerce_persisted_prefs_for_hardware(prefs, &reconciled);
    (reconciled, prefs_changed)
}

/// Returns `true` for host view commands that need runtime-reconciled encoder capabilities.
pub(crate) fn view_command_needs_runtime_encoders(cmd: &RtcViewCommand) -> bool {
    matches!(
        cmd,
        RtcViewCommand::StartScreenshare(_)
            | RtcViewCommand::UpdateScreenshare(_)
            | RtcViewCommand::RefreshCaptureTargets
            | RtcViewCommand::ProbeRuntimeEncoders
    )
}

/// Mutable host-loop state touched when the lazy runtime encoder probe resolves.
struct RuntimeEncoderReconcileCtx<'a> {
    hardware_caps: &'a mut HardwareCapabilities,
    prefs: &'a mut PersistedRtcPrefs,
    ui_state: &'a mut UiRtcState,
    store_dir: &'a Path,
    active_startup_gpu_id: &'a Option<String>,
    rtc_bridge: &'a RtcUiBridge,
    evt_tx: &'a flume::Sender<RtcViewEvent>,
}

/// Resolves the lazy runtime encoder probe (first time only), reconciles host capabilities and
/// persisted prefs, pushes the result to the RTC actor ahead of the triggering command, and
/// publishes the refreshed UI state.
async fn ensure_runtime_encoders_reconciled(
    lazy: &mut LazyRuntimeEncoders,
    ctx: RuntimeEncoderReconcileCtx<'_>,
) {
    let Some(runtime_backends) = lazy.resolve_once().await else {
        return;
    };
    let (reconciled, prefs_changed) =
        reconcile_caps_and_prefs(ctx.hardware_caps.clone(), ctx.prefs, &runtime_backends);
    *ctx.hardware_caps = reconciled;
    if prefs_changed {
        if let Err(err) = save_rtc_prefs(ctx.store_dir, ctx.prefs) {
            tracing::warn!(%err, "Failed saving coerced rtc_prefs.json");
        } else {
            tracing::info!(
                codec = ?ctx.prefs.default_screenshare_codec,
                encoder = ?ctx.prefs.default_encoder_backend,
                "Coerced persisted RTC prefs to match probed hardware and runtime encoders"
            );
        }
    }
    let encoder_summary: Vec<String> = ctx
        .hardware_caps
        .available_encoders()
        .into_iter()
        .map(|e| format!("{:?}{:?}", e.backend, e.supported_codecs))
        .collect();
    tracing::info!(
        runtime_backends = ?runtime_backends,
        encoders = ?encoder_summary,
        "Reconciled RTC hardware capabilities against libwebrtc runtime encoders (lazy)"
    );
    ctx.rtc_bridge.send(RtcCommand::UpdateHardwareCapabilities(
        ctx.hardware_caps.clone(),
    ));
    ctx.ui_state.hardware = from_hardware_caps(ctx.hardware_caps);
    ctx.ui_state.graphics_prefs = from_graphics_prefs(ctx.prefs, ctx.active_startup_gpu_id.clone());
    let _ = ctx
        .evt_tx
        .try_send(RtcViewEvent::StateChanged(Arc::new(ctx.ui_state.clone())));
}

/// Spawns `ratrix-rtc`'s `run_rtc_actor` plus the thin `RtcViewBridge` adapter on `bg_runtime`.
#[allow(clippy::too_many_arguments)]
pub fn start_rtc_host(
    bg_runtime: &tokio::runtime::Runtime,
    store_dir: PathBuf,
    hardware_caps: HardwareCapabilities,
    prefs: PersistedRtcPrefs,
    active_startup_gpu_id: Option<String>,
    matrix_backend: Arc<MatrixSdkBackend>,
    media_cache: Arc<SplitMediaCache>,
    draft_watch_rx: tokio::sync::watch::Receiver<BTreeMap<String, RoomDraft>>,
    tray_watch_rx: tokio::sync::watch::Receiver<bool>,
) -> (RtcViewBridge, UiRtcState, JoinHandle<()>) {
    // P01 T1-1: the libwebrtc runtime encoder probe (CUDA/NVENC/VA-API) is deferred to the first
    // call/screenshare/encoder-settings use; startup only logs the OS hardware probe result.
    let runtime_encoders = LazyRuntimeEncoders::new(Arc::new(probe_livekit_runtime_encoders));

    let gpu_names: Vec<&str> = hardware_caps.gpus.iter().map(|g| g.name.as_str()).collect();
    let encoder_summary: Vec<String> = hardware_caps
        .available_encoders()
        .into_iter()
        .map(|e| format!("{:?}{:?}", e.backend, e.supported_codecs))
        .collect();
    tracing::info!(
        gpus = ?gpu_names,
        encoders = ?encoder_summary,
        "Initialized host hardware capabilities (libwebrtc runtime encoder probe deferred)"
    );

    let (view_bridge, view_endpoints) = create_rtc_view_bridge();

    let (last_vad_threshold_dbfs, last_vad_holdover_ms, last_vad_auto_sensitivity) =
        match prefs.voice_input_mode {
            VoiceInputMode::VoiceActivity {
                threshold_dbfs,
                holdover_ms,
                auto_sensitivity,
            } => (threshold_dbfs, holdover_ms, auto_sensitivity),
            _ => (-42.0, 250, prefs.voice_auto_sensitivity),
        };

    let mut initial_ui_state = UiRtcState {
        voice_profile: from_voice_profile(prefs.voice_profile),
        voice_input_mode: from_voice_input_mode(prefs.voice_input_mode),
        last_vad_threshold_dbfs,
        last_vad_holdover_ms,
        last_vad_auto_sensitivity,
        hardware: from_hardware_caps(&hardware_caps),
        graphics_prefs: from_graphics_prefs(&prefs, active_startup_gpu_id.clone()),
        selected_audio_input: prefs.selected_audio_input.clone(),
        selected_audio_output: prefs.selected_audio_output.clone(),
        noise_suppression_enabled: prefs.noise_suppression_enabled,
        auto_watch_screenshares: prefs.auto_watch_screenshares,
        mic_input_gain: validate_mic_input_gain(prefs.mic_input_gain),
        soundboard_master_volume: validate_soundboard_volume(prefs.soundboard_master_volume)
            .unwrap_or(DEFAULT_SOUNDBOARD_MASTER_VOLUME),
        soundboard_muted_users: prefs.soundboard_muted_users.clone(),
        ..Default::default()
    };
    if let Some(trigger) = prefs
        .ptt_preferred_trigger
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        initial_ui_state.ptt_config.preferred_trigger = trigger.to_owned();
    }

    let seed_state = initial_ui_state.clone();
    let handle = bg_runtime.spawn(run_rtc_host_loop(
        view_endpoints,
        store_dir,
        hardware_caps,
        runtime_encoders,
        prefs,
        active_startup_gpu_id,
        seed_state,
        matrix_backend,
        media_cache,
        draft_watch_rx,
        tray_watch_rx,
    ));

    (view_bridge, initial_ui_state, handle)
}

#[allow(clippy::too_many_arguments)]
async fn run_rtc_host_loop(
    endpoints: RtcViewWorkerEndpoints,
    store_dir: PathBuf,
    mut hardware_caps: HardwareCapabilities,
    mut runtime_encoders: LazyRuntimeEncoders,
    mut prefs: PersistedRtcPrefs,
    active_startup_gpu_id: Option<String>,
    mut ui_state: UiRtcState,
    matrix_backend: Arc<MatrixSdkBackend>,
    media_cache: Arc<SplitMediaCache>,
    mut draft_watch_rx: tokio::sync::watch::Receiver<BTreeMap<String, RoomDraft>>,
    mut tray_watch_rx: tokio::sync::watch::Receiver<bool>,
) {
    let (rtc_bridge, rtc_endpoints) = create_rtc_bridge();
    let selection = Arc::new(StdMutex::new(CaptureSelectionState::default()));
    let screenshare_provider = Arc::new(PlatformScreenshareProvider::new(Arc::clone(&selection)));
    let audio_selection = Arc::new(StdMutex::new(AudioDeviceSelection {
        input_device: prefs.selected_audio_input.clone(),
        output_device: prefs.selected_audio_output.clone(),
        mic_input_gain: validate_mic_input_gain(prefs.mic_input_gain),
        noise_suppression_enabled: prefs.noise_suppression_enabled,
        aec_enabled: prefs.voice_profile.params().echo_cancellation,
        mic_testing_active: false,
    }));
    let soundboard_reverse_tap = SoundboardReverseTap::new();

    // Refresh the hardware-probe audio devices and add live CPAL enumeration without blocking
    // startup.
    refresh_audio_devices(&mut hardware_caps, &mut ui_state).await;
    let _ = endpoints
        .evt_tx
        .try_send(RtcViewEvent::StateChanged(Arc::new(ui_state.clone())));

    let signalling = match MatrixSdkSignalling::new(Arc::clone(&matrix_backend)) {
        Ok(sig) => Arc::new(sig),
        Err(err) => {
            tracing::error!(%err, "Failed initializing MatrixSdkSignalling; RTC host exiting");
            return;
        }
    };
    let jwt_exchanger = match ReqwestJwtExchanger::new() {
        Ok(jwt) => Arc::new(jwt),
        Err(err) => {
            tracing::error!(%err, "Failed initializing ReqwestJwtExchanger; RTC host exiting");
            return;
        }
    };

    let actor_task = tokio::spawn(run_rtc_actor(
        rtc_endpoints,
        signalling,
        jwt_exchanger,
        Arc::new(LiveKitTransport),
        Arc::new(CpalAudioDevice::with_selection(Arc::clone(
            &audio_selection,
        ))),
        Arc::new(StaticHardwareProbe(hardware_caps.clone())),
        RtcActorOptions::<NoopPttBackend, PlatformScreenshareProvider>::with_screenshare(
            screenshare_provider,
        )
        .with_soundboard_reverse_tap(soundboard_reverse_tap.clone()),
    ));

    // Seed actor with persisted VoiceProfile, VoiceInputMode, auto-watch, and soundboard volume/mutes.
    rtc_bridge.send(RtcCommand::SetVoiceProfile(prefs.voice_profile));
    rtc_bridge.send(RtcCommand::SetVoiceInputMode(prefs.voice_input_mode));
    rtc_bridge.send(RtcCommand::SetAutoWatchScreenshares(
        prefs.auto_watch_screenshares,
    ));
    rtc_bridge.send(RtcCommand::SetSoundboardMasterVolume(
        ui_state.soundboard_master_volume,
    ));
    for user_id in &prefs.soundboard_muted_users {
        rtc_bridge.send(RtcCommand::SetParticipantSoundboardMuted {
            user_id: user_id.clone(),
            muted: true,
        });
    }
    if !prefs.participant_volumes.is_empty() {
        rtc_bridge.send(RtcCommand::HydrateParticipantVolumes {
            overrides: prefs.rtc_volume_overrides(),
        });
    }

    let mut ptt_session: Option<GlobalPttSession> = None;
    let mut video_forwarders: HashMap<(String, String), (UiVideoFrameSender, JoinHandle<()>)> =
        HashMap::new();
    let local_preview_enabled = Arc::new(AtomicBool::new(true));
    let mic_meter_detail_active = Arc::new(AtomicBool::new(false));
    let mut local_preview_forwarder: Option<(UiVideoFrameSender, JoinHandle<()>)> = None;
    let mut soundboard_slot = LazySoundboardSlot::<SoundboardPlaybackHandle>::new(
        ui_state.soundboard_master_volume,
        ui_state.deafened,
        prefs.selected_audio_output.clone(),
    )
    .with_reverse_tap(soundboard_reverse_tap);
    let (sb_open_tx, mut sb_open_rx) =
        mpsc::channel::<(u64, Result<SoundboardPlaybackHandle, RtcError>)>(4);
    let mut soundboard_lru =
        DecodedClipLru::new(DECODED_CLIP_LRU_MAX_ENTRIES, DECODED_CLIP_LRU_MAX_BYTES);
    let fetch_semaphore = Arc::new(Semaphore::new(SOUNDBOARD_FETCH_CONCURRENCY));
    let (decoded_tx, mut decoded_rx) = mpsc::channel::<DecodedPlayJob>(16);
    let mut idle_mic_stop_tx: Option<oneshot::Sender<()>> = None;
    let mut idle_mic_task: Option<JoinHandle<()>> = None;
    let idle_mic_loopback_enabled = Arc::new(AtomicBool::new(false));
    let (idle_meter_tx, idle_meter_rx) = flume::bounded::<UiMicMeter>(16);
    let idle_voice_gate = Arc::new(StdMutex::new(VoiceGate::new(prefs.voice_input_mode)));
    let mut last_call_mic_meter = UiMicMeter::default();
    let mut volume_prefs_dirty = false;
    let mut volume_prefs_flush_deadline: Option<tokio::time::Instant> = None;
    let mut draft_watch_closed = false;
    let mut tray_watch_closed = false;

    let mut audio_device_watch_state = AudioDeviceWatchState::from_devices(
        &hardware_caps.audio_inputs,
        &hardware_caps.audio_outputs,
    );
    let mut audio_device_watcher: Option<AudioDeviceWatcherHandle> =
        match start_platform_audio_device_watcher() {
            Ok(handle) => Some(handle),
            Err(err) => {
                tracing::warn!(%err, "Audio device watcher unavailable; relying on manual refresh");
                None
            }
        };
    let audio_device_watch_rx = audio_device_watcher.as_ref().map(|w| w.receiver());

    // The first-run dual-GPU prompt lists encoders immediately, so reconcile up front for it.
    if ratrix_ui::rtc_bridge::should_show_dual_gpu_modal(
        &ui_state.hardware,
        &ui_state.graphics_prefs,
    ) {
        ensure_runtime_encoders_reconciled(
            &mut runtime_encoders,
            RuntimeEncoderReconcileCtx {
                hardware_caps: &mut hardware_caps,
                prefs: &mut prefs,
                ui_state: &mut ui_state,
                store_dir: &store_dir,
                active_startup_gpu_id: &active_startup_gpu_id,
                rtc_bridge: &rtc_bridge,
                evt_tx: &endpoints.evt_tx,
            },
        )
        .await;
    }

    // Capture and app-audio targets are discovered lazily when opening the Encoder Rack,
    // clicking Refresh Sources, or starting/updating a screenshare so Ratrix stays idle on launch.
    loop {
        tokio::select! {
            biased;
            cmd_res = endpoints.cmd_rx.recv_async() => {
                let Ok(cmd) = cmd_res else {
                    if let Ok(true) = draft_watch_rx.has_changed() {
                        let latest = draft_watch_rx.borrow_and_update().clone();
                        if prefs.replace_room_drafts(latest) {
                            volume_prefs_dirty = true;
                        }
                    }
                    if let Ok(true) = tray_watch_rx.has_changed() {
                        let latest = *tray_watch_rx.borrow_and_update();
                        if prefs.minimize_to_tray_on_close != latest {
                            prefs.minimize_to_tray_on_close = latest;
                            prefs.minimize_to_tray_default_on_migrated = true;
                            volume_prefs_dirty = true;
                        }
                    }
                    if volume_prefs_dirty {
                        flush_volume_prefs_blocking(&store_dir, &prefs).await;
                    }
                    rtc_bridge.send(RtcCommand::Shutdown);
                    break;
                };
                if view_command_needs_runtime_encoders(&cmd) {
                    ensure_runtime_encoders_reconciled(
                        &mut runtime_encoders,
                        RuntimeEncoderReconcileCtx {
                            hardware_caps: &mut hardware_caps,
                            prefs: &mut prefs,
                            ui_state: &mut ui_state,
                            store_dir: &store_dir,
                            active_startup_gpu_id: &active_startup_gpu_id,
                            rtc_bridge: &rtc_bridge,
                            evt_tx: &endpoints.evt_tx,
                        },
                    )
                    .await;
                }
                match cmd {
                    RtcViewCommand::ProbeRuntimeEncoders => {}
                    RtcViewCommand::JoinCall { room_id } => {
                        idle_mic_loopback_enabled.store(false, Ordering::Release);
                        ui_state.mic_test_loopback = false;
                        stop_idle_mic_test(&mut idle_mic_stop_tx, &mut idle_mic_task, &endpoints.evt_tx).await;
                        if !ui_state.connection.is_active() {
                            soundboard_slot.reset().await;
                            soundboard_lru.clear();
                            abort_all_video_forwarders(&mut video_forwarders);
                            abort_local_preview_forwarder(
                                &mut local_preview_forwarder,
                                Some(&endpoints.evt_tx),
                            );
                        }
                        if !prefs.participant_volumes.is_empty() {
                            rtc_bridge.send(RtcCommand::HydrateParticipantVolumes {
                                overrides: prefs.rtc_volume_overrides(),
                            });
                        }
                        rtc_bridge.send(RtcCommand::JoinCall { room_id });
                        sync_host_ptt_session(
                            prefs.voice_input_mode,
                            true,
                            &mut ui_state.ptt_config,
                            &mut ptt_session,
                        ).await;
                        let _ = endpoints.evt_tx.try_send(RtcViewEvent::StateChanged(Arc::new(ui_state.clone())));
                    }
                    RtcViewCommand::ForceJoinCall { room_id } => {
                        idle_mic_loopback_enabled.store(false, Ordering::Release);
                        ui_state.mic_test_loopback = false;
                        stop_idle_mic_test(&mut idle_mic_stop_tx, &mut idle_mic_task, &endpoints.evt_tx).await;
                        if !ui_state.connection.is_active() {
                            soundboard_slot.reset().await;
                            soundboard_lru.clear();
                            abort_all_video_forwarders(&mut video_forwarders);
                            abort_local_preview_forwarder(
                                &mut local_preview_forwarder,
                                Some(&endpoints.evt_tx),
                            );
                        }
                        if !prefs.participant_volumes.is_empty() {
                            rtc_bridge.send(RtcCommand::HydrateParticipantVolumes {
                                overrides: prefs.rtc_volume_overrides(),
                            });
                        }
                        rtc_bridge.send(RtcCommand::ForceJoinCall { room_id });
                        sync_host_ptt_session(
                            prefs.voice_input_mode,
                            true,
                            &mut ui_state.ptt_config,
                            &mut ptt_session,
                        ).await;
                        let _ = endpoints.evt_tx.try_send(RtcViewEvent::StateChanged(Arc::new(ui_state.clone())));
                    }
                    RtcViewCommand::CancelTakeoverPrompt => {
                        ui_state.pending_takeover_prompt = None;
                        rtc_bridge.send(RtcCommand::CancelTakeoverPrompt);
                        let _ = endpoints.evt_tx.try_send(RtcViewEvent::StateChanged(Arc::new(ui_state.clone())));
                    }
                    RtcViewCommand::DismissCallNotice => {
                        ui_state.call_notice = None;
                        rtc_bridge.send(RtcCommand::DismissCallNotice);
                        let _ = endpoints.evt_tx.try_send(RtcViewEvent::StateChanged(Arc::new(ui_state.clone())));
                    }
                    RtcViewCommand::LeaveCall => {
                        if volume_prefs_dirty {
                            flush_volume_prefs_blocking(&store_dir, &prefs).await;
                            volume_prefs_dirty = false;
                            volume_prefs_flush_deadline = None;
                        }
                        clear_portal_restore_token(&selection);
                        soundboard_slot.reset().await;
                        soundboard_lru.clear();
                        abort_all_video_forwarders(&mut video_forwarders);
                        abort_local_preview_forwarder(
                            &mut local_preview_forwarder,
                            Some(&endpoints.evt_tx),
                        );
                        rtc_bridge.send(RtcCommand::LeaveCall);
                        if !last_call_mic_meter.testing_idle_mic {
                            stop_host_ptt(&mut ptt_session, &mut ui_state.ptt_config).await;
                        }
                    }
                    RtcViewCommand::SetMicMuted(muted) => {
                        rtc_bridge.send(RtcCommand::SetMicMuted(muted));
                    }
                    RtcViewCommand::SetDeafened(deafened) => {
                        ui_state.deafened = deafened;
                        soundboard_slot.set_deafened(deafened);
                        rtc_bridge.send(RtcCommand::SetDeafened(deafened));
                    }
                    RtcViewCommand::SetVoiceProfile(profile) => {
                        let core_profile = to_voice_profile(profile);
                        prefs.voice_profile = core_profile;
                        prefs.voice_profile_balanced_default_migrated = true;
                        sync_audio_selection_voice_profile(&audio_selection, core_profile);
                        if let Err(err) = save_rtc_prefs(&store_dir, &prefs) {
                            tracing::warn!(%err, "Failed persisting voice_profile");
                        }
                        ui_state.voice_profile = profile;
                        rtc_bridge.send(RtcCommand::SetVoiceProfile(core_profile));
                        let _ = endpoints.evt_tx.try_send(RtcViewEvent::StateChanged(Arc::new(ui_state.clone())));
                    }
                    RtcViewCommand::SetVoiceInputMode(mode) => {
                        let core_mode = to_voice_input_mode(mode);
                        if let Err(err) = core_mode.validate() {
                            let _ = endpoints.evt_tx.try_send(RtcViewEvent::ErrorOccurred {
                                scope: "voice_input_mode".to_owned(),
                                message: err.to_string(),
                            });
                            continue;
                        }
                        prefs.voice_input_mode = core_mode;
                        if let UiVoiceInputMode::VoiceActivity {
                            threshold_dbfs,
                            holdover_ms,
                            auto_sensitivity,
                        } = mode
                        {
                            prefs.voice_auto_sensitivity = auto_sensitivity;
                            ui_state.last_vad_threshold_dbfs = threshold_dbfs;
                            ui_state.last_vad_holdover_ms = holdover_ms;
                            ui_state.last_vad_auto_sensitivity = auto_sensitivity;
                        }
                        lock_unpoisoned(&idle_voice_gate).set_mode(core_mode);
                        volume_prefs_dirty = true;
                        volume_prefs_flush_deadline = Some(
                            tokio::time::Instant::now()
                                + std::time::Duration::from_millis(VOLUME_PREFS_DEBOUNCE_MS),
                        );
                        ui_state.voice_input_mode = mode;
                        rtc_bridge.send(RtcCommand::SetVoiceInputMode(core_mode));
                        sync_host_ptt_session(
                            core_mode,
                            ui_state.connection.is_active() || idle_mic_task.is_some(),
                            &mut ui_state.ptt_config,
                            &mut ptt_session,
                        ).await;
                        let _ = endpoints.evt_tx.try_send(RtcViewEvent::StateChanged(Arc::new(ui_state.clone())));
                    }
                    RtcViewCommand::SetPttShortcut(trigger) => {
                        let trimmed = trigger.trim().to_owned();
                        prefs.ptt_preferred_trigger = if trimmed.is_empty() {
                            None
                        } else {
                            Some(trimmed.clone())
                        };
                        if let Err(err) = save_rtc_prefs(&store_dir, &prefs) {
                            tracing::warn!(%err, "Failed persisting ptt_preferred_trigger");
                        }
                        if !trimmed.is_empty() {
                            ui_state.ptt_config.preferred_trigger = trimmed;
                        }
                        // Force re-bind if PTT session is currently active or user wants to verify binding now.
                        stop_host_ptt(&mut ptt_session, &mut ui_state.ptt_config).await;
                        sync_host_ptt_session(
                            prefs.voice_input_mode,
                            ui_state.connection.is_active() || idle_mic_task.is_some(),
                            &mut ui_state.ptt_config,
                            &mut ptt_session,
                        ).await;
                        let _ = endpoints.evt_tx.try_send(RtcViewEvent::StateChanged(Arc::new(ui_state.clone())));
                    }
                    RtcViewCommand::SetPttPressed(pressed) => {
                        lock_unpoisoned(&idle_voice_gate).set_ptt_pressed(pressed, now_ms());
                        rtc_bridge.send(RtcCommand::SetPttPressed(pressed));
                    }
                    RtcViewCommand::SetIdleMicTest(enable) => {
                        if ui_state.connection.is_active() {
                            if !enable {
                                idle_mic_loopback_enabled.store(false, Ordering::Release);
                                ui_state.mic_test_loopback = false;
                            }
                            rtc_bridge.send(RtcCommand::SetMicTestingState {
                                active: enable,
                                loopback: enable && ui_state.mic_test_loopback,
                            });
                            let _ = endpoints.evt_tx.try_send(RtcViewEvent::StateChanged(Arc::new(ui_state.clone())));
                        } else if enable && idle_mic_task.is_none() {
                            match start_idle_mic_test(
                                Arc::clone(&audio_selection),
                                Arc::clone(&idle_voice_gate),
                                Arc::clone(&idle_mic_loopback_enabled),
                                idle_meter_tx.clone(),
                                endpoints.evt_tx.clone(),
                            ).await {
                                Ok((stop_tx, task)) => {
                                    idle_mic_stop_tx = Some(stop_tx);
                                    idle_mic_task = Some(task);
                                    sync_host_ptt_session(
                                        prefs.voice_input_mode,
                                        true,
                                        &mut ui_state.ptt_config,
                                        &mut ptt_session,
                                    ).await;
                                }
                                Err(err) => {
                                    let _ = endpoints.evt_tx.try_send(RtcViewEvent::ErrorOccurred {
                                        scope: "mic_test".to_owned(),
                                        message: err,
                                    });
                                }
                            }
                        } else if !enable {
                            idle_mic_loopback_enabled.store(false, Ordering::Release);
                            ui_state.mic_test_loopback = false;
                            stop_idle_mic_test(&mut idle_mic_stop_tx, &mut idle_mic_task, &endpoints.evt_tx).await;
                            if !ui_state.connection.is_active() {
                                stop_host_ptt(&mut ptt_session, &mut ui_state.ptt_config).await;
                            }
                            let _ = endpoints.evt_tx.try_send(RtcViewEvent::StateChanged(Arc::new(ui_state.clone())));
                        }
                    }
                    RtcViewCommand::SetMicTestLoopback(enabled) => {
                        ui_state.mic_test_loopback = enabled;
                        idle_mic_loopback_enabled.store(enabled, Ordering::Release);
                        if ui_state.connection.is_active() && ui_state.local_testing_mic {
                            rtc_bridge.send(RtcCommand::SetMicTestingState {
                                active: true,
                                loopback: enabled,
                            });
                        }
                        let _ = endpoints.evt_tx.try_send(RtcViewEvent::StateChanged(Arc::new(ui_state.clone())));
                    }
                    RtcViewCommand::SetMicMeterStreaming(enabled) => {
                        mic_meter_detail_active.store(enabled, Ordering::Release);
                        rtc_bridge.send(RtcCommand::SetMicMeterStreaming(enabled));
                    }
                    RtcViewCommand::SetAudioInputDevice(device_name) => {
                        let normalized = device_name
                            .map(|s| s.trim().to_owned())
                            .filter(|s| !s.is_empty());
                        prefs.selected_audio_input = normalized.clone();
                        lock_unpoisoned(&audio_selection).input_device = normalized.clone();
                        ui_state.selected_audio_input = normalized.clone();
                        audio_device_watch_state.note_explicit_selection(AudioDeviceDirection::Input);
                        if let Err(err) = save_rtc_prefs(&store_dir, &prefs) {
                            tracing::warn!(%err, "Failed persisting selected_audio_input");
                        }
                        rtc_bridge.send(RtcCommand::SetAudioInputDevice(normalized));
                        if idle_mic_task.is_some() {
                            stop_idle_mic_test(&mut idle_mic_stop_tx, &mut idle_mic_task, &endpoints.evt_tx).await;
                            match start_idle_mic_test(
                                Arc::clone(&audio_selection),
                                Arc::clone(&idle_voice_gate),
                                Arc::clone(&idle_mic_loopback_enabled),
                                idle_meter_tx.clone(),
                                endpoints.evt_tx.clone(),
                            ).await {
                                Ok((stop_tx, task)) => {
                                    idle_mic_stop_tx = Some(stop_tx);
                                    idle_mic_task = Some(task);
                                }
                                Err(err) => {
                                    let _ = endpoints.evt_tx.try_send(RtcViewEvent::ErrorOccurred {
                                        scope: "mic_test".to_owned(),
                                        message: err,
                                    });
                                }
                            }
                        }
                        let _ = endpoints.evt_tx.try_send(RtcViewEvent::StateChanged(Arc::new(ui_state.clone())));
                    }
                    RtcViewCommand::SetAudioOutputDevice(device_name) => {
                        let normalized = device_name
                            .map(|s| s.trim().to_owned())
                            .filter(|s| !s.is_empty());
                        prefs.selected_audio_output = normalized.clone();
                        lock_unpoisoned(&audio_selection).output_device = normalized.clone();
                        ui_state.selected_audio_output = normalized.clone();
                        audio_device_watch_state.note_explicit_selection(AudioDeviceDirection::Output);
                        if let Err(err) = save_rtc_prefs(&store_dir, &prefs) {
                            tracing::warn!(%err, "Failed persisting selected_audio_output");
                        }
                        rtc_bridge.send(RtcCommand::SetAudioOutputDevice(normalized.clone()));
                        if soundboard_slot.update_output_device(normalized).await {
                            spawn_soundboard_open(&mut soundboard_slot, &sb_open_tx);
                        }
                        let _ = endpoints.evt_tx.try_send(RtcViewEvent::StateChanged(Arc::new(ui_state.clone())));
                    }
                    RtcViewCommand::SetNoiseSuppressionEnabled(enabled) => {
                        prefs.noise_suppression_enabled = enabled;
                        prefs.noise_suppression_default_on_migrated = true;
                        lock_unpoisoned(&audio_selection).noise_suppression_enabled = enabled;
                        ui_state.noise_suppression_enabled = enabled;
                        if let Err(err) = save_rtc_prefs(&store_dir, &prefs) {
                            tracing::warn!(%err, "Failed persisting noise_suppression_enabled");
                        }
                        let _ = endpoints.evt_tx.try_send(RtcViewEvent::StateChanged(Arc::new(ui_state.clone())));
                    }
                    RtcViewCommand::SetAutoWatchScreenshares(enabled) => {
                        let changed = prefs.auto_watch_screenshares != enabled;
                        prefs.auto_watch_screenshares = enabled;
                        ui_state.auto_watch_screenshares = enabled;
                        if changed {
                            tracing::info!(enabled, "RTC auto_watch_screenshares updated");
                        }
                        if let Err(err) = save_rtc_prefs(&store_dir, &prefs) {
                            tracing::warn!(%err, "Failed persisting auto_watch_screenshares");
                        }
                        rtc_bridge.send(RtcCommand::SetAutoWatchScreenshares(enabled));
                        let _ = endpoints.evt_tx.try_send(RtcViewEvent::StateChanged(Arc::new(ui_state.clone())));
                    }
                    RtcViewCommand::SetMicInputGain(gain) => {
                        let clamped = validate_mic_input_gain(gain);
                        prefs.mic_input_gain = clamped;
                        lock_unpoisoned(&audio_selection).mic_input_gain = clamped;
                        ui_state.mic_input_gain = clamped;
                        if let Err(err) = save_rtc_prefs(&store_dir, &prefs) {
                            tracing::warn!(%err, "Failed persisting mic_input_gain");
                        }
                        let _ = endpoints.evt_tx.try_send(RtcViewEvent::StateChanged(Arc::new(ui_state.clone())));
                    }
                    RtcViewCommand::RefreshAudioDevices => {
                        refresh_audio_devices(&mut hardware_caps, &mut ui_state).await;
                        let _ = endpoints.evt_tx.try_send(RtcViewEvent::StateChanged(Arc::new(ui_state.clone())));
                    }
                    RtcViewCommand::ResetAudioDefaults => {
                        prefs.reset_audio_defaults();
                        volume_prefs_dirty = false;
                        volume_prefs_flush_deadline = None;
                        flush_volume_prefs_blocking(&store_dir, &prefs).await;
                        {
                            let mut sel = lock_unpoisoned(&audio_selection);
                            sel.input_device = None;
                            sel.output_device = None;
                            sel.mic_input_gain = DEFAULT_MIC_INPUT_GAIN;
                            sel.noise_suppression_enabled = true;
                            sel.aec_enabled = prefs.voice_profile.params().echo_cancellation;
                        }
                        lock_unpoisoned(&idle_voice_gate).set_mode(prefs.voice_input_mode);
                        ui_state.selected_audio_input = None;
                        ui_state.selected_audio_output = None;
                        ui_state.mic_input_gain = DEFAULT_MIC_INPUT_GAIN;
                        ui_state.noise_suppression_enabled = true;
                        audio_device_watch_state.note_explicit_selection(AudioDeviceDirection::Input);
                        audio_device_watch_state.note_explicit_selection(AudioDeviceDirection::Output);
                        ui_state.voice_profile = from_voice_profile(prefs.voice_profile);
                        ui_state.voice_input_mode = from_voice_input_mode(prefs.voice_input_mode);
                        ui_state.last_vad_threshold_dbfs = -42.0;
                        ui_state.last_vad_holdover_ms = 250;
                        ui_state.last_vad_auto_sensitivity = true;
                        ui_state.ptt_config = UiPttConfig::default();
                        ui_state.soundboard_master_volume = prefs.soundboard_master_volume;

                        soundboard_slot.set_master_volume(prefs.soundboard_master_volume);
                        if soundboard_slot.update_output_device(None).await {
                            spawn_soundboard_open(&mut soundboard_slot, &sb_open_tx);
                        }
                        stop_host_ptt(&mut ptt_session, &mut ui_state.ptt_config).await;

                        if idle_mic_task.is_some() {
                            stop_idle_mic_test(&mut idle_mic_stop_tx, &mut idle_mic_task, &endpoints.evt_tx).await;
                            match start_idle_mic_test(
                                Arc::clone(&audio_selection),
                                Arc::clone(&idle_voice_gate),
                                Arc::clone(&idle_mic_loopback_enabled),
                                idle_meter_tx.clone(),
                                endpoints.evt_tx.clone(),
                            ).await {
                                Ok((stop_tx, task)) => {
                                    idle_mic_stop_tx = Some(stop_tx);
                                    idle_mic_task = Some(task);
                                }
                                Err(err) => {
                                    let _ = endpoints.evt_tx.try_send(RtcViewEvent::ErrorOccurred {
                                        scope: "mic_test".to_owned(),
                                        message: err,
                                    });
                                }
                            }
                        }

                        rtc_bridge.send(RtcCommand::SetVoiceProfile(prefs.voice_profile));
                        rtc_bridge.send(RtcCommand::SetVoiceInputMode(prefs.voice_input_mode));
                        rtc_bridge.send(RtcCommand::SetSoundboardMasterVolume(prefs.soundboard_master_volume));
                        rtc_bridge.send(RtcCommand::SetAudioInputDevice(None));
                        rtc_bridge.send(RtcCommand::SetAudioOutputDevice(None));
                        let _ = endpoints.evt_tx.try_send(RtcViewEvent::StateChanged(Arc::new(ui_state.clone())));
                    }
                    RtcViewCommand::RefreshCaptureTargets => {
                        refresh_targets(&selection, &mut ui_state).await;
                        let _ = endpoints.evt_tx.try_send(RtcViewEvent::StateChanged(Arc::new(ui_state.clone())));
                    }
                    RtcViewCommand::StartScreenshare(cfg) => {
                        if needs_lazy_target_discovery(&selection) {
                            refresh_targets(&selection, &mut ui_state).await;
                            let _ = endpoints.evt_tx.try_send(RtcViewEvent::StateChanged(Arc::new(ui_state.clone())));
                        }
                        clear_portal_restore_token(&selection);
                        apply_selection_from_config(&selection, &cfg);
                        rtc_bridge.send(RtcCommand::StartScreenshare(to_screenshare_config(&cfg)));
                    }
                    RtcViewCommand::UpdateScreenshare(cfg) => {
                        if needs_lazy_target_discovery(&selection) {
                            refresh_targets(&selection, &mut ui_state).await;
                            let _ = endpoints.evt_tx.try_send(RtcViewEvent::StateChanged(Arc::new(ui_state.clone())));
                        }
                        let same_capture_target = lock_unpoisoned(&selection).capture_target_id
                            == cfg.selected_capture_target_id;
                        apply_selection_from_config(&selection, &cfg);
                        lock_unpoisoned(&selection).reuse_restore_token_once = same_capture_target;
                        rtc_bridge.send(RtcCommand::UpdateScreenshare(to_screenshare_config(&cfg)));
                    }
                    RtcViewCommand::StopScreenshare => {
                        tracing::info!("RTC host dispatching StopScreenshare");
                        clear_portal_restore_token(&selection);
                        abort_local_preview_forwarder(
                            &mut local_preview_forwarder,
                            Some(&endpoints.evt_tx),
                        );
                        rtc_bridge.send(RtcCommand::StopScreenshare);
                    }
                    RtcViewCommand::SetScreenshareAudioEnabled { enabled } => {
                        rtc_bridge.send(RtcCommand::SetScreenshareAudioEnabled { enabled });
                    }
                    RtcViewCommand::SetLocalScreensharePreviewEnabled(enabled) => {
                        local_preview_enabled.store(enabled, Ordering::Release);
                        if !enabled {
                            if let Some((tx, _)) = local_preview_forwarder.as_ref() {
                                tx.clear_pending();
                            }
                        }
                        rtc_bridge.send(RtcCommand::SetLocalScreensharePreviewEnabled(enabled));
                    }
                    RtcViewCommand::SetRemoteScreenshareWatching {
                        participant_id,
                        video_track_id,
                        subscribed,
                    } => {
                        rtc_bridge.send(RtcCommand::SetRemoteScreenshareWatching {
                            participant_id,
                            video_track_id,
                            subscribed,
                        });
                    }
                    RtcViewCommand::UpdateRemoteVideoViewport {
                        participant_id,
                        track_id,
                        visible,
                        width,
                        height,
                    } => {
                        rtc_bridge.send(RtcCommand::UpdateRemoteVideoViewport {
                            participant_id,
                            track_id,
                            visible,
                            width,
                            height,
                        });
                    }
                    RtcViewCommand::SetParticipantVoiceVolume { participant_id, volume } => {
                        handle_participant_stream_volume(
                            &participant_id,
                            AudioTrackRole::Voice,
                            volume,
                            &ui_state,
                            &mut prefs,
                            &rtc_bridge,
                            &mut volume_prefs_dirty,
                            &mut volume_prefs_flush_deadline,
                        );
                    }
                    RtcViewCommand::SetParticipantVoiceMuted { participant_id, muted } => {
                        handle_participant_stream_muted(
                            &participant_id,
                            AudioTrackRole::Voice,
                            muted,
                            &ui_state,
                            &mut prefs,
                            &rtc_bridge,
                            &mut volume_prefs_dirty,
                            &mut volume_prefs_flush_deadline,
                        );
                    }
                    RtcViewCommand::SetParticipantStreamVolume { participant_id, volume } => {
                        handle_participant_stream_volume(
                            &participant_id,
                            AudioTrackRole::ScreenShareAudio,
                            volume,
                            &ui_state,
                            &mut prefs,
                            &rtc_bridge,
                            &mut volume_prefs_dirty,
                            &mut volume_prefs_flush_deadline,
                        );
                    }
                    RtcViewCommand::SetParticipantStreamMuted { participant_id, muted } => {
                        handle_participant_stream_muted(
                            &participant_id,
                            AudioTrackRole::ScreenShareAudio,
                            muted,
                            &ui_state,
                            &mut prefs,
                            &rtc_bridge,
                            &mut volume_prefs_dirty,
                            &mut volume_prefs_flush_deadline,
                        );
                    }
                    RtcViewCommand::SetParticipantAudioGain { participant_id, stream, gain } => {
                        handle_participant_stream_volume(
                            &participant_id,
                            to_audio_track_role(stream),
                            gain,
                            &ui_state,
                            &mut prefs,
                            &rtc_bridge,
                            &mut volume_prefs_dirty,
                            &mut volume_prefs_flush_deadline,
                        );
                    }
                    RtcViewCommand::SetParticipantAudioMuted { participant_id, stream, muted } => {
                        handle_participant_stream_muted(
                            &participant_id,
                            to_audio_track_role(stream),
                            muted,
                            &ui_state,
                            &mut prefs,
                            &rtc_bridge,
                            &mut volume_prefs_dirty,
                            &mut volume_prefs_flush_deadline,
                        );
                    }
                    RtcViewCommand::ResetParticipantVolumes { participant_id } => {
                        let vol_key = resolve_host_volume_key(&ui_state, &participant_id);
                        if prefs.reset_participant_volumes(vol_key) {
                            volume_prefs_dirty = true;
                            volume_prefs_flush_deadline = Some(
                                tokio::time::Instant::now()
                                    + std::time::Duration::from_millis(VOLUME_PREFS_DEBOUNCE_MS),
                            );
                        }
                        rtc_bridge.send(RtcCommand::ResetParticipantVolumes { participant_id });
                    }
                    RtcViewCommand::PlaySoundboardClip { url, shortcode } => {
                        rtc_bridge.send(RtcCommand::PlaySoundboardClip { url, shortcode });
                    }
                    RtcViewCommand::SetSoundboardMasterVolume(volume) => {
                        let clamped = validate_soundboard_volume(volume)
                            .unwrap_or(DEFAULT_SOUNDBOARD_MASTER_VOLUME);
                        prefs.soundboard_master_volume = clamped;
                        volume_prefs_dirty = true;
                        volume_prefs_flush_deadline = Some(
                            tokio::time::Instant::now()
                                + std::time::Duration::from_millis(VOLUME_PREFS_DEBOUNCE_MS),
                        );
                        ui_state.soundboard_master_volume = clamped;
                        soundboard_slot.set_master_volume(clamped);
                        rtc_bridge.send(RtcCommand::SetSoundboardMasterVolume(clamped));
                        let _ = endpoints.evt_tx.try_send(RtcViewEvent::StateChanged(Arc::new(ui_state.clone())));
                    }
                    RtcViewCommand::SetParticipantSoundboardMuted { user_id, muted } => {
                        if muted {
                            prefs.soundboard_muted_users.insert(user_id.clone());
                        } else {
                            prefs.soundboard_muted_users.remove(&user_id);
                        }
                        if let Err(err) = save_rtc_prefs(&store_dir, &prefs) {
                            tracing::warn!(%err, "Failed persisting soundboard_muted_users");
                        }
                        ui_state.soundboard_muted_users = prefs.soundboard_muted_users.clone();
                        for p in ui_state.participants.values_mut() {
                            if p.user_id == user_id {
                                p.audio.soundboard_muted = muted;
                            }
                        }
                        if muted {
                            let mut keys = vec![sender_audio_key(&user_id, "")];
                            for (pid, p) in &ui_state.participants {
                                if p.user_id == user_id {
                                    keys.push(sender_audio_key(&user_id, pid));
                                }
                            }
                            soundboard_slot.mute_sender(&user_id, &keys);
                        }
                        rtc_bridge.send(RtcCommand::SetParticipantSoundboardMuted { user_id, muted });
                        let _ = endpoints.evt_tx.try_send(RtcViewEvent::StateChanged(Arc::new(ui_state.clone())));
                    }
                    RtcViewCommand::StopAllSoundboard => {
                        soundboard_slot.stop_all();
                    }
                    RtcViewCommand::SaveGraphicsPreferences {
                        ui_gpu_id,
                        ui_gpu_device_id,
                        default_encoder,
                        mark_prompt_completed,
                    } => {
                        let resolved_gpu = ui_gpu_id
                            .as_deref()
                            .and_then(|id| hardware_caps.gpus.iter().find(|g| g.id == id));
                        prefs.selected_ui_gpu_id = ui_gpu_id;
                        prefs.selected_ui_gpu_device_id =
                            resolved_gpu.map(|g| g.device_id).or(ui_gpu_device_id);
                        prefs.selected_ui_gpu_class = resolved_gpu.map(|g| g.class);
                        if mark_prompt_completed {
                            prefs.gpu_prompt_completed = true;
                        }
                        prefs.default_encoder_backend = default_encoder.map(to_encoder_backend);
                        if let Err(err) = save_rtc_prefs(&store_dir, &prefs) {
                            let _ = endpoints.evt_tx.try_send(RtcViewEvent::ErrorOccurred {
                                scope: "graphics_prefs".to_owned(),
                                message: err,
                            });
                        } else {
                            persist_os_gpu_preference_on_save(prefs.selected_ui_gpu_class);
                            ui_state.graphics_prefs = from_graphics_prefs(&prefs, active_startup_gpu_id.clone());
                            let _ = endpoints.evt_tx.try_send(RtcViewEvent::StateChanged(Arc::new(ui_state.clone())));
                        }
                    }
                    RtcViewCommand::DismissError => {
                        ui_state.last_error = None;
                        rtc_bridge.send(RtcCommand::DismissError);
                        let _ = endpoints.evt_tx.try_send(RtcViewEvent::StateChanged(Arc::new(ui_state.clone())));
                    }
                    RtcViewCommand::Shutdown => {
                        if let Ok(true) = draft_watch_rx.has_changed() {
                            let latest = draft_watch_rx.borrow_and_update().clone();
                            if prefs.replace_room_drafts(latest) {
                                volume_prefs_dirty = true;
                            }
                        }
                        if let Ok(true) = tray_watch_rx.has_changed() {
                            let latest = *tray_watch_rx.borrow_and_update();
                            if prefs.minimize_to_tray_on_close != latest {
                                prefs.minimize_to_tray_on_close = latest;
                                prefs.minimize_to_tray_default_on_migrated = true;
                                volume_prefs_dirty = true;
                            }
                        }
                        if volume_prefs_dirty {
                            flush_volume_prefs_blocking(&store_dir, &prefs).await;
                        }
                        soundboard_slot.reset().await;
                        soundboard_lru.clear();
                        if let Some(mut watcher) = audio_device_watcher.take() {
                            watcher.stop();
                        }
                        stop_idle_mic_test(&mut idle_mic_stop_tx, &mut idle_mic_task, &endpoints.evt_tx).await;
                        stop_host_ptt(&mut ptt_session, &mut ui_state.ptt_config).await;
                        abort_all_video_forwarders(&mut video_forwarders);
                        abort_local_preview_forwarder(&mut local_preview_forwarder, None);
                        rtc_bridge.send(RtcCommand::Shutdown);
                        break;
                    }
                }
            }
            rtc_ev_res = rtc_bridge.evt_rx.recv_async() => {
                let Ok(rtc_ev) = rtc_ev_res else {
                    break;
                };
                match rtc_ev {
                    RtcEvent::StateChanged(core_state) => {
                        let was_active = ui_state.connection.is_active();
                        let was_connected =
                            matches!(ui_state.connection, UiCallConnectionState::Connected);
                        merge_core_rtc_state(
                            &mut ui_state,
                            &core_state,
                            &hardware_caps,
                            &prefs,
                            &active_startup_gpu_id,
                        );
                        let is_connected =
                            matches!(ui_state.connection, UiCallConnectionState::Connected);
                        if is_connected && !was_connected {
                            sync_host_ptt_session(
                                prefs.voice_input_mode,
                                true,
                                &mut ui_state.ptt_config,
                                &mut ptt_session,
                            )
                            .await;
                        }

                        // SoundboardPlaybackHandle stays unopened until the first clip plays.
                        // Keep latest deafened/volume state synced even while Unopened.
                        soundboard_slot.set_deafened(ui_state.deafened);
                        soundboard_slot.set_master_volume(ui_state.soundboard_master_volume);
                        if (was_connected && !is_connected) || !ui_state.connection.is_active() {
                            soundboard_slot.reset().await;
                        }

                        if was_active && !ui_state.connection.is_active() {
                            idle_mic_loopback_enabled.store(false, Ordering::Release);
                            ui_state.mic_test_loopback = false;
                            ui_state.local_testing_mic = false;
                            soundboard_lru.clear();
                            abort_all_video_forwarders(&mut video_forwarders);
                            abort_local_preview_forwarder(
                                &mut local_preview_forwarder,
                                Some(&endpoints.evt_tx),
                            );
                            if idle_mic_task.is_none() {
                                stop_host_ptt(&mut ptt_session, &mut ui_state.ptt_config).await;
                            }
                        } else if ui_state.active_screenshare.is_none() {
                            clear_portal_restore_token(&selection);
                            if local_preview_forwarder.is_some() {
                                abort_local_preview_forwarder(
                                    &mut local_preview_forwarder,
                                    Some(&endpoints.evt_tx),
                                );
                            }
                        }
                        let _ = endpoints.evt_tx.send_async(RtcViewEvent::StateChanged(Arc::new(ui_state.clone()))).await;
                    }
                    RtcEvent::TelemetryTick(t) => {
                        let ui_t = from_call_telemetry(&t);
                        ui_state.telemetry = ui_t.clone();
                        let _ = endpoints.evt_tx.try_send(RtcViewEvent::TelemetryTick(ui_t));
                    }
                    RtcEvent::MicLevelUpdated { level, gate_open } => {
                        last_call_mic_meter = UiMicMeter {
                            rms_dbfs: level.rms_dbfs,
                            peak_dbfs: level.peak_dbfs,
                            gate_open,
                            testing_idle_mic: false,
                        };
                        let _ = endpoints.evt_tx.try_send(RtcViewEvent::MicLevelUpdated(last_call_mic_meter));
                    }
                    RtcEvent::RemoteVideoTrackAttached {
                        participant_id,
                        track_id,
                        frames,
                    } => {
                        let key = (participant_id.clone(), track_id.clone());
                        if let Some((old_tx, old_task)) = video_forwarders.remove(&key) {
                            stop_video_forwarder(old_tx, old_task);
                        }
                        let (ui_tx, ui_rx) = create_ui_video_slot();
                        let fwd_tx = ui_tx.clone();
                        let log_pid = participant_id.clone();
                        let log_tid = track_id.clone();
                        let fwd_task = tokio::spawn(async move {
                            let mut dropped_invalid: u64 = 0;
                            while let Some(raw) = frames.recv().await {
                                let latest = match frames.recv_latest() {
                                    Ok(newer) => newer,
                                    Err(_) => raw,
                                };
                                if let Some(ui_frame) = convert_raw_video_frame(latest) {
                                    if fwd_tx.send_latest(ui_frame).is_err() {
                                        break;
                                    }
                                } else {
                                    dropped_invalid = dropped_invalid.saturating_add(1);
                                    if dropped_invalid == 1 || dropped_invalid.is_multiple_of(60) {
                                        tracing::debug!(
                                            participant_id = %log_pid,
                                            track_id = %log_tid,
                                            dropped_invalid,
                                            "Dropped remote video frame during UI bridge conversion"
                                        );
                                    }
                                }
                            }
                            fwd_tx.close();
                        });
                        video_forwarders.insert(key, (ui_tx, fwd_task));
                        let _ = endpoints.evt_tx.send_async(RtcViewEvent::RemoteVideoTrackAttached {
                            participant_id,
                            track_id,
                            frames: ui_rx,
                        }).await;
                    }
                    RtcEvent::RemoteVideoTrackDetached {
                        participant_id,
                        track_id,
                    } => {
                        let key = (participant_id.clone(), track_id.clone());
                        if let Some((old_tx, old_task)) = video_forwarders.remove(&key) {
                            stop_video_forwarder(old_tx, old_task);
                        }
                        let _ = endpoints.evt_tx.send_async(RtcViewEvent::RemoteVideoTrackDetached {
                            participant_id,
                            track_id,
                        }).await;
                    }
                    RtcEvent::LocalScreensharePreviewAttached { frames } => {
                        abort_local_preview_forwarder(&mut local_preview_forwarder, None);
                        let (ui_tx, ui_rx) = create_ui_video_slot();
                        let fwd_tx = ui_tx.clone();
                        let gate = Arc::clone(&local_preview_enabled);
                        let preview_pool = LocalPreviewBufferPool::new();
                        let fwd_task = tokio::spawn(async move {
                            while let Some(raw) = frames.recv().await {
                                if !gate.load(Ordering::Acquire) {
                                    continue;
                                }
                                let latest = match frames.recv_latest() {
                                    Ok(newer) => newer,
                                    Err(_) => raw,
                                };
                                if let Some(ui_frame) =
                                    convert_local_preview_frame_shared_with_pool(
                                        &latest,
                                        Some(&preview_pool),
                                    )
                                {
                                    if fwd_tx.send_latest(ui_frame).is_err() {
                                        break;
                                    }
                                }
                            }
                            fwd_tx.close();
                        });
                        local_preview_forwarder = Some((ui_tx, fwd_task));
                        let _ = endpoints
                            .evt_tx
                            .send_async(RtcViewEvent::LocalScreensharePreviewAttached {
                                frames: ui_rx,
                            })
                            .await;
                    }
                    RtcEvent::LocalScreensharePreviewDetached => {
                        clear_portal_restore_token(&selection);
                        abort_local_preview_forwarder(&mut local_preview_forwarder, None);
                        let _ = endpoints
                            .evt_tx
                            .send_async(RtcViewEvent::LocalScreensharePreviewDetached)
                            .await;
                    }
                    RtcEvent::SoundboardPlayReceived {
                        sender_participant_id,
                        sender_user_id,
                        url,
                        shortcode,
                        is_local,
                    } => {
                        if !matches!(ui_state.connection, UiCallConnectionState::Connected) {
                            continue;
                        }
                        if !is_local && ui_state.soundboard_muted_users.contains(&sender_user_id) {
                            continue;
                        }
                        if let Some(mut dead) = soundboard_slot.reset_if_dead() {
                            tokio::spawn(async move {
                                dead.stop_async().await;
                            });
                            let _ = endpoints.evt_tx.try_send(RtcViewEvent::ErrorOccurred {
                                scope: "soundboard_audio".to_owned(),
                                message: "Soundboard audio output disconnected; reopening on available device.".to_owned(),
                            });
                        }
                        if soundboard_slot.needs_open() {
                            spawn_soundboard_open(&mut soundboard_slot, &sb_open_tx);
                        }
                        if let Some(clip) = soundboard_lru.get(&url) {
                            soundboard_slot.enqueue_or_play(
                                DecodedPlayJob {
                                    url,
                                    shortcode,
                                    sender_participant_id,
                                    sender_user_id,
                                    is_local,
                                    clip,
                                },
                                &endpoints.evt_tx,
                            );
                        } else if let Ok(permit) = Arc::clone(&fetch_semaphore).try_acquire_owned() {
                            let cache = Arc::clone(&media_cache);
                            let backend = Arc::clone(&matrix_backend);
                            let decoded_tx = decoded_tx.clone();
                            let sb_evt_tx = endpoints.evt_tx.clone();
                            tokio::spawn(async move {
                                let _permit = permit;
                                let url_for_fetch = url.clone();
                                match cache
                                    .get_or_fetch_public(&url, || async move {
                                        backend
                                            .download_public_media_capped(
                                                &url_for_fetch,
                                                ratrix_core::MAX_SOUNDBOARD_UPLOAD_BYTES,
                                            )
                                            .await
                                    })
                                    .await
                                {
                                    Ok((blob, _stats)) => {
                                        let data = blob.data;
                                        let mime = blob.mime_type;
                                        let sc_log = shortcode.clone();
                                        match tokio::task::spawn_blocking(move || {
                                            decode_soundboard_audio(&data, Some(mime.as_str()))
                                        })
                                        .await
                                        {
                                            Ok(Ok(clip)) => {
                                                let _ = decoded_tx
                                                    .send(DecodedPlayJob {
                                                        url,
                                                        shortcode,
                                                        sender_participant_id,
                                                        sender_user_id,
                                                        is_local,
                                                        clip: Arc::new(clip),
                                                    })
                                                    .await;
                                            }
                                            Ok(Err(err)) => {
                                                tracing::warn!(
                                                    shortcode = %sc_log,
                                                    %err,
                                                    "Failed decoding soundboard clip"
                                                );
                                                let _ = sb_evt_tx.try_send(RtcViewEvent::ErrorOccurred {
                                                    scope: "soundboard_audio".to_owned(),
                                                    message: format!("Soundboard clip ':{sc_log}:' failed to decode: {err}"),
                                                });
                                            }
                                            Err(err) => {
                                                tracing::warn!(
                                                    shortcode = %sc_log,
                                                    %err,
                                                    "Soundboard decode task panicked"
                                                );
                                                let _ = sb_evt_tx.try_send(RtcViewEvent::ErrorOccurred {
                                                    scope: "soundboard_audio".to_owned(),
                                                    message: format!("Soundboard clip ':{sc_log}:' decode worker failed."),
                                                });
                                            }
                                        }
                                    }
                                    Err(err) => {
                                        tracing::warn!(%url, %err, "Failed fetching public soundboard clip");
                                        let _ = sb_evt_tx.try_send(RtcViewEvent::ErrorOccurred {
                                            scope: "soundboard_audio".to_owned(),
                                            message: format!("Failed fetching soundboard clip ':{shortcode}:': {err}"),
                                        });
                                    }
                                }
                            });
                        } else {
                            tracing::debug!(%shortcode, "Dropped soundboard fetch (concurrency limit reached)");
                        }
                    }
                    RtcEvent::SoundboardPacketRejected {
                        sender_participant_id,
                        reason,
                    } => {
                        tracing::warn!(
                            sender = ?sender_participant_id,
                            %reason,
                            "Rejected incoming soundboard packet"
                        );
                    }
                    RtcEvent::CallNotice { room_id, message } => {
                        ui_state.call_notice = Some(message.clone());
                        let _ = endpoints
                            .evt_tx
                            .try_send(RtcViewEvent::CallNotice { room_id, message });
                    }
                    RtcEvent::ErrorOccurred { scope, message } => {
                        ui_state.last_error = Some(message.clone());
                        let _ = endpoints.evt_tx.try_send(RtcViewEvent::ErrorOccurred { scope, message });
                    }
                }
            }
            Some((open_gen, open_res)) = sb_open_rx.recv() => {
                let connected = matches!(ui_state.connection, UiCallConnectionState::Connected);
                if let Some(mut stale) = soundboard_slot.on_open_completed(
                    open_gen,
                    open_res,
                    connected,
                    &ui_state.soundboard_muted_users,
                    &endpoints.evt_tx,
                ) {
                    tokio::spawn(async move {
                        stale.stop_async().await;
                    });
                }
            }
            Some(job) = decoded_rx.recv() => {
                let clip_ref = Arc::clone(&job.clip);
                soundboard_lru.insert(job.url.clone(), clip_ref);
                if matches!(ui_state.connection, UiCallConnectionState::Connected)
                    && (job.is_local || !ui_state.soundboard_muted_users.contains(&job.sender_user_id))
                {
                    if let Some(mut dead) = soundboard_slot.reset_if_dead() {
                        tokio::spawn(async move {
                            dead.stop_async().await;
                        });
                        let _ = endpoints.evt_tx.try_send(RtcViewEvent::ErrorOccurred {
                            scope: "soundboard_audio".to_owned(),
                            message: "Soundboard audio output disconnected; reopening on available device.".to_owned(),
                        });
                    }
                    if soundboard_slot.needs_open() {
                        spawn_soundboard_open(&mut soundboard_slot, &sb_open_tx);
                    }
                    soundboard_slot.enqueue_or_play(job, &endpoints.evt_tx);
                }
            }
            ptt_ev = recv_opt_flume(ptt_session.as_ref().map(|p| p.events())) => {
                if let Some(ev) = ptt_ev {
                    match ev {
                        PttEvent::Pressed { .. } => {
                            lock_unpoisoned(&idle_voice_gate).set_ptt_pressed(true, now_ms());
                            rtc_bridge.send(RtcCommand::SetPttPressed(true));
                        }
                        PttEvent::Released { .. } => {
                            lock_unpoisoned(&idle_voice_gate).set_ptt_pressed(false, now_ms());
                            rtc_bridge.send(RtcCommand::SetPttPressed(false));
                        }
                        PttEvent::BindingChanged { trigger_description, .. } => {
                            ui_state.ptt_config.bound_trigger = Some(trigger_description);
                            let _ = endpoints.evt_tx.try_send(RtcViewEvent::StateChanged(Arc::new(ui_state.clone())));
                        }
                    }
                }
            }
            watch_ev = recv_opt_flume(audio_device_watch_rx.as_ref()) => {
                if let Some(ev) = watch_ev {
                    refresh_audio_devices(&mut hardware_caps, &mut ui_state).await;
                    let actions = audio_device_watch_state.evaluate_with_routing(
                        &ev,
                        prefs.selected_audio_input.as_deref(),
                        prefs.selected_audio_output.as_deref(),
                        &hardware_caps.audio_inputs,
                        &hardware_caps.audio_outputs,
                        ratrix_rtc::is_native_pipewire_audio_active(),
                    );
                    for action in actions {
                        match action.direction {
                            AudioDeviceDirection::Input => {
                                if let Some(rebind) = action.rebind_to {
                                    let target = rebind.clone();
                                    lock_unpoisoned(&audio_selection).input_device = target.clone();
                                    if action.persist_rebind {
                                        prefs.selected_audio_input = target.clone();
                                        ui_state.selected_audio_input = target.clone();
                                        let _ = save_rtc_prefs(&store_dir, &prefs);
                                    }
                                    rtc_bridge.send(RtcCommand::SetAudioInputDevice(target));
                                }
                            }
                            AudioDeviceDirection::Output => {
                                if let Some(rebind) = action.rebind_to {
                                    let target = rebind.clone();
                                    lock_unpoisoned(&audio_selection).output_device = target.clone();
                                    if action.persist_rebind {
                                        prefs.selected_audio_output = target.clone();
                                        ui_state.selected_audio_output = target.clone();
                                        let _ = save_rtc_prefs(&store_dir, &prefs);
                                    }
                                    rtc_bridge.send(RtcCommand::SetAudioOutputDevice(target.clone()));
                                    if soundboard_slot.update_output_device(target).await {
                                        spawn_soundboard_open(&mut soundboard_slot, &sb_open_tx);
                                    }
                                }
                            }
                        }
                        if let Some(notice) = action.notice {
                            let _ = endpoints.evt_tx.try_send(RtcViewEvent::AudioDeviceNotice(notice));
                        }
                    }
                    let _ = endpoints.evt_tx.try_send(RtcViewEvent::StateChanged(Arc::new(ui_state.clone())));
                }
            }
            meter_res = idle_meter_rx.recv_async() => {
                if let Ok(meter) = meter_res {
                    let _ = endpoints.evt_tx.try_send(RtcViewEvent::MicLevelUpdated(meter));
                }
            }
            _ = wait_opt_deadline(volume_prefs_flush_deadline) => {
                volume_prefs_flush_deadline = None;
                if volume_prefs_dirty {
                    flush_volume_prefs_blocking(&store_dir, &prefs).await;
                    volume_prefs_dirty = false;
                }
            }
            changed_res = draft_watch_rx.changed(), if !draft_watch_closed => {
                match changed_res {
                    Ok(()) => {
                        let latest = draft_watch_rx.borrow_and_update().clone();
                        if prefs.replace_room_drafts(latest) {
                            volume_prefs_dirty = true;
                            volume_prefs_flush_deadline = Some(
                                tokio::time::Instant::now()
                                    + std::time::Duration::from_millis(VOLUME_PREFS_DEBOUNCE_MS),
                            );
                        }
                    }
                    Err(_) => {
                        draft_watch_closed = true;
                    }
                }
            }
            changed_res = tray_watch_rx.changed(), if !tray_watch_closed => {
                match changed_res {
                    Ok(()) => {
                        let latest = *tray_watch_rx.borrow_and_update();
                        if prefs.minimize_to_tray_on_close != latest {
                            prefs.minimize_to_tray_on_close = latest;
                            prefs.minimize_to_tray_default_on_migrated = true;
                            volume_prefs_dirty = true;
                            volume_prefs_flush_deadline = Some(
                                tokio::time::Instant::now()
                                    + std::time::Duration::from_millis(VOLUME_PREFS_DEBOUNCE_MS),
                            );
                        }
                    }
                    Err(_) => {
                        tray_watch_closed = true;
                    }
                }
            }
        }
    }

    let _ = actor_task.await;
}

#[inline]
const fn to_audio_track_role(stream: UiAudioStreamKind) -> AudioTrackRole {
    match stream {
        UiAudioStreamKind::Voice => AudioTrackRole::Voice,
        UiAudioStreamKind::ScreenshareAudio => AudioTrackRole::ScreenShareAudio,
    }
}

fn resolve_host_volume_key<'a>(ui_state: &'a UiRtcState, participant_id: &'a str) -> &'a str {
    ui_state
        .participants
        .get(participant_id)
        .map(|p| p.user_id.trim())
        .filter(|u| !u.is_empty())
        .unwrap_or(participant_id)
}

#[allow(clippy::too_many_arguments)]
fn handle_participant_stream_volume(
    participant_id: &str,
    stream: AudioTrackRole,
    gain: f32,
    ui_state: &UiRtcState,
    prefs: &mut PersistedRtcPrefs,
    rtc_bridge: &RtcUiBridge,
    volume_prefs_dirty: &mut bool,
    volume_prefs_flush_deadline: &mut Option<tokio::time::Instant>,
) {
    let vol_key = resolve_host_volume_key(ui_state, participant_id);
    if prefs.update_participant_stream_volume(vol_key, stream, gain) {
        *volume_prefs_dirty = true;
        *volume_prefs_flush_deadline = Some(
            tokio::time::Instant::now()
                + std::time::Duration::from_millis(VOLUME_PREFS_DEBOUNCE_MS),
        );
    }
    rtc_bridge.send(RtcCommand::SetParticipantStreamVolume {
        participant_id: participant_id.to_owned(),
        stream,
        gain,
    });
}

#[allow(clippy::too_many_arguments)]
fn handle_participant_stream_muted(
    participant_id: &str,
    stream: AudioTrackRole,
    muted: bool,
    ui_state: &UiRtcState,
    prefs: &mut PersistedRtcPrefs,
    rtc_bridge: &RtcUiBridge,
    volume_prefs_dirty: &mut bool,
    volume_prefs_flush_deadline: &mut Option<tokio::time::Instant>,
) {
    let vol_key = resolve_host_volume_key(ui_state, participant_id);
    if prefs.update_participant_stream_muted(vol_key, stream, muted) {
        *volume_prefs_dirty = true;
        *volume_prefs_flush_deadline = Some(
            tokio::time::Instant::now()
                + std::time::Duration::from_millis(VOLUME_PREFS_DEBOUNCE_MS),
        );
    }
    rtc_bridge.send(RtcCommand::SetParticipantStreamMuted {
        participant_id: participant_id.to_owned(),
        stream,
        muted,
    });
}

async fn wait_opt_deadline(deadline: Option<tokio::time::Instant>) {
    match deadline {
        Some(t) => tokio::time::sleep_until(t).await,
        None => std::future::pending().await,
    }
}

async fn flush_volume_prefs_blocking(store_dir: &std::path::Path, prefs: &PersistedRtcPrefs) {
    let dir = store_dir.to_path_buf();
    let snapshot = prefs.clone();
    match tokio::task::spawn_blocking(move || save_rtc_prefs(&dir, &snapshot)).await {
        Ok(Ok(())) => {}
        Ok(Err(err)) => {
            tracing::warn!(%err, "Failed persisting participant_volumes");
        }
        Err(err) => {
            tracing::warn!(%err, "participant_volumes save task panicked");
        }
    }
}

async fn refresh_targets(
    selection: &Arc<StdMutex<CaptureSelectionState>>,
    ui_state: &mut UiRtcState,
) {
    let cap_res = PlatformScreenCapture.list_targets().await;
    let aud_res = PlatformAppAudioCapture.list_targets().await;

    let mut guard = lock_unpoisoned(selection);
    guard.targets_discovered = true;
    if let Ok(caps) = cap_res {
        ui_state.capture_targets = caps
            .iter()
            .map(|c| UiCaptureTarget {
                id: c.id.clone(),
                name: c.name.clone(),
                kind_tag: match c.kind {
                    CaptureTargetKind::PortalPicker => "PORTAL",
                    CaptureTargetKind::Monitor => "MONITOR",
                    CaptureTargetKind::Window => "WINDOW",
                }
                .to_owned(),
                resolution_label: match (c.width, c.height) {
                    (Some(w), Some(h)) => Some(format!("{w}x{h}")),
                    _ => None,
                },
            })
            .collect();
        guard.capture_targets = caps;
    }

    if let Ok(auds) = aud_res {
        ui_state.audio_targets = auds
            .iter()
            .map(|a| UiAppAudioTarget {
                id: app_audio_target_id(&a.target),
                display_name: a.display_name.clone(),
                binary_name: a.binary_name.clone(),
                is_system_loopback: matches!(a.target, AppAudioTarget::SystemLoopback),
            })
            .collect();
        guard.audio_targets = auds;
    }
}

fn apply_selection_from_config(
    selection: &Arc<StdMutex<CaptureSelectionState>>,
    cfg: &UiScreenshareConfig,
) {
    let mut guard = lock_unpoisoned(selection);
    guard.capture_target_id = cfg.selected_capture_target_id.clone();
    guard.audio_target_id = cfg.selected_audio_target_id.clone();
}

fn app_audio_target_id(target: &AppAudioTarget) -> String {
    match target {
        AppAudioTarget::SystemLoopback => "system-loopback".to_owned(),
        AppAudioTarget::Application { id, .. } => format!("app:{id}"),
    }
}

trait HostPttSessionHandle: Send + 'static {
    fn bound_trigger(&self) -> Option<&str>;
    fn stop_async(&mut self) -> Pin<Box<dyn Future<Output = ()> + Send + '_>>;
}

impl HostPttSessionHandle for GlobalPttSession {
    fn bound_trigger(&self) -> Option<&str> {
        GlobalPttSession::bound_trigger(self)
    }

    fn stop_async(&mut self) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
        Box::pin(async move {
            let _ = self.stop().await;
        })
    }
}

trait HostPttBackend: Send + Sync {
    type Session: HostPttSessionHandle;

    fn start(
        &self,
        shortcut: PttShortcutSpec,
    ) -> impl Future<Output = Result<Self::Session, MediaError>> + Send;
}

impl HostPttBackend for PlatformGlobalPtt {
    type Session = GlobalPttSession;

    fn start(
        &self,
        shortcut: PttShortcutSpec,
    ) -> impl Future<Output = Result<Self::Session, MediaError>> + Send {
        GlobalPttBackend::start(self, shortcut)
    }
}

async fn sync_host_ptt_session(
    mode: VoiceInputMode,
    should_run: bool,
    ptt_config: &mut UiPttConfig,
    ptt_session: &mut Option<GlobalPttSession>,
) {
    sync_host_ptt_session_with(
        &PlatformGlobalPtt,
        mode,
        should_run,
        ptt_config,
        ptt_session,
    )
    .await;
}

async fn sync_host_ptt_session_with<P: HostPttBackend>(
    backend: &P,
    mode: VoiceInputMode,
    should_run: bool,
    ptt_config: &mut UiPttConfig,
    ptt_session: &mut Option<P::Session>,
) {
    if should_run && matches!(mode, VoiceInputMode::PushToTalk { .. }) {
        if ptt_session.is_none() {
            let spec = PttShortcutSpec {
                id: "ratrix-ptt".to_owned(),
                description: "Ratrix Push-to-Talk".to_owned(),
                preferred_trigger: Some(ptt_config.preferred_trigger.clone()),
            };
            match backend.start(spec).await {
                Ok(sess) => {
                    ptt_config.bound_trigger = sess.bound_trigger().map(str::to_owned);
                    ptt_config.backend_status = "ACTIVE".to_owned();
                    *ptt_session = Some(sess);
                }
                Err(err) => {
                    ptt_config.backend_status = format!("UNAVAILABLE ({err})");
                    tracing::warn!(%err, "Global Push-to-Talk unavailable; UI [HOLD PTT] remains usable");
                }
            }
        }
    } else {
        stop_host_ptt_with(ptt_session, ptt_config).await;
    }
}

async fn stop_host_ptt(ptt_session: &mut Option<GlobalPttSession>, ptt_config: &mut UiPttConfig) {
    stop_host_ptt_with(ptt_session, ptt_config).await;
}

async fn stop_host_ptt_with<S: HostPttSessionHandle>(
    ptt_session: &mut Option<S>,
    ptt_config: &mut UiPttConfig,
) {
    if let Some(mut sess) = ptt_session.take() {
        sess.stop_async().await;
    }
    ptt_config.backend_status = "STANDBY".to_owned();
}

/// Combines the platform probe with `cpal`'s enumeration into the selectable device list.
fn merge_audio_device_lists(
    probed: Vec<AudioDeviceInfo>,
    cpal: Vec<AudioDeviceInfo>,
) -> Vec<AudioDeviceInfo> {
    // WASAPI reports the communications default, which is what Ratrix opens; `cpal` reports the
    // console default, which would mark a second device as default.
    #[cfg(target_os = "windows")]
    let cpal = {
        let mut cpal = cpal;
        if probed.iter().any(|d| d.is_default) {
            cpal.iter_mut().for_each(|d| d.is_default = false);
        }
        cpal
    };
    let mut merged = probed;
    merged.extend(cpal);
    normalize_audio_devices(merged)
}

async fn refresh_audio_devices(
    hardware_caps: &mut HardwareCapabilities,
    ui_state: &mut UiRtcState,
) {
    // Always probe afresh: a startup snapshot would keep unplugged devices listed forever.
    #[cfg(target_os = "linux")]
    let probe = ratrix_media::linux::probe::probe_pipewire_audio_devices;
    #[cfg(target_os = "windows")]
    let probe = ratrix_media::windows::probe_windows_audio_devices;
    let (live_inputs, live_outputs) = tokio::task::spawn_blocking(probe).await.unwrap_or_default();

    let (cpal_inputs, cpal_outputs) = tokio::task::spawn_blocking(enumerate_cpal_audio_devices)
        .await
        .unwrap_or_default();

    hardware_caps.audio_inputs = merge_audio_device_lists(live_inputs, cpal_inputs);
    hardware_caps.audio_outputs = merge_audio_device_lists(live_outputs, cpal_outputs);
    ui_state.hardware = from_hardware_caps(hardware_caps);
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct AudioDeviceWatchAction {
    direction: AudioDeviceDirection,
    /// `Some(target)` instructs the host to immediately rebind (`None` inside means follow OS
    /// default; `Some(name)` pins `name`).
    rebind_to: Option<Option<String>>,
    /// When `false`, fallback applies in memory only so temporarily unplugged pinned devices stay
    /// saved in `rtc_prefs.json` and can trigger `PinnedReturned` after replug or restart.
    persist_rebind: bool,
    notice: Option<UiAudioDeviceNotice>,
}

/// Pure policy state machine translating OS audio-device change events into rebind actions and
/// bottom-right toast notices (`System Default` auto-switch, healthy pinned prompt, missing
/// pinned fallback, and returned pinned prompt).
#[derive(Debug, Clone, Default)]
struct AudioDeviceWatchState {
    last_default_input: Option<String>,
    last_default_output: Option<String>,
    missing_pinned_input: Option<String>,
    missing_pinned_output: Option<String>,
}

impl AudioDeviceWatchState {
    fn from_devices(inputs: &[AudioDeviceInfo], outputs: &[AudioDeviceInfo]) -> Self {
        Self {
            last_default_input: default_device_name(inputs),
            last_default_output: default_device_name(outputs),
            missing_pinned_input: None,
            missing_pinned_output: None,
        }
    }

    fn note_explicit_selection(&mut self, direction: AudioDeviceDirection) {
        match direction {
            AudioDeviceDirection::Input => self.missing_pinned_input = None,
            AudioDeviceDirection::Output => self.missing_pinned_output = None,
        }
    }

    #[cfg(test)]
    fn evaluate(
        &mut self,
        event: &AudioDeviceChangeEvent,
        selected_input: Option<&str>,
        selected_output: Option<&str>,
        inputs: &[AudioDeviceInfo],
        outputs: &[AudioDeviceInfo],
    ) -> Vec<AudioDeviceWatchAction> {
        self.evaluate_with_routing(
            event,
            selected_input,
            selected_output,
            inputs,
            outputs,
            false,
        )
    }

    fn evaluate_with_routing(
        &mut self,
        event: &AudioDeviceChangeEvent,
        selected_input: Option<&str>,
        selected_output: Option<&str>,
        inputs: &[AudioDeviceInfo],
        outputs: &[AudioDeviceInfo],
        auto_follows_os_default: bool,
    ) -> Vec<AudioDeviceWatchAction> {
        let mut actions = Vec::new();
        let (direction, selected, devices, last_default_slot, missing_pinned_slot) =
            match event.direction {
                AudioDeviceDirection::Input => (
                    AudioDeviceDirection::Input,
                    selected_input,
                    inputs,
                    &mut self.last_default_input,
                    &mut self.missing_pinned_input,
                ),
                AudioDeviceDirection::Output => (
                    AudioDeviceDirection::Output,
                    selected_output,
                    outputs,
                    &mut self.last_default_output,
                    &mut self.missing_pinned_output,
                ),
            };
        let ui_dir = match direction {
            AudioDeviceDirection::Input => UiAudioDeviceDirection::Input,
            AudioDeviceDirection::Output => UiAudioDeviceDirection::Output,
        };

        let new_default = default_device_name(devices)
            .or_else(|| event.device_id.clone().filter(|s| !s.trim().is_empty()));
        let default_changed = match (&new_default, &*last_default_slot) {
            (Some(new_d), Some(old_d)) => !new_d.eq_ignore_ascii_case(old_d),
            (Some(_), None) => true,
            (None, Some(_)) => false,
            (None, None) => matches!(event.kind, AudioDeviceChangeKind::DefaultChanged),
        };
        let prev_default = last_default_slot.clone();
        if let Some(ref d) = new_default {
            *last_default_slot = Some(d.clone());
        }

        // Case 1: User previously had a pinned device that vanished and we fell back. Check if
        // that device has returned so we can offer [Switch back] / [Keep].
        if let Some(missing_name) = missing_pinned_slot.clone() {
            if device_list_contains(devices, &missing_name) {
                *missing_pinned_slot = None;
                actions.push(AudioDeviceWatchAction {
                    direction,
                    rebind_to: None,
                    persist_rebind: false,
                    notice: Some(UiAudioDeviceNotice::PinnedReturned {
                        direction: ui_dir,
                        device_name: missing_name,
                    }),
                });
                return actions;
            }
        }

        match selected {
            // Case 2: Following System Default -> auto-switch immediately + [Keep] / [Revert].
            // When Linux native PipeWire is active, untargeted streams follow OS default changes
            // automatically, so only rebuild on genuine `DeviceDisconnected` events.
            None => {
                if default_changed
                    || matches!(event.kind, AudioDeviceChangeKind::DeviceDisconnected)
                {
                    if let Some(new_dev) = new_default {
                        let needs_rebind = !auto_follows_os_default
                            || matches!(event.kind, AudioDeviceChangeKind::DeviceDisconnected);
                        actions.push(AudioDeviceWatchAction {
                            direction,
                            rebind_to: needs_rebind.then_some(None),
                            persist_rebind: false,
                            notice: Some(UiAudioDeviceNotice::AutoSwitched {
                                direction: ui_dir,
                                new_device: new_dev,
                                previous_device: prev_default,
                            }),
                        });
                    }
                }
            }
            // Case 3: Specific device is pinned.
            Some(pinned_name) => {
                let pinned_present = device_list_contains(devices, pinned_name);
                if !pinned_present {
                    // Pinned device disappeared -> immediate in-memory fallback to live default
                    // WITHOUT wiping the saved preference on disk, preserving `PinnedReturned`.
                    *missing_pinned_slot = Some(pinned_name.to_owned());
                    let fallback_label = new_default.unwrap_or_else(|| "System Default".to_owned());
                    actions.push(AudioDeviceWatchAction {
                        direction,
                        rebind_to: Some(None),
                        persist_rebind: false,
                        notice: Some(UiAudioDeviceNotice::Fallback {
                            direction: ui_dir,
                            fallback_device: fallback_label,
                            missing_device: pinned_name.to_owned(),
                        }),
                    });
                } else if default_changed {
                    // Pinned device still healthy while OS default changed -> prompt [Switch] / [Keep].
                    if let Some(new_dev) = new_default {
                        if !new_dev.eq_ignore_ascii_case(pinned_name) {
                            actions.push(AudioDeviceWatchAction {
                                direction,
                                rebind_to: None,
                                persist_rebind: false,
                                notice: Some(UiAudioDeviceNotice::DefaultChangedPrompt {
                                    direction: ui_dir,
                                    new_device: new_dev,
                                }),
                            });
                        }
                    }
                }
            }
        }

        actions
    }
}

fn default_device_name(devices: &[AudioDeviceInfo]) -> Option<String> {
    devices
        .iter()
        .find(|d| d.is_default && !is_dummy_or_null_sink(&d.name, d.node_name.as_deref()))
        .or_else(|| {
            devices
                .iter()
                .find(|d| !is_dummy_or_null_sink(&d.name, d.node_name.as_deref()))
        })
        .or_else(|| devices.iter().find(|d| d.is_default))
        .or_else(|| devices.first())
        .map(|d| d.name.clone())
}

fn device_list_contains(devices: &[AudioDeviceInfo], target: &str) -> bool {
    let target_trim = target.trim();
    devices
        .iter()
        .any(|d| d.name.trim().eq_ignore_ascii_case(target_trim))
}

async fn start_idle_mic_test(
    audio_selection: Arc<StdMutex<AudioDeviceSelection>>,
    voice_gate: Arc<StdMutex<VoiceGate>>,
    loopback_enabled: Arc<AtomicBool>,
    meter_tx: flume::Sender<UiMicMeter>,
    evt_tx: flume::Sender<RtcViewEvent>,
) -> Result<(oneshot::Sender<()>, JoinHandle<()>), String> {
    let playback_selection = Arc::clone(&audio_selection);
    let mut mic_sess = CpalAudioDevice::with_selection(audio_selection)
        .start_mic_capture(AudioChannels::Mono)
        .await
        .map_err(|e| {
            format!(
                "Failed opening microphone for test: {}",
                ratrix_rtc::classify_audio_device_error(&e.to_string(), true)
            )
        })?;
    let rx = mic_sess
        .take_receiver()
        .ok_or_else(|| "microphone session missing receiver".to_owned())?;
    let (stop_tx, mut stop_rx) = oneshot::channel::<()>();

    let task = tokio::spawn(async move {
        let mut last_emit_ms = 0u64;
        let mut loopback_sess: Option<ratrix_rtc::LocalPlaybackSession> = None;
        loop {
            tokio::select! {
                biased;
                _ = &mut stop_rx => break,
                maybe_frame = rx.recv() => {
                    let Some(frame) = maybe_frame else {
                        let _ = evt_tx.try_send(RtcViewEvent::MicLevelUpdated(UiMicMeter::default()));
                        let _ = evt_tx.try_send(RtcViewEvent::ErrorOccurred {
                            scope: "mic_test".to_owned(),
                            message: "Microphone audio device disconnected during mic test.".to_owned(),
                        });
                        break;
                    };
                    let ts_ms = now_ms();
                    let want_loopback = loopback_enabled.load(Ordering::Acquire);
                    if want_loopback && loopback_sess.is_none() {
                        match CpalAudioDevice::with_selection(Arc::clone(&playback_selection))
                            .start_playback_output()
                            .await
                        {
                            Ok(pb) => {
                                pb.set_output_muted(false);
                                loopback_sess = Some(pb);
                            }
                            Err(err) => {
                                loopback_enabled.store(false, Ordering::Release);
                                let _ = evt_tx.try_send(RtcViewEvent::ErrorOccurred {
                                    scope: "mic_test".to_owned(),
                                    message: format!("Failed opening mic test playback: {err}"),
                                });
                            }
                        }
                    } else if !want_loopback {
                        if let Some(mut pb) = loopback_sess.take() {
                            pb.stop().await;
                        }
                    }

                    let decision = lock_unpoisoned(&voice_gate).evaluate_with_vad(
                        frame.samples(),
                        frame.vad_prob(),
                        ts_ms,
                        false,
                        false,
                    );
                    if let Some(ref pb) = loopback_sess {
                        let _ = pb.frames.send_drop_oldest(frame);
                    }
                    if ts_ms.saturating_sub(last_emit_ms) >= IDLE_MIC_METER_THROTTLE_MS {
                        last_emit_ms = ts_ms;
                        let _ = meter_tx.try_send(UiMicMeter {
                            rms_dbfs: decision.level.rms_dbfs,
                            peak_dbfs: decision.level.peak_dbfs,
                            gate_open: decision.transmit,
                            testing_idle_mic: true,
                        });
                    }
                }
            }
        }
        if let Some(mut pb) = loopback_sess.take() {
            pb.stop().await;
        }
        mic_sess.stop().await;
    });

    Ok((stop_tx, task))
}

async fn stop_idle_mic_test(
    stop_tx: &mut Option<oneshot::Sender<()>>,
    task: &mut Option<JoinHandle<()>>,
    evt_tx: &flume::Sender<RtcViewEvent>,
) {
    let was_running = task.is_some();
    if let Some(tx) = stop_tx.take() {
        let _ = tx.send(());
    }
    if let Some(h) = task.take() {
        let _ = h.await;
    }
    if was_running {
        let _ = evt_tx.try_send(RtcViewEvent::MicLevelUpdated(UiMicMeter::default()));
    }
}

fn stop_video_forwarder(tx: UiVideoFrameSender, handle: JoinHandle<()>) {
    tx.clear_pending();
    tx.close();
    handle.abort();
}

fn abort_all_video_forwarders(
    forwarders: &mut HashMap<(String, String), (UiVideoFrameSender, JoinHandle<()>)>,
) {
    for (_, (tx, handle)) in forwarders.drain() {
        stop_video_forwarder(tx, handle);
    }
}

fn abort_local_preview_forwarder(
    forwarder: &mut Option<(UiVideoFrameSender, JoinHandle<()>)>,
    evt_tx: Option<&flume::Sender<RtcViewEvent>>,
) {
    if let Some((tx, handle)) = forwarder.take() {
        stop_video_forwarder(tx, handle);
        if let Some(evt_tx) = evt_tx {
            let _ = evt_tx.try_send(RtcViewEvent::LocalScreensharePreviewDetached);
        }
    }
}

trait SoundboardOutputBackend: Send + 'static {
    fn play_clip(&self, clip: Arc<DecodedSoundClip>, sender_key: u64);
    fn mute_sender_now(&self, sender_key: u64);
    fn stop_all(&self);
    fn set_master_volume(&self, volume: f32);
    fn set_deafened(&self, deafened: bool);
    fn is_alive(&self) -> bool {
        true
    }
    fn stop_async(&mut self) -> Pin<Box<dyn Future<Output = ()> + Send + '_>>;
}

impl SoundboardOutputBackend for SoundboardPlaybackHandle {
    fn play_clip(&self, clip: Arc<DecodedSoundClip>, sender_key: u64) {
        SoundboardPlaybackHandle::play_clip(self, clip, sender_key);
    }

    fn mute_sender_now(&self, sender_key: u64) {
        SoundboardPlaybackHandle::mute_sender_now(self, sender_key);
    }

    fn stop_all(&self) {
        SoundboardPlaybackHandle::stop_all(self);
    }

    fn set_master_volume(&self, volume: f32) {
        SoundboardPlaybackHandle::set_master_volume(self, volume);
    }

    fn set_deafened(&self, deafened: bool) {
        SoundboardPlaybackHandle::set_deafened(self, deafened);
    }

    fn is_alive(&self) -> bool {
        SoundboardPlaybackHandle::is_alive(self)
    }

    fn stop_async(&mut self) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
        Box::pin(SoundboardPlaybackHandle::stop_async(self))
    }
}

enum LazySoundboardState<H> {
    Unopened,
    Opening {
        generation: u64,
        pending: VecDeque<DecodedPlayJob>,
    },
    Ready(H),
}

/// Lazy state machine for `SoundboardPlaybackHandle` so normal voice calls open zero
/// soundboard CPAL/PipeWire threads until the first soundboard clip actually plays.
fn sync_audio_selection_voice_profile(
    selection: &StdMutex<AudioDeviceSelection>,
    profile: VoiceProfile,
) {
    lock_unpoisoned(selection).aec_enabled = profile.params().echo_cancellation;
}

struct LazySoundboardSlot<H> {
    state: LazySoundboardState<H>,
    generation: u64,
    master_volume: f32,
    deafened: bool,
    output_device: Option<String>,
    reverse_tap: Option<SoundboardReverseTap>,
}

impl<H: SoundboardOutputBackend> LazySoundboardSlot<H> {
    fn new(master_volume: f32, deafened: bool, output_device: Option<String>) -> Self {
        Self {
            state: LazySoundboardState::Unopened,
            generation: 0,
            master_volume,
            deafened,
            output_device,
            reverse_tap: None,
        }
    }

    fn with_reverse_tap(mut self, tap: SoundboardReverseTap) -> Self {
        self.reverse_tap = Some(tap);
        self
    }

    #[inline]
    fn needs_open(&self) -> bool {
        matches!(self.state, LazySoundboardState::Unopened)
    }

    fn begin_open(&mut self) -> Option<(u64, f32, bool, Option<String>)> {
        if !matches!(self.state, LazySoundboardState::Unopened) {
            return None;
        }
        self.generation = self.generation.wrapping_add(1);
        let gen = self.generation;
        self.state = LazySoundboardState::Opening {
            generation: gen,
            pending: VecDeque::new(),
        };
        Some((
            gen,
            self.master_volume,
            self.deafened,
            self.output_device.clone(),
        ))
    }

    fn set_deafened(&mut self, deafened: bool) {
        self.deafened = deafened;
        if let LazySoundboardState::Ready(sb) = &self.state {
            sb.set_deafened(deafened);
        }
    }

    fn set_master_volume(&mut self, volume: f32) {
        self.master_volume = volume;
        if let LazySoundboardState::Ready(sb) = &self.state {
            sb.set_master_volume(volume);
        }
    }

    /// Updates the preferred output device. Returns `true` if an already-active or opening
    /// soundboard output was reset and should immediately reopen on the new device.
    async fn update_output_device(&mut self, device: Option<String>) -> bool {
        if self.output_device == device {
            return false;
        }
        self.output_device = device;
        let was_active = !matches!(self.state, LazySoundboardState::Unopened);
        if was_active {
            self.reset().await;
        }
        was_active
    }

    fn enqueue_or_play(&mut self, job: DecodedPlayJob, evt_tx: &flume::Sender<RtcViewEvent>) {
        match &mut self.state {
            LazySoundboardState::Ready(sb) => {
                trigger_soundboard_clip(
                    sb,
                    job.clip,
                    &job.sender_user_id,
                    &job.sender_participant_id,
                    &job.shortcode,
                    job.is_local,
                    evt_tx,
                );
            }
            LazySoundboardState::Opening { pending, .. } => {
                while pending.len() >= MAX_PENDING_SOUNDBOARD_CLIPS {
                    pending.pop_front();
                }
                pending.push_back(job);
            }
            LazySoundboardState::Unopened => {}
        }
    }

    fn mute_sender(&mut self, user_id: &str, sender_keys: &[u64]) {
        match &mut self.state {
            LazySoundboardState::Ready(sb) => {
                for &key in sender_keys {
                    sb.mute_sender_now(key);
                }
            }
            LazySoundboardState::Opening { pending, .. } => {
                pending.retain(|job| job.is_local || job.sender_user_id != user_id);
            }
            LazySoundboardState::Unopened => {}
        }
    }

    fn stop_all(&mut self) {
        match &mut self.state {
            LazySoundboardState::Ready(sb) => sb.stop_all(),
            LazySoundboardState::Opening { pending, .. } => pending.clear(),
            LazySoundboardState::Unopened => {}
        }
    }

    /// Completes an off-reactor device open. Returns `Some(handle)` if the opened handle was
    /// superseded (e.g. `LeaveCall` or device switch raced with open) and must be stopped off-reactor.
    #[must_use]
    fn on_open_completed(
        &mut self,
        open_gen: u64,
        result: Result<H, RtcError>,
        call_connected: bool,
        muted_users: &std::collections::BTreeSet<String>,
        evt_tx: &flume::Sender<RtcViewEvent>,
    ) -> Option<H> {
        let is_current = matches!(
            &self.state,
            LazySoundboardState::Opening { generation, .. } if *generation == open_gen
        );
        if !is_current || !call_connected {
            return result.ok();
        }

        let pending = match std::mem::replace(&mut self.state, LazySoundboardState::Unopened) {
            LazySoundboardState::Opening { pending, .. } => pending,
            _ => VecDeque::new(),
        };

        match result {
            Ok(handle) => {
                handle.set_deafened(self.deafened);
                handle.set_master_volume(self.master_volume);
                for job in pending {
                    if job.is_local || !muted_users.contains(&job.sender_user_id) {
                        trigger_soundboard_clip(
                            &handle,
                            job.clip,
                            &job.sender_user_id,
                            &job.sender_participant_id,
                            &job.shortcode,
                            job.is_local,
                            evt_tx,
                        );
                    }
                }
                self.state = LazySoundboardState::Ready(handle);
            }
            Err(err) => {
                tracing::warn!(
                    %err,
                    "Failed starting lazy soundboard audio stream; continuing without local SFX playback"
                );
                let _ = evt_tx.try_send(RtcViewEvent::ErrorOccurred {
                    scope: "soundboard_audio".to_owned(),
                    message: format!("Soundboard audio output unavailable: {err}"),
                });
            }
        }
        None
    }

    fn reset_if_dead(&mut self) -> Option<H> {
        let is_dead = matches!(&self.state, LazySoundboardState::Ready(h) if !h.is_alive());
        if !is_dead {
            return None;
        }
        self.generation = self.generation.wrapping_add(1);
        match std::mem::replace(&mut self.state, LazySoundboardState::Unopened) {
            LazySoundboardState::Ready(h) => Some(h),
            other => {
                self.state = other;
                None
            }
        }
    }

    async fn reset(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        match std::mem::replace(&mut self.state, LazySoundboardState::Unopened) {
            LazySoundboardState::Unopened => {}
            LazySoundboardState::Opening { mut pending, .. } => {
                pending.clear();
            }
            LazySoundboardState::Ready(mut handle) => {
                handle.stop_async().await;
            }
        }
    }
}

fn spawn_soundboard_open(
    slot: &mut LazySoundboardSlot<SoundboardPlaybackHandle>,
    open_tx: &mpsc::Sender<(u64, Result<SoundboardPlaybackHandle, RtcError>)>,
) {
    let Some((gen, volume, deafened, device)) = slot.begin_open() else {
        return;
    };
    let tx = open_tx.clone();
    let reverse_tap = slot.reverse_tap.clone();
    tokio::spawn(async move {
        let res = match tokio::task::spawn_blocking(move || {
            SoundboardPlaybackHandle::start_with_device_and_tap(
                volume,
                deafened,
                device,
                reverse_tap,
            )
        })
        .await
        {
            Ok(inner) => inner,
            Err(err) => Err(RtcError::AudioDevice(format!(
                "soundboard open task panicked: {err}"
            ))),
        };
        let _ = tx.send((gen, res)).await;
    });
}

fn trigger_soundboard_clip<H: SoundboardOutputBackend>(
    sb: &H,
    clip: Arc<DecodedSoundClip>,
    sender_user_id: &str,
    sender_participant_id: &str,
    shortcode: &str,
    is_local: bool,
    evt_tx: &flume::Sender<RtcViewEvent>,
) {
    let duration_ms = clip.duration_ms;
    let sender_key = sender_audio_key(sender_user_id, sender_participant_id);
    sb.play_clip(clip, sender_key);
    let _ = evt_tx.try_send(RtcViewEvent::SoundboardPlaybackStarted {
        shortcode: shortcode.to_owned(),
        sender_user_id: sender_user_id.to_owned(),
        duration_ms,
        is_local,
    });
}

async fn recv_opt_flume<T>(rx: Option<&flume::Receiver<T>>) -> Option<T> {
    match rx {
        Some(r) => r.recv_async().await.ok(),
        None => std::future::pending().await,
    }
}

#[inline]
fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn merge_core_rtc_state(
    ui: &mut UiRtcState,
    core: &RtcState,
    host_caps: &HardwareCapabilities,
    prefs: &PersistedRtcPrefs,
    active_startup_gpu_id: &Option<String>,
) {
    ui.connection = from_connection_state(&core.connection);
    ui.active_room_id = core.active_room_id.clone();
    ui.local_participant_id = core.local_participant_id.clone();
    ui.mic_muted = core.mic_muted;
    ui.deafened = core.deafened;
    ui.voice_profile = from_voice_profile(core.voice_profile);
    ui.voice_input_mode = from_voice_input_mode(core.voice_input_mode);
    if let UiVoiceInputMode::VoiceActivity {
        threshold_dbfs,
        holdover_ms,
        auto_sensitivity,
    } = ui.voice_input_mode
    {
        ui.last_vad_threshold_dbfs = threshold_dbfs;
        ui.last_vad_holdover_ms = holdover_ms;
        ui.last_vad_auto_sensitivity = auto_sensitivity;
    }
    ui.ptt_pressed = core.ptt_pressed;
    ui.active_screenshare = core
        .active_screenshare
        .as_ref()
        .map(from_resolved_screenshare_plan);
    ui.local_screenshare_audio_active = core.local_screenshare_audio_active;
    ui.local_testing_mic = core.local_testing_mic;
    ui.participants = core
        .participants
        .iter()
        .map(|(k, v)| (k.clone(), from_participant_state(v)))
        .collect::<BTreeMap<_, _>>();
    ui.telemetry = from_call_telemetry(&core.telemetry);
    ui.hardware = from_hardware_caps(host_caps);
    ui.graphics_prefs = from_graphics_prefs(prefs, active_startup_gpu_id.clone());
    ui.selected_audio_input = prefs.selected_audio_input.clone();
    ui.selected_audio_output = prefs.selected_audio_output.clone();
    ui.noise_suppression_enabled = prefs.noise_suppression_enabled;
    ui.auto_watch_screenshares = prefs.auto_watch_screenshares;
    ui.mic_input_gain = validate_mic_input_gain(prefs.mic_input_gain);
    ui.soundboard_master_volume = core.soundboard_master_volume;
    ui.soundboard_muted_users = core.soundboard_muted_users.clone();
    ui.call_notice = core.call_notice.clone();
    ui.mic_unavailable_warning = core.mic_unavailable_warning.clone();
    ui.pending_takeover_prompt =
        core.pending_takeover_prompt
            .as_ref()
            .map(|p| UiCallTakeoverPrompt {
                room_id: p.room_id.clone(),
                other_device_ids: p.other_device_ids.clone(),
                message: p.message.clone(),
            });
    ui.last_error = core.last_error.clone();
}

pub fn from_graphics_prefs(
    prefs: &PersistedRtcPrefs,
    active_startup_ui_gpu_id: Option<String>,
) -> UiGraphicsPrefs {
    UiGraphicsPrefs {
        selected_ui_gpu_id: prefs.selected_ui_gpu_id.clone(),
        selected_ui_gpu_device_id: prefs.selected_ui_gpu_device_id,
        gpu_prompt_completed: prefs.gpu_prompt_completed,
        active_startup_ui_gpu_id,
        default_encoder_backend: prefs.default_encoder_backend.map(from_encoder_backend),
        default_screenshare_codec: prefs.default_screenshare_codec.map(from_video_codec),
    }
}

pub fn from_hardware_caps(caps: &HardwareCapabilities) -> UiHardwareCapabilities {
    UiHardwareCapabilities {
        gpus: caps.gpus.iter().map(from_gpu_info).collect(),
        encoders: caps.encoders.iter().map(from_encoder_cap).collect(),
        audio_inputs: caps
            .audio_inputs
            .iter()
            .map(|d| UiAudioDeviceInfo {
                name: d.name.clone(),
                is_default: d.is_default,
                node_name: d.node_name.clone(),
                is_virtual: d.is_virtual,
            })
            .collect(),
        audio_outputs: caps
            .audio_outputs
            .iter()
            .map(|d| UiAudioDeviceInfo {
                name: d.name.clone(),
                is_default: d.is_default,
                node_name: d.node_name.clone(),
                is_virtual: d.is_virtual,
            })
            .collect(),
        should_prompt_gpu_selection: caps.should_prompt_gpu_selection(),
        recommended_ui_gpu_id: caps.recommended_ui_gpu().map(|g| g.id.clone()),
    }
}

fn from_gpu_info(gpu: &GpuInfo) -> UiGpuInfo {
    let class = match gpu.class {
        GpuClass::Integrated => UiGpuClass::Integrated,
        GpuClass::Discrete => UiGpuClass::Discrete,
        GpuClass::Other => UiGpuClass::Other,
    };
    let vendor = match gpu.vendor {
        GpuVendor::Intel => UiGpuVendor::Intel,
        GpuVendor::Amd => UiGpuVendor::Amd,
        GpuVendor::Nvidia => UiGpuVendor::Nvidia,
        GpuVendor::Other(v) => UiGpuVendor::Other(v),
    };
    UiGpuInfo {
        id: gpu.id.clone(),
        name: gpu.name.clone(),
        vendor,
        vendor_id: gpu.vendor_id,
        device_id: gpu.device_id,
        class,
        dedicated_vram_mb: gpu.dedicated_vram_mb,
        driver_name: gpu.driver_name.clone(),
        tradeoff_description: ratrix_media::ui_gpu_tradeoff_description(gpu.class).to_owned(),
    }
}

fn from_encoder_cap(enc: &EncoderCapability) -> UiEncoderCapability {
    UiEncoderCapability {
        backend: from_encoder_backend(enc.backend),
        display_name: enc.display_name.clone(),
        gpu_id: enc.gpu_id.clone(),
        gpu_class: enc.gpu_class.map(|c| match c {
            GpuClass::Integrated => UiGpuClass::Integrated,
            GpuClass::Discrete => UiGpuClass::Discrete,
            GpuClass::Other => UiGpuClass::Other,
        }),
        supported_codecs: enc
            .supported_codecs
            .iter()
            .copied()
            .map(from_video_codec)
            .collect(),
        vram_fps_tradeoff: enc.vram_fps_tradeoff.clone(),
        is_hardware: enc.is_hardware,
        available: enc.available,
    }
}

pub fn from_video_codec(c: VideoCodec) -> UiVideoCodec {
    match c {
        VideoCodec::H264 => UiVideoCodec::H264,
        VideoCodec::Vp8 => UiVideoCodec::Vp8,
        VideoCodec::Vp9 => UiVideoCodec::Vp9,
        VideoCodec::Av1 => UiVideoCodec::Av1,
    }
}

pub fn to_video_codec(c: UiVideoCodec) -> VideoCodec {
    match c {
        UiVideoCodec::H264 => VideoCodec::H264,
        UiVideoCodec::Vp8 => VideoCodec::Vp8,
        UiVideoCodec::Vp9 => VideoCodec::Vp9,
        UiVideoCodec::Av1 => VideoCodec::Av1,
    }
}

pub fn from_encoder_backend(b: EncoderBackend) -> UiEncoderBackend {
    match b {
        EncoderBackend::Nvenc => UiEncoderBackend::Nvenc,
        EncoderBackend::Vaapi => UiEncoderBackend::Vaapi,
        EncoderBackend::MediaFoundation => UiEncoderBackend::MediaFoundation,
        EncoderBackend::Software => UiEncoderBackend::Software,
    }
}

pub fn to_encoder_backend(b: UiEncoderBackend) -> EncoderBackend {
    match b {
        UiEncoderBackend::Nvenc => EncoderBackend::Nvenc,
        UiEncoderBackend::Vaapi => EncoderBackend::Vaapi,
        UiEncoderBackend::MediaFoundation => EncoderBackend::MediaFoundation,
        UiEncoderBackend::Software => EncoderBackend::Software,
    }
}

pub fn from_voice_profile(p: VoiceProfile) -> UiVoiceProfile {
    match p {
        VoiceProfile::StudioPure => UiVoiceProfile::StudioPure,
        VoiceProfile::Balanced => UiVoiceProfile::Balanced,
    }
}

pub fn to_voice_profile(p: UiVoiceProfile) -> VoiceProfile {
    match p {
        UiVoiceProfile::StudioPure => VoiceProfile::StudioPure,
        UiVoiceProfile::Balanced => VoiceProfile::Balanced,
    }
}

pub fn from_voice_input_mode(m: VoiceInputMode) -> UiVoiceInputMode {
    match m {
        VoiceInputMode::VoiceActivity {
            threshold_dbfs,
            holdover_ms,
            auto_sensitivity,
        } => UiVoiceInputMode::VoiceActivity {
            threshold_dbfs,
            holdover_ms,
            auto_sensitivity,
        },
        VoiceInputMode::OpenMic => UiVoiceInputMode::OpenMic,
        VoiceInputMode::PushToTalk { release_delay_ms } => {
            UiVoiceInputMode::PushToTalk { release_delay_ms }
        }
    }
}

pub fn to_voice_input_mode(m: UiVoiceInputMode) -> VoiceInputMode {
    match m {
        UiVoiceInputMode::VoiceActivity {
            threshold_dbfs,
            holdover_ms,
            auto_sensitivity,
        } => VoiceInputMode::VoiceActivity {
            threshold_dbfs,
            holdover_ms,
            auto_sensitivity,
        },
        UiVoiceInputMode::OpenMic => VoiceInputMode::OpenMic,
        UiVoiceInputMode::PushToTalk { release_delay_ms } => {
            VoiceInputMode::PushToTalk { release_delay_ms }
        }
    }
}

pub fn to_screenshare_config(cfg: &UiScreenshareConfig) -> ScreenshareConfig {
    ScreenshareConfig {
        codec: to_video_codec(cfg.codec),
        resolution: match cfg.resolution {
            UiResolutionPreset::P720 => ResolutionPreset::P720,
            UiResolutionPreset::P1080 => ResolutionPreset::P1080,
            UiResolutionPreset::P1440 => ResolutionPreset::P1440,
            UiResolutionPreset::Native => ResolutionPreset::Native,
        },
        fps: match cfg.fps {
            UiFrameRatePreset::Fps15 => FrameRatePreset::Fps15,
            UiFrameRatePreset::Fps30 => FrameRatePreset::Fps30,
            UiFrameRatePreset::Fps60 => FrameRatePreset::Fps60,
        },
        max_bitrate_bps: cfg.max_bitrate_bps,
        simulcast: cfg.simulcast,
        preferred_backend: cfg.preferred_backend.map(to_encoder_backend),
        include_system_audio: cfg.include_system_audio,
        capture_source_id: cfg.selected_capture_target_id.clone(),
        audio_source_id: cfg.selected_audio_target_id.clone(),
    }
}

fn from_resolved_screenshare_plan(plan: &ResolvedScreensharePlan) -> UiResolvedScreensharePlan {
    UiResolvedScreensharePlan {
        config: UiScreenshareConfig {
            codec: from_video_codec(plan.config.codec),
            resolution: match plan.config.resolution {
                ResolutionPreset::P720 => UiResolutionPreset::P720,
                ResolutionPreset::P1080 => UiResolutionPreset::P1080,
                ResolutionPreset::P1440 => UiResolutionPreset::P1440,
                ResolutionPreset::Native => UiResolutionPreset::Native,
            },
            fps: match plan.config.fps {
                FrameRatePreset::Fps15 => UiFrameRatePreset::Fps15,
                FrameRatePreset::Fps30 => UiFrameRatePreset::Fps30,
                FrameRatePreset::Fps60 => UiFrameRatePreset::Fps60,
            },
            max_bitrate_bps: plan.config.max_bitrate_bps,
            simulcast: plan.config.simulcast,
            preferred_backend: plan.config.preferred_backend.map(from_encoder_backend),
            include_system_audio: plan.config.include_system_audio,
            selected_capture_target_id: plan.config.capture_source_id.clone(),
            selected_audio_target_id: plan.config.audio_source_id.clone(),
        },
        selected_encoder_backend: from_encoder_backend(plan.selected_encoder.backend),
        selected_encoder_name: plan.selected_encoder.display_name.clone(),
        fallback_reason: plan.fallback_reason.clone(),
    }
}

fn from_connection_state(conn: &CallConnectionState) -> UiCallConnectionState {
    match conn {
        CallConnectionState::Idle => UiCallConnectionState::Idle,
        CallConnectionState::DiscoveringFocus => UiCallConnectionState::DiscoveringFocus,
        CallConnectionState::Joining => UiCallConnectionState::Joining,
        CallConnectionState::Connected => UiCallConnectionState::Connected,
        CallConnectionState::Reconnecting => UiCallConnectionState::Reconnecting,
        CallConnectionState::Failed(msg) => UiCallConnectionState::Failed(msg.clone()),
    }
}

pub fn from_call_telemetry(t: &CallTelemetry) -> UiCallTelemetry {
    UiCallTelemetry {
        video_codec: t.video_codec.map(from_video_codec),
        audio_codec: t.audio_codec.clone(),
        resolution: t.resolution,
        fps: t.fps,
        video_bitrate_kbps: t.video_bitrate_kbps,
        audio_bitrate_kbps: t.audio_bitrate_kbps,
        rtt_ms: t.rtt_ms,
        packet_loss_pct: t.packet_loss_pct,
        encoder_backend: t.encoder_backend.map(from_encoder_backend),
        encoder_implementation: t.encoder_implementation.clone(),
        e2ee_status: match &t.e2ee_status {
            CallE2eeStatus::Unencrypted => UiCallE2eeStatus::Unencrypted,
            CallE2eeStatus::NegotiatingKeys {
                keys_installed,
                expected_peers,
            } => UiCallE2eeStatus::NegotiatingKeys {
                keys_installed: *keys_installed,
                expected_peers: *expected_peers,
            },
            CallE2eeStatus::Locked {
                cipher,
                peers_verified,
            } => UiCallE2eeStatus::Locked {
                cipher: cipher.clone(),
                peers_verified: *peers_verified,
            },
            CallE2eeStatus::Error { reason } => UiCallE2eeStatus::Error {
                reason: reason.clone(),
            },
        },
        sample_timestamp_ms: t.sample_timestamp_ms,
        freeze_count_delta: t.freeze_count_delta,
        total_freeze_duration_ms_delta: t.total_freeze_duration_ms_delta,
        bandwidth_limited: t.bandwidth_limited,
    }
}

pub fn from_participant_state(p: &ParticipantState) -> UiParticipantState {
    UiParticipantState {
        participant_id: p.participant_id.clone(),
        user_id: p.user_id.clone(),
        device_id: p.device_id.clone(),
        display_name: p.display_name.clone(),
        audio: UiParticipantAudio {
            voice_volume: p.voice_gain,
            voice_muted: p.voice_locally_muted,
            stream_volume: p.screenshare_audio_gain,
            stream_muted: p.screenshare_audio_locally_muted,
            soundboard_muted: p.soundboard_muted,
        },
        is_speaking: p.is_speaking,
        mic_muted_remotely: p.mic_muted_remotely,
        has_screenshare_video: p.has_screenshare_video,
        screenshare_video_track_ids: p.screenshare_video_track_ids.clone(),
        screenshare_video_subscribed: p.screenshare_video_subscribed,
        has_screenshare_audio: p.has_screenshare_audio,
        screenshare_audio_track_ids: p.screenshare_audio_track_ids.clone(),
        screenshare_audio_subscribed: p.screenshare_audio_subscribed,
        e2ee_key_installed: p.e2ee_key_installed,
        testing_mic: p.testing_mic,
    }
}

const LOCAL_PREVIEW_POOL_MAX_BUFFERS: usize = 2;
const LOCAL_PREVIEW_POOL_MAX_BUFFER_BYTES: usize = 4 * 1024 * 1024;

/// Stream-local bounded buffer pool for downscaled local screenshare preview frames.
///
/// Recycled buffers are automatically discarded once the preview forwarder task and all
/// in-flight frames carrying the `UiVideoBufferRecycler` handle are dropped.
pub(crate) struct LocalPreviewBufferPool {
    buffers: Arc<StdMutex<Vec<Vec<u8>>>>,
    recycler: UiVideoBufferRecycler,
}

impl LocalPreviewBufferPool {
    fn new() -> Self {
        let buffers = Arc::new(StdMutex::new(Vec::with_capacity(
            LOCAL_PREVIEW_POOL_MAX_BUFFERS,
        )));
        let pool_ref = Arc::clone(&buffers);
        let recycler: UiVideoBufferRecycler = Arc::new(move |mut buf: Vec<u8>| {
            if buf.capacity() == 0 || buf.capacity() > LOCAL_PREVIEW_POOL_MAX_BUFFER_BYTES {
                return;
            }
            buf.clear();
            let mut guard = pool_ref.lock().unwrap_or_else(|e| e.into_inner());
            if guard.len() < LOCAL_PREVIEW_POOL_MAX_BUFFERS {
                guard.push(buf);
            }
        });
        Self { buffers, recycler }
    }

    fn take(&self) -> (Vec<u8>, UiVideoBufferRecycler) {
        let buf = self
            .buffers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .pop()
            .unwrap_or_default();
        (buf, Arc::clone(&self.recycler))
    }

    #[cfg(test)]
    fn pooled_len(&self) -> usize {
        self.buffers.lock().unwrap_or_else(|e| e.into_inner()).len()
    }
}

fn return_preview_buf(buf: Vec<u8>, recycler: UiVideoBufferRecycler) {
    if !buf.is_empty() {
        recycler(buf);
    }
}

pub fn convert_raw_video_frame(raw: RawVideoFrame) -> Option<UiVideoFrame> {
    let fmt = match raw.format() {
        PixelFormat::Nv12 => UiPixelFormat::Nv12,
        PixelFormat::I420 => UiPixelFormat::I420,
        PixelFormat::Bgra => UiPixelFormat::Bgra,
    };
    let width = raw.width();
    let height = raw.height();
    let strides = raw.strides();
    let ts = raw.timestamp_us();
    let (bytes, recycler) = raw.into_bytes_with_recycler();
    let ui_recycler = recycler.map(|r| r.into_inner());
    UiVideoFrame::new_with_recycler(fmt, width, height, strides, bytes, ts, ui_recycler).ok()
}

/// Computes aspect-preserving preview dimensions fitted within `max_w × max_h`,
/// rounding down to even values when `require_even` is true (`NV12` / `I420`).
///
/// Returns `None` on zero source/target dimensions or when even dimensions cannot fit.
pub fn compute_preview_dimensions(
    src_w: u32,
    src_h: u32,
    max_w: u32,
    max_h: u32,
    require_even: bool,
) -> Option<(u32, u32)> {
    if src_w == 0 || src_h == 0 || max_w == 0 || max_h == 0 {
        return None;
    }
    if require_even && (max_w < 2 || max_h < 2) {
        return None;
    }

    let (mut dst_w, mut dst_h) = if src_w <= max_w && src_h <= max_h {
        (src_w, src_h)
    } else {
        let w = u64::from(src_w);
        let h = u64::from(src_h);
        let mw = u64::from(max_w);
        let mh = u64::from(max_h);
        if w * mh >= h * mw {
            let scaled_h = ((h * mw + (w / 2)) / w).max(1) as u32;
            (max_w, scaled_h.min(max_h))
        } else {
            let scaled_w = ((w * mh + (h / 2)) / h).max(1) as u32;
            (scaled_w.min(max_w), max_h)
        }
    };

    if require_even {
        dst_w = (dst_w & !1).max(2).min(max_w & !1);
        dst_h = (dst_h & !1).max(2).min(max_h & !1);
    }

    Some((dst_w, dst_h))
}

struct PlaneSrc<'a> {
    data: &'a [u8],
    width: usize,
    height: usize,
    stride: usize,
}

struct PlaneDst<'a> {
    data: &'a mut [u8],
    width: usize,
    height: usize,
}

/// Pure-Rust fixed-point bilinear downscaler for packed 1/2/4-channel planes with arbitrary
/// `src.stride`, writing tightly packed rows into `dst.data`.
fn bilinear_downsample_plane(src: PlaneSrc<'_>, dst: PlaneDst<'_>, channels: usize) -> Option<()> {
    if src.width == 0 || src.height == 0 || dst.width == 0 || dst.height == 0 || channels == 0 {
        return None;
    }
    let min_src_row = src.width.checked_mul(channels)?;
    if src.stride < min_src_row {
        return None;
    }
    let required_src = (src.height - 1)
        .checked_mul(src.stride)?
        .checked_add(min_src_row)?;
    let required_dst = dst.width.checked_mul(channels)?.checked_mul(dst.height)?;
    if src.data.len() < required_src || dst.data.len() < required_dst {
        return None;
    }

    let mut x_coords = Vec::with_capacity(dst.width);
    let x_den = dst.width.saturating_sub(1).max(1) as u64;
    let x_num_max = src.width.saturating_sub(1) as u64;
    for dx in 0..dst.width {
        let sx_fp = ((dx as u64) * x_num_max * 65536) / x_den;
        let x0 = ((sx_fp >> 16) as usize).min(src.width - 1);
        let x1 = (x0 + 1).min(src.width - 1);
        let fx = ((sx_fp & 0xFFFF) >> 8) as u32;
        x_coords.push((x0 * channels, x1 * channels, fx));
    }

    let dst_row_bytes = dst.width * channels;
    let y_den = dst.height.saturating_sub(1).max(1) as u64;
    let y_num_max = src.height.saturating_sub(1) as u64;

    for dy in 0..dst.height {
        let sy_fp = ((dy as u64) * y_num_max * 65536) / y_den;
        let y0 = ((sy_fp >> 16) as usize).min(src.height - 1);
        let y1 = (y0 + 1).min(src.height - 1);
        let fy = ((sy_fp & 0xFFFF) >> 8) as u32;
        let inv_fy = 256 - fy;

        let row0 = &src.data[y0 * src.stride..y0 * src.stride + min_src_row];
        let row1 = &src.data[y1 * src.stride..y1 * src.stride + min_src_row];
        let out_row = &mut dst.data[dy * dst_row_bytes..(dy + 1) * dst_row_bytes];

        for (dx, &(x0_off, x1_off, fx)) in x_coords.iter().enumerate() {
            let inv_fx = 256 - fx;
            let dst_off = dx * channels;
            for c in 0..channels {
                let p00 = u32::from(row0[x0_off + c]);
                let p01 = u32::from(row0[x1_off + c]);
                let p10 = u32::from(row1[x0_off + c]);
                let p11 = u32::from(row1[x1_off + c]);
                let top = p00 * inv_fx + p01 * fx;
                let bot = p10 * inv_fx + p11 * fx;
                out_row[dst_off + c] = ((top * inv_fy + bot * fy + 32_768) >> 16) as u8;
            }
        }
    }

    Some(())
}

/// Converts a local screenshare preview [`RawVideoFrame`] into a [`UiVideoFrame`] bounded to
/// `<= 1024×576` while preserving aspect ratio (never affecting the published LiveKit broadcast).
#[allow(dead_code)] // Used by unpooled callers/tests; the call path uses the pooled variant.
pub fn convert_local_preview_frame(raw: RawVideoFrame) -> Option<UiVideoFrame> {
    convert_local_preview_frame_with_pool(raw, None)
}

/// Shared-frame variant used by the zero-copy `Arc<RawVideoFrame>` preview tee.
/// Downscales directly from `&RawVideoFrame` with zero clone for large frames.
pub(crate) fn convert_local_preview_frame_shared_with_pool(
    raw: &RawVideoFrame,
    pool: Option<&LocalPreviewBufferPool>,
) -> Option<UiVideoFrame> {
    if raw.width() <= LOCAL_PREVIEW_MAX_WIDTH && raw.height() <= LOCAL_PREVIEW_MAX_HEIGHT {
        return convert_local_preview_frame_with_pool(raw.clone(), pool);
    }
    convert_local_preview_frame_ref_with_pool(raw, pool)
}

/// Pooled variant of [`convert_local_preview_frame`] that reuses downscaled output allocations
/// from `pool` when provided.
pub(crate) fn convert_local_preview_frame_with_pool(
    raw: RawVideoFrame,
    pool: Option<&LocalPreviewBufferPool>,
) -> Option<UiVideoFrame> {
    let src_w = raw.width();
    let src_h = raw.height();
    if src_w == 0 || src_h == 0 {
        return None;
    }

    if src_w <= LOCAL_PREVIEW_MAX_WIDTH && src_h <= LOCAL_PREVIEW_MAX_HEIGHT {
        return convert_raw_video_frame(raw);
    }

    convert_local_preview_frame_ref_with_pool(&raw, pool)
}

fn convert_local_preview_frame_ref_with_pool(
    raw: &RawVideoFrame,
    pool: Option<&LocalPreviewBufferPool>,
) -> Option<UiVideoFrame> {
    let src_w = raw.width();
    let src_h = raw.height();
    if src_w == 0 || src_h == 0 {
        return None;
    }

    let fmt = raw.format();
    let (dst_w, dst_h) = compute_preview_dimensions(
        src_w,
        src_h,
        LOCAL_PREVIEW_MAX_WIDTH,
        LOCAL_PREVIEW_MAX_HEIGHT,
        fmt.requires_even_dimensions(),
    )?;
    let ts = raw.timestamp_us();

    match fmt {
        PixelFormat::Bgra => {
            let src = raw.plane(0)?;
            let row_bytes = (dst_w as usize).checked_mul(4)?;
            let total = row_bytes.checked_mul(dst_h as usize)?;
            let (mut out, recycler) = match pool {
                Some(pool) => {
                    let (buf, recycler) = pool.take();
                    (buf, Some(recycler))
                }
                None => (Vec::new(), None),
            };
            out.clear();
            out.resize(total, 0);
            let downscaled = bilinear_downsample_plane(
                PlaneSrc {
                    data: src,
                    width: src_w as usize,
                    height: src_h as usize,
                    stride: raw.stride(0) as usize,
                },
                PlaneDst {
                    data: &mut out,
                    width: dst_w as usize,
                    height: dst_h as usize,
                },
                4,
            );
            if downscaled.is_none() {
                if let Some(recycler) = recycler {
                    return_preview_buf(out, recycler);
                }
                return None;
            }
            UiVideoFrame::new_with_recycler(
                UiPixelFormat::Bgra,
                dst_w,
                dst_h,
                [dst_w * 4, 0, 0],
                out,
                ts,
                recycler,
            )
            .ok()
        }
        PixelFormat::Nv12 => {
            let src_y = raw.plane(0)?;
            let src_uv = raw.plane(1)?;
            let y_len = (dst_w as usize).checked_mul(dst_h as usize)?;
            let uv_w = (dst_w as usize) / 2;
            let uv_h = (dst_h as usize) / 2;
            let uv_len = dst_w as usize * uv_h;
            let (mut out, recycler) = match pool {
                Some(pool) => {
                    let (buf, recycler) = pool.take();
                    (buf, Some(recycler))
                }
                None => (Vec::new(), None),
            };
            out.clear();
            out.resize(y_len + uv_len, 0);
            let (out_y, out_uv) = out.split_at_mut(y_len);
            let luma = bilinear_downsample_plane(
                PlaneSrc {
                    data: src_y,
                    width: src_w as usize,
                    height: src_h as usize,
                    stride: raw.stride(0) as usize,
                },
                PlaneDst {
                    data: out_y,
                    width: dst_w as usize,
                    height: dst_h as usize,
                },
                1,
            );
            let chroma = if luma.is_some() {
                bilinear_downsample_plane(
                    PlaneSrc {
                        data: src_uv,
                        width: (src_w as usize) / 2,
                        height: (src_h as usize) / 2,
                        stride: raw.stride(1) as usize,
                    },
                    PlaneDst {
                        data: out_uv,
                        width: uv_w,
                        height: uv_h,
                    },
                    2,
                )
            } else {
                None
            };
            if luma.is_none() || chroma.is_none() {
                if let Some(recycler) = recycler {
                    return_preview_buf(out, recycler);
                }
                return None;
            }
            UiVideoFrame::new_with_recycler(
                UiPixelFormat::Nv12,
                dst_w,
                dst_h,
                [dst_w, dst_w, 0],
                out,
                ts,
                recycler,
            )
            .ok()
        }
        PixelFormat::I420 => {
            let src_y = raw.plane(0)?;
            let src_u = raw.plane(1)?;
            let src_v = raw.plane(2)?;
            let y_len = (dst_w as usize).checked_mul(dst_h as usize)?;
            let cw = (dst_w as usize) / 2;
            let ch = (dst_h as usize) / 2;
            let c_len = cw * ch;
            let (mut out, recycler) = match pool {
                Some(pool) => {
                    let (buf, recycler) = pool.take();
                    (buf, Some(recycler))
                }
                None => (Vec::new(), None),
            };
            out.clear();
            out.resize(y_len + c_len * 2, 0);
            let (out_y, out_uv) = out.split_at_mut(y_len);
            let (out_u, out_v) = out_uv.split_at_mut(c_len);
            let luma = bilinear_downsample_plane(
                PlaneSrc {
                    data: src_y,
                    width: src_w as usize,
                    height: src_h as usize,
                    stride: raw.stride(0) as usize,
                },
                PlaneDst {
                    data: out_y,
                    width: dst_w as usize,
                    height: dst_h as usize,
                },
                1,
            );
            let u_plane = if luma.is_some() {
                bilinear_downsample_plane(
                    PlaneSrc {
                        data: src_u,
                        width: (src_w as usize) / 2,
                        height: (src_h as usize) / 2,
                        stride: raw.stride(1) as usize,
                    },
                    PlaneDst {
                        data: out_u,
                        width: cw,
                        height: ch,
                    },
                    1,
                )
            } else {
                None
            };
            let v_plane = if u_plane.is_some() {
                bilinear_downsample_plane(
                    PlaneSrc {
                        data: src_v,
                        width: (src_w as usize) / 2,
                        height: (src_h as usize) / 2,
                        stride: raw.stride(2) as usize,
                    },
                    PlaneDst {
                        data: out_v,
                        width: cw,
                        height: ch,
                    },
                    1,
                )
            } else {
                None
            };
            if luma.is_none() || u_plane.is_none() || v_plane.is_none() {
                if let Some(recycler) = recycler {
                    return_preview_buf(out, recycler);
                }
                return None;
            }
            UiVideoFrame::new_with_recycler(
                UiPixelFormat::I420,
                dst_w,
                dst_h,
                [dst_w, dst_w / 2, dst_w / 2],
                out,
                ts,
                recycler,
            )
            .ok()
        }
    }
}

#[cfg(test)]
mod tests {
    use ratrix_media::{
        encoder_tradeoff_description, software_fallback_encoder, AudioDeviceDirection,
        EncoderBackend, HardwareCapabilities,
    };
    use ratrix_rtc::ParticipantAudioState;

    use super::*;

    #[cfg(target_os = "windows")]
    #[test]
    fn audio_device_merge_marks_only_the_probed_default_on_windows() {
        let dev = |name: &str, is_default: bool| AudioDeviceInfo {
            name: name.to_owned(),
            direction: AudioDeviceDirection::Output,
            is_default,
            node_name: None,
            is_virtual: false,
        };
        // WASAPI reports the communications default; cpal reports the console default.
        let merged = merge_audio_device_lists(
            vec![dev("USB Headset", true), dev("Speakers", false)],
            vec![dev("Speakers", true), dev("USB Headset", false)],
        );
        let defaults: Vec<&str> = merged
            .iter()
            .filter(|d| d.is_default)
            .map(|d| d.name.as_str())
            .collect();
        assert_eq!(defaults, ["USB Headset"]);
        assert_eq!(merged.len(), 2);

        // If the probe fails, cpal's default still counts.
        let fallback = merge_audio_device_lists(Vec::new(), vec![dev("Speakers", true)]);
        assert!(fallback[0].is_default);
    }

    fn gtx_1650_super_raw_caps() -> HardwareCapabilities {
        let hw = |backend, codecs: Vec<VideoCodec>| EncoderCapability {
            backend,
            display_name: format!("{backend:?}"),
            gpu_id: Some("dgpu".to_owned()),
            gpu_class: Some(GpuClass::Discrete),
            supported_codecs: codecs,
            vram_fps_tradeoff: encoder_tradeoff_description(backend, Some(GpuClass::Discrete))
                .to_owned(),
            is_hardware: true,
            available: true,
        };
        HardwareCapabilities {
            encoders: vec![
                hw(EncoderBackend::Nvenc, vec![VideoCodec::H264]),
                hw(
                    EncoderBackend::Vaapi,
                    vec![VideoCodec::H264, VideoCodec::Vp9],
                ),
                software_fallback_encoder(),
            ],
            ..Default::default()
        }
    }

    fn counting_probe(
        backends: Vec<EncoderBackend>,
    ) -> (RuntimeEncoderProbeFn, Arc<std::sync::atomic::AtomicUsize>) {
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = Arc::clone(&calls);
        let probe: RuntimeEncoderProbeFn = Arc::new(move || {
            counter.fetch_add(1, Ordering::SeqCst);
            backends.clone()
        });
        (probe, calls)
    }

    fn test_runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("tokio runtime")
    }

    // P01 T1-1: the libwebrtc probe must not run at construction (startup) and must run at most
    // once on demand, off the calling task via the blocking pool.
    #[test]
    fn lazy_runtime_encoder_probe_runs_at_most_once_on_demand() {
        let (probe, calls) = counting_probe(vec![EncoderBackend::Nvenc, EncoderBackend::Software]);
        let mut lazy = LazyRuntimeEncoders::new(probe);
        assert_eq!(calls.load(Ordering::SeqCst), 0, "probe ran at construction");
        assert!(lazy.resolved().is_none());

        let rt = test_runtime();
        let first = rt.block_on(lazy.resolve_once());
        assert_eq!(
            first,
            Some(vec![EncoderBackend::Nvenc, EncoderBackend::Software])
        );
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        for _ in 0..3 {
            assert_eq!(rt.block_on(lazy.resolve_once()), None);
        }
        assert_eq!(calls.load(Ordering::SeqCst), 1, "probe must be cached");
        assert_eq!(
            lazy.resolved(),
            Some(&[EncoderBackend::Nvenc, EncoderBackend::Software][..])
        );
    }

    #[test]
    fn lazy_runtime_encoder_probe_panic_falls_back_to_software_once() {
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = Arc::clone(&calls);
        let mut lazy = LazyRuntimeEncoders::new(Arc::new(move || {
            counter.fetch_add(1, Ordering::SeqCst);
            panic!("simulated libwebrtc probe failure");
        }));
        let rt = test_runtime();
        assert_eq!(
            rt.block_on(lazy.resolve_once()),
            Some(vec![EncoderBackend::Software])
        );
        assert_eq!(rt.block_on(lazy.resolve_once()), None);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    // The lazy path must yield exactly what the former eager startup path produced
    // (reconcile_hardware_with_runtime_encoders + coerce_persisted_prefs_for_hardware).
    #[test]
    fn lazy_reconciliation_matches_former_eager_startup_reconciliation() {
        let persisted = PersistedRtcPrefs {
            default_encoder_backend: Some(EncoderBackend::Vaapi),
            default_screenshare_codec: Some(VideoCodec::Av1),
            ..Default::default()
        };
        for runtime in [
            vec![EncoderBackend::Nvenc, EncoderBackend::Software],
            vec![EncoderBackend::Vaapi, EncoderBackend::Software],
            vec![EncoderBackend::Software],
        ] {
            let mut eager_prefs = persisted.clone();
            let eager_caps =
                reconcile_hardware_with_runtime_encoders(gtx_1650_super_raw_caps(), &runtime);
            let eager_changed = coerce_persisted_prefs_for_hardware(&mut eager_prefs, &eager_caps);

            let (probe, calls) = counting_probe(runtime.clone());
            let mut lazy = LazyRuntimeEncoders::new(probe);
            let backends = test_runtime()
                .block_on(lazy.resolve_once())
                .expect("first resolve");
            let mut lazy_prefs = persisted.clone();
            let (lazy_caps, lazy_changed) =
                reconcile_caps_and_prefs(gtx_1650_super_raw_caps(), &mut lazy_prefs, &backends);

            assert_eq!(calls.load(Ordering::SeqCst), 1);
            assert_eq!(lazy_caps, eager_caps, "runtime {runtime:?}");
            assert_eq!(lazy_prefs, eager_prefs, "runtime {runtime:?}");
            assert_eq!(lazy_changed, eager_changed);
            assert!(!lazy_caps.is_codec_selectable(VideoCodec::Av1));

            // Reconciling an already reconciled snapshot (e.g. after audio refresh) is stable.
            let mut again_prefs = lazy_prefs.clone();
            let (again_caps, again_changed) =
                reconcile_caps_and_prefs(lazy_caps.clone(), &mut again_prefs, &backends);
            assert_eq!(again_caps, lazy_caps);
            assert!(!again_changed);
        }
    }

    #[test]
    fn only_encoder_dependent_view_commands_trigger_runtime_probe() {
        let cfg = UiScreenshareConfig::default();
        for cmd in [
            RtcViewCommand::StartScreenshare(cfg.clone()),
            RtcViewCommand::UpdateScreenshare(cfg),
            RtcViewCommand::RefreshCaptureTargets,
            RtcViewCommand::ProbeRuntimeEncoders,
        ] {
            assert!(view_command_needs_runtime_encoders(&cmd), "{cmd:?}");
        }
        for cmd in [
            RtcViewCommand::JoinCall {
                room_id: "!r:x".to_owned(),
            },
            RtcViewCommand::ForceJoinCall {
                room_id: "!r:x".to_owned(),
            },
            RtcViewCommand::LeaveCall,
            RtcViewCommand::SetMicMuted(true),
            RtcViewCommand::SetMicMeterStreaming(true),
            RtcViewCommand::RefreshAudioDevices,
            RtcViewCommand::StopScreenshare,
            RtcViewCommand::DismissError,
            RtcViewCommand::Shutdown,
        ] {
            assert!(!view_command_needs_runtime_encoders(&cmd), "{cmd:?}");
        }
    }

    // Regression guard: startup (`start_rtc_host`) must never invoke the libwebrtc probe eagerly.
    #[test]
    fn start_rtc_host_defers_libwebrtc_runtime_encoder_probe() {
        let src = include_str!("rtc_host.rs");
        let start = src.find("pub fn start_rtc_host(").expect("start_rtc_host");
        let end = src
            .find("async fn run_rtc_host_loop(")
            .expect("run_rtc_host_loop");
        let body = &src[start..end];
        assert!(!body.contains("probe_livekit_runtime_encoders()"));
        assert!(!body.contains("reconcile_hardware_with_runtime_encoders("));
        assert!(body.contains("LazyRuntimeEncoders::new(Arc::new(probe_livekit_runtime_encoders))"));
    }

    #[test]
    fn dto_conversions_preserve_hardware_telemetry_and_participants() {
        let caps = HardwareCapabilities {
            gpus: vec![
                GpuInfo {
                    id: "igpu".to_owned(),
                    name: "Intel UHD".to_owned(),
                    vendor: GpuVendor::Intel,
                    vendor_id: 0x8086,
                    device_id: 0x9a49,
                    class: GpuClass::Integrated,
                    dedicated_vram_mb: None,
                    driver_name: Some("i915".to_owned()),
                    render_node: Some("/dev/dri/renderD128".to_owned()),
                },
                GpuInfo {
                    id: "dgpu".to_owned(),
                    name: "RTX 4070".to_owned(),
                    vendor: GpuVendor::Nvidia,
                    vendor_id: 0x10de,
                    device_id: 0x2786,
                    class: GpuClass::Discrete,
                    dedicated_vram_mb: Some(12288),
                    driver_name: Some("nvidia".to_owned()),
                    render_node: None,
                },
            ],
            encoders: vec![
                EncoderCapability {
                    backend: EncoderBackend::Vaapi,
                    display_name: "Intel VA-API".to_owned(),
                    gpu_id: Some("igpu".to_owned()),
                    gpu_class: Some(GpuClass::Integrated),
                    supported_codecs: vec![VideoCodec::H264, VideoCodec::Vp9],
                    vram_fps_tradeoff: encoder_tradeoff_description(
                        EncoderBackend::Vaapi,
                        Some(GpuClass::Integrated),
                    )
                    .to_owned(),
                    is_hardware: true,
                    available: true,
                },
                software_fallback_encoder(),
            ],
            audio_inputs: vec![AudioDeviceInfo {
                name: "USB Studio Mic".to_owned(),
                direction: AudioDeviceDirection::Input,
                is_default: true,
                node_name: None,
                is_virtual: false,
            }],
            audio_outputs: vec![AudioDeviceInfo {
                name: "Studio Headphones".to_owned(),
                direction: AudioDeviceDirection::Output,
                is_default: true,
                node_name: None,
                is_virtual: false,
            }],
        };

        let ui_caps = from_hardware_caps(&caps);
        assert!(ui_caps.should_prompt_gpu_selection);
        assert_eq!(ui_caps.recommended_ui_gpu_id.as_deref(), Some("igpu"));
        assert_eq!(ui_caps.audio_inputs.len(), 1);
        assert_eq!(ui_caps.audio_inputs[0].name, "USB Studio Mic");
        assert_eq!(ui_caps.audio_outputs.len(), 1);
        assert_eq!(ui_caps.audio_outputs[0].name, "Studio Headphones");
        assert_eq!(
            ui_caps
                .available_encoders_for_codec(UiVideoCodec::Vp9)
                .len(),
            2
        );
        assert_eq!(
            ui_caps
                .available_encoders_for_codec(UiVideoCodec::Av1)
                .len(),
            0
        );

        let telemetry = CallTelemetry {
            video_codec: Some(VideoCodec::Vp9),
            audio_codec: "opus".to_owned(),
            resolution: Some((2560, 1440)),
            fps: 60.0,
            video_bitrate_kbps: 10_000,
            audio_bitrate_kbps: 96,
            rtt_ms: Some(18),
            packet_loss_pct: 0.2,
            encoder_backend: Some(EncoderBackend::Vaapi),
            encoder_implementation: Some("VAAPI".to_owned()),
            e2ee_status: CallE2eeStatus::Locked {
                cipher: "AES-GCM".to_owned(),
                peers_verified: 2,
            },
            sample_timestamp_ms: 42,
            ..CallTelemetry::default()
        };
        let ui_tel = from_call_telemetry(&telemetry);
        assert_eq!(ui_tel.video_codec, Some(UiVideoCodec::Vp9));
        assert_eq!(ui_tel.e2ee_status.tag(), "[E2EE: LOCKED]");
        assert_eq!(ui_tel.encoder_backend, Some(UiEncoderBackend::Vaapi));

        let part = ParticipantState {
            participant_id: "@bob:hs:DEV".to_owned(),
            user_id: "@bob:hs".to_owned(),
            device_id: "DEV".to_owned(),
            display_name: "Bob".to_owned(),
            audio: ParticipantAudioState {
                voice_volume: 1.4,
                voice_muted: false,
                stream_volume: 0.6,
                stream_muted: true,
            },
            voice_gain: 1.4,
            voice_locally_muted: false,
            screenshare_audio_gain: 0.6,
            screenshare_audio_locally_muted: true,
            soundboard_muted: true,
            is_speaking: true,
            mic_muted_remotely: false,
            has_screenshare_video: true,
            screenshare_video_track_ids: vec!["TR_BOB_1".to_owned()],
            screenshare_video_subscribed: true,
            has_screenshare_audio: true,
            screenshare_audio_track_ids: vec!["TR_BOB_AUD_1".to_owned()],
            screenshare_audio_subscribed: true,
            e2ee_key_installed: true,
            testing_mic: false,
        };
        let ui_part = from_participant_state(&part);
        assert_eq!(ui_part.audio.voice_volume, 1.4);
        assert_eq!(ui_part.voice_gain(), 1.4);
        assert!(!ui_part.voice_locally_muted());
        assert_eq!(ui_part.screenshare_audio_gain(), 0.6);
        assert!(ui_part.audio.stream_muted);
        assert!(ui_part.screenshare_audio_locally_muted());
        assert!(ui_part.audio.soundboard_muted);
        assert!(ui_part.e2ee_key_installed);
    }

    #[test]
    fn decoded_clip_lru_evicts_by_entry_count_and_byte_budget() {
        let mut lru = DecodedClipLru::new(2, 1024);
        let mk = |floats: usize| {
            Arc::new(DecodedSoundClip {
                samples_48k_stereo: Arc::from(vec![0.1f32; floats]),
                duration_ms: 100,
            })
        };

        // 100 floats = 400 bytes each
        lru.insert("mxc://hs/1".to_owned(), mk(100));
        lru.insert("mxc://hs/2".to_owned(), mk(100));
        assert!(lru.get("mxc://hs/1").is_some()); // bumps 1 to MRU; 2 is LRU
        lru.insert("mxc://hs/3".to_owned(), mk(100)); // evicts 2 by max_entries=2
        assert!(lru.get("mxc://hs/2").is_none());
        assert!(lru.get("mxc://hs/1").is_some());

        // 200 floats = 800 bytes; 400 + 800 = 1200 > 1024 -> evicts LRU ("mxc://hs/3")
        lru.insert("mxc://hs/4".to_owned(), mk(200));
        assert!(lru.get("mxc://hs/3").is_none());
        assert!(lru.get("mxc://hs/4").is_some());
    }

    #[test]
    fn raw_video_frame_converts_to_ui_video_frame_for_all_formats() {
        let nv12 = RawVideoFrame::from_planes(
            PixelFormat::Nv12,
            4,
            4,
            &[(&[16u8; 16], 4), (&[128u8; 8], 4)],
            11,
        )
        .unwrap();
        let ui_nv12 = convert_raw_video_frame(nv12).unwrap();
        assert_eq!(ui_nv12.format(), UiPixelFormat::Nv12);
        assert_eq!(ui_nv12.plane(0).unwrap().len(), 16);
        assert_eq!(ui_nv12.plane(1).unwrap().len(), 8);

        let i420 = RawVideoFrame::from_planes(
            PixelFormat::I420,
            4,
            4,
            &[(&[16u8; 16], 4), (&[128u8; 4], 2), (&[128u8; 4], 2)],
            22,
        )
        .unwrap();
        let ui_i420 = convert_raw_video_frame(i420).unwrap();
        assert_eq!(ui_i420.format(), UiPixelFormat::I420);
        assert_eq!(ui_i420.plane(2).unwrap().len(), 4);

        let bgra =
            RawVideoFrame::new(PixelFormat::Bgra, 3, 2, [12, 0, 0], vec![0x77; 24], 33).unwrap();
        let ui_bgra = convert_raw_video_frame(bgra).unwrap();
        assert_eq!(ui_bgra.format(), UiPixelFormat::Bgra);
        assert_eq!(ui_bgra.timestamp_us(), 33);
    }

    #[test]
    fn convert_raw_video_frame_preserves_dimensions_and_planes_zero_copy() {
        let buf = vec![0xA5u8; 64 * 4 * 32];
        let orig_ptr = buf.as_ptr();
        let raw = RawVideoFrame::new(PixelFormat::Bgra, 64, 32, [64 * 4, 0, 0], buf, 777).unwrap();
        let ui = convert_raw_video_frame(raw).unwrap();
        assert_eq!(ui.width(), 64);
        assert_eq!(ui.height(), 32);
        assert_eq!(ui.stride(0), 64 * 4);
        assert_eq!(ui.timestamp_us(), 777);
        assert_eq!(ui.plane(0).unwrap().as_ptr(), orig_ptr);
    }

    #[test]
    fn capture_target_discovery_starts_lazy_until_first_refresh() {
        let selection = StdMutex::new(CaptureSelectionState::default());
        assert!(needs_lazy_target_discovery(&selection));
        selection.lock().unwrap().targets_discovered = true;
        assert!(!needs_lazy_target_discovery(&selection));
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn linux_pipewire_init_and_audio_target_discovery_do_not_hit_webrtc_stubs() {
        ratrix_media::linux::ensure_pipewire_init();
        let targets = PlatformAppAudioCapture
            .list_targets()
            .await
            .expect("PipeWire audio target discovery should succeed cleanly");
        assert!(
            targets
                .iter()
                .any(|t| matches!(t.target, AppAudioTarget::SystemLoopback)),
            "SystemLoopback target must always be returned"
        );
    }

    #[test]
    fn compute_preview_dimensions_preserves_aspect_even_yuv_and_guards_zero() {
        assert_eq!(compute_preview_dimensions(0, 1080, 1024, 576, true), None);
        assert_eq!(compute_preview_dimensions(1920, 0, 1024, 576, false), None);
        assert_eq!(compute_preview_dimensions(1920, 1080, 0, 576, false), None);
        assert_eq!(compute_preview_dimensions(1920, 1080, 1, 576, true), None);

        assert_eq!(
            compute_preview_dimensions(1920, 1080, 1024, 576, true),
            Some((1024, 576))
        );
        assert_eq!(
            compute_preview_dimensions(2560, 1440, 1024, 576, true),
            Some((1024, 576))
        );
        assert_eq!(
            compute_preview_dimensions(3440, 1440, 1024, 576, true),
            Some((1024, 428))
        );
        assert_eq!(
            compute_preview_dimensions(1920, 1200, 1024, 576, true),
            Some((922, 576))
        );
        assert_eq!(
            compute_preview_dimensions(1080, 1920, 1024, 576, true),
            Some((324, 576))
        );
        assert_eq!(
            compute_preview_dimensions(800, 450, 1024, 576, true),
            Some((800, 450))
        );
    }

    #[test]
    fn convert_local_preview_frame_downscales_bgra_nv12_and_i420_with_padded_strides() {
        // 1. Padded 1920x1080 BGRA -> 1024x576 BGRA preserving pixel color.
        let bgra_stride = 1920 * 4 + 64;
        let mut bgra_buf = vec![0u8; bgra_stride * 1080];
        for row in 0..1080 {
            let row_slice = &mut bgra_buf[row * bgra_stride..row * bgra_stride + 1920 * 4];
            let (chunks, _) = row_slice.as_chunks_mut::<4>();
            for px in chunks {
                px.copy_from_slice(&[12, 34, 210, 0]);
            }
        }
        let bgra_raw = RawVideoFrame::new(
            PixelFormat::Bgra,
            1920,
            1080,
            [bgra_stride as u32, 0, 0],
            bgra_buf,
            101,
        )
        .unwrap();
        let bgra_ui = convert_local_preview_frame(bgra_raw).unwrap();
        assert_eq!((bgra_ui.width(), bgra_ui.height()), (1024, 576));
        assert_eq!(bgra_ui.stride(0), 1024 * 4);
        assert_eq!(bgra_ui.timestamp_us(), 101);
        assert_eq!(&bgra_ui.plane(0).unwrap()[0..4], &[12, 34, 210, 0]);

        // 2. Padded 1920x1080 NV12 -> 1024x576 NV12 preserving Y and UV planes.
        let nv12_y_stride = 2048usize;
        let nv12_uv_stride = 2048usize;
        let mut nv12_y = vec![0u8; nv12_y_stride * 1080];
        for r in 0..1080 {
            nv12_y[r * nv12_y_stride..r * nv12_y_stride + 1920].fill(63);
        }
        let mut nv12_uv = vec![0u8; nv12_uv_stride * 540];
        for r in 0..540 {
            let (pairs, _) =
                nv12_uv[r * nv12_uv_stride..r * nv12_uv_stride + 1920].as_chunks_mut::<2>();
            for pair in pairs {
                pair[0] = 102;
                pair[1] = 240;
            }
        }
        let nv12_raw = RawVideoFrame::from_planes(
            PixelFormat::Nv12,
            1920,
            1080,
            &[
                (&nv12_y, nv12_y_stride as u32),
                (&nv12_uv, nv12_uv_stride as u32),
            ],
            202,
        )
        .unwrap();
        let nv12_ui = convert_local_preview_frame(nv12_raw).unwrap();
        assert_eq!((nv12_ui.width(), nv12_ui.height()), (1024, 576));
        assert_eq!(nv12_ui.plane(0).unwrap().len(), 1024 * 576);
        assert_eq!(nv12_ui.plane(1).unwrap().len(), 1024 * 288);
        assert_eq!(nv12_ui.plane(0).unwrap()[0], 63);
        assert_eq!(&nv12_ui.plane(1).unwrap()[0..2], &[102, 240]);

        // 3. Padded 1920x1080 I420 -> 1024x576 I420.
        let i420_y_stride = 2048usize;
        let i420_uv_stride = 1024usize;
        let mut i420_y = vec![0u8; i420_y_stride * 1080];
        for r in 0..1080 {
            i420_y[r * i420_y_stride..r * i420_y_stride + 1920].fill(32);
        }
        let mut i420_u = vec![0u8; i420_uv_stride * 540];
        let mut i420_v = vec![0u8; i420_uv_stride * 540];
        for r in 0..540 {
            i420_u[r * i420_uv_stride..r * i420_uv_stride + 960].fill(240);
            i420_v[r * i420_uv_stride..r * i420_uv_stride + 960].fill(118);
        }
        let i420_raw = RawVideoFrame::from_planes(
            PixelFormat::I420,
            1920,
            1080,
            &[
                (&i420_y, i420_y_stride as u32),
                (&i420_u, i420_uv_stride as u32),
                (&i420_v, i420_uv_stride as u32),
            ],
            303,
        )
        .unwrap();
        let i420_ui = convert_local_preview_frame(i420_raw).unwrap();
        assert_eq!((i420_ui.width(), i420_ui.height()), (1024, 576));
        assert_eq!(i420_ui.plane(0).unwrap()[0], 32);
        assert_eq!(i420_ui.plane(1).unwrap()[0], 240);
        assert_eq!(i420_ui.plane(2).unwrap()[0], 118);

        // 4. <= 1024x576 passthrough remains zero-copy when Arc refcount == 1.
        let small = vec![0x5Au8; 640 * 4 * 360];
        let small_ptr = small.as_ptr();
        let small_raw =
            RawVideoFrame::new(PixelFormat::Bgra, 640, 360, [640 * 4, 0, 0], small, 404).unwrap();
        let small_ui = convert_local_preview_frame(small_raw).unwrap();
        assert_eq!((small_ui.width(), small_ui.height()), (640, 360));
        assert_eq!(small_ui.plane(0).unwrap().as_ptr(), small_ptr);
    }

    #[tokio::test]
    async fn lazy_soundboard_state_stays_unopened_on_connect_opens_on_first_clip_and_handles_leave_race(
    ) {
        use std::sync::atomic::AtomicUsize;

        struct MockSoundboardLog {
            played: Arc<StdMutex<Vec<(u64, String)>>>,
            volume_bits: Arc<StdMutex<Vec<f32>>>,
            deafened_states: Arc<StdMutex<Vec<bool>>>,
            stopped: Arc<AtomicUsize>,
        }

        struct MockSoundboard {
            played: Arc<StdMutex<Vec<(u64, String)>>>,
            volume_bits: Arc<StdMutex<Vec<f32>>>,
            deafened_states: Arc<StdMutex<Vec<bool>>>,
            stopped: Arc<AtomicUsize>,
        }

        impl MockSoundboard {
            fn new() -> (Self, MockSoundboardLog) {
                let played = Arc::new(StdMutex::new(Vec::new()));
                let volume_bits = Arc::new(StdMutex::new(Vec::new()));
                let deafened_states = Arc::new(StdMutex::new(Vec::new()));
                let stopped = Arc::new(AtomicUsize::new(0));
                (
                    Self {
                        played: Arc::clone(&played),
                        volume_bits: Arc::clone(&volume_bits),
                        deafened_states: Arc::clone(&deafened_states),
                        stopped: Arc::clone(&stopped),
                    },
                    MockSoundboardLog {
                        played,
                        volume_bits,
                        deafened_states,
                        stopped,
                    },
                )
            }
        }

        impl SoundboardOutputBackend for MockSoundboard {
            fn play_clip(&self, _clip: Arc<DecodedSoundClip>, sender_key: u64) {
                self.played
                    .lock()
                    .unwrap()
                    .push((sender_key, "played".to_owned()));
            }
            fn mute_sender_now(&self, _sender_key: u64) {}
            fn stop_all(&self) {}
            fn set_master_volume(&self, volume: f32) {
                self.volume_bits.lock().unwrap().push(volume);
            }
            fn set_deafened(&self, deafened: bool) {
                self.deafened_states.lock().unwrap().push(deafened);
            }
            fn stop_async(&mut self) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
                let s = Arc::clone(&self.stopped);
                Box::pin(async move {
                    s.fetch_add(1, Ordering::SeqCst);
                })
            }
        }

        let (evt_tx, evt_rx) = flume::bounded::<RtcViewEvent>(16);
        let mk_job = |uid: &str, shortcode: &str, is_local: bool| DecodedPlayJob {
            url: format!("mxc://hs/{shortcode}"),
            shortcode: shortcode.to_owned(),
            sender_participant_id: format!("{uid}:DEV"),
            sender_user_id: uid.to_owned(),
            is_local,
            clip: Arc::new(DecodedSoundClip {
                samples_48k_stereo: Arc::from(vec![0.0_f32; 96]),
                duration_ms: 10,
            }),
        };

        // 1. Connect -> Unopened; LeaveCall while Unopened is a clean no-op.
        let mut slot = LazySoundboardSlot::<MockSoundboard>::new(0.8, false, None);
        assert!(slot.needs_open());
        slot.reset().await;
        assert!(slot.needs_open());

        // 2. Changes while Unopened persist and apply when first clip opens.
        slot.set_deafened(true);
        slot.set_master_volume(0.35);
        assert!(!slot.update_output_device(Some("Headset".to_owned())).await);
        assert!(slot.needs_open());

        // First clip triggers Opening and queues both remote and local clips while opening.
        let (open_gen, vol, deaf, dev) =
            slot.begin_open().expect("transitions Unopened -> Opening");
        assert!((vol - 0.35).abs() < f32::EPSILON);
        assert!(deaf);
        assert_eq!(dev.as_deref(), Some("Headset"));
        assert!(!slot.needs_open());

        slot.enqueue_or_play(mk_job("@bob:hs", "airhorn", false), &evt_tx);
        slot.enqueue_or_play(mk_job("@alice:hs", "localpad", true), &evt_tx);

        let (mock1, log1) = MockSoundboard::new();
        let muted_users = std::collections::BTreeSet::new();
        let stale = slot.on_open_completed(open_gen, Ok(mock1), true, &muted_users, &evt_tx);
        assert!(stale.is_none());
        assert_eq!(log1.deafened_states.lock().unwrap().as_slice(), &[true]);
        assert_eq!(log1.volume_bits.lock().unwrap().as_slice(), &[0.35]);
        assert_eq!(log1.played.lock().unwrap().len(), 2);
        assert!(matches!(
            evt_rx.try_recv(),
            Ok(RtcViewEvent::SoundboardPlaybackStarted { .. })
        ));
        assert!(matches!(
            evt_rx.try_recv(),
            Ok(RtcViewEvent::SoundboardPlaybackStarted { .. })
        ));

        // LeaveCall stops Ready handle cleanly and reverts to Unopened.
        slot.reset().await;
        assert_eq!(log1.stopped.load(Ordering::SeqCst), 1);
        assert!(slot.needs_open());

        // 3. Race: LeaveCall occurs while Opening -> stale completed handle is returned for stop.
        let (stale_gen, _, _, _) = slot.begin_open().unwrap();
        slot.reset().await;
        let (mock2, log2) = MockSoundboard::new();
        let stale_handle =
            slot.on_open_completed(stale_gen, Ok(mock2), false, &muted_users, &evt_tx);
        assert!(stale_handle.is_some());
        assert!(log2.played.lock().unwrap().is_empty());
        stale_handle.unwrap().stop_async().await;
    }

    #[test]
    fn merge_core_rtc_state_propagates_screenshare_audio_flags() {
        let caps = HardwareCapabilities::default();
        let prefs = PersistedRtcPrefs::default();
        let mut core = RtcState::new(caps.clone());
        core.local_screenshare_audio_active = true;
        core.participants.insert(
            "@bob:hs:BDEV".to_owned(),
            ParticipantState {
                participant_id: "@bob:hs:BDEV".to_owned(),
                user_id: "@bob:hs".to_owned(),
                device_id: "BDEV".to_owned(),
                display_name: "Bob".to_owned(),
                audio: ParticipantAudioState::default(),
                voice_gain: 1.0,
                voice_locally_muted: false,
                screenshare_audio_gain: 1.0,
                screenshare_audio_locally_muted: false,
                is_speaking: false,
                mic_muted_remotely: false,
                has_screenshare_video: true,
                screenshare_video_track_ids: Vec::new(),
                screenshare_video_subscribed: true,
                has_screenshare_audio: true,
                screenshare_audio_track_ids: Vec::new(),
                screenshare_audio_subscribed: true,
                e2ee_key_installed: true,
                soundboard_muted: false,
                testing_mic: false,
            },
        );

        let mut ui = UiRtcState::default();
        assert!(!ui.local_screenshare_audio_active);
        merge_core_rtc_state(&mut ui, &core, &caps, &prefs, &None);
        assert!(ui.local_screenshare_audio_active);
        assert!(ui.participants["@bob:hs:BDEV"].has_screenshare_audio);
    }

    #[tokio::test]
    async fn sync_host_ptt_session_activates_on_join_and_connected_when_ptt_configured() {
        use std::sync::atomic::AtomicUsize;

        struct MockPttBackend {
            starts: AtomicUsize,
            stops: Arc<AtomicUsize>,
        }

        struct MockPttSession {
            bound: Option<String>,
            stops: Arc<AtomicUsize>,
        }

        impl HostPttSessionHandle for MockPttSession {
            fn bound_trigger(&self) -> Option<&str> {
                self.bound.as_deref()
            }

            fn stop_async(&mut self) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
                let stops = Arc::clone(&self.stops);
                Box::pin(async move {
                    stops.fetch_add(1, Ordering::SeqCst);
                })
            }
        }

        impl HostPttBackend for MockPttBackend {
            type Session = MockPttSession;

            async fn start(&self, shortcut: PttShortcutSpec) -> Result<Self::Session, MediaError> {
                self.starts.fetch_add(1, Ordering::SeqCst);
                Ok(MockPttSession {
                    bound: shortcut.preferred_trigger,
                    stops: Arc::clone(&self.stops),
                })
            }
        }

        let backend = MockPttBackend {
            starts: AtomicUsize::new(0),
            stops: Arc::new(AtomicUsize::new(0)),
        };
        let mut ptt_config = UiPttConfig::default();
        let mut ptt_session = None;

        // VAD mode does not start PTT even when should_run = true.
        sync_host_ptt_session_with(
            &backend,
            VoiceInputMode::VoiceActivity {
                threshold_dbfs: -42.0,
                holdover_ms: 250,
                auto_sensitivity: true,
            },
            true,
            &mut ptt_config,
            &mut ptt_session,
        )
        .await;
        assert!(ptt_session.is_none());
        assert_eq!(backend.starts.load(Ordering::SeqCst), 0);
        assert_eq!(ptt_config.backend_status, "STANDBY");

        // JoinCall / Connected with PushToTalk activates PTT listener immediately.
        let ptt_mode = VoiceInputMode::PushToTalk {
            release_delay_ms: 120,
        };
        sync_host_ptt_session_with(&backend, ptt_mode, true, &mut ptt_config, &mut ptt_session)
            .await;
        assert!(ptt_session.is_some());
        assert_eq!(backend.starts.load(Ordering::SeqCst), 1);
        assert_eq!(ptt_config.backend_status, "ACTIVE");

        // Connected transition while already active does not double-start.
        sync_host_ptt_session_with(&backend, ptt_mode, true, &mut ptt_config, &mut ptt_session)
            .await;
        assert_eq!(backend.starts.load(Ordering::SeqCst), 1);

        // LeaveCall / mode switch stops PTT cleanly.
        sync_host_ptt_session_with(&backend, ptt_mode, false, &mut ptt_config, &mut ptt_session)
            .await;
        assert!(ptt_session.is_none());
        assert_eq!(backend.stops.load(Ordering::SeqCst), 1);
        assert_eq!(ptt_config.backend_status, "STANDBY");
    }

    #[tokio::test]
    async fn lazy_soundboard_slot_resets_when_ready_handle_dies() {
        struct DyingSoundboard {
            alive: Arc<AtomicBool>,
            stopped: Arc<AtomicBool>,
        }

        impl SoundboardOutputBackend for DyingSoundboard {
            fn play_clip(&self, _clip: Arc<DecodedSoundClip>, _sender_key: u64) {}
            fn mute_sender_now(&self, _sender_key: u64) {}
            fn stop_all(&self) {}
            fn set_master_volume(&self, _volume: f32) {}
            fn set_deafened(&self, _deafened: bool) {}
            fn is_alive(&self) -> bool {
                self.alive.load(Ordering::Acquire)
            }
            fn stop_async(&mut self) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
                let s = Arc::clone(&self.stopped);
                Box::pin(async move {
                    s.store(true, Ordering::Release);
                })
            }
        }

        let (evt_tx, _evt_rx) = flume::bounded::<RtcViewEvent>(8);
        let mut slot = LazySoundboardSlot::<DyingSoundboard>::new(0.8, false, None);
        let (open_gen, _, _, _) = slot.begin_open().unwrap();
        let alive = Arc::new(AtomicBool::new(true));
        let stopped = Arc::new(AtomicBool::new(false));
        let handle = DyingSoundboard {
            alive: Arc::clone(&alive),
            stopped: Arc::clone(&stopped),
        };
        let muted = std::collections::BTreeSet::new();
        assert!(slot
            .on_open_completed(open_gen, Ok(handle), true, &muted, &evt_tx)
            .is_none());
        assert!(!slot.needs_open());
        assert!(slot.reset_if_dead().is_none());

        // Simulate audio device disconnect killing the background soundboard thread.
        alive.store(false, Ordering::Release);
        let mut dead = slot
            .reset_if_dead()
            .expect("dead Ready handle must reset slot to Unopened");
        assert!(slot.needs_open());
        dead.stop_async().await;
        assert!(stopped.load(Ordering::Acquire));
    }

    #[test]
    fn portal_restore_token_cleared_on_fresh_start_and_stop_but_preserved_for_update() {
        let selection = Arc::new(StdMutex::new(CaptureSelectionState {
            restore_token: Some("tok-window-1".to_owned()),
            reuse_restore_token_once: false,
            ..Default::default()
        }));
        let provider = PlatformScreenshareProvider::new(Arc::clone(&selection));

        // 1. Fresh StartScreenshare (reuse_restore_token_once == false) must NOT reuse stale token
        //    so the Wayland portal picker opens for window <-> monitor switching.
        let (_, tok_fresh) = provider.resolve_video_target();
        assert_eq!(tok_fresh, None);

        // 2. Mid-share UpdateScreenshare arms reuse_restore_token_once -> consumes token once.
        lock_unpoisoned(&selection).reuse_restore_token_once = true;
        let (_, tok_update) = provider.resolve_video_target();
        assert_eq!(tok_update.as_deref(), Some("tok-window-1"));
        // Subsequent resolve without re-arming returns None.
        let (_, tok_after) = provider.resolve_video_target();
        assert_eq!(tok_after, None);

        // 3. Explicit StopScreenshare / external portal detach clears cached token completely.
        lock_unpoisoned(&selection).reuse_restore_token_once = true;
        clear_portal_restore_token(&selection);
        let (_, tok_cleared) = provider.resolve_video_target();
        assert_eq!(tok_cleared, None);
        assert!(lock_unpoisoned(&selection).restore_token.is_none());
    }

    #[test]
    fn convert_local_preview_frame_with_pool_reuses_buffers_across_formats_and_drops_cleanly() {
        let pool = LocalPreviewBufferPool::new();

        // 1920x1080 BGRA -> 1024x576
        let bgra_raw = RawVideoFrame::new(
            PixelFormat::Bgra,
            1920,
            1080,
            [1920 * 4, 0, 0],
            vec![0x40u8; 1920 * 4 * 1080],
            1,
        )
        .unwrap();
        let bgra_ui = convert_local_preview_frame_with_pool(bgra_raw, Some(&pool)).unwrap();
        let ptr = bgra_ui.plane(0).unwrap().as_ptr();
        drop(bgra_ui);
        assert_eq!(pool.pooled_len(), 1);

        // 1920x1080 NV12 -> 1024x576 reuses same buffer pointer
        let nv12_y = vec![0x50u8; 1920 * 1080];
        let nv12_uv = vec![0x60u8; 1920 * 540];
        let nv12_raw = RawVideoFrame::from_planes(
            PixelFormat::Nv12,
            1920,
            1080,
            &[(&nv12_y, 1920), (&nv12_uv, 1920)],
            2,
        )
        .unwrap();
        let nv12_ui = convert_local_preview_frame_with_pool(nv12_raw, Some(&pool)).unwrap();
        assert_eq!(
            nv12_ui.plane(0).unwrap().as_ptr(),
            ptr,
            "NV12 preview must reuse pooled BGRA buffer"
        );
        drop(nv12_ui);
        assert_eq!(pool.pooled_len(), 1);

        // 1920x1080 I420 -> 1024x576 reuses same buffer pointer
        let i420_y = vec![0x70u8; 1920 * 1080];
        let i420_u = vec![0x80u8; 960 * 540];
        let i420_v = vec![0x90u8; 960 * 540];
        let i420_raw = RawVideoFrame::from_planes(
            PixelFormat::I420,
            1920,
            1080,
            &[(&i420_y, 1920), (&i420_u, 960), (&i420_v, 960)],
            3,
        )
        .unwrap();
        let i420_ui = convert_local_preview_frame_with_pool(i420_raw, Some(&pool)).unwrap();
        assert_eq!(
            i420_ui.plane(0).unwrap().as_ptr(),
            ptr,
            "I420 preview must reuse pooled buffer"
        );
        drop(i420_ui);
        assert_eq!(pool.pooled_len(), 1);

        // Cap = 2.
        let mut live = Vec::new();
        for _ in 0..4 {
            let raw = RawVideoFrame::new(
                PixelFormat::Bgra,
                1920,
                1080,
                [1920 * 4, 0, 0],
                vec![0u8; 1920 * 4 * 1080],
                4,
            )
            .unwrap();
            live.push(convert_local_preview_frame_with_pool(raw, Some(&pool)).unwrap());
        }
        drop(live);
        assert_eq!(pool.pooled_len(), LOCAL_PREVIEW_POOL_MAX_BUFFERS);

        // Drop cleanup.
        let weak = Arc::downgrade(&pool.buffers);
        drop(pool);
        assert!(weak.upgrade().is_none());
    }

    #[test]
    fn audio_device_watch_state_handles_default_pinned_fallback_and_return() {
        let dev = |name: &str, is_default: bool, direction: AudioDeviceDirection| AudioDeviceInfo {
            name: name.to_owned(),
            direction,
            is_default,
            node_name: None,
            is_virtual: false,
        };
        let alpha_and_default = vec![
            dev("Alpha Mic", false, AudioDeviceDirection::Input),
            dev("Zeta EasyEffects", true, AudioDeviceDirection::Input),
        ];
        assert_eq!(
            default_device_name(&alpha_and_default).as_deref(),
            Some("Zeta EasyEffects")
        );
        let dummy_and_real = vec![
            AudioDeviceInfo {
                name: "Dummy Output".to_owned(),
                direction: AudioDeviceDirection::Output,
                is_default: true,
                node_name: Some("auto_null".to_owned()),
                is_virtual: true,
            },
            dev("USB Speakers", false, AudioDeviceDirection::Output),
        ];
        assert_eq!(
            default_device_name(&dummy_and_real).as_deref(),
            Some("USB Speakers")
        );
        let initial_out = vec![
            dev("Speakers", true, AudioDeviceDirection::Output),
            dev("USB Headset", false, AudioDeviceDirection::Output),
        ];
        let mut state = AudioDeviceWatchState::from_devices(&[], &initial_out);

        // 0. Repeating a DefaultChanged event for the same already-active default emits no notice.
        let noop_same_default = state.evaluate(
            &AudioDeviceChangeEvent {
                direction: AudioDeviceDirection::Output,
                kind: AudioDeviceChangeKind::DefaultChanged,
                device_id: Some("Speakers".to_owned()),
            },
            None,
            None,
            &[],
            &initial_out,
        );
        assert!(noop_same_default.is_empty());

        // 1. System Default auto-switches immediately and carries previous_device for [Revert].
        let switched_out = vec![
            dev("Speakers", false, AudioDeviceDirection::Output),
            dev("USB Headset", true, AudioDeviceDirection::Output),
        ];
        let actions = state.evaluate(
            &AudioDeviceChangeEvent {
                direction: AudioDeviceDirection::Output,
                kind: AudioDeviceChangeKind::DefaultChanged,
                device_id: Some("USB Headset".to_owned()),
            },
            None,
            None,
            &[],
            &switched_out,
        );
        assert_eq!(actions.len(), 1);
        assert_eq!(actions[0].rebind_to, Some(None));
        assert_eq!(
            actions[0].notice,
            Some(UiAudioDeviceNotice::AutoSwitched {
                direction: UiAudioDeviceDirection::Output,
                new_device: "USB Headset".to_owned(),
                previous_device: Some("Speakers".to_owned()),
            })
        );

        // 2. Pinned healthy device prompts without rebinding when OS default changes.
        let back_to_speakers = vec![
            dev("Speakers", true, AudioDeviceDirection::Output),
            dev("USB Headset", false, AudioDeviceDirection::Output),
        ];
        let actions = state.evaluate(
            &AudioDeviceChangeEvent {
                direction: AudioDeviceDirection::Output,
                kind: AudioDeviceChangeKind::DefaultChanged,
                device_id: Some("Speakers".to_owned()),
            },
            None,
            Some("USB Headset"),
            &[],
            &back_to_speakers,
        );
        assert_eq!(actions.len(), 1);
        assert_eq!(actions[0].rebind_to, None);
        assert_eq!(
            actions[0].notice,
            Some(UiAudioDeviceNotice::DefaultChangedPrompt {
                direction: UiAudioDeviceDirection::Output,
                new_device: "Speakers".to_owned(),
            })
        );

        // 3. Pinned device removed -> immediate fallback to live default + [OK] / [Audio Settings].
        let only_speakers = vec![dev("Speakers", true, AudioDeviceDirection::Output)];
        let actions = state.evaluate(
            &AudioDeviceChangeEvent {
                direction: AudioDeviceDirection::Output,
                kind: AudioDeviceChangeKind::DevicesChanged,
                device_id: Some("USB Headset".to_owned()),
            },
            None,
            Some("USB Headset"),
            &[],
            &only_speakers,
        );
        assert_eq!(actions.len(), 1);
        assert_eq!(actions[0].rebind_to, Some(None));
        assert!(
            !actions[0].persist_rebind,
            "temporary unplug fallback must not overwrite saved prefs on disk"
        );
        assert_eq!(
            actions[0].notice,
            Some(UiAudioDeviceNotice::Fallback {
                direction: UiAudioDeviceDirection::Output,
                fallback_device: "Speakers".to_owned(),
                missing_device: "USB Headset".to_owned(),
            })
        );

        // 4. Prior pinned device returns -> offers [Switch back] / [Keep].
        let actions = state.evaluate(
            &AudioDeviceChangeEvent {
                direction: AudioDeviceDirection::Output,
                kind: AudioDeviceChangeKind::DevicesChanged,
                device_id: Some("USB Headset".to_owned()),
            },
            None,
            None,
            &[],
            &back_to_speakers,
        );
        assert_eq!(actions.len(), 1);
        assert_eq!(actions[0].rebind_to, None);
        assert_eq!(
            actions[0].notice,
            Some(UiAudioDeviceNotice::PinnedReturned {
                direction: UiAudioDeviceDirection::Output,
                device_name: "USB Headset".to_owned(),
            })
        );

        // 5. Linux native PipeWire auto-follows OS default: skip stream rebuild on DefaultChanged,
        //    but still rebuild on DeviceDisconnected.
        let pw_default_switch = state.evaluate_with_routing(
            &AudioDeviceChangeEvent {
                direction: AudioDeviceDirection::Output,
                kind: AudioDeviceChangeKind::DefaultChanged,
                device_id: Some("USB Headset".to_owned()),
            },
            None,
            None,
            &[],
            &switched_out,
            true,
        );
        assert_eq!(pw_default_switch.len(), 1);
        assert_eq!(pw_default_switch[0].rebind_to, None);
        assert!(matches!(
            pw_default_switch[0].notice,
            Some(UiAudioDeviceNotice::AutoSwitched { .. })
        ));

        let pw_disconnected = state.evaluate_with_routing(
            &AudioDeviceChangeEvent {
                direction: AudioDeviceDirection::Output,
                kind: AudioDeviceChangeKind::DeviceDisconnected,
                device_id: None,
            },
            None,
            None,
            &[],
            &switched_out,
            true,
        );
        assert_eq!(pw_disconnected.len(), 1);
        assert_eq!(pw_disconnected[0].rebind_to, Some(None));
    }

    #[test]
    fn voice_profile_sync_updates_audio_selection_aec_enabled() {
        let sel = StdMutex::new(AudioDeviceSelection::default());
        assert!(!lock_unpoisoned(&sel).aec_enabled);

        sync_audio_selection_voice_profile(&sel, VoiceProfile::Balanced);
        assert!(lock_unpoisoned(&sel).aec_enabled);

        sync_audio_selection_voice_profile(&sel, VoiceProfile::StudioPure);
        assert!(!lock_unpoisoned(&sel).aec_enabled);
    }
}
