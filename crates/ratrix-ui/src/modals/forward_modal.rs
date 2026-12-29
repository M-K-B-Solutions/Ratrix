//! Sharp `0px` monochrome Forward Message modal with instant fuzzy room/DM filtering.

use gpui::{
    div, prelude::*, px, AnyElement, App, Context, Entity, Focusable, FontWeight, MouseButton,
    SharedString, Window,
};
use ratrix_core::{
    is_fuzzy_subsequence, validate_forward_source_item, AppState, CoreCommand, RoomItem, RoomKind,
    TimelineEventItem,
};
use ratrix_theme::{palette, semantic, spacing, typography};

use crate::{
    components::text_input::MonoTextInput,
    shell::RatrixShell,
    style::{
        modal_scrim_bg, mono_cta_button, mono_framed_action_button, mono_hairline_h,
        mono_modal_header, mono_rgb, mono_section_overline, semantic_rgb,
    },
};

/// Snapshot of the source message selected for forwarding.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForwardMessageTarget {
    pub source_room_id: String,
    pub event_id: String,
    pub sender_label: String,
    pub snippet: String,
}

impl ForwardMessageTarget {
    pub fn from_timeline_item(room_id: String, item: &TimelineEventItem) -> Self {
        Self {
            source_room_id: room_id,
            event_id: item.event_id.clone(),
            sender_label: item.display_sender(),
            snippet: item.payload.short_snippet(),
        }
    }
}

/// Interactive state for the Forward Message modal.
pub struct ForwardModalFormState {
    pub target: Option<ForwardMessageTarget>,
    pub filter_input: Entity<MonoTextInput>,
}

impl ForwardModalFormState {
    pub fn new(cx: &mut Context<RatrixShell>) -> Self {
        Self {
            target: None,
            filter_input: cx
                .new(|cx| MonoTextInput::new("Filter rooms and DMs...", false, true, cx)),
        }
    }

    pub fn open_for(&mut self, target: ForwardMessageTarget, cx: &mut Context<RatrixShell>) {
        self.target = Some(target);
        self.filter_input.update(cx, |inp, cx| inp.clear(cx));
    }

    pub fn focus_filter(&self, window: &mut Window, cx: &mut App) {
        let handle = self.filter_input.read(cx).focus_handle(cx);
        window.focus(&handle, cx);
    }

    pub fn reset(&mut self, cx: &mut Context<RatrixShell>) {
        self.target = None;
        self.filter_input.update(cx, |inp, cx| inp.clear(cx));
    }
}

/// Returns `true` when `item` is eligible to show the hover `[Forward]` action.
#[inline]
pub fn is_forwardable_timeline_item(item: &TimelineEventItem) -> bool {
    validate_forward_source_item(item).is_ok()
}

/// Filters joined, sendable rooms & DMs matching `query` via substring or fuzzy subsequence.
///
/// Excludes invited rooms and read-only rooms lacking send permission.
pub fn filter_forward_rooms<'a>(state: &'a AppState, query: &str) -> Vec<&'a RoomItem> {
    let q = query.trim().to_ascii_lowercase();
    let mut matches: Vec<&'a RoomItem> = state
        .rooms
        .iter()
        .filter(|room| !room.is_invited && state.can_send_messages_in_room(&room.id))
        .filter(|room| {
            if q.is_empty() {
                return true;
            }
            let name_lc = room.name.to_ascii_lowercase();
            let topic_lc = room.topic.to_ascii_lowercase();
            let peer_lc = room
                .dm_peer_mxid
                .as_deref()
                .unwrap_or("")
                .to_ascii_lowercase();
            name_lc.contains(&q)
                || topic_lc.contains(&q)
                || peer_lc.contains(&q)
                || is_fuzzy_subsequence(&q, &name_lc)
                || (!peer_lc.is_empty() && is_fuzzy_subsequence(&q, &peer_lc))
        })
        .collect();

    matches.sort_by(|a, b| {
        b.last_activity_ts
            .cmp(&a.last_activity_ts)
            .then_with(|| {
                a.name
                    .to_ascii_lowercase()
                    .cmp(&b.name.to_ascii_lowercase())
            })
            .then_with(|| a.id.cmp(&b.id))
    });
    matches
}

