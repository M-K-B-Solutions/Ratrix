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
    AudioAppEntry, CaptureTargetDescriptor, CaptureTargetKind, CursorMode, EncoderBackend,
    FrameReceiver, HardwareCapabilities, MediaError, PixelFormat, PlatformAppAudioCapture,
    PlatformScreenCapture, RawAudioFrame, ScreenCaptureRequest, ScreenCaptureSession,
    ScreenCaptureSource, ScreenCaptureTarget, ScreenshareAudioCapturer, ScreenshareAudioConfig,
    ScreenshareAudioFilter, ScreenshareAudioHandle, SyntheticCaptureConfig, SyntheticScreenCapture,
    DEFAULT_AUDIO_QUEUE_CAPACITY, DEFAULT_VIDEO_QUEUE_CAPACITY,
};
use ratrix_rtc::{
    reconcile_hardware_with_runtime_encoders, CapturedScreenshareAudio, ResolvedScreensharePlan,
    RtcCommand, RtcError, RtcUiBridge, ScreenshareCaptureProvider, ScreenshareCaptureStopper,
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

    fn update_audio_filter(&self, filter: &ScreenshareAudioFilter) {
        if let Some(audio) = self.audio_handle.as_ref() {
            audio.update_filter(filter);
        }
    }
}

impl PlatformScreenshareProvider {
    pub(super) fn new(selection: Arc<StdMutex<CaptureSelectionState>>) -> Self {
        Self {
            screen_capture: PlatformScreenCapture,
            selection,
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

    pub(super) fn resolve_video_target(&self) -> (ScreenCaptureTarget, Option<String>) {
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
        let synthetic_cfg = lock_unpoisoned(&self.selection).synthetic_capture.take();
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

            let sess = match self.screen_capture.start_capture(video_req).await {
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
