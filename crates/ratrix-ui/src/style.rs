//! Pure monochrome GPUI color conversions and Swiss-Minimalist / Neo-Brutalist styling helpers.

use gpui::{
    div, point, prelude::*, px, rgb, rgba, BoxShadow, ClickEvent, Div, FontWeight, Hsla, Rgba,
    SharedString, Stateful, Window,
};
use ratrix_core::E2eeBannerState;
use ratrix_theme::{borders, palette, spacing, typography, MonoColor};

use crate::rtc_bridge::UiCallE2eeStatus;

/// Converts a verified [`MonoColor`] (`R == G == B`) into a `gpui::Rgba`.
#[inline]
pub fn mono_rgb(color: MonoColor) -> Rgba {
    rgb(color.as_u32())
}

/// Converts a verified [`MonoColor`] (`R == G == B`) with an 8-bit alpha into a `gpui::Rgba`.
#[inline]
pub fn mono_rgba(color: MonoColor, alpha: u8) -> Rgba {
    rgba((color.as_u32() << 8) | u32::from(alpha))
}

/// Converts a verified [`MonoColor`] into `gpui::Hsla` for APIs like `BoxShadow`.
#[inline]
pub fn mono_hsla(color: MonoColor) -> Hsla {
    mono_rgb(color).into()
}

/// Pure black (`R == G == B == 0`) modal scrim with zero blur.
#[inline]
pub fn modal_scrim_bg() -> Rgba {
    let void_rgb = palette::BG_VOID.as_u32();
    rgba((void_rgb << 8) | 0xCC)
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
            .hover(|s| s.bg(mono_rgb(palette::TEXT_PRIMARY)))
            .active(|s| {
                s.bg(mono_rgb(palette::TEXT_SECONDARY))
                    .border_color(mono_rgb(palette::TEXT_SECONDARY))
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
            .text_color(mono_rgb(palette::TEXT_MUTED))
            .border_color(mono_rgb(palette::BORDER_SUBTLE))
            .child(mono_button_label(
                label,
                typography::TEXT_XS,
                typography::LINE_HEIGHT_COMPACT,
                true,
            ))
    }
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
            .hover(|s| s.bg(mono_rgb(palette::TEXT_PRIMARY)))
            .active(|s| {
                s.bg(mono_rgb(palette::TEXT_SECONDARY))
                    .border_color(mono_rgb(palette::TEXT_SECONDARY))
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
            .hover(|s| s.bg(mono_rgb(palette::TEXT_PRIMARY)))
            .active(|s| s.bg(mono_rgb(palette::TEXT_SECONDARY)))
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
    } else {
        typography::TEXT_2XS
    };
    div()
        .w(px(size_px))
        .h(px(size_px))
        .flex_shrink_0()
        .bg(mono_rgb(palette::BG_ELEVATED))
        .border_1()
        .border_color(mono_rgb(palette::BORDER_SUBTLE))
        .flex()
        .items_center()
        .justify_center()
        .font_family(typography::FONT_TABULAR_MONO)
        .text_size(px(text_size))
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

/// Renders the unambiguous monochrome E2EE status badge across top bars, room headers, and HUDs.
pub fn mono_e2ee_badge(e2ee: E2eeBannerState) -> Div {
    let (bg, fg, border, bold, heavy_border) = e2ee_badge_palette(e2ee);

    let base = div()
        .px(px(spacing::SPACE_2))
        .py(px(2.0))
        .bg(mono_rgb(bg))
        .border_color(mono_rgb(border))
        .font_family(typography::FONT_TABULAR_MONO)
        .text_size(px(typography::TEXT_XS))
        .text_color(mono_rgb(fg));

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

    let base = div()
        .id(id.into())
        .px(px(spacing::SPACE_2))
        .py(px(2.0))
        .bg(mono_rgb(bg))
        .border_color(mono_rgb(border))
        .font_family(typography::FONT_TABULAR_MONO)
        .text_size(px(typography::TEXT_XS))
        .text_color(mono_rgb(fg));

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
            .hover(|s| s.border_color(mono_rgb(palette::BORDER_BRIGHT)))
    } else {
        weighted
    };

    interactive.child(e2ee.tag())
}

fn e2ee_badge_palette(e2ee: E2eeBannerState) -> (MonoColor, MonoColor, MonoColor, bool, bool) {
    match e2ee {
        E2eeBannerState::Verified => (
            palette::PURE_WHITE,
            palette::INVERT_FG,
            palette::BORDER_BRIGHT,
            true,
            false,
        ),
        E2eeBannerState::Unverified => (
            palette::BG_ELEVATED,
            palette::PURE_WHITE,
            palette::BORDER_STRONG,
            true,
            false,
        ),
        E2eeBannerState::Unencrypted => (
            palette::BG_VOID,
            palette::PURE_WHITE,
            palette::BORDER_BRIGHT,
            true,
            true,
        ),
        E2eeBannerState::Offline => (
            palette::BG_ELEVATED,
            palette::TEXT_MUTED,
            palette::BORDER_SUBTLE,
            false,
            false,
        ),
    }
}

/// Renders the strict monochrome Call Telemetry E2EE lock badge (`[E2EE: LOCKED]`, `[E2EE: SYNCING]`, `[E2EE: ERROR]`, `[E2EE: OFF]`).
pub fn mono_call_e2ee_badge(status: UiCallE2eeStatus) -> Div {
    let tag = status.tag();
    let (bg, fg, border, heavy_border) = match status {
        UiCallE2eeStatus::Locked { .. } => (
            palette::BG_ELEVATED,
            palette::TEXT_PRIMARY,
            palette::BORDER_STRONG,
            false,
        ),
        UiCallE2eeStatus::NegotiatingKeys { .. } => (
            palette::BG_ELEVATED,
            palette::PURE_WHITE,
            palette::BORDER_STRONG,
            false,
        ),
        UiCallE2eeStatus::Error { .. } => (
            palette::BG_VOID,
            palette::PURE_WHITE,
            palette::BORDER_BRIGHT,
            true,
        ),
        UiCallE2eeStatus::Unencrypted => (
            palette::BG_VOID,
            palette::TEXT_SECONDARY,
            palette::BORDER_STRONG,
            false,
        ),
    };

    let base = div()
        .px(px(spacing::SPACE_2))
        .py(px(2.0))
        .bg(mono_rgb(bg))
        .border_color(mono_rgb(border))
        .font_family(typography::FONT_TABULAR_MONO)
        .text_size(px(typography::TEXT_XS))
        .font_weight(FontWeight::BOLD)
        .text_color(mono_rgb(fg));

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
                s.bg(mono_rgb(palette::TEXT_PRIMARY))
            } else {
                s.bg(mono_rgb(palette::BG_HOVER))
            }
        })
    } else {
        styled
    };

    interactive.child(label.into())
}
