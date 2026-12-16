//! Interactive `Ctrl+K` Global Quick Switcher modal (`SPEC.md` §5.4).

use gpui::{div, prelude::*, px, AnyElement, Context, FontWeight, MouseButton, SharedString};
use ratrix_theme::{palette, spacing, typography};

use crate::{
    quick_jump::{
        parse_quick_switcher_query, quick_switcher_clamp_index, QuickSwitcherItem,
        QuickSwitcherKind,
    },
    shell::{QuickSwitcherNext, QuickSwitcherPrev, RatrixShell},
    style::{modal_scrim_bg, mono_ghost_button, mono_rgb},
};

fn render_status_pill(label: String, is_selected: bool, emphasized: bool) -> AnyElement {
    let (bg, fg, border) = if is_selected {
        if emphasized {
            (palette::INVERT_FG, palette::PURE_WHITE, palette::INVERT_FG)
        } else {
            (palette::PURE_WHITE, palette::INVERT_FG, palette::INVERT_FG)
        }
    } else if emphasized {
        (
            palette::PURE_WHITE,
            palette::INVERT_FG,
            palette::BORDER_BRIGHT,
        )
    } else {
        (
            palette::BG_ELEVATED,
            palette::TEXT_SECONDARY,
            palette::BORDER_STRONG,
        )
    };

    div()
        .flex_shrink_0()
        .px(px(spacing::SPACE_1))
        .py(px(1.0))
        .bg(mono_rgb(bg))
        .text_color(mono_rgb(fg))
        .border_1()
        .border_color(mono_rgb(border))
        .font_family(typography::FONT_TABULAR_MONO)
        .text_size(px(typography::TEXT_2XS))
        .when(emphasized, |el| el.font_weight(FontWeight::BOLD))
        .child(SharedString::from(label))
        .into_any_element()
}

