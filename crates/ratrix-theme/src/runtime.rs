//! Optional lock-free runtime palette override layer for external `colors.toml` theming
//! (e.g. Noctalia, Matugen, Luciole, Wallust).
//!
//! Default Ratrix tokens in [`crate::palette`] and [`crate::semantic`] remain locked, pure
//! dark monochrome constants. When no external `colors.toml` is loaded, every resolver returns
//! those exact defaults with a single relaxed atomic load and zero allocations.

use std::sync::atomic::{AtomicU32, Ordering};

use crate::{palette, semantic, MonoColor, SemanticColor};

const MONO_COUNT: usize = 12;
const SEMANTIC_COUNT: usize = 12;

static MONO_SLOTS: [AtomicU32; MONO_COUNT] = [
    AtomicU32::new(palette::BG_VOID.as_u32()),
    AtomicU32::new(palette::BG_BASE.as_u32()),
    AtomicU32::new(palette::BG_ELEVATED.as_u32()),
    AtomicU32::new(palette::BG_HOVER.as_u32()),
    AtomicU32::new(palette::BORDER_SUBTLE.as_u32()),
    AtomicU32::new(palette::BORDER_STRONG.as_u32()),
    AtomicU32::new(palette::BORDER_BRIGHT.as_u32()),
    AtomicU32::new(palette::TEXT_MUTED.as_u32()),
    AtomicU32::new(palette::TEXT_SECONDARY.as_u32()),
    AtomicU32::new(palette::TEXT_PRIMARY.as_u32()),
    AtomicU32::new(palette::PURE_WHITE.as_u32()),
    AtomicU32::new(palette::INVERT_FG.as_u32()),
];

static SEMANTIC_SLOTS: [AtomicU32; SEMANTIC_COUNT] = [
    AtomicU32::new(semantic::OK_FG.as_u32()),
    AtomicU32::new(semantic::OK_BORDER.as_u32()),
    AtomicU32::new(semantic::OK_BG.as_u32()),
    AtomicU32::new(semantic::OK_BG_HOVER.as_u32()),
    AtomicU32::new(semantic::WARN_FG.as_u32()),
    AtomicU32::new(semantic::WARN_BORDER.as_u32()),
    AtomicU32::new(semantic::WARN_BG.as_u32()),
    AtomicU32::new(semantic::WARN_BG_HOVER.as_u32()),
    AtomicU32::new(semantic::DANGER_FG.as_u32()),
    AtomicU32::new(semantic::DANGER_BORDER.as_u32()),
    AtomicU32::new(semantic::DANGER_BG.as_u32()),
    AtomicU32::new(semantic::DANGER_BG_HOVER.as_u32()),
];

const DEFAULT_MONO: [u32; MONO_COUNT] = [
    palette::BG_VOID.as_u32(),
    palette::BG_BASE.as_u32(),
    palette::BG_ELEVATED.as_u32(),
    palette::BG_HOVER.as_u32(),
    palette::BORDER_SUBTLE.as_u32(),
    palette::BORDER_STRONG.as_u32(),
    palette::BORDER_BRIGHT.as_u32(),
    palette::TEXT_MUTED.as_u32(),
    palette::TEXT_SECONDARY.as_u32(),
    palette::TEXT_PRIMARY.as_u32(),
    palette::PURE_WHITE.as_u32(),
    palette::INVERT_FG.as_u32(),
];

const DEFAULT_SEMANTIC: [u32; SEMANTIC_COUNT] = [
    semantic::OK_FG.as_u32(),
    semantic::OK_BORDER.as_u32(),
    semantic::OK_BG.as_u32(),
    semantic::OK_BG_HOVER.as_u32(),
    semantic::WARN_FG.as_u32(),
    semantic::WARN_BORDER.as_u32(),
    semantic::WARN_BG.as_u32(),
    semantic::WARN_BG_HOVER.as_u32(),
    semantic::DANGER_FG.as_u32(),
    semantic::DANGER_BORDER.as_u32(),
    semantic::DANGER_BG.as_u32(),
    semantic::DANGER_BG_HOVER.as_u32(),
];

