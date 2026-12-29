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
    graphics_capture_api::{GraphicsCaptureApi, InternalCaptureControl},
    monitor::Monitor,
    settings::{
        ColorFormat, CursorCaptureSettings, DirtyRegionSettings, DrawBorderSettings,
        GraphicsCaptureItemType, MinimumUpdateIntervalSettings, SecondaryWindowSettings, Settings,
    },
    window::Window,
};

use crate::{
    capture_fps_gate::CaptureFpsGate,
    channel::{try_frame_channel, FrameSender},
    error::MediaError,
    frame::{FrameBufferRecycler, PixelFormat, RawVideoFrame},
    traits::{
        CaptureTargetDescriptor, CaptureTargetKind, CursorMode, ScreenCaptureMetadata,
        ScreenCaptureRequest, ScreenCaptureSession, ScreenCaptureSource, ScreenCaptureTarget,
        SessionController,
    },
};

/// Maximum number of full-frame BGRA buffers retained in [`WgcBufferPool`].
const WGC_BUFFER_POOL_MAX_BUFFERS: usize = 4;

/// Recycled `Vec<u8>` buffer pool avoiding per-frame full-BGRA heap alloc/free churn on WGC.
///
/// Can be shared across dual concurrent WGC sessions (`SlotA` + `SlotB`) and drops all retained
/// buffers immediately when the last referencing session and in-flight frame are dropped.
#[derive(Clone, Default)]
pub struct WgcBufferPool {
    buffers: Arc<Mutex<Vec<Vec<u8>>>>,
}

impl WgcBufferPool {
    pub fn new() -> Self {
        Self::default()
    }

    fn take(&self, required_len: usize) -> (Vec<u8>, FrameBufferRecycler) {
        let mut buf = self
            .buffers
            .lock()
            .ok()
            .and_then(|mut g| g.pop())
            .unwrap_or_default();
        if buf.capacity() < required_len {
            buf.reserve(required_len.saturating_sub(buf.capacity()));
        }
        buf.clear();
        let pool = Arc::clone(&self.buffers);
        let recycler = FrameBufferRecycler::new(move |mut returned| {
            returned.clear();
            if let Ok(mut guard) = pool.lock() {
                if guard.len() < WGC_BUFFER_POOL_MAX_BUFFERS {
                    guard.push(returned);
                }
            }
        });
        (buf, recycler)
    }

    #[cfg(test)]
    fn pooled_count(&self) -> usize {
        self.buffers.lock().map(|g| g.len()).unwrap_or(0)
    }
}

/// Windows Graphics Capture screen/window video source.
#[derive(Debug, Default, Clone, Copy)]
pub struct WindowsScreenCapture;

type WgcCaptureControl = CaptureControl<WgcHandler, Box<dyn std::error::Error + Send + Sync>>;

struct WgcFlags {
    frame_tx: FrameSender<RawVideoFrame>,
    stop_flag: Arc<AtomicBool>,
    /// Optional shared [`WgcBufferPool`] (reused across dual-app capture sessions).
    buffer_pool: Option<WgcBufferPool>,
    /// Software FPS gate for builds without `MinimumUpdateInterval` (Win10 / Win11 <= 23H2).
    fps_gate: Option<CaptureFpsGate>,
}

/// `WgcHandler` owns the only `FrameSender` for the capture session.
///
/// `frame_tx` is an `Option` so `on_closed` (window closed / monitor unplugged) and fatal frame
/// errors can drop it immediately: the receiver then observes channel closure and the share ends
/// cleanly instead of the transport keepalive re-sending the last frozen frame forever.
struct WgcHandler {
    frame_tx: Option<FrameSender<RawVideoFrame>>,
    stop_flag: Arc<AtomicBool>,
    buffer_pool: WgcBufferPool,
    fps_gate: Option<CaptureFpsGate>,
}

impl WgcHandler {
    fn from_flags(flags: WgcFlags) -> Self {
        Self {
            frame_tx: Some(flags.frame_tx),
            stop_flag: flags.stop_flag,
            buffer_pool: flags.buffer_pool.unwrap_or_default(),
            fps_gate: flags.fps_gate,
        }
    }

    /// Ends the outbound stream: marks the session stopped and drops the only `FrameSender`.
    fn end_stream(&mut self, reason: &'static str) {
        self.stop_flag.store(true, Ordering::Release);
        if self.frame_tx.take().is_some() {
            tracing::info!(reason, "WGC capture stream ended; frame channel closed");
        }
    }

