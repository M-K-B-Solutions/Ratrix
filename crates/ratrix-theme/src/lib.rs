//! Centralized dark monochrome + restrained semantic accent design tokens for Ratrix.
//!
//! Hard Invariant:
//! - Every surface and neutral typography token in [`palette`] is a [`MonoColor`]
//!   (`R == G == B`, `#000000` to `#FFFFFF`), with zero blue/slate tints, zero blur,
//!   zero decorative gradients, and sharp corners (`0px` default, `2px` maximum).
//! - Color accents are strictly scoped via [`SemanticColor`] / [`semantic`] to three
//!   dark-first functional states only: [`SemanticHue::Ok`] (Green),
//!   [`SemanticHue::Warn`] (Amber), and [`SemanticHue::Danger`] (Red).

#[cfg(not(any(target_os = "linux", target_os = "windows")))]
compile_error!("Ratrix targets Linux and Windows desktop platforms only.");

mod runtime;

pub use runtime::{
    apply_runtime_theme, reset_runtime_theme, resolve_mono, resolve_semantic, ThemeOverridePalette,
};

/// A 24-bit pure neutral grayscale RGB color (`0x00RRGGBB`) guaranteed to satisfy `R == G == B`.
#[derive(Debug, Clone, Copy)]
pub struct MonoColor {
    hex: u32,
    slot: Option<u8>,
}

impl PartialEq for MonoColor {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        self.hex == other.hex
    }
}

impl Eq for MonoColor {}

impl std::hash::Hash for MonoColor {
    #[inline]
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.hex.hash(state);
    }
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
        Self { hex, slot: None }
    }

    /// Constructs a [`MonoColor`] bound to an explicit runtime theme override slot.
    pub(crate) const fn with_slot(hex: u32, slot: u8) -> Self {
        let base = Self::from_rgb_hex(hex);
        Self {
            hex: base.hex,
            slot: Some(slot),
        }
    }

    /// Returns the runtime override slot index for locked palette tokens, if bound.
    #[inline]
    pub(crate) const fn slot(self) -> Option<u8> {
        self.slot
    }

    /// Constructs a [`MonoColor`] from a single 8-bit neutral luminance byte `v` (`0x00..=0xFF`).
    pub const fn from_luma(v: u8) -> Self {
        let ch = v as u32;
        Self {
            hex: (ch << 16) | (ch << 8) | ch,
            slot: None,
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
    use crate::{runtime, MonoColor};

    /// `#000000` — Deepest canvas, video stage backdrop, Space rail background.
    pub const BG_VOID: MonoColor = MonoColor::with_slot(0x000000, runtime::M_BG_VOID as u8);
    /// `#0A0A0A` — Primary window surface, clean chat feed background.
    pub const BG_BASE: MonoColor = MonoColor::with_slot(0x0A0A0A, runtime::M_BG_BASE as u8);
    /// `#141414` — Sidebars, composer box, panels, modals.
    pub const BG_ELEVATED: MonoColor = MonoColor::with_slot(0x141414, runtime::M_BG_ELEVATED as u8);
    /// `#1F1F1F` — Subtle structural hover fill.
    pub const BG_HOVER: MonoColor = MonoColor::with_slot(0x1F1F1F, runtime::M_BG_HOVER as u8);

    /// `#262626` — `1px` layout grid seams and structural dividers.
    pub const BORDER_SUBTLE: MonoColor =
        MonoColor::with_slot(0x262626, runtime::M_BORDER_SUBTLE as u8);
    /// `#525252` — Focused inputs, active containers, tactile buttons.
    pub const BORDER_STRONG: MonoColor =
        MonoColor::with_slot(0x525252, runtime::M_BORDER_STRONG as u8);
    /// `#FFFFFF` — Active selection frames, critical focus borders.
    pub const BORDER_BRIGHT: MonoColor =
        MonoColor::with_slot(0xFFFFFF, runtime::M_BORDER_BRIGHT as u8);

    /// `#7A7A7A` — Timestamps, secondary metadata, disabled labels.
    pub const TEXT_MUTED: MonoColor = MonoColor::with_slot(0x7A7A7A, runtime::M_TEXT_MUTED as u8);
    /// `#B5B5B5` — Channel names, subtitles, settings descriptions.
    pub const TEXT_SECONDARY: MonoColor =
        MonoColor::with_slot(0xB5B5B5, runtime::M_TEXT_SECONDARY as u8);
    /// `#F2F2F2` — Message body text (crisp without harsh halation).
    pub const TEXT_PRIMARY: MonoColor =
        MonoColor::with_slot(0xF2F2F2, runtime::M_TEXT_PRIMARY as u8);

    /// `#FFFFFF` — Active inverted surfaces, bold headers, primary focus.
    pub const PURE_WHITE: MonoColor = MonoColor::with_slot(0xFFFFFF, runtime::M_PURE_WHITE as u8);
    /// `#000000` — Text and icons rendered on `#FFFFFF` inverted surfaces.
    pub const INVERT_FG: MonoColor = MonoColor::with_slot(0x000000, runtime::M_INVERT_FG as u8);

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

/// Strictly permitted semantic accent hues in Ratrix (`OK` green, `WARN` amber, `DANGER` red).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SemanticHue {
    /// Green: connected, live, low ping (`< 80 ms`), and verified E2EE.
    Ok,
    /// Amber: degraded, medium ping (`80–180 ms`), unverified E2EE, and warning notices.
    Warn,
    /// Red: danger actions, errors, high ping (`> 180 ms`), packet loss (`> 2%`), and mute alerts.
    Danger,
}

/// A 24-bit dark-first semantic accent color (`0x00RRGGBB`) restricted to [`SemanticHue`].
#[derive(Debug, Clone, Copy)]
pub struct SemanticColor {
    hex: u32,
    hue: SemanticHue,
    slot: Option<u8>,
}

impl PartialEq for SemanticColor {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        self.hex == other.hex && self.hue == other.hue
    }
}

