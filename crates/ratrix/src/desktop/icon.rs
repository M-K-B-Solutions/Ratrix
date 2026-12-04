//! Monochrome 32x32 Mean Rat system tray icon (`assets/icons/tray/ratrix-tray-32.png`).
//!
//! Pre-extracted 32x32 RGBA alpha mask combined with `ratrix-theme::palette` pure neutral
//! grayscale values so every emitted pixel satisfies `R == G == B`.

use ratrix_theme::palette;

pub const TRAY_ICON_SIZE: usize = 32;

/// Pre-extracted alpha channel from `assets/icons/tray/ratrix-tray-32.png` (32x32 RGBA,
/// where every pixel's RGB channels are pure white `255, 255, 255`).
#[rustfmt::skip]
const MEAN_RAT_TRAY_ALPHA: [u8; TRAY_ICON_SIZE * TRAY_ICON_SIZE] = [
      0,   0,   0,   0,   0,   0,   0,   0,   0,   0,   0,   0,   0,   0,   0,   0,   0,   0,   0,   0,   0,   0,   0,   0,   0,   0,   0,   0,   0,   0,   0,   0,
      0,   0,   0,   0,   2,   1,   0,   0,   0,   0,   0,   0,   0,   0,   0,   0,   0,   0,   0,   0,   0,   0,   0,   0,   0,   0,   1,   2,   0,   0,   0,   0,
      0,   0,   0,   0,   0,   0,   3,   0,   0,   0,   0,   0,   0,   0,   0,   0,   0,   0,   0,   0,   0,   0,   0,   0,   0,   3,   0,   0,   0,   0,   0,   0,
      0,   2,   1,  56, 163,  16,   0,   4,   0,   0,   0,   0,   0,   0,   2,   2,   1,   2,   0,   0,   0,   0,   0,   0,   4,   0,  11, 158,  68,   1,   3,   0,
      0,   4,   0, 149, 255, 217,  67,   0,   1,   2,   0,   0,   2,   3,   0,   0,   0,   0,   3,   2,   0,   0,   2,   2,   0,  58, 210, 255, 165,   0,   3,   0,
      1,   0,  16, 236, 252, 255, 255, 131,   2,   0,   4,   4,   0,   0,  48, 179, 186,  55,   0,   0,   3,   4,   0,   0, 120, 251, 255, 251, 244,  25,   0,   2,
      4,   0,  98, 255, 252, 253, 253, 255, 194,  40,   0,   0,  32, 152, 250, 255, 255, 254, 160,  38,   0,   0,  32, 184, 255, 254, 252, 251, 255, 114,   0,   4,
      1,   3, 203, 254, 252, 255, 255, 250, 255, 241,  98, 123, 240, 255, 255, 252, 252, 255, 255, 245, 132,  92, 235, 255, 250, 255, 255, 252, 254, 216,   7,   1,
      1,   4, 208, 254, 254, 250, 248, 255, 252, 255, 255, 255, 255, 252, 254, 255, 255, 255, 252, 255, 255, 255, 255, 251, 255, 250, 248, 254, 254, 220,   8,   1,
      4,   0, 104, 255, 252, 249, 118, 239, 254, 251, 252, 252, 254, 255, 255, 255, 255, 255, 255, 254, 252, 252, 251, 253, 246, 117, 245, 253, 255, 121,   0,   4,
      1,   0,  19, 239, 253, 255,  88,  68, 255, 255, 254, 253, 255, 255, 255, 255, 255, 255, 255, 255, 254, 253, 255, 255,  82,  72, 255, 252, 246,  29,   0,   2,
      0,   3,   0, 157, 255, 251, 156,   0, 121, 174, 253, 255, 251, 255, 255, 254, 254, 255, 255, 252, 255, 255, 175, 130,   0, 140, 251, 254, 173,   0,   3,   0,
      0,   3,   1,  55, 255, 255, 205,   2,   0,   0,  75, 226, 255, 251, 254, 255, 255, 254, 251, 255, 233,  85,   0,   0,   2, 190, 255, 255,  69,   1,   3,   0,
      0,   0,   1,   0,  54, 137, 194,   7,  56,  21,   0,  26, 177, 255, 255, 243, 242, 254, 255, 187,  33,   0,  15,  61,   2, 187, 143,  59,   1,   1,   0,   0,
      0,   0,   0,   0,   0,   0,   3,  17, 239, 222,  85,   0,   0, 111, 255, 131, 115, 255, 122,   0,   0,  77, 214, 248,  24,   4,   0,   0,   0,   0,   0,   0,
      0,   0,   0,   0,   2,   8,   0, 119, 255, 255, 255, 177,  42,   0,  61,  13,   6,  65,   0,  34, 169, 255, 255, 255, 135,   0,   7,   3,   0,   0,   0,   0,
      0,   0,   0,   0,   1,   1,  13, 232, 254, 252, 253, 255, 248,  85,   0, 143, 155,   0,  71, 244, 255, 253, 252, 254, 240,  21,   0,   2,   0,   0,   0,   0,
      0,   0,   0,   0,   3,   0, 129, 255, 251, 255, 254, 250, 248,  66, 158, 255, 255, 171,  58, 245, 250, 254, 255, 251, 254, 144,   0,   3,   0,   0,   0,   0,
      0,   0,   0,   0,   2,   2, 185, 255, 254, 252, 254, 255, 228, 194, 255, 250, 250, 255, 200, 221, 255, 254, 252, 254, 255, 198,   5,   1,   1,   0,   0,   0,
      0,   0,   0,   0,   1,   2,   9, 124, 246, 255, 252, 254, 236, 255, 255, 255, 255, 255, 255, 237, 253, 252, 255, 251, 133,  12,   1,   1,   0,   0,   0,   0,
      0,   0,   0,   0,   0,   0,   0,   0,  45, 186, 255, 242, 137, 253, 230, 239, 239, 229, 253, 142, 232, 255, 194,  53,   0,   0,   0,   0,   0,   0,   0,   0,
      0,   0,   0,   0,   0,   0,   1,   4,   0,   0, 115, 156,  70, 255, 102,  14,  15,  88, 255,  81, 144, 127,   0,   0,   4,   1,   0,   0,   0,   0,   0,   0,
      0,   0,   0,   0,   0,   0,   0,   0,   2,   1,   0,   0,  61, 255, 234,  18,   6, 226, 255,  75,   0,   0,   0,   2,   0,   0,   0,   0,   0,   0,   0,   0,
      0,   0,   0,   0,   0,   0,   0,   0,   0,   0,   6,   0,  46, 252, 255, 203, 195, 255, 253,  59,   0,   6,   1,   0,   0,   0,   0,   0,   0,   0,   0,   0,
      0,   0,   0,   0,   0,   0,   0,   0,   0,   0,   2,   0,  32, 255, 238, 183, 181, 235, 255,  44,   0,   3,   0,   0,   0,   0,   0,   0,   0,   0,   0,   0,
      0,   0,   0,   0,   0,   0,   0,   0,   0,   0,   1,   0,  14, 101,  46,   0,   0,  42, 101,  19,   0,   1,   0,   0,   0,   0,   0,   0,   0,   0,   0,   0,
      0,   0,   0,   0,   0,   0,   0,   0,   0,   0,   0,   4,   0,  79, 231, 115, 101, 232,  94,   0,   4,   0,   0,   0,   0,   0,   0,   0,   0,   0,   0,   0,
      0,   0,   0,   0,   0,   0,   0,   0,   0,   0,   0,   3,   0,  67, 255, 124, 107, 255,  82,   1,   3,   0,   0,   0,   0,   0,   0,   0,   0,   0,   0,   0,
      0,   0,   0,   0,   0,   0,   0,   0,   0,   0,   0,   2,   0,  26, 255, 131, 113, 255,  37,   0,   2,   0,   0,   0,   0,   0,   0,   0,   0,   0,   0,   0,
      0,   0,   0,   0,   0,   0,   0,   0,   0,   0,   0,   0,   2,   0, 111, 110, 100, 121,   2,   2,   0,   0,   0,   0,   0,   0,   0,   0,   0,   0,   0,   0,
      0,   0,   0,   0,   0,   0,   0,   0,   0,   0,   0,   0,   0,   0,   0,   1,   2,   0,   0,   0,   0,   0,   0,   0,   0,   0,   0,   0,   0,   0,   0,   0,
      0,   0,   0,   0,   0,   0,   0,   0,   0,   0,   0,   0,   0,   0,   3,   0,   0,   3,   0,   0,   0,   0,   0,   0,   0,   0,   0,   0,   0,   0,   0,   0,
];

