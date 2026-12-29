//! Pure, deterministic backward pagination cursor management, token fallback resolution,
//! and bounded empty-page skipping for Matrix room history backfill.
//!
//! Designed with zero `matrix-sdk` dependencies so pagination invariants can be verified
//! offline with deterministic unit tests and compiled under `--no-default-features`.

use std::{
    collections::{HashMap, HashSet, VecDeque},
    future::Future,
};

use crate::domain::{DeliveryState, TimelineEventItem, TimelinePayload};

/// Maximum consecutive `/messages` pages containing zero newly visible timeline items
/// (e.g. bursts of state, reaction, edit, redaction, or `m.call.member` events) that a
/// single backward pagination request will traverse before yielding back to the UI.
pub const MAX_CONSECUTIVE_EMPTY_BACKFILL_PAGES: usize = 5;

/// Upper bound on per-room pagination cursors retained in runtime memory.
pub const MAX_ROOM_BACK_PAGINATION_CURSORS: usize = 512;

/// Oldest real server-assigned event currently held in `AppState` for a room timeline.
///
/// Used both to anchor `/context` token resolution when Sliding Sync omits or overwrites
/// `prev_batch`, and to detect when `AppState` trimmed or evicted a room timeline so a
/// stale cursor from an earlier browsing session cannot skip over a gap.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct BackfillAnchor {
    pub oldest_event_id: Option<String>,
    pub oldest_timestamp_ms: Option<u64>,
}

/// Returns `true` when `event_id` looks like a real homeserver event ID usable with
/// `/rooms/{roomId}/context/{eventId}`, `/event/{eventId}`, or `/receipt` rather than a
/// local optimistic ID or a synthetic `:pin` / `:call` timeline ID.
pub fn is_server_context_event_id(event_id: &str) -> bool {
    let trimmed = event_id.trim();
    trimmed.starts_with('$')
        && trimmed.len() > 1
        && !trimmed.contains(":pin:")
        && !trimmed.ends_with(":pin")
        && !trimmed.ends_with(":call")
        && !trimmed.contains(":call:")
}

/// Extracts the oldest real server event anchor from a room's chronological timeline slice.
pub fn extract_backfill_anchor(items: &[TimelineEventItem]) -> BackfillAnchor {
    for item in items {
        if !matches!(item.delivery, DeliveryState::Sent) {
            continue;
        }
        if !matches!(
            item.payload,
            TimelinePayload::SystemPinNotice { .. } | TimelinePayload::SystemCallNotice { .. }
        ) && is_server_context_event_id(&item.event_id)
        {
            return BackfillAnchor {
                oldest_event_id: Some(item.event_id.clone()),
                oldest_timestamp_ms: Some(item.timestamp_ms),
            };
        }
        if let TimelinePayload::SystemCallNotice {
            notification_event_id: Some(ref notif_id),
            ..
        } = item.payload
        {
            if is_server_context_event_id(notif_id) {
                return BackfillAnchor {
                    oldest_event_id: Some(notif_id.clone()),
                    oldest_timestamp_ms: Some(item.timestamp_ms),
                };
            }
        }
    }
    BackfillAnchor::default()
}

/// Per-room backward pagination cursor state persisted across consecutive `PaginateBack` calls.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoomBackPaginationCursor {
    /// Next `from` token to pass to `GET /rooms/{roomId}/messages?dir=b`.
    pub next_from_token: Option<String>,
    /// Oldest server event ID in `AppState` when `next_from_token` was captured.
    pub anchored_oldest_event_id: Option<String>,
    /// `true` once the homeserver definitively confirmed terminal start-of-room.
    pub exhausted: bool,
}

/// Bounded FIFO map of per-room backward pagination cursors (`<= MAX_ROOM_BACK_PAGINATION_CURSORS`).
#[derive(Debug, Default)]
pub struct BoundedBackPaginationCursors {
    entries: HashMap<String, RoomBackPaginationCursor>,
    order: VecDeque<String>,
}

impl BoundedBackPaginationCursors {
    pub fn get(&self, room_id: &str) -> Option<&RoomBackPaginationCursor> {
        self.entries.get(room_id)
    }

