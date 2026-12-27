//! Pure MSC2545 / Matrix v1.19 (`m.room.image_pack`) parser, validator,
//! Space-to-child-room inheritance resolver, and HTML inline emoticon bridge.
//!
//! Zero `matrix-sdk` or async imports live here so all inheritance rules,
//! shortcode validation, and collision semantics are unit-tested deterministically.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

use crate::domain::{RoomItem, SpaceItem};

/// Maximum valid MSC2545 shortcode length.
pub const MAX_SHORTCODE_LEN: usize = 64;

/// Intended usage flags for an image pack or individual entry (`Matrix v1.19` / `MSC2545`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ImagePackUsage {
    pub emoticon: bool,
    pub sticker: bool,
}

impl ImagePackUsage {
    pub const BOTH: Self = Self {
        emoticon: true,
        sticker: true,
    };
    pub const EMOTICON_ONLY: Self = Self {
        emoticon: true,
        sticker: false,
    };
    pub const STICKER_ONLY: Self = Self {
        emoticon: false,
        sticker: true,
    };

    #[inline]
    pub const fn is_empty(self) -> bool {
        !self.emoticon && !self.sticker
    }

    pub fn to_usage_strings(self) -> Vec<&'static str> {
        let mut out = Vec::new();
        if self.emoticon {
            out.push("emoticon");
        }
        if self.sticker {
            out.push("sticker");
        }
        out
    }
}

impl Default for ImagePackUsage {
    fn default() -> Self {
        Self::BOTH
    }
}

/// Single image entry inside an `m.room.image_pack` state or account data event.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImagePackEntry {
    pub shortcode: String,
    pub mxc_uri: String,
    pub body: Option<String>,
    pub mime_type: Option<String>,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub size_bytes: Option<u64>,
    pub usage: ImagePackUsage,
}

/// Parsed `m.room.image_pack` (or legacy `im.ponies.room_emotes` / user pack) payload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImagePack {
    pub state_key: String,
    pub display_name: Option<String>,
    pub avatar_url: Option<String>,
    pub attribution: Option<String>,
    pub default_usage: ImagePackUsage,
    pub images: BTreeMap<String, ImagePackEntry>,
}

impl ImagePack {
    /// Human-readable pack title falling back to `state_key` or `"DEFAULT PACK"`.
    pub fn effective_title(&self) -> String {
        if let Some(ref name) = self.display_name {
            let trimmed = name.trim();
            if !trimmed.is_empty() {
                return trimmed.to_owned();
            }
        }
        if self.state_key.is_empty() {
            "DEFAULT PACK".to_owned()
        } else {
            self.state_key.clone()
        }
    }
}

/// Origin scope from which an inherited pack was resolved for a room.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum PackScope {
    Room {
        room_id: String,
    },
    Space {
        space_id: String,
        space_name: String,
        depth: usize,
    },
    AccountDirect,
    AccountReferenced {
        room_id: String,
    },
}

impl PackScope {
    #[inline]
    pub const fn short_origin_tag(&self) -> &'static str {
        match self {
            Self::Room { .. } => "[ROOM]",
            Self::Space { .. } => "[SPACE]",
            Self::AccountDirect | Self::AccountReferenced { .. } => "[ACCT]",
        }
    }

    #[inline]
    pub(crate) const fn tier_rank(&self) -> u8 {
        match self {
            Self::Room { .. } => 0,
            Self::Space { .. } => 1,
            Self::AccountDirect => 2,
            Self::AccountReferenced { .. } => 3,
        }
    }

    #[inline]
    pub(crate) const fn space_depth(&self) -> usize {
        match self {
            Self::Space { depth, .. } => *depth,
            _ => 0,
        }
    }

    #[inline]
    pub(crate) fn origin_id(&self) -> &str {
        match self {
            Self::Room { room_id } | Self::AccountReferenced { room_id } => room_id.as_str(),
            Self::Space { space_id, .. } => space_id.as_str(),
            Self::AccountDirect => "",
        }
    }
}

/// Single resolved pack entry paired with its origin and override status.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolvedPackEntry {
    pub entry: ImagePackEntry,
    pub scope: PackScope,
    pub state_key: String,
    pub pack_name: String,
    pub overridden_for_emoticon: bool,
    pub overridden_for_sticker: bool,
}

/// Ordered view of a single pack resolved for a target room (for Picker & Pack Manager UI).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolvedPackView {
    pub scope: PackScope,
    pub state_key: String,
    pub display_name: String,
    pub attribution: Option<String>,
    pub default_usage: ImagePackUsage,
    pub entries: Vec<ResolvedPackEntry>,
}

