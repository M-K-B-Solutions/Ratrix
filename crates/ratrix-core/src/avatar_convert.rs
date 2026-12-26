//! Pure-Rust universal image & animated GIF/WebP/SVG to Matrix avatar converter.
//!
//! Performs magic-byte format sniffing (never trusting filename extensions), enforces strict
//! decompression-bomb limits before pixel allocation, normalizes any pixel format to 8-bit RGBA,
//! applies square `Cover` or `Contain` framing, preserves animated GIF/WebP timelines when
//! requested, and guarantees output strictly under the Matrix homeserver upload budget.

use std::{
    io::Cursor,
    path::{Path, PathBuf},
};

use image::{
    codecs::{
        gif::{GifDecoder, GifEncoder, Repeat},
        jpeg::JpegEncoder,
        png::{CompressionType, FilterType as PngFilterType, PngEncoder},
        webp::WebPDecoder,
    },
    imageops::{self, FilterType},
    AnimationDecoder, Delay, DynamicImage, Frame, ImageEncoder, ImageFormat, ImageReader, Rgba,
    RgbaImage,
};
use serde::{Deserialize, Serialize};

/// Maximum raw input file size accepted by the avatar converter (`16 MiB`).
pub const MAX_AVATAR_INPUT_BYTES: usize = 16 * 1024 * 1024;

/// Maximum source width or height accepted before rejecting decompression bombs (`16384 px`).
pub const MAX_AVATAR_SOURCE_DIMENSION: u32 = 16_384;

/// Maximum source total pixel count (`64 MP`) accepted before pixel buffer allocation.
pub const MAX_AVATAR_SOURCE_PIXELS: u64 = 64_000_000;

/// Default target output byte cap (`2 MiB`) safe across Matrix homeserver media repos.
pub const DEFAULT_MAX_AVATAR_OUTPUT_BYTES: usize = 2 * 1024 * 1024;

/// Default square output edge for static avatars (`512x512`).
pub const DEFAULT_STATIC_AVATAR_SIZE: u32 = 512;

/// Default square output edge for animated GIF avatars (`256x256`).
pub const DEFAULT_ANIMATED_AVATAR_SIZE: u32 = 256;

/// Maximum number of frames preserved in an animated avatar before clean temporal decimation.
pub const MAX_ANIMATED_AVATAR_FRAMES: usize = 90;

/// Minimum frame delay clamped for animated GIFs (20 ms = 50 fps) so 0-delay GIFs play smoothly.
const MIN_GIF_FRAME_DELAY_MS: u32 = 20;

/// Dark matte background (`#0A0A0A`) used when compositing transparent avatars to JPEG fallback
/// or opaque contain padding.
const DARK_MATTE_RGB: [u8; 3] = [0x0A, 0x0A, 0x0A];

/// Square framing strategy applied when normalizing arbitrary aspect ratios.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum AvatarCropMode {
    /// Center-crop to fill the full square edge-to-edge (no letterboxing).
    #[default]
    Cover,
    /// Fit the entire image inside the square with transparent/dark padding.
    Contain,
}

impl AvatarCropMode {
    #[inline]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Cover => "COVER",
            Self::Contain => "CONTAIN",
        }
    }
}

/// Configuration for [`convert_avatar_bytes`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct AvatarConvertOptions {
    pub crop_mode: AvatarCropMode,
    /// When `true` and the input has multiple animation frames, outputs an animated `image/gif`.
    /// When `false`, extracts frame 0 and outputs a static `image/png` (or JPEG fallback).
    pub preserve_animation: bool,
    pub static_size: u32,
    pub animated_size: u32,
    pub max_output_bytes: usize,
}

impl Default for AvatarConvertOptions {
    fn default() -> Self {
        Self {
            crop_mode: AvatarCropMode::Cover,
            preserve_animation: true,
            static_size: DEFAULT_STATIC_AVATAR_SIZE,
            animated_size: DEFAULT_ANIMATED_AVATAR_SIZE,
            max_output_bytes: DEFAULT_MAX_AVATAR_OUTPUT_BYTES,
        }
    }
}

/// Format detected purely from magic bytes (never file extension).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum DetectedAvatarFormat {
    Png,
    Jpeg,
    Gif,
    WebP,
    Bmp,
    Ico,
    Tga,
    Pnm,
    Qoi,
    Svg,
}

impl DetectedAvatarFormat {
    #[inline]
    pub const fn short_label(self) -> &'static str {
        match self {
            Self::Png => "PNG",
            Self::Jpeg => "JPEG",
            Self::Gif => "GIF",
            Self::WebP => "WEBP",
            Self::Bmp => "BMP",
            Self::Ico => "ICO",
            Self::Tga => "TGA",
            Self::Pnm => "PNM",
            Self::Qoi => "QOI",
            Self::Svg => "SVG",
        }
    }

    #[inline]
    pub const fn to_image_format(self) -> Option<ImageFormat> {
        match self {
            Self::Png => Some(ImageFormat::Png),
            Self::Jpeg => Some(ImageFormat::Jpeg),
            Self::Gif => Some(ImageFormat::Gif),
            Self::WebP => Some(ImageFormat::WebP),
            Self::Bmp => Some(ImageFormat::Bmp),
            Self::Ico => Some(ImageFormat::Ico),
            Self::Tga => Some(ImageFormat::Tga),
            Self::Pnm => Some(ImageFormat::Pnm),
            Self::Qoi => Some(ImageFormat::Qoi),
            Self::Svg => None,
        }
    }
}

/// Ready-to-upload avatar payload + preview PNG bytes + diagnostic metadata.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConvertedAvatar {
    /// Matrix-compatible upload payload (`image/png`, `image/jpeg`, or `image/gif`).
    pub bytes: Vec<u8>,
    pub mime_type: String,
    pub width: u32,
    pub height: u32,
    pub is_animated: bool,
    pub frame_count: usize,
    pub source_is_animated: bool,
    pub original_format: DetectedAvatarFormat,
    pub original_width: u32,
    pub original_height: u32,
    pub original_size_bytes: usize,
    pub output_size_bytes: usize,
    /// Guaranteed crisp static PNG bytes of frame 0 for immediate UI fallback / circular preview.
    pub preview_png_bytes: Vec<u8>,
}