    pub fn insert(&mut self, room_id: String, cursor: RoomBackPaginationCursor) {
        if !self.entries.contains_key(&room_id) {
            while self.order.len() >= MAX_ROOM_BACK_PAGINATION_CURSORS {
                if let Some(evicted) = self.order.pop_front() {
                    self.entries.remove(&evicted);
                }
            }
            self.order.push_back(room_id.clone());
        }
        self.entries.insert(room_id, cursor);
    }

    pub fn remove(&mut self, room_id: &str) {
        if self.entries.remove(room_id).is_some() {
            self.order.retain(|id| id != room_id);
        }
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

/// Source selected for the initial `from` token of a backward pagination request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BackfillStartPlan {
    /// Room cursor already confirmed terminal start-of-room for the current timeline anchor.
    AlreadyExhausted,
    /// Resume directly from the stored cursor token of the previous page (exact anchor).
    CachedCursor(String),
    /// Resolve a fresh token via `/context` -> `room.last_prev_batch()` -> unanchored `None`.
    ResolveFreshAnchor,
}

/// Decides whether a cached per-room cursor can be reused directly for `anchor`, or whether
/// we must resolve a fresh starting token (e.g., first pagination, room evicted/trimmed).
pub fn plan_backfill_start(
    cached: Option<&RoomBackPaginationCursor>,
    anchor: &BackfillAnchor,
) -> BackfillStartPlan {
    let Some(cursor) = cached else {
        return BackfillStartPlan::ResolveFreshAnchor;
    };
    if cursor.anchored_oldest_event_id != anchor.oldest_event_id {
        return BackfillStartPlan::ResolveFreshAnchor;
    }
    if cursor.exhausted {
        return BackfillStartPlan::AlreadyExhausted;
    }
    match cursor
        .next_from_token
        .as_deref()
        .map(str::trim)
        .filter(|t| !t.is_empty())
    {
        Some(tok) => BackfillStartPlan::CachedCursor(tok.to_owned()),
        None => BackfillStartPlan::ResolveFreshAnchor,
    }
}

/// Resolved starting token for `/messages?dir=b` and whether it is strictly anchored before
/// `anchor.oldest_event_id` (so every returned event is guaranteed older than the current head).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedBackfillToken {
    pub from_token: Option<String>,
    pub strictly_before_anchor: bool,
}

/// Chooses the best available starting token when no valid cached cursor exists:
/// 1. When `anchor.oldest_event_id` is `Some(_)`:
///    - Prefer `/context` `prev_batch_token` (strictly anchored before `oldest_event_id`).
///    - Otherwise fall back to `room.last_prev_batch()` (not guaranteed strictly before anchor
///      if Sliding Sync updated `last_prev_batch` on later incremental syncs).
///    - Otherwise fall back to `None` (end of room timeline; overlap filtering skips already-seen tail).
/// 2. When `anchor.oldest_event_id` is `None` (empty timeline / evicted reload):
///    - Start from `None` (end of room timeline) so the newest events are never skipped.
pub fn resolve_fallback_backfill_token(
    anchor: &BackfillAnchor,
    context_prev_batch: Option<String>,
    room_last_prev_batch: Option<String>,
) -> ResolvedBackfillToken {
    let clean = |opt: Option<String>| -> Option<String> {
        opt.map(|s| s.trim().to_owned()).filter(|s| !s.is_empty())
    };
    if anchor.oldest_event_id.is_some() {
        if let Some(tok) = clean(context_prev_batch) {
            return ResolvedBackfillToken {
                from_token: Some(tok),
                strictly_before_anchor: true,
            };
        }
        if let Some(tok) = clean(room_last_prev_batch) {
            return ResolvedBackfillToken {
                from_token: Some(tok),
                strictly_before_anchor: false,
            };
        }
    }
    ResolvedBackfillToken {
        from_token: None,
        strictly_before_anchor: false,
    }
}

