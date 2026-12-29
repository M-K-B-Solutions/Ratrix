#![forbid(unsafe_code)]

//! Pure-safe Linux X11 window and monitor screen capture via `x11rb` (`0.13.2`).
//!
//! Enables background-safe dual independent capture sessions on composited X11 desktops:
//! each capture session owns its own `RustConnection`, dedicated `"ratrix-x11-video"` thread,
//! `CaptureFpsGate`, and bounded reusable BGRA buffer pool so replacing or closing Slot B never
//! disrupts Slot A.

use std::{
    future::Future,
    pin::Pin,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use x11rb::{
    connection::Connection,
    protocol::xproto::{AtomEnum, ConnectionExt as _, ImageFormat, MapState, Window as X11Window},
    rust_connection::RustConnection,
};

use crate::{
    capture_fps_gate::CaptureFpsGate,
    channel::{try_frame_channel, FrameSender},
    error::MediaError,
    frame::{FrameBufferRecycler, PixelFormat, RawVideoFrame},
    traits::{
        CaptureTargetDescriptor, CaptureTargetKind, ScreenCaptureMetadata, ScreenCaptureRequest,
        ScreenCaptureSession, ScreenCaptureTarget, SessionController,
    },
};

const X11_STOP_TIMEOUT: Duration = Duration::from_secs(2);
const X11_BUFFER_POOL_MAX_BUFFERS: usize = 3;
const X11_BUFFER_POOL_MAX_BYTES: usize = 36 * 1024 * 1024;

/// Prefix for enumerated X11 root monitor target IDs (`x11:monitor:<screen_idx>`).
pub const X11_MONITOR_TARGET_PREFIX: &str = "x11:monitor:";
/// Prefix for enumerated X11 window target IDs (`x11:window:<window_id>`).
pub const X11_WINDOW_TARGET_PREFIX: &str = "x11:window:";

/// Parsed X11 capture target identifier.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum X11TargetId {
    Monitor { screen_index: usize },
    Window { window_id: X11Window },
}

/// Parses an `"x11:monitor:<idx>"` or `"x11:window:<wid>"` target ID.
pub fn parse_x11_target_id(raw: &str) -> Option<X11TargetId> {
    if let Some(rest) = raw.strip_prefix(X11_MONITOR_TARGET_PREFIX) {
        let screen_str = rest.split(':').next()?;
        let screen_index = screen_str.parse::<usize>().ok()?;
        return Some(X11TargetId::Monitor { screen_index });
    }
    if let Some(rest) = raw.strip_prefix(X11_WINDOW_TARGET_PREFIX) {
        let wid_str = rest.split(':').next()?;
        let window_id = wid_str.parse::<u32>().ok()?;
        if window_id != 0 {
            return Some(X11TargetId::Window { window_id });
        }
    }
    None
}

/// Returns `true` when `target` explicitly requests a direct X11 window/monitor capture.
pub fn is_x11_capture_target(target: &ScreenCaptureTarget) -> bool {
    match target {
        ScreenCaptureTarget::MonitorId(id) | ScreenCaptureTarget::WindowId(id) => {
            parse_x11_target_id(id).is_some()
        }
        ScreenCaptureTarget::PortalPicker { .. } => false,
    }
}

/// Enumerates X11 root screens and EWMH top-level client windows for capture target selection.
pub async fn enumerate_x11_targets() -> Result<Vec<CaptureTargetDescriptor>, MediaError> {
    tokio::task::spawn_blocking(enumerate_x11_targets_blocking)
        .await
        .map_err(|err| MediaError::Backend(format!("X11 target enumeration join failed: {err}")))?
}

