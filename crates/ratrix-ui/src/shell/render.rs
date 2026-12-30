//! `impl Render for RatrixShell` and call-takeover confirmation overlay.

use gpui::{
    div, prelude::*, px, Context, FontWeight, KeyDownEvent, MouseButton, MouseMoveEvent,
    SharedString, Window,
};
use ratrix_core::{
    AuthState, CoreCommand, LayoutMode, RecoveryState, SyncLifecycle, VerificationPhase,
};
use ratrix_theme::{palette, semantic, spacing, typography};

use crate::{
    layouts::{
        layout_a::{clear_sidebar_room_list_cache, render_layout_a},
        layout_b::render_layout_b,
        layout_c::render_layout_c,
        shared::{
            render_profile_popover, render_room_header_actions_popover,
            render_sidebar_room_context_menu, render_space_header_actions_popover,
            render_voice_details_popover,
        },
    },
    lightbox::render_lightbox_overlay,
    modals::{
        dm_modal::render_dm_modal,
        forward_modal::render_forward_modal,
        gpu_setup_modal::render_gpu_setup_modal,
        pack_manager_modal::render_pack_manager_modal,
        quick_jump_modal::render_quick_jump_modal,
        quick_share_modal::render_quick_share_modal,
        room_modal::render_room_modal,
        room_settings_modal::render_room_settings_modal,
        settings_modal::render_settings_modal,
        space_invite_modal::render_space_invite_modal,
        space_modal::render_create_space_modal,
        space_settings_modal::render_space_settings_modal,
        user_profile_modal::render_user_profile_modal,
        verification_modal::{
            map_verification_phase_ui, render_verification_modal, should_show_verification_banner,
            verification_initiated_by_us,
        },
    },
    rtc_bridge::UiCallTakeoverPrompt,
    style::{
        modal_scrim_bg, mono_cta_button, mono_e2ee_clickable_badge, mono_ghost_button, mono_rgb,
        mono_toggle_button, render_connection_health_pill, semantic_danger_button, semantic_rgb,
        tactile_hard_shadow,
    },
    views::{
        call_stage::{
            clear_room_call_participants_cache, render_call_stage,
            render_local_preview_context_menu, render_remote_stream_context_menu,
            render_screenshare_audio_filter_popover,
        },
        encoder_rack::render_encoder_rack_overlay,
        login_view::render_login_screen,
        members_panel::render_member_action_popover,
        participant_mixer::render_participant_volume_mixer_popover,
        search_and_pins::render_pinned_messages_popover,
    },
};

use super::*;

impl Render for RatrixShell {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.telemetry_slot.flush(&mut self.rtc_state);
        let is_logged_in = matches!(self.state.auth, AuthState::LoggedIn(_));
        if !is_logged_in {
            clear_sidebar_room_list_cache();
            clear_room_call_participants_cache();
        }
        let layout_label = match self.state.layout {
            LayoutMode::LayoutA => "Layout A",
            LayoutMode::LayoutB => "Layout B",
            LayoutMode::LayoutC => "Layout C",
        };
        let (sync_label, sync_color) = match self.state.sync {
            SyncLifecycle::Offline => ("Offline", mono_rgb(palette::TEXT_MUTED)),
            SyncLifecycle::Connecting => ("Connecting", semantic_rgb(semantic::WARN_FG)),
            SyncLifecycle::Syncing => ("● Live", semantic_rgb(semantic::OK_FG)),
            SyncLifecycle::Reconnecting => ("Reconnecting", semantic_rgb(semantic::WARN_FG)),
        };
        let connection_health_pill = self
            .rtc_state
            .connection
            .is_active()
            .then(|| self.connection_health_pill.active())
            .flatten();
        let e2ee_state = self.state.e2ee;
        let settings_open = self.is_settings_open();
        let quick_jump_open = self.is_quick_jump_open();
        let show_verification_banner = should_show_verification_banner(
            is_logged_in,
            self.state.active_verification.as_ref(),
            self.is_verification_open(),
        );
        let verification_banner_data = if show_verification_banner {
            self.state.active_verification.as_ref().map(|ver| {
                let initiated_by_us =
                    verification_initiated_by_us(ver, self.state.verification.as_ref());
                let spec = map_verification_phase_ui(&ver.phase, initiated_by_us);
                let is_incoming_request =
                    matches!(ver.phase, VerificationPhase::Requested) && !initiated_by_us;
                let summary = if is_incoming_request {
                    format!("INCOMING VERIFICATION FROM {}...", ver.other_user_id)
                } else {
                    format!(
                        "ACTIVE VERIFICATION WITH {} {}",
                        ver.other_user_id, spec.status_badge
                    )
                };
                let cancel_label = if is_incoming_request {
                    "[DECLINE]"
                } else {
                    "[CANCEL]"
                };
                (ver.flow_id.clone(), summary, cancel_label)
            })
        } else {
            None
        };
        let show_recovery_banner = is_logged_in
            && self.state.recovery_state == RecoveryState::Incomplete
            && !self.state.recovery_banner_dismissed;
        let in_stage_fullscreen = self.is_viewing_stage_fullscreen();
        let incoming_call_banner = is_logged_in
            .then(|| self.state.incoming_call.clone())
            .flatten();
        let call_notice = is_logged_in
            .then(|| self.rtc_state.call_notice.clone())
            .flatten();
        let audio_device_toast = is_logged_in
            .then(|| self.toasts_and_updates.audio_device_toast.notice.clone())
            .flatten();
        let takeover_prompt_overlay = if is_logged_in {
            self.rtc_state
                .pending_takeover_prompt
                .as_ref()
                .map(|prompt| render_call_takeover_confirm_modal(self, prompt, cx))
        } else {
            None
        };
        let lightbox_overlay = self
            .lightbox
            .as_ref()
            .map(|lb| render_lightbox_overlay(lb, window, cx));
        let error_toast = resolve_floating_error_toast(
            is_logged_in,
            self.active_modal,
            self.settings_tab,
            &self.state,
            &self.toasts_and_updates.error_toast,
            self.desktop_error_notice.as_deref(),
        );

        let body_element = if !is_logged_in {
            render_login_screen(self, cx)
        } else if in_stage_fullscreen {
            self.sync_fullscreen_window_hovered(window.is_window_hovered(), cx);
            div()
                .id("stage-fullscreen-theater")
                .flex_1()
                .min_w_0()
                .min_h_0()
                .w_full()
                .flex()
                .flex_col()
                .bg(mono_rgb(palette::BG_VOID))
                .child(render_call_stage(self, None, cx))
                .into_any_element()
        } else {
            match self.state.layout {
                LayoutMode::LayoutA => render_layout_a(self, window, cx),
                LayoutMode::LayoutB => render_layout_b(self, window, cx),
                LayoutMode::LayoutC => render_layout_c(self, window, cx),
            }
        };

