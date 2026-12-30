//! Shared unboxed timeline event row renderer and delivery status actions.

use gpui::{
    div, img, prelude::*, px, AnyElement, Context, FontWeight, ImageSource, ObjectFit, SharedString,
};
use ratrix_core::{
    body_contains_room_mention, format_call_duration_mm_ss, format_display_label,
    message_mentions_user, CallNoticeKind, CoreCommand, DeliveryState, LightboxMediaSource,
    RecoveryState, TimelineEventItem, TimelinePayload,
};
use ratrix_theme::{borders, palette, semantic, spacing, typography};

use crate::{
    inline_content::render_markdown_message,
    media_assets::{
        build_matrix_permalink, extract_copyable_message_text, format_media_duration_ms,
        is_audio_attachment, MediaAssetView,
    },
    shell::{private_asset_key, AttachmentDownloadStatus, RatrixShell},
    style::{
        mono_cta_button, mono_ghost_button, mono_inline_action, mono_rgb, semantic_rgb,
        tactile_hard_shadow,
    },
    timeline_state::{
        can_retry_decryption_for_message, derive_monogram_initials, format_byte_size,
        format_read_receipts_summary, short_hhmm, TimelineRowGrouping,
    },
    views::{emoji_picker::filter_standard_emojis, search_and_pins::can_toggle_pin_for_message},
};

use super::*;

/// Visual emphasis tier for incoming timeline messages that mention the local user or `@room`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MentionRowHighlight {
    None,
    SelfMention,
    RoomMention,
}

/// Classifies whether `msg` should receive inbound mention row emphasis for `own_user_id`.
///
/// Self-authored messages and non-text/redacted payloads are never highlighted.
/// `@room` highlights only when `sender_can_notify_room` is true (per `notifications.room` PL).
pub fn classify_timeline_mention_highlight(
    msg: &TimelineEventItem,
    own_user_id: Option<&str>,
    own_display_name: Option<&str>,
    sender_can_notify_room: bool,
) -> MentionRowHighlight {
    let Some(me) = own_user_id else {
        return MentionRowHighlight::None;
    };
    if msg.sender == me {
        return MentionRowHighlight::None;
    }
    let TimelinePayload::Text { body, .. } = &msg.payload else {
        return MentionRowHighlight::None;
    };
    if message_mentions_user(body, me, own_display_name) {
        MentionRowHighlight::SelfMention
    } else if sender_can_notify_room && body_contains_room_mention(body) {
        MentionRowHighlight::RoomMention
    } else {
        MentionRowHighlight::None
    }
}

fn render_compact_failed_action_button(
    id: SharedString,
    label: &'static str,
) -> gpui::Stateful<gpui::Div> {
    div()
        .id(id)
        .cursor_pointer()
        .flex_shrink_0()
        .px(px(spacing::SPACE_1))
        .py(px(1.0))
        .bg(mono_rgb(palette::BG_BASE))
        .text_color(mono_rgb(palette::TEXT_SECONDARY))
        .border_1()
        .border_color(mono_rgb(palette::BORDER_SUBTLE))
        .hover(|s| {
            s.bg(mono_rgb(palette::BG_HOVER))
                .text_color(mono_rgb(palette::PURE_WHITE))
                .border_color(mono_rgb(palette::BORDER_STRONG))
        })
        .active(|s| {
            s.bg(mono_rgb(palette::BG_ELEVATED))
                .border_color(mono_rgb(palette::BORDER_STRONG))
        })
        .font_family(typography::FONT_TABULAR_MONO)
        .text_size(px(typography::TEXT_2XS))
        .line_height(px(typography::LINE_HEIGHT_COMPACT))
        .child(label)
}

fn render_delivery_status_with_actions(
    tag: &'static str,
    show_failed_actions: bool,
    scope_prefix: &str,
    room_id: &str,
    message_id: &str,
    cx: &mut Context<RatrixShell>,
) -> AnyElement {
    let retry_room_id = room_id.to_owned();
    let retry_message_id = message_id.to_owned();
    let dismiss_room_id = room_id.to_owned();
    let dismiss_message_id = message_id.to_owned();
    let retry_id = SharedString::from(format!("msg-retry-{scope_prefix}-{message_id}"));
    let dismiss_id = SharedString::from(format!("msg-dismiss-{scope_prefix}-{message_id}"));

    div()
        .flex()
        .items_center()
        .flex_wrap()
        .gap(px(spacing::SPACE_1))
        .child(
            div()
                .font_family(typography::FONT_TABULAR_MONO)
                .text_size(px(typography::TEXT_2XS))
                .text_color(mono_rgb(palette::TEXT_MUTED))
                .child(tag),
        )
        .when(show_failed_actions, |row| {
            row.child(
                render_compact_failed_action_button(retry_id, "[RETRY]").on_click(cx.listener(
                    move |this, _, _, _| {
                        this.dispatch(CoreCommand::RetryFailedMessage {
                            room_id: retry_room_id.clone(),
                            message_id: retry_message_id.clone(),
                        });
                    },
                )),
            )
            .child(
                render_compact_failed_action_button(dismiss_id, "[DISMISS]").on_click(cx.listener(
                    move |this, _, _, _| {
                        this.dispatch(CoreCommand::DismissFailedMessage {
                            room_id: dismiss_room_id.clone(),
                            message_id: dismiss_message_id.clone(),
                        });
                    },
                )),
            )
        })
        .into_any_element()
}

/// Renders one clean unboxed timeline row (shared by both main feed and Thread Drawer).
#[allow(clippy::too_many_arguments)]
pub fn render_timeline_event_row(
    shell: &mut RatrixShell,
    msg: &TimelineEventItem,
    grouping: TimelineRowGrouping,
    date_divider: Option<&str>,
    own_user_id: Option<&str>,
    in_thread_drawer: bool,
    compact_width: bool,
    cx: &mut Context<RatrixShell>,
) -> AnyElement {
    let available_content_width_px = estimate_timeline_content_width_px(
        0.0,
        shell.state().layout,
        compact_width,
        in_thread_drawer,
        shell.layout_b_drawer_width_px,
        0.0,
    );
    render_timeline_event_row_inner(
        shell,
        msg,
        grouping,
        date_divider,
        false,
        own_user_id,
        in_thread_drawer,
        compact_width,
        available_content_width_px,
        cx,
    )
}

