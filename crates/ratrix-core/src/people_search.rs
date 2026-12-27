//! Unified local + homeserver `/user_directory/search` fuzzy people search,
//! deduplication, and ranking shared by Start DM, Space Invite, and Room Create / Invite.

use std::collections::{BTreeMap, BTreeSet};

use crate::{
    domain::{mxid_localpart, validate_matrix_user_id, UserSearchResult},
    state::AppState,
};

/// Default maximum merged candidates displayed in the unified people picker.
pub const DEFAULT_PEOPLE_PICKER_LIMIT: usize = 24;

/// Origin of a candidate in the unified people picker.
///
/// Ordering determines tie-break precedence: `DmFriend` > `SharedRoom` > `Directory`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum PeopleCandidateSource {
    DmFriend = 0,
    SharedRoom = 1,
    Directory = 2,
}

impl PeopleCandidateSource {
    /// Short uppercase monochrome badge label for UI rows.
    #[inline]
    pub const fn tag(self) -> &'static str {
        match self {
            Self::DmFriend => "DM",
            Self::SharedRoom => "SHARED",
            Self::Directory => "DIRECTORY",
        }
    }
}

/// Deduplicated, ranked person entry surfaced by the unified people picker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PeopleSearchCandidate {
    pub user_id: String,
    pub display_name: String,
    pub avatar_url: Option<String>,
    pub source: PeopleCandidateSource,
}

/// Builds a normalized lowercase exclusion set containing the local user, ignored users,
/// and any caller-provided exclusions (e.g. existing Space members or already-selected invitees).
pub fn build_people_exclude_set(
    state: &AppState,
    extra_excluded: impl IntoIterator<Item = String>,
) -> BTreeSet<String> {
    let mut excluded = BTreeSet::new();
    if let Some(self_id) = state.auth.user_id() {
        let trimmed = self_id.trim();
        if !trimmed.is_empty() {
            excluded.insert(trimmed.to_ascii_lowercase());
        }
    }
    for ignored in &state.ignored_users {
        let trimmed = ignored.trim();
        if !trimmed.is_empty() {
            excluded.insert(trimmed.to_ascii_lowercase());
        }
    }
    for extra in extra_excluded {
        let trimmed = extra.trim();
        if !trimmed.is_empty() {
            excluded.insert(trimmed.to_ascii_lowercase());
        }
    }
    excluded
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum NameRank {
    Localpart = 0,
    TimelineSender = 1,
    DmRoomName = 2,
    DirectoryProfile = 3,
    RoomMember = 4,
}

struct PeopleAcc {
    user_id: String,
    display_name: String,
    display_name_rank: (NameRank, NameRank),
    avatar_url: Option<String>,
    avatar_rank: NameRank,
    source: PeopleCandidateSource,
}

fn merge_people_acc(
    map: &mut BTreeMap<String, PeopleAcc>,
    excluded_lower: &BTreeSet<String>,
    raw_user_id: &str,
    raw_display_name: Option<&str>,
    raw_rank: NameRank,
    raw_avatar_url: Option<&str>,
    source: PeopleCandidateSource,
) {
    let uid = raw_user_id.trim();
    if validate_matrix_user_id(uid).is_err() {
        return;
    }
    let key = uid.to_ascii_lowercase();
    if excluded_lower.contains(&key) {
        return;
    }
    let localpart = mxid_localpart(uid);
    let (display_name, display_name_rank) = match raw_display_name.map(str::trim) {
        Some(name) if !name.is_empty() => {
            if name.eq_ignore_ascii_case(uid) {
                (
                    localpart.to_owned(),
                    (NameRank::Localpart, NameRank::Localpart),
                )
            } else if name.eq_ignore_ascii_case(localpart) {
                (name.to_owned(), (NameRank::Localpart, raw_rank))
            } else {
                (name.to_owned(), (raw_rank, raw_rank))
            }
        }
        _ => (
            localpart.to_owned(),
            (NameRank::Localpart, NameRank::Localpart),
        ),
    };
    let avatar_url = raw_avatar_url
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);

    if let Some(existing) = map.get_mut(&key) {
        if source < existing.source {
            existing.source = source;
        }
        if display_name_rank > existing.display_name_rank {
            existing.display_name = display_name;
            existing.display_name_rank = display_name_rank;
        }
        if let Some(avatar) = avatar_url {
            if existing.avatar_url.is_none() || raw_rank > existing.avatar_rank {
                existing.avatar_url = Some(avatar);
                existing.avatar_rank = raw_rank;
            }
        }
    } else {
        map.insert(
            key,
            PeopleAcc {
                user_id: uid.to_owned(),
                display_name,
                display_name_rank,
                avatar_rank: if avatar_url.is_some() {
                    raw_rank
                } else {
                    NameRank::Localpart
                },
                avatar_url,
                source,
            },
        );
    }
}

