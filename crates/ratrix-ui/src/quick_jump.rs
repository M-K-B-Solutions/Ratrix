//! Pure deterministic `Ctrl+K` Quick-Jump room search and ranking.

use ratrix_core::{AppState, RoomKind};

/// Ranked room entry displayed in the Quick-Jump command palette.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QuickJumpCandidate {
    pub room_id: String,
    pub space_code: String,
    pub space_name: String,
    pub room_name: String,
    pub kind: RoomKind,
    pub is_encrypted: bool,
    pub is_invited: bool,
    pub unread_count: u32,
    pub score: i32,
}

/// Ranks rooms in `state` against `query` deterministically.
pub fn rank_quick_jump_rooms(state: &AppState, query: &str) -> Vec<QuickJumpCandidate> {
    let needle = query.trim().to_ascii_lowercase();
    let mut results = Vec::new();

    for room in &state.rooms {
        let space = state.spaces.iter().find(|s| s.id == room.space_id);
        let space_code = space.map(|s| s.code.as_str()).unwrap_or("--");
        let space_name = space.map(|s| s.name.as_str()).unwrap_or("UNGROUPED");

        let score = if needle.is_empty() {
            let mut base = 0_i32;
            if room.id == state.active_room_id {
                base += 20;
            }
            if room.is_invited {
                base += 15;
            }
            if room.unread_count > 0 {
                base += 10;
            }
            base
        } else {
            let Some(matched) = score_room_match(
                &needle,
                &room.name,
                &room.id,
                space_name,
                space_code,
                &room.topic,
            ) else {
                continue;
            };
            matched
        };

        results.push(QuickJumpCandidate {
            room_id: room.id.clone(),
            space_code: space_code.to_owned(),
            space_name: space_name.to_owned(),
            room_name: room.name.clone(),
            kind: room.kind,
            is_encrypted: room.is_encrypted,
            is_invited: room.is_invited,
            unread_count: room.unread_count,
            score,
        });
    }

    results.sort_by(|a, b| {
        b.score
            .cmp(&a.score)
            .then_with(|| b.is_invited.cmp(&a.is_invited))
            .then_with(|| b.unread_count.cmp(&a.unread_count))
            .then_with(|| a.room_name.cmp(&b.room_name))
            .then_with(|| a.room_id.cmp(&b.room_id))
    });
    results
}

fn score_room_match(
    needle: &str,
    room_name: &str,
    room_id: &str,
    space_name: &str,
    space_code: &str,
    topic: &str,
) -> Option<i32> {
    let room_l = room_name.to_ascii_lowercase();
    let id_l = room_id.to_ascii_lowercase();
    let space_l = space_name.to_ascii_lowercase();
    let code_l = space_code.to_ascii_lowercase();
    let topic_l = topic.to_ascii_lowercase();

    let tokens: Vec<&str> = needle.split_whitespace().collect();
    if tokens.len() <= 1 {
        let single = tokens.first().copied().unwrap_or(needle);
        return score_single_token(single, &room_l, &id_l, &space_l, &code_l, &topic_l);
    }

    let mut total = 0_i32;
    let mut matched_space = false;
    let mut matched_room = false;
    for tok in &tokens {
        let tok_score = score_single_token(tok, &room_l, &id_l, &space_l, &code_l, &topic_l)?;
        total += tok_score;
        if room_l.contains(tok) || is_subsequence(tok, &room_l) || id_l.contains(tok) {
            matched_room = true;
        }
        if code_l.starts_with(tok) || space_l.contains(tok) || is_subsequence(tok, &space_l) {
            matched_space = true;
        }
    }
    if matched_space && matched_room {
        total += 200;
    }
    Some(total)
}

fn score_single_token(
    needle: &str,
    room_l: &str,
    id_l: &str,
    space_l: &str,
    code_l: &str,
    topic_l: &str,
) -> Option<i32> {
    if room_l == needle {
        return Some(1000);
    }
    if room_l.starts_with(needle) {
        return Some(800 - room_l.len() as i32);
    }
    if code_l == needle || code_l.starts_with(needle) {
        return Some(650);
    }
    if room_l.contains(needle) {
        return Some(500 - room_l.len() as i32);
    }
    if space_l.starts_with(needle) || space_l.contains(needle) {
        return Some(350);
    }
    if topic_l.contains(needle) {
        return Some(200);
    }
    if id_l.contains(needle) {
        return Some(150);
    }
    if is_subsequence(needle, room_l) {
        return Some(120 - room_l.len() as i32);
    }
    if is_subsequence(needle, space_l) {
        return Some(80);
    }
    None
}

