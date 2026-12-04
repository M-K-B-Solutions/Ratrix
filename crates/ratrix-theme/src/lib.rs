//! Centralized 100% pure monochrome dark design tokens for Ratrix.
//!
//! Hard Invariant: Every color token in Ratrix is a pure neutral gray (`R == G == B`)
//! ranging from `#000000` to `#FFFFFF`, with zero hue saturation, zero blur,
//! and sharp corners (`0px` default, `2px` maximum).

#[cfg(not(any(target_os = "linux", target_os = "windows")))]
compile_error!("Ratrix targets Linux and Windows desktop platforms only.");

/// A 24-bit pure neutral grayscale RGB color (`0x00RRGGBB`) guaranteed to satisfy `R == G == B`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct MonoColor {
    hex: u32,
}

impl MonoColor {
    /// Constructs a [`MonoColor`] from a 24-bit `0xRRGGBB` hex literal.
    ///
    /// Panics at compile time (in `const` contexts) or runtime if `hex > 0xFF_FF_FF`
    /// or if the red, green, and blue channels are not strictly identical (`R == G == B`).
    pub const fn from_rgb_hex(hex: u32) -> Self {
        assert!(hex <= 0xFF_FF_FF, "RGB hex literal must fit within 24 bits");
        let r = ((hex >> 16) & 0xFF) as u8;
        let g = ((hex >> 8) & 0xFF) as u8;
        let b = (hex & 0xFF) as u8;
        assert!(
            r == g && g == b,
            "Ratrix monochrome invariant violated: R, G, and B channels must be equal"
        );
        Self { hex }
    }

    /// Constructs a [`MonoColor`] from a single 8-bit neutral luminance byte `v` (`0x00..=0xFF`).
    pub const fn from_luma(v: u8) -> Self {
        let ch = v as u32;
        Self {
            hex: (ch << 16) | (ch << 8) | ch,
        }
    }

    /// Returns the raw `0x00RRGGBB` value suitable for `gpui::rgb(...)`.
    #[inline]
    pub const fn as_u32(self) -> u32 {
        self.hex
    }

    /// Returns the red channel (`0..=255`).
    #[inline]
    pub const fn r(self) -> u8 {
        ((self.hex >> 16) & 0xFF) as u8
    }

    /// Returns the green channel (`0..=255`).
    #[inline]
    pub const fn g(self) -> u8 {
        ((self.hex >> 8) & 0xFF) as u8
    }

    /// Returns the blue channel (`0..=255`).
    #[inline]
    pub const fn b(self) -> u8 {
        (self.hex & 0xFF) as u8
    }

    /// Returns the neutral grayscale luminance byte (`R == G == B`).
    #[inline]
    pub const fn luma(self) -> u8 {
        self.r()
    }
}

/// Locked 100% pure monochrome dark palette (`SPEC.md` §5.2).
pub mod palette {
    use crate::MonoColor;

    /// `#000000` — Deepest canvas, video stage backdrop, Space rail background.
    pub const BG_VOID: MonoColor = MonoColor::from_rgb_hex(0x000000);
    /// `#0A0A0A` — Primary window surface, clean chat feed background.
    pub const BG_BASE: MonoColor = MonoColor::from_rgb_hex(0x0A0A0A);
    /// `#141414` — Sidebars, composer box, panels, modals.
    pub const BG_ELEVATED: MonoColor = MonoColor::from_rgb_hex(0x141414);
    /// `#1F1F1F` — Subtle structural hover fill.
    pub const BG_HOVER: MonoColor = MonoColor::from_rgb_hex(0x1F1F1F);

    /// `#262626` — `1px` layout grid seams and structural dividers.
    pub const BORDER_SUBTLE: MonoColor = MonoColor::from_rgb_hex(0x262626);
    /// `#525252` — Focused inputs, active containers, tactile buttons.
    pub const BORDER_STRONG: MonoColor = MonoColor::from_rgb_hex(0x525252);
    /// `#FFFFFF` — Active selection frames, critical focus borders.
    pub const BORDER_BRIGHT: MonoColor = MonoColor::from_rgb_hex(0xFFFFFF);

    /// `#7A7A7A` — Timestamps, secondary metadata, disabled labels.
    pub const TEXT_MUTED: MonoColor = MonoColor::from_rgb_hex(0x7A7A7A);
    /// `#B5B5B5` — Channel names, subtitles, settings descriptions.
    pub const TEXT_SECONDARY: MonoColor = MonoColor::from_rgb_hex(0xB5B5B5);
    /// `#F2F2F2` — Message body text (crisp without harsh halation).
    pub const TEXT_PRIMARY: MonoColor = MonoColor::from_rgb_hex(0xF2F2F2);