fn generate_mono_pixels(has_unread: bool) -> Vec<[u8; 4]> {
    let fg = palette::PURE_WHITE.luma();
    let bg = palette::BG_VOID.luma();

    let mut rgba: Vec<[u8; 4]> = MEAN_RAT_TRAY_ALPHA
        .iter()
        .map(|&alpha| [fg, fg, fg, alpha])
        .collect();

    // Sharp 0px-corner unread square indicator in top-right corner with 1px BG_VOID cutout.
    if has_unread {
        for y in 0..=4 {
            for x in 27..=31 {
                let is_cutout = x == 27 || y == 4;
                let luma = if is_cutout { bg } else { fg };
                rgba[y * TRAY_ICON_SIZE + x] = [luma, luma, luma, 255];
            }
        }
    }

    rgba
}

/// Generates big-endian ARGB32 pixel bytes required by Linux `ksni::Icon`.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub fn generate_argb32(has_unread: bool) -> Vec<u8> {
    let pixels = generate_mono_pixels(has_unread);
    let mut out = Vec::with_capacity(pixels.len() * 4);
    for [r, g, b, a] in pixels {
        out.extend_from_slice(&[a, r, g, b]);
    }
    out
}

/// Generates RGBA32 pixel bytes required by Windows `tray_icon::Icon::from_rgba`.
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub fn generate_rgba32(has_unread: bool) -> Vec<u8> {
    let pixels = generate_mono_pixels(has_unread);
    let mut out = Vec::with_capacity(pixels.len() * 4);
    for [r, g, b, a] in pixels {
        out.extend_from_slice(&[r, g, b, a]);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::{generate_argb32, generate_rgba32, TRAY_ICON_SIZE};

    #[test]
    fn tray_icon_pixels_are_100_percent_neutral_grayscale() {
        assert_eq!(TRAY_ICON_SIZE, 32);
        for unread in [false, true] {
            let argb = generate_argb32(unread);
            assert_eq!(argb.len(), TRAY_ICON_SIZE * TRAY_ICON_SIZE * 4);
            let mut has_opaque = false;
            let mut has_transparent = false;
            for px in argb.as_chunks::<4>().0 {
                let [a, r, g, b] = *px;
                if a == 0 {
                    has_transparent = true;
                } else {
                    if a == 255 {
                        has_opaque = true;
                    }
                    assert_eq!(r, g);
                    assert_eq!(g, b);
                }
            }
            assert!(has_opaque && has_transparent);

            let rgba = generate_rgba32(unread);
            assert_eq!(rgba.len(), TRAY_ICON_SIZE * TRAY_ICON_SIZE * 4);
            for px in rgba.as_chunks::<4>().0 {
                let [r, g, b, a] = *px;
                if a > 0 {
                    assert_eq!(r, g);
                    assert_eq!(g, b);
                }
            }
        }

        assert_ne!(generate_rgba32(false), generate_rgba32(true));
    }
}