/// Collects all deduplicated local known users across DMs, shared rooms/Spaces (`room_members`),
/// and visible timelines (fallback for rooms whose member list hasn't been fetched yet).
pub fn collect_local_known_people(
    state: &AppState,
    excluded_lower: &BTreeSet<String>,
) -> Vec<PeopleSearchCandidate> {
    let mut acc: BTreeMap<String, PeopleAcc> = BTreeMap::new();

    // 1. Direct message peers (non-invited DMs).
    for room in state.rooms.iter() {
        if room.is_direct && !room.is_invited {
            if let Some(peer_mxid) = room.dm_peer_mxid.as_deref() {
                merge_people_acc(
                    &mut acc,
                    excluded_lower,
                    peer_mxid,
                    Some(room.name.as_str()),
                    NameRank::DmRoomName,
                    None,
                    PeopleCandidateSource::DmFriend,
                );
            }
        }
    }

    // 2. Cached room_members across shared rooms and Spaces.
    for snapshot in state.room_members.values() {
        for member in &snapshot.members {
            merge_people_acc(
                &mut acc,
                excluded_lower,
                &member.user_id,
                Some(member.display_name.as_str()),
                NameRank::RoomMember,
                member.avatar_url.as_deref(),
                PeopleCandidateSource::SharedRoom,
            );
        }
    }

    // 3. Timeline senders as fallback for rooms without a cached RoomMembersSnapshot.
    for (room_id, timeline) in state.timelines.iter() {
        if state.room_members.contains_key(room_id) {
            continue;
        }
        for item in timeline.items.iter().rev() {
            merge_people_acc(
                &mut acc,
                excluded_lower,
                &item.sender,
                item.sender_display_name.as_deref(),
                NameRank::TimelineSender,
                None,
                PeopleCandidateSource::SharedRoom,
            );
        }
    }

    acc.into_values()
        .map(|entry| PeopleSearchCandidate {
            user_id: entry.user_id,
            display_name: entry.display_name,
            avatar_url: entry.avatar_url,
            source: entry.source,
        })
        .collect()
}

/// Returns `true` if every character in `needle` appears in order inside `haystack`.
pub fn is_fuzzy_subsequence(needle: &str, haystack: &str) -> bool {
    if needle.is_empty() {
        return true;
    }
    let mut h_chars = haystack.chars();
    for n_ch in needle.chars() {
        if !h_chars.any(|h| h == n_ch) {
            return false;
        }
    }
    true
}

fn fuzzy_match_tier(cand: &PeopleSearchCandidate, q_lower: &str) -> Option<u8> {
    let dn_lower = cand.display_name.to_lowercase();
    let uid_lower = cand.user_id.to_lowercase();
    let uid_bare_lower = uid_lower.trim_start_matches('@');
    let lp_lower = mxid_localpart(&uid_lower);

    if dn_lower == q_lower
        || lp_lower == q_lower
        || uid_lower == q_lower
        || uid_bare_lower == q_lower
    {
        Some(0)
    } else if dn_lower.starts_with(q_lower)
        || lp_lower.starts_with(q_lower)
        || uid_lower.starts_with(q_lower)
        || uid_bare_lower.starts_with(q_lower)
    {
        Some(1)
    } else if dn_lower.contains(q_lower)
        || lp_lower.contains(q_lower)
        || uid_lower.contains(q_lower)
        || uid_bare_lower.contains(q_lower)
    {
        Some(2)
    } else if is_fuzzy_subsequence(q_lower, &dn_lower)
        || is_fuzzy_subsequence(q_lower, lp_lower)
        || is_fuzzy_subsequence(q_lower, uid_bare_lower)
    {
        Some(3)
    } else {
        None
    }
}

