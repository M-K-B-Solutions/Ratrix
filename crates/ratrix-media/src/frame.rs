#![forbid(unsafe_code)]

//! Raw video frame types and layout/stride validation (`NV12`, `I420`, `BGRA`).

use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::error::MediaValidationError;

/// Upper bound on frame width or height to prevent integer overflow and absurd allocations.
pub const MAX_VIDEO_DIMENSION: u32 = 16_384;

/// Pixel memory layout of a captured or decoded raw video frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum PixelFormat {
    /// Semi-planar 4:2:0 YUV: full-res Y plane + interleaved half-res UV plane.
    Nv12,
    /// Planar 4:2:0 YUV: full-res Y plane + half-res U plane + half-res V plane.
    I420,
    /// Packed 32-bit BGRA (8 bits per channel, little-endian `[B, G, R, A]`).
    Bgra,
}

impl PixelFormat {
    #[inline]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Nv12 => "NV12",
            Self::I420 => "I420",
            Self::Bgra => "BGRA",
        }
    }

    #[inline]
    pub const fn plane_count(self) -> usize {
        match self {
            Self::Nv12 => 2,
            Self::I420 => 3,
            Self::Bgra => 1,
        }
    }

    #[inline]
    pub const fn requires_even_dimensions(self) -> bool {
        match self {
            Self::Nv12 | Self::I420 => true,
            Self::Bgra => false,
        }
    }

    /// Minimum tight row stride in bytes for `plane` at frame `width`.
    #[inline]
    pub fn min_plane_stride(self, plane: usize, width: u32) -> Option<u32> {
        match (self, plane) {
            (Self::Bgra, 0) => width.checked_mul(4),
            (Self::Nv12, 0) => Some(width),
            (Self::Nv12, 1) => Some(width),
            (Self::I420, 0) => Some(width),
            (Self::I420, 1 | 2) => Some(width / 2),
            _ => None,
        }
    }

    /// Number of rows in `plane` for frame `height`.
    #[inline]
    pub fn plane_height(self, plane: usize, height: u32) -> Option<u32> {
        match (self, plane) {
            (Self::Bgra, 0) => Some(height),
            (Self::Nv12, 0) => Some(height),
            (Self::Nv12, 1) => Some(height / 2),
            (Self::I420, 0) => Some(height),
            (Self::I420, 1 | 2) => Some(height / 2),
            _ => None,
        }
    }
}

/// Computed byte offsets and sizes for each plane inside a contiguous [`RawVideoFrame`] buffer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ValidatedFrameLayout {
    pub plane_offsets: [usize; 3],
    pub plane_sizes: [usize; 3],
    pub total_bytes: usize,
}

/// Validated raw video frame stored in a single reference-counted contiguous buffer to allow
/// O(1) zero-copy sharing across the local preview tee and encode pipeline.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawVideoFrame {
    format: PixelFormat,
    width: u32,
    height: u32,
    strides: [u32; 3],
    plane_offsets: [usize; 3],
    plane_sizes: [usize; 3],
    data: Arc<Vec<u8>>,
    timestamp_us: u64,
}

