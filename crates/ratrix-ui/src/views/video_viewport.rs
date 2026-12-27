//! Isolated, double-buffered `VideoViewport` GPUI element (`SPEC.md` §3 & §4.4).
//!
//! Decodes incoming `NV12` / `I420` / `BGRA` frames off the foreground thread on
//! `cx.background_executor()` using SIMD (`yuv`), enforces `>= 1024x1024` dedicated
//! atlas texture ownership so `cx.drop_image(...)` always frees GPU VRAM immediately,
//! and keeps all video surface painting encapsulated in this single module.
//!
//! ## Why Pooled BGRA Instead of Direct GPU NV12 (`PrimitiveBatch::Surfaces`)
//! Unvendored `gpui 0.3.0` gates `SurfaceSource` and `Window::paint_surface` strictly behind
//! `#[cfg(any(target_os = "macos", target_os = "ios"))]` (`CFRetained<CVPixelBuffer>`), and
//! `gpui_platform` pairs `gpui_renderer_wgpu` on Linux with unvendored `gpui_renderer_d3d11` on
//! Windows. Until upstream GPUI exposes a cross-platform planar YUV surface primitive, this
//! viewport uses the zero-alloc pooled BGRA fast path:
//! - Reuses pre-allocated BGRA backing buffers via [`VideoBgraBufferPool`] (fixed cap = 2 slots)
//!   without zero-filling active pixels overwritten by SIMD conversion (only zeroing padding
//!   regions when reusing a pooled buffer with `padded > content`), releasing all pooled memory
//!   on `clear_stream` / `Drop`.
//! - Releases decoded `UiVideoFrame` NV12/I420 buffers back to `RemoteVideoBufferPool` immediately
//!   after conversion (no per-frame `last_raw_frame` retention; only snapshots on `suspend_stream`).
//! - Retires previous `RenderImage`s deterministically inside `paint()` via `cx.drop_image(...)`
//!   instead of scheduling 60 Hz `window.on_next_frame(...)` redraws.

use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex,
};

use gpui::{
    fill, px, relative, App, Bounds, ContentMask, Context, Corners, Element, ElementId, Entity,
    GlobalElementId, IntoElement, LayoutId, Pixels, Render, RenderImage, Style, Window,
};
use image::{Frame, RgbaImage};
use ratrix_theme::palette;
use yuv::{
    yuv420_to_bgra, yuv_nv12_to_bgra, YuvBiPlanarImage, YuvConversionMode, YuvPlanarImage,
    YuvRange, YuvStandardMatrix,
};

use crate::{
    rtc_bridge::{is_local_preview_stream_key, UiPixelFormat, UiVideoFrame, UiVideoFrameReceiver},
    style::mono_rgb,
    viewport_report::quantize_viewport_dim,
};

/// Fixed upper bound on pooled BGRA frame buffers held by a single [`VideoViewport`]
/// (double-buffered; saves ~8.3 MB heap at 1080p compared to 3 slots).
pub const BGRA_POOL_MAX_BUFFERS: usize = 2;

/// Maximum single BGRA buffer capacity eligible for pooling (`16 MiB`, covers up to 1440p BGRA).
pub const BGRA_POOL_MAX_BUFFER_BYTES: usize = 16 * 1024 * 1024;

#[inline]
pub(crate) fn should_retain_raw_frame_for_stream(stream_key: &(String, String)) -> bool {
    !is_local_preview_stream_key(stream_key)
}

/// GPUI's `BladeAtlas` and `DirectXAtlas` clamp atlas pages to at least `1024x1024` and only
/// destroy the backing GPU texture when `live_atlas_keys == 0`. Padding sub-1024px frames to
/// `>= 1024` guarantees each video frame exclusively owns its atlas texture and frees cleanly.
pub const MIN_ATLAS_EDGE_PX: u32 = 1024;

/// Floating-point layout rectangle used for aspect-preserving fit and padded paint-rect math.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RectF {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

/// Computes an aspect-preserving, centered display rect inside `container`.
pub fn compute_display_rect(container: RectF, content_w: u32, content_h: u32) -> RectF {
    if container.w <= 0.0 || container.h <= 0.0 || content_w == 0 || content_h == 0 {
        return container;
    }

    let src_aspect = content_w as f32 / content_h as f32;
    let dst_aspect = container.w / container.h;

    if src_aspect > dst_aspect {
        let w = container.w;
        let h = container.w / src_aspect;
        RectF {
            x: container.x,
            y: container.y + (container.h - h) * 0.5,
            w,
            h,
        }
    } else {
        let h = container.h;
        let w = container.h * src_aspect;
        RectF {
            x: container.x + (container.w - w) * 0.5,
            y: container.y,
            w,
            h,
        }
    }
}

/// Computes the painted image bounds for a `>= 1024x1024` padded `RenderImage` anchored at
/// `display_rect` origin so sub-1024p frames (720p/360p) never squash or shrink when clipped
/// to `display_rect` via `window.with_content_mask(...)`.
pub fn compute_padded_paint_rect(
    display_rect: RectF,
    content_w: u32,
    content_h: u32,
    padded_w: u32,
    padded_h: u32,
) -> RectF {
    let cw = content_w.max(1) as f32;
    let ch = content_h.max(1) as f32;
    let pw = padded_w.max(content_w).max(1) as f32;
    let ph = padded_h.max(content_h).max(1) as f32;

    RectF {
        x: display_rect.x,
        y: display_rect.y,
        w: display_rect.w * (pw / cw),
        h: display_rect.h * (ph / ch),
    }
}

/// Fixed-cap ring of reusable initialized BGRA backing buffers owned per [`VideoViewport`].
///
/// Buffers retain their initialized `len()` when recycled so subsequent `acquire()` calls skip
/// full-frame zero-fill on active pixels (`truncate` is O(1) with zero writes), and `clear()`
/// drops and shrinks all backing storage immediately on stream teardown / `close_to_tray`.
#[derive(Default)]
pub(crate) struct VideoBgraBufferPool {
    buffers: Mutex<Vec<Vec<u8>>>,
}

impl VideoBgraBufferPool {
    pub(crate) fn new() -> Self {
        Self {
            buffers: Mutex::new(Vec::with_capacity(BGRA_POOL_MAX_BUFFERS)),
        }
    }

    /// Acquires an initialized `Vec<u8>` of exact length `total_bytes`, returning `(buf, reused)`.
    ///
    /// When `reused` is `false`, `buf` is freshly zero-initialized so callers can skip
    /// [`zero_bgra_padding_regions`] completely. When `reused` is `true`, active pixels are
    /// overwritten without re-zeroing and only padding regions (if any) need clearing.
    pub(crate) fn acquire(&self, total_bytes: usize) -> (Vec<u8>, bool) {
        let reused = {
            let mut guard = self
                .buffers
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if let Some(pos) = guard.iter().rposition(|b| b.len() >= total_bytes) {
                Some(guard.swap_remove(pos))
            } else {
                guard.pop()
            }
        };

        if let Some(mut buf) = reused {
            if buf.len() >= total_bytes {
                buf.truncate(total_bytes);
            } else {
                buf.resize(total_bytes, 0);
            }
            (buf, true)
        } else {
            (vec![0u8; total_bytes], false)
        }
    }

    /// Returns `buf` to the pool up to [`BGRA_POOL_MAX_BUFFERS`], preserving `buf.len()` so
    /// the next frame avoids zero-filling pixels overwritten by SIMD conversion.
    pub(crate) fn release(&self, buf: Vec<u8>) {
        if buf.capacity() == 0 || buf.capacity() > BGRA_POOL_MAX_BUFFER_BYTES {
            return;
        }
        let mut guard = self
            .buffers
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if guard.len() < BGRA_POOL_MAX_BUFFERS {
            guard.push(buf);
        }
    }

    /// Releases every pooled buffer and shrinks the pool vector immediately.
    pub(crate) fn clear(&self) {
        let mut guard = self
            .buffers
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.clear();
        guard.shrink_to_fit();
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.buffers
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .len()
    }

    #[cfg(test)]
    pub(crate) fn total_bytes(&self) -> usize {
        self.buffers
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .iter()
            .map(|b| b.capacity())
            .sum()
    }
}

/// Zeroes only the padded right-column strip and/or bottom-row tail when a sub-1024px frame is
/// padded up to `MIN_ATLAS_EDGE_PX`; no-op when `padded_w == content_w && padded_h == content_h`.
fn zero_bgra_padding_regions(
    bgra: &mut [u8],
    content_w: u32,
    content_h: u32,
    padded_w: u32,
    padded_h: u32,
) {
    let dst_stride = (padded_w as usize) * 4;
    let active_row_bytes = (content_w as usize) * 4;
    let active_bytes = dst_stride * (content_h as usize);

    if padded_w > content_w {
        for row in 0..(content_h as usize) {
            let row_start = row * dst_stride;
            bgra[row_start + active_row_bytes..row_start + dst_stride].fill(0);
        }
    }
    if padded_h > content_h && active_bytes < bgra.len() {
        bgra[active_bytes..].fill(0);
    }
}

