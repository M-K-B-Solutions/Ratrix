//! Floating popovers and context menus: room/space header actions, voice details, and sidebar room menu.

use gpui::{
    div, prelude::*, px, AnyElement, Context, FontWeight, MouseButton, SharedString, Window,
};
use ratrix_core::{CoreCommand, RoomNotificationMode, SelectableUserStatus};
use ratrix_theme::{palette, semantic, spacing, typography};

use crate::{
    modals::space_settings_modal::{can_quick_create_channel, SpaceSettingsTab},
    rtc_bridge::UiVideoCodec,
    shell::RatrixShell,
    style::{
        call_connection_semantic_hue, classify_call_quality, mono_cta_button, mono_ghost_button,
        mono_hairline_h, mono_rgb, render_status_square, semantic_rgb, tactile_hard_shadow,
    },
    timeline_state::derive_monogram_initials,
    views::{
        account_settings::format_room_notification_mode_short,
        call_stage::clamp_context_menu_position,
    },
};

use super::*;

const ROOM_HEADER_ACTIONS_POPOVER_WIDTH: f32 = 228.0;
const ROOM_HEADER_ACTIONS_POPOVER_HEIGHT: f32 = 176.0;

/// Renders the root-level `[...]` Room Actions popover anchored to the active room header.
pub fn render_room_header_actions_popover(
    shell: &RatrixShell,
    window: &Window,
    cx: &mut Context<RatrixShell>,
) -> Option<AnyElement> {
    let menu = shell.room_header_actions_menu.as_ref()?;
    let (raw_x, raw_y) = menu.anchor_pos;
    let viewport = window.viewport_size();
    let (x, y) = clamp_context_menu_position(
        raw_x - ROOM_HEADER_ACTIONS_POPOVER_WIDTH + 24.0,
        raw_y + 18.0,
        ROOM_HEADER_ACTIONS_POPOVER_WIDTH,
        ROOM_HEADER_ACTIONS_POPOVER_HEIGHT,
        f32::from(viewport.width),
        f32::from(viewport.height),
    );
    let target_room_id = menu.room_id.clone();
    let can_open_room_settings = !target_room_id.trim().is_empty()
        && !shell.state().active_room_id.trim().is_empty()
        && shell
            .state()
            .rooms
            .iter()
            .any(|r| r.id == target_room_id && !r.is_invited);
    let room_label = menu.room_label.clone();
    let is_direct = menu.is_direct;
    let confirm_leave = menu.confirm_leave;
    let leave_label = if is_direct {
        "[LEAVE DM]"
    } else {
        "[LEAVE ROOM]"
    };
    let confirm_prompt = if is_direct {
        "Leave this direct message?"
    } else {
        "Leave this room?"
    };

    Some(
        div()
            .id("room-header-actions-backdrop")
            .occlude()
            .absolute()
            .inset_0()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    this.close_room_header_actions_menu(cx);
                }),
            )
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(|this, _, _, cx| {
                    this.close_room_header_actions_menu(cx);
                }),
            )
            .child(
                div()
                    .id("room-header-actions-popover")
                    .absolute()
                    .left(px(x))
                    .top(px(y))
                    .w(px(ROOM_HEADER_ACTIONS_POPOVER_WIDTH))
                    .bg(mono_rgb(palette::BG_ELEVATED))
                    .border_1()
                    .border_color(mono_rgb(palette::BORDER_BRIGHT))
                    .p(px(spacing::SPACE_1))
                    .flex()
                    .flex_col()
                    .gap(px(spacing::SPACE_1))
                    .on_mouse_down(MouseButton::Left, |_, _, cx| {
                        cx.stop_propagation();
                    })
                    .on_mouse_down(MouseButton::Right, |_, _, cx| {
                        cx.stop_propagation();
                    })
                    .child(
                        div()
                            .px(px(spacing::SPACE_2))
                            .py(px(spacing::SPACE_MICRO))
                            .border_b_1()
                            .border_color(mono_rgb(palette::BORDER_SUBTLE))
                            .truncate()
                            .font_family(typography::FONT_TABULAR_MONO)
                            .text_size(px(typography::TEXT_2XS))
                            .font_weight(FontWeight::BOLD)
                            .text_color(mono_rgb(palette::TEXT_MUTED))
                            .child(SharedString::from(room_label)),
                    )
                    .when(can_open_room_settings && !confirm_leave, |panel| {
                        let room_id_for_read = target_room_id.clone();
                        let room_id_for_settings = target_room_id.clone();
                        panel
                            .child(
                                div()
                                    .id("room-header-actions-mark-read-btn")
                                    .cursor_pointer()
                                    .w_full()
                                    .px(px(spacing::SPACE_2))
                                    .py(px(spacing::SPACE_1))
                                    .bg(mono_rgb(palette::BG_ELEVATED))
                                    .text_color(mono_rgb(palette::TEXT_PRIMARY))
                                    .hover(|s| {
                                        s.bg(mono_rgb(palette::BG_HOVER))
                                            .text_color(mono_rgb(palette::PURE_WHITE))
                                    })
                                    .active(|s| s.bg(mono_rgb(palette::BG_BASE)))
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.mark_room_as_read(room_id_for_read.clone(), None, cx);
                                        this.close_room_header_actions_menu(cx);
                                    }))
                                    .child(
                                        div()
                                            .font_family(typography::FONT_TABULAR_MONO)
                                            .text_size(px(typography::TEXT_XS))
                                            .font_weight(FontWeight::BOLD)
                                            .child("[MARK AS READ]"),
                                    ),
                            )
                            .child(
                                div()
                                    .id("room-header-actions-settings-btn")
                                    .cursor_pointer()
                                    .w_full()
                                    .px(px(spacing::SPACE_2))
                                    .py(px(spacing::SPACE_1))
                                    .bg(mono_rgb(palette::BG_ELEVATED))
                                    .text_color(mono_rgb(palette::TEXT_PRIMARY))
                                    .hover(|s| {
                                        s.bg(mono_rgb(palette::BG_HOVER))
                                            .text_color(mono_rgb(palette::PURE_WHITE))
                                    })
                                    .active(|s| s.bg(mono_rgb(palette::BG_BASE)))
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.open_room_settings_modal(
                                            room_id_for_settings.clone(),
                                            window,
                                            cx,
                                        );
                                    }))
                                    .child(
                                        div()
                                            .font_family(typography::FONT_TABULAR_MONO)
                                            .text_size(px(typography::TEXT_XS))
                                            .font_weight(FontWeight::BOLD)
                                            .child("[ROOM SETTINGS]"),
                                    ),
                            )
                    })
                    .when(!confirm_leave, |panel| {
                        panel.child(
                            div()
                                .id("room-header-actions-leave-btn")
                                .cursor_pointer()
                                .w_full()
                                .px(px(spacing::SPACE_2))
                                .py(px(spacing::SPACE_1))
                                .bg(mono_rgb(palette::BG_ELEVATED))
                                .text_color(mono_rgb(palette::TEXT_PRIMARY))
                                .hover(|s| {
                                    s.bg(mono_rgb(palette::BG_HOVER))
                                        .text_color(mono_rgb(palette::PURE_WHITE))
                                })
                                .active(|s| s.bg(mono_rgb(palette::BG_BASE)))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.request_room_header_actions_leave(cx);
                                }))
                                .child(
                                    div()
                                        .font_family(typography::FONT_TABULAR_MONO)
                                        .text_size(px(typography::TEXT_XS))
                                        .font_weight(FontWeight::BOLD)
                                        .child(leave_label),
                                ),
                        )
                    })
                    .when(confirm_leave, |panel| {
                        panel.child(
                            div()
                                .px(px(spacing::SPACE_2))
                                .py(px(spacing::SPACE_1))
                                .bg(mono_rgb(palette::BG_BASE))
                                .border_l_2()
                                .border_color(mono_rgb(palette::BORDER_BRIGHT))
                                .flex()
                                .flex_col()
                                .gap(px(spacing::SPACE_2))
                                .child(
                                    div()
                                        .font_family(typography::FONT_TABULAR_MONO)
                                        .text_size(px(typography::TEXT_2XS))
                                        .text_color(mono_rgb(palette::PURE_WHITE))
                                        .child(confirm_prompt),
                                )
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .justify_end()
                                        .gap(px(spacing::SPACE_1))
                                        .child(
                                            mono_cta_button(
                                                "room-header-actions-confirm-leave-btn",
                                                "[CONFIRM LEAVE]",
                                                true,
                                            )
                                            .shadow(Vec::new())
                                            .px(px(6.0))
                                            .py(px(2.0))
                                            .on_click(
                                                cx.listener(|this, _, _, cx| {
                                                    this.confirm_room_header_actions_leave(cx);
                                                }),
                                            ),
                                        )
                                        .child(
                                            mono_ghost_button(
                                                "room-header-actions-cancel-leave-btn",
                                                "[CANCEL]",
                                            )
                                            .px(px(6.0))
                                            .py(px(2.0))
                                            .on_click(
                                                cx.listener(|this, _, _, cx| {
                                                    this.cancel_room_header_actions_leave(cx);
                                                }),
                                            ),
                                        ),
                                ),
                        )
                    }),
            )
            .into_any_element(),
    )
}