/// Constructs the [`CoreCommand::ForwardMessage`] dispatch payload for a selected target room.
#[inline]
pub fn build_forward_command(source: &ForwardMessageTarget, target_room_id: &str) -> CoreCommand {
    CoreCommand::ForwardMessage {
        source_room_id: source.source_room_id.clone(),
        event_id: source.event_id.clone(),
        target_room_id: target_room_id.to_owned(),
    }
}

pub fn render_forward_modal(shell: &RatrixShell, cx: &mut Context<RatrixShell>) -> AnyElement {
    let state = shell.state();
    let form = &shell.forward_modal_form;
    let Some(source) = form.target.clone() else {
        return div().into_any_element();
    };
    let query = form.filter_input.read(cx).text().to_owned();
    let candidates = filter_forward_rooms(state, &query);
    let forward_state = &state.forward_state;
    let is_busy = forward_state.busy;
    let succeeded_room_id = forward_state.last_succeeded_target_room_id.clone();
    let last_error = forward_state.last_error.clone();

    let rows: Vec<AnyElement> = candidates
        .into_iter()
        .map(|room| {
            let room_id = room.id.clone();
            let room_name = room.name.clone();
            let is_direct = room.is_direct;
            let is_voice = room.kind == RoomKind::Voice;
            let is_encrypted = room.is_encrypted;
            let is_sending_this =
                is_busy && forward_state.target_room_id.as_deref() == Some(room.id.as_str());
            let is_sent_this = succeeded_room_id.as_deref() == Some(room.id.as_str());
            let src_for_click = source.clone();

            let prefix = if is_direct {
                "DM"
            } else if is_voice {
                "V"
            } else {
                "#"
            };

            let btn_label = if is_sending_this {
                "SENDING..."
            } else if is_sent_this {
                "[SENT]"
            } else {
                "[SEND]"
            };

            div()
                .id(SharedString::from(format!("forward-target-{}", room.id)))
                .px(px(spacing::SPACE_3))
                .py(px(spacing::SPACE_2))
                .bg(mono_rgb(palette::BG_BASE))
                .border_1()
                .border_color(mono_rgb(palette::BORDER_SUBTLE))
                .hover(|s| s.border_color(mono_rgb(palette::BORDER_STRONG)))
                .flex()
                .items_center()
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
                                .px(px(spacing::SPACE_1))
                                .bg(mono_rgb(palette::BG_ELEVATED))
                                .border_1()
                                .border_color(mono_rgb(palette::BORDER_SUBTLE))
                                .font_family(typography::FONT_TABULAR_MONO)
                                .text_size(px(typography::TEXT_2XS))
                                .font_weight(FontWeight::BOLD)
                                .text_color(mono_rgb(palette::TEXT_MUTED))
                                .child(prefix),
                        )
                        .child(
                            div()
                                .min_w_0()
                                .flex_1()
                                .truncate()
                                .font_family(typography::FONT_UI_SANS)
                                .text_size(px(typography::TEXT_SM))
                                .text_color(mono_rgb(palette::TEXT_PRIMARY))
                                .child(SharedString::from(room_name)),
                        )
                        .when(is_encrypted, |row| {
                            row.child(
                                div()
                                    .font_family(typography::FONT_TABULAR_MONO)
                                    .text_size(px(typography::TEXT_2XS))
                                    .text_color(mono_rgb(palette::TEXT_MUTED))
                                    .child("E2EE"),
                            )
                        }),
                )
                .child(
                    if is_sent_this {
                        mono_framed_action_button(
                            SharedString::from(format!("forward-send-{}", room.id)),
                            btn_label,
                        )
                    } else {
                        mono_cta_button(
                            SharedString::from(format!("forward-send-{}", room.id)),
                            btn_label,
                            !is_busy,
                        )
                    }
                    .when(!is_busy, |btn| {
                        btn.on_click(cx.listener(move |this, _, _, cx| {
                            this.dispatch(build_forward_command(&src_for_click, &room_id));
                            cx.notify();
                        }))
                    }),
                )
                .into_any_element()
        })
        .collect();

    div()
        .id("forward-modal-backdrop")
        .occlude()
        .absolute()
        .inset_0()
        .bg(modal_scrim_bg())
        .flex()
        .items_center()
        .justify_center()
        .p(px(spacing::SPACE_6))
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(|this, _, window, cx| {
                this.close_modal(window, cx);
            }),
        )
        .child(
            div()
                .id("forward-modal-panel")
                .on_mouse_down(MouseButton::Left, |_, _, cx| {
                    cx.stop_propagation();
                })
                .w(px(500.0))
                .max_h(px(540.0))
                .bg(mono_rgb(palette::BG_ELEVATED))
                .border_1()
                .border_color(mono_rgb(palette::BORDER_STRONG))
                .flex()
                .flex_col()
                .child(mono_modal_header(
                    "Forward Message",
                    "forward-modal-close-btn",
                    cx.listener(|this, _, window, cx| {
                        this.close_modal(window, cx);
                    }),
                ))
                .child(
                    div()
                        .p(px(spacing::SPACE_4))
                        .flex()
                        .flex_col()
                        .gap(px(spacing::SPACE_3))
                        // Source preview
                        .child(
                            div()
                                .p(px(spacing::SPACE_2))
                                .bg(mono_rgb(palette::BG_BASE))
                                .border_1()
                                .border_color(mono_rgb(palette::BORDER_SUBTLE))
                                .flex()
                                .flex_col()
                                .gap(px(spacing::SPACE_MICRO))
                                .child(
                                    div()
                                        .font_family(typography::FONT_TABULAR_MONO)
                                        .text_size(px(typography::TEXT_2XS))
                                        .font_weight(FontWeight::BOLD)
                                        .text_color(mono_rgb(palette::TEXT_MUTED))
                                        .child(SharedString::from(format!(
                                            "FROM {}",
                                            source.sender_label
                                        ))),
                                )
                                .child(
                                    div()
                                        .font_family(typography::FONT_UI_SANS)
                                        .text_size(px(typography::TEXT_XS))
                                        .text_color(mono_rgb(palette::TEXT_PRIMARY))
                                        .child(SharedString::from(source.snippet)),
                                ),
                        )
                        // Inline status banners
                        .when_some(last_error, |col, err| {
                            col.child(
                                div()
                                    .px(px(spacing::SPACE_3))
                                    .py(px(spacing::SPACE_2))
                                    .bg(semantic_rgb(semantic::DANGER_BG))
                                    .border_1()
                                    .border_color(semantic_rgb(semantic::DANGER_BORDER))
                                    .font_family(typography::FONT_TABULAR_MONO)
                                    .text_size(px(typography::TEXT_XS))
                                    .text_color(semantic_rgb(semantic::DANGER_FG))
                                    .child(SharedString::from(format!("[ERROR] {err}"))),
                            )
                        })
                        .when(succeeded_room_id.is_some() && !is_busy, |col| {
                            col.child(
                                div()
                                    .px(px(spacing::SPACE_3))
                                    .py(px(spacing::SPACE_2))
                                    .bg(semantic_rgb(semantic::OK_BG))
                                    .border_1()
                                    .border_color(semantic_rgb(semantic::OK_BORDER))
                                    .font_family(typography::FONT_TABULAR_MONO)
                                    .text_size(px(typography::TEXT_XS))
                                    .text_color(semantic_rgb(semantic::OK_FG))
                                    .child("[OK] Message forwarded."),
                            )
                        })
                        .child(mono_hairline_h())
                        .child(mono_section_overline("SELECT DESTINATION ROOM OR DM"))
                        .child(form.filter_input.clone())
                        .child(
                            div()
                                .id("forward-modal-room-list")
                                .max_h(px(280.0))
                                .overflow_y_scroll()
                                .flex()
                                .flex_col()
                                .gap(px(spacing::SPACE_1))
                                .when(rows.is_empty(), |list| {
                                    list.child(
                                        div()
                                            .py(px(spacing::SPACE_4))
                                            .font_family(typography::FONT_TABULAR_MONO)
                                            .text_size(px(typography::TEXT_XS))
                                            .text_color(mono_rgb(palette::TEXT_MUTED))
                                            .child("No matching sendable rooms or DMs."),
                                    )
                                })
                                .children(rows),
                        ),
                ),
        )
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use ratrix_core::{
        AppState, BackendEvent, DeliveryState, RoomItem, RoomKind, TimelineEventItem,
        TimelinePayload, SYNTHETIC_DM_SPACE_ID,
    };

    use super::*;

    fn mk_room(id: &str, name: &str, is_direct: bool, is_invited: bool, ts: u64) -> RoomItem {
        RoomItem {
            id: id.to_owned(),
            space_id: SYNTHETIC_DM_SPACE_ID.to_owned(),
            name: name.to_owned(),
            topic: String::new(),
            kind: RoomKind::Text,
            is_direct,
            dm_peer_mxid: is_direct.then(|| format!("@{}:matrix.org", name.to_ascii_lowercase())),
            is_encrypted: true,
            is_invited,
            unread_count: 0,
            active_participants: 0,
            last_activity_ts: Some(ts),
        }
    }

    #[test]
    fn forward_modal_filters_sendable_rooms_and_builds_command() {
        let mut state = AppState::empty_logged_out();
        state.reduce_backend_event(BackendEvent::TopologyUpdated {
            spaces: vec![],
            rooms: vec![
                mk_room("!gen:matrix.org", "General Chat", false, false, 100),
                mk_room("!dm:matrix.org", "Bob", true, false, 200),
                mk_room("!inv:matrix.org", "Invited Room", false, true, 300),
                mk_room("!ro:matrix.org", "Read Only", false, false, 250),
            ],
            space_topics: BTreeMap::new(),
            space_unjoined_rooms: BTreeMap::new(),
            dm_peer_statuses: BTreeMap::new(),
        });
        state.reduce_backend_event(BackendEvent::RoomMembersUpdated {
            room_id: "!ro:matrix.org".to_owned(),
            snapshot: ratrix_core::RoomMembersSnapshot {
                local_power_level: 0,
                events_default: 50,
                ..ratrix_core::RoomMembersSnapshot::default()
            },
        });

        // Empty query returns only joined, sendable rooms sorted by recency.
        let all = filter_forward_rooms(&state, "");
        let ids: Vec<&str> = all.iter().map(|r| r.id.as_str()).collect();
        assert_eq!(ids, vec!["!dm:matrix.org", "!gen:matrix.org"]);

        // Fuzzy query matches "General Chat" via "gnch".
        let fuzzy = filter_forward_rooms(&state, "gnch");
        assert_eq!(fuzzy.len(), 1);
        assert_eq!(fuzzy[0].id, "!gen:matrix.org");

        // Command dispatch payload matches selected source + target.
        let target = ForwardMessageTarget {
            source_room_id: "!gen:matrix.org".to_owned(),
            event_id: "$ev42:matrix.org".to_owned(),
            sender_label: "Alice".to_owned(),
            snippet: "Hello".to_owned(),
        };
        assert_eq!(
            build_forward_command(&target, "!dm:matrix.org"),
            CoreCommand::ForwardMessage {
                source_room_id: "!gen:matrix.org".to_owned(),
                event_id: "$ev42:matrix.org".to_owned(),
                target_room_id: "!dm:matrix.org".to_owned(),
            }
        );

        // Forwardable item guard blocks redacted/UTD and allows sent text.
        let sent_text = TimelineEventItem {
            event_id: "$ev42:matrix.org".to_owned(),
            room_id: "!gen:matrix.org".to_owned(),
            sender: "@alice:matrix.org".to_owned(),
            sender_display_name: None,
            timestamp_ms: 10,
            formatted_time: "00:00".to_owned(),
            payload: TimelinePayload::Text {
                body: "Hello".to_owned(),
                inline_emotes: BTreeMap::new(),
            },
            in_reply_to: None,
            thread_root_id: None,
            thread_summary: None,
            reactions: vec![],
            is_encrypted: true,
            delivery: DeliveryState::Sent,
            is_edited: false,
            latest_edit_ts_ms: None,
        };
        assert!(is_forwardable_timeline_item(&sent_text));

        let mut redacted = sent_text.clone();
        redacted.payload = TimelinePayload::Redacted;
        assert!(!is_forwardable_timeline_item(&redacted));
    }
}
