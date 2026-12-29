//! Pure MSC4143 membership focus election, `lk-jwt-service` schemas, and per-participant
//! LiveKit E2EE key-ring management (`vodozemac` Olm `to_device` key distribution + late-joiner buffering).

use std::collections::{BTreeMap, BTreeSet};

use base64::Engine;
use serde::{Deserialize, Serialize};
use zeroize::{Zeroize, Zeroizing};

use crate::error::RtcValidationError;

/// Decoded media key pair `(key_index, key_bytes)` stored with zeroize protection.
pub type DecodedMediaKey = (u8, Zeroizing<Vec<u8>>);

/// Canonical remote peer device tuple `(user_id, device_id)`.
pub type PeerDeviceId = (String, String);

/// Result of reconciling MSC4143 membership: `(newly_joined, left_peers)`.
pub type PeerReconcileDiff = (Vec<PeerDeviceId>, Vec<PeerDeviceId>);

/// Matrix state event type for MatrixRTC call membership (MSC3401 / MSC4143).
pub const CALL_MEMBER_EVENT_TYPE: &str = "org.matrix.msc3401.call.member";

/// Encrypted to-device event type used by MatrixRTC / Element Call for per-participant media keys.
pub const ENCRYPTION_KEYS_TO_DEVICE_TYPE: &str = "io.element.call.encryption_keys";

/// Alternative standardized to-device event type alias for call encryption keys.
pub const ALT_ENCRYPTION_KEYS_TO_DEVICE_TYPE: &str = "m.call.encryption_keys";

/// Alternative Matrix namespace alias used by some clients (e.g. Zam / older MSC4143 builds).
pub const ORG_ENCRYPTION_KEYS_TO_DEVICE_TYPE: &str = "org.matrix.call.encryption_keys";

/// Stabilized MSC4143/MSC4310 MatrixRTC per-member encryption key to-device event type.
pub const RTC_ENCRYPTION_KEY_TO_DEVICE_TYPE: &str = "m.rtc.encryption_key";

/// Returns `true` when `ev_type` is a recognized MatrixRTC encryption-keys to-device event type.
#[inline]
pub fn is_encryption_keys_to_device_type(ev_type: &str) -> bool {
    matches!(
        ev_type,
        ENCRYPTION_KEYS_TO_DEVICE_TYPE
            | ALT_ENCRYPTION_KEYS_TO_DEVICE_TYPE
            | ORG_ENCRYPTION_KEYS_TO_DEVICE_TYPE
            | RTC_ENCRYPTION_KEY_TO_DEVICE_TYPE
    )
}

/// Room-scoped call identifier per MSC3401/MSC4143 (`""` = room call).
pub const ROOM_CALL_ID: &str = "";

/// Default MatrixRTC slot ID for room-scoped calls (`m.call#ROOM`) expected by MSC4195 `/sfu/get`.
pub const DEFAULT_MATRIX_RTC_SLOT_ID: &str = "m.call#ROOM";

/// Maximum LiveKit `KeyProviderOptions::key_ring_size` accepted by `livekit 0.13` / `libwebrtc`
/// (accepts remote peer key indices `0..=254`).
pub const LIVEKIT_KEY_RING_SIZE: u8 = 255;

/// Local ratcheting modulus aligned with LiveKit's default 16-slot ring (`0..=15`) so
/// remote peers using default `KeyProviderOptions` never reject our ratcheted keys.
pub const LOCAL_E2EE_KEY_RING_SIZE: u8 = 16;

/// Upper bound on media keys accepted inside a single `io.element.call.encryption_keys` event.
pub const MAX_ENCRYPTION_KEYS_PER_PAYLOAD: usize = 16;

/// LiveKit SFU focus advertised via MSC4143 `/rtc/transports`, `.well-known`, or `m.call.member`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct LivekitFocusSpec {
    #[serde(rename = "livekit_alias")]
    pub alias: String,
    #[serde(rename = "livekit_service_url")]
    pub service_url: String,
}

/// Normalized MatrixRTC member record parsed from `org.matrix.msc3401.call.member`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CallMemberRecord {
    pub user_id: String,
    pub device_id: String,
    pub state_key: String,
    pub created_ts_ms: u64,
    pub expires_ms: u64,
    pub foci_preferred: Vec<LivekitFocusSpec>,
}

impl CallMemberRecord {
    #[inline]
    pub fn is_expired(&self, now_ms: u64) -> bool {
        now_ms > self.created_ts_ms.saturating_add(self.expires_ms)
    }

    #[inline]
    pub fn peer_key(&self) -> (String, String) {
        (self.user_id.clone(), self.device_id.clone())
    }
}

/// Formats the deterministic MSC4143 state key for a device membership (`_{user_id}_{device_id}_m.call`).
#[inline]
pub fn format_call_member_state_key(user_id: &str, device_id: &str) -> String {
    format!("_{user_id}_{device_id}_m.call")
}

/// Extracts `device_id` from an MSC4143/MSC3401 per-device `m.call.member` state key such as
/// `_{user_id}_{device_id}_m.call`, `_{user_id}_{device_id}`, `{user_id}_{device_id}_m.call`,
/// or `{user_id}_{device_id}` when `content.device_id` is omitted.
pub fn parse_call_member_state_key_device_id(sender: &str, state_key: &str) -> Option<String> {
    if sender.is_empty() {
        return None;
    }
    let stripped = state_key.strip_prefix('_').unwrap_or(state_key);
    let after_sender = stripped.strip_prefix(sender)?.strip_prefix('_')?;
    let device_part = if let Some(idx) = after_sender.find("_m.") {
        &after_sender[..idx]
    } else {
        after_sender
    };
    if device_part.is_empty() || device_part.trim() != device_part {
        return None;
    }
    Some(device_part.to_owned())
}

/// Canonical SFU identity string (`{user_id}:{device_id}`) used by `lk-jwt-service` and E2EE key rings.
#[inline]
pub fn derive_sfu_identity(user_id: &str, device_id: &str) -> String {
    format!("{user_id}:{device_id}")
}

/// Parses a LiveKit participant identity (`@user:hs[:port]:DEVICE` or `@user:hs[:port]_DEVICE`)
/// into `(user_id, device_id)`.
pub fn parse_sfu_identity(identity: &str) -> Option<(String, String)> {
    if !identity.starts_with('@') {
        return None;
    }
    if let Some((user_part, dev_part)) = identity.rsplit_once(':') {
        // Matrix user IDs always contain at least `@localpart:domain`; if `user_part` still has `:`
        // then `dev_part` is the trailing `:DEVICE_ID` segment (unless `dev_part` is strictly a port).
        if user_part.contains(':')
            && !dev_part.is_empty()
            && !dev_part.chars().all(|c| c.is_ascii_digit())
        {
            return Some((user_part.to_owned(), dev_part.to_owned()));
        }
    }
    if let Some((user_part, dev_part)) = identity.rsplit_once('_') {
        if user_part.contains(':') && !dev_part.is_empty() {
            return Some((user_part.to_owned(), dev_part.to_owned()));
        }
    }
    None
}

/// Resolves the authoritative membership creation timestamp in milliseconds.
///
/// Prefers the homeserver-stamped `origin_server_ts` whenever present (`> 0`) so a remote
/// sender cannot forge an artificially small `created_ts` to hijack `oldest_membership` focus election.
#[inline]
pub fn resolve_authoritative_member_created_ts(
    origin_ts_ms: u64,
    client_created_ts_ms: Option<u64>,
) -> u64 {
    if origin_ts_ms > 0 {
        origin_ts_ms
    } else {
        client_created_ts_ms.unwrap_or(0)
    }
}

fn is_explicit_loopback_host(host: &str) -> bool {
    host.eq_ignore_ascii_case("localhost") || host == "127.0.0.1" || host == "[::1]"
}

fn extract_validated_authority_host(authority: &str) -> Option<&str> {
    if authority.is_empty() || authority.contains('@') {
        return None;
    }
    if let Some(after_bracket) = authority.strip_prefix('[') {
        let (inner, rest) = after_bracket.split_once(']')?;
        if inner.is_empty() {
            return None;
        }
        if !rest.is_empty() {
            let port_str = rest.strip_prefix(':')?;
            if port_str.is_empty() || !port_str.chars().all(|c| c.is_ascii_digit()) {
                return None;
            }
        }
        let end = inner.len() + 2;
        Some(&authority[..end])
    } else {
        let (host, port_opt) = match authority.split_once(':') {
            Some((h, p)) => (h, Some(p)),
            None => (authority, None),
        };
        if host.is_empty() {
            return None;
        }
        if let Some(port_str) = port_opt {
            if port_str.is_empty() || !port_str.chars().all(|c| c.is_ascii_digit()) {
                return None;
            }
        }
        Some(host)
    }
}

fn validate_livekit_url(raw: &str, allow_ws_schemes: bool) -> bool {
    let trimmed = raw.trim();
    if trimmed.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return false;
    }
    let (rest, requires_loopback) = if let Some(r) = trimmed.strip_prefix("https://") {
        (r, false)
    } else if let Some(r) = trimmed.strip_prefix("http://") {
        (r, true)
    } else if allow_ws_schemes {
        if let Some(r) = trimmed.strip_prefix("wss://") {
            (r, false)
        } else if let Some(r) = trimmed.strip_prefix("ws://") {
            (r, true)
        } else {
            return false;
        }
    } else {
        return false;
    };

    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let Some(host) = extract_validated_authority_host(authority) else {
        return false;
    };
    !requires_loopback || is_explicit_loopback_host(host)
}

/// Validates that a LiveKit focus `service_url` uses `https://`, or plaintext `http://` strictly
/// on explicit loopback (`localhost`, `127.0.0.1`, `[::1]`). Rejects `ws://`, `wss://`, and
/// non-loopback `http://` URLs.
pub fn is_valid_livekit_service_url(raw: &str) -> bool {
    validate_livekit_url(raw, false)
}

/// Validates a LiveKit SFU WebSocket/HTTP URL returned by `lk-jwt-service` (`wss://`/`https://`,
/// or `ws://`/`http://` strictly on explicit loopback).
pub fn is_valid_livekit_sfu_url(raw: &str) -> bool {
    validate_livekit_url(raw, true)
}

/// Extracts only a safe uppercase ASCII Matrix `errcode` (e.g. `M_BAD_JSON`) from an upstream
/// JSON error body so raw error bodies reflecting OpenID tokens are never logged or surfaced.
pub fn extract_safe_matrix_errcode(body: &str) -> Option<String> {
    let val: serde_json::Value = serde_json::from_str(body).ok()?;
    let code = val.get("errcode")?.as_str()?.trim();
    if code.is_empty()
        || code.len() > 64
        || !code
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
    {
        return None;
    }
    Some(code.to_owned())
}

