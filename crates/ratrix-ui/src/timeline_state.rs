//! Pure virtualized timeline reconciliation & attachment metadata helpers.

#[cfg(target_os = "linux")]
use std::sync::OnceLock;
use std::{
    ops::Range,
    path::Path,
    time::{SystemTime, UNIX_EPOCH},
};

use ratrix_core::{
    mxid_localpart, DeliveryState, ReactionGroup, ThreadSummary, TimelineEventItem,
    TimelinePayload, TypingUser,
};

/// Consecutive messages from the same sender within 5 minutes share a sender header.
pub const MESSAGE_GROUP_WINDOW_MS: u64 = 5 * 60 * 1_000;

/// Top visible-row index threshold that dispatches backward pagination during scrolling so
/// scroll-top momentum prefetches seamlessly without dead-stopping.
pub const SCROLL_TOP_PAGINATE_THRESHOLD: usize = 2;

/// Rendered main-timeline item threshold below which opening a joined room with
/// `has_more_back == true` automatically triggers one initial backfill page (covering short
/// Sliding Sync `timeline_limit(15)` windows that have no scrollbar overflow yet).
pub const SHORT_TIMELINE_AUTO_BACKFILL_THRESHOLD: usize = 20;

const SECS_PER_DAY: i64 = 86_400;
const MONTH_ABBREVS: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];

/// Derives crisp 1–2 character uppercase monochrome monogram initials from a display name or MXID.
///
/// Examples: `"Alice"` -> `"AL"`, `"Alice Bob"` -> `"AB"`, `"@sam_demo:example.org"` -> `"SD"`.
pub fn derive_monogram_initials(label: &str) -> String {
    let trimmed = label.trim();
    let stripped = if let Some(rest) = trimmed.strip_prefix('@') {
        rest.split(':').next().unwrap_or(rest)
    } else if let Some(rest) = trimmed.strip_prefix('#') {
        rest.split(':').next().unwrap_or(rest)
    } else {
        trimmed
    };

    let tokens: Vec<String> = stripped
        .split(|c: char| !c.is_alphanumeric())
        .filter(|s| !s.is_empty())
        .map(|s| s.to_owned())
        .collect();

    if tokens.len() >= 2 {
        let mut out = String::with_capacity(2);
        if let Some(c1) = tokens[0].chars().next() {
            out.extend(c1.to_uppercase());
        }
        if let Some(c2) = tokens[1].chars().next() {
            out.extend(c2.to_uppercase());
        }
        return out.chars().take(2).collect();
    }

    if let Some(word) = tokens.first() {
        let out: String = word
            .chars()
            .take(2)
            .flat_map(|c| c.to_uppercase())
            .take(2)
            .collect();
        if !out.is_empty() {
            return out;
        }
    }

    "?".to_owned()
}

/// Pure safe Gregorian civil date conversion from days since 1970-01-01 (Howard Hinnant algorithm).
pub const fn civil_from_days(days_since_epoch: i64) -> (i32, u8, u8) {
    let z = days_since_epoch + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64; // [0, 146096]
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365; // [0, 399]
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100); // [0, 365]
    let mp = (5 * doy + 2) / 153; // [0, 11]
    let d = (doy - (153 * mp + 2) / 5 + 1) as u8; // [1, 31]
    let m = (if mp < 10 { mp + 3 } else { mp - 9 }) as u8; // [1, 12]
    let year = (y + if m <= 2 { 1 } else { 0 }) as i32;
    (year, m, d)
}

/// Computes the local calendar day index since 1970-01-01 for `timestamp_ms`.
///
/// Returns `None` when `timestamp_ms == 0` (e.g. optimistic local sends before server echo)
/// so pending messages never emit a bogus `Jan 01, 1970` header.
#[inline]
pub fn calendar_day_index(timestamp_ms: u64, utc_offset_secs: i64) -> Option<i64> {
    if timestamp_ms == 0 {
        return None;
    }
    let secs = (timestamp_ms / 1_000) as i64;
    Some(
        secs.saturating_add(utc_offset_secs)
            .div_euclid(SECS_PER_DAY),
    )
}

/// Formats a calendar day index relative to `today_day_index` as `"Today"`, `"Yesterday"`,
/// or `"MMM DD, YYYY"`.
pub fn format_date_divider_label(day_index: i64, today_day_index: i64) -> String {
    if day_index == today_day_index {
        return "Today".to_owned();
    }
    if day_index == today_day_index - 1 {
        return "Yesterday".to_owned();
    }
    let (year, month, day) = civil_from_days(day_index);
    let month_name = MONTH_ABBREVS
        .get(usize::from(month.saturating_sub(1)))
        .copied()
        .unwrap_or("Jan");
    format!("{month_name} {day:02}, {year:04}")
}

#[cfg(target_os = "linux")]
#[derive(Debug, Default)]
struct LocalTzData {
    transitions: Vec<(i64, u8)>,
    ut_offsets: Vec<i64>,
    fallback_offset: i64,
}

#[cfg(target_os = "linux")]
impl LocalTzData {
    fn parse_tzif(bytes: &[u8]) -> Option<Self> {
        if bytes.len() < 44 || &bytes[0..4] != b"TZif" {
            return None;
        }
        let version = bytes[4];
        let v1_offset = Self::block_end_v1(bytes)?;
        if (version == b'2' || version == b'3')
            && bytes.len() >= v1_offset + 44
            && &bytes[v1_offset..v1_offset + 4] == b"TZif"
        {
            Self::parse_block(&bytes[v1_offset..], true)
        } else {
            Self::parse_block(bytes, false)
        }
    }

    fn read_be_u32(slice: &[u8], off: usize) -> Option<usize> {
        let arr: [u8; 4] = slice.get(off..off + 4)?.try_into().ok()?;
        Some(u32::from_be_bytes(arr) as usize)
    }

    fn block_end_v1(bytes: &[u8]) -> Option<usize> {
        let isutcnt = Self::read_be_u32(bytes, 20)?;
        let isstdcnt = Self::read_be_u32(bytes, 24)?;
        let leapcnt = Self::read_be_u32(bytes, 28)?;
        let timecnt = Self::read_be_u32(bytes, 32)?;
        let typecnt = Self::read_be_u32(bytes, 36)?;
        let charcnt = Self::read_be_u32(bytes, 40)?;
        let len = 44usize
            .checked_add(timecnt.checked_mul(5)?)?
            .checked_add(typecnt.checked_mul(6)?)?
            .checked_add(charcnt)?
            .checked_add(leapcnt.checked_mul(8)?)?
            .checked_add(isstdcnt)?
            .checked_add(isutcnt)?;
        (len <= bytes.len()).then_some(len)
    }

    fn parse_block(block: &[u8], is_64bit: bool) -> Option<Self> {
        let timecnt = Self::read_be_u32(block, 32)?;
        let typecnt = Self::read_be_u32(block, 36)?;
        if typecnt == 0 {
            return None;
        }
        let time_width = if is_64bit { 8usize } else { 4usize };
        let times_start = 44usize;
        let types_start = times_start.checked_add(timecnt.checked_mul(time_width)?)?;
        let ttinfos_start = types_start.checked_add(timecnt)?;
        let ttinfos_end = ttinfos_start.checked_add(typecnt.checked_mul(6)?)?;
        if ttinfos_end > block.len() {
            return None;
        }

        let mut transitions = Vec::with_capacity(timecnt);
        for i in 0..timecnt {
            let t_off = times_start + i * time_width;
            let ts = if is_64bit {
                let arr: [u8; 8] = block.get(t_off..t_off + 8)?.try_into().ok()?;
                i64::from_be_bytes(arr)
            } else {
                let arr: [u8; 4] = block.get(t_off..t_off + 4)?.try_into().ok()?;
                i64::from(i32::from_be_bytes(arr))
            };
            let ty_idx = *block.get(types_start + i)?;
            transitions.push((ts, ty_idx));
        }

        let mut ut_offsets = Vec::with_capacity(typecnt);
        for i in 0..typecnt {
            let off = ttinfos_start + i * 6;
            let arr: [u8; 4] = block.get(off..off + 4)?.try_into().ok()?;
            ut_offsets.push(i64::from(i32::from_be_bytes(arr)));
        }

        let fallback_offset = ut_offsets.first().copied().unwrap_or(0);
        Some(Self {
            transitions,
            ut_offsets,
            fallback_offset,
        })
    }