const M_BG_VOID: usize = 0;
const M_BG_BASE: usize = 1;
const M_BG_ELEVATED: usize = 2;
const M_BG_HOVER: usize = 3;
const M_BORDER_SUBTLE: usize = 4;
const M_BORDER_STRONG: usize = 5;
const M_BORDER_BRIGHT: usize = 6;
const M_TEXT_MUTED: usize = 7;
const M_TEXT_SECONDARY: usize = 8;
const M_TEXT_PRIMARY: usize = 9;
const M_PURE_WHITE: usize = 10;
const M_INVERT_FG: usize = 11;

const S_OK_FG: usize = 0;
const S_OK_BORDER: usize = 1;
const S_OK_BG: usize = 2;
const S_OK_BG_HOVER: usize = 3;
const S_WARN_FG: usize = 4;
const S_WARN_BORDER: usize = 5;
const S_WARN_BG: usize = 6;
const S_WARN_BG_HOVER: usize = 7;
const S_DANGER_FG: usize = 8;
const S_DANGER_BORDER: usize = 9;
const S_DANGER_BG: usize = 10;
const S_DANGER_BG_HOVER: usize = 11;

/// Resolves a locked [`MonoColor`] token through the active runtime override table.
#[inline]
pub fn resolve_mono(color: MonoColor) -> u32 {
    let raw = color.as_u32();
    let idx = match raw {
        x if x == DEFAULT_MONO[M_BG_VOID] => M_BG_VOID,
        x if x == DEFAULT_MONO[M_BG_BASE] => M_BG_BASE,
        x if x == DEFAULT_MONO[M_BG_ELEVATED] => M_BG_ELEVATED,
        x if x == DEFAULT_MONO[M_BG_HOVER] => M_BG_HOVER,
        x if x == DEFAULT_MONO[M_BORDER_SUBTLE] => M_BORDER_SUBTLE,
        x if x == DEFAULT_MONO[M_BORDER_STRONG] => M_BORDER_STRONG,
        x if x == DEFAULT_MONO[M_BORDER_BRIGHT] => M_BORDER_BRIGHT,
        x if x == DEFAULT_MONO[M_TEXT_MUTED] => M_TEXT_MUTED,
        x if x == DEFAULT_MONO[M_TEXT_SECONDARY] => M_TEXT_SECONDARY,
        x if x == DEFAULT_MONO[M_TEXT_PRIMARY] => M_TEXT_PRIMARY,
        x if x == DEFAULT_MONO[M_PURE_WHITE] => M_PURE_WHITE,
        x if x == DEFAULT_MONO[M_INVERT_FG] => M_INVERT_FG,
        _ => return raw,
    };
    MONO_SLOTS[idx].load(Ordering::Relaxed)
}

/// Resolves a locked [`SemanticColor`] token through the active runtime override table.
#[inline]
pub fn resolve_semantic(color: SemanticColor) -> u32 {
    let raw = color.as_u32();
    let idx = match raw {
        x if x == DEFAULT_SEMANTIC[S_OK_FG] => S_OK_FG,
        x if x == DEFAULT_SEMANTIC[S_OK_BORDER] => S_OK_BORDER,
        x if x == DEFAULT_SEMANTIC[S_OK_BG] => S_OK_BG,
        x if x == DEFAULT_SEMANTIC[S_OK_BG_HOVER] => S_OK_BG_HOVER,
        x if x == DEFAULT_SEMANTIC[S_WARN_FG] => S_WARN_FG,
        x if x == DEFAULT_SEMANTIC[S_WARN_BORDER] => S_WARN_BORDER,
        x if x == DEFAULT_SEMANTIC[S_WARN_BG] => S_WARN_BG,
        x if x == DEFAULT_SEMANTIC[S_WARN_BG_HOVER] => S_WARN_BG_HOVER,
        x if x == DEFAULT_SEMANTIC[S_DANGER_FG] => S_DANGER_FG,
        x if x == DEFAULT_SEMANTIC[S_DANGER_BORDER] => S_DANGER_BORDER,
        x if x == DEFAULT_SEMANTIC[S_DANGER_BG] => S_DANGER_BG,
        x if x == DEFAULT_SEMANTIC[S_DANGER_BG_HOVER] => S_DANGER_BG_HOVER,
        _ => return raw,
    };
    SEMANTIC_SLOTS[idx].load(Ordering::Relaxed)
}