impl Eq for SemanticColor {}

impl std::hash::Hash for SemanticColor {
    #[inline]
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.hex.hash(state);
        self.hue.hash(state);
    }
}

impl SemanticColor {
    /// Constructs a [`SemanticColor`] from a 24-bit `0xRRGGBB` hex literal and validates its hue.
    pub const fn from_rgb_hex(hex: u32, hue: SemanticHue) -> Self {
        assert!(hex <= 0xFF_FF_FF, "RGB hex literal must fit within 24 bits");
        let r = ((hex >> 16) & 0xFF) as u8;
        let g = ((hex >> 8) & 0xFF) as u8;
        let b = (hex & 0xFF) as u8;
        match hue {
            SemanticHue::Ok => assert!(g > r && g > b, "SemanticHue::Ok must be green-dominant"),
            SemanticHue::Warn => {
                assert!(
                    r >= g && g > b,
                    "SemanticHue::Warn must be amber/yellow-dominant"
                )
            }
            SemanticHue::Danger => {
                assert!(r > g && r > b, "SemanticHue::Danger must be red-dominant")
            }
        }
        Self {
            hex,
            hue,
            slot: None,
        }
    }

    /// Constructs a [`SemanticColor`] bound to an explicit runtime theme override slot.
    pub(crate) const fn with_slot(hex: u32, hue: SemanticHue, slot: u8) -> Self {
        let base = Self::from_rgb_hex(hex, hue);
        Self {
            hex: base.hex,
            hue: base.hue,
            slot: Some(slot),
        }
    }

    /// Returns the runtime override slot index for locked semantic tokens, if bound.
    #[inline]
    pub(crate) const fn slot(self) -> Option<u8> {
        self.slot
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

    /// Returns the validated [`SemanticHue`] category for this token.
    #[inline]
    pub const fn hue(self) -> SemanticHue {
        self.hue
    }
}

/// Paired dark-first foreground, border, and subtle surface tint tokens for one [`SemanticHue`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SemanticTone {
    pub fg: SemanticColor,
    pub border: SemanticColor,
    pub bg: SemanticColor,
    pub bg_hover: SemanticColor,
}

/// Strictly scoped green/amber/red semantic accent tokens layered over the monochrome base.
pub mod semantic {
    use crate::{runtime, SemanticColor, SemanticHue, SemanticTone};

    /// `#58C487` — Restrained green foreground for connected/live/low-ping/verified states.
    pub const OK_FG: SemanticColor =
        SemanticColor::with_slot(0x58C487, SemanticHue::Ok, runtime::S_OK_FG as u8);
    /// `#2D6A47` — Crisp `1px` green border for connected/verified badges.
    pub const OK_BORDER: SemanticColor =
        SemanticColor::with_slot(0x2D6A47, SemanticHue::Ok, runtime::S_OK_BORDER as u8);
    /// `#0D1C14` — Dark green surface tint (`BG_BASE` luminance range).
    pub const OK_BG: SemanticColor =
        SemanticColor::with_slot(0x0D1C14, SemanticHue::Ok, runtime::S_OK_BG as u8);
    /// `#132A1E` — Dark green hover surface tint.
    pub const OK_BG_HOVER: SemanticColor =
        SemanticColor::with_slot(0x132A1E, SemanticHue::Ok, runtime::S_OK_BG_HOVER as u8);

    /// Paired [`SemanticTone`] for [`SemanticHue::Ok`].
    pub const OK: SemanticTone = SemanticTone {
        fg: OK_FG,
        border: OK_BORDER,
        bg: OK_BG,
        bg_hover: OK_BG_HOVER,
    };