fn enumerate_x11_targets_blocking() -> Result<Vec<CaptureTargetDescriptor>, MediaError> {
    let (conn, default_screen) = RustConnection::connect(None)
        .map_err(|err| MediaError::Backend(format!("X11 connect failed: {err}")))?;

    let mut targets = Vec::new();
    for (idx, screen) in conn.setup().roots.iter().enumerate() {
        let w = u32::from(screen.width_in_pixels);
        let h = u32::from(screen.height_in_pixels);
        targets.push(CaptureTargetDescriptor {
            id: format!("{X11_MONITOR_TARGET_PREFIX}{idx}"),
            name: format!("X11 Display {}", idx + 1),
            kind: CaptureTargetKind::Monitor,
            width: Some(w),
            height: Some(h),
        });
    }

    let Some(root_screen) = conn.setup().roots.get(default_screen) else {
        return Ok(targets);
    };
    let root = root_screen.root;

    let net_client_list = intern_atom(&conn, b"_NET_CLIENT_LIST");
    let net_wm_name = intern_atom(&conn, b"_NET_WM_NAME");
    let utf8_string = intern_atom(&conn, b"UTF8_STRING");

    let mut window_ids: Vec<u32> = Vec::new();
    if let Some(atom) = net_client_list {
        if let Ok(cookie) = conn.get_property(false, root, atom, AtomEnum::WINDOW, 0, 512) {
            if let Ok(reply) = cookie.reply() {
                if let Some(iter) = reply.value32() {
                    window_ids.extend(iter);
                }
            }
        }
    }
    if window_ids.is_empty() {
        if let Ok(cookie) = conn.query_tree(root) {
            if let Ok(reply) = cookie.reply() {
                window_ids.extend(reply.children);
            }
        }
    }

    for wid in window_ids {
        let Ok(geom_cookie) = conn.get_geometry(wid) else {
            continue;
        };
        let Ok(geom) = geom_cookie.reply() else {
            continue;
        };
        if geom.width < 16 || geom.height < 16 {
            continue;
        }
        let title = read_window_title(&conn, wid, net_wm_name, utf8_string);
        let Some(title) = title.filter(|t| !t.trim().is_empty()) else {
            continue;
        };
        targets.push(CaptureTargetDescriptor {
            id: format!("{X11_WINDOW_TARGET_PREFIX}{wid}"),
            name: title,
            kind: CaptureTargetKind::Window,
            width: Some(u32::from(geom.width)),
            height: Some(u32::from(geom.height)),
        });
    }

    Ok(targets)
}

fn intern_atom(conn: &RustConnection, name: &[u8]) -> Option<u32> {
    conn.intern_atom(false, name)
        .ok()
        .and_then(|c| c.reply().ok())
        .map(|r| r.atom)
        .filter(|&a| a != 0)
}

fn read_window_title(
    conn: &RustConnection,
    wid: X11Window,
    net_wm_name: Option<u32>,
    utf8_string: Option<u32>,
) -> Option<String> {
    if let (Some(name_atom), Some(utf8_atom)) = (net_wm_name, utf8_string) {
        if let Ok(cookie) = conn.get_property(false, wid, name_atom, utf8_atom, 0, 256) {
            if let Ok(reply) = cookie.reply() {
                if !reply.value.is_empty() {
                    let s = String::from_utf8_lossy(&reply.value).trim().to_owned();
                    if !s.is_empty() {
                        return Some(s);
                    }
                }
            }
        }
    }
    if let Ok(cookie) = conn.get_property(false, wid, AtomEnum::WM_NAME, AtomEnum::STRING, 0, 256) {
        if let Ok(reply) = cookie.reply() {
            if !reply.value.is_empty() {
                let s = String::from_utf8_lossy(&reply.value).trim().to_owned();
                if !s.is_empty() {
                    return Some(s);
                }
            }
        }
    }
    None
}

/// Starts an independent X11 window or root-screen capture session using `x11rb`.
pub async fn start_x11_capture(
    req: ScreenCaptureRequest,
) -> Result<ScreenCaptureSession, MediaError> {
    let target_id = match &req.target {
        ScreenCaptureTarget::MonitorId(id) | ScreenCaptureTarget::WindowId(id) => {
            parse_x11_target_id(id).ok_or_else(|| {
                MediaError::SourceUnavailable(format!("invalid X11 capture target `{id}`"))
            })?
        }
        ScreenCaptureTarget::PortalPicker { .. } => X11TargetId::Monitor { screen_index: 0 },
    };

    let (frame_tx, frame_rx) = try_frame_channel(req.queue_capacity)?;
    let stop_flag = Arc::new(AtomicBool::new(false));
    let stop_flag_thread = Arc::clone(&stop_flag);
    let target_fps = req.target_fps.clamp(1, 240);
    let (ready_tx, ready_rx) =
        tokio::sync::oneshot::channel::<Result<ScreenCaptureMetadata, String>>();

    let join_handle = thread::Builder::new()
        .name("ratrix-x11-video".to_owned())
        .spawn(move || {
            run_x11_capture_loop(target_id, target_fps, frame_tx, stop_flag_thread, ready_tx);
        })
        .map_err(|err| MediaError::Backend(format!("failed spawning X11 capture thread: {err}")))?;

    let metadata = match ready_rx.await {
        Ok(Ok(meta)) => meta,
        Ok(Err(reason)) => {
            stop_flag.store(true, Ordering::Release);
            let _ = tokio::time::timeout(
                X11_STOP_TIMEOUT,
                tokio::task::spawn_blocking(move || {
                    let _ = join_handle.join();
                }),
            )
            .await;
            return Err(MediaError::SourceUnavailable(reason));
        }
        Err(_) => {
            stop_flag.store(true, Ordering::Release);
            let _ = tokio::time::timeout(
                X11_STOP_TIMEOUT,
                tokio::task::spawn_blocking(move || {
                    let _ = join_handle.join();
                }),
            )
            .await;
            return Err(MediaError::Backend(
                "X11 video capture thread exited during startup".to_owned(),
            ));
        }
    };

    Ok(ScreenCaptureSession::new(
        frame_rx,
        metadata,
        Box::new(X11SessionController {
            stop_flag,
            join_handle: Mutex::new(Some(join_handle)),
        }),
    ))
}

