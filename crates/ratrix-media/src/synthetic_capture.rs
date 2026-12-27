#![forbid(unsafe_code)]

//! Opt-in animated synthetic BGRA screen capture producer for automated performance runs.
//!
//! Never exposed in normal user UI or OS target discovery; invoked exclusively when
//! `RATRIX_PERF_CONTROL_FILE` dispatches `start_screenshare` with `"synthetic": true`.
//! Uses a precomputed stripe/gradient template and a bounded [`FrameBufferRecycler`] pool so
//! `1920x1080@60` frames produce genuine motion-estimation work for hardware/software encoders
//! with minimal CPU overhead and zero buffer/thread leaks on stop.

use std::{
    future::Future,
    pin::Pin,
    sync::{Arc, Condvar, Mutex},
    thread::JoinHandle,
    time::{Duration, Instant},
};

use crate::{
    channel::{frame_channel, DEFAULT_VIDEO_QUEUE_CAPACITY},
    error::{MediaError, MediaValidationError},
    frame::{FrameBufferRecycler, PixelFormat, RawVideoFrame, MAX_VIDEO_DIMENSION},
    traits::{CaptureTargetKind, ScreenCaptureMetadata, ScreenCaptureSession, SessionController},
};

/// Default synthetic capture width (`1080p`).
pub const DEFAULT_SYNTHETIC_WIDTH: u32 = 1920;

/// Default synthetic capture height (`1080p`).
pub const DEFAULT_SYNTHETIC_HEIGHT: u32 = 1080;

/// Default synthetic capture frame rate (`60 fps`).
pub const DEFAULT_SYNTHETIC_FPS: u32 = 60;

/// Maximum FPS accepted by the synthetic producer.
const MAX_SYNTHETIC_FPS: u32 = 240;

/// Horizontal scroll period in pixels for precomputed BGRA pattern templates.
const PATTERN_PERIOD: usize = 256;

/// Height in rows of the contrasting horizontal sweep bar.
const SWEEP_BAR_HEIGHT: usize = 32;

/// Maximum recycled frame buffers kept in the producer-local pool.
const SYNTHETIC_POOL_MAX_BUFFERS: usize = 4;

/// Configuration for [`SyntheticScreenCapture::start`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SyntheticCaptureConfig {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub queue_capacity: usize,
}

impl Default for SyntheticCaptureConfig {
    fn default() -> Self {
        Self {
            width: DEFAULT_SYNTHETIC_WIDTH,
            height: DEFAULT_SYNTHETIC_HEIGHT,
            fps: DEFAULT_SYNTHETIC_FPS,
            queue_capacity: DEFAULT_VIDEO_QUEUE_CAPACITY,
        }
    }
}

impl SyntheticCaptureConfig {
    /// Validates dimensions and frame rate before spawning the producer thread.
    pub fn validate(&self) -> Result<(), MediaError> {
        if self.width == 0 || self.height == 0 {
            return Err(MediaError::Validation(
                MediaValidationError::ZeroDimensions {
                    width: self.width,
                    height: self.height,
                },
            ));
        }
        if self.width > MAX_VIDEO_DIMENSION || self.height > MAX_VIDEO_DIMENSION {
            return Err(MediaError::Validation(
                MediaValidationError::DimensionsExceedLimit {
                    width: self.width,
                    height: self.height,
                    max: MAX_VIDEO_DIMENSION,
                },
            ));
        }
        if self.fps == 0 || self.fps > MAX_SYNTHETIC_FPS {
            return Err(MediaError::Backend(format!(
                "synthetic capture fps must be within 1..={MAX_SYNTHETIC_FPS}, got {}",
                self.fps
            )));
        }
        let stride = self
            .width
            .checked_mul(4)
            .ok_or(MediaError::Validation(MediaValidationError::LayoutOverflow))?;
        let _ = RawVideoFrame::validate_layout(
            PixelFormat::Bgra,
            self.width,
            self.height,
            [stride, 0, 0],
        )?;
        Ok(())
    }
}