fn render_quick_switcher_row(
    idx: usize,
    item: &QuickSwitcherItem,
    is_selected: bool,
    call_active: bool,
    cx: &mut Context<RatrixShell>,
) -> AnyElement {
    let item_for_open = item.clone();
    let item_for_join = item.clone();

    let (bg, fg, badge_fg, sub_fg) = if is_selected {
        (
            palette::PURE_WHITE,
            palette::INVERT_FG,
            palette::INVERT_FG,
            palette::INVERT_FG,
        )
    } else {
        (
            palette::BG_BASE,
            palette::TEXT_PRIMARY,
            palette::TEXT_SECONDARY,
            palette::TEXT_MUTED,
        )
    };

    let mut pills: Vec<AnyElement> = Vec::new();
    if item.has_draft {
        pills.push(render_status_pill("[DRAFT]".to_owned(), is_selected, false));
    }
    if item.mention_count > 0 {
        pills.push(render_status_pill(
            format!("[@{}]", item.mention_count),
            is_selected,
            true,
        ));
    }
    if item.unread_count > 0 {
        pills.push(render_status_pill(
            format!("[{}]", item.unread_count),
            is_selected,
            item.mention_count == 0,
        ));
    }
    if item.is_invited {
        pills.push(render_status_pill("[INVITE]".to_owned(), is_selected, true));
    }
    if item.is_live_voice_call {
        pills.push(render_status_pill("[LIVE]".to_owned(), is_selected, true));
    }
    if item.is_active {
        pills.push(render_status_pill(
            "[ACTIVE]".to_owned(),
            is_selected,
            false,
        ));
    }

    let show_voice_join = item.kind == QuickSwitcherKind::VoiceChannel
        && !item.is_invited
        && !item.is_live_voice_call;

    let row_id = SharedString::from(format!("quick-jump-row-{idx}-{}", item.id));

    div()
        .id(row_id)
        .cursor_pointer()
        .px(px(spacing::SPACE_3))
        .py(px(spacing::SPACE_2))
        .bg(mono_rgb(bg))
        .text_color(mono_rgb(fg))
        .border_b_1()
        .border_color(mono_rgb(palette::BORDER_SUBTLE))
        .flex()
        .items_center()
        .justify_between()
        .gap(px(spacing::SPACE_2))
        .when(!is_selected, |el| {
            el.hover(|s| {
                s.bg(mono_rgb(palette::BG_HOVER))
                    .text_color(mono_rgb(palette::PURE_WHITE))
            })
        })
        .on_click(cx.listener(move |this, _, window, cx| {
            this.activate_quick_jump_target(item_for_open.clone(), false, window, cx);
        }))
        .child(
            div()
                .min_w_0()
                .flex_1()
                .flex()
                .items_center()
                .gap(px(spacing::SPACE_2))
                .child(
                    div()
                        .flex_shrink_0()
                        .font_family(typography::FONT_TABULAR_MONO)
                        .text_size(px(typography::TEXT_XS))
                        .font_weight(FontWeight::BOLD)
                        .text_color(mono_rgb(badge_fg))
                        .child(item.kind.badge()),
                )
                .child(
                    div()
                        .min_w_0()
                        .truncate()
                        .font_family(typography::FONT_TABULAR_MONO)
                        .text_size(px(typography::TEXT_SM))
                        .when(
                            is_selected || item.unread_count > 0 || item.mention_count > 0,
                            |el| el.font_weight(FontWeight::BOLD),
                        )
                        .child(SharedString::from(item.name.clone())),
                )
                .when_some(item.subtitle.clone(), |row, subtitle| {
                    row.child(
                        div()
                            .min_w_0()
                            .truncate()
                            .font_family(typography::FONT_TABULAR_MONO)
                            .text_size(px(typography::TEXT_2XS))
                            .text_color(mono_rgb(sub_fg))
                            .child(SharedString::from(subtitle)),
                    )
                }),
        )
        .when(!pills.is_empty() || show_voice_join, |row| {
            row.child(
                div()
                    .flex_shrink_0()
                    .flex()
                    .items_center()
                    .gap(px(spacing::SPACE_1))
                    .children(pills)
                    .when(show_voice_join, |right| {
                        if call_active {
                            right.child(
                                div()
                                    .id(SharedString::from(format!("quick-jump-join-{}", item.id)))
                                    .px(px(spacing::SPACE_2))
                                    .py(px(1.0))
                                    .bg(mono_rgb(palette::BG_BASE))
                                    .text_color(mono_rgb(palette::TEXT_MUTED))
                                    .border_1()
                                    .border_color(mono_rgb(palette::BORDER_SUBTLE))
                                    .opacity(0.45)
                                    .font_family(typography::FONT_TABULAR_MONO)
                                    .text_size(px(typography::TEXT_2XS))
                                    .font_weight(FontWeight::BOLD)
                                    .child("[JOIN]"),
                            )
                        } else {
                            let join_bg = if is_selected {
                                palette::INVERT_FG
                            } else {
                                palette::BG_ELEVATED
                            };
                            let join_fg = palette::PURE_WHITE;
                            let join_border = if is_selected {
                                palette::INVERT_FG
                            } else {
                                palette::BORDER_STRONG
                            };
                            right.child(
                                div()
                                    .id(SharedString::from(format!("quick-jump-join-{}", item.id)))
                                    .cursor_pointer()
                                    .px(px(spacing::SPACE_2))
                                    .py(px(1.0))
                                    .bg(mono_rgb(join_bg))
                                    .text_color(mono_rgb(join_fg))
                                    .border_1()
                                    .border_color(mono_rgb(join_border))
                                    .font_family(typography::FONT_TABULAR_MONO)
                                    .text_size(px(typography::TEXT_2XS))
                                    .font_weight(FontWeight::BOLD)
                                    .hover(|s| {
                                        s.bg(mono_rgb(palette::PURE_WHITE))
                                            .text_color(mono_rgb(palette::INVERT_FG))
                                            .border_color(mono_rgb(palette::BORDER_BRIGHT))
                                    })
                                    .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                        cx.stop_propagation();
                                    })
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        cx.stop_propagation();
                                        this.activate_quick_jump_target(
                                            item_for_join.clone(),
                                            true,
                                            window,
                                            cx,
                                        );
                                    }))
                                    .child("[JOIN]"),
                            )
                        }
                    }),
            )
        })
        .into_any_element()
}