/// Complete deterministic pack resolution for a target room.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolvedRoomPacks {
    /// All applicable packs sorted from highest precedence to lowest precedence.
    pub packs: Vec<ResolvedPackView>,
    /// Winning inline emoticons keyed by shortcode.
    pub emoticons: BTreeMap<String, ResolvedPackEntry>,
    /// Winning standalone stickers keyed by shortcode.
    pub stickers: BTreeMap<String, ResolvedPackEntry>,
}

/// Validates an MSC2545 shortcode (`^[a-zA-Z0-9-_]+$`, `1..=64` chars).
pub fn validate_shortcode(raw: &str) -> Result<(), String> {
    if raw.is_empty() {
        return Err("Shortcode must not be empty.".to_owned());
    }
    if raw.len() > MAX_SHORTCODE_LEN {
        return Err(format!(
            "Shortcode exceeds maximum length of {MAX_SHORTCODE_LEN} characters."
        ));
    }
    if !raw
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        return Err(
            "Shortcode may contain only ASCII letters, digits, '-' and '_' (no colons or spaces)."
                .to_owned(),
        );
    }
    Ok(())
}

/// Validates an `mxc://server/media_id` URI with no whitespace or path traversal.
pub fn validate_mxc_uri(raw: &str) -> Result<(), String> {
    let rest = raw
        .strip_prefix("mxc://")
        .ok_or_else(|| "Media URI must start with mxc://".to_owned())?;
    if raw.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err("MXC URI must not contain whitespace or control characters.".to_owned());
    }
    let Some((server, media_id)) = rest.split_once('/') else {
        return Err("MXC URI must have the form mxc://<server>/<media_id>.".to_owned());
    };
    if server.is_empty() || media_id.is_empty() || media_id.contains('/') {
        return Err("MXC URI must have a non-empty server and single-segment media_id.".to_owned());
    }
    if server == ".." || media_id == ".." || media_id == "." {
        return Err("MXC URI contains invalid path segment.".to_owned());
    }
    Ok(())
}

fn parse_usage_array(val: Option<&Value>) -> Option<ImagePackUsage> {
    let arr = val?.as_array()?;
    if arr.is_empty() {
        return None;
    }
    let mut usage = ImagePackUsage {
        emoticon: false,
        sticker: false,
    };
    for item in arr {
        if let Some(s) = item.as_str() {
            match s {
                "emoticon" => usage.emoticon = true,
                "sticker" => usage.sticker = true,
                _ => {}
            }
        }
    }
    Some(usage)
}

/// Parses raw JSON content of `m.room.image_pack` / `im.ponies.room_emotes` / user pack events.
///
/// Returns `None` when the pack is empty or deleted (e.g. `{}` state event redaction/removal).
pub fn parse_image_pack_json(state_key: String, content: &Value) -> Option<ImagePack> {
    let obj = content.as_object()?;
    let images_obj = obj.get("images")?.as_object()?;
    if images_obj.is_empty() {
        return None;
    }

    let pack_obj = obj.get("pack").and_then(Value::as_object);
    let display_name = pack_obj
        .and_then(|p| p.get("display_name"))
        .and_then(Value::as_str)
        .map(str::to_owned);
    let avatar_url = pack_obj
        .and_then(|p| p.get("avatar_url"))
        .and_then(Value::as_str)
        .filter(|u| validate_mxc_uri(u).is_ok())
        .map(str::to_owned);
    let attribution = pack_obj
        .and_then(|p| p.get("attribution"))
        .and_then(Value::as_str)
        .map(str::to_owned);

    // Per Matrix v1.19 / MSC2545: empty or omitted `usage` implies both emoticon & sticker.
    let default_usage = match parse_usage_array(pack_obj.and_then(|p| p.get("usage"))) {
        Some(u) if !u.is_empty() => u,
        Some(_) => ImagePackUsage {
            emoticon: false,
            sticker: false,
        },
        None => ImagePackUsage::BOTH,
    };

    let mut images = BTreeMap::new();
    for (shortcode, raw_img) in images_obj {
        if validate_shortcode(shortcode).is_err() {
            continue;
        }
        let Some(img_obj) = raw_img.as_object() else {
            continue;
        };
        let Some(url) = img_obj.get("url").and_then(Value::as_str) else {
            continue;
        };
        if validate_mxc_uri(url).is_err() {
            continue;
        }

        let usage = match parse_usage_array(img_obj.get("usage")) {
            Some(u) => u,
            None => default_usage,
        };
        if usage.is_empty() {
            continue;
        }

        let body = img_obj
            .get("body")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let info_obj = img_obj.get("info").and_then(Value::as_object);
        let mime_type = info_obj
            .and_then(|i| i.get("mimetype"))
            .and_then(Value::as_str)
            .map(str::to_owned);
        let width = info_obj
            .and_then(|i| i.get("w"))
            .and_then(Value::as_u64)
            .and_then(|n| u32::try_from(n).ok());
        let height = info_obj
            .and_then(|i| i.get("h"))
            .and_then(Value::as_u64)
            .and_then(|n| u32::try_from(n).ok());
        let size_bytes = info_obj.and_then(|i| i.get("size")).and_then(Value::as_u64);

        images.insert(
            shortcode.clone(),
            ImagePackEntry {
                shortcode: shortcode.clone(),
                mxc_uri: url.to_owned(),
                body,
                mime_type,
                width,
                height,
                size_bytes,
                usage,
            },
        );
    }

    if images.is_empty() {
        return None;
    }

    Some(ImagePack {
        state_key,
        display_name,
        avatar_url,
        attribution,
        default_usage,
        images,
    })
}