struct SyntheticCaptureController {
    stop_signal: Arc<(Mutex<bool>, Condvar)>,
    worker: Option<JoinHandle<()>>,
}

impl SyntheticCaptureController {
    fn mark_stopped(&self) {
        let (lock, cvar) = &*self.stop_signal;
        let mut stopped = lock.lock().unwrap_or_else(|e| e.into_inner());
        if !*stopped {
            *stopped = true;
            cvar.notify_all();
        }
    }
}

impl SessionController for SyntheticCaptureController {
    fn signal_stop(&self) {
        self.mark_stopped();
    }

    fn stop_blocking(&mut self) {
        self.mark_stopped();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }

    fn stop_async(&mut self) -> Pin<Box<dyn Future<Output = Result<(), MediaError>> + Send + '_>> {
        Box::pin(async move {
            self.mark_stopped();
            if let Some(worker) = self.worker.take() {
                let _ = tokio::task::spawn_blocking(move || {
                    let _ = worker.join();
                })
                .await;
            }
            Ok(())
        })
    }
}

/// Opt-in real-time animated BGRA frame producer feeding directly into `ratrix-screen-encode`.
#[derive(Debug, Default, Clone, Copy)]
pub struct SyntheticScreenCapture;

impl SyntheticScreenCapture {
    /// Starts a dedicated `ratrix-synth-capture` OS thread emitting animated BGRA frames.
    pub fn start(config: SyntheticCaptureConfig) -> Result<ScreenCaptureSession, MediaError> {
        config.validate()?;

        let width = config.width;
        let height = config.height;
        let fps = config.fps;
        let queue_capacity = config.queue_capacity.max(1);
        let stride = width
            .checked_mul(4)
            .ok_or(MediaError::Validation(MediaValidationError::LayoutOverflow))?;
        let frame_bytes = (stride as usize)
            .checked_mul(height as usize)
            .ok_or(MediaError::Validation(MediaValidationError::LayoutOverflow))?;

        let (tx, rx) = frame_channel::<RawVideoFrame>(queue_capacity);
        let stop_signal = Arc::new((Mutex::new(false), Condvar::new()));
        let worker_stop = Arc::clone(&stop_signal);

        let worker = std::thread::Builder::new()
            .name("ratrix-synth-capture".into())
            .spawn(move || {
                run_synthetic_capture_loop(width, height, stride, frame_bytes, fps, tx, worker_stop)
            })
            .map_err(|err| {
                MediaError::Backend(format!(
                    "failed spawning ratrix-synth-capture thread: {err}"
                ))
            })?;

        let metadata = ScreenCaptureMetadata {
            source_kind: CaptureTargetKind::Monitor,
            width: Some(width),
            height: Some(height),
            restore_token: None,
        };

        Ok(ScreenCaptureSession::new(
            rx,
            metadata,
            Box::new(SyntheticCaptureController {
                stop_signal,
                worker: Some(worker),
            }),
        ))
    }
}