    /// Returns `true` when the capture callback should keep running at all.
    fn is_live(&self) -> bool {
        !self.stop_flag.load(Ordering::Acquire)
            && self.frame_tx.as_ref().is_some_and(|tx| !tx.is_closed())
    }

    /// Software FPS gate, evaluated *before* `Frame::buffer()` so dropped frames never allocate
    /// a D3D11 staging texture or copy the GPU surface.
    fn admit_frame(&mut self, now: Instant) -> bool {
        self.fps_gate
            .as_mut()
            .is_none_or(|gate| gate.should_accept(now))
    }
}

/// Builds the software FPS gate only when WGC cannot rate-limit natively.
fn resolve_wgc_software_fps_gate(target_fps: u32, caps: WgcCapabilities) -> Option<CaptureFpsGate> {
    (target_fps > 0 && !caps.min_interval).then(|| CaptureFpsGate::new(target_fps))
}

impl GraphicsCaptureApiHandler for WgcHandler {
    type Flags = WgcFlags;
    type Error = Box<dyn std::error::Error + Send + Sync>;

    fn new(ctx: Context<Self::Flags>) -> Result<Self, Self::Error> {
        Ok(Self::from_flags(ctx.flags))
    }

    fn on_frame_arrived(
        &mut self,
        frame: &mut Frame,
        capture_control: InternalCaptureControl,
    ) -> Result<(), Self::Error> {
        if !self.is_live() {
            self.end_stream("stopped_or_receiver_closed");
            capture_control.stop();
            return Ok(());
        }

        if !self.admit_frame(Instant::now()) {
            return Ok(());
        }

        if frame.width() == 0 || frame.height() == 0 {
            tracing::warn!(
                width = frame.width(),
                height = frame.height(),
                "WGC delivered a zero-size frame (target closed or minimized away); ending capture"
            );
            self.end_stream("zero_size_frame");
            capture_control.stop();
            return Ok(());
        }

        let mut buffer = match frame.buffer() {
            Ok(buffer) => buffer,
            Err(err) => {
                tracing::warn!(%err, "WGC frame buffer mapping failed; ending capture");
                self.end_stream("frame_buffer_error");
                capture_control.stop();
                return Ok(());
            }
        };
        let width = buffer.width();
        let height = buffer.height();
        let stride = buffer.row_pitch();
        let src_bytes = buffer.as_raw_buffer();
        let (mut raw_bytes, recycler) = self.buffer_pool.take(src_bytes.len());
        raw_bytes.extend_from_slice(src_bytes);

        if let Ok(raw_frame) = RawVideoFrame::new_with_recycler(
            PixelFormat::Bgra,
            width,
            height,
            [stride, 0, 0],
            raw_bytes,
            now_us(),
            Some(recycler),
        ) {
            if let Some(tx) = self.frame_tx.as_ref() {
                let _ = tx.send_drop_oldest(raw_frame);
            }
        }

        Ok(())
    }

    fn on_closed(&mut self) -> Result<(), Self::Error> {
        self.end_stream("capture_item_closed");
        Ok(())
    }
}

const WGC_STOP_TIMEOUT: Duration = Duration::from_secs(2);