/// Single page returned by `GET /rooms/{roomId}/messages?dir=b`.
#[derive(Debug, Clone)]
pub struct RawBackfillPage<T> {
    /// Total raw Matrix events in `resp.chunk` (including state, reactions, edits, `m.call.member`).
    pub raw_chunk_len: usize,
    /// Visible rendered timeline items extracted from `resp.chunk` in chronological order (oldest -> newest).
    pub visible_items: Vec<T>,
    /// Server-returned `end` continuation token (`None` at start of room).
    pub end_token: Option<String>,
}

/// Aggregated result of executing up to `max_empty_pages` backward `/messages` requests.
#[derive(Debug, Clone)]
pub struct BackfillLoopOutcome<T> {
    /// Visible items across the fetched page(s), ordered oldest -> newest.
    pub items: Vec<T>,
    /// Next `from` token to store for subsequent pagination (`None` if terminal start-of-room).
    pub next_from_token: Option<String>,
    /// `true` if more older history may remain on the server.
    pub has_more_back: bool,
    /// Number of `/messages` pages fetched during this call.
    pub pages_fetched: usize,
}

/// Checks whether a chronological page of items contains at least one item strictly older than
/// `anchor` when pagination had to start from a non-exact fallback (`last_prev_batch` or `None`).
pub fn page_has_items_older_than_anchor(
    visible_items: &[TimelineEventItem],
    anchor: &BackfillAnchor,
) -> bool {
    if visible_items.is_empty() {
        return false;
    }
    let Some(oldest_id) = anchor.oldest_event_id.as_deref() else {
        return true;
    };
    if let Some(pos) = visible_items.iter().position(|it| it.event_id == oldest_id) {
        // Items at `0..pos` precede `oldest_id` chronologically.
        return pos > 0;
    }
    // `oldest_id` wasn't in this chunk (e.g. > `limit` newer messages arrived, OR this chunk
    // is already completely older than `oldest_id`). Compare against `oldest_timestamp_ms`.
    match (visible_items.first(), anchor.oldest_timestamp_ms) {
        (Some(first), Some(anchor_ts)) => first.timestamp_ms <= anchor_ts,
        _ => true,
    }
}

/// Executes backward pagination over a generic page fetcher, looping up to `max_empty_pages`
/// consecutive pages when a server returns only filtered/non-rendered events (or duplicate-only
/// fallback overlap) while an advancing `end` token is still present.
pub async fn run_backfill_page_loop<T, E, F, Fut, P>(
    initial_from: Option<String>,
    max_empty_pages: usize,
    mut page_has_progress: P,
    mut fetch_page: F,
) -> Result<BackfillLoopOutcome<T>, E>
where
    F: FnMut(Option<String>) -> Fut,
    Fut: Future<Output = Result<RawBackfillPage<T>, E>>,
    P: FnMut(&[T]) -> bool,
{
    let max_pages = max_empty_pages.max(1);
    let mut current_from = initial_from
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty());
    let mut seen_tokens: HashSet<String> = HashSet::new();
    if let Some(ref tok) = current_from {
        seen_tokens.insert(tok.clone());
    }

    let mut pages_fetched = 0usize;
    let mut collected_pages: Vec<Vec<T>> = Vec::new();
    let (next_from_token, has_more_back) = loop {
        pages_fetched += 1;
        let page = fetch_page(current_from.clone()).await?;
        let next_token = page
            .end_token
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty());

        let next_token_advances = match next_token.as_ref() {
            Some(tok) => !seen_tokens.contains(tok),
            None => false,
        };

        let made_visible_progress =
            !page.visible_items.is_empty() && page_has_progress(&page.visible_items);

        if !page.visible_items.is_empty() {
            collected_pages.push(page.visible_items);
        }

        if made_visible_progress {
            let final_next = if next_token_advances {
                next_token
            } else {
                None
            };
            break (final_next, next_token_advances);
        }

        // Terminal start-of-room: no `end` token, repeated token cycle, or empty server chunk
        // with no advancing continuation token.
        if !next_token_advances || (page.raw_chunk_len == 0 && next_token.is_none()) {
            break (None, false);
        }

        let Some(tok) = next_token else {
            break (None, false);
        };
        seen_tokens.insert(tok.clone());
        current_from = Some(tok);

        if pages_fetched >= max_pages {
            // Reached the bounded empty-page cap while a valid advancing continuation token
            // remains: keep `has_more_back = true` and persist `current_from` so the next
            // pagination request continues seamlessly without losing position.
            break (current_from, true);
        }
    };

    // Pages were fetched newest-page-first; reverse page order so items stay oldest -> newest.
    let mut items = Vec::new();
    for page_items in collected_pages.into_iter().rev() {
        items.extend(page_items);
    }

    Ok(BackfillLoopOutcome {
        items,
        next_from_token,
        has_more_back,
        pages_fetched,
    })
}