    fn offset_at(&self, unix_secs: i64) -> i64 {
        if self.transitions.is_empty() {
            return self.fallback_offset;
        }
        let idx = self.transitions.partition_point(|(ts, _)| *ts <= unix_secs);
        if idx == 0 {
            self.fallback_offset
        } else {
            let (_, ty) = self.transitions[idx - 1];
            self.ut_offsets
                .get(usize::from(ty))
                .copied()
                .unwrap_or(self.fallback_offset)
        }
    }
}

#[cfg(target_os = "linux")]
fn local_utc_offset_secs_at(unix_secs: i64) -> i64 {
    static TZ: OnceLock<Option<LocalTzData>> = OnceLock::new();
    let tz = TZ.get_or_init(|| {
        let bytes = std::fs::read("/etc/localtime").ok()?;
        LocalTzData::parse_tzif(&bytes)
    });
    tz.as_ref().map_or(0, |data| data.offset_at(unix_secs))
}

#[cfg(target_os = "windows")]
fn local_utc_offset_secs_at(_unix_secs: i64) -> i64 {
    0
}

#[inline]
fn current_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Deterministic helper computing a date divider header for `curr_ts_ms` given `prev_ts_ms`,
/// an explicit UTC offset in seconds, and `now_ms`.
pub fn classify_row_date_divider_with_offset(
    prev_ts_ms: Option<u64>,
    curr_ts_ms: u64,
    utc_offset_secs: i64,
    now_ms: u64,
) -> Option<String> {
    let curr_day = calendar_day_index(curr_ts_ms, utc_offset_secs)?;
    let prev_day = prev_ts_ms.and_then(|ts| calendar_day_index(ts, utc_offset_secs));
    if prev_day == Some(curr_day) {
        return None;
    }
    let today_day = calendar_day_index(now_ms, utc_offset_secs).unwrap_or(curr_day);
    Some(format_date_divider_label(curr_day, today_day))
}

/// Computes date divider headers for an ordered timeline slice using an explicit UTC offset & clock.
pub fn compute_row_date_dividers_with_offset(
    items: &[&TimelineEventItem],
    utc_offset_secs: i64,
    now_ms: u64,
) -> Vec<Option<String>> {
    let mut last_valid_ts: Option<u64> = None;
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        let divider = classify_row_date_divider_with_offset(
            last_valid_ts,
            item.timestamp_ms,
            utc_offset_secs,
            now_ms,
        );
        if item.timestamp_ms > 0 {
            last_valid_ts = Some(item.timestamp_ms);
        }
        out.push(divider);
    }
    out
}

/// Computes date divider headers for `items` using the host's local timezone offset and system clock.
pub fn compute_row_date_dividers(items: &[&TimelineEventItem]) -> Vec<Option<String>> {
    let now_ms = current_unix_ms();
    let today_offset = local_utc_offset_secs_at((now_ms / 1_000) as i64);
    let today_day = calendar_day_index(now_ms, today_offset);

    let mut last_day: Option<i64> = None;
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        if item.timestamp_ms == 0 {
            out.push(None);
            continue;
        }
        let offset = local_utc_offset_secs_at((item.timestamp_ms / 1_000) as i64);
        let Some(curr_day) = calendar_day_index(item.timestamp_ms, offset) else {
            out.push(None);
            continue;
        };
        if last_day == Some(curr_day) {
            out.push(None);
        } else {
            let label = format_date_divider_label(curr_day, today_day.unwrap_or(curr_day));
            out.push(Some(label));
            last_day = Some(curr_day);
        }
    }
    out
}

/// Classifies the date divider header for row `ix` inside `items` using the host's local timezone.
pub fn classify_row_date_divider_in_slice(
    items: &[&TimelineEventItem],
    ix: usize,
) -> Option<String> {
    let curr = items.get(ix)?;
    if curr.timestamp_ms == 0 {
        return None;
    }
    let now_ms = current_unix_ms();
    let today_offset = local_utc_offset_secs_at((now_ms / 1_000) as i64);
    let today_day = calendar_day_index(now_ms, today_offset);

    let curr_offset = local_utc_offset_secs_at((curr.timestamp_ms / 1_000) as i64);
    let curr_day = calendar_day_index(curr.timestamp_ms, curr_offset)?;

    let prev_day = items[..ix]
        .iter()
        .rev()
        .find(|it| it.timestamp_ms > 0)
        .and_then(|prev| {
            let off = local_utc_offset_secs_at((prev.timestamp_ms / 1_000) as i64);
            calendar_day_index(prev.timestamp_ms, off)
        });

    if prev_day == Some(curr_day) {
        None
    } else {
        Some(format_date_divider_label(
            curr_day,
            today_day.unwrap_or(curr_day),
        ))
    }
}

/// Visual grouping classification for a virtualized timeline row.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum TimelineRowGrouping {
    /// Index 0 of the list: shows sender header with compact top padding.
    #[default]
    FirstRow,
    /// Starts a new sender/time group after a previous row: shows sender header + `12px` top gap.
    GroupStart,
    /// Consecutive message from same sender within 5 minutes: suppresses sender header,
    /// aligns body to the `56px` timestamp gutter, and reveals timestamp on row hover.
    Continuation,
}

/// Classifies row `ix` given its immediate predecessor `prev` and optional date divider transition.
pub fn classify_row_grouping_with_divider(
    ix: usize,
    prev: Option<&TimelineEventItem>,
    curr: &TimelineEventItem,
    separate_first_row: bool,
    starts_new_date: bool,
) -> TimelineRowGrouping {
    if ix == 0 {
        return TimelineRowGrouping::FirstRow;
    }
    if starts_new_date || (separate_first_row && ix == 1) {
        return TimelineRowGrouping::GroupStart;
    }
    let Some(prev) = prev else {
        return TimelineRowGrouping::FirstRow;
    };

    let is_plain_or_media = |p: &TimelinePayload| {
        !matches!(
            p,
            TimelinePayload::Redacted
                | TimelinePayload::UnableToDecrypt { .. }
                | TimelinePayload::SystemPinNotice { .. }
                | TimelinePayload::SystemCallNotice { .. }
        )
    };

    let within_window = curr.timestamp_ms >= prev.timestamp_ms
        && curr.timestamp_ms.saturating_sub(prev.timestamp_ms) <= MESSAGE_GROUP_WINDOW_MS;

    if prev.sender == curr.sender
        && within_window
        && curr.in_reply_to.is_none()
        && is_plain_or_media(&prev.payload)
        && is_plain_or_media(&curr.payload)
    {
        TimelineRowGrouping::Continuation
    } else {
        TimelineRowGrouping::GroupStart
    }
}

/// Classifies row `ix` given its immediate predecessor `prev` in the rendered slice.
pub fn classify_row_grouping(
    ix: usize,
    prev: Option<&TimelineEventItem>,
    curr: &TimelineEventItem,
    separate_first_row: bool,
) -> TimelineRowGrouping {
    classify_row_grouping_with_divider(ix, prev, curr, separate_first_row, false)
}

/// Returns `true` when the `"NEW MESSAGES"` divider should render directly before a row whose
/// immediate predecessor is `prev_event_id`.
#[inline]
pub fn should_show_unread_divider_before(
    prev_event_id: Option<&str>,
    unread_divider_after_event_id: Option<&str>,
) -> bool {
    match (prev_event_id, unread_divider_after_event_id) {
        (Some(prev), Some(target)) if !target.is_empty() => prev == target,
        _ => false,
    }
}

/// Formats a compact monochrome read-receipt footer (`"Seen by ..."`).
pub fn format_read_receipts_summary(users: &[TypingUser]) -> Option<String> {
    let label = |u: &TypingUser| -> String {
        let trimmed = u.display_name.trim();
        if !trimmed.is_empty() {
            trimmed.to_owned()
        } else {
            mxid_localpart(&u.user_id).to_owned()
        }
    };

    match users {
        [] => None,
        [a] => Some(format!("Seen by {}", label(a))),
        [a, b] => Some(format!("Seen by {}, {}", label(a), label(b))),
        [a, b, c] => Some(format!("Seen by {}, {}, {}", label(a), label(b), label(c))),
        [a, b, c, rest @ ..] => Some(format!(
            "Seen by {}, {}, {} +{}",
            label(a),
            label(b),
            label(c),
            rest.len()
        )),
    }
}

