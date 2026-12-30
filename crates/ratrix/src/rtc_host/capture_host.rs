//! Screen-capture and app-audio target selection, platform capture provider,
//! and lazy runtime encoder probing/reconciliation.

use std::{
    future::Future,
    path::Path,
    pin::Pin,
    sync::{Arc, Mutex as StdMutex},
    time::Instant,
};

use ratrix_media::{
    enumerate_audio_apps, AppAudioCaptureSource, AppAudioTarget, AppAudioTargetDescriptor,
    AudioAppEntry, CaptureTargetDescriptor, CaptureTargetKind, CursorMode, DualCompositorControl,
    DualCompositorSession, DualShareFocusMode, DualShareLayout, DualShareSlot, EncoderBackend,
    FrameReceiver, HardwareCapabilities, MediaError, PixelFormat, PlatformAppAudioCapture,
    PlatformScreenCapture, RawAudioFrame, ScreenCaptureRequest, ScreenCaptureSession,
    ScreenCaptureSource, ScreenCaptureTarget, ScreenshareAudioCapturer, ScreenshareAudioConfig,
    ScreenshareAudioFilter, ScreenshareAudioHandle, SyntheticCaptureConfig, SyntheticScreenCapture,
    DEFAULT_AUDIO_QUEUE_CAPACITY, DEFAULT_VIDEO_QUEUE_CAPACITY,
};
use ratrix_rtc::{
    reconcile_hardware_with_runtime_encoders, CapturedScreenshareAudio, FrameRatePreset,
    ResolutionPreset, ResolvedScreensharePlan, RtcCommand, RtcError, RtcUiBridge,
    ScreenshareCaptureProvider, ScreenshareCaptureStopper,
};
use ratrix_ui::{
    RtcViewCommand, RtcViewEvent, UiAppAudioTarget, UiAudioAppEntry, UiCaptureTarget, UiRtcState,
    UiScreenshareConfig,
};

use crate::prefs::{coerce_persisted_prefs_for_hardware, save_rtc_prefs, PersistedRtcPrefs};

use super::{
    bridge_convert::{from_graphics_prefs, from_hardware_caps},
    lock_unpoisoned,
};

#[derive(Default)]
pub(super) struct CaptureSelectionState {
    pub(super) targets_discovered: bool,
    pub(super) capture_target_id: Option<String>,
    pub(super) audio_target_id: Option<String>,
    pub(super) audio_filter: ScreenshareAudioFilter,
    pub(super) restore_token: Option<String>,
    pub(super) reuse_restore_token_once: bool,
    /// Set for one capture launch when triggered by the Quick-Share keybind (entire-screen only).
    pub(super) quick_share_monitor_only: bool,
    /// Persisted Wayland `persist_mode = 2` monitor-only restore token for Quick-Share.
    pub(super) quick_share_restore_token: Option<String>,
    pub(super) synthetic_capture: Option<SyntheticCaptureConfig>,
    pub(super) capture_targets: Vec<CaptureTargetDescriptor>,
    pub(super) audio_targets: Vec<AppAudioTargetDescriptor>,
    pub(super) audio_apps: Vec<AudioAppEntry>,
}

pub(super) fn clear_synthetic_capture(selection: &StdMutex<CaptureSelectionState>) {
    lock_unpoisoned(selection).synthetic_capture = None;
}

pub(super) fn set_synthetic_capture(
    selection: &StdMutex<CaptureSelectionState>,
    cfg: SyntheticCaptureConfig,
) {
    lock_unpoisoned(selection).synthetic_capture = Some(cfg);
}

pub(super) fn clear_portal_restore_token(selection: &StdMutex<CaptureSelectionState>) {
    let mut guard = lock_unpoisoned(selection);
    guard.restore_token = None;
    guard.reuse_restore_token_once = false;
}

/// Clears and shrinks cached capture/audio target discovery lists while preserving user-selected IDs.
pub(super) fn clear_discovered_targets(selection: &StdMutex<CaptureSelectionState>) {
    let mut guard = lock_unpoisoned(selection);
    guard.capture_targets.clear();
    guard.capture_targets.shrink_to_fit();
    guard.audio_targets.clear();
    guard.audio_targets.shrink_to_fit();
    guard.audio_apps.clear();
    guard.audio_apps.shrink_to_fit();
    guard.targets_discovered = false;
}

#[inline]
pub(super) fn needs_lazy_target_discovery(selection: &StdMutex<CaptureSelectionState>) -> bool {
    !lock_unpoisoned(selection).targets_discovered
}

