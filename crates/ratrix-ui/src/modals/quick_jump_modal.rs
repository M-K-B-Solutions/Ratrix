//! Interactive `Ctrl+K` Quick-Jump room switcher modal (`SPEC.md` §5.4).

use gpui::{div, prelude::*, px, AnyElement, Context, FontWeight, MouseButton, SharedString};
use ratrix_core::RoomKind;
use ratrix_theme::{palette, spacing, typography};

use crate::{
    quick_jump::rank_quick_jump_rooms,
    shell::RatrixShell,
    style::{modal_scrim_bg, mono_modal_header, mono_rgb},
};

pub fn render_quick_jump_modal(shell: &RatrixShell, cx: &mut Context<RatrixShell>) -> AnyElement {
    let state = shell.state();
    let query = shell.quick_jump_input.read(cx).text().to_owned();
    let candidates = rank_quick_jump_rooms(state, &query);
    let selected_idx = shell
        .quick_jump_selected_idx
        .min(candidates.len().saturating_sub(1));

    let entries: Vec<AnyElement> = candidates
        .iter()
        .enumerate()
        .map(|(idx, cand)| {
            let is_selected = idx == selected_idx;
            let is_current_room = cand.room_id == state.active_room_id;
            let room_id = cand.room_id.clone();
            let is_invited = cand.is_invited;

            let prefix = match cand.kind {
                RoomKind::Text => "#",
                RoomKind::Voice => "◈",
            };
            let title = format!("{prefix} {}", cand.room_name);

            let mut tags = Vec::new();
            tags.push(cand.space_name.clone());
            if is_invited {
                tags.push("Invite".to_owned());
            } else if cand.unread_count > 0 {
                tags.push(format!("{}", cand.unread_count));
            }
            if !cand.is_encrypted {
                tags.push("Plain".to_owned());
            }
            if is_current_room {
                tags.push("Current".to_owned());
            }
            let right_meta = tags.join(" · ");

            let (bg, fg, meta_fg) = if is_selected {
                (palette::PURE_WHITE, palette::INVERT_FG, palette::INVERT_FG)
            } else {
                (
                    palette::BG_ELEVATED,
                    palette::TEXT_PRIMARY,
                    palette::TEXT_MUTED,
                )
            };

            div()
                .id(SharedString::from(format!(
                    "quick-jump-room-{}",
                    cand.room_id
                )))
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
                    this.activate_quick_jump_room(room_id.clone(), is_invited, window, cx);
                }))
                .child(
                    div()
                        .overflow_hidden()
                        .font_family(typography::FONT_TABULAR_MONO)
                        .text_size(px(typography::TEXT_SM))
                        .when(is_selected, |el| el.font_weight(FontWeight::BOLD))
                        .child(SharedString::from(title)),
                )
                .child(
                    div()
                        .flex_shrink_0()
                        .font_family(typography::FONT_TABULAR_MONO)
                        .text_size(px(typography::TEXT_2XS))
                        .text_color(mono_rgb(meta_fg))
                        .child(SharedString::from(right_meta)),
                )
                .into_any_element()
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
                .on_mouse_down(MouseButton::Left, |_, _, cx| {
                    cx.stop_propagation();
                })
                .w(px(spacing::QUICK_JUMP_MODAL_WIDTH))
                .bg(mono_rgb(palette::BG_ELEVATED))
                .border_1()
                .border_color(mono_rgb(palette::BORDER_STRONG))
                .flex()
                .flex_col()
                // Header
                .child(mono_modal_header(
                    "Quick Jump",
                    "quick-jump-close-btn",
                    cx.listener(|this, _, window, cx| {
                        this.close_modal(window, cx);
                    }),
                ))
                // Search Input
                .child(
                    div()
                        .p(px(spacing::SPACE_3))
                        .border_b_1()
                        .border_color(mono_rgb(palette::BORDER_SUBTLE))
                        .child(shell.quick_jump_input.clone()),
                )
                // Ranked Results
                .child(
                    div()
                        .id("quick-jump-results")
                        .max_h(px(360.0))
                        .overflow_y_scroll()
                        .flex()
                        .flex_col()
                        .when(empty_results, |list| {
                            list.child(
                                div()
                                    .p(px(spacing::SPACE_4))
                                    .font_family(typography::FONT_TABULAR_MONO)
                                    .text_size(px(typography::TEXT_XS))
                                    .text_color(mono_rgb(palette::TEXT_MUTED))
                                    .child("No matching rooms or spaces"),
                            )
                        })
                        .children(entries),
                )
                // Footer hint
                .child(
                    div()
                        .px(px(spacing::SPACE_3))
                        .py(px(spacing::SPACE_1))
                        .bg(mono_rgb(palette::BG_BASE))
                        .border_t_1()
                        .border_color(mono_rgb(palette::BORDER_SUBTLE))
                        .font_family(typography::FONT_TABULAR_MONO)
                        .text_size(px(typography::TEXT_2XS))
                        .text_color(mono_rgb(palette::TEXT_MUTED))
                        .child("↑↓ Navigate · Enter Jump · Esc Close"),
                ),
        )
        .into_any_element()
}
