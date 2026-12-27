//! Pure deterministic MSC1772 lexicographical `order`-key helpers for Matrix Space children.
//!
//! Zero `async` and zero `matrix-sdk` dependencies: implements `m.space.child` `order`
//! validation, midpoint insertion, append key generation, minimal-span rebalancing,
//! and sidebar channel sorting.

use std::{cmp::Ordering, collections::BTreeMap};

use crate::domain::RoomItem;

/// Minimum printable ASCII byte used for generated `m.space.child` `order` keys (`'!'`).
///
/// Subset of Matrix MSC1772's `0x20..=0x7E` range, avoiding leading/trailing space edge cases.
pub const SPACE_ORDER_MIN_BYTE: u8 = 0x21;

/// Maximum printable ASCII byte allowed for `m.space.child` `order` keys (`'~'`).
pub const SPACE_ORDER_MAX_BYTE: u8 = 0x7E;

/// Maximum byte length allowed by Matrix MSC1772 for `m.space.child` `order` keys.
pub const SPACE_ORDER_MAX_LEN: usize = 50;

const MID_BYTE: u8 = (SPACE_ORDER_MIN_BYTE + SPACE_ORDER_MAX_BYTE) / 2; // 0x4F ('O')
const ALPHABET_LEN: u128 = (SPACE_ORDER_MAX_BYTE - SPACE_ORDER_MIN_BYTE + 1) as u128; // 94

/// Lightweight `(room_id, order)` descriptor used by [`compute_reorder_updates`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpaceOrderEntry<'a> {
    pub room_id: &'a str,
    pub order: Option<&'a str>,
}

/// Minimal `m.space.child` `order` state update emitted by [`compute_reorder_updates`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpaceOrderUpdate {
    pub room_id: String,
    pub order: String,
}

/// Returns `true` when `order` is non-empty, `<= 50` bytes, and consists solely of
/// printable ASCII bytes in `0x21..=0x7E` (`!` through `~`).
#[inline]
pub fn is_valid_space_order(order: &str) -> bool {
    !order.is_empty()
        && order.len() <= SPACE_ORDER_MAX_LEN
        && order
            .bytes()
            .all(|b| (SPACE_ORDER_MIN_BYTE..=SPACE_ORDER_MAX_BYTE).contains(&b))
}

/// Deterministic MSC1772 ordering for `m.space.child` entries:
/// ordered (`Some`) entries sort before unordered (`None`) entries;
/// two ordered entries compare lexicographically by `order`, then `room_id`;
/// two unordered entries compare by `room_id`.
#[inline]
pub fn compare_space_child_order(
    order_a: Option<&str>,
    room_id_a: &str,
    order_b: Option<&str>,
    room_id_b: &str,
) -> Ordering {
    match (order_a, order_b) {
        (Some(a), Some(b)) => a.cmp(b).then_with(|| room_id_a.cmp(room_id_b)),
        (Some(_), None) => Ordering::Less,
        (None, Some(_)) => Ordering::Greater,
        (None, None) => room_id_a.cmp(room_id_b),
    }
}

/// Sorts topology `RoomItem`s so channels within a Space honor their MSC1772 `m.space.child`
/// `order` key first, falling back to `name` ascending then `id` ascending.
pub fn sort_topology_rooms_by_space_order(
    rooms: &mut [RoomItem],
    child_orders: &BTreeMap<(String, String), Option<String>>,
) {
    rooms.sort_by(|a, b| {
        let ord_a = child_orders
            .get(&(a.space_id.clone(), a.id.clone()))
            .and_then(|o| o.as_deref());
        let ord_b = child_orders
            .get(&(b.space_id.clone(), b.id.clone()))
            .and_then(|o| o.as_deref());
        match (ord_a, ord_b) {
            (Some(oa), Some(ob)) => oa
                .cmp(ob)
                .then_with(|| a.name.cmp(&b.name))
                .then_with(|| a.id.cmp(&b.id)),
            (Some(_), None) => Ordering::Less,
            (None, Some(_)) => Ordering::Greater,
            (None, None) => a.name.cmp(&b.name).then_with(|| a.id.cmp(&b.id)),
        }
    });
}

