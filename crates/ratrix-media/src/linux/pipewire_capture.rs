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
        atomic::{AtomicBool, Ordering},
        Arc, Mutex, Once,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use ashpd::desktop::{screencast::Screencast, Session};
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
    channel::{frame_channel, FrameSender},
    error::MediaError,
    frame::{PixelFormat, RawVideoFrame},
    linux::portal::open_screencast_portal,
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

enum PwControl {
    Stop,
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
    portal_session: tokio::sync::Mutex<Option<Session<Screencast>>>,
}

impl SessionController for PipeWireSessionController {
    fn signal_stop(&self) {
        send_pw_stop_once(&self.ctrl_tx, &self.stop_flag, &self.stop_sent);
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
            if let Some(session) = self.portal_session.lock().await.take() {
                close_portal_session_bounded(session, "stop_async").await;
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
        if let Some(session) = self
            .portal_session
            .try_lock()
            .ok()
            .and_then(|mut guard| guard.take())
        {
            if let Ok(rt) = tokio::runtime::Handle::try_current() {
                rt.spawn(close_portal_session_bounded(session, "drop"));
            }
        }
    }
}

/// Linux Wayland screen/window capture backed by XDG `ScreenCast` portal + PipeWire video stream.
#[derive(Debug, Default, Clone, Copy)]
pub struct LinuxScreenCapture;

impl ScreenCaptureSource for LinuxScreenCapture {
    async fn list_targets(&self) -> Result<Vec<CaptureTargetDescriptor>, MediaError> {
        Ok(vec![CaptureTargetDescriptor {
            id: "xdg-portal-picker".to_owned(),
            name: "Wayland Portal Picker (Monitor / Window)".to_owned(),
            kind: CaptureTargetKind::PortalPicker,
            width: None,
            height: None,
        }])
    }

    async fn start_capture(
        &self,
        req: ScreenCaptureRequest,
    ) -> Result<ScreenCaptureSession, MediaError> {
        let lease = open_screencast_portal(&req).await?;
        let (frame_tx, frame_rx) = crate::channel::try_frame_channel(req.queue_capacity)?;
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
        let preferred_format = req.preferred_format;
        let target_fps = req.target_fps.clamp(1, 240);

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

        let controller = PipeWireSessionController {
            stream_kind: "video",
            ctrl_tx,
            stop_flag,
            stop_sent,
            join_handle: Mutex::new(Some(join_handle)),
            portal_session: tokio::sync::Mutex::new(Some(lease.session)),
        };

        Ok(ScreenCaptureSession::new(
            frame_rx,
            lease.metadata,
            Box::new(controller),
        ))
    }
}

#[derive(Debug, Clone)]
struct CaptureFpsGate {
    min_interval: Duration,
    jitter_tolerance: Duration,
    next_deadline: Option<Instant>,
}

impl CaptureFpsGate {
    fn new(target_fps: u32) -> Self {
        let clamped_fps = target_fps.clamp(1, 240);
        let min_interval = Duration::from_nanos(1_000_000_000 / u64::from(clamped_fps));
        let jitter_tolerance = min_interval / 8;
        Self {
            min_interval,
            jitter_tolerance,
            next_deadline: None,
        }
    }