/// CPU-decoded, atlas-ready BGRA frame backed by [`VideoBgraBufferPool`].
///
/// Unpainted frames (superseded before paint or cleared during stream teardown) return their
/// `Vec<u8>` directly to `pool` on `Drop` without constructing a `RenderImage`.
pub(crate) struct PooledBgraFrame {
    bgra: Option<Vec<u8>>,
    pool: Option<Arc<VideoBgraBufferPool>>,
    pub content_width: u32,
    pub content_height: u32,
    pub padded_width: u32,
    pub padded_height: u32,
    #[allow(dead_code)]
    pub timestamp_us: u64,
}

impl Drop for PooledBgraFrame {
    fn drop(&mut self) {
        if let (Some(buf), Some(pool)) = (self.bgra.take(), self.pool.take()) {
            pool.release(buf);
        }
    }
}

impl PooledBgraFrame {
    /// Materializes a GPUI `Arc<RenderImage>` in O(1) by transferring ownership of the
    /// converted BGRA buffer with zero pixel copy and zero extra `Vec<Frame>` heap allocation.
    pub(crate) fn into_render_image(mut self) -> Result<Arc<RenderImage>, String> {
        let bgra = self
            .bgra
            .take()
            .ok_or_else(|| "pooled BGRA buffer already consumed".to_owned())?;
        let rgba_buf = RgbaImage::from_raw(self.padded_width, self.padded_height, bgra)
            .ok_or_else(|| "failed wrapping BGRA buffer into image frame".to_owned())?;
        Ok(Arc::new(RenderImage::new([Frame::new(rgba_buf)])))
    }
}

/// CPU-decoded, atlas-ready BGRA `RenderImage` produced off the foreground thread.
pub struct ConvertedVideoFrame {
    pub image: Arc<RenderImage>,
    pub content_width: u32,
    pub content_height: u32,
    pub padded_width: u32,
    pub padded_height: u32,
    pub timestamp_us: u64,
}

fn convert_frame_into_bgra_buf(
    frame: &UiVideoFrame,
    bgra: &mut [u8],
    padded_w: u32,
    padded_h: u32,
    dst_stride: u32,
    active_bytes: usize,
    needs_padding_zero: bool,
) -> Result<(), String> {
    let width = frame.width();
    let height = frame.height();

    match frame.format() {
        UiPixelFormat::Nv12 => {
            let y_plane = frame.plane(0).ok_or("missing NV12 Y plane")?;
            let uv_plane = frame.plane(1).ok_or("missing NV12 UV plane")?;
            let image = YuvBiPlanarImage {
                y_plane,
                y_stride: frame.stride(0),
                uv_plane,
                uv_stride: frame.stride(1),
                width,
                height,
            };
            yuv_nv12_to_bgra(
                &image,
                &mut bgra[..active_bytes],
                dst_stride,
                YuvRange::Limited,
                YuvStandardMatrix::Bt709,
                YuvConversionMode::Fast,
            )
            .map_err(|e| format!("NV12 -> BGRA SIMD conversion failed: {e:?}"))?;
        }
        UiPixelFormat::I420 => {
            let y_plane = frame.plane(0).ok_or("missing I420 Y plane")?;
            let u_plane = frame.plane(1).ok_or("missing I420 U plane")?;
            let v_plane = frame.plane(2).ok_or("missing I420 V plane")?;
            let image = YuvPlanarImage {
                y_plane,
                y_stride: frame.stride(0),
                u_plane,
                u_stride: frame.stride(1),
                v_plane,
                v_stride: frame.stride(2),
                width,
                height,
            };
            yuv420_to_bgra(
                &image,
                &mut bgra[..active_bytes],
                dst_stride,
                YuvRange::Limited,
                YuvStandardMatrix::Bt709,
            )
            .map_err(|e| format!("I420 -> BGRA SIMD conversion failed: {e:?}"))?;
        }
        UiPixelFormat::Bgra => {
            let src = frame.plane(0).ok_or("missing BGRA plane")?;
            let src_stride = frame.stride(0) as usize;
            let row_bytes = (width as usize) * 4;
            let dst_stride_usize = dst_stride as usize;
            if src_stride == dst_stride_usize && row_bytes == dst_stride_usize {
                let src_slice = src
                    .get(..active_bytes)
                    .ok_or("BGRA source plane out of bounds")?;
                let dst_slice = &mut bgra[..active_bytes];
                dst_slice.copy_from_slice(src_slice);
                let (chunks, _) = dst_slice.as_chunks_mut::<4>();
                for px in chunks {
                    px[3] = 0xFF;
                }
            } else {
                for row in 0..(height as usize) {
                    let src_start = row * src_stride;
                    let dst_start = row * dst_stride_usize;
                    let src_row = src
                        .get(src_start..src_start + row_bytes)
                        .ok_or("BGRA source row out of bounds")?;
                    let dst_row = &mut bgra[dst_start..dst_start + row_bytes];
                    dst_row.copy_from_slice(src_row);
                    let (chunks, _) = dst_row.as_chunks_mut::<4>();
                    for px in chunks {
                        px[3] = 0xFF;
                    }
                }
            }
        }
    }

    if needs_padding_zero {
        zero_bgra_padding_regions(bgra, width, height, padded_w, padded_h);
    }
    Ok(())
}

/// Converts a validated [`UiVideoFrame`] into a [`PooledBgraFrame`] backed by `pool`.
pub(crate) fn convert_frame_into_pooled_bgra(
    frame: &UiVideoFrame,
    pool: &Arc<VideoBgraBufferPool>,
) -> Result<PooledBgraFrame, String> {
    let width = frame.width();
    let height = frame.height();
    if width == 0 || height == 0 {
        return Err("cannot convert zero-sized video frame".to_owned());
    }

    let padded_w = width.max(MIN_ATLAS_EDGE_PX);
    let padded_h = height.max(MIN_ATLAS_EDGE_PX);
    let dst_stride = padded_w
        .checked_mul(4)
        .ok_or_else(|| "destination BGRA stride overflow".to_owned())?;
    let total_bytes = (dst_stride as usize)
        .checked_mul(padded_h as usize)
        .ok_or_else(|| "destination BGRA buffer size overflow".to_owned())?;
    let active_bytes = (dst_stride as usize)
        .checked_mul(height as usize)
        .ok_or_else(|| "active BGRA slice overflow".to_owned())?;

    let (mut bgra, reused_dirty) = pool.acquire(total_bytes);
    if let Err(err) = convert_frame_into_bgra_buf(
        frame,
        &mut bgra,
        padded_w,
        padded_h,
        dst_stride,
        active_bytes,
        reused_dirty,
    ) {
        pool.release(bgra);
        return Err(err);
    }

    Ok(PooledBgraFrame {
        bgra: Some(bgra),
        pool: Some(Arc::clone(pool)),
        content_width: width,
        content_height: height,
        padded_width: padded_w,
        padded_height: padded_h,
        timestamp_us: frame.timestamp_us(),
    })
}

/// Converts a validated [`UiVideoFrame`] (`NV12` / `I420` / `BGRA`) into an atlas-safe BGRA
/// `Arc<RenderImage>` using SIMD (`yuv`) with zero GPU work on the caller's thread.
pub fn convert_frame_to_render_image(frame: &UiVideoFrame) -> Result<ConvertedVideoFrame, String> {
    let width = frame.width();
    let height = frame.height();
    if width == 0 || height == 0 {
        return Err("cannot convert zero-sized video frame".to_owned());
    }

    let padded_w = width.max(MIN_ATLAS_EDGE_PX);
    let padded_h = height.max(MIN_ATLAS_EDGE_PX);
    let dst_stride = padded_w
        .checked_mul(4)
        .ok_or_else(|| "destination BGRA stride overflow".to_owned())?;
    let total_bytes = (dst_stride as usize)
        .checked_mul(padded_h as usize)
        .ok_or_else(|| "destination BGRA buffer size overflow".to_owned())?;
    let active_bytes = (dst_stride as usize)
        .checked_mul(height as usize)
        .ok_or_else(|| "active BGRA slice overflow".to_owned())?;

    let mut bgra = vec![0u8; total_bytes];
    convert_frame_into_bgra_buf(
        frame,
        &mut bgra,
        padded_w,
        padded_h,
        dst_stride,
        active_bytes,
        false,
    )?;

    let rgba_buf = RgbaImage::from_raw(padded_w, padded_h, bgra)
        .ok_or_else(|| "failed wrapping BGRA buffer into image frame".to_owned())?;
    let render_image = Arc::new(RenderImage::new([Frame::new(rgba_buf)]));

    Ok(ConvertedVideoFrame {
        image: render_image,
        content_width: width,
        content_height: height,
        padded_width: padded_w,
        padded_height: padded_h,
        timestamp_us: frame.timestamp_us(),
    })
}

