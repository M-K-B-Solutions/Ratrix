//! Pure `@mention` composer inline autocomplete trigger extraction, candidate collection,
//! and ranking.

use std::{collections::BTreeSet, ops::Range};

use ratrix_core::{mxid_localpart, RoomItem, RoomMembersSnapshot, TimelineEventItem};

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

/// Collects deduplicated mention candidates from:
/// 1. `RoomMembersSnapshot` (preferred for authoritative display names),
/// 2. Instant DM peer seeding from `room` topology metadata (`is_direct` + `dm_peer_mxid`),
///    so `@` works immediately in DMs even before `FetchRoomMembers` completes,
/// 3. Visible timeline senders, and
/// 4. `@room` when `can_notify_room` is `true` (gated on `notifications.room` power level).
///
/// Excludes `own_user_id`.
pub fn collect_mention_candidates(
    members: Option<&RoomMembersSnapshot>,
    room: Option<&RoomItem>,
    timeline: &[&TimelineEventItem],
    own_user_id: Option<&str>,
    can_notify_room: bool,
) -> Vec<MentionCandidate> {
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();

    if let Some(snap) = members {
        for m in &snap.members {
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

    // Instant DM peer seeding from room topology metadata (works before FetchRoomMembers finishes).
    if let Some(dm_room) = room.filter(|r| r.is_direct) {
        if let Some(peer_mxid) = dm_room.dm_peer_mxid.as_deref().map(str::trim) {
            if !peer_mxid.is_empty()
                && own_user_id != Some(peer_mxid)
                && seen.insert(peer_mxid.to_owned())
            {
                let localpart = mxid_localpart(peer_mxid).to_owned();
                let room_name = dm_room.name.trim();
                let display_name =
                    if !room_name.is_empty() && room_name != dm_room.id && room_name != peer_mxid {
                        room_name.to_owned()
                    } else {
                        localpart.clone()
                    };
                out.push(MentionCandidate {
                    user_id: peer_mxid.to_owned(),
                    display_name,
                    localpart,
                });
            }
        }
    }

    for item in timeline {
        let uid = item.sender.trim();
        if uid.is_empty() || own_user_id == Some(uid) {
            continue;
        }
        if !seen.insert(uid.to_owned()) {
            continue;
        }
        let localpart = mxid_localpart(uid).to_owned();
        let display_name = item
            .sender_display_name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| localpart.clone());
        out.push(MentionCandidate {
            user_id: uid.to_owned(),
            display_name,
            localpart,
        });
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
    use std::collections::BTreeMap;

    use ratrix_core::{
        DeliveryState, RoomMemberItem, RoomMemberMembership, RoomMemberRole, RoomMembersSnapshot,
        TimelineEventItem, TimelinePayload,
    };

    use super::{
        build_mention_replacement, collect_mention_candidates, extract_mention_trigger,
        rank_mention_candidates, MentionCandidate,
    };

    fn member(user_id: &str, display_name: &str) -> RoomMemberItem {
        RoomMemberItem {
            user_id: user_id.to_owned(),
            display_name: display_name.to_owned(),
            avatar_url: None,
            membership: RoomMemberMembership::Joined,
            power_level: 0,
            role: RoomMemberRole::Member,
        }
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
    fn collect_candidates_merges_members_and_timeline_excludes_self_and_dedups() {
        let snap = RoomMembersSnapshot {
            members: vec![
                member("@me:hs", "Myself"),
                member("@alice:hs", "Alice"),
                member("@blank:hs", "   "),
            ],
            ..Default::default()
        };
        let t1 = timeline_msg("$1", "@alice:hs", Some("Alice Old"));
        let t2 = timeline_msg("$2", "@bob:hs", Some("Bob"));
        let t3 = timeline_msg("$3", "@me:hs", Some("Myself"));
        let tl = [&t1, &t2, &t3];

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
                MentionCandidate {
                    user_id: "@bob:hs".to_owned(),
                    display_name: "Bob".to_owned(),
                    localpart: "bob".to_owned(),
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
    fn instant_dm_peer_seeding_and_room_mention_gating() {
        use ratrix_core::{RoomItem, RoomKind, SYNTHETIC_DM_SPACE_ID};

        let dm_room = RoomItem {
            id: "!dm:hs".to_owned(),
            space_id: SYNTHETIC_DM_SPACE_ID.to_owned(),
            name: "Alice Wonder".to_owned(),
            topic: String::new(),
            kind: RoomKind::Text,
            is_encrypted: true,
            is_direct: true,
            dm_peer_mxid: Some("@alice:hs".to_owned()),
            is_invited: false,
            unread_count: 0,
            active_participants: 0,
            last_activity_ts: None,
        };

        // Even with members=None and empty timeline, DM peer is immediately seeded and @room is excluded in DMs.
        let dm_cands = collect_mention_candidates(None, Some(&dm_room), &[], Some("@me:hs"), true);
        assert_eq!(
            dm_cands,
            vec![MentionCandidate {
                user_id: "@alice:hs".to_owned(),
                display_name: "Alice Wonder".to_owned(),
                localpart: "alice".to_owned(),
            }]
        );

        let group_room = RoomItem {
            id: "!grp:hs".to_owned(),
            space_id: "!sp:hs".to_owned(),
            name: "general".to_owned(),
            topic: String::new(),
            kind: RoomKind::Text,
            is_encrypted: false,
            is_direct: false,
            dm_peer_mxid: None,
            is_invited: false,
            unread_count: 0,
            active_participants: 0,
            last_activity_ts: None,
        };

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
}