pub fn render_quick_jump_modal(shell: &RatrixShell, cx: &mut Context<RatrixShell>) -> AnyElement {
    let query = shell.quick_jump_input.read(cx).text().to_owned();
    let parsed = parse_quick_switcher_query(&query);
    let candidates = shell.ranked_quick_jump_targets(cx);
    let selected_idx = quick_switcher_clamp_index(shell.quick_jump_selected_idx, candidates.len());

    let call_active = shell.rtc_state().connection.is_active();
    let entries: Vec<AnyElement> = candidates
        .iter()
        .enumerate()
        .map(|(idx, item)| {
            render_quick_switcher_row(idx, item, idx == selected_idx, call_active, cx)
        })
        .collect();

    let empty_results = entries.is_empty();

    div()
        .id("quick-jump-backdrop")
        .occlude()
        .absolute()
        .inset_0()
        .bg(modal_scrim_bg())
        .flex()
        .items_start()
        .justify_center()
        .pt(px(80.0))
        .px(px(spacing::SPACE_4))
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(|this, _, window, cx| {
                this.close_modal(window, cx);
            }),
        )
        .child(
            div()
                .id("quick-jump-panel")
                .key_context("QuickSwitcher")
                .on_action(cx.listener(|this, _: &QuickSwitcherNext, _, cx| {
                    cx.stop_propagation();
                    this.quick_jump_move_next(cx);
                }))
                .on_action(cx.listener(|this, _: &QuickSwitcherPrev, _, cx| {
                    cx.stop_propagation();
                    this.quick_jump_move_prev(cx);
                }))
                .on_mouse_down(MouseButton::Left, |_, _, cx| {
                    cx.stop_propagation();
                })
                .w_full()
                .max_w(px(spacing::QUICK_JUMP_MODAL_WIDTH))
                .bg(mono_rgb(palette::BG_BASE))
                .border_1()
                .border_color(mono_rgb(palette::BORDER_BRIGHT))
                .flex()
                .flex_col()
                // Search Bar
                .child(
                    div()
                        .px(px(spacing::SPACE_3))
                        .py(px(spacing::SPACE_2))
                        .bg(mono_rgb(palette::BG_VOID))
                        .border_b_1()
                        .border_color(mono_rgb(palette::BORDER_STRONG))
                        .flex()
                        .items_center()
                        .gap(px(spacing::SPACE_2))
                        .child(
                            div()
                                .flex_shrink_0()
                                .font_family(typography::FONT_TABULAR_MONO)
                                .text_size(px(typography::TEXT_MD))
                                .font_weight(FontWeight::BOLD)
                                .text_color(mono_rgb(palette::PURE_WHITE))
                                .child(">"),
                        )
                        .child(div().flex_1().min_w_0().child(shell.quick_jump_input.clone()))
                        .when_some(parsed.filter.badge(), |bar, badge| {
                            bar.child(
                                div()
                                    .flex_shrink_0()
                                    .px(px(spacing::SPACE_1))
                                    .py(px(1.0))
                                    .bg(mono_rgb(palette::BG_ELEVATED))
                                    .border_1()
                                    .border_color(mono_rgb(palette::BORDER_STRONG))
                                    .font_family(typography::FONT_TABULAR_MONO)
                                    .text_size(px(typography::TEXT_2XS))
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(mono_rgb(palette::PURE_WHITE))
                                    .child(badge),
                            )
                        })
                        .child(
                            mono_ghost_button("quick-jump-close-btn", "×")
                                .px(px(spacing::SPACE_2))
                                .py(px(1.0))
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.close_modal(window, cx);
                                })),
                        ),
                )
                // Ranked Results
                .child(
                    div()
                        .id("quick-jump-results")
                        .max_h(px(380.0))
                        .overflow_y_scroll()
                        .flex()
                        .flex_col()
                        .when(empty_results, |list| {
                            list.child(
                                div()
                                    .px(px(spacing::SPACE_4))
                                    .py(px(spacing::SPACE_5))
                                    .font_family(typography::FONT_TABULAR_MONO)
                                    .text_size(px(typography::TEXT_XS))
                                    .text_color(mono_rgb(palette::TEXT_MUTED))
                                    .child("NO MATCHING CHANNELS, DMS, OR SPACES"),
                            )
                        })
                        .children(entries),
                )
                // Footer hint
                .child(
                    div()
                        .px(px(spacing::SPACE_3))
                        .py(px(spacing::SPACE_1))
                        .bg(mono_rgb(palette::BG_VOID))
                        .border_t_1()
                        .border_color(mono_rgb(palette::BORDER_SUBTLE))
                        .font_family(typography::FONT_TABULAR_MONO)
                        .text_size(px(typography::TEXT_2XS))
                        .text_color(mono_rgb(palette::TEXT_MUTED))
                        .child("↑↓ NAVIGATE · ENTER OPEN · ESC CLOSE · @ DM · # TEXT · ! VOICE · * SPACE"),
                ),
        )
        .into_any_element()
}