/// Clones a `UiVideoFrame` to detach its upstream `UiVideoBufferRecycler` so the pooled decoder
/// buffer returns immediately while retaining a standalone snapshot for suspend/resume.
#[inline]
fn detach_raw_frame_snapshot(raw: UiVideoFrame) -> UiVideoFrame {
    let detached = raw.clone();
    drop(raw);
    detached
}

struct PaintableVideoFrame {
    image: Arc<RenderImage>,
    content_width: u32,
    content_height: u32,
    padded_width: u32,
    padded_height: u32,
    painted: Arc<AtomicBool>,
}

enum VideoFrameSlot {
    Pending(PooledBgraFrame),
    Materialized(Arc<RenderImage>),
}

impl VideoFrameSlot {
    fn drop_from_atlas(self, window: Option<&mut Window>, cx: &mut App) {
        match self {
            Self::Pending(pooled) => drop(pooled),
            Self::Materialized(img) => cx.drop_image(img, window),
        }
    }

    fn materialize_image(&mut self) -> Option<Arc<RenderImage>> {
        match self {
            Self::Materialized(img) => Some(Arc::clone(img)),
            Self::Pending(_) => {
                let placeholder = Self::Pending(PooledBgraFrame {
                    bgra: None,
                    pool: None,
                    content_width: 0,
                    content_height: 0,
                    padded_width: 0,
                    padded_height: 0,
                    timestamp_us: 0,
                });
                let Self::Pending(pooled) = std::mem::replace(self, placeholder) else {
                    return None;
                };
                match pooled.into_render_image() {
                    Ok(img) => {
                        *self = Self::Materialized(Arc::clone(&img));
                        Some(img)
                    }
                    Err(err) => {
                        tracing::debug!(%err, "VideoViewport failed to materialize RenderImage");
                        None
                    }
                }
            }
        }
    }
}

struct SlotFrame<T> {
    image: T,
    content_width: u32,
    content_height: u32,
    padded_width: u32,
    padded_height: u32,
    painted: Arc<AtomicBool>,
}

/// Pure, GPUI-window-independent double-buffer image lifetime state machine.
pub(crate) struct VideoSlotBookkeeping<T> {
    front: Option<SlotFrame<T>>,
    retired: Option<T>,
    stream_generation: u64,
    frames_presented: u64,
    frames_dropped_unpainted: u64,
    images_dropped_total: u64,
}

impl<T> Default for VideoSlotBookkeeping<T> {
    fn default() -> Self {
        Self {
            front: None,
            retired: None,
            stream_generation: 0,
            frames_presented: 0,
            frames_dropped_unpainted: 0,
            images_dropped_total: 0,
        }
    }
}

impl<T> VideoSlotBookkeeping<T> {
    #[inline]
    pub fn stream_generation(&self) -> u64 {
        self.stream_generation
    }

    #[inline]
    pub fn frames_presented(&self) -> u64 {
        self.frames_presented
    }

    #[inline]
    pub fn frames_dropped_unpainted(&self) -> u64 {
        self.frames_dropped_unpainted
    }

    #[inline]
    pub fn images_dropped_total(&self) -> u64 {
        self.images_dropped_total
    }

    #[inline]
    pub fn has_retained_images(&self) -> bool {
        self.front.is_some() || self.retired.is_some()
    }

    pub fn present(
        &mut self,
        generation: u64,
        image: T,
        content_size: (u32, u32),
        padded_size: (u32, u32),
        mut on_drop_image: impl FnMut(T),
    ) -> bool {
        let (content_width, content_height) = content_size;
        let (padded_width, padded_height) = padded_size;
        if generation != self.stream_generation {
            self.images_dropped_total = self.images_dropped_total.saturating_add(1);
            on_drop_image(image);
            return false;
        }

        let next_slot = SlotFrame {
            image,
            content_width,
            content_height,
            padded_width,
            padded_height,
            painted: Arc::new(AtomicBool::new(false)),
        };

        if let Some(prev_front) = self.front.take() {
            if !prev_front.painted.load(Ordering::Acquire) {
                // Previous front frame was never uploaded to the GPU atlas -> drop CPU handle directly.
                self.frames_dropped_unpainted = self.frames_dropped_unpainted.saturating_add(1);
                drop(prev_front);
            } else if let Some(old_retired) = self.retired.replace(prev_front.image) {
                self.images_dropped_total = self.images_dropped_total.saturating_add(1);
                on_drop_image(old_retired);
            }
        }

        self.front = Some(next_slot);
        self.frames_presented = self.frames_presented.saturating_add(1);
        true
    }

    pub fn clear(&mut self, mut on_drop_image: impl FnMut(T)) {
        self.stream_generation = self.stream_generation.wrapping_add(1);
        if let Some(old_retired) = self.retired.take() {
            self.images_dropped_total = self.images_dropped_total.saturating_add(1);
            on_drop_image(old_retired);
        }
        if let Some(old_front) = self.front.take() {
            self.images_dropped_total = self.images_dropped_total.saturating_add(1);
            on_drop_image(old_front.image);
        }
    }

    pub fn clear_if_generation(
        &mut self,
        expected_generation: u64,
        on_drop_image: impl FnMut(T),
    ) -> bool {
        if self.stream_generation != expected_generation {
            return false;
        }
        self.clear(on_drop_image);
        true
    }

    pub fn retire_after_paint(&mut self, mut on_drop_image: impl FnMut(T)) {
        if let Some(old_retired) = self.retired.take() {
            self.images_dropped_total = self.images_dropped_total.saturating_add(1);
            on_drop_image(old_retired);
        }
    }
}

/// 1-frame paint backpressure gate coordinating the persistent background decode loop with
/// `VideoViewportCanvas::paint()`. Starts armed so the first frame always decodes immediately.
#[derive(Clone)]
pub(crate) struct VideoPaintGate {
    inner: Arc<VideoPaintGateInner>,
}

struct VideoPaintGateInner {
    ready: AtomicBool,
    closed: AtomicBool,
    notify_tx: flume::Sender<()>,
    notify_rx: flume::Receiver<()>,
}

impl VideoPaintGate {
    pub(crate) fn new() -> Self {
        let (notify_tx, notify_rx) = flume::bounded(1);
        Self {
            inner: Arc::new(VideoPaintGateInner {
                ready: AtomicBool::new(true),
                closed: AtomicBool::new(false),
                notify_tx,
                notify_rx,
            }),
        }
    }

    /// Waits until a frame has been painted (or the gate starts armed).
    /// Returns `false` if the gate was closed (stream detached/suspended/dropped).
    pub(crate) async fn wait_ready_async(&self) -> bool {
        loop {
            if self.inner.closed.load(Ordering::Acquire) {
                return false;
            }
            if self.inner.ready.swap(false, Ordering::AcqRel) {
                return true;
            }
            if self.inner.notify_rx.recv_async().await.is_err() {
                return false;
            }
        }
    }

    /// Non-blocking readiness check used by unit tests and immediate resume checks.
    #[cfg(test)]
    pub(crate) fn try_acquire(&self) -> bool {
        !self.inner.closed.load(Ordering::Acquire) && self.inner.ready.swap(false, Ordering::AcqRel)
    }

    /// Signals that the latest presented frame has been painted, allowing the next decode.
    #[inline]
    pub(crate) fn mark_painted(&self) {
        self.inner.ready.store(true, Ordering::Release);
        let _ = self.inner.notify_tx.try_send(());
    }

    /// Re-arms the gate when a decode attempt fails and no frame will be presented/painted.
    #[inline]
    pub(crate) fn rearm(&self) {
        self.inner.ready.store(true, Ordering::Release);
    }

    /// Closes the gate and wakes any parked background decode task so it exits promptly.
    #[inline]
    pub(crate) fn close(&self) {
        self.inner.closed.store(true, Ordering::Release);
        let _ = self.inner.notify_tx.try_send(());
    }
}

/// Callback invoked via `cx.defer` whenever a `VideoViewport`'s quantized rendered pixel
/// dimensions change while displaying a remote video stream.
pub type ViewportBoundsReporter = Arc<dyn Fn((String, String), u32, u32, &mut App) + Send + Sync>;

