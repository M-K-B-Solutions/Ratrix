//! Shared sidebar helpers: room labels, DM deduplication, quick-switcher trigger, and pending invites.

use std::collections::{BTreeMap, HashMap};

use gpui::{div, prelude::*, px, AnyElement, Context, FontWeight, SharedString};
use ratrix_core::{
    state::IncomingCallState, CoreCommand, DmPeerStatus, PendingInvite, RoomItem, RoomKind,
};
use ratrix_theme::{palette, semantic, spacing, typography};

use crate::{
    shell::RatrixShell,
    style::{mono_cta_button, mono_ghost_button, mono_rgb, mono_section_overline, semantic_rgb},
    views::{
        call_stage::{
            cap_sidebar_call_participants, CallParticipantBadge, SIDEBAR_CALL_PARTICIPANT_CAP,
        },
        participant_mixer::render_sidebar_voice_participant_row,
    },
};

/// Formats a room label with `# ` for non-DM text channels, `◈ ` for voice rooms,
/// and no `# ` prefix for Direct Messages.
pub(crate) fn format_room_label(room: &RoomItem) -> String {
    if room.is_direct {
        match room.kind {
            RoomKind::Text => room.name.clone(),
            RoomKind::Voice => format!("◈ {}", room.name),
        }
    } else {
        match room.kind {
            RoomKind::Text => format!("# {}", room.name),
            RoomKind::Voice => format!("◈ {}", room.name),
        }
    }
}

/// Formats a subtle single-line notice for outbound 1:1 DMs whose peer has not joined.
pub fn format_dm_peer_status_notice(
    is_direct: bool,
    peer_label: &str,
    status: Option<DmPeerStatus>,
) -> Option<String> {
    if !is_direct {
        return None;
    }
    match status {
        Some(DmPeerStatus::Invited) => {
            Some(format!("Waiting for {peer_label} to accept your invite..."))
        }
        Some(DmPeerStatus::Left) => Some(format!("{peer_label} has left this direct message.")),
        Some(DmPeerStatus::Joined) | None => None,
    }
}

/// Counts pending direct-message invitations (`invite.is_direct`).
#[inline]
pub fn count_direct_pending_invites(pending_invites: &[PendingInvite]) -> usize {
    pending_invites.iter().filter(|inv| inv.is_direct).count()
}

/// Deduplicates 1:1 DM rooms sharing the same `dm_peer_mxid`, preserving non-DM rooms in order.
///
/// Preference order per peer MXID:
/// 1. Joined (`!is_invited`) over invited (`is_invited`).
/// 2. Peer membership: `Joined` > `Invited` > unknown (`None`) > `Left`.
/// 3. Higher `unread_count`.
/// 4. Deterministic `room.id` descending (so newer/higher-ID duplicates stay stable across renders).
pub fn dedupe_dm_rooms_by_peer<'a>(
    rooms: impl IntoIterator<Item = &'a RoomItem>,
    dm_peer_statuses: &BTreeMap<String, DmPeerStatus>,
) -> Vec<&'a RoomItem> {
    let rank = |room: &'a RoomItem| -> (u8, u8, u32, &'a str) {
        let joined_rank = u8::from(!room.is_invited);
        let peer_rank = match dm_peer_statuses.get(&room.id).copied() {
            Some(DmPeerStatus::Joined) => 3,
            Some(DmPeerStatus::Invited) => 2,
            None => 1,
            Some(DmPeerStatus::Left) => 0,
        };
        (joined_rank, peer_rank, room.unread_count, room.id.as_str())
    };

    let mut out: Vec<&'a RoomItem> = Vec::new();
    let mut best_index_by_peer: Option<HashMap<&'a str, usize>> = None;

    for room in rooms {
        if room.is_direct {
            if let Some(peer) = room.dm_peer_mxid.as_deref() {
                let peer_key = peer.trim();
                if !peer_key.is_empty() {
                    let map = best_index_by_peer.get_or_insert_with(HashMap::new);
                    if let Some(&idx) = map.get(peer_key) {
                        if rank(room) > rank(out[idx]) {
                            out[idx] = room;
                        }
                        continue;
                    }
                    map.insert(peer_key, out.len());
                }
            }
        }
        out.push(room);
    }

    out
}

