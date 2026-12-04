#![forbid(unsafe_code)]

//! Windows Graphics Capture (WGC) screen and window capture via `windows-capture` 2.0.

use std::{
    future::Future,
    pin::Pin,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use windows_capture::{
    capture::{CaptureControl, Context, GraphicsCaptureApiHandler},
    frame::Frame,
    graphics_capture_api::InternalCaptureControl,
    monitor::Monitor,
    settings::{
        ColorFormat, CursorCaptureSettings, DirtyRegionSettings, DrawBorderSettings,
        MinimumUpdateIntervalSettings, SecondaryWindowSettings, Settings,
    },
    window::Window,
};

use crate::{
    channel::{try_frame_channel, FrameSender},
    error::MediaError,
    frame::{PixelFormat, RawVideoFrame},
    traits::{
        CaptureTargetDescriptor, CaptureTargetKind, CursorMode, ScreenCaptureMetadata,
        ScreenCaptureRequest, ScreenCaptureSession, ScreenCaptureSource, ScreenCaptureTarget,
        SessionController,
    },
};

/// Windows Graphics Capture screen/window video source.
#[derive(Debug, Default, Clone, Copy)]
pub struct WindowsScreenCapture;

struct WgcFlags {
    frame_tx: FrameSender<RawVideoFrame>,
    stop_flag: Arc<AtomicBool>,
}

struct WgcHandler {
    frame_tx: FrameSender<RawVideoFrame>,
    stop_flag: Arc<AtomicBool>,
}

impl GraphicsCaptureApiHandler for WgcHandler {
    type Flags = WgcFlags;
    type Error = Box<dyn std::error::Error + Send + Sync>;

    fn new(ctx: Context<Self::Flags>) -> Result<Self, Self::Error> {
        Ok(Self {
            frame_tx: ctx.flags.frame_tx,
            stop_flag: ctx.flags.stop_flag,
        })
    }

    fn on_frame_arrived(
        &mut self,
        frame: &mut Frame,
        capture_control: InternalCaptureControl,
    ) -> Result<(), Self::Error> {
        if self.stop_flag.load(Ordering::Acquire) || self.frame_tx.is_closed() {
            self.stop_flag.store(true, Ordering::Release);
            capture_control.stop();
            return Ok(());
        }

        let mut buffer = frame.buffer()?;
        let width = buffer.width();
        let height = buffer.height();
        let stride = buffer.row_pitch();
        let raw_bytes = buffer.as_raw_buffer().to_vec();

        if let Ok(raw_frame) = RawVideoFrame::new(
            PixelFormat::Bgra,
            width,
            height,
            [stride, 0, 0],
            raw_bytes,
            now_us(),
        ) {
            let _ = self.frame_tx.send_drop_oldest(raw_frame);
        }

        Ok(())
    }

    fn on_closed(&mut self) -> Result<(), Self::Error> {
        self.stop_flag.store(true, Ordering::Release);
        Ok(())
    }
}

const WGC_STOP_TIMEOUT: Duration = Duration::from_secs(2);

struct WgcController {
    stop_flag: Arc<AtomicBool>,
    control: Mutex<Option<CaptureControl<WgcHandler, Box<dyn std::error::Error + Send + Sync>>>>,
}

impl SessionController for WgcController {
    fn signal_stop(&self) {
        self.stop_flag.store(true, Ordering::Release);
        if let Ok(mut guard) = self.control.lock() {
            if let Some(ctrl) = guard.take() {
                let _ = std::thread::Builder::new()
                    .name("ratrix-wgc-cleanup".to_owned())
                    .spawn(move || {
                        if let Err(err) = ctrl.stop() {
                            tracing::warn!(?err, "WGC background CaptureControl::stop() failed");
                        }
                    });
            }
        }
    }

    fn stop_async(&mut self) -> Pin<Box<dyn Future<Output = Result<(), MediaError>> + Send + '_>> {
        Box::pin(async move {
            let started = Instant::now();
            tracing::info!(stream_kind = "video", "WGC capture stop started");
            self.stop_flag.store(true, Ordering::Release);
            let ctrl = self.control.lock().ok().and_then(|mut g| g.take());
            if let Some(ctrl) = ctrl {
                match tokio::time::timeout(
                    WGC_STOP_TIMEOUT,
                    tokio::task::spawn_blocking(move || ctrl.stop()),
                )
                .await
                {
                    Ok(Ok(Ok(()))) => {
                        tracing::info!(
                            stream_kind = "video",
                            elapsed_ms = started.elapsed().as_millis() as u64,
                            "WGC CaptureControl::stop() completed"
                        );
                    }
                    Ok(Ok(Err(err))) => {
                        tracing::warn!(?err, "WGC CaptureControl::stop() failed");
                    }
                    Ok(Err(err)) => {
                        tracing::warn!(?err, "WGC CaptureControl::stop() join failed");
                    }
                    Err(_) => {
                        tracing::warn!("Timed out waiting for WGC CaptureControl::stop()");
                    }
                }
            }
            tracing::info!(
                stream_kind = "video",
                elapsed_ms = started.elapsed().as_millis() as u64,
                "WGC capture stop finished"
            );
            Ok(())
        })
    }
}