const SPACE_HEADER_ACTIONS_POPOVER_WIDTH: f32 = 228.0;
const SPACE_HEADER_ACTIONS_POPOVER_HEIGHT: f32 = 188.0;

/// Renders the root-level `[*]` Space Actions popover anchored to the active Space header.
pub fn render_space_header_actions_popover(
    shell: &RatrixShell,
    window: &Window,
    cx: &mut Context<RatrixShell>,
) -> Option<AnyElement> {
    let menu = shell.space_header_actions_menu.as_ref()?;
    let (raw_x, raw_y) = menu.anchor_pos;
    let viewport = window.viewport_size();
    let (x, y) = clamp_context_menu_position(
        raw_x - SPACE_HEADER_ACTIONS_POPOVER_WIDTH + 24.0,
        raw_y + 18.0,
        SPACE_HEADER_ACTIONS_POPOVER_WIDTH,
        SPACE_HEADER_ACTIONS_POPOVER_HEIGHT,
        f32::from(viewport.width),
        f32::from(viewport.height),
    );
    let target_space_id = menu.space_id.clone();
    let space_name = menu.space_name.clone();
    let can_create_channel =
        can_quick_create_channel(shell.state().space_settings_for(&target_space_id));
    let can_invite_people = crate::modals::space_invite_modal::can_invite_to_space(
        shell.state().room_members_for(&target_space_id),
    );
    let space_id_for_settings = target_space_id.clone();
    let space_id_for_members = target_space_id.clone();
    let space_id_for_invite = target_space_id.clone();
    let space_id_for_create = target_space_id;

    Some(
        div()
            .id("space-header-actions-backdrop")
            .occlude()
            .absolute()
            .inset_0()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    this.close_space_header_actions_menu(cx);
                }),
            )
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(|this, _, _, cx| {
                    this.close_space_header_actions_menu(cx);
                }),
            )
            .child(
                div()
                    .id("space-header-actions-popover")
                    .absolute()
                    .left(px(x))
                    .top(px(y))
                    .w(px(SPACE_HEADER_ACTIONS_POPOVER_WIDTH))
                    .bg(mono_rgb(palette::BG_ELEVATED))
                    .border_1()
                    .border_color(mono_rgb(palette::BORDER_BRIGHT))
                    .p(px(spacing::SPACE_1))
                    .flex()
                    .flex_col()
                    .gap(px(spacing::SPACE_1))
                    .on_mouse_down(MouseButton::Left, |_, _, cx| {
                        cx.stop_propagation();
                    })
                    .on_mouse_down(MouseButton::Right, |_, _, cx| {
                        cx.stop_propagation();
                    })
                    .child(
                        div()
                            .px(px(spacing::SPACE_2))
                            .py(px(spacing::SPACE_MICRO))
                            .border_b_1()
                            .border_color(mono_rgb(palette::BORDER_SUBTLE))
                            .truncate()
                            .font_family(typography::FONT_TABULAR_MONO)
                            .text_size(px(typography::TEXT_2XS))
                            .font_weight(FontWeight::BOLD)
                            .text_color(mono_rgb(palette::TEXT_MUTED))
                            .child(SharedString::from(space_name)),
                    )
                    .child(
                        div()
                            .id("space-header-actions-settings-btn")
                            .cursor_pointer()
                            .w_full()
                            .px(px(spacing::SPACE_2))
                            .py(px(spacing::SPACE_1))
                            .bg(mono_rgb(palette::BG_ELEVATED))
                            .text_color(mono_rgb(palette::TEXT_PRIMARY))
                            .hover(|s| {
                                s.bg(mono_rgb(palette::BG_HOVER))
                                    .text_color(mono_rgb(palette::PURE_WHITE))
                            })
                            .active(|s| s.bg(mono_rgb(palette::BG_BASE)))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.open_space_settings_modal(
                                    space_id_for_settings.clone(),
                                    SpaceSettingsTab::Profile,
                                    false,
                                    window,
                                    cx,
                                );
                            }))
                            .child(
                                div()
                                    .font_family(typography::FONT_TABULAR_MONO)
                                    .text_size(px(typography::TEXT_XS))
                                    .font_weight(FontWeight::BOLD)
                                    .child("[SPACE SETTINGS]"),
                            ),
                    )
                    .child(
                        div()
                            .id("space-header-actions-members-btn")
                            .cursor_pointer()
                            .w_full()
                            .px(px(spacing::SPACE_2))
                            .py(px(spacing::SPACE_1))
                            .bg(mono_rgb(palette::BG_ELEVATED))
                            .text_color(mono_rgb(palette::TEXT_PRIMARY))
                            .hover(|s| {
                                s.bg(mono_rgb(palette::BG_HOVER))
                                    .text_color(mono_rgb(palette::PURE_WHITE))
                            })
                            .active(|s| s.bg(mono_rgb(palette::BG_BASE)))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.open_space_settings_modal(
                                    space_id_for_members.clone(),
                                    SpaceSettingsTab::Members,
                                    false,
                                    window,
                                    cx,
                                );
                            }))
                            .child(
                                div()
                                    .font_family(typography::FONT_TABULAR_MONO)
                                    .text_size(px(typography::TEXT_XS))
                                    .font_weight(FontWeight::BOLD)
                                    .child("[MEMBERS & ROLES]"),
                            ),
                    )
                    .when(can_invite_people, |panel| {
                        panel.child(
                            div()
                                .id("space-header-actions-invite-btn")
                                .cursor_pointer()
                                .w_full()
                                .px(px(spacing::SPACE_2))
                                .py(px(spacing::SPACE_1))
                                .bg(mono_rgb(palette::BG_ELEVATED))
                                .text_color(mono_rgb(palette::TEXT_PRIMARY))
                                .hover(|s| {
                                    s.bg(mono_rgb(palette::BG_HOVER))
                                        .text_color(mono_rgb(palette::PURE_WHITE))
                                })
                                .active(|s| s.bg(mono_rgb(palette::BG_BASE)))
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.open_space_invite_modal(
                                        space_id_for_invite.clone(),
                                        window,
                                        cx,
                                    );
                                }))
                                .child(
                                    div()
                                        .font_family(typography::FONT_TABULAR_MONO)
                                        .text_size(px(typography::TEXT_XS))
                                        .font_weight(FontWeight::BOLD)
                                        .child("[INVITE PEOPLE]"),
                                ),
                        )
                    })
                    .when(!can_invite_people, |panel| {
                        panel.child(
                            div()
                                .id("space-header-actions-invite-disabled")
                                .w_full()
                                .px(px(spacing::SPACE_2))
                                .py(px(spacing::SPACE_1))
                                .bg(mono_rgb(palette::BG_ELEVATED))
                                .text_color(mono_rgb(palette::TEXT_MUTED))
                                .font_family(typography::FONT_TABULAR_MONO)
                                .text_size(px(typography::TEXT_XS))
                                .font_weight(FontWeight::BOLD)
                                .child("[INVITE PEOPLE] (RO)"),
                        )
                    })
                    .when(can_create_channel, |panel| {
                        panel.child(
                            div()
                                .id("space-header-actions-create-channel-btn")
                                .cursor_pointer()
                                .w_full()
                                .px(px(spacing::SPACE_2))
                                .py(px(spacing::SPACE_1))
                                .bg(mono_rgb(palette::BG_ELEVATED))
                                .text_color(mono_rgb(palette::TEXT_PRIMARY))
                                .hover(|s| {
                                    s.bg(mono_rgb(palette::BG_HOVER))
                                        .text_color(mono_rgb(palette::PURE_WHITE))
                                })
                                .active(|s| s.bg(mono_rgb(palette::BG_BASE)))
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.open_space_settings_modal(
                                        space_id_for_create.clone(),
                                        SpaceSettingsTab::Channels,
                                        true,
                                        window,
                                        cx,
                                    );
                                }))
                                .child(
                                    div()
                                        .font_family(typography::FONT_TABULAR_MONO)
                                        .text_size(px(typography::TEXT_XS))
                                        .font_weight(FontWeight::BOLD)
                                        .child("[+ CREATE CHANNEL]"),
                                ),
                        )
                    })
                    .when(!can_create_channel, |panel| {
                        panel.child(
                            div()
                                .id("space-header-actions-create-channel-disabled")
                                .w_full()
                                .px(px(spacing::SPACE_2))
                                .py(px(spacing::SPACE_1))
                                .bg(mono_rgb(palette::BG_ELEVATED))
                                .text_color(mono_rgb(palette::TEXT_MUTED))
                                .font_family(typography::FONT_TABULAR_MONO)
                                .text_size(px(typography::TEXT_XS))
                                .font_weight(FontWeight::BOLD)
                                .child("[+ CREATE CHANNEL] (RO)"),
                        )
                    }),
            )
            .into_any_element(),
    )
}

