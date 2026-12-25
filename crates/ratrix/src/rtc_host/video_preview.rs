//! Local screenshare preview buffer pooling, downsampling, and raw frame conversion.

use std::sync::{Arc, Mutex as StdMutex};

use ratrix_media::{PixelFormat, RawVideoFrame};
use ratrix_ui::{rtc_bridge::UiVideoBufferRecycler, UiPixelFormat, UiVideoFrame};

const LOCAL_PREVIEW_MAX_WIDTH: u32 = 1024;
const LOCAL_PREVIEW_MAX_HEIGHT: u32 = 576;

pub(super) const LOCAL_PREVIEW_POOL_MAX_BUFFERS: usize = 2;
const LOCAL_PREVIEW_POOL_MAX_BUFFER_BYTES: usize = 4 * 1024 * 1024;

/// Stream-local bounded buffer pool for downscaled local screenshare preview frames.
///
/// Recycled buffers are automatically discarded once the preview forwarder task and all
/// in-flight frames carrying the `UiVideoBufferRecycler` handle are dropped.
pub(crate) struct LocalPreviewBufferPool {
    pub(super) buffers: Arc<StdMutex<Vec<Vec<u8>>>>,
    recycler: UiVideoBufferRecycler,
}

impl LocalPreviewBufferPool {
    pub(super) fn new() -> Self {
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
    pub(super) fn pooled_len(&self) -> usize {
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