impl Drop for WgcController {
    fn drop(&mut self) {
        self.signal_stop();
    }
}

impl ScreenCaptureSource for WindowsScreenCapture {
    async fn list_targets(&self) -> Result<Vec<CaptureTargetDescriptor>, MediaError> {
        tokio::task::spawn_blocking(enumerate_wgc_targets)
            .await
            .map_err(|err| MediaError::Backend(format!("WGC enumeration failed: {err}")))?
    }

    async fn start_capture(
        &self,
        req: ScreenCaptureRequest,
    ) -> Result<ScreenCaptureSession, MediaError> {
        let (frame_tx, frame_rx) = try_frame_channel(req.queue_capacity)?;
        let stop_flag = Arc::new(AtomicBool::new(false));
        let stop_flag_clone = Arc::clone(&stop_flag);

        let (control, metadata) =
            tokio::task::spawn_blocking(move || start_wgc_on_item(req, frame_tx, stop_flag_clone))
                .await
                .map_err(|err| MediaError::Backend(format!("WGC startup join error: {err}")))??;

        Ok(ScreenCaptureSession::new(
            frame_rx,
            metadata,
            Box::new(WgcController {
                stop_flag,
                control: Mutex::new(Some(control)),
            }),
        ))
    }
}

fn enumerate_wgc_targets() -> Result<Vec<CaptureTargetDescriptor>, MediaError> {
    let mut out = Vec::new();

    if let Ok(monitors) = Monitor::enumerate() {
        for (idx, mon) in monitors.into_iter().enumerate() {
            let name = mon
                .device_name()
                .or_else(|_| mon.name())
                .unwrap_or_else(|_| format!("Display {}", idx + 1));
            let width = mon.width().ok();
            let height = mon.height().ok();
            out.push(CaptureTargetDescriptor {
                id: format!("monitor:{idx}:{name}"),
                name,
                kind: CaptureTargetKind::Monitor,
                width,
                height,
            });
        }
    }

    if let Ok(windows) = Window::enumerate() {
        for win in windows {
            let Ok(title) = win.title() else {
                continue;
            };
            if title.trim().is_empty() {
                continue;
            }
            let pid = win.process_id().unwrap_or(0);
            let width = win.width().ok().and_then(|v| u32::try_from(v).ok());
            let height = win.height().ok().and_then(|v| u32::try_from(v).ok());
            out.push(CaptureTargetDescriptor {
                id: format!("window:{pid}:{title}"),
                name: title,
                kind: CaptureTargetKind::Window,
                width,
                height,
            });
        }
    }

    Ok(out)
}

fn start_wgc_on_item(
    req: ScreenCaptureRequest,
    frame_tx: FrameSender<RawVideoFrame>,
    stop_flag: Arc<AtomicBool>,
) -> Result<
    (
        CaptureControl<WgcHandler, Box<dyn std::error::Error + Send + Sync>>,
        ScreenCaptureMetadata,
    ),
    MediaError,