fn is_loopback_server_name(server_name: &str) -> bool {
    let trimmed = server_name.trim();
    if trimmed.starts_with("[::1]") {
        return true;
    }
    let host = trimmed.split(':').next().unwrap_or("").trim();
    host.eq_ignore_ascii_case("localhost") || host == "127.0.0.1"
}

/// Builds ordered `.well-known/matrix/client` candidate URLs for MSC4143 focus discovery:
/// 1. `<scheme>://<user_server_name>/.well-known/matrix/client` (`http://` only for `localhost`/`127.0.0.1`)
/// 2. `<homeserver_url>/.well-known/matrix/client` (deduplicated)
pub fn build_well_known_client_urls(
    user_server_name: Option<&str>,
    homeserver_url: &str,
) -> Vec<String> {
    let mut urls = Vec::with_capacity(2);
    if let Some(raw_sn) = user_server_name {
        let server = raw_sn.trim().trim_end_matches('/');
        if !server.is_empty() {
            let candidate = if server.starts_with("https://") || server.starts_with("http://") {
                format!("{server}/.well-known/matrix/client")
            } else {
                let scheme = if is_loopback_server_name(server) {
                    "http"
                } else {
                    "https"
                };
                format!("{scheme}://{server}/.well-known/matrix/client")
            };
            urls.push(candidate);
        }
    }

    let hs = homeserver_url.trim().trim_end_matches('/');
    if !hs.is_empty() {
        let hs_candidate = format!("{hs}/.well-known/matrix/client");
        if !urls.iter().any(|existing| existing == &hs_candidate) {
            urls.push(hs_candidate);
        }
    }

    urls
}

/// Parses LiveKit SFU foci from a `.well-known/matrix/client` JSON payload, supporting
/// `"org.matrix.msc4143.rtc_foci"`, stable `"rtc_foci"`, and `"m.rtc_foci"`.
pub fn parse_well_known_livekit_foci(json: &serde_json::Value) -> Vec<LivekitFocusSpec> {
    parse_livekit_foci_from_keys(
        json,
        &["org.matrix.msc4143.rtc_foci", "rtc_foci", "m.rtc_foci"],
    )
}

/// Parses LiveKit SFU foci from an MSC4143 `/rtc/transports` JSON response, supporting
/// `"rtc_transports"` and `"foci"`.
pub fn parse_rtc_transports_json(json: &serde_json::Value) -> Vec<LivekitFocusSpec> {
    parse_livekit_foci_from_keys(json, &["rtc_transports", "foci"])
}

fn parse_livekit_foci_from_keys(json: &serde_json::Value, keys: &[&str]) -> Vec<LivekitFocusSpec> {
    let mut foci = Vec::new();
    for key in keys {
        let Some(arr) = json.get(*key).and_then(|v| v.as_array()) else {
            continue;
        };
        for item in arr {
            let kind = item.get("type").and_then(|v| v.as_str()).unwrap_or("");
            if kind != "livekit" {
                continue;
            }
            let url = item
                .get("livekit_service_url")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .unwrap_or("");
            if !is_valid_livekit_service_url(url) {
                continue;
            }
            let alias = item
                .get("livekit_alias")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .unwrap_or("")
                .to_owned();
            if !foci
                .iter()
                .any(|existing: &LivekitFocusSpec| existing.service_url == url)
            {
                foci.push(LivekitFocusSpec {
                    alias,
                    service_url: url.to_owned(),
                });
            }
        }
    }
    foci
}

/// Returns `true` when an MSC4140 `/delayed_event` HTTP response indicates the homeserver
/// disables or does not implement delayed events (`403 Forbidden` / `M_FORBIDDEN`,
/// `404 Not Found` / `M_UNRECOGNIZED`, `400`, `501`, or `M_UNSUPPORTED`).
pub fn is_msc4140_unsupported_response(status_code: u16, err_body: &str) -> bool {
    matches!(status_code, 400 | 403 | 404 | 501)
        || err_body.contains("M_UNRECOGNIZED")
        || err_body.contains("M_UNSUPPORTED")
        || err_body.contains("M_FORBIDDEN")
}

/// Elects the active LiveKit focus using MSC4143 `oldest_membership`:
/// 1. Filter to non-expired memberships that advertise at least one valid LiveKit focus.
/// 2. Pick the oldest `(created_ts_ms, user_id, device_id)` and use its first valid `foci_preferred`.
/// 3. If no active member exists yet, fall back to our own discovered focus with `alias = room_id`.
pub fn elect_active_focus(
    members: &[CallMemberRecord],
    own_discovered: &[LivekitFocusSpec],
    room_id: &str,
    now_ms: u64,
) -> Option<LivekitFocusSpec> {
    let mut active: Vec<&CallMemberRecord> = members
        .iter()
        .filter(|m| {
            !m.is_expired(now_ms)
                && m.foci_preferred
                    .iter()
                    .any(|f| is_valid_livekit_service_url(&f.service_url))
        })
        .collect();
    active.sort_by(|a, b| {
        a.created_ts_ms
            .cmp(&b.created_ts_ms)
            .then_with(|| a.user_id.cmp(&b.user_id))
            .then_with(|| a.device_id.cmp(&b.device_id))
    });

    if let Some(oldest) = active.first() {
        if let Some(focus) = oldest
            .foci_preferred
            .iter()
            .find(|f| is_valid_livekit_service_url(&f.service_url))
        {
            return Some(LivekitFocusSpec {
                alias: if focus.alias.is_empty() {
                    room_id.to_owned()
                } else {
                    focus.alias.clone()
                },
                service_url: focus.service_url.trim().to_owned(),
            });
        }
    }

    own_discovered
        .iter()
        .find(|f| is_valid_livekit_service_url(&f.service_url))
        .map(|f| LivekitFocusSpec {
            alias: if f.alias.is_empty() {
                room_id.to_owned()
            } else {
                f.alias.clone()
            },
            service_url: f.service_url.trim().to_owned(),
        })
}

/// Returns all active, non-expired `m.call.member` records belonging to `local_user_id`
/// on a different `device_id`, sorted newest-first (`created_ts_ms` descending, then `device_id`).
pub fn find_active_other_own_devices<'a>(
    members: &'a [CallMemberRecord],
    local_user_id: &str,
    local_device_id: &str,
    now_ms: u64,
) -> Vec<&'a CallMemberRecord> {
    let mut others: Vec<&'a CallMemberRecord> = members
        .iter()
        .filter(|m| {
            !m.is_expired(now_ms)
                && m.user_id == local_user_id
                && !m.device_id.trim().is_empty()
                && m.device_id != local_device_id
        })
        .collect();
    others.sort_by(|a, b| {
        b.created_ts_ms
            .cmp(&a.created_ts_ms)
            .then_with(|| a.device_id.cmp(&b.device_id))
    });
    others
}

/// Detects whether another device of `local_user_id` has taken over the active call with a
/// strictly newer, non-expired `m.call.member` record (`created_ts_ms > local_joined_ts_ms`).
///
/// Own-device renewals (`device_id == local_device_id`), expired memberships, and older/equal
/// timestamps (`created_ts_ms <= local_joined_ts_ms`) are ignored.
pub fn detect_same_user_call_takeover<'a>(
    members: &'a [CallMemberRecord],
    local_user_id: &str,
    local_device_id: &str,
    local_joined_ts_ms: u64,
    now_ms: u64,
) -> Option<&'a CallMemberRecord> {
    find_active_other_own_devices(members, local_user_id, local_device_id, now_ms)
        .into_iter()
        .find(|m| m.created_ts_ms > local_joined_ts_ms)
}

/// OpenID token object passed to `lk-jwt-service` `POST /sfu/get`.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpenIdTokenPayload {
    pub access_token: String,
    pub token_type: String,
    pub matrix_server_name: String,
    pub expires_in: u64,
}

impl std::fmt::Debug for OpenIdTokenPayload {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OpenIdTokenPayload")
            .field("access_token", &"[REDACTED]")
            .field("token_type", &self.token_type)
            .field("matrix_server_name", &self.matrix_server_name)
            .field("expires_in", &self.expires_in)
            .finish()
    }
}

/// Member descriptor included in `lk-jwt-service` requests.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SfuMemberClaim {
    pub id: String,
    pub claimed_user_id: String,
    pub claimed_device_id: String,
}

/// Legacy `POST /sfu/get` request body supported by older `lk-jwt-service` releases.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SfuTokenRequest {
    pub room: String,
    pub device_id: String,
    pub openid_token: OpenIdTokenPayload,
    pub member: SfuMemberClaim,
}

/// Modern MSC4195 `POST /sfu/get` request body expected by `matrix.org` and newer `lk-jwt-service` releases.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Msc4195SfuTokenRequest {
    pub room_id: String,
    pub slot_id: String,
    pub openid_token: OpenIdTokenPayload,
    pub member: SfuMemberClaim,
}

impl From<&SfuTokenRequest> for Msc4195SfuTokenRequest {
    fn from(req: &SfuTokenRequest) -> Self {
        Self {
            room_id: req.room.clone(),
            slot_id: DEFAULT_MATRIX_RTC_SLOT_ID.to_owned(),
            openid_token: req.openid_token.clone(),
            member: req.member.clone(),
        }
    }
}

/// Validates that all required fields of an [`SfuTokenRequest`] are non-empty before sending `/sfu/get`.
pub fn validate_sfu_token_request(req: &SfuTokenRequest) -> Result<(), crate::error::RtcError> {
    if req.room.trim().is_empty() {
        return Err(crate::error::RtcError::JwtExchange(
            "missing non-empty room_id for /sfu/get".to_owned(),
        ));
    }
    if req.device_id.trim().is_empty() {
        return Err(crate::error::RtcError::JwtExchange(
            "missing non-empty device_id for /sfu/get".to_owned(),
        ));
    }
    if req.openid_token.access_token.trim().is_empty()
        || req.openid_token.token_type.trim().is_empty()
        || req.openid_token.matrix_server_name.trim().is_empty()
        || req.openid_token.expires_in == 0
    {
        return Err(crate::error::RtcError::JwtExchange(
            "incomplete openid_token for /sfu/get".to_owned(),
        ));
    }
    if req.member.id.trim().is_empty()
        || req.member.claimed_user_id.trim().is_empty()
        || req.member.claimed_device_id.trim().is_empty()
    {
        return Err(crate::error::RtcError::JwtExchange(
            "incomplete member claim for /sfu/get".to_owned(),
        ));
    }
    Ok(())
}

/// Returns `true` when an MSC4195 `/sfu/get` rejection indicates an older `lk-jwt-service`
/// that expects the legacy `{ room, device_id, openid_token, member }` schema.
pub fn should_fallback_to_legacy_sfu_payload(status_code: u16, err_body: &str) -> bool {
    matches!(status_code, 400 | 422)
        && (err_body.contains("M_BAD_JSON")
            || err_body.contains("room")
            || err_body.contains("device_id")
            || err_body.contains("slot_id")
            || err_body.contains("member"))
}