/// Computes a valid MSC1772 order key strictly between `prev` and `next`.
///
/// Returns `None` if either bound is invalid, if `prev >= next`, or if the bounds
/// have no representable midpoint within [`SPACE_ORDER_MAX_LEN`] bytes.
pub fn order_key_between(prev: Option<&str>, next: Option<&str>) -> Option<String> {
    if let Some(p) = prev {
        if !is_valid_space_order(p) {
            return None;
        }
    }
    if let Some(n) = next {
        if !is_valid_space_order(n) {
            return None;
        }
    }
    if let (Some(p), Some(n)) = (prev, next) {
        if p >= n {
            return None;
        }
    }

    match (prev, next) {
        (None, None) => Some((MID_BYTE as char).to_string()),
        (None, Some(n)) => {
            let nb = n.as_bytes();
            let mut out = Vec::with_capacity(nb.len().min(SPACE_ORDER_MAX_LEN));
            for (i, &b) in nb.iter().enumerate() {
                if b > SPACE_ORDER_MIN_BYTE {
                    let mid = SPACE_ORDER_MIN_BYTE + (b - SPACE_ORDER_MIN_BYTE) / 2;
                    out.extend_from_slice(&nb[..i]);
                    out.push(mid);
                    if mid == SPACE_ORDER_MIN_BYTE && out.len() < SPACE_ORDER_MAX_LEN {
                        out.push(MID_BYTE);
                    }
                    return String::from_utf8(out).ok();
                }
            }
            // All bytes in `n` are SPACE_ORDER_MIN_BYTE ('!').
            if nb.len() > 1 {
                String::from_utf8(nb[..nb.len() - 1].to_vec()).ok()
            } else {
                None
            }
        }
        (Some(p), None) => {
            let pb = p.as_bytes();
            for (i, &b) in pb.iter().enumerate() {
                if b < SPACE_ORDER_MAX_BYTE {
                    let step = ((SPACE_ORDER_MAX_BYTE - b) / 2).max(1);
                    let mid = b + step;
                    let mut out = pb[..i].to_vec();
                    out.push(mid);
                    return String::from_utf8(out).ok();
                }
            }
            // All bytes in `p` are SPACE_ORDER_MAX_BYTE ('~').
            if pb.len() < SPACE_ORDER_MAX_LEN {
                let mut out = pb.to_vec();
                out.push(MID_BYTE);
                String::from_utf8(out).ok()
            } else {
                None
            }
        }
        (Some(p), Some(n)) => {
            let pb = p.as_bytes();
            let nb = n.as_bytes();
            let min_len = pb.len().min(nb.len());
            let mut d = 0;
            while d < min_len && pb[d] == nb[d] {
                d += 1;
            }

            if d < pb.len() && d < nb.len() {
                // Subcase A: pb[d] < nb[d]
                let diff = nb[d] - pb[d];
                if diff >= 2 {
                    let mid = pb[d] + diff / 2;
                    let mut out = pb[..d].to_vec();
                    out.push(mid);
                    return String::from_utf8(out).ok();
                }
                // diff == 1: nb[d] == pb[d] + 1.
                // Any string starting with pb[..=d] that is strictly > p is strictly < n.
                let mut out = pb[..=d].to_vec();
                for &b in &pb[d + 1..] {
                    if b < SPACE_ORDER_MAX_BYTE {
                        let step = ((SPACE_ORDER_MAX_BYTE - b) / 2).max(1);
                        out.push(b + step);
                        return String::from_utf8(out).ok();
                    }
                    out.push(b);
                }
                if out.len() < SPACE_ORDER_MAX_LEN {
                    out.push(MID_BYTE);
                    return String::from_utf8(out).ok();
                }
                // p is prefix + [pb[d]] + ['~'; 49-d]; if n has extra bytes after d, n[..=d]
                // is strictly > p and strictly < n.
                if nb.len() > d + 1 {
                    return String::from_utf8(nb[..=d].to_vec()).ok();
                }
                None
            } else {
                // Subcase B: p is a strict prefix of n (d == pb.len() < nb.len()).
                let mut out = pb.to_vec();
                for &b in &nb[d..] {
                    if b > SPACE_ORDER_MIN_BYTE {
                        let mid = SPACE_ORDER_MIN_BYTE + (b - SPACE_ORDER_MIN_BYTE) / 2;
                        out.push(mid);
                        if mid == SPACE_ORDER_MIN_BYTE && out.len() < SPACE_ORDER_MAX_LEN {
                            out.push(MID_BYTE);
                        }
                        return String::from_utf8(out).ok();
                    }
                    out.push(b);
                }
                // All bytes in nb[d..] are SPACE_ORDER_MIN_BYTE ('!').
                if nb.len() > d + 1 {
                    String::from_utf8(nb[..nb.len() - 1].to_vec()).ok()
                } else {
                    None
                }
            }
        }
    }
}

