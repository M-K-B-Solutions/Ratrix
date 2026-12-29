//! Pure `@mention` composer inline autocomplete trigger extraction, candidate collection,
//! and ranking.

use std::{collections::BTreeSet, ops::Range};

use ratrix_core::{
    mxid_localpart, AppState, RoomItem, RoomMemberMembership, RoomMembersSnapshot,
    TimelineEventItem,
};

/// Maximum candidates displayed simultaneously in the inline `@mention` autocomplete popup.
pub const MAX_MENTION_CANDIDATES: usize = 8;

/// Canonical `@room` mention identifier.
pub const ROOM_MENTION_ID: &str = "@room";

/// Active `@mention` token detected immediately before the composer caret.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MentionTrigger {
    /// Byte range inside the input text to replace (including leading `@`).
    pub replace_range: Range<usize>,
    /// Query substring typed after `@` (may be empty immediately after `@`).
    pub query: String,
}

/// Candidate user (or `@room` broadcast) shown in the pure-monochrome `@mention` autocomplete popup.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MentionCandidate {
    pub user_id: String,
    pub display_name: String,
    pub localpart: String,
}

impl MentionCandidate {
    /// Returns `true` when this candidate represents a `@room` broadcast mention.
    #[inline]
    pub fn is_room_mention(&self) -> bool {
        self.user_id == ROOM_MENTION_ID
    }
}

/// Extracts an active `@mention` trigger immediately left of `cursor_byte`.
///
/// Suppresses triggering when a text selection is active or when `@` is preceded
/// by a non-whitespace / non-opening-delimiter character (such as `user@example.com`).
pub fn extract_mention_trigger(
    text: &str,
    cursor_byte: usize,
    has_selection: bool,
) -> Option<MentionTrigger> {
    if has_selection || cursor_byte > text.len() || !text.is_char_boundary(cursor_byte) {
        return None;
    }

    let before = &text[..cursor_byte];
    let mut query_start = cursor_byte;
    for (idx, ch) in before.char_indices().rev() {
        if ch.is_alphanumeric() || matches!(ch, '_' | '-' | '.' | ':') {
            query_start = idx;
        } else {
            break;
        }
    }

    if query_start == 0 {
        return None;
    }

    let at_idx = query_start - 1;
    if before.as_bytes()[at_idx] != b'@' {
        return None;
    }

    // Require start-of-line, whitespace, or opening delimiter before `@` (never `user@example.com`).
    if at_idx > 0 {
        let prev_ch = before[..at_idx].chars().next_back()?;
        let allowed_prev =
            prev_ch.is_whitespace() || matches!(prev_ch, '(' | '[' | '{' | '<' | '"' | '\'');
        if !allowed_prev {
            return None;
        }
    }

    Some(MentionTrigger {
        replace_range: at_idx..cursor_byte,
        query: text[query_start..cursor_byte].to_owned(),
    })
}

/// Collects deduplicated mention candidates strictly from:
/// 1. `RoomMembersSnapshot` entries with `RoomMemberMembership::Joined` (excluding `own_user_id`),
///    never falling back to DM contacts, invited/left/banned users, or historical timeline senders,
/// 2. `@room` when `can_notify_room` is `true` and the room is not a 1:1 DM (`!is_direct`).
///
/// `_timeline` is accepted for call-site compatibility and intentionally ignored so departed,
/// kicked, or banned historical senders never leak into `@` autocomplete.
pub fn collect_mention_candidates(
    members: Option<&RoomMembersSnapshot>,
    room: Option<&RoomItem>,
    _timeline: &[&TimelineEventItem],
    own_user_id: Option<&str>,
    can_notify_room: bool,
) -> Vec<MentionCandidate> {
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();

    if let Some(snap) = members {
        for m in &snap.members {
            if m.membership != RoomMemberMembership::Joined {
                continue;
            }
            let uid = m.user_id.trim();
            if uid.is_empty() || own_user_id == Some(uid) {
                continue;
            }
            if !seen.insert(uid.to_owned()) {
                continue;
            }
            let localpart = mxid_localpart(uid).to_owned();
            let display_name = if m.display_name.trim().is_empty() {
                localpart.clone()
            } else {
                m.display_name.trim().to_owned()
            };
            out.push(MentionCandidate {
                user_id: uid.to_owned(),
                display_name,
                localpart,
            });
        }
    }

    if can_notify_room
        && !room.is_some_and(|r| r.is_direct)
        && seen.insert(ROOM_MENTION_ID.to_owned())
    {
        out.push(MentionCandidate {
            user_id: ROOM_MENTION_ID.to_owned(),
            display_name: "Notify everyone in this room".to_owned(),
            localpart: "room".to_owned(),
        });
    }

    out
}

