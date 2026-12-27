//! Pure deterministic `Ctrl+K` Global Quick Switcher indexing, prefix filtering,
//! fuzzy subsequence ranking, recent visit tracking, and activation planning.

use std::collections::{HashSet, VecDeque};

use ratrix_core::{
    message_mentions_user, AppState, CoreCommand, RoomItem, RoomKind, SpaceItem, TimelinePayload,
    SYNTHETIC_DM_SPACE_ID,
};

use crate::rtc_bridge::RtcViewCommand;

/// Maximum number of results rendered in the Quick Switcher list.
pub const MAX_QUICK_SWITCHER_RESULTS: usize = 20;

/// Maximum number of recently visited room/space targets retained for empty-query ranking.
pub const MAX_RECENT_NAV_TARGETS: usize = 32;

/// Unique key identifying a recently visited navigation target.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum RecentNavKey {
    Space(String),
    Room(String),
}

/// Bounded MRU history of recently visited Spaces and Rooms.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RecentNavHistory {
    entries: VecDeque<RecentNavKey>,
}

impl RecentNavHistory {
    pub fn new() -> Self {
        Self {
            entries: VecDeque::new(),
        }
    }

    /// Records a visit to `key`, promoting it to the front and bounding length to `MAX_RECENT_NAV_TARGETS`.
    pub fn record_key(&mut self, key: RecentNavKey) {
        let is_empty = match &key {
            RecentNavKey::Space(id) | RecentNavKey::Room(id) => id.trim().is_empty(),
        };
        if is_empty {
            return;
        }
        if let Some(pos) = self.entries.iter().position(|existing| existing == &key) {
            self.entries.remove(pos);
        }
        self.entries.push_front(key);
        while self.entries.len() > MAX_RECENT_NAV_TARGETS {
            self.entries.pop_back();
        }
    }

    pub fn record_room(&mut self, room_id: &str) {
        let trimmed = room_id.trim();
        if !trimmed.is_empty() {
            self.record_key(RecentNavKey::Room(trimmed.to_owned()));
        }
    }

    pub fn record_space(&mut self, space_id: &str) {
        let trimmed = space_id.trim();
        if !trimmed.is_empty() {
            self.record_key(RecentNavKey::Space(trimmed.to_owned()));
        }
    }

    /// Returns `0` for the most recently visited target, increasing for older visits.
    pub fn rank_of(&self, key: &RecentNavKey) -> Option<usize> {
        self.entries.iter().position(|existing| existing == key)
    }

    pub fn clear(&mut self) {
        self.entries.clear();
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

/// Optional leading prefix filter (`@`, `#`, `!`, `*`) in the Quick Switcher query.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QuickSwitcherFilter {
    All,
    DmsOnly,
    TextChannelsOnly,
    VoiceChannelsOnly,
    SpacesOnly,
}

impl QuickSwitcherFilter {
    /// Returns `true` when `kind` passes this prefix filter.
    #[inline]
    pub const fn matches(self, kind: QuickSwitcherKind) -> bool {
        match self {
            Self::All => true,
            Self::DmsOnly => matches!(kind, QuickSwitcherKind::DirectMessage),
            Self::TextChannelsOnly => matches!(kind, QuickSwitcherKind::TextChannel),
            Self::VoiceChannelsOnly => matches!(kind, QuickSwitcherKind::VoiceChannel),
            Self::SpacesOnly => matches!(kind, QuickSwitcherKind::Home | QuickSwitcherKind::Space),
        }
    }

    /// Returns the crisp monochrome badge shown in the search bar when a prefix filter is active.
    #[inline]
    pub const fn badge(self) -> Option<&'static str> {
        match self {
            Self::All => None,
            Self::DmsOnly => Some("[DM]"),
            Self::TextChannelsOnly => Some("[TEXT]"),
            Self::VoiceChannelsOnly => Some("[VOICE]"),
            Self::SpacesOnly => Some("[SPACE]"),
        }
    }
}

/// Parsed Quick Switcher query separating an optional leading prefix filter from the search term.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedQuickQuery {
    pub filter: QuickSwitcherFilter,
    pub term: String,
}

/// Parses optional leading prefix filters (`@` DM, `#` Text, `!` Voice, `*` Space) and normalizes
/// the remaining search term to trimmed lowercase.
pub fn parse_quick_switcher_query(raw: &str) -> ParsedQuickQuery {
    let trimmed = raw.trim();
    let mut chars = trimmed.chars();
    let (filter, remainder) = match chars.next() {
        Some('@') => (QuickSwitcherFilter::DmsOnly, chars.as_str().trim()),
        Some('#') => (QuickSwitcherFilter::TextChannelsOnly, chars.as_str().trim()),
        Some('!') => (
            QuickSwitcherFilter::VoiceChannelsOnly,
            chars.as_str().trim(),
        ),
        Some('*') => (QuickSwitcherFilter::SpacesOnly, chars.as_str().trim()),
        _ => (QuickSwitcherFilter::All, trimmed),
    };
    ParsedQuickQuery {
        filter,
        term: remainder.to_ascii_lowercase(),
    }
}

/// Target category indexed by the Global Quick Switcher.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QuickSwitcherKind {
    Home,
    Space,
    DirectMessage,
    TextChannel,
    VoiceChannel,
}

impl QuickSwitcherKind {
    /// Crisp monochrome prefix/badge rendered on each Quick Switcher row.
    #[inline]
    pub const fn badge(self) -> &'static str {
        match self {
            Self::Home => "[HOME]",
            Self::Space => "[SPACE]",
            Self::DirectMessage => "[DM]",
            Self::TextChannel => "#",
            Self::VoiceChannel => "◈",
        }
    }
}