#[allow(clippy::too_many_arguments)]
pub(super) fn render_timeline_event_row_inner(
    shell: &mut RatrixShell,
    msg: &TimelineEventItem,
    grouping: TimelineRowGrouping,
    date_divider: Option<&str>,
    show_unread_divider: bool,
    own_user_id: Option<&str>,
    in_thread_drawer: bool,
    compact_width: bool,
    available_content_width_px: f32,
    cx: &mut Context<RatrixShell>,
) -> AnyElement {
    let delivery_suffix = match &msg.delivery {
        DeliveryState::Sending { .. } => Some("Sending..."),
        DeliveryState::Sent => None,
        DeliveryState::Failed { .. } => Some("Failed"),
    };
    let show_failed_actions = show_failed_message_actions(&msg.delivery)
        && matches!(msg.payload, TimelinePayload::Text { .. })
        && !msg.event_id.trim().is_empty();

    let is_ignored_sender = shell.state().is_user_ignored(&msg.sender);
    if let TimelinePayload::SystemCallNotice {
        kind,
        caller_mxid,
        caller_display_name,
        duration_secs,
        ..
    } = &msg.payload
    {
        let is_dm = shell
            .state()
            .rooms
            .iter()
            .find(|r| r.id == msg.room_id)
            .is_some_and(|r| r.is_direct && r.kind != ratrix_core::RoomKind::Voice);
        if !is_dm {
            return div().into_any_element();
        }
        let call_active = shell.rtc_state().connection.is_active();
        let caller_label = if caller_mxid.trim().is_empty() {
            msg.display_sender()
        } else {
            format_display_label(caller_display_name.as_deref(), caller_mxid)
        };
        let (badge_label, headline, border_color, badge_bg, badge_border, badge_fg, show_call_back) =
            match kind {
                CallNoticeKind::Missed => (
                    "MISSED",
                    format!("MISSED CALL · {caller_label}"),
                    semantic_rgb(semantic::WARN_BORDER),
                    semantic_rgb(semantic::WARN_BG),
                    semantic_rgb(semantic::WARN_BORDER),
                    semantic_rgb(semantic::WARN_FG),
                    is_dm,
                ),
                CallNoticeKind::Declined => (
                    "DECLINED",
                    format!("CALL DECLINED · {caller_label}"),
                    semantic_rgb(semantic::DANGER_BORDER),
                    semantic_rgb(semantic::DANGER_BG),
                    semantic_rgb(semantic::DANGER_BORDER),
                    semantic_rgb(semantic::DANGER_FG),
                    is_dm,
                ),
                CallNoticeKind::Ended => {
                    let text = match duration_secs {
                        Some(secs) => format!("CALL ENDED · {}", format_call_duration_mm_ss(*secs)),
                        None => "CALL ENDED".to_owned(),
                    };
                    (
                        "CALL",
                        text,
                        mono_rgb(palette::BORDER_SUBTLE),
                        mono_rgb(palette::BG_ELEVATED),
                        mono_rgb(palette::BORDER_STRONG),
                        mono_rgb(palette::TEXT_SECONDARY),
                        false,
                    )
                }
                CallNoticeKind::Cancelled => (
                    "CANCELLED",
                    format!("CALL CANCELLED · {caller_label}"),
                    semantic_rgb(semantic::WARN_BORDER),
                    semantic_rgb(semantic::WARN_BG),
                    semantic_rgb(semantic::WARN_BORDER),
                    semantic_rgb(semantic::WARN_FG),
                    is_dm,
                ),
            };
        let callback_room_id = msg.room_id.clone();
        let ts = msg.formatted_time.clone();
        let notice_row = div()
            .id(SharedString::from(format!("call-notice-{}", msg.event_id)))
            .w_full()
            .px(px(spacing::SPACE_4))
            .py(px(spacing::SPACE_1))
            .flex()
            .items_center()
            .justify_between()
            .gap(px(spacing::SPACE_2))
            .bg(mono_rgb(palette::BG_BASE))
            .border_l_2()
            .border_color(border_color)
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
                            .rounded(px(2.0))
                            .bg(badge_bg)
                            .border_1()
                            .border_color(badge_border)
                            .font_family(typography::FONT_TABULAR_MONO)
                            .text_size(px(typography::TEXT_2XS))
                            .font_weight(FontWeight::BOLD)
                            .text_color(badge_fg)
                            .child(badge_label),
                    )
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .font_family(typography::FONT_TABULAR_MONO)
                            .text_size(px(typography::TEXT_XS))
                            .text_color(mono_rgb(palette::TEXT_SECONDARY))
                            .child(SharedString::from(headline)),
                    ),
            )
            .child(
                div()
                    .flex_shrink_0()
                    .flex()
                    .items_center()
                    .gap(px(spacing::SPACE_2))
                    .when(show_call_back && !call_active, |el| {
                        el.child(
                            mono_cta_button(
                                SharedString::from(format!("call-back-btn-{}", msg.event_id)),
                                "[CALL BACK]",
                                true,
                            )
                            .px(px(6.0))
                            .py(px(1.0))
                            .on_click(cx.listener(
                                move |this, _, _, _| {
                                    this.join_call_in_room(callback_room_id.clone());
                                },
                            )),
                        )
                    })
                    .child(
                        div()
                            .font_family(typography::FONT_TABULAR_MONO)
                            .text_size(px(typography::TEXT_2XS))
                            .text_color(mono_rgb(palette::TEXT_MUTED))
                            .child(SharedString::from(ts)),
                    ),
            )
            .into_any_element();
        return wrap_row_with_dividers(
            notice_row,
            &msg.room_id,
            &msg.event_id,
            show_unread_divider && !in_thread_drawer,
            date_divider,
            cx,
        );
    }
    if let TimelinePayload::SystemPinNotice { target_event_id } = &msg.payload {
        let jump_room = msg.room_id.clone();
        let jump_ev = target_event_id.clone();
        let label = format!("{} pinned a message", msg.display_sender());
        let ts = msg.formatted_time.clone();
        return div()
            .id(SharedString::from(format!(
                "pin-notice-{}-{}",
                msg.event_id, target_event_id
            )))
            .w_full()
            .px(px(spacing::SPACE_4))
            .py(px(spacing::SPACE_1))
            .flex()
            .items_center()
            .justify_between()
            .gap(px(spacing::SPACE_2))
            .bg(mono_rgb(palette::BG_BASE))
            .border_l_2()
            .border_color(mono_rgb(palette::BORDER_SUBTLE))
            .hover(|s| {
                s.bg(mono_rgb(palette::BG_ELEVATED))
                    .border_color(mono_rgb(palette::BORDER_BRIGHT))
            })
            .cursor_pointer()
            .on_click(cx.listener(move |this, _, _, cx| {
                this.jump_to_timeline_event(&jump_room, &jump_ev, false, cx);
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
                            .px(px(spacing::SPACE_1))
                            .border_1()
                            .border_color(mono_rgb(palette::BORDER_STRONG))
                            .font_family(typography::FONT_TABULAR_MONO)
                            .text_size(px(typography::TEXT_2XS))
                            .text_color(mono_rgb(palette::TEXT_SECONDARY))
                            .child("PIN"),
                    )
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .font_family(typography::FONT_UI_SANS)
                            .text_size(px(typography::TEXT_XS))
                            .text_color(mono_rgb(palette::TEXT_SECONDARY))
                            .child(SharedString::from(label)),
                    ),
            )
            .child(
                div()
                    .flex_shrink_0()
                    .flex()
                    .items_center()
                    .gap(px(spacing::SPACE_2))
                    .child(
                        div()
                            .font_family(typography::FONT_TABULAR_MONO)
                            .text_size(px(typography::TEXT_2XS))
                            .text_color(mono_rgb(palette::PURE_WHITE))
                            .child("JUMP →"),
                    )
                    .child(
                        div()
                            .font_family(typography::FONT_TABULAR_MONO)
                            .text_size(px(typography::TEXT_2XS))
                            .text_color(mono_rgb(palette::TEXT_MUTED))
                            .child(SharedString::from(ts)),
                    ),
            )
            .into_any_element();
    }
    let is_redacted = matches!(msg.payload, TimelinePayload::Redacted);
    let hide_ignored = is_ignored_sender && !is_redacted;

    let reply_banner = (!hide_ignored)
        .then(|| {
            msg.in_reply_to.as_ref().map(|reply| {
                let target_sender = reply.display_sender();
                div()
                    .px(px(spacing::SPACE_2))
                    .py(px(spacing::SPACE_MICRO))
                    .mb(px(spacing::SPACE_MICRO))
                    .bg(mono_rgb(palette::BG_ELEVATED))
                    .border_l_2()
                    .border_color(mono_rgb(palette::BORDER_STRONG))
                    .font_family(typography::FONT_TABULAR_MONO)
                    .text_size(px(typography::TEXT_XS))
                    .text_color(mono_rgb(palette::TEXT_SECONDARY))
                    .child(SharedString::from(format!(
                        "↳ {target_sender}: {}",
                        reply.snippet
                    )))
            })
        })
        .flatten();

    let dl_status = shell
        .attachment_downloads
        .get(&(msg.room_id.clone(), msg.event_id.clone()))
        .cloned();
    let is_audio_pending = shell
        .pending_audio_play
        .as_ref()
        .is_some_and(|(r, e)| r == &msg.room_id && e == &msg.event_id);
    let active_audio = shell
        .active_audio_playback
        .as_ref()
        .filter(|a| a.room_id == msg.room_id && a.event_id == msg.event_id)
        .cloned();
    let audio_err = shell
        .audio_playback_error
        .as_ref()
        .filter(|(r, e, _)| r == &msg.room_id && e == &msg.event_id)
        .map(|(_, _, err)| err.clone());
    let copied_feedback_key = shell.copied_feedback_key.clone();

    let scope_prefix = if in_thread_drawer { "th" } else { "mn" };
    let resolved_packs = shell.state().resolved_packs_for_room(&msg.room_id);
    let key_pair = (msg.room_id.clone(), msg.event_id.clone());
    let is_own_message = own_user_id == Some(msg.sender.as_str());
    let is_inline_editing = shell.inline_edit_target.as_ref() == Some(&key_pair);
    let is_confirming_redact = shell.pending_redact_target.as_ref() == Some(&key_pair);
    let is_reaction_picker_open = shell.reaction_picker_target.as_ref() == Some(&key_pair);
    let is_highlighted =
        !in_thread_drawer && shell.highlighted_event_id.as_ref() == Some(&key_pair);
    let pinned_snapshot = shell.state().room_pinned_for(&msg.room_id).cloned();
    let is_pinned = pinned_snapshot
        .as_ref()
        .is_some_and(|snap| snap.is_pinned(&msg.event_id));
    let pin_toggle_state = can_toggle_pin_for_message(
        pinned_snapshot.as_ref(),
        &msg.event_id,
        matches!(msg.payload, TimelinePayload::Redacted),
    );
    let pending_pin_state = shell.state().pending_pin_for(&msg.room_id, &msg.event_id);
    let recovery_incomplete = shell.state().recovery_state == RecoveryState::Incomplete;
    let room_members_snapshot = shell.state().room_members_for(&msg.room_id).cloned();
    let own_display_name = own_user_id.and_then(|uid| {
        room_members_snapshot
            .as_ref()
            .and_then(|snap| snap.members.iter().find(|m| m.user_id == uid))
            .map(|m| m.display_name.clone())
    });
    let sender_can_notify_room = shell
        .state()
        .can_user_notify_room(&msg.room_id, &msg.sender);
    let mention_highlight = if hide_ignored {
        MentionRowHighlight::None
    } else {
        classify_timeline_mention_highlight(
            msg,
            own_user_id,
            own_display_name.as_deref(),
            sender_can_notify_room,
        )
    };

    let mut media_rendered_width_px: Option<f32> = None;
    let body_el: AnyElement = if hide_ignored {
        div()
            .font_family(typography::FONT_TABULAR_MONO)
            .text_size(px(typography::TEXT_XS))
            .text_color(mono_rgb(palette::TEXT_MUTED))
            .child("[Message from ignored user hidden]")
            .into_any_element()
    } else {
        match &msg.payload {
            TimelinePayload::Text {
                body,
                inline_emotes,
            } => {
                if is_inline_editing {
                    div()
                        .pl(px(spacing::SPACE_2))
                        .py(px(spacing::SPACE_1))
                        .bg(mono_rgb(palette::BG_ELEVATED))
                        .border_l_2()
                        .border_color(mono_rgb(palette::BORDER_BRIGHT))
                        .flex()
                        .flex_col()
                        .gap(px(spacing::SPACE_2))
                        .child(shell.inline_edit_input.clone())
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .justify_between()
                                .gap(px(spacing::SPACE_2))
                                .child(
                                    div()
                                        .font_family(typography::FONT_TABULAR_MONO)
                                        .text_size(px(typography::TEXT_2XS))
                                        .text_color(mono_rgb(palette::TEXT_MUTED))
                                        .child("Enter Save · Shift+Enter Newline · Esc Cancel"),
                                )
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .gap(px(spacing::SPACE_1))
                                        .child(
                                            mono_ghost_button(
                                                SharedString::from(format!(
                                                    "edit-cancel-{scope_prefix}-{}",
                                                    msg.event_id
                                                )),
                                                "Cancel",
                                            )
                                            .on_click(
                                                cx.listener(|this, _, window, cx| {
                                                    this.cancel_inline_edit(Some(window), cx);
                                                }),
                                            ),
                                        )
                                        .child(
                                            mono_cta_button(
                                                SharedString::from(format!(
                                                    "edit-save-{scope_prefix}-{}",
                                                    msg.event_id
                                                )),
                                                "Save",
                                                true,
                                            )
                                            .on_click(
                                                cx.listener(|this, _, window, cx| {
                                                    this.save_inline_edit(window, cx);
                                                }),
                                            ),
                                        ),
                                ),
                        )
                        .into_any_element()
                } else {
                    render_markdown_message(
                        shell,
                        &msg.event_id,
                        scope_prefix,
                        body,
                        inline_emotes,
                        &resolved_packs.emoticons,
                        own_user_id,
                        own_display_name.as_deref(),
                        room_members_snapshot.as_ref(),
                        sender_can_notify_room,
                        cx,
                    )
                }
            }
            TimelinePayload::Sticker(meta) => {
                let (w, h) = clamp_sticker_box(meta.width, meta.height, 160.0, 128.0);
                let el_id = SharedString::from(format!("stk-{scope_prefix}-{}", msg.event_id));
                let box_el =
                    render_mxc_image_box(shell, el_id, &meta.mxc_uri, &meta.body, w, h, true);
                let (sticker_placeholder, sticker_box_w) =
                    match shell.media_assets.lookup(&meta.mxc_uri) {
                        MediaAssetView::Ready(img_arc) => {
                            (Some(img_arc.clone()), w + MEDIA_FRAME_CHROME_PX)
                        }
                        MediaAssetView::Failed(_) => (None, w + MEDIA_FRAME_CHROME_PX),
                        MediaAssetView::Absent | MediaAssetView::Loading => (None, w + 2.0),
                    };
                media_rendered_width_px = Some(sticker_box_w);
                let mxc_for_lb = meta.mxc_uri.clone();
                let body_for_lb = meta.body.clone();
                let dims_for_lb = meta.width.zip(meta.height);
                let clickable_box = div()
                    .id(SharedString::from(format!(
                        "stk-btn-{scope_prefix}-{}",
                        msg.event_id
                    )))
                    .self_start()
                    .cursor_pointer()
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.open_lightbox(
                            LightboxMediaSource::PublicMedia {
                                mxc_uri: mxc_for_lb.clone(),
                            },
                            body_for_lb.clone(),
                            dims_for_lb,
                            sticker_placeholder.clone(),
                            window,
                            cx,
                        );
                    }))
                    .child(box_el);
                div()
                    .flex()
                    .flex_col()
                    .gap(px(spacing::SPACE_MICRO))
                    .child(clickable_box)
                    .child(
                        div()
                            .font_family(typography::FONT_TABULAR_MONO)
                            .text_size(px(typography::TEXT_2XS))
                            .text_color(mono_rgb(palette::TEXT_MUTED))
                            .child(SharedString::from(format!("Sticker · {}", meta.body))),
                    )
                    .into_any_element()
            }
            TimelinePayload::Attachment(meta) => {
                let room_id_dl = msg.room_id.clone();
                let event_id_dl = msg.event_id.clone();
                let filename_dl = meta.filename.clone();
                let is_image = meta.mime_type.starts_with("image/");
                let is_audio = is_audio_attachment(meta);
                let size_label = meta
                    .size_bytes
                    .map(|b| format!(" · {}", format_byte_size(b)))
                    .unwrap_or_default();
                let dims_label = match (meta.width, meta.height) {
                    (Some(w), Some(h)) => format!(" · {w}×{h}"),
                    _ => String::new(),
                };
                let enc_tag = if meta.is_encrypted { "E2EE" } else { "Plain" };

                let (btn_label, is_busy) = match &dl_status {
                    Some(AttachmentDownloadStatus::Downloading) => ("...", true),
                    Some(AttachmentDownloadStatus::Saved(_)) => ("SAVE", false),
                    Some(AttachmentDownloadStatus::Failed(_)) => ("RETRY", false),
                    None => ("SAVE", false),
                };

                let status_note = match (&dl_status, &audio_err) {
                    (_, Some(err)) => Some(format!("Audio error: {err}")),
                    (Some(AttachmentDownloadStatus::Saved(name)), None) => {
                        Some(format!("Saved: {name}"))
                    }
                    (Some(AttachmentDownloadStatus::Failed(err)), None) => {
                        Some(format!("Error: {err}"))
                    }
                    _ => None,
                };

                if is_audio {
                    let room_id_play = msg.room_id.clone();
                    let event_id_play = msg.event_id.clone();
                    let is_active_audio = active_audio.is_some();
                    let is_playing = active_audio.as_ref().is_some_and(|a| a.is_playing);
                    let pos_ms = active_audio.as_ref().map_or(0, |a| a.position_ms);
                    let dur_ms = active_audio.as_ref().map_or(0, |a| a.duration_ms);
                    let progress_ratio = if dur_ms > 0 {
                        (pos_ms as f32 / dur_ms as f32).clamp(0.0, 1.0)
                    } else {
                        0.0
                    };
                    let play_label = if is_audio_pending {
                        "..."
                    } else if is_playing {
                        "PAUSE"
                    } else {
                        "PLAY"
                    };

                    div()
                        .w_full()
                        .max_w(px(if compact_width { 300.0 } else { 440.0 }))
                        .p(px(spacing::SPACE_2))
                        .bg(mono_rgb(palette::BG_ELEVATED))
                        .border_1()
                        .border_color(mono_rgb(palette::BORDER_SUBTLE))
                        .rounded(px(0.0))
                        .flex()
                        .flex_col()
                        .gap(px(spacing::SPACE_2))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(spacing::SPACE_2))
                                .child(
                                    div()
                                        .id(SharedString::from(format!(
                                            "aud-play-{scope_prefix}-{}",
                                            msg.event_id
                                        )))
                                        .px(px(spacing::SPACE_2))
                                        .py(px(spacing::SPACE_MICRO))
                                        .rounded(px(0.0))
                                        .border_1()
                                        .border_color(mono_rgb(palette::BORDER_STRONG))
                                        .font_family(typography::FONT_TABULAR_MONO)
                                        .text_size(px(typography::TEXT_2XS))
                                        .font_weight(FontWeight::BOLD)
                                        .cursor_pointer()
                                        .when(is_playing, |btn| {
                                            btn.bg(mono_rgb(palette::PURE_WHITE))
                                                .text_color(mono_rgb(palette::INVERT_FG))
                                        })
                                        .when(!is_playing, |btn| {
                                            btn.bg(mono_rgb(palette::BG_BASE))
                                                .text_color(mono_rgb(palette::TEXT_PRIMARY))
                                                .hover(|s| s.bg(mono_rgb(palette::BG_HOVER)))
                                        })
                                        .when(!is_audio_pending, |btn| {
                                            btn.on_click(cx.listener(move |this, _, _, cx| {
                                                this.toggle_audio_attachment_playback(
                                                    room_id_play.clone(),
                                                    event_id_play.clone(),
                                                    cx,
                                                );
                                            }))
                                        })
                                        .child(play_label),
                                )
                                .when(is_active_audio || is_audio_pending, |row| {
                                    row.child(
                                        mono_ghost_button(
                                            SharedString::from(format!(
                                                "aud-stop-{scope_prefix}-{}",
                                                msg.event_id
                                            )),
                                            "STOP",
                                        )
                                        .border_color(mono_rgb(palette::BORDER_STRONG))
                                        .on_click(
                                            cx.listener(|this, _, _, cx| {
                                                this.stop_audio_attachment_playback(cx);
                                            }),
                                        ),
                                    )
                                })
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .truncate()
                                        .font_family(typography::FONT_TABULAR_MONO)
                                        .text_size(px(typography::TEXT_XS))
                                        .text_color(mono_rgb(palette::TEXT_PRIMARY))
                                        .child(SharedString::from(meta.filename.clone())),
                                )
                                .child(
                                    mono_ghost_button(
                                        SharedString::from(format!(
                                            "dl-att-{scope_prefix}-{}",
                                            msg.event_id
                                        )),
                                        btn_label,
                                    )
                                    .border_color(mono_rgb(palette::BORDER_STRONG))
                                    .when(!is_busy, |btn| {
                                        btn.on_click(cx.listener(move |this, _, _, cx| {
                                            this.request_attachment_save(
                                                room_id_dl.clone(),
                                                event_id_dl.clone(),
                                                filename_dl.clone(),
                                                cx,
                                            );
                                        }))
                                    }),
                                ),
                        )
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(spacing::SPACE_2))
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w(px(64.0))
                                        .h(px(6.0))
                                        .bg(mono_rgb(palette::BG_VOID))
                                        .border_1()
                                        .border_color(mono_rgb(palette::BORDER_SUBTLE))
                                        .rounded(px(0.0))
                                        .child(
                                            div()
                                                .h_full()
                                                .bg(mono_rgb(palette::PURE_WHITE))
                                                .w(gpui::relative(progress_ratio)),
                                        ),
                                )
                                .child(
                                    div()
                                        .font_family(typography::FONT_TABULAR_MONO)
                                        .text_size(px(typography::TEXT_2XS))
                                        .text_color(mono_rgb(palette::TEXT_SECONDARY))
                                        .child(SharedString::from(format!(
                                            "{} / {}",
                                            format_media_duration_ms(pos_ms),
                                            format_media_duration_ms(dur_ms),
                                        ))),
                                )
                                .child(
                                    div()
                                        .font_family(typography::FONT_TABULAR_MONO)
                                        .text_size(px(typography::TEXT_2XS))
                                        .text_color(mono_rgb(palette::TEXT_MUTED))
                                        .child(SharedString::from(format!(
                                            "{enc_tag}{size_label} · {}",
                                            meta.mime_type
                                        ))),
                                ),
                        )
                        .when_some(status_note, |col, note| {
                            col.child(
                                div()
                                    .font_family(typography::FONT_TABULAR_MONO)
                                    .text_size(px(typography::TEXT_2XS))
                                    .text_color(mono_rgb(palette::TEXT_MUTED))
                                    .child(SharedString::from(note)),
                            )
                        })
                        .into_any_element()
                } else {
                    let preview_el = if is_image {
                        shell.request_private_image_preview(&msg.room_id, &msg.event_id);
                        let cache_key = private_asset_key(&msg.room_id, &msg.event_id);
                        let (max_w, max_h) = if compact_width {
                            (260.0, 200.0)
                        } else {
                            (420.0, 320.0)
                        };
                        let (pw, ph) = clamp_preview_box(
                            meta.width,
                            meta.height,
                            max_w,
                            max_h,
                            240.0_f32.min(max_w),
                            160.0_f32.min(max_h),
                        );
                        let (el, rendered_w) = match shell.private_image_assets.lookup(&cache_key) {
                            MediaAssetView::Ready(render_img) => {
                                let placeholder = render_img.clone();
                                let room_for_lb = msg.room_id.clone();
                                let event_for_lb = msg.event_id.clone();
                                let filename_for_lb = meta.filename.clone();
                                let dims_for_lb = meta.width.zip(meta.height);
                                (
                                    div()
                                        .id(SharedString::from(format!(
                                            "priv-img-btn-{scope_prefix}-{}",
                                            msg.event_id
                                        )))
                                        .self_start()
                                        .cursor_pointer()
                                        .p(px(spacing::SPACE_MICRO))
                                        .bg(mono_rgb(palette::BG_VOID))
                                        .border_1()
                                        .border_color(mono_rgb(palette::BORDER_SUBTLE))
                                        .hover(|s| s.border_color(mono_rgb(palette::BORDER_STRONG)))
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            this.open_lightbox(
                                                LightboxMediaSource::PrivateAttachment {
                                                    room_id: room_for_lb.clone(),
                                                    event_id: event_for_lb.clone(),
                                                },
                                                filename_for_lb.clone(),
                                                dims_for_lb,
                                                Some(placeholder.clone()),
                                                window,
                                                cx,
                                            );
                                        }))
                                        .child(
                                            img(ImageSource::Render(render_img.clone()))
                                                .id(SharedString::from(format!(
                                                    "priv-img-{scope_prefix}-{}",
                                                    msg.event_id
                                                )))
                                                .max_w(px(max_w))
                                                .max_h(px(max_h))
                                                .w(px(pw))
                                                .h(px(ph))
                                                .object_fit(ObjectFit::Contain),
                                        )
                                        .into_any_element(),
                                    pw + MEDIA_FRAME_CHROME_PX,
                                )
                            }
                            MediaAssetView::Failed(reason) => (
                                div()
                                    .px(px(spacing::SPACE_2))
                                    .py(px(spacing::SPACE_1))
                                    .bg(mono_rgb(palette::BG_ELEVATED))
                                    .border_1()
                                    .border_color(mono_rgb(palette::BORDER_SUBTLE))
                                    .font_family(typography::FONT_TABULAR_MONO)
                                    .text_size(px(typography::TEXT_2XS))
                                    .text_color(mono_rgb(palette::TEXT_MUTED))
                                    .child(SharedString::from(format!(
                                        "Preview unavailable: {reason}"
                                    )))
                                    .into_any_element(),
                                pw + MEDIA_FRAME_CHROME_PX,
                            ),
                            MediaAssetView::Absent | MediaAssetView::Loading => (
                                div()
                                    .w(px(pw.min(240.0)))
                                    .h(px(ph.min(120.0)))
                                    .bg(mono_rgb(palette::BG_VOID))
                                    .border_1()
                                    .border_color(mono_rgb(palette::BORDER_SUBTLE))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .font_family(typography::FONT_TABULAR_MONO)
                                    .text_size(px(typography::TEXT_2XS))
                                    .text_color(mono_rgb(palette::TEXT_MUTED))
                                    .child("Decrypting preview...")
                                    .into_any_element(),
                                pw.min(240.0) + 2.0,
                            ),
                        };
                        media_rendered_width_px = Some(rendered_w);
                        Some(el)
                    } else {
                        None
                    };

                    div()
                        .flex()
                        .flex_col()
                        .gap(px(spacing::SPACE_1))
                        .children(preview_el)
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .flex_wrap()
                                .gap(px(spacing::SPACE_2))
                                .child(
                                    div()
                                        .font_family(typography::FONT_TABULAR_MONO)
                                        .text_size(px(typography::TEXT_XS))
                                        .text_color(mono_rgb(palette::TEXT_SECONDARY))
                                        .child(SharedString::from(format!(
                                            "{} · {enc_tag}{size_label}{dims_label}",
                                            meta.filename
                                        ))),
                                )
                                .child(
                                    mono_ghost_button(
                                        SharedString::from(format!(
                                            "dl-att-{scope_prefix}-{}",
                                            msg.event_id
                                        )),
                                        btn_label,
                                    )
                                    .border_color(mono_rgb(palette::BORDER_STRONG))
                                    .when(!is_busy, |btn| {
                                        btn.on_click(cx.listener(move |this, _, _, cx| {
                                            this.request_attachment_save(
                                                room_id_dl.clone(),
                                                event_id_dl.clone(),
                                                filename_dl.clone(),
                                                cx,
                                            );
                                        }))
                                    }),
                                ),
                        )
                        .when_some(status_note, |col, note| {
                            col.child(
                                div()
                                    .font_family(typography::FONT_TABULAR_MONO)
                                    .text_size(px(typography::TEXT_2XS))
                                    .text_color(mono_rgb(palette::TEXT_MUTED))
                                    .child(SharedString::from(note)),
                            )
                        })
                        .into_any_element()
                }
            }
            TimelinePayload::UnableToDecrypt { .. } => {
                let can_retry = can_retry_decryption_for_message(msg);
                let retry_room_id = msg.room_id.clone();
                let retry_event_id = msg.event_id.clone();
                div()
                    .w_full()
                    .min_w_0()
                    .flex()
                    .items_center()
                    .gap(px(spacing::SPACE_2))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .font_family(typography::FONT_UI_SANS)
                            .text_size(px(typography::TEXT_XS))
                            .italic()
                            .text_color(mono_rgb(palette::TEXT_MUTED))
                            .child("Encrypted message — unlock with Recovery Key"),
                    )
                    .when(can_retry, |row| {
                        let room_id = retry_room_id.clone();
                        let event_id = retry_event_id.clone();
                        row.child(
                            mono_ghost_button(
                                SharedString::from(format!(
                                    "utd-retry-{scope_prefix}-{}",
                                    msg.event_id
                                )),
                                "[RETRY DECRYPTION]",
                            )
                            .flex_shrink_0()
                            .on_click(cx.listener(
                                move |this, _, _, cx| {
                                    this.dispatch(CoreCommand::RetryMessageDecryption {
                                        room_id: room_id.clone(),
                                        event_id: event_id.clone(),
                                    });
                                    cx.notify();
                                },
                            )),
                        )
                    })
                    .when(recovery_incomplete, |row| {
                        row.child(
                            mono_inline_action(
                                SharedString::from(format!(
                                    "utd-unlock-{scope_prefix}-{}",
                                    msg.event_id
                                )),
                                "Unlock",
                            )
                            .flex_shrink_0()
                            .text_color(mono_rgb(palette::TEXT_MUTED))
                            .on_click(cx.listener(
                                |this, _, window, cx| {
                                    this.open_account_recovery_settings(window, cx);
                                },
                            )),
                        )
                    })
                    .into_any_element()
            }
            TimelinePayload::SystemPinNotice { .. } | TimelinePayload::SystemCallNotice { .. } => {
                div().into_any_element()
            }
            TimelinePayload::Redacted => div()
                .font_family(typography::FONT_TABULAR_MONO)
                .text_size(px(typography::TEXT_XS))
                .text_color(mono_rgb(palette::TEXT_MUTED))
                .child("Message deleted")
                .into_any_element(),
        }
    };

    let mut reaction_pills: Vec<AnyElement> = Vec::with_capacity(msg.reactions.len());
    for (idx, group) in msg.reactions.iter().enumerate() {
        let room_id_rx = msg.room_id.clone();
        let target_id_rx = msg.event_id.clone();
        let key_rx = group.key.clone();
        let is_own = own_user_id.is_some_and(|me| group.senders.contains(me));

        let custom_mxc = if let Some(sc) = group
            .key
            .strip_prefix(':')
            .and_then(|s| s.strip_suffix(':'))
        {
            resolved_packs
                .emoticons
                .get(sc)
                .map(|r| (sc.to_owned(), r.entry.mxc_uri.clone()))
        } else if group.key.starts_with("mxc://") {
            Some(("emoji".to_owned(), group.key.clone()))
        } else {
            None
        };

        let (bg, fg, border) = if is_own {
            (
                palette::PURE_WHITE,
                palette::INVERT_FG,
                palette::BORDER_BRIGHT,
            )
        } else {
            (
                palette::BG_ELEVATED,
                palette::TEXT_SECONDARY,
                palette::BORDER_SUBTLE,
            )
        };

        if let Some((sc, mxc_uri)) = custom_mxc {
            let img_el = render_mxc_image_box(
                shell,
                SharedString::from(format!("rx-img-{scope_prefix}-{}-{idx}", msg.event_id)),
                &mxc_uri,
                &sc,
                16.0,
                16.0,
                false,
            );
            reaction_pills.push(
                div()
                    .id(SharedString::from(format!(
                        "rx-{scope_prefix}-{}-{idx}",
                        msg.event_id
                    )))
                    .cursor_pointer()
                    .px(px(6.0))
                    .py(px(spacing::SPACE_MICRO))
                    .bg(mono_rgb(bg))
                    .border_1()
                    .border_color(mono_rgb(border))
                    .hover(|s| s.border_color(mono_rgb(palette::BORDER_STRONG)))
                    .flex()
                    .items_center()
                    .gap(px(spacing::SPACE_1))
                    .on_click(cx.listener(move |this, _, _, _| {
                        this.dispatch(CoreCommand::ToggleReaction {
                            room_id: room_id_rx.clone(),
                            target_event_id: target_id_rx.clone(),
                            key: key_rx.clone(),
                        });
                    }))
                    .child(img_el)
                    .child(
                        div()
                            .font_family(typography::FONT_TABULAR_MONO)
                            .text_size(px(typography::TEXT_XS))
                            .text_color(mono_rgb(fg))
                            .child(SharedString::from(group.senders.len().to_string())),
                    )
                    .into_any_element(),
            );
        } else {
            let label = format!("{} {}", group.key, group.senders.len());
            reaction_pills.push(
                div()
                    .id(SharedString::from(format!(
                        "rx-{scope_prefix}-{}-{idx}",
                        msg.event_id
                    )))
                    .cursor_pointer()
                    .px(px(6.0))
                    .py(px(spacing::SPACE_MICRO))
                    .bg(mono_rgb(bg))
                    .border_1()
                    .border_color(mono_rgb(border))
                    .hover(|s| s.border_color(mono_rgb(palette::BORDER_STRONG)))
                    .font_family(typography::FONT_TABULAR_MONO)
                    .text_size(px(typography::TEXT_XS))
                    .text_color(mono_rgb(fg))
                    .when(is_own, |el| el.font_weight(FontWeight::BOLD))
                    .on_click(cx.listener(move |this, _, _, _| {
                        this.dispatch(CoreCommand::ToggleReaction {
                            room_id: room_id_rx.clone(),
                            target_event_id: target_id_rx.clone(),
                            key: key_rx.clone(),
                        });
                    }))
                    .child(SharedString::from(label))
                    .into_any_element(),
            );
        }
    }

    let quick_picker_popover = if is_reaction_picker_open {
        let query = shell
            .reaction_picker_filter
            .read(cx)
            .text()
            .trim()
            .to_ascii_lowercase();
        let quick_unicode_keys = ["👍", "👎", "❤️", "🔥", "😂", "👀", "✅", "🎉"];
        let unicode_candidates: Vec<&'static str> = if query.is_empty() {
            quick_unicode_keys.to_vec()
        } else {
            filter_standard_emojis(&query)
                .into_iter()
                .flat_map(|(_, items)| items.into_iter().map(|e| e.emoji))
                .take(16)
                .collect()
        };

        let mut unicode_btns = Vec::with_capacity(unicode_candidates.len());
        for (u_idx, u_key) in unicode_candidates.iter().enumerate() {
            let r_id = msg.room_id.clone();
            let e_id = msg.event_id.clone();
            let key_str = (*u_key).to_owned();
            unicode_btns.push(
                mono_ghost_button(
                    SharedString::from(format!("qr-u-{scope_prefix}-{}-{u_idx}", msg.event_id)),
                    *u_key,
                )
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.pick_quick_reaction(r_id.clone(), e_id.clone(), key_str.clone(), cx);
                }))
                .into_any_element(),
            );
        }

        let matching_custom: Vec<(String, String)> = resolved_packs
            .emoticons
            .iter()
            .filter(|(sc, _)| query.is_empty() || sc.to_ascii_lowercase().contains(&query))
            .take(16)
            .map(|(sc, entry)| (sc.clone(), entry.entry.mxc_uri.clone()))
            .collect();

        let mut custom_btns = Vec::with_capacity(matching_custom.len());
        for (c_idx, (sc, mxc_uri)) in matching_custom.into_iter().enumerate() {
            let r_id = msg.room_id.clone();
            let e_id = msg.event_id.clone();
            let react_key = format!(":{sc}:");
            let img_el = render_mxc_image_box(
                shell,
                SharedString::from(format!("qr-cimg-{scope_prefix}-{}-{c_idx}", msg.event_id)),
                &mxc_uri,
                &sc,
                18.0,
                18.0,
                false,
            );
            custom_btns.push(
                div()
                    .id(SharedString::from(format!(
                        "qr-c-{scope_prefix}-{}-{c_idx}",
                        msg.event_id
                    )))
                    .cursor_pointer()
                    .px(px(spacing::SPACE_1))
                    .py(px(spacing::SPACE_MICRO))
                    .bg(mono_rgb(palette::BG_BASE))
                    .border_1()
                    .border_color(mono_rgb(palette::BORDER_SUBTLE))
                    .hover(|s| {
                        s.bg(mono_rgb(palette::BG_HOVER))
                            .border_color(mono_rgb(palette::BORDER_STRONG))
                    })
                    .flex()
                    .items_center()
                    .gap(px(spacing::SPACE_1))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.pick_quick_reaction(r_id.clone(), e_id.clone(), react_key.clone(), cx);
                    }))
                    .child(img_el)
                    .child(
                        div()
                            .font_family(typography::FONT_TABULAR_MONO)
                            .text_size(px(typography::TEXT_2XS))
                            .text_color(mono_rgb(palette::TEXT_SECONDARY))
                            .child(SharedString::from(format!(":{sc}:"))),
                    )
                    .into_any_element(),
            );
        }

        let no_matches = unicode_btns.is_empty() && custom_btns.is_empty();

        Some(
            div()
                .w_full()
                .mt(px(spacing::SPACE_1))
                .flex()
                .justify_end()
                .child(
                    div()
                        .id(SharedString::from(format!(
                            "qr-popover-{scope_prefix}-{}",
                            msg.event_id
                        )))
                        .on_mouse_down(gpui::MouseButton::Left, |_, _, cx| {
                            cx.stop_propagation();
                        })
                        .when(!compact_width, |el| el.w(px(320.0)))
                        .when(compact_width, |el| el.w_full().max_w(px(320.0)))
                        .p(px(spacing::SPACE_2))
                        .bg(mono_rgb(palette::BG_ELEVATED))
                        .border_2()
                        .border_color(mono_rgb(palette::BORDER_BRIGHT))
                        .shadow(tactile_hard_shadow(palette::BORDER_STRONG))
                        .flex()
                        .flex_col()
                        .gap(px(spacing::SPACE_2))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .justify_between()
                                .gap(px(spacing::SPACE_2))
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .child(shell.reaction_picker_filter.clone()),
                                )
                                .child(
                                    mono_ghost_button(
                                        SharedString::from(format!(
                                            "qr-close-{scope_prefix}-{}",
                                            msg.event_id
                                        )),
                                        "Esc",
                                    )
                                    .on_click(cx.listener(
                                        |this, _, _, cx| {
                                            this.close_reaction_picker(cx);
                                        },
                                    )),
                                ),
                        )
                        .when(!unicode_btns.is_empty(), |box_el| {
                            box_el.child(
                                div()
                                    .flex()
                                    .items_center()
                                    .flex_wrap()
                                    .gap(px(spacing::SPACE_1))
                                    .children(unicode_btns),
                            )
                        })
                        .when(!custom_btns.is_empty(), |box_el| {
                            box_el.child(
                                div()
                                    .pt(px(spacing::SPACE_1))
                                    .border_t_1()
                                    .border_color(mono_rgb(palette::BORDER_SUBTLE))
                                    .flex()
                                    .flex_wrap()
                                    .gap(px(spacing::SPACE_1))
                                    .children(custom_btns),
                            )
                        })
                        .when(no_matches, |box_el| {
                            box_el.child(
                                div()
                                    .font_family(typography::FONT_TABULAR_MONO)
                                    .text_size(px(typography::TEXT_2XS))
                                    .text_color(mono_rgb(palette::TEXT_MUTED))
                                    .child("No matching reactions"),
                            )
                        }),
                ),
        )
    } else {
        None
    };

    let thread_chip = if !in_thread_drawer {
        msg.thread_summary.as_ref().map(|summary| {
            let root_id = summary.root_event_id.clone();
            let noun = if summary.reply_count == 1 {
                "reply"
            } else {
                "replies"
            };
            mono_ghost_button(
                SharedString::from(format!("thread-open-{}", msg.event_id)),
                format!("Thread · {} {noun} →", summary.reply_count),
            )
            .on_click(cx.listener(move |this, _, window, cx| {
                this.open_thread(root_id.clone(), cx);
                this.thread_composer_input
                    .update(cx, |input, cx| input.focus(window, cx));
            }))
        })
    } else {
        None
    };

    let can_interact = !matches!(
        msg.payload,
        TimelinePayload::Redacted | TimelinePayload::UnableToDecrypt { .. }
    ) && !matches!(msg.delivery, DeliveryState::Sending { .. });
    let can_edit_own =
        can_interact && is_own_message && matches!(msg.payload, TimelinePayload::Text { .. });
    let can_redact_own =
        can_interact && (is_own_message || shell.state().can_redact_others_in_room(&msg.room_id));

    let edit_initial_body = match &msg.payload {
        TimelinePayload::Text { body, .. } => body.clone(),
        _ => String::new(),
    };

    let ev_for_reply = msg.event_id.clone();
    let ev_for_thread = msg.event_id.clone();
    let room_for_edit = msg.room_id.clone();
    let ev_for_edit = msg.event_id.clone();
    let room_for_redact_arm = msg.room_id.clone();
    let ev_for_redact_arm = msg.event_id.clone();
    let room_for_redact_confirm = msg.room_id.clone();
    let ev_for_redact_confirm = msg.event_id.clone();
    let room_for_react = msg.room_id.clone();
    let ev_for_react = msg.event_id.clone();
    let room_for_pin = msg.room_id.clone();
    let ev_for_pin = msg.event_id.clone();
    let copyable_text = extract_copyable_message_text(msg);
    let copy_text_key = format!("copy-txt-{scope_prefix}-{}", msg.event_id);
    let copy_link_key = format!("copy-lnk-{scope_prefix}-{}", msg.event_id);
    let can_copy_permalink = msg.event_id.starts_with('$');
    let room_for_link = msg.room_id.clone();
    let ev_for_link = msg.event_id.clone();

    let is_continuation = grouping == TimelineRowGrouping::Continuation;
    let show_header = !is_continuation;
    let row_group = SharedString::from(format!("row-grp-{scope_prefix}-{}", msg.event_id));
    let time_label = SharedString::from(short_hhmm(&msg.formatted_time).to_owned());
    let pin_action_bar = is_confirming_redact || is_reaction_picker_open;
    let sender_display = msg.display_sender();
    let sender_initials = derive_monogram_initials(&sender_display);
    let sender_for_avatar = msg.sender.clone();
    let display_for_avatar = sender_display.clone();
    let sender_for_name = msg.sender.clone();
    let display_for_name = sender_display.clone();

    let mut row = div()
        .id(SharedString::from(format!(
            "msg-row-{scope_prefix}-{}",
            msg.event_id
        )))
        .relative()
        .group(row_group.clone())
        .w_full()
        .min_w_0()
        .min_h(px(24.0))
        .px(px(spacing::SPACE_2))
        .when(is_highlighted, |el| {
            el.bg(mono_rgb(palette::BG_HOVER))
                .border_l_2()
                .border_t_1()
                .border_b_1()
                .border_color(mono_rgb(palette::BORDER_BRIGHT))
        })
        .when(
            !is_highlighted && mention_highlight == MentionRowHighlight::SelfMention,
            |el| {
                el.bg(mono_rgb(palette::BG_ELEVATED))
                    .border_l_2()
                    .border_color(mono_rgb(palette::PURE_WHITE))
                    .hover(|s| s.bg(mono_rgb(palette::BG_HOVER)))
            },
        )
        .when(
            !is_highlighted && mention_highlight == MentionRowHighlight::RoomMention,
            |el| {
                el.bg(semantic_rgb(semantic::WARN_BG))
                    .border_l_2()
                    .border_color(semantic_rgb(semantic::WARN_BORDER))
                    .hover(|s| s.bg(semantic_rgb(semantic::WARN_BG_HOVER)))
            },
        )
        .when(
            !is_highlighted && mention_highlight == MentionRowHighlight::None,
            |el| el.hover(|s| s.bg(mono_rgb(palette::BG_ELEVATED))),
        );

    row = match grouping {
        TimelineRowGrouping::FirstRow => row.pt(px(spacing::SPACE_1)).pb(px(spacing::SPACE_MICRO)),
        TimelineRowGrouping::GroupStart => {
            if date_divider.is_some() {
                row.pt(px(spacing::SPACE_1)).pb(px(spacing::SPACE_MICRO))
            } else {
                row.pt(px(spacing::SPACE_3)).pb(px(spacing::SPACE_MICRO))
            }
        }
        TimelineRowGrouping::Continuation => row.py(px(spacing::SPACE_MICRO)),
    };

    let sender_avatar_url =
        resolve_sender_avatar_url(shell.state(), &msg.room_id, &msg.sender).map(str::to_owned);
    let gutter = if show_header {
        div()
            .w(px(spacing::TIMESTAMP_GUTTER_WIDTH))
            .flex_shrink_0()
            .pt(px(spacing::SPACE_MICRO))
            .pr(px(spacing::SPACE_3))
            .flex()
            .justify_end()
            .child(
                div()
                    .id(SharedString::from(format!(
                        "msg-avatar-{scope_prefix}-{}",
                        msg.event_id
                    )))
                    .cursor_pointer()
                    .hover(|s| s.opacity(0.85))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.open_user_profile(
                            sender_for_avatar.clone(),
                            Some(display_for_avatar.clone()),
                            window,
                            cx,
                        );
                    }))
                    .child(render_avatar_or_monogram(
                        shell,
                        SharedString::from(format!(
                            "msg-avatar-img-{scope_prefix}-{}",
                            msg.event_id
                        )),
                        sender_avatar_url.as_deref(),
                        &sender_initials,
                        28.0,
                    )),
            )
            .into_any_element()
    } else {
        div()
            .w(px(spacing::TIMESTAMP_GUTTER_WIDTH))
            .flex_shrink_0()
            .pt(px(spacing::SPACE_MICRO))
            .pr(px(spacing::SPACE_3))
            .flex()
            .justify_end()
            .opacity(0.0)
            .group_hover(row_group.clone(), |s| s.opacity(1.0))
            .font_family(typography::FONT_TABULAR_MONO)
            .text_size(px(typography::TEXT_2XS))
            .text_color(mono_rgb(palette::TEXT_MUTED))
            .child(time_label.clone())
            .into_any_element()
    };

    let mut content_col = div()
        .flex_1()
        .min_w_0()
        .flex()
        .flex_col()
        .gap(px(spacing::SPACE_MICRO))
        .children(reply_banner);

    if show_header {
        content_col = content_col.child(
            div()
                .flex()
                .items_center()
                .flex_wrap()
                .gap(px(spacing::SPACE_2))
                .min_w_0()
                .child(
                    div()
                        .id(SharedString::from(format!(
                            "msg-sender-{scope_prefix}-{}",
                            msg.event_id
                        )))
                        .cursor_pointer()
                        .font_family(typography::FONT_TABULAR_MONO)
                        .text_size(px(typography::TEXT_SM))
                        .font_weight(FontWeight::BOLD)
                        .text_color(mono_rgb(palette::PURE_WHITE))
                        .hover(|s| s.text_color(mono_rgb(palette::TEXT_SECONDARY)))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.open_user_profile(
                                sender_for_name.clone(),
                                Some(display_for_name.clone()),
                                window,
                                cx,
                            );
                        }))
                        .child(SharedString::from(sender_display)),
                )
                .child(
                    div()
                        .font_family(typography::FONT_TABULAR_MONO)
                        .text_size(px(typography::TEXT_2XS))
                        .text_color(mono_rgb(palette::TEXT_MUTED))
                        .child(time_label),
                )
                .when(
                    msg.is_edited && !matches!(msg.payload, TimelinePayload::Redacted),
                    |hdr| {
                        hdr.child(
                            div()
                                .font_family(typography::FONT_TABULAR_MONO)
                                .text_size(px(typography::TEXT_2XS))
                                .text_color(mono_rgb(palette::TEXT_MUTED))
                                .child("(edited)"),
                        )
                    },
                )
                .when(
                    is_pinned && !matches!(msg.payload, TimelinePayload::Redacted),
                    |hdr| {
                        hdr.child(
                            div()
                                .px(px(spacing::SPACE_1))
                                .border_1()
                                .border_color(mono_rgb(palette::BORDER_SUBTLE))
                                .font_family(typography::FONT_TABULAR_MONO)
                                .text_size(px(typography::TEXT_2XS))
                                .text_color(mono_rgb(palette::TEXT_SECONDARY))
                                .child("PINNED"),
                        )
                    },
                )
                .when_some(delivery_suffix, |hdr, tag| {
                    hdr.child(render_delivery_status_with_actions(
                        tag,
                        show_failed_actions,
                        scope_prefix,
                        &msg.room_id,
                        &msg.event_id,
                        cx,
                    ))
                }),
        );
    }

    content_col = content_col.child(body_el);

    if is_continuation
        && ((msg.is_edited && !matches!(msg.payload, TimelinePayload::Redacted))
            || (is_pinned && !matches!(msg.payload, TimelinePayload::Redacted))
            || delivery_suffix.is_some())
    {
        content_col = content_col.child(
            div()
                .flex()
                .items_center()
                .flex_wrap()
                .gap(px(spacing::SPACE_2))
                .when(
                    msg.is_edited && !matches!(msg.payload, TimelinePayload::Redacted),
                    |meta| {
                        meta.child(
                            div()
                                .font_family(typography::FONT_TABULAR_MONO)
                                .text_size(px(typography::TEXT_2XS))
                                .text_color(mono_rgb(palette::TEXT_MUTED))
                                .child("(edited)"),
                        )
                    },
                )
                .when(
                    is_pinned && !matches!(msg.payload, TimelinePayload::Redacted),
                    |meta| {
                        meta.child(
                            div()
                                .px(px(spacing::SPACE_1))
                                .border_1()
                                .border_color(mono_rgb(palette::BORDER_SUBTLE))
                                .font_family(typography::FONT_TABULAR_MONO)
                                .text_size(px(typography::TEXT_2XS))
                                .text_color(mono_rgb(palette::TEXT_SECONDARY))
                                .child("PINNED"),
                        )
                    },
                )
                .when_some(delivery_suffix, |meta, tag| {
                    meta.child(render_delivery_status_with_actions(
                        tag,
                        show_failed_actions,
                        scope_prefix,
                        &msg.room_id,
                        &msg.event_id,
                        cx,
                    ))
                }),
        );
    }

    let receipt_summary = if !in_thread_drawer {
        shell
            .state()
            .room_read_state_for(&msg.room_id)
            .and_then(|rs| rs.receipts_by_event.get(&msg.event_id))
            .and_then(|users| format_read_receipts_summary(users))
    } else {
        None
    };

    content_col = content_col
        .children(quick_picker_popover)
        .when(!reaction_pills.is_empty() || thread_chip.is_some(), |col| {
            col.child(
                div()
                    .pt(px(spacing::SPACE_MICRO))
                    .flex()
                    .items_center()
                    .flex_wrap()
                    .gap(px(spacing::SPACE_1))
                    .children(reaction_pills)
                    .children(thread_chip),
            )
        })
        .when_some(receipt_summary, |col, summary| {
            col.child(
                div()
                    .pt(px(spacing::SPACE_MICRO))
                    .font_family(typography::FONT_TABULAR_MONO)
                    .text_size(px(typography::TEXT_2XS))
                    .text_color(mono_rgb(palette::TEXT_MUTED))
                    .child(SharedString::from(summary)),
            )
        });

    let can_forward = crate::modals::forward_modal::is_forwardable_timeline_item(msg);
    let forward_target = can_forward.then(|| {
        crate::modals::forward_modal::ForwardMessageTarget::from_timeline_item(
            msg.room_id.clone(),
            msg,
        )
    });

    let mut action_labels: Vec<&str> = Vec::with_capacity(9);
    if !in_thread_drawer {
        action_labels.push("Reply");
        action_labels.push("Thread");
    }
    action_labels.push("React");
    if can_forward {
        action_labels.push("Forward");
    }
    if copyable_text.is_some() {
        action_labels.push(
            if copied_feedback_key.as_deref() == Some(copy_text_key.as_str()) {
                "Copied"
            } else {
                "Copy"
            },
        );
    }
    if can_copy_permalink {
        action_labels.push(
            if copied_feedback_key.as_deref() == Some(copy_link_key.as_str()) {
                "Copied"
            } else {
                "Link"
            },
        );
    }
    if let Some(currently_pinned) = pin_toggle_state {
        action_labels.push(if currently_pinned { "Unpin" } else { "Pin" });
    }
    if can_edit_own && !is_inline_editing {
        action_labels.push("Edit");
    }
    if can_redact_own && !is_confirming_redact {
        action_labels.push("Del");
    } else if can_redact_own && is_confirming_redact {
        action_labels.push("Confirm Delete");
        action_labels.push("Cancel");
    }
    let media_anchor = media_rendered_width_px.map(|media_w| {
        let bar_w = estimate_action_bar_width_px(&action_labels);
        compute_media_hover_bar_anchor(media_w, bar_w, available_content_width_px, compact_width)
    });

    // Hide the top-right hover action bar completely while the row is in inline-edit mode.
    let action_bar = if can_interact && !is_inline_editing {
        let bar = div()
            .id(SharedString::from(format!(
                "row-actions-{scope_prefix}-{}",
                msg.event_id
            )))
            .absolute()
            .map(|el| match media_anchor {
                Some(MediaHoverBarAnchor::LeftAligned { left_px }) => {
                    el.top(px(0.0)).left(px(left_px))
                }
                Some(MediaHoverBarAnchor::RightInsideContent { right_px }) => {
                    el.top(px(0.0)).right(px(right_px))
                }
                None => el.top(px(spacing::SPACE_MICRO)).right(px(spacing::SPACE_2)),
            })
            .bg(mono_rgb(palette::BG_ELEVATED))
            .border_1()
            .border_color(mono_rgb(palette::BORDER_SUBTLE))
            .flex()
            .items_center()
            .when(!pin_action_bar, |el| {
                el.opacity(0.0).group_hover(row_group, |s| s.opacity(1.0))
            })
            .when(!in_thread_drawer, |actions| {
                actions
                    .child(
                        mono_inline_action(
                            format!("act-reply-{scope_prefix}-{}", msg.event_id),
                            "Reply",
                        )
                        .on_click(cx.listener(
                            move |this, _, window, cx| {
                                this.set_main_reply_target(Some(ev_for_reply.clone()), cx);
                                this.composer_input
                                    .update(cx, |input, cx| input.focus(window, cx));
                            },
                        )),
                    )
                    .child(
                        mono_inline_action(
                            format!("act-thread-{scope_prefix}-{}", msg.event_id),
                            "Thread",
                        )
                        .on_click(cx.listener(
                            move |this, _, window, cx| {
                                this.open_thread(ev_for_thread.clone(), cx);
                                this.thread_composer_input
                                    .update(cx, |input, cx| input.focus(window, cx));
                            },
                        )),
                    )
            })
            .child(
                mono_inline_action(
                    format!("act-react-{scope_prefix}-{}", msg.event_id),
                    "React",
                )
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.toggle_reaction_picker(
                        room_for_react.clone(),
                        ev_for_react.clone(),
                        window,
                        cx,
                    );
                })),
            )
            .when_some(forward_target, |actions, fwd_target| {
                actions.child(
                    mono_inline_action(
                        format!("act-fwd-{scope_prefix}-{}", msg.event_id),
                        "Forward",
                    )
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.open_forward_modal(fwd_target.clone(), window, cx);
                    })),
                )
            })
            .when_some(copyable_text, |actions, text_to_copy| {
                let label = if copied_feedback_key.as_deref() == Some(copy_text_key.as_str()) {
                    "Copied"
                } else {
                    "Copy"
                };
                let fb_key = copy_text_key.clone();
                actions.child(
                    mono_inline_action(format!("act-copy-{scope_prefix}-{}", msg.event_id), label)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.copy_to_clipboard_with_feedback(
                                fb_key.clone(),
                                text_to_copy.clone(),
                                cx,
                            );
                        })),
                )
            })
            .when(can_copy_permalink, |actions| {
                let label = if copied_feedback_key.as_deref() == Some(copy_link_key.as_str()) {
                    "Copied"
                } else {
                    "Link"
                };
                let fb_key = copy_link_key.clone();
                let room_id = room_for_link.clone();
                let event_id = ev_for_link.clone();
                actions.child(
                    mono_inline_action(format!("act-link-{scope_prefix}-{}", msg.event_id), label)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            let url = build_matrix_permalink(&room_id, &event_id);
                            this.copy_to_clipboard_with_feedback(fb_key.clone(), url, cx);
                        })),
                )
            })
            .when_some(pin_toggle_state, |actions, currently_pinned| {
                let label = format_pin_action_label(currently_pinned, pending_pin_state);
                let is_pending = pending_pin_state.is_some();
                let room_id = room_for_pin.clone();
                let event_id = ev_for_pin.clone();
                actions.child(
                    mono_inline_action(format!("act-pin-{scope_prefix}-{}", msg.event_id), label)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if is_pending {
                                return;
                            }
                            if currently_pinned {
                                this.dispatch(CoreCommand::UnpinMessage {
                                    room_id: room_id.clone(),
                                    event_id: event_id.clone(),
                                });
                            } else {
                                this.dispatch(CoreCommand::PinMessage {
                                    room_id: room_id.clone(),
                                    event_id: event_id.clone(),
                                });
                            }
                            cx.notify();
                        })),
                )
            })
            .when(can_edit_own && !is_inline_editing, |actions| {
                actions.child(
                    mono_inline_action(format!("act-edit-{scope_prefix}-{}", msg.event_id), "Edit")
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.begin_inline_edit(
                                room_for_edit.clone(),
                                ev_for_edit.clone(),
                                edit_initial_body.clone(),
                                window,
                                cx,
                            );
                        })),
                )
            })
            .when(can_redact_own && !is_confirming_redact, |actions| {
                actions.child(
                    mono_inline_action(format!("act-del-{scope_prefix}-{}", msg.event_id), "Del")
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.arm_redact_confirmation(
                                room_for_redact_arm.clone(),
                                ev_for_redact_arm.clone(),
                                cx,
                            );
                        })),
                )
            })
            .when(can_redact_own && is_confirming_redact, |actions| {
                actions
                    .child(
                        mono_cta_button(
                            SharedString::from(format!("act-cdel-{scope_prefix}-{}", msg.event_id)),
                            "Confirm Delete",
                            true,
                        )
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.confirm_redact(
                                room_for_redact_confirm.clone(),
                                ev_for_redact_confirm.clone(),
                                cx,
                            );
                        })),
                    )
                    .child(
                        mono_inline_action(
                            format!("act-xdel-{scope_prefix}-{}", msg.event_id),
                            "Cancel",
                        )
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.cancel_redact_confirmation(cx);
                        })),
                    )
            });
        Some(bar)
    } else {
        None
    };

    let (media_action_bar, row_action_bar) = if media_anchor.is_some() {
        (action_bar, None)
    } else {
        (None, action_bar)
    };
    let row_el = row
        .child(
            div()
                .flex()
                .items_start()
                .w_full()
                .min_w_0()
                .child(gutter)
                .child(
                    content_col
                        .when(media_anchor.is_some(), |col| col.relative())
                        .children(media_action_bar),
                ),
        )
        .children(row_action_bar)
        .into_any_element();

    wrap_row_with_dividers(
        row_el,
        &msg.room_id,
        &msg.event_id,
        show_unread_divider && !in_thread_drawer,
        date_divider,
        cx,
    )
}