    /// `#E0B050` — Restrained amber foreground for degraded/medium-ping/unverified/warning states.
    pub const WARN_FG: SemanticColor =
        SemanticColor::with_slot(0xE0B050, SemanticHue::Warn, runtime::S_WARN_FG as u8);
    /// `#7A5C22` — Crisp `1px` amber border for warnings and unverified badges.
    pub const WARN_BORDER: SemanticColor =
        SemanticColor::with_slot(0x7A5C22, SemanticHue::Warn, runtime::S_WARN_BORDER as u8);
    /// `#1C160B` — Dark amber surface tint.
    pub const WARN_BG: SemanticColor =
        SemanticColor::with_slot(0x1C160B, SemanticHue::Warn, runtime::S_WARN_BG as u8);
    /// `#2A2010` — Dark amber hover surface tint.
    pub const WARN_BG_HOVER: SemanticColor =
        SemanticColor::with_slot(0x2A2010, SemanticHue::Warn, runtime::S_WARN_BG_HOVER as u8);

    /// Paired [`SemanticTone`] for [`SemanticHue::Warn`].
    pub const WARN: SemanticTone = SemanticTone {
        fg: WARN_FG,
        border: WARN_BORDER,
        bg: WARN_BG,
        bg_hover: WARN_BG_HOVER,
    };

    /// `#EB7474` — Restrained red foreground for danger actions, errors, high ping, and mute alerts.
    pub const DANGER_FG: SemanticColor =
        SemanticColor::with_slot(0xEB7474, SemanticHue::Danger, runtime::S_DANGER_FG as u8);
    /// `#7F3232` — Crisp `1px` red border for danger buttons and error banners.
    pub const DANGER_BORDER: SemanticColor = SemanticColor::with_slot(
        0x7F3232,
        SemanticHue::Danger,
        runtime::S_DANGER_BORDER as u8,
    );
    /// `#1C0D0D` — Dark red surface tint.
    pub const DANGER_BG: SemanticColor =
        SemanticColor::with_slot(0x1C0D0D, SemanticHue::Danger, runtime::S_DANGER_BG as u8);
    /// `#2B1414` — Dark red hover surface tint.
    pub const DANGER_BG_HOVER: SemanticColor = SemanticColor::with_slot(
        0x2B1414,
        SemanticHue::Danger,
        runtime::S_DANGER_BG_HOVER as u8,
    );

    /// Paired [`SemanticTone`] for [`SemanticHue::Danger`].
    pub const DANGER: SemanticTone = SemanticTone {
        fg: DANGER_FG,
        border: DANGER_BORDER,
        bg: DANGER_BG,
        bg_hover: DANGER_BG_HOVER,
    };

    /// Returns the paired [`SemanticTone`] for a [`SemanticHue`].
    #[inline]
    pub const fn tone(hue: SemanticHue) -> SemanticTone {
        match hue {
            SemanticHue::Ok => OK,
            SemanticHue::Warn => WARN,
            SemanticHue::Danger => DANGER,
        }
    }