/// Platform `ScreenshareCaptureProvider` bridging `PlatformScreenCapture` + `ScreenshareAudioCapturer`.
pub(super) struct PlatformScreenshareProvider {
    screen_capture: PlatformScreenCapture,
    selection: Arc<StdMutex<CaptureSelectionState>>,
    quick_share_token_tx: flume::Sender<Option<String>>,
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

/// Computes the compositor canvas `(width, height)` for a Dual-App screenshare resolution preset.
fn dual_compositor_canvas_dimensions(
    resolution: ResolutionPreset,
    slot_a_dims: Option<(u32, u32)>,
    slot_b_dims: Option<(u32, u32)>,
) -> (u32, u32) {
    match resolution.max_bounds() {
        Some((w, h)) => (w, h),
        None => {
            // Native: honor largest slot dimension bounded cleanly to 1440p (min 1280x720).
            let max_w = slot_a_dims
                .map(|(w, _)| w)
                .unwrap_or(1920)
                .max(slot_b_dims.map(|(w, _)| w).unwrap_or(1920))
                .clamp(1280, 2560)
                & !1;
            let max_h = slot_a_dims
                .map(|(_, h)| h)
                .unwrap_or(1080)
                .max(slot_b_dims.map(|(_, h)| h).unwrap_or(1080))
                .clamp(720, 1440)
                & !1;
            (max_w.max(2), max_h.max(2))
        }
    }
}

/// Resolves an optional target ID string against discovered platform capture targets.
fn resolve_target_from_selection(
    selection: &StdMutex<CaptureSelectionState>,
    target_id: Option<&str>,
) -> (ScreenCaptureTarget, Option<String>) {
    let guard = lock_unpoisoned(selection);
    match target_id {
        Some(sel_id) => {
            if let Some(desc) = guard.capture_targets.iter().find(|t| t.id == sel_id) {
                let target = match desc.kind {
                    CaptureTargetKind::Monitor => ScreenCaptureTarget::MonitorId(desc.id.clone()),
                    CaptureTargetKind::Window => ScreenCaptureTarget::WindowId(desc.id.clone()),
                    CaptureTargetKind::PortalPicker => ScreenCaptureTarget::default(),
                };
                return (target, Some(desc.name.clone()));
            }
            if sel_id.starts_with("window:") || sel_id.starts_with("x11:window:") {
                return (
                    ScreenCaptureTarget::WindowId(sel_id.to_owned()),
                    Some(sel_id.to_owned()),
                );
            }
            if sel_id.starts_with("monitor:") || sel_id.starts_with("x11:monitor:") {
                return (
                    ScreenCaptureTarget::MonitorId(sel_id.to_owned()),
                    Some(sel_id.to_owned()),
                );
            }
            (ScreenCaptureTarget::default(), None)
        }
        None => (ScreenCaptureTarget::default(), None),
    }
}

#[cfg(target_os = "windows")]
async fn open_platform_dual_pair_capture(
    screen_capture: &PlatformScreenCapture,
    req_a: ScreenCaptureRequest,
    req_b: ScreenCaptureRequest,
    wgc_pool: &ratrix_media::windows::WgcBufferPool,
) -> Result<(ScreenCaptureSession, ScreenCaptureSession), MediaError> {
    let mut sess_a = open_platform_dual_slot_capture(screen_capture, req_a, wgc_pool).await?;
    match open_platform_dual_slot_capture(screen_capture, req_b, wgc_pool).await {
        Ok(sess_b) => Ok((sess_a, sess_b)),
        Err(err) => {
            let _ = sess_a.stop().await;
            Err(err)
        }
    }
}

#[cfg(target_os = "linux")]
async fn open_platform_dual_pair_capture(
    screen_capture: &PlatformScreenCapture,
    req_a: ScreenCaptureRequest,
    req_b: ScreenCaptureRequest,
    _wgc_pool: &(),
) -> Result<(ScreenCaptureSession, ScreenCaptureSession), MediaError> {
    screen_capture.start_dual_capture(req_a, req_b).await
}

#[cfg(target_os = "windows")]
async fn open_platform_dual_slot_capture(
    screen_capture: &PlatformScreenCapture,
    req: ScreenCaptureRequest,
    wgc_pool: &ratrix_media::windows::WgcBufferPool,
) -> Result<ScreenCaptureSession, MediaError> {
    screen_capture
        .start_capture_with_pool(req, Some(wgc_pool.clone()))
        .await
}

#[cfg(target_os = "linux")]
async fn open_platform_dual_slot_capture(
    screen_capture: &PlatformScreenCapture,
    req: ScreenCaptureRequest,
    _wgc_pool: &(),
) -> Result<ScreenCaptureSession, MediaError> {
    screen_capture.start_capture(req).await
}

/// Stoppable & live-reconfigurable capture handle for Dual-App simultaneous screenshare.
///
/// Owns BOTH independent OS capture sessions (Slot A & Slot B) plus the single dedicated
/// `ratrix-dual-comp` compositor thread, ensuring deterministic teardown of every node/thread/FD
/// on `StopScreenshare` / `LeaveCall` and zero-restart live layout/slot replacement mid-stream.
struct PlatformDualScreenshareVideoStopper {
    compositor: Option<DualCompositorSession>,
    control: Arc<DualCompositorControl>,
    slot_a_session: Arc<tokio::sync::Mutex<Option<ScreenCaptureSession>>>,
    slot_b_session: Arc<tokio::sync::Mutex<Option<ScreenCaptureSession>>>,
    selection: Arc<StdMutex<CaptureSelectionState>>,
    screen_capture: PlatformScreenCapture,
    #[cfg(target_os = "windows")]
    wgc_pool: ratrix_media::windows::WgcBufferPool,
    #[cfg(target_os = "linux")]
    wgc_pool: (),
}

impl ScreenshareCaptureStopper for PlatformDualScreenshareVideoStopper {
    fn stop_async(&mut self) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
        Box::pin(async move {
            let started = Instant::now();
            // 1. Stop compositor thread first so it drops slot receivers and output buffers cleanly.
            if let Some(mut comp) = self.compositor.take() {
                comp.stop_async().await;
            }
            // 2. Concurrently stop BOTH independent OS capture sessions (portal/PipeWire/X11/WGC).
            let slot_a = self.slot_a_session.lock().await.take();
            let slot_b = self.slot_b_session.lock().await.take();
            let stop_a = async {
                if let Some(mut s) = slot_a {
                    if let Err(err) = s.stop().await {
                        tracing::warn!(%err, "Dual-App Slot A capture stop failed");
                    }
                }
            };
            let stop_b = async {
                if let Some(mut s) = slot_b {
                    if let Err(err) = s.stop().await {
                        tracing::warn!(%err, "Dual-App Slot B capture stop failed");
                    }
                }
            };
            tokio::join!(stop_a, stop_b);
            tracing::info!(
                elapsed_ms = started.elapsed().as_millis() as u64,
                "PlatformDualScreenshareVideoStopper finished"
            );
        })
    }

