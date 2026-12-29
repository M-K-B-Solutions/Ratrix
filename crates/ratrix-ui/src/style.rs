//! Monochrome + restrained semantic GPUI color conversions and Swiss-Minimalist / Neo-Brutalist styling helpers.

use gpui::{
    div, point, prelude::*, px, rgb, rgba, BoxShadow, ClickEvent, Div, FontWeight, Hsla, Rgba,
    SharedString, Stateful, Window,
};
use ratrix_core::{E2eeBannerState, UserPresenceStatus};
use ratrix_theme::{
    borders, palette, semantic, spacing, typography, MonoColor, SemanticColor, SemanticHue,
};

use crate::rtc_bridge::{UiCallConnectionState, UiCallE2eeStatus};

/// Converts a verified [`MonoColor`] (`R == G == B`) into a `gpui::Rgba`, applying any active
/// runtime theme override (e.g. external `colors.toml`).
#[inline]
pub fn mono_rgb(color: MonoColor) -> Rgba {
    rgb(ratrix_theme::resolve_mono(color))
}

/// Converts a verified [`MonoColor`] (`R == G == B`) with an 8-bit alpha into a `gpui::Rgba`,
/// applying any active runtime theme override.
#[inline]
pub fn mono_rgba(color: MonoColor, alpha: u8) -> Rgba {
    rgba((ratrix_theme::resolve_mono(color) << 8) | u32::from(alpha))
}

/// Converts a verified [`MonoColor`] into `gpui::Hsla` for APIs like `BoxShadow`.
#[inline]
pub fn mono_hsla(color: MonoColor) -> Hsla {
    mono_rgb(color).into()
}

fn blend_rgb_u32(fg: u32, bg: u32, fg_weight: f32) -> u32 {
    let w = fg_weight.clamp(0.0, 1.0);
    let inv = 1.0 - w;
    let ch = |shift: u32| -> u32 {
        let f = ((fg >> shift) & 0xFF) as f32;
        let b = ((bg >> shift) & 0xFF) as f32;
        (f * w + b * inv).round().clamp(0.0, 255.0) as u32
    };
    (ch(16) << 16) | (ch(8) << 8) | ch(0)
}

/// Hover background for inverted (`PURE_WHITE` / `INVERT_FG`) buttons, derived by blending
/// `PURE_WHITE` toward `INVERT_FG` so contrast holds across dark, mid-tone, and light palettes.
/// On the locked monochrome default (`#FFFFFF` / `#000000`) this resolves to exact `#F2F2F2`.
#[inline]
pub(crate) fn inverted_hover_bg() -> Rgba {
    let bg = ratrix_theme::resolve_mono(palette::PURE_WHITE);
    let fg = ratrix_theme::resolve_mono(palette::INVERT_FG);
    rgb(blend_rgb_u32(bg, fg, 0.95))
}

/// Active/pressed background for inverted (`PURE_WHITE` / `INVERT_FG`) buttons, derived by
/// blending `PURE_WHITE` toward `INVERT_FG` so contrast holds across all palettes.
#[inline]
pub(crate) fn inverted_active_bg() -> Rgba {
    let bg = ratrix_theme::resolve_mono(palette::PURE_WHITE);
    let fg = ratrix_theme::resolve_mono(palette::INVERT_FG);
    rgb(blend_rgb_u32(bg, fg, 0.85))
}

/// Converts a verified [`SemanticColor`] into a `gpui::Rgba`, applying any active runtime theme
/// override.
#[inline]
pub fn semantic_rgb(color: SemanticColor) -> Rgba {
    rgb(ratrix_theme::resolve_semantic(color))
}

/// Converts a verified [`SemanticColor`] with an 8-bit alpha into a `gpui::Rgba`, applying any
/// active runtime theme override.
#[inline]
pub fn semantic_rgba(color: SemanticColor, alpha: u8) -> Rgba {
    rgba((ratrix_theme::resolve_semantic(color) << 8) | u32::from(alpha))
}

/// Converts a verified [`SemanticColor`] into `gpui::Hsla`.
#[inline]
pub fn semantic_hsla(color: SemanticColor) -> Hsla {
    semantic_rgb(color).into()
}

/// Semantic call quality tier derived from live RTT (`rtt_ms`) and packet loss (`packet_loss_pct`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CallQualityTier {
    Unknown,
    Good,
    Degraded,
    Poor,
}

impl CallQualityTier {
    /// Maps a quality tier to its strictly scoped [`SemanticHue`], or `None` when telemetry is pending.
    #[inline]
    pub const fn semantic_hue(self) -> Option<SemanticHue> {
        match self {
            Self::Unknown => None,
            Self::Good => Some(SemanticHue::Ok),
            Self::Degraded => Some(SemanticHue::Warn),
            Self::Poor => Some(SemanticHue::Danger),
        }
    }
}

/// Classifies call link quality from RTT and packet loss:
/// - Red (`Poor`): `packet_loss_pct > 2.0` or `rtt_ms > 180`
/// - Amber (`Degraded`): `80 <= rtt_ms <= 180` (with low loss)
/// - Green (`Good`): `rtt_ms < 80` (with low loss)
/// - Neutral (`Unknown`): `rtt_ms == None` and low loss
pub fn classify_call_quality(rtt_ms: Option<u32>, packet_loss_pct: f32) -> CallQualityTier {
    let loss = if packet_loss_pct.is_finite() && packet_loss_pct >= 0.0 {
        packet_loss_pct
    } else {
        0.0
    };
    if loss > 2.0 {
        return CallQualityTier::Poor;
    }
    match rtt_ms {
        None => CallQualityTier::Unknown,
        Some(ms) if ms < 80 => CallQualityTier::Good,
        Some(ms) if ms <= 180 => CallQualityTier::Degraded,
        Some(_) => CallQualityTier::Poor,
    }
}

/// Compact top-right connection warning pill kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConnectionHealthPillKind {
    LowBandwidth,
    PoorConnection,
}

impl ConnectionHealthPillKind {
    #[inline]
    pub const fn label(self) -> &'static str {
        match self {
            Self::LowBandwidth => "LOW BANDWIDTH",
            Self::PoorConnection => "POOR CONNECTION",
        }
    }
}