/// Computes [`TimelineRowGrouping`] for an ordered timeline slice, breaking continuation groups
/// whenever a calendar date divider or `"NEW MESSAGES"` divider sits between adjacent messages.
pub fn compute_row_groupings_with_dividers_and_unread(
    items: &[&TimelineEventItem],
    date_dividers: &[Option<String>],
    unread_divider_after_event_id: Option<&str>,
    separate_first_row: bool,
) -> Vec<TimelineRowGrouping> {
    items
        .iter()
        .enumerate()
        .map(|(ix, item)| {
            let prev = ix.checked_sub(1).and_then(|p| items.get(p).copied());
            let starts_new_date = ix > 0 && date_dividers.get(ix).is_some_and(Option::is_some);
            let show_unread = should_show_unread_divider_before(
                prev.map(|p| p.event_id.as_str()),
                unread_divider_after_event_id,
            );
            classify_row_grouping_with_divider(
                ix,
                prev,
                item,
                separate_first_row,
                starts_new_date || show_unread,
            )
        })
        .collect()
}

/// Computes [`TimelineRowGrouping`] for an ordered timeline slice, breaking continuation groups
/// whenever a calendar date divider sits between adjacent messages.
pub fn compute_row_groupings_with_dividers(
    items: &[&TimelineEventItem],
    date_dividers: &[Option<String>],
    separate_first_row: bool,
) -> Vec<TimelineRowGrouping> {
    items
        .iter()
        .enumerate()
        .map(|(ix, item)| {
            let prev = ix.checked_sub(1).and_then(|p| items.get(p).copied());
            let starts_new_date = ix > 0 && date_dividers.get(ix).is_some_and(Option::is_some);
            classify_row_grouping_with_divider(ix, prev, item, separate_first_row, starts_new_date)
        })
        .collect()
}

/// Computes [`TimelineRowGrouping`] for an ordered timeline slice.
pub fn compute_row_groupings(
    items: &[&TimelineEventItem],
    separate_first_row: bool,
) -> Vec<TimelineRowGrouping> {
    items
        .iter()
        .enumerate()
        .map(|(ix, item)| {
            let prev = ix.checked_sub(1).and_then(|p| items.get(p).copied());
            classify_row_grouping(ix, prev, item, separate_first_row)
        })
        .collect()
}

/// Formats an `"HH:MM:SS"` timestamp cleanly as `"HH:MM"` for compact Swiss gutters.
pub fn short_hhmm(formatted_time: &str) -> &str {
    if formatted_time.len() >= 5 && formatted_time.as_bytes().get(2) == Some(&b':') {
        &formatted_time[..5]
    } else {
        formatted_time
    }
}

/// Compact structural fingerprint of a rendered timeline row for minimal `ListState::splice` updates.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TimelineRowFingerprint {
    pub event_id: String,
    pub sender: String,
    pub sender_display_name: Option<String>,
    pub grouping: TimelineRowGrouping,
    pub date_divider: Option<String>,
    pub payload: TimelinePayload,
    pub is_edited: bool,
    pub reactions: Vec<ReactionGroup>,
    pub thread_summary: Option<ThreadSummary>,
    pub delivery: DeliveryState,
    pub reply_snippet: String,
    pub is_inline_editing: bool,
    pub is_confirming_redact: bool,
    pub is_reaction_picker_open: bool,
    pub preview_state_tag: u8,
    pub show_unread_divider_before: bool,
    pub receipt_summary: Option<String>,
    pub is_highlighted: bool,
    pub is_pinned: bool,
}

impl TimelineRowFingerprint {
    pub fn from_item(item: &TimelineEventItem) -> Self {
        Self {
            event_id: item.event_id.clone(),
            sender: item.sender.clone(),
            sender_display_name: item.sender_display_name.clone(),
            grouping: TimelineRowGrouping::FirstRow,
            date_divider: None,
            payload: item.payload.clone(),
            is_edited: item.is_edited,
            reactions: item.reactions.clone(),
            thread_summary: item.thread_summary.clone(),
            delivery: item.delivery.clone(),
            reply_snippet: item
                .in_reply_to
                .as_ref()
                .map(|r| r.snippet.clone())
                .unwrap_or_default(),
            is_inline_editing: false,
            is_confirming_redact: false,
            is_reaction_picker_open: false,
            preview_state_tag: 0,
            show_unread_divider_before: false,
            receipt_summary: None,
            is_highlighted: false,
            is_pinned: false,
        }
    }

    pub fn with_grouping(mut self, grouping: TimelineRowGrouping) -> Self {
        self.grouping = grouping;
        self
    }

    pub fn with_date_divider(mut self, date_divider: Option<String>) -> Self {
        self.date_divider = date_divider;
        self
    }

    pub fn with_ui_flags(
        mut self,
        inline_editing: bool,
        confirming_redact: bool,
        reaction_picker_open: bool,
        preview_state_tag: u8,
    ) -> Self {
        self.is_inline_editing = inline_editing;
        self.is_confirming_redact = confirming_redact;
        self.is_reaction_picker_open = reaction_picker_open;
        self.preview_state_tag = preview_state_tag;
        self
    }

    pub fn with_read_state(
        mut self,
        show_unread_divider_before: bool,
        receipt_summary: Option<String>,
    ) -> Self {
        self.show_unread_divider_before = show_unread_divider_before;
        self.receipt_summary = receipt_summary;
        self
    }

    pub fn with_highlight_and_pin(mut self, is_highlighted: bool, is_pinned: bool) -> Self {
        self.is_highlighted = is_highlighted;
        self.is_pinned = is_pinned;
        self
    }
}

/// Minimal mutation to synchronize a GPUI `ListState` without losing scroll offset on prepends.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TimelineSyncOp {
    Reset(usize),
    Splice {
        range: Range<usize>,
        new_count: usize,
    },
}

/// Computes minimal `ListState` reconciliation operations between `prev_rows` and `next_rows`.
pub fn compute_timeline_sync_ops(
    prev_scope_id: &str,
    next_scope_id: &str,
    prev_rows: &[TimelineRowFingerprint],
    next_rows: &[TimelineRowFingerprint],
) -> Vec<TimelineSyncOp> {
    if prev_scope_id != next_scope_id {
        return vec![TimelineSyncOp::Reset(next_rows.len())];
    }
    if prev_rows == next_rows {
        return Vec::new();
    }
    if prev_rows.is_empty() {
        return vec![TimelineSyncOp::Splice {
            range: 0..0,
            new_count: next_rows.len(),
        }];
    }
    if next_rows.is_empty() {
        return vec![TimelineSyncOp::Reset(0)];
    }

    // Check pure head prepend (backward pagination): `prev_rows` equals suffix of `next_rows` by event_id.
    if next_rows.len() > prev_rows.len() {
        let prepended = next_rows.len() - prev_rows.len();
        let suffix_matches = prev_rows
            .iter()
            .zip(&next_rows[prepended..])
            .all(|(a, b)| a.event_id == b.event_id);
        if suffix_matches {
            let mut ops = vec![TimelineSyncOp::Splice {
                range: 0..0,
                new_count: prepended,
            }];
            for (idx, (a, b)) in prev_rows.iter().zip(&next_rows[prepended..]).enumerate() {
                if a != b {
                    let actual_idx = prepended + idx;
                    ops.push(TimelineSyncOp::Splice {
                        range: actual_idx..actual_idx + 1,
                        new_count: 1,
                    });
                }
            }
            return ops;
        }
    }

    // Check common prefix by event_id (live append, optimistic txn echo replacement, reaction update).
    let prefix_same_ids = prev_rows
        .iter()
        .zip(next_rows.iter())
        .take_while(|(a, b)| a.event_id == b.event_id)
        .count();

    let mut ops = Vec::new();
    for idx in 0..prefix_same_ids {
        if prev_rows[idx] != next_rows[idx] {
            ops.push(TimelineSyncOp::Splice {
                range: idx..idx + 1,
                new_count: 1,
            });
        }
    }

    if prefix_same_ids < prev_rows.len() || prefix_same_ids < next_rows.len() {
        ops.push(TimelineSyncOp::Splice {
            range: prefix_same_ids..prev_rows.len(),
            new_count: next_rows.len() - prefix_same_ids,
        });
    }

    ops
}

