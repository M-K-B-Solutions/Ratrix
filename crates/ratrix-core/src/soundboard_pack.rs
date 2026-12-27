//! Pure MSC4577 (`m.room.soundboard` / `m.soundboard.rooms`) parser, validator,
//! and Space-to-child-room inheritance resolver.
//!
//! Zero `matrix-sdk` or async imports live here so all inheritance rules,
//! shortcode/MXC validation, and MIME checks are unit-tested deterministically.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

use crate::{
    domain::{RoomItem, SpaceItem},
    image_pack::{validate_mxc_uri, validate_shortcode, PackScope},
};

/// MSC4577 room/Space state event type storing soundboard clips.
pub const ROOM_SOUNDBOARD_EVENT_TYPE: &str = "m.room.soundboard";

/// MSC4577 user account data event referencing soundboard packs from other rooms.
pub const ACCOUNT_SOUNDBOARD_ROOMS_EVENT_TYPE: &str = "m.soundboard.rooms";

/// Maximum compressed audio upload size for a soundboard clip (`2 MiB`).
pub const MAX_SOUNDBOARD_UPLOAD_BYTES: usize = 2 * 1024 * 1024;

/// Single soundboard clip entry inside an `m.room.soundboard` state event.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SoundboardClipEntry {
    pub shortcode: String,
    pub mxc_uri: String,
    pub body: Option<String>,
    pub mime_type: Option<String>,
    pub size_bytes: Option<u64>,
    pub duration_ms: Option<u64>,
}

/// Parsed `m.room.soundboard` pack payload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SoundboardPack {
    pub state_key: String,
    pub display_name: Option<String>,
    pub attribution: Option<String>,
    pub sounds: BTreeMap<String, SoundboardClipEntry>,
}

impl SoundboardPack {
    /// Human-readable pack title falling back to `state_key` or `"DEFAULT SOUNDBOARD"`.
    pub fn effective_title(&self) -> String {
        if let Some(ref name) = self.display_name {
            let trimmed = name.trim();
            if !trimmed.is_empty() {
                return trimmed.to_owned();
            }
        }
        if self.state_key.is_empty() {
            "DEFAULT SOUNDBOARD".to_owned()
        } else {
            self.state_key.clone()
        }
    }
}

/// Single resolved soundboard clip paired with its origin scope and override status.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolvedSoundboardClip {
    pub entry: SoundboardClipEntry,
    pub scope: PackScope,
    pub state_key: String,
    pub pack_name: String,
    pub overridden: bool,
}

/// Ordered view of a single soundboard pack resolved for a target room.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolvedSoundboardPackView {
    pub scope: PackScope,
    pub state_key: String,
    pub display_name: String,
    pub attribution: Option<String>,
    pub entries: Vec<ResolvedSoundboardClip>,
}

/// Complete deterministic MSC4577 soundboard resolution for a target room.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolvedRoomSoundboard {
    /// Applicable packs sorted from highest precedence to lowest precedence.
    pub packs: Vec<ResolvedSoundboardPackView>,
    /// Winning clips keyed by shortcode.
    pub clips: BTreeMap<String, ResolvedSoundboardClip>,
}

/// Validates an audio MIME type supported by Ratrix's soundboard decoder pipeline.
pub fn validate_soundboard_audio_mime(mime_type: &str) -> Result<(), String> {
    let base = mime_type
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    match base.as_str() {
        "audio/ogg"
        | "audio/opus"
        | "audio/vorbis"
        | "audio/wav"
        | "audio/x-wav"
        | "audio/wave"
        | "audio/mpeg"
        | "audio/mp3"
        | "audio/flac"
        | "audio/x-flac" => Ok(()),
        _ => Err(format!(
            "Unsupported soundboard audio MIME `{mime_type}`. Supported: OGG (Opus/Vorbis), WAV, MP3, FLAC."
        )),
    }
}

/// Best-effort magic-byte audio MIME sniffer for downloaded `mxc://` blobs.
pub fn sniff_audio_mime(bytes: &[u8]) -> Option<&'static str> {
    if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WAVE" {
        Some("audio/wav")
    } else if bytes.starts_with(b"fLaC") {
        Some("audio/flac")
    } else if bytes.starts_with(b"OggS") {
        Some("audio/ogg")
    } else if bytes.starts_with(b"ID3")
        || (bytes.len() >= 2 && bytes[0] == 0xFF && (bytes[1] & 0xE0) == 0xE0)
    {
        Some("audio/mpeg")
    } else {
        None
    }
}