impl RawVideoFrame {
    /// Validates `format`, `width`, `height`, and `[u32; 3]` plane strides and computes byte bounds.
    pub fn validate_layout(
        format: PixelFormat,
        width: u32,
        height: u32,
        strides: [u32; 3],
    ) -> Result<ValidatedFrameLayout, MediaValidationError> {
        if width == 0 || height == 0 {
            return Err(MediaValidationError::ZeroDimensions { width, height });
        }
        if width > MAX_VIDEO_DIMENSION || height > MAX_VIDEO_DIMENSION {
            return Err(MediaValidationError::DimensionsExceedLimit {
                width,
                height,
                max: MAX_VIDEO_DIMENSION,
            });
        }
        if format.requires_even_dimensions()
            && (!width.is_multiple_of(2) || !height.is_multiple_of(2))
        {
            return Err(MediaValidationError::OddSubsampledDimensions {
                format: format.as_str(),
                width,
                height,
            });
        }

        let plane_count = format.plane_count();
        let mut plane_offsets = [0usize; 3];
        let mut plane_sizes = [0usize; 3];
        let mut cursor = 0usize;

        for (plane, &stride) in strides.iter().enumerate() {
            if plane >= plane_count {
                if stride != 0 {
                    return Err(MediaValidationError::NonZeroUnusedStride { plane, stride });
                }
                continue;
            }

            let min_stride = format
                .min_plane_stride(plane, width)
                .ok_or(MediaValidationError::LayoutOverflow)?;
            if stride < min_stride {
                return Err(MediaValidationError::StrideTooSmall {
                    plane,
                    stride,
                    min_stride,
                });
            }

            let rows = format
                .plane_height(plane, height)
                .ok_or(MediaValidationError::LayoutOverflow)?;
            let plane_bytes = (stride as usize)
                .checked_mul(rows as usize)
                .ok_or(MediaValidationError::LayoutOverflow)?;

            plane_offsets[plane] = cursor;
            plane_sizes[plane] = plane_bytes;
            cursor = cursor
                .checked_add(plane_bytes)
                .ok_or(MediaValidationError::LayoutOverflow)?;
        }

        Ok(ValidatedFrameLayout {
            plane_offsets,
            plane_sizes,
            total_bytes: cursor,
        })
    }

    /// Constructs a validated [`RawVideoFrame`] from a contiguous byte buffer.
    pub fn new(
        format: PixelFormat,
        width: u32,
        height: u32,
        strides: [u32; 3],
        data: Vec<u8>,
        timestamp_us: u64,
    ) -> Result<Self, MediaValidationError> {
        let layout = Self::validate_layout(format, width, height, strides)?;
        if data.len() < layout.total_bytes {
            return Err(MediaValidationError::BufferTooSmall {
                required: layout.total_bytes,
                actual: data.len(),
            });
        }

        Ok(Self {
            format,
            width,
            height,
            strides,
            plane_offsets: layout.plane_offsets,
            plane_sizes: layout.plane_sizes,
            data: Arc::new(data),
            timestamp_us,
        })
    }

    /// Packs separate OS-provided plane slices (e.g., multi-chunk PipeWire SPA buffers) into a
    /// single contiguous, validated [`RawVideoFrame`].
    pub fn from_planes(
        format: PixelFormat,
        width: u32,
        height: u32,
        planes: &[(&[u8], u32)],
        timestamp_us: u64,
    ) -> Result<Self, MediaValidationError> {
        let plane_count = format.plane_count();
        if planes.len() < plane_count {
            return Err(MediaValidationError::BufferTooSmall {
                required: plane_count,
                actual: planes.len(),
            });
        }

        let mut strides = [0u32; 3];
        for (idx, (_, stride)) in planes.iter().take(plane_count).enumerate() {
            strides[idx] = *stride;
        }
        let layout = Self::validate_layout(format, width, height, strides)?;

        let mut data = Vec::with_capacity(layout.total_bytes);
        for (idx, &(slice, _)) in planes.iter().take(plane_count).enumerate() {
            let needed = layout.plane_sizes[idx];
            if slice.len() < needed {
                return Err(MediaValidationError::BufferTooSmall {
                    required: needed,
                    actual: slice.len(),
                });
            }
            data.extend_from_slice(&slice[..needed]);
        }

        Ok(Self {
            format,
            width,
            height,
            strides,
            plane_offsets: layout.plane_offsets,
            plane_sizes: layout.plane_sizes,
            data: Arc::new(data),
            timestamp_us,
        })
    }

    #[inline]
    pub const fn format(&self) -> PixelFormat {
        self.format
    }

    #[inline]
    pub const fn width(&self) -> u32 {
        self.width
    }

    #[inline]
    pub const fn height(&self) -> u32 {
        self.height
    }

    #[inline]
    pub const fn strides(&self) -> [u32; 3] {
        self.strides
    }

    #[inline]
    pub const fn stride(&self, plane: usize) -> u32 {
        if plane < 3 {
            self.strides[plane]
        } else {
            0
        }
    }