/// Pure hysteresis state machine for the compact top-right connection health pill.
///
/// - Enters after 2 consecutive degraded 1 Hz ticks (`POOR CONNECTION` takes priority over `LOW BANDWIDTH`).
/// - Exits only after 4 consecutive healthy 1 Hz ticks so brief blips never flicker.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ConnectionHealthPillState {
    active: Option<ConnectionHealthPillKind>,
    pending_kind: Option<ConnectionHealthPillKind>,
    bad_streak: u8,
    healthy_streak: u8,
}

impl ConnectionHealthPillState {
    pub const ENTER_CONSECUTIVE_BAD_TICKS: u8 = 2;
    pub const EXIT_CONSECUTIVE_HEALTHY_TICKS: u8 = 4;

    #[inline]
    pub const fn active(&self) -> Option<ConnectionHealthPillKind> {
        self.active
    }

    /// Resets the pill state (call left / disconnected / idle).
    #[inline]
    pub fn reset(&mut self) -> bool {
        let changed = self.active.is_some();
        *self = Self::default();
        changed
    }

    /// Advances the hysteresis state by one 1 Hz telemetry sample.
    /// Returns `true` if the visibly displayed pill changed.
    pub fn update(
        &mut self,
        rtt_ms: Option<u32>,
        packet_loss_pct: f32,
        freeze_count_delta: u32,
        bandwidth_limited: bool,
    ) -> bool {
        let loss = if packet_loss_pct.is_finite() && packet_loss_pct >= 0.0 {
            packet_loss_pct
        } else {
            0.0
        };
        let is_poor = loss > 3.0 || rtt_ms.is_some_and(|ms| ms > 220) || freeze_count_delta > 0;
        let bad_kind = if is_poor {
            Some(ConnectionHealthPillKind::PoorConnection)
        } else if bandwidth_limited {
            Some(ConnectionHealthPillKind::LowBandwidth)
        } else {
            None
        };
        let is_healthy = rtt_ms.is_none_or(|ms| ms < 160)
            && loss < 1.5
            && freeze_count_delta == 0
            && !bandwidth_limited;

        let prev = self.active;
        if let Some(kind) = bad_kind {
            self.healthy_streak = 0;
            if self.active == Some(kind) {
                self.bad_streak = Self::ENTER_CONSECUTIVE_BAD_TICKS;
                self.pending_kind = Some(kind);
            } else {
                // Count consecutive bad ticks across escalating conditions so PoorConnection
                // promotes cleanly without resetting streak unnecessarily.
                if self.active == Some(ConnectionHealthPillKind::LowBandwidth)
                    && kind == ConnectionHealthPillKind::PoorConnection
                {
                    if self.pending_kind == Some(kind) {
                        self.bad_streak = self.bad_streak.saturating_add(1);
                    } else {
                        self.pending_kind = Some(kind);
                        self.bad_streak = 1;
                    }
                    if self.bad_streak >= Self::ENTER_CONSECUTIVE_BAD_TICKS {
                        self.active = Some(kind);
                    }
                } else {
                    self.pending_kind = Some(kind);
                    self.bad_streak = self.bad_streak.saturating_add(1);
                    if self.bad_streak >= Self::ENTER_CONSECUTIVE_BAD_TICKS {
                        self.active = Some(kind);
                    }
                }
            }
        } else if is_healthy {
            self.bad_streak = 0;
            self.pending_kind = None;
            if self.active.is_some() {
                self.healthy_streak = self.healthy_streak.saturating_add(1);
                if self.healthy_streak >= Self::EXIT_CONSECUTIVE_HEALTHY_TICKS {
                    self.active = None;
                    self.healthy_streak = 0;
                }
            }
        } else {
            // Deadband between enter and exit thresholds: hold current state, reset streaks.
            self.bad_streak = 0;
            self.pending_kind = None;
            self.healthy_streak = 0;
        }
        prev != self.active
    }
}

/// Renders a compact, sharp (`0px` radius) connection warning pill using only `ratrix-theme`
/// semantic accent tokens (`DANGER_*` for `POOR CONNECTION`, `WARN_*` for `LOW BANDWIDTH`).
pub fn render_connection_health_pill(
    id: impl Into<SharedString>,
    kind: ConnectionHealthPillKind,
) -> Stateful<Div> {
    let (bg, border, fg) = match kind {
        ConnectionHealthPillKind::PoorConnection => (
            semantic::DANGER_BG,
            semantic::DANGER_BORDER,
            semantic::DANGER_FG,
        ),
        ConnectionHealthPillKind::LowBandwidth => {
            (semantic::WARN_BG, semantic::WARN_BORDER, semantic::WARN_FG)
        }
    };
    div()
        .id(id.into())
        .flex_shrink_0()
        .px(px(spacing::SPACE_2))
        .py(px(spacing::SPACE_MICRO))
        .bg(semantic_rgb(bg))
        .border_1()
        .border_color(semantic_rgb(border))
        .font_family(typography::FONT_TABULAR_MONO)
        .text_size(px(typography::TEXT_2XS))
        .line_height(px(typography::TEXT_XS))
        .font_weight(FontWeight::BOLD)
        .text_color(semantic_rgb(fg))
        .child(kind.label())
}

/// Maps [`UiCallConnectionState`] to a restrained semantic hue (`Ok`, `Warn`, `Danger`), or `None` when idle.
#[inline]
pub const fn call_connection_semantic_hue(state: &UiCallConnectionState) -> Option<SemanticHue> {
    match state {
        UiCallConnectionState::Connected => Some(SemanticHue::Ok),
        UiCallConnectionState::DiscoveringFocus
        | UiCallConnectionState::Joining
        | UiCallConnectionState::Reconnecting => Some(SemanticHue::Warn),
        UiCallConnectionState::Failed(_) => Some(SemanticHue::Danger),
        UiCallConnectionState::Idle => None,
    }
}

/// Modal scrim derived from `BG_VOID` with zero blur, respecting active runtime theme overrides.
#[inline]
pub fn modal_scrim_bg() -> Rgba {
    mono_rgba(palette::BG_VOID, 0xCC)
}

