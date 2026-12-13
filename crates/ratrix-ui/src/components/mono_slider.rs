//! Reusable sharp `0px` monochrome slider bar (`0%..200%` mixer & `-80..0 dBFS` VAD threshold).

use gpui::{div, prelude::*, px, AnyElement, ClickEvent, SharedString, Window};
use ratrix_theme::{palette, spacing, typography};

use crate::style::{mono_ghost_button, mono_rgb};

/// Converts `value` in `[min, max]` into a normalized `0.0..=1.0` fill fraction.
#[inline]
pub fn value_to_fraction(value: f32, min: f32, max: f32) -> f32 {
    if !value.is_finite() || !min.is_finite() || !max.is_finite() || max <= min {
        return 0.0;
    }
    ((value - min) / (max - min)).clamp(0.0, 1.0)
}

/// Converts a normalized `0.0..=1.0` fraction back into a clamped `[min, max]` value.
#[inline]
pub fn fraction_to_value(fraction: f32, min: f32, max: f32) -> f32 {
    if !fraction.is_finite() || !min.is_finite() || !max.is_finite() || max <= min {
        return min;
    }
    min + fraction.clamp(0.0, 1.0) * (max - min)
}

/// Applies `delta` to `value` and clamps within `[min, max]`.
#[inline]
pub fn step_clamped_value(value: f32, delta: f32, min: f32, max: f32) -> f32 {
    let base = if value.is_finite() { value } else { min };
    (base + delta).clamp(min, max)
}

/// Configuration for [`render_mono_slider_bar`].
pub struct MonoSliderConfig<'a> {
    pub id: &'a str,
    pub value: f32,
    pub min: f32,
    pub max: f32,
    pub step: f32,
    pub segments: usize,
    pub unity_fraction: Option<f32>,
    pub value_label: String,
    pub unity_label: Option<&'a str>,
    pub disabled: bool,
}