/// Collects mention candidates strictly scoped to the currently active room in `state`.
///
/// Never falls back to DM contacts, other rooms, Space-level members, or historical timeline
/// senders when the active room's `RoomMembersSnapshot` is not yet hydrated.
pub fn collect_active_room_mention_candidates(state: &AppState) -> Vec<MentionCandidate> {
    let room_id = state.active_room_id.trim();
    if room_id.is_empty() {
        return Vec::new();
    }
    collect_mention_candidates(
        state.room_members_for(room_id),
        state.active_room(),
        &[],
        state.auth.user_id(),
        state.can_notify_room(room_id),
    )
}

/// Ranks mention candidates by match quality against `query`:
/// Exact > Prefix > Substring > Subsequence (all case-insensitive) across
/// `display_name`, `localpart`, `user_id`, and `user_id` without `@`.
pub fn rank_mention_candidates(
    candidates: &[MentionCandidate],
    query: &str,
    limit: usize,
) -> Vec<MentionCandidate> {
    if limit == 0 || candidates.is_empty() {
        return Vec::new();
    }

    if query.is_empty() {
        let mut sorted: Vec<MentionCandidate> = candidates.to_vec();
        sorted.sort_by(|a, b| {
            a.display_name
                .to_lowercase()
                .cmp(&b.display_name.to_lowercase())
                .then_with(|| a.user_id.cmp(&b.user_id))
        });
        sorted.truncate(limit);
        return sorted;
    }

    let q_lower = query.to_lowercase();
    let mut scored: Vec<(u8, usize, String, &MentionCandidate)> = Vec::new();

    for cand in candidates {
        let dn_lower = cand.display_name.to_lowercase();
        let lp_lower = cand.localpart.to_lowercase();
        let uid_lower = cand.user_id.to_lowercase();
        let uid_bare_lower = uid_lower.trim_start_matches('@');

        let tier = if dn_lower == q_lower
            || lp_lower == q_lower
            || uid_lower == q_lower
            || uid_bare_lower == q_lower
        {
            0
        } else if dn_lower.starts_with(&q_lower)
            || lp_lower.starts_with(&q_lower)
            || uid_lower.starts_with(&q_lower)
            || uid_bare_lower.starts_with(&q_lower)
        {
            1
        } else if dn_lower.contains(&q_lower)
            || lp_lower.contains(&q_lower)
            || uid_lower.contains(&q_lower)
            || uid_bare_lower.contains(&q_lower)
        {
            2
        } else if is_subsequence(&q_lower, &dn_lower) || is_subsequence(&q_lower, &lp_lower) {
            3
        } else {
            continue;
        };

        scored.push((tier, cand.display_name.len(), dn_lower, cand));
    }

    scored.sort_by(|a, b| {
        a.0.cmp(&b.0)
            .then_with(|| a.1.cmp(&b.1))
            .then_with(|| a.2.cmp(&b.2))
            .then_with(|| a.3.user_id.cmp(&b.3.user_id))
    });

    scored
        .into_iter()
        .take(limit)
        .map(|(_, _, _, cand)| cand.clone())
        .collect()
}