/// Zero-blur, zero-spread hard offset shadow (`2px 2px 0px`) per `SPEC.md` §5.3 Rule 3.
pub fn tactile_hard_shadow(color: MonoColor) -> Vec<BoxShadow> {
    vec![BoxShadow {
        color: mono_hsla(color),
        offset: point(
            px(borders::HARD_SHADOW_OFFSET_PX),
            px(borders::HARD_SHADOW_OFFSET_PX),
        ),
        blur_radius: px(borders::HARD_SHADOW_BLUR_PX),
        spread_radius: px(borders::HARD_SHADOW_SPREAD_PX),
        inset: false,
    }]
}

fn mono_button_label(
    label: impl Into<SharedString>,
    text_size: f32,
    line_height: f32,
    bold: bool,
) -> Div {
    let el = div()
        .font_family(typography::FONT_TABULAR_MONO)
        .text_size(px(text_size))
        .line_height(px(line_height))
        .whitespace_nowrap();
    if bold {
        el.font_weight(FontWeight::BOLD)
    } else {
        el
    }
    .child(label.into())
}

/// Tier 1 Primary CTA button: `#FFFFFF`/`#000000` full inversion + `2px 2px 0px` hard offset shadow
/// with calm luminance dim on press and zero geometry shift when `enabled == true`.
pub fn mono_cta_button(
    id: impl Into<SharedString>,
    label: impl Into<SharedString>,
    enabled: bool,
) -> Stateful<Div> {
    let base = div()
        .id(id.into())
        .flex()
        .items_center()
        .justify_center()
        .px(px(spacing::SPACE_3))
        .py(px(spacing::SPACE_1))
        .border_1();

    if enabled {
        base.cursor_pointer()
            .bg(mono_rgb(palette::PURE_WHITE))
            .text_color(mono_rgb(palette::INVERT_FG))
            .border_color(mono_rgb(palette::BORDER_BRIGHT))
            .shadow(tactile_hard_shadow(palette::BORDER_STRONG))
            .hover(|s| s.bg(inverted_hover_bg()))
            .active(|s| {
                s.bg(inverted_active_bg())
                    .border_color(inverted_active_bg())
                    .shadow(Vec::new())
            })
            .child(mono_button_label(
                label,
                typography::TEXT_XS,
                typography::LINE_HEIGHT_COMPACT,
                true,
            ))
    } else {
        base.bg(mono_rgb(palette::BG_BASE))
            .text_color(mono_rgb(palette::TEXT_MUTED))
            .border_color(mono_rgb(palette::BORDER_SUBTLE))
            .opacity(0.45)
            .child(mono_button_label(
                label,
                typography::TEXT_XS,
                typography::LINE_HEIGHT_COMPACT,
                true,
            ))
    }
}

/// Faded non-interactive monochrome button for disabled header/toolbar actions (e.g. `Join Call`
/// / `In Call` while already active in a call).
pub fn mono_disabled_button(
    id: impl Into<SharedString>,
    label: impl Into<SharedString>,
) -> Stateful<Div> {
    div()
        .id(id.into())
        .flex()
        .items_center()
        .justify_center()
        .px(px(spacing::SPACE_2))
        .py(px(spacing::SPACE_1))
        .bg(mono_rgb(palette::BG_BASE))
        .text_color(mono_rgb(palette::TEXT_MUTED))
        .border_1()
        .border_color(mono_rgb(palette::BORDER_SUBTLE))
        .opacity(0.45)
        .child(mono_button_label(
            label,
            typography::TEXT_XS,
            typography::LINE_HEIGHT_COMPACT,
            false,
        ))
}

/// Tier 2 Stateful toggle button: `#FFFFFF`/`#000000` inversion + `2px 2px 0px` hard offset shadow
/// when `is_active`, or clean flat `BG_ELEVATED` + `1px` `BORDER_SUBTLE` hairline (zero shadow) when inactive.
/// Press states preserve exact geometry without jarring `#FFFFFF` flashes.
pub fn mono_toggle_button(
    id: impl Into<SharedString>,
    label: impl Into<SharedString>,
    is_active: bool,
) -> Stateful<Div> {
    let base = div()
        .id(id.into())
        .cursor_pointer()
        .flex()
        .items_center()
        .justify_center()
        .px(px(spacing::SPACE_2))
        .py(px(spacing::SPACE_1))
        .border_1();

    if is_active {
        base.bg(mono_rgb(palette::PURE_WHITE))
            .text_color(mono_rgb(palette::INVERT_FG))
            .border_color(mono_rgb(palette::BORDER_BRIGHT))
            .shadow(tactile_hard_shadow(palette::BORDER_STRONG))
            .hover(|s| s.bg(inverted_hover_bg()))
            .active(|s| {
                s.bg(inverted_active_bg())
                    .border_color(inverted_active_bg())
                    .shadow(Vec::new())
            })
            .child(mono_button_label(
                label,
                typography::TEXT_XS,
                typography::LINE_HEIGHT_COMPACT,
                true,
            ))
    } else {
        base.bg(mono_rgb(palette::BG_ELEVATED))
            .text_color(mono_rgb(palette::TEXT_SECONDARY))
            .border_color(mono_rgb(palette::BORDER_SUBTLE))
            .hover(|s| {
                s.bg(mono_rgb(palette::BG_HOVER))
                    .text_color(mono_rgb(palette::PURE_WHITE))
                    .border_color(mono_rgb(palette::BORDER_STRONG))
            })
            .active(|s| {
                s.bg(mono_rgb(palette::BG_BASE))
                    .border_color(mono_rgb(palette::BORDER_STRONG))
            })
            .child(mono_button_label(
                label,
                typography::TEXT_XS,
                typography::LINE_HEIGHT_COMPACT,
                false,
            ))
    }
}