/// Applies strict 3-tier DM hop-to-top ordering to direct-message rooms while preserving
/// the relative order of non-DM rooms:
/// - **Tier 0:** DMs with an active incoming call ring (sorted by ring timestamp descending).
/// - **Tier 1:** DMs with an active ongoing call (`active_call_participants > 0`).
/// - **Tier 2:** Normal DMs sorted descending by `last_activity_ts` (`Some` > `None`),
///   tie-broken by `unread_count` descending, then `room.id` ascending.
pub fn sort_dm_rooms_three_tier<'a>(
    rooms: Vec<&'a RoomItem>,
    incoming_call: Option<&IncomingCallState>,
    active_call_counts: impl Fn(&str) -> usize,
) -> Vec<&'a RoomItem> {
    if !rooms.iter().any(|r| r.is_direct) {
        return rooms;
    }
    let mut non_dms: Vec<&'a RoomItem> = Vec::with_capacity(rooms.len());
    let mut dms: Vec<&'a RoomItem> = Vec::new();
    for room in rooms {
        if room.is_direct {
            dms.push(room);
        } else {
            non_dms.push(room);
        }
    }

    if dms.len() > 1 {
        dms.sort_by(|a, b| {
            let tier_and_key = |room: &&'a RoomItem| -> (
                u8,
                std::cmp::Reverse<u64>,
                std::cmp::Reverse<u32>,
                &'a str,
            ) {
                if let Some(inc) = incoming_call.filter(|inc| inc.room_id == room.id) {
                    return (
                        0,
                        std::cmp::Reverse(inc.received_ts_ms),
                        std::cmp::Reverse(room.unread_count),
                        room.id.as_str(),
                    );
                }
                let live_count = active_call_counts(&room.id).max(room.active_participants);
                if live_count > 0 {
                    return (
                        1,
                        std::cmp::Reverse(room.last_activity_ts.unwrap_or(0)),
                        std::cmp::Reverse(room.unread_count),
                        room.id.as_str(),
                    );
                }
                (
                    2,
                    std::cmp::Reverse(room.last_activity_ts.unwrap_or(0)),
                    std::cmp::Reverse(room.unread_count),
                    room.id.as_str(),
                )
            };
            tier_and_key(a).cmp(&tier_and_key(b))
        });
    }

    non_dms.extend(dms);
    non_dms
}

/// Renders a crisp semantic-green `INCOMING CALL` badge for a ringing DM sidebar row.
pub(crate) fn render_sidebar_incoming_call_badge() -> AnyElement {
    div()
        .flex_shrink_0()
        .px(px(spacing::SPACE_1))
        .py(px(1.0))
        .rounded(px(2.0))
        .bg(semantic_rgb(semantic::OK_BG))
        .border_1()
        .border_color(semantic_rgb(semantic::OK_BORDER))
        .font_family(typography::FONT_TABULAR_MONO)
        .text_size(px(typography::TEXT_2XS))
        .line_height(px(typography::LINE_HEIGHT_COMPACT))
        .font_weight(FontWeight::BOLD)
        .text_color(semantic_rgb(semantic::OK_FG))
        .whitespace_nowrap()
        .child("INCOMING CALL")
        .into_any_element()
}

/// Returns `true` when the `PENDING INVITES` section/strip should be displayed.
#[inline]
pub const fn should_show_pending_invites(pending_invites: &[PendingInvite]) -> bool {
    !pending_invites.is_empty()
}

