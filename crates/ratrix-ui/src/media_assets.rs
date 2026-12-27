//! Non-blocking off-thread image decoding and bounded GPU sprite-atlas LRU (`gpui = "=0.3.0"`).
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
use ratrix_core::{AttachmentMeta, TimelineEventItem, TimelinePayload};

/// Maximum decoded pixel buffer budget retained in the foreground GPU atlas (`16 MB`).
pub const MAX_DECODED_BYTES_BUDGET: usize = 16 * 1024 * 1024;

/// Maximum number of decoded `RenderImage` entries retained simultaneously.
pub const MAX_CACHED_IMAGES: usize = 192;

/// Maximum decoded bytes collected for a single animated GIF/WebP asset (`4 MB`).
pub const MAX_SINGLE_ANIMATION_BYTES: usize = 4 * 1024 * 1024;

/// Maximum number of `Failed` entries retained so broken URLs cannot grow the cache unboundedly.
pub const MAX_FAILED_ENTRIES: usize = 128;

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
    Failed {
        reason: String,
        seq: u64,
    },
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
            Some(MediaAssetEntry::Failed { .. }) => 3,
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
            Some(MediaAssetEntry::Failed { reason, .. }) => MediaAssetView::Failed(reason.as_str()),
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

    /// Records a fetch or decode failure so rows fall back cleanly without retrying every frame,
    /// evicting any previously ready GPU texture via `cx.drop_image`.
    pub fn mark_failed(
        &mut self,
        mxc_uri: &str,
        reason: String,
        window: Option<&mut Window>,
        cx: &mut App,
    ) {
        self.mark_failed_with(mxc_uri, reason, |image| {
            cx.drop_image(image, window);
        });
    }

    fn mark_failed_with(
        &mut self,
        mxc_uri: &str,
        reason: String,
        drop_fn: impl FnOnce(Arc<RenderImage>),
    ) {
        if let Some(MediaAssetEntry::Ready {
            image,
            approx_bytes,
            ..
        }) = self.entries.remove(mxc_uri)
        {
            self.total_bytes = self.total_bytes.saturating_sub(approx_bytes);
            drop_fn(image);
        }
        self.clock = self.clock.saturating_add(1);
        let seq = self.clock;
        self.entries
            .insert(mxc_uri.to_owned(), MediaAssetEntry::Failed { reason, seq });
        self.enforce_failed_cap();
    }

    fn enforce_failed_cap(&mut self) {
        loop {
            let failed_count = self
                .entries
                .values()
                .filter(|v| matches!(v, MediaAssetEntry::Failed { .. }))
                .count();
            if failed_count <= MAX_FAILED_ENTRIES {
                break;
            }
            let Some(victim_key) = self
                .entries
                .iter()
                .filter_map(|(k, v)| match v {
                    MediaAssetEntry::Failed { seq, .. } => Some((k.clone(), *seq)),
                    _ => None,
                })
                .min_by_key(|(k, seq)| (*seq, k.clone()))
                .map(|(k, _)| k)
            else {
                break;
            };
            self.entries.remove(&victim_key);
        }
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
        self.insert_ready_with(mxc_uri, image, approx_bytes, |img| {
            cx.drop_image(img, window.as_deref_mut());
        });
    }

    fn insert_ready_with(
        &mut self,
        mxc_uri: String,
        image: Arc<RenderImage>,
        approx_bytes: usize,
        mut drop_fn: impl FnMut(Arc<RenderImage>),
    ) {
        if let Some(MediaAssetEntry::Ready {
            image: old_img,
            approx_bytes: old_bytes,
            ..
        }) = self.entries.remove(&mxc_uri)
        {
            self.total_bytes = self.total_bytes.saturating_sub(old_bytes);
            drop_fn(old_img);
        }

        self.clock = self.clock.saturating_add(1);
        self.total_bytes = self.total_bytes.saturating_add(approx_bytes);
        let inserted_key = mxc_uri.clone();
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
                    MediaAssetEntry::Ready { last_used, .. } if *k != inserted_key => {
                        Some((k, *last_used))
                    }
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
                drop_fn(evicted);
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

    /// Removes every entry whose key matches `predicate`, freeing GPU atlas tiles for `Ready`
    /// entries via `cx.drop_image` and updating `total_bytes`. Returns the number of entries removed.
    pub fn evict_where(
        &mut self,
        predicate: impl FnMut(&str) -> bool,
        mut window: Option<&mut Window>,
        cx: &mut App,
    ) -> usize {
        self.evict_where_with(predicate, |img| {
            cx.drop_image(img, window.as_deref_mut());
        })
    }

    fn evict_where_with(
        &mut self,
        mut predicate: impl FnMut(&str) -> bool,
        mut drop_fn: impl FnMut(Arc<RenderImage>),
    ) -> usize {
        let keys: Vec<String> = self
            .entries
            .keys()
            .filter(|k| predicate(k.as_str()))
            .cloned()
            .collect();
        let mut removed = 0;
        for key in keys {
            if let Some(entry) = self.entries.remove(&key) {
                removed += 1;
                if let MediaAssetEntry::Ready {
                    image,
                    approx_bytes,
                    ..
                } = entry
                {
                    self.total_bytes = self.total_bytes.saturating_sub(approx_bytes);
                    drop_fn(image);
                }
            }
        }
        removed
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
        ImageFormat::Bmp => "image/bmp",
        ImageFormat::Ico => "image/x-icon",
        ImageFormat::Tga => "image/x-tga",
        ImageFormat::Pnm => "image/x-portable-anymap",
        ImageFormat::Qoi => "image/qoi",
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
/// and performs the RGBA -> BGRA channel swap required by GPUI `0.3.0`.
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
                let frame = resize_and_swizzle_frame(frame, max_edge_px);
                if !push_frame_within_cap(&mut out, frame, MAX_SINGLE_ANIMATION_BYTES) {
                    break;
                }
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
                    let frame = resize_and_swizzle_frame(frame, max_edge_px);
                    if !push_frame_within_cap(&mut out, frame, MAX_SINGLE_ANIMATION_BYTES) {
                        break;
                    }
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

/// Appends `frame` only if the accumulated decoded bytes stay within `max_bytes`, always
/// accepting the first frame so an oversized animation still renders as a still image.
fn push_frame_within_cap(frames: &mut Vec<Frame>, frame: Frame, max_bytes: usize) -> bool {
    let current: usize = frames.iter().map(|f| f.buffer().as_raw().len()).sum();
    let next = frame.buffer().as_raw().len();
    if !frames.is_empty() && current.saturating_add(next) > max_bytes {
        return false;
    }
    frames.push(frame);
    true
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

/// Decodes a converted avatar payload (`PNG`, `JPEG`, or animated `GIF`) into a paired
/// `(square_render_image, circular_masked_render_image)` for live preview inside the Avatar
/// Converter mini-tool while keeping GPUI container borders strictly `0px` monochrome.
pub fn decode_avatar_preview_pair(
    bytes: &[u8],
    edge_px: u32,
) -> Result<(Arc<RenderImage>, Arc<RenderImage>), String> {
    let target = edge_px.clamp(32, 256);
    let reader = ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .map_err(|e| format!("Avatar preview header probe failed: {e}"))?;
    let format = reader
        .format()
        .ok_or_else(|| "Avatar preview has unrecognized format.".to_owned())?;

    let mut square_frames: Vec<Frame> = match format {
        ImageFormat::Gif => {
            let decoder = GifDecoder::new(Cursor::new(bytes))
                .map_err(|e| format!("Avatar GIF preview decode failed: {e}"))?;
            let mut out = Vec::new();
            for frame_res in decoder.into_frames().take(MAX_ANIMATION_FRAMES) {
                let frame =
                    frame_res.map_err(|e| format!("Avatar GIF preview frame failed: {e}"))?;
                let delay = frame.delay();
                let resized = downscale_if_needed(frame.into_buffer(), target);
                let frame_bgra = Frame::from_parts(rgba_to_bgra(resized), 0, 0, delay);
                if !push_frame_within_cap(&mut out, frame_bgra, MAX_SINGLE_ANIMATION_BYTES) {
                    break;
                }
            }
            out
        }
        _ => {
            let rgba = image::load_from_memory_with_format(bytes, format)
                .map_err(|e| format!("Avatar preview decode failed: {e}"))?
                .into_rgba8();
            let resized = downscale_if_needed(rgba, target);
            vec![Frame::new(rgba_to_bgra(resized))]
        }
    };

    if square_frames.is_empty() {
        return Err("Avatar preview contained zero frames.".to_owned());
    }

    let circle_frames: Vec<Frame> = square_frames
        .iter()
        .map(|frame| {
            let mut masked = frame.buffer().clone();
            apply_circular_alpha_mask(&mut masked);
            Frame::from_parts(masked, 0, 0, frame.delay())
        })
        .collect();

    Ok((
        Arc::new(RenderImage::new(std::mem::take(&mut square_frames))),
        Arc::new(RenderImage::new(circle_frames)),
    ))
}

/// Applies an antialiased circular alpha mask in-place to an RGBA/BGRA image buffer so circular
/// avatar previews render crisply inside sharp `0px` monochrome frames.
fn apply_circular_alpha_mask(img: &mut RgbaImage) {
    let (w, h) = img.dimensions();
    if w == 0 || h == 0 {
        return;
    }
    let cx = (w as f32) * 0.5;
    let cy = (h as f32) * 0.5;
    let radius = (w.min(h) as f32) * 0.5 - 0.5;
    let inner = (radius - 1.0).max(0.0);

    for (x, y, px) in img.enumerate_pixels_mut() {
        let dx = (x as f32 + 0.5) - cx;
        let dy = (y as f32 + 0.5) - cy;
        let dist = (dx * dx + dy * dy).sqrt();
        if dist >= radius {
            px.0[3] = 0;
        } else if dist > inner {
            let coverage = (radius - dist).clamp(0.0, 1.0);
            px.0[3] = ((f32::from(px.0[3]) * coverage).round()) as u8;
        }
    }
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

/// Returns `true` when `meta` represents an audio / voice-note attachment by MIME type or filename.
pub fn is_audio_attachment(meta: &AttachmentMeta) -> bool {
    let base_mime = meta
        .mime_type
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    if base_mime.starts_with("audio/") {
        return true;
    }

    let lower_name = meta.filename.trim().to_ascii_lowercase();
    [".ogg", ".opus", ".mp3", ".wav", ".flac"]
        .iter()
        .any(|ext| lower_name.ends_with(ext))
}

/// Formats millisecond durations as `MM:SS` (or `H:MM:SS` when `>= 1 hour`).
pub fn format_media_duration_ms(ms: u64) -> String {
    let total_secs = ms / 1_000;
    let secs = total_secs % 60;
    let mins = (total_secs / 60) % 60;
    let hours = total_secs / 3_600;
    if hours > 0 {
        format!("{hours}:{mins:02}:{secs:02}")
    } else {
        format!("{mins:02}:{secs:02}")
    }
}

fn percent_encode_matrix_segment(raw: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(raw.len());
    for &b in raw.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(char::from(b));
        } else {
            out.push('%');
            out.push(char::from(HEX[usize::from(b >> 4)]));
            out.push(char::from(HEX[usize::from(b & 0x0F)]));
        }
    }
    out
}

/// Builds a spec-valid `https://matrix.to/#/...` permalink for a room + event ID.
pub fn build_matrix_permalink(room_id: &str, event_id: &str) -> String {
    let encoded_room = percent_encode_matrix_segment(room_id.trim());
    let encoded_event = percent_encode_matrix_segment(event_id.trim());
    format!("https://matrix.to/#/{encoded_room}/{encoded_event}")
}

/// Extracts copyable text for a timeline message (`None` for redacted or UTD items).
pub fn extract_copyable_message_text(msg: &TimelineEventItem) -> Option<String> {
    match &msg.payload {
        TimelinePayload::Text { body, .. } => Some(body.clone()),
        TimelinePayload::Sticker(meta) => Some(meta.body.clone()),
        TimelinePayload::Attachment(meta) => Some(meta.filename.clone()),
        TimelinePayload::UnableToDecrypt { .. }
        | TimelinePayload::SystemPinNotice { .. }
        | TimelinePayload::SystemCallNotice { .. }
        | TimelinePayload::Redacted => None,
    }
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use image::{ImageFormat, Rgba, RgbaImage};

    use super::*;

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

    #[test]
    fn audio_attachment_detection_checks_mime_parameters_and_extensions() {
        use ratrix_core::AttachmentMeta;
        let mk = |filename: &str, mime_type: &str| AttachmentMeta {
            filename: filename.to_owned(),
            mime_type: mime_type.to_owned(),
            size_bytes: None,
            is_encrypted: false,
            width: None,
            height: None,
        };

        assert!(is_audio_attachment(&mk(
            "voice.bin",
            "audio/ogg; codecs=opus"
        )));
        assert!(is_audio_attachment(&mk(
            "voice.OPUS",
            "application/octet-stream"
        )));
        assert!(is_audio_attachment(&mk("track.flac", "")));
        assert!(is_audio_attachment(&mk(
            "clip.wav",
            "application/octet-stream"
        )));
        assert!(is_audio_attachment(&mk(
            "song.mp3",
            "application/octet-stream"
        )));
        assert!(!is_audio_attachment(&mk("photo.png", "image/png")));
        assert!(!is_audio_attachment(&mk(
            "archive.tar.gz",
            "application/gzip"
        )));
    }

    #[test]
    fn formats_media_durations_in_mm_ss_and_h_mm_ss() {
        assert_eq!(format_media_duration_ms(0), "00:00");
        assert_eq!(format_media_duration_ms(12_400), "00:12");
        assert_eq!(format_media_duration_ms(64_000), "01:04");
        assert_eq!(format_media_duration_ms(3_661_000), "1:01:01");
    }

    #[test]
    fn builds_spec_valid_matrix_to_permalink_roundtripping_room_id() {
        let url = build_matrix_permalink("!room_1:matrix.org", "$ev/1+2:matrix.org");
        assert_eq!(
            url,
            "https://matrix.to/#/%21room_1%3Amatrix.org/%24ev%2F1%2B2%3Amatrix.org"
        );
        let parsed = ratrix_core::parse_matrix_join_target(&url).expect("parse matrix.to");
        assert_eq!(parsed.room_id_or_alias, "!room_1:matrix.org");
    }

    #[test]
    fn extracts_copyable_text_for_supported_payloads_only() {
        use ratrix_core::{
            AttachmentMeta, DeliveryState, StickerMeta, TimelineEventItem, TimelinePayload,
        };
        use std::collections::BTreeMap;
        let mk_msg = |payload: TimelinePayload| TimelineEventItem {
            event_id: "$ev1".to_owned(),
            room_id: "!r1:matrix.org".to_owned(),
            sender: "@alice:matrix.org".to_owned(),
            sender_display_name: None,
            timestamp_ms: 0,
            formatted_time: "00:00".to_owned(),
            payload,
            in_reply_to: None,
            thread_root_id: None,
            thread_summary: None,
            reactions: Vec::new(),
            is_encrypted: false,
            delivery: DeliveryState::Sent,
            is_edited: false,
            latest_edit_ts_ms: None,
        };

        assert_eq!(
            super::extract_copyable_message_text(&mk_msg(TimelinePayload::Text {
                body: "hello world".to_owned(),
                inline_emotes: BTreeMap::new(),
            })),
            Some("hello world".to_owned())
        );
        assert_eq!(
            super::extract_copyable_message_text(&mk_msg(TimelinePayload::Sticker(StickerMeta {
                body: "cat_wave".to_owned(),
                mxc_uri: "mxc://example.org/1".to_owned(),
                mime_type: "image/png".to_owned(),
                width: None,
                height: None,
            }))),
            Some("cat_wave".to_owned())
        );
        assert_eq!(
            super::extract_copyable_message_text(&mk_msg(TimelinePayload::Attachment(
                AttachmentMeta {
                    filename: "voice.ogg".to_owned(),
                    mime_type: "audio/ogg".to_owned(),
                    size_bytes: None,
                    is_encrypted: true,
                    width: None,
                    height: None,
                }
            ))),
            Some("voice.ogg".to_owned())
        );
        assert_eq!(
            super::extract_copyable_message_text(&mk_msg(TimelinePayload::Redacted)),
            None
        );
        assert_eq!(
            super::extract_copyable_message_text(&mk_msg(TimelinePayload::UnableToDecrypt {
                session_id: None
            })),
            None
        );
    }

    #[test]
    fn mark_failed_evicts_ready_render_image_via_drop_callback() {
        let png = encode_test_png(8, 8, 255, 255, 255, 255);
        let (render_img, approx_bytes) = decode_bytes_to_render_image(&png, 64).expect("decode");
        let mut cache = UiImageCache::new();
        cache.total_bytes = approx_bytes;
        cache.entries.insert(
            "mxc://matrix.org/av1".to_owned(),
            MediaAssetEntry::Ready {
                image: render_img.clone(),
                approx_bytes,
                last_used: 1,
            },
        );

        let mut dropped = Vec::new();
        cache.mark_failed_with("mxc://matrix.org/av1", "network err".to_owned(), |img| {
            dropped.push(img);
        });

        assert_eq!(dropped.len(), 1);
        assert!(Arc::ptr_eq(&dropped[0], &render_img));
        assert_eq!(cache.total_bytes, 0);
        assert!(matches!(
            cache.lookup("mxc://matrix.org/av1"),
            MediaAssetView::Failed("network err")
        ));
    }

    #[test]
    fn push_frame_within_cap_stops_on_animation_ceiling_keeping_first_frame() {
        let mk =
            |w: u32, h: u32, v: u8| Frame::new(RgbaImage::from_pixel(w, h, Rgba([v, v, v, 255])));
        let cap = 2 * 4 * 4 * 4; // room for two 4x4 frames
        let mut frames = Vec::new();
        assert!(push_frame_within_cap(&mut frames, mk(4, 4, 1), cap));
        assert!(push_frame_within_cap(&mut frames, mk(4, 4, 2), cap)); // exactly cap
        assert!(!push_frame_within_cap(&mut frames, mk(4, 4, 3), cap)); // over cap
        assert_eq!(frames.len(), 2);

        // Oversized first frame is still kept so the asset renders as a still image.
        let mut single = Vec::new();
        let cap = 4 * 4 * 4; // one 4x4 frame
        assert!(push_frame_within_cap(&mut single, mk(8, 8, 9), cap));
        assert!(!push_frame_within_cap(&mut single, mk(8, 8, 10), cap));
        assert_eq!(single.len(), 1);
    }

    #[test]
    fn failed_entry_cap_evicts_oldest_failed_entries() {
        let mut cache = UiImageCache::new();
        for i in 0..(MAX_FAILED_ENTRIES + 10) {
            cache.clock += 1;
            let seq = cache.clock;
            cache.entries.insert(
                format!("mxc://matrix.org/broken/{i}"),
                MediaAssetEntry::Failed {
                    reason: "404".to_owned(),
                    seq,
                },
            );
        }
        // Inserting through mark_failed_with also enforces the cap.
        cache.mark_failed_with("mxc://matrix.org/broken/extra", "410".to_owned(), |_| {});
        assert!(cache.len() <= MAX_FAILED_ENTRIES);
        assert_eq!(cache.state_tag("mxc://matrix.org/broken/0"), 0);
        assert_eq!(cache.state_tag("mxc://matrix.org/broken/extra"), 3);
    }

    #[test]
    fn insert_ready_never_self_evicts_oversized_entry() {
        let png = encode_test_png(8, 8, 255, 255, 255, 255);
        let (small_img, small_bytes) = decode_bytes_to_render_image(&png, 64).expect("decode");
        let mut cache = UiImageCache::with_limits(8, 1024);
        let mut dropped = Vec::new();

        cache.insert_ready_with("mxc://h/small".to_owned(), small_img.clone(), 512, |img| {
            dropped.push(img)
        });
        assert_eq!(cache.state_tag("mxc://h/small"), 2);

        // Inserting a single entry larger than the budget evicts the older entry but keeps itself.
        cache.insert_ready_with(
            "mxc://h/huge".to_owned(),
            small_img.clone(),
            small_bytes.clamp(2048, 4096),
            |img| dropped.push(img),
        );
        assert_eq!(cache.state_tag("mxc://h/huge"), 2);
        assert_eq!(cache.state_tag("mxc://h/small"), 0);
        assert_eq!(dropped.len(), 1);
        assert!(Arc::ptr_eq(&dropped[0], &small_img));
        assert_eq!(cache.len(), 1);
    }

    #[test]
    fn evict_where_drops_matching_ready_images_and_zeroes_total_bytes() {
        let png = encode_test_png(8, 8, 255, 255, 255, 255);
        let (img_a, bytes_a) = decode_bytes_to_render_image(&png, 64).expect("decode");
        let (img_b, bytes_b) = decode_bytes_to_render_image(&png, 64).expect("decode");
        let mut cache = UiImageCache::new();
        cache.clock += 1;
        let seq1 = cache.clock;
        cache.total_bytes = bytes_a + bytes_b;
        cache.entries.insert(
            "!roomA\u{001F}$ev1".to_owned(),
            MediaAssetEntry::Ready {
                image: img_a.clone(),
                approx_bytes: bytes_a,
                last_used: 1,
            },
        );
        cache.entries.insert(
            "!roomB\u{001F}$ev2".to_owned(),
            MediaAssetEntry::Ready {
                image: img_b.clone(),
                approx_bytes: bytes_b,
                last_used: 2,
            },
        );
        let _ = seq1;
        cache.entries.insert(
            "!roomA\u{001F}$ev3".to_owned(),
            MediaAssetEntry::Failed {
                reason: "404".to_owned(),
                seq: 99,
            },
        );

        let mut dropped = Vec::new();
        let removed = cache.evict_where_with(
            |k| !k.starts_with("!roomA\u{001F}"),
            |img| dropped.push(img),
        );
        assert_eq!(removed, 1);
        assert_eq!(dropped.len(), 1);
        assert!(Arc::ptr_eq(&dropped[0], &img_b));
        assert_eq!(cache.total_bytes(), bytes_a);
        assert_eq!(cache.state_tag("!roomA\u{001F}$ev1"), 2);
        assert_eq!(cache.state_tag("!roomB\u{001F}$ev2"), 0);

        let removed_rest =
            cache.evict_where_with(|k| k.starts_with("!roomA\u{001F}"), |img| dropped.push(img));
        assert_eq!(removed_rest, 2);
        assert_eq!(cache.total_bytes(), 0);
        assert!(cache.is_empty());
        assert_eq!(dropped.len(), 2);
    }

    #[test]
    fn decode_avatar_preview_pair_masks_circle_and_preserves_gif_animation() {
        // 1. Static opaque PNG -> square stays opaque at corners, circle masks corners to alpha 0
        let png = encode_test_png(64, 64, 240, 120, 40, 255);
        let (sq, circ) = decode_avatar_preview_pair(&png, 64).expect("preview pair png");
        assert_eq!(sq.frame_count(), 1);
        assert_eq!(circ.frame_count(), 1);
        let sq_bytes = sq.as_bytes(0).expect("sq bytes");
        let circ_bytes = circ.as_bytes(0).expect("circ bytes");
        // Corner (0,0): opaque in square (BGRA: 40,120,240,255), transparent in circle (alpha=0)
        assert_eq!(&sq_bytes[0..4], &[40, 120, 240, 255]);
        assert_eq!(circ_bytes[3], 0);
        // Center (32,32): opaque in both
        let center_offset = (32 * 64 + 32) * 4;
        assert_eq!(sq_bytes[center_offset + 3], 255);
        assert_eq!(circ_bytes[center_offset + 3], 255);

        // 2. Animated 3-frame GIF -> both square and circular previews retain all 3 frames
        let mut gif_buf = Vec::new();
        {
            let mut enc = image::codecs::gif::GifEncoder::new(&mut gif_buf);
            let frames = (0..3)
                .map(|i| {
                    Frame::from_parts(
                        RgbaImage::from_pixel(32, 32, Rgba([i * 70, 100, 200, 255])),
                        0,
                        0,
                        image::Delay::from_numer_denom_ms(60, 1),
                    )
                })
                .collect::<Vec<_>>();
            enc.encode_frames(frames).expect("encode gif");
        }
        let (anim_sq, anim_circ) =
            decode_avatar_preview_pair(&gif_buf, 64).expect("preview pair gif");
        assert_eq!(anim_sq.frame_count(), 3);
        assert_eq!(anim_circ.frame_count(), 3);
        assert_eq!(anim_circ.as_bytes(2).expect("frame 2")[3], 0);
    }
}
