//! Pure `:shortcode:` composer inline autocomplete trigger extraction and candidate ranking.

use std::{collections::BTreeMap, ops::Range};

use ratrix_core::ResolvedPackEntry;

/// Maximum candidates displayed simultaneously in the inline autocomplete popup.
pub const MAX_AUTOCOMPLETE_CANDIDATES: usize = 8;

/// Active `:shortcode` token detected immediately before the composer caret.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShortcodeTrigger {
    /// Byte range inside the input text to replace (including leading `:` and optional trailing `:`).
    pub replace_range: Range<usize>,
    /// Query substring typed after `:` (non-empty `[a-zA-Z0-9-_]+`).
    pub query: String,
}

/// Ranked candidate shown in the pure-monochrome `:shortcode:` autocomplete popup.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShortcodeCandidate {
    pub shortcode: String,
    pub mxc_uri: String,
    pub pack_name: String,
    pub origin_tag: &'static str,
}

/// Extracts an active `:shortcode` trigger immediately left of `cursor_byte`.
///
/// Suppresses triggering when a text selection is active, when `query` is empty,
/// or when `:` is part of `::` (`std::sync::Arc`) or an alphanumeric prefix (`12:30`).
pub fn extract_shortcode_trigger(
    text: &str,
    cursor_byte: usize,
    has_selection: bool,
) -> Option<ShortcodeTrigger> {
    if has_selection || cursor_byte > text.len() || !text.is_char_boundary(cursor_byte) {
        return None;
    }

    let before = &text[..cursor_byte];
    let mut query_start = cursor_byte;
    for (idx, ch) in before.char_indices().rev() {
        if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' {
            query_start = idx;
        } else {
            break;
        }
    }

    if query_start == cursor_byte || query_start == 0 {
        return None;
    }

    let colon_idx = query_start - 1;
    if before.as_bytes()[colon_idx] != b':' {
        return None;
    }

    // Require start-of-line, whitespace, or opening delimiter before `:` (never `:` or alphanumeric).
    if colon_idx > 0 {
        let prev_ch = before[..colon_idx].chars().next_back()?;
        let allowed_prev =
            prev_ch.is_whitespace() || matches!(prev_ch, '(' | '[' | '{' | '<' | '"' | '\'');
        if !allowed_prev {
            return None;
        }
    }

    let query = text[query_start..cursor_byte].to_owned();
    let end = if text[cursor_byte..].starts_with(':') {
        cursor_byte + 1
    } else {
        cursor_byte
    };

    Some(ShortcodeTrigger {
        replace_range: colon_idx..end,
        query,
    })
}

/// Ranks resolved room emoticons by match quality:
/// Exact > Prefix > Substring > Subsequence (all case-insensitive),
/// tie-broken by shorter shortcode length then lexicographical order.
pub fn rank_shortcode_candidates(
    emoticons: &BTreeMap<String, ResolvedPackEntry>,
    query: &str,
    limit: usize,
) -> Vec<ShortcodeCandidate> {
    if query.is_empty() || limit == 0 || emoticons.is_empty() {
        return Vec::new();
    }

    let q_lower = query.to_ascii_lowercase();
    let mut scored: Vec<(u8, usize, &str, &ResolvedPackEntry)> = Vec::new();

    for (sc, resolved) in emoticons {
        let sc_lower = sc.to_ascii_lowercase();
        let tier = if sc_lower == q_lower {
            0
        } else if sc_lower.starts_with(&q_lower) {
            1
        } else if sc_lower.contains(&q_lower) {
            2
        } else if is_subsequence(&q_lower, &sc_lower) {
            3
        } else {
            continue;
        };
        scored.push((tier, sc.len(), sc.as_str(), resolved));
    }

    scored.sort_by(|a, b| {
        a.0.cmp(&b.0)
            .then_with(|| a.1.cmp(&b.1))
            .then_with(|| a.2.cmp(b.2))
    });

    scored
        .into_iter()
        .take(limit)
        .map(|(_, _, sc, resolved)| ShortcodeCandidate {
            shortcode: sc.to_owned(),
            mxc_uri: resolved.entry.mxc_uri.clone(),
            pack_name: resolved.pack_name.clone(),
            origin_tag: resolved.scope.short_origin_tag(),
        })
        .collect()
}

/// Formats the accepted replacement string inserted into the composer.
#[inline]
pub fn build_completion_replacement(shortcode: &str) -> String {
    format!(":{shortcode}: ")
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

    use ratrix_core::{ImagePackEntry, ImagePackUsage, PackScope, ResolvedPackEntry};

    use super::{
        build_completion_replacement, extract_shortcode_trigger, rank_shortcode_candidates,
    };

    fn entry(sc: &str, scope: PackScope) -> (String, ResolvedPackEntry) {
        (
            sc.to_owned(),
            ResolvedPackEntry {
                entry: ImagePackEntry {
                    shortcode: sc.to_owned(),
                    mxc_uri: format!("mxc://hs/{sc}"),
                    body: None,
                    mime_type: None,
                    width: None,
                    height: None,
                    size_bytes: None,
                    usage: ImagePackUsage::EMOTICON_ONLY,
                },
                scope,
                state_key: String::new(),
                pack_name: "Pack".to_owned(),
                overridden_for_emoticon: false,
                overridden_for_sticker: false,
            },
        )
    }

    #[test]
    fn autocomplete_extracts_active_trigger_and_ignores_rust_paths_and_timestamps() {
        let msg = "look :fer";
        let trig = extract_shortcode_trigger(msg, msg.len(), false).expect("trigger");
        assert_eq!(trig.query, "fer");
        assert_eq!(trig.replace_range, 5..msg.len());

        // Selection suppresses autocomplete
        assert!(extract_shortcode_trigger(msg, msg.len(), true).is_none());

        // Trailing colon is consumed cleanly so no `::` double-colon is left behind
        let with_trailing = "hi :fer: next";
        let trig_trail = extract_shortcode_trigger(with_trailing, 7, false).expect("trail");
        assert_eq!(trig_trail.query, "fer");
        assert_eq!(trig_trail.replace_range, 3..8);

        // `std::sync` and `12:30` must NOT trigger
        assert!(extract_shortcode_trigger("std::sync", "std::sync".len(), false).is_none());
        assert!(extract_shortcode_trigger("12:30", "12:30".len(), false).is_none());
        assert!(extract_shortcode_trigger(":", 1, false).is_none());
    }

    #[test]
    fn autocomplete_ranking_exact_prefix_substring_subsequence() {
        let map = BTreeMap::from([
            entry(
                "fer",
                PackScope::Room {
                    room_id: "!r:hs".to_owned(),
                },
            ),
            entry(
                "ferris_crab",
                PackScope::Space {
                    space_id: "!s:hs".to_owned(),
                    space_name: "S".to_owned(),
                    depth: 1,
                },
            ),
            entry("super_ferris", PackScope::AccountDirect),
            entry("f_e_r_x", PackScope::AccountDirect),
            entry("unrelated", PackScope::AccountDirect),
        ]);

        let ranked = rank_shortcode_candidates(&map, "fer", 8);
        let names: Vec<&str> = ranked.iter().map(|c| c.shortcode.as_str()).collect();
        assert_eq!(names, vec!["fer", "ferris_crab", "super_ferris", "f_e_r_x"]);
        assert_eq!(ranked[0].origin_tag, "[ROOM]");
        assert_eq!(ranked[1].origin_tag, "[SPACE]");
        assert_eq!(ranked[2].origin_tag, "[ACCT]");
        assert_eq!(
            build_completion_replacement("ferris_crab"),
            ":ferris_crab: "
        );
    }
}