/// Tier 3 Utility / Secondary button: flat `BG_BASE` with `1px` `BORDER_SUBTLE` hairline border
/// and zero offset shadow.
pub fn mono_ghost_button(
    id: impl Into<SharedString>,
    label: impl Into<SharedString>,
) -> Stateful<Div> {
    div()
        .id(id.into())
        .cursor_pointer()
        .flex()
        .items_center()
        .justify_center()
        .px(px(spacing::SPACE_2))
        .py(px(spacing::SPACE_1))
        .bg(mono_rgb(palette::BG_BASE))
        .text_color(mono_rgb(palette::TEXT_SECONDARY))
        .border_1()
        .border_color(mono_rgb(palette::BORDER_SUBTLE))
        .hover(|s| {
            s.bg(mono_rgb(palette::BG_HOVER))
                .text_color(mono_rgb(palette::PURE_WHITE))
                .border_color(mono_rgb(palette::BORDER_STRONG))
        })
        .active(|s| {
            s.bg(mono_rgb(palette::BG_ELEVATED))
                .border_color(mono_rgb(palette::BORDER_STRONG))
        })
        .child(mono_button_label(
            label,
            typography::TEXT_XS,
            typography::LINE_HEIGHT_COMPACT,
            false,
        ))
}

/// Restrained monochrome framed action button (`BG_BASE` + `1px` `BORDER_STRONG` + `PURE_WHITE` text),
/// zero `#FFFFFF` slab fill and zero hard shadow, avoiding white-CTA glare alongside active toggles.
pub fn mono_framed_action_button(
    id: impl Into<SharedString>,
    label: impl Into<SharedString>,
) -> Stateful<Div> {
    div()
        .id(id.into())
        .cursor_pointer()
        .flex()
        .items_center()
        .justify_center()
        .px(px(spacing::SPACE_2))
        .py(px(spacing::SPACE_1))
        .bg(mono_rgb(palette::BG_BASE))
        .text_color(mono_rgb(palette::PURE_WHITE))
        .border_1()
        .border_color(mono_rgb(palette::BORDER_STRONG))
        .hover(|s| {
            s.bg(mono_rgb(palette::BG_HOVER))
                .border_color(mono_rgb(palette::BORDER_BRIGHT))
        })
        .active(|s| {
            s.bg(mono_rgb(palette::BG_VOID))
                .border_color(mono_rgb(palette::BORDER_STRONG))
        })
        .child(mono_button_label(
            label,
            typography::TEXT_XS,
            typography::LINE_HEIGHT_COMPACT,
            true,
        ))
}

/// Restrained red danger action button (`Disconnect`, `Reset Recovery Key`, `Log Out`, `[DECLINE]`):
/// dark red surface tint, crisp `1px` red border, high-contrast red foreground text, zero neon fill.
pub fn semantic_danger_button(
    id: impl Into<SharedString>,
    label: impl Into<SharedString>,
    enabled: bool,
) -> Stateful<Div> {
    let base = div()
        .id(id.into())
        .flex()
        .items_center()
        .justify_center()
        .px(px(spacing::SPACE_2))
        .py(px(spacing::SPACE_1))
        .border_1();

    if enabled {
        base.cursor_pointer()
            .bg(semantic_rgb(semantic::DANGER_BG))
            .text_color(semantic_rgb(semantic::DANGER_FG))
            .border_color(semantic_rgb(semantic::DANGER_BORDER))
            .hover(|s| {
                s.bg(semantic_rgb(semantic::DANGER_BG_HOVER))
                    .border_color(semantic_rgb(semantic::DANGER_FG))
            })
            .active(|s| {
                s.bg(mono_rgb(palette::BG_VOID))
                    .border_color(semantic_rgb(semantic::DANGER_BORDER))
            })
            .child(mono_button_label(
                label,
                typography::TEXT_XS,
                typography::LINE_HEIGHT_COMPACT,
                true,
            ))
    } else {
        base.bg(mono_rgb(palette::BG_BASE))
            .text_color(mono_rgb(palette::TEXT_MUTED))
            .border_color(mono_rgb(palette::BORDER_SUBTLE))
            .opacity(0.45)
            .child(mono_button_label(
                label,
                typography::TEXT_XS,
                typography::LINE_HEIGHT_COMPACT,
                false,
            ))
    }
}

/// Stateful alert toggle button (`Muted`, `Deaf`): restrained red danger surface when `is_alert == true`,
/// flat `BG_ELEVATED` + `1px` `BORDER_SUBTLE` when `false`.
pub fn semantic_danger_toggle_button(
    id: impl Into<SharedString>,
    label: impl Into<SharedString>,
    is_alert: bool,
) -> Stateful<Div> {
    let base = div()
        .id(id.into())
        .cursor_pointer()
        .flex()
        .items_center()
        .justify_center()
        .px(px(spacing::SPACE_2))
        .py(px(spacing::SPACE_1))
        .border_1();

    if is_alert {
        base.bg(semantic_rgb(semantic::DANGER_BG))
            .text_color(semantic_rgb(semantic::DANGER_FG))
            .border_color(semantic_rgb(semantic::DANGER_BORDER))
            .hover(|s| {
                s.bg(semantic_rgb(semantic::DANGER_BG_HOVER))
                    .border_color(semantic_rgb(semantic::DANGER_FG))
            })
            .active(|s| {
                s.bg(mono_rgb(palette::BG_VOID))
                    .border_color(semantic_rgb(semantic::DANGER_BORDER))
            })
            .child(mono_button_label(
                label,
                typography::TEXT_XS,
                typography::LINE_HEIGHT_COMPACT,
                true,
            ))
    } else {
        base.bg(mono_rgb(palette::BG_ELEVATED))
            .text_color(mono_rgb(palette::TEXT_SECONDARY))
            .border_color(mono_rgb(palette::BORDER_SUBTLE))
            .hover(|s| {
                s.bg(mono_rgb(palette::BG_HOVER))
                    .text_color(mono_rgb(palette::PURE_WHITE))
                    .border_color(mono_rgb(palette::BORDER_STRONG))
            })
            .active(|s| {
                s.bg(mono_rgb(palette::BG_BASE))
                    .border_color(mono_rgb(palette::BORDER_STRONG))
            })
            .child(mono_button_label(
                label,
                typography::TEXT_XS,
                typography::LINE_HEIGHT_COMPACT,
                false,
            ))
    }
}

