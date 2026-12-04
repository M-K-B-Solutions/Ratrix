//! Non-blocking off-thread image decoding and bounded GPU sprite-atlas LRU (`gpui = "=0.2.2"`).
//!
//! Raw compressed bytes arrive out-of-band via `CoreEvent::PublicMediaLoaded`, decode and
//! downscale on `cx.background_executor()`, and upload into `gpui::RenderImage`. Evicted,
//! logged-out, or window-closed entries explicitly call `cx.drop_image(...)` to free GPU VRAM.

use std::{collections::HashMap, io::Cursor, sync::Arc};

use gpui::{App, RenderImage, Window};
use image::{
    codecs::{gif::GifDecoder, webp::WebPDecoder},
    imageops::FilterType,
    AnimationDecoder, DynamicImage, Frame, ImageFormat, ImageReader, Rgba, RgbaImage,
};

/// Maximum decoded pixel buffer budget retained in the foreground GPU atlas (`32 MB`).
pub const MAX_DECODED_BYTES_BUDGET: usize = 32 * 1024 * 1024;

/// Maximum number of decoded `RenderImage` entries retained simultaneously.
pub const MAX_CACHED_IMAGES: usize = 256;

/// Maximum decoded animation frames per animated GIF/WebP asset.
pub const MAX_ANIMATION_FRAMES: usize = 60;

/// Maximum source image edge accepted before rejecting decompression bombs.
pub const MAX_SOURCE_DIMENSION: u32 = 4096;

/// Maximum compressed payload size accepted for UI decoding (`16 MB`).
pub const MAX_DECODE_INPUT_BYTES: usize = 16 * 1024 * 1024;