/// Merges local known users and live homeserver `/user_directory/search` results, deduplicating
/// by case-insensitive MXID and ranking by fuzzy match quality (`Exact > Prefix > Substring >
/// Subsequence > Directory server match`), then source (`DM > Shared > Directory`), then name.
pub fn merge_and_rank_people_candidates(
    local: &[PeopleSearchCandidate],
    directory: &[UserSearchResult],
    query: &str,
    excluded_lower: &BTreeSet<String>,
    limit: usize,
) -> Vec<PeopleSearchCandidate> {
    if limit == 0 {
        return Vec::new();
    }

    let q_trimmed = query.trim();
    let mut merged: BTreeMap<String, PeopleAcc> = BTreeMap::new();

    for cand in local {
        let rank = match cand.source {
            PeopleCandidateSource::DmFriend => NameRank::DmRoomName,
            PeopleCandidateSource::SharedRoom => NameRank::RoomMember,
            PeopleCandidateSource::Directory => NameRank::DirectoryProfile,
        };
        merge_people_acc(
            &mut merged,
            excluded_lower,
            &cand.user_id,
            Some(cand.display_name.as_str()),
            rank,
            cand.avatar_url.as_deref(),
            cand.source,
        );
    }

    // Only blend remote directory results when the user has typed a non-empty query.
    if !q_trimmed.is_empty() {
        for hit in directory {
            merge_people_acc(
                &mut merged,
                excluded_lower,
                &hit.user_id,
                hit.display_name.as_deref(),
                NameRank::DirectoryProfile,
                hit.avatar_url.as_deref(),
                PeopleCandidateSource::Directory,
            );
        }
    }

    let all: Vec<PeopleSearchCandidate> = merged
        .into_values()
        .map(|entry| PeopleSearchCandidate {
            user_id: entry.user_id,
            display_name: entry.display_name,
            avatar_url: entry.avatar_url,
            source: entry.source,
        })
        .collect();

    if q_trimmed.is_empty() {
        let mut sorted = all;
        sorted.sort_by(|a, b| {
            a.source
                .cmp(&b.source)
                .then_with(|| {
                    a.display_name
                        .to_lowercase()
                        .cmp(&b.display_name.to_lowercase())
                })
                .then_with(|| a.user_id.cmp(&b.user_id))
        });
        sorted.truncate(limit);
        return sorted;
    }

    let q_lower = q_trimmed.to_lowercase();
    let mut scored: Vec<(
        u8,
        PeopleCandidateSource,
        usize,
        String,
        PeopleSearchCandidate,
    )> = Vec::new();
    for cand in all {
        let Some(tier) = fuzzy_match_tier(&cand, &q_lower) else {
            continue;
        };
        let dn_len = cand.display_name.len();
        let dn_lower = cand.display_name.to_lowercase();
        let source = cand.source;
        scored.push((tier, source, dn_len, dn_lower, cand));
    }

    scored.sort_by(|a, b| {
        a.0.cmp(&b.0)
            .then_with(|| a.1.cmp(&b.1))
            .then_with(|| a.2.cmp(&b.2))
            .then_with(|| a.3.cmp(&b.3))
            .then_with(|| a.4.user_id.cmp(&b.4.user_id))
    });

    scored
        .into_iter()
        .take(limit)
        .map(|(_, _, _, _, cand)| cand)
        .collect()
}