/// Formats the canonical Matrix mention replacement inserted into the composer.
#[inline]
pub fn build_mention_replacement(user_id: &str) -> String {
    format!("{user_id} ")
}

fn is_subsequence(needle: &str, haystack: &str) -> bool {
    let mut h_chars = haystack.chars();
    for n_ch in needle.chars() {
        if !h_chars.any(|h| h == n_ch) {
            return false;
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use std::{collections::BTreeMap, sync::Arc};

    use ratrix_core::{
        AppState, AuthState, BannedMemberItem, DeliveryState, KnockedMemberItem, RoomItem,
        RoomKind, RoomMemberItem, RoomMemberMembership, RoomMemberRole, RoomMembersSnapshot,
        RoomTimelineState, SessionMeta, SpaceItem, TimelineEventItem, TimelinePayload,
        SYNTHETIC_DM_SPACE_ID,
    };

    use super::{
        build_mention_replacement, collect_active_room_mention_candidates,
        collect_mention_candidates, extract_mention_trigger, rank_mention_candidates,
        MentionCandidate,
    };

    fn member_with_membership(
        user_id: &str,
        display_name: &str,
        membership: RoomMemberMembership,
    ) -> RoomMemberItem {
        RoomMemberItem {
            user_id: user_id.to_owned(),
            display_name: display_name.to_owned(),
            avatar_url: None,
            membership,
            power_level: 0,
            role: RoomMemberRole::Member,
        }
    }

    fn member(user_id: &str, display_name: &str) -> RoomMemberItem {
        member_with_membership(user_id, display_name, RoomMemberMembership::Joined)
    }

    fn timeline_msg(id: &str, sender: &str, display_name: Option<&str>) -> TimelineEventItem {
        TimelineEventItem {
            event_id: id.to_owned(),
            room_id: "!r:hs".to_owned(),
            sender: sender.to_owned(),
            sender_display_name: display_name.map(str::to_owned),
            timestamp_ms: 1_000,
            formatted_time: "00:00:01".to_owned(),
            payload: TimelinePayload::Text {
                body: "hi".to_owned(),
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

    fn make_room(
        id: &str,
        space_id: &str,
        name: &str,
        is_direct: bool,
        dm_peer: Option<&str>,
    ) -> RoomItem {
        RoomItem {
            id: id.to_owned(),
            space_id: space_id.to_owned(),
            name: name.to_owned(),
            topic: String::new(),
            kind: RoomKind::Text,
            is_encrypted: is_direct,
            is_direct,
            dm_peer_mxid: dm_peer.map(str::to_owned),
            is_invited: false,
            unread_count: 0,
            active_participants: 0,
            last_activity_ts: None,
        }
    }

    fn logged_in_state(own_uid: &str) -> AppState {
        let mut state = AppState::default();
        state.auth = AuthState::LoggedIn(SessionMeta {
            homeserver_url: "https://hs.example".to_owned(),
            user_id: own_uid.to_owned(),
            device_id: "DEV1".to_owned(),
            cross_signing_ready: true,
        });
        state
    }

    #[test]
    fn trigger_extracts_at_queries_and_rejects_emails_and_selections() {
        // Bare `@` immediately opens suggestions with empty query.
        let bare = extract_mention_trigger("@", 1, false).expect("bare @");
        assert_eq!(bare.query, "");
        assert_eq!(bare.replace_range, 0..1);

        // `@ali` after whitespace or opening paren.
        let msg = "hey (@ali";
        let trig = extract_mention_trigger(msg, msg.len(), false).expect("paren @ali");
        assert_eq!(trig.query, "ali");
        assert_eq!(trig.replace_range, 5..msg.len());

        // Full MXID query with `:`.
        let full = "ping @alice:hs";
        let trig_full = extract_mention_trigger(full, full.len(), false).expect("full");
        assert_eq!(trig_full.query, "alice:hs");
        assert_eq!(trig_full.replace_range, 5..full.len());

        // Selection suppresses autocomplete.
        assert!(extract_mention_trigger(msg, msg.len(), true).is_none());

        // Email address and trailing space must NOT trigger.
        assert!(
            extract_mention_trigger("user@example.com", "user@example.com".len(), false).is_none()
        );
        assert!(extract_mention_trigger("@alice ", "@alice ".len(), false).is_none());
    }

    #[test]
    fn collect_candidates_only_includes_joined_members_and_excludes_self_and_non_joined() {
        let snap = RoomMembersSnapshot {
            members: vec![
                member("@me:hs", "Myself"),
                member("@alice:hs", "Alice"),
                member("@blank:hs", "   "),
                member_with_membership(
                    "@invited:hs",
                    "Invited User",
                    RoomMemberMembership::Invited,
                ),
            ],
            banned_members: vec![BannedMemberItem {
                user_id: "@banned:hs".to_owned(),
                display_name: "Banned User".to_owned(),
                avatar_url: None,
                reason: None,
                power_level: 0,
            }],
            knocked_members: vec![KnockedMemberItem {
                user_id: "@knocked:hs".to_owned(),
                display_name: "Knocked User".to_owned(),
                avatar_url: None,
                reason: None,
                power_level: 0,
            }],
            ..Default::default()
        };
        // Historical timeline senders who left, were kicked, or were banned must NOT appear.
        let t1 = timeline_msg("$1", "@alice:hs", Some("Alice Old"));
        let t2 = timeline_msg("$2", "@left_former:hs", Some("Left Former"));
        let t3 = timeline_msg("$3", "@banned:hs", Some("Banned User"));
        let t4 = timeline_msg("$4", "@me:hs", Some("Myself"));
        let tl = [&t1, &t2, &t3, &t4];

        let collected = collect_mention_candidates(Some(&snap), None, &tl, Some("@me:hs"), false);
        assert_eq!(
            collected,
            vec![
                MentionCandidate {
                    user_id: "@alice:hs".to_owned(),
                    display_name: "Alice".to_owned(),
                    localpart: "alice".to_owned(),
                },
                MentionCandidate {
                    user_id: "@blank:hs".to_owned(),
                    display_name: "blank".to_owned(),
                    localpart: "blank".to_owned(),
                },
            ]
        );
    }

    #[test]
    fn ranking_supports_empty_query_and_exact_prefix_substring_subsequence() {
        let candidates = vec![
            MentionCandidate {
                user_id: "@z_a_l:hs".to_owned(),
                display_name: "z_a_l_x".to_owned(),
                localpart: "z_a_l".to_owned(),
            },
            MentionCandidate {
                user_id: "@super_ali:hs".to_owned(),
                display_name: "Super Ali".to_owned(),
                localpart: "super_ali".to_owned(),
            },
            MentionCandidate {
                user_id: "@alice:hs".to_owned(),
                display_name: "Alice".to_owned(),
                localpart: "alice".to_owned(),
            },
            MentionCandidate {
                user_id: "@ali:hs".to_owned(),
                display_name: "Ali".to_owned(),
                localpart: "ali".to_owned(),
            },
        ];

        // Empty query returns alphabetical up to limit.
        let empty_ranked = rank_mention_candidates(&candidates, "", 2);
        assert_eq!(
            empty_ranked
                .iter()
                .map(|c| c.user_id.as_str())
                .collect::<Vec<_>>(),
            vec!["@ali:hs", "@alice:hs"]
        );

        // Non-empty query ranks Exact > Prefix > Substring > Subsequence.
        let ranked = rank_mention_candidates(&candidates, "ali", 8);
        assert_eq!(
            ranked
                .iter()
                .map(|c| c.user_id.as_str())
                .collect::<Vec<_>>(),
            vec!["@ali:hs", "@alice:hs", "@super_ali:hs"]
        );
        assert_eq!(build_mention_replacement("@alice:hs"), "@alice:hs ");
    }

    #[test]
    fn room_mention_gating_excludes_dms_and_respects_power_level() {
        let dm_room = make_room(
            "!dm:hs",
            SYNTHETIC_DM_SPACE_ID,
            "Alice Wonder",
            true,
            Some("@alice:hs"),
        );
        let dm_snap = RoomMembersSnapshot {
            members: vec![
                member("@me:hs", "Myself"),
                member("@alice:hs", "Alice Wonder"),
            ],
            local_power_level: 100,
            notifications_room: 50,
            ..Default::default()
        };

        // Joined DM peer appears once hydrated, and @room is excluded in 1:1 DMs.
        let dm_cands =
            collect_mention_candidates(Some(&dm_snap), Some(&dm_room), &[], Some("@me:hs"), true);
        assert_eq!(
            dm_cands,
            vec![MentionCandidate {
                user_id: "@alice:hs".to_owned(),
                display_name: "Alice Wonder".to_owned(),
                localpart: "alice".to_owned(),
            }]
        );

        let group_room = make_room("!grp:hs", "!sp:hs", "general", false, None);

        // @room is excluded when can_notify_room == false.
        let denied =
            collect_mention_candidates(None, Some(&group_room), &[], Some("@me:hs"), false);
        assert!(denied.is_empty());

        // @room is included when can_notify_room == true in non-DM room, and ranks first for `@ro`.
        let allowed =
            collect_mention_candidates(None, Some(&group_room), &[], Some("@me:hs"), true);
        assert_eq!(allowed.len(), 1);
        assert!(allowed[0].is_room_mention());
        let ranked = rank_mention_candidates(&allowed, "ro", 8);
        assert_eq!(ranked[0].user_id, "@room");
        assert_eq!(build_mention_replacement(&ranked[0].user_id), "@room ");
    }

    #[test]
    fn excludes_non_member_friends_dm_peers_and_space_only_members() {
        let mut state = logged_in_state("@me:hs");
        state.spaces = Arc::new(vec![SpaceItem {
            id: "!space:hs".to_owned(),
            code: "EN".to_owned(),
            name: "Engineering".to_owned(),
            child_room_ids: vec!["!chan_a:hs".to_owned()],
            is_synthetic_dm_bucket: false,
        }]);
        state.rooms = Arc::new(vec![
            make_room("!chan_a:hs", "!space:hs", "general", false, None),
            make_room(
                "!dm_friend:hs",
                SYNTHETIC_DM_SPACE_ID,
                "Best Friend",
                true,
                Some("@friend:hs"),
            ),
        ]);
        state.active_room_id = "!chan_a:hs".to_owned();

        let members = Arc::make_mut(&mut state.room_members);
        // Active room only has @me:hs and @alice:hs joined.
        members.insert(
            "!chan_a:hs".to_owned(),
            Arc::new(RoomMembersSnapshot {
                members: vec![member("@me:hs", "Myself"), member("@alice:hs", "Alice")],
                local_power_level: 0,
                notifications_room: 50,
                ..Default::default()
            }),
        );
        // DM room has @friend:hs joined.
        members.insert(
            "!dm_friend:hs".to_owned(),
            Arc::new(RoomMembersSnapshot {
                members: vec![
                    member("@me:hs", "Myself"),
                    member("@friend:hs", "Best Friend"),
                ],
                ..Default::default()
            }),
        );
        // Parent Space has @space_only:hs who has NOT joined !chan_a:hs.
        members.insert(
            "!space:hs".to_owned(),
            Arc::new(RoomMembersSnapshot {
                members: vec![
                    member("@me:hs", "Myself"),
                    member("@alice:hs", "Alice"),
                    member("@space_only:hs", "Space Only"),
                ],
                ..Default::default()
            }),
        );

        let cands = collect_active_room_mention_candidates(&state);
        let ids: Vec<&str> = cands.iter().map(|c| c.user_id.as_str()).collect();
        assert_eq!(ids, vec!["@alice:hs"]);
    }

    #[test]
    fn switching_rooms_updates_candidates_immediately_with_zero_cross_room_leakage() {
        let mut state = logged_in_state("@me:hs");
        state.rooms = Arc::new(vec![
            make_room("!room_a:hs", "!space:hs", "alpha", false, None),
            make_room("!room_b:hs", "!space:hs", "beta", false, None),
        ]);
        let members = Arc::make_mut(&mut state.room_members);
        members.insert(
            "!room_a:hs".to_owned(),
            Arc::new(RoomMembersSnapshot {
                members: vec![member("@me:hs", "Myself"), member("@alice_a:hs", "Alice A")],
                local_power_level: 100,
                notifications_room: 50,
                ..Default::default()
            }),
        );
        members.insert(
            "!room_b:hs".to_owned(),
            Arc::new(RoomMembersSnapshot {
                members: vec![member("@me:hs", "Myself"), member("@bob_b:hs", "Bob B")],
                local_power_level: 0,
                notifications_room: 50,
                ..Default::default()
            }),
        );

        state.active_room_id = "!room_a:hs".to_owned();
        let a_ids: Vec<String> = collect_active_room_mention_candidates(&state)
            .into_iter()
            .map(|c| c.user_id)
            .collect();
        assert_eq!(a_ids, vec!["@alice_a:hs", "@room"]);

        // Switch immediately to Room B: Room A's members and @room privilege must not leak.
        state.active_room_id = "!room_b:hs".to_owned();
        let b_ids: Vec<String> = collect_active_room_mention_candidates(&state)
            .into_iter()
            .map(|c| c.user_id)
            .collect();
        assert_eq!(b_ids, vec!["@bob_b:hs"]);
    }

    #[test]
    fn unhydrated_active_room_never_falls_back_to_dm_contacts_or_timeline() {
        let mut state = logged_in_state("@me:hs");
        state.rooms = Arc::new(vec![
            make_room("!cold_room:hs", "!space:hs", "cold", false, None),
            make_room(
                "!cold_dm:hs",
                SYNTHETIC_DM_SPACE_ID,
                "Cold DM",
                true,
                Some("@cold_peer:hs"),
            ),
            make_room(
                "!other_dm:hs",
                SYNTHETIC_DM_SPACE_ID,
                "Other Friend",
                true,
                Some("@friend:hs"),
            ),
        ]);
        // Populate another DM's members and a historical timeline in !cold_room:hs,
        // but leave !cold_room:hs and !cold_dm:hs unhydrated in state.room_members.
        Arc::make_mut(&mut state.room_members).insert(
            "!other_dm:hs".to_owned(),
            Arc::new(RoomMembersSnapshot {
                members: vec![
                    member("@me:hs", "Myself"),
                    member("@friend:hs", "Other Friend"),
                ],
                ..Default::default()
            }),
        );
        Arc::make_mut(&mut state.timelines).insert(
            "!cold_room:hs".to_owned(),
            Arc::new(RoomTimelineState {
                items: vec![timeline_msg("$1", "@departed:hs", Some("Departed"))],
                ..Default::default()
            }),
        );

        state.active_room_id = "!cold_room:hs".to_owned();
        assert!(
            collect_active_room_mention_candidates(&state).is_empty(),
            "unhydrated group room must not fall back to DM contacts or timeline senders"
        );

        state.active_room_id = "!cold_dm:hs".to_owned();
        assert!(
            collect_active_room_mention_candidates(&state).is_empty(),
            "unhydrated DM must wait for RoomMembersSnapshot instead of seeding dm_peer_mxid"
        );
    }
}
