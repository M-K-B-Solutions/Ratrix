#![forbid(unsafe_code)]

//! PipeWire screen video and isolated application/system audio capture (`pipewire` 0.10).
//!
//! Runs each PipeWire `MainLoopRc` on its own dedicated OS thread (`ratrix-pw-video` /
//! `ratrix-pw-audio`), keeping Tokio worker threads and GPUI completely unblocked.

use std::{
    cell::RefCell,
    future::Future,
    io::Cursor,
    os::fd::OwnedFd,
    pin::Pin,
    rc::Rc,
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc, Mutex, Once,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use ashpd::desktop::{screencast::Screencast, Session};
use futures_util::StreamExt;
use pipewire as pw;
use pw::{
    context::ContextRc,
    main_loop::MainLoopRc,
    properties::properties,
    spa::{
        buffer::DataType,
        param::{
            audio::{AudioFormat, AudioInfoRaw},
            format::{FormatProperties, MediaSubtype, MediaType},
            format_utils,
            video::{VideoFormat, VideoInfoRaw},
            ParamType,
        },
        pod::{
            serialize::PodSerializer, ChoiceValue, Object as SpaObject, Pod,
            Property as SpaProperty, Value as SpaValue,
        },
        sys as spa_sys,
        utils::{Choice, ChoiceEnum, ChoiceFlags, Fraction, Id, Rectangle, SpaTypes},
    },
    stream::{StreamBox, StreamFlags, StreamState},
    types::ObjectType,
};

use crate::{
    audio::{
        convert_interleaved_channels, pcm_i16_to_f32, pcm_le_f32_bytes_to_vec, pcm_s32_to_f32,
        AudioChannels, LinearResampler, RawAudioFrame, CANONICAL_AUDIO_SAMPLE_RATE_HZ,
    },
    capture_fps_gate::CaptureFpsGate,
    channel::{frame_channel, FrameSender},
    dual_compositor::DualShareSlot,
    error::MediaError,
    frame::{FrameBufferRecycler, PixelFormat, RawVideoFrame},
    linux::{
        hotkeys::LinuxDisplaySession,
        portal::{
            open_screencast_portal, plan_dual_portal_streams, request_screencast_portal_multi,
            DualPortalStreamPlan, PortalScreenCastLease, PortalScreenCastStream,
        },
        x11_capture::{enumerate_x11_targets, is_x11_capture_target, start_x11_capture},
    },
    screenshare_audio::{
        group_audio_app_entries, is_always_excluded_audio_source, is_generic_wrapper_binary,
        is_ratrix_own_audio_label, soft_limit_sample, AudioAppEntry, RawAudioAppStream,
        ScreenshareAudioFilter,
    },
    traits::{
        AppAudioCaptureRequest, AppAudioCaptureSource, AppAudioTarget, AppAudioTargetDescriptor,
        AudioCaptureSession, CaptureTargetDescriptor, CaptureTargetKind, ScreenCaptureRequest,
        ScreenCaptureSession, ScreenCaptureSource, SessionController,
    },
};

static PIPEWIRE_INIT_ONCE: Once = Once::new();

/// Initializes `libpipewire-0.3` once per process (`pw_init`).
///
/// Safe to call repeatedly from any thread; subsequent calls are no-ops.
pub fn ensure_pipewire_init() {
    PIPEWIRE_INIT_ONCE.call_once(pw::init);
}

const PW_STOP_TIMEOUT: Duration = Duration::from_secs(2);
const PW_VIDEO_READY_TIMEOUT: Duration = Duration::from_millis(800);

enum PwControl {
    Stop,
    DetachSlot(DualShareSlot),
    UpdateAudioFilter(ScreenshareAudioFilter),
}

/// Builds PipeWire stream properties for screen video capture.
///
/// NEVER sets `PW_KEY_TARGET_OBJECT` (`target.object`) to a raw XDG ScreenCast portal `node_id`
/// (global ID): PipeWire 1.6 / WirePlumber expects `object.serial` or `node.name` in
/// `target.object` and rejects raw global IDs with `StreamState::Error("no target node available")`.
/// Portal video streams connect exclusively via `stream.connect(Direction::Input, Some(node_id), ...)`,
/// passing `target_object_serial = None` here unless a genuine `object.serial` string is resolved.
pub(crate) fn build_video_stream_properties(
    target_object_serial: Option<&str>,
) -> pw::properties::PropertiesBox {
    let mut props = properties! {
        *pw::keys::MEDIA_TYPE => "Video",
        *pw::keys::MEDIA_CATEGORY => "Capture",
        *pw::keys::MEDIA_ROLE => "Screen",
    };
    if let Some(serial) = target_object_serial
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        props.insert(*pw::keys::TARGET_OBJECT, serial);
    }
    props
}

fn send_pw_stop_once(
    ctrl_tx: &pw::channel::Sender<PwControl>,
    stop_flag: &AtomicBool,
    stop_sent: &AtomicBool,
) {
    stop_flag.store(true, Ordering::Release);
    if !stop_sent.swap(true, Ordering::AcqRel) {
        let _ = ctrl_tx.send(PwControl::Stop);
    }
}

async fn close_portal_session_bounded(session: Session<Screencast>, context: &'static str) {
    let started = Instant::now();
    match tokio::time::timeout(PW_STOP_TIMEOUT, session.close()).await {
        Ok(Ok(())) => {
            tracing::info!(
                context,
                elapsed_ms = started.elapsed().as_millis() as u64,
                "XDG ScreenCast portal session.close() completed"
            );
        }
        Ok(Err(err)) => {
            tracing::warn!(
                %err,
                context,
                elapsed_ms = started.elapsed().as_millis() as u64,
                "XDG ScreenCast portal session.close() failed"
            );
        }
        Err(_) => {
            tracing::warn!(
                context,
                elapsed_ms = started.elapsed().as_millis() as u64,
                "Timed out waiting for XDG ScreenCast portal session.close()"
            );
        }
    }
}

struct PipeWireSessionController {
    stream_kind: &'static str,
    ctrl_tx: Arc<pw::channel::Sender<PwControl>>,
    stop_flag: Arc<AtomicBool>,
    stop_sent: Arc<AtomicBool>,
    join_handle: Mutex<Option<JoinHandle<()>>>,
    portal_close_tx: Mutex<Option<tokio::sync::oneshot::Sender<&'static str>>>,
    portal_session_task: tokio::sync::Mutex<Option<tokio::task::JoinHandle<()>>>,
}

impl PipeWireSessionController {
    fn trigger_portal_close(&self, context: &'static str) {
        if let Some(tx) = self
            .portal_close_tx
            .lock()
            .ok()
            .and_then(|mut guard| guard.take())
        {
            let _ = tx.send(context);
        }
    }
}

impl SessionController for PipeWireSessionController {
    fn signal_stop(&self) {
        send_pw_stop_once(&self.ctrl_tx, &self.stop_flag, &self.stop_sent);
    }

    fn update_audio_filter(&self, filter: &ScreenshareAudioFilter) {
        if !self.stop_flag.load(Ordering::Acquire) {
            let _ = self
                .ctrl_tx
                .send(PwControl::UpdateAudioFilter(filter.sanitized()));
        }
    }

    fn stop_blocking(&mut self) {
        self.signal_stop();
        let handle = self
            .join_handle
            .lock()
            .ok()
            .and_then(|mut guard| guard.take());
        if let Some(handle) = handle {
            let _ = handle.join();
        }
        self.trigger_portal_close("stop_blocking");
    }

    fn stop_async(&mut self) -> Pin<Box<dyn Future<Output = Result<(), MediaError>> + Send + '_>> {
        Box::pin(async move {
            let started = Instant::now();
            tracing::info!(
                stream_kind = self.stream_kind,
                "PipeWire capture stop started"
            );
            self.signal_stop();
            let handle = self
                .join_handle
                .lock()
                .ok()
                .and_then(|mut guard| guard.take());
            if let Some(handle) = handle {
                match tokio::time::timeout(
                    PW_STOP_TIMEOUT,
                    tokio::task::spawn_blocking(move || {
                        let _ = handle.join();
                    }),
                )
                .await
                {
                    Ok(Ok(())) => {
                        tracing::info!(
                            stream_kind = self.stream_kind,
                            elapsed_ms = started.elapsed().as_millis() as u64,
                            "PipeWire capture thread joined"
                        );
                    }
                    Ok(Err(err)) => {
                        tracing::warn!(
                            ?err,
                            stream_kind = self.stream_kind,
                            "PipeWire capture join task panicked"
                        );
                    }
                    Err(_) => {
                        tracing::warn!(
                            stream_kind = self.stream_kind,
                            "Timed out waiting for PipeWire capture thread exit"
                        );
                    }
                }
            }
            self.trigger_portal_close("stop_async");
            if let Some(task) = self.portal_session_task.lock().await.take() {
                if tokio::time::timeout(PW_STOP_TIMEOUT + Duration::from_millis(250), task)
                    .await
                    .is_err()
                {
                    tracing::warn!(
                        stream_kind = self.stream_kind,
                        "Timed out waiting for XDG ScreenCast portal session watcher exit"
                    );
                }
            }
            tracing::info!(
                stream_kind = self.stream_kind,
                elapsed_ms = started.elapsed().as_millis() as u64,
                "PipeWire capture stop finished"
            );
            Ok(())
        })
    }
}

impl Drop for PipeWireSessionController {
    fn drop(&mut self) {
        self.signal_stop();
        self.trigger_portal_close("drop");
    }
}

/// Linux Wayland screen/window capture backed by XDG `ScreenCast` portal + PipeWire video stream.
#[derive(Debug, Default, Clone, Copy)]
pub struct LinuxScreenCapture;

impl LinuxScreenCapture {
    /// Starts a Dual-App capture pair on Linux.
    ///
    /// - **X11 targets**: opens two independent X11 SHM/XComposite capture sessions.
    /// - **Wayland portal**: calls `request_screencast_portal_multi` (`multiple: true`) so KDE /
    ///   Wayland presents ONE picker dialog.
    ///   - If the portal returns `>= 2` streams, Stream 0 -> Slot A and Stream 1 -> Slot B are
    ///     attached over that single shared portal PipeWire FD (keeping the portal session alive
    ///     until both slots stop, while allowing independent single-slot replacement without
    ///     interrupting the other slot).
    ///   - If the user checked only `1` stream (or the compositor ignored `multiple: true`),
    ///     Stream 0 attaches to Slot A and a second single-source picker opens ONLY for Slot B;
    ///     if Slot B is cancelled or fails, Slot A is cleanly torn down with zero leaked nodes.
    pub async fn start_dual_capture(
        &self,
        req_a: ScreenCaptureRequest,
        req_b: ScreenCaptureRequest,
    ) -> Result<(ScreenCaptureSession, ScreenCaptureSession), MediaError> {
        if is_x11_capture_target(&req_a.target) || is_x11_capture_target(&req_b.target) {
            let mut sess_a = self.start_capture(req_a).await?;
            match self.start_capture(req_b).await {
                Ok(sess_b) => return Ok((sess_a, sess_b)),
                Err(err) => {
                    let _ = sess_a.stop().await;
                    return Err(err);
                }
            }
        }

        let lease = request_screencast_portal_multi(&req_a).await?;
        let plan = match plan_dual_portal_streams(&lease.streams) {
            Ok(plan) => plan,
            Err(err) => {
                close_portal_session_bounded(lease.session, "dual_portal_zero_streams").await;
                return Err(err);
            }
        };

        match plan {
            DualPortalStreamPlan::DualStreams { slot_a, slot_b } => {
                start_dual_video_sessions_from_shared_lease(
                    lease.pw_fd,
                    lease.session,
                    slot_a,
                    slot_b,
                    &req_a,
                    &req_b,
                )
                .await
            }
            DualPortalStreamPlan::SingleStreamFallback { slot_a } => {
                tracing::info!(
                    node_id = slot_a.node_id,
                    "XDG ScreenCast multiple=true returned 1 stream; attaching Slot A and opening single picker for Slot B"
                );
                let mut sess_a = start_video_session_from_lease(
                    PortalScreenCastLease {
                        pw_fd: lease.pw_fd,
                        node_id: slot_a.node_id,
                        metadata: slot_a.metadata,
                        session: lease.session,
                    },
                    req_a.preferred_format,
                    req_a.target_fps,
                    req_a.queue_capacity,
                )
                .await?;

                match self.start_capture(req_b).await {
                    Ok(sess_b) => Ok((sess_a, sess_b)),
                    Err(MediaError::Cancelled) => {
                        let _ = sess_a.stop().await;
                        Err(MediaError::Cancelled)
                    }
                    Err(err) => {
                        let _ = sess_a.stop().await;
                        Err(MediaError::Backend(format!(
                            "Dual-App second source selection failed: {err}"
                        )))
                    }
                }
            }
        }
    }
}

impl ScreenCaptureSource for LinuxScreenCapture {
    async fn list_targets(&self) -> Result<Vec<CaptureTargetDescriptor>, MediaError> {
        let mut targets = Vec::new();
        if LinuxDisplaySession::detect() == LinuxDisplaySession::X11 {
            if let Ok(x11_targets) = enumerate_x11_targets().await {
                targets.extend(x11_targets);
            }
        }
        targets.push(CaptureTargetDescriptor {
            id: "xdg-portal-picker".to_owned(),
            name: "Wayland Portal Picker (Monitor / Window)".to_owned(),
            kind: CaptureTargetKind::PortalPicker,
            width: None,
            height: None,
        });
        Ok(targets)
    }

    async fn start_capture(
        &self,
        req: ScreenCaptureRequest,
    ) -> Result<ScreenCaptureSession, MediaError> {
        if is_x11_capture_target(&req.target) {
            return start_x11_capture(req).await;
        }
        let lease = open_screencast_portal(&req).await?;
        start_video_session_from_lease(
            lease,
            req.preferred_format,
            req.target_fps,
            req.queue_capacity,
        )
        .await
    }
}

async fn start_video_session_from_lease(
    lease: PortalScreenCastLease,
    preferred_format: PixelFormat,
    target_fps: u32,
    queue_capacity: usize,
) -> Result<ScreenCaptureSession, MediaError> {
    let (frame_tx, frame_rx) = crate::channel::try_frame_channel(queue_capacity)?;
    let (ctrl_tx, ctrl_rx) = pw::channel::channel::<PwControl>();
    let ctrl_tx = Arc::new(ctrl_tx);
    let ctrl_tx_loop = Arc::clone(&ctrl_tx);
    let stop_flag = Arc::new(AtomicBool::new(false));
    let stop_flag_loop = Arc::clone(&stop_flag);
    let stop_sent = Arc::new(AtomicBool::new(false));
    let stop_sent_loop = Arc::clone(&stop_sent);
    let (ready_tx, ready_rx) = tokio::sync::oneshot::channel::<Result<(), String>>();

    let pw_fd = lease.pw_fd;
    let node_id = lease.node_id;
    let target_fps = target_fps.clamp(1, 240);

    let spawn_res = thread::Builder::new()
        .name("ratrix-pw-video".to_owned())
        .spawn(move || {
            run_video_loop(
                pw_fd,
                node_id,
                preferred_format,
                target_fps,
                frame_tx,
                ctrl_rx,
                ctrl_tx_loop,
                stop_flag_loop,
                stop_sent_loop,
                ready_tx,
            );
        });
    let join_handle = match spawn_res {
        Ok(h) => h,
        Err(err) => {
            close_portal_session_bounded(lease.session, "video_spawn_failed").await;
            return Err(MediaError::Backend(format!(
                "failed to spawn PipeWire thread: {err}"
            )));
        }
    };

    match ready_rx.await {
        Ok(Ok(())) => {}
        Ok(Err(reason)) => {
            send_pw_stop_once(&ctrl_tx, &stop_flag, &stop_sent);
            let _ = tokio::time::timeout(
                PW_STOP_TIMEOUT,
                tokio::task::spawn_blocking(move || {
                    let _ = join_handle.join();
                }),
            )
            .await;
            close_portal_session_bounded(lease.session, "video_ready_err").await;
            return Err(MediaError::Backend(reason));
        }
        Err(_) => {
            send_pw_stop_once(&ctrl_tx, &stop_flag, &stop_sent);
            let _ = tokio::time::timeout(
                PW_STOP_TIMEOUT,
                tokio::task::spawn_blocking(move || {
                    let _ = join_handle.join();
                }),
            )
            .await;
            close_portal_session_bounded(lease.session, "video_ready_dropped").await;
            return Err(MediaError::Backend(
                "PipeWire video capture thread exited during startup".to_owned(),
            ));
        }
    }

    let (portal_close_tx, portal_close_rx) = tokio::sync::oneshot::channel::<&'static str>();
    let portal_session = lease.session;
    let ctrl_tx_closed = Arc::clone(&ctrl_tx);
    let stop_flag_closed = Arc::clone(&stop_flag);
    let stop_sent_closed = Arc::clone(&stop_sent);
    let portal_session_task = tokio::spawn(async move {
        let mut closed_stream = match portal_session.receive_closed().await {
            Ok(stream) => Some(stream),
            Err(err) => {
                tracing::debug!(
                    %err,
                    "Unable to subscribe to XDG ScreenCast Session.Closed signal; relying on PipeWire stream state"
                );
                None
            }
        };
        let close_ctx = tokio::select! {
            biased;
            reason_res = portal_close_rx => reason_res.unwrap_or("drop"),
            maybe_details = async {
                match closed_stream.as_mut() {
                    Some(stream) => stream.next().await,
                    None => std::future::pending().await,
                }
            } => {
                if let Some(details) = maybe_details {
                    tracing::info!(
                        detail_keys = ?details.keys().collect::<Vec<_>>(),
                        "XDG ScreenCast portal Session.Closed received; stopping PipeWire capture"
                    );
                    send_pw_stop_once(&ctrl_tx_closed, &stop_flag_closed, &stop_sent_closed);
                }
                "external_portal_closed"
            }
        };
        drop(closed_stream);
        close_portal_session_bounded(portal_session, close_ctx).await;
    });

    let controller = PipeWireSessionController {
        stream_kind: "video",
        ctrl_tx,
        stop_flag,
        stop_sent,
        join_handle: Mutex::new(Some(join_handle)),
        portal_close_tx: Mutex::new(Some(portal_close_tx)),
        portal_session_task: tokio::sync::Mutex::new(Some(portal_session_task)),
    };

    Ok(ScreenCaptureSession::new(
        frame_rx,
        lease.metadata,
        Box::new(controller),
    ))
}

struct SharedDualPipeWireRuntime {
    ctrl_tx: Arc<pw::channel::Sender<PwControl>>,
    stop_flag: Arc<AtomicBool>,
    stop_sent: Arc<AtomicBool>,
    active_slots: AtomicUsize,
    join_handle: Mutex<Option<JoinHandle<()>>>,
    portal_close_tx: Mutex<Option<tokio::sync::oneshot::Sender<&'static str>>>,
    portal_session_task: tokio::sync::Mutex<Option<tokio::task::JoinHandle<()>>>,
}

impl SharedDualPipeWireRuntime {
    fn trigger_portal_close(&self, context: &'static str) {
        if let Some(tx) = self
            .portal_close_tx
            .lock()
            .ok()
            .and_then(|mut guard| guard.take())
        {
            let _ = tx.send(context);
        }
    }
}

struct PipeWireSharedSlotController {
    runtime: Arc<SharedDualPipeWireRuntime>,
    slot: DualShareSlot,
    detached: AtomicBool,
}

impl PipeWireSharedSlotController {
    /// Marks this slot detached and sends `DetachSlot` (or `Stop` if this was the last live slot).
    /// Returns `true` iff this call detached the FINAL remaining slot on the shared runtime.
    fn detach_once(&self) -> bool {
        if self.detached.swap(true, Ordering::AcqRel) {
            return false;
        }
        let prev = self.runtime.active_slots.fetch_sub(1, Ordering::AcqRel);
        if prev <= 1 {
            send_pw_stop_once(
                &self.runtime.ctrl_tx,
                &self.runtime.stop_flag,
                &self.runtime.stop_sent,
            );
            true
        } else {
            let _ = self.runtime.ctrl_tx.send(PwControl::DetachSlot(self.slot));
            false
        }
    }
}

impl SessionController for PipeWireSharedSlotController {
    fn signal_stop(&self) {
        let is_last = self.detach_once();
        if is_last {
            self.runtime.trigger_portal_close("dual_slot_signal_stop");
        }
    }

    fn stop_blocking(&mut self) {
        let is_last = self.detach_once();
        if !is_last {
            return;
        }
        let handle = self
            .runtime
            .join_handle
            .lock()
            .ok()
            .and_then(|mut guard| guard.take());
        if let Some(handle) = handle {
            let _ = handle.join();
        }
        self.runtime.trigger_portal_close("dual_slot_stop_blocking");
    }