fn run_synthetic_capture_loop(
    width: u32,
    height: u32,
    stride: u32,
    frame_bytes: usize,
    fps: u32,
    tx: crate::channel::FrameSender<RawVideoFrame>,
    stop_signal: Arc<(Mutex<bool>, Condvar)>,
) {
    let w = width as usize;
    let h = height as usize;
    let (diag_template, bar_template) = build_pattern_templates(w);

    let pool: Arc<Mutex<Vec<Vec<u8>>>> =
        Arc::new(Mutex::new(Vec::with_capacity(SYNTHETIC_POOL_MAX_BUFFERS)));
    let pool_for_recycler = Arc::clone(&pool);
    let recycler = FrameBufferRecycler::new(move |mut buf: Vec<u8>| {
        if buf.capacity() < frame_bytes || buf.capacity() > frame_bytes.saturating_mul(2) {
            return;
        }
        buf.clear();
        let mut guard = pool_for_recycler.lock().unwrap_or_else(|e| e.into_inner());
        if guard.len() < SYNTHETIC_POOL_MAX_BUFFERS {
            guard.push(buf);
        }
    });

    let frame_interval = Duration::from_nanos(1_000_000_000 / u64::from(fps));
    let started = Instant::now();
    let mut next_deadline = started;
    let mut frame_index: u64 = 0;
    let mut last_ts_us: u64 = 0;

    let (lock, cvar) = &*stop_signal;
    loop {
        {
            let mut stopped = lock.lock().unwrap_or_else(|e| e.into_inner());
            loop {
                if *stopped {
                    pool.lock().unwrap_or_else(|e| e.into_inner()).clear();
                    return;
                }
                let now = Instant::now();
                if now >= next_deadline {
                    break;
                }
                let wait = next_deadline.saturating_duration_since(now);
                let (next_guard, _) = cvar
                    .wait_timeout(stopped, wait)
                    .unwrap_or_else(|e| e.into_inner());
                stopped = next_guard;
            }
        }

        let mut buf = pool
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .pop()
            .unwrap_or_else(|| Vec::with_capacity(frame_bytes));
        buf.resize(frame_bytes, 0);

        render_synthetic_bgra_frame(&mut buf, w, h, frame_index, &diag_template, &bar_template);

        let elapsed_us = u64::try_from(started.elapsed().as_micros()).unwrap_or(u64::MAX);
        let ts_us = if frame_index == 0 {
            elapsed_us
        } else {
            elapsed_us.max(last_ts_us.saturating_add(1))
        };
        last_ts_us = ts_us;

        match RawVideoFrame::new_with_recycler(
            PixelFormat::Bgra,
            width,
            height,
            [stride, 0, 0],
            buf,
            ts_us,
            Some(recycler.clone()),
        ) {
            Ok(frame) => {
                if tx.send_drop_oldest(frame).is_err() {
                    break;
                }
            }
            Err(err) => {
                tracing::warn!(%err, "Synthetic capture failed frame validation");
                break;
            }
        }

        frame_index = frame_index.wrapping_add(1);
        let now = Instant::now();
        let candidate = next_deadline + frame_interval;
        next_deadline = if now > candidate + frame_interval {
            now + frame_interval
        } else {
            candidate
        };
    }

    pool.lock().unwrap_or_else(|e| e.into_inner()).clear();
}

/// Width in pixels of each smooth diagonal color band (chosen wide enough to avoid preview moiré).
const DIAGONAL_BAND_WIDTH: usize = 32;

/// Width in pixels of each contrasting block inside the sweeping horizontal bar.
const SWEEP_BAR_BLOCK_WIDTH: usize = 64;