struct X11BufferPool {
    buffers: Arc<Mutex<Vec<Vec<u8>>>>,
    recycler: FrameBufferRecycler,
}

impl X11BufferPool {
    fn new() -> Self {
        let buffers = Arc::new(Mutex::new(Vec::with_capacity(X11_BUFFER_POOL_MAX_BUFFERS)));
        let pool_ref = Arc::clone(&buffers);
        let recycler = FrameBufferRecycler::new(move |mut buf: Vec<u8>| {
            if buf.capacity() == 0 || buf.capacity() > X11_BUFFER_POOL_MAX_BYTES {
                return;
            }
            buf.clear();
            let mut guard = pool_ref.lock().unwrap_or_else(|e| e.into_inner());
            if guard.len() < X11_BUFFER_POOL_MAX_BUFFERS {
                guard.push(buf);
            }
        });
        Self { buffers, recycler }
    }

    fn take(&self, required_bytes: usize) -> (Vec<u8>, FrameBufferRecycler) {
        let mut buf = self
            .buffers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .pop()
            .unwrap_or_default();
        buf.clear();
        if buf.capacity() < required_bytes {
            buf.reserve(required_bytes - buf.capacity());
        }
        (buf, self.recycler.clone())
    }
}

fn run_x11_capture_loop(
    target: X11TargetId,
    target_fps: u32,
    frame_tx: FrameSender<RawVideoFrame>,
    stop_flag: Arc<AtomicBool>,
    ready_tx: tokio::sync::oneshot::Sender<Result<ScreenCaptureMetadata, String>>,
) {
    let (conn, default_screen) = match RustConnection::connect(None) {
        Ok(c) => c,
        Err(err) => {
            let _ = ready_tx.send(Err(format!("X11 display connect failed: {err}")));
            return;
        }
    };

    let (drawable, source_kind) = match target {
        X11TargetId::Monitor { screen_index } => {
            let Some(screen) = conn
                .setup()
                .roots
                .get(screen_index)
                .or_else(|| conn.setup().roots.get(default_screen))
            else {
                let _ = ready_tx.send(Err(format!("X11 screen {screen_index} unavailable")));
                return;
            };
            (screen.root, CaptureTargetKind::Monitor)
        }
        X11TargetId::Window { window_id } => (window_id, CaptureTargetKind::Window),
    };

    let init_geom = match conn.get_geometry(drawable).map(|c| c.reply()) {
        Ok(Ok(g)) => g,
        Ok(Err(err)) => {
            let _ = ready_tx.send(Err(format!("X11 target geometry unavailable: {err}")));
            return;
        }
        Err(err) => {
            let _ = ready_tx.send(Err(format!("X11 geometry request failed: {err}")));
            return;
        }
    };

    let _ = ready_tx.send(Ok(ScreenCaptureMetadata {
        source_kind,
        width: Some(u32::from(init_geom.width)),
        height: Some(u32::from(init_geom.height)),
        restore_token: None,
    }));

    let pool = X11BufferPool::new();
    let mut fps_gate = CaptureFpsGate::new(target_fps);
    let interval = Duration::from_nanos(1_000_000_000 / u64::from(target_fps.clamp(1, 240)));
    let mut consecutive_fatal = 0u32;

    while !stop_flag.load(Ordering::Acquire) && !frame_tx.is_closed() {
        let loop_start = Instant::now();
        if !fps_gate.should_accept(loop_start) {
            thread::sleep(Duration::from_millis(2));
            continue;
        }

        // Check window map state when capturing a window so minimized/unmapped windows pause
        // frame emission gracefully instead of crashing (DualFrameCompositor keeps the last
        // frame active until the slot disconnects).
        if source_kind == CaptureTargetKind::Window {
            match conn.get_window_attributes(drawable) {
                Ok(cookie) => match cookie.reply() {
                    Ok(attrs) if attrs.map_state != MapState::VIEWABLE => {
                        consecutive_fatal = 0;
                        thread::sleep(interval.min(Duration::from_millis(50)));
                        continue;
                    }
                    Ok(_) => {}
                    Err(_) => {
                        consecutive_fatal += 1;
                        if consecutive_fatal >= 5 {
                            break;
                        }
                        thread::sleep(interval.min(Duration::from_millis(50)));
                        continue;
                    }
                },
                Err(_) => break,
            }
        }

        let geom = match conn.get_geometry(drawable).map(|c| c.reply()) {
            Ok(Ok(g)) => g,
            Ok(Err(_)) => {
                consecutive_fatal += 1;
                if consecutive_fatal >= 5 {
                    break;
                }
                thread::sleep(interval.min(Duration::from_millis(50)));
                continue;
            }
            Err(_) => break,
        };

        let w = geom.width;
        let h = geom.height;
        if w == 0 || h == 0 {
            thread::sleep(interval.min(Duration::from_millis(50)));
            continue;
        }

        match conn.get_image(ImageFormat::Z_PIXMAP, drawable, 0, 0, w, h, u32::MAX) {
            Ok(cookie) => match cookie.reply() {
                Ok(img) => {
                    consecutive_fatal = 0;
                    let width = u32::from(w);
                    let height = u32::from(h);
                    let needed = (width as usize) * (height as usize) * 4;
                    if img.data.len() >= needed {
                        let (mut buf, recycler) = pool.take(needed);
                        buf.extend_from_slice(&img.data[..needed]);
                        // Force opaque alpha for 24-bit X11 visuals where top byte may be 0.
                        for px in buf.as_chunks_mut::<4>().0 {
                            px[3] = 0xFF;
                        }
                        if let Ok(frame) = RawVideoFrame::new_with_recycler(
                            PixelFormat::Bgra,
                            width,
                            height,
                            [width * 4, 0, 0],
                            buf,
                            now_us(),
                            Some(recycler),
                        ) {
                            if frame_tx.send_drop_oldest(frame).is_err() {
                                break;
                            }
                        }
                    }
                }
                Err(_) => {
                    // BadMatch happens transiently when a window is minimized or partially offscreen;
                    // sleep briefly and retry without tearing down the capture session.
                    thread::sleep(interval.min(Duration::from_millis(50)));
                }
            },
            Err(_) => break,
        }

        let elapsed = loop_start.elapsed();
        if let Some(rem) = interval.checked_sub(elapsed) {
            thread::sleep(rem.min(Duration::from_millis(25)));
        }
    }
}

