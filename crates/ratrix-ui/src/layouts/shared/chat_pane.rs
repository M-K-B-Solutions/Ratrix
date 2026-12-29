//! Shared room chat pane: header, call stage host, virtualized timeline container, and composer.

use std::time::Instant;

use gpui::{
    div, list, prelude::*, px, AnyElement, Context, CursorStyle, ExternalPaths, FontWeight,
    MouseButton, MouseDownEvent, SharedString, Window,
};
use ratrix_core::{
    format_typing_summary,
    state::{current_unix_ms, REMOTE_TYPING_EXPIRY_TTL},
    CoreCommand, DeliveryState, LayoutMode, RoomKind,
};
use ratrix_theme::{borders, palette, semantic, spacing, typography};

use crate::{
    composer_state::{
        format_attachment_size, format_image_dimensions, format_voice_note_timer,
        is_composer_send_blocked, ActiveVoiceNoteRecording, COMPOSER_NO_SEND_PERMISSION_MESSAGE,
        VOICE_NOTE_MAX_DURATION_MS,
    },
    desktop_bridge::StagedAttachment,
    shell::RatrixShell,
    style::{
        call_connection_semantic_hue, classify_call_quality, modal_scrim_bg, mono_call_e2ee_badge,
        mono_composer_action, mono_cta_button, mono_disabled_button, mono_ghost_button,
        mono_inline_action, mono_rgb, mono_secondary_header_toggle, mono_toggle_button,
        semantic_danger_button, semantic_rgb, tactile_hard_shadow,
    },
    timeline_state::{
        classify_row_date_divider_in_slice, classify_row_grouping_with_divider,
        derive_monogram_initials, should_show_unread_divider_before, LoadOlderControlState,
    },
    views::{
        call_stage::{
            render_call_stage, render_compact_audio_call_bar, resolve_chat_pane_active_call_banner,
            share_audio_toggle_label, CallStagePresentation,
        },
        emoji_picker::{render_emoji_picker_popover, PickerTarget},
        members_panel::{render_members_panel, MEMBERS_PANEL_WIDTH},
        search_and_pins::{render_search_panel, SEARCH_PANEL_WIDTH},
        soundboard_panel::render_soundboard_panel,
        thread_drawer::render_thread_drawer,
    },
};

use super::*;

/// Returns `true` when inline `[RETRY]` / `[DISMISS]` actions should be offered for a message.
pub const fn show_failed_message_actions(delivery: &DeliveryState) -> bool {
    matches!(delivery, DeliveryState::Failed { .. })
}

fn render_composer_error_banner(err_msg: String, cx: &mut Context<RatrixShell>) -> AnyElement {
    div()
        .w_full()
        .px(px(spacing::SPACE_2))
        .py(px(spacing::SPACE_1))
        .bg(semantic_rgb(semantic::DANGER_BG))
        .border_b_1()
        .border_color(semantic_rgb(semantic::DANGER_BORDER))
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
                .flex_1()
                .child(
                    div()
                        .flex_shrink_0()
                        .font_family(typography::FONT_TABULAR_MONO)
                        .text_size(px(typography::TEXT_2XS))
                        .font_weight(FontWeight::BOLD)
                        .text_color(semantic_rgb(semantic::DANGER_FG))
                        .child("[ERROR]"),
                )
                .child(
                    div()
                        .min_w_0()
                        .flex_1()
                        .truncate()
                        .font_family(typography::FONT_TABULAR_MONO)
                        .text_size(px(typography::TEXT_XS))
                        .text_color(mono_rgb(palette::TEXT_PRIMARY))
                        .child(SharedString::from(err_msg)),
                ),
        )
        .child(
            mono_inline_action("composer-dismiss-error-btn", "×")
                .flex_shrink_0()
                .on_click(cx.listener(|this, _, _, cx| {
                    this.dismiss_composer_error(cx);
                })),
        )
        .into_any_element()
}

fn render_staged_attachments_tray(
    shell: &mut RatrixShell,
    room_id: &str,
    items: &[StagedAttachment],
    cx: &mut Context<RatrixShell>,
) -> AnyElement {
    let room_id_clear = room_id.to_owned();
    let show_clear_all = items.len() >= 2;
    let cards: Vec<AnyElement> = items
        .iter()
        .map(|item| {
            let room_for_rm = room_id.to_owned();
            let id_for_rm = item.id.clone();
            let kind_badge = if item.is_image { "[IMG]" } else { "[FILE]" };
            let size_label = format_attachment_size(item.size_bytes);
            let meta_label = match format_image_dimensions(item.width, item.height) {
                Some(dims) => format!("{dims} · {size_label}"),
                None => size_label,
            };
            let staged_thumb_key = format!("staged::{}", item.id);
            let leading_preview: AnyElement = if item.is_image {
                if let crate::media_assets::MediaAssetView::Ready(render_img) =
                    shell.private_image_assets.lookup(&staged_thumb_key)
                {
                    div()
                        .w(px(32.0))
                        .h(px(32.0))
                        .flex_shrink_0()
                        .bg(mono_rgb(palette::BG_VOID))
                        .border_1()
                        .border_color(mono_rgb(palette::BORDER_SUBTLE))
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(
                            gpui::img(gpui::ImageSource::Render(render_img.clone()))
                                .id(SharedString::from(format!("staged-thumb-{}", item.id)))
                                .w(px(30.0))
                                .h(px(30.0))
                                .object_fit(gpui::ObjectFit::Cover),
                        )
                        .into_any_element()
                } else {
                    div()
                        .flex_shrink_0()
                        .font_family(typography::FONT_TABULAR_MONO)
                        .text_size(px(typography::TEXT_2XS))
                        .font_weight(FontWeight::BOLD)
                        .text_color(mono_rgb(palette::PURE_WHITE))
                        .child(kind_badge)
                        .into_any_element()
                }
            } else {
                div()
                    .flex_shrink_0()
                    .font_family(typography::FONT_TABULAR_MONO)
                    .text_size(px(typography::TEXT_2XS))
                    .font_weight(FontWeight::BOLD)
                    .text_color(mono_rgb(palette::PURE_WHITE))
                    .child(kind_badge)
                    .into_any_element()
            };

            div()
                .id(SharedString::from(format!("staged-card-{}", item.id)))
                .px(px(spacing::SPACE_2))
                .py(px(spacing::SPACE_1))
                .bg(mono_rgb(palette::BG_BASE))
                .border_1()
                .border_color(mono_rgb(palette::BORDER_STRONG))
                .flex()
                .items_center()
                .gap(px(spacing::SPACE_2))
                .max_w(px(280.0))
                .child(leading_preview)
                .child(
                    div()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .child(
                            div()
                                .min_w_0()
                                .truncate()
                                .font_family(typography::FONT_TABULAR_MONO)
                                .text_size(px(typography::TEXT_XS))
                                .font_weight(FontWeight::BOLD)
                                .text_color(mono_rgb(palette::TEXT_PRIMARY))
                                .child(SharedString::from(item.filename.clone())),
                        )
                        .child(
                            div()
                                .font_family(typography::FONT_TABULAR_MONO)
                                .text_size(px(typography::TEXT_2XS))
                                .text_color(mono_rgb(palette::TEXT_MUTED))
                                .child(SharedString::from(meta_label)),
                        ),
                )
                .child(
                    mono_inline_action(
                        SharedString::from(format!("staged-remove-{}", item.id)),
                        "×",
                    )
                    .flex_shrink_0()
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.remove_staged_attachment(&room_for_rm, &id_for_rm, cx);
                    })),
                )
                .into_any_element()
        })
        .collect();

    div()
        .w_full()
        .px(px(spacing::SPACE_2))
        .py(px(spacing::SPACE_1))
        .bg(mono_rgb(palette::BG_ELEVATED))
        .border_b_1()
        .border_color(mono_rgb(palette::BORDER_SUBTLE))
        .flex()
        .flex_wrap()
        .items_center()
        .gap(px(spacing::SPACE_2))
        .children(cards)
        .when(show_clear_all, |tray| {
            tray.child(
                mono_ghost_button("composer-clear-staged-btn", "[CLEAR ALL]")
                    .px(px(spacing::SPACE_2))
                    .py(px(spacing::SPACE_MICRO))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.clear_staged_attachments(&room_id_clear, cx);
                    })),
            )
        })
        .into_any_element()
}

