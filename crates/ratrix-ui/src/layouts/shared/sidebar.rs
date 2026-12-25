//! Shared sidebar helpers: room labels, DM deduplication, quick-switcher trigger, and pending invites.

use std::collections::{BTreeMap, HashMap};

use gpui::{div, prelude::*, px, AnyElement, Context, FontWeight, SharedString};
use ratrix_core::{CoreCommand, DmPeerStatus, PendingInvite, RoomItem, RoomKind};
use ratrix_theme::{palette, spacing, typography};

use crate::{
    shell::RatrixShell,
    style::{mono_cta_button, mono_ghost_button, mono_rgb, mono_section_overline},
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
    let mut best_index_by_peer: HashMap<&'a str, usize> = HashMap::new();

    for room in rooms {
        if room.is_direct {
            if let Some(peer) = room.dm_peer_mxid.as_deref() {
                let peer_key = peer.trim();
                if !peer_key.is_empty() {
                    if let Some(&idx) = best_index_by_peer.get(peer_key) {
                        if rank(room) > rank(out[idx]) {
                            out[idx] = room;
                        }
                        continue;
                    }
                    best_index_by_peer.insert(peer_key, out.len());
                }
            }
        }
        out.push(room);
    }

    out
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