/// Computes an order key strictly greater than the maximum valid existing order key,
/// suitable for appending a new channel to a Space.
pub fn next_append_order_key(existing_orders: &[Option<&str>]) -> Option<String> {
    let max_valid = existing_orders
        .iter()
        .flatten()
        .copied()
        .filter(|o| is_valid_space_order(o))
        .max();
    order_key_between(max_valid, None)
}

/// Generates `count` evenly spaced, strictly increasing valid MSC1772 order keys.
pub fn generate_balanced_order_keys(count: usize) -> Vec<String> {
    if count == 0 {
        return Vec::new();
    }
    let needed = (count as u128 + 1).saturating_mul(4);
    let mut width = 1usize;
    let mut cap = ALPHABET_LEN;
    while cap < needed && width < SPACE_ORDER_MAX_LEN {
        width += 1;
        cap = cap.saturating_mul(ALPHABET_LEN);
    }

    let denom = count as u128 + 1;
    let mut keys = Vec::with_capacity(count);
    for i in 0..count {
        let mut val = ((i as u128 + 1) * cap) / denom;
        if val >= cap {
            val = cap - 1;
        }
        let mut bytes = vec![SPACE_ORDER_MIN_BYTE; width];
        let mut rem = val;
        for pos in (0..width).rev() {
            let digit = (rem % ALPHABET_LEN) as u8;
            bytes[pos] = SPACE_ORDER_MIN_BYTE + digit;
            rem /= ALPHABET_LEN;
        }
        if let Ok(key) = String::from_utf8(bytes) {
            keys.push(key);
        }
    }
    keys
}