/// Serializes an [`ImagePack`] (or `None` -> `{}`) into Matrix v1.19 `m.room.image_pack` JSON.
pub fn serialize_image_pack_json(pack: Option<&ImagePack>) -> Value {
    let Some(pack) = pack else {
        return json!({});
    };
    if pack.images.is_empty() {
        return json!({});
    }

    let mut images_map = Map::new();
    for (shortcode, entry) in &pack.images {
        let mut entry_obj = Map::new();
        entry_obj.insert("url".to_owned(), Value::String(entry.mxc_uri.clone()));
        if let Some(ref body) = entry.body {
            if !body.is_empty() {
                entry_obj.insert("body".to_owned(), Value::String(body.clone()));
            }
        }
        if entry.usage != pack.default_usage && !entry.usage.is_empty() {
            entry_obj.insert(
                "usage".to_owned(),
                Value::Array(
                    entry
                        .usage
                        .to_usage_strings()
                        .into_iter()
                        .map(|s| Value::String(s.to_owned()))
                        .collect(),
                ),
            );
        }

        let mut info_obj = Map::new();
        if let Some(ref mime) = entry.mime_type {
            info_obj.insert("mimetype".to_owned(), Value::String(mime.clone()));
        }
        if let Some(w) = entry.width {
            info_obj.insert("w".to_owned(), json!(w));
        }
        if let Some(h) = entry.height {
            info_obj.insert("h".to_owned(), json!(h));
        }
        if let Some(sz) = entry.size_bytes {
            info_obj.insert("size".to_owned(), json!(sz));
        }
        if !info_obj.is_empty() {
            entry_obj.insert("info".to_owned(), Value::Object(info_obj));
        }

        images_map.insert(shortcode.clone(), Value::Object(entry_obj));
    }

    let mut pack_meta = Map::new();
    if let Some(ref name) = pack.display_name {
        if !name.trim().is_empty() {
            pack_meta.insert("display_name".to_owned(), Value::String(name.clone()));
        }
    }
    if let Some(ref avatar) = pack.avatar_url {
        pack_meta.insert("avatar_url".to_owned(), Value::String(avatar.clone()));
    }
    if let Some(ref attr) = pack.attribution {
        if !attr.trim().is_empty() {
            pack_meta.insert("attribution".to_owned(), Value::String(attr.clone()));
        }
    }
    if !pack.default_usage.is_empty() && pack.default_usage != ImagePackUsage::BOTH {
        pack_meta.insert(
            "usage".to_owned(),
            Value::Array(
                pack.default_usage
                    .to_usage_strings()
                    .into_iter()
                    .map(|s| Value::String(s.to_owned()))
                    .collect(),
            ),
        );
    }

    let mut root = Map::new();
    root.insert("images".to_owned(), Value::Object(images_map));
    if !pack_meta.is_empty() {
        root.insert("pack".to_owned(), Value::Object(pack_meta));
    }
    Value::Object(root)
}