/// Returns `true` when `item` is an Unable-To-Decrypt (UTD) timeline message with a valid
/// delivered Matrix `$`-prefixed `event_id` and non-empty `room_id`.
#[inline]
pub fn can_retry_decryption_for_message(item: &TimelineEventItem) -> bool {
    if !matches!(item.payload, TimelinePayload::UnableToDecrypt { .. }) {
        return false;
    }
    if !matches!(item.delivery, DeliveryState::Sent) {
        return false;
    }
    if item.room_id.trim().is_empty() {
        return false;
    }
    let event_id = item.event_id.trim();
    event_id.starts_with('$') && event_id.len() > 1
}

/// Pure scroll-anchor action decided during main timeline / typing strip reconciliation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TimelineScrollAnchorAction {
    /// Leave the viewport position untouched (user is scrolled up, or no bottom re-anchor needed).
    PreservePosition,
    /// Pin / re-anchor the timeline viewport to the latest message at the bottom.
    PinToBottom,
}

/// Outcome of reconciling main timeline scroll-anchor state across a snapshot update.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TimelineScrollAnchorUpdate {
    pub scrolled_up: bool,
    pub unread_while_scrolled: usize,
    pub action: TimelineScrollAnchorAction,
}

/// Reconciles main timeline bottom-anchoring and scrolled-up unread counter across state updates.
///
/// - Room switches reset scroll state and pin to bottom.
/// - When already bottom-anchored (`!was_scrolled_up`), typing indicator toggles or new tail
///   messages emit `PinToBottom` so the latest message is never pushed out of view.
/// - When scrolled up reading history (`was_scrolled_up`), typing indicator changes and new
///   arrivals NEVER yank the viewport back to the bottom (`PreservePosition`); only true tail
///   appends (not backward pagination prepends) increment `unread_while_scrolled`.
#[allow(clippy::too_many_arguments)]
pub fn reconcile_timeline_scroll_anchor(
    room_changed: bool,
    was_scrolled_up: bool,
    prev_unread_while_scrolled: usize,
    prev_rows: &[TimelineRowFingerprint],
    next_rows: &[TimelineRowFingerprint],
    prev_has_typing_strip: bool,
    next_has_typing_strip: bool,
    own_user_id: Option<&str>,
) -> TimelineScrollAnchorUpdate {
    if room_changed {
        return TimelineScrollAnchorUpdate {
            scrolled_up: false,
            unread_while_scrolled: 0,
            action: if next_rows.is_empty() {
                TimelineScrollAnchorAction::PreservePosition
            } else {
                TimelineScrollAnchorAction::PinToBottom
            },
        };
    }

    if next_rows.is_empty() {
        return TimelineScrollAnchorUpdate {
            scrolled_up: false,
            unread_while_scrolled: 0,
            action: TimelineScrollAnchorAction::PreservePosition,
        };
    }

    let is_pure_head_prepend = next_rows.len() > prev_rows.len()
        && !prev_rows.is_empty()
        && prev_rows
            .iter()
            .zip(&next_rows[next_rows.len() - prev_rows.len()..])
            .all(|(a, b)| a.event_id == b.event_id);

    if !was_scrolled_up {
        let typing_toggled = prev_has_typing_strip != next_has_typing_strip;
        let tail_changed = prev_rows.last().map(|r| r.event_id.as_str())
            != next_rows.last().map(|r| r.event_id.as_str());
        let action = if typing_toggled || tail_changed {
            TimelineScrollAnchorAction::PinToBottom
        } else {
            TimelineScrollAnchorAction::PreservePosition
        };
        return TimelineScrollAnchorUpdate {
            scrolled_up: false,
            unread_while_scrolled: 0,
            action,
        };
    }

    let added_at_tail = if !is_pure_head_prepend && next_rows.len() > prev_rows.len() {
        let same_head = prev_rows
            .first()
            .zip(next_rows.first())
            .is_some_and(|(a, b)| a.event_id == b.event_id);
        if same_head {
            next_rows[prev_rows.len()..]
                .iter()
                .filter(|row| {
                    own_user_id.is_none_or(|me| row.sender != me)
                        && !matches!(row.delivery, DeliveryState::Sending { .. })
                        && !prev_rows.iter().any(|p| p.event_id == row.event_id)
                })
                .count()
        } else {
            0
        }
    } else {
        0
    };

    TimelineScrollAnchorUpdate {
        scrolled_up: true,
        unread_while_scrolled: prev_unread_while_scrolled.saturating_add(added_at_tail),
        action: TimelineScrollAnchorAction::PreservePosition,
    }
}

/// Pure decision for whether a `ListScrollEvent` should dispatch backward pagination.
///
/// Re-arms automatically whenever `loading_back` returns to `false` while `has_more_back == true`,
/// and covers both overflowing lists scrolled near index `0` (`visible_range.start <= 2`) and
/// short timelines that fit completely inside the viewport (`!is_scrolled`, `0..total_count`).
pub fn should_trigger_scroll_top_paginate(
    has_more_back: bool,
    loading_back: bool,
    is_scrolled: bool,
    visible_range: &Range<usize>,
    total_count: usize,
) -> bool {
    if !has_more_back || loading_back {
        return false;
    }
    if is_scrolled {
        return visible_range.start <= SCROLL_TOP_PAGINATE_THRESHOLD;
    }
    total_count > 0 && visible_range.start == 0 && visible_range.end >= total_count
}

/// Pure decision for whether viewing a joined room with a short initial timeline (fewer items
/// than viewport height, no scrollbar overflow yet) should dispatch a one-shot initial backfill.
pub fn should_auto_backfill_short_timeline(
    room_id: &str,
    is_invited: bool,
    has_more_back: bool,
    loading_back: bool,
    rendered_item_count: usize,
    already_auto_backfilled: bool,
) -> bool {
    !room_id.trim().is_empty()
        && !is_invited
        && has_more_back
        && !loading_back
        && !already_auto_backfilled
        && rendered_item_count < SHORT_TIMELINE_AUTO_BACKFILL_THRESHOLD
}

/// Visual & interactive state for the top-of-timeline manual backward pagination fallback control.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoadOlderControlState {
    /// Hidden (no active room, unjoined invite, or terminal start-of-room reached).
    Hidden,
    /// Ready to manually trigger backward pagination (`[LOAD OLDER MESSAGES]`).
    Ready,
    /// Backward pagination request currently in flight (`LOADING OLDER MESSAGES...`).
    Loading,
}

impl LoadOlderControlState {
    pub fn from_room_state(
        active_room_id: &str,
        is_invited: bool,
        has_more_back: bool,
        loading_back: bool,
    ) -> Self {
        if active_room_id.trim().is_empty() || is_invited {
            return Self::Hidden;
        }
        if loading_back {
            Self::Loading
        } else if has_more_back {
            Self::Ready
        } else {
            Self::Hidden
        }
    }

    pub const fn label(self) -> Option<&'static str> {
        match self {
            Self::Hidden => None,
            Self::Ready => Some("[LOAD OLDER MESSAGES]"),
            Self::Loading => Some("LOADING OLDER MESSAGES..."),
        }
    }

    pub const fn is_clickable(self) -> bool {
        matches!(self, Self::Ready)
    }
}

/// Resolves the `ListState` item index of `target_event_id` in the rendered timeline slice.
pub fn resolve_timeline_jump_target_index(
    items: &[&TimelineEventItem],
    target_event_id: &str,
) -> Option<usize> {
    let target = target_event_id.trim();
    if target.is_empty() {
        return None;
    }
    items.iter().position(|item| item.event_id == target)
}

/// Resolves the `ListState` item index of the first unread message carrying the `"NEW MESSAGES"`
/// divider (the row immediately following `unread_divider_after_event_id`).
///
/// Because date dividers and `"NEW MESSAGES"` dividers render inside message rows rather than as
/// separate list entries, this index stays exact across pagination prepends, consecutive message
/// arrivals, date divider insertions, and typing strip toggles.
pub fn resolve_unread_divider_target_index(
    items: &[&TimelineEventItem],
    unread_divider_after_event_id: Option<&str>,
) -> Option<usize> {
    items.iter().enumerate().find_map(|(ix, _)| {
        let prev_id = ix
            .checked_sub(1)
            .and_then(|p| items.get(p))
            .map(|p| p.event_id.as_str());
        should_show_unread_divider_before(prev_id, unread_divider_after_event_id).then_some(ix)
    })
}