fn render_voice_note_recording_bar(
    recording: &ActiveVoiceNoteRecording,
    active_room_id: &str,
    compact_drawer_mode: bool,
    cx: &mut Context<RatrixShell>,
) -> AnyElement {
    let timer_label = format_voice_note_timer(recording.elapsed_ms, VOICE_NOTE_MAX_DURATION_MS);
    let bars_to_render: usize = if compact_drawer_mode { 16 } else { 28 };
    let pad_count = bars_to_render.saturating_sub(recording.preview_bars.len());
    let mut bar_heights = vec![2.0_f32; pad_count];
    let start_idx = recording.preview_bars.len().saturating_sub(bars_to_render);
    for &lvl in &recording.preview_bars[start_idx..] {
        let clamped = if lvl.is_finite() {
            lvl.clamp(0.0, 1.0)
        } else {
            0.0
        };
        bar_heights.push(2.0 + clamped * 16.0);
    }

    let bars_el: Vec<AnyElement> = bar_heights
        .into_iter()
        .map(|h| {
            div()
                .w(px(2.0))
                .h(px(h))
                .flex_shrink_0()
                .bg(mono_rgb(palette::PURE_WHITE))
                .into_any_element()
        })
        .collect();

    let locked_other_room = recording.room_id != active_room_id;

    div()
        .w_full()
        .min_w_0()
        .px(px(spacing::SPACE_2))
        .py(px(spacing::SPACE_1))
        .bg(mono_rgb(palette::BG_ELEVATED))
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
                .flex_1()
                .child(
                    div()
                        .px(px(spacing::SPACE_1))
                        .py(px(1.0))
                        .bg(mono_rgb(palette::PURE_WHITE))
                        .text_color(mono_rgb(palette::INVERT_FG))
                        .font_family(typography::FONT_TABULAR_MONO)
                        .text_size(px(typography::TEXT_2XS))
                        .font_weight(FontWeight::BOLD)
                        .flex_shrink_0()
                        .child("[● REC]"),
                )
                .child(
                    div()
                        .font_family(typography::FONT_TABULAR_MONO)
                        .text_size(px(typography::TEXT_XS))
                        .font_weight(FontWeight::BOLD)
                        .text_color(mono_rgb(palette::PURE_WHITE))
                        .flex_shrink_0()
                        .child(SharedString::from(timer_label)),
                )
                .when(locked_other_room, |row| {
                    row.child(
                        div()
                            .font_family(typography::FONT_TABULAR_MONO)
                            .text_size(px(typography::TEXT_2XS))
                            .text_color(mono_rgb(palette::TEXT_MUTED))
                            .truncate()
                            .child("(locked to origin room)"),
                    )
                })
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(2.0))
                        .h(px(20.0))
                        .overflow_hidden()
                        .children(bars_el),
                ),
        )
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(spacing::SPACE_1))
                .flex_shrink_0()
                .child(
                    mono_ghost_button("voice-rec-cancel-btn", "[CANCEL]")
                        .px(px(spacing::SPACE_2))
                        .py(px(spacing::SPACE_MICRO))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.cancel_voice_note_recording(cx);
                        })),
                )
                .child(
                    mono_cta_button(
                        "voice-rec-stop-send-btn",
                        if recording.stopping {
                            "[SENDING...]"
                        } else {
                            "[STOP & SEND]"
                        },
                        !recording.stopping,
                    )
                    .px(px(spacing::SPACE_2))
                    .py(px(spacing::SPACE_MICRO))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.stop_and_send_voice_note(cx);
                    })),
                ),
        )
        .into_any_element()
}