/// Live state of a public `mxc://` image inside [`UiImageCache`].
pub enum MediaAssetView<'a> {
    Absent,
    Loading,
    Ready(&'a Arc<RenderImage>),
    Failed(&'a str),
}

enum MediaAssetEntry {
    Fetching,
    Decoding,
    Ready {
        image: Arc<RenderImage>,
        approx_bytes: usize,
        last_used: u64,
    },
    Failed(String),
}

/// Bounded foreground LRU registry mapping asset keys (`mxc://` or `(room_id, event_id)`)
/// to GPU-ready `Arc<RenderImage>` handles.
pub struct UiImageCache {
    entries: HashMap<String, MediaAssetEntry>,
    total_bytes: usize,
    clock: u64,
    max_images: usize,
    max_bytes_budget: usize,
}

impl Default for UiImageCache {
    fn default() -> Self {
        Self::new()
    }
}

impl UiImageCache {
    pub fn new() -> Self {
        Self::with_limits(MAX_CACHED_IMAGES, MAX_DECODED_BYTES_BUDGET)
    }

    pub fn with_limits(max_images: usize, max_bytes_budget: usize) -> Self {
        Self {
            entries: HashMap::new(),
            total_bytes: 0,
            clock: 0,
            max_images: max_images.max(1),
            max_bytes_budget: max_bytes_budget.max(1024),
        }
    }

    #[inline]
    pub fn total_bytes(&self) -> usize {
        self.total_bytes
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Queries status without mutating LRU recency (`0=Absent, 1=Loading, 2=Ready, 3=Failed`).
    pub fn state_tag(&self, key: &str) -> u8 {
        match self.entries.get(key) {
            None => 0,
            Some(MediaAssetEntry::Fetching) | Some(MediaAssetEntry::Decoding) => 1,
            Some(MediaAssetEntry::Ready { .. }) => 2,
            Some(MediaAssetEntry::Failed(_)) => 3,
        }
    }

    /// Queries the current state of `mxc_uri`, bumping LRU recency on hits.
    pub fn lookup(&mut self, mxc_uri: &str) -> MediaAssetView<'_> {
        self.clock = self.clock.saturating_add(1);
        let clock = self.clock;
        match self.entries.get_mut(mxc_uri) {
            None => MediaAssetView::Absent,
            Some(MediaAssetEntry::Fetching) | Some(MediaAssetEntry::Decoding) => {
                MediaAssetView::Loading
            }
            Some(MediaAssetEntry::Ready {
                image, last_used, ..
            }) => {
                *last_used = clock;
                MediaAssetView::Ready(image)
            }
            Some(MediaAssetEntry::Failed(reason)) => MediaAssetView::Failed(reason.as_str()),
        }
    }

    /// Marks `mxc_uri` as `Fetching` if absent; returns `true` only if a fetch should be dispatched.
    pub fn mark_fetching_if_absent(&mut self, mxc_uri: &str) -> bool {
        if self.entries.contains_key(mxc_uri) {
            return false;
        }
        self.entries
            .insert(mxc_uri.to_owned(), MediaAssetEntry::Fetching);
        true
    }

    /// Transitions `mxc_uri` into `Decoding`.
    pub fn mark_decoding(&mut self, mxc_uri: &str) {
        if !matches!(
            self.entries.get(mxc_uri),
            Some(MediaAssetEntry::Ready { .. })
        ) {
            self.entries
                .insert(mxc_uri.to_owned(), MediaAssetEntry::Decoding);
        }
    }

    /// Records a fetch or decode failure so rows fall back cleanly without retrying every frame.
    pub fn mark_failed(&mut self, mxc_uri: &str, reason: String) {
        if let Some(MediaAssetEntry::Ready { approx_bytes, .. }) = self.entries.remove(mxc_uri) {
            self.total_bytes = self.total_bytes.saturating_sub(approx_bytes);
        }
        self.entries
            .insert(mxc_uri.to_owned(), MediaAssetEntry::Failed(reason));
    }

    /// Inserts a background-decoded `RenderImage`, evicting LRU GPU textures via `cx.drop_image`.
    pub fn insert_ready(
        &mut self,
        mxc_uri: String,
        image: Arc<RenderImage>,
        approx_bytes: usize,
        mut window: Option<&mut Window>,
        cx: &mut App,
    ) {
        if let Some(MediaAssetEntry::Ready {
            image: old_img,
            approx_bytes: old_bytes,
            ..
        }) = self.entries.remove(&mxc_uri)
        {
            self.total_bytes = self.total_bytes.saturating_sub(old_bytes);
            cx.drop_image(old_img, window.as_deref_mut());
        }

        self.clock = self.clock.saturating_add(1);
        self.total_bytes = self.total_bytes.saturating_add(approx_bytes);
        self.entries.insert(
            mxc_uri,
            MediaAssetEntry::Ready {
                image,
                approx_bytes,
                last_used: self.clock,
            },
        );

        while self.total_bytes > self.max_bytes_budget || self.ready_count() > self.max_images {
            let Some(victim_key) = self
                .entries
                .iter()
                .filter_map(|(k, v)| match v {
                    MediaAssetEntry::Ready { last_used, .. } => Some((k, *last_used)),
                    _ => None,
                })
                .min_by_key(|(k, last_used)| (*last_used, *k))
                .map(|(k, _)| k.clone())
            else {
                break;
            };

            if let Some(MediaAssetEntry::Ready {
                image: evicted,
                approx_bytes: evicted_bytes,
                ..
            }) = self.entries.remove(&victim_key)
            {
                self.total_bytes = self.total_bytes.saturating_sub(evicted_bytes);
                cx.drop_image(evicted, window.as_deref_mut());
            }
        }
    }

    /// Drops every cached `RenderImage` from GPUI's GPU atlas (used on logout and window close).
    pub fn clear_all(&mut self, mut window: Option<&mut Window>, cx: &mut App) {
        let old = std::mem::take(&mut self.entries);
        self.total_bytes = 0;
        for (_, entry) in old {
            if let MediaAssetEntry::Ready { image, .. } = entry {
                cx.drop_image(image, window.as_deref_mut());
            }
        }
    }

    fn ready_count(&self) -> usize {
        self.entries
            .values()
            .filter(|v| matches!(v, MediaAssetEntry::Ready { .. }))
            .count()
    }
}

/// Probes `(width, height, mime_type)` from raw image bytes without uploading to GPU.
pub fn probe_image_dimensions(bytes: &[u8]) -> Result<(u32, u32, String), String> {
    if bytes.is_empty() {
        return Err("Selected image file is empty.".to_owned());
    }
    if bytes.len() > MAX_DECODE_INPUT_BYTES {
        return Err("Image file exceeds 16 MB limit.".to_owned());
    }
    let reader = ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .map_err(|e| format!("Failed reading image header: {e}"))?;
    let format = reader
        .format()
        .ok_or_else(|| "Unsupported image format (use PNG, JPEG, GIF, or WebP).".to_owned())?;
    let mime = match format {
        ImageFormat::Png => "image/png",
        ImageFormat::Jpeg => "image/jpeg",
        ImageFormat::Gif => "image/gif",
        ImageFormat::WebP => "image/webp",
        _ => {
            return Err("Unsupported image format (use PNG, JPEG, GIF, or WebP).".to_owned());
        }
    };
    let (w, h) = reader
        .into_dimensions()
        .map_err(|e| format!("Invalid image dimensions: {e}"))?;
    if w == 0 || h == 0 || w > MAX_SOURCE_DIMENSION || h > MAX_SOURCE_DIMENSION {
        return Err(format!(
            "Image dimensions {w}x{h} exceed allowed bounds (1..={MAX_SOURCE_DIMENSION})."
        ));
    }
    Ok((w, h, mime.to_owned()))
}

/// Decodes compressed PNG/JPEG/GIF/WebP bytes off-thread into a BGRA `Arc<RenderImage>`.
///
/// Rejects decompression bombs, caps animated frames, downscales oversized assets to `max_edge_px`,
/// and performs the RGBA -> BGRA channel swap required by GPUI `0.2.2`.
pub fn decode_bytes_to_render_image(
    bytes: &[u8],
    max_edge_px: u32,
) -> Result<(Arc<RenderImage>, usize), String> {
    if bytes.is_empty() || bytes.len() > MAX_DECODE_INPUT_BYTES {
        return Err("Image payload empty or exceeds 16 MB decode limit.".to_owned());
    }

    let reader = ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .map_err(|e| format!("Image format probe failed: {e}"))?;
    let format = reader
        .format()
        .ok_or_else(|| "Unrecognized image format.".to_owned())?;

    let (w, h) = reader
        .into_dimensions()
        .map_err(|e| format!("Image dimension probe failed: {e}"))?;
    if w == 0 || h == 0 || w > MAX_SOURCE_DIMENSION || h > MAX_SOURCE_DIMENSION {
        return Err(format!(
            "Image dimensions {w}x{h} exceed safety cap ({MAX_SOURCE_DIMENSION}px)."
        ));
    }

    let mut frames: Vec<Frame> = match format {
        ImageFormat::Gif => {
            let decoder = GifDecoder::new(Cursor::new(bytes))
                .map_err(|e| format!("GIF decode failed: {e}"))?;
            let mut out = Vec::new();
            for frame_res in decoder.into_frames().take(MAX_ANIMATION_FRAMES) {
                let frame = frame_res.map_err(|e| format!("GIF frame decode failed: {e}"))?;
                out.push(resize_and_swizzle_frame(frame, max_edge_px));
            }
            out
        }
        ImageFormat::WebP => {
            let mut decoder = WebPDecoder::new(Cursor::new(bytes))
                .map_err(|e| format!("WebP decode failed: {e}"))?;
            if decoder.has_animation() {
                let _ = decoder.set_background_color(Rgba([0, 0, 0, 0]));
                let mut out = Vec::new();
                for frame_res in decoder.into_frames().take(MAX_ANIMATION_FRAMES) {
                    let frame = frame_res.map_err(|e| format!("WebP frame decode failed: {e}"))?;
                    out.push(resize_and_swizzle_frame(frame, max_edge_px));
                }
                out
            } else {
                let rgba = DynamicImage::from_decoder(decoder)
                    .map_err(|e| format!("WebP static decode failed: {e}"))?
                    .into_rgba8();
                vec![resize_and_swizzle_rgba(rgba, max_edge_px)]
            }
        }
        _ => {
            let rgba = image::load_from_memory_with_format(bytes, format)
                .map_err(|e| format!("Image decode failed: {e}"))?
                .into_rgba8();
            vec![resize_and_swizzle_rgba(rgba, max_edge_px)]
        }
    };

    if frames.is_empty() {
        return Err("Decoded image contained zero frames.".to_owned());
    }

    let approx_bytes: usize = frames.iter().map(|f| f.buffer().as_raw().len()).sum();
    let render_img = Arc::new(RenderImage::new(std::mem::take(&mut frames)));
    Ok((render_img, approx_bytes))
}

fn resize_and_swizzle_frame(frame: Frame, max_edge_px: u32) -> Frame {
    let delay = frame.delay();
    let resized = downscale_if_needed(frame.into_buffer(), max_edge_px);
    let bgra = rgba_to_bgra(resized);
    Frame::from_parts(bgra, 0, 0, delay)
}

fn resize_and_swizzle_rgba(rgba: RgbaImage, max_edge_px: u32) -> Frame {
    let resized = downscale_if_needed(rgba, max_edge_px);
    let bgra = rgba_to_bgra(resized);
    Frame::new(bgra)
}

fn downscale_if_needed(rgba: RgbaImage, max_edge_px: u32) -> RgbaImage {
    let (w, h) = rgba.dimensions();
    if max_edge_px == 0 || (w <= max_edge_px && h <= max_edge_px) {
        return rgba;
    }
    let scale = (max_edge_px as f32) / (w.max(h) as f32);
    let new_w = ((w as f32) * scale).round().max(1.0) as u32;
    let new_h = ((h as f32) * scale).round().max(1.0) as u32;
    image::imageops::resize(&rgba, new_w, new_h, FilterType::Triangle)
}

fn rgba_to_bgra(mut rgba: RgbaImage) -> RgbaImage {
    for pixel in rgba.as_chunks_mut::<4>().0 {
        pixel.swap(0, 2);
    }
    rgba
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use image::{ImageFormat, Rgba, RgbaImage};

    use super::{decode_bytes_to_render_image, probe_image_dimensions};

    fn encode_test_png(w: u32, h: u32, r: u8, g: u8, b: u8, a: u8) -> Vec<u8> {
        let img = RgbaImage::from_pixel(w, h, Rgba([r, g, b, a]));
        let mut buf = Vec::new();
        img.write_to(&mut Cursor::new(&mut buf), ImageFormat::Png)
            .expect("encode png");
        buf
    }

    #[test]
    fn background_image_decoder_decodes_png_and_clamps_oversized_dimensions() {
        let small_png = encode_test_png(16, 8, 250, 10, 20, 255);
        let (pw, ph, mime) = probe_image_dimensions(&small_png).expect("probe");
        assert_eq!((pw, ph), (16, 8));
        assert_eq!(mime, "image/png");

        let (render_img, approx) = decode_bytes_to_render_image(&small_png, 256).expect("decode");
        assert_eq!(render_img.frame_count(), 1);
        assert_eq!(approx, 16 * 8 * 4);
        // Verify RGBA -> BGRA channel swap (B=20, G=10, R=250, A=255)
        let bytes = render_img.as_bytes(0).expect("frame 0");
        assert_eq!(&bytes[0..4], &[20, 10, 250, 255]);

        // Oversized 600x300 image is clamped cleanly to max_edge_px = 128 (128x64)
        let large_png = encode_test_png(600, 300, 255, 255, 255, 255);
        let (clamped, clamped_bytes) =
            decode_bytes_to_render_image(&large_png, 128).expect("decode large");
        let sz = clamped.size(0);
        assert_eq!(i32::from(sz.width), 128);
        assert_eq!(i32::from(sz.height), 64);
        assert_eq!(clamped_bytes, 128 * 64 * 4);
    }

    #[test]
    fn rejects_invalid_or_empty_image_bytes() {
        assert!(decode_bytes_to_render_image(&[], 128).is_err());
        assert!(decode_bytes_to_render_image(b"not-an-image", 128).is_err());
        assert!(probe_image_dimensions(b"not-an-image").is_err());
    }
}