/// Indexed navigation target displayed and ranked by the Global Quick Switcher.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QuickSwitcherItem {
    pub kind: QuickSwitcherKind,
    pub id: String,
    pub parent_space_id: Option<String>,
    pub parent_space_name: Option<String>,
    pub parent_space_code: Option<String>,
    pub name: String,
    pub subtitle: Option<String>,
    pub unread_count: u32,
    pub mention_count: u32,
    pub has_draft: bool,
    pub is_active: bool,
    pub is_invited: bool,
    pub is_encrypted: bool,
    pub active_voice_participants: usize,
    pub is_live_voice_call: bool,
    pub recent_rank: Option<usize>,
}

/// Computes unread mention count for `room` from `state.timelines` and `state.room_read_states`.
pub fn compute_room_mention_count(state: &AppState, room: &RoomItem) -> u32 {
    if room.unread_count == 0 {
        return 0;
    }
    let Some(own_uid) = state.auth.user_id() else {
        return 0;
    };
    let Some(tl) = state.timelines.get(&room.id) else {
        return 0;
    };
    let own_display_name = state
        .known_display_name_for_sender(&room.id, own_uid)
        .or_else(|| {
            state
                .account_profile
                .as_ref()
                .map(|p| p.display_name.clone())
                .filter(|name| !name.trim().is_empty())
        });

    let read_marker = state.room_read_state_for(&room.id).and_then(|rs| {
        rs.last_read_event_id
            .as_deref()
            .or(rs.unread_divider_after_event_id.as_deref())
    });

    let unread_slice = if let Some(marker_id) = read_marker {
        if let Some(pos) = tl.items.iter().position(|ev| ev.event_id == marker_id) {
            &tl.items[pos + 1..]
        } else {
            let take_n = (room.unread_count as usize).min(tl.items.len());
            &tl.items[tl.items.len() - take_n..]
        }
    } else {
        let take_n = (room.unread_count as usize).min(tl.items.len());
        &tl.items[tl.items.len() - take_n..]
    };

    unread_slice
        .iter()
        .filter(|ev| ev.sender != own_uid)
        .filter(|ev| match &ev.payload {
            TimelinePayload::Text { body, .. } => {
                message_mentions_user(body, own_uid, own_display_name.as_deref())
            }
            _ => false,
        })
        .count() as u32
}

fn find_parent_real_space<'a>(state: &'a AppState, room: &RoomItem) -> Option<&'a SpaceItem> {
    state
        .spaces
        .iter()
        .find(|s| {
            !s.is_synthetic_dm_bucket && s.id != SYNTHETIC_DM_SPACE_ID && s.id == room.space_id
        })
        .or_else(|| {
            state.spaces.iter().find(|s| {
                !s.is_synthetic_dm_bucket
                    && s.id != SYNTHETIC_DM_SPACE_ID
                    && s.child_room_ids.iter().any(|cid| cid == &room.id)
            })
        })
}

fn count_space_channels(state: &AppState, space: &SpaceItem) -> usize {
    let mut ids = HashSet::new();
    for room in state.rooms.iter() {
        if !room.is_direct
            && (room.space_id == space.id || space.child_room_ids.iter().any(|c| c == &room.id))
        {
            ids.insert(room.id.as_str());
        }
    }
    if ids.is_empty() && !space.child_room_ids.is_empty() {
        space.child_room_ids.len()
    } else {
        ids.len()
    }
}