    #[inline]
    pub const fn timestamp_us(&self) -> u64 {
        self.timestamp_us
    }

    #[inline]
    pub fn as_bytes(&self) -> &[u8] {
        self.data.as_slice()
    }

    /// Consumes the frame and returns ownership of its backing contiguous buffer without copying
    /// when the internal `Arc` reference count is 1; falls back to cloning only if shared.
    #[inline]
    pub fn into_bytes(self) -> Vec<u8> {
        Arc::try_unwrap(self.data).unwrap_or_else(|arc| (*arc).clone())
    }

    #[inline]
    pub fn plane(&self, index: usize) -> Option<&[u8]> {
        if index >= self.format.plane_count() {
            return None;
        }
        let start = self.plane_offsets[index];
        let end = start.checked_add(self.plane_sizes[index])?;
        self.data.get(start..end)
    }

    #[inline]
    pub fn required_byte_len(&self) -> usize {
        self.plane_sizes.iter().sum()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bgra_packed_and_padded_and_odd_dimensions() {
        // Odd dimensions are valid for BGRA (no 4:2:0 subsampling).
        let w = 13;
        let h = 7;
        let tight_stride = w * 4;
        let frame = RawVideoFrame::new(
            PixelFormat::Bgra,
            w,
            h,
            [tight_stride, 0, 0],
            vec![0xAA; (tight_stride * h) as usize],
            123_456,
        )
        .expect("packed odd BGRA should validate");
        assert_eq!(frame.plane(0).unwrap().len(), (tight_stride * h) as usize);
        assert!(frame.plane(1).is_none());

        // Padded row stride (e.g. D3D11/DMA alignment).
        let padded_stride = 64;
        let padded = RawVideoFrame::new(
            PixelFormat::Bgra,
            w,
            h,
            [padded_stride, 0, 0],
            vec![0x55; (padded_stride * h) as usize],
            200,
        )
        .expect("padded BGRA should validate");
        assert_eq!(padded.stride(0), 64);
    }

    #[test]
    fn bgra_rejects_invalid_inputs() {
        assert_eq!(
            RawVideoFrame::new(PixelFormat::Bgra, 0, 10, [0, 0, 0], vec![], 0).unwrap_err(),
            MediaValidationError::ZeroDimensions {
                width: 0,
                height: 10
            }
        );
        assert_eq!(
            RawVideoFrame::new(PixelFormat::Bgra, 10, 10, [36, 0, 0], vec![0; 400], 0).unwrap_err(),
            MediaValidationError::StrideTooSmall {
                plane: 0,
                stride: 36,
                min_stride: 40
            }
        );
        assert_eq!(
            RawVideoFrame::new(PixelFormat::Bgra, 10, 10, [40, 4, 0], vec![0; 400], 0).unwrap_err(),
            MediaValidationError::NonZeroUnusedStride {
                plane: 1,
                stride: 4
            }
        );
        assert_eq!(
            RawVideoFrame::new(PixelFormat::Bgra, 10, 10, [40, 0, 0], vec![0; 399], 0).unwrap_err(),
            MediaValidationError::BufferTooSmall {
                required: 400,
                actual: 399
            }
        );
    }

    #[test]
    fn nv12_validation_and_from_planes() {
        let y = vec![16u8; 64 * 32];
        let uv = vec![128u8; 64 * 16];
        let frame =
            RawVideoFrame::from_planes(PixelFormat::Nv12, 64, 32, &[(&y, 64), (&uv, 64)], 9)
                .expect("valid NV12 planes");
        assert_eq!(frame.plane(0).unwrap().len(), 64 * 32);
        assert_eq!(frame.plane(1).unwrap().len(), 64 * 16);
        assert!(frame.plane(2).is_none());

        assert_eq!(
            RawVideoFrame::new(PixelFormat::Nv12, 63, 32, [64, 64, 0], vec![0; 4096], 0)
                .unwrap_err(),
            MediaValidationError::OddSubsampledDimensions {
                format: "NV12",
                width: 63,
                height: 32
            }
        );
        assert_eq!(
            RawVideoFrame::new(PixelFormat::Nv12, 64, 32, [64, 62, 0], vec![0; 4096], 0)
                .unwrap_err(),
            MediaValidationError::StrideTooSmall {
                plane: 1,
                stride: 62,
                min_stride: 64
            }
        );
        assert_eq!(
            RawVideoFrame::new(PixelFormat::Nv12, 64, 32, [64, 64, 1], vec![0; 4096], 0)
                .unwrap_err(),
            MediaValidationError::NonZeroUnusedStride {
                plane: 2,
                stride: 1
            }
        );
    }

    #[test]
    fn i420_validation_and_dimension_limits() {
        // Padded strides on all 3 planes.
        let y = vec![1u8; 128 * 48];
        let u = vec![2u8; 64 * 24];
        let v = vec![3u8; 64 * 24];
        let frame = RawVideoFrame::from_planes(
            PixelFormat::I420,
            120,
            48,
            &[(&y, 128), (&u, 64), (&v, 64)],
            55,
        )
        .expect("padded I420 planes should succeed");
        assert_eq!(frame.plane(0).unwrap()[0], 1);
        assert_eq!(frame.plane(1).unwrap()[0], 2);
        assert_eq!(frame.plane(2).unwrap()[0], 3);

        assert_eq!(
            RawVideoFrame::new(PixelFormat::I420, 64, 32, [64, 30, 32], vec![0; 4096], 0)
                .unwrap_err(),
            MediaValidationError::StrideTooSmall {
                plane: 1,
                stride: 30,
                min_stride: 32
            }
        );
        assert_eq!(
            RawVideoFrame::validate_layout(
                PixelFormat::I420,
                MAX_VIDEO_DIMENSION + 2,
                1080,
                [
                    MAX_VIDEO_DIMENSION + 2,
                    (MAX_VIDEO_DIMENSION + 2) / 2,
                    (MAX_VIDEO_DIMENSION + 2) / 2
                ],
            )
            .unwrap_err(),
            MediaValidationError::DimensionsExceedLimit {
                width: MAX_VIDEO_DIMENSION + 2,
                height: 1080,
                max: MAX_VIDEO_DIMENSION,
            }
        );
    }

    #[test]
    fn raw_video_frame_into_bytes_is_zero_copy() {
        let data = vec![0x7Fu8; 64 * 4 * 32];
        let orig_ptr = data.as_ptr();
        let frame = RawVideoFrame::new(PixelFormat::Bgra, 64, 32, [64 * 4, 0, 0], data, 42)
            .expect("valid bgra frame");
        let recovered = frame.into_bytes();
        assert_eq!(recovered.as_ptr(), orig_ptr);
        assert_eq!(recovered.len(), 64 * 4 * 32);
    }

    #[test]
    fn raw_video_frame_clone_shares_backing_buffer_and_unwraps_when_unique() {
        let data = vec![0x3Cu8; 64 * 4 * 32];
        let orig_ptr = data.as_ptr();
        let frame = RawVideoFrame::new(PixelFormat::Bgra, 64, 32, [64 * 4, 0, 0], data, 88)
            .expect("valid bgra frame");

        let cloned = frame.clone();
        assert_eq!(cloned.as_bytes().as_ptr(), frame.as_bytes().as_ptr());
        assert_eq!(cloned.as_bytes().as_ptr(), orig_ptr);

        // Shared clone falls back to cloning bytes while original frame stays intact.
        let copied = cloned.into_bytes();
        assert_ne!(copied.as_ptr(), orig_ptr);
        assert_eq!(copied.len(), 64 * 4 * 32);
        assert_eq!(copied[0], 0x3C);

        // Once refcount returns to 1, into_bytes() unwraps zero-copy.
        let unwrapped = frame.into_bytes();
        assert_eq!(unwrapped.as_ptr(), orig_ptr);
        assert_eq!(unwrapped.len(), 64 * 4 * 32);
    }
}