/// Computes the next [`RoomBackPaginationCursor`] to store after a pagination call completes.
pub fn compute_next_cursor(
    prior_anchor: &BackfillAnchor,
    returned_items: &[TimelineEventItem],
    next_from_token: Option<String>,
    has_more_back: bool,
) -> RoomBackPaginationCursor {
    let returned_anchor = extract_backfill_anchor(returned_items);
    let anchored_oldest_event_id = returned_anchor
        .oldest_event_id
        .or_else(|| prior_anchor.oldest_event_id.clone());
    RoomBackPaginationCursor {
        next_from_token: if has_more_back { next_from_token } else { None },
        anchored_oldest_event_id,
        exhausted: !has_more_back,
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;
    use crate::domain::CallNoticeKind;

    fn make_text_item(id: &str, ts: u64) -> TimelineEventItem {
        TimelineEventItem {
            event_id: id.to_owned(),
            room_id: "!dm:matrix.org".to_owned(),
            sender: "@alice:matrix.org".to_owned(),
            sender_display_name: Some("Alice".to_owned()),
            timestamp_ms: ts,
            formatted_time: "00:00:00".to_owned(),
            payload: TimelinePayload::Text {
                body: format!("msg {id}"),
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

    #[tokio::test]
    async fn filtered_empty_messages_pages_loop_to_next_page_without_clearing_has_more_back() {
        // Page 1 & 2: only state/reaction/call.member events (`raw_chunk_len > 0`, `visible_items = []`),
        // with advancing `end` tokens.
        // Page 3: real older messages + further `end` token.
        let mut requested_froms: Vec<Option<String>> = Vec::new();
        let mut pages = VecDeque::from(vec![
            RawBackfillPage {
                raw_chunk_len: 40,
                visible_items: Vec::new(),
                end_token: Some("tok_page_2".to_owned()),
            },
            RawBackfillPage {
                raw_chunk_len: 35,
                visible_items: Vec::new(),
                end_token: Some("tok_page_3".to_owned()),
            },
            RawBackfillPage {
                raw_chunk_len: 12,
                visible_items: vec![make_text_item("$e10", 1_000), make_text_item("$e11", 2_000)],
                end_token: Some("tok_page_4".to_owned()),
            },
        ]);

        let outcome = run_backfill_page_loop(
            Some("tok_page_1".to_owned()),
            MAX_CONSECUTIVE_EMPTY_BACKFILL_PAGES,
            |_| true,
            |from| {
                requested_froms.push(from);
                let next = pages.pop_front().expect("test page");
                async move { Ok::<_, &'static str>(next) }
            },
        )
        .await
        .expect("backfill succeeds");

        assert_eq!(
            requested_froms,
            vec![
                Some("tok_page_1".to_owned()),
                Some("tok_page_2".to_owned()),
                Some("tok_page_3".to_owned()),
            ]
        );
        assert_eq!(outcome.pages_fetched, 3);
        assert_eq!(outcome.items.len(), 2);
        assert_eq!(outcome.items[0].event_id, "$e10");
        assert_eq!(outcome.items[1].event_id, "$e11");
        assert!(outcome.has_more_back);
        assert_eq!(outcome.next_from_token.as_deref(), Some("tok_page_4"));
    }

    #[tokio::test]
    async fn bounded_empty_page_cap_preserves_has_more_back_and_advances_cursor() {
        // 5 consecutive filtered-empty pages (e.g. 250 m.call.member / state events) still carrying
        // an advancing `end` token must stop at the bounded cap while keeping `has_more_back = true`.
        let mut step = 0usize;
        let outcome = run_backfill_page_loop(
            Some("t0".to_owned()),
            MAX_CONSECUTIVE_EMPTY_BACKFILL_PAGES,
            |_| true,
            |_from| {
                step += 1;
                let end = format!("t{step}");
                async move {
                    Ok::<_, &'static str>(RawBackfillPage::<TimelineEventItem> {
                        raw_chunk_len: 50,
                        visible_items: Vec::new(),
                        end_token: Some(end),
                    })
                }
            },
        )
        .await
        .expect("bounded cap succeeds");

        assert_eq!(outcome.pages_fetched, MAX_CONSECUTIVE_EMPTY_BACKFILL_PAGES);
        assert!(outcome.items.is_empty());
        assert!(outcome.has_more_back);
        assert_eq!(outcome.next_from_token.as_deref(), Some("t5"));
    }

    #[tokio::test]
    async fn terminal_start_of_room_sets_has_more_back_false() {
        // Case 1: `end == None` after empty chunk -> has_more_back = false.
        let out_none = run_backfill_page_loop(
            Some("t_last".to_owned()),
            MAX_CONSECUTIVE_EMPTY_BACKFILL_PAGES,
            |_| true,
            |_from| async {
                Ok::<_, &'static str>(RawBackfillPage::<TimelineEventItem> {
                    raw_chunk_len: 0,
                    visible_items: Vec::new(),
                    end_token: None,
                })
            },
        )
        .await
        .expect("terminal none");
        assert!(!out_none.has_more_back);
        assert!(out_none.next_from_token.is_none());
        assert_eq!(out_none.pages_fetched, 1);

        // Case 2: server repeats same token (`end == from`) with empty chunk -> no infinite loop, has_more_back = false.
        let out_cycle = run_backfill_page_loop(
            Some("t_same".to_owned()),
            MAX_CONSECUTIVE_EMPTY_BACKFILL_PAGES,
            |_| true,
            |_from| async {
                Ok::<_, &'static str>(RawBackfillPage::<TimelineEventItem> {
                    raw_chunk_len: 0,
                    visible_items: Vec::new(),
                    end_token: Some("t_same".to_owned()),
                })
            },
        )
        .await
        .expect("terminal cycle");
        assert!(!out_cycle.has_more_back);
        assert!(out_cycle.next_from_token.is_none());
        assert_eq!(out_cycle.pages_fetched, 1);

        // Case 3: final page returns real older messages AND `end == None` -> returns items and has_more_back = false.
        let out_final_items = run_backfill_page_loop(
            Some("t_oldest".to_owned()),
            MAX_CONSECUTIVE_EMPTY_BACKFILL_PAGES,
            |_| true,
            |_from| async {
                Ok::<_, &'static str>(RawBackfillPage {
                    raw_chunk_len: 2,
                    visible_items: vec![make_text_item("$e1", 100)],
                    end_token: None,
                })
            },
        )
        .await
        .expect("terminal with items");
        assert_eq!(out_final_items.items.len(), 1);
        assert!(!out_final_items.has_more_back);
        assert!(out_final_items.next_from_token.is_none());
    }

    #[test]
    fn missing_prev_batch_fallback_resolves_via_context_then_last_prev_batch_then_unanchored() {
        let anchor = BackfillAnchor {
            oldest_event_id: Some("$e90".to_owned()),
            oldest_timestamp_ms: Some(90_000),
        };

        // 1. Sliding Sync omitted `room.last_prev_batch()` (`None`), `/context` resolves exact token.
        let via_ctx = resolve_fallback_backfill_token(&anchor, Some("ctx_tok_89".to_owned()), None);
        assert_eq!(via_ctx.from_token.as_deref(), Some("ctx_tok_89"));
        assert!(via_ctx.strictly_before_anchor);

        // 2. `/context` returned `None`, fall back to `room.last_prev_batch()`.
        let via_sync =
            resolve_fallback_backfill_token(&anchor, None, Some("sync_prev_batch".to_owned()));
        assert_eq!(via_sync.from_token.as_deref(), Some("sync_prev_batch"));
        assert!(!via_sync.strictly_before_anchor);

        // 3. Both `/context` and `room.last_prev_batch()` missing -> fall back to unanchored `None`
        //    instead of dead-ending history.
        let unanchored = resolve_fallback_backfill_token(&anchor, None, None);
        assert_eq!(unanchored.from_token, None);
        assert!(!unanchored.strictly_before_anchor);

        // 4. Empty timeline (evicted reload) always starts unanchored (`None`) so newest events aren't skipped.
        let empty_anchor = BackfillAnchor::default();
        let evicted = resolve_fallback_backfill_token(
            &empty_anchor,
            Some("ignored".to_owned()),
            Some("also_ignored".to_owned()),
        );
        assert_eq!(evicted.from_token, None);
        assert!(!evicted.strictly_before_anchor);
    }

    #[tokio::test]
    async fn unanchored_fallback_skips_duplicate_only_tail_page_and_fetches_older_history() {
        let anchor = BackfillAnchor {
            oldest_event_id: Some("$e91".to_owned()),
            oldest_timestamp_ms: Some(91_000),
        };
        let mut pages = VecDeque::from(vec![
            // Page 1 (from = None) returns only events >= $e91 (already loaded in AppState)
            RawBackfillPage {
                raw_chunk_len: 10,
                visible_items: vec![
                    make_text_item("$e91", 91_000),
                    make_text_item("$e92", 92_000),
                ],
                end_token: Some("tok_before_91".to_owned()),
            },
            // Page 2 (from = tok_before_91) returns genuinely older events
            RawBackfillPage {
                raw_chunk_len: 10,
                visible_items: vec![
                    make_text_item("$e89", 89_000),
                    make_text_item("$e90", 90_000),
                ],
                end_token: Some("tok_before_89".to_owned()),
            },
        ]);

        let outcome = run_backfill_page_loop(
            None,
            MAX_CONSECUTIVE_EMPTY_BACKFILL_PAGES,
            |items| page_has_items_older_than_anchor(items, &anchor),
            |_from| {
                let next = pages.pop_front().expect("page");
                async move { Ok::<_, &'static str>(next) }
            },
        )
        .await
        .expect("fallback advances past overlap");

        assert_eq!(outcome.pages_fetched, 2);
        assert!(outcome.has_more_back);
        assert_eq!(outcome.next_from_token.as_deref(), Some("tok_before_89"));
        // Oldest page is placed before newer overlap page.
        assert_eq!(outcome.items[0].event_id, "$e89");
        assert_eq!(outcome.items[1].event_id, "$e90");
    }

    #[test]
    fn cursor_plan_invalidates_when_room_anchor_changes_and_cache_stays_bounded() {
        let anchor_a = BackfillAnchor {
            oldest_event_id: Some("$e50".to_owned()),
            oldest_timestamp_ms: Some(50_000),
        };
        let cursor = RoomBackPaginationCursor {
            next_from_token: Some("tok_50".to_owned()),
            anchored_oldest_event_id: Some("$e50".to_owned()),
            exhausted: false,
        };
        assert_eq!(
            plan_backfill_start(Some(&cursor), &anchor_a),
            BackfillStartPlan::CachedCursor("tok_50".to_owned())
        );

        // If room was trimmed on switch so oldest is now `$e100`, cursor must re-anchor cleanly.
        let anchor_trimmed = BackfillAnchor {
            oldest_event_id: Some("$e100".to_owned()),
            oldest_timestamp_ms: Some(100_000),
        };
        assert_eq!(
            plan_backfill_start(Some(&cursor), &anchor_trimmed),
            BackfillStartPlan::ResolveFreshAnchor
        );

        // Bounded cursor map evicts oldest rooms beyond MAX_ROOM_BACK_PAGINATION_CURSORS.
        let mut cache = BoundedBackPaginationCursors::default();
        for i in 0..(MAX_ROOM_BACK_PAGINATION_CURSORS + 10) {
            cache.insert(format!("!r{i}:hs"), cursor.clone());
        }
        assert_eq!(cache.len(), MAX_ROOM_BACK_PAGINATION_CURSORS);
        assert!(cache.get("!r0:hs").is_none());
        assert!(cache
            .get(&format!("!r{}:hs", MAX_ROOM_BACK_PAGINATION_CURSORS + 9))
            .is_some());
    }

    #[test]
    fn extract_backfill_anchor_skips_optimistic_and_synthetic_pin_events() {
        let optimistic = TimelineEventItem {
            event_id: "local-txn-1".to_owned(),
            delivery: DeliveryState::Sending {
                client_txn_id: "txn-1".to_owned(),
            },
            ..make_text_item("local-txn-1", 10)
        };
        let pin_notice = TimelineEventItem {
            event_id: "$state1:pin:$target1".to_owned(),
            payload: TimelinePayload::SystemPinNotice {
                target_event_id: "$target1".to_owned(),
            },
            ..make_text_item("$state1:pin:$target1", 20)
        };
        let synth_call = TimelineEventItem {
            event_id: "$notif1:call".to_owned(),
            payload: TimelinePayload::SystemCallNotice {
                kind: CallNoticeKind::Missed,
                caller_mxid: "@bob:matrix.org".to_owned(),
                caller_display_name: None,
                duration_secs: None,
                notification_event_id: Some("$notif1".to_owned()),
            },
            ..make_text_item("$notif1:call", 30)
        };
        let real = make_text_item("$real_event_1", 40);

        let anchor = extract_backfill_anchor(&[optimistic.clone(), pin_notice.clone(), real]);
        assert_eq!(anchor.oldest_event_id.as_deref(), Some("$real_event_1"));
        assert_eq!(anchor.oldest_timestamp_ms, Some(40));

        // Synthesized call notice falls back to its real `notification_event_id`.
        let anchor_call =
            extract_backfill_anchor(&[optimistic.clone(), pin_notice.clone(), synth_call]);
        assert_eq!(anchor_call.oldest_event_id.as_deref(), Some("$notif1"));
        assert_eq!(anchor_call.oldest_timestamp_ms, Some(30));

        // Synthetic `:call` notice with no real notification_event_id (or a synthetic one) is
        // skipped identically to `:pin` and optimistic IDs.
        let synth_call_no_notif = TimelineEventItem {
            event_id: "$orphan1:call".to_owned(),
            payload: TimelinePayload::SystemCallNotice {
                kind: CallNoticeKind::Ended,
                caller_mxid: "@bob:matrix.org".to_owned(),
                caller_display_name: None,
                duration_secs: Some(42),
                notification_event_id: None,
            },
            ..make_text_item("$orphan1:call", 25)
        };
        let synth_call_bad_notif = TimelineEventItem {
            event_id: "$orphan2:call".to_owned(),
            payload: TimelinePayload::SystemCallNotice {
                kind: CallNoticeKind::Missed,
                caller_mxid: "@bob:matrix.org".to_owned(),
                caller_display_name: None,
                duration_secs: None,
                notification_event_id: Some("$orphan2:call".to_owned()),
            },
            ..make_text_item("$orphan2:call", 28)
        };
        let real_after_calls = make_text_item("$real_after_call", 50);
        let anchor_skipped = extract_backfill_anchor(&[
            optimistic,
            pin_notice,
            synth_call_no_notif,
            synth_call_bad_notif,
            real_after_calls,
        ]);
        assert_eq!(
            anchor_skipped.oldest_event_id.as_deref(),
            Some("$real_after_call")
        );
        assert!(!is_server_context_event_id("$abc123:call"));
        assert!(!is_server_context_event_id("$abc123:call:extra"));
        assert!(!is_server_context_event_id("$state1:pin:$target1"));
        assert!(!is_server_context_event_id("$state1:pin"));
        assert!(!is_server_context_event_id("local-txn-1"));
        assert!(is_server_context_event_id("$real_server_event_id"));
    }
}