/// Compact restrained semantic badge (`[OK]`, `[WARN]`, `[DANGER]`) using `SemanticTone`.
pub fn semantic_badge(label: impl Into<SharedString>, hue: SemanticHue) -> Div {
    let tone = semantic::tone(hue);
    div()
        .px(px(spacing::SPACE_2))
        .py(px(2.0))
        .bg(semantic_rgb(tone.bg))
        .border_1()
        .border_color(semantic_rgb(tone.border))
        .font_family(typography::FONT_TABULAR_MONO)
        .text_size(px(typography::TEXT_XS))
        .font_weight(FontWeight::BOLD)
        .text_color(semantic_rgb(tone.fg))
        .child(label.into())
}

/// De-emphasized secondary room-header utility control (`Pinned`, `Search`, `Members`, `...`):
/// borderless & muted at rest so primary actions (`Join Call`, `Send`) clearly lead, elevating
/// cleanly on hover or when `is_active == true`.
pub fn mono_secondary_header_toggle(
    id: impl Into<SharedString>,
    label: impl Into<SharedString>,
    is_active: bool,
) -> Stateful<Div> {
    let base = div()
        .id(id.into())
        .cursor_pointer()
        .flex()
        .items_center()
        .justify_center()
        .px(px(spacing::SPACE_2))
        .py(px(spacing::SPACE_1))
        .border_1();

    if is_active {
        base.bg(mono_rgb(palette::BG_ELEVATED))
            .text_color(mono_rgb(palette::PURE_WHITE))
            .border_color(mono_rgb(palette::BORDER_STRONG))
            .hover(|s| {
                s.bg(mono_rgb(palette::BG_HOVER))
                    .border_color(mono_rgb(palette::BORDER_BRIGHT))
            })
            .active(|s| {
                s.bg(mono_rgb(palette::BG_BASE))
                    .border_color(mono_rgb(palette::BORDER_STRONG))
            })
            .child(mono_button_label(
                label,
                typography::TEXT_XS,
                typography::LINE_HEIGHT_COMPACT,
                true,
            ))
    } else {
        base.bg(mono_rgb(palette::BG_BASE))
            .text_color(mono_rgb(palette::TEXT_SECONDARY))
            .border_color(mono_rgb(palette::BG_BASE))
            .hover(|s| {
                s.bg(mono_rgb(palette::BG_ELEVATED))
                    .text_color(mono_rgb(palette::PURE_WHITE))
                    .border_color(mono_rgb(palette::BORDER_SUBTLE))
            })
            .active(|s| {
                s.bg(mono_rgb(palette::BG_HOVER))
                    .border_color(mono_rgb(palette::BORDER_STRONG))
            })
            .child(mono_button_label(
                label,
                typography::TEXT_XS,
                typography::LINE_HEIGHT_COMPACT,
                false,
            ))
    }
}

/// Compact borderless inline trigger for hover-revealed timeline action bars and dense toolbars.
pub fn mono_inline_action(
    id: impl Into<SharedString>,
    label: impl Into<SharedString>,
) -> Stateful<Div> {
    div()
        .id(id.into())
        .cursor_pointer()
        .flex()
        .items_center()
        .justify_center()
        .px(px(6.0))
        .py(px(spacing::SPACE_MICRO))
        .text_color(mono_rgb(palette::TEXT_SECONDARY))
        .hover(|s| {
            s.bg(mono_rgb(palette::BG_HOVER))
                .text_color(mono_rgb(palette::PURE_WHITE))
        })
        .active(|s| s.bg(mono_rgb(palette::BG_BASE)))
        .child(mono_button_label(label, typography::TEXT_2XS, 14.0, false))
}

/// Subtle borderless trigger embedded inside the unified composer shell (`+ Attach`, `Emoji`, etc.).
pub fn mono_composer_action(
    id: impl Into<SharedString>,
    label: impl Into<SharedString>,
    is_active: bool,
) -> Stateful<Div> {
    let base = div()
        .id(id.into())
        .cursor_pointer()
        .flex_shrink_0()
        .flex()
        .items_center()
        .justify_center()
        .px(px(spacing::SPACE_2))
        .py(px(spacing::SPACE_1));

    if is_active {
        base.bg(mono_rgb(palette::PURE_WHITE))
            .text_color(mono_rgb(palette::INVERT_FG))
            .hover(|s| s.bg(inverted_hover_bg()))
            .active(|s| s.bg(inverted_active_bg()))
            .child(mono_button_label(
                label,
                typography::TEXT_XS,
                typography::LINE_HEIGHT_COMPACT,
                true,
            ))
    } else {
        base.text_color(mono_rgb(palette::TEXT_SECONDARY))
            .hover(|s| {
                s.bg(mono_rgb(palette::BG_HOVER))
                    .text_color(mono_rgb(palette::PURE_WHITE))
            })
            .active(|s| s.bg(mono_rgb(palette::BG_BASE)))
            .child(mono_button_label(
                label,
                typography::TEXT_XS,
                typography::LINE_HEIGHT_COMPACT,
                false,
            ))
    }
}

/// `1px` Swiss horizontal hairline divider (`BORDER_SUBTLE`).
#[inline]
pub fn mono_hairline_h() -> Div {
    div()
        .w_full()
        .h(px(borders::HAIRLINE_DIVIDER))
        .bg(mono_rgb(palette::BORDER_SUBTLE))
}

/// Crisp sharp `0px` monochrome monogram avatar tile (`BG_ELEVATED` + `1px` `BORDER_SUBTLE`,
/// 1–2 character uppercase initials in `TEXT_PRIMARY`).
pub fn mono_avatar_tile(initials: impl Into<SharedString>, size_px: f32) -> Div {
    let text_size = if size_px >= 44.0 {
        typography::TEXT_LG
    } else if size_px >= 26.0 {
        typography::TEXT_XS
    } else if size_px <= 14.0 {
        8.0
    } else if size_px <= 18.0 {
        9.0
    } else {
        typography::TEXT_2XS
    };
    div()
        .w(px(size_px))
        .h(px(size_px))
        .flex_shrink_0()
        .overflow_hidden()
        .whitespace_nowrap()
        .bg(mono_rgb(palette::BG_ELEVATED))
        .border_1()
        .border_color(mono_rgb(palette::BORDER_SUBTLE))
        .flex()
        .items_center()
        .justify_center()
        .font_family(typography::FONT_TABULAR_MONO)
        .text_size(px(text_size))
        .line_height(px(size_px))
        .font_weight(FontWeight::BOLD)
        .text_color(mono_rgb(palette::TEXT_PRIMARY))
        .child(initials.into())
}