/// Infers a MIME string from a local file path, defaulting to `application/octet-stream`.
pub fn infer_mime_type(path: &Path) -> String {
    mime_guess::from_path(path)
        .first()
        .map(|m| m.essence_str().to_owned())
        .unwrap_or_else(|| "application/octet-stream".to_owned())
}

/// Formats byte counts cleanly for monochrome attachment metadata labels.
pub fn format_byte_size(bytes: u64) -> String {
    if bytes < 1024 {
        format!("{bytes} B")
    } else if bytes < 1024 * 1024 {
        format!("{:.1} KB", bytes as f64 / 1024.0)
    } else if bytes < 1024 * 1024 * 1024 {
        format!("{:.1} MB", bytes as f64 / (1024.0 * 1024.0))
    } else {
        format!("{:.2} GB", bytes as f64 / (1024.0 * 1024.0 * 1024.0))
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use ratrix_core::{
        AttachmentMeta, DeliveryState, ReplyPreview, TimelineEventItem, TimelinePayload, TypingUser,
    };

    use super::{
        civil_from_days, classify_row_grouping, compute_row_date_dividers_with_offset,
        compute_row_groupings, compute_row_groupings_with_dividers,
        compute_row_groupings_with_dividers_and_unread, compute_timeline_sync_ops,
        derive_monogram_initials, format_byte_size, format_read_receipts_summary, infer_mime_type,
        short_hhmm, should_show_unread_divider_before, TimelineRowFingerprint, TimelineRowGrouping,
        TimelineSyncOp, MESSAGE_GROUP_WINDOW_MS,
    };

    fn item_at(id: &str, sender: &str, ts: u64, body: &str) -> TimelineEventItem {
        TimelineEventItem {
            event_id: id.to_owned(),
            room_id: "!r".to_owned(),
            sender: sender.to_owned(),
            sender_display_name: None,
            timestamp_ms: ts,
            formatted_time: "00:00:01".to_owned(),
            payload: TimelinePayload::Text {
                body: body.to_owned(),
                inline_emotes: std::collections::BTreeMap::new(),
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

    fn fp(id: &str, body: &str) -> TimelineRowFingerprint {
        TimelineRowFingerprint::from_item(&item_at(id, "@a:x", 1, body))
    }

    #[test]
    fn room_switch_resets_and_backward_pagination_prepends_without_reset() {
        let prev = vec![fp("$e2", "two"), fp("$e3", "three")];
        let next = vec![fp("$e1", "one"), fp("$e2", "two"), fp("$e3", "three")];

        let reset_ops = compute_timeline_sync_ops("!r1", "!r2", &prev, &next);
        assert_eq!(reset_ops, vec![TimelineSyncOp::Reset(3)]);

        let prepend_ops = compute_timeline_sync_ops("!r1", "!r1", &prev, &next);
        assert_eq!(
            prepend_ops,
            vec![TimelineSyncOp::Splice {
                range: 0..0,
                new_count: 1
            }]
        );
    }

    #[test]
    fn live_append_and_in_place_mutation_emit_targeted_splices() {
        let prev = vec![fp("$e1", "one"), fp("$e2", "two")];
        let mut next = vec![fp("$e1", "one"), fp("$e2", "two"), fp("$e3", "three")];
        next[0].delivery = DeliveryState::Sending {
            client_txn_id: "t".into(),
        };

        let ops = compute_timeline_sync_ops("!r1", "!r1", &prev, &next);
        assert_eq!(
            ops,
            vec![
                TimelineSyncOp::Splice {
                    range: 0..1,
                    new_count: 1
                },
                TimelineSyncOp::Splice {
                    range: 2..2,
                    new_count: 1
                },
            ]
        );
    }

    #[test]
    fn mime_and_byte_size_formatting() {
        assert_eq!(infer_mime_type(Path::new("photo.png")), "image/png");
        assert_eq!(
            infer_mime_type(Path::new("blob.unknown_ratrix_ext")),
            "application/octet-stream"
        );
        assert_eq!(format_byte_size(512), "512 B");
        assert_eq!(format_byte_size(2048), "2.0 KB");
        assert_eq!(format_byte_size(3 * 1024 * 1024), "3.0 MB");
    }

    #[test]
    fn message_grouping_respects_5_minute_window_replies_redactions_and_thread_root() {
        assert_eq!(short_hhmm("14:32:09"), "14:32");
        assert_eq!(short_hhmm("09:05"), "09:05");

        let e0 = item_at("$e0", "@alice:org", 1_000, "hello");
        let e1 = item_at(
            "$e1",
            "@alice:org",
            1_000 + MESSAGE_GROUP_WINDOW_MS,
            "within 5m",
        );
        let t2 = 1_000 + 2 * MESSAGE_GROUP_WINDOW_MS + 1_000;
        let e2 = item_at("$e2", "@alice:org", t2, "after 5m");
        let mut e3 = item_at("$e3", "@alice:org", t2 + 1_000, "reply");
        e3.in_reply_to = Some(ReplyPreview {
            target_event_id: "$e0".into(),
            sender: Some("@alice:org".into()),
            sender_display_name: None,
            snippet: "hello".into(),
        });
        let e4 = item_at("$e4", "@bob:org", t2 + 2_000, "bob");
        let mut e5 = item_at("$e5", "@bob:org", t2 + 3_000, "redacted");
        e5.payload = TimelinePayload::Redacted;
        let e6 = item_at("$e6", "@bob:org", t2 + 4_000, "after redact");

        let refs = [&e0, &e1, &e2, &e3, &e4, &e5, &e6];
        let groupings = compute_row_groupings(&refs, false);
        assert_eq!(
            groupings,
            vec![
                TimelineRowGrouping::FirstRow,
                TimelineRowGrouping::Continuation,
                TimelineRowGrouping::GroupStart,
                TimelineRowGrouping::GroupStart,
                TimelineRowGrouping::GroupStart,
                TimelineRowGrouping::GroupStart,
                TimelineRowGrouping::GroupStart,
            ]
        );

        // Thread drawer separates index 1 from thread root (index 0) even if same sender & within 5m.
        let thread_groupings = compute_row_groupings(&[&e0, &e1], true);
        assert_eq!(
            thread_groupings,
            vec![
                TimelineRowGrouping::FirstRow,
                TimelineRowGrouping::GroupStart
            ]
        );
    }

    #[test]
    fn grouping_transitions_emit_targeted_splices_on_prepend_and_redaction() {
        let e0 = item_at("$e0", "@alice:org", 1_000, "earlier");
        let e1 = item_at("$e1", "@alice:org", 2_000, "was first");
        let e2 = item_at("$e2", "@alice:org", 3_000, "continuation");

        let prev_refs = [&e1, &e2];
        let prev_groupings = compute_row_groupings(&prev_refs, false);
        let prev: Vec<TimelineRowFingerprint> = prev_refs
            .iter()
            .zip(prev_groupings)
            .map(|(it, g)| TimelineRowFingerprint::from_item(it).with_grouping(g))
            .collect();

        // Prepending e0 turns old e1 from FirstRow -> Continuation.
        let next_refs = [&e0, &e1, &e2];
        let next_groupings = compute_row_groupings(&next_refs, false);
        let next: Vec<TimelineRowFingerprint> = next_refs
            .iter()
            .zip(next_groupings)
            .map(|(it, g)| TimelineRowFingerprint::from_item(it).with_grouping(g))
            .collect();

        let ops = compute_timeline_sync_ops("!r", "!r", &prev, &next);
        assert_eq!(
            ops,
            vec![
                TimelineSyncOp::Splice {
                    range: 0..0,
                    new_count: 1
                },
                TimelineSyncOp::Splice {
                    range: 1..2,
                    new_count: 1
                },
            ]
        );

        // Redacting e0 promotes e1 from Continuation -> GroupStart.
        let mut e0_redacted = e0.clone();
        e0_redacted.payload = TimelinePayload::Redacted;
        let after_redact_refs = [&e0_redacted, &e1, &e2];
        let after_redact_groupings = compute_row_groupings(&after_redact_refs, false);
        let after_redact: Vec<TimelineRowFingerprint> = after_redact_refs
            .iter()
            .zip(after_redact_groupings)
            .map(|(it, g)| TimelineRowFingerprint::from_item(it).with_grouping(g))
            .collect();

        let redact_ops = compute_timeline_sync_ops("!r", "!r", &next, &after_redact);
        assert_eq!(
            redact_ops,
            vec![
                TimelineSyncOp::Splice {
                    range: 0..1,
                    new_count: 1
                },
                TimelineSyncOp::Splice {
                    range: 1..2,
                    new_count: 1
                },
            ]
        );
        assert_eq!(
            classify_row_grouping(1, Some(&e0_redacted), &e1, false),
            TimelineRowGrouping::GroupStart
        );
    }

    #[test]
    fn monogram_initials_and_gregorian_civil_dates() {
        assert_eq!(derive_monogram_initials("Sam"), "SA");
        assert_eq!(derive_monogram_initials("Alice"), "AL");
        assert_eq!(derive_monogram_initials("Alice Bob"), "AB");
        assert_eq!(derive_monogram_initials("@sam_demo:example.org"), "SD");
        assert_eq!(derive_monogram_initials("alice_demo"), "AD");
        assert_eq!(derive_monogram_initials(""), "?");

        assert_eq!(civil_from_days(0), (1970, 1, 1));
        assert_eq!(civil_from_days(19_782), (2024, 2, 29)); // leap day
        assert_eq!(civil_from_days(20_454), (2026, 1, 1));
    }

    #[test]
    fn date_divider_transitions_fold_into_fingerprints_and_break_grouping() {
        const DAY_MS: u64 = 86_400_000;
        // Reference "Today": 2026-03-15 12:00:00 UTC (days since epoch: 20527)
        let today_noon_ms: u64 = 20_527 * DAY_MS + 12 * 3_600_000;
        let older_day_ms: u64 = 20_520 * DAY_MS + 10 * 3_600_000; // Mar 08, 2026
        let yesterday_late_ms: u64 = 20_526 * DAY_MS + (23 * 3_600 + 59 * 60) * 1_000; // 23:59 yesterday
        let today_early_ms: u64 = 20_527 * DAY_MS + 60_000; // 00:01 today (only 2 min after yesterday!)
        let today_second_ms: u64 = 20_527 * DAY_MS + 120_000; // 00:02 today

        let e_old = item_at("$old", "@alice:org", older_day_ms, "older");
        let e_yest = item_at("$yest", "@alice:org", yesterday_late_ms, "23:59");
        let e_today1 = item_at("$t1", "@alice:org", today_early_ms, "00:01");
        let e_today2 = item_at("$t2", "@alice:org", today_second_ms, "00:02");
        let e_pending = item_at("$pend", "@alice:org", 0, "optimistic");

        let refs = [&e_old, &e_yest, &e_today1, &e_today2, &e_pending];
        let dividers = compute_row_date_dividers_with_offset(&refs, 0, today_noon_ms);
        assert_eq!(
            dividers,
            vec![
                Some("Mar 08, 2026".to_owned()),
                Some("Yesterday".to_owned()),
                Some("Today".to_owned()),
                None,
                None,
            ]
        );

        // Even though $t1 is only 2 minutes after $yest by the same sender, crossing midnight
        // emits a date divider and breaks Continuation into GroupStart.
        let groupings = compute_row_groupings_with_dividers(&refs, &dividers, false);
        assert_eq!(
            groupings,
            vec![
                TimelineRowGrouping::FirstRow,
                TimelineRowGrouping::GroupStart,
                TimelineRowGrouping::GroupStart,
                TimelineRowGrouping::Continuation,
                TimelineRowGrouping::GroupStart,
            ]
        );

        // Prepending an earlier message from the SAME calendar day removes the date divider
        // on the previously-first row and emits a targeted splice in compute_timeline_sync_ops.
        let prev_refs = [&e_today2];
        let prev_divs = compute_row_date_dividers_with_offset(&prev_refs, 0, today_noon_ms);
        let prev_grps = compute_row_groupings_with_dividers(&prev_refs, &prev_divs, false);
        let prev_fps: Vec<TimelineRowFingerprint> = prev_refs
            .iter()
            .zip(prev_grps)
            .zip(prev_divs)
            .map(|((it, g), d)| {
                TimelineRowFingerprint::from_item(it)
                    .with_grouping(g)
                    .with_date_divider(d)
            })
            .collect();
        assert_eq!(prev_fps[0].date_divider.as_deref(), Some("Today"));

        let next_refs = [&e_today1, &e_today2];
        let next_divs = compute_row_date_dividers_with_offset(&next_refs, 0, today_noon_ms);
        let next_grps = compute_row_groupings_with_dividers(&next_refs, &next_divs, false);
        let next_fps: Vec<TimelineRowFingerprint> = next_refs
            .iter()
            .zip(next_grps)
            .zip(next_divs)
            .map(|((it, g), d)| {
                TimelineRowFingerprint::from_item(it)
                    .with_grouping(g)
                    .with_date_divider(d)
            })
            .collect();
        assert_eq!(next_fps[0].date_divider.as_deref(), Some("Today"));
        assert_eq!(next_fps[1].date_divider, None);

        let ops = compute_timeline_sync_ops("!r", "!r", &prev_fps, &next_fps);
        assert_eq!(
            ops,
            vec![
                TimelineSyncOp::Splice {
                    range: 0..0,
                    new_count: 1
                },
                TimelineSyncOp::Splice {
                    range: 1..2,
                    new_count: 1
                },
            ]
        );
    }

    #[test]
    fn read_receipts_summary_and_unread_divider_splices() {
        let u = |id: &str, name: &str| TypingUser {
            user_id: id.to_owned(),
            display_name: name.to_owned(),
        };
        assert_eq!(format_read_receipts_summary(&[]), None);
        assert_eq!(
            format_read_receipts_summary(&[u("@alice:hs", "Alice")]),
            Some("Seen by Alice".to_owned())
        );
        assert_eq!(
            format_read_receipts_summary(&[u("@alice:hs", "  "), u("@bob:hs", "Bob")]),
            Some("Seen by alice, Bob".to_owned())
        );
        assert_eq!(
            format_read_receipts_summary(&[
                u("@a:hs", "A"),
                u("@b:hs", "B"),
                u("@c:hs", "C"),
                u("@d:hs", "D"),
                u("@e:hs", "E"),
            ]),
            Some("Seen by A, B, C +2".to_owned())
        );

        assert!(!should_show_unread_divider_before(None, Some("$e1")));
        assert!(!should_show_unread_divider_before(Some("$e1"), None));
        assert!(!should_show_unread_divider_before(Some("$e1"), Some("")));
        assert!(should_show_unread_divider_before(Some("$e1"), Some("$e1")));

        let e1 = item_at("$e1", "@alice:hs", 1_000, "read");
        let e2 = item_at("$e2", "@alice:hs", 2_000, "unread");
        let refs = [&e1, &e2];
        let divs = vec![None, None];
        let grps = compute_row_groupings_with_dividers_and_unread(&refs, &divs, Some("$e1"), false);
        assert_eq!(
            grps,
            vec![
                TimelineRowGrouping::FirstRow,
                TimelineRowGrouping::GroupStart
            ]
        );

        let prev = vec![
            TimelineRowFingerprint::from_item(&e1),
            TimelineRowFingerprint::from_item(&e2)
                .with_grouping(TimelineRowGrouping::GroupStart)
                .with_read_state(true, None),
        ];
        let next = vec![
            TimelineRowFingerprint::from_item(&e1),
            TimelineRowFingerprint::from_item(&e2)
                .with_grouping(TimelineRowGrouping::Continuation)
                .with_read_state(false, Some("Seen by Bob".to_owned())),
        ];
        let ops = compute_timeline_sync_ops("!r", "!r", &prev, &next);
        assert_eq!(
            ops,
            vec![TimelineSyncOp::Splice {
                range: 1..2,
                new_count: 1
            }]
        );
    }

    #[test]
    fn fingerprint_highlight_and_pin_toggles_produce_targeted_splices() {
        let e1 = item_at("$e1", "@alice:hs", 1_000, "one");
        let e2 = item_at("$e2", "@bob:hs", 2_000, "two");

        let base = vec![
            TimelineRowFingerprint::from_item(&e1),
            TimelineRowFingerprint::from_item(&e2),
        ];
        let highlighted = vec![
            TimelineRowFingerprint::from_item(&e1),
            TimelineRowFingerprint::from_item(&e2).with_highlight_and_pin(true, false),
        ];
        assert_eq!(
            compute_timeline_sync_ops("!r", "!r", &base, &highlighted),
            vec![TimelineSyncOp::Splice {
                range: 1..2,
                new_count: 1
            }]
        );

        let pinned = vec![
            TimelineRowFingerprint::from_item(&e1).with_highlight_and_pin(false, true),
            TimelineRowFingerprint::from_item(&e2).with_highlight_and_pin(true, false),
        ];
        assert_eq!(
            compute_timeline_sync_ops("!r", "!r", &highlighted, &pinned),
            vec![TimelineSyncOp::Splice {
                range: 0..1,
                new_count: 1
            }]
        );

        let cleared = vec![
            TimelineRowFingerprint::from_item(&e1).with_highlight_and_pin(false, true),
            TimelineRowFingerprint::from_item(&e2).with_highlight_and_pin(false, false),
        ];
        assert_eq!(
            compute_timeline_sync_ops("!r", "!r", &pinned, &cleared),
            vec![TimelineSyncOp::Splice {
                range: 1..2,
                new_count: 1
            }]
        );
    }

    #[test]
    fn can_retry_decryption_for_message_filters_utd_delivered_events() {
        let mut utd = item_at("$utd1", "@alice:hs", 1_000, "");
        utd.payload = TimelinePayload::UnableToDecrypt {
            session_id: Some("sess-1".to_owned()),
        };
        assert!(super::can_retry_decryption_for_message(&utd));

        let text_item = item_at("$txt1", "@alice:hs", 1_000, "hello");
        assert!(!super::can_retry_decryption_for_message(&text_item));

        let mut media = item_at("$med1", "@alice:hs", 1_000, "");
        media.payload = TimelinePayload::Attachment(AttachmentMeta {
            filename: "file.png".to_owned(),
            mime_type: "image/png".to_owned(),
            size_bytes: Some(42),
            is_encrypted: true,
            width: None,
            height: None,
        });
        assert!(!super::can_retry_decryption_for_message(&media));

        let mut redacted = item_at("$red1", "@alice:hs", 1_000, "");
        redacted.payload = TimelinePayload::Redacted;
        assert!(!super::can_retry_decryption_for_message(&redacted));

        let mut local_echo = utd.clone();
        local_echo.event_id = "txn:abc".to_owned();
        assert!(!super::can_retry_decryption_for_message(&local_echo));

        let mut sending = utd.clone();
        sending.delivery = DeliveryState::Sending {
            client_txn_id: "txn:sending".to_owned(),
        };
        assert!(!super::can_retry_decryption_for_message(&sending));

        let mut failed = utd.clone();
        failed.delivery = DeliveryState::Failed {
            error: "err".to_owned(),
        };
        assert!(!super::can_retry_decryption_for_message(&failed));

        let mut bare_dollar = utd.clone();
        bare_dollar.event_id = "$".to_owned();
        assert!(!super::can_retry_decryption_for_message(&bare_dollar));

        let mut empty_room = utd;
        empty_room.room_id = "  ".to_owned();
        assert!(!super::can_retry_decryption_for_message(&empty_room));
    }

    #[test]
    fn reconcile_timeline_scroll_anchor_preserves_bottom_and_scrolled_up_positions() {
        let e1 = item_at("$e1", "@alice:hs", 1_000, "one");
        let e2 = item_at("$e2", "@bob:hs", 2_000, "two");
        let e3 = item_at("$e3", "@bob:hs", 3_000, "three");
        let e0 = item_at("$e0", "@alice:hs", 500, "older");

        let fp0 = TimelineRowFingerprint::from_item(&e0);
        let fp1 = TimelineRowFingerprint::from_item(&e1);
        let fp2 = TimelineRowFingerprint::from_item(&e2);
        let fp3 = TimelineRowFingerprint::from_item(&e3);

        // Bottom-anchored + typing strip appearing or disappearing -> PinToBottom
        let typing_on = super::reconcile_timeline_scroll_anchor(
            false,
            false,
            0,
            &[fp1.clone(), fp2.clone()],
            &[fp1.clone(), fp2.clone()],
            false,
            true,
            Some("@me:hs"),
        );
        assert_eq!(
            typing_on,
            super::TimelineScrollAnchorUpdate {
                scrolled_up: false,
                unread_while_scrolled: 0,
                action: super::TimelineScrollAnchorAction::PinToBottom,
            }
        );

        let typing_off = super::reconcile_timeline_scroll_anchor(
            false,
            false,
            0,
            &[fp1.clone(), fp2.clone()],
            &[fp1.clone(), fp2.clone()],
            true,
            false,
            Some("@me:hs"),
        );
        assert_eq!(
            typing_off.action,
            super::TimelineScrollAnchorAction::PinToBottom
        );

        // Bottom-anchored + new tail message -> PinToBottom
        let tail_append_bottom = super::reconcile_timeline_scroll_anchor(
            false,
            false,
            0,
            &[fp1.clone(), fp2.clone()],
            &[fp1.clone(), fp2.clone(), fp3.clone()],
            false,
            false,
            Some("@me:hs"),
        );
        assert_eq!(
            tail_append_bottom.action,
            super::TimelineScrollAnchorAction::PinToBottom
        );

        // Scrolled up + typing toggle -> PreservePosition, unread unchanged
        let scrolled_typing = super::reconcile_timeline_scroll_anchor(
            false,
            true,
            2,
            &[fp1.clone(), fp2.clone()],
            &[fp1.clone(), fp2.clone()],
            false,
            true,
            Some("@me:hs"),
        );
        assert_eq!(
            scrolled_typing,
            super::TimelineScrollAnchorUpdate {
                scrolled_up: true,
                unread_while_scrolled: 2,
                action: super::TimelineScrollAnchorAction::PreservePosition,
            }
        );

        // Scrolled up + tail append -> PreservePosition, unread incremented
        let scrolled_tail = super::reconcile_timeline_scroll_anchor(
            false,
            true,
            2,
            &[fp1.clone(), fp2.clone()],
            &[fp1.clone(), fp2.clone(), fp3.clone()],
            false,
            false,
            Some("@me:hs"),
        );
        assert_eq!(
            scrolled_tail,
            super::TimelineScrollAnchorUpdate {
                scrolled_up: true,
                unread_while_scrolled: 3,
                action: super::TimelineScrollAnchorAction::PreservePosition,
            }
        );

        // Scrolled up + backward pagination head prepend -> PreservePosition, unread unchanged
        let scrolled_prepend = super::reconcile_timeline_scroll_anchor(
            false,
            true,
            3,
            &[fp1.clone(), fp2.clone()],
            &[fp0, fp1.clone(), fp2.clone()],
            false,
            false,
            Some("@me:hs"),
        );
        assert_eq!(
            scrolled_prepend,
            super::TimelineScrollAnchorUpdate {
                scrolled_up: true,
                unread_while_scrolled: 3,
                action: super::TimelineScrollAnchorAction::PreservePosition,
            }
        );

        // Room switch resets scroll state and pins to bottom
        let room_switch = super::reconcile_timeline_scroll_anchor(
            true,
            true,
            5,
            std::slice::from_ref(&fp1),
            &[fp2, fp3],
            true,
            false,
            Some("@me:hs"),
        );
        assert_eq!(
            room_switch,
            super::TimelineScrollAnchorUpdate {
                scrolled_up: false,
                unread_while_scrolled: 0,
                action: super::TimelineScrollAnchorAction::PinToBottom,
            }
        );
    }

    #[test]
    fn unread_and_search_target_index_resolution_survives_divider_and_typing_transitions() {
        let e0 = item_at("$e0", "@alice:hs", 500, "older");
        let e1 = item_at("$e1", "@alice:hs", 1_000, "read");
        let e2 = item_at("$e2", "@alice:hs", 86_500_000, "unread-first-next-day");
        let e3 = item_at("$e3", "@bob:hs", 86_505_000, "unread-second");

        // Initial slice: [$e1, $e2, $e3] with unread divider after $e1 (index 1 = $e2)
        let initial = [&e1, &e2, &e3];
        assert_eq!(
            super::resolve_unread_divider_target_index(&initial, Some("$e1")),
            Some(1)
        );
        assert_eq!(
            super::resolve_timeline_jump_target_index(&initial, "$e2"),
            Some(1)
        );

        // Backward pagination prepends $e0 -> indices shift cleanly to 2
        let after_prepend = [&e0, &e1, &e2, &e3];
        assert_eq!(
            super::resolve_unread_divider_target_index(&after_prepend, Some("$e1")),
            Some(2)
        );
        assert_eq!(
            super::resolve_timeline_jump_target_index(&after_prepend, "$e2"),
            Some(2)
        );

        // Missing or tail-most anchor returns None
        assert_eq!(
            super::resolve_unread_divider_target_index(&after_prepend, Some("$e3")),
            None
        );
        assert_eq!(
            super::resolve_unread_divider_target_index(&after_prepend, None),
            None
        );
        assert_eq!(
            super::resolve_timeline_jump_target_index(&after_prepend, "  "),
            None
        );
    }

    #[test]
    fn scrolled_up_unread_pill_ignores_own_messages_optimistic_and_echo_duplicates() {
        use std::collections::BTreeMap;
        let mk = |eid: &str, sender: &str, delivery: DeliveryState| {
            TimelineRowFingerprint::from_item(&TimelineEventItem {
                event_id: eid.to_owned(),
                room_id: "!r:hs".to_owned(),
                sender: sender.to_owned(),
                sender_display_name: None,
                timestamp_ms: 1000,
                formatted_time: "00:00:01".to_owned(),
                payload: TimelinePayload::Text {
                    body: "msg".to_owned(),
                    inline_emotes: BTreeMap::new(),
                },
                in_reply_to: None,
                thread_root_id: None,
                thread_summary: None,
                reactions: Vec::new(),
                is_encrypted: false,
                delivery,
                is_edited: false,
                latest_edit_ts_ms: None,
            })
        };

        let fp1 = mk("$e1", "@bob:hs", DeliveryState::Sent);
        let fp_own_sending = mk(
            "txn-1",
            "@me:hs",
            DeliveryState::Sending {
                client_txn_id: "txn-1".to_owned(),
            },
        );
        let fp_own_echo = mk("$e2", "@me:hs", DeliveryState::Sent);
        let fp_remote = mk("$e3", "@bob:hs", DeliveryState::Sent);

        // Own optimistic + own echo while scrolled up -> unread_while_scrolled stays 0
        let res_own = super::reconcile_timeline_scroll_anchor(
            false,
            true,
            0,
            std::slice::from_ref(&fp1),
            &[fp1.clone(), fp_own_sending, fp_own_echo.clone()],
            false,
            false,
            Some("@me:hs"),
        );
        assert_eq!(res_own.unread_while_scrolled, 0);

        // Remote message increments unread_while_scrolled to 1
        let res_remote = super::reconcile_timeline_scroll_anchor(
            false,
            true,
            0,
            &[fp1.clone(), fp_own_echo.clone()],
            &[fp1, fp_own_echo, fp_remote],
            false,
            false,
            Some("@me:hs"),
        );
        assert_eq!(res_remote.unread_while_scrolled, 1);
    }

    #[test]
    fn scroll_anchor_preserves_visual_position_across_multi_page_backward_prepends() {
        // Initial loaded slice: [$e5, $e6]
        let page0 = vec![fp("$e5", "five"), fp("$e6", "six")];
        // Prepend page 1: [$e3, $e4, $e5, $e6] while user is scrolled up reading history
        let page1 = vec![
            fp("$e3", "three"),
            fp("$e4", "four"),
            fp("$e5", "five"),
            fp("$e6", "six"),
        ];
        let ops1 = compute_timeline_sync_ops("!dm:matrix.org", "!dm:matrix.org", &page0, &page1);
        assert_eq!(
            ops1,
            vec![TimelineSyncOp::Splice {
                range: 0..0,
                new_count: 2
            }]
        );
        let anchor1 = super::reconcile_timeline_scroll_anchor(
            false,
            true,
            3,
            &page0,
            &page1,
            false,
            false,
            Some("@me:matrix.org"),
        );
        assert_eq!(
            anchor1.action,
            super::TimelineScrollAnchorAction::PreservePosition
        );
        assert!(anchor1.scrolled_up);
        assert_eq!(anchor1.unread_while_scrolled, 3);

        // Prepend page 2 while on a short initial timeline (was_scrolled_up == false):
        // tail did not change -> PreservePosition without jumping.
        let page2 = vec![
            fp("$e1", "one"),
            fp("$e2", "two"),
            fp("$e3", "three"),
            fp("$e4", "four"),
            fp("$e5", "five"),
            fp("$e6", "six"),
        ];
        let anchor2 = super::reconcile_timeline_scroll_anchor(
            false,
            false,
            0,
            &page1,
            &page2,
            false,
            false,
            Some("@me:matrix.org"),
        );
        assert_eq!(
            anchor2.action,
            super::TimelineScrollAnchorAction::PreservePosition
        );
        assert!(!anchor2.scrolled_up);
        assert_eq!(anchor2.unread_while_scrolled, 0);
    }

    #[test]
    fn scroll_top_trigger_short_timeline_auto_backfill_and_load_older_button_gating() {
        use super::{
            should_auto_backfill_short_timeline, should_trigger_scroll_top_paginate,
            LoadOlderControlState, SCROLL_TOP_PAGINATE_THRESHOLD,
            SHORT_TIMELINE_AUTO_BACKFILL_THRESHOLD,
        };

        // 1. Overflowing timeline scrolled near top (index <= 2) triggers and re-arms after loading_back resets.
        assert!(should_trigger_scroll_top_paginate(
            true,
            false,
            true,
            &(0..15),
            100
        ));
        assert!(should_trigger_scroll_top_paginate(
            true,
            false,
            true,
            &(SCROLL_TOP_PAGINATE_THRESHOLD..18),
            100
        ));
        assert!(!should_trigger_scroll_top_paginate(
            true,
            true, // in-flight blocks duplicate dispatch
            true,
            &(0..15),
            100
        ));
        assert!(!should_trigger_scroll_top_paginate(
            false, // start-of-room reached
            false,
            true,
            &(0..15),
            100
        ));
        // At bottom of overflowing timeline (`!is_scrolled`, `visible_range.start > 0`): must NOT trigger.
        assert!(!should_trigger_scroll_top_paginate(
            true,
            false,
            false,
            &(80..100),
            100
        ));

        // 2. Short initial timeline (no scrollbar overflow yet, `!is_scrolled`, entire range `0..5` visible)
        //    STILL dispatches pagination on scroll interaction.
        assert!(should_trigger_scroll_top_paginate(
            true,
            false,
            false,
            &(0..5),
            5
        ));

        // 3. One-shot short-timeline auto-backfill on room open.
        assert!(should_auto_backfill_short_timeline(
            "!dm:matrix.org",
            false,
            true,
            false,
            5,
            false
        ));
        assert!(!should_auto_backfill_short_timeline(
            "!dm:matrix.org",
            false,
            true,
            false,
            5,
            true // already backfilled once
        ));
        assert!(!should_auto_backfill_short_timeline(
            "!dm:matrix.org",
            true, // invited room
            true,
            false,
            0,
            false
        ));
        assert!(!should_auto_backfill_short_timeline(
            "!dm:matrix.org",
            false,
            true,
            false,
            SHORT_TIMELINE_AUTO_BACKFILL_THRESHOLD,
            false
        ));

        // 4. `[LOAD OLDER MESSAGES]` button / `LOADING OLDER MESSAGES...` indicator gating.
        let ready = LoadOlderControlState::from_room_state("!dm:matrix.org", false, true, false);
        assert_eq!(ready, LoadOlderControlState::Ready);
        assert_eq!(ready.label(), Some("[LOAD OLDER MESSAGES]"));
        assert!(ready.is_clickable());

        let loading = LoadOlderControlState::from_room_state("!dm:matrix.org", false, true, true);
        assert_eq!(loading, LoadOlderControlState::Loading);
        assert_eq!(loading.label(), Some("LOADING OLDER MESSAGES..."));
        assert!(!loading.is_clickable());

        let exhausted =
            LoadOlderControlState::from_room_state("!dm:matrix.org", false, false, false);
        assert_eq!(exhausted, LoadOlderControlState::Hidden);
        assert_eq!(exhausted.label(), None);
        assert!(!exhausted.is_clickable());

        assert_eq!(
            LoadOlderControlState::from_room_state("!dm:matrix.org", true, true, false),
            LoadOlderControlState::Hidden
        );
        assert_eq!(
            LoadOlderControlState::from_room_state("", false, true, false),
            LoadOlderControlState::Hidden
        );
    }
}