struct X11SessionController {
    stop_flag: Arc<AtomicBool>,
    join_handle: Mutex<Option<JoinHandle<()>>>,
}

impl SessionController for X11SessionController {
    fn signal_stop(&self) {
        self.stop_flag.store(true, Ordering::Release);
    }

    fn stop_blocking(&mut self) {
        self.signal_stop();
        if let Some(handle) = self
            .join_handle
            .lock()
            .ok()
            .and_then(|mut guard| guard.take())
        {
            let _ = handle.join();
        }
    }

    fn stop_async(&mut self) -> Pin<Box<dyn Future<Output = Result<(), MediaError>> + Send + '_>> {
        Box::pin(async move {
            self.signal_stop();
            let handle = self
                .join_handle
                .lock()
                .ok()
                .and_then(|mut guard| guard.take());
            if let Some(handle) = handle {
                let _ = tokio::time::timeout(
                    X11_STOP_TIMEOUT,
                    tokio::task::spawn_blocking(move || {
                        let _ = handle.join();
                    }),
                )
                .await;
            }
            Ok(())
        })
    }
}

impl Drop for X11SessionController {
    fn drop(&mut self) {
        self.signal_stop();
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

    #[test]
    fn parses_x11_monitor_and_window_target_ids() {
        assert_eq!(
            parse_x11_target_id("x11:monitor:0"),
            Some(X11TargetId::Monitor { screen_index: 0 })
        );
        assert_eq!(
            parse_x11_target_id("x11:window:4194305"),
            Some(X11TargetId::Window { window_id: 4194305 })
        );
        assert_eq!(parse_x11_target_id("x11:window:0"), None);
        assert_eq!(parse_x11_target_id("xdg-portal-picker"), None);
        assert!(is_x11_capture_target(&ScreenCaptureTarget::WindowId(
            "x11:window:12345".to_owned()
        )));
        assert!(!is_x11_capture_target(&ScreenCaptureTarget::default()));
    }
}