/// Uppercase tabular monospace section overline label (`TEXT_2XS`, `TEXT_MUTED`).
#[inline]
pub fn mono_section_overline(label: impl Into<SharedString>) -> Div {
    div()
        .font_family(typography::FONT_TABULAR_MONO)
        .text_size(px(typography::TEXT_2XS))
        .font_weight(FontWeight::BOLD)
        .text_color(mono_rgb(palette::TEXT_MUTED))
        .child(label.into())
}

/// Unified Swiss modal header strip with `BG_VOID` fill, `1px` bottom hairline, and flat `Esc` close button.
pub fn mono_modal_header(
    title: impl Into<SharedString>,
    close_id: impl Into<SharedString>,
    on_close: impl Fn(&ClickEvent, &mut Window, &mut gpui::App) + 'static,
) -> Div {
    div()
        .px(px(spacing::SPACE_4))
        .py(px(spacing::SPACE_3))
        .bg(mono_rgb(palette::BG_VOID))
        .border_b_1()
        .border_color(mono_rgb(palette::BORDER_SUBTLE))
        .flex()
        .items_center()
        .justify_between()
        .gap(px(spacing::SPACE_2))
        .child(
            div()
                .font_family(typography::FONT_TABULAR_MONO)
                .text_size(px(typography::TEXT_MD))
                .font_weight(FontWeight::BOLD)
                .text_color(mono_rgb(palette::PURE_WHITE))
                .child(title.into()),
        )
        .child(mono_ghost_button(close_id, "Esc").on_click(on_close))
}

/// Renders the semantic E2EE status badge across top bars, room headers, and modals.
pub fn mono_e2ee_badge(e2ee: E2eeBannerState) -> Div {
    let (bg, fg, border, bold, heavy_border) = e2ee_badge_palette(e2ee);

    let base = div()
        .px(px(spacing::SPACE_2))
        .py(px(2.0))
        .bg(bg)
        .border_color(border)
        .font_family(typography::FONT_TABULAR_MONO)
        .text_size(px(typography::TEXT_XS))
        .text_color(fg);

    let bordered = if heavy_border {
        base.border_2()
    } else {
        base.border_1()
    };

    let weighted = if bold {
        bordered.font_weight(FontWeight::BOLD)
    } else {
        bordered
    };

    weighted.child(e2ee.tag())
}

/// Interactive clickable E2EE status badge opening the SAS & Cross-Signing Verification Modal.
pub fn mono_e2ee_clickable_badge(
    id: impl Into<SharedString>,
    e2ee: E2eeBannerState,
    clickable: bool,
) -> Stateful<Div> {
    let (bg, fg, border, bold, heavy_border) = e2ee_badge_palette(e2ee);
    let hover_border = match e2ee {
        E2eeBannerState::Offline => mono_rgb(palette::BORDER_BRIGHT),
        _ => fg,
    };

    let base = div()
        .id(id.into())
        .px(px(spacing::SPACE_2))
        .py(px(2.0))
        .bg(bg)
        .border_color(border)
        .font_family(typography::FONT_TABULAR_MONO)
        .text_size(px(typography::TEXT_XS))
        .text_color(fg);

    let bordered = if heavy_border {
        base.border_2()
    } else {
        base.border_1()
    };

    let weighted = if bold {
        bordered.font_weight(FontWeight::BOLD)
    } else {
        bordered
    };

    let interactive = if clickable {
        weighted
            .cursor_pointer()
            .hover(move |s| s.border_color(hover_border))
    } else {
        weighted
    };

    interactive.child(e2ee.tag())
}

fn e2ee_badge_palette(e2ee: E2eeBannerState) -> (Rgba, Rgba, Rgba, bool, bool) {
    match e2ee {
        E2eeBannerState::Verified => (
            semantic_rgb(semantic::OK_BG),
            semantic_rgb(semantic::OK_FG),
            semantic_rgb(semantic::OK_BORDER),
            true,
            false,
        ),
        E2eeBannerState::Unverified | E2eeBannerState::Unencrypted => (
            semantic_rgb(semantic::WARN_BG),
            semantic_rgb(semantic::WARN_FG),
            semantic_rgb(semantic::WARN_BORDER),
            true,
            false,
        ),
        E2eeBannerState::Offline => (
            mono_rgb(palette::BG_ELEVATED),
            mono_rgb(palette::TEXT_MUTED),
            mono_rgb(palette::BORDER_SUBTLE),
            false,
            false,
        ),
    }
}

/// Renders the semantic Call Telemetry E2EE lock badge (`[E2EE: LOCKED]`, `[E2EE: SYNCING]`, `[E2EE: ERROR]`, `[E2EE: OFF]`).
pub fn mono_call_e2ee_badge(status: UiCallE2eeStatus) -> Div {
    let tag = status.tag();
    let (bg, fg, border, heavy_border) = match status {
        UiCallE2eeStatus::Locked { .. } => (
            semantic_rgb(semantic::OK_BG),
            semantic_rgb(semantic::OK_FG),
            semantic_rgb(semantic::OK_BORDER),
            false,
        ),
        UiCallE2eeStatus::NegotiatingKeys { .. } => (
            semantic_rgb(semantic::WARN_BG),
            semantic_rgb(semantic::WARN_FG),
            semantic_rgb(semantic::WARN_BORDER),
            false,
        ),
        UiCallE2eeStatus::Error { .. } => (
            semantic_rgb(semantic::DANGER_BG),
            semantic_rgb(semantic::DANGER_FG),
            semantic_rgb(semantic::DANGER_BORDER),
            true,
        ),
        UiCallE2eeStatus::Unencrypted => (
            mono_rgb(palette::BG_VOID),
            mono_rgb(palette::TEXT_SECONDARY),
            mono_rgb(palette::BORDER_SUBTLE),
            false,
        ),
    };

    let base = div()
        .px(px(spacing::SPACE_2))
        .py(px(2.0))
        .bg(bg)
        .border_color(border)
        .font_family(typography::FONT_TABULAR_MONO)
        .text_size(px(typography::TEXT_XS))
        .font_weight(FontWeight::BOLD)
        .text_color(fg)
        .whitespace_nowrap();

    let bordered = if heavy_border {
        base.border_2()
    } else {
        base.border_1()
    };

    bordered.child(tag)
}