/// Complete resolved palette snapshot (12 base slots + 12 semantic slots).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ThemeOverridePalette {
    pub mono: [u32; MONO_COUNT],
    pub semantic: [u32; SEMANTIC_COUNT],
}

impl Default for ThemeOverridePalette {
    fn default() -> Self {
        Self::defaults()
    }
}

impl ThemeOverridePalette {
    /// Returns the locked default monochrome + semantic palette.
    pub const fn defaults() -> Self {
        Self {
            mono: DEFAULT_MONO,
            semantic: DEFAULT_SEMANTIC,
        }
    }

    /// Parses a Material 3-compatible `colors.toml` (reading top-level and `[colors]`
    /// entries while ignoring `[dark]`/`[light]` and other sections).
    ///
    /// Standard Material 3 keys are mapped first; explicit Ratrix token keys override them.
    /// Any omitted or invalid entry gracefully falls back to its locked default.
    pub fn parse_toml(input: &str) -> Self {
        let mut out = Self::defaults();
        let mut in_active_section = true;

        // Pass 1: collect active key/value color entries.
        let mut surface = None;
        let mut surface_container_low = None;
        let mut surface_container = None;
        let mut surface_container_high = None;
        let mut surface_container_highest = None;
        let mut outline = None;
        let mut outline_variant = None;
        let mut primary = None;
        let mut on_primary = None;
        let mut on_surface = None;
        let mut on_surface_variant = None;
        let mut error = None;

        let mut direct_mono: [Option<u32>; MONO_COUNT] = [None; MONO_COUNT];
        let mut direct_semantic: [Option<u32>; SEMANTIC_COUNT] = [None; SEMANTIC_COUNT];

        for raw_line in input.lines() {
            let line = strip_toml_comment(raw_line).trim();
            if line.is_empty() {
                continue;
            }
            if line.starts_with('[') && line.ends_with(']') {
                let section = line[1..line.len() - 1].trim();
                in_active_section = section == "colors";
                continue;
            }
            if !in_active_section {
                continue;
            }
            let Some((raw_key, raw_val)) = line.split_once('=') else {
                continue;
            };
            let key = raw_key.trim().trim_matches('"').trim_matches('\'');
            let Some(hex) = parse_hex_color(raw_val) else {
                continue;
            };
            match key {
                // Standard Material 3 palette keys (Noctalia, Matugen, Luciole, Wallust)
                "surface" => surface = Some(hex),
                "surface_container_low" => surface_container_low = Some(hex),
                "surface_container" => surface_container = Some(hex),
                "surface_container_high" => surface_container_high = Some(hex),
                "surface_container_highest" => surface_container_highest = Some(hex),
                "outline" => outline = Some(hex),
                "outline_variant" => outline_variant = Some(hex),
                "primary" => primary = Some(hex),
                "on_primary" => on_primary = Some(hex),
                "on_surface" => on_surface = Some(hex),
                "on_surface_variant" => on_surface_variant = Some(hex),
                "error" => error = Some(hex),
                // Direct Ratrix token overrides
                "bg_void" => direct_mono[M_BG_VOID] = Some(hex),
                "bg_base" => direct_mono[M_BG_BASE] = Some(hex),
                "bg_elevated" => direct_mono[M_BG_ELEVATED] = Some(hex),
                "bg_hover" => direct_mono[M_BG_HOVER] = Some(hex),
                "border_subtle" => direct_mono[M_BORDER_SUBTLE] = Some(hex),
                "border_strong" => direct_mono[M_BORDER_STRONG] = Some(hex),
                "border_bright" => direct_mono[M_BORDER_BRIGHT] = Some(hex),
                "text_muted" => direct_mono[M_TEXT_MUTED] = Some(hex),
                "text_secondary" => direct_mono[M_TEXT_SECONDARY] = Some(hex),
                "text_primary" => direct_mono[M_TEXT_PRIMARY] = Some(hex),
                "pure_white" | "accent_bg" => direct_mono[M_PURE_WHITE] = Some(hex),
                "invert_fg" | "accent_fg" => direct_mono[M_INVERT_FG] = Some(hex),
                "ok_fg" => direct_semantic[S_OK_FG] = Some(hex),
                "ok_border" => direct_semantic[S_OK_BORDER] = Some(hex),
                "ok_bg" => direct_semantic[S_OK_BG] = Some(hex),
                "ok_bg_hover" => direct_semantic[S_OK_BG_HOVER] = Some(hex),
                "warn_fg" => direct_semantic[S_WARN_FG] = Some(hex),
                "warn_border" => direct_semantic[S_WARN_BORDER] = Some(hex),
                "warn_bg" => direct_semantic[S_WARN_BG] = Some(hex),
                "warn_bg_hover" => direct_semantic[S_WARN_BG_HOVER] = Some(hex),
                "danger_fg" => direct_semantic[S_DANGER_FG] = Some(hex),
                "danger_border" => direct_semantic[S_DANGER_BORDER] = Some(hex),
                "danger_bg" => direct_semantic[S_DANGER_BG] = Some(hex),
                "danger_bg_hover" => direct_semantic[S_DANGER_BG_HOVER] = Some(hex),
                _ => {}
            }
        }

        // Pass 2: apply standard Material 3 palette mapping.
        if let Some(v) = surface {
            out.mono[M_BG_VOID] = v;
        }
        let bg_base_override = surface_container_low.or(surface);
        if let Some(v) = bg_base_override {
            out.mono[M_BG_BASE] = v;
        }
        if let Some(v) = surface_container.or(bg_base_override) {
            out.mono[M_BG_ELEVATED] = v;
        }
        if let Some(v) = surface_container_high
            .or(surface_container_highest)
            .or(surface_container)
        {
            out.mono[M_BG_HOVER] = v;
        }
        if let Some(v) = surface_container_highest {
            out.mono[M_BORDER_SUBTLE] = v;
        } else if let Some(ov) = outline_variant {
            out.mono[M_BORDER_SUBTLE] = blend_rgb(ov, out.mono[M_BG_BASE], 0.45);
        }
        if let Some(v) = outline.or(outline_variant) {
            out.mono[M_BORDER_STRONG] = v;
        }
        if let Some(v) = primary {
            out.mono[M_BORDER_BRIGHT] = v;
            out.mono[M_PURE_WHITE] = v;
        }
        if let Some(v) = on_primary {
            out.mono[M_INVERT_FG] = v;
        }
        if let Some(v) = on_surface {
            out.mono[M_TEXT_PRIMARY] = v;
        }
        if let Some(v) = on_surface_variant {
            out.mono[M_TEXT_SECONDARY] = v;
            out.mono[M_TEXT_MUTED] = blend_rgb(v, out.mono[M_BG_BASE], 0.65);
        } else if let Some(v) = outline_variant {
            out.mono[M_TEXT_MUTED] = v;
        }

        if let Some(base) = bg_base_override {
            out.semantic[S_OK_BG] = blend_rgb(DEFAULT_SEMANTIC[S_OK_FG], base, 0.14);
            out.semantic[S_OK_BG_HOVER] = blend_rgb(DEFAULT_SEMANTIC[S_OK_FG], base, 0.24);
            out.semantic[S_WARN_BG] = blend_rgb(DEFAULT_SEMANTIC[S_WARN_FG], base, 0.14);
            out.semantic[S_WARN_BG_HOVER] = blend_rgb(DEFAULT_SEMANTIC[S_WARN_FG], base, 0.24);
        }
        if let Some(err) = error {
            let base = out.mono[M_BG_BASE];
            out.semantic[S_DANGER_FG] = err;
            out.semantic[S_DANGER_BORDER] = blend_rgb(err, base, 0.55);
            out.semantic[S_DANGER_BG] = blend_rgb(err, base, 0.14);
            out.semantic[S_DANGER_BG_HOVER] = blend_rgb(err, base, 0.24);
        }

        // Pass 3: direct Ratrix token overrides always win.
        for (i, val) in direct_mono.into_iter().enumerate() {
            if let Some(v) = val {
                out.mono[i] = v;
            }
        }
        for (i, val) in direct_semantic.into_iter().enumerate() {
            if let Some(v) = val {
                out.semantic[i] = v;
            }
        }

        out
    }
}