/// Parses raw JSON content of an MSC4577 `m.room.soundboard` state event.
///
/// Returns `None` when empty or `{}` (redacted / deleted pack).
pub fn parse_soundboard_pack_json(state_key: String, content: &Value) -> Option<SoundboardPack> {
    let obj = content.as_object()?;
    let sounds_obj = obj.get("sounds")?.as_object()?;
    if sounds_obj.is_empty() {
        return None;
    }

    let pack_obj = obj.get("pack").and_then(Value::as_object);
    let display_name = pack_obj
        .and_then(|p| p.get("display_name"))
        .and_then(Value::as_str)
        .map(str::to_owned);
    let attribution = pack_obj
        .and_then(|p| p.get("attribution"))
        .and_then(Value::as_str)
        .map(str::to_owned);

    let mut sounds = BTreeMap::new();
    for (shortcode, raw_sound) in sounds_obj {
        if validate_shortcode(shortcode).is_err() {
            continue;
        }
        let Some(sound_obj) = raw_sound.as_object() else {
            continue;
        };
        let Some(url) = sound_obj.get("url").and_then(Value::as_str) else {
            continue;
        };
        if validate_mxc_uri(url).is_err() {
            continue;
        }

        let body = sound_obj
            .get("body")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let info_obj = sound_obj.get("info").and_then(Value::as_object);
        let mime_type = info_obj
            .and_then(|i| i.get("mimetype"))
            .and_then(Value::as_str)
            .map(str::to_owned);
        let size_bytes = info_obj.and_then(|i| i.get("size")).and_then(Value::as_u64);
        let duration_ms = info_obj
            .and_then(|i| i.get("duration"))
            .and_then(Value::as_u64);

        sounds.insert(
            shortcode.clone(),
            SoundboardClipEntry {
                shortcode: shortcode.clone(),
                mxc_uri: url.to_owned(),
                body,
                mime_type,
                size_bytes,
                duration_ms,
            },
        );
    }

    if sounds.is_empty() {
        return None;
    }

    Some(SoundboardPack {
        state_key,
        display_name,
        attribution,
        sounds,
    })
}

/// Serializes a [`SoundboardPack`] (or `None` -> `{}`) into MSC4577 `m.room.soundboard` JSON.
pub fn serialize_soundboard_pack_json(pack: Option<&SoundboardPack>) -> Value {
    let Some(pack) = pack else {
        return json!({});
    };
    if pack.sounds.is_empty() {
        return json!({});
    }

    let mut sounds_map = Map::new();
    for (shortcode, entry) in &pack.sounds {
        let mut entry_obj = Map::new();
        entry_obj.insert("url".to_owned(), Value::String(entry.mxc_uri.clone()));
        if let Some(ref body) = entry.body {
            let trimmed = body.trim();
            if !trimmed.is_empty() {
                entry_obj.insert("body".to_owned(), Value::String(trimmed.to_owned()));
            }
        }

        let mut info_obj = Map::new();
        if let Some(ref mime) = entry.mime_type {
            info_obj.insert("mimetype".to_owned(), Value::String(mime.clone()));
        }
        if let Some(sz) = entry.size_bytes {
            info_obj.insert("size".to_owned(), json!(sz));
        }
        if let Some(dur) = entry.duration_ms {
            info_obj.insert("duration".to_owned(), json!(dur));
        }
        if !info_obj.is_empty() {
            entry_obj.insert("info".to_owned(), Value::Object(info_obj));
        }

        sounds_map.insert(shortcode.clone(), Value::Object(entry_obj));
    }

    let mut pack_meta = Map::new();
    if let Some(ref name) = pack.display_name {
        if !name.trim().is_empty() {
            pack_meta.insert("display_name".to_owned(), Value::String(name.clone()));
        }
    }
    if let Some(ref attr) = pack.attribution {
        if !attr.trim().is_empty() {
            pack_meta.insert("attribution".to_owned(), Value::String(attr.clone()));
        }
    }

    let mut root = Map::new();
    root.insert("sounds".to_owned(), Value::Object(sounds_map));
    if !pack_meta.is_empty() {
        root.insert("pack".to_owned(), Value::Object(pack_meta));
    }
    Value::Object(root)
}