/// Parses Matrix `m.image_pack.rooms` global account data (`{ rooms: { "!room": { "key": {} } } }`).
pub fn parse_account_pack_rooms_json(content: &Value) -> BTreeMap<String, BTreeSet<String>> {
    let mut out = BTreeMap::new();
    let Some(rooms) = content.get("rooms").and_then(Value::as_object) else {
        return out;
    };
    for (room_id, state_keys_val) in rooms {
        if let Some(keys_obj) = state_keys_val.as_object() {
            let keys: BTreeSet<String> = keys_obj.keys().cloned().collect();
            if !keys.is_empty() {
                out.insert(room_id.clone(), keys);
            }
        }
    }
    out
}

/// Resolves all applicable image packs for `room_id` using deterministic precedence:
/// `Room > Parent Space (depth 1) > Ancestor Space (depth 2+) > Account Direct > Account Room Ref`,
/// tie-broken lexicographically by `(origin_id, state_key)`.
pub fn resolve_packs_for_room(
    room_id: &str,
    spaces: &[SpaceItem],
    rooms: &[RoomItem],
    room_packs: &BTreeMap<String, BTreeMap<String, ImagePack>>,
    account_packs: &BTreeMap<String, ImagePack>,
    account_pack_rooms: &BTreeMap<String, BTreeSet<String>>,
) -> ResolvedRoomPacks {
    if room_id.is_empty() {
        return ResolvedRoomPacks::default();
    }

    let mut candidates: Vec<(PackScope, &ImagePack)> = Vec::new();

    // Tier 0: Room packs directly on `room_id`
    if let Some(packs) = room_packs.get(room_id) {
        for pack in packs.values() {
            candidates.push((
                PackScope::Room {
                    room_id: room_id.to_owned(),
                },
                pack,
            ));
        }
    }

    // Tier 1: Cycle-safe BFS upward across non-synthetic Matrix Spaces
    let mut visited_nodes: BTreeSet<String> = BTreeSet::new();
    visited_nodes.insert(room_id.to_owned());
    let mut queue: VecDeque<(String, usize)> = VecDeque::new();

    // Seed direct parent Space(s) from both `SpaceItem::child_room_ids` and `RoomItem::space_id`.
    for space in spaces {
        if space.is_synthetic_dm_bucket {
            continue;
        }
        let is_direct_child = space.child_room_ids.iter().any(|cid| cid == room_id)
            || rooms
                .iter()
                .any(|r| r.id == room_id && r.space_id == space.id);
        if is_direct_child && visited_nodes.insert(space.id.clone()) {
            queue.push_back((space.id.clone(), 1));
        }
    }

    let mut ancestor_spaces: Vec<(String, String, usize)> = Vec::new();
    while let Some((space_id, depth)) = queue.pop_front() {
        let space_name = spaces
            .iter()
            .find(|s| s.id == space_id)
            .map(|s| s.name.clone())
            .unwrap_or_else(|| space_id.clone());
        ancestor_spaces.push((space_id.clone(), space_name, depth));

        for parent_candidate in spaces {
            if parent_candidate.is_synthetic_dm_bucket {
                continue;
            }
            if parent_candidate
                .child_room_ids
                .iter()
                .any(|cid| cid == &space_id)
                && visited_nodes.insert(parent_candidate.id.clone())
            {
                queue.push_back((parent_candidate.id.clone(), depth + 1));
            }
        }
    }

    for (space_id, space_name, depth) in ancestor_spaces {
        if let Some(packs) = room_packs.get(&space_id) {
            for pack in packs.values() {
                candidates.push((
                    PackScope::Space {
                        space_id: space_id.clone(),
                        space_name: space_name.clone(),
                        depth,
                    },
                    pack,
                ));
            }
        }
    }

    // Tier 2: Direct global user account packs
    for pack in account_packs.values() {
        candidates.push((PackScope::AccountDirect, pack));
    }

    // Tier 3: Account-referenced room packs (`m.image_pack.rooms`)
    for (ref_room_id, state_keys) in account_pack_rooms {
        // Avoid duplicating packs already inherited via Room or Space tiers.
        if visited_nodes.contains(ref_room_id) {
            continue;
        }
        if let Some(packs) = room_packs.get(ref_room_id) {
            for state_key in state_keys {
                if let Some(pack) = packs.get(state_key) {
                    candidates.push((
                        PackScope::AccountReferenced {
                            room_id: ref_room_id.clone(),
                        },
                        pack,
                    ));
                }
            }
        }
    }

    // Total deterministic precedence sort
    candidates.sort_by(|(sa, pa), (sb, pb)| {
        sa.tier_rank()
            .cmp(&sb.tier_rank())
            .then_with(|| sa.space_depth().cmp(&sb.space_depth()))
            .then_with(|| sa.origin_id().cmp(sb.origin_id()))
            .then_with(|| pa.state_key.cmp(&pb.state_key))
    });

    let mut emoticons: BTreeMap<String, ResolvedPackEntry> = BTreeMap::new();
    let mut stickers: BTreeMap<String, ResolvedPackEntry> = BTreeMap::new();
    let mut packs_out: Vec<ResolvedPackView> = Vec::with_capacity(candidates.len());

    for (scope, pack) in candidates {
        let pack_name = pack.effective_title();
        let mut entries_out = Vec::with_capacity(pack.images.len());

        for entry in pack.images.values() {
            let mut resolved = ResolvedPackEntry {
                entry: entry.clone(),
                scope: scope.clone(),
                state_key: pack.state_key.clone(),
                pack_name: pack_name.clone(),
                overridden_for_emoticon: false,
                overridden_for_sticker: false,
            };

            if entry.usage.emoticon {
                if emoticons.contains_key(&entry.shortcode) {
                    resolved.overridden_for_emoticon = true;
                } else {
                    emoticons.insert(entry.shortcode.clone(), resolved.clone());
                }
            }

            if entry.usage.sticker {
                if stickers.contains_key(&entry.shortcode) {
                    resolved.overridden_for_sticker = true;
                } else {
                    stickers.insert(entry.shortcode.clone(), resolved.clone());
                }
            }

            entries_out.push(resolved);
        }

        packs_out.push(ResolvedPackView {
            scope,
            state_key: pack.state_key.clone(),
            display_name: pack_name,
            attribution: pack.attribution.clone(),
            default_usage: pack.default_usage,
            entries: entries_out,
        });
    }

    ResolvedRoomPacks {
        packs: packs_out,
        emoticons,
        stickers,
    }
}