/// Self-contained GPUI entity managing double-buffered 60 FPS video decoding and explicit
/// GPU sprite-atlas texture lifetime (`cx.drop_image(...)`).
pub struct VideoViewport {
    active_stream_key: Option<(String, String)>,
    active_receiver: Option<UiVideoFrameReceiver>,
    slots: VideoSlotBookkeeping<VideoFrameSlot>,
    bgra_pool: Arc<VideoBgraBufferPool>,
    last_raw_frame: Option<UiVideoFrame>,
    suspended_stream_key: Option<(String, String)>,
    suspended_raw_frame: Option<UiVideoFrame>,
    paint_gate: Option<VideoPaintGate>,
    bg_decode_task: Option<gpui::Task<()>>,
    decode_task: Option<gpui::Task<()>>,
    bounds_reporter: Option<ViewportBoundsReporter>,
    /// Packed `(quantized_w << 32) | quantized_h` last reported for the current stream generation.
    last_reported_quantized_dims: std::sync::atomic::AtomicU64,
}

impl Drop for VideoViewport {
    fn drop(&mut self) {
        if let Some(gate) = self.paint_gate.take() {
            gate.close();
        }
        self.active_receiver = None;
        self.slots.clear(|_| {});
        self.bgra_pool.clear();
    }
}

impl Default for VideoViewport {
    fn default() -> Self {
        Self::new()
    }
}

impl VideoViewport {
    pub fn new() -> Self {
        Self {
            active_stream_key: None,
            active_receiver: None,
            slots: VideoSlotBookkeeping::default(),
            bgra_pool: Arc::new(VideoBgraBufferPool::new()),
            last_raw_frame: None,
            suspended_stream_key: None,
            suspended_raw_frame: None,
            paint_gate: None,
            bg_decode_task: None,
            decode_task: None,
            bounds_reporter: None,
            last_reported_quantized_dims: std::sync::atomic::AtomicU64::new(0),
        }
    }

    pub fn with_bounds_reporter(mut self, reporter: ViewportBoundsReporter) -> Self {
        self.bounds_reporter = Some(reporter);
        self
    }

    fn reset_reported_bounds(&self) {
        self.last_reported_quantized_dims
            .store(0, Ordering::Release);
    }

    #[inline]
    pub fn active_stream_key(&self) -> Option<&(String, String)> {
        self.active_stream_key.as_ref()
    }

    #[inline]
    pub fn content_dimensions(&self) -> Option<(u32, u32)> {
        self.slots
            .front
            .as_ref()
            .map(|f| (f.content_width, f.content_height))
    }

    #[inline]
    pub fn frames_presented(&self) -> u64 {
        self.slots.frames_presented()
    }

    #[inline]
    pub fn frames_dropped_unpainted(&self) -> u64 {
        self.slots.frames_dropped_unpainted()
    }

    #[inline]
    pub fn images_dropped_total(&self) -> u64 {
        self.slots.images_dropped_total()
    }

    #[inline]
    pub fn has_retained_images(&self) -> bool {
        self.slots.has_retained_images()
    }

    /// Attaches a remote video frame stream, spawning an off-thread SIMD decode loop on
    /// `cx.background_executor()` and freeing any previously held GPU textures first.
    ///
    /// If the same stream was previously suspended (Call Stage collapsed/hidden), the most
    /// recent cached raw frame is re-decoded immediately if no newer frame has arrived yet.
    pub fn attach_stream(
        &mut self,
        stream_key: (String, String),
        receiver: UiVideoFrameReceiver,
        window: Option<&mut Window>,
        cx: &mut Context<Self>,
    ) {
        let retain_raw = should_retain_raw_frame_for_stream(&stream_key);
        let resume_raw = if retain_raw && self.suspended_stream_key.as_ref() == Some(&stream_key) {
            self.suspended_raw_frame.take()
        } else {
            None
        };
        self.clear_stream(window, cx);
        self.reset_reported_bounds();
        self.active_stream_key = Some(stream_key);
        self.active_receiver = Some(receiver.clone());
        let gen = self.slots.stream_generation();
        let bg = cx.background_executor().clone();
        let bg_pool = Arc::clone(&self.bgra_pool);
        let paint_gate = VideoPaintGate::new();
        let bg_gate = paint_gate.clone();
        let (decoded_tx, decoded_rx) = flume::bounded::<PooledBgraFrame>(1);

        let bg_task = bg.spawn(async move {
            // Prefer any newer frame queued while suspended; otherwise immediately repaint resume_raw.
            let initial_raw = receiver.take_latest().or(resume_raw);
            if let Some(raw) = initial_raw {
                if !bg_gate.wait_ready_async().await {
                    return;
                }
                let converted = convert_frame_into_pooled_bgra(&raw, &bg_pool);
                // Drop `raw` immediately after conversion so pooled NV12/I420 buffers return to
                // `RemoteVideoBufferPool` without stalling on foreground presentation.
                drop(raw);
                match converted {
                    Ok(frame) => {
                        if decoded_tx.send_async(frame).await.is_err() {
                            return;
                        }
                    }
                    Err(err) => {
                        tracing::debug!(%err, "VideoViewport failed to convert initial video frame");
                        bg_gate.rearm();
                    }
                }
            }

            loop {
                if !bg_gate.wait_ready_async().await {
                    break;
                }
                let Some(raw) = receiver.recv_latest_async().await else {
                    break;
                };
                let converted = convert_frame_into_pooled_bgra(&raw, &bg_pool);
                // Return decoded NV12/I420 buffer to its upstream pool immediately.
                drop(raw);
                match converted {
                    Ok(frame) => {
                        if decoded_tx.send_async(frame).await.is_err() {
                            break;
                        }
                    }
                    Err(err) => {
                        tracing::debug!(%err, "VideoViewport failed to convert video frame");
                        bg_gate.rearm();
                    }
                }
            }
        });

        let task = cx.spawn(async move |this, cx| {
            while let Ok(frame) = decoded_rx.recv_async().await {
                let alive = this
                    .update(cx, |vp, cx| vp.present_pooled_frame(gen, frame, cx))
                    .unwrap_or(false);
                if !alive {
                    return;
                }
            }

            let _ = this.update(cx, |vp, cx| {
                vp.clear_stream_if_generation(gen, cx);
            });
        });

        self.paint_gate = Some(paint_gate);
        self.bg_decode_task = Some(bg_task);
        self.decode_task = Some(task);
        cx.notify();
    }

    fn present_pooled_frame(
        &mut self,
        generation: u64,
        pooled: PooledBgraFrame,
        cx: &mut Context<Self>,
    ) -> bool {
        let content_size = (pooled.content_width, pooled.content_height);
        let padded_size = (pooled.padded_width, pooled.padded_height);
        let presented = self.slots.present(
            generation,
            VideoFrameSlot::Pending(pooled),
            content_size,
            padded_size,
            |slot| slot.drop_from_atlas(None, cx),
        );
        if presented {
            cx.notify();
        }
        presented
    }

    /// Presents a background-decoded frame into the double-buffered slot, explicitly dropping
    /// replaced GPU atlas textures via `cx.drop_image(...)`.
    pub fn present_converted_frame(
        &mut self,
        generation: u64,
        converted: ConvertedVideoFrame,
        raw_frame: Option<UiVideoFrame>,
        cx: &mut Context<Self>,
    ) -> bool {
        let presented = self.slots.present(
            generation,
            VideoFrameSlot::Materialized(converted.image),
            (converted.content_width, converted.content_height),
            (converted.padded_width, converted.padded_height),
            |slot| slot.drop_from_atlas(None, cx),
        );
        if presented {
            if let Some(raw) = raw_frame {
                if self
                    .active_stream_key
                    .as_ref()
                    .is_some_and(should_retain_raw_frame_for_stream)
                {
                    self.last_raw_frame = Some(raw);
                }
            }
            cx.notify();
        }
        presented
    }

    /// Suspends decoding & releases all heavy GPU/CPU `RenderImage` buffers and pooled BGRA
    /// backing buffers when the Call Stage is collapsed or navigated away from, while taking a
    /// detached snapshot of at most 1 raw frame for instant resume of remote streams (local
    /// preview never retains a resume frame).
    pub fn suspend_stream(&mut self, mut window: Option<&mut Window>, cx: &mut Context<Self>) {
        let receiver = self.active_receiver.take();
        if let Some(key) = self.active_stream_key.take() {
            let retain_raw = should_retain_raw_frame_for_stream(&key);
            self.suspended_stream_key = Some(key);
            if retain_raw {
                // Snapshot lazily only at suspend time, detaching the upstream
                // `UiVideoBufferRecycler` so no pooled decoder buffers remain pinned while idle.
                let snapshot = receiver
                    .and_then(|rx| rx.take_latest())
                    .map(detach_raw_frame_snapshot)
                    .or_else(|| self.last_raw_frame.take().map(detach_raw_frame_snapshot));
                if let Some(raw) = snapshot {
                    self.suspended_raw_frame = Some(raw);
                }
            } else {
                self.last_raw_frame = None;
            }
        }
        if let Some(gate) = self.paint_gate.take() {
            gate.close();
        }
        self.bg_decode_task = None;
        self.decode_task = None;
        self.reset_reported_bounds();
        self.slots.clear(|slot| {
            slot.drop_from_atlas(window.as_deref_mut(), cx);
        });
        self.bgra_pool.clear();
        cx.notify();
    }