/// Renders the active room header, virtualized open unboxed message stream (with replies,
/// threads, reactions, and encrypted attachments), optional Thread Drawer, and composer bar.
pub fn render_room_chat_pane(
    shell: &mut RatrixShell,
    compact_drawer_mode: bool,
    window: &Window,
    cx: &mut Context<RatrixShell>,
) -> AnyElement {
    let state = shell.state_arc();
    let active_room_id = state.active_room_id.clone();
    let focused_thread = state.active_thread_root_id.clone();
    let members_button_label = match state.room_members_for(&active_room_id) {
        Some(snap) => format!("Members ({})", snap.members.len()),
        None => "Members".to_owned(),
    };
    let pinned_count = state
        .room_pinned_for(&active_room_id)
        .map_or(0, |s| s.pinned_event_ids.len());
    let pinned_button_label = if pinned_count > 0 {
        format!("Pinned ({pinned_count})")
    } else {
        "Pinned".to_owned()
    };

    if compact_drawer_mode && focused_thread.is_some() {
        return render_thread_drawer(shell, true, window, cx);
    }
    if compact_drawer_mode && shell.members_panel_open && !active_room_id.is_empty() {
        return render_members_panel(shell, true, window, cx);
    }
    if compact_drawer_mode && shell.search_panel_open && !active_room_id.is_empty() {
        return render_search_panel(shell, true, window, cx);
    }

    let (
        room_header_label,
        room_name,
        dm_peer_mxid,
        dm_peer_target_mxid,
        room_topic,
        is_direct,
        is_voice,
        is_invited,
        is_encrypted,
    ) = match state.active_room() {
        Some(room) => {
            let dm_target = if room.is_direct {
                room.dm_peer_mxid.clone()
            } else {
                None
            };
            let dm_mxid = dm_target.clone().filter(|mxid| mxid != &room.name);
            (
                format_room_label(room),
                room.name.clone(),
                dm_mxid,
                dm_target,
                room.topic.clone(),
                room.is_direct,
                room.kind == RoomKind::Voice,
                room.is_invited,
                room.is_encrypted,
            )
        }
        None => (
            "# unselected".to_owned(),
            "unselected".to_owned(),
            None,
            None,
            String::new(),
            false,
            false,
            false,
            true,
        ),
    };

    let dm_peer_status = (!active_room_id.is_empty())
        .then(|| state.dm_peer_status(&active_room_id))
        .flatten();
    let dm_peer_label = if room_name.trim().is_empty() {
        dm_peer_target_mxid.as_deref().unwrap_or("peer")
    } else {
        room_name.trim()
    };
    let dm_peer_notice = if is_invited {
        None
    } else {
        format_dm_peer_status_notice(is_direct, dm_peer_label, dm_peer_status)
    };
    let composer_send_blocked = is_composer_send_blocked(is_invited, is_direct, dm_peer_status);
    let can_send_in_room =
        active_room_id.is_empty() || state.can_send_messages_in_room(&active_room_id);
    let chat_bulk_redact_report = (!shell.members_panel_open)
        .then(|| {
            state
                .last_bulk_redact_report
                .as_ref()
                .filter(|r| r.room_id == active_room_id)
                .cloned()
        })
        .flatten();

    let dm_avatar_url = if is_direct {
        dm_peer_target_mxid
            .as_deref()
            .and_then(|peer_mxid| {
                resolve_sender_avatar_url(&state, &active_room_id, peer_mxid).map(str::to_owned)
            })
            .or_else(|| {
                state
                    .room_settings
                    .get(&active_room_id)
                    .and_then(|s| s.avatar_url.clone())
            })
    } else {
        None
    };

    let is_authenticated = state.auth.user_id().is_some();
    let own_user_id = state.auth.user_id().map(str::to_owned);
    let main_items_empty = state.main_timeline_for_active_room().is_empty();

    let (has_more_back, loading_back) = state
        .room_timeline(&active_room_id)
        .map(|tl| (tl.has_more_back, tl.loading_back))
        .unwrap_or((false, false));
    let load_older_control = LoadOlderControlState::from_room_state(
        &active_room_id,
        is_invited,
        has_more_back,
        loading_back,
    );

    let reply_banner = state.active_reply_to_id.as_ref().map(|reply_id| {
        let found = state
            .room_timeline(&active_room_id)
            .and_then(|tl| tl.items.iter().find(|i| i.event_id == *reply_id));
        let target_sender = found
            .map(|i| i.display_sender())
            .unwrap_or_else(|| "event".to_owned());
        let snippet = found
            .map(|i| i.payload.short_snippet())
            .unwrap_or_else(|| reply_id.clone());
        (target_sender, snippet)
    });

    let right_panel_width_px = if compact_drawer_mode {
        0.0
    } else if focused_thread.is_some() {
        spacing::THREAD_DRAWER_WIDTH
    } else if shell.members_panel_open && !active_room_id.is_empty() {
        MEMBERS_PANEL_WIDTH
    } else if shell.search_panel_open && !active_room_id.is_empty() {
        SEARCH_PANEL_WIDTH
    } else {
        0.0
    };
    let shell_entity = cx.entity().downgrade();
    let main_list_element = list(shell.main_timeline_list.clone(), move |ix, window, cx| {
        let Some(shell_ent) = shell_entity.upgrade() else {
            return div().into_any_element();
        };
        let viewport_width_px = f32::from(window.viewport_size().width);
        shell_ent.update(cx, |shell, cx| {
            let items = shell.state().main_timeline_for_active_room();
            let Some(&item) = items.get(ix) else {
                return div().into_any_element();
            };
            let prev = ix.checked_sub(1).and_then(|p| items.get(p).copied());
            let date_divider = classify_row_date_divider_in_slice(&items, ix);
            let unread_after = shell
                .state()
                .room_read_state_for(&item.room_id)
                .and_then(|rs| rs.unread_divider_after_event_id.as_deref());
            let show_unread_divider =
                should_show_unread_divider_before(prev.map(|p| p.event_id.as_str()), unread_after);
            let grouping = classify_row_grouping_with_divider(
                ix,
                prev,
                item,
                false,
                ix > 0 && (date_divider.is_some() || show_unread_divider),
            );
            let available_content_width_px = estimate_timeline_content_width_px(
                viewport_width_px,
                shell.state().layout,
                compact_drawer_mode,
                false,
                shell.layout_b_drawer_width_px,
                right_panel_width_px,
            );
            let item_owned = item.clone();
            render_timeline_event_row_inner(
                shell,
                &item_owned,
                grouping,
                date_divider.as_deref(),
                show_unread_divider,
                own_user_id.as_deref(),
                false,
                compact_drawer_mode,
                available_content_width_px,
                cx,
            )
        })
    })
    .flex_1()
    .min_h_0()
    .w_full()
    .px(px(spacing::SPACE_3))
    .py(px(spacing::SPACE_2));

    let room_id_for_paginate = active_room_id.clone();
    let room_id_for_join = active_room_id.clone();
    let room_id_for_decline = active_room_id.clone();
    let room_id_for_attach = active_room_id.clone();
    let room_id_for_drop = active_room_id.clone();
    let composer_focused = shell.composer_input.read(cx).is_focused(window);
    let composer_text_empty = shell.composer_input.read(cx).text().trim().is_empty();
    let staged_items = shell.staged_attachments.for_room(&active_room_id).to_vec();
    let has_staged_attachments = !staged_items.is_empty();
    let can_send_composer = !composer_text_empty || has_staged_attachments;
    let active_voice_recording = shell.voice_note_recorder.active.clone();
    let composer_error = shell
        .composer_error_notice
        .clone()
        .or_else(|| shell.voice_note_recorder.error.clone());
    let has_composer_error = composer_error.is_some();
    let has_reply_banner = reply_banner.is_some();
    let main_picker_open = shell.emoji_picker.open_target == Some(PickerTarget::Main);

    let rtc_snapshot = shell.rtc_state_arc();
    let now_ms = current_unix_ms();
    let call_active = rtc_snapshot.connection.is_active();
    let active_call_member_count = if active_room_id.is_empty() {
        0
    } else {
        state.active_call_member_count_at(&active_room_id, now_ms)
    };
    let stage_split_ratio = clamp_stage_split_ratio(shell.stage_split_ratio);
    let viewport_h_px = f32::from(window.viewport_size().height);
    let est_split_container_h = (viewport_h_px - 180.0).max(240.0);
    let call_vis = CallUiVisibility::compute_with_media(
        state.layout,
        call_active,
        shell.call_stage_override,
        shell.has_active_call_video(),
        &active_room_id,
        rtc_snapshot.active_room_id.as_deref(),
        is_voice,
    );
    let stage_presentation = if compact_drawer_mode || matches!(state.layout, LayoutMode::LayoutB) {
        CallStagePresentation::Hidden
    } else {
        call_vis.call_stage_presentation
    };
    let call_room_label = resolve_call_room_display_name(
        &state,
        rtc_snapshot
            .active_room_id
            .as_deref()
            .filter(|_| call_active),
    );
    let active_call_banner_data =
        resolve_chat_pane_active_call_banner(state.active_room(), &state, &rtc_snapshot, now_ms);
    let active_call_banner_el = if !compact_drawer_mode && !call_vis.show_top_voice_banner {
        active_call_banner_data.as_ref().map(|banner| {
            let join_room_id = banner.room_id.clone();
            let avatar_chips: Vec<AnyElement> = banner
                .participants
                .iter()
                .take(4)
                .map(|p| {
                    render_avatar_or_monogram(
                        shell,
                        SharedString::from(format!(
                            "chat-call-banner-avatar-{}-{}",
                            banner.room_id, p.key
                        )),
                        p.avatar_url.as_deref(),
                        &p.initials,
                        18.0,
                    )
                })
                .collect();
            div()
                .id("chat-pane-active-call-banner")
                .flex_shrink_0()
                .w_full()
                .px(px(spacing::SPACE_4))
                .py(px(spacing::SPACE_2))
                .bg(semantic_rgb(semantic::OK_BG))
                .border_b_1()
                .border_color(semantic_rgb(semantic::OK_BORDER))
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
                        .flex_1()
                        .child(
                            div()
                                .flex_shrink_0()
                                .font_family(typography::FONT_TABULAR_MONO)
                                .text_size(px(typography::TEXT_XS))
                                .font_weight(FontWeight::BOLD)
                                .text_color(semantic_rgb(semantic::OK_FG))
                                .child("●"),
                        )
                        .when(!avatar_chips.is_empty(), |row| {
                            row.child(
                                div()
                                    .flex_shrink_0()
                                    .flex()
                                    .items_center()
                                    .gap(px(3.0))
                                    .children(avatar_chips),
                            )
                        })
                        .child(
                            div()
                                .min_w_0()
                                .flex_1()
                                .truncate()
                                .font_family(typography::FONT_TABULAR_MONO)
                                .text_size(px(typography::TEXT_XS))
                                .font_weight(FontWeight::BOLD)
                                .text_color(mono_rgb(palette::PURE_WHITE))
                                .child(SharedString::from(banner.summary_text.clone())),
                        ),
                )
                .child(
                    div()
                        .flex_shrink_0()
                        .flex()
                        .items_center()
                        .gap(px(spacing::SPACE_2))
                        .child(if banner.can_join {
                            mono_cta_button("chat-pane-active-call-join-btn", "[JOIN CALL]", true)
                                .on_click(cx.listener(move |this, _, _, _| {
                                    this.join_call_in_room(join_room_id.clone());
                                }))
                                .into_any_element()
                        } else {
                            mono_disabled_button(
                                "chat-pane-active-call-join-btn",
                                "In another call",
                            )
                            .into_any_element()
                        }),
                )
                .into_any_element()
        })
    } else {
        None
    };
    let top_voice_banner_idle_summary = active_call_banner_data
        .as_ref()
        .map(|b| format!("● {}", b.summary_text));

    let typing_summary = if !active_room_id.is_empty() && !is_invited {
        format_typing_summary(state.active_typing_users_at(
            &active_room_id,
            Instant::now(),
            REMOTE_TYPING_EXPIRY_TTL,
        ))
    } else {
        None
    };
    let has_typing_strip = typing_summary.is_some();
    let main_autocomplete_popup = if !active_room_id.is_empty() && !main_picker_open {
        render_shortcode_autocomplete_popup(shell, PickerTarget::Main, cx)
            .or_else(|| render_mention_autocomplete_popup(shell, PickerTarget::Main, cx))
    } else {
        None
    };
    let main_emoji_popover = if !active_room_id.is_empty() && main_picker_open {
        Some(render_emoji_picker_popover(
            shell,
            PickerTarget::Main,
            compact_drawer_mode,
            cx,
        ))
    } else {
        None
    };

    let soundboard_dock_open = !compact_drawer_mode && shell.soundboard_panel_open;
    let show_drop_overlay = !is_invited && !active_room_id.is_empty() && cx.has_active_drag();
    let show_jump_pill =
        !active_room_id.is_empty() && shell.main_timeline_scrolled_up && !main_items_empty;
    let unread_while_scrolled = shell.main_unread_while_scrolled;

    let soundboard_panel_el = if soundboard_dock_open {
        Some(render_soundboard_panel(shell, false, cx))
    } else {
        None
    };
    let expanded_stage_el = match stage_presentation {
        CallStagePresentation::ExpandedVideoStage => {
            let collapse_btn = mono_ghost_button("stage-collapse-btn", "Collapse")
                .flex_shrink_0()
                .on_click(cx.listener(|this, _, window, cx| {
                    this.set_call_stage_expanded(false, window, cx);
                }))
                .into_any_element();
            Some(render_call_stage(shell, Some(collapse_btn), cx))
        }
        CallStagePresentation::CompactAudioBar | CallStagePresentation::Hidden => None,
    };
    let compact_audio_bar_el = matches!(stage_presentation, CallStagePresentation::CompactAudioBar)
        .then(|| render_compact_audio_call_bar(shell, cx));
    let staged_tray_el = (!staged_items.is_empty())
        .then(|| render_staged_attachments_tray(shell, &active_room_id, &staged_items, cx));

    let viewing_call_room =
        call_active && rtc_snapshot.active_room_id.as_deref() == Some(active_room_id.as_str());
    let show_header_call_btn = is_authenticated && !compact_drawer_mode && !is_invited;
    let show_header_members_btn = is_authenticated && !active_room_id.is_empty() && !is_invited;
    let show_header_pinned_btn = is_authenticated && !active_room_id.is_empty() && !is_invited;
    let show_header_search_btn = is_authenticated && !active_room_id.is_empty() && !is_invited;
    let members_panel_open = shell.members_panel_open;
    let search_panel_open = shell.search_panel_open;
    let pinned_popover_open = shell
        .pinned_popover
        .as_ref()
        .is_some_and(|p| p.room_id == active_room_id);
    let show_header_actions_trigger = is_authenticated && !is_invited;
    let header_actions_open = shell
        .room_header_actions_menu
        .as_ref()
        .is_some_and(|m| m.room_id == active_room_id);

    let main_pane = div()
        .id("main-chat-pane")
        .group("chat-drop-zone")
        .relative()
        .flex()
        .flex_col()
        .flex_1()
        .min_w_0()
        .min_h_0()
        .bg(mono_rgb(palette::BG_BASE))
        .when(!is_invited && !room_id_for_drop.is_empty(), |pane| {
            pane.on_drop::<ExternalPaths>(cx.listener(move |this, paths: &ExternalPaths, _, cx| {
                this.stage_dropped_paths(room_id_for_drop.clone(), paths.paths().to_vec(), cx);
            }))
        })
        // Room header bar (hidden when no conversation is selected)
        .when(!active_room_id.is_empty(), |pane| {
            pane.child(
                div()
                    .h(px(spacing::ROOM_HEADER_HEIGHT))
                    .flex_shrink_0()
                    .px(px(if compact_drawer_mode {
                        spacing::SPACE_2
                    } else {
                        spacing::SPACE_4
                    }))
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(if compact_drawer_mode {
                        spacing::SPACE_2
                    } else {
                        spacing::SPACE_3
                    }))
                    .bg(mono_rgb(palette::BG_BASE))
                    .border_b_1()
                    .border_color(mono_rgb(palette::BORDER_SUBTLE))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(if compact_drawer_mode {
                                spacing::SPACE_2
                            } else {
                                spacing::SPACE_3
                            }))
                            .min_w_0()
                            .flex_1()
                            .overflow_hidden()
                            .child({
                                let dm_avatar_el = if is_direct {
                                    Some(render_avatar_or_monogram(
                                        shell,
                                        SharedString::from(format!(
                                            "dm-hdr-avatar-{active_room_id}"
                                        )),
                                        dm_avatar_url.as_deref(),
                                        &derive_monogram_initials(&room_name),
                                        28.0,
                                    ))
                                } else {
                                    None
                                };
                                let dm_click_mxid = dm_peer_target_mxid.clone();
                                let dm_click_name = room_name.clone();
                                div()
                                    .id("room-hdr-identity")
                                    .min_w_0()
                                    .flex()
                                    .items_center()
                                    .gap(px(spacing::SPACE_2))
                                    .when_some(dm_click_mxid, |el, peer_mxid| {
                                        el.cursor_pointer().hover(|s| s.opacity(0.85)).on_click(
                                            cx.listener(move |this, _, window, cx| {
                                                this.open_user_profile(
                                                    peer_mxid.clone(),
                                                    Some(dm_click_name.clone()),
                                                    window,
                                                    cx,
                                                );
                                            }),
                                        )
                                    })
                                    .children(dm_avatar_el)
                                    .child(
                                        div()
                                            .min_w_0()
                                            .truncate()
                                            .font_family(typography::FONT_TABULAR_MONO)
                                            .text_size(px(typography::TEXT_MD))
                                            .font_weight(FontWeight::BOLD)
                                            .text_color(mono_rgb(palette::PURE_WHITE))
                                            .child(SharedString::from(room_header_label.clone())),
                                    )
                            })
                            .when_some(dm_peer_mxid, |row, mxid| {
                                let click_mxid = mxid.clone();
                                let click_name = room_name.clone();
                                row.child(
                                    div()
                                        .id("room-hdr-dm-mxid")
                                        .cursor_pointer()
                                        .min_w_0()
                                        .truncate()
                                        .font_family(typography::FONT_TABULAR_MONO)
                                        .text_size(px(typography::TEXT_XS))
                                        .text_color(mono_rgb(palette::TEXT_MUTED))
                                        .hover(|s| s.text_color(mono_rgb(palette::TEXT_PRIMARY)))
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            this.open_user_profile(
                                                click_mxid.clone(),
                                                Some(click_name.clone()),
                                                window,
                                                cx,
                                            );
                                        }))
                                        .child(SharedString::from(mxid)),
                                )
                            })
                            .when(!is_encrypted, |row| {
                                row.child(
                                    div()
                                        .flex_shrink_0()
                                        .px(px(spacing::SPACE_1))
                                        .bg(semantic_rgb(semantic::WARN_BG))
                                        .border_1()
                                        .border_color(semantic_rgb(semantic::WARN_BORDER))
                                        .font_family(typography::FONT_TABULAR_MONO)
                                        .text_size(px(typography::TEXT_2XS))
                                        .font_weight(FontWeight::BOLD)
                                        .text_color(semantic_rgb(semantic::WARN_FG))
                                        .child("UNENCRYPTED"),
                                )
                            })
                            .when(!room_topic.is_empty(), |row| {
                                row.child(
                                    div()
                                        .flex_shrink_0()
                                        .font_family(typography::FONT_TABULAR_MONO)
                                        .text_size(px(typography::TEXT_SM))
                                        .text_color(mono_rgb(palette::TEXT_MUTED))
                                        .child("·"),
                                )
                                .child(
                                    div()
                                        .min_w_0()
                                        .flex_1()
                                        .truncate()
                                        .font_family(typography::FONT_UI_SANS)
                                        .text_size(px(typography::TEXT_SM))
                                        .text_color(mono_rgb(palette::TEXT_SECONDARY))
                                        .child(SharedString::from(room_topic)),
                                )
                            }),
                    )
                    .when(
                        show_header_call_btn
                            || show_header_pinned_btn
                            || show_header_search_btn
                            || show_header_members_btn
                            || show_header_actions_trigger,
                        |hdr| {
                            let call_room_id = active_room_id.clone();
                            let pinned_room_id = active_room_id.clone();
                            let actions_room_id = active_room_id.clone();
                            let actions_room_label = room_header_label.clone();
                            hdr.child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(spacing::SPACE_2))
                                    .flex_shrink_0()
                                    .when(show_header_call_btn, |actions| {
                                        let call_btn_state = resolve_room_header_call_button_state(
                                            call_active,
                                            rtc_snapshot.active_room_id.as_deref(),
                                            &active_room_id,
                                            active_call_member_count,
                                        );
                                        if call_btn_state.enabled {
                                            actions.child(
                                                mono_cta_button(
                                                    "room-hdr-call-btn",
                                                    call_btn_state.label,
                                                    true,
                                                )
                                                .flex_shrink_0()
                                                .on_click(cx.listener(
                                                    move |this, _, _, _| {
                                                        this.join_call_in_room(
                                                            call_room_id.clone(),
                                                        );
                                                    },
                                                )),
                                            )
                                        } else {
                                            actions.child(
                                                mono_disabled_button(
                                                    "room-hdr-call-btn",
                                                    call_btn_state.label,
                                                )
                                                .flex_shrink_0(),
                                            )
                                        }
                                    })
                                    .when(show_header_pinned_btn, |actions| {
                                        actions.child(
                                            mono_secondary_header_toggle(
                                                "room-hdr-pinned-btn",
                                                pinned_button_label.clone(),
                                                pinned_popover_open,
                                            )
                                            .flex_shrink_0()
                                            .on_mouse_down(
                                                MouseButton::Left,
                                                cx.listener(
                                                    move |this, ev: &MouseDownEvent, _, cx| {
                                                        cx.stop_propagation();
                                                        this.toggle_pinned_popover(
                                                            pinned_room_id.clone(),
                                                            f32::from(ev.position.x),
                                                            f32::from(ev.position.y),
                                                            cx,
                                                        );
                                                    },
                                                ),
                                            ),
                                        )
                                    })
                                    .when(show_header_search_btn, |actions| {
                                        actions.child(
                                            mono_secondary_header_toggle(
                                                "room-hdr-search-btn",
                                                "Search",
                                                search_panel_open,
                                            )
                                            .flex_shrink_0()
                                            .on_click(cx.listener(
                                                |this, _, window, cx| {
                                                    this.toggle_search_panel(window, cx);
                                                },
                                            )),
                                        )
                                    })
                                    .when(show_header_members_btn, |actions| {
                                        actions.child(
                                            mono_secondary_header_toggle(
                                                "room-hdr-members-btn",
                                                members_button_label.clone(),
                                                members_panel_open,
                                            )
                                            .flex_shrink_0()
                                            .on_click(cx.listener(
                                                |this, _, window, cx| {
                                                    this.toggle_members_panel(window, cx);
                                                },
                                            )),
                                        )
                                    })
                                    .when(show_header_actions_trigger, |actions| {
                                        actions.child(
                                            mono_secondary_header_toggle(
                                                "room-header-actions-trigger",
                                                "...",
                                                header_actions_open,
                                            )
                                            .flex_shrink_0()
                                            .on_mouse_down(
                                                MouseButton::Left,
                                                cx.listener(move |this, ev: &MouseDownEvent, _, cx| {
                                                    cx.stop_propagation();
                                                    this.toggle_room_header_actions_menu(
                                                        actions_room_id.clone(),
                                                        actions_room_label.clone(),
                                                        is_direct,
                                                        f32::from(ev.position.x),
                                                        f32::from(ev.position.y),
                                                        cx,
                                                    );
                                                }),
                                            ),
                                        )
                                    }),
                            )
                        },
                    ),
            )
        })
        // Compact single-line Voice Channel / Call bar (ONLY when Call Stage is collapsed)
        .when(
            !compact_drawer_mode && call_vis.show_top_voice_banner,
            |this| {
                let join_room_id = active_room_id.clone();
                let has_join_room = !join_room_id.is_empty();
                let compact_telemetry = if call_active {
                    let s = rtc_snapshot.telemetry.format_compact_summary();
                    (!s.is_empty()).then_some(s)
                } else {
                    None
                };
                let status_color = call_connection_semantic_hue(&rtc_snapshot.connection)
                    .map(|hue| semantic_rgb(semantic::tone(hue).fg))
                    .unwrap_or_else(|| mono_rgb(palette::TEXT_SECONDARY));
                let quality_color = classify_call_quality(
                    rtc_snapshot.telemetry.rtt_ms,
                    rtc_snapshot.telemetry.packet_loss_pct,
                )
                .semantic_hue()
                .map(|hue| semantic_rgb(semantic::tone(hue).fg))
                .unwrap_or_else(|| mono_rgb(palette::TEXT_SECONDARY));
                this.child(
                    div()
                        .px(px(spacing::SPACE_4))
                        .py(px(spacing::SPACE_2))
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
                                .flex_1()
                                .child(if call_active {
                                    div()
                                        .flex_shrink_0()
                                        .font_family(typography::FONT_TABULAR_MONO)
                                        .text_size(px(typography::TEXT_XS))
                                        .font_weight(FontWeight::BOLD)
                                        .text_color(status_color)
                                        .child(SharedString::from(format!(
                                            "● {}",
                                            rtc_snapshot.connection.tag()
                                        )))
                                        .into_any_element()
                                } else if let Some(ref idle_summary) = top_voice_banner_idle_summary {
                                    div()
                                        .min_w_0()
                                        .truncate()
                                        .font_family(typography::FONT_TABULAR_MONO)
                                        .text_size(px(typography::TEXT_XS))
                                        .font_weight(FontWeight::BOLD)
                                        .text_color(semantic_rgb(semantic::OK_FG))
                                        .child(SharedString::from(idle_summary.clone()))
                                        .into_any_element()
                                } else {
                                    div()
                                        .min_w_0()
                                        .truncate()
                                        .font_family(typography::FONT_TABULAR_MONO)
                                        .text_size(px(typography::TEXT_XS))
                                        .text_color(mono_rgb(palette::TEXT_SECONDARY))
                                        .child(SharedString::from(format!(
                                            "Voice Channel · {call_room_label}"
                                        )))
                                        .into_any_element()
                                })
                                .when(call_active, |row| {
                                    row.child(
                                        div()
                                            .min_w_0()
                                            .truncate()
                                            .font_family(typography::FONT_TABULAR_MONO)
                                            .text_size(px(typography::TEXT_XS))
                                            .text_color(mono_rgb(palette::TEXT_SECONDARY))
                                            .child(SharedString::from(format!(
                                                "{call_room_label} · {} peers",
                                                rtc_snapshot.participants.len()
                                            ))),
                                    )
                                })
                                .when_some(compact_telemetry, |row, compact| {
                                    row.child(
                                        div()
                                            .flex_shrink_0()
                                            .font_family(typography::FONT_TABULAR_MONO)
                                            .text_size(px(typography::TEXT_XS))
                                            .text_color(quality_color)
                                            .child(SharedString::from(format!("· {compact}"))),
                                    )
                                })
                                .when(call_active, |row| {
                                    row.child(
                                        mono_call_e2ee_badge(
                                            rtc_snapshot.telemetry.e2ee_status.clone(),
                                        )
                                        .flex_shrink_0(),
                                    )
                                }),
                        )
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(spacing::SPACE_2))
                                .flex_shrink_0()
                                .when(!call_active && has_join_room, |row| {
                                    row.child(
                                        mono_cta_button("voice-banner-join-btn", "Join Call", true)
                                            .on_click(cx.listener(move |this, _, _, _| {
                                                this.join_call_in_room(join_room_id.clone());
                                            })),
                                    )
                                })
                                .when(
                                    call_active && has_join_room && !viewing_call_room,
                                    |row| {
                                        row.child(mono_cta_button(
                                            "voice-banner-join-btn",
                                            "Join Call",
                                            false,
                                        ))
                                    },
                                )
                                .when(
                                    call_active
                                        && rtc_snapshot.active_screenshare.is_some()
                                        && !call_vis.call_stage_visible,
                                    |row| {
                                        row.child(
                                            mono_toggle_button(
                                                "voice-banner-share-audio-btn",
                                                share_audio_toggle_label(
                                                    rtc_snapshot.local_screenshare_audio_active,
                                                ),
                                                rtc_snapshot.local_screenshare_audio_active,
                                            )
                                            .on_click(
                                                cx.listener(|this, _, _, _| {
                                                    this.toggle_local_screenshare_audio();
                                                }),
                                            ),
                                        )
                                    },
                                )
                                .child(
                                    mono_toggle_button(
                                        "voice-banner-stage-btn",
                                        "Expand Stage",
                                        false,
                                    )
                                    .on_click(cx.listener(
                                        |this, _, window, cx| {
                                            this.focus_active_call_stage(window, cx);
                                        },
                                    )),
                                )
                                .when(call_vis.show_top_banner_disconnect, |row| {
                                    row.child(
                                        semantic_danger_button(
                                            "voice-banner-leave-btn",
                                            "Disconnect",
                                            true,
                                        )
                                        .on_click(
                                            cx.listener(|this, _, window, cx| {
                                                this.disconnect_call(window, cx);
                                            }),
                                        ),
                                    )
                                }),
                        ),
                )
            },
        )
        // Compact non-intrusive active-call banner when viewing a room with an ongoing call you haven't joined
        .when_some(active_call_banner_el, |pane, banner| pane.child(banner))
        // Compact audio-only Call Bar (Layout A when audio-only call is active in this room)
        .when_some(compact_audio_bar_el, |pane, bar| pane.child(bar))
        .child({
            let lower_feed_container = div()
                .flex_1()
                .min_h(px(if expanded_stage_el.is_some() { 120.0 } else { 0.0 }))
                .w_full()
                .flex()
                .flex_col()
                // Optional docked Soundboard pad rack (Layouts A & C)
                .when_some(soundboard_panel_el, |pane, sb_el| {
                    pane.child(
                        div()
                            .p(px(spacing::SPACE_3))
                            .bg(mono_rgb(palette::BG_ELEVATED))
                            .border_b_1()
                            .border_color(mono_rgb(palette::BORDER_STRONG))
                            .child(sb_el),
                    )
                })
                // Compact sharp monochrome manual backward pagination control
                .when(
                    load_older_control != LoadOlderControlState::Hidden,
                    |this| {
                        this.child(
                            div()
                                .px(px(spacing::SPACE_4))
                                .py(px(spacing::SPACE_1))
                                .bg(mono_rgb(palette::BG_VOID))
                                .border_b_1()
                                .border_color(mono_rgb(palette::BORDER_SUBTLE))
                                .flex()
                                .items_center()
                                .justify_center()
                                .child(match load_older_control {
                                    LoadOlderControlState::Loading => mono_disabled_button(
                                        "timeline-load-older-loading",
                                        LoadOlderControlState::Loading
                                            .label()
                                            .unwrap_or("LOADING OLDER MESSAGES..."),
                                    )
                                    .into_any_element(),
                                    LoadOlderControlState::Ready => mono_ghost_button(
                                        "timeline-load-older-btn",
                                        LoadOlderControlState::Ready
                                            .label()
                                            .unwrap_or("[LOAD OLDER MESSAGES]"),
                                    )
                                    .on_click(cx.listener(move |this, _, _, _| {
                                        this.dispatch(CoreCommand::PaginateBack {
                                            room_id: room_id_for_paginate.clone(),
                                            limit: 50,
                                        });
                                    }))
                                    .into_any_element(),
                                    LoadOlderControlState::Hidden => div().into_any_element(),
                                }),
                        )
                    },
                )
                // Clean unboxed virtualized message stream
                .child(
                    div()
                        .relative()
                        .flex_1()
                        .min_h_0()
                        .w_full()
                        .flex()
                        .flex_col()
                        .when(active_room_id.is_empty(), |feed| {
                            feed.child(
                                div()
                                    .flex_1()
                                    .w_full()
                                    .p(px(spacing::SPACE_6))
                                    .flex()
                                    .flex_col()
                                    .items_center()
                                    .justify_center()
                                    .gap(px(spacing::SPACE_2))
                                    .child(
                                        div()
                                            .font_family(typography::FONT_TABULAR_MONO)
                                            .text_size(px(typography::TEXT_SM))
                                            .font_weight(FontWeight::BOLD)
                                            .text_color(mono_rgb(palette::TEXT_SECONDARY))
                                            .child("NO CONVERSATION SELECTED"),
                                    )
                                    .child(
                                        div()
                                            .w_full()
                                            .max_w(px(360.0))
                                            .text_center()
                                            .font_family(typography::FONT_UI_SANS)
                                            .text_size(px(typography::TEXT_SM))
                                            .text_color(mono_rgb(palette::TEXT_MUTED))
                                            .child(
                                                "Select a direct message or room from the sidebar, or press Ctrl+K.",
                                            ),
                                    ),
                            )
                        })
                        .when(!active_room_id.is_empty() && main_items_empty, |feed| {
                            feed.child(
                                div()
                                    .p(px(spacing::SPACE_4))
                                    .font_family(typography::FONT_TABULAR_MONO)
                                    .text_size(px(typography::TEXT_SM))
                                    .text_color(mono_rgb(palette::TEXT_MUTED))
                                    .child(if is_invited {
                                        "Pending room invitation — accept below to join and decrypt."
                                    } else {
                                        "No messages in this room yet."
                                    }),
                            )
                        })
                        .when(!active_room_id.is_empty() && !main_items_empty, |feed| {
                            feed.child(main_list_element)
                        })
                        // Floating Jump-to-Latest pill when scrolled up
                        .when(show_jump_pill, |feed| {
                            let jump_label = if unread_while_scrolled > 0 {
                                format!("↓ {unread_while_scrolled} new · Jump to latest")
                            } else {
                                "↓ Jump to latest".to_owned()
                            };
                            feed.child(
                                div()
                                    .id("timeline-jump-latest-pill")
                                    .cursor_pointer()
                                    .absolute()
                                    .bottom(px(spacing::SPACE_3))
                                    .right(px(spacing::SPACE_4))
                                    .px(px(spacing::SPACE_3))
                                    .py(px(spacing::SPACE_1))
                                    .bg(mono_rgb(palette::BG_ELEVATED))
                                    .border_1()
                                    .border_color(mono_rgb(palette::BORDER_STRONG))
                                    .shadow(tactile_hard_shadow(palette::BORDER_STRONG))
                                    .text_color(mono_rgb(palette::PURE_WHITE))
                                    .hover(|s| {
                                        s.bg(mono_rgb(palette::PURE_WHITE))
                                            .text_color(mono_rgb(palette::INVERT_FG))
                                            .border_color(mono_rgb(palette::BORDER_BRIGHT))
                                    })
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.scroll_main_timeline_to_bottom(cx);
                                    }))
                                    .child(
                                        div()
                                            .font_family(typography::FONT_TABULAR_MONO)
                                            .text_size(px(typography::TEXT_XS))
                                            .font_weight(FontWeight::BOLD)
                                            .child(SharedString::from(jump_label)),
                                    ),
                            )
                        }),
                );

            if let Some(stage) = expanded_stage_el {
                let stage_dragging = shell.is_dragging_stage_vertical();
                div()
                    .id("stage-chat-split-container")
                    .flex_1()
                    .min_w_0()
                    .min_h_0()
                    .w_full()
                    .flex()
                    .flex_col()
                    .child(
                        div()
                            .w_full()
                            .h(gpui::relative(stage_split_ratio))
                            .flex_shrink_0()
                            .min_h(px(160.0))
                            .overflow_hidden()
                            .flex()
                            .flex_col()
                            .child(stage),
                    )
                    .child(
                        div()
                            .id("stage-vertical-resize-splitter")
                            .w_full()
                            .h(px(RESIZE_SPLITTER_THICKNESS_PX))
                            .flex_shrink_0()
                            .cursor(CursorStyle::ResizeRow)
                            .bg(mono_rgb(if stage_dragging {
                                palette::PURE_WHITE
                            } else {
                                palette::BORDER_STRONG
                            }))
                            .hover(|s| s.bg(mono_rgb(palette::PURE_WHITE)))
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(move |this, ev: &MouseDownEvent, _, cx| {
                                    cx.stop_propagation();
                                    this.start_stage_vertical_resize(
                                        f32::from(ev.position.y),
                                        est_split_container_h,
                                        cx,
                                    );
                                }),
                            ),
                    )
                    .child(lower_feed_container)
                    .into_any_element()
            } else {
                lower_feed_container.into_any_element()
            }
        })
        // Cohesive bottom multiline composer shell (or Join bar for invited rooms; omitted when no room selected)
        .when(!active_room_id.is_empty(), |pane| {
            pane.when_some(
                (!composer_send_blocked).then_some(dm_peer_notice).flatten(),
                |pane, notice| {
                pane.child(
                    div()
                        .w_full()
                        .flex_shrink_0()
                        .px(px(spacing::SPACE_3))
                        .py(px(spacing::SPACE_1))
                        .bg(mono_rgb(palette::BG_ELEVATED))
                        .border_t_1()
                        .border_color(mono_rgb(palette::BORDER_SUBTLE))
                        .font_family(typography::FONT_TABULAR_MONO)
                        .text_size(px(typography::TEXT_XS))
                        .line_height(px(typography::LINE_HEIGHT_COMPACT))
                        .text_color(mono_rgb(palette::TEXT_MUTED))
                        .min_w_0()
                        .truncate()
                        .child(SharedString::from(notice)),
                )
            })
            .when_some(typing_summary, |pane, summary| {
                pane.child(
                    div()
                        .w_full()
                        .flex_shrink_0()
                        .px(px(spacing::SPACE_3))
                        .py(px(spacing::SPACE_MICRO))
                        .bg(mono_rgb(palette::BG_BASE))
                        .border_t_1()
                        .border_color(mono_rgb(palette::BORDER_SUBTLE))
                        .font_family(typography::FONT_TABULAR_MONO)
                        .text_size(px(typography::TEXT_2XS))
                        .text_color(mono_rgb(palette::TEXT_SECONDARY))
                        .truncate()
                        .child(SharedString::from(summary)),
                )
            })
            .child(
                div()
                    .flex_shrink_0()
                    .px(px(spacing::SPACE_3))
                    .py(px(spacing::SPACE_2))
                    .bg(mono_rgb(palette::BG_BASE))
                    .border_t_1()
                    .border_color(mono_rgb(palette::BORDER_SUBTLE))
                    .child(if is_invited {
                        div()
                            .w_full()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap(px(spacing::SPACE_2))
                            .child(
                                div()
                                    .font_family(typography::FONT_TABULAR_MONO)
                                    .text_size(px(typography::TEXT_XS))
                                    .text_color(mono_rgb(palette::TEXT_SECONDARY))
                                    .child(SharedString::from(if is_direct {
                                        format!("Invited to {room_name}")
                                    } else {
                                        format!("Invited to #{room_name}")
                                    })),
                            )
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(spacing::SPACE_2))
                                    .child(
                                        mono_cta_button("composer-join-room-btn", "Accept", true)
                                            .on_click(cx.listener(move |this, _, _, _| {
                                                this.dispatch(CoreCommand::AcceptInvite {
                                                    room_id: room_id_for_join.clone(),
                                                });
                                            })),
                                    )
                                    .child(
                                        mono_ghost_button("composer-decline-room-btn", "Decline")
                                            .on_click(cx.listener(move |this, _, _, _| {
                                                this.dispatch(CoreCommand::DeclineInvite {
                                                    room_id: room_id_for_decline.clone(),
                                                });
                                            })),
                                    ),
                            )
                            .into_any_element()
                    } else if composer_send_blocked {
                        let blocked_hint = format!(
                            "Waiting for {dm_peer_label} to accept your DM invite before sending."
                        );
                        div()
                            .id("composer-dm-invite-blocked-hint")
                            .w_full()
                            .px(px(spacing::SPACE_2))
                            .py(px(spacing::SPACE_1))
                            .bg(mono_rgb(palette::BG_ELEVATED))
                            .border_1()
                            .border_color(mono_rgb(palette::BORDER_SUBTLE))
                            .font_family(typography::FONT_TABULAR_MONO)
                            .text_size(px(typography::TEXT_XS))
                            .text_color(mono_rgb(palette::TEXT_MUTED))
                            .child(SharedString::from(blocked_hint))
                            .into_any_element()
                    } else if !can_send_in_room {
                        div()
                            .id("composer-no-send-permission-hint")
                            .w_full()
                            .px(px(spacing::SPACE_3))
                            .py(px(spacing::SPACE_2))
                            .bg(mono_rgb(palette::BG_ELEVATED))
                            .border_1()
                            .border_color(mono_rgb(palette::BORDER_SUBTLE))
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap(px(spacing::SPACE_2))
                            .child(
                                div()
                                    .font_family(typography::FONT_TABULAR_MONO)
                                    .text_size(px(typography::TEXT_XS))
                                    .text_color(mono_rgb(palette::TEXT_MUTED))
                                    .child(COMPOSER_NO_SEND_PERMISSION_MESSAGE),
                            )
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .px(px(spacing::SPACE_1))
                                    .border_1()
                                    .border_color(mono_rgb(palette::BORDER_SUBTLE))
                                    .font_family(typography::FONT_TABULAR_MONO)
                                    .text_size(px(typography::TEXT_2XS))
                                    .text_color(mono_rgb(palette::TEXT_MUTED))
                                    .child("READ-ONLY"),
                            )
                            .into_any_element()
                    } else {
                        let shell_border = if composer_focused {
                            palette::BORDER_BRIGHT
                        } else {
                            palette::BORDER_STRONG
                        };
                        let attach_label = if compact_drawer_mode { "+" } else { "+ Attach" };
                        div()
                            .w_full()
                            .min_w_0()
                            .overflow_hidden()
                            .bg(mono_rgb(palette::BG_ELEVATED))
                            .border_1()
                            .border_color(mono_rgb(shell_border))
                            .flex()
                            .flex_col()
                            .when_some(reply_banner, |shell_box, (target_sender, snippet)| {
                                shell_box.child(
                                    div()
                                        .w_full()
                                        .px(px(spacing::SPACE_2))
                                        .py(px(spacing::SPACE_1))
                                        .bg(mono_rgb(palette::BG_BASE))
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
                                                .flex_1()
                                                .child(
                                                    div()
                                                        .w(px(borders::ACCENT_BAR_WIDTH))
                                                        .h(px(14.0))
                                                        .flex_shrink_0()
                                                        .bg(mono_rgb(palette::BORDER_BRIGHT)),
                                                )
                                                .child(
                                                    div()
                                                        .flex_shrink_0()
                                                        .font_family(typography::FONT_TABULAR_MONO)
                                                        .text_size(px(typography::TEXT_XS))
                                                        .font_weight(FontWeight::BOLD)
                                                        .text_color(mono_rgb(palette::TEXT_PRIMARY))
                                                        .child(SharedString::from(format!(
                                                            "Replying to {target_sender}"
                                                        ))),
                                                )
                                                .child(
                                                    div()
                                                        .min_w_0()
                                                        .flex_1()
                                                        .truncate()
                                                        .font_family(typography::FONT_UI_SANS)
                                                        .text_size(px(typography::TEXT_XS))
                                                        .text_color(mono_rgb(
                                                            palette::TEXT_SECONDARY,
                                                        ))
                                                        .child(SharedString::from(snippet)),
                                                ),
                                        )
                                        .child(
                                            mono_inline_action("composer-cancel-reply-btn", "×")
                                                .flex_shrink_0()
                                                .on_click(cx.listener(|this, _, window, cx| {
                                                    this.set_main_reply_target(None, cx);
                                                    this.composer_input.update(cx, |input, cx| input.focus(window, cx));
                                                })),
                                        ),
                                )
                            })
                            .when_some(chat_bulk_redact_report, |shell_box, report| {
                                shell_box.child(
                                    div()
                                        .id("chat-bulk-redact-report")
                                        .w_full()
                                        .px(px(spacing::SPACE_2))
                                        .py(px(spacing::SPACE_1))
                                        .bg(mono_rgb(palette::BG_BASE))
                                        .border_b_1()
                                        .border_color(mono_rgb(palette::BORDER_SUBTLE))
                                        .flex()
                                        .items_center()
                                        .justify_between()
                                        .gap(px(spacing::SPACE_2))
                                        .child(
                                            div()
                                                .min_w_0()
                                                .flex_1()
                                                .font_family(typography::FONT_TABULAR_MONO)
                                                .text_size(px(typography::TEXT_2XS))
                                                .text_color(mono_rgb(palette::TEXT_PRIMARY))
                                                .child(SharedString::from(report.summary)),
                                        )
                                        .child(
                                            mono_inline_action("chat-bulk-redact-dismiss", "×")
                                                .on_click(cx.listener(|this, _, _, _| {
                                                    this.dispatch(
                                                        CoreCommand::DismissBulkRedactReport,
                                                    );
                                                })),
                                        ),
                                )
                            })
                            .when_some(composer_error, |shell_box, err_msg| {
                                shell_box.child(render_composer_error_banner(err_msg, cx))
                            })
                            .when_some(staged_tray_el, |shell_box, tray| shell_box.child(tray))
                            .child(if let Some(recording) = active_voice_recording {
                                render_voice_note_recording_bar(
                                    &recording,
                                    &active_room_id,
                                    compact_drawer_mode,
                                    cx,
                                )
                            } else {
                                div()
                                    .w_full()
                                    .min_w_0()
                                    .px(px(if compact_drawer_mode {
                                        spacing::SPACE_1
                                    } else {
                                        spacing::SPACE_2
                                    }))
                                    .py(px(spacing::SPACE_1))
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
                                                mono_composer_action(
                                                    "composer-attach-btn",
                                                    attach_label,
                                                    false,
                                                )
                                                .when(compact_drawer_mode, |btn| {
                                                    btn.px(px(spacing::SPACE_1))
                                                })
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    this.pick_and_send_attachment(
                                                        room_id_for_attach.clone(),
                                                        None,
                                                        cx,
                                                    );
                                                })),
                                            )
                                            .child(
                                                mono_composer_action(
                                                    "composer-voice-rec-btn",
                                                    if compact_drawer_mode { "REC" } else { "[REC]" },
                                                    false,
                                                )
                                                .when(compact_drawer_mode, |btn| {
                                                    btn.px(px(spacing::SPACE_1))
                                                })
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.start_voice_note_recording(cx);
                                                })),
                                            )
                                            .child(
                                                mono_composer_action(
                                                    "composer-emoji-btn",
                                                    "Emoji",
                                                    main_picker_open,
                                                )
                                                .when(compact_drawer_mode, |btn| {
                                                    btn.px(px(spacing::SPACE_1))
                                                })
                                                .on_click(cx.listener(|this, _, window, cx| {
                                                    this.toggle_emoji_picker(
                                                        PickerTarget::Main,
                                                        window,
                                                        cx,
                                                    );
                                                })),
                                            )
                                            .child(
                                                div()
                                                    .w(px(borders::HAIRLINE_DIVIDER))
                                                    .h(px(spacing::SPACE_4))
                                                    .mx(px(if compact_drawer_mode {
                                                        spacing::SPACE_MICRO
                                                    } else {
                                                        spacing::SPACE_1
                                                    }))
                                                    .bg(mono_rgb(palette::BORDER_SUBTLE)),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .overflow_hidden()
                                            .child(shell.composer_input.clone()),
                                    )
                                    .child(
                                        div()
                                            .min_h(px(28.0))
                                            .flex()
                                            .items_center()
                                            .flex_shrink_0()
                                            .child(
                                                mono_cta_button(
                                                    "composer-send-btn",
                                                    "Send",
                                                    can_send_composer,
                                                )
                                                .when(compact_drawer_mode, |btn| {
                                                    btn.px(px(spacing::SPACE_2))
                                                })
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.send_main_message(cx);
                                                })),
                                            ),
                                    )
                                    .into_any_element()
                            })
                            .into_any_element()
                    }),
            )
        })
        // Sharp drag-and-drop overlay when dragging external files over the chat pane
        .when(show_drop_overlay, |pane| {
            pane.child(
                div()
                    .absolute()
                    .inset(px(spacing::SPACE_2))
                    .bg(modal_scrim_bg())
                    .border_2()
                    .border_color(mono_rgb(palette::BORDER_BRIGHT))
                    .opacity(0.0)
                    .group_drag_over::<ExternalPaths>("chat-drop-zone", |s| s.opacity(1.0))
                    .flex()
                    .flex_col()
                    .items_center()
                    .justify_center()
                    .gap(px(spacing::SPACE_1))
                    .child(
                        div()
                            .font_family(typography::FONT_TABULAR_MONO)
                            .text_size(px(typography::TEXT_MD))
                            .font_weight(FontWeight::BOLD)
                            .text_color(mono_rgb(palette::PURE_WHITE))
                            .child(SharedString::from(format!(
                                "DROP FILES TO ATTACH TO {room_header_label}"
                            ))),
                    )
                    .child(
                        div()
                            .font_family(typography::FONT_UI_SANS)
                            .text_size(px(typography::TEXT_XS))
                            .text_color(mono_rgb(palette::TEXT_SECONDARY))
                            .child("Up to 8 files (32 MB max each) — staged for preview before sending"),
                    ),
            )
        })
        .when_some(main_autocomplete_popup, |pane, popup| {
            let typing_offset = if has_typing_strip { 22.0 } else { 0.0 };
            let staged_offset = if has_staged_attachments { 56.0 } else { 0.0 };
            let error_offset = if has_composer_error { 26.0 } else { 0.0 };
            let popup_bottom = if has_reply_banner {
                spacing::COMPOSER_MIN_HEIGHT
                    + spacing::SPACE_8
                    + spacing::SPACE_1
                    + typing_offset
                    + staged_offset
                    + error_offset
            } else {
                spacing::COMPOSER_MIN_HEIGHT
                    + spacing::SPACE_3
                    + typing_offset
                    + staged_offset
                    + error_offset
            };
            pane.child(
                div()
                    .absolute()
                    .bottom(px(popup_bottom))
                    .left(px(spacing::SPACE_3))
                    .max_w(px(440.0))
                    .child(popup),
            )
        })
        .when_some(main_emoji_popover, |pane, popover| {
            let typing_offset = if has_typing_strip { 22.0 } else { 0.0 };
            let staged_offset = if has_staged_attachments { 56.0 } else { 0.0 };
            let error_offset = if has_composer_error { 26.0 } else { 0.0 };
            let popover_bottom = if has_reply_banner {
                spacing::COMPOSER_MIN_HEIGHT
                    + spacing::SPACE_8
                    + spacing::SPACE_1
                    + typing_offset
                    + staged_offset
                    + error_offset
            } else {
                spacing::COMPOSER_MIN_HEIGHT
                    + spacing::SPACE_3
                    + typing_offset
                    + staged_offset
                    + error_offset
            };
            pane.child(
                div()
                    .absolute()
                    .bottom(px(popover_bottom))
                    .left(px(spacing::SPACE_3))
                    .when(compact_drawer_mode, |el| el.right(px(spacing::SPACE_3)))
                    .child(popover),
            )
        });

    if !compact_drawer_mode && focused_thread.is_some() {
        div()
            .flex()
            .flex_row()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .child(main_pane)
            .child(render_thread_drawer(shell, false, window, cx))
            .into_any_element()
    } else if !compact_drawer_mode && shell.members_panel_open && !active_room_id.is_empty() {
        div()
            .flex()
            .flex_row()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .child(main_pane)
            .child(render_members_panel(shell, false, window, cx))
            .into_any_element()
    } else if !compact_drawer_mode && shell.search_panel_open && !active_room_id.is_empty() {
        div()
            .flex()
            .flex_row()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .child(main_pane)
            .child(render_search_panel(shell, false, window, cx))
            .into_any_element()
    } else {
        main_pane.into_any_element()
    }
}