> {
    let cursor = match req.cursor_mode {
        CursorMode::Hidden => CursorCaptureSettings::WithoutCursor,
        CursorMode::Embedded | CursorMode::Metadata => CursorCaptureSettings::WithCursor,
    };
    let min_interval = if req.target_fps > 0 {
        MinimumUpdateIntervalSettings::Custom(Duration::from_nanos(
            1_000_000_000 / u64::from(req.target_fps.clamp(1, 240)),
        ))
    } else {
        MinimumUpdateIntervalSettings::Default
    };
    let flags = WgcFlags {
        frame_tx,
        stop_flag,
    };

    match req.target {
        ScreenCaptureTarget::WindowId(id) => {
            let windows = Window::enumerate()
                .map_err(|err| MediaError::Backend(format!("Window enumeration failed: {err}")))?;
            let found = windows
                .into_iter()
                .find(|w| {
                    let title = w.title().unwrap_or_default();
                    let pid = w.process_id().unwrap_or(0);
                    format!("window:{pid}:{title}") == id || title == id
                })
                .ok_or_else(|| MediaError::SourceUnavailable(format!("window `{id}` not found")))?;

            let width = found.width().ok().and_then(|v| u32::try_from(v).ok());
            let height = found.height().ok().and_then(|v| u32::try_from(v).ok());
            let settings = Settings::new(
                found,
                cursor,
                DrawBorderSettings::WithoutBorder,
                SecondaryWindowSettings::Default,
                min_interval,
                DirtyRegionSettings::Default,
                ColorFormat::Bgra8,
                flags,
            );
            let control = WgcHandler::start_free_threaded(settings)
                .map_err(|err| MediaError::Backend(format!("WGC window start failed: {err}")))?;
            Ok((
                control,
                ScreenCaptureMetadata {
                    source_kind: CaptureTargetKind::Window,
                    width,
                    height,
                    restore_token: None,
                },
            ))
        }
        ScreenCaptureTarget::MonitorId(id) => {
            let monitors = Monitor::enumerate()
                .map_err(|err| MediaError::Backend(format!("Monitor enumeration failed: {err}")))?;
            let found = monitors
                .into_iter()
                .enumerate()
                .find(|(idx, m)| {
                    let name = m
                        .device_name()
                        .or_else(|_| m.name())
                        .unwrap_or_else(|_| format!("Display {}", idx + 1));
                    format!("monitor:{idx}:{name}") == id || name == id
                })
                .map(|(_, m)| m)
                .ok_or_else(|| {
                    MediaError::SourceUnavailable(format!("monitor `{id}` not found"))
                })?;

            let width = found.width().ok();
            let height = found.height().ok();
            let settings = Settings::new(
                found,
                cursor,
                DrawBorderSettings::WithoutBorder,
                SecondaryWindowSettings::Default,
                min_interval,
                DirtyRegionSettings::Default,
                ColorFormat::Bgra8,
                flags,
            );
            let control = WgcHandler::start_free_threaded(settings)
                .map_err(|err| MediaError::Backend(format!("WGC monitor start failed: {err}")))?;
            Ok((
                control,
                ScreenCaptureMetadata {
                    source_kind: CaptureTargetKind::Monitor,
                    width,
                    height,
                    restore_token: None,
                },
            ))
        }
        ScreenCaptureTarget::PortalPicker { .. } => {
            let primary = Monitor::primary().map_err(|err| {
                MediaError::SourceUnavailable(format!("primary monitor unavailable: {err}"))
            })?;
            let width = primary.width().ok();
            let height = primary.height().ok();
            let settings = Settings::new(
                primary,
                cursor,
                DrawBorderSettings::WithoutBorder,
                SecondaryWindowSettings::Default,
                min_interval,
                DirtyRegionSettings::Default,
                ColorFormat::Bgra8,
                flags,
            );
            let control = WgcHandler::start_free_threaded(settings).map_err(|err| {
                MediaError::Backend(format!("WGC primary monitor start failed: {err}"))
            })?;
            Ok((
                control,
                ScreenCaptureMetadata {
                    source_kind: CaptureTargetKind::Monitor,
                    width,
                    height,
                    restore_token: None,
                },
            ))
        }
    }
}

#[inline]
fn now_us() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_micros() as u64)
        .unwrap_or(0)
}