fn is_subsequence(needle: &str, haystack: &str) -> bool {
    let mut chars = needle.chars();
    let Some(mut current) = chars.next() else {
        return true;
    };
    for h in haystack.chars() {
        if h == current {
            match chars.next() {
                Some(next) => current = next,
                None => return true,
            }
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use ratrix_core::{AppState, RoomItem, RoomKind, SpaceItem};

    use super::rank_quick_jump_rooms;

    #[test]
    fn quick_jump_ranks_prefix_above_substring_and_subsequence() {
        let mut state = AppState::empty_logged_out();
        state.spaces = vec![SpaceItem {
            id: "!s1".into(),
            code: "RX".into(),
            name: "Ratrix Core".into(),
            child_room_ids: vec!["!r1".into(), "!r2".into(), "!r3".into()],
            is_synthetic_dm_bucket: false,
        }];
        state.rooms = vec![
            RoomItem {
                id: "!r1".into(),
                space_id: "!s1".into(),
                name: "general".into(),
                topic: String::new(),
                kind: RoomKind::Text,
                is_direct: false,
                dm_peer_mxid: None,
                is_encrypted: true,
                is_invited: false,
                unread_count: 0,
                active_participants: 0,
            },
            RoomItem {
                id: "!r2".into(),
                space_id: "!s1".into(),
                name: "meta-general".into(),
                topic: String::new(),
                kind: RoomKind::Text,
                is_direct: false,
                dm_peer_mxid: None,
                is_encrypted: true,
                is_invited: false,
                unread_count: 0,
                active_participants: 0,
            },
            RoomItem {
                id: "!r3".into(),
                space_id: "!s1".into(),
                name: "g-e-n-vault".into(),
                topic: String::new(),
                kind: RoomKind::Voice,
                is_direct: false,
                dm_peer_mxid: None,
                is_encrypted: false,
                is_invited: true,
                unread_count: 4,
                active_participants: 0,
            },
        ];

        let ranked = rank_quick_jump_rooms(&state, "gen");
        assert_eq!(ranked.len(), 3);
        assert_eq!(ranked[0].room_id, "!r1");
        assert_eq!(ranked[1].room_id, "!r2");
        assert_eq!(ranked[2].room_id, "!r3");

        // Space code filter
        let by_code = rank_quick_jump_rooms(&state, "rx");
        assert_eq!(by_code.len(), 3);
        // Invited + unread bubbles up when tied on space code
        assert_eq!(by_code[0].room_id, "!r3");
    }

    #[test]
    fn quick_jump_multi_token_matches_space_plus_room() {
        let mut state = AppState::empty_logged_out();
        state.spaces = vec![
            SpaceItem {
                id: "!s1".into(),
                code: "RX".into(),
                name: "Ratrix Core".into(),
                child_room_ids: vec!["!r1".into()],
                is_synthetic_dm_bucket: false,
            },
            SpaceItem {
                id: "!s2".into(),
                code: "OPS".into(),
                name: "Operations".into(),
                child_room_ids: vec!["!r2".into()],
                is_synthetic_dm_bucket: false,
            },
        ];
        state.rooms = vec![
            RoomItem {
                id: "!r1".into(),
                space_id: "!s1".into(),
                name: "general".into(),
                topic: String::new(),
                kind: RoomKind::Text,
                is_direct: false,
                dm_peer_mxid: None,
                is_encrypted: true,
                is_invited: false,
                unread_count: 0,
                active_participants: 0,
            },
            RoomItem {
                id: "!r2".into(),
                space_id: "!s2".into(),
                name: "general".into(),
                topic: String::new(),
                kind: RoomKind::Text,
                is_direct: false,
                dm_peer_mxid: None,
                is_encrypted: true,
                is_invited: false,
                unread_count: 0,
                active_participants: 0,
            },
        ];

        let rx_gen = rank_quick_jump_rooms(&state, "rx gen");
        assert_eq!(rx_gen.len(), 1);
        assert_eq!(rx_gen[0].room_id, "!r1");

        let ops_gen = rank_quick_jump_rooms(&state, "operat gen");
        assert_eq!(ops_gen.len(), 1);
        assert_eq!(ops_gen[0].room_id, "!r2");
    }
}
