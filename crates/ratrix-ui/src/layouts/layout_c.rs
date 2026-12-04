//! Layout C — Minimal Zero-Sidebar Command-First (`SPEC.md` §5.4).
//!
//! Structure:
//! `Razor-thin top monospace status bar + command strip + full-width active chat canvas`

use gpui::{div, prelude::*, px, AnyElement, Context, SharedString, Window};
use ratrix_theme::{palette, spacing, typography};

use crate::{
    layouts::shared::{format_room_label, render_room_chat_pane, CallUiVisibility},
    shell::RatrixShell,
    style::{mono_rgb, mono_toggle_button},
};

pub fn render_layout_c(
    shell: &mut RatrixShell,
    window: &Window,
    cx: &mut Context<RatrixShell>,
) -> AnyElement {
    let state = shell.state();
    let space_name = state
        .active_space()
        .map(|s| s.name.as_str())
        .unwrap_or("Spaces");
    let room_label = state
        .active_room()
        .map(format_room_label)
        .unwrap_or_else(|| "# unselected".to_owned());

    let total_unread: u32 = state
        .rooms
        .iter()
        .map(|r| r.unread_count)
        .fold(0, u32::saturating_add);
    let pending_invites = state.rooms.iter().filter(|r| r.is_invited).count();

    let breadcrumb = format!("{space_name} / {room_label}");
    let quick_jump_open = shell.is_quick_jump_open();
    let room_modal_open = shell.is_room_modal_open();
    let rtc = shell.rtc_state();
    let call_active = rtc.connection.is_active();
    let is_voice_room = state
        .active_room()
        .is_some_and(|r| r.kind == ratrix_core::RoomKind::Voice);
    let call_vis = CallUiVisibility::compute(
        state.layout,
        call_active,
        shell.call_stage_expanded,
        &state.active_room_id,
        rtc.active_room_id.as_deref(),
        is_voice_room,
    );
    let stage_expanded = call_vis.call_stage_visible;

    div()
        .flex()
        .flex_col()
        .flex_1()
        .min_h_0()
        .w_full()
        .bg(mono_rgb(palette::BG_BASE))
        // Command-first navigation strip
        .child(
            div()
                .px(px(spacing::SPACE_4))
                .py(px(spacing::SPACE_1))
                .bg(mono_rgb(palette::BG_ELEVATED))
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
                        .gap(px(spacing::SPACE_3))
                        .min_w_0()
                        .child(
                            div()
                                .font_family(typography::FONT_TABULAR_MONO)
                                .text_size(px(typography::TEXT_XS))
                                .text_color(mono_rgb(palette::TEXT_SECONDARY))
                                .overflow_hidden()
                                .child(SharedString::from(breadcrumb)),
                        )
                        .when(total_unread > 0 || pending_invites > 0, |row| {
                            row.child(
                                div()
                                    .flex_shrink_0()
                                    .font_family(typography::FONT_TABULAR_MONO)
                                    .text_size(px(typography::TEXT_2XS))
                                    .text_color(mono_rgb(palette::PURE_WHITE))
                                    .child(SharedString::from(format!(
                                        "{total_unread} unread · {pending_invites} invites"
                                    ))),
                            )
                        }),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(spacing::SPACE_2))
                        .flex_shrink_0()
                        .when(call_active, |row| {
                            row.child(
                                mono_toggle_button(
                                    "layout-c-stage-btn",
                                    if stage_expanded {
                                        "Hide Stage"
                                    } else {
                                        "Call Stage"
                                    },
                                    stage_expanded,
                                )
                                .on_click(cx.listener(
                                    move |this, _, window, cx| {
                                        if stage_expanded {
                                            this.set_call_stage_expanded(false, window, cx);
                                        } else {
                                            this.focus_active_call_stage(window, cx);
                                        }
                                    },
                                )),
                            )
                        })
                        .child(
                            mono_toggle_button("layout-c-add-room-btn", "+ Room", room_modal_open)
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.open_room_modal(window, cx);
                                })),
                        )
                        .child(
                            mono_toggle_button(
                                "layout-c-quick-jump-btn",
                                "Quick Jump Ctrl+K",
                                quick_jump_open,
                            )
                            .on_click(cx.listener(
                                |this, _, window, cx| {
                                    this.toggle_quick_jump(window, cx);
                                },
                            )),
                        ),
                ),
        )
        .child(render_room_chat_pane(shell, false, window, cx))
        .into_any_element()
}