fn wrap_row_with_dividers(
    mut wrapped: AnyElement,
    room_id: &str,
    event_id: &str,
    show_unread_divider: bool,
    date_divider: Option<&str>,
    cx: &mut Context<RatrixShell>,
) -> AnyElement {
    if show_unread_divider {
        let room_id_mark = room_id.to_owned();
        let unread_el = div()
            .w_full()
            .px(px(spacing::SPACE_2))
            .py(px(spacing::SPACE_2))
            .flex()
            .items_center()
            .gap(px(spacing::SPACE_2))
            .child(
                div()
                    .flex_1()
                    .h(px(borders::HAIRLINE_DIVIDER))
                    .bg(mono_rgb(palette::BORDER_BRIGHT)),
            )
            .child(
                div()
                    .flex_shrink_0()
                    .px(px(spacing::SPACE_2))
                    .py(px(spacing::SPACE_MICRO))
                    .bg(mono_rgb(palette::PURE_WHITE))
                    .font_family(typography::FONT_TABULAR_MONO)
                    .text_size(px(typography::TEXT_2XS))
                    .font_weight(FontWeight::BOLD)
                    .text_color(mono_rgb(palette::INVERT_FG))
                    .child("NEW MESSAGES"),
            )
            .child(
                mono_ghost_button(
                    SharedString::from(format!("unread-mark-read-{event_id}")),
                    "[MARK AS READ]",
                )
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.mark_room_as_read(room_id_mark.clone(), None, cx);
                })),
            )
            .child(
                div()
                    .flex_1()
                    .h(px(borders::HAIRLINE_DIVIDER))
                    .bg(mono_rgb(palette::BORDER_BRIGHT)),
            );

        wrapped = div()
            .w_full()
            .flex()
            .flex_col()
            .child(unread_el)
            .child(wrapped)
            .into_any_element();
    }

    if let Some(divider_label) = date_divider {
        div()
            .w_full()
            .flex()
            .flex_col()
            .child(
                div()
                    .w_full()
                    .px(px(spacing::SPACE_2))
                    .pt(px(spacing::SPACE_3))
                    .pb(px(spacing::SPACE_2))
                    .flex()
                    .items_center()
                    .gap(px(spacing::SPACE_3))
                    .child(
                        div()
                            .flex_1()
                            .h(px(borders::HAIRLINE_DIVIDER))
                            .bg(mono_rgb(palette::BORDER_SUBTLE)),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .font_family(typography::FONT_TABULAR_MONO)
                            .text_size(px(typography::TEXT_2XS))
                            .font_weight(FontWeight::BOLD)
                            .text_color(mono_rgb(palette::TEXT_MUTED))
                            .child(SharedString::from(divider_label.to_owned())),
                    )
                    .child(
                        div()
                            .flex_1()
                            .h(px(borders::HAIRLINE_DIVIDER))
                            .bg(mono_rgb(palette::BORDER_SUBTLE)),
                    ),
            )
            .child(wrapped)
            .into_any_element()
    } else {
        wrapped
    }
}