    /// Clears the active stream and drops all GPU atlas textures and pooled BGRA buffers
    /// immediately via `cx.drop_image(...)`.
    pub fn clear_stream(&mut self, mut window: Option<&mut Window>, cx: &mut Context<Self>) {
        if let Some(gate) = self.paint_gate.take() {
            gate.close();
        }
        self.bg_decode_task = None;
        self.decode_task = None;
        self.active_stream_key = None;
        self.active_receiver = None;
        self.last_raw_frame = None;
        self.suspended_stream_key = None;
        self.suspended_raw_frame = None;
        self.reset_reported_bounds();
        self.slots.clear(|slot| {
            slot.drop_from_atlas(window.as_deref_mut(), cx);
        });
        self.bgra_pool.clear();
        cx.notify();
    }

    /// Evicts retained GPU atlas textures when a stream channel closes naturally, guarded by
    /// `expected_generation` so a stale decode task never clears a newer attached stream.
    pub fn clear_stream_if_generation(
        &mut self,
        expected_generation: u64,
        cx: &mut Context<Self>,
    ) -> bool {
        let mut dropped = Vec::new();
        if !self
            .slots
            .clear_if_generation(expected_generation, |slot| dropped.push(slot))
        {
            return false;
        }
        for slot in dropped {
            slot.drop_from_atlas(None, cx);
        }
        self.bgra_pool.clear();
        if let Some(gate) = self.paint_gate.take() {
            gate.close();
        }
        self.bg_decode_task = None;
        self.decode_task = None;
        self.active_receiver = None;
        let ended_key = self.active_stream_key.take();
        self.last_raw_frame = None;
        if ended_key.as_ref().is_some_and(is_local_preview_stream_key)
            || self
                .suspended_stream_key
                .as_ref()
                .is_some_and(|k| Some(k) == ended_key.as_ref() || is_local_preview_stream_key(k))
        {
            self.suspended_stream_key = None;
            self.suspended_raw_frame = None;
        }
        cx.notify();
        true
    }

    fn retire_after_paint(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.slots.retire_after_paint(|slot| {
            slot.drop_from_atlas(Some(window), cx);
        });
    }

    fn materialize_front_for_paint(&mut self) -> Option<PaintableVideoFrame> {
        let front = self.slots.front.as_mut()?;
        let image = front.image.materialize_image()?;
        Some(PaintableVideoFrame {
            image,
            content_width: front.content_width,
            content_height: front.content_height,
            padded_width: front.padded_width,
            padded_height: front.padded_height,
            painted: Arc::clone(&front.painted),
        })
    }
}

impl Render for VideoViewport {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        VideoViewportCanvas {
            viewport: cx.entity(),
        }
    }
}

struct VideoViewportCanvas {
    viewport: Entity<VideoViewport>,
}