/// Normalizes a local filesystem path returned from OS file portals (`xdg-desktop-portal`,
/// `zenity`, `kdialog`, drag-and-drop `text/uri-list`) or user input.
///
/// Decodes `file://` and `file://localhost/` URIs including percent-encoded UTF-8 sequences
/// (e.g. `%20` -> space), trims surrounding whitespace/quotes, and preserves native paths.
pub fn normalize_local_file_path(raw: &str) -> Result<PathBuf, String> {
    let trimmed = raw.trim().trim_matches('\0');
    if trimmed.is_empty() {
        return Err("Selected file path is empty.".to_owned());
    }

    // Handle `file://` URI scheme (case-insensitive).
    if trimmed.len() >= 7 && trimmed[..7].eq_ignore_ascii_case("file://") {
        let rest = &trimmed[7..];
        let path_part = if let Some(after_localhost) = rest
            .strip_prefix("localhost/")
            .or_else(|| rest.strip_prefix("LOCALHOST/"))
        {
            format!("/{after_localhost}")
        } else if rest.starts_with('/') {
            rest.to_owned()
        } else {
            return Err(format!(
                "Unsupported remote file URI (expected local file:// path): `{trimmed}`"
            ));
        };

        // Strip optional query/fragment if a portal appended one.
        let path_no_query = path_part
            .split(['?', '#'])
            .next()
            .unwrap_or(path_part.as_str());
        let decoded = percent_decode_uri_path(path_no_query)?;
        if decoded.is_empty() {
            return Err("Decoded file URI path is empty.".to_owned());
        }

        // Convert Windows file URI `/C:/Users/...` -> `C:/Users/...`.
        let normalized = strip_windows_uri_leading_slash(&decoded);
        return Ok(PathBuf::from(normalized));
    }

    Ok(PathBuf::from(trimmed))
}

/// Convenience wrapper normalizing an existing [`Path`] (e.g. if a portal produced a `PathBuf`
/// containing a literal `file://` URI string).
pub fn normalize_local_pathbuf(path: &Path) -> Result<PathBuf, String> {
    match path.to_str() {
        Some(s) if s.trim().len() >= 7 && s.trim()[..7].eq_ignore_ascii_case("file://") => {
            normalize_local_file_path(s)
        }
        Some(s) if s.trim().is_empty() => Err("Selected file path is empty.".to_owned()),
        _ if path.as_os_str().is_empty() => Err("Selected file path is empty.".to_owned()),
        _ => Ok(path.to_path_buf()),
    }
}

fn strip_windows_uri_leading_slash(decoded: &str) -> &str {
    let bytes = decoded.as_bytes();
    if bytes.len() >= 4
        && bytes[0] == b'/'
        && bytes[1].is_ascii_alphabetic()
        && bytes[2] == b':'
        && (bytes[3] == b'/' || bytes[3] == b'\\')
    {
        &decoded[1..]
    } else {
        decoded
    }
}

fn percent_decode_uri_path(input: &str) -> Result<String, String> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len() {
                return Err("Malformed percent-encoding in file URI.".to_owned());
            }
            let hi = decode_hex_nibble(bytes[i + 1])
                .ok_or_else(|| "Malformed percent-encoding in file URI.".to_owned())?;
            let lo = decode_hex_nibble(bytes[i + 2])
                .ok_or_else(|| "Malformed percent-encoding in file URI.".to_owned())?;
            let byte = (hi << 4) | lo;
            if byte == 0 {
                return Err("File URI contains NUL byte.".to_owned());
            }
            out.push(byte);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).map_err(|_| "File URI is not valid UTF-8.".to_owned())
}

#[inline]
fn decode_hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Sniffs image format strictly from magic bytes (never relying on file extension).
pub fn sniff_avatar_format(bytes: &[u8]) -> Option<DetectedAvatarFormat> {
    if bytes.len() < 4 {
        return None;
    }

    if let Ok(fmt) = image::guess_format(bytes) {
        let mapped = match fmt {
            ImageFormat::Png => Some(DetectedAvatarFormat::Png),
            ImageFormat::Jpeg => Some(DetectedAvatarFormat::Jpeg),
            ImageFormat::Gif => Some(DetectedAvatarFormat::Gif),
            ImageFormat::WebP => Some(DetectedAvatarFormat::WebP),
            ImageFormat::Bmp => Some(DetectedAvatarFormat::Bmp),
            ImageFormat::Ico => Some(DetectedAvatarFormat::Ico),
            ImageFormat::Pnm => Some(DetectedAvatarFormat::Pnm),
            ImageFormat::Qoi => Some(DetectedAvatarFormat::Qoi),
            ImageFormat::Tga => Some(DetectedAvatarFormat::Tga),
            _ => None,
        };
        if mapped.is_some() {
            return mapped;
        }
    }

    if looks_like_svg(bytes) {
        return Some(DetectedAvatarFormat::Svg);
    }

    if looks_like_tga(bytes) {
        return Some(DetectedAvatarFormat::Tga);
    }

    None
}

fn looks_like_svg(bytes: &[u8]) -> bool {
    let prefix_len = bytes.len().min(2048);
    let slice = &bytes[..prefix_len];
    let stripped = slice.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(slice);
    let Ok(text) = std::str::from_utf8(stripped) else {
        return false;
    };
    let trimmed = text.trim_start();
    if !trimmed.starts_with('<') {
        return false;
    }
    let lower = trimmed.to_ascii_lowercase();
    lower.contains("<svg")
}

fn looks_like_tga(bytes: &[u8]) -> bool {
    if bytes.len() < 18 {
        return false;
    }
    // Check TGA v2 footer signature first (`TRUEVISION-XFILE.\0`).
    if bytes.len() >= 44 && &bytes[bytes.len() - 18..] == b"TRUEVISION-XFILE.\0" {
        return true;
    }
    // Fallback strict header check for TGA v1 (no magic bytes in spec):
    // color_map_type in {0, 1}, valid image_type, non-zero dims <= MAX_AVATAR_SOURCE_DIMENSION,
    // valid pixel depth in {8, 15, 16, 24, 32}.
    let color_map_type = bytes[1];
    let image_type = bytes[2];
    let width = u16::from_le_bytes([bytes[12], bytes[13]]) as u32;
    let height = u16::from_le_bytes([bytes[14], bytes[15]]) as u32;
    let bpp = bytes[16];
    let valid_type = matches!(image_type, 1 | 2 | 3 | 9 | 10 | 11);
    let valid_bpp = matches!(bpp, 8 | 15 | 16 | 24 | 32);
    if color_map_type > 1
        || !valid_type
        || !valid_bpp
        || width == 0
        || height == 0
        || width > MAX_AVATAR_SOURCE_DIMENSION
        || height > MAX_AVATAR_SOURCE_DIMENSION
    {
        return false;
    }
    // Ensure it is not plain ASCII text accidentally matching header bytes.
    let mut reader = ImageReader::new(Cursor::new(bytes));
    reader.set_format(ImageFormat::Tga);
    reader.into_dimensions().is_ok()
}