pub(crate) fn format_pin_action_label(
    currently_pinned: bool,
    pending: Option<bool>,
) -> &'static str {
    match pending {
        Some(true) => "Pinning...",
        Some(false) => "Unpinning...",
        None if currently_pinned => "Unpin",
        None => "Pin",
    }
}

#[cfg(test)]
mod pin_row_tests {
    use super::format_pin_action_label;

    #[test]
    fn format_pin_action_label_reflects_optimistic_pending_state() {
        assert_eq!(format_pin_action_label(false, None), "Pin");
        assert_eq!(format_pin_action_label(true, None), "Unpin");
        assert_eq!(format_pin_action_label(false, Some(true)), "Pinning...");
        assert_eq!(format_pin_action_label(true, Some(false)), "Unpinning...");
    }
}

#[cfg(test)]
mod mention_highlight_tests {
    use std::collections::BTreeMap;

    use ratrix_core::{DeliveryState, TimelineEventItem, TimelinePayload};

    use super::{classify_timeline_mention_highlight, MentionRowHighlight};

    fn text_event(sender: &str, body: &str) -> TimelineEventItem {
        TimelineEventItem {
            event_id: "$ev".to_owned(),
            room_id: "!r:hs".to_owned(),
            sender: sender.to_owned(),
            sender_display_name: None,
            timestamp_ms: 1_000,
            formatted_time: "00:00:01".to_owned(),
            payload: TimelinePayload::Text {
                body: body.to_owned(),
                inline_emotes: BTreeMap::new(),
            },
            in_reply_to: None,
            thread_root_id: None,
            thread_summary: None,
            reactions: Vec::new(),
            is_encrypted: false,
            delivery: DeliveryState::Sent,
            is_edited: false,
            latest_edit_ts_ms: None,
        }
    }