/// Renders a sharp `0px` monochrome segmented slider bar with `[-]` / `[+]` step buttons
/// and an optional unity/default reset chip (`100%` or `-42 dB`).
pub fn render_mono_slider_bar<F>(cfg: MonoSliderConfig<'_>, on_change: F) -> AnyElement
where
    F: Fn(f32, &mut Window, &mut gpui::App) + Clone + 'static,
{
    let segments = cfg.segments.clamp(4, 32);
    let fill_frac = value_to_fraction(cfg.value, cfg.min, cfg.max);
    let filled_count = ((fill_frac * segments as f32).round() as usize).min(segments);
    let unity_idx = cfg.unity_fraction.map(|f| {
        ((f.clamp(0.0, 1.0) * segments as f32).round() as usize)
            .saturating_sub(1)
            .min(segments - 1)
    });

    let mut track_cells = Vec::with_capacity(segments);
    for idx in 0..segments {
        let seg_frac = (idx + 1) as f32 / segments as f32;
        let seg_val = if idx == 0 && fill_frac > 0.0 && cfg.min == 0.0 {
            // Allow clicking segment 0 when >0 to drop cleanly or select lowest positive notch
            fraction_to_value(1.0 / segments as f32, cfg.min, cfg.max)
        } else {
            fraction_to_value(seg_frac, cfg.min, cfg.max)
        };
        let is_filled = idx < filled_count;
        let is_unity = unity_idx == Some(idx);

        let bg = if cfg.disabled {
            if is_filled {
                palette::BORDER_STRONG
            } else {
                palette::BG_VOID
            }
        } else if is_filled {
            palette::PURE_WHITE
        } else {
            palette::BG_VOID
        };

        let on_seg = on_change.clone();
        let disabled = cfg.disabled;

        track_cells.push(
            div()
                .id(SharedString::from(format!("{}-seg-{idx}", cfg.id)))
                .flex_1()
                .h(px(14.0))
                .bg(mono_rgb(bg))
                .when(idx + 1 < segments, |el| {
                    el.border_r_1().border_color(mono_rgb(if is_unity {
                        palette::BORDER_BRIGHT
                    } else {
                        palette::BG_ELEVATED
                    }))
                })
                .when(!disabled, |el| {
                    el.cursor_pointer()
                        .hover(|s| {
                            s.bg(mono_rgb(if is_filled {
                                palette::TEXT_PRIMARY
                            } else {
                                palette::BG_HOVER
                            }))
                        })
                        .on_click(move |_: &ClickEvent, window, cx| {
                            on_seg(seg_val, window, cx);
                        })
                })
                .into_any_element(),
        );
    }

    let dec_val = step_clamped_value(cfg.value, -cfg.step, cfg.min, cfg.max);
    let inc_val = step_clamped_value(cfg.value, cfg.step, cfg.min, cfg.max);
    let on_dec = on_change.clone();
    let on_inc = on_change.clone();
    let on_unity = on_change;

    div()
        .flex()
        .items_center()
        .gap(px(spacing::SPACE_1))
        .child(
            mono_ghost_button(SharedString::from(format!("{}-dec", cfg.id)), "−").when(
                !cfg.disabled,
                |btn| {
                    btn.on_click(move |_, window, cx| {
                        on_dec(dec_val, window, cx);
                    })
                },
            ),
        )
        .child(
            div()
                .flex_1()
                .min_w(px(80.0))
                .bg(mono_rgb(palette::BG_VOID))
                .border_1()
                .border_color(mono_rgb(if cfg.disabled {
                    palette::BORDER_SUBTLE
                } else {
                    palette::BORDER_STRONG
                }))
                .flex()
                .items_center()
                .children(track_cells),
        )
        .child(
            mono_ghost_button(SharedString::from(format!("{}-inc", cfg.id)), "+").when(
                !cfg.disabled,
                |btn| {
                    btn.on_click(move |_, window, cx| {
                        on_inc(inc_val, window, cx);
                    })
                },
            ),
        )
        .when_some(cfg.unity_label, |row, u_label| {
            let unity_val = cfg
                .unity_fraction
                .map(|f| fraction_to_value(f, cfg.min, cfg.max))
                .unwrap_or(cfg.min);
            row.child(
                mono_ghost_button(
                    SharedString::from(format!("{}-unity", cfg.id)),
                    SharedString::from(u_label.to_owned()),
                )
                .when(!cfg.disabled, |btn| {
                    btn.on_click(move |_, window, cx| {
                        on_unity(unity_val, window, cx);
                    })
                }),
            )
        })
        .child(
            div()
                .w(px(56.0))
                .flex_shrink_0()
                .font_family(typography::FONT_TABULAR_MONO)
                .text_size(px(typography::TEXT_XS))
                .text_color(mono_rgb(if cfg.disabled {
                    palette::TEXT_MUTED
                } else {
                    palette::PURE_WHITE
                }))
                .child(SharedString::from(cfg.value_label)),
        )
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slider_fraction_and_step_clamping() {
        assert_eq!(value_to_fraction(0.0, 0.0, 2.0), 0.0);
        assert!((value_to_fraction(1.0, 0.0, 2.0) - 0.5).abs() < 0.001);
        assert_eq!(value_to_fraction(2.0, 0.0, 2.0), 1.0);
        assert_eq!(value_to_fraction(5.0, 0.0, 2.0), 1.0);
        assert_eq!(value_to_fraction(f32::NAN, 0.0, 2.0), 0.0);

        assert!((fraction_to_value(0.5, -80.0, 0.0) - (-40.0)).abs() < 0.001);
        assert_eq!(fraction_to_value(-1.0, -80.0, 0.0), -80.0);
        assert_eq!(fraction_to_value(2.0, -80.0, 0.0), 0.0);

        assert_eq!(step_clamped_value(1.95, 0.1, 0.0, 2.0), 2.0);
        assert_eq!(step_clamped_value(0.05, -0.1, 0.0, 2.0), 0.0);
        assert_eq!(step_clamped_value(-42.0, 2.0, -80.0, -6.0), -40.0);
    }
}
