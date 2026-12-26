//! Layout C — Minimal Zero-Sidebar Command-First (`SPEC.md` §5.4).
//!
//! Structure:
//! `Razor-thin top monospace status bar + command strip + optional pending invites strip + full-width active chat canvas`

use gpui::{div, prelude::*, px, AnyElement, Context, FontWeight, SharedString, Window};
use ratrix_core::{state::current_unix_ms, AppState, CoreCommand, PendingInvite};
use ratrix_theme::{palette, semantic, spacing, typography};

use crate::{
    layouts::{
        layout_a::should_show_customize_space_button,
        shared::{
            format_room_label, render_room_chat_pane, should_show_pending_invites, CallUiVisibility,
        },
    },
    rtc_bridge::UiRtcState,
    shell::RatrixShell,
    style::{mono_cta_button, mono_ghost_button, mono_rgb, mono_toggle_button, semantic_rgb},
    views::call_stage::{collect_room_call_participants, effective_room_call_count},
};

/// Descriptor for a compact active-call chip rendered in Layout C's top command strip.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LayoutCLiveCallChip {
    pub room_id: String,
    pub label: String,
    pub count: usize,
    pub is_local_call: bool,
}

/// Collects up to 3 active-call chips across all joined rooms (merging MatrixRTC signaling and
/// live `rtc` state) for Layout C's command-first navigation strip.
pub fn collect_layout_c_live_call_chips(
    state: &AppState,
    rtc: &UiRtcState,
    now_ms: u64,
) -> Vec<LayoutCLiveCallChip> {
    let call_active = rtc.connection.is_active();
    state
        .rooms
        .iter()
        .filter(|r| !r.is_invited)
        .filter_map(|r| {
            let participants = collect_room_call_participants(&r.id, state, rtc, false, now_ms);
            let count = effective_room_call_count(&r.id, state, rtc, now_ms);
            if count == 0 {
                return None;
            }
            let is_local_call = call_active && rtc.active_room_id.as_deref() == Some(r.id.as_str());
            let names_preview = if participants.is_empty() {
                String::new()
            } else {
                let shown: Vec<&str> = participants
                    .iter()
                    .take(2)
                    .map(|p| p.display_name.as_str())
                    .collect();
                let rem = count.saturating_sub(shown.len());
                if rem > 0 {
                    format!(" · {} +{rem}", shown.join(", "))
                } else {
                    format!(" · {}", shown.join(", "))
                }
            };
            let label = if r.id == state.active_room_id {
                format!("● {count}{names_preview}")
            } else {
                format!("● {} ({count}){names_preview}", r.name)
            };
            Some(LayoutCLiveCallChip {
                room_id: r.id.clone(),
                label,
                count,
                is_local_call,
            })
        })
        .take(3)
        .collect()
}

fn render_layout_c_pending_invite_chip(
    invite: &PendingInvite,
    cx: &mut Context<RatrixShell>,
) -> AnyElement {
    let room_id_accept = invite.room_id.clone();
    let room_id_decline = invite.room_id.clone();
    let kind_tag = invite.kind_tag();
    let inviter_label = invite.inviter_label();

    div()
        .id(SharedString::from(format!(
            "layout-c-pending-inv-{}",
            invite.room_id
        )))
        .px(px(spacing::SPACE_2))
        .py(px(spacing::SPACE_MICRO))
        .bg(mono_rgb(palette::BG_BASE))
        .border_1()
        .border_color(mono_rgb(if invite.is_direct {
            palette::BORDER_BRIGHT
        } else {
            palette::BORDER_STRONG
        }))
        .flex()
        .items_center()
        .gap(px(spacing::SPACE_2))
        .child(
            div()
                .font_family(typography::FONT_TABULAR_MONO)
                .text_size(px(typography::TEXT_2XS))
                .font_weight(FontWeight::BOLD)
                .text_color(mono_rgb(palette::TEXT_SECONDARY))
                .child(kind_tag),
        )
        .child(
            div()
                .font_family(typography::FONT_TABULAR_MONO)
                .text_size(px(typography::TEXT_XS))
                .font_weight(FontWeight::BOLD)
                .text_color(mono_rgb(palette::PURE_WHITE))
                .child(SharedString::from(invite.name.clone())),
        )
        .when_some(inviter_label, |row, inviter| {
            row.child(
                div()
                    .font_family(typography::FONT_TABULAR_MONO)
                    .text_size(px(typography::TEXT_2XS))
                    .text_color(mono_rgb(palette::TEXT_MUTED))
                    .child(SharedString::from(format!("from {inviter}"))),
            )
        })
        .child(
            mono_cta_button(
                SharedString::from(format!("layout-c-pending-accept-{}", invite.room_id)),
                "[ACCEPT]",
                true,
            )
            .px(px(6.0))
            .py(px(1.0))
            .on_click(cx.listener(move |this, _, _, _| {
                this.dispatch(CoreCommand::AcceptInvite {
                    room_id: room_id_accept.clone(),
                });
            })),
        )
        .child(
            mono_ghost_button(
                SharedString::from(format!("layout-c-pending-decline-{}", invite.room_id)),
                "[DECLINE]",
            )
            .px(px(6.0))
            .py(px(1.0))
            .on_click(cx.listener(move |this, _, _, _| {
                this.dispatch(CoreCommand::DeclineInvite {
                    room_id: room_id_decline.clone(),
                });
            })),
        )
        .into_any_element()
}