    #[test]
    fn classify_timeline_mention_highlight_covers_self_room_unprivileged_and_own_msgs() {
        let direct_mxid = text_event("@bob:hs", "Hey @alice:hs!");
        assert_eq!(
            classify_timeline_mention_highlight(
                &direct_mxid,
                Some("@alice:hs"),
                Some("Alice"),
                false
            ),
            MentionRowHighlight::SelfMention
        );

        let room_privileged = text_event("@mod:hs", "@room meeting now");
        assert_eq!(
            classify_timeline_mention_highlight(
                &room_privileged,
                Some("@alice:hs"),
                Some("Alice"),
                true
            ),
            MentionRowHighlight::RoomMention
        );

        // Unprivileged sender cannot trigger @room highlight.
        assert_eq!(
            classify_timeline_mention_highlight(
                &room_privileged,
                Some("@alice:hs"),
                Some("Alice"),
                false
            ),
            MentionRowHighlight::None
        );

        // Self-authored messages never highlight.
        let own_msg = text_event("@alice:hs", "@room and @alice:hs");
        assert_eq!(
            classify_timeline_mention_highlight(&own_msg, Some("@alice:hs"), Some("Alice"), true),
            MentionRowHighlight::None
        );

        // Redacted messages never highlight.
        let mut redacted = direct_mxid.clone();
        redacted.payload = TimelinePayload::Redacted;
        assert_eq!(
            classify_timeline_mention_highlight(&redacted, Some("@alice:hs"), Some("Alice"), true),
            MentionRowHighlight::None
        );

        // System pin notices never highlight.
        let mut pin_notice = direct_mxid.clone();
        pin_notice.payload = TimelinePayload::SystemPinNotice {
            target_event_id: "$target".to_owned(),
        };
        assert_eq!(
            classify_timeline_mention_highlight(
                &pin_notice,
                Some("@alice:hs"),
                Some("Alice"),
                true
            ),
            MentionRowHighlight::None
        );

        // System call notices (Missed / Declined / Ended) never trigger mention highlights.
        for (kind, duration_secs) in [
            (ratrix_core::CallNoticeKind::Missed, None),
            (ratrix_core::CallNoticeKind::Declined, None),
            (ratrix_core::CallNoticeKind::Ended, Some(252)),
        ] {
            let mut call_notice = direct_mxid.clone();
            call_notice.payload = TimelinePayload::SystemCallNotice {
                kind,
                caller_mxid: "@bob:hs".to_owned(),
                caller_display_name: Some("Bob".to_owned()),
                duration_secs,
                notification_event_id: Some("$ring1".to_owned()),
            };
            assert_eq!(
                classify_timeline_mention_highlight(
                    &call_notice,
                    Some("@alice:hs"),
                    Some("Alice"),
                    true
                ),
                MentionRowHighlight::None
            );
        }
        assert_eq!(ratrix_core::format_call_duration_mm_ss(252), "04:12");
        assert_eq!(ratrix_core::format_call_duration_mm_ss(5), "00:05");
    }
}