const VOICE_DETAILS_POPOVER_WIDTH: f32 = 280.0;
const VOICE_DETAILS_POPOVER_HEIGHT: f32 = 256.0;

/// Renders the compact monochrome Connection Details popover anchored above the
/// `VOICE CONNECTED` dock when the user clicks the RTT/ping badge.
pub fn render_voice_details_popover(
    shell: &RatrixShell,
    window: &Window,
    cx: &mut Context<RatrixShell>,
) -> Option<AnyElement> {
    let popover = shell.voice_details_popover.as_ref()?;
    let rtc = shell.rtc_state();
    if !rtc.connection.is_active() {
        return None;
    }

    let (raw_x, raw_y) = popover.anchor_pos;
    let viewport = window.viewport_size();
    let (x, y) = clamp_context_menu_position(
        raw_x - 160.0,
        raw_y - VOICE_DETAILS_POPOVER_HEIGHT - 12.0,
        VOICE_DETAILS_POPOVER_WIDTH,
        VOICE_DETAILS_POPOVER_HEIGHT,
        f32::from(viewport.width),
        f32::from(viewport.height),
    );

    let call_room_label =
        resolve_call_room_display_name(shell.state(), rtc.active_room_id.as_deref());
    let e2ee_tag = rtc.telemetry.e2ee_status.tag();
    let state_tag = rtc.connection.tag();
    let audio_label = if rtc.telemetry.audio_codec.trim().is_empty()
        || rtc.telemetry.audio_codec.eq_ignore_ascii_case("opus")
    {
        "Opus 48kHz".to_owned()
    } else {
        rtc.telemetry.audio_codec.clone()
    };
    let rtt_label = rtc
        .telemetry
        .rtt_ms
        .map_or_else(|| "-- ms".to_owned(), |ms| format!("{ms} ms"));
    let loss_label = format!("{:.1}%", rtc.telemetry.packet_loss_pct.clamp(0.0, 100.0));
    let video_codec_label = rtc
        .telemetry
        .video_codec
        .map(UiVideoCodec::label)
        .unwrap_or("---");
    let res_label = rtc
        .telemetry
        .resolution
        .map_or_else(|| "---".to_owned(), |(w, h)| format!("{w}x{h}"));
    let fps_label = if rtc.telemetry.fps > 0.0 {
        format!("{:.0} fps", rtc.telemetry.fps.round())
    } else {
        "-- fps".to_owned()
    };
    let upload_kbps = rtc
        .telemetry
        .video_bitrate_kbps
        .saturating_add(rtc.telemetry.audio_bitrate_kbps);
    let upload_label = format!("{upload_kbps} kbps");
    let enc_label = rtc.telemetry.active_encoder_tag();

    let detail_row = |label: &'static str, value: String, value_color: gpui::Rgba| {
        div()
            .w_full()
            .min_w_0()
            .flex()
            .items_center()
            .justify_between()
            .gap(px(spacing::SPACE_2))
            .child(
                div()
                    .flex_shrink_0()
                    .font_family(typography::FONT_TABULAR_MONO)
                    .text_size(px(typography::TEXT_2XS))
                    .text_color(mono_rgb(palette::TEXT_MUTED))
                    .child(label),
            )
            .child(
                div()
                    .min_w_0()
                    .truncate()
                    .font_family(typography::FONT_TABULAR_MONO)
                    .text_size(px(typography::TEXT_2XS))
                    .text_color(value_color)
                    .child(SharedString::from(value)),
            )
    };
    let state_color = call_connection_semantic_hue(&rtc.connection)
        .map(|hue| semantic_rgb(semantic::tone(hue).fg))
        .unwrap_or_else(|| mono_rgb(palette::TEXT_PRIMARY));
    let rtt_color = classify_call_quality(rtc.telemetry.rtt_ms, 0.0)
        .semantic_hue()
        .map(|hue| semantic_rgb(semantic::tone(hue).fg))
        .unwrap_or_else(|| mono_rgb(palette::TEXT_PRIMARY));
    let clamped_loss = rtc.telemetry.packet_loss_pct.clamp(0.0, 100.0);
    let loss_color = if clamped_loss > 2.0 {
        semantic_rgb(semantic::DANGER_FG)
    } else if clamped_loss > 0.0 {
        semantic_rgb(semantic::WARN_FG)
    } else {
        semantic_rgb(semantic::OK_FG)
    };
    let e2ee_color = match rtc.telemetry.e2ee_status {
        crate::rtc_bridge::UiCallE2eeStatus::Locked { .. } => semantic_rgb(semantic::OK_FG),
        crate::rtc_bridge::UiCallE2eeStatus::NegotiatingKeys { .. } => {
            semantic_rgb(semantic::WARN_FG)
        }
        crate::rtc_bridge::UiCallE2eeStatus::Error { .. } => semantic_rgb(semantic::DANGER_FG),
        crate::rtc_bridge::UiCallE2eeStatus::Unencrypted => mono_rgb(palette::TEXT_SECONDARY),
    };
    let default_val_color = mono_rgb(palette::TEXT_PRIMARY);

    Some(
        div()
            .id("voice-details-backdrop")
            .occlude()
            .absolute()
            .inset_0()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    this.close_voice_details_popover(cx);
                }),
            )
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(|this, _, _, cx| {
                    this.close_voice_details_popover(cx);
                }),
            )
            .child(
                div()
                    .id("voice-details-popover")
                    .absolute()
                    .left(px(x))
                    .top(px(y))
                    .w(px(VOICE_DETAILS_POPOVER_WIDTH))
                    .bg(mono_rgb(palette::BG_ELEVATED))
                    .border_1()
                    .border_color(mono_rgb(palette::BORDER_BRIGHT))
                    .p(px(spacing::SPACE_2))
                    .flex()
                    .flex_col()
                    .gap(px(spacing::SPACE_1))
                    .on_mouse_down(MouseButton::Left, |_, _, cx| {
                        cx.stop_propagation();
                    })
                    .on_mouse_down(MouseButton::Right, |_, _, cx| {
                        cx.stop_propagation();
                    })
                    .child(
                        div()
                            .w_full()
                            .pb(px(spacing::SPACE_1))
                            .border_b_1()
                            .border_color(mono_rgb(palette::BORDER_SUBTLE))
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap(px(spacing::SPACE_1))
                            .child(
                                div()
                                    .font_family(typography::FONT_TABULAR_MONO)
                                    .text_size(px(typography::TEXT_2XS))
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(mono_rgb(palette::PURE_WHITE))
                                    .child("CONNECTION DETAILS"),
                            )
                            .child(
                                div()
                                    .font_family(typography::FONT_TABULAR_MONO)
                                    .text_size(px(typography::TEXT_2XS))
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(e2ee_color)
                                    .child(e2ee_tag),
                            ),
                    )
                    .child(detail_row(
                        "CHANNEL",
                        format!("◈ {call_room_label}"),
                        default_val_color,
                    ))
                    .child(detail_row("STATE", state_tag.to_owned(), state_color))
                    .child(detail_row("AUDIO", audio_label, default_val_color))
                    .child(detail_row("PING / RTT", rtt_label, rtt_color))
                    .child(detail_row("PACKET LOSS", loss_label, loss_color))
                    .child(detail_row(
                        "VIDEO CODEC",
                        video_codec_label.to_owned(),
                        default_val_color,
                    ))
                    .child(detail_row("RESOLUTION", res_label, default_val_color))
                    .child(detail_row("FPS", fps_label, default_val_color))
                    .child(detail_row("UPLOAD", upload_label, default_val_color))
                    .child(detail_row(
                        "ENCODER",
                        enc_label.to_owned(),
                        default_val_color,
                    )),
            )
            .into_any_element(),
    )
}