pub fn render_layout_c(
    shell: &mut RatrixShell,
    window: &Window,
    cx: &mut Context<RatrixShell>,
) -> AnyElement {
    let state = shell.state();
    let active_space_id = state.active_space_id.clone();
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
        .filter(|r| {
            r.is_invited
                || state.room_notification_mode_for(&r.id)
                    != ratrix_core::RoomNotificationMode::Muted
        })
        .map(|r| r.unread_count)
        .fold(0, u32::saturating_add);
    let pending_invites_count = state.pending_invites.len();
    let has_pending_invites = should_show_pending_invites(&state.pending_invites);

    let breadcrumb = format!("{space_name} / {room_label}");
    let dm_modal_open = shell.is_dm_modal_open();
    let room_modal_open = shell.is_room_modal_open();
    let create_space_modal_open = shell.is_create_space_modal_open();
    let quick_jump_open = shell.is_quick_jump_open();
    let space_header_active = shell.is_space_header_actions_menu_open(&active_space_id)
        || shell.is_space_settings_modal_open();
    let show_customize_space =
        should_show_customize_space_button(&active_space_id, state.active_space());
    let space_id_for_menu = active_space_id.clone();
    let space_name_for_menu = space_name.to_owned();

    let rtc = shell.rtc_state();
    let call_active = rtc.connection.is_active();
    let is_voice_room = state
        .active_room()
        .is_some_and(|r| r.kind == ratrix_core::RoomKind::Voice);
    let call_vis = CallUiVisibility::compute_with_media(
        state.layout,
        call_active,
        shell.call_stage_override,
        shell.has_active_call_video(),
        &state.active_room_id,
        rtc.active_room_id.as_deref(),
        is_voice_room,
    );
    let stage_expanded = call_vis.call_stage_visible;
    let now_ms = current_unix_ms();
    let live_call_chips = collect_layout_c_live_call_chips(state, rtc, now_ms);

    let pending_invite_chips: Vec<AnyElement> = if has_pending_invites {
        state
            .pending_invites
            .iter()
            .map(|invite| render_layout_c_pending_invite_chip(invite, cx))
            .collect()
    } else {
        Vec::new()
    };

    div()
        .flex()
        .flex_col()
        .flex_1()
        .min_w_0()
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
                                .min_w_0()
                                .truncate()
                                .font_family(typography::FONT_TABULAR_MONO)
                                .text_size(px(typography::TEXT_XS))
                                .text_color(mono_rgb(palette::TEXT_SECONDARY))
                                .child(SharedString::from(breadcrumb)),
                        )
                        .when(!live_call_chips.is_empty(), |row| {
                            row.children(live_call_chips.into_iter().map(|chip| {
                                let rid = chip.room_id.clone();
                                let rid_join = chip.room_id.clone();
                                let chip_id =
                                    SharedString::from(format!("layout-c-live-{}", chip.room_id));
                                let show_quick_join = !call_active && !chip.is_local_call;
                                div()
                                    .flex_shrink_0()
                                    .flex()
                                    .items_center()
                                    .gap(px(spacing::SPACE_MICRO))
                                    .child(
                                        div()
                                            .id(chip_id)
                                            .cursor_pointer()
                                            .px(px(spacing::SPACE_2))
                                            .py(px(1.0))
                                            .bg(semantic_rgb(semantic::OK_BG))
                                            .border_1()
                                            .border_color(semantic_rgb(semantic::OK_BORDER))
                                            .text_color(semantic_rgb(semantic::OK_FG))
                                            .hover(|s| {
                                                s.bg(semantic_rgb(semantic::OK_BG_HOVER))
                                                    .border_color(semantic_rgb(semantic::OK_FG))
                                            })
                                            .on_click(cx.listener(move |this, _, _, _| {
                                                this.dispatch(CoreCommand::SelectRoom(rid.clone()));
                                            }))
                                            .child(
                                                div()
                                                    .font_family(typography::FONT_TABULAR_MONO)
                                                    .text_size(px(typography::TEXT_2XS))
                                                    .font_weight(FontWeight::BOLD)
                                                    .whitespace_nowrap()
                                                    .child(SharedString::from(chip.label)),
                                            ),
                                    )
                                    .when(show_quick_join, |wrap| {
                                        wrap.child(
                                            div()
                                                .id(SharedString::from(format!(
                                                    "layout-c-live-join-{}",
                                                    chip.room_id
                                                )))
                                                .cursor_pointer()
                                                .px(px(spacing::SPACE_1))
                                                .py(px(1.0))
                                                .bg(mono_rgb(palette::PURE_WHITE))
                                                .text_color(mono_rgb(palette::INVERT_FG))
                                                .font_family(typography::FONT_TABULAR_MONO)
                                                .text_size(px(typography::TEXT_2XS))
                                                .font_weight(FontWeight::BOLD)
                                                .whitespace_nowrap()
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    cx.stop_propagation();
                                                    this.join_call_in_room(rid_join.clone());
                                                }))
                                                .child("[JOIN]"),
                                        )
                                    })
                            }))
                        })
                        .when(total_unread > 0 || pending_invites_count > 0, |row| {
                            row.child(
                                div()
                                    .flex_shrink_0()
                                    .font_family(typography::FONT_TABULAR_MONO)
                                    .text_size(px(typography::TEXT_2XS))
                                    .text_color(mono_rgb(palette::PURE_WHITE))
                                    .child(SharedString::from(format!(
                                        "{total_unread} unread · {pending_invites_count} invites"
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
                            mono_toggle_button(
                                "layout-c-quick-switcher-btn",
                                "[JUMP · ^K]",
                                quick_jump_open,
                            )
                            .on_click(cx.listener(
                                |this, _, window, cx| {
                                    this.toggle_quick_jump(window, cx);
                                },
                            )),
                        )
                        .child(
                            mono_toggle_button("layout-c-add-dm-btn", "[+ DM]", dm_modal_open)
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.open_dm_modal(window, cx);
                                })),
                        )
                        .child(
                            mono_toggle_button(
                                "layout-c-add-room-btn",
                                "[+ ROOM]",
                                room_modal_open,
                            )
                            .on_click(cx.listener(
                                |this, _, window, cx| {
                                    this.open_room_modal(window, cx);
                                },
                            )),
                        )
                        .child(
                            mono_toggle_button(
                                "layout-c-add-space-btn",
                                "[+ SPACE]",
                                create_space_modal_open,
                            )
                            .on_click(cx.listener(
                                |this, _, window, cx| {
                                    this.open_create_space_modal(window, cx);
                                },
                            )),
                        )
                        .when(show_customize_space, |row| {
                            row.child(
                                mono_toggle_button(
                                    "layout-c-customize-space-btn",
                                    "[* SPACE]",
                                    space_header_active,
                                )
                                .on_mouse_down(
                                    gpui::MouseButton::Left,
                                    cx.listener(move |this, ev: &gpui::MouseDownEvent, _, cx| {
                                        cx.stop_propagation();
                                        this.toggle_space_header_actions_menu(
                                            space_id_for_menu.clone(),
                                            space_name_for_menu.clone(),
                                            f32::from(ev.position.x),
                                            f32::from(ev.position.y),
                                            cx,
                                        );
                                    }),
                                ),
                            )
                        }),
                ),
        )
        .when(has_pending_invites, |col| {
            col.child(
                div()
                    .id("layout-c-pending-invites-strip")
                    .px(px(spacing::SPACE_4))
                    .py(px(spacing::SPACE_1))
                    .bg(mono_rgb(palette::BG_ELEVATED))
                    .border_b_1()
                    .border_color(mono_rgb(palette::BORDER_SUBTLE))
                    .flex()
                    .items_center()
                    .flex_wrap()
                    .gap(px(spacing::SPACE_2))
                    .child(
                        div()
                            .flex_shrink_0()
                            .font_family(typography::FONT_TABULAR_MONO)
                            .text_size(px(typography::TEXT_2XS))
                            .font_weight(FontWeight::BOLD)
                            .text_color(mono_rgb(palette::PURE_WHITE))
                            .child(SharedString::from(format!(
                                "PENDING INVITES [{pending_invites_count}]"
                            ))),
                    )
                    .children(pending_invite_chips),
            )
        })
        .child(render_room_chat_pane(shell, false, window, cx))
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use ratrix_core::{PendingInvite, SpaceItem, SYNTHETIC_DM_SPACE_ID};

    use super::{should_show_customize_space_button, should_show_pending_invites};

    #[test]
    fn layout_c_customize_space_and_pending_invites_parity() {
        let real_space = SpaceItem {
            id: "!space:matrix.org".to_owned(),
            name: "Engineering".to_owned(),
            code: "ENG".to_owned(),
            is_synthetic_dm_bucket: false,
            child_room_ids: Vec::new(),
        };
        let dm_bucket = SpaceItem {
            id: SYNTHETIC_DM_SPACE_ID.to_owned(),
            name: "Direct Messages".to_owned(),
            code: "DM".to_owned(),
            is_synthetic_dm_bucket: true,
            child_room_ids: Vec::new(),
        };

        assert!(should_show_customize_space_button(
            &real_space.id,
            Some(&real_space)
        ));
        assert!(!should_show_customize_space_button(
            SYNTHETIC_DM_SPACE_ID,
            Some(&dm_bucket)
        ));

        assert!(!should_show_pending_invites(&[]));
        let invite = PendingInvite {
            room_id: "!inv:matrix.org".to_owned(),
            name: "Alice".to_owned(),
            inviter: Some("@alice:matrix.org".to_owned()),
            inviter_display_name: Some("Alice".to_owned()),
            is_direct: true,
            is_space: false,
        };
        assert!(should_show_pending_invites(&[invite]));
    }
}