    /// `#FFFFFF` — Active inverted surfaces, bold headers, primary focus.
    pub const PURE_WHITE: MonoColor = MonoColor::from_rgb_hex(0xFFFFFF);
    /// `#000000` — Text and icons rendered on `#FFFFFF` inverted surfaces.
    pub const INVERT_FG: MonoColor = MonoColor::from_rgb_hex(0x000000);

    /// Exhaustive registry of all color tokens in `ratrix-theme` for invariant auditing.
    pub const ALL_COLOR_TOKENS: &[(&str, MonoColor)] = &[
        ("BG_VOID", BG_VOID),
        ("BG_BASE", BG_BASE),
        ("BG_ELEVATED", BG_ELEVATED),
        ("BG_HOVER", BG_HOVER),
        ("BORDER_SUBTLE", BORDER_SUBTLE),
        ("BORDER_STRONG", BORDER_STRONG),
        ("BORDER_BRIGHT", BORDER_BRIGHT),
        ("TEXT_MUTED", TEXT_MUTED),
        ("TEXT_SECONDARY", TEXT_SECONDARY),
        ("TEXT_PRIMARY", TEXT_PRIMARY),
        ("PURE_WHITE", PURE_WHITE),
        ("INVERT_FG", INVERT_FG),
    ];
}

/// Border widths, corner radii, and zero-blur tactile offset shadow metrics (`SPEC.md` §5.3).
pub mod borders {
    /// `1px` standard layout grid seam and structural border width.
    pub const BORDER_THIN: f32 = 1.0;
    /// `2px` active selection frame, modal border, and critical focus border width.
    pub const BORDER_THICK: f32 = 2.0;

    /// `1px` Swiss hairline divider width between structural regions and rows.
    pub const HAIRLINE_DIVIDER: f32 = BORDER_THIN;
    /// `2px` left accent bar width for active sidebar items, quoted replies, and banners.
    pub const ACCENT_BAR_WIDTH: f32 = BORDER_THICK;

    /// `0px` default sharp corner radius across all surfaces and controls.
    pub const RADIUS_SHARP: f32 = 0.0;
    /// `2px` absolute architectural maximum corner radius (`SPEC.md` §5.3 Rule 1).
    pub const RADIUS_MAX: f32 = 2.0;

    /// `2px` X/Y mechanical hard shadow offset for tactile buttons and soundboard pads.
    pub const HARD_SHADOW_OFFSET_PX: f32 = 2.0;
    /// `0px` blur radius — soft drop shadows and glow halos are strictly banned.
    pub const HARD_SHADOW_BLUR_PX: f32 = 0.0;
    /// `0px` spread radius for crisp offset edges.
    pub const HARD_SHADOW_SPREAD_PX: f32 = 0.0;
}

/// 4px technical spacing grid and window chrome dimensions.
pub mod spacing {
    /// `2px` micro spacing strictly for intra-row continuation alignment and compact tags.
    pub const SPACE_MICRO: f32 = 2.0;
    pub const SPACE_0: f32 = 0.0;
    pub const SPACE_1: f32 = 4.0;
    pub const SPACE_2: f32 = 8.0;
    pub const SPACE_3: f32 = 12.0;
    pub const SPACE_4: f32 = 16.0;
    pub const SPACE_5: f32 = 20.0;
    pub const SPACE_6: f32 = 24.0;
    pub const SPACE_8: f32 = 32.0;

    /// Razor-thin top monospace E2EE/status bar height.
    pub const TOP_STATUS_BAR_HEIGHT: f32 = 28.0;
    /// Sleek single-line dismissible E2EE recovery banner height.
    pub const RECOVERY_BANNER_HEIGHT: f32 = 32.0;
    /// Layout A narrow Space icon rail width.
    pub const SPACE_RAIL_WIDTH: f32 = 56.0;
    /// Layout A Space icon tile edge length.
    pub const SPACE_TILE_SIZE: f32 = 36.0;
    /// Layout A Room & Voice channel tree width.
    pub const ROOM_TREE_WIDTH: f32 = 240.0;
    /// Layout B compact left room rail width.
    pub const COMPACT_RAIL_WIDTH: f32 = 196.0;
    /// Layout B collapsible right-side chat drawer width.
    pub const CHAT_DRAWER_WIDTH: f32 = 320.0;
    /// Side-by-side Thread Drawer width.
    pub const THREAD_DRAWER_WIDTH: f32 = 340.0;
    /// Room header bar height.
    pub const ROOM_HEADER_HEIGHT: f32 = 40.0;
    /// Persistent bottom user/mic/deafen/settings bar height.
    pub const USER_BAR_HEIGHT: f32 = 48.0;
    /// Compact single-line bottom Call Control Strip height.
    pub const CALL_CONTROL_BAR_HEIGHT: f32 = 44.0;
    /// Message composer bar height (single-line baseline).
    pub const COMPOSER_BAR_HEIGHT: f32 = 48.0;
    /// Minimum multiline composer container height.
    pub const COMPOSER_MIN_HEIGHT: f32 = 48.0;
    /// Maximum multiline composer container height (before internal scroll).
    pub const COMPOSER_MAX_HEIGHT: f32 = 144.0;
    /// Fixed left tabular timestamp gutter width for aligned timeline rows.
    pub const TIMESTAMP_GUTTER_WIDTH: f32 = 56.0;
    /// `Ctrl+K` Quick-Jump command palette width.
    pub const QUICK_JUMP_MODAL_WIDTH: f32 = 560.0;
    /// Framed Settings modal width.
    pub const SETTINGS_MODAL_WIDTH: f32 = 660.0;
}

