//! Interactive virtualized Thread Drawer (`m.thread`) for Layouts A, B, and C.

use gpui::{
    div, list, prelude::*, px, AnyElement, Context, ExternalPaths, FontWeight, SharedString, Window,
};
use ratrix_core::CoreCommand;
use ratrix_theme::{borders, palette, spacing, typography};

use crate::{
    layouts::shared::{
        render_mention_autocomplete_popup, render_shortcode_autocomplete_popup,
        render_timeline_event_row,
    },
    shell::RatrixShell,
    style::{modal_scrim_bg, mono_composer_action, mono_cta_button, mono_ghost_button, mono_rgb},
    timeline_state::{classify_row_date_divider_in_slice, classify_row_grouping_with_divider},
    views::emoji_picker::{render_emoji_picker_popover, PickerTarget},
};

/// Renders the side-by-side (or full-drawer in Layout B) Thread Drawer when a thread root is focused.
pub fn render_thread_drawer(
    shell: &mut RatrixShell,
    full_width: bool,
    window: &Window,
    cx: &mut Context<RatrixShell>,
) -> AnyElement {
    let state = shell.state();
    let root_id = state.active_thread_root_id.clone().unwrap_or_default();
    let room_id = state.active_room_id.clone();
    let is_invited = state.active_room().is_some_and(|r| r.is_invited);
    let can_send_in_room = room_id.is_empty() || state.can_send_messages_in_room(&room_id);
    let own_user_id = state.auth.user_id().map(str::to_owned);
    let reply_count = state
        .thread_timeline_for_active_room()
        .len()
        .saturating_sub(1);

    let root_short: String = root_id.chars().take(18).collect();
    let list_state = shell.thread_timeline_list.clone();

    let shell_entity = cx.entity().downgrade();
    let list_element = list(list_state, move |ix, _window, cx| {
        let Some(shell_ent) = shell_entity.upgrade() else {
            return div().into_any_element();
        };
        shell_ent.update(cx, |shell, cx| {
            let items = shell.state().thread_timeline_for_active_room();
            let Some(&item) = items.get(ix) else {
                return div().into_any_element();
            };
            let prev = ix.checked_sub(1).and_then(|p| items.get(p).copied());
            let date_divider = classify_row_date_divider_in_slice(&items, ix);
            let grouping = classify_row_grouping_with_divider(
                ix,
                prev,
                item,
                true,
                ix > 0 && date_divider.is_some(),
            );
            let item_owned = item.clone();
            render_timeline_event_row(
                shell,
                &item_owned,
                grouping,
                date_divider.as_deref(),
                own_user_id.as_deref(),
                true,
                true,
                cx,
            )
        })
    })
    .flex_1()
    .min_h_0()
    .w_full()
    .px(px(spacing::SPACE_3))
    .py(px(spacing::SPACE_2));

    let root_for_send = root_id.clone();
    let root_for_attach = root_id.clone();
    let room_for_attach = room_id.clone();
    let room_for_drop = room_id.clone();
    let root_for_drop = root_id.clone();
    let show_drop_overlay = !is_invited && !room_id.is_empty() && cx.has_active_drag();
    let thread_focused = shell.thread_composer_input.read(cx).is_focused(window);
    let thread_picker_open = shell.emoji_picker.open_target == Some(PickerTarget::Thread);
    let thread_autocomplete_popup = if !thread_picker_open {
        render_shortcode_autocomplete_popup(shell, PickerTarget::Thread, cx)
            .or_else(|| render_mention_autocomplete_popup(shell, PickerTarget::Thread, cx))
    } else {
        None
    };
    let thread_emoji_popover = if thread_picker_open {
        Some(render_emoji_picker_popover(
            shell,
            PickerTarget::Thread,
            true,
            cx,
        ))
    } else {
        None
    };

    let container = if full_width {
        div()
            .id("thread-drawer-pane")
            .group("thread-drop-zone")
            .relative()
            .flex_1()
            .w_full()
            .h_full()
    } else {
        div()
            .id("thread-drawer-pane")
            .group("thread-drop-zone")
            .relative()
            .w(px(spacing::THREAD_DRAWER_WIDTH))
            .flex_shrink_0()
            .h_full()
            .border_l_1()
            .border_color(mono_rgb(palette::BORDER_SUBTLE))
    };

    let noun = if reply_count == 1 { "reply" } else { "replies" };

    container
        .bg(mono_rgb(palette::BG_ELEVATED))
        .flex()
        .flex_col()
        .min_h_0()
        .when(!is_invited && !room_for_drop.is_empty(), |drawer| {
            drawer.on_drop::<ExternalPaths>(cx.listener(
                move |this, paths: &ExternalPaths, _, cx| {
                    this.send_dropped_files(
                        paths.paths().to_vec(),
                        room_for_drop.clone(),
                        Some(root_for_drop.clone()),
                        cx,
                    );
                },
            ))
        })
        // Thread header bar
        .child(
            div()
                .h(px(spacing::ROOM_HEADER_HEIGHT))
                .flex_shrink_0()
                .px(px(spacing::SPACE_3))
                .bg(mono_rgb(palette::BG_VOID))
                .border_b_1()
                .border_color(mono_rgb(palette::BORDER_SUBTLE))
                .flex()
                .items_center()
                .justify_between()
                .gap(px(spacing::SPACE_2))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(spacing::SPACE_2))
                        .min_w_0()
                        .child(
                            div()
                                .font_family(typography::FONT_TABULAR_MONO)
                                .text_size(px(typography::TEXT_SM))
                                .font_weight(FontWeight::BOLD)
                                .text_color(mono_rgb(palette::PURE_WHITE))
                                .child(SharedString::from(format!(
                                    "Thread · {reply_count} {noun}"
                                ))),
                        )
                        .child(
                            div()
                                .font_family(typography::FONT_TABULAR_MONO)
                                .text_size(px(typography::TEXT_2XS))
                                .text_color(mono_rgb(palette::TEXT_MUTED))
                                .overflow_hidden()
                                .child(SharedString::from(root_short)),
                        ),
                )
                .child(
                    mono_ghost_button(
                        "thread-drawer-close-btn",
                        if full_width { "← Room" } else { "Close" },
                    )
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.dispatch(CoreCommand::SelectThread(None));
                        this.composer_input
                            .update(cx, |input, cx| input.focus(window, cx));
                    })),
                ),
        )
        // Virtualized thread timeline
        .child(
            div()
                .flex_1()
                .min_h_0()
                .w_full()
                .bg(mono_rgb(palette::BG_BASE))
                .flex()
                .flex_col()
                .child(list_element),
        )
        // Cohesive unified thread multiline composer shell
        .when(!is_invited && !room_id.is_empty(), |this| {
            if !can_send_in_room {
                return this.child(
                    div()
                        .flex_shrink_0()
                        .px(px(spacing::SPACE_2))
                        .py(px(spacing::SPACE_2))
                        .bg(mono_rgb(palette::BG_BASE))
                        .border_t_1()
                        .border_color(mono_rgb(palette::BORDER_SUBTLE))
                        .child(
                            div()
                                .id("thread-composer-no-send-permission-hint")
                                .w_full()
                                .px(px(spacing::SPACE_2))
                                .py(px(spacing::SPACE_2))
                                .bg(mono_rgb(palette::BG_ELEVATED))
                                .border_1()
                                .border_color(mono_rgb(palette::BORDER_SUBTLE))
                                .font_family(typography::FONT_TABULAR_MONO)
                                .text_size(px(typography::TEXT_XS))
                                .text_color(mono_rgb(palette::TEXT_MUTED))
                                .child(crate::composer_state::COMPOSER_NO_SEND_PERMISSION_MESSAGE),
                        ),
                );
            }
            let shell_border = if thread_focused {
                palette::BORDER_BRIGHT
            } else {
                palette::BORDER_STRONG
            };
            this.child(
                div()
                    .flex_shrink_0()
                    .px(px(spacing::SPACE_2))
                    .py(px(spacing::SPACE_2))
                    .bg(mono_rgb(palette::BG_BASE))
                    .border_t_1()
                    .border_color(mono_rgb(palette::BORDER_SUBTLE))
                    .child(
                        div()
                            .w_full()
                            .px(px(spacing::SPACE_2))
                            .py(px(spacing::SPACE_1))
                            .bg(mono_rgb(palette::BG_ELEVATED))
                            .border_1()
                            .border_color(mono_rgb(shell_border))
                            .flex()
                            .items_end()
                            .gap(px(spacing::SPACE_1))
                            .child(
                                div()
                                    .min_h(px(28.0))
                                    .flex()
                                    .items_center()
                                    .flex_shrink_0()
                                    .gap(px(spacing::SPACE_MICRO))
                                    .child(
                                        mono_composer_action("thread-attach-btn", "+", false)
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.pick_and_send_attachment(
                                                    room_for_attach.clone(),
                                                    Some(root_for_attach.clone()),
                                                    cx,
                                                );
                                            })),
                                    )
                                    .child(
                                        mono_composer_action(
                                            "thread-emoji-btn",
                                            ":",
                                            thread_picker_open,
                                        )
                                        .on_click(
                                            cx.listener(|this, _, window, cx| {
                                                this.toggle_emoji_picker(
                                                    PickerTarget::Thread,
                                                    window,
                                                    cx,
                                                );
                                            }),
                                        ),
                                    )
                                    .child(
                                        div()
                                            .w(px(borders::HAIRLINE_DIVIDER))
                                            .h(px(spacing::SPACE_4))
                                            .mx(px(spacing::SPACE_1))
                                            .bg(mono_rgb(palette::BORDER_SUBTLE)),
                                    ),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .child(shell.thread_composer_input.clone()),
                            )
                            .child(
                                div()
                                    .min_h(px(28.0))
                                    .flex()
                                    .items_center()
                                    .flex_shrink_0()
                                    .child(
                                        mono_cta_button("thread-send-btn", "Send", true).on_click(
                                            cx.listener(move |this, _, _, cx| {
                                                this.send_thread_message(root_for_send.clone(), cx);
                                            }),
                                        ),
                                    ),
                            ),
                    ),
            )
        })
        .when(show_drop_overlay, |drawer| {
            drawer.child(
                div()
                    .absolute()
                    .inset(px(spacing::SPACE_2))
                    .bg(modal_scrim_bg())
                    .border_2()
                    .border_color(mono_rgb(palette::BORDER_BRIGHT))
                    .opacity(0.0)
                    .group_drag_over::<ExternalPaths>("thread-drop-zone", |s| s.opacity(1.0))
                    .flex()
                    .items_center()
                    .justify_center()
                    .font_family(typography::FONT_TABULAR_MONO)
                    .text_size(px(typography::TEXT_XS))
                    .font_weight(FontWeight::BOLD)
                    .text_color(mono_rgb(palette::PURE_WHITE))
                    .child("DROP FILES TO SEND IN THREAD"),
            )
        })
        .when_some(thread_autocomplete_popup, |drawer, popup| {
            drawer.child(
                div()
                    .absolute()
                    .bottom(px(spacing::COMPOSER_MIN_HEIGHT + spacing::SPACE_3))
                    .left(px(spacing::SPACE_2))
                    .right(px(spacing::SPACE_2))
                    .child(popup),
            )
        })
        .when_some(thread_emoji_popover, |drawer, popover| {
            drawer.child(
                div()
                    .absolute()
                    .bottom(px(spacing::COMPOSER_MIN_HEIGHT + spacing::SPACE_3))
                    .left(px(spacing::SPACE_2))
                    .right(px(spacing::SPACE_2))
                    .child(popover),
            )
        })
        .into_any_element()
}