/// Indexes all reachable navigation targets from `state`:
/// Home/DMs, real Spaces, Direct Messages, Text Channels, and Voice Channels.
pub fn index_quick_switcher_targets(
    state: &AppState,
    recent: &RecentNavHistory,
    live_voice_call: Option<(&str, usize)>,
) -> Vec<QuickSwitcherItem> {
    let mut items = Vec::with_capacity(1 + state.spaces.len() + state.rooms.len());

    let dm_count = state.rooms.iter().filter(|r| r.is_direct).count();
    let home_subtitle = if dm_count == 1 {
        "1 DM".to_owned()
    } else if dm_count > 0 {
        format!("{dm_count} DMs")
    } else {
        "Direct Messages".to_owned()
    };
    let home_active = state.active_space_id == SYNTHETIC_DM_SPACE_ID
        || state
            .active_space()
            .is_some_and(|s| s.is_synthetic_dm_bucket);

    items.push(QuickSwitcherItem {
        kind: QuickSwitcherKind::Home,
        id: SYNTHETIC_DM_SPACE_ID.to_owned(),
        parent_space_id: None,
        parent_space_name: None,
        parent_space_code: Some("DM".to_owned()),
        name: "Home / Direct Messages".to_owned(),
        subtitle: Some(home_subtitle),
        unread_count: 0,
        mention_count: 0,
        has_draft: false,
        is_active: home_active,
        is_invited: false,
        is_encrypted: false,
        active_voice_participants: 0,
        is_live_voice_call: false,
        recent_rank: recent.rank_of(&RecentNavKey::Space(SYNTHETIC_DM_SPACE_ID.to_owned())),
    });

    for space in state.spaces.iter() {
        if space.is_synthetic_dm_bucket || space.id == SYNTHETIC_DM_SPACE_ID {
            continue;
        }
        let channel_count = count_space_channels(state, space);
        let subtitle = if channel_count == 1 {
            "1 channel".to_owned()
        } else {
            format!("{channel_count} channels")
        };
        items.push(QuickSwitcherItem {
            kind: QuickSwitcherKind::Space,
            id: space.id.clone(),
            parent_space_id: None,
            parent_space_name: None,
            parent_space_code: Some(space.code.clone()),
            name: space.name.clone(),
            subtitle: Some(subtitle),
            unread_count: 0,
            mention_count: 0,
            has_draft: false,
            is_active: state.active_space_id == space.id,
            is_invited: false,
            is_encrypted: false,
            active_voice_participants: 0,
            is_live_voice_call: false,
            recent_rank: recent.rank_of(&RecentNavKey::Space(space.id.clone())),
        });
    }

    for room in state.rooms.iter() {
        let kind = if room.is_direct {
            QuickSwitcherKind::DirectMessage
        } else if room.kind == RoomKind::Voice {
            QuickSwitcherKind::VoiceChannel
        } else {
            QuickSwitcherKind::TextChannel
        };

        let (parent_space_id, parent_space_name, parent_space_code) = match kind {
            QuickSwitcherKind::DirectMessage => {
                (Some(SYNTHETIC_DM_SPACE_ID.to_owned()), None, None)
            }
            QuickSwitcherKind::TextChannel | QuickSwitcherKind::VoiceChannel => {
                let parent = find_parent_real_space(state, room);
                (
                    parent
                        .map(|s| s.id.clone())
                        .or_else(|| (!room.space_id.is_empty()).then(|| room.space_id.clone())),
                    parent.map(|s| s.name.clone()),
                    parent.map(|s| s.code.clone()),
                )
            }
            QuickSwitcherKind::Home | QuickSwitcherKind::Space => (None, None, None),
        };

        let (is_live_voice_call, active_voice_participants) =
            if kind == QuickSwitcherKind::VoiceChannel {
                let is_live = live_voice_call.is_some_and(|(rid, _)| rid == room.id);
                let count = match live_voice_call {
                    Some((rid, live_count)) if rid == room.id => {
                        live_count.max(room.active_participants)
                    }
                    _ => room.active_participants,
                };
                (is_live, count)
            } else {
                (false, 0)
            };

        let subtitle = match kind {
            QuickSwitcherKind::DirectMessage => room
                .dm_peer_mxid
                .clone()
                .filter(|mxid| !mxid.eq_ignore_ascii_case(&room.name)),
            QuickSwitcherKind::TextChannel => parent_space_name.clone(),
            QuickSwitcherKind::VoiceChannel => {
                match (parent_space_name.as_deref(), active_voice_participants) {
                    (Some(space_name), count) if count > 0 => {
                        Some(format!("{space_name} · {count} in voice"))
                    }
                    (Some(space_name), _) => Some(space_name.to_owned()),
                    (None, count) if count > 0 => Some(format!("{count} in voice")),
                    (None, _) => None,
                }
            }
            QuickSwitcherKind::Home | QuickSwitcherKind::Space => None,
        };

        let mention_count = compute_room_mention_count(state, room);
        let has_draft = !room.is_invited
            && state
                .room_draft_for(&room.id)
                .is_some_and(|d| !d.is_empty());

        items.push(QuickSwitcherItem {
            kind,
            id: room.id.clone(),
            parent_space_id,
            parent_space_name,
            parent_space_code,
            name: room.name.clone(),
            subtitle,
            unread_count: room.unread_count,
            mention_count,
            has_draft,
            is_active: state.active_room_id == room.id,
            is_invited: room.is_invited,
            is_encrypted: room.is_encrypted,
            active_voice_participants,
            is_live_voice_call,
            recent_rank: recent.rank_of(&RecentNavKey::Room(room.id.clone())),
        });
    }

    items
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct MatchRank {
    tier: u8,
    span_penalty: usize,
    start_pos: usize,
}

fn contains_word_boundary_match(haystack: &str, needle: &str) -> bool {
    if needle.is_empty() {
        return true;
    }
    let mut prev_is_alnum = false;
    for (byte_idx, ch) in haystack.char_indices() {
        let is_alnum = ch.is_alphanumeric();
        if !prev_is_alnum && is_alnum && haystack[byte_idx..].starts_with(needle) {
            return true;
        }
        prev_is_alnum = is_alnum;
    }
    false
}

/// Finds the ordered subsequence match with the minimal character span `(end - start + 1, start)`.
fn best_subsequence_span(needle: &str, haystack: &str) -> Option<(usize, usize)> {
    let n_chars: Vec<char> = needle.chars().collect();
    if n_chars.is_empty() {
        return Some((0, 0));
    }
    let h_chars: Vec<char> = haystack.chars().collect();
    if h_chars.len() < n_chars.len() {
        return None;
    }

    let mut best: Option<(usize, usize)> = None;
    let mut search_from = 0usize;

    while search_from + n_chars.len() <= h_chars.len() {
        let mut ni = 0usize;
        let mut hi = search_from;
        let mut end_idx = None;
        while hi < h_chars.len() {
            if h_chars[hi] == n_chars[ni] {
                ni += 1;
                if ni == n_chars.len() {
                    end_idx = Some(hi);
                    break;
                }
            }
            hi += 1;
        }
        let Some(end) = end_idx else {
            break;
        };

        // Backtrack from `end` to find the tightest starting index for this end position.
        let mut ri = n_chars.len();
        let mut scan = end;
        let mut start = end;
        loop {
            if h_chars[scan] == n_chars[ri - 1] {
                ri -= 1;
                if ri == 0 {
                    start = scan;
                    break;
                }
            }
            if scan == 0 {
                break;
            }
            scan -= 1;
        }

        let span = end - start + 1;
        let candidate = (span, start);
        if best.is_none_or(|b| candidate < b) {
            best = Some(candidate);
        }
        search_from = start + 1;
    }

    best
}

fn match_single_term(term: &str, item: &QuickSwitcherItem) -> Option<MatchRank> {
    let name_l = item.name.to_ascii_lowercase();
    if name_l == term {
        return Some(MatchRank {
            tier: 0,
            span_penalty: 0,
            start_pos: 0,
        });
    }
    if name_l.starts_with(term) {
        return Some(MatchRank {
            tier: 1,
            span_penalty: 0,
            start_pos: 0,
        });
    }
    if contains_word_boundary_match(&name_l, term) {
        return Some(MatchRank {
            tier: 2,
            span_penalty: 0,
            start_pos: 0,
        });
    }
    if name_l.contains(term) {
        return Some(MatchRank {
            tier: 3,
            span_penalty: 0,
            start_pos: 0,
        });
    }

    let id_l = item.id.to_ascii_lowercase();
    let space_name_l = item
        .parent_space_name
        .as_deref()
        .map(str::to_ascii_lowercase)
        .unwrap_or_default();
    let space_code_l = item
        .parent_space_code
        .as_deref()
        .map(str::to_ascii_lowercase)
        .unwrap_or_default();
    let subtitle_l = item
        .subtitle
        .as_deref()
        .map(str::to_ascii_lowercase)
        .unwrap_or_default();

    if space_name_l.contains(term)
        || space_code_l.contains(term)
        || id_l.contains(term)
        || subtitle_l.contains(term)
    {
        return Some(MatchRank {
            tier: 4,
            span_penalty: 0,
            start_pos: 0,
        });
    }

    if let Some((span, start)) = best_subsequence_span(term, &name_l) {
        return Some(MatchRank {
            tier: 5,
            span_penalty: span,
            start_pos: start,
        });
    }

    None
}

fn match_query_item(term: &str, item: &QuickSwitcherItem) -> Option<MatchRank> {
    if let Some(rank) = match_single_term(term, item) {
        return Some(rank);
    }
    let tokens: Vec<&str> = term.split_whitespace().collect();
    if tokens.len() <= 1 {
        return None;
    }
    let mut max_tier = 0u8;
    let mut sum_span = 0usize;
    for tok in tokens {
        let tok_rank = match_single_term(tok, item)?;
        max_tier = max_tier.max(tok_rank.tier);
        sum_span = sum_span.saturating_add(tok_rank.span_penalty);
    }
    Some(MatchRank {
        tier: max_tier.max(4),
        span_penalty: sum_span,
        start_pos: 0,
    })
}

fn cmp_status_and_recency(a: &QuickSwitcherItem, b: &QuickSwitcherItem) -> std::cmp::Ordering {
    (b.mention_count > 0)
        .cmp(&(a.mention_count > 0))
        .then_with(|| b.mention_count.cmp(&a.mention_count))
        .then_with(|| (b.unread_count > 0).cmp(&(a.unread_count > 0)))
        .then_with(|| b.unread_count.cmp(&a.unread_count))
        .then_with(|| b.has_draft.cmp(&a.has_draft))
        .then_with(|| {
            a.recent_rank
                .unwrap_or(usize::MAX)
                .cmp(&b.recent_rank.unwrap_or(usize::MAX))
        })
        .then_with(|| {
            a.name
                .to_ascii_lowercase()
                .cmp(&b.name.to_ascii_lowercase())
        })
        .then_with(|| a.id.cmp(&b.id))
}

/// Filters, ranks, and caps Quick Switcher targets deterministically (top `MAX_QUICK_SWITCHER_RESULTS`).
pub fn rank_quick_switcher_targets(
    state: &AppState,
    query: &str,
    recent: &RecentNavHistory,
    live_voice_call: Option<(&str, usize)>,
) -> Vec<QuickSwitcherItem> {
    let parsed = parse_quick_switcher_query(query);
    let items = index_quick_switcher_targets(state, recent, live_voice_call);

    if parsed.term.is_empty() {
        let mut filtered: Vec<QuickSwitcherItem> = items
            .into_iter()
            .filter(|item| parsed.filter.matches(item.kind))
            .collect();
        filtered.sort_by(cmp_status_and_recency);
        filtered.truncate(MAX_QUICK_SWITCHER_RESULTS);
        return filtered;
    }

    let mut matched: Vec<(MatchRank, QuickSwitcherItem)> = items
        .into_iter()
        .filter(|item| parsed.filter.matches(item.kind))
        .filter_map(|item| match_query_item(&parsed.term, &item).map(|rank| (rank, item)))
        .collect();

    matched.sort_by(|(ra, a), (rb, b)| ra.cmp(rb).then_with(|| cmp_status_and_recency(a, b)));
    matched
        .into_iter()
        .take(MAX_QUICK_SWITCHER_RESULTS)
        .map(|(_, item)| item)
        .collect()
}

/// Moves selection index down by 1 with wraparound (`0` if `total == 0`).
#[inline]
pub const fn quick_switcher_move_next(current: usize, total: usize) -> usize {
    if total == 0 || current + 1 >= total {
        0
    } else {
        current + 1
    }
}

/// Moves selection index up by 1 with wraparound (`0` if `total == 0`).
#[inline]
pub const fn quick_switcher_move_prev(current: usize, total: usize) -> usize {
    if total == 0 {
        0
    } else if current == 0 || current >= total {
        total - 1
    } else {
        current - 1
    }
}

/// Clamps `current` to `[0, total.saturating_sub(1)]`.
#[inline]
pub const fn quick_switcher_clamp_index(current: usize, total: usize) -> usize {
    if total == 0 {
        0
    } else if current >= total {
        total - 1
    } else {
        current
    }
}

/// Pure activation plan produced when opening or joining a Quick Switcher target.
#[derive(Debug, Clone, PartialEq)]
pub struct QuickSwitcherActivationPlan {
    pub core_commands: Vec<CoreCommand>,
    pub rtc_command: Option<RtcViewCommand>,
    pub focus_composer: bool,
    pub recent_key: RecentNavKey,
}

/// Maps a selected [`QuickSwitcherItem`] to the exact `CoreCommand`s, optional `RtcViewCommand`,
/// composer focus decision, and recency key.
///
/// Voice channels select their parent Space + room without hijacking an active call unless
/// `join_voice` is explicitly `true` (and the room is neither invited nor already the live call).
pub fn plan_quick_switcher_activation(
    item: &QuickSwitcherItem,
    join_voice: bool,
) -> QuickSwitcherActivationPlan {
    plan_quick_switcher_activation_with_call_state(item, join_voice, false)
}

pub fn plan_quick_switcher_activation_with_call_state(
    item: &QuickSwitcherItem,
    join_voice: bool,
    call_active: bool,
) -> QuickSwitcherActivationPlan {
    match item.kind {
        QuickSwitcherKind::Home => QuickSwitcherActivationPlan {
            core_commands: vec![CoreCommand::SelectSpace(SYNTHETIC_DM_SPACE_ID.to_owned())],
            rtc_command: None,
            focus_composer: false,
            recent_key: RecentNavKey::Space(SYNTHETIC_DM_SPACE_ID.to_owned()),
        },
        QuickSwitcherKind::Space => QuickSwitcherActivationPlan {
            core_commands: vec![CoreCommand::SelectSpace(item.id.clone())],
            rtc_command: None,
            focus_composer: false,
            recent_key: RecentNavKey::Space(item.id.clone()),
        },
        QuickSwitcherKind::DirectMessage => {
            let mut cmds = vec![CoreCommand::SelectSpace(SYNTHETIC_DM_SPACE_ID.to_owned())];
            if item.is_invited {
                cmds.push(CoreCommand::JoinRoom {
                    room_id: item.id.clone(),
                });
            }
            cmds.push(CoreCommand::SelectRoom(item.id.clone()));
            QuickSwitcherActivationPlan {
                core_commands: cmds,
                rtc_command: None,
                focus_composer: true,
                recent_key: RecentNavKey::Room(item.id.clone()),
            }
        }
        QuickSwitcherKind::TextChannel => {
            let mut cmds = Vec::new();
            if let Some(ref space_id) = item.parent_space_id {
                if !space_id.trim().is_empty() {
                    cmds.push(CoreCommand::SelectSpace(space_id.clone()));
                }
            }
            if item.is_invited {
                cmds.push(CoreCommand::JoinRoom {
                    room_id: item.id.clone(),
                });
            }
            cmds.push(CoreCommand::SelectRoom(item.id.clone()));
            QuickSwitcherActivationPlan {
                core_commands: cmds,
                rtc_command: None,
                focus_composer: true,
                recent_key: RecentNavKey::Room(item.id.clone()),
            }
        }
        QuickSwitcherKind::VoiceChannel => {
            let mut cmds = Vec::new();
            if let Some(ref space_id) = item.parent_space_id {
                if !space_id.trim().is_empty() {
                    cmds.push(CoreCommand::SelectSpace(space_id.clone()));
                }
            }
            if item.is_invited {
                cmds.push(CoreCommand::JoinRoom {
                    room_id: item.id.clone(),
                });
            }
            cmds.push(CoreCommand::SelectRoom(item.id.clone()));
            let rtc_command =
                if join_voice && !call_active && !item.is_invited && !item.is_live_voice_call {
                    Some(RtcViewCommand::JoinCall {
                        room_id: item.id.clone(),
                    })
                } else {
                    None
                };
            QuickSwitcherActivationPlan {
                core_commands: cmds,
                rtc_command,
                focus_composer: false,
                recent_key: RecentNavKey::Room(item.id.clone()),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::Arc;

    use ratrix_core::{
        AppState, AuthState, CoreCommand, DeliveryState, RoomDraft, RoomItem, RoomKind,
        RoomReadState, RoomTimelineState, SessionMeta, SpaceItem, TimelineEventItem,
        TimelinePayload, SYNTHETIC_DM_SPACE_ID,
    };

    use super::{
        index_quick_switcher_targets, parse_quick_switcher_query, plan_quick_switcher_activation,
        quick_switcher_clamp_index, quick_switcher_move_next, quick_switcher_move_prev,
        rank_quick_switcher_targets, ParsedQuickQuery, QuickSwitcherFilter, QuickSwitcherKind,
        RecentNavHistory, RecentNavKey, MAX_QUICK_SWITCHER_RESULTS, MAX_RECENT_NAV_TARGETS,
    };
    use crate::rtc_bridge::RtcViewCommand;

    fn make_room(
        id: &str,
        space_id: &str,
        name: &str,
        kind: RoomKind,
        is_direct: bool,
    ) -> RoomItem {
        RoomItem {
            id: id.to_owned(),
            space_id: space_id.to_owned(),
            name: name.to_owned(),
            topic: String::new(),
            kind,
            is_direct,
            dm_peer_mxid: None,
            is_encrypted: true,
            is_invited: false,
            unread_count: 0,
            active_participants: 0,
            last_activity_ts: None,
        }
    }

    fn make_text_event(
        event_id: &str,
        room_id: &str,
        sender: &str,
        body: &str,
    ) -> TimelineEventItem {
        TimelineEventItem {
            event_id: event_id.to_owned(),
            room_id: room_id.to_owned(),
            sender: sender.to_owned(),
            sender_display_name: None,
            timestamp_ms: 1000,
            formatted_time: "12:00:00".to_owned(),
            payload: TimelinePayload::Text {
                body: body.to_owned(),
                inline_emotes: BTreeMap::new(),
            },
            in_reply_to: None,
            thread_root_id: None,
            thread_summary: None,
            reactions: Vec::new(),
            is_encrypted: true,
            delivery: DeliveryState::Sent,
            is_edited: false,
            latest_edit_ts_ms: None,
        }
    }

    fn make_logged_in_state() -> AppState {
        let mut state = AppState::empty_logged_out();
        state.auth = AuthState::LoggedIn(SessionMeta {
            homeserver_url: "https://example.org".to_owned(),
            user_id: "@me:example.org".to_owned(),
            device_id: "DEV1".to_owned(),
            cross_signing_ready: true,
        });
        state
    }

    #[test]
    fn prefix_filter_parsing_handles_all_prefixes_and_normalization() {
        assert_eq!(
            parse_quick_switcher_query("  @Alice  "),
            ParsedQuickQuery {
                filter: QuickSwitcherFilter::DmsOnly,
                term: "alice".to_owned(),
            }
        );
        assert_eq!(
            parse_quick_switcher_query("#GEN"),
            ParsedQuickQuery {
                filter: QuickSwitcherFilter::TextChannelsOnly,
                term: "gen".to_owned(),
            }
        );
        assert_eq!(
            parse_quick_switcher_query("  !  lounge "),
            ParsedQuickQuery {
                filter: QuickSwitcherFilter::VoiceChannelsOnly,
                term: "lounge".to_owned(),
            }
        );
        assert_eq!(
            parse_quick_switcher_query("*"),
            ParsedQuickQuery {
                filter: QuickSwitcherFilter::SpacesOnly,
                term: String::new(),
            }
        );
        assert_eq!(
            parse_quick_switcher_query("  CoreOps  "),
            ParsedQuickQuery {
                filter: QuickSwitcherFilter::All,
                term: "coreops".to_owned(),
            }
        );
    }

    #[test]
    fn indexing_populates_all_target_kinds_and_live_metadata() {
        let mut state = make_logged_in_state();
        state.spaces = Arc::new(vec![
            SpaceItem::synthetic_dm_bucket(vec!["!dm1:hs".into()]),
            SpaceItem {
                id: "!space1:hs".into(),
                code: "ENG".into(),
                name: "Engineering".into(),
                child_room_ids: vec!["!text1:hs".into(), "!voice1:hs".into()],
                is_synthetic_dm_bucket: false,
            },
        ]);
        let mut dm = make_room(
            "!dm1:hs",
            SYNTHETIC_DM_SPACE_ID,
            "Alice",
            RoomKind::Text,
            true,
        );
        dm.dm_peer_mxid = Some("@alice:hs".into());
        dm.unread_count = 3;

        let mut text = make_room("!text1:hs", "!space1:hs", "general", RoomKind::Text, false);
        text.unread_count = 2;

        let mut voice = make_room(
            "!voice1:hs",
            "!space1:hs",
            "standup",
            RoomKind::Voice,
            false,
        );
        voice.active_participants = 1;

        state.rooms = Arc::new(vec![dm, text, voice]);
        state.active_space_id = "!space1:hs".into();
        state.active_room_id = "!text1:hs".into();
        state.room_drafts.insert(
            "!dm1:hs".into(),
            RoomDraft {
                body: "hello".into(),
                reply_to_event_id: None,
            },
        );
        Arc::make_mut(&mut state.room_read_states).insert(
            "!text1:hs".into(),
            Arc::new(RoomReadState {
                last_read_event_id: Some("$e0".into()),
                unread_divider_after_event_id: None,
                receipts_by_event: BTreeMap::new(),
            }),
        );
        Arc::make_mut(&mut state.timelines).insert(
            "!text1:hs".into(),
            Arc::new(RoomTimelineState {
                items: vec![
                    make_text_event("$e0", "!text1:hs", "@bob:hs", "ping @me:example.org"),
                    make_text_event("$e1", "!text1:hs", "@me:example.org", "self @me"),
                    make_text_event("$e2", "!text1:hs", "@bob:hs", "hey @me check this"),
                ],
                has_more_back: false,
                loading_back: false,
                pending_edits: BTreeMap::new(),
            }),
        );

        let items =
            index_quick_switcher_targets(&state, &RecentNavHistory::new(), Some(("!voice1:hs", 4)));

        assert_eq!(items.len(), 5);
        assert_eq!(items[0].kind, QuickSwitcherKind::Home);
        assert_eq!(items[0].id, SYNTHETIC_DM_SPACE_ID);
        assert_eq!(items[0].subtitle.as_deref(), Some("1 DM"));

        let space = items.iter().find(|i| i.id == "!space1:hs").unwrap();
        assert_eq!(space.kind, QuickSwitcherKind::Space);
        assert_eq!(space.subtitle.as_deref(), Some("2 channels"));
        assert!(space.is_active);

        let dm_item = items.iter().find(|i| i.id == "!dm1:hs").unwrap();
        assert_eq!(dm_item.kind, QuickSwitcherKind::DirectMessage);
        assert_eq!(dm_item.subtitle.as_deref(), Some("@alice:hs"));
        assert!(dm_item.has_draft);
        assert_eq!(dm_item.unread_count, 3);

        let text_item = items.iter().find(|i| i.id == "!text1:hs").unwrap();
        assert_eq!(text_item.kind, QuickSwitcherKind::TextChannel);
        assert_eq!(text_item.subtitle.as_deref(), Some("Engineering"));
        assert_eq!(text_item.mention_count, 1);
        assert!(text_item.is_active);

        let voice_item = items.iter().find(|i| i.id == "!voice1:hs").unwrap();
        assert_eq!(voice_item.kind, QuickSwitcherKind::VoiceChannel);
        assert!(voice_item.is_live_voice_call);
        assert_eq!(voice_item.active_voice_participants, 4);
        assert_eq!(
            voice_item.subtitle.as_deref(),
            Some("Engineering · 4 in voice")
        );
    }

    #[test]
    fn non_empty_query_ranks_exact_prefix_word_boundary_substring_and_fuzzy_deterministically() {
        let mut state = make_logged_in_state();
        state.spaces = Arc::new(vec![SpaceItem {
            id: "!s1:hs".into(),
            code: "RX".into(),
            name: "Core".into(),
            child_room_ids: Vec::new(),
            is_synthetic_dm_bucket: false,
        }]);
        state.rooms = Arc::new(vec![
            make_room(
                "!r_fuzzy_wide:hs",
                "!s1:hs",
                "c-a-x-x-x-t",
                RoomKind::Text,
                false,
            ),
            make_room("!r_fuzzy_tight:hs", "!s1:hs", "c-at", RoomKind::Text, false),
            make_room("!r_sub:hs", "!s1:hs", "scatter", RoomKind::Text, false),
            make_room("!r_wb:hs", "!s1:hs", "wild-cat", RoomKind::Text, false),
            make_room("!r_prefix:hs", "!s1:hs", "catalog", RoomKind::Text, false),
            make_room("!r_exact:hs", "!s1:hs", "cat", RoomKind::Text, false),
        ]);

        let ranked = rank_quick_switcher_targets(&state, "cat", &RecentNavHistory::new(), None);
        let ids: Vec<&str> = ranked.iter().map(|i| i.id.as_str()).collect();
        assert_eq!(
            ids,
            vec![
                "!r_exact:hs",
                "!r_prefix:hs",
                "!r_wb:hs",
                "!r_sub:hs",
                "!r_fuzzy_tight:hs",
                "!r_fuzzy_wide:hs",
            ]
        );
    }

    #[test]
    fn prefix_filters_restrict_results_to_matching_kind() {
        let mut state = make_logged_in_state();
        state.spaces = Arc::new(vec![SpaceItem {
            id: "!s1:hs".into(),
            code: "GN".into(),
            name: "General Space".into(),
            child_room_ids: Vec::new(),
            is_synthetic_dm_bucket: false,
        }]);
        state.rooms = Arc::new(vec![
            make_room(
                "!dm:hs",
                SYNTHETIC_DM_SPACE_ID,
                "gen-dm",
                RoomKind::Text,
                true,
            ),
            make_room("!txt:hs", "!s1:hs", "gen-text", RoomKind::Text, false),
            make_room("!vc:hs", "!s1:hs", "gen-voice", RoomKind::Voice, false),
        ]);

        let recent = RecentNavHistory::new();
        assert_eq!(
            rank_quick_switcher_targets(&state, "@gen", &recent, None)
                .into_iter()
                .map(|i| i.id)
                .collect::<Vec<_>>(),
            vec!["!dm:hs"]
        );
        assert_eq!(
            rank_quick_switcher_targets(&state, "#gen", &recent, None)
                .into_iter()
                .map(|i| i.id)
                .collect::<Vec<_>>(),
            vec!["!txt:hs"]
        );
        assert_eq!(
            rank_quick_switcher_targets(&state, "!gen", &recent, None)
                .into_iter()
                .map(|i| i.id)
                .collect::<Vec<_>>(),
            vec!["!vc:hs"]
        );
        let spaces = rank_quick_switcher_targets(&state, "*", &recent, None);
        assert!(spaces
            .iter()
            .all(|i| matches!(i.kind, QuickSwitcherKind::Home | QuickSwitcherKind::Space)));
    }

    #[test]
    fn empty_query_orders_by_mentions_unreads_drafts_recency_then_alphabetical() {
        let mut state = make_logged_in_state();
        state.spaces = Arc::new(vec![SpaceItem {
            id: "!s1:hs".into(),
            code: "S1".into(),
            name: "Zulu Space".into(),
            child_room_ids: Vec::new(),
            is_synthetic_dm_bucket: false,
        }]);

        let mut mention_room = make_room("!m:hs", "!s1:hs", "z-mention", RoomKind::Text, false);
        mention_room.unread_count = 1;
        Arc::make_mut(&mut state.timelines).insert(
            "!m:hs".into(),
            Arc::new(RoomTimelineState {
                items: vec![make_text_event(
                    "$e1",
                    "!m:hs",
                    "@bob:hs",
                    "hi @me:example.org",
                )],
                has_more_back: false,
                loading_back: false,
                pending_edits: BTreeMap::new(),
            }),
        );

        let mut unread_room = make_room("!u:hs", "!s1:hs", "y-unread", RoomKind::Text, false);
        unread_room.unread_count = 2;

        let draft_room = make_room("!d:hs", "!s1:hs", "x-draft", RoomKind::Text, false);
        state.room_drafts.insert(
            "!d:hs".into(),
            RoomDraft {
                body: "wip".into(),
                reply_to_event_id: None,
            },
        );

        let recent_room = make_room("!r:hs", "!s1:hs", "w-recent", RoomKind::Text, false);
        let alpha_room = make_room("!a:hs", "!s1:hs", "alpha", RoomKind::Text, false);

        state.rooms = Arc::new(vec![
            alpha_room,
            recent_room,
            draft_room,
            unread_room,
            mention_room,
        ]);

        let mut recent = RecentNavHistory::new();
        recent.record_room("!r:hs");

        let ranked = rank_quick_switcher_targets(&state, "", &recent, None);
        let top_five: Vec<&str> = ranked.iter().take(5).map(|i| i.id.as_str()).collect();
        assert_eq!(top_five, vec!["!m:hs", "!u:hs", "!d:hs", "!r:hs", "!a:hs"]);
    }

    #[test]
    fn recent_nav_history_deduplicates_and_caps_at_32() {
        let mut recent = RecentNavHistory::new();
        recent.record_room("   ");
        assert!(recent.is_empty());

        for idx in 0..40 {
            recent.record_room(&format!("!r{idx}:hs"));
        }
        assert_eq!(recent.len(), MAX_RECENT_NAV_TARGETS);
        assert_eq!(
            recent.rank_of(&RecentNavKey::Room("!r39:hs".into())),
            Some(0)
        );
        assert_eq!(recent.rank_of(&RecentNavKey::Room("!r0:hs".into())), None);

        recent.record_room("!r20:hs");
        assert_eq!(
            recent.rank_of(&RecentNavKey::Room("!r20:hs".into())),
            Some(0)
        );
        assert_eq!(recent.len(), MAX_RECENT_NAV_TARGETS);

        recent.clear();
        assert!(recent.is_empty());
    }

    #[test]
    fn results_are_capped_at_20() {
        let mut state = make_logged_in_state();
        for idx in 0..35 {
            Arc::make_mut(&mut state.rooms).push(make_room(
                &format!("!r{idx:02}:hs"),
                "",
                &format!("chan-{idx:02}"),
                RoomKind::Text,
                false,
            ));
        }

        let ranked = rank_quick_switcher_targets(&state, "", &RecentNavHistory::new(), None);
        assert_eq!(ranked.len(), MAX_QUICK_SWITCHER_RESULTS);
    }

    #[test]
    fn selection_index_navigation_handles_wraparound_and_empty_lists() {
        assert_eq!(quick_switcher_move_next(0, 0), 0);
        assert_eq!(quick_switcher_move_prev(0, 0), 0);
        assert_eq!(quick_switcher_clamp_index(5, 0), 0);

        assert_eq!(quick_switcher_move_next(0, 1), 0);
        assert_eq!(quick_switcher_move_prev(0, 1), 0);

        assert_eq!(quick_switcher_move_next(0, 3), 1);
        assert_eq!(quick_switcher_move_next(2, 3), 0);
        assert_eq!(quick_switcher_move_prev(0, 3), 2);
        assert_eq!(quick_switcher_move_prev(2, 3), 1);
        assert_eq!(quick_switcher_clamp_index(7, 3), 2);
    }

    #[test]
    fn activation_plans_map_home_space_dm_text_and_voice_open_vs_join() {
        let mut state = make_logged_in_state();
        state.spaces = Arc::new(vec![SpaceItem {
            id: "!s1:hs".into(),
            code: "S1".into(),
            name: "Ops".into(),
            child_room_ids: vec!["!txt:hs".into(), "!vc:hs".into()],
            is_synthetic_dm_bucket: false,
        }]);
        state.rooms = Arc::new(vec![
            make_room("!dm:hs", SYNTHETIC_DM_SPACE_ID, "Bob", RoomKind::Text, true),
            make_room("!txt:hs", "!s1:hs", "alerts", RoomKind::Text, false),
            make_room("!vc:hs", "!s1:hs", "war-room", RoomKind::Voice, false),
        ]);

        let items = index_quick_switcher_targets(&state, &RecentNavHistory::new(), None);
        let home = items
            .iter()
            .find(|i| i.kind == QuickSwitcherKind::Home)
            .unwrap();
        let space = items.iter().find(|i| i.id == "!s1:hs").unwrap();
        let dm = items.iter().find(|i| i.id == "!dm:hs").unwrap();
        let text = items.iter().find(|i| i.id == "!txt:hs").unwrap();
        let voice = items.iter().find(|i| i.id == "!vc:hs").unwrap();

        let home_plan = plan_quick_switcher_activation(home, false);
        assert_eq!(
            home_plan.core_commands,
            vec![CoreCommand::SelectSpace(SYNTHETIC_DM_SPACE_ID.to_owned())]
        );
        assert_eq!(home_plan.rtc_command, None);
        assert!(!home_plan.focus_composer);

        let space_plan = plan_quick_switcher_activation(space, false);
        assert_eq!(
            space_plan.core_commands,
            vec![CoreCommand::SelectSpace("!s1:hs".to_owned())]
        );
        assert_eq!(space_plan.rtc_command, None);
        assert!(!space_plan.focus_composer);

        let dm_plan = plan_quick_switcher_activation(dm, false);
        assert_eq!(
            dm_plan.core_commands,
            vec![
                CoreCommand::SelectSpace(SYNTHETIC_DM_SPACE_ID.to_owned()),
                CoreCommand::SelectRoom("!dm:hs".to_owned()),
            ]
        );
        assert_eq!(dm_plan.rtc_command, None);
        assert!(dm_plan.focus_composer);

        let text_plan = plan_quick_switcher_activation(text, false);
        assert_eq!(
            text_plan.core_commands,
            vec![
                CoreCommand::SelectSpace("!s1:hs".to_owned()),
                CoreCommand::SelectRoom("!txt:hs".to_owned()),
            ]
        );
        assert_eq!(text_plan.rtc_command, None);
        assert!(text_plan.focus_composer);

        let voice_open = plan_quick_switcher_activation(voice, false);
        assert_eq!(
            voice_open.core_commands,
            vec![
                CoreCommand::SelectSpace("!s1:hs".to_owned()),
                CoreCommand::SelectRoom("!vc:hs".to_owned()),
            ]
        );
        assert_eq!(voice_open.rtc_command, None);
        assert!(!voice_open.focus_composer);

        let voice_join = plan_quick_switcher_activation(voice, true);
        assert_eq!(
            voice_join.rtc_command,
            Some(RtcViewCommand::JoinCall {
                room_id: "!vc:hs".to_owned()
            })
        );
    }

    #[test]
    fn quick_switcher_blocks_voice_join_while_already_in_any_call() {
        use super::plan_quick_switcher_activation_with_call_state;

        let voice = crate::quick_jump::QuickSwitcherItem {
            id: "!other_vc:hs".to_owned(),
            kind: QuickSwitcherKind::VoiceChannel,
            name: "Other Voice".to_owned(),
            subtitle: None,
            parent_space_id: Some("!s1:hs".to_owned()),
            parent_space_name: None,
            parent_space_code: None,
            unread_count: 0,
            mention_count: 0,
            has_draft: false,
            is_invited: false,
            is_active: false,
            is_encrypted: true,
            active_voice_participants: 0,
            is_live_voice_call: false,
            recent_rank: None,
        };

        let idle_plan = plan_quick_switcher_activation_with_call_state(&voice, true, false);
        assert_eq!(
            idle_plan.rtc_command,
            Some(RtcViewCommand::JoinCall {
                room_id: "!other_vc:hs".to_owned()
            })
        );

        let active_call_plan = plan_quick_switcher_activation_with_call_state(&voice, true, true);
        assert_eq!(active_call_plan.rtc_command, None);
    }
}