/// Precomputes two `(width + PATTERN_PERIOD)` BGRA row templates used to assemble animated frames
/// via fast row `memcpy` slices.
///
/// Uses wide 32 px diagonal color bands with smooth inter-band blending and wide 64 px sweep-bar
/// segments so downscaled local/remote previews stay clean without aliasing/moiré while preserving
/// continuous full-frame motion for realistic encoder load.
fn build_pattern_templates(width: usize) -> (Vec<u8>, Vec<u8>) {
    // 8 balanced, mid-contrast RGB stops (one per 32 px band across the 256 px period).
    const BAND_PALETTE: [(u8, u8, u8); 8] = [
        (36, 68, 112),
        (48, 116, 138),
        (58, 148, 108),
        (132, 148, 66),
        (172, 112, 56),
        (156, 64, 78),
        (114, 62, 132),
        (62, 74, 136),
    ];

    let total_px = width + PATTERN_PERIOD;
    let mut diag_template = vec![0u8; total_px * 4];
    let mut bar_template = vec![0u8; total_px * 4];

    for x in 0..total_px {
        let off = x * 4;
        let phase = x % PATTERN_PERIOD;
        let band = (phase / DIAGONAL_BAND_WIDTH) % BAND_PALETTE.len();
        let next_band = (band + 1) % BAND_PALETTE.len();
        let in_band = phase % DIAGONAL_BAND_WIDTH;

        let (r0, g0, b0) = BAND_PALETTE[band];
        let (r1, g1, b1) = BAND_PALETTE[next_band];

        // Smooth 4 px blend across band edges to eliminate sharp high-frequency aliasing.
        let blend_start = DIAGONAL_BAND_WIDTH - 4;
        let (r, g, b) = if in_band >= blend_start {
            let t = (in_band - blend_start + 1) as u16;
            let inv = 5 - t;
            (
                ((u16::from(r0) * inv + u16::from(r1) * t) / 5) as u8,
                ((u16::from(g0) * inv + u16::from(g1) * t) / 5) as u8,
                ((u16::from(b0) * inv + u16::from(b1) * t) / 5) as u8,
            )
        } else {
            // Subtle within-band shading so encoder motion estimation sees rich gradients.
            let delta = ((in_band as i16) - (DIAGONAL_BAND_WIDTH as i16 / 2)) / 2;
            (
                (i16::from(r0) + delta).clamp(0, 255) as u8,
                (i16::from(g0) + delta).clamp(0, 255) as u8,
                (i16::from(b0) + delta).clamp(0, 255) as u8,
            )
        };

        diag_template[off] = b;
        diag_template[off + 1] = g;
        diag_template[off + 2] = r;
        diag_template[off + 3] = 0xFF;

        let block_hi = (x / SWEEP_BAR_BLOCK_WIDTH).is_multiple_of(2);
        bar_template[off] = if block_hi { 224 } else { 32 };
        bar_template[off + 1] = if block_hi { 216 } else { 44 };
        bar_template[off + 2] = if block_hi { 208 } else { 56 };
        bar_template[off + 3] = 0xFF;
    }

    (diag_template, bar_template)
}