pub(crate) fn render_sidebar_quick_switcher_trigger(
    id: &'static str,
    is_open: bool,
    cx: &mut Context<RatrixShell>,
) -> AnyElement {
    let (bg, fg, hint_fg, border) = if is_open {
        (
            palette::PURE_WHITE,
            palette::INVERT_FG,
            palette::INVERT_FG,
            palette::BORDER_BRIGHT,
        )
    } else {
        (
            palette::BG_BASE,
            palette::TEXT_SECONDARY,
            palette::TEXT_MUTED,
            palette::BORDER_SUBTLE,
        )
    };

    div()
        .flex_shrink_0()
        .px(px(spacing::SPACE_2))
        .py(px(spacing::SPACE_1))
        .border_b_1()
        .border_color(mono_rgb(palette::BORDER_SUBTLE))
        .child(
            div()
                .id(id)
                .cursor_pointer()
                .w_full()
                .px(px(spacing::SPACE_2))
                .py(px(spacing::SPACE_1))
                .bg(mono_rgb(bg))
                .text_color(mono_rgb(fg))
                .border_1()
                .border_color(mono_rgb(border))
                .flex()
                .items_center()
                .justify_between()
                .gap(px(spacing::SPACE_2))
                .when(!is_open, |el| {
                    el.hover(|s| {
                        s.bg(mono_rgb(palette::BG_HOVER))
                            .text_color(mono_rgb(palette::PURE_WHITE))
                            .border_color(mono_rgb(palette::BORDER_STRONG))
                    })
                })
                .on_click(cx.listener(|this, _, window, cx| {
                    this.toggle_quick_jump(window, cx);
                }))
                .child(
                    div()
                        .font_family(typography::FONT_TABULAR_MONO)
                        .text_size(px(typography::TEXT_2XS))
                        .font_weight(FontWeight::BOLD)
                        .child("> JUMP"),
                )
                .child(
                    div()
                        .font_family(typography::FONT_TABULAR_MONO)
                        .text_size(px(typography::TEXT_2XS))
                        .text_color(mono_rgb(hint_fg))
                        .child("[CTRL+K]"),
                ),
        )
        .into_any_element()
}

pub(crate) fn render_sidebar_section(
    header: &'static str,
    trailing_action: Option<AnyElement>,
    rows: Vec<AnyElement>,
) -> AnyElement {
    div()
        .flex()
        .flex_col()
        .gap(px(spacing::SPACE_MICRO))
        .child(
            div()
                .px(px(spacing::SPACE_3))
                .pb(px(spacing::SPACE_1))
                .flex()
                .items_center()
                .justify_between()
                .gap(px(spacing::SPACE_2))
                .child(mono_section_overline(header))
                .children(trailing_action),
        )
        .children(rows)
        .into_any_element()
}