/// Reads an image file from disk (decoding `file://` URIs if present) and converts it via
/// [`convert_avatar_bytes`].
pub fn convert_avatar_file(
    path: &Path,
    options: AvatarConvertOptions,
) -> Result<ConvertedAvatar, String> {
    let normalized = normalize_local_pathbuf(path)?;
    let meta = std::fs::metadata(&normalized)
        .map_err(|e| format!("Could not inspect `{}`: {e}", normalized.display()))?;
    if !meta.is_file() {
        return Err(format!("`{}` is not a regular file.", normalized.display()));
    }
    if meta.len() == 0 {
        return Err("Selected image file is empty (0 bytes).".to_owned());
    }
    if meta.len() > MAX_AVATAR_INPUT_BYTES as u64 {
        return Err(format!(
            "Selected image exceeds the {} MiB maximum input size.",
            MAX_AVATAR_INPUT_BYTES / (1024 * 1024)
        ));
    }
    let bytes = std::fs::read(&normalized)
        .map_err(|e| format!("Could not read `{}`: {e}", normalized.display()))?;
    convert_avatar_bytes(&bytes, options)
}

/// Converts any supported static image, SVG, or animated GIF/WebP into a Matrix-compatible avatar.
pub fn convert_avatar_bytes(
    bytes: &[u8],
    options: AvatarConvertOptions,
) -> Result<ConvertedAvatar, String> {
    if bytes.is_empty() {
        return Err("Selected image is empty (0 bytes).".to_owned());
    }
    if bytes.len() > MAX_AVATAR_INPUT_BYTES {
        return Err(format!(
            "Selected image exceeds the {} MiB maximum input size.",
            MAX_AVATAR_INPUT_BYTES / (1024 * 1024)
        ));
    }
    if options.max_output_bytes < 512 {
        return Err("Output avatar byte limit is too small.".to_owned());
    }

    let format = sniff_avatar_format(bytes).ok_or_else(|| {
        "Unsupported or corrupted image format. Supported: PNG, JPEG, GIF, WebP, BMP, ICO, TGA, PNM, QOI, and SVG."
            .to_owned()
    })?;

    let static_edge = options.static_size.clamp(32, 1024);
    let animated_edge = options.animated_size.clamp(32, 512);

    match format {
        DetectedAvatarFormat::Svg => {
            let (rgba, orig_w, orig_h) = rasterize_svg_avatar(bytes, static_edge)?;
            encode_static_avatar(
                rgba,
                format,
                orig_w,
                orig_h,
                bytes.len(),
                false,
                options.crop_mode,
                static_edge,
                options.max_output_bytes,
            )
        }
        DetectedAvatarFormat::Gif => {
            let (orig_w, orig_h) = probe_and_guard_dimensions(bytes, ImageFormat::Gif)?;
            let decoder = GifDecoder::new(Cursor::new(bytes))
                .map_err(|e| format!("Failed to decode GIF header: {e}"))?;
            let raw_frames = decode_bounded_animation_frames(decoder, orig_w, orig_h)?;
            let source_is_animated = raw_frames.len() > 1;

            if source_is_animated && options.preserve_animation {
                encode_animated_gif_avatar(
                    raw_frames,
                    format,
                    orig_w,
                    orig_h,
                    bytes.len(),
                    options.crop_mode,
                    animated_edge,
                    options.max_output_bytes,
                )
            } else {
                let first = raw_frames
                    .into_iter()
                    .next()
                    .ok_or_else(|| "GIF contained zero frames.".to_owned())?
                    .into_buffer();
                encode_static_avatar(
                    first,
                    format,
                    orig_w,
                    orig_h,
                    bytes.len(),
                    source_is_animated,
                    options.crop_mode,
                    static_edge,
                    options.max_output_bytes,
                )
            }
        }
        DetectedAvatarFormat::WebP => {
            let (orig_w, orig_h) = probe_and_guard_dimensions(bytes, ImageFormat::WebP)?;
            let mut decoder = WebPDecoder::new(Cursor::new(bytes))
                .map_err(|e| format!("Failed to decode WebP header: {e}"))?;
            if decoder.has_animation() {
                let _ = decoder.set_background_color(Rgba([0, 0, 0, 0]));
                let raw_frames = decode_bounded_animation_frames(decoder, orig_w, orig_h)?;
                let source_is_animated = raw_frames.len() > 1;
                if source_is_animated && options.preserve_animation {
                    return encode_animated_gif_avatar(
                        raw_frames,
                        format,
                        orig_w,
                        orig_h,
                        bytes.len(),
                        options.crop_mode,
                        animated_edge,
                        options.max_output_bytes,
                    );
                }
                let first = raw_frames
                    .into_iter()
                    .next()
                    .ok_or_else(|| "WebP animation contained zero frames.".to_owned())?
                    .into_buffer();
                encode_static_avatar(
                    first,
                    format,
                    orig_w,
                    orig_h,
                    bytes.len(),
                    source_is_animated,
                    options.crop_mode,
                    static_edge,
                    options.max_output_bytes,
                )
            } else {
                let rgba = DynamicImage::from_decoder(decoder)
                    .map_err(|e| format!("Failed to decode WebP image: {e}"))?
                    .into_rgba8();
                encode_static_avatar(
                    rgba,
                    format,
                    orig_w,
                    orig_h,
                    bytes.len(),
                    false,
                    options.crop_mode,
                    static_edge,
                    options.max_output_bytes,
                )
            }
        }
        other => {
            let img_fmt = other
                .to_image_format()
                .ok_or_else(|| "Unsupported image format.".to_owned())?;
            let (orig_w, orig_h) = probe_and_guard_dimensions(bytes, img_fmt)?;
            let mut reader = ImageReader::new(Cursor::new(bytes));
            reader.set_format(img_fmt);
            let decoded = reader
                .decode()
                .map_err(|e| format!("Failed to decode {} image: {e}", other.short_label()))?;
            let rgba = decoded.into_rgba8();
            encode_static_avatar(
                rgba,
                other,
                orig_w,
                orig_h,
                bytes.len(),
                false,
                options.crop_mode,
                static_edge,
                options.max_output_bytes,
            )
        }
    }
}

fn probe_and_guard_dimensions(bytes: &[u8], format: ImageFormat) -> Result<(u32, u32), String> {
    let mut reader = ImageReader::new(Cursor::new(bytes));
    reader.set_format(format);
    let (w, h) = reader
        .into_dimensions()
        .map_err(|e| format!("Invalid or corrupted image header: {e}"))?;
    guard_dimensions(w, h)?;
    Ok((w, h))
}