/// Renders a sharp monochrome `[AUDIO]` badge for active screenshare system audio.
pub fn mono_screenshare_audio_badge() -> Div {
    div()
        .px(px(4.0))
        .py(px(1.0))
        .flex_shrink_0()
        .bg(mono_rgb(palette::BG_VOID))
        .border_1()
        .border_color(mono_rgb(palette::BORDER_BRIGHT))
        .font_family(typography::FONT_TABULAR_MONO)
        .text_size(px(typography::TEXT_2XS))
        .font_weight(FontWeight::BOLD)
        .text_color(mono_rgb(palette::PURE_WHITE))
        .whitespace_nowrap()
        .line_height(px(typography::LINE_HEIGHT_COMPACT))
        .child("[AUDIO]")
}

/// Renders a sharp monochrome inline audio badge (`[LOCAL MUTE]`, `[150%]`, `[AUDIO 140%]`, `[AUDIO: MUTED]`)
/// with optional inverted active surface and pointer hover styling.
pub fn mono_inline_audio_badge(
    id: impl Into<SharedString>,
    label: impl Into<SharedString>,
    inverted: bool,
    clickable: bool,
) -> Stateful<Div> {
    let base = div()
        .id(id.into())
        .px(px(4.0))
        .py(px(1.0))
        .flex_shrink_0()
        .border_1()
        .border_color(mono_rgb(palette::BORDER_BRIGHT))
        .font_family(typography::FONT_TABULAR_MONO)
        .text_size(px(typography::TEXT_2XS))
        .font_weight(FontWeight::BOLD)
        .whitespace_nowrap()
        .line_height(px(typography::LINE_HEIGHT_COMPACT));

    let styled = if inverted {
        base.bg(mono_rgb(palette::PURE_WHITE))
            .text_color(mono_rgb(palette::INVERT_FG))
    } else {
        base.bg(mono_rgb(palette::BG_VOID))
            .text_color(mono_rgb(palette::PURE_WHITE))
    };

    let interactive = if clickable {
        styled.cursor_pointer().hover(move |s| {
            if inverted {
                s.bg(inverted_hover_bg())
            } else {
                s.bg(mono_rgb(palette::BG_HOVER))
            }
        })
    } else {
        styled
    };

    interactive.child(label.into())
}

/// Renders a crisp sharp-edged (`0px` radius) status indicator square routed strictly through
/// `ratrix-theme` monochrome and semantic tokens:
/// - `Online`: solid `semantic::OK_FG` (green)
/// - `DoNotDisturb`: solid `semantic::DANGER_FG` (red)
/// - `Invisible`: hollow square (`1px` `palette::TEXT_MUTED` border on `BG_BASE`)
/// - `Offline`: muted dim square (`palette::BORDER_STRONG` with `BORDER_SUBTLE` edge)
pub fn render_status_square(status: UserPresenceStatus, size_px: f32) -> Div {
    let base = div().w(px(size_px)).h(px(size_px)).flex_shrink_0();
    match status {
        UserPresenceStatus::Online => base.bg(semantic_rgb(semantic::OK_FG)),
        UserPresenceStatus::DoNotDisturb => base.bg(semantic_rgb(semantic::DANGER_FG)),
        UserPresenceStatus::Invisible => base
            .bg(mono_rgb(palette::BG_BASE))
            .border_1()
            .border_color(mono_rgb(palette::TEXT_MUTED)),
        UserPresenceStatus::Offline => base
            .bg(mono_rgb(palette::BORDER_STRONG))
            .border_1()
            .border_color(mono_rgb(palette::BORDER_SUBTLE)),
    }
}

#[cfg(test)]
mod tests {
    use ratrix_theme::SemanticHue;

    use super::{call_connection_semantic_hue, classify_call_quality, CallQualityTier};
    use crate::rtc_bridge::UiCallConnectionState;

    #[test]
    fn call_quality_classifier_maps_ping_and_packet_loss_tiers() {
        assert_eq!(classify_call_quality(None, 0.0), CallQualityTier::Unknown);
        assert_eq!(CallQualityTier::Unknown.semantic_hue(), None);

        assert_eq!(classify_call_quality(Some(0), 0.0), CallQualityTier::Good);
        assert_eq!(classify_call_quality(Some(79), 2.0), CallQualityTier::Good);
        assert_eq!(CallQualityTier::Good.semantic_hue(), Some(SemanticHue::Ok));

        assert_eq!(
            classify_call_quality(Some(80), 0.0),
            CallQualityTier::Degraded
        );
        assert_eq!(
            classify_call_quality(Some(180), 2.0),
            CallQualityTier::Degraded
        );
        assert_eq!(
            CallQualityTier::Degraded.semantic_hue(),
            Some(SemanticHue::Warn)
        );

        assert_eq!(classify_call_quality(Some(181), 0.0), CallQualityTier::Poor);
        assert_eq!(classify_call_quality(Some(25), 2.1), CallQualityTier::Poor);
        assert_eq!(classify_call_quality(None, 3.0), CallQualityTier::Poor);
        assert_eq!(
            CallQualityTier::Poor.semantic_hue(),
            Some(SemanticHue::Danger)
        );

        // Non-finite or negative packet loss values are sanitized safely.
        assert_eq!(
            classify_call_quality(Some(42), f32::NAN),
            CallQualityTier::Good
        );
        assert_eq!(classify_call_quality(Some(42), -1.0), CallQualityTier::Good);

        assert_eq!(
            call_connection_semantic_hue(&UiCallConnectionState::Idle),
            None
        );
        assert_eq!(
            call_connection_semantic_hue(&UiCallConnectionState::Connected),
            Some(SemanticHue::Ok)
        );
        assert_eq!(
            call_connection_semantic_hue(&UiCallConnectionState::Reconnecting),
            Some(SemanticHue::Warn)
        );
        assert_eq!(
            call_connection_semantic_hue(&UiCallConnectionState::Failed("err".to_owned())),
            Some(SemanticHue::Danger)
        );
    }