/// Applies `palette` to the global lock-free runtime theme slots.
/// Returns `true` if any slot value changed.
pub fn apply_runtime_theme(palette: &ThemeOverridePalette) -> bool {
    let mut changed = false;
    for (slot, &val) in MONO_SLOTS.iter().zip(palette.mono.iter()) {
        if slot.swap(val, Ordering::Relaxed) != val {
            changed = true;
        }
    }
    for (slot, &val) in SEMANTIC_SLOTS.iter().zip(palette.semantic.iter()) {
        if slot.swap(val, Ordering::Relaxed) != val {
            changed = true;
        }
    }
    changed
}

/// Resets the global lock-free runtime theme slots back to the locked monochrome defaults.
/// Returns `true` if any slot value changed.
pub fn reset_runtime_theme() -> bool {
    apply_runtime_theme(&ThemeOverridePalette::defaults())
}

fn strip_toml_comment(line: &str) -> &str {
    let mut in_single = false;
    let mut in_double = false;
    for (idx, ch) in line.char_indices() {
        match ch {
            '\'' if !in_double => in_single = !in_single,
            '"' if !in_single => in_double = !in_double,
            '#' if !in_single && !in_double => return &line[..idx],
            _ => {}
        }
    }
    line
}

fn parse_hex_color(raw: &str) -> Option<u32> {
    let trimmed = raw.trim().trim_matches('"').trim_matches('\'').trim();
    let hex = trimmed.strip_prefix('#').unwrap_or(trimmed);
    if hex.len() != 6 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    u32::from_str_radix(hex, 16).ok()
}