        let modal_overlay = match self.active_modal {
            Some(ActiveModal::Settings) => Some(render_settings_modal(self, cx)),
            Some(ActiveModal::QuickJump) => Some(render_quick_jump_modal(self, cx)),
            Some(ActiveModal::Verification) => Some(render_verification_modal(self, cx)),
            Some(ActiveModal::PackManager) => Some(render_pack_manager_modal(self, cx)),
            Some(ActiveModal::DualGpuSetup) => Some(render_gpu_setup_modal(self, cx)),
            Some(ActiveModal::RoomManager) => Some(render_room_modal(self, cx)),
            Some(ActiveModal::ForwardMessage) => Some(render_forward_modal(self, cx)),
            Some(ActiveModal::DirectMessage) => Some(render_dm_modal(self, cx)),
            Some(ActiveModal::CreateSpace) => Some(render_create_space_modal(self, cx)),
            Some(ActiveModal::SpaceInvite) => Some(render_space_invite_modal(self, cx)),
            Some(ActiveModal::SpaceSettings) => Some(render_space_settings_modal(self, cx)),
            Some(ActiveModal::RoomSettings) => Some(render_room_settings_modal(self, cx)),
            Some(ActiveModal::WhatsNew) => self
                .whats_new_modal
                .as_ref()
                .map(|(notes, _)| crate::whats_new::render_whats_new_modal(notes, cx)),
            None => None,
        };
        let encoder_rack_overlay =
            (is_logged_in && self.encoder_rack_open).then(|| render_encoder_rack_overlay(self, cx));
        let quick_share_modal_overlay = self
            .quick_share_modal_open
            .then(|| render_quick_share_modal(self, cx));
        let screenshare_audio_popover_overlay = is_logged_in
            .then(|| render_screenshare_audio_filter_popover(self, cx))
            .flatten();
        let user_profile_overlay = self
            .user_profile_target
            .clone()
            .map(|profile| render_user_profile_modal(self, &profile, cx));
        let local_preview_ctx_overlay = render_local_preview_context_menu(self, window, cx);
        let remote_stream_ctx_overlay = render_remote_stream_context_menu(self, window, cx);
        let sidebar_room_ctx_overlay = render_sidebar_room_context_menu(self, window, cx);
        let room_header_actions_overlay = render_room_header_actions_popover(self, window, cx);
        let space_header_actions_overlay = render_space_header_actions_popover(self, window, cx);
        let voice_details_overlay = render_voice_details_popover(self, window, cx);
        let profile_popover_overlay = render_profile_popover(self, window, cx);
        let participant_mixer_overlay = render_participant_volume_mixer_popover(self, window, cx);
        let member_action_overlay = render_member_action_popover(self, window, cx);
        let pinned_popover_overlay = render_pinned_messages_popover(self, window, cx);
        let loading_toast = self.state.active_loading_toast();
        let update_toast = self.toasts_and_updates.update_toast.clone();
        let update_banner = if is_logged_in {
            if let UpdateDownloadStage::InstalledPendingRestart { ref version } =
                self.toasts_and_updates.update_status.download_stage
            {
                let release_url = self
                    .toasts_and_updates
                    .update_status
                    .release_url
                    .clone()
                    .unwrap_or_else(|| {
                        format!("https://github.com/M-K-B-Solutions/Ratrix/releases/tag/{version}")
                    });
                Some((version.clone(), release_url, true))
            } else {
                self.toasts_and_updates
                    .update_status
                    .available_version
                    .as_ref()
                    .filter(|v| {
                        self.toasts_and_updates
                            .update_banner_dismissed_version
                            .as_deref()
                            != Some(v.as_str())
                    })
                    .cloned()
                    .map(|ver| {
                        let release_url = self
                            .toasts_and_updates
                            .update_status
                            .release_url
                            .clone()
                            .unwrap_or_else(|| {
                                format!(
                                    "https://github.com/M-K-B-Solutions/Ratrix/releases/tag/{ver}"
                                )
                            });
                        (ver, release_url, false)
                    })
            }
        } else {
            None
        };
        let active_top_banner = select_active_top_banner(
            incoming_call_banner.is_some(),
            verification_banner_data.is_some(),
            show_recovery_banner,
            update_banner.is_some(),
            in_stage_fullscreen,
        );
        let toast_bottom = compute_loading_toast_bottom_offset(
            !self.state.active_room_id.is_empty(),
            self.state.active_reply_to_id.is_some(),
            self.state.layout,
            self.state.right_chat_drawer_open,
        );