const SIDEBAR_ROOM_CONTEXT_MENU_WIDTH: f32 = 244.0;
const SIDEBAR_ROOM_CONTEXT_MENU_HEIGHT: f32 = 236.0;

/// Renders the root-level sharp monochrome right-click context menu for sidebar rooms & DMs.
pub fn render_sidebar_room_context_menu(
    shell: &RatrixShell,
    window: &Window,
    cx: &mut Context<RatrixShell>,
) -> Option<AnyElement> {
    let menu = shell.sidebar_room_context_menu.as_ref()?;
    let (raw_x, raw_y) = menu.pos;
    let viewport = window.viewport_size();
    let (x, y) = clamp_context_menu_position(
        raw_x,
        raw_y,
        SIDEBAR_ROOM_CONTEXT_MENU_WIDTH,
        SIDEBAR_ROOM_CONTEXT_MENU_HEIGHT,
        f32::from(viewport.width),
        f32::from(viewport.height),
    );
    let target_room_id = menu.room_id.clone();
    let is_joined = shell
        .state()
        .rooms
        .iter()
        .any(|r| r.id == target_room_id && !r.is_invited);
    let active_notif_mode = shell.state().room_notification_mode_for(&target_room_id);
    let room_label = menu.room_label.clone();
    let is_direct = menu.is_direct;
    let confirm_leave = menu.confirm_leave;
    let leave_label = if is_direct {
        "[LEAVE DM]"
    } else {
        "[LEAVE ROOM]"
    };
    let confirm_prompt = if is_direct {
        "Leave this direct message?"
    } else {
        "Leave this room?"
    };

    Some(
        div()
            .id("sidebar-room-ctx-backdrop")
            .occlude()
            .absolute()
            .inset_0()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    this.close_sidebar_room_context_menu(cx);
                }),
            )
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(|this, _, _, cx| {
                    this.close_sidebar_room_context_menu(cx);
                }),
            )
            .child(
                div()
                    .id("sidebar-room-ctx-menu")
                    .absolute()
                    .left(px(x))
                    .top(px(y))
                    .w(px(SIDEBAR_ROOM_CONTEXT_MENU_WIDTH))
                    .bg(mono_rgb(palette::BG_ELEVATED))
                    .border_1()
                    .border_color(mono_rgb(palette::BORDER_STRONG))
                    .p(px(spacing::SPACE_1))
                    .flex()
                    .flex_col()
                    .gap(px(spacing::SPACE_1))
                    .on_mouse_down(MouseButton::Left, |_, _, cx| {
                        cx.stop_propagation();
                    })
                    .on_mouse_down(MouseButton::Right, |_, _, cx| {
                        cx.stop_propagation();
                    })
                    .child(
                        div()
                            .px(px(spacing::SPACE_2))
                            .py(px(spacing::SPACE_MICRO))
                            .border_b_1()
                            .border_color(mono_rgb(palette::BORDER_SUBTLE))
                            .truncate()
                            .font_family(typography::FONT_TABULAR_MONO)
                            .text_size(px(typography::TEXT_2XS))
                            .font_weight(FontWeight::BOLD)
                            .text_color(mono_rgb(palette::TEXT_MUTED))
                            .child(SharedString::from(room_label)),
                    )
                    .when(is_joined && !confirm_leave, |panel| {
                        let room_id_for_read = target_room_id.clone();
                        let room_id_for_settings = target_room_id.clone();
                        let notif_modes = [
                            RoomNotificationMode::All,
                            RoomNotificationMode::MentionsOnly,
                            RoomNotificationMode::Muted,
                        ];
                        let notif_buttons: Vec<AnyElement> = notif_modes
                            .into_iter()
                            .map(|mode| {
                                let room_id_for_notif = target_room_id.clone();
                                let is_active = mode == active_notif_mode;
                                div()
                                    .id(SharedString::from(format!(
                                        "sidebar-room-ctx-notif-{mode:?}"
                                    )))
                                    .cursor_pointer()
                                    .flex_1()
                                    .px(px(spacing::SPACE_1))
                                    .py(px(spacing::SPACE_MICRO))
                                    .bg(mono_rgb(if is_active {
                                        palette::PURE_WHITE
                                    } else {
                                        palette::BG_BASE
                                    }))
                                    .text_color(mono_rgb(if is_active {
                                        palette::INVERT_FG
                                    } else {
                                        palette::TEXT_SECONDARY
                                    }))
                                    .border_1()
                                    .border_color(mono_rgb(if is_active {
                                        palette::PURE_WHITE
                                    } else {
                                        palette::BORDER_SUBTLE
                                    }))
                                    .when(!is_active, |el| {
                                        el.hover(|s| {
                                            s.bg(mono_rgb(palette::BG_HOVER))
                                                .text_color(mono_rgb(palette::PURE_WHITE))
                                        })
                                        .active(|s| s.bg(mono_rgb(palette::BG_ELEVATED)))
                                    })
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .font_family(typography::FONT_TABULAR_MONO)
                                    .text_size(px(typography::TEXT_2XS))
                                    .font_weight(FontWeight::BOLD)
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.dispatch(CoreCommand::SetRoomNotificationMode {
                                            room_id: room_id_for_notif.clone(),
                                            mode,
                                        });
                                        this.close_sidebar_room_context_menu(cx);
                                    }))
                                    .child(format_room_notification_mode_short(mode))
                                    .into_any_element()
                            })
                            .collect();

                        panel
                            .child(
                                div()
                                    .px(px(spacing::SPACE_2))
                                    .py(px(spacing::SPACE_1))
                                    .border_b_1()
                                    .border_color(mono_rgb(palette::BORDER_SUBTLE))
                                    .flex()
                                    .flex_col()
                                    .gap(px(spacing::SPACE_1))
                                    .child(
                                        div()
                                            .font_family(typography::FONT_TABULAR_MONO)
                                            .text_size(px(typography::TEXT_2XS))
                                            .font_weight(FontWeight::BOLD)
                                            .text_color(mono_rgb(palette::TEXT_MUTED))
                                            .child("NOTIFICATIONS"),
                                    )
                                    .child(
                                        div()
                                            .flex()
                                            .items_center()
                                            .gap(px(spacing::SPACE_1))
                                            .children(notif_buttons),
                                    ),
                            )
                            .child(
                                div()
                                    .id("sidebar-room-ctx-mark-read-btn")
                                    .cursor_pointer()
                                    .w_full()
                                    .px(px(spacing::SPACE_2))
                                    .py(px(spacing::SPACE_1))
                                    .bg(mono_rgb(palette::BG_ELEVATED))
                                    .text_color(mono_rgb(palette::TEXT_PRIMARY))
                                    .hover(|s| {
                                        s.bg(mono_rgb(palette::BG_HOVER))
                                            .text_color(mono_rgb(palette::PURE_WHITE))
                                    })
                                    .active(|s| s.bg(mono_rgb(palette::BG_BASE)))
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.mark_room_as_read(room_id_for_read.clone(), None, cx);
                                        this.close_sidebar_room_context_menu(cx);
                                    }))
                                    .child(
                                        div()
                                            .font_family(typography::FONT_TABULAR_MONO)
                                            .text_size(px(typography::TEXT_XS))
                                            .font_weight(FontWeight::BOLD)
                                            .child("[MARK AS READ]"),
                                    ),
                            )
                            .child(
                                div()
                                    .id("sidebar-room-ctx-settings-btn")
                                    .cursor_pointer()
                                    .w_full()
                                    .px(px(spacing::SPACE_2))
                                    .py(px(spacing::SPACE_1))
                                    .bg(mono_rgb(palette::BG_ELEVATED))
                                    .text_color(mono_rgb(palette::TEXT_PRIMARY))
                                    .hover(|s| {
                                        s.bg(mono_rgb(palette::BG_HOVER))
                                            .text_color(mono_rgb(palette::PURE_WHITE))
                                    })
                                    .active(|s| s.bg(mono_rgb(palette::BG_BASE)))
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.open_room_settings_modal(
                                            room_id_for_settings.clone(),
                                            window,
                                            cx,
                                        );
                                    }))
                                    .child(
                                        div()
                                            .font_family(typography::FONT_TABULAR_MONO)
                                            .text_size(px(typography::TEXT_XS))
                                            .font_weight(FontWeight::BOLD)
                                            .child("[ROOM SETTINGS]"),
                                    ),
                            )
                    })
                    .when(!confirm_leave, |panel| {
                        panel.child(
                            div()
                                .id("sidebar-room-ctx-leave-btn")
                                .cursor_pointer()
                                .w_full()
                                .px(px(spacing::SPACE_2))
                                .py(px(spacing::SPACE_1))
                                .bg(mono_rgb(palette::BG_ELEVATED))
                                .text_color(mono_rgb(palette::TEXT_PRIMARY))
                                .hover(|s| {
                                    s.bg(mono_rgb(palette::BG_HOVER))
                                        .text_color(mono_rgb(palette::PURE_WHITE))
                                })
                                .active(|s| s.bg(mono_rgb(palette::BG_BASE)))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.request_sidebar_room_context_menu_leave(cx);
                                }))
                                .child(
                                    div()
                                        .font_family(typography::FONT_TABULAR_MONO)
                                        .text_size(px(typography::TEXT_XS))
                                        .font_weight(FontWeight::BOLD)
                                        .child(leave_label),
                                ),
                        )
                    })
                    .when(confirm_leave, |panel| {
                        panel.child(
                            div()
                                .px(px(spacing::SPACE_2))
                                .py(px(spacing::SPACE_1))
                                .bg(mono_rgb(palette::BG_BASE))
                                .border_l_2()
                                .border_color(mono_rgb(palette::BORDER_BRIGHT))
                                .flex()
                                .flex_col()
                                .gap(px(spacing::SPACE_2))
                                .child(
                                    div()
                                        .font_family(typography::FONT_TABULAR_MONO)
                                        .text_size(px(typography::TEXT_2XS))
                                        .text_color(mono_rgb(palette::PURE_WHITE))
                                        .child(confirm_prompt),
                                )
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .justify_end()
                                        .gap(px(spacing::SPACE_1))
                                        .child(
                                            mono_cta_button(
                                                "sidebar-room-ctx-confirm-leave-btn",
                                                "[CONFIRM LEAVE]",
                                                true,
                                            )
                                            .shadow(Vec::new())
                                            .px(px(6.0))
                                            .py(px(2.0))
                                            .on_click(
                                                cx.listener(|this, _, _, cx| {
                                                    this.confirm_sidebar_room_context_menu_leave(
                                                        cx,
                                                    );
                                                }),
                                            ),
                                        )
                                        .child(
                                            mono_ghost_button(
                                                "sidebar-room-ctx-cancel-leave-btn",
                                                "[CANCEL]",
                                            )
                                            .px(px(6.0))
                                            .py(px(2.0))
                                            .on_click(
                                                cx.listener(|this, _, _, cx| {
                                                    this.close_sidebar_room_context_menu(cx);
                                                }),
                                            ),
                                        ),
                                ),
                        )
                    }),
            )
            .into_any_element(),
    )
}