fn blend_rgb(fg: u32, bg: u32, fg_weight: f32) -> u32 {
    let w = fg_weight.clamp(0.0, 1.0);
    let inv = 1.0 - w;
    let ch = |shift: u32| -> u32 {
        let f = ((fg >> shift) & 0xFF) as f32;
        let b = ((bg >> shift) & 0xFF) as f32;
        (f * w + b * inv).round().clamp(0.0, 255.0) as u32
    };
    (ch(16) << 16) | (ch(8) << 8) | ch(0)
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;

    static RUNTIME_LOCK: Mutex<()> = Mutex::new(());

    #[test]
    fn parse_luciole_multi_section_toml_uses_colors_and_ignores_light() {
        let sample = r##"
# Generated by Noctalia
[colors]
primary = "#677de4"
on_primary = "#181b25"
error = "#fd4663"
surface = "#12162b"
on_surface = "#f2f2f3"
on_surface_variant = "#afb0b6"
surface_container_low = "#151a33"
surface_container = "#181e3a"
surface_container_high = "#1e2548"
surface_container_highest = "#242d57"
outline_variant = "#606374"

[dark]
primary = "#111111"

[light]
primary = "#eeeeee"
surface = "#dbdff0"
on_surface = "#18191b"
"##;

        let parsed = ThemeOverridePalette::parse_toml(sample);
        assert_eq!(parsed.mono[M_BG_VOID], 0x12162B);
        assert_eq!(parsed.mono[M_BG_BASE], 0x151A33);
        assert_eq!(parsed.mono[M_BG_ELEVATED], 0x181E3A);
        assert_eq!(parsed.mono[M_BG_HOVER], 0x1E2548);
        assert_eq!(parsed.mono[M_BORDER_SUBTLE], 0x242D57);
        assert_eq!(parsed.mono[M_BORDER_STRONG], 0x606374);
        assert_eq!(parsed.mono[M_BORDER_BRIGHT], 0x677DE4);
        assert_eq!(parsed.mono[M_PURE_WHITE], 0x677DE4);
        assert_eq!(parsed.mono[M_INVERT_FG], 0x181B25);
        assert_eq!(parsed.mono[M_TEXT_PRIMARY], 0xF2F2F3);
        assert_eq!(parsed.mono[M_TEXT_SECONDARY], 0xAFB0B6);
        assert_eq!(parsed.semantic[S_DANGER_FG], 0xFD4663);
        // OK/WARN foreground hues preserved; backgrounds harmonized away from pure black.
        assert_eq!(parsed.semantic[S_OK_FG], semantic::OK_FG.as_u32());
        assert_ne!(parsed.semantic[S_OK_BG], semantic::OK_BG.as_u32());
        assert_eq!(parsed.semantic[S_WARN_FG], semantic::WARN_FG.as_u32());
        assert_ne!(parsed.semantic[S_WARN_BG], semantic::WARN_BG.as_u32());
    }

    #[test]
    fn direct_ratrix_overrides_take_precedence_and_invalid_entries_fallback() {
        let sample = r##"
surface = "#101020"
primary = "#677de4"
bg_void = "#010203"
accent_bg = "#aabbcc"
accent_fg = "#050607"
ok_fg = "#00ff88"
bad_hex = "#12345"
broken line without equals
"##;

        let parsed = ThemeOverridePalette::parse_toml(sample);
        assert_eq!(parsed.mono[M_BG_VOID], 0x010203);
        assert_eq!(parsed.mono[M_BG_BASE], 0x101020);
        assert_eq!(parsed.mono[M_BORDER_BRIGHT], 0x677DE4);
        assert_eq!(parsed.mono[M_PURE_WHITE], 0xAABBCC);
        assert_eq!(parsed.mono[M_INVERT_FG], 0x050607);
        assert_eq!(parsed.semantic[S_OK_FG], 0x00FF88);
        assert_eq!(parsed.mono[M_TEXT_PRIMARY], palette::TEXT_PRIMARY.as_u32());
    }

    #[test]
    fn apply_and_reset_runtime_theme_roundtrips_and_reports_changes() {
        let _guard = RUNTIME_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        reset_runtime_theme();
        assert_eq!(resolve_mono(palette::BG_VOID), palette::BG_VOID.as_u32());

        let mut custom = ThemeOverridePalette::defaults();
        custom.mono[M_BG_VOID] = 0x12162B;
        custom.semantic[S_DANGER_FG] = 0xFD4663;

        assert!(apply_runtime_theme(&custom));
        assert!(!apply_runtime_theme(&custom));
        assert_eq!(resolve_mono(palette::BG_VOID), 0x12162B);
        assert_eq!(resolve_semantic(semantic::DANGER_FG), 0xFD4663);

        assert!(reset_runtime_theme());
        assert!(!reset_runtime_theme());
        assert_eq!(resolve_mono(palette::BG_VOID), palette::BG_VOID.as_u32());
        assert_eq!(
            resolve_semantic(semantic::DANGER_FG),
            semantic::DANGER_FG.as_u32()
        );
    }
}