        div()
            .id("ratrix-root-shell")
            .key_context("RatrixShell")
            .track_focus(&self.focus_handle)
            .on_action(cx.listener(|this, _: &OpenSettings, window, cx| {
                cx.stop_propagation();
                this.toggle_settings(window, cx);
            }))
            .on_action(cx.listener(|this, _: &ToggleQuickJump, window, cx| {
                cx.stop_propagation();
                this.toggle_quick_jump(window, cx);
            }))
            .on_action(cx.listener(|this, _: &ToggleRoomSearch, window, cx| {
                cx.stop_propagation();
                this.handle_ctrl_f_shortcut(window, cx);
            }))
            .on_action(cx.listener(|this, _: &CloseModal, window, cx| {
                cx.stop_propagation();
                this.handle_escape(window, cx);
            }))
            .on_action(cx.listener(|this, _: &ToggleStageFullscreen, window, cx| {
                cx.stop_propagation();
                this.toggle_stage_fullscreen(window, cx);
            }))
            .on_action(cx.listener(|this, _: &QuitApp, window, cx| {
                cx.stop_propagation();
                this.quit_application(window, cx);
            }))
            .capture_key_down(cx.listener(|this, ev: &KeyDownEvent, _, cx| {
                if this.handle_keybind_recorder_keystroke(&ev.keystroke, cx) {
                    cx.stop_propagation();
                }
            }))
            .on_key_down(cx.listener(|this, ev: &KeyDownEvent, window, cx| {
                if this.lightbox.is_some()
                    && ev.keystroke.key == "0"
                    && !ev.keystroke.modifiers.control
                    && !ev.keystroke.modifiers.alt
                    && !ev.keystroke.modifiers.platform
                {
                    cx.stop_propagation();
                    this.reset_lightbox_viewport(cx);
                    return;
                }
                let text_input_focused = window
                    .focused(cx)
                    .is_some_and(|fh| fh != this.focus_handle);
                let ctx = KeyDispatchContext {
                    text_input_focused,
                    recorder_active: this.keybind_recorder.is_recording(),
                    modal_open: this.active_modal.is_some(),
                    quick_switcher_open: this.is_quick_jump_open(),
                    logged_in: matches!(this.state.auth, AuthState::LoggedIn(_)),
                    in_call: this.rtc_state.connection.is_active(),
                    in_popout: false,
                };
                if let Some(action) = resolve_keybind_dispatch(&this.keybindings, &ev.keystroke, ctx)
                {
                    cx.stop_propagation();
                    this.dispatch_keybind_action(action, window, cx);
                }
            }))
            .on_mouse_move(cx.listener(|this, ev: &MouseMoveEvent, window, cx| {
                if window.is_window_hovered() {
                    this.handle_fullscreen_pointer_move(cx);
                } else {
                    this.sync_fullscreen_window_hovered(false, cx);
                }
                if this.lightbox.as_ref().is_some_and(|lb| lb.viewport.dragging) {
                    this.update_lightbox_drag(
                        f32::from(ev.position.x),
                        f32::from(ev.position.y),
                        window,
                        cx,
                    );
                }
                if this.is_stream_zoom_dragging(cx) {
                    this.update_stream_zoom_drag(
                        f32::from(ev.position.x),
                        f32::from(ev.position.y),
                        cx,
                    );
                }
                if this.window_lifecycle.active_resize_drag.is_some() {
                    this.update_active_resize_drag(
                        f32::from(ev.position.x),
                        f32::from(ev.position.y),
                        cx,
                    );
                }
            }))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    this.finish_lightbox_drag(cx);
                    this.finish_stream_zoom_drag(cx);
                    this.finish_active_resize_drag(cx);
                }),
            )
            .on_mouse_up_out(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    this.finish_lightbox_drag(cx);
                    this.finish_stream_zoom_drag(cx);
                    this.finish_active_resize_drag(cx);
                }),
            )
            .relative()
            .size_full()
            .bg(mono_rgb(palette::BG_BASE))
            .text_color(mono_rgb(palette::TEXT_PRIMARY))
            .flex()
            .flex_col()
            // Razor-thin top status bar (hidden in theater/fullscreen stage mode)
            .when(!in_stage_fullscreen, |shell_div| {
                shell_div.child(
                    div()
                        .h(px(spacing::TOP_STATUS_BAR_HEIGHT))
                        .flex_shrink_0()
                        .px(px(spacing::SPACE_3))
                        .bg(mono_rgb(palette::BG_VOID))
                        .border_b_1()
                        .border_color(mono_rgb(palette::BORDER_SUBTLE))
                        .flex()
                        .items_center()
                        .justify_between()
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(spacing::SPACE_3))
                                .child(
                                    div()
                                        .font_family(typography::FONT_TABULAR_MONO)
                                        .text_size(px(typography::TEXT_XS))
                                        .font_weight(FontWeight::BOLD)
                                        .text_color(mono_rgb(palette::PURE_WHITE))
                                        .child("RATRIX"),
                                )
                                .child(
                                    div()
                                        .font_family(typography::FONT_TABULAR_MONO)
                                        .text_size(px(typography::TEXT_XS))
                                        .text_color(mono_rgb(palette::TEXT_MUTED))
                                        .child(layout_label),
                                )
                                .child(
                                    div()
                                        .font_family(typography::FONT_TABULAR_MONO)
                                        .text_size(px(typography::TEXT_XS))
                                        .text_color(sync_color)
                                        .child(sync_label),
                                ),
                        )
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(spacing::SPACE_2))
                                .when_some(connection_health_pill, |row, pill_kind| {
                                    row.child(render_connection_health_pill(
                                        "top-bar-connection-health-pill",
                                        pill_kind,
                                    ))
                                })
                                .child(
                                    mono_e2ee_clickable_badge(
                                        "top-bar-e2ee-badge",
                                        e2ee_state,
                                        is_logged_in,
                                    )
                                    .when(is_logged_in, |el| {
                                        el.on_click(cx.listener(|this, _, window, cx| {
                                            this.open_verification(window, cx);
                                        }))
                                    }),
                                )
                                .when(is_logged_in, |row| {
                                    row.child(
                                        mono_toggle_button(
                                            "top-bar-jump-btn",
                                            "[JUMP · ^K]",
                                            quick_jump_open,
                                        )
                                        .on_click(cx.listener(
                                            |this, _, window, cx| {
                                                this.toggle_quick_jump(window, cx);
                                            },
                                        )),
                                    )
                                })
                                .child(
                                    mono_toggle_button(
                                        "top-bar-settings-btn",
                                        "Settings",
                                        settings_open,
                                    )
                                    .on_click(cx.listener(
                                        |this, _, window, cx| {
                                            this.toggle_settings(window, cx);
                                        },
                                    )),
                                ),
                        ),
                )
            })
            // Single priority-ordered top notice bar (`IncomingCall` > `Verification` > `E2eeRecovery` > `UpdateAvailable`)
            .when_some(active_top_banner, |shell_div, selection| {
                let pending_chip = (selection.additional_pending > 0).then(|| {
                    div()
                        .flex_shrink_0()
                        .px(px(spacing::SPACE_1))
                        .py(px(1.0))
                        .bg(mono_rgb(palette::BG_BASE))
                        .border_1()
                        .border_color(mono_rgb(palette::BORDER_SUBTLE))
                        .font_family(typography::FONT_TABULAR_MONO)
                        .text_size(px(typography::TEXT_2XS))
                        .text_color(mono_rgb(palette::TEXT_MUTED))
                        .child(SharedString::from(format!(
                            "+{}",
                            selection.additional_pending
                        )))
                });

                match selection.active {
                    TopBannerKind::IncomingCall => {
                        let Some(inc) = incoming_call_banner else {
                            return shell_div;
                        };
                        let caller_label = if inc.caller_display_name.trim().is_empty() {
                            inc.caller_user_id.clone()
                        } else {
                            format!("{} ({})", inc.caller_display_name, inc.caller_user_id)
                        };
                        let target_label = if inc.is_direct {
                            format!("INCOMING DM CALL · {caller_label}")
                        } else {
                            format!("INCOMING CALL IN {} · {caller_label}", inc.room_name)
                        };
                        let silenced = inc.silenced;
                        let call_active = self.rtc_state.connection.is_active();
                        shell_div.child(
                            div()
                                .id("incoming-call-banner")
                                .h(px(spacing::RECOVERY_BANNER_HEIGHT))
                                .flex_shrink_0()
                                .bg(semantic_rgb(semantic::OK_BG))
                                .border_b_1()
                                .border_color(semantic_rgb(semantic::OK_BORDER))
                                .child(
                                    div()
                                        .size_full()
                                        .pl(px(spacing::SPACE_3 - 2.0))
                                        .pr(px(spacing::SPACE_3))
                                        .border_l_2()
                                        .border_color(semantic_rgb(semantic::OK_FG))
                                        .flex()
                                        .items_center()
                                        .justify_between()
                                        .gap(px(spacing::SPACE_3))
                                        .child(
                                            div()
                                                .flex()
                                                .items_center()
                                                .gap(px(spacing::SPACE_2))
                                                .min_w_0()
                                                .child(
                                                    div()
                                                        .flex_shrink_0()
                                                        .px(px(spacing::SPACE_1))
                                                        .bg(semantic_rgb(semantic::OK_BG_HOVER))
                                                        .border_1()
                                                        .border_color(semantic_rgb(
                                                            semantic::OK_BORDER,
                                                        ))
                                                        .text_color(semantic_rgb(semantic::OK_FG))
                                                        .font_family(typography::FONT_TABULAR_MONO)
                                                        .text_size(px(typography::TEXT_2XS))
                                                        .font_weight(FontWeight::BOLD)
                                                        .child("[INCOMING CALL]"),
                                                )
                                                .child(
                                                    div()
                                                        .font_family(typography::FONT_TABULAR_MONO)
                                                        .text_size(px(typography::TEXT_XS))
                                                        .text_color(mono_rgb(palette::PURE_WHITE))
                                                        .truncate()
                                                        .child(SharedString::from(target_label)),
                                                ),
                                        )
                                        .child(
                                            div()
                                                .flex()
                                                .items_center()
                                                .gap(px(spacing::SPACE_2))
                                                .flex_shrink_0()
                                                .children(pending_chip)
                                                .child(
                                                    mono_cta_button(
                                                        "incoming-call-answer-btn",
                                                        "[ANSWER]",
                                                        !call_active,
                                                    )
                                                    .when(!call_active, |btn| {
                                                        btn.on_click(cx.listener(
                                                            |this, _, window, cx| {
                                                                this.answer_incoming_call(
                                                                    window, cx,
                                                                );
                                                            },
                                                        ))
                                                    }),
                                                )
                                                .child(
                                                    mono_toggle_button(
                                                        "incoming-call-silence-btn",
                                                        if silenced {
                                                            "[SILENCED]"
                                                        } else {
                                                            "[SILENCE]"
                                                        },
                                                        silenced,
                                                    )
                                                    .when(!silenced, |btn| {
                                                        btn.on_click(cx.listener(|this, _, _, cx| {
                                                            this.silence_incoming_call(cx);
                                                        }))
                                                    }),
                                                )
                                                .child(
                                                    semantic_danger_button(
                                                        "incoming-call-decline-btn",
                                                        "[DECLINE]",
                                                        true,
                                                    )
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        this.decline_incoming_call(cx);
                                                    })),
                                                ),
                                        ),
                                ),
                        )
                    }
                    TopBannerKind::Verification => {
                        let Some((flow_id, summary, cancel_label)) = verification_banner_data
                        else {
                            return shell_div;
                        };
                        shell_div.child(
                            div()
                                .id("top-verification-banner")
                                .h(px(spacing::RECOVERY_BANNER_HEIGHT))
                                .flex_shrink_0()
                                .bg(semantic_rgb(semantic::WARN_BG))
                                .border_b_1()
                                .border_color(semantic_rgb(semantic::WARN_BORDER))
                                .child(
                                    div()
                                        .size_full()
                                        .pl(px(spacing::SPACE_3 - 2.0))
                                        .pr(px(spacing::SPACE_3))
                                        .border_l_2()
                                        .border_color(semantic_rgb(semantic::WARN_FG))
                                        .flex()
                                        .items_center()
                                        .justify_between()
                                        .gap(px(spacing::SPACE_3))
                                        .child(
                                            div()
                                                .flex()
                                                .items_center()
                                                .gap(px(spacing::SPACE_2))
                                                .min_w_0()
                                                .child(
                                                    div()
                                                        .flex_shrink_0()
                                                        .px(px(spacing::SPACE_1))
                                                        .bg(semantic_rgb(semantic::WARN_BG_HOVER))
                                                        .border_1()
                                                        .border_color(semantic_rgb(
                                                            semantic::WARN_BORDER,
                                                        ))
                                                        .text_color(semantic_rgb(semantic::WARN_FG))
                                                        .font_family(typography::FONT_TABULAR_MONO)
                                                        .text_size(px(typography::TEXT_2XS))
                                                        .font_weight(FontWeight::BOLD)
                                                        .child("[VERIFICATION]"),
                                                )
                                                .child(
                                                    div()
                                                        .font_family(typography::FONT_TABULAR_MONO)
                                                        .text_size(px(typography::TEXT_XS))
                                                        .text_color(mono_rgb(palette::PURE_WHITE))
                                                        .truncate()
                                                        .child(SharedString::from(summary)),
                                                ),
                                        )
                                        .child(
                                            div()
                                                .flex()
                                                .items_center()
                                                .gap(px(spacing::SPACE_2))
                                                .flex_shrink_0()
                                                .children(pending_chip)
                                                .child(
                                                    mono_cta_button(
                                                        "top-ver-open-btn",
                                                        "[OPEN]",
                                                        true,
                                                    )
                                                    .on_click(cx.listener(|this, _, window, cx| {
                                                        this.open_verification(window, cx);
                                                    })),
                                                )
                                                .child(
                                                    mono_ghost_button(
                                                        "top-ver-decline-btn",
                                                        cancel_label,
                                                    )
                                                    .on_click(cx.listener(move |this, _, _, _| {
                                                        this.dispatch(
                                                            CoreCommand::CancelVerification {
                                                                flow_id: flow_id.clone(),
                                                            },
                                                        );
                                                    })),
                                                ),
                                        ),
                                ),
                        )
                    }
                    TopBannerKind::E2eeRecovery => shell_div.child(
                        div()
                            .id("top-recovery-banner")
                            .h(px(spacing::RECOVERY_BANNER_HEIGHT))
                            .flex_shrink_0()
                            .bg(semantic_rgb(semantic::WARN_BG))
                            .border_b_1()
                            .border_color(semantic_rgb(semantic::WARN_BORDER))
                            .child(
                                div()
                                    .size_full()
                                    .pl(px(spacing::SPACE_3 - 2.0))
                                    .pr(px(spacing::SPACE_3))
                                    .border_l_2()
                                    .border_color(semantic_rgb(semantic::WARN_FG))
                                    .flex()
                                    .items_center()
                                    .justify_between()
                                    .gap(px(spacing::SPACE_3))
                                    .child(
                                        div()
                                            .flex()
                                            .items_center()
                                            .gap(px(spacing::SPACE_2))
                                            .min_w_0()
                                            .child(
                                                div()
                                                    .flex_shrink_0()
                                                    .font_family(typography::FONT_TABULAR_MONO)
                                                    .text_size(px(typography::TEXT_XS))
                                                    .font_weight(FontWeight::BOLD)
                                                    .text_color(semantic_rgb(semantic::WARN_FG))
                                                    .child("E2EE Recovery"),
                                            )
                                            .child(
                                                div()
                                                    .font_family(typography::FONT_UI_SANS)
                                                    .text_size(px(typography::TEXT_XS))
                                                    .text_color(mono_rgb(palette::TEXT_SECONDARY))
                                                    .overflow_hidden()
                                                    .child("Enter your Recovery Key to restore cross-signing & decrypt older history."),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .flex()
                                            .items_center()
                                            .gap(px(spacing::SPACE_2))
                                            .flex_shrink_0()
                                            .children(pending_chip)
                                            .child(
                                                mono_cta_button(
                                                    "top-recovery-enter-btn",
                                                    "Restore Key",
                                                    true,
                                                )
                                                .on_click(cx.listener(|this, _, window, cx| {
                                                    this.open_account_recovery_settings(window, cx);
                                                })),
                                            )
                                            .child(
                                                mono_ghost_button(
                                                    "top-recovery-dismiss-btn",
                                                    "Dismiss",
                                                )
                                                .on_click(cx.listener(|this, _, _, _| {
                                                    this.dispatch(
                                                        CoreCommand::DismissRecoveryBanner,
                                                    );
                                                })),
                                            ),
                                    ),
                            ),
                    ),
                    TopBannerKind::UpdateAvailable => {
                        let Some((ver, release_url, pending_restart)) = update_banner else {
                            return shell_div;
                        };
                        let ver_for_dismiss = ver.clone();
                        let badge_text = if pending_restart {
                            format!("[INSTALLED {ver}]")
                        } else {
                            format!("[UPDATE {ver}]")
                        };
                        let banner_message = if pending_restart {
                            format!(
                                "Update installed ({ver}) — restart Ratrix to finish applying."
                            )
                        } else {
                            format!(
                                "A newer Ratrix release ({ver}) is available via {}.",
                                self.toasts_and_updates.update_status.install_method_label
                            )
                        };
                        shell_div.child(
                            div()
                                .id("top-update-banner")
                                .h(px(spacing::RECOVERY_BANNER_HEIGHT))
                                .flex_shrink_0()
                                .bg(mono_rgb(palette::BG_ELEVATED))
                                .border_b_1()
                                .border_color(mono_rgb(palette::BORDER_SUBTLE))
                                .child(
                                    div()
                                        .size_full()
                                        .pl(px(spacing::SPACE_3 - 2.0))
                                        .pr(px(spacing::SPACE_3))
                                        .border_l_2()
                                        .border_color(mono_rgb(palette::BORDER_STRONG))
                                        .flex()
                                        .items_center()
                                        .justify_between()
                                        .gap(px(spacing::SPACE_3))
                                        .child(
                                            div()
                                                .flex()
                                                .items_center()
                                                .gap(px(spacing::SPACE_2))
                                                .min_w_0()
                                                .child(
                                                    div()
                                                        .flex_shrink_0()
                                                        .px(px(spacing::SPACE_2))
                                                        .py(px(spacing::SPACE_MICRO))
                                                        .bg(mono_rgb(palette::BG_BASE))
                                                        .border_1()
                                                        .border_color(mono_rgb(
                                                            palette::BORDER_STRONG,
                                                        ))
                                                        .text_color(mono_rgb(
                                                            palette::TEXT_PRIMARY,
                                                        ))
                                                        .font_family(typography::FONT_TABULAR_MONO)
                                                        .text_size(px(typography::TEXT_2XS))
                                                        .font_weight(FontWeight::BOLD)
                                                        .child(SharedString::from(badge_text)),
                                                )
                                                .child(
                                                    div()
                                                        .font_family(typography::FONT_UI_SANS)
                                                        .text_size(px(typography::TEXT_XS))
                                                        .text_color(mono_rgb(
                                                            palette::TEXT_SECONDARY,
                                                        ))
                                                        .overflow_hidden()
                                                        .child(SharedString::from(banner_message)),
                                                ),
                                        )
                                        .child(
                                            div()
                                                .flex()
                                                .items_center()
                                                .gap(px(spacing::SPACE_2))
                                                .flex_shrink_0()
                                                .children(pending_chip)
                                                .child(if pending_restart {
                                                    mono_cta_button(
                                                        "top-update-restart-btn",
                                                        "[RESTART NOW]",
                                                        true,
                                                    )
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        this.send_update_command(
                                                            UpdateUiCommand::RestartNow,
                                                        );
                                                        cx.notify();
                                                    }))
                                                    .into_any_element()
                                                } else {
                                                    mono_cta_button(
                                                        "top-update-now-btn",
                                                        "[UPDATE]",
                                                        true,
                                                    )
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        this.trigger_update_action(cx);
                                                    }))
                                                    .into_any_element()
                                                })
                                                .child(
                                                    mono_ghost_button(
                                                        "top-update-notes-btn",
                                                        "[RELEASE NOTES]",
                                                    )
                                                    .on_click(move |_, _, cx| {
                                                        cx.open_url(&release_url);
                                                    }),
                                                )
                                                .child(
                                                    mono_ghost_button(
                                                        "top-update-dismiss-btn",
                                                        "[DISMISS]",
                                                    )
                                                    .on_click(cx.listener(move |this, _, _, cx| {
                                                        this.toasts_and_updates.update_banner_dismissed_version =
                                                            Some(ver_for_dismiss.clone());
                                                        cx.notify();
                                                    })),
                                                ),
                                        ),
                                ),
                        )
                    }
                }
            })
            // Inline Ask-to-Join (knock) prompt banner when joining a knock-enabled room returned M_FORBIDDEN
            .when_some(
                self.state
                    .pending_knock_prompt
                    .clone()
                    .filter(|_| self.active_modal != Some(ActiveModal::RoomManager)),
                |shell_div, prompt| {
                    let target_knock = prompt.target.clone();
                    let via_knock = prompt.via.clone();
                    shell_div.child(
                        div()
                            .id("top-knock-prompt-banner")
                            .h(px(spacing::RECOVERY_BANNER_HEIGHT))
                            .flex_shrink_0()
                            .bg(semantic_rgb(semantic::WARN_BG))
                            .border_b_1()
                            .border_color(semantic_rgb(semantic::WARN_BORDER))
                            .child(
                                div()
                                    .size_full()
                                    .pl(px(spacing::SPACE_3 - 2.0))
                                    .pr(px(spacing::SPACE_3))
                                    .border_l_2()
                                    .border_color(semantic_rgb(semantic::WARN_FG))
                                    .flex()
                                    .items_center()
                                    .justify_between()
                                    .gap(px(spacing::SPACE_3))
                                    .child(
                                        div()
                                            .flex()
                                            .items_center()
                                            .gap(px(spacing::SPACE_2))
                                            .min_w_0()
                                            .child(
                                                div()
                                                    .flex_shrink_0()
                                                    .font_family(typography::FONT_TABULAR_MONO)
                                                    .text_size(px(typography::TEXT_XS))
                                                    .font_weight(FontWeight::BOLD)
                                                    .text_color(semantic_rgb(semantic::WARN_FG))
                                                    .child("ASK TO JOIN"),
                                            )
                                            .child(
                                                div()
                                                    .font_family(typography::FONT_UI_SANS)
                                                    .text_size(px(typography::TEXT_XS))
                                                    .text_color(mono_rgb(palette::TEXT_PRIMARY))
                                                    .overflow_hidden()
                                                    .child(SharedString::from(format!(
                                                        "{} — {}",
                                                        prompt.target, prompt.message
                                                    ))),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .flex()
                                            .items_center()
                                            .gap(px(spacing::SPACE_2))
                                            .flex_shrink_0()
                                            .child(
                                                mono_cta_button(
                                                    "top-knock-ask-btn",
                                                    "[ASK TO JOIN]",
                                                    true,
                                                )
                                                .on_click(cx.listener(move |this, _, _, _| {
                                                    this.dispatch(CoreCommand::KnockRoom {
                                                        room_id_or_alias: target_knock.clone(),
                                                        via: via_knock.clone(),
                                                        reason: None,
                                                    });
                                                })),
                                            )
                                            .child(
                                                mono_ghost_button(
                                                    "top-knock-with-reason-btn",
                                                    "[ADD REASON]",
                                                )
                                                .on_click(cx.listener(|this, _, window, cx| {
                                                    this.room_modal_form.tab =
                                                        crate::modals::room_modal::RoomModalTab::Join;
                                                    this.active_modal =
                                                        Some(ActiveModal::RoomManager);
                                                    this.room_modal_form
                                                        .focus_active_tab(window, cx);
                                                    cx.notify();
                                                })),
                                            )
                                            .child(
                                                mono_ghost_button(
                                                    "top-knock-dismiss-btn",
                                                    "[DISMISS]",
                                                )
                                                .on_click(cx.listener(|this, _, _, _| {
                                                    this.dispatch(CoreCommand::DismissKnockPrompt);
                                                })),
                                            ),
                                    ),
                            ),
                    )
                },
            )
            // Login view OR active switchable layout container
            .child(body_element)
            // Floating bottom-right monochrome toast stack (call/update/error toast above loading toast)
            .when(
                call_notice.is_some()
                    || audio_device_toast.is_some()
                    || error_toast.is_some()
                    || loading_toast.is_some()
                    || update_toast.is_some(),
                |shell_div| {
                shell_div.child(
                    div()
                        .id("floating-toast-stack")
                        .absolute()
                        .bottom(px(toast_bottom))
                        .right(px(spacing::SPACE_4))
                        .flex()
                        .flex_col()
                        .items_end()
                        .gap(px(spacing::SPACE_2))
                        .when_some(audio_device_toast, |stack, notice| {
                            let copy = audio_device_toast_copy(&notice);
                            stack.child(
                                div()
                                    .id("audio-device-toast")
                                    .max_w(px(360.0))
                                    .px(px(spacing::SPACE_3))
                                    .py(px(spacing::SPACE_2))
                                    .bg(mono_rgb(palette::BG_ELEVATED))
                                    .border_1()
                                    .border_color(mono_rgb(palette::BORDER_BRIGHT))
                                    .on_mouse_down(gpui::MouseButton::Left, |_, _, cx| {
                                        cx.stop_propagation();
                                    })
                                    .flex()
                                    .flex_col()
                                    .gap(px(spacing::SPACE_2))
                                    .child(
                                        div()
                                            .flex()
                                            .items_start()
                                            .justify_between()
                                            .gap(px(spacing::SPACE_2))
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
                                                            .px(px(spacing::SPACE_1))
                                                            .bg(mono_rgb(palette::PURE_WHITE))
                                                            .text_color(mono_rgb(palette::INVERT_FG))
                                                            .font_family(typography::FONT_TABULAR_MONO)
                                                            .text_size(px(typography::TEXT_2XS))
                                                            .font_weight(FontWeight::BOLD)
                                                            .child("[AUDIO]"),
                                                    )
                                                    .child(
                                                        div()
                                                            .min_w_0()
                                                            .flex_1()
                                                            .font_family(typography::FONT_TABULAR_MONO)
                                                            .text_size(px(typography::TEXT_XS))
                                                            .line_height(px(typography::LINE_HEIGHT_COMPACT))
                                                            .text_color(mono_rgb(palette::TEXT_PRIMARY))
                                                            .child(SharedString::from(copy.message)),
                                                    ),
                                            )
                                            .child(
                                                div()
                                                    .id("audio-device-toast-dismiss-btn")
                                                    .cursor_pointer()
                                                    .flex_shrink_0()
                                                    .w(px(18.0))
                                                    .h(px(18.0))
                                                    .flex()
                                                    .items_center()
                                                    .justify_center()
                                                    .text_color(mono_rgb(palette::TEXT_SECONDARY))
                                                    .hover(|s| {
                                                        s.bg(mono_rgb(palette::BG_HOVER))
                                                            .text_color(mono_rgb(palette::PURE_WHITE))
                                                    })
                                                    .active(|s| s.bg(mono_rgb(palette::BG_BASE)))
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        cx.stop_propagation();
                                                        this.toasts_and_updates.audio_device_toast.dismiss();
                                                        cx.notify();
                                                    }))
                                                    .child(
                                                        div()
                                                            .font_family(typography::FONT_TABULAR_MONO)
                                                            .text_size(px(typography::TEXT_XS))
                                                            .line_height(px(typography::TEXT_XS))
                                                            .child("×"),
                                                    ),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .flex()
                                            .items_center()
                                            .justify_end()
                                            .gap(px(spacing::SPACE_2))
                                            .child(
                                                div()
                                                    .id("audio-device-toast-secondary-btn")
                                                    .cursor_pointer()
                                                    .px(px(spacing::SPACE_2))
                                                    .py(px(spacing::SPACE_1))
                                                    .bg(mono_rgb(palette::BG_BASE))
                                                    .border_1()
                                                    .border_color(mono_rgb(palette::BORDER_SUBTLE))
                                                    .text_color(mono_rgb(palette::TEXT_PRIMARY))
                                                    .font_family(typography::FONT_TABULAR_MONO)
                                                    .text_size(px(typography::TEXT_2XS))
                                                    .font_weight(FontWeight::BOLD)
                                                    .hover(|s| {
                                                        s.bg(mono_rgb(palette::BG_HOVER))
                                                            .border_color(mono_rgb(palette::BORDER_BRIGHT))
                                                    })
                                                    .active(|s| s.bg(mono_rgb(palette::BG_VOID)))
                                                    .on_click(cx.listener(|this, _, window, cx| {
                                                        cx.stop_propagation();
                                                        this.handle_audio_device_toast_action(
                                                            AudioDeviceToastAction::Secondary,
                                                            window,
                                                            cx,
                                                        );
                                                    }))
                                                    .child(copy.secondary_label),
                                            )
                                            .child(
                                                div()
                                                    .id("audio-device-toast-primary-btn")
                                                    .cursor_pointer()
                                                    .px(px(spacing::SPACE_2))
                                                    .py(px(spacing::SPACE_1))
                                                    .bg(mono_rgb(palette::PURE_WHITE))
                                                    .border_1()
                                                    .border_color(mono_rgb(palette::PURE_WHITE))
                                                    .text_color(mono_rgb(palette::INVERT_FG))
                                                    .font_family(typography::FONT_TABULAR_MONO)
                                                    .text_size(px(typography::TEXT_2XS))
                                                    .font_weight(FontWeight::BOLD)
                                                    .hover(|s| {
                                                        s.bg(mono_rgb(palette::TEXT_PRIMARY))
                                                    })
                                                    .active(|s| s.bg(mono_rgb(palette::TEXT_SECONDARY)))
                                                    .on_click(cx.listener(|this, _, window, cx| {
                                                        cx.stop_propagation();
                                                        this.handle_audio_device_toast_action(
                                                            AudioDeviceToastAction::Primary,
                                                            window,
                                                            cx,
                                                        );
                                                    }))
                                                    .child(copy.primary_label),
                                            ),
                                    ),
                            )
                        })
                        .when_some(call_notice, |stack, notice_msg| {
                            stack.child(
                                div()
                                    .id("call-notice-toast")
                                    .max_w(px(360.0))
                                    .px(px(spacing::SPACE_3))
                                    .py(px(spacing::SPACE_2))
                                    .bg(mono_rgb(palette::BG_ELEVATED))
                                    .border_1()
                                    .border_color(mono_rgb(palette::BORDER_BRIGHT))
                                    .on_mouse_down(gpui::MouseButton::Left, |_, _, cx| {
                                        cx.stop_propagation();
                                    })
                                    .flex()
                                    .items_start()
                                    .justify_between()
                                    .gap(px(spacing::SPACE_2))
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
                                                    .px(px(spacing::SPACE_1))
                                                    .bg(mono_rgb(palette::PURE_WHITE))
                                                    .text_color(mono_rgb(palette::INVERT_FG))
                                                    .font_family(typography::FONT_TABULAR_MONO)
                                                    .text_size(px(typography::TEXT_2XS))
                                                    .font_weight(FontWeight::BOLD)
                                                    .child("[CALL]"),
                                            )
                                            .child(
                                                div()
                                                    .min_w_0()
                                                    .flex_1()
                                                    .font_family(typography::FONT_TABULAR_MONO)
                                                    .text_size(px(typography::TEXT_XS))
                                                    .line_height(px(typography::LINE_HEIGHT_COMPACT))
                                                    .text_color(mono_rgb(palette::TEXT_PRIMARY))
                                                    .child(SharedString::from(notice_msg)),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .id("call-notice-dismiss-btn")
                                            .cursor_pointer()
                                            .flex_shrink_0()
                                            .w(px(18.0))
                                            .h(px(18.0))
                                            .flex()
                                            .items_center()
                                            .justify_center()
                                            .text_color(mono_rgb(palette::TEXT_SECONDARY))
                                            .hover(|s| {
                                                s.bg(mono_rgb(palette::BG_HOVER))
                                                    .text_color(mono_rgb(palette::PURE_WHITE))
                                            })
                                            .active(|s| s.bg(mono_rgb(palette::BG_BASE)))
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                cx.stop_propagation();
                                                this.dismiss_call_notice(cx);
                                            }))
                                            .child(
                                                div()
                                                    .font_family(typography::FONT_TABULAR_MONO)
                                                    .text_size(px(typography::TEXT_XS))
                                                    .line_height(px(typography::TEXT_XS))
                                                    .child("×"),
                                            ),
                                    ),
                            )
                        })
                        .when_some(update_toast, |stack, info_msg| {
                            stack.child(
                                div()
                                    .id("update-status-toast")
                                    .max_w(px(360.0))
                                    .px(px(spacing::SPACE_3))
                                    .py(px(spacing::SPACE_2))
                                    .bg(mono_rgb(palette::BG_ELEVATED))
                                    .border_1()
                                    .border_color(mono_rgb(palette::BORDER_BRIGHT))
                                    .on_mouse_down(gpui::MouseButton::Left, |_, _, cx| {
                                        cx.stop_propagation();
                                    })
                                    .flex()
                                    .items_start()
                                    .justify_between()
                                    .gap(px(spacing::SPACE_2))
                                    .child(
                                        div()
                                            .min_w_0()
                                            .flex_1()
                                            .pt(px(spacing::SPACE_MICRO))
                                            .font_family(typography::FONT_TABULAR_MONO)
                                            .text_size(px(typography::TEXT_XS))
                                            .line_height(px(typography::LINE_HEIGHT_COMPACT))
                                            .text_color(mono_rgb(palette::TEXT_PRIMARY))
                                            .child(SharedString::from(info_msg)),
                                    )
                                    .child(
                                        div()
                                            .id("update-toast-dismiss-btn")
                                            .cursor_pointer()
                                            .flex_shrink_0()
                                            .w(px(18.0))
                                            .h(px(18.0))
                                            .flex()
                                            .items_center()
                                            .justify_center()
                                            .text_color(mono_rgb(palette::TEXT_SECONDARY))
                                            .hover(|s| {
                                                s.bg(mono_rgb(palette::BG_HOVER))
                                                    .text_color(mono_rgb(palette::PURE_WHITE))
                                            })
                                            .active(|s| s.bg(mono_rgb(palette::BG_BASE)))
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                cx.stop_propagation();
                                                this.toasts_and_updates.update_toast = None;
                                                cx.notify();
                                            }))
                                            .child(
                                                div()
                                                    .font_family(typography::FONT_TABULAR_MONO)
                                                    .text_size(px(typography::TEXT_XS))
                                                    .line_height(px(typography::TEXT_XS))
                                                    .child("×"),
                                            ),
                                    ),
                            )
                        })
                        .when_some(error_toast, |stack, err_msg| {
                            let err_for_dismiss = err_msg.clone();
                            stack.child(
                                div()
                                    .id("error-status-toast")
                                    .max_w(px(340.0))
                                    .px(px(spacing::SPACE_3))
                                    .py(px(spacing::SPACE_2))
                                    .bg(semantic_rgb(semantic::DANGER_BG))
                                    .border_1()
                                    .border_color(semantic_rgb(semantic::DANGER_BORDER))
                                    .on_mouse_down(gpui::MouseButton::Left, |_, _, cx| {
                                        cx.stop_propagation();
                                    })
                                    .flex()
                                    .items_start()
                                    .justify_between()
                                    .gap(px(spacing::SPACE_2))
                                    .child(
                                        div()
                                            .min_w_0()
                                            .flex_1()
                                            .pt(px(spacing::SPACE_MICRO))
                                            .flex()
                                            .items_start()
                                            .gap(px(spacing::SPACE_1))
                                            .child(
                                                div()
                                                    .flex_shrink_0()
                                                    .font_family(typography::FONT_TABULAR_MONO)
                                                    .text_size(px(typography::TEXT_XS))
                                                    .line_height(px(typography::LINE_HEIGHT_COMPACT))
                                                    .font_weight(FontWeight::BOLD)
                                                    .text_color(semantic_rgb(semantic::DANGER_FG))
                                                    .child("[ERROR]"),
                                            )
                                            .child(
                                                div()
                                                    .min_w_0()
                                                    .flex_1()
                                                    .font_family(typography::FONT_TABULAR_MONO)
                                                    .text_size(px(typography::TEXT_XS))
                                                    .line_height(px(typography::LINE_HEIGHT_COMPACT))
                                                    .text_color(mono_rgb(palette::TEXT_PRIMARY))
                                                    .child(SharedString::from(err_msg)),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .id("error-toast-dismiss-btn")
                                            .cursor_pointer()
                                            .flex_shrink_0()
                                            .w(px(18.0))
                                            .h(px(18.0))
                                            .flex()
                                            .items_center()
                                            .justify_center()
                                            .text_color(mono_rgb(palette::TEXT_SECONDARY))
                                            .hover(|s| {
                                                s.bg(mono_rgb(palette::BG_HOVER))
                                                    .text_color(mono_rgb(palette::PURE_WHITE))
                                            })
                                            .active(|s| s.bg(mono_rgb(palette::BG_BASE)))
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                cx.stop_propagation();
                                                this.toasts_and_updates.error_toast.dismiss(&err_for_dismiss);
                                                this.desktop_error_notice = None;
                                                this.dispatch(CoreCommand::DismissError);
                                                cx.notify();
                                            }))
                                            .child(
                                                div()
                                                    .font_family(typography::FONT_TABULAR_MONO)
                                                    .text_size(px(typography::TEXT_XS))
                                                    .line_height(px(typography::TEXT_XS))
                                                    .child("×"),
                                            ),
                                    ),
                            )
                        })
                        .when_some(loading_toast, |stack, status_text| {
                            stack.child(
                                div()
                                    .id("loading-status-toast")
                                    .max_w(px(320.0))
                                    .px(px(spacing::SPACE_3))
                                    .py(px(spacing::SPACE_2))
                                    .bg(mono_rgb(palette::BG_ELEVATED))
                                    .border_1()
                                    .border_color(mono_rgb(palette::BORDER_STRONG))
                                    .on_mouse_down(gpui::MouseButton::Left, |_, _, cx| {
                                        cx.stop_propagation();
                                    })
                                    .flex()
                                    .items_start()
                                    .justify_between()
                                    .gap(px(spacing::SPACE_2))
                                    .child(
                                        div()
                                            .min_w_0()
                                            .flex_1()
                                            .pt(px(spacing::SPACE_MICRO))
                                            .font_family(typography::FONT_TABULAR_MONO)
                                            .text_size(px(typography::TEXT_XS))
                                            .line_height(px(typography::LINE_HEIGHT_COMPACT))
                                            .text_color(mono_rgb(palette::TEXT_PRIMARY))
                                            .child(SharedString::from(status_text)),
                                    )
                                    .child(
                                        div()
                                            .id("loading-toast-dismiss-btn")
                                            .cursor_pointer()
                                            .flex_shrink_0()
                                            .w(px(18.0))
                                            .h(px(18.0))
                                            .flex()
                                            .items_center()
                                            .justify_center()
                                            .text_color(mono_rgb(palette::TEXT_SECONDARY))
                                            .hover(|s| {
                                                s.bg(mono_rgb(palette::BG_HOVER))
                                                    .text_color(mono_rgb(palette::PURE_WHITE))
                                            })
                                            .active(|s| s.bg(mono_rgb(palette::BG_BASE)))
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                cx.stop_propagation();
                                                this.dispatch(CoreCommand::DismissLoadingToast);
                                            }))
                                            .child(
                                                div()
                                                    .font_family(typography::FONT_TABULAR_MONO)
                                                    .text_size(px(typography::TEXT_XS))
                                                    .line_height(px(typography::TEXT_XS))
                                                    .child("×"),
                                            ),
                                    ),
                            )
                        }),
                )
            })
            // Floating Encoder Rack / Audio Mixer / Soundboard overlay
            .children(encoder_rack_overlay)
            // Compact live mid-stream Screenshare Audio Sources popover
            .children(screenshare_audio_popover_overlay)
            // Optional sharp Neo-Brutalist modal overlay
            .children(modal_overlay)
            // Quick-Share Defaults overlay (floats cleanly above Settings or Encoder Rack)
            .children(quick_share_modal_overlay)
            // Optional compact monochrome User Profile Card overlay
            .children(user_profile_overlay)
            // Optional monochrome right-click context menu for local screenshare preview
            .children(local_preview_ctx_overlay)
            // Optional monochrome right-click context menu for main-stage remote screenshare
            .children(remote_stream_ctx_overlay)
            // Optional monochrome right-click context menu for sidebar rooms & DMs
            .children(sidebar_room_ctx_overlay)
            // Optional monochrome [...] Room Actions popover
            .children(room_header_actions_overlay)
            // Optional monochrome [*] Space Actions popover
            .children(space_header_actions_overlay)
            // Optional monochrome Voice Connection Details popover
            .children(voice_details_overlay)
            // Optional monochrome Bottom-Left Profile & Status Selector popover
            .children(profile_popover_overlay)
            // Optional monochrome Per-User Volume Mixer popover
            .children(participant_mixer_overlay)
            // Optional monochrome Room Member Action popover
            .children(member_action_overlay)
            // Optional monochrome Pinned Messages popover
            .children(pinned_popover_overlay)
            // Optional monochrome other-device call takeover confirmation dialog
            .children(takeover_prompt_overlay)
            // Optional full-viewport monochrome Image Lightbox overlay (topmost layer)
            .children(lightbox_overlay)
    }
}