    fn should_accept(&mut self, now: Instant) -> bool {
        let Some(deadline) = self.next_deadline else {
            self.next_deadline = Some(now + self.min_interval);
            return true;
        };

        let earliest = deadline
            .checked_sub(self.jitter_tolerance)
            .unwrap_or(deadline);
        if now < earliest {
            return false;
        }

        let next = deadline + self.min_interval;
        self.next_deadline = Some(if now > next {
            now + self.min_interval
        } else {
            next
        });
        true
    }
}

struct VideoStreamState {
    info: VideoInfoRaw,
    negotiated: bool,
    fps_gate: CaptureFpsGate,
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
            PwControl::Stop => mainloop.quit(),
        }
    });

    let stream = match StreamBox::new(
        &core,
        "ratrix-screen-capture",
        properties! {
            *pw::keys::MEDIA_TYPE => "Video",
            *pw::keys::MEDIA_CATEGORY => "Capture",
            *pw::keys::MEDIA_ROLE => "Screen",
        },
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
    }));
    let mainloop_err = mainloop.clone();
    let ctrl_tx_proc = Arc::clone(&ctrl_tx);
    let stop_flag_proc = Arc::clone(&stop_flag);
    let stop_sent_proc = Arc::clone(&stop_sent);

    let _listener = match stream
        .add_local_listener_with_user_data(state)
        .state_changed(move |_, _, old, new| {
            tracing::debug!(?old, ?new, "PipeWire video stream state changed");
            if matches!(new, StreamState::Error(_)) {
                mainloop_err.quit();
            } else if matches!(old, StreamState::Streaming | StreamState::Paused)
                && matches!(new, StreamState::Unconnected)
            {
                tracing::info!(
                    ?old,
                    ?new,
                    "PipeWire video stream ended externally; quitting mainloop"
                );
                mainloop_err.quit();
            }
        })
        .param_changed(|stream, user_data, id, param| {
            let Some(param) = param else {
                return;
            };
            if id != ParamType::Format.as_raw() {
                return;
            }
            let Ok((media_type, media_subtype)) = format_utils::parse_format(param) else {
                return;
            };
            if media_type != MediaType::Video || media_subtype != MediaSubtype::Raw {
                return;
            }

            let mut state = user_data.borrow_mut();
            if let Err(err) = state.info.parse(param) {
                tracing::warn!(?err, "Failed to parse negotiated PipeWire VideoInfoRaw");
                return;
            }
            state.negotiated = true;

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
                    extract_video_frame(spa_format, width, height, datas),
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
            let _ = ready_tx.send(Err(format!(
                "PipeWire video listener registration failed: {err}"
            )));
            return;
        }
    };

    let format_bytes = match build_video_enum_format_pod(preferred_format, target_fps) {
        Ok(bytes) => bytes,
        Err(err) => {
            let _ = ready_tx.send(Err(format!("Failed to serialize video format Pod: {err}")));
            return;
        }
    };
    let Some(format_pod) = Pod::from_bytes(&format_bytes) else {
        let _ = ready_tx.send(Err(
            "Invalid serialized PipeWire video format Pod".to_owned()
        ));
        return;
    };

    let mut params = [format_pod];
    if let Err(err) = stream.connect(
        pw::spa::utils::Direction::Input,
        Some(node_id),
        StreamFlags::AUTOCONNECT | StreamFlags::MAP_BUFFERS,
        &mut params,
    ) {
        let _ = ready_tx.send(Err(format!("PipeWire video stream.connect failed: {err}")));
        return;
    }

    let _ = ready_tx.send(Ok(()));
    if !stop_flag.load(Ordering::Acquire) {
        mainloop.run();
    }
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
        properties: vec![SpaProperty::new(
            spa_sys::SPA_PARAM_BUFFERS_dataType,
            SpaValue::Int(mem_mask),
        )],
    };
    PodSerializer::serialize(Cursor::new(Vec::new()), &SpaValue::Object(obj))
        .map(|(cursor, _)| cursor.into_inner())
        .map_err(|err| format!("{err:?}"))
}