const PROFILE_POPOVER_WIDTH: f32 = 256.0;
const PROFILE_POPOVER_CLOSED_MENU_HEIGHT: f32 = 152.0;
const PROFILE_POPOVER_OPEN_MENU_HEIGHT: f32 = 296.0;

/// Renders the sharp-edged (`0px` corners) bottom-left Profile Popover and its expandable
/// Status selector menu (`Online`, `Do Not Disturb`, `Invisible`).
pub fn render_profile_popover(
    shell: &mut RatrixShell,
    window: &Window,
    cx: &mut Context<RatrixShell>,
) -> Option<AnyElement> {
    let popover = shell.profile_popover?;
    let own_mxid = shell.state().auth.user_id()?.to_owned();
    let current_status = shell.state().user_status;
    let display_name = shell
        .state()
        .known_display_name_for_sender(&shell.state().active_room_id, &own_mxid)
        .unwrap_or_else(|| ratrix_core::mxid_localpart(&own_mxid).to_owned());
    let own_avatar_url =
        resolve_sender_avatar_url(shell.state(), &shell.state().active_room_id, &own_mxid)
            .map(str::to_owned);
    let own_initials = derive_monogram_initials(&display_name);
    let avatar_el = render_avatar_or_monogram(
        shell,
        SharedString::from("profile-popover-avatar"),
        own_avatar_url.as_deref(),
        &own_initials,
        36.0,
    );

    let popover_height = if popover.status_menu_open {
        PROFILE_POPOVER_OPEN_MENU_HEIGHT
    } else {
        PROFILE_POPOVER_CLOSED_MENU_HEIGHT
    };
    let (raw_x, _raw_y) = popover.anchor_pos;
    let viewport = window.viewport_size();
    let anchor_y = f32::from(viewport.height) - spacing::USER_BAR_HEIGHT - popover_height - 8.0;
    let (x, y) = clamp_context_menu_position(
        (raw_x - 36.0).max(8.0),
        anchor_y,
        PROFILE_POPOVER_WIDTH,
        popover_height,
        f32::from(viewport.width),
        f32::from(viewport.height),
    );

    let profile_mxid_for_modal = own_mxid.clone();
    let profile_name_for_modal = display_name.clone();

    let status_submenu = popover.status_menu_open.then(|| {
        let mut options = Vec::with_capacity(SelectableUserStatus::ALL.len());
        for choice in SelectableUserStatus::ALL {
            let is_selected = choice == current_status;
            let subtitle = choice.subtitle();
            options.push(
                div()
                    .id(SharedString::from(format!(
                        "profile-status-option-{}",
                        choice.as_wire_str()
                    )))
                    .cursor_pointer()
                    .w_full()
                    .px(px(spacing::SPACE_2))
                    .py(px(6.0))
                    .bg(mono_rgb(if is_selected {
                        palette::BG_HOVER
                    } else {
                        palette::BG_BASE
                    }))
                    .hover(|s| s.bg(mono_rgb(palette::BG_HOVER)))
                    .flex()
                    .items_start()
                    .justify_between()
                    .gap(px(spacing::SPACE_2))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        cx.stop_propagation();
                        this.select_user_status(choice, cx);
                    }))
                    .child(
                        div()
                            .min_w_0()
                            .flex_1()
                            .flex()
                            .items_start()
                            .gap(px(spacing::SPACE_2))
                            .child(
                                div()
                                    .pt(px(3.0))
                                    .child(render_status_square(choice.as_presence_status(), 8.0)),
                            )
                            .child(
                                div()
                                    .min_w_0()
                                    .flex_1()
                                    .flex()
                                    .flex_col()
                                    .gap(px(2.0))
                                    .child(
                                        div()
                                            .font_family(typography::FONT_TABULAR_MONO)
                                            .text_size(px(typography::TEXT_XS))
                                            .line_height(px(typography::LINE_HEIGHT_COMPACT))
                                            .font_weight(if is_selected {
                                                FontWeight::BOLD
                                            } else {
                                                FontWeight::MEDIUM
                                            })
                                            .text_color(mono_rgb(if is_selected {
                                                palette::PURE_WHITE
                                            } else {
                                                palette::TEXT_PRIMARY
                                            }))
                                            .child(choice.label()),
                                    )
                                    .when_some(subtitle, |col, sub| {
                                        col.child(
                                            div()
                                                .font_family(typography::FONT_UI_SANS)
                                                .text_size(px(typography::TEXT_2XS))
                                                .line_height(px(13.0))
                                                .text_color(mono_rgb(palette::TEXT_MUTED))
                                                .child(sub),
                                        )
                                    }),
                            ),
                    )
                    .when(is_selected, |row| {
                        row.child(
                            div()
                                .flex_shrink_0()
                                .font_family(typography::FONT_TABULAR_MONO)
                                .text_size(px(typography::TEXT_XS))
                                .font_weight(FontWeight::BOLD)
                                .text_color(mono_rgb(palette::PURE_WHITE))
                                .child("✓"),
                        )
                    })
                    .into_any_element(),
            );
        }

        div()
            .id("profile-status-submenu")
            .w_full()
            .bg(mono_rgb(palette::BG_BASE))
            .border_1()
            .border_color(mono_rgb(palette::BORDER_SUBTLE))
            .flex()
            .flex_col()
            .children(options)
    });

    Some(
        div()
            .id("profile-popover-backdrop")
            .occlude()
            .absolute()
            .inset_0()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    this.close_profile_popover(cx);
                }),
            )
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(|this, _, _, cx| {
                    this.close_profile_popover(cx);
                }),
            )
            .child(
                div()
                    .id("profile-popover")
                    .absolute()
                    .left(px(x))
                    .top(px(y))
                    .w(px(PROFILE_POPOVER_WIDTH))
                    .bg(mono_rgb(palette::BG_ELEVATED))
                    .border_1()
                    .border_color(mono_rgb(palette::BORDER_STRONG))
                    .shadow(tactile_hard_shadow(palette::BG_VOID))
                    .on_mouse_down(MouseButton::Left, |_, _, cx| {
                        cx.stop_propagation();
                    })
                    .on_mouse_down(MouseButton::Right, |_, _, cx| {
                        cx.stop_propagation();
                    })
                    .flex()
                    .flex_col()
                    .child(
                        div()
                            .w_full()
                            .p(px(spacing::SPACE_3))
                            .bg(mono_rgb(palette::BG_VOID))
                            .flex()
                            .items_center()
                            .gap(px(spacing::SPACE_2))
                            .child(avatar_el)
                            .child(
                                div()
                                    .min_w_0()
                                    .flex_1()
                                    .flex()
                                    .flex_col()
                                    .gap(px(2.0))
                                    .child(
                                        div()
                                            .min_w_0()
                                            .truncate()
                                            .font_family(typography::FONT_TABULAR_MONO)
                                            .text_size(px(typography::TEXT_SM))
                                            .font_weight(FontWeight::BOLD)
                                            .text_color(mono_rgb(palette::PURE_WHITE))
                                            .child(SharedString::from(display_name)),
                                    )
                                    .child(
                                        div()
                                            .min_w_0()
                                            .truncate()
                                            .font_family(typography::FONT_TABULAR_MONO)
                                            .text_size(px(typography::TEXT_2XS))
                                            .text_color(mono_rgb(palette::TEXT_MUTED))
                                            .child(SharedString::from(own_mxid)),
                                    ),
                            ),
                    )
                    .child(mono_hairline_h())
                    .child(
                        div()
                            .w_full()
                            .p(px(spacing::SPACE_2))
                            .flex()
                            .flex_col()
                            .gap(px(spacing::SPACE_1))
                            .child(
                                div()
                                    .id("profile-popover-status-row")
                                    .cursor_pointer()
                                    .w_full()
                                    .px(px(spacing::SPACE_2))
                                    .py(px(6.0))
                                    .bg(mono_rgb(if popover.status_menu_open {
                                        palette::BG_HOVER
                                    } else {
                                        palette::BG_BASE
                                    }))
                                    .border_1()
                                    .border_color(mono_rgb(if popover.status_menu_open {
                                        palette::BORDER_STRONG
                                    } else {
                                        palette::BORDER_SUBTLE
                                    }))
                                    .hover(|s| {
                                        s.bg(mono_rgb(palette::BG_HOVER))
                                            .border_color(mono_rgb(palette::BORDER_STRONG))
                                    })
                                    .flex()
                                    .items_center()
                                    .justify_between()
                                    .gap(px(spacing::SPACE_2))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        cx.stop_propagation();
                                        this.toggle_profile_status_submenu(cx);
                                    }))
                                    .child(
                                        div()
                                            .min_w_0()
                                            .flex_1()
                                            .flex()
                                            .items_center()
                                            .gap(px(spacing::SPACE_2))
                                            .child(render_status_square(
                                                current_status.as_presence_status(),
                                                8.0,
                                            ))
                                            .child(
                                                div()
                                                    .min_w_0()
                                                    .truncate()
                                                    .font_family(typography::FONT_TABULAR_MONO)
                                                    .text_size(px(typography::TEXT_XS))
                                                    .font_weight(FontWeight::BOLD)
                                                    .text_color(mono_rgb(palette::TEXT_PRIMARY))
                                                    .child(current_status.label()),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .flex_shrink_0()
                                            .font_family(typography::FONT_TABULAR_MONO)
                                            .text_size(px(typography::TEXT_XS))
                                            .text_color(mono_rgb(palette::TEXT_MUTED))
                                            .child(if popover.status_menu_open {
                                                "▾"
                                            } else {
                                                "▸"
                                            }),
                                    ),
                            )
                            .children(status_submenu),
                    )
                    .child(mono_hairline_h())
                    .child(
                        div().w_full().p(px(spacing::SPACE_2)).child(
                            div()
                                .id("profile-popover-view-profile-btn")
                                .cursor_pointer()
                                .w_full()
                                .px(px(spacing::SPACE_2))
                                .py(px(5.0))
                                .bg(mono_rgb(palette::BG_ELEVATED))
                                .hover(|s| {
                                    s.bg(mono_rgb(palette::BG_HOVER))
                                        .text_color(mono_rgb(palette::PURE_WHITE))
                                })
                                .font_family(typography::FONT_TABULAR_MONO)
                                .text_size(px(typography::TEXT_XS))
                                .text_color(mono_rgb(palette::TEXT_SECONDARY))
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    cx.stop_propagation();
                                    this.close_profile_popover(cx);
                                    this.open_user_profile(
                                        profile_mxid_for_modal.clone(),
                                        Some(profile_name_for_modal.clone()),
                                        window,
                                        cx,
                                    );
                                }))
                                .child("View Profile"),
                        ),
                    ),
            )
            .into_any_element(),
    )
}
