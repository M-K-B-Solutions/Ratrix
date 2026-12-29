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

pub(crate) const M_BG_VOID: usize = 0;
pub(crate) const M_BG_BASE: usize = 1;
pub(crate) const M_BG_ELEVATED: usize = 2;
pub(crate) const M_BG_HOVER: usize = 3;
pub(crate) const M_BORDER_SUBTLE: usize = 4;
pub(crate) const M_BORDER_STRONG: usize = 5;
pub(crate) const M_BORDER_BRIGHT: usize = 6;
pub(crate) const M_TEXT_MUTED: usize = 7;
pub(crate) const M_TEXT_SECONDARY: usize = 8;
pub(crate) const M_TEXT_PRIMARY: usize = 9;
pub(crate) const M_PURE_WHITE: usize = 10;
pub(crate) const M_INVERT_FG: usize = 11;

pub(crate) const S_OK_FG: usize = 0;
pub(crate) const S_OK_BORDER: usize = 1;
pub(crate) const S_OK_BG: usize = 2;
pub(crate) const S_OK_BG_HOVER: usize = 3;
pub(crate) const S_WARN_FG: usize = 4;
pub(crate) const S_WARN_BORDER: usize = 5;
pub(crate) const S_WARN_BG: usize = 6;
pub(crate) const S_WARN_BG_HOVER: usize = 7;
pub(crate) const S_DANGER_FG: usize = 8;
pub(crate) const S_DANGER_BORDER: usize = 9;
pub(crate) const S_DANGER_BG: usize = 10;
pub(crate) const S_DANGER_BG_HOVER: usize = 11;

const MIN_TEXT_PRIMARY_CONTRAST: f64 = 7.0;
const MIN_TEXT_SECONDARY_CONTRAST: f64 = 4.5;
const MIN_TEXT_MUTED_CONTRAST: f64 = 3.0;
const MIN_SEMANTIC_FG_CONTRAST: f64 = 4.5;