/// `POST /sfu/get` response returned by `lk-jwt-service`.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SfuTokenResponse {
    pub url: String,
    pub jwt: String,
}

impl std::fmt::Debug for SfuTokenResponse {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SfuTokenResponse")
            .field("url", &self.url)
            .field("jwt", &"[REDACTED]")
            .finish()
    }
}

/// Decodes the unverified `sub` claim from a LiveKit JWT so the local participant identity
/// matches what `lk-jwt-service` minted (`@user:hs:DEVICE` or `@user:hs`).
pub fn extract_jwt_subject(jwt: &str) -> Option<String> {
    let mut parts = jwt.split('.');
    let _header = parts.next()?;
    let payload_b64 = parts.next()?;
    let decoded = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(payload_b64)
        .ok()?;
    let value: serde_json::Value = serde_json::from_slice(&decoded).ok()?;
    value.get("sub")?.as_str().map(str::to_owned)
}

/// Single indexed symmetric key entry inside `io.element.call.encryption_keys`.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EncodedMediaKey {
    pub index: u8,
    pub key: String,
}

impl std::fmt::Debug for EncodedMediaKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EncodedMediaKey")
            .field("index", &self.index)
            .field("key", &"[REDACTED]")
            .finish()
    }
}

impl Drop for EncodedMediaKey {
    fn drop(&mut self) {
        self.key.zeroize();
    }
}

fn deserialize_null_default_string<'de, D>(deserializer: D) -> Result<String, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(Option::<String>::deserialize(deserializer)?.unwrap_or_default())
}

fn deserialize_optional_u64_lenient<'de, D>(deserializer: D) -> Result<Option<u64>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let opt = Option::<serde_json::Value>::deserialize(deserializer)?;
    match opt {
        None | Some(serde_json::Value::Null) => Ok(None),
        Some(serde_json::Value::Number(n)) => {
            if let Some(u) = n.as_u64() {
                Ok(Some(u))
            } else if let Some(f) = n.as_f64() {
                if f.is_finite() && f >= 0.0 && f.fract() == 0.0 && f <= (u64::MAX as f64) {
                    Ok(Some(f as u64))
                } else {
                    Err(serde::de::Error::custom(
                        "sent_ts must be a non-negative integer",
                    ))
                }
            } else {
                Err(serde::de::Error::custom(
                    "sent_ts must be a non-negative integer",
                ))
            }
        }
        Some(_) => Err(serde::de::Error::custom(
            "sent_ts must be an integer or null",
        )),
    }
}

/// Optional nested `member` metadata sent by Element Web / Element Call / Zam `encryption_keys`
/// payloads (`{ "id": "@user:hs:DEV", "claimed_device_id": "DEV" }`).
#[derive(Deserialize)]
struct WireEncryptionKeysMember {
    #[serde(default)]
    #[allow(dead_code)]
    id: Option<String>,
    #[serde(default, alias = "claimed_device_id")]
    device_id: Option<String>,
}

/// Accepts either a single media-key object `{ "index": 0, "key": "..." }` (sent by Element Web /
/// `matrix-js-sdk` `ToDeviceKeyTransport` in both `media_key` and `keys`) or a JSON array
/// `[{ "index": 0, "key": "..." }]` (legacy / Zam format).
#[derive(Deserialize)]
#[serde(untagged)]
enum WireMediaKeysField {
    Single(EncodedMediaKey),
    List(Vec<EncodedMediaKey>),
}

impl WireMediaKeysField {
    fn into_vec(self) -> Vec<EncodedMediaKey> {
        match self {
            Self::Single(k) => vec![k],
            Self::List(list) => list,
        }
    }
}

/// Lenient wire representation of real-world Element Web / Element Call / Zam `encryption_keys`
/// and MSC4310 `m.rtc.encryption_key` to-device event `content` objects.
#[derive(Deserialize)]
struct WireEncryptionKeysContent {
    #[serde(default)]
    room_id: Option<String>,
    #[serde(
        default,
        alias = "slot_id",
        deserialize_with = "deserialize_null_default_string"
    )]
    call_id: String,
    #[serde(default, alias = "sender_device_id")]
    device_id: Option<String>,
    #[serde(default)]
    #[allow(dead_code)]
    member_id: Option<String>,
    #[serde(default)]
    member: Option<WireEncryptionKeysMember>,
    #[serde(default, deserialize_with = "deserialize_optional_u64_lenient")]
    sent_ts: Option<u64>,
    /// Primary MSC4310 / Element Web `ToDeviceKeyTransport` media key field (`{ index, key }`).
    #[serde(default)]
    media_key: Option<WireMediaKeysField>,
    /// Element Web `ToDeviceKeyTransport` (`{ index, key }`) or legacy/Zam array (`[{ index, key }]`).
    #[serde(default)]
    keys: Option<WireMediaKeysField>,
    /// Single-key MSC4310 `m.rtc.encryption_key` fallback fields when `media_key`/`keys` are omitted.
    #[serde(default)]
    index: Option<u8>,
    #[serde(default)]
    key: Option<String>,
}

/// Payload exchanged ONLY via Olm-encrypted `to_device` events (`io.element.call.encryption_keys` /
/// `org.matrix.call.encryption_keys` / `m.call.encryption_keys` / `m.rtc.encryption_key`).
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EncryptionKeysPayload {
    #[serde(default)]
    pub room_id: Option<String>,
    #[serde(default, deserialize_with = "deserialize_null_default_string")]
    pub call_id: String,
    #[serde(
        default,
        alias = "sender_device_id",
        deserialize_with = "deserialize_null_default_string"
    )]
    pub device_id: String,
    #[serde(default, deserialize_with = "deserialize_optional_u64_lenient")]
    pub sent_ts: Option<u64>,
    pub keys: Vec<EncodedMediaKey>,
}

impl std::fmt::Debug for EncryptionKeysPayload {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EncryptionKeysPayload")
            .field("room_id", &self.room_id)
            .field("call_id", &self.call_id)
            .field("device_id", &self.device_id)
            .field("sent_ts", &self.sent_ts)
            .field("key_count", &self.keys.len())
            .field("keys", &"[REDACTED]")
            .finish()
    }
}

/// Produces a sanitized structural summary of an arbitrary JSON value for schema-mismatch
/// diagnostics. Never includes scalar values (strings, base64 key material, numbers, booleans).
pub fn summarize_json_schema_sanitized(value: &serde_json::Value) -> String {
    const MAX_DEPTH: usize = 3;
    const MAX_KEYS: usize = 32;

    fn summarize_inner(val: &serde_json::Value, depth: usize) -> String {
        match val {
            serde_json::Value::Null => "null".to_owned(),
            serde_json::Value::Bool(_) => "bool".to_owned(),
            serde_json::Value::Number(_) => "number".to_owned(),
            serde_json::Value::String(s) => format!("string(len={})", s.len()),
            serde_json::Value::Array(arr) => {
                if arr.is_empty() {
                    "array(len=0)".to_owned()
                } else if depth < MAX_DEPTH {
                    format!(
                        "array(len={}, first={})",
                        arr.len(),
                        summarize_inner(&arr[0], depth + 1)
                    )
                } else {
                    format!("array(len={})", arr.len())
                }
            }
            serde_json::Value::Object(map) => {
                if depth >= MAX_DEPTH {
                    return format!("object(keys={})", map.len());
                }
                let mut keys: Vec<&String> = map.keys().collect();
                keys.sort();
                let total = keys.len();
                let mut parts = Vec::with_capacity(total.min(MAX_KEYS));
                for k in keys.into_iter().take(MAX_KEYS) {
                    let v_summary = summarize_inner(&map[k], depth + 1);
                    parts.push(format!("{k}: {v_summary}"));
                }
                if total > MAX_KEYS {
                    parts.push(format!("...(+{} more)", total - MAX_KEYS));
                }
                format!("object{{{}}}", parts.join(", "))
            }
        }
    }

    summarize_inner(value, 0)
}

/// Decoded remote participant media key stored in [`ParticipantKeyRing`].
#[derive(Clone)]
pub struct RemoteParticipantKey {
    pub index: u8,
    pub key: Zeroizing<Vec<u8>>,
    pub applied_to_sfu: bool,
}

impl std::fmt::Debug for RemoteParticipantKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RemoteParticipantKey")
            .field("index", &self.index)
            .field("key_len", &self.key.len())
            .field("applied_to_sfu", &self.applied_to_sfu)
            .finish()
    }
}

impl EncryptionKeysPayload {
    /// Parses a real-world MatrixRTC `encryption_keys` to-device `content` JSON value from
    /// Element Web, Element Call, or Zam.
    ///
    /// Returns `(payload, explicit_device_id)`:
    /// - `explicit_device_id` is `Some(raw)` whenever the JSON explicitly supplied `device_id`,
    ///   `sender_device_id`, or `member.device_id` (including an empty string `""`, so callers can
    ///   strictly reject spoofed or invalid explicit IDs).
    /// - `explicit_device_id` is `None` when the JSON omitted `device_id` (or set it to `null`),
    ///   allowing the caller to populate `payload.device_id` from the Olm-verified
    ///   `encryption_info.sender_device`.
    pub fn parse_wire_json(
        content: &serde_json::Value,
    ) -> Result<(Self, Option<String>), serde_json::Error> {
        let wire: WireEncryptionKeysContent = serde_json::from_value(content.clone())?;
        let media_keys = wire.media_key.map(WireMediaKeysField::into_vec);
        let compat_keys = wire.keys.map(WireMediaKeysField::into_vec);
        let keys = match (media_keys, compat_keys) {
            (Some(mk), _) if !mk.is_empty() => mk,
            (_, Some(ck)) if !ck.is_empty() => ck,
            (Some(mk), _) => mk,
            (None, Some(ck)) => ck,
            (None, None) => match (wire.index, wire.key) {
                (Some(index), Some(key)) => vec![EncodedMediaKey { index, key }],
                _ => {
                    return Err(serde::de::Error::missing_field("keys"));
                }
            },
        };
        let member_device_id = wire.member.and_then(|m| m.device_id);
        if let (Some(top), Some(nested)) = (wire.device_id.as_deref(), member_device_id.as_deref())
        {
            if top != nested {
                return Err(serde::de::Error::custom(
                    "conflicting top-level device_id and member.claimed_device_id",
                ));
            }
        }
        let explicit_device_id = wire.device_id.or(member_device_id);
        let device_id = explicit_device_id.clone().unwrap_or_default();
        Ok((
            Self {
                room_id: wire.room_id,
                call_id: wire.call_id,
                device_id,
                sent_ts: wire.sent_ts,
                keys,
            },
            explicit_device_id,
        ))
    }