struct WgcController {
    stop_flag: Arc<AtomicBool>,
    control: Mutex<Option<WgcCaptureControl>>,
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

impl WindowsScreenCapture {
    /// Starts an independent WGC capture session reusing an optional shared [`WgcBufferPool`]
    /// (used by Dual-App screenshare so Slot A & Slot B share bounded BGRA buffers while keeping
    /// independent DWM capture lifetimes).
    pub async fn start_capture_with_pool(
        &self,
        req: ScreenCaptureRequest,
        buffer_pool: Option<WgcBufferPool>,
    ) -> Result<ScreenCaptureSession, MediaError> {
        let (frame_tx, frame_rx) = try_frame_channel(req.queue_capacity)?;
        let stop_flag = Arc::new(AtomicBool::new(false));
        let stop_flag_clone = Arc::clone(&stop_flag);

        let (control, metadata) = tokio::task::spawn_blocking(move || {
            start_wgc_on_item(req, frame_tx, stop_flag_clone, buffer_pool)
        })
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
        self.start_capture_with_pool(req, None).await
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

/// Runtime-probed Windows Graphics Capture optional session toggle capabilities.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct WgcCapabilities {
    cursor: bool,
    border: bool,
    min_interval: bool,
}

impl WgcCapabilities {
    fn probe() -> Self {
        Self {
            cursor: GraphicsCaptureApi::is_cursor_settings_supported().unwrap_or(false),
            border: GraphicsCaptureApi::is_border_settings_supported().unwrap_or(false),
            min_interval: GraphicsCaptureApi::is_minimum_update_interval_supported()
                .unwrap_or(false),
        }
    }
}

/// Resolves WGC optional settings toggles cleanly against runtime OS build capabilities.
fn resolve_wgc_settings_toggles(
    cursor_mode: CursorMode,
    target_fps: u32,
    caps: WgcCapabilities,
) -> (
    CursorCaptureSettings,
    DrawBorderSettings,
    MinimumUpdateIntervalSettings,
) {
    let cursor = if caps.cursor {
        match cursor_mode {
            CursorMode::Hidden => CursorCaptureSettings::WithoutCursor,
            CursorMode::Embedded | CursorMode::Metadata => CursorCaptureSettings::WithCursor,
        }
    } else {
        CursorCaptureSettings::Default
    };
    let border = if caps.border {
        DrawBorderSettings::WithoutBorder
    } else {
        DrawBorderSettings::Default
    };
    let min_interval = if target_fps > 0 && caps.min_interval {
        MinimumUpdateIntervalSettings::Custom(Duration::from_nanos(
            1_000_000_000 / u64::from(target_fps.clamp(1, 240)),
        ))
    } else {
        MinimumUpdateIntervalSettings::Default
    };
    (cursor, border, min_interval)
}

fn wgc_fallback_toggle_names(target_fps: u32, caps: WgcCapabilities) -> Vec<&'static str> {
    let mut fallbacks = Vec::with_capacity(3);
    if !caps.cursor {
        fallbacks.push("cursor");
    }
    if !caps.border {
        fallbacks.push("border");
    }
    if target_fps > 0 && !caps.min_interval {
        fallbacks.push("min_interval");
    }
    fallbacks
}

/// Shared `Settings` builder used across all WGC capture branches (`WindowId`, `MonitorId`,
/// `PortalPicker`) so capability-guarded toggles can never diverge.
fn start_wgc_settings<T>(
    item: T,
    cursor: CursorCaptureSettings,
    border: DrawBorderSettings,
    min_interval: MinimumUpdateIntervalSettings,
    flags: WgcFlags,
) -> Settings<WgcFlags, T>
where
    T: TryInto<GraphicsCaptureItemType>,
{
    Settings::new(
        item,
        cursor,
        border,
        SecondaryWindowSettings::Default,
        min_interval,
        DirtyRegionSettings::Default,
        ColorFormat::Bgra8,
        flags,
    )
}

fn start_wgc_on_item(
    req: ScreenCaptureRequest,
    frame_tx: FrameSender<RawVideoFrame>,
    stop_flag: Arc<AtomicBool>,
    buffer_pool: Option<WgcBufferPool>,
) -> Result<(WgcCaptureControl, ScreenCaptureMetadata), MediaError> {
    let caps = WgcCapabilities::probe();
    let (cursor, border, min_interval) =
        resolve_wgc_settings_toggles(req.cursor_mode, req.target_fps, caps);
    let fallbacks = wgc_fallback_toggle_names(req.target_fps, caps);
    if !fallbacks.is_empty() {
        tracing::warn!(
            cursor = caps.cursor,
            border = caps.border,
            min_interval = caps.min_interval,
            target_fps = req.target_fps,
            fallback_toggles = %fallbacks.join(", "),
            "WGC optional settings unsupported on this Windows build; falling back to ::Default"
        );
    }
    let fps_gate = resolve_wgc_software_fps_gate(req.target_fps, caps);
    if fps_gate.is_some() {
        tracing::info!(
            target_fps = req.target_fps,
            "WGC MinimumUpdateInterval unsupported; gating capture callbacks in software before frame copy"
        );
    }
    let flags = WgcFlags {
        frame_tx,
        stop_flag,
        buffer_pool,
        fps_gate,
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
            let settings = start_wgc_settings(found, cursor, border, min_interval, flags);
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
            let settings = start_wgc_settings(found, cursor, border, min_interval, flags);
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
            let settings = start_wgc_settings(primary, cursor, border, min_interval, flags);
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::channel::{frame_channel, FrameReceiver, TryRecvError};

    #[test]
    fn wgc_buffer_pool_reuses_and_caps_returned_buffers() {
        let pool = WgcBufferPool::new();
        let (mut b1, r1) = pool.take(16);
        b1.extend_from_slice(&[7u8; 16]);
        let ptr1 = b1.as_ptr();
        let frame1 = RawVideoFrame::new_with_recycler(
            PixelFormat::Bgra,
            2,
            2,
            [8, 0, 0],
            b1,
            1_000,
            Some(r1),
        )
        .unwrap();
        assert_eq!(pool.pooled_count(), 0);
        drop(frame1);
        assert_eq!(pool.pooled_count(), 1);

        let (mut b2, r2) = pool.take(16);
        b2.extend_from_slice(&[9u8; 16]);
        assert_eq!(b2.as_ptr(), ptr1);
        let frame2 = RawVideoFrame::new_with_recycler(
            PixelFormat::Bgra,
            2,
            2,
            [8, 0, 0],
            b2,
            2_000,
            Some(r2),
        )
        .unwrap();
        drop(frame2);
        assert_eq!(pool.pooled_count(), 1);

        // Pool caps at WGC_BUFFER_POOL_MAX_BUFFERS.
        let mut live = Vec::new();
        for i in 0..(WGC_BUFFER_POOL_MAX_BUFFERS + 2) {
            let (mut b, r) = pool.take(16);
            b.extend_from_slice(&[1u8; 16]);
            live.push(
                RawVideoFrame::new_with_recycler(
                    PixelFormat::Bgra,
                    2,
                    2,
                    [8, 0, 0],
                    b,
                    i as u64,
                    Some(r),
                )
                .unwrap(),
            );
        }
        drop(live);
        assert_eq!(pool.pooled_count(), WGC_BUFFER_POOL_MAX_BUFFERS);
    }

    #[test]
    fn resolve_wgc_settings_toggles_handles_windows_build_matrix() {
        // Win 10 pre-2004: no optional session toggles supported.
        let pre_2004 = WgcCapabilities {
            cursor: false,
            border: false,
            min_interval: false,
        };
        assert_eq!(
            resolve_wgc_settings_toggles(CursorMode::Hidden, 60, pre_2004),
            (
                CursorCaptureSettings::Default,
                DrawBorderSettings::Default,
                MinimumUpdateIntervalSettings::Default,
            )
        );
        assert_eq!(
            resolve_wgc_settings_toggles(CursorMode::Embedded, 0, pre_2004),
            (
                CursorCaptureSettings::Default,
                DrawBorderSettings::Default,
                MinimumUpdateIntervalSettings::Default,
            )
        );
        assert_eq!(
            wgc_fallback_toggle_names(60, pre_2004),
            vec!["cursor", "border", "min_interval"]
        );
        assert_eq!(
            wgc_fallback_toggle_names(0, pre_2004),
            vec!["cursor", "border"]
        );

        // Win 10 22H2 (19045): cursor supported, border and min_interval unsupported.
        let win10_22h2 = WgcCapabilities {
            cursor: true,
            border: false,
            min_interval: false,
        };
        assert_eq!(
            resolve_wgc_settings_toggles(CursorMode::Hidden, 60, win10_22h2),
            (
                CursorCaptureSettings::WithoutCursor,
                DrawBorderSettings::Default,
                MinimumUpdateIntervalSettings::Default,
            )
        );
        assert_eq!(
            resolve_wgc_settings_toggles(CursorMode::Metadata, 30, win10_22h2),
            (
                CursorCaptureSettings::WithCursor,
                DrawBorderSettings::Default,
                MinimumUpdateIntervalSettings::Default,
            )
        );
        assert_eq!(
            wgc_fallback_toggle_names(60, win10_22h2),
            vec!["border", "min_interval"]
        );

        // Win 11 23H2: cursor and border supported, min_interval unsupported.
        let win11_23h2 = WgcCapabilities {
            cursor: true,
            border: true,
            min_interval: false,
        };
        assert_eq!(
            resolve_wgc_settings_toggles(CursorMode::Embedded, 60, win11_23h2),
            (
                CursorCaptureSettings::WithCursor,
                DrawBorderSettings::WithoutBorder,
                MinimumUpdateIntervalSettings::Default,
            )
        );
        assert_eq!(
            wgc_fallback_toggle_names(60, win11_23h2),
            vec!["min_interval"]
        );
        assert!(wgc_fallback_toggle_names(0, win11_23h2).is_empty());

        // Win 11 24H2+: all optional toggles supported; target_fps == 0 stays Default.
        let win11_24h2 = WgcCapabilities {
            cursor: true,
            border: true,
            min_interval: true,
        };
        assert_eq!(
            resolve_wgc_settings_toggles(CursorMode::Hidden, 60, win11_24h2),
            (
                CursorCaptureSettings::WithoutCursor,
                DrawBorderSettings::WithoutBorder,
                MinimumUpdateIntervalSettings::Custom(Duration::from_nanos(1_000_000_000 / 60)),
            )
        );
        assert_eq!(
            resolve_wgc_settings_toggles(CursorMode::Embedded, 0, win11_24h2),
            (
                CursorCaptureSettings::WithCursor,
                DrawBorderSettings::WithoutBorder,
                MinimumUpdateIntervalSettings::Default,
            )
        );
        assert_eq!(
            resolve_wgc_settings_toggles(CursorMode::Embedded, 999, win11_24h2),
            (
                CursorCaptureSettings::WithCursor,
                DrawBorderSettings::WithoutBorder,
                MinimumUpdateIntervalSettings::Custom(Duration::from_nanos(1_000_000_000 / 240)),
            )
        );
        assert!(wgc_fallback_toggle_names(60, win11_24h2).is_empty());
    }

    fn test_handler(
        fps_gate: Option<CaptureFpsGate>,
    ) -> (WgcHandler, FrameReceiver<RawVideoFrame>) {
        let (tx, rx) = frame_channel::<RawVideoFrame>(2);
        let handler = WgcHandler::from_flags(WgcFlags {
            frame_tx: tx,
            stop_flag: Arc::new(AtomicBool::new(false)),
            buffer_pool: None,
            fps_gate,
        });
        (handler, rx)
    }

    #[test]
    fn wgc_on_closed_drops_frame_tx_so_receiver_observes_channel_closure() {
        let (mut handler, rx) = test_handler(None);
        assert!(handler.is_live());
        assert!(matches!(rx.try_recv(), Err(TryRecvError::Empty)));

        handler.on_closed().expect("on_closed");

        assert!(handler.frame_tx.is_none(), "on_closed must take frame_tx");
        assert!(handler.stop_flag.load(Ordering::Acquire));
        assert!(!handler.is_live());
        assert!(
            matches!(rx.try_recv(), Err(TryRecvError::Disconnected)),
            "receiver must see closure immediately, not keep the share frozen"
        );
        // Idempotent: a second close (or a later fatal error) is a no-op.
        handler.end_stream("zero_size_frame");
        assert!(handler.frame_tx.is_none());
    }

    #[test]
    fn wgc_software_fps_gate_only_without_min_interval_and_throttles_240hz_callbacks() {
        let native = WgcCapabilities {
            cursor: true,
            border: true,
            min_interval: true,
        };
        let legacy = WgcCapabilities {
            min_interval: false,
            ..native
        };
        assert!(resolve_wgc_software_fps_gate(60, native).is_none());
        assert!(resolve_wgc_software_fps_gate(0, legacy).is_none());

        // Win11 24H2+: native MinimumUpdateInterval, every callback admitted.
        let (mut native_handler, _rx_native) =
            test_handler(resolve_wgc_software_fps_gate(60, native));
        let base = Instant::now();
        let step_240hz = Duration::from_nanos(1_000_000_000 / 240);
        assert!((0..240).all(|i| native_handler.admit_frame(base + step_240hz * i)));

        // Win10 / Win11 <= 23H2: 240 Hz WGC callbacks gated to ~60 FPS before buffer().
        let (mut legacy_handler, _rx_legacy) =
            test_handler(resolve_wgc_software_fps_gate(60, legacy));
        let admitted = (0..240)
            .filter(|&i| legacy_handler.admit_frame(base + step_240hz * i))
            .count();
        assert!(
            (59..=61).contains(&admitted),
            "expected ~60 admitted frames from 240 Hz WGC callbacks, got {admitted}"
        );
        // Gating never ends the stream.
        assert!(legacy_handler.is_live());
    }
}