    /// Exhaustive registry of all semantic accent tokens in `ratrix-theme` for invariant auditing.
    pub const ALL_SEMANTIC_TOKENS: &[(&str, SemanticColor)] = &[
        ("OK_FG", OK_FG),
        ("OK_BORDER", OK_BORDER),
        ("OK_BG", OK_BG),
        ("OK_BG_HOVER", OK_BG_HOVER),
        ("WARN_FG", WARN_FG),
        ("WARN_BORDER", WARN_BORDER),
        ("WARN_BG", WARN_BG),
        ("WARN_BG_HOVER", WARN_BG_HOVER),
        ("DANGER_FG", DANGER_FG),
        ("DANGER_BORDER", DANGER_BORDER),
        ("DANGER_BG", DANGER_BG),
        ("DANGER_BG_HOVER", DANGER_BG_HOVER),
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

    fn srgb_relative_luminance(r: u8, g: u8, b: u8) -> f64 {
        fn channel(v: u8) -> f64 {
            let c = f64::from(v) / 255.0;
            if c <= 0.04045 {
                c / 12.92
            } else {
                ((c + 0.055) / 1.055).powf(2.4)
            }
        }
        0.2126 * channel(r) + 0.7152 * channel(g) + 0.0722 * channel(b)
    }

    fn wcag_contrast_ratio(fg: (u8, u8, u8), bg: (u8, u8, u8)) -> f64 {
        let l1 = srgb_relative_luminance(fg.0, fg.1, fg.2);
        let l2 = srgb_relative_luminance(bg.0, bg.1, bg.2);
        let (hi, lo) = if l1 >= l2 { (l1, l2) } else { (l2, l1) };
        (hi + 0.05) / (lo + 0.05)
    }

    #[test]
    fn semantic_tokens_match_locked_hex_table_and_strict_three_hue_scope() {
        use crate::{semantic, SemanticHue};

        assert_eq!(semantic::ALL_SEMANTIC_TOKENS.len(), 12);
        assert_eq!(semantic::OK_FG.as_u32(), 0x58C487);
        assert_eq!(semantic::OK_BORDER.as_u32(), 0x2D6A47);
        assert_eq!(semantic::OK_BG.as_u32(), 0x0D1C14);
        assert_eq!(semantic::OK_BG_HOVER.as_u32(), 0x132A1E);

        assert_eq!(semantic::WARN_FG.as_u32(), 0xE0B050);
        assert_eq!(semantic::WARN_BORDER.as_u32(), 0x7A5C22);
        assert_eq!(semantic::WARN_BG.as_u32(), 0x1C160B);
        assert_eq!(semantic::WARN_BG_HOVER.as_u32(), 0x2A2010);

        assert_eq!(semantic::DANGER_FG.as_u32(), 0xEB7474);
        assert_eq!(semantic::DANGER_BORDER.as_u32(), 0x7F3232);
        assert_eq!(semantic::DANGER_BG.as_u32(), 0x1C0D0D);
        assert_eq!(semantic::DANGER_BG_HOVER.as_u32(), 0x2B1414);

        assert_eq!(semantic::tone(SemanticHue::Ok), semantic::OK);
        assert_eq!(semantic::tone(SemanticHue::Warn), semantic::WARN);
        assert_eq!(semantic::tone(SemanticHue::Danger), semantic::DANGER);

        let mut ok_count = 0;
        let mut warn_count = 0;
        let mut danger_count = 0;
        for &(_name, color) in semantic::ALL_SEMANTIC_TOKENS {
            match color.hue() {
                SemanticHue::Ok => ok_count += 1,
                SemanticHue::Warn => warn_count += 1,
                SemanticHue::Danger => danger_count += 1,
            }
        }
        assert_eq!((ok_count, warn_count, danger_count), (4, 4, 4));
    }

    #[test]
    fn semantic_foreground_tokens_meet_dark_surface_contrast_floor() {
        use crate::semantic;

        let dark_surfaces = [
            (
                "BG_VOID",
                (
                    palette::BG_VOID.r(),
                    palette::BG_VOID.g(),
                    palette::BG_VOID.b(),
                ),
            ),
            (
                "BG_BASE",
                (
                    palette::BG_BASE.r(),
                    palette::BG_BASE.g(),
                    palette::BG_BASE.b(),
                ),
            ),
            (
                "BG_ELEVATED",
                (
                    palette::BG_ELEVATED.r(),
                    palette::BG_ELEVATED.g(),
                    palette::BG_ELEVATED.b(),
                ),
            ),
        ];

        for tone in [semantic::OK, semantic::WARN, semantic::DANGER] {
            assert!(
                tone.bg.r() <= 0x20 && tone.bg.g() <= 0x20 && tone.bg.b() <= 0x20,
                "Semantic surface bg must stay restrained dark: {tone:?}"
            );
            assert!(
                tone.bg_hover.r() <= 0x30 && tone.bg_hover.g() <= 0x30 && tone.bg_hover.b() <= 0x30,
                "Semantic surface hover bg must stay restrained dark: {tone:?}"
            );

            let fg_rgb = (tone.fg.r(), tone.fg.g(), tone.fg.b());
            let own_bg_rgb = (tone.bg.r(), tone.bg.g(), tone.bg.b());
            let own_ratio = wcag_contrast_ratio(fg_rgb, own_bg_rgb);
            assert!(
                own_ratio >= 4.5,
                "Semantic fg {:?} vs own tint {:?} contrast {own_ratio:.2} < 4.5",
                tone.fg,
                tone.bg
            );

            for &(surf_name, surf_rgb) in &dark_surfaces {
                let ratio = wcag_contrast_ratio(fg_rgb, surf_rgb);
                assert!(
                    ratio >= 4.5,
                    "Semantic fg {:?} vs {surf_name} contrast {ratio:.2} < 4.5",
                    tone.fg
                );
            }
        }
    }

    #[test]
    #[should_panic(expected = "SemanticHue::Ok must be green-dominant")]
    fn semantic_color_rejects_unpermitted_blue_hue() {
        let _ = crate::SemanticColor::from_rgb_hex(0x3B82F6, crate::SemanticHue::Ok);
    }

    #[test]
    #[should_panic(expected = "SemanticHue::Danger must be red-dominant")]
    fn semantic_color_rejects_mismatched_warn_and_danger_hues() {
        let _ = crate::SemanticColor::from_rgb_hex(0x3B82F6, crate::SemanticHue::Danger);
    }
}