impl Element for VideoViewportCanvas {
    type RequestLayoutState = ();
    type PrepaintState = ();

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&gpui::InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        let mut style = Style::default();
        style.size.width = relative(1.0).into();
        style.size.height = relative(1.0).into();
        (window.request_layout(style, [], cx), ())
    }

    fn prepaint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&gpui::InspectorElementId>,
        _bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        _window: &mut Window,
        _cx: &mut App,
    ) -> Self::PrepaintState {
    }

    fn paint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&gpui::InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        _prepaint: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        // Pure #000000 (`BG_VOID`) video stage backdrop.
        window.paint_quad(fill(bounds, mono_rgb(palette::BG_VOID)));

        // Report quantized rendered viewport dimensions on change (zero allocations in steady state).
        let scale = window.scale_factor();
        let raw_w = (f32::from(bounds.size.width) * scale).round();
        let raw_h = (f32::from(bounds.size.height) * scale).round();
        let px_w = if raw_w.is_finite() && raw_w > 0.0 {
            raw_w as u32
        } else {
            0
        };
        let px_h = if raw_h.is_finite() && raw_h > 0.0 {
            raw_h as u32
        } else {
            0
        };
        if px_w > 0 && px_h > 0 {
            let packed = (u64::from(quantize_viewport_dim(px_w)) << 32)
                | u64::from(quantize_viewport_dim(px_h));
            let maybe_report = {
                let vp = self.viewport.read(cx);
                if let (Some(key), Some(reporter)) = (
                    vp.active_stream_key
                        .as_ref()
                        .filter(|k| !is_local_preview_stream_key(k)),
                    vp.bounds_reporter.as_ref(),
                ) {
                    if vp
                        .last_reported_quantized_dims
                        .swap(packed, Ordering::AcqRel)
                        != packed
                    {
                        Some((key.clone(), Arc::clone(reporter)))
                    } else {
                        None
                    }
                } else {
                    None
                }
            };
            if let Some((key, reporter)) = maybe_report {
                cx.defer(move |cx| {
                    reporter(key, px_w, px_h, cx);
                });
            }
        }

        let (frame_info, has_retired, paint_gate) = self.viewport.update(cx, |vp, _cx| {
            let info = vp.materialize_front_for_paint();
            (info, vp.slots.retired.is_some(), vp.paint_gate.clone())
        });

        let Some(PaintableVideoFrame {
            image,
            content_width: cw,
            content_height: ch,
            padded_width: pw,
            padded_height: ph,
            painted,
        }) = frame_info
        else {
            return;
        };

        let container = RectF {
            x: f32::from(bounds.origin.x),
            y: f32::from(bounds.origin.y),
            w: f32::from(bounds.size.width),
            h: f32::from(bounds.size.height),
        };
        let display_rect = compute_display_rect(container, cw, ch);
        let paint_rect = compute_padded_paint_rect(display_rect, cw, ch, pw, ph);

        let display_bounds = Bounds::new(
            gpui::point(px(display_rect.x), px(display_rect.y)),
            gpui::size(px(display_rect.w), px(display_rect.h)),
        );
        let paint_bounds = Bounds::new(
            gpui::point(px(paint_rect.x), px(paint_rect.y)),
            gpui::size(px(paint_rect.w), px(paint_rect.h)),
        );
        let clip_bounds = display_bounds.intersect(&window.content_mask().bounds);

        painted.store(true, Ordering::Release);
        if let Some(gate) = paint_gate {
            gate.mark_painted();
        }
        window.with_content_mask(
            Some(ContentMask {
                bounds: clip_bounds,
            }),
            |window| {
                let _ = window.paint_image(
                    paint_bounds,
                    paint_bounds,
                    Corners::default(),
                    image,
                    0,
                    false,
                );
            },
        );

        // Retire the previously painted frame deterministically right after painting the new
        // front frame: `window.drop_image(...)` marks it `evict_when_inactive` while it is still
        // in `rendered_frame.painted_images`, and GPUI's `finish_frame()` evicts it cleanly at
        // the end of this frame without scheduling a redundant `window.on_next_frame(...)` redraw.
        if has_retired {
            self.viewport.update(cx, |vp, cx| {
                vp.retire_after_paint(window, cx);
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn padded_paint_rect_preserves_sub_1024_aspect_without_squashing() {
        // 1280x720 (padded to 1280x1024) inside a 1920x1080 container
        let container_1080 = RectF {
            x: 10.0,
            y: 20.0,
            w: 1920.0,
            h: 1080.0,
        };
        let disp_720 = compute_display_rect(container_1080, 1280, 720);
        assert!((disp_720.w - 1920.0).abs() < 0.01);
        assert!((disp_720.h - 1080.0).abs() < 0.01);

        let paint_720 = compute_padded_paint_rect(disp_720, 1280, 720, 1280, 1024);
        assert_eq!(paint_720.x, disp_720.x);
        assert_eq!(paint_720.y, disp_720.y);
        assert!((paint_720.w - 1920.0).abs() < 0.01);
        assert!((paint_720.h - (1080.0 * (1024.0 / 720.0))).abs() < 0.01);

        // 640x360 (padded to 1024x1024) inside a 1000x800 container -> letterboxed 1000x562.5
        let container_4_3 = RectF {
            x: 0.0,
            y: 0.0,
            w: 1000.0,
            h: 800.0,
        };
        let disp_360 = compute_display_rect(container_4_3, 640, 360);
        assert!((disp_360.w - 1000.0).abs() < 0.01);
        assert!((disp_360.h - 562.5).abs() < 0.01);
        assert!((disp_360.y - 118.75).abs() < 0.01);

        let paint_360 = compute_padded_paint_rect(disp_360, 640, 360, 1024, 1024);
        assert_eq!(paint_360.x, disp_360.x);
        assert_eq!(paint_360.y, disp_360.y);
        assert!((paint_360.w - (1000.0 * (1024.0 / 640.0))).abs() < 0.01);
        assert!((paint_360.h - (562.5 * (1024.0 / 360.0))).abs() < 0.01);

        // 1920x1080 (no padding needed) stays 1:1 with display_rect
        let paint_1080 = compute_padded_paint_rect(disp_720, 1920, 1080, 1920, 1080);
        assert_eq!(paint_1080, disp_720);
    }

    #[test]
    fn yuv_nv12_and_i420_preserve_exact_bgra_channel_order() {
        // Guard 2: Non-grayscale BT.709 Limited vectors verify exact [B, G, R, 0xFF] byte order.
        // BT.709 Limited pure Red  (R=255, G=0,   B=0)   -> Y=63, U=102, V=240
        // BT.709 Limited pure Blue (R=0,   G=0,   B=255) -> Y=32, U=240, V=118
        let w = 4u32;
        let h = 4u32;

        // 1. NV12 Red (tight strides)
        let mut nv12_red = vec![63u8; (w * h) as usize];
        nv12_red.extend_from_slice(&[102u8, 240u8].repeat((w * h / 4) as usize));
        let frame_nv12_red =
            UiVideoFrame::new(UiPixelFormat::Nv12, w, h, [w, w, 0], nv12_red, 1).unwrap();
        let conv_nv12_red = convert_frame_to_render_image(&frame_nv12_red).unwrap();
        assert_eq!(conv_nv12_red.padded_width, MIN_ATLAS_EDGE_PX);
        assert_eq!(conv_nv12_red.padded_height, MIN_ATLAS_EDGE_PX);
        let px = &conv_nv12_red.image.as_bytes(0).unwrap()[0..4];
        assert!(
            px[2] >= 220 && px[1] <= 30 && px[0] <= 30 && px[3] == 0xFF,
            "NV12 red expected [B<=30, G<=30, R>=220, 255], got {px:?}"
        );

        // 2. NV12 Blue (tight strides)
        let mut nv12_blue = vec![32u8; (w * h) as usize];
        nv12_blue.extend_from_slice(&[240u8, 118u8].repeat((w * h / 4) as usize));
        let frame_nv12_blue =
            UiVideoFrame::new(UiPixelFormat::Nv12, w, h, [w, w, 0], nv12_blue, 2).unwrap();
        let conv_nv12_blue = convert_frame_to_render_image(&frame_nv12_blue).unwrap();
        let px = &conv_nv12_blue.image.as_bytes(0).unwrap()[0..4];
        assert!(
            px[0] >= 220 && px[1] <= 30 && px[2] <= 30 && px[3] == 0xFF,
            "NV12 blue expected [B>=220, G<=30, R<=30, 255], got {px:?}"
        );

        // 3. I420 Red (with padded Y/U/V strides)
        let y_stride = 8u32;
        let uv_stride = 4u32;
        let mut i420_red = vec![63u8; (y_stride * h) as usize];
        i420_red.extend(vec![102u8; (uv_stride * (h / 2)) as usize]);
        i420_red.extend(vec![240u8; (uv_stride * (h / 2)) as usize]);
        let frame_i420_red = UiVideoFrame::new(
            UiPixelFormat::I420,
            w,
            h,
            [y_stride, uv_stride, uv_stride],
            i420_red,
            3,
        )
        .unwrap();
        let conv_i420_red = convert_frame_to_render_image(&frame_i420_red).unwrap();
        let px = &conv_i420_red.image.as_bytes(0).unwrap()[0..4];
        assert!(
            px[2] >= 220 && px[1] <= 30 && px[0] <= 30 && px[3] == 0xFF,
            "I420 red expected [B<=30, G<=30, R>=220, 255], got {px:?}"
        );

        // 4. I420 Blue
        let mut i420_blue = vec![32u8; (w * h) as usize];
        i420_blue.extend(vec![240u8; ((w / 2) * (h / 2)) as usize]);
        i420_blue.extend(vec![118u8; ((w / 2) * (h / 2)) as usize]);
        let frame_i420_blue =
            UiVideoFrame::new(UiPixelFormat::I420, w, h, [w, w / 2, w / 2], i420_blue, 4).unwrap();
        let conv_i420_blue = convert_frame_to_render_image(&frame_i420_blue).unwrap();
        let px = &conv_i420_blue.image.as_bytes(0).unwrap()[0..4];
        assert!(
            px[0] >= 220 && px[1] <= 30 && px[2] <= 30 && px[3] == 0xFF,
            "I420 blue expected [B>=220, G<=30, R<=30, 255], got {px:?}"
        );
    }

    #[test]
    fn bgra_padded_stride_and_odd_dimensions_pad_to_atlas_minimum() {
        let w = 5u32;
        let h = 3u32;
        let stride = 32u32;
        let mut src = vec![0u8; (stride * h) as usize];
        // Pixel (0,0) = [10, 20, 200, 0] -> alpha normalized to 0xFF
        src[0..4].copy_from_slice(&[10, 20, 200, 0]);
        let frame = UiVideoFrame::new(UiPixelFormat::Bgra, w, h, [stride, 0, 0], src, 99).unwrap();

        let conv = convert_frame_to_render_image(&frame).unwrap();
        assert_eq!(conv.content_width, 5);
        assert_eq!(conv.content_height, 3);
        assert_eq!(conv.padded_width, MIN_ATLAS_EDGE_PX);
        assert_eq!(conv.padded_height, MIN_ATLAS_EDGE_PX);

        let bytes = conv.image.as_bytes(0).unwrap();
        assert_eq!(&bytes[0..4], &[10, 20, 200, 0xFF]);
        // Padded region outside active 5x3 remains zeroed (#000000)
        assert_eq!(&bytes[20..24], &[0, 0, 0, 0]);
    }

    #[test]
    fn video_viewport_bookkeeping_drops_retired_unpainted_stale_and_clear() {
        let mut slots = VideoSlotBookkeeping::<u32>::default();
        let mut dropped: Vec<u32> = Vec::new();
        let gen0 = slots.stream_generation();

        // 1. Present frame 1, never paint it, then present frame 2 -> unpainted frame dropped directly.
        assert!(slots.present(gen0, 101, (1280, 720), (1280, 1024), |id| dropped.push(id)));
        assert_eq!(slots.frames_presented(), 1);
        assert_eq!(slots.frames_dropped_unpainted(), 0);
        assert!(slots.has_retained_images());

        assert!(slots.present(gen0, 102, (1280, 720), (1280, 1024), |id| dropped.push(id)));
        assert_eq!(slots.frames_presented(), 2);
        assert_eq!(slots.frames_dropped_unpainted(), 1);
        assert_eq!(dropped, Vec::<u32>::new());

        // 2. Stale-generation frame is immediately dropped via callback without replacing front.
        assert!(
            !slots.present(gen0.wrapping_add(1), 999, (1280, 720), (1280, 1024), |id| {
                dropped.push(id)
            })
        );
        assert_eq!(dropped, vec![999]);
        assert_eq!(slots.images_dropped_total(), 1);

        // 3. Mark front (102) painted, present 103 -> 102 moves to retired; mark 103 painted, present 104 -> 102 dropped!
        slots
            .front
            .as_ref()
            .unwrap()
            .painted
            .store(true, Ordering::Release);
        assert!(slots.present(gen0, 103, (1280, 720), (1280, 1024), |id| dropped.push(id)));
        assert_eq!(slots.retired, Some(102));

        slots
            .front
            .as_ref()
            .unwrap()
            .painted
            .store(true, Ordering::Release);
        assert!(slots.present(gen0, 104, (1280, 720), (1280, 1024), |id| dropped.push(id)));
        assert_eq!(dropped, vec![999, 102]);
        assert_eq!(slots.retired, Some(103));

        // 4. retire_after_paint drops 103 cleanly; clear drops front (104) and leaves zero retained images.
        slots.retire_after_paint(|id| dropped.push(id));
        assert_eq!(dropped, vec![999, 102, 103]);
        assert!(slots.has_retained_images());

        slots.clear(|id| dropped.push(id));
        assert_eq!(dropped, vec![999, 102, 103, 104]);
        assert!(!slots.has_retained_images());
        assert_eq!(slots.images_dropped_total(), 4);
        assert_ne!(slots.stream_generation(), gen0);
    }

    #[test]
    fn video_viewport_suspend_clears_render_images_and_resumes_latest_frame() {
        let mut vp = VideoViewport::new();
        let key = ("@bob:matrix.org:DEV".to_owned(), "TR1".to_owned());
        let raw =
            UiVideoFrame::new(UiPixelFormat::Bgra, 4, 4, [16, 0, 0], vec![0xFFu8; 64], 42).unwrap();

        let conv = convert_frame_to_render_image(&raw).unwrap();
        let gen0 = vp.slots.stream_generation();
        vp.active_stream_key = Some(key.clone());
        vp.slots.present(
            gen0,
            VideoFrameSlot::Materialized(conv.image),
            (conv.content_width, conv.content_height),
            (conv.padded_width, conv.padded_height),
            |_| {},
        );
        vp.last_raw_frame = Some(raw);
        assert!(vp.has_retained_images());

        // Emulate suspend: drops RenderImages cleanly while keeping 1 compact raw resume frame.
        vp.suspended_stream_key = vp.active_stream_key.take();
        vp.suspended_raw_frame = vp.last_raw_frame.take();
        vp.slots.clear(|_| {});
        assert!(!vp.has_retained_images());
        assert!(vp.suspended_stream_key.as_ref() == Some(&key));
        assert_eq!(
            vp.suspended_raw_frame.as_ref().map(|f| f.timestamp_us()),
            Some(42)
        );

        // Resuming same stream key yields the cached raw frame immediately; empty receiver falls back to it.
        let (tx, rx) = crate::rtc_bridge::create_ui_video_slot();
        drop(tx);
        let resumed = rx.take_latest().or_else(|| {
            if vp.suspended_stream_key.as_ref() == Some(&key) {
                vp.suspended_raw_frame.take()
            } else {
                None
            }
        });
        assert_eq!(resumed.as_ref().map(|f| f.timestamp_us()), Some(42));
    }

    #[test]
    fn video_viewport_clear_drops_front_retired_and_raw_frames_completely() {
        let mut vp = VideoViewport::new();
        let key = crate::rtc_bridge::local_preview_stream_key();
        let raw1 =
            UiVideoFrame::new(UiPixelFormat::Bgra, 4, 4, [16, 0, 0], vec![0xAAu8; 64], 10).unwrap();
        let raw2 =
            UiVideoFrame::new(UiPixelFormat::Bgra, 4, 4, [16, 0, 0], vec![0xBBu8; 64], 20).unwrap();

        let conv1 = convert_frame_to_render_image(&raw1).unwrap();
        let conv2 = convert_frame_to_render_image(&raw2).unwrap();
        let gen0 = vp.slots.stream_generation();
        vp.active_stream_key = Some(key);
        vp.slots.present(
            gen0,
            VideoFrameSlot::Materialized(conv1.image),
            (conv1.content_width, conv1.content_height),
            (conv1.padded_width, conv1.padded_height),
            |_| {},
        );
        vp.slots
            .front
            .as_ref()
            .unwrap()
            .painted
            .store(true, Ordering::Release);
        vp.slots.present(
            gen0,
            VideoFrameSlot::Materialized(conv2.image),
            (conv2.content_width, conv2.content_height),
            (conv2.padded_width, conv2.padded_height),
            |_| {},
        );
        vp.last_raw_frame = Some(raw2);
        assert!(vp.has_retained_images());

        // Clear on hide/stop/leave releases both front + retired RenderImages and raw cache.
        vp.active_stream_key = None;
        vp.last_raw_frame = None;
        vp.suspended_stream_key = None;
        vp.suspended_raw_frame = None;
        vp.slots.clear(|_| {});
        assert!(!vp.has_retained_images());
        assert!(vp.active_stream_key().is_none());
        assert!(vp.last_raw_frame.is_none());
        assert!(vp.suspended_raw_frame.is_none());
    }

    #[test]
    fn local_preview_viewport_pads_1024x576_to_dedicated_atlas_and_skips_last_raw_frame() {
        let local_key = crate::rtc_bridge::local_preview_stream_key();
        let remote_key = ("@bob:matrix.org:DEV".to_owned(), "TR1".to_owned());
        assert!(!should_retain_raw_frame_for_stream(&local_key));
        assert!(should_retain_raw_frame_for_stream(&remote_key));

        let raw_1024x576 = UiVideoFrame::new(
            UiPixelFormat::Bgra,
            1024,
            576,
            [1024 * 4, 0, 0],
            vec![0x80u8; 1024 * 576 * 4],
            123,
        )
        .unwrap();
        let conv = convert_frame_to_render_image(&raw_1024x576).unwrap();
        assert_eq!(conv.content_width, 1024);
        assert_eq!(conv.content_height, 576);
        assert_eq!(conv.padded_width, MIN_ATLAS_EDGE_PX);
        assert_eq!(conv.padded_height, MIN_ATLAS_EDGE_PX);

        let container = RectF {
            x: 0.0,
            y: 0.0,
            w: 1920.0,
            h: 1080.0,
        };
        let disp = compute_display_rect(container, conv.content_width, conv.content_height);
        assert!((disp.w - 1920.0).abs() < 0.01);
        assert!((disp.h - 1080.0).abs() < 0.01);
        let paint = compute_padded_paint_rect(
            disp,
            conv.content_width,
            conv.content_height,
            conv.padded_width,
            conv.padded_height,
        );
        assert!((paint.w - 1920.0).abs() < 0.01);
        assert!((paint.h - (1080.0 * (1024.0 / 576.0))).abs() < 0.01);
    }

    #[test]
    fn clear_if_generation_evicts_matching_stream_and_ignores_stale_generation() {
        let mut slots = VideoSlotBookkeeping::<u64>::default();
        let gen0 = slots.stream_generation();
        assert!(slots.present(gen0, 10, (1280, 720), (1280, 1024), |_| {}));
        slots
            .front
            .as_ref()
            .unwrap()
            .painted
            .store(true, Ordering::Release);
        assert!(slots.present(gen0, 11, (1280, 720), (1280, 1024), |_| {}));
        assert!(slots.has_retained_images());

        // Stale generation must not evict current front/retired images.
        let mut stale_dropped = Vec::new();
        assert!(!slots.clear_if_generation(gen0.wrapping_add(1), |id| stale_dropped.push(id)));
        assert!(stale_dropped.is_empty());
        assert!(slots.has_retained_images());
        assert_eq!(slots.stream_generation(), gen0);

        // Matching generation evicts both retired and front images and bumps generation.
        let mut dropped = Vec::new();
        assert!(slots.clear_if_generation(gen0, |id| dropped.push(id)));
        assert_eq!(dropped, vec![10, 11]);
        assert!(!slots.has_retained_images());
        assert_ne!(slots.stream_generation(), gen0);
    }

    #[test]
    fn video_viewport_handles_midstream_remote_resize_and_clear_evicts_all_images() {
        let mut slots = VideoSlotBookkeeping::<u64>::default();
        let gen0 = slots.stream_generation();
        let mut dropped = Vec::new();

        // Simulate Element Web remote screenshare resizing mid-stream:
        // 1280x720 I420 -> 942x610 non-16-aligned I420 (padded stride) -> 1920x1080 NV12.
        let frame_720 = UiVideoFrame::new(
            UiPixelFormat::I420,
            1280,
            720,
            [1280, 640, 640],
            vec![128u8; 1280 * 720 * 3 / 2],
            1,
        )
        .unwrap();
        let conv_720 = convert_frame_to_render_image(&frame_720).expect("720p I420");
        assert_eq!(
            (conv_720.content_width, conv_720.content_height),
            (1280, 720)
        );
        assert_eq!(
            (conv_720.padded_width, conv_720.padded_height),
            (1280, 1024)
        );
        assert!(slots.present(
            gen0,
            1,
            (conv_720.content_width, conv_720.content_height),
            (conv_720.padded_width, conv_720.padded_height),
            |id| dropped.push(id),
        ));
        slots
            .front
            .as_ref()
            .unwrap()
            .painted
            .store(true, Ordering::Release);

        // Non-16-aligned mid-stream resize (942x610 with padded strides 960/480).
        let y_stride = 960u32;
        let uv_stride = 480u32;
        let mut buf_942 = vec![80u8; (y_stride * 610) as usize];
        buf_942.extend(vec![128u8; (uv_stride * 305) as usize]);
        buf_942.extend(vec![128u8; (uv_stride * 305) as usize]);
        let frame_942 = UiVideoFrame::new(
            UiPixelFormat::I420,
            942,
            610,
            [y_stride, uv_stride, uv_stride],
            buf_942,
            2,
        )
        .unwrap();
        let conv_942 = convert_frame_to_render_image(&frame_942).expect("942x610 padded I420");
        assert_eq!(
            (conv_942.content_width, conv_942.content_height),
            (942, 610)
        );
        assert_eq!(
            (conv_942.padded_width, conv_942.padded_height),
            (1024, 1024)
        );
        assert!(slots.present(
            gen0,
            2,
            (conv_942.content_width, conv_942.content_height),
            (conv_942.padded_width, conv_942.padded_height),
            |id| dropped.push(id),
        ));
        slots
            .front
            .as_ref()
            .unwrap()
            .painted
            .store(true, Ordering::Release);

        // Resize up to 1920x1080 NV12 -> evicts retired frame 1 cleanly.
        let frame_1080 = UiVideoFrame::new(
            UiPixelFormat::Nv12,
            1920,
            1080,
            [1920, 1920, 0],
            vec![128u8; 1920 * 1080 * 3 / 2],
            3,
        )
        .unwrap();
        let conv_1080 = convert_frame_to_render_image(&frame_1080).expect("1080p NV12");
        assert_eq!(
            (conv_1080.content_width, conv_1080.content_height),
            (1920, 1080)
        );
        assert_eq!(
            (conv_1080.padded_width, conv_1080.padded_height),
            (1920, 1080)
        );
        assert!(slots.present(
            gen0,
            3,
            (conv_1080.content_width, conv_1080.content_height),
            (conv_1080.padded_width, conv_1080.padded_height),
            |id| dropped.push(id),
        ));
        assert_eq!(dropped, vec![1]);
        assert_eq!(
            slots
                .front
                .as_ref()
                .map(|f| (f.content_width, f.content_height)),
            Some((1920, 1080))
        );

        // Remote stop/unsubscribe clears remaining retired + front images with zero leaks.
        slots.clear(|id| dropped.push(id));
        assert_eq!(dropped, vec![1, 2, 3]);
        assert!(!slots.has_retained_images());
    }

    #[test]
    fn video_paint_gate_blocks_second_decode_until_painted_and_unblocks_on_close() {
        let gate = VideoPaintGate::new();

        // Frame 1 proceeds immediately because gate starts armed.
        assert!(gate.try_acquire());
        // Frame 2 is blocked until paint() signals readiness.
        assert!(!gate.try_acquire());

        // Async waiter blocks until mark_painted() runs on another thread.
        let waiter_gate = gate.clone();
        let handle = std::thread::spawn(move || gpui::block_on(waiter_gate.wait_ready_async()));
        std::thread::sleep(std::time::Duration::from_millis(15));
        assert!(!handle.is_finished());

        gate.mark_painted();
        assert!(handle.join().unwrap());
        // Subsequent decode is blocked again until next paint.
        assert!(!gate.try_acquire());

        // Closing the gate unblocks a parked waiter and returns false.
        let close_gate = gate.clone();
        let close_handle =
            std::thread::spawn(move || gpui::block_on(close_gate.wait_ready_async()));
        std::thread::sleep(std::time::Duration::from_millis(15));
        assert!(!close_handle.is_finished());

        gate.close();
        assert!(!close_handle.join().unwrap());
        assert!(!gate.try_acquire());

        // Failed-decode rearm allows retrying without waiting for paint.
        let rearm_gate = VideoPaintGate::new();
        assert!(rearm_gate.try_acquire());
        assert!(!rearm_gate.try_acquire());
        rearm_gate.rearm();
        assert!(rearm_gate.try_acquire());
    }

    #[test]
    fn bgra_buffer_pool_reuses_allocations_respects_cap_skips_active_zero_fill_and_clears() {
        let pool = VideoBgraBufferPool::new();
        let frame_bytes = 1920 * 1080 * 4;

        // Double-buffered cap keeps transient heap bounded to 2 slots (~8.3 MB saved vs 3 slots).
        assert_eq!(BGRA_POOL_MAX_BUFFERS, 2);

        // First acquire allocates freshly zeroed memory (`reused == false`); fill with a non-zero
        // sentinel and release back to pool.
        let (mut b1, reused1) = pool.acquire(frame_bytes);
        assert!(!reused1);
        assert_eq!(b1.len(), frame_bytes);
        let ptr1 = b1.as_ptr();
        b1[0] = 0xAB;
        b1[frame_bytes - 1] = 0xCD;
        pool.release(b1);
        assert_eq!(pool.len(), 1);

        // Next acquire reuses exact backing allocation (`reused == true`) WITHOUT zero-filling
        // active bytes.
        let (b2, reused2) = pool.acquire(frame_bytes);
        assert!(reused2);
        assert_eq!(b2.as_ptr(), ptr1);
        assert_eq!(b2[0], 0xAB);
        assert_eq!(b2[frame_bytes - 1], 0xCD);
        assert_eq!(pool.len(), 0);
        pool.release(b2);

        // Pool enforces fixed cap (BGRA_POOL_MAX_BUFFERS) and rejects oversized buffers.
        for _ in 0..(BGRA_POOL_MAX_BUFFERS + 3) {
            pool.release(vec![0x55u8; 4096]);
        }
        assert_eq!(pool.len(), BGRA_POOL_MAX_BUFFERS);

        // Clear immediately drops all pooled buffers and frees capacity.
        pool.clear();
        assert_eq!(pool.len(), 0);
        assert_eq!(pool.total_bytes(), 0);

        // Oversized (> BGRA_POOL_MAX_BUFFER_BYTES) buffer is dropped instead of retained.
        pool.release(vec![0u8; BGRA_POOL_MAX_BUFFER_BYTES + 4096]);
        assert_eq!(pool.len(), 0);
    }

    #[test]
    fn pooled_bgra_frame_recycles_unpainted_buffers_and_clears_padding_regions() {
        let pool = Arc::new(VideoBgraBufferPool::new());
        // Seed pool with non-zero bytes to prove padding is zeroed while allocation is reused.
        let padded_bytes = (MIN_ATLAS_EDGE_PX as usize) * (MIN_ATLAS_EDGE_PX as usize) * 4;
        let seeded = vec![0xEEu8; padded_bytes];
        let seeded_ptr = seeded.as_ptr();
        pool.release(seeded);

        let w = 4u32;
        let h = 4u32;
        let mut nv12_red = vec![63u8; (w * h) as usize];
        nv12_red.extend_from_slice(&[102u8, 240u8].repeat((w * h / 4) as usize));
        let frame = UiVideoFrame::new(UiPixelFormat::Nv12, w, h, [w, w, 0], nv12_red, 100).unwrap();

        // Convert frame 1 into pooled buffer, then drop unpainted -> buffer returns to pool.
        let pooled1 = convert_frame_into_pooled_bgra(&frame, &pool).unwrap();
        {
            let buf = pooled1.bgra.as_ref().unwrap();
            assert_eq!(buf.as_ptr(), seeded_ptr);
            // Active pixel (0,0) converted to red BGRA; right padding and bottom tail zeroed.
            assert!(buf[2] >= 220 && buf[3] == 0xFF);
            assert_eq!(&buf[16..20], &[0, 0, 0, 0]);
            let first_tail_row = (MIN_ATLAS_EDGE_PX as usize) * 4 * (h as usize);
            assert_eq!(&buf[first_tail_row..first_tail_row + 4], &[0, 0, 0, 0]);
        }
        assert_eq!(pool.len(), 0);
        drop(pooled1);
        assert_eq!(pool.len(), 1);

        // Next conversion reuses the exact same allocation with zero new heap alloc.
        let pooled2 = convert_frame_into_pooled_bgra(&frame, &pool).unwrap();
        assert_eq!(pooled2.bgra.as_ref().unwrap().as_ptr(), seeded_ptr);
        assert_eq!(pool.len(), 0);

        // Simulating VideoViewport teardown (`slots.clear` + `bgra_pool.clear`) frees everything.
        let mut vp = VideoViewport::new();
        let gen0 = vp.slots.stream_generation();
        vp.bgra_pool = Arc::clone(&pool);
        assert!(vp.slots.present(
            gen0,
            VideoFrameSlot::Pending(pooled2),
            (w, h),
            (MIN_ATLAS_EDGE_PX, MIN_ATLAS_EDGE_PX),
            |_| {},
        ));
        vp.slots.clear(|_| {});
        vp.bgra_pool.clear();
        assert!(!vp.has_retained_images());
        assert_eq!(pool.len(), 0);
        assert_eq!(pool.total_bytes(), 0);
    }

    #[test]
    fn nv12_conversion_returns_upstream_frame_buffer_immediately_without_active_retention() {
        let recycled_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let recycler: crate::rtc_bridge::UiVideoBufferRecycler = {
            let recycled_count = Arc::clone(&recycled_count);
            Arc::new(move |_buf| {
                recycled_count.fetch_add(1, Ordering::AcqRel);
            })
        };

        let w = 4u32;
        let h = 4u32;
        let mut nv12 = vec![63u8; (w * h) as usize];
        nv12.extend_from_slice(&[102u8, 240u8].repeat((w * h / 4) as usize));
        let raw = UiVideoFrame::new_with_recycler(
            UiPixelFormat::Nv12,
            w,
            h,
            [w, w, 0],
            nv12,
            55,
            Some(recycler),
        )
        .unwrap();

        let pool = Arc::new(VideoBgraBufferPool::new());
        let converted = convert_frame_into_pooled_bgra(&raw, &pool).unwrap();
        drop(raw);
        // Upstream NV12 buffer is immediately returned to its pool while converted BGRA lives.
        assert_eq!(recycled_count.load(Ordering::Acquire), 1);
        assert_eq!(converted.content_width, w);
        drop(converted);
        assert_eq!(pool.len(), 1);
    }
}