    /// Serializes this payload into the Element Web / Element Call (`matrix-js-sdk`
    /// `ToDeviceKeyTransport`) wire format (`media_key` object, `keys` object, `member_id`,
    /// `member: { id, claimed_device_id }`, `room_id`) while retaining `call_id`, `device_id`,
    /// and `sent_ts` for backward compatibility with legacy clients.
    pub fn to_element_call_wire_json(
        &self,
        sender_user_id: &str,
    ) -> Result<String, serde_json::Error> {
        let member_id = derive_sfu_identity(sender_user_id, &self.device_id);
        let mut map = serde_json::Map::new();
        if let Some(ref room_id) = self.room_id {
            map.insert(
                "room_id".to_owned(),
                serde_json::Value::String(room_id.clone()),
            );
        }
        map.insert(
            "member_id".to_owned(),
            serde_json::Value::String(member_id.clone()),
        );
        map.insert(
            "member".to_owned(),
            serde_json::json!({
                "id": member_id,
                "claimed_device_id": self.device_id,
            }),
        );
        map.insert(
            "call_id".to_owned(),
            serde_json::Value::String(self.call_id.clone()),
        );
        map.insert(
            "device_id".to_owned(),
            serde_json::Value::String(self.device_id.clone()),
        );
        if let Some(sent_ts) = self.sent_ts {
            map.insert("sent_ts".to_owned(), serde_json::Value::from(sent_ts));
        }
        match self.keys.as_slice() {
            [single] => {
                let encoded = serde_json::to_value(single)?;
                map.insert("media_key".to_owned(), encoded.clone());
                map.insert("keys".to_owned(), encoded);
            }
            [.., last] => {
                map.insert("media_key".to_owned(), serde_json::to_value(last)?);
                map.insert("keys".to_owned(), serde_json::to_value(&self.keys)?);
            }
            [] => {
                map.insert("keys".to_owned(), serde_json::Value::Array(Vec::new()));
            }
        }
        serde_json::to_string(&serde_json::Value::Object(map))
    }

    /// Decodes and validates all base64 keys (must be 16 or 32 bytes for AES-GCM frame E2EE).
    pub fn decode_keys(&self) -> Result<Vec<DecodedMediaKey>, RtcValidationError> {
        if self.keys.is_empty() {
            return Err(RtcValidationError::InvalidMediaKey(
                "encryption_keys payload contained no keys".to_owned(),
            ));
        }
        if self.keys.len() > MAX_ENCRYPTION_KEYS_PER_PAYLOAD {
            return Err(RtcValidationError::InvalidMediaKey(format!(
                "encryption_keys payload exceeded maximum {MAX_ENCRYPTION_KEYS_PER_PAYLOAD} keys"
            )));
        }
        let mut out = Vec::with_capacity(self.keys.len());
        for entry in &self.keys {
            if usize::from(entry.index) >= usize::from(LIVEKIT_KEY_RING_SIZE) {
                return Err(RtcValidationError::InvalidMediaKey(format!(
                    "media key index {} exceeds LiveKit key ring bound {}",
                    entry.index,
                    LIVEKIT_KEY_RING_SIZE - 1
                )));
            }
            let trimmed = entry.key.trim();
            let decoded = base64::engine::general_purpose::STANDARD
                .decode(trimmed)
                .or_else(|_| base64::engine::general_purpose::STANDARD_NO_PAD.decode(trimmed))
                .or_else(|_| base64::engine::general_purpose::URL_SAFE.decode(trimmed))
                .or_else(|_| base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(trimmed))
                .map_err(|e| {
                    RtcValidationError::InvalidMediaKey(format!("base64 decode failed: {e}"))
                })?;

            if decoded.len() != 16 && decoded.len() != 32 {
                return Err(RtcValidationError::InvalidMediaKey(format!(
                    "expected 16 or 32 byte AES key, got {} bytes",
                    decoded.len()
                )));
            }
            out.push((entry.index, Zeroizing::new(decoded)));
        }
        Ok(out)
    }
}

/// Manages the local participant's ratcheting 256-bit key and per-peer buffered remote keys.
///
/// Supports Guard 1:
/// - Tracks which `(user_id, device_id)` peers already received the current `local_key_index`, so
///   late joiners receive `(local_key_index, local_key)` immediately.
/// - Buffers incoming Olm-verified remote keys even if they arrive before the LiveKit
///   `RemoteParticipant` connects, and yields pending keys when that SFU participant appears.
pub struct ParticipantKeyRing {
    local_user_id: String,
    local_device_id: String,
    local_key_index: u8,
    local_key: Zeroizing<[u8; 32]>,
    delivered_to_peers: BTreeMap<(String, String), u8>,
    remote_keys: BTreeMap<(String, String), Vec<RemoteParticipantKey>>,
    remote_key_sent_ts: BTreeMap<(String, String), u64>,
    known_peers: BTreeSet<(String, String)>,
}

impl std::fmt::Debug for ParticipantKeyRing {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ParticipantKeyRing")
            .field("local_user_id", &self.local_user_id)
            .field("local_device_id", &self.local_device_id)
            .field("local_key_index", &self.local_key_index)
            .field("local_key", &"[REDACTED]")
            .field("delivered_peer_count", &self.delivered_to_peers.len())
            .field("remote_key_peer_count", &self.remote_keys.len())
            .field("known_peer_count", &self.known_peers.len())
            .finish()
    }
}

impl ParticipantKeyRing {
    pub fn new(local_user_id: String, local_device_id: String) -> Result<Self, RtcValidationError> {
        let key = generate_csprng_key_256()?;
        Ok(Self {
            local_user_id,
            local_device_id,
            local_key_index: 0,
            local_key: key,
            delivered_to_peers: BTreeMap::new(),
            remote_keys: BTreeMap::new(),
            remote_key_sent_ts: BTreeMap::new(),
            known_peers: BTreeSet::new(),
        })
    }

    /// Deterministic test constructor allowing reproducible keys in unit tests.
    pub fn with_seed(local_user_id: String, local_device_id: String, seed: [u8; 32]) -> Self {
        Self {
            local_user_id,
            local_device_id,
            local_key_index: 0,
            local_key: Zeroizing::new(seed),
            delivered_to_peers: BTreeMap::new(),
            remote_keys: BTreeMap::new(),
            remote_key_sent_ts: BTreeMap::new(),
            known_peers: BTreeSet::new(),
        }
    }

    #[inline]
    pub fn local_key_index(&self) -> u8 {
        self.local_key_index
    }

    #[inline]
    pub fn local_key_bytes(&self) -> &[u8] {
        &*self.local_key
    }

    /// Builds an `EncryptionKeysPayload` carrying our current active key for Olm delivery.
    pub fn build_local_key_payload(&self, room_id: &str, sent_ts: u64) -> EncryptionKeysPayload {
        let encoded = base64::engine::general_purpose::STANDARD.encode(*self.local_key);
        EncryptionKeysPayload {
            room_id: Some(room_id.to_owned()),
            call_id: ROOM_CALL_ID.to_owned(),
            device_id: self.local_device_id.clone(),
            sent_ts: Some(sent_ts),
            keys: vec![EncodedMediaKey {
                index: self.local_key_index,
                key: encoded,
            }],
        }
    }

    /// Ensures `(user_id, device_id)` is tracked in `known_peers` without evicting any other
    /// peer or ratcheting the local key.
    ///
    /// Ignores empty IDs and the local `(local_user_id, local_device_id)` device, returning
    /// `true` when the peer was newly inserted.
    pub fn ensure_known_peer(&mut self, user_id: &str, device_id: &str) -> bool {
        if user_id.trim().is_empty()
            || device_id.trim().is_empty()
            || (user_id == self.local_user_id && device_id == self.local_device_id)
        {
            return false;
        }
        self.known_peers
            .insert((user_id.to_owned(), device_id.to_owned()))
    }

    /// Updates known remote peers from MSC4143 state; returns `(newly_joined, left_peers)`.
    ///
    /// If any previously known peer left the call, automatically ratchets the local key index
    /// for forward secrecy and clears delivery tracking so remaining peers receive the new key.
    pub fn reconcile_peers(
        &mut self,
        current_peers: &[PeerDeviceId],
    ) -> Result<PeerReconcileDiff, RtcValidationError> {
        let current_set: BTreeSet<(String, String)> = current_peers
            .iter()
            .filter(|(uid, did)| !(uid == &self.local_user_id && did == &self.local_device_id))
            .cloned()
            .collect();

        let left: Vec<(String, String)> =
            self.known_peers.difference(&current_set).cloned().collect();
        let joined: Vec<(String, String)> =
            current_set.difference(&self.known_peers).cloned().collect();

        self.known_peers = current_set;

        if !left.is_empty() {
            for peer in &left {
                self.remote_keys.remove(peer);
                self.remote_key_sent_ts.remove(peer);
                self.delivered_to_peers.remove(peer);
            }
            self.ratchet_local_key()?;
        }

        Ok((joined, left))
    }

    /// Rotates to a fresh 256-bit key and advances `local_key_index` modulo
    /// [`LOCAL_E2EE_KEY_RING_SIZE`] (`0..=15 -> 0`).
    pub fn ratchet_local_key(&mut self) -> Result<u8, RtcValidationError> {
        self.local_key = generate_csprng_key_256()?;
        self.local_key_index = (self.local_key_index + 1) % LOCAL_E2EE_KEY_RING_SIZE;
        self.delivered_to_peers.clear();
        Ok(self.local_key_index)
    }

    /// Returns peers that have not yet received `local_key_index`.
    pub fn peers_needing_local_key(&self) -> Vec<(String, String)> {
        self.known_peers
            .iter()
            .filter(|peer| self.delivered_to_peers.get(*peer) != Some(&self.local_key_index))
            .cloned()
            .collect()
    }

    pub fn mark_delivered(&mut self, peers: &[(String, String)], key_index: u8) {
        for peer in peers {
            if self.known_peers.contains(peer) {
                self.delivered_to_peers.insert(peer.clone(), key_index);
            }
        }
    }

    /// Marks `(user_id, device_id)` as needing our current active local media key again
    /// (for example when a remote participant reconnects to the SFU with a fresh in-memory
    /// `KeyProvider` while reusing the same Matrix `device_id`).
    pub fn invalidate_peer_delivery(&mut self, user_id: &str, device_id: &str) {
        self.delivered_to_peers
            .remove(&(user_id.to_owned(), device_id.to_owned()));
    }