/// Resolves a locked [`MonoColor`] token through the active runtime override table.
///
/// Locked `palette::*` constants carry an explicit slot index so duplicate hex values
/// (`PURE_WHITE` vs `BORDER_BRIGHT`, `INVERT_FG` vs `BG_VOID`) resolve independently.
#[inline]
pub fn resolve_mono(color: MonoColor) -> u32 {
    if let Some(slot) = color.slot() {
        let idx = slot as usize;
        if idx < MONO_COUNT {
            return MONO_SLOTS[idx].load(Ordering::Relaxed);
        }
    }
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
    if let Some(slot) = color.slot() {
        let idx = slot as usize;
        if idx < SEMANTIC_COUNT {
            return SEMANTIC_SLOTS[idx].load(Ordering::Relaxed);
        }
    }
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
    /// Standard Material 3 keys are mapped first with stepped elevation and WCAG contrast
    /// derivation for partial or light palettes; explicit Ratrix token keys override them.
    /// Any omitted or invalid entry gracefully falls back to its locked/derived value.
    pub fn parse_toml(input: &str) -> Self {
        let input = input.strip_prefix('\u{FEFF}').unwrap_or(input);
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
            let Some(key) = unquote_toml_str(raw_key) else {
                continue;
            };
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

        // Pass 2: apply standard Material 3 palette mapping with elevation/contrast derivation.
        let surface_anchor = surface.or(surface_container_low).or(surface_container);
        if let Some(anchor) = surface_anchor {
            let is_light = prefers_dark_fg(anchor);
            let lift = if is_light { 0x000000 } else { 0xFFFFFF };

            let bg_void = surface.unwrap_or(anchor);
            let bg_base = surface_container_low.unwrap_or_else(|| blend_rgb(lift, bg_void, 0.04));
            let bg_elevated = surface_container.unwrap_or_else(|| blend_rgb(lift, bg_base, 0.05));
            let bg_hover = surface_container_high
                .or(surface_container_highest)
                .unwrap_or_else(|| blend_rgb(lift, bg_elevated, 0.07));
            let border_subtle = surface_container_highest.unwrap_or_else(|| {
                if let Some(ov) = outline_variant {
                    blend_rgb(ov, bg_base, 0.45)
                } else {
                    blend_rgb(lift, bg_hover, 0.08)
                }
            });
            let border_strong = outline
                .or(outline_variant)
                .unwrap_or_else(|| blend_rgb(lift, bg_base, 0.30));

            out.mono[M_BG_VOID] = bg_void;
            out.mono[M_BG_BASE] = bg_base;
            out.mono[M_BG_ELEVATED] = bg_elevated;
            out.mono[M_BG_HOVER] = bg_hover;
            out.mono[M_BORDER_SUBTLE] = border_subtle;
            out.mono[M_BORDER_STRONG] = border_strong;

            let text_primary = on_surface.unwrap_or_else(|| {
                let candidate = if is_light {
                    0x181818
                } else {
                    palette::TEXT_PRIMARY.as_u32()
                };
                ensure_contrast(candidate, bg_base, MIN_TEXT_PRIMARY_CONTRAST)
            });
            let text_secondary = on_surface_variant.unwrap_or_else(|| {
                ensure_contrast(
                    blend_rgb(text_primary, bg_base, 0.72),
                    bg_base,
                    MIN_TEXT_SECONDARY_CONTRAST,
                )
            });
            let text_muted = if let Some(v) = on_surface_variant {
                blend_rgb(v, bg_base, 0.65)
            } else if let Some(ov) = outline_variant {
                ensure_contrast(ov, bg_base, MIN_TEXT_MUTED_CONTRAST)
            } else {
                ensure_contrast(
                    blend_rgb(text_primary, bg_base, 0.50),
                    bg_base,
                    MIN_TEXT_MUTED_CONTRAST,
                )
            };
            let accent = primary.unwrap_or(if is_light {
                0x181818
            } else {
                palette::PURE_WHITE.as_u32()
            });

            out.mono[M_TEXT_PRIMARY] = text_primary;
            out.mono[M_TEXT_SECONDARY] = text_secondary;
            out.mono[M_TEXT_MUTED] = text_muted;
            out.mono[M_BORDER_BRIGHT] = accent;
            out.mono[M_PURE_WHITE] = accent;

            let ok_base = if is_light {
                0x166534
            } else {
                DEFAULT_SEMANTIC[S_OK_FG]
            };
            let warn_base = if is_light {
                0x8A5300
            } else {
                DEFAULT_SEMANTIC[S_WARN_FG]
            };
            let danger_base = error.unwrap_or(if is_light {
                0xB42318
            } else {
                DEFAULT_SEMANTIC[S_DANGER_FG]
            });

            apply_semantic_tone(&mut out.semantic, S_OK_FG, ok_base, bg_base);
            apply_semantic_tone(&mut out.semantic, S_WARN_FG, warn_base, bg_base);
            apply_semantic_tone(&mut out.semantic, S_DANGER_FG, danger_base, bg_base);
        } else {
            if let Some(ov) = outline_variant {
                out.mono[M_BORDER_SUBTLE] = blend_rgb(ov, out.mono[M_BG_BASE], 0.45);
            }
            if let Some(v) = outline.or(outline_variant) {
                out.mono[M_BORDER_STRONG] = v;
            }
            if let Some(v) = primary {
                out.mono[M_BORDER_BRIGHT] = v;
                out.mono[M_PURE_WHITE] = v;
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
            if let Some(err) = error {
                let base = out.mono[M_BG_BASE];
                out.semantic[S_DANGER_FG] = err;
                out.semantic[S_DANGER_BORDER] = blend_rgb(err, base, 0.55);
                out.semantic[S_DANGER_BG] = blend_rgb(err, base, 0.14);
                out.semantic[S_DANGER_BG_HOVER] = blend_rgb(err, base, 0.24);
            }
        }

        if let Some(v) = on_primary {
            out.mono[M_INVERT_FG] = v;
        } else if primary.is_some() || surface_anchor.is_some() {
            out.mono[M_INVERT_FG] = if prefers_dark_fg(out.mono[M_PURE_WHITE]) {
                0x000000
            } else {
                0xFFFFFF
            };
        }

        // Pass 3: direct Ratrix token overrides always win verbatim.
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

fn apply_semantic_tone(
    slots: &mut [u32; SEMANTIC_COUNT],
    fg_idx: usize,
    base_fg: u32,
    bg_base: u32,
) {
    let mut fg = ensure_contrast(base_fg, bg_base, MIN_SEMANTIC_FG_CONTRAST);
    let mut bg = blend_rgb(fg, bg_base, 0.14);
    for _ in 0..4 {
        let next = ensure_contrast(
            ensure_contrast(fg, bg_base, MIN_SEMANTIC_FG_CONTRAST),
            bg,
            MIN_SEMANTIC_FG_CONTRAST,
        );
        if next == fg {
            break;
        }
        fg = next;
        bg = blend_rgb(fg, bg_base, 0.14);
    }
    let bg_hover = blend_rgb(fg, bg_base, 0.24);
    let border = blend_rgb(fg, bg_base, 0.55);

    slots[fg_idx] = fg;
    slots[fg_idx + 1] = border;
    slots[fg_idx + 2] = bg;
    slots[fg_idx + 3] = bg_hover;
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
    let mut escaped = false;
    for (idx, ch) in line.char_indices() {
        if in_double && escaped {
            escaped = false;
            continue;
        }
        match ch {
            '\\' if in_double => escaped = true,
            '\'' if !in_double => in_single = !in_single,
            '"' if !in_single => in_double = !in_double,
            '#' if !in_single && !in_double => return &line[..idx],
            _ => {}
        }
    }
    line
}

fn unquote_toml_str(raw: &str) -> Option<&str> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(inner) = trimmed.strip_prefix('"') {
        return inner.strip_suffix('"');
    }
    if let Some(inner) = trimmed.strip_prefix('\'') {
        return inner.strip_suffix('\'');
    }
    if trimmed.ends_with('"') || trimmed.ends_with('\'') {
        return None;
    }
    Some(trimmed)
}

fn parse_hex_color(raw: &str) -> Option<u32> {
    let unquoted = unquote_toml_str(raw)?.trim();
    let hex = unquoted.strip_prefix('#').unwrap_or(unquoted);
    if !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    match hex.len() {
        3 => {
            let b = hex.as_bytes();
            let expand = |byte: u8| -> Option<u32> {
                let nibble = (byte as char).to_digit(16)?;
                Some(nibble * 17)
            };
            let r = expand(b[0])?;
            let g = expand(b[1])?;
            let bl = expand(b[2])?;
            Some((r << 16) | (g << 8) | bl)
        }
        6 => u32::from_str_radix(hex, 16).ok(),
        8 => u32::from_str_radix(&hex[..6], 16).ok(),
        _ => None,
    }
}

fn srgb_luminance(rgb: u32) -> f64 {
    fn channel(v: u32) -> f64 {
        let c = f64::from(v as u8) / 255.0;
        if c <= 0.04045 {
            c / 12.92
        } else {
            ((c + 0.055) / 1.055).powf(2.4)
        }
    }
    0.2126 * channel(rgb >> 16) + 0.7152 * channel(rgb >> 8) + 0.0722 * channel(rgb)
}

fn contrast_ratio(a: u32, b: u32) -> f64 {
    let la = srgb_luminance(a);
    let lb = srgb_luminance(b);
    let (hi, lo) = if la >= lb { (la, lb) } else { (lb, la) };
    (hi + 0.05) / (lo + 0.05)
}

fn prefers_dark_fg(bg: u32) -> bool {
    contrast_ratio(0x000000, bg) >= contrast_ratio(0xFFFFFF, bg)
}

fn ensure_contrast(fg: u32, bg: u32, min_ratio: f64) -> u32 {
    if contrast_ratio(fg, bg) >= min_ratio {
        return fg;
    }
    let target = if prefers_dark_fg(bg) {
        0x000000
    } else {
        0xFFFFFF
    };
    let mut lo = 0.0_f32;
    let mut hi = 1.0_f32;
    let mut best = target;
    for _ in 0..12 {
        let mid = (lo + hi) * 0.5;
        let candidate = blend_rgb(target, fg, mid);
        if contrast_ratio(candidate, bg) >= min_ratio {
            best = candidate;
            hi = mid;
        } else {
            lo = mid;
        }
    }
    best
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
        // `#fd4663` is lifted slightly by the WCAG 4.5:1 contrast floor against `#151a33` / tint.
        assert_eq!((parsed.semantic[S_DANGER_FG] >> 16) & 0xFF, 0xFD);
        assert!(contrast_ratio(parsed.semantic[S_DANGER_FG], parsed.mono[M_BG_BASE]) >= 4.5);
        assert!(contrast_ratio(parsed.semantic[S_DANGER_FG], parsed.semantic[S_DANGER_BG]) >= 4.5);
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
        // Stepped surface elevation derives BG_BASE slightly above surface when omitted.
        assert_ne!(parsed.mono[M_BG_BASE], palette::BG_BASE.as_u32());
        assert_ne!(parsed.mono[M_BG_BASE], 0x101020);
        assert_eq!(parsed.mono[M_BORDER_BRIGHT], 0x677DE4);
        assert_eq!(parsed.mono[M_PURE_WHITE], 0xAABBCC);
        assert_eq!(parsed.mono[M_INVERT_FG], 0x050607);
        assert_eq!(parsed.semantic[S_OK_FG], 0x00FF88);
        assert_eq!(parsed.mono[M_TEXT_PRIMARY], palette::TEXT_PRIMARY.as_u32());
    }

    #[test]
    fn all_12_mono_and_12_semantic_slots_resolve_independently() {
        let _guard = RUNTIME_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        reset_runtime_theme();

        // Equality invariants must remain based on hex value, not slot index.
        assert_eq!(palette::BG_VOID, palette::INVERT_FG);
        assert_eq!(palette::BORDER_BRIGHT, palette::PURE_WHITE);
        assert_eq!(palette::PURE_WHITE, MonoColor::from_rgb_hex(0xFFFFFF));

        let mut custom = ThemeOverridePalette::defaults();
        for (i, slot) in custom.mono.iter_mut().enumerate() {
            *slot = 0x100000 + (i as u32) * 0x010203;
        }
        for (i, slot) in custom.semantic.iter_mut().enumerate() {
            *slot = 0x200000 + (i as u32) * 0x010203;
        }

        assert!(apply_runtime_theme(&custom));

        let mono_tokens = [
            (palette::BG_VOID, M_BG_VOID),
            (palette::BG_BASE, M_BG_BASE),
            (palette::BG_ELEVATED, M_BG_ELEVATED),
            (palette::BG_HOVER, M_BG_HOVER),
            (palette::BORDER_SUBTLE, M_BORDER_SUBTLE),
            (palette::BORDER_STRONG, M_BORDER_STRONG),
            (palette::BORDER_BRIGHT, M_BORDER_BRIGHT),
            (palette::TEXT_MUTED, M_TEXT_MUTED),
            (palette::TEXT_SECONDARY, M_TEXT_SECONDARY),
            (palette::TEXT_PRIMARY, M_TEXT_PRIMARY),
            (palette::PURE_WHITE, M_PURE_WHITE),
            (palette::INVERT_FG, M_INVERT_FG),
        ];
        assert_eq!(mono_tokens.len(), palette::ALL_COLOR_TOKENS.len());
        for (token, idx) in mono_tokens {
            assert_eq!(
                resolve_mono(token),
                custom.mono[idx],
                "mono slot {idx} mismatch"
            );
        }
        assert_ne!(
            resolve_mono(palette::BG_VOID),
            resolve_mono(palette::INVERT_FG)
        );
        assert_ne!(
            resolve_mono(palette::BORDER_BRIGHT),
            resolve_mono(palette::PURE_WHITE)
        );

        let semantic_tokens = [
            (semantic::OK_FG, S_OK_FG),
            (semantic::OK_BORDER, S_OK_BORDER),
            (semantic::OK_BG, S_OK_BG),
            (semantic::OK_BG_HOVER, S_OK_BG_HOVER),
            (semantic::WARN_FG, S_WARN_FG),
            (semantic::WARN_BORDER, S_WARN_BORDER),
            (semantic::WARN_BG, S_WARN_BG),
            (semantic::WARN_BG_HOVER, S_WARN_BG_HOVER),
            (semantic::DANGER_FG, S_DANGER_FG),
            (semantic::DANGER_BORDER, S_DANGER_BORDER),
            (semantic::DANGER_BG, S_DANGER_BG),
            (semantic::DANGER_BG_HOVER, S_DANGER_BG_HOVER),
        ];
        assert_eq!(semantic_tokens.len(), semantic::ALL_SEMANTIC_TOKENS.len());
        for (token, idx) in semantic_tokens {
            assert_eq!(
                resolve_semantic(token),
                custom.semantic[idx],
                "semantic slot {idx} mismatch"
            );
        }

        // Ad-hoc unslotted neutral still falls back properly.
        assert_eq!(resolve_mono(MonoColor::from_rgb_hex(0x333333)), 0x333333);

        assert!(reset_runtime_theme());
        for (token, _) in mono_tokens {
            assert_eq!(resolve_mono(token), token.as_u32());
        }
        for (token, _) in semantic_tokens {
            assert_eq!(resolve_semantic(token), token.as_u32());
        }
    }

    #[test]
    fn toml_parser_handles_bom_crlf_quotes_hex_variants_and_rejects_mismatched_quotes() {
        let bom_light = "\u{FEFF}[light]\r\nsurface = \"#ffffff\"\r\n[colors]\r\n\
            surface = '#123' # shorthand RGB\r\n\
            primary = \"#445566ff\" # 8-digit RGBA\r\n\
            on_primary = \"#112233' # mismatched quote rejected\r\n\
            bg_hover = '#445566\" # mismatched quote rejected\r\n\
            \"ok_fg\" = \"#00cc66\"\r\n\
            'warn_fg' = '#ddaa22'\r\n\
            bad_len = \"#1234\"\r\n\
            bad_chars = \"#zzzzzz\"\r\n";

        let parsed = ThemeOverridePalette::parse_toml(bom_light);
        // BOM-prefixed [light] must NOT leak into top-level colors.
        assert_eq!(parsed.mono[M_BG_VOID], 0x112233);
        assert_eq!(parsed.mono[M_PURE_WHITE], 0x445566);
        assert_eq!(parsed.mono[M_BORDER_BRIGHT], 0x445566);
        // Mismatched quotes must be rejected, so derived INVERT_FG / BG_HOVER apply instead.
        assert_eq!(parsed.mono[M_INVERT_FG], 0xFFFFFF);
        assert_ne!(parsed.mono[M_BG_HOVER], 0x445566);
        assert_eq!(parsed.semantic[S_OK_FG], 0x00CC66);
        assert_eq!(parsed.semantic[S_WARN_FG], 0xDDAA22);

        // Escaped quote inside double quotes doesn't prematurely end comment scanning.
        assert_eq!(
            strip_toml_comment("key = \"#112233\" # trailing comment"),
            "key = \"#112233\" "
        );
        assert_eq!(
            strip_toml_comment("key = \"a\\\"#b\" # trailing"),
            "key = \"a\\\"#b\" "
        );
    }

    #[test]
    fn partial_dark_and_light_material3_palettes_preserve_elevation_and_wcag_contrast() {
        let dark_partial = ThemeOverridePalette::parse_toml("[colors]\nsurface = \"#12162b\"\n");
        assert_eq!(dark_partial.mono[M_BG_VOID], 0x12162B);
        assert_ne!(dark_partial.mono[M_BG_BASE], dark_partial.mono[M_BG_VOID]);
        assert_ne!(
            dark_partial.mono[M_BG_ELEVATED],
            dark_partial.mono[M_BG_BASE]
        );
        assert_ne!(
            dark_partial.mono[M_BG_HOVER],
            dark_partial.mono[M_BG_ELEVATED]
        );
        assert_ne!(dark_partial.mono[M_BG_HOVER], palette::BG_HOVER.as_u32());
        assert!(
            contrast_ratio(
                dark_partial.mono[M_TEXT_PRIMARY],
                dark_partial.mono[M_BG_BASE]
            ) >= 7.0
        );

        let light_partial = ThemeOverridePalette::parse_toml(
            "[colors]\nsurface = \"#f6f7fb\"\nprimary = \"#f0c000\"\n",
        );
        assert_eq!(light_partial.mono[M_BG_VOID], 0xF6F7FB);
        assert_ne!(light_partial.mono[M_BG_BASE], light_partial.mono[M_BG_VOID]);
        assert_ne!(
            light_partial.mono[M_BG_ELEVATED],
            light_partial.mono[M_BG_BASE]
        );
        assert_ne!(
            light_partial.mono[M_BG_HOVER],
            light_partial.mono[M_BG_ELEVATED]
        );
        assert_ne!(light_partial.mono[M_BG_HOVER], palette::BG_HOVER.as_u32());
        // Light surface without on_surface must derive dark text, never white-on-white.
        assert!(
            contrast_ratio(
                light_partial.mono[M_TEXT_PRIMARY],
                light_partial.mono[M_BG_BASE]
            ) >= 7.0
        );
        // Light primary without on_primary must derive dark INVERT_FG.
        assert_eq!(light_partial.mono[M_INVERT_FG], 0x000000);
        // Semantic foregrounds must meet WCAG >= 4.5 against both bg_base and their own tint.
        for (fg_idx, bg_idx) in [
            (S_OK_FG, S_OK_BG),
            (S_WARN_FG, S_WARN_BG),
            (S_DANGER_FG, S_DANGER_BG),
        ] {
            let fg = light_partial.semantic[fg_idx];
            let own_bg = light_partial.semantic[bg_idx];
            assert!(
                contrast_ratio(fg, light_partial.mono[M_BG_BASE]) >= 4.5,
                "semantic slot {fg_idx} contrast vs bg_base < 4.5"
            );
            assert!(
                contrast_ratio(fg, own_bg) >= 4.5,
                "semantic slot {fg_idx} contrast vs own bg < 4.5"
            );
        }

        // Dark primary without on_primary derives white INVERT_FG.
        let dark_primary = ThemeOverridePalette::parse_toml("[colors]\nprimary = \"#102030\"\n");
        assert_eq!(dark_primary.mono[M_INVERT_FG], 0xFFFFFF);

        // Mid-tone primary (#677de4) without on_primary picks black via WCAG crossover (>= 4.58:1).
        let midtone_primary = ThemeOverridePalette::parse_toml("[colors]\nprimary = \"#677de4\"\n");
        assert_eq!(midtone_primary.mono[M_INVERT_FG], 0x000000);
        assert!(contrast_ratio(midtone_primary.mono[M_INVERT_FG], 0x677DE4) >= 4.58);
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