/// Extracts `shortcode -> mxc://` mappings from incoming Matrix HTML `data-mx-emoticon` `<img>` tags.
pub fn extract_html_inline_emotes(html: &str) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    let lower = html.to_ascii_lowercase();
    let mut search_from = 0;

    while let Some(rel_start) = lower[search_from..].find("<img") {
        let tag_start = search_from + rel_start;
        let Some(rel_end) = lower[tag_start..].find('>') else {
            break;
        };
        let tag_end = tag_start + rel_end + 1;
        let tag = &html[tag_start..tag_end];
        let tag_lower = &lower[tag_start..tag_end];

        if tag_lower.contains("data-mx-emoticon") {
            if let (Some(src), Some(alt)) =
                (extract_html_attr(tag, "src"), extract_html_attr(tag, "alt"))
            {
                let sc = alt.trim().trim_matches(':');
                if validate_shortcode(sc).is_ok() && validate_mxc_uri(&src).is_ok() {
                    out.entry(sc.to_owned()).or_insert(src);
                }
            }
        }

        search_from = tag_end;
    }

    out
}

fn extract_html_attr(tag: &str, attr_name: &str) -> Option<String> {
    let lower = tag.to_ascii_lowercase();
    let needle = format!("{attr_name}=");
    let pos = lower.find(&needle)?;
    let rest = tag[pos + needle.len()..].trim_start();
    let quote = rest.chars().next()?;
    if quote == '"' || quote == '\'' {
        let after_quote = &rest[1..];
        let end = after_quote.find(quote)?;
        Some(after_quote[..end].to_owned())
    } else {
        let end = rest
            .find(|c: char| c.is_whitespace() || c == '>' || c == '/')
            .unwrap_or(rest.len());
        Some(rest[..end].to_owned())
    }
}