fn extract_video_frame(
    spa_format: VideoFormat,
    width: u32,
    height: u32,
    datas: &mut [pw::spa::buffer::Data],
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
            let stride = if stride == 0 { width * 4 } else { stride };
            let trimmed_len =
                RawVideoFrame::validate_layout(PixelFormat::Bgra, width, height, [stride, 0, 0])
                    .ok()
                    .map(|l| l.total_bytes)
                    .filter(|&n| n <= slice.len())
                    .unwrap_or(slice.len());
            // Downstream `libyuv::argb_to_i420` ignores byte 3 (`A`/`X`) and
            // `VideoViewport::convert_frame_to_render_image` enforces `px[3] = 0xFF`, so no
            // per-pixel BGRx alpha sweep is needed on the PipeWire capture thread.
            let pixels = slice[..trimmed_len].to_vec();
            RawVideoFrame::new(
                PixelFormat::Bgra,
                width,
                height,
                [stride, 0, 0],
                pixels,
                timestamp_us,
            )
            .ok()
        }
        VideoFormat::NV12 => {
            if datas.len() >= 2 {
                let (d0, rest) = datas.split_at_mut(1);
                let d1 = &mut rest[0];
                let s0 = u32::try_from(d0[0].chunk().stride()).ok().unwrap_or(width);
                let s1 = u32::try_from(d1.chunk().stride()).ok().unwrap_or(width);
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
                RawVideoFrame::from_planes(
                    PixelFormat::Nv12,
                    width,
                    height,
                    &[
                        (p0, if s0 == 0 { width } else { s0 }),
                        (p1, if s1 == 0 { width } else { s1 }),
                    ],
                    timestamp_us,
                )
                .ok()
            } else {
                let data = datas.first_mut()?;
                let stride = u32::try_from(data.chunk().stride()).ok().unwrap_or(width);
                let stride = if stride == 0 { width } else { stride };
                let offset = data.chunk().offset() as usize;
                let size = data.chunk().size() as usize;
                let Some(raw) = data.data() else {
                    tracing::trace!("Skipping unmapped single-chunk PipeWire NV12 buffer");
                    return None;
                };
                let slice = raw.get(offset..offset.checked_add(size)?)?;
                let trimmed_len = RawVideoFrame::validate_layout(
                    PixelFormat::Nv12,
                    width,
                    height,
                    [stride, stride, 0],
                )
                .ok()
                .map(|l| l.total_bytes)
                .filter(|&n| n <= slice.len())
                .unwrap_or(slice.len());
                RawVideoFrame::new(
                    PixelFormat::Nv12,
                    width,
                    height,
                    [stride, stride, 0],
                    slice[..trimmed_len].to_vec(),
                    timestamp_us,
                )
                .ok()
            }
        }
        VideoFormat::I420 => {
            if datas.len() >= 3 {
                let (d0, rest) = datas.split_at_mut(1);
                let (d1, d2) = rest.split_at_mut(1);
                let s0 = u32::try_from(d0[0].chunk().stride()).ok().unwrap_or(width);
                let s1 = u32::try_from(d1[0].chunk().stride())
                    .ok()
                    .unwrap_or(width / 2);
                let s2 = u32::try_from(d2[0].chunk().stride())
                    .ok()
                    .unwrap_or(width / 2);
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
                RawVideoFrame::from_planes(
                    PixelFormat::I420,
                    width,
                    height,
                    &[
                        (p0, if s0 == 0 { width } else { s0 }),
                        (p1, if s1 == 0 { width / 2 } else { s1 }),
                        (p2, if s2 == 0 { width / 2 } else { s2 }),
                    ],
                    timestamp_us,
                )
                .ok()
            } else {
                let data = datas.first_mut()?;
                let y_stride = u32::try_from(data.chunk().stride()).ok().unwrap_or(width);
                let y_stride = if y_stride == 0 { width } else { y_stride };
                let uv_stride = y_stride / 2;
                let offset = data.chunk().offset() as usize;
                let size = data.chunk().size() as usize;
                let Some(raw) = data.data() else {
                    tracing::trace!("Skipping unmapped single-chunk PipeWire I420 buffer");
                    return None;
                };
                let slice = raw.get(offset..offset.checked_add(size)?)?;
                RawVideoFrame::new(
                    PixelFormat::I420,
                    width,
                    height,
                    [y_stride, uv_stride, uv_stride],
                    slice.to_vec(),
                    timestamp_us,
                )
                .ok()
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

    async fn start_capture(
        &self,
        req: AppAudioCaptureRequest,
    ) -> Result<AudioCaptureSession, MediaError> {
        let (frame_tx, frame_rx) = crate::channel::try_frame_channel(req.queue_capacity)?;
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

        let join_handle = thread::Builder::new()
            .name("ratrix-pw-audio".to_owned())
            .spawn(move || {
                run_audio_loop(
                    target_clone,
                    channels,
                    frame_tx,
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
            portal_session: tokio::sync::Mutex::new(None),
        };

        Ok(AudioCaptureSession::new(
            frame_rx,
            req.target,
            Box::new(controller),
        ))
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
            if pid == Some(self_pid) {
                return;
            }
            let node_serial = props
                .get(*pw::keys::OBJECT_SERIAL)
                .or_else(|| props.get(*pw::keys::NODE_NAME))
                .map(str::to_owned)
                .unwrap_or_else(|| global.id.to_string());
            let app_name = props
                .get(*pw::keys::APP_NAME)
                .or_else(|| props.get(*pw::keys::NODE_DESCRIPTION))
                .or_else(|| props.get(*pw::keys::NODE_NAME))
                .unwrap_or("Application Audio")
                .to_owned();
            let binary_name = props.get(*pw::keys::APP_PROCESS_BINARY).map(str::to_owned);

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

struct AudioStreamState {
    info: AudioInfoRaw,
    negotiated: bool,
    resampler: Option<LinearResampler>,
    last_rate: u32,
}

#[allow(clippy::too_many_arguments)]
fn run_audio_loop(
    target: AppAudioTarget,
    dst_channels: AudioChannels,
    frame_tx: FrameSender<RawAudioFrame>,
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
            let _ = ready_tx.send(Err(format!("PipeWire audio MainLoop failed: {err}")));
            return;
        }
    };
    let context = match ContextRc::new(&mainloop, None) {
        Ok(c) => c,
        Err(err) => {
            let _ = ready_tx.send(Err(format!("PipeWire audio Context failed: {err}")));
            return;
        }
    };
    let core = match context.connect_rc(None) {
        Ok(c) => c,
        Err(err) => {
            let _ = ready_tx.send(Err(format!("PipeWire audio connect failed: {err}")));
            return;
        }
    };

    let _ctrl_listener = ctrl_rx.attach(mainloop.loop_(), {
        let mainloop = mainloop.clone();
        move |msg| match msg {
            PwControl::Stop => mainloop.quit(),
        }
    });

    // Guard 2: set STREAM_CAPTURE_SINK = "true" ONLY for SystemLoopback.
    // For AppAudioTarget::Application, link directly to the app's Stream/Output/Audio node via TARGET_OBJECT.
    let mut props = properties! {
        *pw::keys::MEDIA_TYPE => "Audio",
        *pw::keys::MEDIA_CATEGORY => "Capture",
        *pw::keys::MEDIA_ROLE => "Screen",
    };
    let stream_name = match &target {
        AppAudioTarget::SystemLoopback => {
            props.insert(*pw::keys::STREAM_CAPTURE_SINK, "true");
            props.insert(
                *pw::keys::NODE_NAME,
                crate::screenshare_audio::SCREENSHARE_AUDIO_NODE_NAME,
            );
            crate::screenshare_audio::SCREENSHARE_AUDIO_NODE_NAME
        }
        AppAudioTarget::Application { id, .. } => {
            props.insert(*pw::keys::TARGET_OBJECT, id.as_str());
            props.insert(*pw::keys::NODE_NAME, "ratrix-app-audio-capture");
            "ratrix-app-audio-capture"
        }
    };

    let stream = match StreamBox::new(&core, stream_name, props) {
        Ok(s) => s,
        Err(err) => {
            let _ = ready_tx.send(Err(format!("PipeWire audio StreamBox failed: {err}")));
            return;
        }
    };

    let state = Rc::new(RefCell::new(AudioStreamState {
        info: AudioInfoRaw::new(),
        negotiated: false,
        resampler: None,
        last_rate: 0,
    }));
    let mainloop_err = mainloop.clone();
    let ctrl_tx_proc = Arc::clone(&ctrl_tx);
    let stop_flag_proc = Arc::clone(&stop_flag);
    let stop_sent_proc = Arc::clone(&stop_sent);

    let _listener = match stream
        .add_local_listener_with_user_data(state)
        .state_changed(move |_, _, old, new| {
            if let StreamState::Error(ref err) = new {
                tracing::warn!(%err, "PipeWire audio stream entered Error state; quitting mainloop");
                mainloop_err.quit();
            } else if matches!(old, StreamState::Streaming | StreamState::Paused)
                && matches!(new, StreamState::Unconnected)
            {
                tracing::info!(
                    ?old,
                    ?new,
                    "PipeWire audio stream ended externally; quitting mainloop"
                );
                mainloop_err.quit();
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
            if rate != CANONICAL_AUDIO_SAMPLE_RATE_HZ && rate != state.last_rate {
                state.resampler =
                    LinearResampler::new(dst_channels, rate, CANONICAL_AUDIO_SAMPLE_RATE_HZ).ok();
                state.last_rate = rate;
            } else if rate == CANONICAL_AUDIO_SAMPLE_RATE_HZ {
                state.resampler = None;
                state.last_rate = rate;
            }
            state.negotiated = true;
        })
        .process(move |stream, user_data| {
            if stop_flag_proc.load(Ordering::Acquire) || frame_tx.is_closed() {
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
            let Ok(converted) = convert_interleaved_channels(&samples, src_channels, dst_channels)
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
                let _ = frame_tx.send_drop_oldest(frame);
            }
        })
        .register()
    {
        Ok(l) => l,
        Err(err) => {
            let _ = ready_tx.send(Err(format!(
                "PipeWire audio listener registration failed: {err}"
            )));
            return;
        }
    };

    let mut audio_info = AudioInfoRaw::new();
    audio_info.set_format(AudioFormat::F32LE);
    audio_info.set_rate(CANONICAL_AUDIO_SAMPLE_RATE_HZ);
    audio_info.set_channels(dst_channels.count() as u32);
    let obj = SpaObject {
        type_: SpaTypes::ObjectParamFormat.as_raw(),
        id: ParamType::EnumFormat.as_raw(),
        properties: audio_info.into(),
    };
    let Ok((cursor, _)) = PodSerializer::serialize(Cursor::new(Vec::new()), &SpaValue::Object(obj))
    else {
        let _ = ready_tx.send(Err(
            "Failed to serialize PipeWire audio format Pod".to_owned()
        ));
        return;
    };
    let bytes = cursor.into_inner();
    let Some(pod) = Pod::from_bytes(&bytes) else {
        let _ = ready_tx.send(Err("Invalid PipeWire audio format Pod".to_owned()));
        return;
    };

    let mut params = [pod];
    if let Err(err) = stream.connect(
        pw::spa::utils::Direction::Input,
        None,
        StreamFlags::AUTOCONNECT | StreamFlags::MAP_BUFFERS,
        &mut params,
    ) {
        let _ = ready_tx.send(Err(format!("PipeWire audio stream.connect failed: {err}")));
        return;
    }

    let _ = ready_tx.send(Ok(()));
    if !stop_flag.load(Ordering::Acquire) {
        mainloop.run();
    }
    tracing::info!(
        stream_kind = "audio",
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
}