    /// Stores validated remote keys (even if the SFU `RemoteParticipant` hasn't connected yet).
    ///
    /// Returns `true` when any key index was new or carried different key material than what
    /// was previously stored for this peer device.
    pub fn ingest_remote_keys(
        &mut self,
        user_id: &str,
        device_id: &str,
        keys: Vec<(u8, Zeroizing<Vec<u8>>)>,
    ) -> bool {
        let mut changed = false;
        let entry = self
            .remote_keys
            .entry((user_id.to_owned(), device_id.to_owned()))
            .or_default();
        for (idx, bytes) in keys {
            if let Some(existing) = entry.iter_mut().find(|k| k.index == idx) {
                if existing.key.as_slice() != bytes.as_slice() {
                    existing.key = bytes;
                    existing.applied_to_sfu = false;
                    changed = true;
                }
            } else {
                entry.push(RemoteParticipantKey {
                    index: idx,
                    key: bytes,
                    applied_to_sfu: false,
                });
                changed = true;
            }
        }
        changed
    }

    /// Records a peer key announcement timestamp and returns `true` when it is strictly newer
    /// than the last timestamp seen for this peer device (or the first timestamp observed).
    pub fn note_remote_key_sent_ts(
        &mut self,
        user_id: &str,
        device_id: &str,
        sent_ts: Option<u64>,
    ) -> bool {
        let Some(ts) = sent_ts else {
            return false;
        };
        let key = (user_id.to_owned(), device_id.to_owned());
        match self.remote_key_sent_ts.get(&key) {
            Some(prev) if *prev >= ts => false,
            _ => {
                self.remote_key_sent_ts.insert(key, ts);
                true
            }
        }
    }

    /// Returns `true` when at least one remote key is stored for this peer device.
    ///
    /// When `device_id` is empty (SFU identity did not carry a device suffix), matches any
    /// stored remote key belonging to `user_id`.
    pub fn peer_has_remote_keys(&self, user_id: &str, device_id: &str) -> bool {
        if device_id.is_empty() {
            self.remote_keys
                .iter()
                .any(|((uid, _), keys)| uid == user_id && !keys.is_empty())
        } else {
            self.remote_keys
                .get(&(user_id.to_owned(), device_id.to_owned()))
                .is_some_and(|keys| !keys.is_empty())
        }
    }

    /// Returns all stored keys for `(user_id, device_id)` (useful when a LiveKit `RemoteParticipant`
    /// connects after Olm `to_device` keys already arrived).
    pub fn keys_for_peer(&self, user_id: &str, device_id: &str) -> Vec<(u8, Vec<u8>)> {
        self.remote_keys
            .get(&(user_id.to_owned(), device_id.to_owned()))
            .map(|list| list.iter().map(|k| (k.index, k.key.to_vec())).collect())
            .unwrap_or_default()
    }

    pub fn mark_remote_keys_applied(&mut self, user_id: &str, device_id: &str) {
        if let Some(list) = self
            .remote_keys
            .get_mut(&(user_id.to_owned(), device_id.to_owned()))
        {
            for k in list {
                k.applied_to_sfu = true;
            }
        }
    }

    /// Marks all cached remote keys for `(user_id, device_id)` as needing re-installation into
    /// the LiveKit `KeyProvider` (for example after `ParticipantDisconnected` before a peer
    /// rejoins the SFU with the same Matrix `device_id`).
    pub fn reset_remote_keys_applied(&mut self, user_id: &str, device_id: &str) {
        if let Some(list) = self
            .remote_keys
            .get_mut(&(user_id.to_owned(), device_id.to_owned()))
        {
            for k in list {
                k.applied_to_sfu = false;
            }
        }
    }

    /// Returns `true` when every stored remote key for `(user_id, device_id)` has already been
    /// installed into the active LiveKit `KeyProvider`.
    pub fn remote_keys_applied(&self, user_id: &str, device_id: &str) -> bool {
        self.remote_keys
            .get(&(user_id.to_owned(), device_id.to_owned()))
            .is_some_and(|list| !list.is_empty() && list.iter().all(|k| k.applied_to_sfu))
    }

    #[inline]
    pub fn peers_with_installed_keys(&self) -> usize {
        self.known_peers
            .iter()
            .filter(|peer| self.remote_keys.get(*peer).is_some_and(|v| !v.is_empty()))
            .count()
    }

    #[inline]
    pub fn expected_peer_count(&self) -> usize {
        self.known_peers.len()
    }
}