/// Generates an MSC2545 `org.matrix.custom.html` body when outbound text uses resolved `:shortcode:`s.
///
/// Returns `None` if no known custom emoticons appear in `body`, keeping plain text messages lightweight.
pub fn build_formatted_emote_html(
    body: &str,
    emoticons: &BTreeMap<String, ResolvedPackEntry>,
) -> Option<String> {
    if emoticons.is_empty() || !body.contains(':') {
        return None;
    }

    let bytes = body.as_bytes();
    let mut html = String::with_capacity(body.len() + 64);
    let mut matched_any = false;
    let mut cursor = 0;

    while cursor < bytes.len() {
        if bytes[cursor] == b':' {
            // Do not treat `::` (e.g. `std::sync::Arc`) as an emote delimiter.
            if cursor + 1 < bytes.len() && bytes[cursor + 1] == b':' {
                html.push_str("::");
                cursor += 2;
                continue;
            }
            if let Some(rel_close) = bytes[cursor + 1..].iter().position(|&b| b == b':') {
                let close_idx = cursor + 1 + rel_close;
                let candidate = &body[cursor + 1..close_idx];
                if validate_shortcode(candidate).is_ok() {
                    if let Some(resolved) = emoticons.get(candidate) {
                        matched_any = true;
                        let escaped_mxc = escape_html_attr(&resolved.entry.mxc_uri);
                        let escaped_sc = escape_html_attr(candidate);
                        html.push_str(&format!(
                            "<img data-mx-emoticon src=\"{escaped_mxc}\" alt=\":{escaped_sc}:\" title=\":{escaped_sc}:\" height=\"32\" />"
                        ));
                        cursor = close_idx + 1;
                        continue;
                    }
                }
            }
        }

        let ch = body[cursor..].chars().next()?;
        match ch {
            '&' => html.push_str("&amp;"),
            '<' => html.push_str("&lt;"),
            '>' => html.push_str("&gt;"),
            '"' => html.push_str("&quot;"),
            '\n' => html.push_str("<br />"),
            other => html.push(other),
        }
        cursor += ch.len_utf8();
    }

    if matched_any {
        Some(html)
    } else {
        None
    }
}