/// Parses Matrix `m.soundboard.rooms` global account data (`{ rooms: { "!room": { "key": {} } } }`).
pub fn parse_account_soundboard_rooms_json(content: &Value) -> BTreeMap<String, BTreeSet<String>> {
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

/// Resolves all applicable MSC4577 soundboard packs for `room_id` using deterministic precedence:
/// `Room > Parent Space (depth 1) > Ancestor Space (depth 2+) > Account Room Ref`,
/// tie-broken lexicographically by `(origin_id, state_key)`.
pub fn resolve_soundboard_for_room(
    room_id: &str,
    spaces: &[SpaceItem],
    rooms: &[RoomItem],
    room_soundboards: &BTreeMap<String, BTreeMap<String, SoundboardPack>>,
    account_soundboard_rooms: &BTreeMap<String, BTreeSet<String>>,
) -> ResolvedRoomSoundboard {
    if room_id.is_empty() {
        return ResolvedRoomSoundboard::default();
    }

    let mut candidates: Vec<(PackScope, &SoundboardPack)> = Vec::new();

    if let Some(packs) = room_soundboards.get(room_id) {
        for pack in packs.values() {
            candidates.push((
                PackScope::Room {
                    room_id: room_id.to_owned(),
                },
                pack,
            ));
        }
    }

    let mut visited_nodes: BTreeSet<String> = BTreeSet::new();
    visited_nodes.insert(room_id.to_owned());
    let mut queue: VecDeque<(String, usize)> = VecDeque::new();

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
        if let Some(packs) = room_soundboards.get(&space_id) {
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

    for (ref_room_id, state_keys) in account_soundboard_rooms {
        if visited_nodes.contains(ref_room_id) {
            continue;
        }
        if let Some(packs) = room_soundboards.get(ref_room_id) {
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

    candidates.sort_by(|(sa, pa), (sb, pb)| {
        sa.tier_rank()
            .cmp(&sb.tier_rank())
            .then_with(|| sa.space_depth().cmp(&sb.space_depth()))
            .then_with(|| sa.origin_id().cmp(sb.origin_id()))
            .then_with(|| pa.state_key.cmp(&pb.state_key))
    });

    let mut clips: BTreeMap<String, ResolvedSoundboardClip> = BTreeMap::new();
    let mut packs_out: Vec<ResolvedSoundboardPackView> = Vec::with_capacity(candidates.len());

    for (scope, pack) in candidates {
        let pack_name = pack.effective_title();
        let mut entries_out = Vec::with_capacity(pack.sounds.len());

        for entry in pack.sounds.values() {
            let mut resolved = ResolvedSoundboardClip {
                entry: entry.clone(),
                scope: scope.clone(),
                state_key: pack.state_key.clone(),
                pack_name: pack_name.clone(),
                overridden: false,
            };

            if clips.contains_key(&entry.shortcode) {
                resolved.overridden = true;
            } else {
                clips.insert(entry.shortcode.clone(), resolved.clone());
            }
            entries_out.push(resolved);
        }

        packs_out.push(ResolvedSoundboardPackView {
            scope,
            state_key: pack.state_key.clone(),
            display_name: pack_name,
            attribution: pack.attribution.clone(),
            entries: entries_out,
        });
    }

    ResolvedRoomSoundboard {
        packs: packs_out,
        clips,
    }
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, BTreeSet};

    use serde_json::json;

    use super::*;
    use crate::domain::RoomKind;

    fn make_sound_pack(state_key: &str, name: &str, entries: Vec<(&str, &str)>) -> SoundboardPack {
        let mut sounds = BTreeMap::new();
        for (sc, mxc) in entries {
            sounds.insert(
                sc.to_owned(),
                SoundboardClipEntry {
                    shortcode: sc.to_owned(),
                    mxc_uri: mxc.to_owned(),
                    body: Some(sc.to_owned()),
                    mime_type: Some("audio/ogg".to_owned()),
                    size_bytes: Some(4096),
                    duration_ms: Some(1200),
                },
            );
        }
        SoundboardPack {
            state_key: state_key.to_owned(),
            display_name: Some(name.to_owned()),
            attribution: None,
            sounds,
        }
    }

    #[test]
    fn soundboard_pack_json_roundtrip_and_strict_filtering() {
        let raw = json!({
            "pack": {
                "display_name": "Airhorns",
                "attribution": "@alice:localhost"
            },
            "sounds": {
                "airhorn": {
                    "url": "mxc://localhost:8008/horn1",
                    "body": "Classic Airhorn",
                    "info": { "mimetype": "audio/ogg", "size": 12345, "duration": 1800 }
                },
                "bad:colon": {
                    "url": "mxc://localhost:8008/bad1"
                },
                "traversal": {
                    "url": "mxc://localhost:8008/../etc/passwd"
                },
                "http_bad": {
                    "url": "https://evil.example/a.ogg"
                }
            }
        });

        let parsed = parse_soundboard_pack_json("default".to_owned(), &raw).expect("valid pack");
        assert_eq!(parsed.effective_title(), "Airhorns");
        assert_eq!(parsed.sounds.len(), 1);
        let horn = &parsed.sounds["airhorn"];
        assert_eq!(horn.mxc_uri, "mxc://localhost:8008/horn1");
        assert_eq!(horn.duration_ms, Some(1800));

        let serialized = serialize_soundboard_pack_json(Some(&parsed));
        let reparsed =
            parse_soundboard_pack_json("default".to_owned(), &serialized).expect("reparse");
        assert_eq!(reparsed, parsed);

        assert!(parse_soundboard_pack_json("".to_owned(), &json!({})).is_none());
        assert_eq!(serialize_soundboard_pack_json(None), json!({}));
    }

    #[test]
    fn space_inheritance_precedence_and_cycle_safety() {
        let spaces = vec![
            SpaceItem {
                id: "!root:hs".to_owned(),
                code: "RT".to_owned(),
                name: "Root".to_owned(),
                child_room_ids: vec!["!sub:hs".to_owned()],
                is_synthetic_dm_bucket: false,
            },
            SpaceItem {
                id: "!sub:hs".to_owned(),
                code: "SB".to_owned(),
                name: "Sub".to_owned(),
                // Cyclic link back to !root:hs must not infinite-loop.
                child_room_ids: vec!["!root:hs".to_owned(), "!voice:hs".to_owned()],
                is_synthetic_dm_bucket: false,
            },
        ];
        let rooms = vec![RoomItem {
            id: "!voice:hs".to_owned(),
            space_id: "!sub:hs".to_owned(),
            name: "voice".to_owned(),
            topic: String::new(),
            kind: RoomKind::Voice,
            is_direct: false,
            dm_peer_mxid: None,
            is_encrypted: true,
            is_invited: false,
            unread_count: 0,
            active_participants: 0,
            last_activity_ts: None,
        }];

        let mut room_soundboards = BTreeMap::new();
        room_soundboards.insert(
            "!voice:hs".to_owned(),
            [(
                "".to_owned(),
                make_sound_pack("", "Room SFX", vec![("horn", "mxc://hs/room_horn")]),
            )]
            .into_iter()
            .collect(),
        );
        room_soundboards.insert(
            "!sub:hs".to_owned(),
            [(
                "".to_owned(),
                make_sound_pack(
                    "",
                    "Sub Space SFX",
                    vec![("horn", "mxc://hs/sub_horn"), ("clap", "mxc://hs/sub_clap")],
                ),
            )]
            .into_iter()
            .collect(),
        );
        room_soundboards.insert(
            "!root:hs".to_owned(),
            [(
                "".to_owned(),
                make_sound_pack(
                    "",
                    "Root Space SFX",
                    vec![("clap", "mxc://hs/root_clap"), ("boop", "mxc://hs/boop")],
                ),
            )]
            .into_iter()
            .collect(),
        );

        let acct_refs = [(
            "!other:hs".to_owned(),
            ["shared".to_owned()].into_iter().collect::<BTreeSet<_>>(),
        )]
        .into_iter()
        .collect();
        room_soundboards.insert(
            "!other:hs".to_owned(),
            [(
                "shared".to_owned(),
                make_sound_pack("shared", "Other", vec![("ding", "mxc://hs/ding")]),
            )]
            .into_iter()
            .collect(),
        );

        let resolved = resolve_soundboard_for_room(
            "!voice:hs",
            &spaces,
            &rooms,
            &room_soundboards,
            &acct_refs,
        );
        assert_eq!(resolved.clips["horn"].entry.mxc_uri, "mxc://hs/room_horn");
        assert_eq!(resolved.clips["clap"].entry.mxc_uri, "mxc://hs/sub_clap");
        assert_eq!(resolved.clips["boop"].entry.mxc_uri, "mxc://hs/boop");
        assert_eq!(resolved.clips["ding"].entry.mxc_uri, "mxc://hs/ding");
    }

    #[test]
    fn audio_mime_validation_and_magic_sniffing() {
        assert!(validate_soundboard_audio_mime("audio/ogg; codecs=opus").is_ok());
        assert!(validate_soundboard_audio_mime("audio/wav").is_ok());
        assert!(validate_soundboard_audio_mime("audio/mpeg").is_ok());
        assert!(validate_soundboard_audio_mime("audio/flac").is_ok());
        assert!(validate_soundboard_audio_mime("image/png").is_err());

        assert_eq!(sniff_audio_mime(b"OggS\x00\x02"), Some("audio/ogg"));
        assert_eq!(
            sniff_audio_mime(b"RIFF\x24\x00\x00\x00WAVE"),
            Some("audio/wav")
        );
        assert_eq!(sniff_audio_mime(b"fLaC\x00\x00"), Some("audio/flac"));
        assert_eq!(sniff_audio_mime(b"ID3\x04\x00"), Some("audio/mpeg"));
        assert_eq!(sniff_audio_mime(b"PNG"), None);
    }
}