pub(crate) fn render_pending_invite_row(
    invite: &PendingInvite,
    id_prefix: &'static str,
    cx: &mut Context<RatrixShell>,
) -> AnyElement {
    let room_id_accept = invite.room_id.clone();
    let room_id_decline = invite.room_id.clone();
    let kind_tag = invite.kind_tag();
    let inviter_label = invite.inviter_label();

    div()
        .id(SharedString::from(format!(
            "{id_prefix}-pending-inv-{}",
            invite.room_id
        )))
        .mx(px(spacing::SPACE_2))
        .px(px(spacing::SPACE_2))
        .py(px(spacing::SPACE_2))
        .bg(mono_rgb(palette::BG_BASE))
        .border_l_2()
        .border_color(mono_rgb(if invite.is_direct {
            palette::BORDER_BRIGHT
        } else {
            palette::BORDER_STRONG
        }))
        .flex()
        .flex_col()
        .gap(px(spacing::SPACE_1))
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(spacing::SPACE_1))
                .min_w_0()
                .child(
                    div()
                        .flex_shrink_0()
                        .font_family(typography::FONT_TABULAR_MONO)
                        .text_size(px(typography::TEXT_2XS))
                        .font_weight(FontWeight::BOLD)
                        .text_color(mono_rgb(palette::TEXT_SECONDARY))
                        .child(kind_tag),
                )
                .child(
                    div()
                        .min_w_0()
                        .flex_1()
                        .truncate()
                        .font_family(typography::FONT_TABULAR_MONO)
                        .text_size(px(typography::TEXT_XS))
                        .font_weight(FontWeight::BOLD)
                        .text_color(mono_rgb(palette::PURE_WHITE))
                        .child(SharedString::from(invite.name.clone())),
                ),
        )
        .when_some(inviter_label, |col, inviter| {
            col.child(
                div()
                    .truncate()
                    .font_family(typography::FONT_TABULAR_MONO)
                    .text_size(px(typography::TEXT_2XS))
                    .text_color(mono_rgb(palette::TEXT_MUTED))
                    .child(SharedString::from(format!("from {inviter}"))),
            )
        })
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(spacing::SPACE_1))
                .child(
                    mono_cta_button(
                        SharedString::from(format!(
                            "{id_prefix}-pending-accept-{}",
                            invite.room_id
                        )),
                        "[ACCEPT]",
                        true,
                    )
                    .px(px(6.0))
                    .py(px(2.0))
                    .on_click(cx.listener(move |this, _, _, _| {
                        this.dispatch(CoreCommand::AcceptInvite {
                            room_id: room_id_accept.clone(),
                        });
                    })),
                )
                .child(
                    mono_ghost_button(
                        SharedString::from(format!(
                            "{id_prefix}-pending-decline-{}",
                            invite.room_id
                        )),
                        "[DECLINE]",
                    )
                    .px(px(6.0))
                    .py(px(2.0))
                    .on_click(cx.listener(move |this, _, _, _| {
                        this.dispatch(CoreCommand::DeclineInvite {
                            room_id: room_id_decline.clone(),
                        });
                    })),
                ),
        )
        .into_any_element()
}

pub(crate) fn render_pending_invites_section(
    pending_invites: &[PendingInvite],
    id_prefix: &'static str,
    cx: &mut Context<RatrixShell>,
) -> Option<AnyElement> {
    if !should_show_pending_invites(pending_invites) {
        return None;
    }
    let rows: Vec<AnyElement> = pending_invites
        .iter()
        .map(|invite| render_pending_invite_row(invite, id_prefix, cx))
        .collect();
    let count_badge = div()
        .font_family(typography::FONT_TABULAR_MONO)
        .text_size(px(typography::TEXT_2XS))
        .font_weight(FontWeight::BOLD)
        .text_color(mono_rgb(palette::PURE_WHITE))
        .child(SharedString::from(format!("[{}]", pending_invites.len())))
        .into_any_element();
    Some(render_sidebar_section(
        "PENDING INVITES",
        Some(count_badge),
        rows,
    ))
}

/// Renders a crisp semantic-green active-call indicator + participant count badge for sidebar
/// channel rows (Layouts A & B).
pub(crate) fn render_sidebar_active_call_pill(count: usize) -> AnyElement {
    div()
        .flex_shrink_0()
        .px(px(spacing::SPACE_1))
        .py(px(1.0))
        .bg(semantic_rgb(semantic::OK_BG))
        .border_1()
        .border_color(semantic_rgb(semantic::OK_BORDER))
        .flex()
        .items_center()
        .gap(px(3.0))
        .child(
            div()
                .font_family(typography::FONT_TABULAR_MONO)
                .text_size(px(typography::TEXT_2XS))
                .line_height(px(typography::LINE_HEIGHT_COMPACT))
                .font_weight(FontWeight::BOLD)
                .text_color(semantic_rgb(semantic::OK_FG))
                .child(SharedString::from(format!("● {count}"))),
        )
        .into_any_element()
}