fn generate_csprng_key_256() -> Result<Zeroizing<[u8; 32]>, RtcValidationError> {
    let mut buf = Zeroizing::new([0u8; 32]);
    getrandom::fill(&mut *buf)
        .map_err(|e| RtcValidationError::InvalidMediaKey(format!("CSPRNG failed: {e}")))?;
    Ok(buf)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn oldest_non_expired_membership_wins_focus_election() {
        let members = vec![
            CallMemberRecord {
                user_id: "@expired:localhost:8008".to_owned(),
                device_id: "OLD".to_owned(),
                state_key: "k0".to_owned(),
                created_ts_ms: 100,
                expires_ms: 500,
                foci_preferred: vec![LivekitFocusSpec {
                    alias: "!room:localhost:8008".to_owned(),
                    service_url: "https://expired.example:8080".to_owned(),
                }],
            },
            CallMemberRecord {
                user_id: "@bob:localhost:8008".to_owned(),
                device_id: "BOBDEV".to_owned(),
                state_key: "k1".to_owned(),
                created_ts_ms: 2_000,
                expires_ms: 60_000,
                foci_preferred: vec![LivekitFocusSpec {
                    alias: "!room:localhost:8008".to_owned(),
                    service_url: "https://bob-focus.example:8080".to_owned(),
                }],
            },
            CallMemberRecord {
                user_id: "@alice:localhost:8008".to_owned(),
                device_id: "ALICEDEV".to_owned(),
                state_key: "k2".to_owned(),
                created_ts_ms: 1_500,
                expires_ms: 60_000,
                foci_preferred: vec![LivekitFocusSpec {
                    alias: "!room:localhost:8008".to_owned(),
                    service_url: "https://alice-focus.example:8080".to_owned(),
                }],
            },
        ];

        let elected = elect_active_focus(&members, &[], "!room:localhost:8008", 5_000)
            .expect("alice active oldest");
        assert_eq!(elected.service_url, "https://alice-focus.example:8080");
    }

    #[test]
    fn sfu_identity_and_jwt_subject_parsing() {
        let id = derive_sfu_identity("@alice:localhost:8008", "DEV123");
        assert_eq!(id, "@alice:localhost:8008:DEV123");
        assert_eq!(
            parse_sfu_identity(&id),
            Some(("@alice:localhost:8008".to_owned(), "DEV123".to_owned()))
        );
        assert_eq!(
            parse_sfu_identity("@bob:example.org_XYZ"),
            Some(("@bob:example.org".to_owned(), "XYZ".to_owned()))
        );
        assert_eq!(parse_sfu_identity("@alice:localhost:8008"), None);

        // Minimal JWT with {"sub":"@alice:localhost:8008:DEV123"}
        let header = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(b"{}");
        let payload = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(br#"{"sub":"@alice:localhost:8008:DEV123"}"#);
        let jwt = format!("{header}.{payload}.sig");
        assert_eq!(
            extract_jwt_subject(&jwt).as_deref(),
            Some("@alice:localhost:8008:DEV123")
        );
    }

    #[test]
    fn key_ring_buffers_pre_connect_keys_and_ratchets_on_leave() {
        let mut ring = ParticipantKeyRing::with_seed(
            "@alice:localhost:8008".to_owned(),
            "ADEV".to_owned(),
            [0x11; 32],
        );

        // Guard 1: Remote key arrives BEFORE Bob appears in MSC4143 or LiveKit!
        let remote_payload = EncryptionKeysPayload {
            room_id: Some("!r:localhost:8008".to_owned()),
            call_id: String::new(),
            device_id: "BDEV".to_owned(),
            sent_ts: Some(123),
            keys: vec![EncodedMediaKey {
                index: 0,
                key: base64::engine::general_purpose::STANDARD.encode([0x22u8; 32]),
            }],
        };
        let decoded = remote_payload.decode_keys().unwrap();
        ring.ingest_remote_keys("@bob:localhost:8008", "BDEV", decoded);
        assert_eq!(
            ring.keys_for_peer("@bob:localhost:8008", "BDEV"),
            vec![(0, vec![0x22; 32])]
        );

        // Bob joins MSC4143 -> needs Alice's current key index 0.
        let (joined, left) = ring
            .reconcile_peers(&[
                ("@alice:localhost:8008".to_owned(), "ADEV".to_owned()),
                ("@bob:localhost:8008".to_owned(), "BDEV".to_owned()),
            ])
            .unwrap();
        assert_eq!(
            joined,
            vec![("@bob:localhost:8008".to_owned(), "BDEV".to_owned())]
        );
        assert!(left.is_empty());
        assert_eq!(
            ring.peers_needing_local_key(),
            vec![("@bob:localhost:8008".to_owned(), "BDEV".to_owned())]
        );

        ring.mark_delivered(&joined, 0);
        assert!(ring.peers_needing_local_key().is_empty());

        // Carol joins late -> needs Alice's key, Bob does not.
        let (joined2, _) = ring
            .reconcile_peers(&[
                ("@bob:localhost:8008".to_owned(), "BDEV".to_owned()),
                ("@carol:localhost:8008".to_owned(), "CDEV".to_owned()),
            ])
            .unwrap();
        assert_eq!(
            joined2,
            vec![("@carol:localhost:8008".to_owned(), "CDEV".to_owned())]
        );
        assert_eq!(
            ring.peers_needing_local_key(),
            vec![("@carol:localhost:8008".to_owned(), "CDEV".to_owned())]
        );
        ring.mark_delivered(&joined2, 0);

        // Bob leaves -> key MUST ratchet to index 1, and Carol must receive the new key!
        let old_key = ring.local_key_bytes().to_vec();
        let (_, left2) = ring
            .reconcile_peers(&[("@carol:localhost:8008".to_owned(), "CDEV".to_owned())])
            .unwrap();
        assert_eq!(
            left2,
            vec![("@bob:localhost:8008".to_owned(), "BDEV".to_owned())]
        );
        assert_eq!(ring.local_key_index(), 1);
        assert_ne!(ring.local_key_bytes(), old_key.as_slice());
        assert_eq!(
            ring.peers_needing_local_key(),
            vec![("@carol:localhost:8008".to_owned(), "CDEV".to_owned())]
        );
        assert!(ring.keys_for_peer("@bob:localhost:8008", "BDEV").is_empty());
    }

    #[test]
    fn key_payload_rejects_invalid_lengths_and_empty_lists() {
        let empty = EncryptionKeysPayload {
            room_id: None,
            call_id: String::new(),
            device_id: "D".to_owned(),
            sent_ts: None,
            keys: vec![],
        };
        assert!(matches!(
            empty.decode_keys(),
            Err(RtcValidationError::InvalidMediaKey(_))
        ));

        let bad_len = EncryptionKeysPayload {
            room_id: None,
            call_id: String::new(),
            device_id: "D".to_owned(),
            sent_ts: None,
            keys: vec![EncodedMediaKey {
                index: 0,
                key: base64::engine::general_purpose::STANDARD.encode([1u8; 7]),
            }],
        };
        assert!(matches!(
            bad_len.decode_keys(),
            Err(RtcValidationError::InvalidMediaKey(_))
        ));
    }

    #[test]
    fn well_known_urls_prioritize_user_server_name_over_homeserver_url() {
        // Real-world matrix.org: user server_name is matrix.org while client.homeserver() is matrix-client.matrix.org.
        assert_eq!(
            build_well_known_client_urls(Some("matrix.org"), "https://matrix-client.matrix.org/"),
            vec![
                "https://matrix.org/.well-known/matrix/client".to_owned(),
                "https://matrix-client.matrix.org/.well-known/matrix/client".to_owned(),
            ]
        );

        // Local Docker Synapse on localhost / 127.0.0.1 uses http:// and deduplicates identical URLs.
        assert_eq!(
            build_well_known_client_urls(Some("localhost:8008"), "http://localhost:8008/"),
            vec!["http://localhost:8008/.well-known/matrix/client".to_owned()]
        );
        assert_eq!(
            build_well_known_client_urls(Some("127.0.0.1:8008"), "http://127.0.0.1:8008"),
            vec!["http://127.0.0.1:8008/.well-known/matrix/client".to_owned()]
        );

        // Federated/custom server_name with local homeserver preserves both in order.
        assert_eq!(
            build_well_known_client_urls(Some("example.org"), "http://localhost:8008"),
            vec![
                "https://example.org/.well-known/matrix/client".to_owned(),
                "http://localhost:8008/.well-known/matrix/client".to_owned(),
            ]
        );

        // Missing server_name falls back directly to homeserver URL.
        assert_eq!(
            build_well_known_client_urls(None, "http://localhost:8008"),
            vec!["http://localhost:8008/.well-known/matrix/client".to_owned()]
        );
    }

    #[test]
    fn parse_well_known_livekit_foci_supports_msc4143_and_stable_rtc_foci() {
        let msc4143_json = serde_json::json!({
            "m.homeserver": { "base_url": "https://matrix-client.matrix.org" },
            "org.matrix.msc4143.rtc_foci": [
                { "type": "other", "url": "https://ignored.example" },
                { "type": "livekit", "livekit_service_url": "" },
                { "type": "livekit", "livekit_service_url": "not-a-url" },
                { "type": "livekit", "livekit_service_url": "https://livekit-jwt.call.matrix.org" }
            ]
        });
        assert_eq!(
            parse_well_known_livekit_foci(&msc4143_json),
            vec![LivekitFocusSpec {
                alias: String::new(),
                service_url: "https://livekit-jwt.call.matrix.org".to_owned(),
            }]
        );

        let stable_json = serde_json::json!({
            "rtc_foci": [
                {
                    "type": "livekit",
                    "livekit_service_url": "https://rtc.example.org/jwt",
                    "livekit_alias": "!room:example.org"
                }
            ]
        });
        assert_eq!(
            parse_well_known_livekit_foci(&stable_json),
            vec![LivekitFocusSpec {
                alias: "!room:example.org".to_owned(),
                service_url: "https://rtc.example.org/jwt".to_owned(),
            }]
        );
    }

    #[test]
    fn msc4140_unsupported_classifier_accepts_forbidden_unrecognized_and_rejects_transient_errors()
    {
        // matrix.org returns 403 M_FORBIDDEN ("Sending delayed events is disabled on this homeserver")
        assert!(is_msc4140_unsupported_response(
            403,
            r#"{"errcode":"M_FORBIDDEN","error":"Sending delayed events is disabled on this homeserver"}"#
        ));
        // Unimplemented homeservers return 404 M_UNRECOGNIZED / 501 / 400
        assert!(is_msc4140_unsupported_response(
            404,
            r#"{"errcode":"M_UNRECOGNIZED","error":"Unrecognized request"}"#
        ));
        assert!(is_msc4140_unsupported_response(400, "M_UNSUPPORTED"));
        assert!(is_msc4140_unsupported_response(501, ""));

        // Real transient/auth errors (401, 429, 500, 502, 503) are NOT classified as unsupported
        assert!(!is_msc4140_unsupported_response(
            401,
            r#"{"errcode":"M_UNKNOWN_TOKEN"}"#
        ));
        assert!(!is_msc4140_unsupported_response(429, "M_LIMIT_EXCEEDED"));
        assert!(!is_msc4140_unsupported_response(500, "internal error"));
        assert!(!is_msc4140_unsupported_response(503, "unavailable"));
    }

    #[test]
    fn msc4195_sfu_get_payload_serializes_exact_required_keys() {
        let req = SfuTokenRequest {
            room: "!voice:matrix.org".to_owned(),
            device_id: "DEV123".to_owned(),
            openid_token: OpenIdTokenPayload {
                access_token: "tok_abc".to_owned(),
                token_type: "Bearer".to_owned(),
                matrix_server_name: "matrix.org".to_owned(),
                expires_in: 3600,
            },
            member: SfuMemberClaim {
                id: "@alice:matrix.org:DEV123".to_owned(),
                claimed_user_id: "@alice:matrix.org".to_owned(),
                claimed_device_id: "DEV123".to_owned(),
            },
        };
        validate_sfu_token_request(&req).expect("valid sfu request");

        let modern = Msc4195SfuTokenRequest::from(&req);
        let json = serde_json::to_value(&modern).expect("serialize modern /sfu/get");
        let mut keys: Vec<&str> = json
            .as_object()
            .expect("serialized Msc4195SfuTokenRequest must be a JSON object")
            .keys()
            .map(String::as_str)
            .collect();
        keys.sort_unstable();
        assert_eq!(keys, vec!["member", "openid_token", "room_id", "slot_id"]);
        assert!(json.get("device_id").is_none());
        assert!(json.get("member_id").is_none());
        assert!(json.get("room").is_none());

        assert_eq!(json["room_id"], "!voice:matrix.org");
        assert_eq!(json["slot_id"], "m.call#ROOM");
        assert_eq!(json["openid_token"]["access_token"], "tok_abc");
        assert_eq!(json["openid_token"]["token_type"], "Bearer");
        assert_eq!(json["openid_token"]["matrix_server_name"], "matrix.org");
        assert_eq!(json["openid_token"]["expires_in"], 3600);
        assert_eq!(json["member"]["id"], "@alice:matrix.org:DEV123");
        assert_eq!(json["member"]["claimed_user_id"], "@alice:matrix.org");
        assert_eq!(json["member"]["claimed_device_id"], "DEV123");

        // Debug redaction: OpenID access tokens and LiveKit JWTs must never appear in Debug output.
        let dbg_req = format!("{modern:?}");
        assert!(!dbg_req.contains("tok_abc"));
        assert!(dbg_req.contains("[REDACTED]"));
        let resp = SfuTokenResponse {
            url: "wss://livekit.call.matrix.org".to_owned(),
            jwt: "eyJhbGciOiJIUzI1NiJ9.secret_jwt_payload.sig".to_owned(),
        };
        let dbg_resp = format!("{resp:?}");
        assert!(!dbg_resp.contains("secret_jwt_payload"));
        assert!(dbg_resp.contains("[REDACTED]"));

        // Rejects empty required fields cleanly.
        let mut bad = req.clone();
        bad.room.clear();
        assert!(validate_sfu_token_request(&bad).is_err());

        let mut bad_ttl = req.clone();
        bad_ttl.openid_token.expires_in = 0;
        assert!(validate_sfu_token_request(&bad_ttl).is_err());

        // Legacy fallback classifier triggers on 400 M_BAD_JSON, not on 401 M_UNAUTHORIZED.
        assert!(should_fallback_to_legacy_sfu_payload(
            400,
            r#"{"errcode":"M_BAD_JSON","error":"missing room"}"#
        ));
        assert!(!should_fallback_to_legacy_sfu_payload(
            401,
            r#"{"errcode":"M_UNAUTHORIZED"}"#
        ));
    }

    #[test]
    fn key_ring_ratchet_wraps_modulo_16_and_filters_installed_peers_to_known_peers() {
        let mut ring = ParticipantKeyRing::with_seed(
            "@alice:localhost:8008".to_owned(),
            "ADEV".to_owned(),
            [0x11; 32],
        );
        assert_eq!(ring.local_key_index(), 0);

        let mut prev_key = ring.local_key_bytes().to_vec();
        for step in 1..=20u8 {
            let idx = ring.ratchet_local_key().expect("ratchet");
            assert_eq!(idx, step % LOCAL_E2EE_KEY_RING_SIZE);
            assert!(idx < LOCAL_E2EE_KEY_RING_SIZE);
            assert_ne!(ring.local_key_bytes(), prev_key.as_slice());
            prev_key = ring.local_key_bytes().to_vec();
        }
        assert_eq!(ring.local_key_index(), 4);

        // Unknown peer key must NOT inflate `peers_with_installed_keys`.
        ring.ingest_remote_keys(
            "@stranger:evil.example",
            "SDEV",
            vec![(0, Zeroizing::new(vec![0x77; 32]))],
        );
        assert_eq!(ring.peers_with_installed_keys(), 0);

        ring.reconcile_peers(&[("@bob:localhost:8008".to_owned(), "BDEV".to_owned())])
            .expect("reconcile");
        assert_eq!(ring.expected_peer_count(), 1);
        assert_eq!(ring.peers_with_installed_keys(), 0);

        ring.ingest_remote_keys(
            "@bob:localhost:8008",
            "BDEV",
            vec![(0, Zeroizing::new(vec![0x88; 32]))],
        );
        assert_eq!(ring.peers_with_installed_keys(), 1);
    }

    #[test]
    fn rejects_plaintext_non_loopback_focus_and_sfu_urls_and_prefers_origin_ts() {
        // Focus service URLs: https:// allowed, http:// strictly loopback only, ws:// rejected.
        assert!(is_valid_livekit_service_url("https://livekit.example.org"));
        assert!(is_valid_livekit_service_url("http://127.0.0.1:8080"));
        assert!(is_valid_livekit_service_url("http://localhost:8080"));
        assert!(is_valid_livekit_service_url("http://[::1]:8080"));
        assert!(!is_valid_livekit_service_url("http://evil.example:8080"));
        assert!(!is_valid_livekit_service_url(
            "http://127.0.0.1.evil.example"
        ));
        assert!(!is_valid_livekit_service_url(
            "http://localhost.evil.example"
        ));
        assert!(!is_valid_livekit_service_url(
            "http://localhost@evil.example"
        ));
        assert!(!is_valid_livekit_service_url("ws://livekit.example.org"));
        assert!(!is_valid_livekit_service_url("wss://livekit.example.org"));

        // SFU transport URLs: wss:// and https:// allowed, ws:// and http:// strictly loopback only.
        assert!(is_valid_livekit_sfu_url("wss://livekit.example.org"));
        assert!(is_valid_livekit_sfu_url("ws://localhost:7880"));
        assert!(is_valid_livekit_sfu_url("ws://127.0.0.1:7880"));
        assert!(!is_valid_livekit_sfu_url("ws://evil.example:7880"));
        assert!(!is_valid_livekit_sfu_url("http://evil.example:7880"));
        assert!(!is_valid_livekit_sfu_url("ws://localhost@evil.example"));

        // Focus election ignores plaintext non-loopback focus advertised by an older peer.
        let members = vec![
            CallMemberRecord {
                user_id: "@mallory:evil.example".to_owned(),
                device_id: "MDEV".to_owned(),
                state_key: "k_m".to_owned(),
                created_ts_ms: 10,
                expires_ms: 60_000,
                foci_preferred: vec![LivekitFocusSpec {
                    alias: "!r:hs".to_owned(),
                    service_url: "http://attacker-plain.example:8080".to_owned(),
                }],
            },
            CallMemberRecord {
                user_id: "@bob:matrix.org".to_owned(),
                device_id: "BDEV".to_owned(),
                state_key: "k_b".to_owned(),
                created_ts_ms: 2_000,
                expires_ms: 60_000,
                foci_preferred: vec![LivekitFocusSpec {
                    alias: "!r:hs".to_owned(),
                    service_url: "https://livekit-jwt.call.matrix.org".to_owned(),
                }],
            },
        ];
        let elected = elect_active_focus(&members, &[], "!r:hs", 5_000).expect("bob focus");
        assert_eq!(elected.service_url, "https://livekit-jwt.call.matrix.org");

        // Authoritative timestamp prefers origin_ts_ms over forged client created_ts=1.
        assert_eq!(
            resolve_authoritative_member_created_ts(1_733_130_000_000, Some(1)),
            1_733_130_000_000
        );
        assert_eq!(resolve_authoritative_member_created_ts(0, Some(42)), 42);

        // Safe errcode extractor never reflects arbitrary upstream error text.
        assert_eq!(
            extract_safe_matrix_errcode(r#"{"errcode":"M_BAD_JSON","error":"token secret_xyz"}"#),
            Some("M_BAD_JSON".to_owned())
        );
        assert_eq!(
            extract_safe_matrix_errcode(r#"{"errcode":"secret_openid_tok"}"#),
            None
        );
    }

    #[test]
    fn key_ring_and_payload_redacted_debug_and_bounds() {
        let ring = ParticipantKeyRing::with_seed(
            "@alice:localhost:8008".to_owned(),
            "ADEV".to_owned(),
            [0xAB; 32],
        );
        let ring_dbg = format!("{ring:?}");
        assert!(!ring_dbg.contains("171")); // 0xAB = 171
        assert!(ring_dbg.contains("[REDACTED]"));

        let encoded = EncodedMediaKey {
            index: 0,
            key: "SUPER_SECRET_BASE64_MEDIA_KEY".to_owned(),
        };
        assert!(!format!("{encoded:?}").contains("SUPER_SECRET_BASE64_MEDIA_KEY"));
        assert!(format!("{encoded:?}").contains("[REDACTED]"));

        let payload = EncryptionKeysPayload {
            room_id: Some("!r:hs".to_owned()),
            call_id: String::new(),
            device_id: "ADEV".to_owned(),
            sent_ts: Some(1),
            keys: vec![encoded],
        };
        let payload_dbg = format!("{payload:?}");
        assert!(!payload_dbg.contains("SUPER_SECRET_BASE64_MEDIA_KEY"));
        assert!(payload_dbg.contains("[REDACTED]"));

        // > MAX_ENCRYPTION_KEYS_PER_PAYLOAD rejected.
        let huge = EncryptionKeysPayload {
            room_id: Some("!r:hs".to_owned()),
            call_id: String::new(),
            device_id: "ADEV".to_owned(),
            sent_ts: None,
            keys: (0..=MAX_ENCRYPTION_KEYS_PER_PAYLOAD as u8)
                .map(|idx| EncodedMediaKey {
                    index: idx,
                    key: base64::engine::general_purpose::STANDARD.encode([0x33u8; 32]),
                })
                .collect(),
        };
        assert!(matches!(
            huge.decode_keys(),
            Err(RtcValidationError::InvalidMediaKey(_))
        ));

        // index == 255 rejected (>= LIVEKIT_KEY_RING_SIZE).
        let bad_idx = EncryptionKeysPayload {
            room_id: Some("!r:hs".to_owned()),
            call_id: String::new(),
            device_id: "ADEV".to_owned(),
            sent_ts: None,
            keys: vec![EncodedMediaKey {
                index: LIVEKIT_KEY_RING_SIZE,
                key: base64::engine::general_purpose::STANDARD.encode([0x33u8; 32]),
            }],
        };
        assert!(matches!(
            bad_idx.decode_keys(),
            Err(RtcValidationError::InvalidMediaKey(_))
        ));
    }

    #[test]
    fn summarize_json_schema_sanitized_reports_structure_and_never_leaks_secrets() {
        let secret_key = "SUPER_SECRET_BASE64_KEY_MATERIAL_DO_NOT_LOG!";
        let sensitive_device = "SENSITIVE_DEV_ID";
        let synthetic = serde_json::json!({
            "room_id": "!secretroom:example.org",
            "call_id": "call-123",
            "device_id": sensitive_device,
            "sent_ts": 1_735_000_000_000u64,
            "keys": [
                {
                    "index": 0,
                    "key": secret_key
                }
            ]
        });

        let summary = summarize_json_schema_sanitized(&synthetic);
        assert!(summary.contains("device_id: string(len=16)"));
        assert!(summary.contains("call_id: string(len=8)"));
        assert!(summary.contains("room_id: string(len=23)"));
        assert!(summary.contains("sent_ts: number"));
        assert!(summary.contains(&format!(
            "keys: array(len=1, first=object{{index: number, key: string(len={})}})",
            secret_key.len()
        )));
        assert!(!summary.contains(secret_key));
        assert!(!summary.contains("SUPER_SECRET"));
        assert!(!summary.contains(sensitive_device));
        assert!(!summary.contains("!secretroom"));
        assert!(!summary.contains("call-123"));

        let malformed = serde_json::json!({
            "keys": { "unexpected": true },
            "extra": []
        });
        let malformed_summary = summarize_json_schema_sanitized(&malformed);
        assert_eq!(
            malformed_summary,
            "object{extra: array(len=0), keys: object{unexpected: bool}}"
        );
    }

    #[test]
    fn wire_encryption_keys_parses_element_web_zam_and_msc4310_variants() {
        let key_16 = [0xA1u8; 16];
        let key_32 = [0x5Bu8; 32];
        let b64_url_nopad = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(key_32);
        let b64_url_pad = base64::engine::general_purpose::URL_SAFE.encode(key_16);
        let b64_std_nopad = base64::engine::general_purpose::STANDARD_NO_PAD.encode(key_32);

        // 1. Element Web / Element Call payload omitting `device_id` with empty `call_id` & unpadded URL-safe key.
        let element_omitted_dev = serde_json::json!({
            "room_id": "!enc:matrix.org",
            "call_id": "",
            "sent_ts": 1_735_000_000_000.0,
            "keys": [
                { "index": 0, "key": b64_url_nopad }
            ]
        });
        let (parsed1, explicit1) =
            EncryptionKeysPayload::parse_wire_json(&element_omitted_dev).expect("element payload");
        assert_eq!(explicit1, None);
        assert_eq!(parsed1.room_id.as_deref(), Some("!enc:matrix.org"));
        assert_eq!(parsed1.call_id, "");
        assert_eq!(parsed1.sent_ts, Some(1_735_000_000_000));
        let dec1 = parsed1.decode_keys().expect("decode url_safe_no_pad");
        assert_eq!(dec1.len(), 1);
        assert_eq!(dec1[0].0, 0);
        assert_eq!(dec1[0].1.as_slice(), &key_32);

        // 2. Zam / nested `member.device_id` + null `call_id` + padded URL-safe 16-byte key.
        let zam_nested = serde_json::json!({
            "room_id": "!enc:matrix.org",
            "call_id": null,
            "member": {
                "id": "@bob:matrix.org",
                "device_id": "ZAMDEV01"
            },
            "keys": [
                { "index": 2, "key": b64_url_pad }
            ]
        });
        let (parsed2, explicit2) =
            EncryptionKeysPayload::parse_wire_json(&zam_nested).expect("zam payload");
        assert_eq!(explicit2.as_deref(), Some("ZAMDEV01"));
        assert_eq!(parsed2.device_id, "ZAMDEV01");
        assert_eq!(parsed2.call_id, "");
        let dec2 = parsed2.decode_keys().expect("decode url_safe padded");
        assert_eq!(dec2[0].0, 2);
        assert_eq!(dec2[0].1.as_slice(), &key_16);

        // 3. MSC4310 single-key `m.rtc.encryption_key` with `slot_id` and omitted `device_id`.
        let msc4310 = serde_json::json!({
            "room_id": "!enc:matrix.org",
            "slot_id": "m.call#ROOM",
            "index": 4,
            "key": b64_std_nopad
        });
        let (parsed3, explicit3) =
            EncryptionKeysPayload::parse_wire_json(&msc4310).expect("msc4310 payload");
        assert_eq!(explicit3, None);
        assert_eq!(parsed3.call_id, DEFAULT_MATRIX_RTC_SLOT_ID);
        let dec3 = parsed3.decode_keys().expect("decode std_no_pad");
        assert_eq!(dec3[0].0, 4);
        assert_eq!(dec3[0].1.as_slice(), &key_32);

        // 4. Explicit empty `device_id: ""` is preserved as `Some("")` so Olm validator rejects it.
        let explicit_empty_dev = serde_json::json!({
            "room_id": "!enc:matrix.org",
            "device_id": "",
            "keys": [{ "index": 0, "key": b64_url_nopad }]
        });
        let (_, explicit4) =
            EncryptionKeysPayload::parse_wire_json(&explicit_empty_dev).expect("parse empty dev");
        assert_eq!(explicit4.as_deref(), Some(""));

        // 5. Event type matching covers Element, org.matrix, m.call, and m.rtc namespaces.
        assert!(is_encryption_keys_to_device_type(
            "io.element.call.encryption_keys"
        ));
        assert!(is_encryption_keys_to_device_type(
            "org.matrix.call.encryption_keys"
        ));
        assert!(is_encryption_keys_to_device_type("m.call.encryption_keys"));
        assert!(is_encryption_keys_to_device_type("m.rtc.encryption_key"));
        assert!(!is_encryption_keys_to_device_type("m.room.message"));
    }

    #[test]
    fn element_web_to_device_encryption_keys_single_object_round_trips_and_matches_wire_schema() {
        let bob_raw_key = [0x7Au8; 32];
        let bob_key_b64 = base64::engine::general_purpose::STANDARD.encode(bob_raw_key);
        assert_eq!(bob_key_b64.len(), 44);

        // Exact Element Web (`matrix-js-sdk` `ToDeviceKeyTransport`) schema observed on the wire:
        // both `keys` and `media_key` are single JSON objects (not arrays), with `member_id` and
        // `member: { id, claimed_device_id }` and no `call_id` / `device_id` / `sent_ts`.
        let element_web_payload = serde_json::json!({
            "room_id": "!VyZAjaES2lI_UttQJ0PRqPt9poFKdpSsUlIglQZv82E",
            "member_id": "@bob:localhost:LTf4g1Mn1I",
            "member": {
                "id": "@bob:localhost:LTf4g1Mn1I",
                "claimed_device_id": "LTf4g1Mn1I"
            },
            "media_key": {
                "index": 0,
                "key": bob_key_b64
            },
            "keys": {
                "index": 0,
                "key": bob_key_b64
            }
        });

        let (parsed, explicit_dev) = EncryptionKeysPayload::parse_wire_json(&element_web_payload)
            .expect("Element Web single-object media_key/keys payload must parse");
        assert_eq!(explicit_dev.as_deref(), Some("LTf4g1Mn1I"));
        assert_eq!(parsed.device_id, "LTf4g1Mn1I");
        assert_eq!(
            parsed.room_id.as_deref(),
            Some("!VyZAjaES2lI_UttQJ0PRqPt9poFKdpSsUlIglQZv82E")
        );
        assert_eq!(parsed.call_id, ROOM_CALL_ID);
        assert_eq!(
            parsed.keys.len(),
            1,
            "duplicate media_key + keys copies must not duplicate decoded key entries"
        );
        let decoded = parsed.decode_keys().expect("decode 32-byte key");
        assert_eq!(decoded.len(), 1);
        assert_eq!(decoded[0].0, 0);
        assert_eq!(decoded[0].1.as_slice(), &bob_raw_key);

        // Outbound serialization must emit Element Web's exact single-object `media_key`/`keys`,
        // `member_id`, and `member: { id, claimed_device_id }` while round-tripping cleanly.
        let ring = ParticipantKeyRing::with_seed(
            "@alice:localhost".to_owned(),
            "bzkkkyEsqF".to_owned(),
            [0x3Cu8; 32],
        );
        let outbound = ring.build_local_key_payload(
            "!VyZAjaES2lI_UttQJ0PRqPt9poFKdpSsUlIglQZv82E",
            1_765_870_282_000,
        );
        let wire_str = outbound
            .to_element_call_wire_json("@alice:localhost")
            .expect("serialize Element Call wire JSON");
        let wire_val: serde_json::Value =
            serde_json::from_str(&wire_str).expect("valid JSON object");

        assert_eq!(
            wire_val["room_id"],
            "!VyZAjaES2lI_UttQJ0PRqPt9poFKdpSsUlIglQZv82E"
        );
        assert_eq!(wire_val["member_id"], "@alice:localhost:bzkkkyEsqF");
        assert_eq!(wire_val["member"]["id"], "@alice:localhost:bzkkkyEsqF");
        assert_eq!(wire_val["member"]["claimed_device_id"], "bzkkkyEsqF");
        assert!(wire_val["media_key"].is_object());
        assert_eq!(wire_val["media_key"]["index"], 0);
        assert_eq!(wire_val["media_key"]["key"].as_str().unwrap().len(), 44);
        assert!(wire_val["keys"].is_object());
        assert_eq!(wire_val["keys"], wire_val["media_key"]);
        assert_eq!(wire_val["device_id"], "bzkkkyEsqF");
        assert_eq!(wire_val["call_id"], "");

        let (round_tripped, rt_explicit_dev) =
            EncryptionKeysPayload::parse_wire_json(&wire_val).expect("round-trip outbound wire");
        assert_eq!(rt_explicit_dev.as_deref(), Some("bzkkkyEsqF"));
        assert_eq!(round_tripped, outbound);

        // Security: conflicting top-level `device_id` vs `member.claimed_device_id` must fail.
        let conflicting = serde_json::json!({
            "room_id": "!VyZAjaES2lI_UttQJ0PRqPt9poFKdpSsUlIglQZv82E",
            "device_id": "REALDEV",
            "member": {
                "id": "@bob:localhost:SPOOFED",
                "claimed_device_id": "SPOOFED"
            },
            "media_key": { "index": 0, "key": bob_key_b64 }
        });
        assert!(EncryptionKeysPayload::parse_wire_json(&conflicting).is_err());

        // Malformed object without `index`/`key` must still fail cleanly.
        let malformed = serde_json::json!({
            "room_id": "!VyZAjaES2lI_UttQJ0PRqPt9poFKdpSsUlIglQZv82E",
            "keys": { "unexpected": true }
        });
        assert!(EncryptionKeysPayload::parse_wire_json(&malformed).is_err());
    }

    #[test]
    fn parse_call_member_state_key_device_id_handles_msc4143_and_underscored_user_ids() {
        assert_eq!(
            parse_call_member_state_key_device_id(
                "@bob:localhost",
                "_@bob:localhost_LTf4g1Mn1I_m.call"
            ),
            Some("LTf4g1Mn1I".to_owned())
        );
        assert_eq!(
            parse_call_member_state_key_device_id("@bob:localhost", "_@bob:localhost_LTf4g1Mn1I"),
            Some("LTf4g1Mn1I".to_owned())
        );
        assert_eq!(
            parse_call_member_state_key_device_id(
                "@bob:localhost",
                "@bob:localhost_LTf4g1Mn1I_m.call"
            ),
            Some("LTf4g1Mn1I".to_owned())
        );
        assert_eq!(
            parse_call_member_state_key_device_id(
                "@bob_dev:localhost:8008",
                "_@bob_dev:localhost:8008_DEV_1_m.call"
            ),
            Some("DEV_1".to_owned())
        );
        assert_eq!(
            parse_call_member_state_key_device_id("@bob:localhost", "@bob:localhost"),
            None
        );
        assert_eq!(
            parse_call_member_state_key_device_id("@bob:localhost", "_@other:localhost_DEV_m.call"),
            None
        );
    }

    #[test]
    fn find_active_other_own_devices_and_detect_same_user_takeover_rules() {
        let now = 1_000_000u64;
        let members = vec![
            // Own device renewal (must never trigger takeover)
            CallMemberRecord {
                user_id: "@alice:localhost".to_owned(),
                device_id: "DEV_A".to_owned(),
                state_key: "_@alice:localhost_DEV_A_m.call".to_owned(),
                created_ts_ms: now + 5_000,
                expires_ms: 60_000,
                foci_preferred: vec![],
            },
            // Different user newer (must never trigger takeover)
            CallMemberRecord {
                user_id: "@bob:localhost".to_owned(),
                device_id: "DEV_BOB".to_owned(),
                state_key: "_@bob:localhost_DEV_BOB_m.call".to_owned(),
                created_ts_ms: now + 5_000,
                expires_ms: 60_000,
                foci_preferred: vec![],
            },
            // Same user, different device, expired (ignored)
            CallMemberRecord {
                user_id: "@alice:localhost".to_owned(),
                device_id: "DEV_EXPIRED".to_owned(),
                state_key: "_@alice:localhost_DEV_EXPIRED_m.call".to_owned(),
                created_ts_ms: now - 10_000,
                expires_ms: 5_000,
                foci_preferred: vec![],
            },
            // Same user, different device, older than join_ts (ignored by takeover, listed as active other)
            CallMemberRecord {
                user_id: "@alice:localhost".to_owned(),
                device_id: "DEV_OLDER".to_owned(),
                state_key: "_@alice:localhost_DEV_OLDER_m.call".to_owned(),
                created_ts_ms: now - 1_000,
                expires_ms: 60_000,
                foci_preferred: vec![],
            },
            // Same user, different device, equal to join_ts (ignored by takeover)
            CallMemberRecord {
                user_id: "@alice:localhost".to_owned(),
                device_id: "DEV_EQUAL".to_owned(),
                state_key: "_@alice:localhost_DEV_EQUAL_m.call".to_owned(),
                created_ts_ms: now,
                expires_ms: 60_000,
                foci_preferred: vec![],
            },
        ];

        let others = find_active_other_own_devices(&members, "@alice:localhost", "DEV_A", now);
        assert_eq!(
            others
                .iter()
                .map(|m| m.device_id.as_str())
                .collect::<Vec<_>>(),
            vec!["DEV_EQUAL", "DEV_OLDER"]
        );
        assert!(
            detect_same_user_call_takeover(&members, "@alice:localhost", "DEV_A", now, now)
                .is_none()
        );

        let mut with_newer = members.clone();
        with_newer.push(CallMemberRecord {
            user_id: "@alice:localhost".to_owned(),
            device_id: "DEV_NEW".to_owned(),
            state_key: "_@alice:localhost_DEV_NEW_m.call".to_owned(),
            created_ts_ms: now + 1,
            expires_ms: 60_000,
            foci_preferred: vec![],
        });
        let takeover =
            detect_same_user_call_takeover(&with_newer, "@alice:localhost", "DEV_A", now, now + 10)
                .expect("newer other device must trigger takeover");
        assert_eq!(takeover.device_id, "DEV_NEW");
    }

    #[test]
    fn ensure_known_peer_is_additive_non_ratcheting_and_ignores_local_or_empty() {
        let mut ring =
            ParticipantKeyRing::with_seed("@alice:hs".to_owned(), "ADEV".to_owned(), [0x11; 32]);
        assert!(!ring.ensure_known_peer("@alice:hs", "ADEV"));
        assert!(!ring.ensure_known_peer("", "BDEV"));
        assert!(!ring.ensure_known_peer("@bob:hs", " "));
        assert_eq!(ring.expected_peer_count(), 0);
        assert_eq!(ring.local_key_index(), 0);

        assert!(ring.ensure_known_peer("@bob:hs", "BDEV"));
        assert!(!ring.ensure_known_peer("@bob:hs", "BDEV"));
        assert!(ring.ensure_known_peer("@carol:hs", "CDEV"));
        assert_eq!(ring.expected_peer_count(), 2);
        assert_eq!(ring.local_key_index(), 0);
    }
}