fn escape_html_attr(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            other => out.push(other),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use serde_json::json;

    use super::{
        build_formatted_emote_html, extract_html_inline_emotes, parse_account_pack_rooms_json,
        parse_image_pack_json, resolve_packs_for_room, serialize_image_pack_json, validate_mxc_uri,
        validate_shortcode, ImagePack, ImagePackEntry, ImagePackUsage, PackScope,
    };
    use crate::domain::{RoomItem, RoomKind, SpaceItem};

    fn make_pack(
        state_key: &str,
        name: &str,
        entries: Vec<(&str, &str, ImagePackUsage)>,
    ) -> ImagePack {
        let mut images = BTreeMap::new();
        for (sc, mxc, usage) in entries {
            images.insert(
                sc.to_owned(),
                ImagePackEntry {
                    shortcode: sc.to_owned(),
                    mxc_uri: mxc.to_owned(),
                    body: None,
                    mime_type: Some("image/png".to_owned()),
                    width: Some(64),
                    height: Some(64),
                    size_bytes: Some(128),
                    usage,
                },
            );
        }
        ImagePack {
            state_key: state_key.to_owned(),
            display_name: Some(name.to_owned()),
            avatar_url: None,
            attribution: None,
            default_usage: ImagePackUsage::BOTH,
            images,
        }
    }

    #[test]
    fn shortcode_and_mxc_validation_rules() {
        assert!(validate_shortcode("ferris_01-ok").is_ok());
        assert!(validate_shortcode("A").is_ok());
        assert!(validate_shortcode("").is_err());
        assert!(validate_shortcode("has:colon").is_err());
        assert!(validate_shortcode("has space").is_err());
        assert!(validate_shortcode("🦀").is_err());
        assert!(validate_shortcode(&"a".repeat(65)).is_err());

        assert!(validate_mxc_uri("mxc://matrix.org/AbCdEf123").is_ok());
        assert!(validate_mxc_uri("https://matrix.org/a.png").is_err());
        assert!(validate_mxc_uri("mxc://matrix.org/").is_err());
        assert!(validate_mxc_uri("mxc://matrix.org/a/b").is_err());
        assert!(validate_mxc_uri("mxc://matrix.org/..").is_err());
        assert!(validate_mxc_uri("mxc://matrix.org/id with space").is_err());
    }

    #[test]
    fn parses_v119_and_msc2545_usage_inheritance_and_roundtrips() {
        let raw = json!({
            "pack": {
                "display_name": "Ratrix Pack",
                "usage": ["emoticon"]
            },
            "images": {
                "wave": {
                    "url": "mxc://hs/wave1",
                    "info": { "mimetype": "image/png", "w": 32, "h": 32, "size": 400 }
                },
                "big_sticker": {
                    "url": "mxc://hs/stk1",
                    "body": "Big Sticker",
                    "usage": ["sticker"]
                },
                "bad:key": {
                    "url": "mxc://hs/bad"
                },
                "bad_url": {
                    "url": "https://evil.example/a.png"
                }
            }
        });

        let parsed = parse_image_pack_json("".to_owned(), &raw).expect("valid pack");
        assert_eq!(parsed.display_name.as_deref(), Some("Ratrix Pack"));
        assert_eq!(parsed.default_usage, ImagePackUsage::EMOTICON_ONLY);
        assert_eq!(parsed.images.len(), 2);
        assert_eq!(parsed.images["wave"].usage, ImagePackUsage::EMOTICON_ONLY);
        assert_eq!(
            parsed.images["big_sticker"].usage,
            ImagePackUsage::STICKER_ONLY
        );

        let reserialized = serialize_image_pack_json(Some(&parsed));
        let reparsed = parse_image_pack_json("".to_owned(), &reserialized).expect("reparse");
        assert_eq!(parsed, reparsed);

        // Empty pack `{}` parses as `None` (deleted pack).
        assert!(parse_image_pack_json("".to_owned(), &json!({})).is_none());
    }

    #[test]
    fn space_inheritance_precedence_and_deterministic_state_key_ordering() {
        let spaces = vec![
            SpaceItem {
                id: "!grand:hs".to_owned(),
                code: "GR".to_owned(),
                name: "Grandparent".to_owned(),
                child_room_ids: vec!["!parent:hs".to_owned()],
                is_synthetic_dm_bucket: false,
            },
            SpaceItem {
                id: "!parent:hs".to_owned(),
                code: "PR".to_owned(),
                name: "Parent".to_owned(),
                child_room_ids: vec!["!child:hs".to_owned(), "!grand:hs".to_owned()], // includes cycle!
                is_synthetic_dm_bucket: false,
            },
        ];
        let rooms = vec![RoomItem {
            id: "!child:hs".to_owned(),
            space_id: "!parent:hs".to_owned(),
            name: "general".to_owned(),
            topic: String::new(),
            kind: RoomKind::Text,
            is_direct: false,
            dm_peer_mxid: None,
            is_encrypted: true,
            is_invited: false,
            unread_count: 0,
            active_participants: 0,
            last_activity_ts: None,
        }];

        let mut room_packs = BTreeMap::new();
        // Room has two packs: "" (default) and "zeta" — "" must outrank "zeta".
        let mut child_map = BTreeMap::new();
        child_map.insert(
            "zeta".to_owned(),
            make_pack(
                "zeta",
                "Room Zeta",
                vec![(
                    "collide",
                    "mxc://hs/room_zeta",
                    ImagePackUsage::EMOTICON_ONLY,
                )],
            ),
        );
        child_map.insert(
            "".to_owned(),
            make_pack(
                "",
                "Room Default",
                vec![
                    (
                        "collide",
                        "mxc://hs/room_default",
                        ImagePackUsage::EMOTICON_ONLY,
                    ),
                    (
                        "room_stk",
                        "mxc://hs/room_stk",
                        ImagePackUsage::STICKER_ONLY,
                    ),
                ],
            ),
        );
        room_packs.insert("!child:hs".to_owned(), child_map);

        // Parent space defines `:collide:` (overridden as emoticon by room, NOT overridden as sticker!),
        // plus `:parent_only:`.
        let mut parent_map = BTreeMap::new();
        parent_map.insert(
            "".to_owned(),
            make_pack(
                "",
                "Parent Pack",
                vec![
                    ("collide", "mxc://hs/parent_both", ImagePackUsage::BOTH),
                    (
                        "parent_only",
                        "mxc://hs/parent_only",
                        ImagePackUsage::EMOTICON_ONLY,
                    ),
                ],
            ),
        );
        room_packs.insert("!parent:hs".to_owned(), parent_map);

        // Grandparent defines `:parent_only:` (overridden by parent) + `:grand_only:`.
        let mut grand_map = BTreeMap::new();
        grand_map.insert(
            "".to_owned(),
            make_pack(
                "",
                "Grand Pack",
                vec![
                    (
                        "parent_only",
                        "mxc://hs/grand_shadowed",
                        ImagePackUsage::EMOTICON_ONLY,
                    ),
                    ("grand_only", "mxc://hs/grand_only", ImagePackUsage::BOTH),
                ],
            ),
        );
        room_packs.insert("!grand:hs".to_owned(), grand_map);

        // Account direct & referenced packs
        let mut account_packs = BTreeMap::new();
        account_packs.insert(
            "my_pack".to_owned(),
            make_pack(
                "my_pack",
                "My Account Pack",
                vec![
                    ("grand_only", "mxc://hs/acct_shadowed", ImagePackUsage::BOTH),
                    (
                        "acct_only",
                        "mxc://hs/acct_only",
                        ImagePackUsage::EMOTICON_ONLY,
                    ),
                ],
            ),
        );

        let mut ext_map = BTreeMap::new();
        ext_map.insert(
            "ext".to_owned(),
            make_pack(
                "ext",
                "External Ref",
                vec![(
                    "ext_only",
                    "mxc://hs/ext_only",
                    ImagePackUsage::STICKER_ONLY,
                )],
            ),
        );
        room_packs.insert("!ext_room:hs".to_owned(), ext_map);
        let account_pack_rooms = parse_account_pack_rooms_json(&json!({
            "rooms": { "!ext_room:hs": { "ext": {} } }
        }));

        let resolved = resolve_packs_for_room(
            "!child:hs",
            &spaces,
            &rooms,
            &room_packs,
            &account_packs,
            &account_pack_rooms,
        );

        // Emoticon precedence assertions
        assert_eq!(
            resolved.emoticons["collide"].entry.mxc_uri,
            "mxc://hs/room_default"
        );
        assert_eq!(
            resolved.emoticons["parent_only"].entry.mxc_uri,
            "mxc://hs/parent_only"
        );
        assert_eq!(
            resolved.emoticons["grand_only"].entry.mxc_uri,
            "mxc://hs/grand_only"
        );
        assert_eq!(
            resolved.emoticons["acct_only"].entry.mxc_uri,
            "mxc://hs/acct_only"
        );

        // Room emoticon `:collide:` never shadows Parent Space sticker `:collide:`!
        assert_eq!(
            resolved.stickers["collide"].entry.mxc_uri,
            "mxc://hs/parent_both"
        );
        assert_eq!(
            resolved.stickers["room_stk"].entry.mxc_uri,
            "mxc://hs/room_stk"
        );
        assert_eq!(
            resolved.stickers["ext_only"].entry.mxc_uri,
            "mxc://hs/ext_only"
        );

        // Pack order: Room("") -> Room("zeta") -> Space(depth 1) -> Space(depth 2) -> AccountDirect -> AccountRef
        assert_eq!(resolved.packs.len(), 6);
        assert!(
            matches!(resolved.packs[0].scope, PackScope::Room { .. })
                && resolved.packs[0].state_key.is_empty()
        );
        assert!(
            matches!(resolved.packs[1].scope, PackScope::Room { .. })
                && resolved.packs[1].state_key == "zeta"
        );
        assert!(matches!(
            resolved.packs[2].scope,
            PackScope::Space { depth: 1, .. }
        ));
        assert!(matches!(
            resolved.packs[3].scope,
            PackScope::Space { depth: 2, .. }
        ));
        assert!(matches!(resolved.packs[4].scope, PackScope::AccountDirect));
        assert!(matches!(
            resolved.packs[5].scope,
            PackScope::AccountReferenced { .. }
        ));

        // Verify `[OVERRIDDEN]` flag on shadowed Room("zeta") entry
        assert!(resolved.packs[1].entries[0].overridden_for_emoticon);
    }

    #[test]
    fn html_emote_extraction_and_outbound_generation() {
        let html = r#"hi <img data-mx-emoticon src="mxc://hs/ferris1" alt=":ferris:" height="32" /> &amp; <img src="https://bad/x.png" alt=":bad:" />"#;
        let extracted = extract_html_inline_emotes(html);
        assert_eq!(extracted.len(), 1);
        assert_eq!(extracted["ferris"], "mxc://hs/ferris1");

        let pack = make_pack(
            "",
            "Test",
            vec![("ferris", "mxc://hs/ferris1", ImagePackUsage::EMOTICON_ONLY)],
        );
        let mut rp = BTreeMap::new();
        rp.insert("!r:hs".to_owned(), BTreeMap::from([("".to_owned(), pack)]));
        let resolved =
            resolve_packs_for_room("!r:hs", &[], &[], &rp, &BTreeMap::new(), &BTreeMap::new());

        assert!(
            build_formatted_emote_html("std::sync::Arc :unknown:", &resolved.emoticons).is_none()
        );
        let out_html =
            build_formatted_emote_html("Look <tag> :ferris: & std::sync::Arc", &resolved.emoticons)
                .expect("should emit html");
        assert!(out_html.contains("&lt;tag&gt;"));
        assert!(out_html.contains("data-mx-emoticon src=\"mxc://hs/ferris1\" alt=\":ferris:\""));
        assert!(out_html.contains("std::sync::Arc"));
    }
}