fn guard_dimensions(w: u32, h: u32) -> Result<(), String> {
    if w == 0 || h == 0 {
        return Err("Image has zero width or height.".to_owned());
    }
    if w > MAX_AVATAR_SOURCE_DIMENSION || h > MAX_AVATAR_SOURCE_DIMENSION {
        return Err(format!(
            "Image dimensions ({w}x{h}) exceed the {MAX_AVATAR_SOURCE_DIMENSION}px safety limit."
        ));
    }
    let pixels = u64::from(w).saturating_mul(u64::from(h));
    if pixels > MAX_AVATAR_SOURCE_PIXELS {
        return Err(format!(
            "Image resolution ({w}x{h}, {} MP) exceeds the {} MP safety limit.",
            pixels / 1_000_000,
            MAX_AVATAR_SOURCE_PIXELS / 1_000_000
        ));
    }
    Ok(())
}

fn rasterize_svg_avatar(bytes: &[u8], target_edge: u32) -> Result<(RgbaImage, u32, u32), String> {
    let opts = resvg::usvg::Options::default();
    let tree = resvg::usvg::Tree::from_data(bytes, &opts)
        .map_err(|e| format!("Failed to parse SVG document: {e}"))?;
    let size = tree.size();
    let orig_w = size.width().ceil().max(1.0) as u32;
    let orig_h = size.height().ceil().max(1.0) as u32;
    guard_dimensions(orig_w, orig_h)?;

    let scale = (target_edge as f32) / (size.width().max(size.height()).max(1.0));
    let out_w = (size.width() * scale).round().clamp(1.0, 1024.0) as u32;
    let out_h = (size.height() * scale).round().clamp(1.0, 1024.0) as u32;

    let mut pixmap = resvg::tiny_skia::Pixmap::new(out_w, out_h)
        .ok_or_else(|| "Failed to allocate SVG rasterization surface.".to_owned())?;
    let transform = resvg::tiny_skia::Transform::from_scale(
        (out_w as f32) / size.width().max(1.0),
        (out_h as f32) / size.height().max(1.0),
    );
    resvg::render(&tree, transform, &mut pixmap.as_mut());

    // `tiny-skia` produces premultiplied RGBA; un-premultiply cleanly for standard RGBA8.
    let mut raw = pixmap.take();
    for px in raw.as_chunks_mut::<4>().0 {
        let a = px[3];
        if a > 0 && a < 255 {
            let a_u16 = u16::from(a);
            px[0] = ((u16::from(px[0]) * 255 + a_u16 / 2) / a_u16).min(255) as u8;
            px[1] = ((u16::from(px[1]) * 255 + a_u16 / 2) / a_u16).min(255) as u8;
            px[2] = ((u16::from(px[2]) * 255 + a_u16 / 2) / a_u16).min(255) as u8;
        }
    }

    let img = RgbaImage::from_raw(out_w, out_h, raw)
        .ok_or_else(|| "SVG raster buffer size mismatch.".to_owned())?;
    Ok((img, orig_w, orig_h))
}

fn decode_bounded_animation_frames<'a, D: AnimationDecoder<'a>>(
    decoder: D,
    orig_w: u32,
    orig_h: u32,
) -> Result<Vec<Frame>, String> {
    // Cap decoded animation memory to 96 MiB before downscaling so giant animated GIFs
    // cannot exhaust RAM.
    const MAX_ANIM_DECODE_RAM_BYTES: usize = 96 * 1024 * 1024;
    let frame_bytes = (orig_w as usize)
        .saturating_mul(orig_h as usize)
        .saturating_mul(4)
        .max(1);
    let max_decode_frames =
        (MAX_ANIM_DECODE_RAM_BYTES / frame_bytes).clamp(1, MAX_ANIMATED_AVATAR_FRAMES * 2);

    let mut frames = Vec::new();
    for frame_res in decoder.into_frames().take(max_decode_frames) {
        let frame = frame_res.map_err(|e| format!("Failed decoding animation frame: {e}"))?;
        frames.push(frame);
    }
    if frames.is_empty() {
        return Err("Animated image contained zero frames.".to_owned());
    }
    if frames.len() > MAX_ANIMATED_AVATAR_FRAMES {
        frames = decimate_frames(frames, MAX_ANIMATED_AVATAR_FRAMES);
    }
    Ok(frames)
}

/// Temporally decimates frames to at most `max_frames`, merging dropped frame delays into the
/// surviving frames so total playback speed stays faithful.
fn decimate_frames(frames: Vec<Frame>, max_frames: usize) -> Vec<Frame> {
    if frames.len() <= max_frames || max_frames == 0 {
        return frames;
    }
    let step = frames.len().div_ceil(max_frames).max(2);
    let mut out = Vec::with_capacity(frames.len().div_ceil(step));
    let mut iter = frames.into_iter();
    while let Some(first) = iter.next() {
        let mut total_ms = frame_delay_ms(first.delay());
        for _ in 1..step {
            if let Some(skipped) = iter.next() {
                total_ms = total_ms.saturating_add(frame_delay_ms(skipped.delay()));
            }
        }
        let buf = first.into_buffer();
        out.push(Frame::from_parts(
            buf,
            0,
            0,
            Delay::from_numer_denom_ms(total_ms.max(MIN_GIF_FRAME_DELAY_MS), 1),
        ));
    }
    out
}

#[inline]
fn frame_delay_ms(delay: Delay) -> u32 {
    let (numer, denom) = delay.numer_denom_ms();
    if denom == 0 || numer == 0 {
        return 100;
    }
    (numer / denom).max(MIN_GIF_FRAME_DELAY_MS)
}