    fn stop_async(&mut self) -> Pin<Box<dyn Future<Output = Result<(), MediaError>> + Send + '_>> {
        Box::pin(async move {
            let is_last = self.detach_once();
            if !is_last {
                tracing::info!(
                    slot = ?self.slot,
                    "Detached Dual-App PipeWire slot while keeping shared portal session alive for sibling slot"
                );
                return Ok(());
            }
            let started = Instant::now();
            let handle = self
                .runtime
                .join_handle
                .lock()
                .ok()
                .and_then(|mut guard| guard.take());
            if let Some(handle) = handle {
                match tokio::time::timeout(
                    PW_STOP_TIMEOUT,
                    tokio::task::spawn_blocking(move || {
                        let _ = handle.join();
                    }),
                )
                .await
                {
                    Ok(Ok(())) => {}
                    Ok(Err(err)) => {
                        tracing::warn!(?err, "Dual-App PipeWire capture join task panicked");
                    }
                    Err(_) => {
                        tracing::warn!("Timed out waiting for Dual-App PipeWire thread exit");
                    }
                }
            }
            self.runtime.trigger_portal_close("dual_slot_stop_async");
            if let Some(task) = self.runtime.portal_session_task.lock().await.take() {
                if tokio::time::timeout(PW_STOP_TIMEOUT + Duration::from_millis(250), task)
                    .await
                    .is_err()
                {
                    tracing::warn!(
                        "Timed out waiting for Dual-App XDG ScreenCast portal watcher exit"
                    );
                }
            }
            tracing::info!(
                elapsed_ms = started.elapsed().as_millis() as u64,
                "Dual-App shared PipeWire capture runtime stopped"
            );
            Ok(())
        })
    }
}

impl Drop for PipeWireSharedSlotController {
    fn drop(&mut self) {
        if self.detach_once() {
            self.runtime.trigger_portal_close("dual_slot_drop");
        }
    }
}

async fn start_dual_video_sessions_from_shared_lease(
    pw_fd: OwnedFd,
    portal_session: Session<Screencast>,
    slot_a: PortalScreenCastStream,
    slot_b: PortalScreenCastStream,
    req_a: &ScreenCaptureRequest,
    req_b: &ScreenCaptureRequest,
) -> Result<(ScreenCaptureSession, ScreenCaptureSession), MediaError> {
    let (frame_tx_a, frame_rx_a) = crate::channel::try_frame_channel(req_a.queue_capacity)?;
    let (frame_tx_b, frame_rx_b) = crate::channel::try_frame_channel(req_b.queue_capacity)?;
    let (ctrl_tx, ctrl_rx) = pw::channel::channel::<PwControl>();
    let ctrl_tx = Arc::new(ctrl_tx);
    let ctrl_tx_loop = Arc::clone(&ctrl_tx);
    let stop_flag = Arc::new(AtomicBool::new(false));
    let stop_flag_loop = Arc::clone(&stop_flag);
    let stop_sent = Arc::new(AtomicBool::new(false));
    let stop_sent_loop = Arc::clone(&stop_sent);
    let (ready_tx, ready_rx) = tokio::sync::oneshot::channel::<Result<(), String>>();

    let node_id_a = slot_a.node_id;
    let node_id_b = slot_b.node_id;
    let fmt_a = req_a.preferred_format;
    let fmt_b = req_b.preferred_format;
    let fps_a = req_a.target_fps.clamp(1, 240);
    let fps_b = req_b.target_fps.clamp(1, 240);

    let spawn_res = thread::Builder::new()
        .name("ratrix-pw-dual-video".to_owned())
        .spawn(move || {
            run_dual_video_loop(
                pw_fd,
                node_id_a,
                fmt_a,
                fps_a,
                frame_tx_a,
                node_id_b,
                fmt_b,
                fps_b,
                frame_tx_b,
                ctrl_rx,
                ctrl_tx_loop,
                stop_flag_loop,
                stop_sent_loop,
                ready_tx,
            );
        });
    let join_handle = match spawn_res {
        Ok(h) => h,
        Err(err) => {
            close_portal_session_bounded(portal_session, "dual_video_spawn_failed").await;
            return Err(MediaError::Backend(format!(
                "failed to spawn Dual-App PipeWire thread: {err}"
            )));
        }
    };

    match ready_rx.await {
        Ok(Ok(())) => {}
        Ok(Err(reason)) => {
            send_pw_stop_once(&ctrl_tx, &stop_flag, &stop_sent);
            let _ = tokio::time::timeout(
                PW_STOP_TIMEOUT,
                tokio::task::spawn_blocking(move || {
                    let _ = join_handle.join();
                }),
            )
            .await;
            close_portal_session_bounded(portal_session, "dual_video_ready_err").await;
            return Err(MediaError::Backend(reason));
        }
        Err(_) => {
            send_pw_stop_once(&ctrl_tx, &stop_flag, &stop_sent);
            let _ = tokio::time::timeout(
                PW_STOP_TIMEOUT,
                tokio::task::spawn_blocking(move || {
                    let _ = join_handle.join();
                }),
            )
            .await;
            close_portal_session_bounded(portal_session, "dual_video_ready_dropped").await;
            return Err(MediaError::Backend(
                "Dual-App PipeWire capture thread exited during startup".to_owned(),
            ));
        }
    }

    let (portal_close_tx, portal_close_rx) = tokio::sync::oneshot::channel::<&'static str>();
    let ctrl_tx_closed = Arc::clone(&ctrl_tx);
    let stop_flag_closed = Arc::clone(&stop_flag);
    let stop_sent_closed = Arc::clone(&stop_sent);
    let portal_session_task = tokio::spawn(async move {
        let mut closed_stream = match portal_session.receive_closed().await {
            Ok(stream) => Some(stream),
            Err(err) => {
                tracing::debug!(
                    %err,
                    "Unable to subscribe to Dual-App XDG ScreenCast Session.Closed signal"
                );
                None
            }
        };
        let close_ctx = tokio::select! {
            biased;
            reason_res = portal_close_rx => reason_res.unwrap_or("drop"),
            maybe_details = async {
                match closed_stream.as_mut() {
                    Some(stream) => stream.next().await,
                    None => std::future::pending().await,
                }
            } => {
                if let Some(details) = maybe_details {
                    tracing::info!(
                        detail_keys = ?details.keys().collect::<Vec<_>>(),
                        "Dual-App XDG ScreenCast Session.Closed received; stopping shared PipeWire capture"
                    );
                    send_pw_stop_once(&ctrl_tx_closed, &stop_flag_closed, &stop_sent_closed);
                }
                "external_portal_closed"
            }
        };
        drop(closed_stream);
        close_portal_session_bounded(portal_session, close_ctx).await;
    });

    let runtime = Arc::new(SharedDualPipeWireRuntime {
        ctrl_tx,
        stop_flag,
        stop_sent,
        active_slots: AtomicUsize::new(2),
        join_handle: Mutex::new(Some(join_handle)),
        portal_close_tx: Mutex::new(Some(portal_close_tx)),
        portal_session_task: tokio::sync::Mutex::new(Some(portal_session_task)),
    });

    let ctrl_a = PipeWireSharedSlotController {
        runtime: Arc::clone(&runtime),
        slot: DualShareSlot::SlotA,
        detached: AtomicBool::new(false),
    };
    let ctrl_b = PipeWireSharedSlotController {
        runtime,
        slot: DualShareSlot::SlotB,
        detached: AtomicBool::new(false),
    };

    Ok((
        ScreenCaptureSession::new(frame_rx_a, slot_a.metadata, Box::new(ctrl_a)),
        ScreenCaptureSession::new(frame_rx_b, slot_b.metadata, Box::new(ctrl_b)),
    ))
}

const CAPTURE_VIDEO_POOL_MAX_BUFFERS: usize = 3;
const CAPTURE_VIDEO_POOL_MAX_BUFFER_BYTES: usize = 36 * 1024 * 1024;

/// Stream-local bounded buffer pool for captured PipeWire video frames.
///
/// Recycled buffers are automatically discarded once the capture thread and all in-flight
/// frames carrying the `FrameBufferRecycler` handle are dropped.
struct CaptureVideoBufferPool {
    buffers: Arc<Mutex<Vec<Vec<u8>>>>,
    recycler: FrameBufferRecycler,
}