fn render_call_takeover_confirm_modal(
    shell: &RatrixShell,
    prompt: &UiCallTakeoverPrompt,
    cx: &mut Context<RatrixShell>,
) -> gpui::AnyElement {
    let room_name = shell
        .state
        .rooms
        .iter()
        .find(|r| r.id == prompt.room_id)
        .map(|r| r.name.clone())
        .filter(|n| !n.trim().is_empty())
        .unwrap_or_else(|| prompt.room_id.clone());
    let devices_line = if prompt.other_device_ids.is_empty() {
        None
    } else {
        Some(format!(
            "Active device(s): {}",
            prompt.other_device_ids.join(", ")
        ))
    };
    let room_id_confirm = prompt.room_id.clone();

    div()
        .id("call-takeover-confirm-backdrop")
        .occlude()
        .absolute()
        .inset_0()
        .bg(modal_scrim_bg())
        .flex()
        .items_center()
        .justify_center()
        .px(px(spacing::SPACE_4))
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(|this, _, _, cx| {
                this.cancel_takeover_call(cx);
            }),
        )
        .child(
            div()
                .id("call-takeover-confirm-modal")
                .w(px(460.0))
                .max_w_full()
                .bg(mono_rgb(palette::BG_ELEVATED))
                .border_1()
                .border_color(mono_rgb(palette::BORDER_BRIGHT))
                .shadow(tactile_hard_shadow(palette::BORDER_STRONG))
                .p(px(spacing::SPACE_4))
                .flex()
                .flex_col()
                .gap(px(spacing::SPACE_3))
                .on_mouse_down(MouseButton::Left, |_, _, cx| {
                    cx.stop_propagation();
                })
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(px(spacing::SPACE_2))
                        .child(
                            div()
                                .px(px(spacing::SPACE_1))
                                .bg(mono_rgb(palette::PURE_WHITE))
                                .text_color(mono_rgb(palette::INVERT_FG))
                                .font_family(typography::FONT_TABULAR_MONO)
                                .text_size(px(typography::TEXT_2XS))
                                .font_weight(FontWeight::BOLD)
                                .child("[CALL ACTIVE ON ANOTHER DEVICE]"),
                        )
                        .child(
                            div()
                                .font_family(typography::FONT_TABULAR_MONO)
                                .text_size(px(typography::TEXT_XS))
                                .text_color(mono_rgb(palette::TEXT_MUTED))
                                .truncate()
                                .child(SharedString::from(room_name)),
                        ),
                )
                .child(
                    div()
                        .font_family(typography::FONT_UI_SANS)
                        .text_size(px(typography::TEXT_SM))
                        .text_color(mono_rgb(palette::PURE_WHITE))
                        .child(SharedString::from(prompt.message.clone())),
                )
                .when_some(devices_line, |col, dev_str| {
                    col.child(
                        div()
                            .font_family(typography::FONT_TABULAR_MONO)
                            .text_size(px(typography::TEXT_XS))
                            .text_color(mono_rgb(palette::TEXT_SECONDARY))
                            .child(SharedString::from(dev_str)),
                    )
                })
                .child(
                    div()
                        .font_family(typography::FONT_UI_SANS)
                        .text_size(px(typography::TEXT_XS))
                        .text_color(mono_rgb(palette::TEXT_MUTED))
                        .child("Taking over will connect this device and yield the call on the other device."),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_end()
                        .gap(px(spacing::SPACE_2))
                        .child(
                            mono_ghost_button("call-takeover-cancel-btn", "Cancel")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.cancel_takeover_call(cx);
                                })),
                        )
                        .child(
                            mono_cta_button(
                                "call-takeover-confirm-btn",
                                "Take Over Call",
                                true,
                            )
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.confirm_takeover_call(room_id_confirm.clone(), cx);
                            })),
                        ),
                ),
        )
        .into_any_element()
}