/// Fills a tightly packed `width x height` BGRA buffer with moving wide diagonal color bands
/// plus a contrasting sweeping horizontal bar so video encoders perform real motion estimation
/// without introducing high-frequency preview moiré.
fn render_synthetic_bgra_frame(
    buf: &mut [u8],
    width: usize,
    height: usize,
    frame_index: u64,
    diag_template: &[u8],
    bar_template: &[u8],
) {
    let row_bytes = width * 4;
    let x_shift = ((frame_index.wrapping_mul(4)) as usize) % PATTERN_PERIOD;
    let bar_shift = ((frame_index.wrapping_mul(6)) as usize) % PATTERN_PERIOD;
    let bar_top = ((frame_index.wrapping_mul(6)) as usize) % height.max(1);
    let bar_height = SWEEP_BAR_HEIGHT.min(height);

    for y in 0..height {
        let dst_start = y * row_bytes;
        let dst_row = &mut buf[dst_start..dst_start + row_bytes];
        let in_bar = (y.wrapping_sub(bar_top) % height) < bar_height;
        if in_bar {
            let src_start = bar_shift * 4;
            dst_row.copy_from_slice(&bar_template[src_start..src_start + row_bytes]);
        } else {
            // 1:1 diagonal slope keeps 32 px horizontal bands wide (~23 px perpendicular)
            // when downscaled into local/remote preview viewports.
            let shift = (x_shift + y) % PATTERN_PERIOD;
            let src_start = shift * 4;
            dst_row.copy_from_slice(&diag_template[src_start..src_start + row_bytes]);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn synthetic_config_defaults_to_1080p60_and_rejects_invalid_values() {
        let default = SyntheticCaptureConfig::default();
        assert_eq!(default.width, 1920);
        assert_eq!(default.height, 1080);
        assert_eq!(default.fps, 60);
        assert!(default.validate().is_ok());

        assert!(SyntheticCaptureConfig {
            width: 0,
            ..default
        }
        .validate()
        .is_err());
        assert!(SyntheticCaptureConfig {
            height: 0,
            ..default
        }
        .validate()
        .is_err());
        assert!(SyntheticCaptureConfig { fps: 0, ..default }
            .validate()
            .is_err());
        assert!(SyntheticCaptureConfig {
            fps: MAX_SYNTHETIC_FPS + 1,
            ..default
        }
        .validate()
        .is_err());
        assert!(SyntheticCaptureConfig {
            width: MAX_VIDEO_DIMENSION + 1,
            ..default
        }
        .validate()
        .is_err());
    }

    #[tokio::test]
    async fn synthetic_capture_emits_exact_dimensions_non_static_frames_and_stops_cleanly() {
        let cfg = SyntheticCaptureConfig {
            width: 320,
            height: 180,
            fps: 60,
            queue_capacity: 4,
        };
        let mut session = SyntheticScreenCapture::start(cfg).expect("start synthetic capture");
        assert_eq!(session.metadata().width, Some(320));
        assert_eq!(session.metadata().height, Some(180));

        let rx = session.take_receiver().expect("video receiver present");
        let f0 = tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .expect("first frame within timeout")
            .expect("first frame present");
        let f1 = tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .expect("second frame within timeout")
            .expect("second frame present");
        let f2 = tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .expect("third frame within timeout")
            .expect("third frame present");

        for f in [&f0, &f1, &f2] {
            assert_eq!(f.format(), PixelFormat::Bgra);
            assert_eq!(f.width(), 320);
            assert_eq!(f.height(), 180);
            assert_eq!(f.strides(), [320 * 4, 0, 0]);
            assert_eq!(f.as_bytes().len(), 320 * 180 * 4);
            assert_eq!(f.as_bytes()[3], 0xFF, "alpha channel must be opaque");
        }
        assert!(f1.timestamp_us() > f0.timestamp_us());
        assert!(f2.timestamp_us() > f1.timestamp_us());
        assert_ne!(
            f0.as_bytes(),
            f1.as_bytes(),
            "consecutive frames must animate (non-static)"
        );
        assert_ne!(
            f1.as_bytes(),
            f2.as_bytes(),
            "subsequent frames must continue animating"
        );

        let stop_started = Instant::now();
        session.stop().await.expect("clean async stop");
        assert!(
            stop_started.elapsed() < Duration::from_secs(1),
            "stop must wake and join producer promptly"
        );
        // Drain any already-queued frame and confirm channel closes cleanly.
        while rx.try_recv().is_ok() {}
        assert!(
            tokio::time::timeout(Duration::from_millis(250), rx.recv())
                .await
                .expect("closed channel returns immediately")
                .is_none(),
            "receiver must observe EOF once stopped"
        );
        // Stop is idempotent.
        session.stop().await.expect("idempotent stop");
    }

    #[tokio::test]
    async fn synthetic_capture_supports_full_1080p60_and_varies_pixels() {
        let mut session =
            SyntheticScreenCapture::start(SyntheticCaptureConfig::default()).expect("start 1080p");
        let rx = session.take_receiver().expect("receiver");

        let f0 = tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .expect("first 1080p frame")
            .expect("frame 0");
        let f1 = tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .expect("second 1080p frame")
            .expect("frame 1");

        assert_eq!(f0.width(), 1920);
        assert_eq!(f0.height(), 1080);
        assert_eq!(f0.strides(), [1920 * 4, 0, 0]);
        assert_eq!(f0.as_bytes().len(), 1920 * 1080 * 4);
        assert_ne!(f0.as_bytes(), f1.as_bytes());

        drop(f0);
        drop(f1);
        session.stop().await.expect("stop 1080p cleanly");
    }
}
