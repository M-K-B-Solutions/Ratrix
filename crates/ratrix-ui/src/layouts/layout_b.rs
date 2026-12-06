//! Layout B — Voice-First Stage + Collapsible Chat Drawer (`SPEC.md` §5.4).
//!
//! Structure:
//! `[Compact Left Room Rail] | [Dominant Central Call/Screenshare Stage + HUD] | [Collapsible Right Chat Drawer]`

use gpui::{
    div, prelude::*, px, AnyElement, Context, FontWeight, MouseButton, MouseDownEvent,
    SharedString, Window,
};
use ratrix_core::{CoreCommand, RoomKind, SYNTHETIC_DM_SPACE_ID};
use ratrix_theme::{palette, spacing, typography};

use crate::{
    layouts::{
        layout_a::{partition_unjoined_space_previews, render_unjoined_space_room_row},
        shared::{
            format_room_label, render_bottom_user_bar, render_room_chat_pane, CallUiVisibility,
        },
    },
    shell::RatrixShell,
    style::{mono_avatar_tile, mono_rgb, mono_toggle_button},
    timeline_state::derive_monogram_initials,
    views::call_stage::render_call_stage,
};

pub fn render_layout_b(
    shell: &mut RatrixShell,
    window: &Window,
    cx: &mut Context<RatrixShell>,
) -> AnyElement {
    let state = shell.state();
    let rtc = shell.rtc_state();
    let drawer_open = state.right_chat_drawer_open;
    let active_space_id = state.active_space_id.clone();
    let active_room_id = state.active_room_id.clone();
    let active_call_room_id = rtc.active_room_id.clone();
    let call_active = rtc.connection.is_active();

    let render_compact_space = |space: &ratrix_core::SpaceItem| -> AnyElement {
        let is_active = space.id == active_space_id;
        let space_id = space.id.clone();
        mono_toggle_button(
            SharedString::from(format!("layout-b-space-{}", space.id)),
            space.code.clone(),
            is_active,
        )
        .on_click(cx.listener(move |this, _, _, _| {
            this.dispatch(CoreCommand::SelectSpace(space_id.clone()));
        }))
        .into_any_element()
    };

    let dm_space_buttons: Vec<AnyElement> = state
        .spaces
        .iter()
        .filter(|s| s.is_synthetic_dm_bucket)
        .map(render_compact_space)
        .collect();

    let regular_space_buttons: Vec<AnyElement> = state
        .spaces
        .iter()
        .filter(|s| !s.is_synthetic_dm_bucket)
        .map(render_compact_space)
        .collect();

    let has_dm_bucket = !dm_space_buttons.is_empty();
    let has_regular_spaces = !regular_space_buttons.is_empty();

    let compact_rooms: Vec<AnyElement> = state
        .rooms_for_active_space()
        .map(|room| {
            let is_active = room.id == active_room_id;
            let room_id = room.id.clone();
            let room_id_ctx = room.id.clone();
            let is_direct = room.is_direct;
            let is_invited = room.is_invited;
            let label = if room.is_invited {
                format!("+ {}", room.name)
            } else {
                format_room_label(room)
            };
            let label_ctx = label.clone();
            let (bg, fg, meta_fg) = if is_active {
                (palette::BG_HOVER, palette::PURE_WHITE, palette::PURE_WHITE)
            } else {
                (
                    palette::BG_ELEVATED,
                    palette::TEXT_SECONDARY,
                    palette::TEXT_MUTED,
                )
            };

            let is_live_call_room =
                call_active && active_call_room_id.as_deref() == Some(room.id.as_str());
            let right_tag = if is_live_call_room {
                "LIVE".to_owned()
            } else if room.is_invited {
                "INV".to_owned()
            } else if room.unread_count > 0 {
                room.unread_count.to_string()
            } else {
                String::new()
            };

            div()
                .id(SharedString::from(format!("layout-b-room-{}", room.id)))
                .cursor_pointer()
                .pr(px(spacing::SPACE_2))
                .py(px(spacing::SPACE_1))
                .pl(px(if is_active {
                    spacing::SPACE_2 - 2.0
                } else {
                    spacing::SPACE_2
                }))
                .when(is_active, |el| {
                    el.border_l_2()
                        .border_color(mono_rgb(palette::BORDER_BRIGHT))
                })
                .when(!is_active, |el| {
                    el.hover(|s| {
                        s.bg(mono_rgb(palette::BG_HOVER))
                            .text_color(mono_rgb(palette::PURE_WHITE))
                    })
                })
                .flex()
                .items_center()
                .justify_between()
                .gap(px(spacing::SPACE_1))
                .bg(mono_rgb(bg))
                .text_color(mono_rgb(fg))
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.dispatch(CoreCommand::SelectRoom(room_id.clone()));
                    if this.state().right_chat_drawer_open {
                        this.composer_input.read(cx).focus(window);
                    }
                }))
                .when(!is_invited, |el| {
                    el.on_mouse_down(
                        MouseButton::Right,
                        cx.listener(move |this, ev: &MouseDownEvent, _, cx| {
                            cx.stop_propagation();
                            this.open_sidebar_room_context_menu(
                                room_id_ctx.clone(),
                                label_ctx.clone(),
                                is_direct,
                                f32::from(ev.position.x),
                                f32::from(ev.position.y),
                                cx,
                            );
                        }),
                    )
                })
                .child(
                    div()
                        .min_w_0()
                        .flex_1()
                        .flex()
                        .items_center()
                        .gap(px(spacing::SPACE_1))
                        .when(room.is_direct && !room.is_invited, |row| {
                            row.child(mono_avatar_tile(derive_monogram_initials(&room.name), 20.0))
                        })
                        .child(
                            div()
                                .min_w_0()
                                .flex_1()
                                .truncate()
                                .font_family(typography::FONT_TABULAR_MONO)
                                .text_size(px(typography::TEXT_XS))
                                .when(is_active, |el| el.font_weight(FontWeight::BOLD))
                                .child(SharedString::from(label)),
                        ),
                )
                .when(!right_tag.is_empty(), |row| {
                    row.child(
                        div()
                            .flex_shrink_0()
                            .font_family(typography::FONT_TABULAR_MONO)
                            .text_size(px(typography::TEXT_2XS))
                            .text_color(mono_rgb(meta_fg))
                            .child(SharedString::from(right_tag)),
                    )
                })
                .into_any_element()
        })
        .collect();

    let is_dm_view = active_space_id == SYNTHETIC_DM_SPACE_ID
        || state
            .active_space()
            .is_some_and(|s| s.is_synthetic_dm_bucket);
    let (unjoined_text, unjoined_voice) = partition_unjoined_space_previews(
        &active_space_id,
        is_dm_view,
        state.unjoined_rooms_for_space(&active_space_id),
    );
    let compact_unjoined_rooms: Vec<AnyElement> = unjoined_text
        .into_iter()
        .chain(unjoined_voice)
        .map(|preview| {
            render_unjoined_space_room_row(
                preview,
                "layout-b",
                typography::TEXT_XS,
                spacing::SPACE_1,
                cx,
            )
        })
        .collect();

    let is_voice_room = state
        .active_room()
        .is_some_and(|r| r.kind == RoomKind::Voice);
    let call_vis = CallUiVisibility::compute(
        state.layout,
        call_active,
        shell.call_stage_expanded,
        &active_room_id,
        active_call_room_id.as_deref(),
        is_voice_room,
    );
    let bottom_bar = render_bottom_user_bar(shell, "layout-b", call_vis, cx);
    let room_modal_open = shell.is_room_modal_open();

    let right_drawer = if drawer_open {
        Some(
            div()
                .w(px(spacing::CHAT_DRAWER_WIDTH))
                .flex_shrink_0()
                .h_full()
                .border_l_1()
                .border_color(mono_rgb(palette::BORDER_SUBTLE))
                .flex()
                .flex_col()
                .child(render_room_chat_pane(shell, true, window, cx)),
        )
    } else {
        None
    };

    let drawer_toggle_btn = mono_toggle_button("layout-b-toggle-drawer", "Chat", drawer_open)
        .on_click(cx.listener(|this, _, _, _| {
            this.dispatch(CoreCommand::ToggleRightChatDrawer);
        }))
        .into_any_element();

    let call_stage = render_call_stage(shell, Some(drawer_toggle_btn), cx);

    div()
        .flex()
        .flex_row()
        .flex_1()
        .min_h_0()
        .w_full()
        // Left compact room rail
        .child(
            div()
                .w(px(spacing::COMPACT_RAIL_WIDTH))
                .flex_shrink_0()
                .h_full()
                .bg(mono_rgb(palette::BG_ELEVATED))
                .border_r_1()
                .border_color(mono_rgb(palette::BORDER_SUBTLE))
                .flex()
                .flex_col()
                .child(
                    div()
                        .h(px(spacing::ROOM_HEADER_HEIGHT))
                        .px(px(spacing::SPACE_2))
                        .border_b_1()
                        .border_color(mono_rgb(palette::BORDER_SUBTLE))
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(px(spacing::SPACE_1))
                        .child(
                            div()
                                .id("layout-b-spaces-strip")
                                .flex_1()
                                .min_w_0()
                                .overflow_x_scroll()
                                .flex()
                                .items_center()
                                .gap(px(spacing::SPACE_1))
                                .children(dm_space_buttons)
                                .when(has_dm_bucket && has_regular_spaces, |strip| {
                                    strip.child(
                                        div()
                                            .w(px(1.0))
                                            .h(px(16.0))
                                            .mx(px(spacing::SPACE_MICRO))
                                            .bg(mono_rgb(palette::BORDER_SUBTLE)),
                                    )
                                })
                                .children(regular_space_buttons),
                        )
                        .child(
                            mono_toggle_button("layout-b-add-room-btn", "+", room_modal_open)
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.open_room_modal(window, cx);
                                })),
                        ),
                )
                .child(
                    div()
                        .id("layout-b-compact-rooms")
                        .flex_1()
                        .min_h_0()
                        .overflow_y_scroll()
                        .py(px(spacing::SPACE_2))
                        .flex()
                        .flex_col()
                        .gap(px(spacing::SPACE_MICRO))
                        .children(compact_rooms)
                        .children(compact_unjoined_rooms),
                )
                .child(bottom_bar),
        )
        // Dominant central Call Stage + Telemetry HUD + Encoder Rack + Control Strip
        .child(call_stage)
        .children(right_drawer)
        .into_any_element()
}