/// Renders a quick `[JOIN]` button on an active sidebar call channel row when the local user
/// is not yet connected to any call.
pub(crate) fn render_sidebar_quick_join_button(
    id_prefix: &'static str,
    room_id: &str,
    cx: &mut Context<RatrixShell>,
) -> AnyElement {
    let join_room_id = room_id.to_owned();
    div()
        .id(SharedString::from(format!(
            "{id_prefix}-quick-join-{room_id}"
        )))
        .flex_shrink_0()
        .cursor_pointer()
        .px(px(spacing::SPACE_1))
        .py(px(1.0))
        .bg(semantic_rgb(semantic::OK_BG))
        .border_1()
        .border_color(semantic_rgb(semantic::OK_BORDER))
        .text_color(semantic_rgb(semantic::OK_FG))
        .hover(|s| {
            s.bg(semantic_rgb(semantic::OK_BG_HOVER))
                .border_color(semantic_rgb(semantic::OK_FG))
        })
        .on_click(cx.listener(move |this, _, _, cx| {
            cx.stop_propagation();
            this.join_call_in_room(join_room_id.clone());
        }))
        .child(
            div()
                .font_family(typography::FONT_TABULAR_MONO)
                .text_size(px(typography::TEXT_2XS))
                .line_height(px(typography::LINE_HEIGHT_COMPACT))
                .font_weight(FontWeight::BOLD)
                .whitespace_nowrap()
                .child("[JOIN]"),
        )
        .into_any_element()
}

/// Renders the Discord-style nested participant list directly underneath any sidebar channel
/// (voice, text, or DM) with `>= 1` active call participants, capped at
/// [`SIDEBAR_CALL_PARTICIPANT_CAP`] with a crisp `+N more` overflow pill.
pub(crate) fn render_sidebar_nested_call_participants(
    shell: &mut RatrixShell,
    id_prefix: &'static str,
    room_id: &str,
    participants: &[CallParticipantBadge],
    open_mixer_participant_id: Option<&str>,
    compact: bool,
    cx: &mut Context<RatrixShell>,
) -> Option<AnyElement> {
    if participants.is_empty() {
        return None;
    }
    let (visible, overflow) =
        cap_sidebar_call_participants(participants, SIDEBAR_CALL_PARTICIPANT_CAP);
    let mut rows: Vec<AnyElement> = visible
        .iter()
        .map(|p| {
            render_sidebar_voice_participant_row(
                shell,
                id_prefix,
                room_id,
                p,
                open_mixer_participant_id == Some(p.key.as_str()),
                compact,
                cx,
            )
        })
        .collect();
    if overflow > 0 {
        rows.push(
            div()
                .id(SharedString::from(format!(
                    "{id_prefix}-call-overflow-{room_id}"
                )))
                .px(px(spacing::SPACE_1))
                .py(px(1.0))
                .child(
                    div()
                        .px(px(spacing::SPACE_1))
                        .py(px(1.0))
                        .bg(mono_rgb(palette::BG_BASE))
                        .border_1()
                        .border_color(mono_rgb(palette::BORDER_SUBTLE))
                        .font_family(typography::FONT_TABULAR_MONO)
                        .text_size(px(typography::TEXT_2XS))
                        .text_color(mono_rgb(palette::TEXT_MUTED))
                        .child(SharedString::from(format!("+{overflow} more"))),
                )
                .into_any_element(),
        );
    }

    Some(
        div()
            .w_full()
            .min_w_0()
            .overflow_hidden()
            .pl(px(if compact {
                spacing::SPACE_3
            } else {
                spacing::SPACE_4
            }))
            .pr(px(spacing::SPACE_1))
            .py(px(if compact { 1.0 } else { 2.0 }))
            .border_l_1()
            .border_color(semantic_rgb(semantic::OK_BORDER))
            .ml(px(if compact {
                spacing::SPACE_2
            } else {
                spacing::SPACE_3
            }))
            .flex()
            .flex_col()
            .gap(px(2.0))
            .children(rows)
            .into_any_element(),
    )
}