/// Platform-native grotesque sans-serif and strict tabular monospace typography pairing.
pub mod typography {
    /// Clean geometric sans-serif family for message body copy and prose descriptions.
    #[cfg(target_os = "linux")]
    pub const FONT_UI_SANS: &str = "sans-serif";

    /// Clean geometric sans-serif family for message body copy and prose descriptions.
    #[cfg(target_os = "windows")]
    pub const FONT_UI_SANS: &str = "Segoe UI";

    /// Strict tabular monospace family for `[E2EE: ...]` tags, timestamps, bitrates, FPS, and chrome.
    #[cfg(target_os = "linux")]
    pub const FONT_TABULAR_MONO: &str = "monospace";

    /// Strict tabular monospace family for `[E2EE: ...]` tags, timestamps, bitrates, FPS, and chrome.
    #[cfg(target_os = "windows")]
    pub const FONT_TABULAR_MONO: &str = "Consolas";

    /// `10px` — Micro hover timestamps, `(edited)` tag, code block headers, compact pad metadata.
    pub const TEXT_2XS: f32 = 10.0;
    /// `11px` — Monospace status badges, telemetry HUD counters, compact timestamps.
    pub const TEXT_XS: f32 = 11.0;
    /// `12px` — Channel tree items, helper descriptions, section headers.
    pub const TEXT_SM: f32 = 12.0;
    /// `14px` — Message body copy for effortless long-session reading.
    pub const TEXT_BASE: f32 = 14.0;
    /// `16px` — Active room title and modal section titles.
    pub const TEXT_MD: f32 = 16.0;
    /// `18px` — Modal primary title.
    pub const TEXT_LG: f32 = 18.0;

    /// `16px` — Compact monospace chrome and metadata line height.
    pub const LINE_HEIGHT_COMPACT: f32 = 16.0;
    /// `20px` — Input field line height.
    pub const LINE_HEIGHT_INPUT: f32 = 20.0;
    /// `21px` — Message body copy line height (`1.5x` on `14px` body).
    pub const LINE_HEIGHT_BODY: f32 = 21.0;
}

#[cfg(test)]
mod tests {
    use crate::{borders, palette, typography, MonoColor};

    #[test]
    fn every_color_token_is_pure_neutral_grayscale() {
        assert_eq!(
            palette::ALL_COLOR_TOKENS.len(),
            12,
            "All 12 SPEC.md §5.2 tokens must be registered in ALL_COLOR_TOKENS"
        );

        for &(name, color) in palette::ALL_COLOR_TOKENS {
            let r = color.r();
            let g = color.g();
            let b = color.b();
            assert!(
                r == g && g == b,
                "Token {name} ({:#08X}) violated R == G == B: r={r}, g={g}, b={b}",
                color.as_u32()
            );
            assert_eq!(color.luma(), r);
            assert_eq!(MonoColor::from_luma(r), color);
        }
    }

    #[test]
    fn color_tokens_match_locked_spec_hex_table() {
        assert_eq!(palette::BG_VOID.as_u32(), 0x000000);
        assert_eq!(palette::BG_BASE.as_u32(), 0x0A0A0A);
        assert_eq!(palette::BG_ELEVATED.as_u32(), 0x141414);
        assert_eq!(palette::BG_HOVER.as_u32(), 0x1F1F1F);
        assert_eq!(palette::BORDER_SUBTLE.as_u32(), 0x262626);
        assert_eq!(palette::BORDER_STRONG.as_u32(), 0x525252);
        assert_eq!(palette::BORDER_BRIGHT.as_u32(), 0xFFFFFF);
        assert_eq!(palette::TEXT_MUTED.as_u32(), 0x7A7A7A);
        assert_eq!(palette::TEXT_SECONDARY.as_u32(), 0xB5B5B5);
        assert_eq!(palette::TEXT_PRIMARY.as_u32(), 0xF2F2F2);
        assert_eq!(palette::PURE_WHITE.as_u32(), 0xFFFFFF);
        assert_eq!(palette::INVERT_FG.as_u32(), 0x000000);
    }