fn is_sorted_prefix(slice: &[SpaceOrderEntry<'_>]) -> bool {
    for (idx, entry) in slice.iter().enumerate() {
        let Some(ord) = entry.order else {
            return false;
        };
        if !is_valid_space_order(ord) {
            return false;
        }
        if idx > 0 {
            let prev = slice[idx - 1].order.unwrap_or_default();
            if prev >= ord {
                return false;
            }
        }
    }
    true
}

fn is_sorted_suffix(slice: &[SpaceOrderEntry<'_>]) -> bool {
    let mut seen_none = false;
    for (idx, entry) in slice.iter().enumerate() {
        match entry.order {
            Some(ord) => {
                if seen_none || !is_valid_space_order(ord) {
                    return false;
                }
                if idx > 0 {
                    if let Some(prev) = slice[idx - 1].order {
                        if prev >= ord {
                            return false;
                        }
                    }
                }
            }
            None => {
                seen_none = true;
            }
        }
    }
    true
}

fn fill_keys_recursive(lo: Option<&str>, hi: Option<&str>, out: &mut [String]) -> Option<()> {
    if out.is_empty() {
        return Some(());
    }
    let mid_idx = out.len() / 2;
    let mid_key = order_key_between(lo, hi)?;
    fill_keys_recursive(lo, Some(&mid_key), &mut out[..mid_idx])?;
    let (left_mid, right) = out.split_at_mut(mid_idx + 1);
    left_mid[mid_idx] = mid_key;
    fill_keys_recursive(Some(&left_mid[mid_idx]), hi, right)?;
    Some(())
}

fn generate_keys_between(lo: Option<&str>, hi: Option<&str>, count: usize) -> Option<Vec<String>> {
    let mut out = vec![String::new(); count];
    fill_keys_recursive(lo, hi, &mut out)?;
    Some(out)
}

/// Computes minimal `m.space.child` `order` updates to move `target_room_id` to `new_index`.
///
/// Uses a single-event update whenever a valid midpoint exists between neighboring keys,
/// and falls back to rebalancing the minimal conflicting span (or the full list when
/// keys are missing, malformed, or packed with zero gap).
pub fn compute_reorder_updates(
    children: &[SpaceOrderEntry<'_>],
    target_room_id: &str,
    new_index: usize,
) -> Vec<SpaceOrderUpdate> {
    if children.len() <= 1 {
        return Vec::new();
    }
    let Some(old_index) = children.iter().position(|c| c.room_id == target_room_id) else {
        return Vec::new();
    };
    let target_index = new_index.min(children.len() - 1);
    if old_index == target_index {
        return Vec::new();
    }

    let mut reordered: Vec<SpaceOrderEntry<'_>> = children.to_vec();
    let moved = reordered.remove(old_index);
    reordered.insert(target_index, moved);

    // Fast path & minimal-span expansion: start with [target_index, target_index],
    // expanding to cover any missing/malformed/equal/inverted neighbors until the
    // prefix and suffix are strictly sorted and keys can be generated in between.
    let mut lo = target_index;
    let mut hi = target_index;
    loop {
        while lo > 0 {
            let left = reordered[lo - 1].order;
            let right = reordered.get(hi + 1).and_then(|e| e.order);
            let left_bad = left.is_none_or(|o| !is_valid_space_order(o));
            let prefix_bad = !is_sorted_prefix(&reordered[..lo]);
            let conflict_with_right = match (left, right) {
                (Some(l), Some(r)) => l >= r,
                _ => false,
            };
            if left_bad || prefix_bad || conflict_with_right {
                lo -= 1;
            } else {
                break;
            }
        }
        while hi + 1 < reordered.len() {
            let suffix_bad = !is_sorted_suffix(&reordered[hi + 1..]);
            let lo_bound = (lo > 0).then(|| reordered[lo - 1].order).flatten();
            let hi_bound = reordered[hi + 1].order;
            let conflict = match (lo_bound, hi_bound) {
                (Some(l), Some(r)) => l >= r,
                _ => false,
            };
            if suffix_bad || conflict {
                hi += 1;
            } else {
                break;
            }
        }

        let lo_bound = (lo > 0).then(|| reordered[lo - 1].order).flatten();
        let hi_bound = reordered.get(hi + 1).and_then(|e| e.order);

        if is_sorted_prefix(&reordered[..lo]) && is_sorted_suffix(&reordered[hi + 1..]) {
            if let Some(keys) = generate_keys_between(lo_bound, hi_bound, hi - lo + 1) {
                return reordered[lo..=hi]
                    .iter()
                    .zip(keys)
                    .filter_map(|(entry, key)| {
                        (entry.order != Some(key.as_str())).then(|| SpaceOrderUpdate {
                            room_id: entry.room_id.to_owned(),
                            order: key,
                        })
                    })
                    .collect();
            }
        }

        if lo == 0 && hi + 1 == reordered.len() {
            break;
        }
        lo = lo.saturating_sub(1);
        if hi + 1 < reordered.len() {
            hi += 1;
        }
    }

    // Full-list balanced fallback (always succeeds for reasonable channel counts).
    let keys = generate_balanced_order_keys(reordered.len());
    reordered
        .iter()
        .zip(keys)
        .filter_map(|(entry, key)| {
            (entry.order != Some(key.as_str())).then(|| SpaceOrderUpdate {
                room_id: entry.room_id.to_owned(),
                order: key,
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::RoomKind;

    fn apply_updates_and_sort<'a>(
        entries: &[SpaceOrderEntry<'a>],
        updates: &[SpaceOrderUpdate],
    ) -> Vec<String> {
        let mut map: BTreeMap<String, Option<String>> = entries
            .iter()
            .map(|e| (e.room_id.to_owned(), e.order.map(str::to_owned)))
            .collect();
        for u in updates {
            assert!(
                is_valid_space_order(&u.order),
                "generated invalid order key {:?} for {}",
                u.order,
                u.room_id
            );
            map.insert(u.room_id.clone(), Some(u.order.clone()));
        }
        let mut items: Vec<(String, Option<String>)> = map.into_iter().collect();
        items.sort_by(|(id_a, ord_a), (id_b, ord_b)| {
            compare_space_child_order(ord_a.as_deref(), id_a, ord_b.as_deref(), id_b)
        });
        items.into_iter().map(|(id, _)| id).collect()
    }

    #[test]
    fn is_valid_space_order_enforces_range_and_length() {
        assert!(!is_valid_space_order(""));
        assert!(!is_valid_space_order(" "));
        assert!(!is_valid_space_order("a b"));
        assert!(!is_valid_space_order("abc\n"));
        assert!(!is_valid_space_order("abc\x7f"));
        assert!(!is_valid_space_order("🔝"));
        assert!(!is_valid_space_order(&"a".repeat(51)));

        assert!(is_valid_space_order("!"));
        assert!(is_valid_space_order("~"));
        assert!(is_valid_space_order("O"));
        assert!(is_valid_space_order(&"~".repeat(50)));
    }

    #[test]
    fn order_key_between_handles_bounds_midpoints_and_limits() {
        assert_eq!(order_key_between(None, None).as_deref(), Some("O"));

        let before_o = order_key_between(None, Some("O")).unwrap();
        assert!(before_o.as_str() < "O");
        assert!(is_valid_space_order(&before_o));

        let before_quote = order_key_between(None, Some("\"")).unwrap();
        assert!(before_quote.as_str() < "\"");
        assert!(is_valid_space_order(&before_quote));

        let before_double_bang = order_key_between(None, Some("!!")).unwrap();
        assert_eq!(before_double_bang, "!");
        assert!(order_key_between(None, Some("!")).is_none());

        let after_o = order_key_between(Some("O"), None).unwrap();
        assert!(after_o.as_str() > "O");
        assert!(is_valid_space_order(&after_o));

        let after_tilde = order_key_between(Some("~"), None).unwrap();
        assert!(after_tilde.as_str() > "~");
        assert!(is_valid_space_order(&after_tilde));

        let max_key = "~".repeat(SPACE_ORDER_MAX_LEN);
        assert!(order_key_between(Some(&max_key), None).is_none());

        let mid_ac = order_key_between(Some("a"), Some("c")).unwrap();
        assert_eq!(mid_ac, "b");

        let mid_ab = order_key_between(Some("a"), Some("b")).unwrap();
        assert!(mid_ab.as_str() > "a" && mid_ab.as_str() < "b");
        assert!(is_valid_space_order(&mid_ab));

        assert!(order_key_between(Some("a"), Some("a!")).is_none());
        let mid_a_bang = order_key_between(Some("a"), Some("a!!")).unwrap();
        assert_eq!(mid_a_bang, "a!");

        let near_max_prefix = format!("a{}", "~".repeat(49));
        assert_eq!(
            order_key_between(Some(&near_max_prefix), Some("bz")).as_deref(),
            Some("b")
        );
        assert!(order_key_between(Some(&near_max_prefix), Some("b")).is_none());

        // Invalid ordering or characters
        assert!(order_key_between(Some("b"), Some("a")).is_none());
        assert!(order_key_between(Some("a"), Some("a")).is_none());
        assert!(order_key_between(Some(" bad"), Some("z")).is_none());
        assert!(order_key_between(Some("a"), Some("z ")).is_none());
    }

    #[test]
    fn next_append_order_key_appends_monotonically() {
        assert_eq!(next_append_order_key(&[]).as_deref(), Some("O"));
        assert_eq!(next_append_order_key(&[None, None]).as_deref(), Some("O"));

        let mut keys = Vec::new();
        for _ in 0..50 {
            let refs: Vec<Option<&str>> = keys.iter().map(|s: &String| Some(s.as_str())).collect();
            let next = next_append_order_key(&refs).expect("append key");
            if let Some(prev) = keys.last() {
                assert!(next > *prev);
            }
            keys.push(next);
        }

        let max_key = "~".repeat(SPACE_ORDER_MAX_LEN);
        assert!(next_append_order_key(&[Some(&max_key)]).is_none());
    }

    #[test]
    fn compute_reorder_updates_handles_single_moves_missing_and_tight_clusters() {
        // 1. Single-update fast path: move last -> first, first -> last, middle swap
        let entries = vec![
            SpaceOrderEntry {
                room_id: "!r1:hs",
                order: Some("D"),
            },
            SpaceOrderEntry {
                room_id: "!r2:hs",
                order: Some("H"),
            },
            SpaceOrderEntry {
                room_id: "!r3:hs",
                order: Some("L"),
            },
            SpaceOrderEntry {
                room_id: "!r4:hs",
                order: Some("P"),
            },
        ];

        assert!(compute_reorder_updates(&entries, "!r1:hs", 0).is_empty());
        assert!(compute_reorder_updates(&entries, "!missing:hs", 1).is_empty());

        let last_to_first = compute_reorder_updates(&entries, "!r4:hs", 0);
        assert_eq!(last_to_first.len(), 1);
        assert_eq!(last_to_first[0].room_id, "!r4:hs");
        assert_eq!(
            apply_updates_and_sort(&entries, &last_to_first),
            vec!["!r4:hs", "!r1:hs", "!r2:hs", "!r3:hs"]
        );

        let first_to_last = compute_reorder_updates(&entries, "!r1:hs", 99);
        assert_eq!(first_to_last.len(), 1);
        assert_eq!(first_to_last[0].room_id, "!r1:hs");
        assert_eq!(
            apply_updates_and_sort(&entries, &first_to_last),
            vec!["!r2:hs", "!r3:hs", "!r4:hs", "!r1:hs"]
        );

        let mid_swap = compute_reorder_updates(&entries, "!r2:hs", 2);
        assert_eq!(mid_swap.len(), 1);
        assert_eq!(
            apply_updates_and_sort(&entries, &mid_swap),
            vec!["!r1:hs", "!r3:hs", "!r2:hs", "!r4:hs"]
        );

        // 2. All missing order keys -> rebalances deterministically
        let unordered = vec![
            SpaceOrderEntry {
                room_id: "!a:hs",
                order: None,
            },
            SpaceOrderEntry {
                room_id: "!b:hs",
                order: None,
            },
            SpaceOrderEntry {
                room_id: "!c:hs",
                order: None,
            },
        ];
        let unordered_move = compute_reorder_updates(&unordered, "!c:hs", 0);
        assert!(!unordered_move.is_empty());
        assert_eq!(
            apply_updates_and_sort(&unordered, &unordered_move),
            vec!["!c:hs", "!a:hs", "!b:hs"]
        );

        // 3. Duplicate / packed cluster in the middle leaves distant rooms untouched
        let packed = vec![
            SpaceOrderEntry {
                room_id: "!r1:hs",
                order: Some("A"),
            },
            SpaceOrderEntry {
                room_id: "!r2:hs",
                order: Some("M"),
            },
            SpaceOrderEntry {
                room_id: "!r3:hs",
                order: Some("M!"),
            },
            SpaceOrderEntry {
                room_id: "!r4:hs",
                order: Some("Z"),
            },
        ];
        let packed_move = compute_reorder_updates(&packed, "!r4:hs", 2);
        assert!(!packed_move.iter().any(|u| u.room_id == "!r1:hs"));
        assert_eq!(
            apply_updates_and_sort(&packed, &packed_move),
            vec!["!r1:hs", "!r2:hs", "!r4:hs", "!r3:hs"]
        );

        // 4. Malformed order keys trigger safe rebalance
        let malformed = vec![
            SpaceOrderEntry {
                room_id: "!r1:hs",
                order: Some(" bad"),
            },
            SpaceOrderEntry {
                room_id: "!r2:hs",
                order: Some(""),
            },
            SpaceOrderEntry {
                room_id: "!r3:hs",
                order: Some("C"),
            },
        ];
        let malformed_move = compute_reorder_updates(&malformed, "!r3:hs", 0);
        assert_eq!(
            apply_updates_and_sort(&malformed, &malformed_move),
            vec!["!r3:hs", "!r1:hs", "!r2:hs"]
        );
    }

    #[test]
    fn sort_topology_rooms_by_space_order_honors_order_before_name() {
        let mut rooms = vec![
            RoomItem {
                id: "!alpha:hs".to_owned(),
                space_id: "!sp:hs".to_owned(),
                name: "Alpha".to_owned(),
                topic: String::new(),
                kind: RoomKind::Text,
                is_direct: false,
                dm_peer_mxid: None,
                is_encrypted: false,
                is_invited: false,
                unread_count: 0,
                active_participants: 0,
                last_activity_ts: None,
            },
            RoomItem {
                id: "!zeta:hs".to_owned(),
                space_id: "!sp:hs".to_owned(),
                name: "Zeta".to_owned(),
                topic: String::new(),
                kind: RoomKind::Text,
                is_direct: false,
                dm_peer_mxid: None,
                is_encrypted: false,
                is_invited: false,
                unread_count: 0,
                active_participants: 0,
                last_activity_ts: None,
            },
            RoomItem {
                id: "!unordered:hs".to_owned(),
                space_id: "!sp:hs".to_owned(),
                name: "Beta".to_owned(),
                topic: String::new(),
                kind: RoomKind::Voice,
                is_direct: false,
                dm_peer_mxid: None,
                is_encrypted: false,
                is_invited: false,
                unread_count: 0,
                active_participants: 0,
                last_activity_ts: None,
            },
        ];
        let mut orders = BTreeMap::new();
        orders.insert(
            ("!sp:hs".to_owned(), "!zeta:hs".to_owned()),
            Some("A".to_owned()),
        );
        orders.insert(
            ("!sp:hs".to_owned(), "!alpha:hs".to_owned()),
            Some("B".to_owned()),
        );
        sort_topology_rooms_by_space_order(&mut rooms, &orders);
        let ids: Vec<&str> = rooms.iter().map(|r| r.id.as_str()).collect();
        assert_eq!(ids, vec!["!zeta:hs", "!alpha:hs", "!unordered:hs"]);
    }
}