    fn update_dual_share_state(
        &self,
        layout: DualShareLayout,
        focus_mode: DualShareFocusMode,
        swapped: bool,
    ) {
        self.control
            .update_layout_state(layout, focus_mode, swapped);
    }

    fn update_dual_share_video_params(&self, resolution: ResolutionPreset, fps: FrameRatePreset) {
        let (w, h) = dual_compositor_canvas_dimensions(resolution, None, None);
        self.control.update_output_params(w, h, fps.as_u32());
    }

    fn replace_dual_share_slot(
        &self,
        slot: DualShareSlot,
        target_id: Option<String>,
        fps: u32,
    ) -> Pin<Box<dyn Future<Output = Result<Option<String>, RtcError>> + Send + '_>> {
        Box::pin(async move {
            let (target, label) =
                resolve_target_from_selection(&self.selection, target_id.as_deref());
            let req = ScreenCaptureRequest {
                target,
                cursor_mode: CursorMode::Embedded,
                preferred_format: PixelFormat::Bgra,
                target_fps: fps.clamp(1, 240),
                restore_token: None,
                persist_restore_token: false,
                queue_capacity: DEFAULT_VIDEO_QUEUE_CAPACITY,
            };

            let mut new_sess =
                open_platform_dual_slot_capture(&self.screen_capture, req, &self.wgc_pool)
                    .await
                    .map_err(|err| {
                        RtcError::Transport(format!(
                            "dual-share {} replacement failed: {err}",
                            slot.label()
                        ))
                    })?;

            let Some(new_rx) = new_sess.take_receiver() else {
                let _ = new_sess.stop().await;
                return Err(RtcError::Transport(format!(
                    "dual-share {} replacement missing video receiver",
                    slot.label()
                )));
            };

            // Hot-swap into the running compositor thread BEFORE tearing down the old slot session
            // so the other slot, compositor, encoder, and WebRTC track never skip a beat.
            self.control.replace_slot_receiver(slot, new_rx);

            let slot_mutex = match slot {
                DualShareSlot::SlotA => &self.slot_a_session,
                DualShareSlot::SlotB => &self.slot_b_session,
            };
            let prev_sess = {
                let mut guard = slot_mutex.lock().await;
                guard.replace(new_sess)
            };
            if let Some(mut old) = prev_sess {
                if let Err(err) = old.stop().await {
                    tracing::warn!(?slot, %err, "Failed stopping replaced Dual-App slot session");
                }
            }
            tracing::info!(?slot, label = ?label, "Replaced Dual-App capture slot live");
            Ok(label)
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

    fn update_audio_filter(&self, filter: &ScreenshareAudioFilter) {
        if let Some(audio) = self.audio_handle.as_ref() {
            audio.update_filter(filter);
        }
    }
}

impl PlatformScreenshareProvider {
    pub(super) fn new(
        selection: Arc<StdMutex<CaptureSelectionState>>,
        quick_share_token_tx: flume::Sender<Option<String>>,
    ) -> Self {
        Self {
            screen_capture: PlatformScreenCapture,
            selection,
            quick_share_token_tx,
        }
    }

    async fn start_audio_capture_inner(
        &self,
        filter_override: Option<&ScreenshareAudioFilter>,
    ) -> Result<(FrameReceiver<RawAudioFrame>, ScreenshareAudioHandle), MediaError> {
        let target = self.resolve_audio_target();
        let audio_filter = filter_override
            .cloned()
            .unwrap_or_else(|| lock_unpoisoned(&self.selection).audio_filter.clone())
            .sanitized();
        let mut handle = ScreenshareAudioCapturer::start(ScreenshareAudioConfig {
            target,
            queue_capacity: DEFAULT_AUDIO_QUEUE_CAPACITY,
            audio_filter,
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

    pub(super) fn resolve_video_target(&self) -> (ScreenCaptureTarget, Option<String>, bool) {
        let mut guard = lock_unpoisoned(&self.selection);
        let is_quick_share = std::mem::take(&mut guard.quick_share_monitor_only);
        if is_quick_share {
            let monitor_target = guard
                .capture_target_id
                .as_deref()
                .and_then(|sel_id| {
                    guard
                        .capture_targets
                        .iter()
                        .find(|t| t.kind == CaptureTargetKind::Monitor && t.id == sel_id)
                        .map(|desc| ScreenCaptureTarget::MonitorId(desc.id.clone()))
                        .or_else(|| {
                            (sel_id.starts_with("monitor:") || sel_id.starts_with("x11:monitor:"))
                                .then(|| ScreenCaptureTarget::MonitorId(sel_id.to_owned()))
                        })
                })
                .or_else(|| {
                    guard
                        .capture_targets
                        .iter()
                        .find(|t| t.kind == CaptureTargetKind::Monitor)
                        .map(|desc| ScreenCaptureTarget::MonitorId(desc.id.clone()))
                });
            if let Some(mon) = monitor_target {
                return (mon, None, true);
            }
            // Wayland monitor-only portal picker using persisted quick-share restore token.
            let token = guard.quick_share_restore_token.clone();
            return (
                ScreenCaptureTarget::PortalPicker {
                    allow_monitors: true,
                    allow_windows: false,
                },
                token,
                true,
            );
        }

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
        (target, restore_token, false)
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
        let synthetic_cfg = lock_unpoisoned(&self.selection).synthetic_capture.take();

        let (vrx, video_stopper, dual_slot_status) = if plan.config.dual_share.enabled
            && synthetic_cfg.is_none()
        {
            let dual = &plan.config.dual_share;
            let fps = plan.config.fps.as_u32();
            #[cfg(target_os = "windows")]
            let wgc_pool = ratrix_media::windows::WgcBufferPool::new();
            #[cfg(target_os = "linux")]
            let wgc_pool = ();

            let (target_a, _) =
                resolve_target_from_selection(&self.selection, dual.slot_a_target_id.as_deref());
            let req_a = ScreenCaptureRequest {
                target: target_a,
                cursor_mode: CursorMode::Embedded,
                preferred_format: PixelFormat::Bgra,
                target_fps: fps,
                restore_token: None,
                persist_restore_token: false,
                queue_capacity: DEFAULT_VIDEO_QUEUE_CAPACITY,
            };

            let (target_b, _) =
                resolve_target_from_selection(&self.selection, dual.slot_b_target_id.as_deref());
            let req_b = ScreenCaptureRequest {
                target: target_b,
                cursor_mode: CursorMode::Embedded,
                preferred_format: PixelFormat::Bgra,
                target_fps: fps,
                restore_token: None,
                persist_restore_token: false,
                queue_capacity: DEFAULT_VIDEO_QUEUE_CAPACITY,
            };
            let (mut sess_a, mut sess_b) =
                open_platform_dual_pair_capture(&self.screen_capture, req_a, req_b, &wgc_pool)
                    .await
                    .map_err(|err| {
                        RtcError::Transport(format!("dual-share capture start failed: {err}"))
                    })?;

            let slot_a_dims = sess_a.metadata().width.zip(sess_a.metadata().height);
            let slot_b_dims = sess_b.metadata().width.zip(sess_b.metadata().height);
            let (canvas_w, canvas_h) =
                dual_compositor_canvas_dimensions(plan.config.resolution, slot_a_dims, slot_b_dims);

            let (Some(rx_a), Some(rx_b)) = (sess_a.take_receiver(), sess_b.take_receiver()) else {
                let _ = tokio::join!(sess_a.stop(), sess_b.stop());
                return Err(RtcError::Transport(
                    "dual-share capture sessions missing video receivers".to_owned(),
                ));
            };

            let started = match DualCompositorSession::start(
                rx_a,
                rx_b,
                dual.layout,
                dual.focus_mode,
                dual.swapped,
                canvas_w,
                canvas_h,
                fps,
                DEFAULT_VIDEO_QUEUE_CAPACITY,
            ) {
                Ok(started) => started,
                Err(err) => {
                    let _ = tokio::join!(sess_a.stop(), sess_b.stop());
                    return Err(RtcError::Transport(format!(
                        "dual-share compositor startup failed: {err}"
                    )));
                }
            };

            let stopper = PlatformDualScreenshareVideoStopper {
                compositor: Some(started.session),
                control: started.control,
                slot_a_session: Arc::new(tokio::sync::Mutex::new(Some(sess_a))),
                slot_b_session: Arc::new(tokio::sync::Mutex::new(Some(sess_b))),
                selection: Arc::clone(&self.selection),
                screen_capture: self.screen_capture,
                wgc_pool,
            };
            (
                started.output_frames,
                Box::new(stopper) as Box<dyn ScreenshareCaptureStopper>,
                Some(started.slot_status_rx),
            )
        } else {
            // Single-app direct capture path: ZERO compositor thread, ZERO extra buffer allocation.
            let mut video_sess = if let Some(syn_cfg) = synthetic_cfg {
                tracing::info!(
                    width = syn_cfg.width,
                    height = syn_cfg.height,
                    fps = syn_cfg.fps,
                    "Starting opt-in synthetic BGRA screenshare capture"
                );
                SyntheticScreenCapture::start(syn_cfg).map_err(|err| {
                    RtcError::Transport(format!("synthetic capture start failed: {err}"))
                })?
            } else {
                let (target, restore_token, is_quick_share) = self.resolve_video_target();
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

                let sess = match self.screen_capture.start_capture(video_req).await {
                    Ok(sess) => sess,
                    Err(err) if had_restore_token && !matches!(err, MediaError::Cancelled) => {
                        tracing::warn!(
                            %err,
                            is_quick_share,
                            "Screen capture failed with cached portal restore_token; retrying with fresh picker"
                        );
                        if is_quick_share {
                            lock_unpoisoned(&self.selection).quick_share_restore_token = None;
                            let _ = self.quick_share_token_tx.try_send(None);
                        } else {
                            clear_portal_restore_token(&self.selection);
                        }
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
                            .map_err(|e| {
                                RtcError::Transport(format!("screen capture start failed: {e}"))
                            })?
                    }
                    Err(err) => {
                        return Err(RtcError::Transport(format!(
                            "screen capture start failed: {err}"
                        )));
                    }
                };

                if let Some(tok) = sess.metadata().restore_token.clone() {
                    if is_quick_share {
                        lock_unpoisoned(&self.selection).quick_share_restore_token =
                            Some(tok.clone());
                        let _ = self.quick_share_token_tx.try_send(Some(tok.clone()));
                    }
                    lock_unpoisoned(&self.selection).restore_token = Some(tok);
                }
                sess
            };

            let Some(vrx) = video_sess.take_receiver() else {
                let _ = video_sess.stop().await;
                return Err(RtcError::Transport(
                    "screen capture session missing video receiver".to_owned(),
                ));
            };

            (
                vrx,
                Box::new(PlatformScreenshareVideoStopper {
                    video_session: Some(video_sess),
                }) as Box<dyn ScreenshareCaptureStopper>,
                None,
            )
        };

        let (audio_rx, audio_stopper, audio_ended, audio_warning) = if plan
            .config
            .include_system_audio
        {
            match self
                .start_audio_capture_inner(Some(&plan.config.audio_filter))
                .await
            {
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

        Ok(
            ratrix_rtc::CapturedScreenshareStreams::new(vrx, audio_rx, Some(video_stopper))
                .with_audio_stopper(audio_stopper)
                .with_audio_ended(audio_ended)
                .with_audio_warning(audio_warning)
                .with_dual_slot_status(dual_slot_status),
        )
    }

    async fn start_audio_capture(&self) -> Result<CapturedScreenshareAudio, RtcError> {
        match self.start_audio_capture_inner(None).await {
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
            | RtcViewCommand::StartSyntheticScreenshare { .. }
            | RtcViewCommand::UpdateScreenshare(_)
            | RtcViewCommand::RefreshCaptureTargets
            | RtcViewCommand::ProbeRuntimeEncoders
            | RtcViewCommand::TriggerKeybindAction(ratrix_ui::KeybindAction::ToggleScreenshare)
    )
}

/// Mutable host-loop state touched when the lazy runtime encoder probe resolves.
pub(super) struct RuntimeEncoderReconcileCtx<'a> {
    pub(super) hardware_caps: &'a mut HardwareCapabilities,
    pub(super) prefs: &'a mut PersistedRtcPrefs,
    pub(super) ui_state: &'a mut UiRtcState,
    pub(super) store_dir: &'a Path,
    pub(super) active_startup_gpu_id: &'a Option<String>,
    pub(super) rtc_bridge: &'a RtcUiBridge,
    pub(super) evt_tx: &'a flume::Sender<RtcViewEvent>,
}

/// Resolves the lazy runtime encoder probe (first time only), reconciles host capabilities and
/// persisted prefs, pushes the result to the RTC actor ahead of the triggering command, and
/// publishes the refreshed UI state.
pub(super) async fn ensure_runtime_encoders_reconciled(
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

pub(super) async fn refresh_targets(
    selection: &Arc<StdMutex<CaptureSelectionState>>,
    ui_state: &mut UiRtcState,
) {
    let cap_res = PlatformScreenCapture.list_targets().await;
    let aud_res = PlatformAppAudioCapture.list_targets().await;
    let apps_res = enumerate_audio_apps().await;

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

    if let Ok(apps) = apps_res {
        ui_state.audio_apps = apps
            .iter()
            .map(|app| UiAudioAppEntry {
                app_id: app.app_id.clone(),
                display_name: app.display_name.clone(),
                stream_count: app.stream_count,
                binary_name: app.binary_name.clone(),
            })
            .collect();
        guard.audio_apps = apps;
    }
}

/// On-demand audio-only refresh (used by the mid-stream audio-source popover without probing screens).
pub(super) async fn refresh_audio_apps(
    selection: &Arc<StdMutex<CaptureSelectionState>>,
    ui_state: &mut UiRtcState,
) {
    if let Ok(apps) = enumerate_audio_apps().await {
        let mut guard = lock_unpoisoned(selection);
        ui_state.audio_apps = apps
            .iter()
            .map(|app| UiAudioAppEntry {
                app_id: app.app_id.clone(),
                display_name: app.display_name.clone(),
                stream_count: app.stream_count,
                binary_name: app.binary_name.clone(),
            })
            .collect();
        guard.audio_apps = apps;
    }
}

pub(super) fn apply_selection_from_config(
    selection: &Arc<StdMutex<CaptureSelectionState>>,
    cfg: &UiScreenshareConfig,
) {
    let mut guard = lock_unpoisoned(selection);
    guard.capture_target_id = cfg.selected_capture_target_id.clone();
    guard.audio_target_id = cfg.selected_audio_target_id.clone();
    guard.audio_filter = super::bridge_convert::to_screenshare_audio_filter(&cfg.audio_filter);
}

pub(super) fn app_audio_target_id(target: &AppAudioTarget) -> String {
    match target {
        AppAudioTarget::SystemLoopback => "system-loopback".to_owned(),
        AppAudioTarget::Application { id, .. } => format!("app:{id}"),
    }
}