    #[test]
    fn surface_and_text_ramps_are_strictly_monotonic() {
        let ramp = [
            palette::BG_VOID,
            palette::BG_BASE,
            palette::BG_ELEVATED,
            palette::BG_HOVER,
            palette::BORDER_SUBTLE,
            palette::BORDER_STRONG,
            palette::TEXT_MUTED,
            palette::TEXT_SECONDARY,
            palette::TEXT_PRIMARY,
            palette::PURE_WHITE,
        ];

        for pair in ramp.windows(2) {
            assert!(
                pair[0].luma() < pair[1].luma(),
                "Expected strictly ascending luminance: {:?} < {:?}",
                pair[0],
                pair[1]
            );
        }

        assert_eq!(palette::PURE_WHITE.luma(), 255);
        assert_eq!(palette::INVERT_FG.luma(), 0);
    }

    #[test]
    fn border_radius_and_shadow_invariants_hold() {
        const {
            assert!(borders::RADIUS_MAX <= 2.0);
            assert!(borders::BORDER_THIN >= 1.0);
            assert!(borders::BORDER_THICK > borders::BORDER_THIN);
        }
        assert_eq!(std::hint::black_box(borders::RADIUS_SHARP), 0.0);
        assert!(std::hint::black_box(borders::RADIUS_MAX) <= 2.0);
        assert_eq!(std::hint::black_box(borders::HARD_SHADOW_BLUR_PX), 0.0);
        assert_eq!(std::hint::black_box(borders::HARD_SHADOW_SPREAD_PX), 0.0);
    }

    #[test]
    fn typography_tokens_are_non_empty_and_distinct() {
        let sans = std::hint::black_box(typography::FONT_UI_SANS);
        let mono = std::hint::black_box(typography::FONT_TABULAR_MONO);
        assert!(!sans.is_empty());
        assert!(!mono.is_empty());
        assert_ne!(sans, mono);
    }

    #[test]
    fn spacing_and_typography_scales_are_strictly_monotonic() {
        let spaces = [
            crate::spacing::SPACE_0,
            crate::spacing::SPACE_MICRO,
            crate::spacing::SPACE_1,
            crate::spacing::SPACE_2,
            crate::spacing::SPACE_3,
            crate::spacing::SPACE_4,
            crate::spacing::SPACE_5,
            crate::spacing::SPACE_6,
            crate::spacing::SPACE_8,
        ];
        for pair in spaces.windows(2) {
            assert!(
                pair[0] < pair[1],
                "Spacing ramp must ascend: {} < {}",
                pair[0],
                pair[1]
            );
        }

        let text_sizes = [
            typography::TEXT_2XS,
            typography::TEXT_XS,
            typography::TEXT_SM,
            typography::TEXT_BASE,
            typography::TEXT_MD,
            typography::TEXT_LG,
        ];
        for pair in text_sizes.windows(2) {
            assert!(
                pair[0] < pair[1],
                "Typography ramp must ascend: {} < {}",
                pair[0],
                pair[1]
            );
        }

        const {
            assert!(typography::LINE_HEIGHT_COMPACT < typography::LINE_HEIGHT_INPUT);
            assert!(typography::LINE_HEIGHT_INPUT < typography::LINE_HEIGHT_BODY);
            assert!(crate::spacing::COMPOSER_MIN_HEIGHT < crate::spacing::COMPOSER_MAX_HEIGHT);
        }
        assert_eq!(
            std::hint::black_box(borders::HAIRLINE_DIVIDER),
            borders::BORDER_THIN
        );
        assert_eq!(
            std::hint::black_box(borders::ACCENT_BAR_WIDTH),
            borders::BORDER_THICK
        );
    }

    #[test]
    #[should_panic(expected = "Ratrix monochrome invariant violated")]
    fn rejects_non_neutral_slate_hue() {
        let _ = MonoColor::from_rgb_hex(0x1E293B);
    }

    #[test]
    #[should_panic(expected = "RGB hex literal must fit within 24 bits")]
    fn rejects_out_of_range_hex() {
        let _ = MonoColor::from_rgb_hex(0x01_FF_FF_FF);
    }
}