/// Frames an arbitrary `RgbaImage` into a `target_size x target_size` square using `crop_mode`.
pub fn frame_square_rgba(
    rgba: &RgbaImage,
    crop_mode: AvatarCropMode,
    target_size: u32,
    use_nearest_for_tiny: bool,
) -> RgbaImage {
    let (src_w, src_h) = rgba.dimensions();
    let target = target_size.max(1);
    let is_tiny = use_nearest_for_tiny && src_w.max(src_h) <= 64;
    let filter = if is_tiny {
        FilterType::Nearest
    } else {
        FilterType::Lanczos3
    };

    match crop_mode {
        AvatarCropMode::Cover => {
            let side = src_w.min(src_h).max(1);
            let crop_x = (src_w.saturating_sub(side)) / 2;
            let crop_y = (src_h.saturating_sub(side)) / 2;
            let cropped = imageops::crop_imm(rgba, crop_x, crop_y, side, side).to_image();
            if side == target {
                cropped
            } else {
                imageops::resize(&cropped, target, target, filter)
            }
        }
        AvatarCropMode::Contain => {
            let max_dim = src_w.max(src_h).max(1);
            let scale = (target as f32) / (max_dim as f32);
            let new_w = ((src_w as f32) * scale).round().clamp(1.0, target as f32) as u32;
            let new_h = ((src_h as f32) * scale).round().clamp(1.0, target as f32) as u32;
            let resized = if new_w == src_w && new_h == src_h {
                rgba.clone()
            } else {
                imageops::resize(rgba, new_w, new_h, filter)
            };
            let mut canvas = RgbaImage::from_pixel(target, target, Rgba([0, 0, 0, 0]));
            let offset_x = i64::from(target.saturating_sub(new_w) / 2);
            let offset_y = i64::from(target.saturating_sub(new_h) / 2);
            imageops::overlay(&mut canvas, &resized, offset_x, offset_y);
            canvas
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn encode_static_avatar(
    rgba: RgbaImage,
    original_format: DetectedAvatarFormat,
    original_width: u32,
    original_height: u32,
    original_size_bytes: usize,
    source_is_animated: bool,
    crop_mode: AvatarCropMode,
    static_edge: u32,
    max_output_bytes: usize,
) -> Result<ConvertedAvatar, String> {
    // Avoid needlessly blowing up tiny pixel art to 512x512; keep crisp <= 256px integer-friendly size.
    let effective_edge = if original_width.max(original_height) <= 64 {
        static_edge.min(256)
    } else {
        static_edge
    };

    let primary_square = frame_square_rgba(&rgba, crop_mode, effective_edge, true);
    let primary_png = encode_png(&primary_square)?;

    if primary_png.len() <= max_output_bytes {
        let out_len = primary_png.len();
        return Ok(ConvertedAvatar {
            bytes: primary_png.clone(),
            mime_type: "image/png".to_owned(),
            width: primary_square.width(),
            height: primary_square.height(),
            is_animated: false,
            frame_count: 1,
            source_is_animated,
            original_format,
            original_width,
            original_height,
            original_size_bytes,
            output_size_bytes: out_len,
            preview_png_bytes: primary_png,
        });
    }

    // Step 1: Try JPEG fallback at the requested square edge (quality ladder 90 -> 82 -> 72 -> 60).
    for quality in [90u8, 82, 72, 60] {
        let jpeg = encode_jpeg_on_dark_matte(&primary_square, quality)?;
        if jpeg.len() <= max_output_bytes {
            let out_len = jpeg.len();
            let preview_png = encode_png(&frame_square_rgba(&primary_square, crop_mode, 128, true))
                .unwrap_or(primary_png);
            return Ok(ConvertedAvatar {
                bytes: jpeg,
                mime_type: "image/jpeg".to_owned(),
                width: primary_square.width(),
                height: primary_square.height(),
                is_animated: false,
                frame_count: 1,
                source_is_animated,
                original_format,
                original_width,
                original_height,
                original_size_bytes,
                output_size_bytes: out_len,
                preview_png_bytes: preview_png,
            });
        }
    }

    // Step 2: Step down dimensions (`384 -> 256 -> 128 -> 64`) with JPEG fallback to satisfy strict caps.
    for edge in [384u32, 256, 128, 64] {
        if edge >= effective_edge {
            continue;
        }
        let stepped = frame_square_rgba(&rgba, crop_mode, edge, true);
        let png = encode_png(&stepped)?;
        if png.len() <= max_output_bytes {
            let out_len = png.len();
            return Ok(ConvertedAvatar {
                bytes: png.clone(),
                mime_type: "image/png".to_owned(),
                width: stepped.width(),
                height: stepped.height(),
                is_animated: false,
                frame_count: 1,
                source_is_animated,
                original_format,
                original_width,
                original_height,
                original_size_bytes,
                output_size_bytes: out_len,
                preview_png_bytes: png,
            });
        }
        for quality in [82u8, 68, 52] {
            let jpeg = encode_jpeg_on_dark_matte(&stepped, quality)?;
            if jpeg.len() <= max_output_bytes {
                let out_len = jpeg.len();
                return Ok(ConvertedAvatar {
                    bytes: jpeg,
                    mime_type: "image/jpeg".to_owned(),
                    width: stepped.width(),
                    height: stepped.height(),
                    is_animated: false,
                    frame_count: 1,
                    source_is_animated,
                    original_format,
                    original_width,
                    original_height,
                    original_size_bytes,
                    output_size_bytes: out_len,
                    preview_png_bytes: png,
                });
            }
        }
    }

    Err(format!(
        "Converted avatar still exceeds the {} byte size budget.",
        max_output_bytes
    ))
}

#[allow(clippy::too_many_arguments)]
fn encode_animated_gif_avatar(
    raw_frames: Vec<Frame>,
    original_format: DetectedAvatarFormat,
    original_width: u32,
    original_height: u32,
    original_size_bytes: usize,
    crop_mode: AvatarCropMode,
    animated_edge: u32,
    max_output_bytes: usize,
) -> Result<ConvertedAvatar, String> {
    let mut candidate_edges = vec![animated_edge];
    for fallback in [192u32, 128, 96, 64] {
        if fallback < animated_edge {
            candidate_edges.push(fallback);
        }
    }

    let mut working_frames = raw_frames;
    let first_preview = frame_square_rgba(
        working_frames[0].buffer(),
        crop_mode,
        animated_edge.min(128),
        true,
    );
    let preview_png_bytes = encode_png(&first_preview)?;

    for (attempt_idx, edge) in candidate_edges.into_iter().enumerate() {
        let speed = if attempt_idx == 0 { 10 } else { 20 };
        let gif_bytes = encode_gif_frames(&working_frames, crop_mode, edge, speed)?;
        if gif_bytes.len() <= max_output_bytes {
            let out_len = gif_bytes.len();
            return Ok(ConvertedAvatar {
                bytes: gif_bytes,
                mime_type: "image/gif".to_owned(),
                width: edge,
                height: edge,
                is_animated: true,
                frame_count: working_frames.len(),
                source_is_animated: true,
                original_format,
                original_width,
                original_height,
                original_size_bytes,
                output_size_bytes: out_len,
                preview_png_bytes,
            });
        }

        // If oversized and still many frames, halve frame count while preserving duration.
        if working_frames.len() > 24 {
            let next_target = (working_frames.len() / 2).max(16);
            working_frames = decimate_frames(working_frames, next_target);
            let decimated_bytes = encode_gif_frames(&working_frames, crop_mode, edge, 20)?;
            if decimated_bytes.len() <= max_output_bytes {
                let out_len = decimated_bytes.len();
                return Ok(ConvertedAvatar {
                    bytes: decimated_bytes,
                    mime_type: "image/gif".to_owned(),
                    width: edge,
                    height: edge,
                    is_animated: true,
                    frame_count: working_frames.len(),
                    source_is_animated: true,
                    original_format,
                    original_width,
                    original_height,
                    original_size_bytes,
                    output_size_bytes: out_len,
                    preview_png_bytes,
                });
            }
        }
    }

    Err(format!(
        "Animated avatar exceeds the {} byte budget even after downscaling. Switch to Static Frame mode to upload.",
        max_output_bytes
    ))
}

fn encode_gif_frames(
    frames: &[Frame],
    crop_mode: AvatarCropMode,
    edge: u32,
    speed: i32,
) -> Result<Vec<u8>, String> {
    let mut buf = Vec::new();
    {
        let mut encoder = GifEncoder::new_with_speed(&mut buf, speed);
        encoder
            .set_repeat(Repeat::Infinite)
            .map_err(|e| format!("Failed configuring GIF repeat: {e}"))?;
        let mut prepared = Vec::with_capacity(frames.len());
        for frame in frames {
            let sq = frame_square_rgba(frame.buffer(), crop_mode, edge, true);
            let delay_ms = frame_delay_ms(frame.delay());
            prepared.push(Frame::from_parts(
                sq,
                0,
                0,
                Delay::from_numer_denom_ms(delay_ms, 1),
            ));
        }
        encoder
            .encode_frames(prepared)
            .map_err(|e| format!("Failed encoding animated GIF avatar: {e}"))?;
    }
    Ok(buf)
}

fn encode_png(rgba: &RgbaImage) -> Result<Vec<u8>, String> {
    let mut buf = Vec::new();
    let encoder =
        PngEncoder::new_with_quality(&mut buf, CompressionType::Default, PngFilterType::Adaptive);
    encoder
        .write_image(
            rgba.as_raw(),
            rgba.width(),
            rgba.height(),
            image::ExtendedColorType::Rgba8,
        )
        .map_err(|e| format!("Failed encoding PNG avatar: {e}"))?;
    Ok(buf)
}

fn encode_jpeg_on_dark_matte(rgba: &RgbaImage, quality: u8) -> Result<Vec<u8>, String> {
    let mut rgb = Vec::with_capacity((rgba.width() * rgba.height() * 3) as usize);
    for px in rgba.pixels() {
        let [r, g, b, a] = px.0;
        let alpha = u16::from(a);
        let inv = 255u16.saturating_sub(alpha);
        rgb.push(((u16::from(r) * alpha + u16::from(DARK_MATTE_RGB[0]) * inv) / 255) as u8);
        rgb.push(((u16::from(g) * alpha + u16::from(DARK_MATTE_RGB[1]) * inv) / 255) as u8);
        rgb.push(((u16::from(b) * alpha + u16::from(DARK_MATTE_RGB[2]) * inv) / 255) as u8);
    }
    let mut buf = Vec::new();
    let mut encoder = JpegEncoder::new_with_quality(&mut buf, quality);
    encoder
        .encode(
            &rgb,
            rgba.width(),
            rgba.height(),
            image::ExtendedColorType::Rgb8,
        )
        .map_err(|e| format!("Failed encoding JPEG avatar: {e}"))?;
    Ok(buf)
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use image::{
        codecs::gif::{GifEncoder, Repeat},
        Delay, DynamicImage, Frame, GrayImage, ImageFormat, Luma, Rgba, RgbaImage,
    };

    use super::*;

    fn encode_rgba_as(img: &RgbaImage, fmt: ImageFormat) -> Vec<u8> {
        let mut buf = Vec::new();
        if fmt == ImageFormat::Jpeg {
            DynamicImage::ImageRgba8(img.clone())
                .to_rgb8()
                .write_to(&mut Cursor::new(&mut buf), fmt)
                .expect("encode jpeg");
        } else {
            img.write_to(&mut Cursor::new(&mut buf), fmt)
                .expect("encode image");
        }
        buf
    }

    fn build_animated_gif(w: u32, h: u32, frame_count: usize) -> Vec<u8> {
        let mut buf = Vec::new();
        {
            let mut enc = GifEncoder::new(&mut buf);
            enc.set_repeat(Repeat::Infinite).expect("repeat");
            let mut frames = Vec::with_capacity(frame_count);
            for i in 0..frame_count {
                let c = ((i * 53) % 255) as u8;
                let img = RgbaImage::from_fn(w, h, |x, y| {
                    Rgba([
                        c.wrapping_add((x % 64) as u8),
                        (y % 255) as u8,
                        255u8.wrapping_sub(c),
                        255,
                    ])
                });
                frames.push(Frame::from_parts(
                    img,
                    0,
                    0,
                    Delay::from_numer_denom_ms(80, 1),
                ));
            }
            enc.encode_frames(frames).expect("encode gif");
        }
        buf
    }

    #[test]
    fn normalizes_file_uris_with_percent_encoded_spaces_and_unicode() {
        let linux_path =
            normalize_local_file_path("file:///home/alice/My%20Pictures/cat%20%231.png")
                .expect("decode linux file uri");
        assert_eq!(
            linux_path,
            PathBuf::from("/home/alice/My Pictures/cat #1.png")
        );

        let localhost_uri =
            normalize_local_file_path("file://localhost/tmp/caf%C3%A9%20avatar.gif")
                .expect("decode localhost utf8 uri");
        assert_eq!(localhost_uri, PathBuf::from("/tmp/café avatar.gif"));

        let win_uri = normalize_local_file_path("file:///C:/Users/Alice/My%20Avatar.PNG")
            .expect("decode windows file uri");
        assert_eq!(win_uri, PathBuf::from("C:/Users/Alice/My Avatar.PNG"));

        let plain = normalize_local_file_path("/tmp/plain path.webp").expect("plain path");
        assert_eq!(plain, PathBuf::from("/tmp/plain path.webp"));

        assert!(normalize_local_file_path("   ").is_err());
        assert!(normalize_local_file_path("file://remote-host/share/a.png").is_err());
        assert!(normalize_local_file_path("file:///tmp/bad%ZZ.png").is_err());
        assert!(normalize_local_file_path("file:///tmp/nul%00.png").is_err());
    }

    #[test]
    fn sniffs_magic_bytes_ignoring_misnamed_extensions() {
        let dir = tempfile::tempdir().expect("tempdir");
        let img = RgbaImage::from_pixel(32, 32, Rgba([220, 40, 80, 255]));
        let jpeg_bytes = encode_rgba_as(&img, ImageFormat::Jpeg);

        // Save JPEG bytes with a `.png` extension!
        let misnamed = dir.path().join("actually_jpeg.png");
        std::fs::write(&misnamed, &jpeg_bytes).expect("write misnamed");

        let converted =
            convert_avatar_file(&misnamed, AvatarConvertOptions::default()).expect("convert");
        assert_eq!(converted.original_format, DetectedAvatarFormat::Jpeg);
        assert_eq!(converted.mime_type, "image/png");
        assert_eq!(converted.width, converted.height);
        assert!(!converted.is_animated);
    }

    #[test]
    fn converts_static_formats_png_grayscale_jpeg_webp_bmp_ico_qoi_tga_pnm_and_svg() {
        // 1. RGBA PNG
        let rgba = RgbaImage::from_pixel(120, 80, Rgba([10, 180, 240, 200]));
        let png = encode_rgba_as(&rgba, ImageFormat::Png);
        let res = convert_avatar_bytes(&png, AvatarConvertOptions::default()).expect("png");
        assert_eq!(res.original_format, DetectedAvatarFormat::Png);
        assert_eq!((res.width, res.height), (512, 512));
        assert!(res.bytes.starts_with(b"\x89PNG\r\n\x1a\n"));

        // 2. Grayscale PNG (L8)
        let gray = GrayImage::from_pixel(96, 96, Luma([140]));
        let mut gray_buf = Vec::new();
        DynamicImage::ImageLuma8(gray)
            .write_to(&mut Cursor::new(&mut gray_buf), ImageFormat::Png)
            .expect("gray png");
        let res = convert_avatar_bytes(&gray_buf, AvatarConvertOptions::default()).expect("gray");
        assert_eq!(res.original_format, DetectedAvatarFormat::Png);
        assert_eq!((res.width, res.height), (512, 512));

        // 3. JPEG, WebP, BMP, ICO, QOI, PNM, TGA
        for (fmt, expected_fmt, w, h) in [
            (ImageFormat::Jpeg, DetectedAvatarFormat::Jpeg, 100, 60),
            (ImageFormat::WebP, DetectedAvatarFormat::WebP, 100, 60),
            (ImageFormat::Bmp, DetectedAvatarFormat::Bmp, 80, 40),
            (ImageFormat::Ico, DetectedAvatarFormat::Ico, 32, 32),
            (ImageFormat::Qoi, DetectedAvatarFormat::Qoi, 70, 50),
            (ImageFormat::Pnm, DetectedAvatarFormat::Pnm, 70, 50),
            (ImageFormat::Tga, DetectedAvatarFormat::Tga, 70, 50),
        ] {
            let sample = RgbaImage::from_pixel(w, h, Rgba([80, 160, 240, 255]));
            let encoded = encode_rgba_as(&sample, fmt);
            let out = convert_avatar_bytes(&encoded, AvatarConvertOptions::default())
                .unwrap_or_else(|e| panic!("failed converting {fmt:?}: {e}"));
            assert_eq!(out.original_format, expected_fmt);
            assert_eq!(out.width, out.height);
            assert!(!out.is_animated);
            assert!(out.output_size_bytes <= DEFAULT_MAX_AVATAR_OUTPUT_BYTES);
        }

        // 4. SVG rasterization
        let svg = br#"<svg xmlns="http://www.w3.org/2000/svg" width="128" height="64" viewBox="0 0 128 64"><rect x="0" y="0" width="128" height="64" fill="white"/><circle cx="64" cy="32" r="20" fill="black"/></svg>"#;
        let out = convert_avatar_bytes(svg, AvatarConvertOptions::default()).expect("svg");
        assert_eq!(out.original_format, DetectedAvatarFormat::Svg);
        assert_eq!((out.width, out.height), (512, 512));
        assert_eq!(out.mime_type, "image/png");
    }

    #[test]
    fn cover_vs_contain_handles_wide_and_tall_aspect_ratios() {
        // Wide 200x50 image: center is white, left/right edges are red.
        let wide = RgbaImage::from_fn(200, 50, |x, _| {
            if (75..125).contains(&x) {
                Rgba([255, 255, 255, 255])
            } else {
                Rgba([255, 0, 0, 255])
            }
        });
        let wide_png = encode_rgba_as(&wide, ImageFormat::Png);

        // Cover crops the center 50x50 square (all white).
        let cover = convert_avatar_bytes(
            &wide_png,
            AvatarConvertOptions {
                crop_mode: AvatarCropMode::Cover,
                static_size: 64,
                ..AvatarConvertOptions::default()
            },
        )
        .expect("cover");
        let cover_img = image::load_from_memory(&cover.bytes)
            .expect("decode cover")
            .into_rgba8();
        assert_eq!(cover_img.dimensions(), (64, 64));
        assert_eq!(cover_img.get_pixel(4, 32).0, [255, 255, 255, 255]);

        // Contain fits full 200x50 strip horizontally (top/bottom padded transparent, left/right red).
        let contain = convert_avatar_bytes(
            &wide_png,
            AvatarConvertOptions {
                crop_mode: AvatarCropMode::Contain,
                static_size: 64,
                ..AvatarConvertOptions::default()
            },
        )
        .expect("contain");
        let contain_img = image::load_from_memory(&contain.bytes)
            .expect("decode contain")
            .into_rgba8();
        assert_eq!(contain_img.dimensions(), (64, 64));
        assert_eq!(contain_img.get_pixel(32, 2).0[3], 0); // top padding transparent
        assert!(contain_img.get_pixel(4, 32).0[0] > 200); // left edge red preserved

        // Tall 50x200 image in Contain pads left/right transparent.
        let tall = RgbaImage::from_pixel(50, 200, Rgba([0, 200, 100, 255]));
        let tall_png = encode_rgba_as(&tall, ImageFormat::Png);
        let tall_contain = convert_avatar_bytes(
            &tall_png,
            AvatarConvertOptions {
                crop_mode: AvatarCropMode::Contain,
                static_size: 64,
                ..AvatarConvertOptions::default()
            },
        )
        .expect("tall contain");
        let tall_img = image::load_from_memory(&tall_contain.bytes)
            .expect("decode tall contain")
            .into_rgba8();
        assert_eq!(tall_img.get_pixel(2, 32).0[3], 0); // left padding transparent
        assert_eq!(tall_img.get_pixel(32, 32).0[3], 255); // center opaque
    }

    #[test]
    fn preserves_animated_gif_and_supports_static_frame_extraction() {
        let gif = build_animated_gif(180, 120, 6);

        // Animated mode preserves frames and outputs valid GIF under cap.
        let anim = convert_avatar_bytes(
            &gif,
            AvatarConvertOptions {
                preserve_animation: true,
                animated_size: 128,
                ..AvatarConvertOptions::default()
            },
        )
        .expect("animated gif");
        assert!(anim.is_animated);
        assert!(anim.source_is_animated);
        assert_eq!(anim.mime_type, "image/gif");
        assert_eq!((anim.width, anim.height), (128, 128));
        assert_eq!(anim.frame_count, 6);
        assert!(anim.bytes.starts_with(b"GIF89a") || anim.bytes.starts_with(b"GIF87a"));
        assert!(anim.output_size_bytes <= DEFAULT_MAX_AVATAR_OUTPUT_BYTES);
        assert!(anim.preview_png_bytes.starts_with(b"\x89PNG\r\n\x1a\n"));

        // Verify output GIF actually decodes back as 6 frames.
        let decoded = GifDecoder::new(Cursor::new(&anim.bytes))
            .expect("decode output gif")
            .into_frames()
            .collect_frames()
            .expect("collect frames");
        assert_eq!(decoded.len(), 6);

        // Static frame extraction outputs PNG with frame_count == 1.
        let still = convert_avatar_bytes(
            &gif,
            AvatarConvertOptions {
                preserve_animation: false,
                static_size: 128,
                ..AvatarConvertOptions::default()
            },
        )
        .expect("static frame");
        assert!(!still.is_animated);
        assert!(still.source_is_animated);
        assert_eq!(still.mime_type, "image/png");
        assert_eq!(still.frame_count, 1);
        assert_eq!((still.width, still.height), (128, 128));
    }

    #[test]
    fn enforces_size_cap_with_graceful_fallback() {
        // Build noisy high-entropy 256x256 PNG that compresses poorly as PNG (~190 KiB).
        let mut seed: u32 = 0x1234_5678;
        let noisy = RgbaImage::from_fn(256, 256, |_, _| {
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            Rgba([
                (seed >> 24) as u8,
                (seed >> 16) as u8,
                (seed >> 8) as u8,
                255,
            ])
        });
        let png = encode_rgba_as(&noisy, ImageFormat::Png);

        // Constrain budget to 40 KiB — forces JPEG fallback or dimension step-down under budget.
        let capped = convert_avatar_bytes(
            &png,
            AvatarConvertOptions {
                static_size: 256,
                max_output_bytes: 40_000,
                ..AvatarConvertOptions::default()
            },
        )
        .expect("capped conversion");
        assert!(capped.output_size_bytes <= 40_000);
        assert!(capped.mime_type == "image/jpeg" || capped.mime_type == "image/png");
    }

    #[test]
    fn rejects_decompression_bombs_and_corrupt_inputs_without_panicking() {
        // Craft a minimal PNG header advertising 20000x20000 pixels (decompression bomb).
        let mut bomb_png = Vec::new();
        bomb_png.extend_from_slice(b"\x89PNG\r\n\x1a\n");
        bomb_png.extend_from_slice(&13u32.to_be_bytes());
        bomb_png.extend_from_slice(b"IHDR");
        bomb_png.extend_from_slice(&20_000u32.to_be_bytes()); // width
        bomb_png.extend_from_slice(&20_000u32.to_be_bytes()); // height
        bomb_png.extend_from_slice(&[8, 6, 0, 0, 0]);
        bomb_png.extend_from_slice(&[0, 0, 0, 0]); // dummy crc

        let err = convert_avatar_bytes(&bomb_png, AvatarConvertOptions::default())
            .expect_err("must reject 20000x20000 decompression bomb");
        assert!(
            err.contains("safety limit") || err.contains("corrupted"),
            "unexpected error: {err}"
        );

        // Corrupt / empty / random garbage must cleanly return Err, never panic.
        for bad in [
            b"".as_slice(),
            b"not an image at all".as_slice(),
            b"\x89PNG\r\n\x1a\n\x00\x00".as_slice(),
            b"GIF89a\x00\x00\x00\x00".as_slice(),
            b"<svg><broken".as_slice(),
        ] {
            assert!(convert_avatar_bytes(bad, AvatarConvertOptions::default()).is_err());
        }
    }

    #[test]
    fn converts_16bit_png_and_reads_percent_encoded_file_uri_and_extensionless_files() {
        let dir = tempfile::tempdir().expect("tempdir");

        // 16-bit RGBA PNG (e.g. exported from Lightroom/Blender)
        let img16: image::ImageBuffer<Rgba<u16>, Vec<u16>> =
            image::ImageBuffer::from_pixel(48, 32, Rgba([65535, 32768, 0, 65535]));
        let mut png16 = Vec::new();
        DynamicImage::ImageRgba16(img16)
            .write_to(&mut Cursor::new(&mut png16), ImageFormat::Png)
            .expect("encode 16bit png");

        // Write to a path containing spaces and `#`, then read via a percent-encoded `file://` URI
        let spaced_file = dir.path().join("My Avatar #1.PNG");
        std::fs::write(&spaced_file, &png16).expect("write spaced png16");
        let raw_path_str = spaced_file.to_string_lossy().replace('\\', "/");
        let encoded_uri = format!(
            "file://{}{}",
            if raw_path_str.starts_with('/') {
                ""
            } else {
                "/"
            },
            raw_path_str.replace(' ', "%20").replace('#', "%23")
        );
        let converted = convert_avatar_file(
            Path::new(&encoded_uri),
            AvatarConvertOptions {
                static_size: 128,
                ..AvatarConvertOptions::default()
            },
        )
        .expect("convert 16-bit png via file:// uri");
        assert_eq!(converted.original_format, DetectedAvatarFormat::Png);
        assert_eq!((converted.width, converted.height), (128, 128));
        assert_eq!(converted.mime_type, "image/png");

        // Extensionless file sniffed by magic bytes
        let extensionless = dir.path().join("avatar_no_ext");
        std::fs::write(&extensionless, &png16).expect("write extensionless");
        let ext_res = convert_avatar_file(&extensionless, AvatarConvertOptions::default())
            .expect("convert extensionless");
        assert_eq!(ext_res.original_format, DetectedAvatarFormat::Png);
    }

    #[test]
    fn animated_gif_steps_down_cleanly_under_tight_size_cap() {
        // Multi-frame noisy animated GIF that at 256x256 would exceed 120 KiB.
        let gif = build_animated_gif(200, 140, 28);
        let capped = convert_avatar_bytes(
            &gif,
            AvatarConvertOptions {
                preserve_animation: true,
                animated_size: 256,
                max_output_bytes: 120_000,
                ..AvatarConvertOptions::default()
            },
        )
        .expect("step down animated gif under 120 KiB");
        assert!(capped.is_animated);
        assert_eq!(capped.mime_type, "image/gif");
        assert!(capped.output_size_bytes <= 120_000);
        assert!(capped.frame_count >= 2);
        assert!(capped.bytes.starts_with(b"GIF89a") || capped.bytes.starts_with(b"GIF87a"));
    }
}