/// Returns the normalized exact `@user:server` MXID when `query` is a valid Matrix User ID,
/// is not in `excluded_lower`, and is not already represented in `existing_candidates`.
pub fn resolve_direct_mxid_candidate(
    query: &str,
    excluded_lower: &BTreeSet<String>,
    existing_candidates: &[PeopleSearchCandidate],
) -> Option<String> {
    let normalized = validate_matrix_user_id(query).ok()?;
    let key = normalized.to_ascii_lowercase();
    if excluded_lower.contains(&key) {
        return None;
    }
    if existing_candidates
        .iter()
        .any(|c| c.user_id.trim().to_ascii_lowercase() == key)
    {
        return None;
    }
    Some(normalized)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use crate::domain::UserSearchResult;

    use super::{
        is_fuzzy_subsequence, merge_and_rank_people_candidates, resolve_direct_mxid_candidate,
        PeopleCandidateSource, PeopleSearchCandidate,
    };

    fn local(uid: &str, name: &str, source: PeopleCandidateSource) -> PeopleSearchCandidate {
        PeopleSearchCandidate {
            user_id: uid.to_owned(),
            display_name: name.to_owned(),
            avatar_url: None,
            source,
        }
    }

    fn dir(uid: &str, name: Option<&str>, avatar: Option<&str>) -> UserSearchResult {
        UserSearchResult {
            user_id: uid.to_owned(),
            display_name: name.map(str::to_owned),
            avatar_url: avatar.map(str::to_owned),
        }
    }

    #[test]
    fn fuzzy_subsequence_matches_initials_and_rejects_out_of_order() {
        assert!(is_fuzzy_subsequence("aj", "alice johnson"));
        assert!(is_fuzzy_subsequence("bmx", "bob:matrix.org"));
        assert!(!is_fuzzy_subsequence("ja", "alice"));
    }

    #[test]
    fn merge_and_rank_dedupes_local_and_directory_by_mxid_and_ranks_fuzzy() {
        let local_list = vec![
            local(
                "@alice:hs",
                "Alice Johnson",
                PeopleCandidateSource::DmFriend,
            ),
            local("@bob:hs", "bob", PeopleCandidateSource::SharedRoom),
            local(
                "@charlie:hs",
                "Charlie Zero",
                PeopleCandidateSource::SharedRoom,
            ),
        ];
        let dir_list = vec![
            // Duplicate of @alice:hs (case-insensitive) — must deduplicate and preserve DmFriend.
            dir(
                "@ALICE:HS",
                Some("Alice Directory"),
                Some("mxc://hs/alice-dir"),
            ),
            // Upgrades @bob:hs whose local name was only localpart.
            dir("@bob:hs", Some("Bob Builder"), Some("mxc://hs/bob")),
            // Brand new directory-only user with exact prefix match on "al".
            dir("@al:hs", Some("Al"), None),
        ];
        let excluded = BTreeSet::from(["@charlie:hs".to_owned()]);

        let ranked = merge_and_rank_people_candidates(&local_list, &dir_list, "al", &excluded, 10);
        assert_eq!(
            ranked
                .iter()
                .map(|c| c.user_id.as_str())
                .collect::<Vec<_>>(),
            vec!["@al:hs", "@alice:hs"]
        );
        // Exact match `@al:hs` outranks prefix match `@alice:hs`, while `@alice:hs` keeps DmFriend
        // and picks up the missing avatar from directory.
        assert_eq!(ranked[0].source, PeopleCandidateSource::Directory);
        assert_eq!(ranked[1].source, PeopleCandidateSource::DmFriend);
        assert_eq!(ranked[1].avatar_url.as_deref(), Some("mxc://hs/alice-dir"));

        // Subsequence match "aj" finds "Alice Johnson".
        let fuzzy = merge_and_rank_people_candidates(&local_list, &[], "aj", &excluded, 10);
        assert_eq!(fuzzy.len(), 1);
        assert_eq!(fuzzy[0].user_id, "@alice:hs");

        // Directory upgrades localpart-only display name on deduplicated local user.
        let bob = merge_and_rank_people_candidates(&local_list, &dir_list, "bob", &excluded, 10);
        assert_eq!(bob.len(), 1);
        assert_eq!(bob[0].user_id, "@bob:hs");
        assert_eq!(bob[0].display_name, "Bob Builder");
        assert_eq!(bob[0].source, PeopleCandidateSource::SharedRoom);

        // Excluded user never appears.
        let excluded_check =
            merge_and_rank_people_candidates(&local_list, &dir_list, "charlie", &excluded, 10);
        assert!(excluded_check.is_empty());
    }

    #[test]
    fn resolve_direct_mxid_skips_excluded_and_existing() {
        let excluded = BTreeSet::from(["@me:hs".to_owned()]);
        let existing = vec![local("@alice:hs", "Alice", PeopleCandidateSource::DmFriend)];

        assert_eq!(
            resolve_direct_mxid_candidate("@me:hs", &excluded, &existing),
            None
        );
        assert_eq!(
            resolve_direct_mxid_candidate("@ALICE:HS", &excluded, &existing),
            None
        );
        assert_eq!(
            resolve_direct_mxid_candidate("@dave:example.org", &excluded, &existing).as_deref(),
            Some("@dave:example.org")
        );
    }

    #[test]
    fn app_state_unified_people_search_combines_dms_rooms_timelines_and_directory() {
        use std::sync::Arc;

        use crate::{
            domain::{
                AuthState, DeliveryState, RoomItem, RoomKind, RoomMemberItem, RoomMemberMembership,
                RoomMemberRole, RoomMembersSnapshot, SessionMeta, TimelineEventItem,
                TimelinePayload,
            },
            state::AppState,
        };

        let mut state = AppState::default();
        state.auth = AuthState::LoggedIn(SessionMeta {
            homeserver_url: "https://hs".to_owned(),
            user_id: "@me:hs".to_owned(),
            device_id: "DEV".to_owned(),
            cross_signing_ready: true,
        });
        state.ignored_users = vec!["@ignored:hs".to_owned()];
        state.rooms = Arc::new(vec![RoomItem {
            id: "!dm:hs".to_owned(),
            space_id: crate::SYNTHETIC_DM_SPACE_ID.to_owned(),
            name: "Alice Johnson".to_owned(),
            topic: String::new(),
            kind: RoomKind::Text,
            is_encrypted: true,
            is_direct: true,
            dm_peer_mxid: Some("@alice:hs".to_owned()),
            is_invited: false,
            unread_count: 0,
            active_participants: 0,
            last_activity_ts: None,
        }]);
        let mut rm = (*state.room_members).clone();
        rm.insert(
            "!shared:hs".to_owned(),
            Arc::new(RoomMembersSnapshot {
                members: vec![
                    RoomMemberItem {
                        user_id: "@bob:hs".to_owned(),
                        display_name: "Bob Marley".to_owned(),
                        avatar_url: None,
                        membership: RoomMemberMembership::Joined,
                        power_level: 0,
                        role: RoomMemberRole::Member,
                    },
                    RoomMemberItem {
                        user_id: "@ignored:hs".to_owned(),
                        display_name: "Ignored User".to_owned(),
                        avatar_url: None,
                        membership: RoomMemberMembership::Joined,
                        power_level: 0,
                        role: RoomMemberRole::Member,
                    },
                ],
                ..RoomMembersSnapshot::default()
            }),
        );
        state.room_members = Arc::new(rm);
        let mut tl_map = std::collections::BTreeMap::new();
        tl_map.insert(
            "!unfetched:hs".to_owned(),
            Arc::new(crate::domain::RoomTimelineState {
                items: vec![TimelineEventItem {
                    event_id: "$ev1".to_owned(),
                    room_id: "!unfetched:hs".to_owned(),
                    sender: "@carol:hs".to_owned(),
                    sender_display_name: Some("Carol Danvers".to_owned()),
                    timestamp_ms: 10,
                    formatted_time: "00:00:10".to_owned(),
                    payload: TimelinePayload::Text {
                        body: "hi".to_owned(),
                        inline_emotes: Default::default(),
                    },
                    in_reply_to: None,
                    thread_root_id: None,
                    thread_summary: None,
                    reactions: Vec::new(),
                    is_encrypted: false,
                    delivery: DeliveryState::Sent,
                    is_edited: false,
                    latest_edit_ts_ms: None,
                }],
                ..Default::default()
            }),
        );
        state.timelines = Arc::new(tl_map);
        state.user_search_results = vec![
            dir("@alice:hs", Some("Alice Dir"), Some("mxc://hs/alice")),
            dir("@alex:hs", Some("Alex Prime"), None),
        ];

        // Query "al" ranks prefix hits (@alice:hs, @alex:hs) ahead of subsequence hits
        // (Bob M[a]r[l]ey, C[a]ro[l] Danvers), deduplicating @alice:hs and preserving DmFriend.
        let hits = state.search_known_and_directory_people("al", std::iter::empty(), 10);
        assert_eq!(
            hits.iter()
                .take(2)
                .map(|h| h.user_id.as_str())
                .collect::<Vec<_>>(),
            vec!["@alice:hs", "@alex:hs"]
        );
        assert_eq!(hits[0].source, PeopleCandidateSource::DmFriend);
        assert_eq!(hits[1].source, PeopleCandidateSource::Directory);
        assert_eq!(hits.iter().filter(|h| h.user_id == "@alice:hs").count(), 1);

        // Fuzzy subsequence "cdn" matches timeline fallback "Carol DaNvers".
        let carol = state.search_known_and_directory_people("cdn", std::iter::empty(), 10);
        assert_eq!(carol.len(), 1);
        assert_eq!(carol[0].user_id, "@carol:hs");

        // Extra exclusions (e.g. already-selected room invitee) filter out @bob:hs.
        let no_bob = state.search_known_and_directory_people("bob", vec!["@bob:hs".to_owned()], 10);
        assert!(no_bob.is_empty());

        // Ignored user and self never appear.
        assert!(!state
            .search_known_and_directory_people("ignored", std::iter::empty(), 10)
            .iter()
            .any(|h| h.user_id == "@ignored:hs"));
        assert!(!state
            .search_known_and_directory_people("me", std::iter::empty(), 10)
            .iter()
            .any(|h| h.user_id == "@me:hs"));
    }
}