    #[test]
    fn connection_health_pill_hysteresis_enter_exit_and_priority() {
        use super::{ConnectionHealthPillKind, ConnectionHealthPillState};

        let mut pill = ConnectionHealthPillState::default();
        assert_eq!(pill.active(), None);

        // Single bad tick does not flicker the pill on.
        assert!(!pill.update(Some(250), 0.0, 0, false));
        assert_eq!(pill.active(), None);

        // Healthy tick resets bad streak.
        assert!(!pill.update(Some(40), 0.0, 0, false));
        assert!(!pill.update(Some(250), 0.0, 0, false));
        assert_eq!(pill.active(), None);

        // 2nd consecutive bad tick activates POOR CONNECTION.
        assert!(pill.update(Some(250), 0.0, 0, false));
        assert_eq!(
            pill.active(),
            Some(ConnectionHealthPillKind::PoorConnection)
        );

        // Healthy exit requires 4 consecutive healthy ticks.
        assert!(!pill.update(Some(50), 0.0, 0, false));
        assert!(!pill.update(Some(50), 0.0, 0, false));
        assert!(!pill.update(Some(50), 0.0, 0, false));
        assert_eq!(
            pill.active(),
            Some(ConnectionHealthPillKind::PoorConnection)
        );
        assert!(pill.update(Some(50), 0.0, 0, false));
        assert_eq!(pill.active(), None);

        // LOW BANDWIDTH activates after 2 bandwidth-limited ticks.
        assert!(!pill.update(Some(40), 0.0, 0, true));
        assert!(pill.update(Some(40), 0.0, 0, true));
        assert_eq!(pill.active(), Some(ConnectionHealthPillKind::LowBandwidth));

        // POOR CONNECTION takes priority over LOW BANDWIDTH after 2 poor ticks.
        assert!(!pill.update(Some(40), 4.0, 1, true));
        assert!(pill.update(Some(40), 4.0, 1, true));
        assert_eq!(
            pill.active(),
            Some(ConnectionHealthPillKind::PoorConnection)
        );

        // Reset clears immediately.
        assert!(pill.reset());
        assert_eq!(pill.active(), None);
    }

    static STYLE_THEME_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn modal_scrim_bg_follows_runtime_theme_override() {
        struct ResetGuard;
        impl Drop for ResetGuard {
            fn drop(&mut self) {
                ratrix_theme::reset_runtime_theme();
            }
        }
        let _lock = STYLE_THEME_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _guard = ResetGuard;
        let custom =
            ratrix_theme::ThemeOverridePalette::parse_toml("[colors]\nsurface = \"#12162b\"\n");
        ratrix_theme::apply_runtime_theme(&custom);
        let scrim = super::modal_scrim_bg();
        let expected = super::mono_rgba(ratrix_theme::palette::BG_VOID, 0xCC);
        assert_eq!(scrim, expected);
        assert_ne!(
            scrim,
            gpui::rgba((ratrix_theme::palette::BG_VOID.as_u32() << 8) | 0xCC)
        );
    }

    #[test]
    fn inverted_hover_and_active_bg_preserve_contrast_across_palettes() {
        fn luma(c: gpui::Rgba) -> f64 {
            fn ch(v: f32) -> f64 {
                let x = f64::from(v.clamp(0.0, 1.0));
                if x <= 0.04045 {
                    x / 12.92
                } else {
                    ((x + 0.055) / 1.055).powf(2.4)
                }
            }
            0.2126 * ch(c.r) + 0.7152 * ch(c.g) + 0.0722 * ch(c.b)
        }
        fn contrast(a: gpui::Rgba, b: gpui::Rgba) -> f64 {
            let la = luma(a);
            let lb = luma(b);
            let (hi, lo) = if la >= lb { (la, lb) } else { (lb, la) };
            (hi + 0.05) / (lo + 0.05)
        }
        struct ResetGuard;
        impl Drop for ResetGuard {
            fn drop(&mut self) {
                ratrix_theme::reset_runtime_theme();
            }
        }
        let _lock = STYLE_THEME_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _guard = ResetGuard;

        // 1. Locked monochrome default: hover stays exact #F2F2F2.
        ratrix_theme::reset_runtime_theme();
        assert_eq!(super::inverted_hover_bg(), gpui::rgb(0xF2F2F2));
        let fg = super::mono_rgb(ratrix_theme::palette::INVERT_FG);
        assert!(contrast(super::inverted_hover_bg(), fg) >= 4.5);
        assert!(contrast(super::inverted_active_bg(), fg) >= 3.5);

        // 2. Dark theme with mid-tone primary (#677de4).
        let midtone = ratrix_theme::ThemeOverridePalette::parse_toml(
            "[colors]\nsurface = \"#12162b\"\nprimary = \"#677de4\"\n",
        );
        ratrix_theme::apply_runtime_theme(&midtone);
        let fg = super::mono_rgb(ratrix_theme::palette::INVERT_FG);
        assert!(contrast(super::inverted_hover_bg(), fg) >= 4.5);
        assert!(contrast(super::inverted_active_bg(), fg) >= 3.5);

        // 3. Light theme with dark primary (#181818).
        let light = ratrix_theme::ThemeOverridePalette::parse_toml(
            "[colors]\nsurface = \"#f6f7fb\"\nprimary = \"#181818\"\n",
        );
        ratrix_theme::apply_runtime_theme(&light);
        let fg = super::mono_rgb(ratrix_theme::palette::INVERT_FG);
        assert!(contrast(super::inverted_hover_bg(), fg) >= 4.5);
        assert!(contrast(super::inverted_active_bg(), fg) >= 3.5);
    }
}