impl CaptureVideoBufferPool {
    fn new() -> Self {
        let buffers = Arc::new(Mutex::new(Vec::with_capacity(
            CAPTURE_VIDEO_POOL_MAX_BUFFERS,
        )));
        let pool_ref = Arc::clone(&buffers);
        let recycler = FrameBufferRecycler::new(move |mut buf: Vec<u8>| {
            if buf.capacity() == 0 || buf.capacity() > CAPTURE_VIDEO_POOL_MAX_BUFFER_BYTES {
                return;
            }
            buf.clear();
            let mut guard = pool_ref.lock().unwrap_or_else(|e| e.into_inner());
            if guard.len() < CAPTURE_VIDEO_POOL_MAX_BUFFERS {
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

    #[cfg(test)]
    fn pooled_len(&self) -> usize {
        self.buffers.lock().unwrap_or_else(|e| e.into_inner()).len()
    }
}

struct VideoStreamState {
    info: VideoInfoRaw,
    negotiated: bool,
    fps_gate: CaptureFpsGate,
    pool: CaptureVideoBufferPool,
}

#[allow(clippy::too_many_arguments)]
fn run_video_loop(
    pw_fd: OwnedFd,
    node_id: u32,
    preferred_format: PixelFormat,
    target_fps: u32,
    frame_tx: FrameSender<RawVideoFrame>,
    ctrl_rx: pw::channel::Receiver<PwControl>,
    ctrl_tx: Arc<pw::channel::Sender<PwControl>>,
    stop_flag: Arc<AtomicBool>,
    stop_sent: Arc<AtomicBool>,
    ready_tx: tokio::sync::oneshot::Sender<Result<(), String>>,
) {
    ensure_pipewire_init();

    let mainloop = match MainLoopRc::new(None) {
        Ok(m) => m,
        Err(err) => {
            let _ = ready_tx.send(Err(format!("PipeWire MainLoop init failed: {err}")));
            return;
        }
    };
    let context = match ContextRc::new(&mainloop, None) {
        Ok(c) => c,
        Err(err) => {
            let _ = ready_tx.send(Err(format!("PipeWire Context init failed: {err}")));
            return;
        }
    };
    let core = match context.connect_fd_rc(pw_fd, None) {
        Ok(c) => c,
        Err(err) => {
            let _ = ready_tx.send(Err(format!("PipeWire connect_fd failed: {err}")));
            return;
        }
    };

    let _ctrl_listener = ctrl_rx.attach(mainloop.loop_(), {
        let mainloop = mainloop.clone();
        move |msg| match msg {
            PwControl::Stop | PwControl::DetachSlot(_) => mainloop.quit(),
            PwControl::UpdateAudioFilter(_) => {}
        }
    });

    let stream = match StreamBox::new(
        &core,
        "ratrix-screen-capture",
        build_video_stream_properties(None),
    ) {
        Ok(s) => s,
        Err(err) => {
            let _ = ready_tx.send(Err(format!("PipeWire video StreamBox failed: {err}")));
            return;
        }
    };

    let state = Rc::new(RefCell::new(VideoStreamState {
        info: VideoInfoRaw::default(),
        negotiated: false,
        fps_gate: CaptureFpsGate::new(target_fps),
        pool: CaptureVideoBufferPool::new(),
    }));
    let ready_tx_cell = Rc::new(RefCell::new(Some(ready_tx)));
    let ready_tx_state = Rc::clone(&ready_tx_cell);
    let ready_tx_param = Rc::clone(&ready_tx_cell);
    let mainloop_err = mainloop.clone();
    let ctrl_tx_proc = Arc::clone(&ctrl_tx);
    let stop_flag_proc = Arc::clone(&stop_flag);
    let stop_sent_proc = Arc::clone(&stop_sent);

    let _listener = match stream
        .add_local_listener_with_user_data(state)
        .state_changed(move |_, _, old, new| {
            tracing::debug!(?old, ?new, node_id, "PipeWire video stream state changed");
            match new {
                StreamState::Error(msg) => {
                    tracing::warn!(
                        ?old,
                        node_id,
                        error = %msg,
                        "PipeWire video stream entered Error state"
                    );
                    if let Some(tx) = ready_tx_state.borrow_mut().take() {
                        let _ = tx.send(Err(format!(
                            "PipeWire video stream failed to start ({msg})"
                        )));
                    }
                    mainloop_err.quit();
                }
                StreamState::Streaming => {
                    if let Some(tx) = ready_tx_state.borrow_mut().take() {
                        let _ = tx.send(Ok(()));
                    }
                }
                StreamState::Unconnected
                    if matches!(
                        old,
                        StreamState::Connecting | StreamState::Paused | StreamState::Streaming
                    ) =>
                {
                    if let Some(tx) = ready_tx_state.borrow_mut().take() {
                        let _ = tx.send(Err(
                            "PipeWire video stream disconnected before capture started".to_owned(),
                        ));
                    }
                    tracing::info!(
                        ?old,
                        ?new,
                        node_id,
                        "PipeWire video stream ended externally; quitting mainloop"
                    );
                    mainloop_err.quit();
                }
                _ => {}
            }
        })
        .param_changed(move |stream, user_data, id, param| {
            if id != ParamType::Format.as_raw() {
                return;
            }
            let Some(param) = param else {
                let mut state = user_data.borrow_mut();
                if state.negotiated {
                    tracing::debug!("PipeWire video stream format cleared during renegotiation");
                    state.negotiated = false;
                }
                return;
            };
            let Ok((media_type, media_subtype)) = format_utils::parse_format(param) else {
                return;
            };
            if media_type != MediaType::Video || media_subtype != MediaSubtype::Raw {
                return;
            }

            let mut state = user_data.borrow_mut();
            let prev = if state.negotiated {
                Some((
                    state.info.size().width,
                    state.info.size().height,
                    state.info.format(),
                ))
            } else {
                None
            };
            if let Err(err) = state.info.parse(param) {
                tracing::warn!(?err, "Failed to parse negotiated PipeWire VideoInfoRaw");
                return;
            }
            state.negotiated = true;
            if let Some(tx) = ready_tx_param.borrow_mut().take() {
                let _ = tx.send(Ok(()));
            }
            let new_w = state.info.size().width;
            let new_h = state.info.size().height;
            let new_fmt = state.info.format();
            match prev {
                None => {
                    tracing::info!(
                        width = new_w,
                        height = new_h,
                        format = ?new_fmt,
                        "PipeWire video stream format negotiated"
                    );
                }
                Some((old_w, old_h, old_fmt))
                    if old_w != new_w || old_h != new_h || old_fmt != new_fmt =>
                {
                    tracing::info!(
                        old_width = old_w,
                        old_height = old_h,
                        old_format = ?old_fmt,
                        width = new_w,
                        height = new_h,
                        format = ?new_fmt,
                        "PipeWire video stream resized/renegotiated mid-stream"
                    );
                }
                _ => {}
            }

            // Guard 3: explicitly negotiate CPU-mappable buffer types (MemFd | MemPtr) in
            // SPA_PARAM_Buffers so Wayland compositors do not deliver unmappable DMA-BUF-only frames.
            if let Ok(buf_pod_bytes) = build_cpu_mappable_buffers_pod() {
                if let Some(buf_pod) = Pod::from_bytes(&buf_pod_bytes) {
                    if let Err(err) = stream.update_params(&mut [buf_pod]) {
                        tracing::warn!(?err, "PipeWire update_params(Buffers) failed");
                    }
                }
            }
        })
        .process(move |stream, user_data| {
            if stop_flag_proc.load(Ordering::Acquire) || frame_tx.is_closed() {
                send_pw_stop_once(&ctrl_tx_proc, &stop_flag_proc, &stop_sent_proc);
                return;
            }
            let (width, height, spa_format, accepted) = {
                let mut state = user_data.borrow_mut();
                if !state.negotiated {
                    return;
                }
                let width = state.info.size().width;
                let height = state.info.size().height;
                let spa_format = state.info.format();

                // Always dequeue so excess buffers are returned immediately to the compositor
                // buffer pool instead of stalling it.
                let Some(mut buffer) = stream.dequeue_buffer() else {
                    return;
                };
                if !state.fps_gate.should_accept(Instant::now()) {
                    drop(buffer);
                    return;
                }
                let datas = buffer.datas_mut();
                if datas.is_empty() {
                    return;
                }
                (
                    width,
                    height,
                    spa_format,
                    extract_video_frame(spa_format, width, height, datas, Some(&state.pool)),
                )
            };
            let _ = (width, height, spa_format);
            if let Some(frame) = accepted {
                let _ = frame_tx.send_drop_oldest(frame);
            }
        })
        .register()
    {
        Ok(l) => l,
        Err(err) => {
            if let Some(tx) = ready_tx_cell.borrow_mut().take() {
                let _ = tx.send(Err(format!(
                    "PipeWire video listener registration failed: {err}"
                )));
            }
            return;
        }
    };

    let format_bytes = match build_video_enum_format_pod(preferred_format, target_fps) {
        Ok(bytes) => bytes,
        Err(err) => {
            if let Some(tx) = ready_tx_cell.borrow_mut().take() {
                let _ = tx.send(Err(format!("Failed to serialize video format Pod: {err}")));
            }
            return;
        }
    };
    let Some(format_pod) = Pod::from_bytes(&format_bytes) else {
        if let Some(tx) = ready_tx_cell.borrow_mut().take() {
            let _ = tx.send(Err(
                "Invalid serialized PipeWire video format Pod".to_owned()
            ));
        }
        return;
    };

    let mut params = [format_pod];
    if let Err(err) = stream.connect(
        pw::spa::utils::Direction::Input,
        Some(node_id),
        StreamFlags::AUTOCONNECT | StreamFlags::MAP_BUFFERS,
        &mut params,
    ) {
        if let Some(tx) = ready_tx_cell.borrow_mut().take() {
            let _ = tx.send(Err(format!("PipeWire video stream.connect failed: {err}")));
        }
        return;
    }

    // One-shot startup readiness timer: if the portal target is minimized/idle in Paused without
    // erroring, resolve startup cleanly instead of hanging.
    let ready_tx_timer = Rc::clone(&ready_tx_cell);
    let ready_timer = mainloop.loop_().add_timer(move |_| {
        if let Some(tx) = ready_tx_timer.borrow_mut().take() {
            let _ = tx.send(Ok(()));
        }
    });
    let _ = ready_timer.update_timer(Some(PW_VIDEO_READY_TIMEOUT), None);

    if !stop_flag.load(Ordering::Acquire) {
        mainloop.run();
    }
    drop(ready_timer);
    tracing::info!(
        stream_kind = "video",
        "PipeWire mainloop exited and disconnecting"
    );
    let _ = stream.set_active(false);
    let _ = stream.disconnect();
    drop(_listener);
    drop(stream);
    drop(_ctrl_listener);
    drop(core);
    drop(context);
    drop(mainloop);
}

struct DualVideoSlotHandle {
    _listener: pw::stream::StreamListener<Rc<RefCell<VideoStreamState>>>,
    stream: pw::stream::StreamRc,
}

impl DualVideoSlotHandle {
    fn shutdown(self) {
        let DualVideoSlotHandle { _listener, stream } = self;
        drop(_listener);
        let _ = stream.set_active(false);
        let _ = stream.disconnect();
        drop(stream);
    }
}

struct DualStartupGate {
    slot_a_ready: bool,
    slot_b_ready: bool,
    ready_tx: Option<tokio::sync::oneshot::Sender<Result<(), String>>>,
}

impl DualStartupGate {
    fn mark_slot_ready(&mut self, slot: DualShareSlot) {
        match slot {
            DualShareSlot::SlotA => self.slot_a_ready = true,
            DualShareSlot::SlotB => self.slot_b_ready = true,
        }
        if self.slot_a_ready && self.slot_b_ready {
            if let Some(tx) = self.ready_tx.take() {
                let _ = tx.send(Ok(()));
            }
        }
    }

    fn force_ready_ok(&mut self) {
        if let Some(tx) = self.ready_tx.take() {
            let _ = tx.send(Ok(()));
        }
    }

    fn fail_if_pending(&mut self, reason: String) -> bool {
        if let Some(tx) = self.ready_tx.take() {
            let _ = tx.send(Err(reason));
            true
        } else {
            false
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn attach_dual_video_slot(
    core: &pw::core::CoreRc,
    slot: DualShareSlot,
    node_id: u32,
    preferred_format: PixelFormat,
    target_fps: u32,
    frame_tx: FrameSender<RawVideoFrame>,
    startup_gate: Rc<RefCell<DualStartupGate>>,
    mainloop: MainLoopRc,
    ctrl_tx: Arc<pw::channel::Sender<PwControl>>,
    stop_flag: Arc<AtomicBool>,
) -> Result<DualVideoSlotHandle, String> {
    let stream_name = match slot {
        DualShareSlot::SlotA => "ratrix-screen-capture-a",
        DualShareSlot::SlotB => "ratrix-screen-capture-b",
    };
    let stream = pw::stream::StreamRc::new(
        core.clone(),
        stream_name,
        build_video_stream_properties(None),
    )
    .map_err(|err| format!("PipeWire {} StreamRc failed: {err}", slot.label()))?;

    let state = Rc::new(RefCell::new(VideoStreamState {
        info: VideoInfoRaw::default(),
        negotiated: false,
        fps_gate: CaptureFpsGate::new(target_fps),
        pool: CaptureVideoBufferPool::new(),
    }));

    let gate_state = Rc::clone(&startup_gate);
    let gate_param = Rc::clone(&startup_gate);
    let ml_state = mainloop;
    let ctrl_state = Arc::clone(&ctrl_tx);
    let ctrl_proc = ctrl_tx;
    let stop_proc = stop_flag;

    let listener = stream
        .add_local_listener_with_user_data(state)
        .state_changed(move |_, _, old, new| {
            tracing::debug!(
                ?slot,
                ?old,
                ?new,
                node_id,
                "Dual-App PipeWire video stream state changed"
            );
            match new {
                StreamState::Error(msg) => {
                    tracing::warn!(
                        ?slot,
                        ?old,
                        node_id,
                        error = %msg,
                        "Dual-App PipeWire video stream entered Error state"
                    );
                    if gate_state.borrow_mut().fail_if_pending(format!(
                        "PipeWire {} stream failed to start ({msg})",
                        slot.label()
                    )) {
                        ml_state.quit();
                    } else {
                        let _ = ctrl_state.send(PwControl::DetachSlot(slot));
                    }
                }
                StreamState::Streaming => {
                    gate_state.borrow_mut().mark_slot_ready(slot);
                }
                StreamState::Unconnected
                    if matches!(
                        old,
                        StreamState::Connecting | StreamState::Paused | StreamState::Streaming
                    ) =>
                {
                    if gate_state.borrow_mut().fail_if_pending(format!(
                        "PipeWire {} stream disconnected before capture started",
                        slot.label()
                    )) {
                        ml_state.quit();
                    } else {
                        let _ = ctrl_state.send(PwControl::DetachSlot(slot));
                    }
                }
                _ => {}
            }
        })
        .param_changed(move |stream, user_data, id, param| {
            if id != ParamType::Format.as_raw() {
                return;
            }
            let Some(param) = param else {
                let mut state = user_data.borrow_mut();
                if state.negotiated {
                    state.negotiated = false;
                }
                return;
            };
            let Ok((media_type, media_subtype)) = format_utils::parse_format(param) else {
                return;
            };
            if media_type != MediaType::Video || media_subtype != MediaSubtype::Raw {
                return;
            }
            let mut state = user_data.borrow_mut();
            if let Err(err) = state.info.parse(param) {
                tracing::warn!(
                    ?slot,
                    ?err,
                    "Failed to parse Dual-App PipeWire VideoInfoRaw"
                );
                return;
            }
            state.negotiated = true;
            gate_param.borrow_mut().mark_slot_ready(slot);
            if let Ok(buf_pod_bytes) = build_cpu_mappable_buffers_pod() {
                if let Some(buf_pod) = Pod::from_bytes(&buf_pod_bytes) {
                    if let Err(err) = stream.update_params(&mut [buf_pod]) {
                        tracing::warn!(
                            ?slot,
                            ?err,
                            "Dual-App PipeWire update_params(Buffers) failed"
                        );
                    }
                }
            }
        })
        .process(move |stream, user_data| {
            if stop_proc.load(Ordering::Acquire) || frame_tx.is_closed() {
                let _ = ctrl_proc.send(PwControl::DetachSlot(slot));
                return;
            }
            let accepted = {
                let mut state = user_data.borrow_mut();
                if !state.negotiated {
                    return;
                }
                let width = state.info.size().width;
                let height = state.info.size().height;
                let spa_format = state.info.format();
                let Some(mut buffer) = stream.dequeue_buffer() else {
                    return;
                };
                if !state.fps_gate.should_accept(Instant::now()) {
                    drop(buffer);
                    return;
                }
                let datas = buffer.datas_mut();
                if datas.is_empty() {
                    return;
                }
                extract_video_frame(spa_format, width, height, datas, Some(&state.pool))
            };
            if let Some(frame) = accepted {
                let _ = frame_tx.send_drop_oldest(frame);
            }
        })
        .register()
        .map_err(|err| {
            format!(
                "PipeWire {} listener registration failed: {err}",
                slot.label()
            )
        })?;

    let format_bytes = build_video_enum_format_pod(preferred_format, target_fps)
        .map_err(|err| format!("Failed to serialize {} format Pod: {err}", slot.label()))?;
    let format_pod = Pod::from_bytes(&format_bytes)
        .ok_or_else(|| format!("Invalid serialized PipeWire {} format Pod", slot.label()))?;
    let mut params = [format_pod];
    stream
        .connect(
            pw::spa::utils::Direction::Input,
            Some(node_id),
            StreamFlags::AUTOCONNECT | StreamFlags::MAP_BUFFERS,
            &mut params,
        )
        .map_err(|err| format!("PipeWire {} stream.connect failed: {err}", slot.label()))?;

    Ok(DualVideoSlotHandle {
        _listener: listener,
        stream,
    })
}

#[allow(clippy::too_many_arguments)]
fn run_dual_video_loop(
    pw_fd: OwnedFd,
    node_id_a: u32,
    preferred_format_a: PixelFormat,
    target_fps_a: u32,
    frame_tx_a: FrameSender<RawVideoFrame>,
    node_id_b: u32,
    preferred_format_b: PixelFormat,
    target_fps_b: u32,
    frame_tx_b: FrameSender<RawVideoFrame>,
    ctrl_rx: pw::channel::Receiver<PwControl>,
    ctrl_tx: Arc<pw::channel::Sender<PwControl>>,
    stop_flag: Arc<AtomicBool>,
    stop_sent: Arc<AtomicBool>,
    ready_tx: tokio::sync::oneshot::Sender<Result<(), String>>,
) {
    ensure_pipewire_init();

    let mainloop = match MainLoopRc::new(None) {
        Ok(m) => m,
        Err(err) => {
            let _ = ready_tx.send(Err(format!("PipeWire MainLoop init failed: {err}")));
            return;
        }
    };
    let context = match ContextRc::new(&mainloop, None) {
        Ok(c) => c,
        Err(err) => {
            let _ = ready_tx.send(Err(format!("PipeWire Context init failed: {err}")));
            return;
        }
    };
    let core = match context.connect_fd_rc(pw_fd, None) {
        Ok(c) => c,
        Err(err) => {
            let _ = ready_tx.send(Err(format!("PipeWire connect_fd failed: {err}")));
            return;
        }
    };

    let startup_gate = Rc::new(RefCell::new(DualStartupGate {
        slot_a_ready: false,
        slot_b_ready: false,
        ready_tx: Some(ready_tx),
    }));

    let slot_a_handle = match attach_dual_video_slot(
        &core,
        DualShareSlot::SlotA,
        node_id_a,
        preferred_format_a,
        target_fps_a,
        frame_tx_a,
        Rc::clone(&startup_gate),
        mainloop.clone(),
        Arc::clone(&ctrl_tx),
        Arc::clone(&stop_flag),
    ) {
        Ok(h) => h,
        Err(reason) => {
            startup_gate.borrow_mut().fail_if_pending(reason);
            return;
        }
    };

    let slot_b_handle = match attach_dual_video_slot(
        &core,
        DualShareSlot::SlotB,
        node_id_b,
        preferred_format_b,
        target_fps_b,
        frame_tx_b,
        Rc::clone(&startup_gate),
        mainloop.clone(),
        Arc::clone(&ctrl_tx),
        Arc::clone(&stop_flag),
    ) {
        Ok(h) => h,
        Err(reason) => {
            slot_a_handle.shutdown();
            startup_gate.borrow_mut().fail_if_pending(reason);
            return;
        }
    };

    let slots: Rc<RefCell<(Option<DualVideoSlotHandle>, Option<DualVideoSlotHandle>)>> =
        Rc::new(RefCell::new((Some(slot_a_handle), Some(slot_b_handle))));

    let _ctrl_listener = ctrl_rx.attach(mainloop.loop_(), {
        let mainloop = mainloop.clone();
        let slots = Rc::clone(&slots);
        let stop_flag = Arc::clone(&stop_flag);
        let stop_sent = Arc::clone(&stop_sent);
        let ctrl_tx = Arc::clone(&ctrl_tx);
        move |msg| match msg {
            PwControl::Stop => mainloop.quit(),
            PwControl::DetachSlot(slot) => {
                // Take the handle OUT of RefCell before calling shutdown() so any re-entrant
                // PipeWire state_changed callback never trips a RefCell borrow conflict.
                let (removed, both_gone) = {
                    let mut guard = slots.borrow_mut();
                    let removed = match slot {
                        DualShareSlot::SlotA => guard.0.take(),
                        DualShareSlot::SlotB => guard.1.take(),
                    };
                    let both_gone = guard.0.is_none() && guard.1.is_none();
                    (removed, both_gone)
                };
                if let Some(handle) = removed {
                    handle.shutdown();
                }
                if both_gone {
                    send_pw_stop_once(&ctrl_tx, &stop_flag, &stop_sent);
                    mainloop.quit();
                }
            }
            PwControl::UpdateAudioFilter(_) => {}
        }
    });

    let gate_timer = Rc::clone(&startup_gate);
    let ready_timer = mainloop.loop_().add_timer(move |_| {
        gate_timer.borrow_mut().force_ready_ok();
    });
    let _ = ready_timer.update_timer(Some(PW_VIDEO_READY_TIMEOUT), None);

    if !stop_flag.load(Ordering::Acquire) {
        mainloop.run();
    }
    drop(ready_timer);
    tracing::info!(
        stream_kind = "dual_video",
        "Dual-App PipeWire mainloop exited and disconnecting remaining slots"
    );
    let (rem_a, rem_b) = {
        let mut guard = slots.borrow_mut();
        (guard.0.take(), guard.1.take())
    };
    if let Some(handle) = rem_a {
        handle.shutdown();
    }
    if let Some(handle) = rem_b {
        handle.shutdown();
    }
    drop(_ctrl_listener);
    drop(core);
    drop(context);
    drop(mainloop);
}

#[inline]
fn video_framerate_range(target_fps: u32) -> (Fraction, Fraction, Fraction) {
    let fps = target_fps.clamp(1, 240);
    (
        Fraction { num: fps, denom: 1 },
        Fraction { num: 0, denom: 1 },
        Fraction { num: fps, denom: 1 },
    )
}

fn build_video_enum_format_pod(preferred: PixelFormat, target_fps: u32) -> Result<Vec<u8>, String> {
    let mut all_formats = vec![
        VideoFormat::NV12,
        VideoFormat::I420,
        VideoFormat::BGRA,
        VideoFormat::BGRx,
    ];
    let preferred_spa = match preferred {
        PixelFormat::Nv12 => VideoFormat::NV12,
        PixelFormat::I420 => VideoFormat::I420,
        PixelFormat::Bgra => VideoFormat::BGRA,
    };
    all_formats.retain(|f| *f != preferred_spa);
    let alternatives: Vec<Id> = all_formats.into_iter().map(|f| Id(f.as_raw())).collect();
    let (fps_default, fps_min, fps_max) = video_framerate_range(target_fps);

    let obj = SpaObject {
        type_: SpaTypes::ObjectParamFormat.as_raw(),
        id: ParamType::EnumFormat.as_raw(),
        properties: vec![
            SpaProperty::new(
                FormatProperties::MediaType.as_raw(),
                SpaValue::Id(Id(MediaType::Video.as_raw())),
            ),
            SpaProperty::new(
                FormatProperties::MediaSubtype.as_raw(),
                SpaValue::Id(Id(MediaSubtype::Raw.as_raw())),
            ),
            SpaProperty::new(
                FormatProperties::VideoFormat.as_raw(),
                SpaValue::Choice(ChoiceValue::Id(Choice(
                    ChoiceFlags::empty(),
                    ChoiceEnum::Enum {
                        default: Id(preferred_spa.as_raw()),
                        alternatives,
                    },
                ))),
            ),
            SpaProperty::new(
                FormatProperties::VideoSize.as_raw(),
                SpaValue::Choice(ChoiceValue::Rectangle(Choice(
                    ChoiceFlags::empty(),
                    ChoiceEnum::Range {
                        default: Rectangle {
                            width: 1920,
                            height: 1080,
                        },
                        min: Rectangle {
                            width: 1,
                            height: 1,
                        },
                        max: Rectangle {
                            width: 16_384,
                            height: 16_384,
                        },
                    },
                ))),
            ),
            SpaProperty::new(
                FormatProperties::VideoFramerate.as_raw(),
                SpaValue::Choice(ChoiceValue::Fraction(Choice(
                    ChoiceFlags::empty(),
                    ChoiceEnum::Range {
                        default: fps_default,
                        min: fps_min,
                        max: fps_max,
                    },
                ))),
            ),
        ],
    };

    PodSerializer::serialize(Cursor::new(Vec::new()), &SpaValue::Object(obj))
        .map(|(cursor, _)| cursor.into_inner())
        .map_err(|err| format!("{err:?}"))
}

fn build_cpu_mappable_buffers_pod() -> Result<Vec<u8>, String> {
    let mem_mask =
        (1i32 << DataType::MemFd.as_raw() as i32) | (1i32 << DataType::MemPtr.as_raw() as i32);
    let obj = SpaObject {
        type_: SpaTypes::ObjectParamBuffers.as_raw(),
        id: ParamType::Buffers.as_raw(),
        properties: vec![
            SpaProperty::new(spa_sys::SPA_PARAM_BUFFERS_buffers, buffers_choice()),
            SpaProperty::new(spa_sys::SPA_PARAM_BUFFERS_dataType, SpaValue::Int(mem_mask)),
        ],
    };
    PodSerializer::serialize(Cursor::new(Vec::new()), &SpaValue::Object(obj))
        .map(|(cursor, _)| cursor.into_inner())
        .map_err(|err| format!("{err:?}"))
}

fn buffers_choice() -> SpaValue {
    SpaValue::Choice(ChoiceValue::Int(Choice(
        ChoiceFlags::empty(),
        ChoiceEnum::Range {
            default: 3,
            min: 2,
            max: 6,
        },
    )))
}

/// Packs `rows` rows of `row_bytes` from `src` into `out` (cleared first, preserving capacity).
fn append_rows_tightly_into(
    src: &[u8],
    src_stride: usize,
    row_bytes: usize,
    rows: usize,
    out: &mut Vec<u8>,
) -> Option<()> {
    if rows == 0 || row_bytes == 0 || src_stride < row_bytes {
        return None;
    }
    let min_required = (rows - 1).checked_mul(src_stride)?.checked_add(row_bytes)?;
    if src.len() < min_required {
        return None;
    }
    let total = row_bytes.checked_mul(rows)?;
    out.reserve(total);
    for r in 0..rows {
        let start = r * src_stride;
        out.extend_from_slice(&src[start..start + row_bytes]);
    }
    Some(())
}

fn pack_rows_tightly_into(
    src: &[u8],
    src_stride: usize,
    row_bytes: usize,
    rows: usize,
    out: &mut Vec<u8>,
) -> Option<()> {
    out.clear();
    append_rows_tightly_into(src, src_stride, row_bytes, rows, out)
}

fn recycle_buf(buf: Vec<u8>, recycler: Option<&FrameBufferRecycler>) {
    if let Some(r) = recycler {
        if buf.capacity() > 0 {
            r.recycle(buf);
        }
    }
}

fn take_pool_buf(pool: Option<&CaptureVideoBufferPool>) -> (Vec<u8>, Option<FrameBufferRecycler>) {
    match pool {
        Some(pool) => {
            let (buf, recycler) = pool.take();
            (buf, Some(recycler))
        }
        None => (Vec::new(), None),
    }
}

#[cfg(test)]
fn extract_bgra_frame_from_chunk(
    width: u32,
    height: u32,
    raw_stride: u32,
    slice: &[u8],
    timestamp_us: u64,
) -> Option<RawVideoFrame> {
    extract_bgra_frame_from_chunk_pooled(width, height, raw_stride, slice, timestamp_us, None)
}

fn extract_bgra_frame_from_chunk_pooled(
    width: u32,
    height: u32,
    raw_stride: u32,
    slice: &[u8],
    timestamp_us: u64,
    pool: Option<&CaptureVideoBufferPool>,
) -> Option<RawVideoFrame> {
    if width == 0 || height == 0 {
        return None;
    }
    let row_bytes = width.checked_mul(4)?;
    let stride = if raw_stride == 0 {
        row_bytes
    } else {
        raw_stride
    };
    if stride < row_bytes {
        return None;
    }
    let full_len = (stride as usize).checked_mul(height as usize)?;
    let (mut buf, recycler) = take_pool_buf(pool);
    if slice.len() >= full_len {
        // Downstream `libyuv::argb_to_i420` ignores byte 3 (`A`/`X`) and
        // `VideoViewport::convert_frame_to_render_image` enforces `px[3] = 0xFF`, so no
        // per-pixel BGRx alpha sweep is needed on the PipeWire capture thread.
        buf.clear();
        buf.reserve_exact(full_len);
        buf.extend_from_slice(&slice[..full_len]);
        RawVideoFrame::new_with_recycler(
            PixelFormat::Bgra,
            width,
            height,
            [stride, 0, 0],
            buf,
            timestamp_us,
            recycler,
        )
        .ok()
    } else {
        let packed = pack_rows_tightly_into(
            slice,
            stride as usize,
            row_bytes as usize,
            height as usize,
            &mut buf,
        );
        if packed.is_none() {
            recycle_buf(buf, recycler.as_ref());
            return None;
        }
        RawVideoFrame::new_with_recycler(
            PixelFormat::Bgra,
            width,
            height,
            [row_bytes, 0, 0],
            buf,
            timestamp_us,
            recycler,
        )
        .ok()
    }
}

#[cfg(test)]
fn extract_nv12_multi_plane_frame(
    width: u32,
    height: u32,
    y_slice: &[u8],
    raw_s0: u32,
    uv_slice: &[u8],
    raw_s1: u32,
    timestamp_us: u64,
) -> Option<RawVideoFrame> {
    extract_nv12_multi_plane_frame_pooled(
        width,
        height,
        y_slice,
        raw_s0,
        uv_slice,
        raw_s1,
        timestamp_us,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
fn extract_nv12_multi_plane_frame_pooled(
    width: u32,
    height: u32,
    y_slice: &[u8],
    raw_s0: u32,
    uv_slice: &[u8],
    raw_s1: u32,
    timestamp_us: u64,
    pool: Option<&CaptureVideoBufferPool>,
) -> Option<RawVideoFrame> {
    let even_w = width & !1;
    let even_h = height & !1;
    if even_w < 2 || even_h < 2 {
        return None;
    }
    let s0 = if raw_s0 == 0 { width } else { raw_s0 };
    let s1 = if raw_s1 == 0 { width } else { raw_s1 };
    if s0 < even_w || s1 < even_w {
        return None;
    }
    let y_need = (s0 as usize).checked_mul(even_h as usize)?;
    let uv_rows = (even_h / 2) as usize;
    let uv_need = (s1 as usize).checked_mul(uv_rows)?;
    let (mut buf, recycler) = take_pool_buf(pool);
    if y_slice.len() >= y_need && uv_slice.len() >= uv_need {
        RawVideoFrame::from_planes_with_buffer(
            PixelFormat::Nv12,
            even_w,
            even_h,
            &[(&y_slice[..y_need], s0), (&uv_slice[..uv_need], s1)],
            timestamp_us,
            buf,
            recycler,
        )
        .ok()
    } else {
        let total = (even_w as usize)
            .checked_mul(even_h as usize)?
            .checked_add((even_w as usize).checked_mul(uv_rows)?)?;
        buf.clear();
        buf.reserve_exact(total);
        let y_packed = append_rows_tightly_into(
            y_slice,
            s0 as usize,
            even_w as usize,
            even_h as usize,
            &mut buf,
        );
        let uv_packed = if y_packed.is_some() {
            append_rows_tightly_into(uv_slice, s1 as usize, even_w as usize, uv_rows, &mut buf)
        } else {
            None
        };
        if y_packed.is_none() || uv_packed.is_none() {
            recycle_buf(buf, recycler.as_ref());
            return None;
        }
        RawVideoFrame::new_with_recycler(
            PixelFormat::Nv12,
            even_w,
            even_h,
            [even_w, even_w, 0],
            buf,
            timestamp_us,
            recycler,
        )
        .ok()
    }
}

#[cfg(test)]
fn extract_nv12_single_plane_frame(
    width: u32,
    height: u32,
    raw_stride: u32,
    slice: &[u8],
    timestamp_us: u64,
) -> Option<RawVideoFrame> {
    extract_nv12_single_plane_frame_pooled(width, height, raw_stride, slice, timestamp_us, None)
}

fn extract_nv12_single_plane_frame_pooled(
    width: u32,
    height: u32,
    raw_stride: u32,
    slice: &[u8],
    timestamp_us: u64,
    pool: Option<&CaptureVideoBufferPool>,
) -> Option<RawVideoFrame> {
    let even_w = width & !1;
    let even_h = height & !1;
    if even_w < 2 || even_h < 2 {
        return None;
    }
    let stride = if raw_stride == 0 { width } else { raw_stride };
    if stride < even_w {
        return None;
    }
    let stride_usize = stride as usize;
    let uv_rows = (even_h / 2) as usize;
    let uv_off_full = stride_usize.checked_mul(height as usize)?;
    let uv_min_bytes = (uv_rows - 1)
        .checked_mul(stride_usize)?
        .checked_add(even_w as usize)?;

    if height == even_h {
        let full_len = uv_off_full.checked_add(stride_usize.checked_mul(uv_rows)?)?;
        if slice.len() >= full_len {
            let (mut buf, recycler) = take_pool_buf(pool);
            buf.clear();
            buf.reserve_exact(full_len);
            buf.extend_from_slice(&slice[..full_len]);
            return RawVideoFrame::new_with_recycler(
                PixelFormat::Nv12,
                even_w,
                even_h,
                [stride, stride, 0],
                buf,
                timestamp_us,
                recycler,
            )
            .ok();
        }
    }

    let uv_offset = if slice.len() >= uv_off_full.saturating_add(uv_min_bytes) {
        uv_off_full
    } else {
        let uv_off_even = stride_usize.checked_mul(even_h as usize)?;
        if slice.len() >= uv_off_even.saturating_add(uv_min_bytes) {
            uv_off_even
        } else {
            return None;
        }
    };
    let y_slice = slice.get(..uv_offset)?;
    let uv_slice = slice.get(uv_offset..)?;
    extract_nv12_multi_plane_frame_pooled(
        even_w,
        even_h,
        y_slice,
        stride,
        uv_slice,
        stride,
        timestamp_us,
        pool,
    )
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
fn extract_i420_multi_plane_frame(
    width: u32,
    height: u32,
    y_slice: &[u8],
    raw_s0: u32,
    u_slice: &[u8],
    raw_s1: u32,
    v_slice: &[u8],
    raw_s2: u32,
    timestamp_us: u64,
) -> Option<RawVideoFrame> {
    extract_i420_multi_plane_frame_pooled(
        width,
        height,
        y_slice,
        raw_s0,
        u_slice,
        raw_s1,
        v_slice,
        raw_s2,
        timestamp_us,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
fn extract_i420_multi_plane_frame_pooled(
    width: u32,
    height: u32,
    y_slice: &[u8],
    raw_s0: u32,
    u_slice: &[u8],
    raw_s1: u32,
    v_slice: &[u8],
    raw_s2: u32,
    timestamp_us: u64,
    pool: Option<&CaptureVideoBufferPool>,
) -> Option<RawVideoFrame> {
    let even_w = width & !1;
    let even_h = height & !1;
    if even_w < 2 || even_h < 2 {
        return None;
    }
    let half_w = even_w / 2;
    let half_h = (even_h / 2) as usize;
    let s0 = if raw_s0 == 0 { width } else { raw_s0 };
    let default_uv = width.div_ceil(2);
    let s1 = if raw_s1 == 0 { default_uv } else { raw_s1 };
    let s2 = if raw_s2 == 0 { default_uv } else { raw_s2 };
    if s0 < even_w || s1 < half_w || s2 < half_w {
        return None;
    }
    let y_need = (s0 as usize).checked_mul(even_h as usize)?;
    let u_need = (s1 as usize).checked_mul(half_h)?;
    let v_need = (s2 as usize).checked_mul(half_h)?;
    let (mut buf, recycler) = take_pool_buf(pool);
    if y_slice.len() >= y_need && u_slice.len() >= u_need && v_slice.len() >= v_need {
        RawVideoFrame::from_planes_with_buffer(
            PixelFormat::I420,
            even_w,
            even_h,
            &[
                (&y_slice[..y_need], s0),
                (&u_slice[..u_need], s1),
                (&v_slice[..v_need], s2),
            ],
            timestamp_us,
            buf,
            recycler,
        )
        .ok()
    } else {
        let c_plane = (half_w as usize).checked_mul(half_h)?;
        let total = (even_w as usize)
            .checked_mul(even_h as usize)?
            .checked_add(c_plane.checked_mul(2)?)?;
        buf.clear();
        buf.reserve_exact(total);
        let ok = append_rows_tightly_into(
            y_slice,
            s0 as usize,
            even_w as usize,
            even_h as usize,
            &mut buf,
        )
        .and_then(|()| {
            append_rows_tightly_into(u_slice, s1 as usize, half_w as usize, half_h, &mut buf)
        })
        .and_then(|()| {
            append_rows_tightly_into(v_slice, s2 as usize, half_w as usize, half_h, &mut buf)
        });
        if ok.is_none() {
            recycle_buf(buf, recycler.as_ref());
            return None;
        }
        RawVideoFrame::new_with_recycler(
            PixelFormat::I420,
            even_w,
            even_h,
            [even_w, half_w, half_w],
            buf,
            timestamp_us,
            recycler,
        )
        .ok()
    }
}

#[cfg(test)]
fn extract_i420_single_plane_frame(
    width: u32,
    height: u32,
    raw_y_stride: u32,
    slice: &[u8],
    timestamp_us: u64,
) -> Option<RawVideoFrame> {
    extract_i420_single_plane_frame_pooled(width, height, raw_y_stride, slice, timestamp_us, None)
}

fn extract_i420_single_plane_frame_pooled(
    width: u32,
    height: u32,
    raw_y_stride: u32,
    slice: &[u8],
    timestamp_us: u64,
    pool: Option<&CaptureVideoBufferPool>,
) -> Option<RawVideoFrame> {
    let even_w = width & !1;
    let even_h = height & !1;
    if even_w < 2 || even_h < 2 {
        return None;
    }
    let y_stride = if raw_y_stride == 0 {
        width
    } else {
        raw_y_stride
    };
    let uv_stride = y_stride.div_ceil(2);
    let half_w = even_w / 2;
    let half_h = (even_h / 2) as usize;
    if y_stride < even_w || uv_stride < half_w {
        return None;
    }

    let y_stride_usize = y_stride as usize;
    let uv_stride_usize = uv_stride as usize;
    let full_chroma_rows = height.div_ceil(2) as usize;
    let u_off_full = y_stride_usize.checked_mul(height as usize)?;
    let v_off_full = u_off_full.checked_add(uv_stride_usize.checked_mul(full_chroma_rows)?)?;
    let v_min_bytes = (half_h - 1)
        .checked_mul(uv_stride_usize)?
        .checked_add(half_w as usize)?;

    if height == even_h {
        let full_len = v_off_full.checked_add(uv_stride_usize.checked_mul(half_h)?)?;
        if slice.len() >= full_len {
            let (mut buf, recycler) = take_pool_buf(pool);
            buf.clear();
            buf.reserve_exact(full_len);
            buf.extend_from_slice(&slice[..full_len]);
            return RawVideoFrame::new_with_recycler(
                PixelFormat::I420,
                even_w,
                even_h,
                [y_stride, uv_stride, uv_stride],
                buf,
                timestamp_us,
                recycler,
            )
            .ok();
        }
    }

    let (u_off, v_off) = if slice.len() >= v_off_full.saturating_add(v_min_bytes) {
        (u_off_full, v_off_full)
    } else {
        let u_off_even = y_stride_usize.checked_mul(even_h as usize)?;
        let v_off_even = u_off_even.checked_add(uv_stride_usize.checked_mul(half_h)?)?;
        if slice.len() >= v_off_even.saturating_add(v_min_bytes) {
            (u_off_even, v_off_even)
        } else {
            return None;
        }
    };
    let y_slice = slice.get(..u_off)?;
    let u_slice = slice.get(u_off..v_off)?;
    let v_slice = slice.get(v_off..)?;
    extract_i420_multi_plane_frame_pooled(
        even_w,
        even_h,
        y_slice,
        y_stride,
        u_slice,
        uv_stride,
        v_slice,
        uv_stride,
        timestamp_us,
        pool,
    )
}

fn extract_video_frame(
    spa_format: VideoFormat,
    width: u32,
    height: u32,
    datas: &mut [pw::spa::buffer::Data],
    pool: Option<&CaptureVideoBufferPool>,
) -> Option<RawVideoFrame> {
    let timestamp_us = now_us();

    match spa_format {
        VideoFormat::BGRA | VideoFormat::BGRx => {
            let data = datas.first_mut()?;
            let stride = u32::try_from(data.chunk().stride()).ok()?;
            let offset = data.chunk().offset() as usize;
            let size = data.chunk().size() as usize;
            // Guard 3: never panic if chunk data is unmapped/None.
            let Some(raw) = data.data() else {
                tracing::trace!("Skipping unmapped PipeWire video chunk (data is None)");
                return None;
            };
            let end = offset.checked_add(size)?;
            let slice = raw.get(offset..end)?;
            extract_bgra_frame_from_chunk_pooled(width, height, stride, slice, timestamp_us, pool)
        }
        VideoFormat::NV12 => {
            if datas.len() >= 2 {
                let (d0, rest) = datas.split_at_mut(1);
                let d1 = &mut rest[0];
                let s0 = u32::try_from(d0[0].chunk().stride()).ok().unwrap_or(0);
                let s1 = u32::try_from(d1.chunk().stride()).ok().unwrap_or(0);
                let off0 = d0[0].chunk().offset() as usize;
                let sz0 = d0[0].chunk().size() as usize;
                let off1 = d1.chunk().offset() as usize;
                let sz1 = d1.chunk().size() as usize;
                let (Some(raw0), Some(raw1)) = (d0[0].data(), d1.data()) else {
                    tracing::trace!("Skipping unmapped multi-plane PipeWire NV12 chunk");
                    return None;
                };
                let p0 = raw0.get(off0..off0.checked_add(sz0)?)?;
                let p1 = raw1.get(off1..off1.checked_add(sz1)?)?;
                extract_nv12_multi_plane_frame_pooled(
                    width,
                    height,
                    p0,
                    s0,
                    p1,
                    s1,
                    timestamp_us,
                    pool,
                )
            } else {
                let data = datas.first_mut()?;
                let stride = u32::try_from(data.chunk().stride()).ok().unwrap_or(0);
                let offset = data.chunk().offset() as usize;
                let size = data.chunk().size() as usize;
                let Some(raw) = data.data() else {
                    tracing::trace!("Skipping unmapped single-chunk PipeWire NV12 buffer");
                    return None;
                };
                let slice = raw.get(offset..offset.checked_add(size)?)?;
                extract_nv12_single_plane_frame_pooled(
                    width,
                    height,
                    stride,
                    slice,
                    timestamp_us,
                    pool,
                )
            }
        }
        VideoFormat::I420 => {
            if datas.len() >= 3 {
                let (d0, rest) = datas.split_at_mut(1);
                let (d1, d2) = rest.split_at_mut(1);
                let s0 = u32::try_from(d0[0].chunk().stride()).ok().unwrap_or(0);
                let s1 = u32::try_from(d1[0].chunk().stride()).ok().unwrap_or(0);
                let s2 = u32::try_from(d2[0].chunk().stride()).ok().unwrap_or(0);
                let off0 = d0[0].chunk().offset() as usize;
                let sz0 = d0[0].chunk().size() as usize;
                let off1 = d1[0].chunk().offset() as usize;
                let sz1 = d1[0].chunk().size() as usize;
                let off2 = d2[0].chunk().offset() as usize;
                let sz2 = d2[0].chunk().size() as usize;
                let (Some(raw0), Some(raw1), Some(raw2)) =
                    (d0[0].data(), d1[0].data(), d2[0].data())
                else {
                    tracing::trace!("Skipping unmapped multi-plane PipeWire I420 chunk");
                    return None;
                };
                let p0 = raw0.get(off0..off0.checked_add(sz0)?)?;
                let p1 = raw1.get(off1..off1.checked_add(sz1)?)?;
                let p2 = raw2.get(off2..off2.checked_add(sz2)?)?;
                extract_i420_multi_plane_frame_pooled(
                    width,
                    height,
                    p0,
                    s0,
                    p1,
                    s1,
                    p2,
                    s2,
                    timestamp_us,
                    pool,
                )
            } else {
                let data = datas.first_mut()?;
                let y_stride = u32::try_from(data.chunk().stride()).ok().unwrap_or(0);
                let offset = data.chunk().offset() as usize;
                let size = data.chunk().size() as usize;
                let Some(raw) = data.data() else {
                    tracing::trace!("Skipping unmapped single-chunk PipeWire I420 buffer");
                    return None;
                };
                let slice = raw.get(offset..offset.checked_add(size)?)?;
                extract_i420_single_plane_frame_pooled(
                    width,
                    height,
                    y_stride,
                    slice,
                    timestamp_us,
                    pool,
                )
            }
        }
        other => {
            tracing::debug!(?other, "Ignoring unsupported PipeWire video format");
            None
        }
    }
}

/// Linux PipeWire isolated application/system audio capture (strictly separate from microphone).
#[derive(Debug, Default, Clone, Copy)]
pub struct LinuxAppAudioCapture;

impl AppAudioCaptureSource for LinuxAppAudioCapture {
    async fn list_targets(&self) -> Result<Vec<AppAudioTargetDescriptor>, MediaError> {
        tokio::task::spawn_blocking(discover_pipewire_audio_targets)
            .await
            .map_err(|err| MediaError::Backend(format!("PipeWire audio discovery failed: {err}")))?
    }

    async fn enumerate_audio_apps(&self) -> Result<Vec<AudioAppEntry>, MediaError> {
        tokio::task::spawn_blocking(enumerate_pipewire_audio_apps)
            .await
            .map_err(|err| {
                MediaError::Backend(format!("PipeWire audio app enumeration failed: {err}"))
            })?
    }

    async fn start_capture(
        &self,
        req: AppAudioCaptureRequest,
    ) -> Result<AudioCaptureSession, MediaError> {
        let (frame_tx, frame_rx) = crate::channel::try_frame_channel(req.queue_capacity)?;
        let (ended_tx, ended_rx) = flume::bounded::<Option<String>>(1);
        let (ctrl_tx, ctrl_rx) = pw::channel::channel::<PwControl>();
        let ctrl_tx = Arc::new(ctrl_tx);
        let ctrl_tx_loop = Arc::clone(&ctrl_tx);
        let stop_flag = Arc::new(AtomicBool::new(false));
        let stop_flag_loop = Arc::clone(&stop_flag);
        let stop_sent = Arc::new(AtomicBool::new(false));
        let stop_sent_loop = Arc::clone(&stop_sent);
        let (ready_tx, ready_rx) = tokio::sync::oneshot::channel::<Result<(), String>>();

        let target_clone = req.target.clone();
        let channels = req.channels;
        let audio_filter = req.audio_filter.sanitized();

        let join_handle = thread::Builder::new()
            .name("ratrix-pw-audio".to_owned())
            .spawn(move || {
                run_audio_loop(
                    target_clone,
                    channels,
                    audio_filter,
                    frame_tx,
                    ended_tx,
                    ctrl_rx,
                    ctrl_tx_loop,
                    stop_flag_loop,
                    stop_sent_loop,
                    ready_tx,
                );
            })
            .map_err(|err| {
                MediaError::Backend(format!("failed to spawn PipeWire audio thread: {err}"))
            })?;

        match ready_rx.await {
            Ok(Ok(())) => {}
            Ok(Err(reason)) => {
                send_pw_stop_once(&ctrl_tx, &stop_flag, &stop_sent);
                let _ = tokio::time::timeout(
                    PW_STOP_TIMEOUT,
                    tokio::task::spawn_blocking(move || {
                        let _ = join_handle.join();
                    }),
                )
                .await;
                return Err(MediaError::Backend(reason));
            }
            Err(_) => {
                send_pw_stop_once(&ctrl_tx, &stop_flag, &stop_sent);
                let _ = tokio::time::timeout(
                    PW_STOP_TIMEOUT,
                    tokio::task::spawn_blocking(move || {
                        let _ = join_handle.join();
                    }),
                )
                .await;
                return Err(MediaError::Backend(
                    "PipeWire audio capture thread exited during startup".to_owned(),
                ));
            }
        }

        let controller = PipeWireSessionController {
            stream_kind: "audio",
            ctrl_tx,
            stop_flag,
            stop_sent,
            join_handle: Mutex::new(Some(join_handle)),
            portal_close_tx: Mutex::new(None),
            portal_session_task: tokio::sync::Mutex::new(None),
        };

        Ok(
            AudioCaptureSession::new(frame_rx, req.target, Box::new(controller))
                .with_ended_receiver(ended_rx),
        )
    }
}

fn discover_pipewire_audio_targets() -> Result<Vec<AppAudioTargetDescriptor>, MediaError> {
    ensure_pipewire_init();

    let mut targets = vec![AppAudioTargetDescriptor {
        target: AppAudioTarget::SystemLoopback,
        display_name: "System Audio (PipeWire Sink Monitor)".to_owned(),
        binary_name: None,
        process_id: None,
    }];

    let Ok(mainloop) = MainLoopRc::new(None) else {
        return Ok(targets);
    };
    let Ok(context) = ContextRc::new(&mainloop, None) else {
        return Ok(targets);
    };
    let Ok(core) = context.connect_rc(None) else {
        return Ok(targets);
    };
    let Ok(registry) = core.get_registry() else {
        return Ok(targets);
    };

    let discovered: Rc<RefCell<Vec<AppAudioTargetDescriptor>>> = Rc::new(RefCell::new(Vec::new()));
    let self_pid = std::process::id();

    let pending = core.sync(0).ok();
    let ml_done = mainloop.clone();
    let _core_listener = core
        .add_listener_local()
        .done(move |id, seq| {
            if Some(seq) == pending && id == pw::core::PW_ID_CORE {
                ml_done.quit();
            }
        })
        .register();

    let ml_timeout = mainloop.clone();
    let timer = mainloop.loop_().add_timer(move |_| ml_timeout.quit());
    let _ = timer.update_timer(Some(Duration::from_millis(800)), None);

    let discovered_reg = Rc::clone(&discovered);
    let _reg_listener = registry
        .add_listener_local()
        .global(move |global| {
            if global.type_ != ObjectType::Node {
                return;
            }
            let Some(props) = global.props else {
                return;
            };
            if props.get(*pw::keys::MEDIA_CLASS) != Some("Stream/Output/Audio") {
                return;
            }
            let pid = props
                .get(*pw::keys::APP_PROCESS_ID)
                .and_then(|s| s.parse::<u32>().ok());
            let node_name = props.get(*pw::keys::NODE_NAME);
            let app_name_prop = props.get(*pw::keys::APP_NAME);
            let binary_name_prop = props.get(*pw::keys::APP_PROCESS_BINARY);
            if pid == Some(self_pid)
                || is_ratrix_own_audio_node_name(node_name)
                || is_ratrix_own_audio_node_name(app_name_prop)
                || is_ratrix_own_audio_node_name(binary_name_prop)
            {
                return;
            }
            let node_serial = props
                .get(*pw::keys::OBJECT_SERIAL)
                .or(node_name)
                .map(str::to_owned)
                .unwrap_or_else(|| global.id.to_string());
            let app_name = app_name_prop
                .or_else(|| props.get(*pw::keys::NODE_DESCRIPTION))
                .or(node_name)
                .unwrap_or("Application Audio")
                .to_owned();
            let binary_name = binary_name_prop.map(str::to_owned);

            discovered_reg.borrow_mut().push(AppAudioTargetDescriptor {
                target: AppAudioTarget::Application {
                    id: node_serial,
                    process_id: pid,
                    include_child_processes: true,
                },
                display_name: app_name,
                binary_name,
                process_id: pid,
            });
        })
        .register();

    mainloop.run();
    targets.extend(discovered.borrow().iter().cloned());
    Ok(targets)
}

/// On-demand PipeWire `Stream/Output/Audio` enumeration returning grouped [`AudioAppEntry`] items
/// with Ratrix itself and EasyEffects/virtual monitor plumbing unconditionally excluded.
fn enumerate_pipewire_audio_apps() -> Result<Vec<AudioAppEntry>, MediaError> {
    ensure_pipewire_init();

    let Ok(mainloop) = MainLoopRc::new(None) else {
        return Ok(Vec::new());
    };
    let Ok(context) = ContextRc::new(&mainloop, None) else {
        return Ok(Vec::new());
    };
    let Ok(core) = context.connect_rc(None) else {
        return Ok(Vec::new());
    };
    let Ok(registry) = core.get_registry() else {
        return Ok(Vec::new());
    };

    let raw_streams: Rc<RefCell<Vec<RawAudioAppStream>>> = Rc::new(RefCell::new(Vec::new()));
    let self_pid = std::process::id();

    let pending = core.sync(0).ok();
    let ml_done = mainloop.clone();
    let _core_listener = core
        .add_listener_local()
        .done(move |id, seq| {
            if Some(seq) == pending && id == pw::core::PW_ID_CORE {
                ml_done.quit();
            }
        })
        .register();

    let ml_timeout = mainloop.clone();
    let timer = mainloop.loop_().add_timer(move |_| ml_timeout.quit());
    let _ = timer.update_timer(Some(Duration::from_millis(800)), None);

    let streams_reg = Rc::clone(&raw_streams);
    let _reg_listener = registry
        .add_listener_local()
        .global(move |global| {
            if global.type_ != ObjectType::Node {
                return;
            }
            let Some(props) = global.props else {
                return;
            };
            if props.get(*pw::keys::MEDIA_CLASS) != Some("Stream/Output/Audio") {
                return;
            }
            let pid = props
                .get(*pw::keys::APP_PROCESS_ID)
                .and_then(|s| s.parse::<u32>().ok());
            let node_name = props.get(*pw::keys::NODE_NAME).map(str::to_owned);
            let app_name = props
                .get(*pw::keys::APP_NAME)
                .or_else(|| props.get(*pw::keys::NODE_DESCRIPTION))
                .map(str::to_owned);
            let binary_name = props.get(*pw::keys::APP_PROCESS_BINARY).map(str::to_owned);
            streams_reg.borrow_mut().push(RawAudioAppStream {
                pid,
                node_name,
                app_name,
                binary_name,
            });
        })
        .register();

    mainloop.run();
    drop(timer);
    drop(_reg_listener);
    drop(_core_listener);
    drop(registry);
    drop(core);
    drop(context);
    drop(mainloop);

    let entries = group_audio_app_entries(&raw_streams.borrow(), self_pid);
    Ok(entries)
}

const PW_AUDIO_READY_TIMEOUT: Duration = Duration::from_millis(750);

struct AudioStreamState {
    info: AudioInfoRaw,
    negotiated: bool,
    resampler: Option<LinearResampler>,
    last_rate: u32,
}

/// Tracks startup readiness (`ready_tx`) vs post-start unexpected termination (`ended_tx`).
struct AudioLifecycleNotifier {
    ready_tx: Option<tokio::sync::oneshot::Sender<Result<(), String>>>,
    ended_tx: flume::Sender<Option<String>>,
    ended_sent: bool,
}

impl AudioLifecycleNotifier {
    fn new(
        ready_tx: tokio::sync::oneshot::Sender<Result<(), String>>,
        ended_tx: flume::Sender<Option<String>>,
    ) -> Self {
        Self {
            ready_tx: Some(ready_tx),
            ended_tx,
            ended_sent: false,
        }
    }

    fn is_ready(&self) -> bool {
        self.ready_tx.is_none()
    }

    fn mark_ready_ok(&mut self) {
        if let Some(tx) = self.ready_tx.take() {
            let _ = tx.send(Ok(()));
        }
    }

    fn report_error(&mut self, reason: String, intentional_stop: bool) {
        if let Some(tx) = self.ready_tx.take() {
            let _ = tx.send(Err(reason));
            return;
        }
        if !intentional_stop && !self.ended_sent {
            self.ended_sent = true;
            let _ = self.ended_tx.try_send(Some(reason));
        }
    }

    fn report_disconnected(&mut self, intentional_stop: bool) {
        if let Some(tx) = self.ready_tx.take() {
            let _ = tx.send(Err(
                "PipeWire audio capture stream disconnected before becoming ready".to_owned(),
            ));
            return;
        }
        if !intentional_stop && !self.ended_sent {
            self.ended_sent = true;
            let _ = self.ended_tx.try_send(None);
        }
    }
}

/// Returns `true` when a PipeWire node/app/binary label belongs to Ratrix itself
/// (including native voice, playback, soundboard, voice-note, and screenshare streams).
#[inline]
pub(crate) fn is_ratrix_own_audio_node_name(raw: Option<&str>) -> bool {
    is_ratrix_own_audio_label(raw)
}

/// Captured identity of a selected per-app audio stream so recreated streams (new
/// `object.serial` or child/worker PIDs in Wine/Proton/Electron) can be re-acquired strictly
/// without falling back to any other app or mic.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AppAudioIdentity {
    pub initial_target_id: String,
    pub node_name: Option<String>,
    pub app_name: Option<String>,
    pub binary_name: Option<String>,
    pub process_id: Option<u32>,
}

impl AppAudioIdentity {
    /// Seeds a fallback [`AppAudioIdentity`] from [`AppAudioTarget::Application`] metadata so
    /// re-acquisition still works if the transient stream disappeared between `list_targets` and
    /// `start_capture`.
    pub(crate) fn from_target_fallback(target: &AppAudioTarget) -> Option<Self> {
        let AppAudioTarget::Application { id, process_id, .. } = target else {
            return None;
        };
        let trimmed = id.trim();
        let node_name = if !trimmed.is_empty()
            && trimmed.parse::<u64>().is_err()
            && !trimmed.starts_with("pid:")
        {
            Some(trimmed.to_owned())
        } else {
            None
        };
        if process_id.is_none() && node_name.is_none() {
            return None;
        }
        Some(Self {
            initial_target_id: trimmed.to_owned(),
            node_name,
            app_name: None,
            binary_name: None,
            process_id: *process_id,
        })
    }
}

fn normalize_app_binary_name(raw: Option<&str>) -> Option<String> {
    let trimmed = raw?.trim();
    if trimmed.is_empty() {
        return None;
    }
    let base = trimmed.rsplit(['/', '\\']).next().unwrap_or(trimmed).trim();
    if base.is_empty() {
        None
    } else {
        Some(base.to_ascii_lowercase())
    }
}

/// Returns `true` only when a PipeWire node strictly matches the originally selected application.
///
/// Self-exclusion (`self_pid` and Ratrix's own audio node/app/binary names) is always enforced
/// first. Matching order:
/// 1. Exact `process_id` match when present and equal.
/// 2. Cross-PID fallback (never hard-reject solely on PID change, supporting Wine/Proton `.exe`
///    and Electron/Chromium multi-process audio streams):
///    - Normalized `binary_name` match (requiring an `app_name` or `node_name` tie-break when the
///      binary is a generic runtime wrapper such as `wine64-preloader`, `wineserver`, `python*`,
///      or `java`), OR
///    - Non-empty `app_name` match, OR
///    - Non-empty `node_name` match when both `binary_name` and `app_name` are absent.
pub(crate) fn matches_recreated_app_target(
    identity: &AppAudioIdentity,
    media_class: Option<&str>,
    self_pid: u32,
    pid: Option<u32>,
    node_name: Option<&str>,
    app_name: Option<&str>,
    binary_name: Option<&str>,
) -> bool {
    if media_class != Some("Stream/Output/Audio") {
        return false;
    }
    if pid == Some(self_pid)
        || is_ratrix_own_audio_node_name(node_name)
        || is_ratrix_own_audio_node_name(app_name)
        || is_ratrix_own_audio_node_name(binary_name)
    {
        return false;
    }
    fn clean_opt(raw: Option<&str>) -> Option<&str> {
        raw.map(str::trim).filter(|s| !s.is_empty())
    }
    let eq_opt = |expected: Option<&str>, actual: Option<&str>| match (
        clean_opt(expected),
        clean_opt(actual),
    ) {
        (Some(e), Some(a)) => e.eq_ignore_ascii_case(a),
        _ => false,
    };

    // 1. Exact process_id match when present and equal.
    if let Some(expected_pid) = identity.process_id {
        if pid == Some(expected_pid) {
            return true;
        }
    }

    // 2a. Normalized binary_name match (with tie-break required for generic wrappers).
    let expected_bin = normalize_app_binary_name(identity.binary_name.as_deref());
    let actual_bin = normalize_app_binary_name(binary_name);
    if let (Some(exp_b), Some(act_b)) = (expected_bin.as_deref(), actual_bin.as_deref()) {
        if exp_b == act_b {
            if is_generic_wrapper_binary(exp_b) {
                let exp_app = clean_opt(identity.app_name.as_deref());
                let act_app = clean_opt(app_name);
                if let (Some(ea), Some(aa)) = (exp_app, act_app) {
                    return ea.eq_ignore_ascii_case(aa);
                }
                return eq_opt(identity.node_name.as_deref(), node_name);
            }
            return true;
        }
    }

    // 2b. Matching non-empty app_name (supports multi-process / wrapper->child `.exe` transitions).
    if eq_opt(identity.app_name.as_deref(), app_name) {
        return true;
    }

    // 2c. Matching node_name when binary_name and app_name are both absent on identity.
    let has_binary_or_app =
        expected_bin.is_some() || clean_opt(identity.app_name.as_deref()).is_some();
    !has_binary_or_app && eq_opt(identity.node_name.as_deref(), node_name)
}

/// Returns `true` when a PipeWire `Stream/Output/Audio` node belongs to another app and should be
/// mixed into Ratrix's echo-free `SystemLoopback` capture.
///
/// Excludes:
/// - Ratrix itself (`pid == self_pid` or Ratrix native/ALSA/capture node names)
/// - EasyEffects internal filter/loop nodes (`ee_soe_*`, `ee_sie_*`, `easyeffects_sink`/`source`)
/// - Does NOT blindly exclude unrelated apps' `WEBRTC VoiceEngine` streams.
pub(crate) fn should_capture_system_audio_node(
    media_class: Option<&str>,
    self_pid: u32,
    pid: Option<u32>,
    node_name: Option<&str>,
    app_name: Option<&str>,
    binary_name: Option<&str>,
) -> bool {
    if media_class != Some("Stream/Output/Audio") {
        return false;
    }
    !is_always_excluded_audio_source(self_pid, pid, node_name, app_name, binary_name)
}

fn build_audio_stream_properties(
    target: &AppAudioTarget,
) -> (&'static str, pw::properties::PropertiesBox) {
    // Never set `STREAM_CAPTURE_SINK = "true"` for per-app streams; link directly via `TARGET_OBJECT`
    // and prohibit WirePlumber from silently falling back or reconnecting onto the default mic/sink.
    let mut props = properties! {
        *pw::keys::APP_NAME => "Ratrix",
        *pw::keys::MEDIA_TYPE => "Audio",
        *pw::keys::MEDIA_CATEGORY => "Capture",
        *pw::keys::MEDIA_ROLE => "Screen",
    };
    let stream_name = match target {
        AppAudioTarget::SystemLoopback => {
            props.insert(*pw::keys::NODE_NAME, "ratrix-sys-app-capture");
            "ratrix-sys-app-capture"
        }
        AppAudioTarget::Application { id, .. } => {
            props.insert(*pw::keys::TARGET_OBJECT, id.as_str());
            props.insert(*pw::keys::NODE_NAME, "ratrix-app-audio-capture");
            props.insert("node.dont-fallback", "true");
            props.insert("node.dont-reconnect", "true");
            "ratrix-app-audio-capture"
        }
    };
    (stream_name, props)
}

const PW_APP_REACQUIRE_TIMEOUT: Duration = Duration::from_secs(5);
const PW_APP_REACQUIRE_POLL_INTERVAL: Duration = Duration::from_millis(200);
const PW_APP_MAX_REACQUIRE_ATTEMPTS: usize = 5;

fn probe_app_audio_identity(
    mainloop: &MainLoopRc,
    core: &pw::core::CoreRc,
    target_id: &str,
    fallback_pid: Option<u32>,
    self_pid: u32,
) -> Option<AppAudioIdentity> {
    let registry = core.get_registry_rc().ok()?;
    let found: Rc<RefCell<Option<AppAudioIdentity>>> = Rc::new(RefCell::new(None));
    let pending = core.sync(0).ok();
    let ml_done = mainloop.clone();
    let _core_listener = core
        .add_listener_local()
        .done(move |id, seq| {
            if Some(seq) == pending && id == pw::core::PW_ID_CORE {
                ml_done.quit();
            }
        })
        .register();
    let ml_timeout = mainloop.clone();
    let timer = mainloop.loop_().add_timer(move |_| ml_timeout.quit());
    let _ = timer.update_timer(Some(Duration::from_millis(200)), None);

    let target_owned = target_id.to_owned();
    let found_reg = Rc::clone(&found);
    let _reg_listener = registry
        .add_listener_local()
        .global(move |global| {
            if global.type_ != ObjectType::Node {
                return;
            }
            let Some(props) = global.props else {
                return;
            };
            if props.get(*pw::keys::MEDIA_CLASS) != Some("Stream/Output/Audio") {
                return;
            }
            let pid = props
                .get(*pw::keys::APP_PROCESS_ID)
                .and_then(|s| s.parse::<u32>().ok());
            let node_name = props.get(*pw::keys::NODE_NAME);
            let app_name = props.get(*pw::keys::APP_NAME);
            let binary_name = props.get(*pw::keys::APP_PROCESS_BINARY);
            if pid == Some(self_pid)
                || is_ratrix_own_audio_node_name(node_name)
                || is_ratrix_own_audio_node_name(app_name)
                || is_ratrix_own_audio_node_name(binary_name)
            {
                return;
            }
            let serial_match = props.get(*pw::keys::OBJECT_SERIAL) == Some(target_owned.as_str());
            let name_match = node_name == Some(target_owned.as_str());
            let id_match = global.id.to_string() == target_owned;
            if serial_match || name_match || id_match {
                *found_reg.borrow_mut() = Some(AppAudioIdentity {
                    initial_target_id: target_owned.clone(),
                    node_name: node_name.map(str::to_owned),
                    app_name: app_name.map(str::to_owned),
                    binary_name: binary_name.map(str::to_owned),
                    process_id: pid.or(fallback_pid),
                });
            }
        })
        .register();
    mainloop.run();
    drop(timer);
    drop(_reg_listener);
    drop(_core_listener);
    drop(registry);
    let result = found.borrow().clone();
    result
}

fn wait_for_recreated_app_target(
    mainloop: &MainLoopRc,
    core: &pw::core::CoreRc,
    identity: &AppAudioIdentity,
    self_pid: u32,
    stop_flag: &AtomicBool,
    frame_tx: &FrameSender<RawAudioFrame>,
) -> Option<String> {
    let deadline = Instant::now() + PW_APP_REACQUIRE_TIMEOUT;
    while Instant::now() < deadline {
        if stop_flag.load(Ordering::Acquire) || frame_tx.is_closed() {
            return None;
        }
        let Ok(registry) = core.get_registry_rc() else {
            return None;
        };
        let found: Rc<RefCell<Option<String>>> = Rc::new(RefCell::new(None));
        let pending = core.sync(0).ok();
        let ml_done = mainloop.clone();
        let _core_listener = core
            .add_listener_local()
            .done(move |id, seq| {
                if Some(seq) == pending && id == pw::core::PW_ID_CORE {
                    ml_done.quit();
                }
            })
            .register();
        let ml_timeout = mainloop.clone();
        let timer = mainloop.loop_().add_timer(move |_| ml_timeout.quit());
        let _ = timer.update_timer(Some(Duration::from_millis(150)), None);

        let id_clone = identity.clone();
        let found_reg = Rc::clone(&found);
        let _reg_listener = registry
            .add_listener_local()
            .global(move |global| {
                if found_reg.borrow().is_some() || global.type_ != ObjectType::Node {
                    return;
                }
                let Some(props) = global.props else {
                    return;
                };
                let media_class = props.get(*pw::keys::MEDIA_CLASS);
                let pid = props
                    .get(*pw::keys::APP_PROCESS_ID)
                    .and_then(|s| s.parse::<u32>().ok());
                let node_name = props.get(*pw::keys::NODE_NAME);
                let app_name = props.get(*pw::keys::APP_NAME);
                let binary_name = props.get(*pw::keys::APP_PROCESS_BINARY);
                if matches_recreated_app_target(
                    &id_clone,
                    media_class,
                    self_pid,
                    pid,
                    node_name,
                    app_name,
                    binary_name,
                ) {
                    let target_key = props
                        .get(*pw::keys::OBJECT_SERIAL)
                        .or(node_name)
                        .map(str::to_owned)
                        .unwrap_or_else(|| global.id.to_string());
                    *found_reg.borrow_mut() = Some(target_key);
                }
            })
            .register();
        mainloop.run();
        drop(timer);
        drop(_reg_listener);
        drop(_core_listener);
        drop(registry);
        if let Some(new_id) = found.borrow().clone() {
            return Some(new_id);
        }
        thread::sleep(PW_APP_REACQUIRE_POLL_INTERVAL);
    }
    None
}

fn build_audio_enum_format_pod(dst_channels: AudioChannels) -> Result<Vec<u8>, String> {
    let mut audio_info = AudioInfoRaw::new();
    audio_info.set_format(AudioFormat::F32LE);
    audio_info.set_rate(CANONICAL_AUDIO_SAMPLE_RATE_HZ);
    audio_info.set_channels(dst_channels.count() as u32);
    let mut position = [0u32; spa_sys::SPA_AUDIO_MAX_CHANNELS as usize];
    match dst_channels {
        AudioChannels::Mono => {
            position[0] = spa_sys::SPA_AUDIO_CHANNEL_MONO;
        }
        AudioChannels::Stereo => {
            position[0] = spa_sys::SPA_AUDIO_CHANNEL_FL;
            position[1] = spa_sys::SPA_AUDIO_CHANNEL_FR;
        }
    }
    audio_info.set_position(position);

    let obj = SpaObject {
        type_: SpaTypes::ObjectParamFormat.as_raw(),
        id: ParamType::EnumFormat.as_raw(),
        properties: audio_info.into(),
    };
    PodSerializer::serialize(Cursor::new(Vec::new()), &SpaValue::Object(obj))
        .map(|(cursor, _)| cursor.into_inner())
        .map_err(|err| format!("Failed to serialize PipeWire audio format Pod: {err:?}"))
}

#[allow(clippy::too_many_arguments)]
fn run_audio_loop(
    target: AppAudioTarget,
    dst_channels: AudioChannels,
    initial_filter: ScreenshareAudioFilter,
    frame_tx: FrameSender<RawAudioFrame>,
    ended_tx: flume::Sender<Option<String>>,
    ctrl_rx: pw::channel::Receiver<PwControl>,
    ctrl_tx: Arc<pw::channel::Sender<PwControl>>,
    stop_flag: Arc<AtomicBool>,
    stop_sent: Arc<AtomicBool>,
    ready_tx: tokio::sync::oneshot::Sender<Result<(), String>>,
) {
    ensure_pipewire_init();

    let lifecycle = Rc::new(RefCell::new(AudioLifecycleNotifier::new(
        ready_tx, ended_tx,
    )));

    let mainloop = match MainLoopRc::new(None) {
        Ok(m) => m,
        Err(err) => {
            lifecycle
                .borrow_mut()
                .report_error(format!("PipeWire audio MainLoop failed: {err}"), false);
            return;
        }
    };
    let context = match ContextRc::new(&mainloop, None) {
        Ok(c) => c,
        Err(err) => {
            lifecycle
                .borrow_mut()
                .report_error(format!("PipeWire audio Context failed: {err}"), false);
            return;
        }
    };
    let core = match context.connect_rc(None) {
        Ok(c) => c,
        Err(err) => {
            lifecycle
                .borrow_mut()
                .report_error(format!("PipeWire audio connect failed: {err}"), false);
            return;
        }
    };

    if matches!(target, AppAudioTarget::SystemLoopback) {
        run_system_echo_free_audio_loop(
            mainloop.clone(),
            core.clone(),
            dst_channels,
            initial_filter,
            ctrl_rx,
            frame_tx,
            lifecycle,
            stop_flag,
        );
        return;
    }

    let _ctrl_listener = ctrl_rx.attach(mainloop.loop_(), {
        let mainloop = mainloop.clone();
        move |msg| match msg {
            PwControl::Stop => mainloop.quit(),
            PwControl::DetachSlot(_) | PwControl::UpdateAudioFilter(_) => {}
        }
    });

    let self_pid = std::process::id();
    let (mut current_target_id, fallback_pid, include_child_processes) = match &target {
        AppAudioTarget::Application {
            id,
            process_id,
            include_child_processes,
        } => (id.clone(), *process_id, *include_child_processes),
        AppAudioTarget::SystemLoopback => unreachable!("handled above"),
    };
    let app_identity =
        probe_app_audio_identity(&mainloop, &core, &current_target_id, fallback_pid, self_pid)
            .or_else(|| AppAudioIdentity::from_target_fallback(&target));
    if stop_flag.load(Ordering::Acquire) {
        return;
    }

    let bytes = match build_audio_enum_format_pod(dst_channels) {
        Ok(b) => b,
        Err(err) => {
            lifecycle.borrow_mut().report_error(err, false);
            return;
        }
    };

    let mut reacquire_attempts = 0usize;
    loop {
        let active_target = AppAudioTarget::Application {
            id: current_target_id.clone(),
            process_id: fallback_pid,
            include_child_processes,
        };
        let (stream_name, props) = build_audio_stream_properties(&active_target);
        let stream = match StreamBox::new(&core, stream_name, props) {
            Ok(s) => s,
            Err(err) => {
                lifecycle
                    .borrow_mut()
                    .report_error(format!("PipeWire audio StreamBox failed: {err}"), false);
                break;
            }
        };

        let state = Rc::new(RefCell::new(AudioStreamState {
            info: AudioInfoRaw::new(),
            negotiated: false,
            resampler: None,
            last_rate: 0,
        }));
        let exit_reason: Rc<RefCell<Option<Option<String>>>> = Rc::new(RefCell::new(None));
        let streaming_started_at: Rc<RefCell<Option<Instant>>> = Rc::new(RefCell::new(None));
        let mainloop_err = mainloop.clone();
        let ctrl_tx_proc = Arc::clone(&ctrl_tx);
        let stop_flag_state = Arc::clone(&stop_flag);
        let stop_flag_proc = Arc::clone(&stop_flag);
        let stop_sent_proc = Arc::clone(&stop_sent);
        let lifecycle_state = Rc::clone(&lifecycle);
        let lifecycle_param = Rc::clone(&lifecycle);
        let exit_reason_state = Rc::clone(&exit_reason);
        let streaming_at_state = Rc::clone(&streaming_started_at);
        let frame_tx_proc = frame_tx.clone();

        let _listener = match stream
            .add_local_listener_with_user_data(state)
            .state_changed(move |_, _, old, new| {
                tracing::debug!(
                    stream_name,
                    ?old,
                    ?new,
                    "PipeWire screenshare audio stream state changed"
                );
                match new {
                    StreamState::Paused | StreamState::Streaming => {
                        lifecycle_state.borrow_mut().mark_ready_ok();
                        *exit_reason_state.borrow_mut() = None;
                        if matches!(new, StreamState::Streaming) {
                            *streaming_at_state.borrow_mut() = Some(Instant::now());
                        }
                    }
                    StreamState::Error(ref err) => {
                        let intentional = stop_flag_state.load(Ordering::Acquire);
                        tracing::warn!(
                            stream_name,
                            %err,
                            "PipeWire audio stream entered Error state; quitting mainloop"
                        );
                        if !lifecycle_state.borrow().is_ready() {
                            lifecycle_state
                                .borrow_mut()
                                .report_error(err.clone(), intentional);
                        } else if !intentional {
                            *exit_reason_state.borrow_mut() = Some(Some(err.clone()));
                        }
                        mainloop_err.quit();
                    }
                    StreamState::Unconnected
                        if matches!(old, StreamState::Streaming | StreamState::Paused) =>
                    {
                        let intentional = stop_flag_state.load(Ordering::Acquire);
                        tracing::info!(
                            stream_name,
                            ?old,
                            ?new,
                            "PipeWire audio stream ended externally; quitting mainloop"
                        );
                        if !lifecycle_state.borrow().is_ready() {
                            lifecycle_state
                                .borrow_mut()
                                .report_disconnected(intentional);
                        } else if !intentional {
                            *exit_reason_state.borrow_mut() = Some(None);
                        }
                        mainloop_err.quit();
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

                let mut state = user_data.borrow_mut();
                if let Err(err) = state.info.parse(param) {
                    tracing::warn!(?err, "Failed to parse negotiated PipeWire AudioInfoRaw");
                    return;
                }
                let rate = state.info.rate().max(1);
                let ch = state.info.channels();
                let fmt = state.info.format();
                if rate != CANONICAL_AUDIO_SAMPLE_RATE_HZ && rate != state.last_rate {
                    state.resampler =
                        LinearResampler::new(dst_channels, rate, CANONICAL_AUDIO_SAMPLE_RATE_HZ)
                            .ok();
                    state.last_rate = rate;
                } else if rate == CANONICAL_AUDIO_SAMPLE_RATE_HZ {
                    state.resampler = None;
                    state.last_rate = rate;
                }
                if !state.negotiated {
                    tracing::info!(
                        stream_name,
                        sample_rate_hz = rate,
                        channels = ch,
                        format = ?fmt,
                        "PipeWire screenshare audio stream format negotiated"
                    );
                }
                state.negotiated = true;
                lifecycle_param.borrow_mut().mark_ready_ok();
            })
            .process(move |stream, user_data| {
                if stop_flag_proc.load(Ordering::Acquire) || frame_tx_proc.is_closed() {
                    send_pw_stop_once(&ctrl_tx_proc, &stop_flag_proc, &stop_sent_proc);
                    return;
                }
                let mut state = user_data.borrow_mut();
                if !state.negotiated {
                    return;
                }
                let src_channels = state.info.channels() as usize;
                let src_rate = state.info.rate();
                if src_channels == 0 || src_rate == 0 {
                    return;
                }

                let Some(mut buffer) = stream.dequeue_buffer() else {
                    return;
                };
                let datas = buffer.datas_mut();
                let Some(data) = datas.first_mut() else {
                    return;
                };
                let offset = data.chunk().offset() as usize;
                let size = data.chunk().size() as usize;
                if size == 0 {
                    return;
                }
                let Some(raw) = data.data() else {
                    tracing::trace!("Skipping unmapped PipeWire audio chunk (data is None)");
                    return;
                };
                let Some(end) = offset.checked_add(size) else {
                    return;
                };
                let Some(bytes) = raw.get(offset..end) else {
                    return;
                };
                let Ok(samples) = decode_pipewire_audio_bytes(state.info.format(), bytes) else {
                    return;
                };
                let Ok(converted) =
                    convert_interleaved_channels(&samples, src_channels, dst_channels)
                else {
                    return;
                };

                let canonical = if src_rate == CANONICAL_AUDIO_SAMPLE_RATE_HZ {
                    converted
                } else if let Some(ref mut resampler) = state.resampler {
                    match resampler.process(&converted) {
                        Ok(r) => r,
                        Err(_) => return,
                    }
                } else {
                    return;
                };

                if canonical.is_empty() {
                    return;
                }
                if let Ok(frame) = RawAudioFrame::new_48khz(dst_channels, canonical, now_us()) {
                    let _ = frame_tx_proc.send_drop_oldest(frame);
                }
            })
            .register()
        {
            Ok(l) => l,
            Err(err) => {
                lifecycle.borrow_mut().report_error(
                    format!("PipeWire audio listener registration failed: {err}"),
                    false,
                );
                break;
            }
        };

        let Some(pod) = Pod::from_bytes(&bytes) else {
            lifecycle
                .borrow_mut()
                .report_error("Invalid PipeWire audio format Pod".to_owned(), false);
            break;
        };

        let mut params = [pod];
        if let Err(err) = stream.connect(
            pw::spa::utils::Direction::Input,
            None,
            StreamFlags::AUTOCONNECT | StreamFlags::MAP_BUFFERS,
            &mut params,
        ) {
            lifecycle.borrow_mut().report_error(
                format!("PipeWire audio stream.connect failed: {err}"),
                false,
            );
            break;
        }

        // Do NOT false-fail if the target app is momentarily silent or paused.
        let lifecycle_timer = Rc::clone(&lifecycle);
        let ready_timer = mainloop.loop_().add_timer(move |_| {
            lifecycle_timer.borrow_mut().mark_ready_ok();
        });
        let _ = ready_timer.update_timer(Some(PW_AUDIO_READY_TIMEOUT), None);

        if !stop_flag.load(Ordering::Acquire) {
            mainloop.run();
        }
        drop(ready_timer);
        let _ = stream.set_active(false);
        let _ = stream.disconnect();
        drop(_listener);
        drop(stream);

        if stop_flag.load(Ordering::Acquire)
            || frame_tx.is_closed()
            || !lifecycle.borrow().is_ready()
        {
            break;
        }
        if streaming_started_at
            .borrow()
            .is_some_and(|t| t.elapsed() >= Duration::from_secs(2))
        {
            reacquire_attempts = 0;
        }
        let pending_exit = exit_reason.borrow().clone();
        if let Some(reason) = pending_exit {
            if let Some(ref identity) = app_identity {
                if reacquire_attempts < PW_APP_MAX_REACQUIRE_ATTEMPTS {
                    reacquire_attempts += 1;
                    tracing::info!(
                        attempt = reacquire_attempts,
                        old_target = %current_target_id,
                        app = ?identity.app_name,
                        node = ?identity.node_name,
                        "Per-app PipeWire stream ended; waiting strictly for same app identity"
                    );
                    if let Some(new_target_id) = wait_for_recreated_app_target(
                        &mainloop, &core, identity, self_pid, &stop_flag, &frame_tx,
                    ) {
                        tracing::info!(
                            attempt = reacquire_attempts,
                            new_target = %new_target_id,
                            app = ?identity.app_name,
                            "Re-acquiring recreated per-app PipeWire audio stream"
                        );
                        current_target_id = new_target_id;
                        continue;
                    }
                }
            }
            match reason {
                Some(err) => lifecycle.borrow_mut().report_error(err, false),
                None => lifecycle.borrow_mut().report_disconnected(false),
            }
        }
        break;
    }

    lifecycle.borrow_mut().mark_ready_ok();
    tracing::info!(
        stream_kind = "audio",
        "PipeWire per-app audio mainloop exited and disconnected"
    );
    drop(_ctrl_listener);
    drop(core);
    drop(context);
    drop(mainloop);
}

/// Owns a per-app PipeWire capture stream and its listener.
///
/// Field declaration order is critical: Rust drops fields top-to-bottom, so `_listener` MUST be
/// declared before `stream` so `spa_hook_remove` executes strictly before `pw_stream_destroy`.
struct ChildAppAudioStream {
    _listener: pw::stream::StreamListener<Rc<RefCell<AudioStreamState>>>,
    stream: pw::stream::StreamRc,
    queue: Rc<RefCell<std::collections::VecDeque<f32>>>,
}

impl ChildAppAudioStream {
    /// Cleanly tears down the listener first, then deactivates, disconnects, and destroys the
    /// stream outside any `children` `RefCell` borrow or PipeWire callback frame.
    fn shutdown(self) {
        let ChildAppAudioStream {
            _listener,
            stream,
            queue,
        } = self;
        drop(_listener);
        let _ = stream.set_active(false);
        let _ = stream.disconnect();
        drop(stream);
        drop(queue);
    }
}

/// Re-entrancy-safe queue + drain helper for PipeWire child-stream removal.
///
/// PipeWire callbacks (`state_changed`, `global_remove`) never hold a `RefMut` borrow across
/// `disconnect()` / `drop()` and never destroy a stream from inside its own callback frame.
fn teardown_drained_children<T, F>(
    children: &RefCell<std::collections::HashMap<u32, T>>,
    mut shutdown_fn: F,
) where
    F: FnMut(T),
{
    let drained: Vec<T> = children
        .borrow_mut()
        .drain()
        .map(|(_, child)| child)
        .collect();
    // `RefMut` is released BEFORE invoking any PipeWire disconnect/destroy callback.
    for child in drained {
        shutdown_fn(child);
    }
}

fn teardown_pending_children<T, F>(
    children: &RefCell<std::collections::HashMap<u32, T>>,
    pending_removals: &RefCell<Vec<u32>>,
    mut shutdown_fn: F,
) where
    F: FnMut(T),
{
    let ids: Vec<u32> = pending_removals.borrow_mut().drain(..).collect();
    if ids.is_empty() {
        return;
    }
    let removed: Vec<T> = {
        let mut map = children.borrow_mut();
        ids.into_iter().filter_map(|id| map.remove(&id)).collect()
    };
    // `RefMut` is released BEFORE invoking any PipeWire disconnect/destroy callback.
    for child in removed {
        shutdown_fn(child);
    }
}

const SYS_AUDIO_MIX_INTERVAL: Duration = Duration::from_millis(10);
const SYS_AUDIO_CHUNK_FRAMES_48K: usize = CANONICAL_AUDIO_SAMPLE_RATE_HZ as usize / 100; // 480 frames = 10 ms
const SYS_AUDIO_MAX_QUEUE_FRAMES: usize = SYS_AUDIO_CHUNK_FRAMES_48K * 10; // 100 ms bounded cap per app

/// Registry metadata for an active non-Ratrix, non-EasyEffects `Stream/Output/Audio` node.
///
/// Retained in `known_nodes` for the lifetime of the registry object so live mid-stream
/// `ScreenshareAudioFilter` updates can immediately attach or detach child capture streams
/// without re-querying PipeWire or restarting video capture.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ObservedAudioNode {
    pub global_id: u32,
    pub target_id: String,
    pub label: String,
    pub pid: Option<u32>,
    pub node_name: Option<String>,
    pub app_name: Option<String>,
    pub binary_name: Option<String>,
}

/// Computes `(to_detach_global_ids, to_attach_nodes)` to reconcile currently attached child
/// capture streams against `known_nodes` and the active [`ScreenshareAudioFilter`].
///
/// Always enforces unconditional Ratrix + EasyEffects exclusion via
/// [`ScreenshareAudioFilter::matches_stream`].
pub(crate) fn plan_audio_filter_reconcile(
    known_nodes: &std::collections::HashMap<u32, ObservedAudioNode>,
    active_child_ids: &std::collections::HashSet<u32>,
    filter: &ScreenshareAudioFilter,
    self_pid: u32,
) -> (Vec<u32>, Vec<ObservedAudioNode>) {
    let mut to_detach = Vec::new();
    let mut to_attach = Vec::new();

    for &child_id in active_child_ids {
        let should_keep = known_nodes.get(&child_id).is_some_and(|node| {
            filter.matches_stream(
                self_pid,
                node.pid,
                node.node_name.as_deref(),
                node.app_name.as_deref(),
                node.binary_name.as_deref(),
            )
        });
        if !should_keep {
            to_detach.push(child_id);
        }
    }

    for node in known_nodes.values() {
        if active_child_ids.contains(&node.global_id) {
            continue;
        }
        if filter.matches_stream(
            self_pid,
            node.pid,
            node.node_name.as_deref(),
            node.app_name.as_deref(),
            node.binary_name.as_deref(),
        ) {
            to_attach.push(node.clone());
        }
    }

    to_detach.sort_unstable();
    to_attach.sort_by_key(|n| n.global_id);
    (to_detach, to_attach)
}

#[allow(clippy::too_many_arguments)]
fn attach_child_audio_stream(
    node: &ObservedAudioNode,
    core: &pw::core::CoreRc,
    format_bytes: &[u8],
    dst_channels: AudioChannels,
    ch_count: usize,
    max_queue_samples: usize,
    children: &Rc<RefCell<std::collections::HashMap<u32, ChildAppAudioStream>>>,
    pending_removals: &Rc<RefCell<Vec<u32>>>,
    stop_flag: &Arc<AtomicBool>,
) {
    if stop_flag.load(Ordering::Acquire) || children.borrow().contains_key(&node.global_id) {
        return;
    }

    let target = AppAudioTarget::Application {
        id: node.target_id.clone(),
        process_id: node.pid,
        include_child_processes: true,
    };
    let (child_stream_name, child_props) = build_audio_stream_properties(&target);
    let Ok(stream) = pw::stream::StreamRc::new(core.clone(), child_stream_name, child_props) else {
        return;
    };
    let queue = Rc::new(RefCell::new(std::collections::VecDeque::with_capacity(
        (SYS_AUDIO_MAX_QUEUE_FRAMES * 2).max(max_queue_samples) + 4096 * ch_count,
    )));
    let child_state = Rc::new(RefCell::new(AudioStreamState {
        info: AudioInfoRaw::new(),
        negotiated: false,
        resampler: None,
        last_rate: 0,
    }));
    let queue_proc = Rc::clone(&queue);
    let global_id = node.global_id;
    let pending_err = Rc::clone(pending_removals);
    let stop_flag_child = Arc::clone(stop_flag);
    let Ok(listener) = stream
        .add_local_listener_with_user_data(child_state)
        .state_changed(move |_, _, old, new| {
            if stop_flag_child.load(Ordering::Acquire) {
                return;
            }
            match new {
                StreamState::Error(ref err) => {
                    tracing::debug!(
                        global_id,
                        %err,
                        "Per-app PipeWire capture stream errored; queuing removal"
                    );
                    if let Ok(mut pending) = pending_err.try_borrow_mut() {
                        pending.push(global_id);
                    }
                }
                StreamState::Unconnected
                    if matches!(old, StreamState::Streaming | StreamState::Paused) =>
                {
                    if let Ok(mut pending) = pending_err.try_borrow_mut() {
                        pending.push(global_id);
                    }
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
                    LinearResampler::new(dst_channels, rate, CANONICAL_AUDIO_SAMPLE_RATE_HZ).ok();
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
            let Ok(samples) = decode_pipewire_audio_bytes(st.info.format(), bytes) else {
                return;
            };
            let Ok(converted) = convert_interleaved_channels(&samples, src_channels, dst_channels)
            else {
                return;
            };
            let canonical = if src_rate == CANONICAL_AUDIO_SAMPLE_RATE_HZ {
                converted
            } else if let Some(ref mut rs) = st.resampler {
                match rs.process(&converted) {
                    Ok(r) => r,
                    Err(_) => return,
                }
            } else {
                return;
            };
            if canonical.is_empty() {
                return;
            }
            let mut q = queue_proc.borrow_mut();
            q.extend(canonical);
            if q.len() > max_queue_samples {
                let excess = ((q.len() - max_queue_samples) / ch_count) * ch_count;
                q.drain(..excess);
            }
        })
        .register()
    else {
        return;
    };

    let Some(pod) = Pod::from_bytes(format_bytes) else {
        drop(listener);
        let _ = stream.set_active(false);
        let _ = stream.disconnect();
        drop(stream);
        return;
    };
    let mut params = [pod];
    if let Err(err) = stream.connect(
        pw::spa::utils::Direction::Input,
        None,
        StreamFlags::AUTOCONNECT | StreamFlags::MAP_BUFFERS,
        &mut params,
    ) {
        tracing::debug!(
            global_id,
            target_id = %node.target_id,
            %err,
            "Failed connecting per-app PipeWire capture stream"
        );
        drop(listener);
        let _ = stream.set_active(false);
        let _ = stream.disconnect();
        drop(stream);
        return;
    }
    tracing::info!(
        global_id,
        app = %node.label,
        target_object = %node.target_id,
        "Attached echo-free per-app PipeWire audio capture stream"
    );
    children.borrow_mut().insert(
        global_id,
        ChildAppAudioStream {
            _listener: listener,
            stream,
            queue,
        },
    );
}

/// Echo-free Linux `SystemLoopback` capture with live [`ScreenshareAudioFilter`] support:
/// observes PipeWire `Stream/Output/Audio` nodes via registry `global` / `global_remove`,
/// unconditionally skips Ratrix's own playback and EasyEffects internal filter nodes regardless of
/// sink routing (`easyeffects_sink` vs `alsa_output.*`), dynamically attaches/detaches per-app
/// `TARGET_OBJECT` capture streams on filter changes and app launches/exits, and mixes them every
/// 10 ms into canonical 48 kHz `f32` PCM with soft limiting.
#[allow(clippy::too_many_arguments)]
fn run_system_echo_free_audio_loop(
    mainloop: MainLoopRc,
    core: pw::core::CoreRc,
    dst_channels: AudioChannels,
    initial_filter: ScreenshareAudioFilter,
    ctrl_rx: pw::channel::Receiver<PwControl>,
    frame_tx: FrameSender<RawAudioFrame>,
    lifecycle: Rc<RefCell<AudioLifecycleNotifier>>,
    stop_flag: Arc<AtomicBool>,
) {
    let registry = match core.get_registry_rc() {
        Ok(r) => r,
        Err(err) => {
            lifecycle.borrow_mut().report_error(
                format!("PipeWire audio registry failed: {err}"),
                stop_flag.load(Ordering::Acquire),
            );
            return;
        }
    };

    let format_bytes = match build_audio_enum_format_pod(dst_channels) {
        Ok(b) => b,
        Err(err) => {
            lifecycle.borrow_mut().report_error(err, false);
            return;
        }
    };
    let format_bytes = Rc::new(format_bytes);

    let active_filter: Rc<RefCell<ScreenshareAudioFilter>> =
        Rc::new(RefCell::new(initial_filter.sanitized()));
    let known_nodes: Rc<RefCell<std::collections::HashMap<u32, ObservedAudioNode>>> =
        Rc::new(RefCell::new(std::collections::HashMap::new()));
    let children: Rc<RefCell<std::collections::HashMap<u32, ChildAppAudioStream>>> =
        Rc::new(RefCell::new(std::collections::HashMap::new()));
    let pending_removals: Rc<RefCell<Vec<u32>>> = Rc::new(RefCell::new(Vec::new()));
    let self_pid = std::process::id();
    let ch_count = dst_channels.count();
    let chunk_samples = SYS_AUDIO_CHUNK_FRAMES_48K * ch_count;
    let max_queue_samples = SYS_AUDIO_MAX_QUEUE_FRAMES * ch_count;

    // Live control listener handling both graceful stop and mid-stream filter updates.
    let _ctrl_listener = ctrl_rx.attach(mainloop.loop_(), {
        let mainloop = mainloop.clone();
        let active_filter = Rc::clone(&active_filter);
        let known_nodes = Rc::clone(&known_nodes);
        let children = Rc::clone(&children);
        let pending_removals = Rc::clone(&pending_removals);
        let core_ctrl = core.clone();
        let fmt_ctrl = Rc::clone(&format_bytes);
        let stop_flag_ctrl = Arc::clone(&stop_flag);
        move |msg| match msg {
            PwControl::Stop => mainloop.quit(),
            PwControl::DetachSlot(_) => {}
            PwControl::UpdateAudioFilter(next_filter) => {
                if stop_flag_ctrl.load(Ordering::Acquire) {
                    return;
                }
                let sanitized = next_filter.sanitized();
                tracing::info!(
                    mode = ?sanitized.mode,
                    app_count = sanitized.app_ids.len(),
                    "Applying live mid-stream PipeWire screenshare audio filter update"
                );
                *active_filter.borrow_mut() = sanitized.clone();
                let active_ids: std::collections::HashSet<u32> =
                    children.borrow().keys().copied().collect();
                let (to_detach, to_attach) = plan_audio_filter_reconcile(
                    &known_nodes.borrow(),
                    &active_ids,
                    &sanitized,
                    self_pid,
                );
                if !to_detach.is_empty() {
                    pending_removals.borrow_mut().extend(to_detach);
                    teardown_pending_children(
                        &children,
                        &pending_removals,
                        ChildAppAudioStream::shutdown,
                    );
                }
                for node in &to_attach {
                    attach_child_audio_stream(
                        node,
                        &core_ctrl,
                        &fmt_ctrl,
                        dst_channels,
                        ch_count,
                        max_queue_samples,
                        &children,
                        &pending_removals,
                        &stop_flag_ctrl,
                    );
                }
            }
        }
    });

    // Resolve `ready_tx` promptly on first core.sync (or 750 ms fallback) without false-failing
    // when no apps are currently playing audio.
    let initial_sync_seq = core.sync(0).ok();
    let lifecycle_sync = Rc::clone(&lifecycle);
    let lifecycle_err = Rc::clone(&lifecycle);
    let stop_flag_err = Arc::clone(&stop_flag);
    let ml_core_err = mainloop.clone();
    let _core_listener = core
        .add_listener_local()
        .done(move |id, seq| {
            if Some(seq) == initial_sync_seq && id == pw::core::PW_ID_CORE {
                lifecycle_sync.borrow_mut().mark_ready_ok();
            }
        })
        .error(move |id, _seq, res, message| {
            tracing::warn!(
                object_id = id,
                res,
                message,
                "PipeWire echo-free screenshare audio core error"
            );
            // Fatal server disconnect (`-EPIPE` = -32, `-ECONNRESET` = -104).
            if id == pw::core::PW_ID_CORE && matches!(res, -32 | -104 | -5) {
                lifecycle_err.borrow_mut().report_error(
                    format!("PipeWire error {res}: {message}"),
                    stop_flag_err.load(Ordering::Acquire),
                );
                ml_core_err.quit();
            }
        })
        .register();

    let known_add = Rc::clone(&known_nodes);
    let known_remove = Rc::clone(&known_nodes);
    let filter_add = Rc::clone(&active_filter);
    let children_add = Rc::clone(&children);
    let pending_for_state = Rc::clone(&pending_removals);
    let pending_for_remove = Rc::clone(&pending_removals);
    let stop_flag_state = Arc::clone(&stop_flag);
    let stop_flag_remove = Arc::clone(&stop_flag);
    let core_for_child = core.clone();
    let fmt_for_child = Rc::clone(&format_bytes);
    let _reg_listener = registry
        .add_listener_local()
        .global(move |global| {
            if global.type_ != ObjectType::Node {
                return;
            }
            let Some(props) = global.props else {
                return;
            };
            let media_class = props.get(*pw::keys::MEDIA_CLASS);
            let pid = props
                .get(*pw::keys::APP_PROCESS_ID)
                .and_then(|s| s.parse::<u32>().ok());
            let node_name = props.get(*pw::keys::NODE_NAME);
            let app_name = props.get(*pw::keys::APP_NAME);
            let binary_name = props.get(*pw::keys::APP_PROCESS_BINARY);
            if !should_capture_system_audio_node(
                media_class,
                self_pid,
                pid,
                node_name,
                app_name,
                binary_name,
            ) {
                return;
            }

            let target_id = props
                .get(*pw::keys::OBJECT_SERIAL)
                .or(node_name)
                .map(str::to_owned)
                .unwrap_or_else(|| global.id.to_string());
            let label = app_name.or(node_name).unwrap_or("app").to_owned();
            let observed = ObservedAudioNode {
                global_id: global.id,
                target_id,
                label,
                pid,
                node_name: node_name.map(str::to_owned),
                app_name: app_name.map(str::to_owned),
                binary_name: binary_name.map(str::to_owned),
            };
            known_add.borrow_mut().insert(global.id, observed.clone());

            let matches = filter_add.borrow().matches_stream(
                self_pid,
                observed.pid,
                observed.node_name.as_deref(),
                observed.app_name.as_deref(),
                observed.binary_name.as_deref(),
            );
            if !matches {
                return;
            }

            attach_child_audio_stream(
                &observed,
                &core_for_child,
                &fmt_for_child,
                dst_channels,
                ch_count,
                max_queue_samples,
                &children_add,
                &pending_for_state,
                &stop_flag_state,
            );
        })
        .global_remove(move |id| {
            if let Ok(mut known) = known_remove.try_borrow_mut() {
                known.remove(&id);
            }
            if stop_flag_remove.load(Ordering::Acquire) {
                return;
            }
            if let Ok(mut pending) = pending_for_remove.try_borrow_mut() {
                pending.push(id);
                tracing::debug!(
                    global_id = id,
                    "Queued exited app audio capture stream for removal"
                );
            }
        })
        .register();

    let ml_mix = mainloop.clone();
    let stop_flag_mix = Arc::clone(&stop_flag);
    let children_mix = Rc::clone(&children);
    let pending_mix = Rc::clone(&pending_removals);
    let mix_buf = Rc::new(RefCell::new(vec![0.0_f32; chunk_samples]));
    let mix_timer = mainloop.loop_().add_timer(move |_| {
        if stop_flag_mix.load(Ordering::Acquire) || frame_tx.is_closed() {
            ml_mix.quit();
            return;
        }
        teardown_pending_children(&children_mix, &pending_mix, ChildAppAudioStream::shutdown);
        let mut buf = mix_buf.borrow_mut();
        buf.fill(0.0);
        let mut any_samples = false;
        for child in children_mix.borrow().values() {
            let mut q = child.queue.borrow_mut();
            let take = q.len().min(chunk_samples);
            let aligned = (take / ch_count) * ch_count;
            if aligned == 0 {
                continue;
            }
            any_samples = true;
            for (dst, src) in buf[..aligned].iter_mut().zip(q.drain(..aligned)) {
                *dst += src;
            }
        }
        if any_samples {
            for s in buf.iter_mut() {
                *s = soft_limit_sample(*s);
            }
        }
        if let Ok(frame) = RawAudioFrame::new_48khz(dst_channels, buf.clone(), now_us()) {
            let _ = frame_tx.send_drop_oldest(frame);
        }
    });
    let _ = mix_timer.update_timer(Some(SYS_AUDIO_MIX_INTERVAL), Some(SYS_AUDIO_MIX_INTERVAL));

    let lifecycle_timer = Rc::clone(&lifecycle);
    let ready_timer = mainloop.loop_().add_timer(move |_| {
        lifecycle_timer.borrow_mut().mark_ready_ok();
    });
    let _ = ready_timer.update_timer(Some(PW_AUDIO_READY_TIMEOUT), None);

    tracing::info!(
        mode = ?active_filter.borrow().mode,
        app_count = active_filter.borrow().app_ids.len(),
        "Started echo-free PipeWire per-app SystemLoopback audio capture"
    );
    if !stop_flag.load(Ordering::Acquire) {
        mainloop.run();
    }

    stop_flag.store(true, Ordering::Release);
    drop(ready_timer);
    drop(mix_timer);
    drop(_ctrl_listener);
    lifecycle.borrow_mut().mark_ready_ok();
    drop(_reg_listener);
    drop(_core_listener);
    teardown_drained_children(&children, ChildAppAudioStream::shutdown);
    known_nodes.borrow_mut().clear();
    drop(pending_removals);
    drop(children);
    drop(known_nodes);
    drop(registry);
    drop(core);
    drop(mainloop);
    tracing::info!("Stopped echo-free PipeWire per-app SystemLoopback audio capture");
}

#[inline]
pub(crate) fn decode_pipewire_audio_bytes(
    format: AudioFormat,
    bytes: &[u8],
) -> Result<Vec<f32>, crate::error::MediaValidationError> {
    match format {
        AudioFormat::F32LE => pcm_le_f32_bytes_to_vec(bytes),
        AudioFormat::S16LE => {
            if !bytes.len().is_multiple_of(2) {
                return Err(crate::error::MediaValidationError::UnalignedByteSlice {
                    len: bytes.len(),
                });
            }
            let (chunks, _) = bytes.as_chunks::<2>();
            let i16_samples: Vec<i16> = chunks.iter().map(|&c| i16::from_le_bytes(c)).collect();
            Ok(pcm_i16_to_f32(&i16_samples))
        }
        AudioFormat::S32LE => {
            if !bytes.len().is_multiple_of(4) {
                return Err(crate::error::MediaValidationError::UnalignedByteSlice {
                    len: bytes.len(),
                });
            }
            let (chunks, _) = bytes.as_chunks::<4>();
            let i32_samples: Vec<i32> = chunks.iter().map(|&c| i32::from_le_bytes(c)).collect();
            Ok(pcm_s32_to_f32(&i32_samples))
        }
        _ => pcm_le_f32_bytes_to_vec(bytes),
    }
}

#[inline]
fn now_us() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_micros() as u64)
        .unwrap_or(0)
}

#[allow(dead_code)]
fn _keep_frame_channel_import_used() {
    let _ = frame_channel::<u8>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn video_framerate_range_caps_max_to_target_fps_and_pod_serializes() {
        let (def, min, max) = video_framerate_range(30);
        assert_eq!(def, Fraction { num: 30, denom: 1 });
        assert_eq!(min, Fraction { num: 0, denom: 1 });
        assert_eq!(max, Fraction { num: 30, denom: 1 });

        let (def60, _, max60) = video_framerate_range(60);
        assert_eq!(def60, Fraction { num: 60, denom: 1 });
        assert_eq!(max60, Fraction { num: 60, denom: 1 });

        let pod_bytes = build_video_enum_format_pod(PixelFormat::Nv12, 30)
            .expect("enum format pod must serialize");
        assert!(Pod::from_bytes(&pod_bytes).is_some());
    }

    #[test]
    fn capture_fps_gate_drops_excess_144hz_frames_preserves_60hz_jitter_and_clamps_idle_stalls() {
        let base = Instant::now();

        // 1. 144 Hz compositor feed gated to 30 FPS -> ~30 accepted, ~114 dropped over 1s.
        let mut gate_30 = CaptureFpsGate::new(30);
        let step_144hz = Duration::from_nanos(1_000_000_000 / 144);
        let mut accepted_144 = 0u32;
        for i in 0..144 {
            if gate_30.should_accept(base + step_144hz * i) {
                accepted_144 += 1;
            }
        }
        assert!(
            (29..=31).contains(&accepted_144),
            "expected ~30 accepted frames from 144 Hz feed, got {accepted_144}"
        );

        // 2. 60 Hz feed with ±1ms compositor jitter gated to 60 FPS -> does not halve to 30 FPS.
        let mut gate_60 = CaptureFpsGate::new(60);
        let step_60hz = Duration::from_nanos(1_000_000_000 / 60);
        let mut accepted_60 = 0u32;
        for i in 0..60 {
            let jitter = if i % 2 == 1 {
                Duration::from_millis(1)
            } else {
                Duration::ZERO
            };
            let ts = base + (step_60hz * i).saturating_sub(jitter);
            if gate_60.should_accept(ts) {
                accepted_60 += 1;
            }
        }
        assert!(
            accepted_60 >= 59,
            "expected 60 FPS gate to tolerate ±1ms compositor jitter, got {accepted_60}"
        );

        // 3. Long idle pause (2 seconds) clamps deadline so no catch-up burst occurs.
        let after_idle = base + Duration::from_secs(5);
        assert!(gate_30.should_accept(after_idle));
        assert!(!gate_30.should_accept(after_idle + Duration::from_millis(5)));
        assert!(!gate_30.should_accept(after_idle + Duration::from_millis(10)));
        assert!(gate_30.should_accept(after_idle + Duration::from_millis(34)));
    }

    #[test]
    fn pipewire_video_extract_handles_odd_dimensions_padded_strides_and_tight_last_row() {
        // 1. BGRA odd dimensions with padded stride AND tight-last-row chunk size.
        let w = 13u32;
        let h = 7u32;
        let padded_stride = 64u32;
        let row_bytes = (w * 4) as usize;
        let tight_last_len = (h as usize - 1) * (padded_stride as usize) + row_bytes;
        let mut bgra_buf = vec![0xAAu8; tight_last_len];
        for r in 0..(h as usize) {
            let start = r * (padded_stride as usize);
            bgra_buf[start..start + row_bytes].fill((r as u8) + 1);
        }
        let bgra_frame =
            extract_bgra_frame_from_chunk(w, h, padded_stride, &bgra_buf, 100).expect("bgra");
        assert_eq!((bgra_frame.width(), bgra_frame.height()), (13, 7));
        assert_eq!(bgra_frame.stride(0), w * 4);
        assert_eq!(bgra_frame.plane(0).unwrap()[0], 1);
        assert_eq!(
            bgra_frame.plane(0).unwrap()[(h as usize - 1) * row_bytes],
            7
        );

        // 2. Single-plane NV12 with odd window dimensions (1279x719 -> clamped to 1278x718)
        //    and padded stride, ensuring UV plane at offset `stride * height` is preserved.
        let nw = 15u32;
        let nh = 9u32;
        let n_stride = 32u32;
        let mut nv12_single = vec![0x10u8; (n_stride * nh) as usize];
        // UV plane starts after full `nh` (9) Y rows with 5 chroma rows.
        nv12_single.extend(vec![0x90u8; (n_stride * nh.div_ceil(2)) as usize]);
        let nv12_frame =
            extract_nv12_single_plane_frame(nw, nh, n_stride, &nv12_single, 200).expect("nv12");
        assert_eq!((nv12_frame.width(), nv12_frame.height()), (14, 8));
        assert_eq!(nv12_frame.plane(0).unwrap()[0], 0x10);
        assert_eq!(nv12_frame.plane(1).unwrap()[0], 0x90);

        // 3. Multi-plane NV12 with odd dimensions and tight last row.
        let y_tight = vec![0x22u8; (8 - 1) * 32 + 14];
        let uv_tight = vec![0x88u8; (4 - 1) * 32 + 14];
        let nv12_mp = extract_nv12_multi_plane_frame(15, 9, &y_tight, 32, &uv_tight, 32, 201)
            .expect("nv12mp");
        assert_eq!((nv12_mp.width(), nv12_mp.height()), (14, 8));
        assert_eq!(nv12_mp.plane(0).unwrap()[0], 0x22);
        assert_eq!(nv12_mp.plane(1).unwrap()[0], 0x88);

        // 4. Single-plane & multi-plane I420 with odd dimensions (13x7 -> 12x6) and padded stride.
        let iw = 13u32;
        let ih = 7u32;
        let iy_stride = 32u32;
        let iuv_stride = 16u32;
        let mut i420_single = vec![0x30u8; (iy_stride * ih) as usize];
        i420_single.extend(vec![0x60u8; (iuv_stride * ih.div_ceil(2)) as usize]);
        i420_single.extend(vec![0xC0u8; (iuv_stride * ih.div_ceil(2)) as usize]);
        let i420_frame =
            extract_i420_single_plane_frame(iw, ih, iy_stride, &i420_single, 300).expect("i420");
        assert_eq!((i420_frame.width(), i420_frame.height()), (12, 6));
        assert_eq!(i420_frame.plane(0).unwrap()[0], 0x30);
        assert_eq!(i420_frame.plane(1).unwrap()[0], 0x60);
        assert_eq!(i420_frame.plane(2).unwrap()[0], 0xC0);

        let y_mp = vec![0x21u8; (32 * 6) as usize];
        let u_mp = vec![0x41u8; (16 * 3) as usize];
        let v_mp = vec![0xC1u8; (16 * 3) as usize];
        let i420_mp = extract_i420_multi_plane_frame(13, 7, &y_mp, 32, &u_mp, 16, &v_mp, 16, 301)
            .expect("i420mp");
        assert_eq!((i420_mp.width(), i420_mp.height()), (12, 6));
        assert_eq!(i420_mp.plane(0).unwrap()[0], 0x21);
        assert_eq!(i420_mp.plane(1).unwrap()[0], 0x41);
        assert_eq!(i420_mp.plane(2).unwrap()[0], 0xC1);

        // 5. Sub-2px dimensions are rejected cleanly without panicking.
        assert!(extract_nv12_single_plane_frame(1, 100, 16, &[0u8; 4096], 400).is_none());
        assert!(extract_i420_single_plane_frame(100, 1, 128, &[0u8; 4096], 401).is_none());
    }

    #[test]
    fn cpu_mappable_buffers_pod_bounds_buffers_and_mem_types() {
        let bytes = build_cpu_mappable_buffers_pod().expect("buffers pod serializes");
        let (_, value) =
            pw::spa::pod::deserialize::PodDeserializer::deserialize_from::<SpaValue>(&bytes)
                .expect("buffers pod deserializes");
        let SpaValue::Object(object) = value else {
            panic!("buffers pod is an object");
        };
        assert_eq!(Id(object.id), Id(ParamType::Buffers.as_raw()));

        let buffers_value = &object
            .properties
            .iter()
            .find(|prop| prop.key == spa_sys::SPA_PARAM_BUFFERS_buffers)
            .expect("buffers count property present")
            .value;
        match buffers_value {
            SpaValue::Choice(ChoiceValue::Int(Choice(
                _,
                ChoiceEnum::Range {
                    default: 3,
                    min: 2,
                    max: 6,
                },
            ))) => {}
            other => panic!("unexpected buffers count value: {other:?}"),
        }

        let data_type_value = &object
            .properties
            .iter()
            .find(|prop| prop.key == spa_sys::SPA_PARAM_BUFFERS_dataType)
            .expect("dataType property present")
            .value;
        let expected_mask =
            (1i32 << DataType::MemFd.as_raw() as i32) | (1i32 << DataType::MemPtr.as_raw() as i32);
        assert_eq!(data_type_value, &SpaValue::Int(expected_mask));
    }

    #[test]
    fn capture_video_pool_reuses_buffers_across_formats_enforces_cap_and_drop_cleanup() {
        let pool = CaptureVideoBufferPool::new();

        // BGRA tight copy.
        let w = 16u32;
        let h = 8u32;
        let bgra = vec![0x11u8; (w * h * 4) as usize];
        let f1 = extract_bgra_frame_from_chunk_pooled(w, h, w * 4, &bgra, 1, Some(&pool))
            .expect("bgra frame");
        let ptr1 = f1.as_bytes().as_ptr();
        drop(f1);
        assert_eq!(pool.pooled_len(), 1);

        // NV12 single-plane reuses the same allocation.
        let nv12 = vec![0x22u8; (w * h + w * (h / 2)) as usize];
        let f2 = extract_nv12_single_plane_frame_pooled(w, h, w, &nv12, 2, Some(&pool))
            .expect("nv12 frame");
        assert_eq!(
            f2.as_bytes().as_ptr(),
            ptr1,
            "NV12 must reuse pooled BGRA buffer"
        );
        drop(f2);
        assert_eq!(pool.pooled_len(), 1);

        // I420 single-plane reuses it too.
        let i420 = vec![0x33u8; (w * h + 2 * (w / 2) * (h / 2)) as usize];
        let f3 = extract_i420_single_plane_frame_pooled(w, h, w, &i420, 3, Some(&pool))
            .expect("i420 frame");
        assert_eq!(
            f3.as_bytes().as_ptr(),
            ptr1,
            "I420 must reuse pooled buffer"
        );
        drop(f3);
        assert_eq!(pool.pooled_len(), 1);

        // Cap = 3: extra buffers beyond 3 are discarded.
        let mut live = Vec::new();
        for _ in 0..6 {
            live.push(
                extract_bgra_frame_from_chunk_pooled(w, h, w * 4, &bgra, 4, Some(&pool))
                    .expect("bgra frame"),
            );
        }
        drop(live);
        assert_eq!(pool.pooled_len(), CAPTURE_VIDEO_POOL_MAX_BUFFERS);

        // > 36 MiB buffers are rejected by the recycler.
        let oversized = vec![0u8; CAPTURE_VIDEO_POOL_MAX_BUFFER_BYTES + 1];
        let oversized_ptr = oversized.as_ptr();
        pool.recycler.recycle(oversized);
        assert_eq!(pool.pooled_len(), CAPTURE_VIDEO_POOL_MAX_BUFFERS);
        let drained = pool.take().0;
        assert_ne!(drained.as_ptr(), oversized_ptr);

        // Early-return None path recycles the taken buffer.
        let before = pool.pooled_len();
        assert!(extract_bgra_frame_from_chunk_pooled(0, h, w * 4, &bgra, 5, Some(&pool)).is_none());
        assert_eq!(pool.pooled_len(), before);

        // Drop cleanup: all buffers freed once pool and frames drop.
        let weak = Arc::downgrade(&pool.buffers);
        drop(drained);
        drop(pool);
        assert!(weak.upgrade().is_none(), "pool buffers must drop with pool");
    }

    #[test]
    fn audio_stream_properties_and_enum_format_pod_include_app_name_and_channel_positions() {
        let (sys_name, sys_props) = build_audio_stream_properties(&AppAudioTarget::SystemLoopback);
        assert_eq!(sys_name, "ratrix-sys-app-capture");
        assert_eq!(sys_props.get(*pw::keys::APP_NAME), Some("Ratrix"));
        assert_eq!(sys_props.get(*pw::keys::MEDIA_ROLE), Some("Screen"));
        assert_eq!(sys_props.get(*pw::keys::STREAM_CAPTURE_SINK), None);
        assert_eq!(
            sys_props.get(*pw::keys::NODE_NAME),
            Some("ratrix-sys-app-capture")
        );

        let (app_name, app_props) = build_audio_stream_properties(&AppAudioTarget::Application {
            id: "node-42".to_owned(),
            process_id: Some(1234),
            include_child_processes: true,
        });
        assert_eq!(app_name, "ratrix-app-audio-capture");
        assert_eq!(app_props.get(*pw::keys::APP_NAME), Some("Ratrix"));
        assert_eq!(app_props.get(*pw::keys::TARGET_OBJECT), Some("node-42"));
        assert_eq!(app_props.get("node.dont-fallback"), Some("true"));
        assert_eq!(app_props.get("node.dont-reconnect"), Some("true"));
        assert_eq!(app_props.get(*pw::keys::STREAM_CAPTURE_SINK), None);

        let stereo_bytes =
            build_audio_enum_format_pod(AudioChannels::Stereo).expect("stereo pod serializes");
        let stereo_pod = Pod::from_bytes(&stereo_bytes).expect("valid stereo pod");
        let mut parsed_stereo = AudioInfoRaw::new();
        parsed_stereo.parse(stereo_pod).expect("parse stereo pod");
        assert_eq!(parsed_stereo.format(), AudioFormat::F32LE);
        assert_eq!(parsed_stereo.rate(), CANONICAL_AUDIO_SAMPLE_RATE_HZ);
        assert_eq!(parsed_stereo.channels(), 2);
        assert_eq!(parsed_stereo.position()[0], spa_sys::SPA_AUDIO_CHANNEL_FL);
        assert_eq!(parsed_stereo.position()[1], spa_sys::SPA_AUDIO_CHANNEL_FR);

        let mono_bytes =
            build_audio_enum_format_pod(AudioChannels::Mono).expect("mono pod serializes");
        let mono_pod = Pod::from_bytes(&mono_bytes).expect("valid mono pod");
        let mut parsed_mono = AudioInfoRaw::new();
        parsed_mono.parse(mono_pod).expect("parse mono pod");
        assert_eq!(parsed_mono.channels(), 1);
        assert_eq!(parsed_mono.position()[0], spa_sys::SPA_AUDIO_CHANNEL_MONO);
    }

    #[test]
    fn audio_lifecycle_notifier_fails_startup_on_immediate_error_and_signals_late_exit() {
        // 1. Immediate error during startup fails ready_tx without touching ended_tx.
        let (ready_tx, mut ready_rx) = tokio::sync::oneshot::channel();
        let (ended_tx, ended_rx) = flume::bounded(1);
        let mut notifier = AudioLifecycleNotifier::new(ready_tx, ended_tx);
        notifier.report_error("node link failed".to_owned(), false);
        assert_eq!(
            ready_rx.try_recv().unwrap(),
            Err("node link failed".to_owned())
        );
        assert!(ended_rx.try_recv().is_err());

        // 2. Late error after mark_ready_ok emits Some(reason) on ended_tx exactly once.
        let (ready_tx2, mut ready_rx2) = tokio::sync::oneshot::channel();
        let (ended_tx2, ended_rx2) = flume::bounded(1);
        let mut notifier2 = AudioLifecycleNotifier::new(ready_tx2, ended_tx2);
        notifier2.mark_ready_ok();
        assert_eq!(ready_rx2.try_recv().unwrap(), Ok(()));
        notifier2.report_error("stream died".to_owned(), false);
        notifier2.report_error("duplicate error".to_owned(), false);
        assert_eq!(ended_rx2.try_recv(), Ok(Some("stream died".to_owned())));
        assert!(ended_rx2.try_recv().is_err());

        // 3. Intentional stop suppresses ended_tx notification.
        let (ready_tx3, mut ready_rx3) = tokio::sync::oneshot::channel();
        let (ended_tx3, ended_rx3) = flume::bounded(1);
        let mut notifier3 = AudioLifecycleNotifier::new(ready_tx3, ended_tx3);
        notifier3.mark_ready_ok();
        assert_eq!(ready_rx3.try_recv().unwrap(), Ok(()));
        notifier3.report_disconnected(true);
        assert!(ended_rx3.try_recv().is_err());
    }

    #[test]
    fn system_audio_node_exclusion_filters_ratrix_and_easyeffects_keeps_apps() {
        let self_pid = 4242u32;

        // Excluded: wrong media class, Ratrix PID, Ratrix playback labels, EasyEffects internals.
        assert!(!should_capture_system_audio_node(
            Some("Audio/Sink"),
            self_pid,
            Some(100),
            Some("alsa_output.pci"),
            None,
            None
        ));
        assert!(!should_capture_system_audio_node(
            Some("Stream/Output/Audio"),
            self_pid,
            Some(self_pid),
            Some("WEBRTC VoiceEngine"),
            Some("WEBRTC VoiceEngine"),
            Some("ratrix")
        ));
        assert!(!should_capture_system_audio_node(
            Some("Stream/Output/Audio"),
            self_pid,
            None,
            Some("alsa_playback.ratrix"),
            Some("PipeWire ALSA [ratrix]"),
            None
        ));
        assert!(!should_capture_system_audio_node(
            Some("Stream/Output/Audio"),
            self_pid,
            None,
            Some("PipeWire ALSA [ratrix]"),
            None,
            None
        ));
        assert!(!should_capture_system_audio_node(
            Some("Stream/Output/Audio"),
            self_pid,
            Some(999),
            Some("ee_soe_output_level"),
            Some("EasyEffects"),
            Some("easyeffects")
        ));
        assert!(!should_capture_system_audio_node(
            Some("Stream/Output/Audio"),
            self_pid,
            Some(999),
            Some("ee_sie_spectrum"),
            Some("EasyEffects"),
            Some("easyeffects")
        ));
        assert!(!should_capture_system_audio_node(
            Some("Stream/Output/Audio"),
            self_pid,
            Some(999),
            Some("easyeffects_sink"),
            None,
            None
        ));
        for own_node in [
            "ratrix-voice-mic",
            "ratrix-voice-out",
            "ratrix-soundboard-out",
            "ratrix-voice-note-mic",
        ] {
            assert!(
                !should_capture_system_audio_node(
                    Some("Stream/Output/Audio"),
                    self_pid,
                    Some(999),
                    Some(own_node),
                    None,
                    None
                ),
                "expected own node {own_node} to be excluded"
            );
        }

        // Unrelated app using WebRTC VoiceEngine with a different PID must remain capturable.
        assert!(should_capture_system_audio_node(
            Some("Stream/Output/Audio"),
            self_pid,
            Some(7777),
            Some("WEBRTC VoiceEngine"),
            Some("Discord"),
            Some("discord")
        ));

        // Recreated per-app stream identity matching stays strictly scoped to the chosen app while
        // supporting PID changes (Wine/Proton `.exe` and Electron/Chromium multi-process streams).
        let id = AppAudioIdentity {
            initial_target_id: "100".to_owned(),
            node_name: Some("Firefox".to_owned()),
            app_name: Some("Firefox".to_owned()),
            binary_name: Some("firefox".to_owned()),
            process_id: Some(1111),
        };
        assert!(matches_recreated_app_target(
            &id,
            Some("Stream/Output/Audio"),
            self_pid,
            Some(1111),
            Some("Firefox"),
            Some("Firefox"),
            Some("firefox")
        ));
        // PID changed (e.g. content/audio worker process) still re-acquires same app.
        assert!(matches_recreated_app_target(
            &id,
            Some("Stream/Output/Audio"),
            self_pid,
            Some(2222),
            Some("Firefox"),
            Some("Firefox"),
            Some("/usr/lib/firefox/firefox")
        ));
        // Different app on different PID is rejected.
        assert!(!matches_recreated_app_target(
            &id,
            Some("Stream/Output/Audio"),
            self_pid,
            Some(2222),
            Some("mpv"),
            Some("mpv"),
            Some("mpv")
        ));
        // Wine/Proton `.exe` re-acquires across PID change via normalized `binary_name`.
        let wine_exe = AppAudioIdentity {
            initial_target_id: "200".to_owned(),
            node_name: Some("FMOD Audio".to_owned()),
            app_name: Some("Elden Ring".to_owned()),
            binary_name: Some("C:\\Games\\eldenring.exe".to_owned()),
            process_id: Some(3001),
        };
        assert!(matches_recreated_app_target(
            &wine_exe,
            Some("Stream/Output/Audio"),
            self_pid,
            Some(3099),
            Some("FMOD Audio #2"),
            Some("Different Title"),
            Some("eldenring.exe")
        ));
        // Generic wrappers (`wine64-preloader`) require an `app_name` or `node_name` tie-break.
        let wine_wrapper = AppAudioIdentity {
            initial_target_id: "201".to_owned(),
            node_name: Some("FMOD".to_owned()),
            app_name: Some("GameAlpha".to_owned()),
            binary_name: Some("wine64-preloader".to_owned()),
            process_id: Some(4001),
        };
        assert!(matches_recreated_app_target(
            &wine_wrapper,
            Some("Stream/Output/Audio"),
            self_pid,
            Some(4002),
            Some("OpenAL"),
            Some("GameAlpha"),
            Some("wine64-preloader")
        ));
        assert!(!matches_recreated_app_target(
            &wine_wrapper,
            Some("Stream/Output/Audio"),
            self_pid,
            Some(4003),
            Some("FMOD"),
            Some("GameBeta"),
            Some("wine64-preloader")
        ));
        // Fallback seeding from `AppAudioTarget::Application` works even if transient stream vanished.
        let seeded_pid = AppAudioIdentity::from_target_fallback(&AppAudioTarget::Application {
            id: "12345".to_owned(),
            process_id: Some(5555),
            include_child_processes: true,
        })
        .expect("numeric serial with PID seeds fallback");
        assert_eq!(seeded_pid.process_id, Some(5555));
        assert_eq!(seeded_pid.node_name, None);
        assert!(matches_recreated_app_target(
            &seeded_pid,
            Some("Stream/Output/Audio"),
            self_pid,
            Some(5555),
            Some("Spotify"),
            Some("Spotify"),
            Some("spotify")
        ));
        let seeded_node = AppAudioIdentity::from_target_fallback(&AppAudioTarget::Application {
            id: "mpv".to_owned(),
            process_id: None,
            include_child_processes: true,
        })
        .expect("non-numeric node name seeds fallback");
        assert_eq!(seeded_node.node_name.as_deref(), Some("mpv"));
        assert!(matches_recreated_app_target(
            &seeded_node,
            Some("Stream/Output/Audio"),
            self_pid,
            Some(6666),
            Some("mpv"),
            None,
            None
        ));
        assert!(AppAudioIdentity::from_target_fallback(&AppAudioTarget::SystemLoopback).is_none());

        // Self-exclusion always wins even if PID or names match.
        assert!(!matches_recreated_app_target(
            &id,
            Some("Stream/Output/Audio"),
            self_pid,
            Some(self_pid),
            Some("Firefox"),
            Some("Firefox"),
            Some("ratrix")
        ));
        assert!(!matches_recreated_app_target(
            &id,
            Some("Stream/Output/Audio"),
            self_pid,
            Some(1111),
            Some("ratrix-voice-out"),
            Some("Ratrix"),
            Some("ratrix")
        ));

        // Included: normal desktop apps.
        assert!(should_capture_system_audio_node(
            Some("Stream/Output/Audio"),
            self_pid,
            Some(1111),
            Some("Firefox"),
            Some("Firefox"),
            Some("firefox")
        ));
        assert!(should_capture_system_audio_node(
            Some("Stream/Output/Audio"),
            self_pid,
            Some(2222),
            Some("haruna"),
            Some("Haruna"),
            Some("haruna")
        ));
        assert!(should_capture_system_audio_node(
            Some("Stream/Output/Audio"),
            self_pid,
            Some(3333),
            Some("mpv"),
            Some("mpv"),
            Some("mpv")
        ));
    }

    #[test]
    fn soft_limit_sample_clamps_peaks_and_sanitizes_nan() {
        assert_eq!(soft_limit_sample(f32::NAN), 0.0);
        assert_eq!(soft_limit_sample(f32::NEG_INFINITY), 0.0);
        assert!((soft_limit_sample(0.5) - 0.5).abs() < 1e-6);
        let limited = soft_limit_sample(3.5);
        assert!(limited > 0.9 && limited <= 1.0);
    }

    #[test]
    fn child_stream_teardown_releases_refcell_and_drops_listener_before_stream() {
        // 1. Regression test for SIGABRT inside pw_proxy_destroy: shutting down a child stream
        //    must NOT hold a RefMut borrow on `children` when PipeWire synchronously fires
        //    `state_changed(Unconnected)` or touches `pending_removals`.
        let children: Rc<RefCell<std::collections::HashMap<u32, u32>>> =
            Rc::new(RefCell::new([(10, 10), (20, 20)].into_iter().collect()));
        let pending: Rc<RefCell<Vec<u32>>> = Rc::new(RefCell::new(vec![10]));
        let mut torn_down = Vec::new();

        teardown_pending_children(&children, &pending, |id| {
            // Re-entrant callback mutating `children` & `pending` must never panic with BorrowMutError.
            assert!(children.try_borrow_mut().is_ok());
            pending.borrow_mut().push(id);
            torn_down.push(id);
        });
        assert_eq!(torn_down, vec![10]);
        assert!(pending.borrow().contains(&10));

        let mut drained = Vec::new();
        teardown_drained_children(&children, |id| {
            assert!(children.try_borrow_mut().is_ok());
            drained.push(id);
        });
        assert_eq!(drained, vec![20]);
        assert!(children.borrow().is_empty());

        // 2. Verify ChildAppAudioStream drop ordering puts `_listener` strictly before `stream`.
        let order = Rc::new(RefCell::new(Vec::<&'static str>::new()));
        struct Probe(&'static str, Rc<RefCell<Vec<&'static str>>>);
        impl Drop for Probe {
            fn drop(&mut self) {
                self.1.borrow_mut().push(self.0);
            }
        }
        struct OrderCheck {
            _listener: Probe,
            _stream: Probe,
        }
        let item = OrderCheck {
            _listener: Probe("listener", Rc::clone(&order)),
            _stream: Probe("stream", Rc::clone(&order)),
        };
        drop(item);
        assert_eq!(*order.borrow(), vec!["listener", "stream"]);
    }

    #[test]
    fn dynamic_mid_stream_filter_reconcile_handles_toggles_mode_switch_and_late_or_exiting_apps() {
        let self_pid = 9000u32;
        let mut known: std::collections::HashMap<u32, ObservedAudioNode> =
            std::collections::HashMap::new();
        let make_node = |id: u32, pid: u32, app: &str, bin: &str| ObservedAudioNode {
            global_id: id,
            target_id: format!("serial-{id}"),
            label: app.to_owned(),
            pid: Some(pid),
            node_name: Some(app.to_owned()),
            app_name: Some(app.to_owned()),
            binary_name: Some(bin.to_owned()),
        };

        known.insert(10, make_node(10, 1001, "Firefox", "firefox"));
        known.insert(11, make_node(11, 1002, "Firefox", "firefox"));
        known.insert(20, make_node(20, 2001, "Spotify", "spotify"));
        known.insert(30, make_node(30, 3001, "Discord", "discord"));
        // Even if a forbidden node ever appeared in `known`, reconcile MUST refuse it.
        known.insert(99, make_node(99, self_pid, "Ratrix", "ratrix"));

        let mut active: std::collections::HashSet<u32> = std::collections::HashSet::new();

        // 1. Default ExcludeApps (empty list) attaches Firefox (both streams), Spotify, Discord — never Ratrix.
        let default_filter = ScreenshareAudioFilter::default();
        let (detach, attach) =
            plan_audio_filter_reconcile(&known, &active, &default_filter, self_pid);
        assert!(detach.is_empty());
        let attach_ids: Vec<u32> = attach.iter().map(|n| n.global_id).collect();
        assert_eq!(attach_ids, vec![10, 11, 20, 30]);
        active.extend(attach_ids);

        // 2. Mid-stream exclude Discord -> detaches ONLY Discord (30).
        let excl_discord = ScreenshareAudioFilter::exclude(["discord"]);
        let (detach, attach) =
            plan_audio_filter_reconcile(&known, &active, &excl_discord, self_pid);
        assert_eq!(detach, vec![30]);
        assert!(attach.is_empty());
        active.remove(&30);

        // 3. Mid-stream mode flip to IncludeApps(["spotify", "rocket league", "ratrix"]) ->
        //    detaches Firefox (10, 11), keeps Spotify (20), refuses Ratrix (99).
        let incl_spotify_and_game =
            ScreenshareAudioFilter::include(["spotify", "rocket league", "ratrix"]);
        let (detach, attach) =
            plan_audio_filter_reconcile(&known, &active, &incl_spotify_and_game, self_pid);
        assert_eq!(detach, vec![10, 11]);
        assert!(attach.is_empty());
        for id in detach {
            active.remove(&id);
        }
        assert_eq!(active, [20].into_iter().collect());

        // 4. Late-starting selected app (Rocket League under wine64-preloader) appears mid-stream ->
        //    attaches immediately!
        known.insert(40, make_node(40, 4001, "Rocket League", "wine64-preloader"));
        let (detach, attach) =
            plan_audio_filter_reconcile(&known, &active, &incl_spotify_and_game, self_pid);
        assert!(detach.is_empty());
        assert_eq!(
            attach.iter().map(|n| n.global_id).collect::<Vec<_>>(),
            vec![40]
        );
        active.insert(40);

        // 5. Exiting app (Spotify removed from registry) -> detaches cleanly.
        known.remove(&20);
        let (detach, attach) =
            plan_audio_filter_reconcile(&known, &active, &incl_spotify_and_game, self_pid);
        assert_eq!(detach, vec![20]);
        assert!(attach.is_empty());
    }

    #[test]
    fn video_stream_properties_never_set_target_object_to_raw_portal_node_id() {
        // Portal video streams connect via `stream.connect(Direction::Input, Some(node_id), ...)`
        // and MUST NEVER put a raw portal global `node_id` into `PW_KEY_TARGET_OBJECT`.
        let portal_props = build_video_stream_properties(None);
        assert_eq!(portal_props.get(*pw::keys::MEDIA_TYPE), Some("Video"));
        assert_eq!(portal_props.get(*pw::keys::MEDIA_CATEGORY), Some("Capture"));
        assert_eq!(portal_props.get(*pw::keys::MEDIA_ROLE), Some("Screen"));
        assert_eq!(
            portal_props.get(*pw::keys::TARGET_OBJECT),
            None,
            "portal video stream must not set PW_KEY_TARGET_OBJECT to a raw node_id"
        );

        // Blank/whitespace serial strings must also omit `PW_KEY_TARGET_OBJECT`.
        let blank_props = build_video_stream_properties(Some("   "));
        assert_eq!(blank_props.get(*pw::keys::TARGET_OBJECT), None);

        // Only when a genuine resolved PipeWire object.serial / node.name is explicitly supplied
        // may `PW_KEY_TARGET_OBJECT` be set.
        let serial_props = build_video_stream_properties(Some("serial-987654"));
        assert_eq!(
            serial_props.get(*pw::keys::TARGET_OBJECT),
            Some("serial-987654")
        );
    }

    #[test]
    fn dual_startup_gate_fails_immediately_on_error_and_requires_both_slots_when_streaming() {
        // Error on either slot during startup surfaces a clear error immediately.
        let (tx_err, mut rx_err) = tokio::sync::oneshot::channel();
        let mut gate_err = DualStartupGate {
            slot_a_ready: false,
            slot_b_ready: false,
            ready_tx: Some(tx_err),
        };
        assert!(gate_err.fail_if_pending(
            "PipeWire APP A stream failed to start (no target node available)".to_owned()
        ));
        assert_eq!(
            rx_err.try_recv().unwrap(),
            Err("PipeWire APP A stream failed to start (no target node available)".to_owned())
        );
        // Subsequent errors after startup already failed do not claim startup failure again.
        assert!(!gate_err.fail_if_pending("late error".to_owned()));

        // Happy path: ready resolves once BOTH Slot A and Slot B negotiate/stream.
        let (tx_ok, mut rx_ok) = tokio::sync::oneshot::channel();
        let mut gate_ok = DualStartupGate {
            slot_a_ready: false,
            slot_b_ready: false,
            ready_tx: Some(tx_ok),
        };
        gate_ok.mark_slot_ready(DualShareSlot::SlotA);
        assert!(rx_ok.try_recv().is_err());
        gate_ok.mark_slot_ready(DualShareSlot::SlotB);
        assert_eq!(rx_ok.try_recv().unwrap(), Ok(()));
    }
}
