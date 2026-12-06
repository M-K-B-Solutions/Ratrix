//! Pure SDK-agnostic domain types for Ratrix (`ratrix-core`).
//!
//! Zero `matrix-sdk` or `ruma` imports live here so `ratrix-ui` and pure reducer
//! unit tests never couple to protocol internals.

use std::{
    collections::{BTreeMap, BTreeSet},
    fmt,
};

use serde::{Deserialize, Serialize};
use zeroize::Zeroize;

/// Scrubs a mutable string buffer's backing bytes in place.
#[inline]
pub fn zeroize_string(s: &mut String) {
    s.zeroize();
}

/// Redacting, drop-zeroizing container for sensitive user secrets
/// (passphrases, recovery keys, store passwords).
///
/// Intentionally does not implement `Serialize` or `Display`, and masks its
/// contents in `Debug` output so secrets never leak to logs or snapshots.
#[derive(Clone, PartialEq, Eq)]
pub struct SecretString(String);

impl SecretString {
    #[inline]
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    #[inline]
    pub fn expose(&self) -> &str {
        &self.0
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl From<String> for SecretString {
    #[inline]
    fn from(value: String) -> Self {
        Self(value)
    }
}

impl From<&str> for SecretString {
    #[inline]
    fn from(value: &str) -> Self {
        Self(value.to_owned())
    }
}

impl fmt::Debug for SecretString {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("\"[REDACTED]\"")
    }
}

impl Zeroize for SecretString {
    fn zeroize(&mut self) {
        self.0.zeroize();
    }
}

impl Drop for SecretString {
    fn drop(&mut self) {
        self.0.zeroize();
    }
}

/// Synthetic Space ID grouping Direct Messages and rooms not attached to any Matrix Space.
pub const SYNTHETIC_DM_SPACE_ID: &str = "__ratrix_direct__";

/// Switchable top-level window layouts (`SPEC.md` §5.4).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum LayoutMode {
    /// Narrow Space icon rail | Room & Voice channel tree + user bar | Wide main chat pane.
    #[default]
    LayoutA,
    /// Compact left room rail | Dominant central call/screenshare stage | Collapsible right chat drawer.
    LayoutB,
    /// Razor-thin top monospace status bar + full-width canvas + `Ctrl+K` command switcher.
    LayoutC,
}

impl LayoutMode {
    pub const ALL: [Self; 3] = [Self::LayoutA, Self::LayoutB, Self::LayoutC];

    #[inline]
    pub const fn code(self) -> &'static str {
        match self {
            Self::LayoutA => "A",
            Self::LayoutB => "B",
            Self::LayoutC => "C",
        }
    }

    #[inline]
    pub const fn badge(self) -> &'static str {
        match self {
            Self::LayoutA => "[LAYOUT: A]",
            Self::LayoutB => "[LAYOUT: B]",
            Self::LayoutC => "[LAYOUT: C]",
        }
    }

    #[inline]
    pub const fn title(self) -> &'static str {
        match self {
            Self::LayoutA => "Layout A — Classic 3-Pane Split (Default)",
            Self::LayoutB => "Layout B — Voice-First Stage + Collapsible Chat",
            Self::LayoutC => "Layout C — Minimal Zero-Sidebar Command-First",
        }
    }

    #[inline]
    pub const fn description(self) -> &'static str {
        match self {
            Self::LayoutA => {
                "Narrow Space icon rail | Room & Voice channel tree with persistent bottom mic/deafen/settings bar | Wide main chat pane."
            }
            Self::LayoutB => {
                "Compact left room rail | Dominant central live screenshare/call stage with top telemetry HUD + bottom controls | Collapsible right-side text chat drawer."
            }
            Self::LayoutC => {
                "Razor-thin top monospace status bar + full-width active chat/stage canvas + crisp Ctrl+K quick-jump command palette."
            }
        }
    }
}

/// System-level desktop behavior settings (`SPEC.md` §4.7).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SystemSettings {
    pub minimize_to_tray_on_close: bool,
    pub desktop_notifications: bool,
}

impl SystemSettings {
    pub const TRAY_OFF_DESCRIPTION: &'static str =
        "Closing the window exits Ratrix immediately and frees 100% of RAM/CPU.";
    pub const TRAY_ON_DESCRIPTION: &'static str =
        "Closing the window hides Ratrix to the system tray so DMs and active voice calls continue running quietly.";

    pub const NOTIFICATIONS_ON_DESCRIPTION: &'static str =
        "Sends native Linux/Windows OS notifications for incoming DMs and mentions.";
    pub const NOTIFICATIONS_OFF_DESCRIPTION: &'static str = "Silent unless the window is focused.";
}

impl Default for SystemSettings {
    fn default() -> Self {
        Self {
            minimize_to_tray_on_close: false,
            desktop_notifications: true,
        }
    }
}

/// Active Matrix account session metadata.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionMeta {
    pub homeserver_url: String,
    pub user_id: String,
    pub device_id: String,
    pub cross_signing_ready: bool,
}

/// Result of discovering authentication flows advertised by a Matrix homeserver.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HomeserverAuthDiscovery {
    pub input: String,
    pub resolved_homeserver_url: String,
    pub oauth_supported: bool,
    pub oauth_issuer: Option<String>,
    pub password_supported: bool,
}

/// Matrix E2EE Secret Storage & Key Backup recovery status.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum RecoveryState {
    #[default]
    Unknown,
    Disabled,
    Enabled,
    Incomplete,
}

impl RecoveryState {
    #[inline]
    pub const fn tag(self) -> &'static str {
        match self {
            Self::Unknown => "RECOVERY: UNKNOWN",
            Self::Disabled => "RECOVERY: DISABLED",
            Self::Enabled => "RECOVERY: ENABLED",
            Self::Incomplete => "RECOVERY: INCOMPLETE",
        }
    }
}

/// Single-account authentication state machine.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum AuthState {
    #[default]
    LoggedOut,
    Discovering {
        homeserver_input: String,
    },
    AwaitingOAuthBrowser {
        homeserver_url: String,
        authorization_url: String,
        redirect_uri: String,
    },
    Authenticating {
        homeserver_url: String,
        username: String,
    },
    LoggedIn(SessionMeta),
    Failed {
        homeserver_url: String,
        username: String,
        reason: String,
    },
}

impl AuthState {
    #[inline]
    pub fn session(&self) -> Option<&SessionMeta> {
        match self {
            Self::LoggedIn(meta) => Some(meta),
            _ => None,
        }
    }

    #[inline]
    pub fn user_id(&self) -> Option<&str> {
        self.session().map(|s| s.user_id.as_str())
    }
}

/// Sliding Sync / background network loop lifecycle.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum SyncLifecycle {
    #[default]
    Offline,
    Connecting,
    Syncing,
    Reconnecting,
}

impl SyncLifecycle {
    #[inline]
    pub const fn tag(self) -> &'static str {
        match self {
            Self::Offline => "[SYNC: OFFLINE]",
            Self::Connecting => "[SYNC: CONNECTING]",
            Self::Syncing => "[SYNC: LIVE]",
            Self::Reconnecting => "[SYNC: RECONNECTING]",
        }
    }
}

/// Unambiguous monospace encryption status indicator (`SPEC.md` §4.1 & §5.3).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum E2eeBannerState {
    #[default]
    Offline,
    Unencrypted,
    Unverified,
    Verified,
}

impl E2eeBannerState {
    #[inline]
    pub const fn tag(self) -> &'static str {
        match self {
            Self::Offline => "[E2EE: OFFLINE]",
            Self::Unencrypted => "[E2EE: NONE]",
            Self::Unverified => "[E2EE: UNVERIFIED]",
            Self::Verified => "[E2EE: VERIFIED]",
        }
    }
}

/// Single Short Authentication String (SAS) emoji symbol + canonical spec label.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SasEmoji {
    pub symbol: String,
    pub description: String,
}

/// Stage of an interactive SAS / cross-signing verification session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum VerificationStage {
    Requested {
        initiated_by_us: bool,
    },
    Ready,
    KeysExchanged {
        emojis: Option<Box<[SasEmoji; 7]>>,
        decimals: (u16, u16, u16),
    },
    ConfirmedWaitingPeer,
    Done,
    Cancelled {
        reason: String,
    },
}

/// Active interactive verification flow tracked in `AppState`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VerificationSession {
    pub flow_id: String,
    pub other_user_id: String,
    pub other_device_id: Option<String>,
    pub stage: VerificationStage,
}

/// Matrix Space (or synthetic DM/ungrouped container) in the navigation rail.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpaceItem {
    pub id: String,
    pub code: String,
    pub name: String,
    pub child_room_ids: Vec<String>,
    pub is_synthetic_dm_bucket: bool,
}

impl SpaceItem {
    /// Derives a crisp 2-character uppercase monogram code for a Space name.
    pub fn derive_code(name: &str) -> String {
        let mut words = name
            .split(|c: char| !c.is_alphanumeric())
            .filter(|w| !w.is_empty());
        match (words.next(), words.next()) {
            (Some(w1), Some(w2)) => {
                let c1 = w1.chars().next().unwrap_or('S').to_ascii_uppercase();
                let c2 = w2.chars().next().unwrap_or('P').to_ascii_uppercase();
                format!("{c1}{c2}")
            }
            (Some(w1), None) => {
                let mut chars = w1.chars().map(|c| c.to_ascii_uppercase());
                let c1 = chars.next().unwrap_or('S');
                let c2 = chars.next().unwrap_or('P');
                format!("{c1}{c2}")
            }
            _ => "SP".to_owned(),
        }
    }

    pub fn synthetic_dm_bucket(child_room_ids: Vec<String>) -> Self {
        Self {
            id: SYNTHETIC_DM_SPACE_ID.to_owned(),
            code: "DM".to_owned(),
            name: "DIRECT & UNGROUPED".to_owned(),
            child_room_ids,
            is_synthetic_dm_bucket: true,
        }
    }
}

/// Channel modality within a Space.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum RoomKind {
    Text,
    Voice,
}

/// Joined or invited Matrix room summary.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoomItem {
    pub id: String,
    pub space_id: String,
    pub name: String,
    pub topic: String,
    pub kind: RoomKind,
    pub is_direct: bool,
    #[serde(default)]
    pub dm_peer_mxid: Option<String>,
    pub is_encrypted: bool,
    pub is_invited: bool,
    pub unread_count: u32,
    pub active_participants: usize,
}

/// Preview metadata for an unjoined (including previously left) text or voice child room
/// belonging to a joined Matrix Space.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpaceChildPreview {
    pub room_id: String,
    pub space_id: String,
    pub name: String,
    pub topic: String,
    pub is_voice: bool,
    pub via: Vec<String>,
    pub member_count: Option<u64>,
}

/// Extracts the localpart from a Matrix MXID (`@alice:example.org` -> `alice`).
/// Returns the trimmed input unchanged if it is not formatted like an MXID.
pub fn mxid_localpart(mxid: &str) -> &str {
    let trimmed = mxid.trim();
    if let Some(rest) = trimmed.strip_prefix('@') {
        if let Some((localpart, server)) = rest.split_once(':') {
            if !localpart.is_empty() && !server.is_empty() {
                return localpart;
            }
        }
    }
    trimmed
}

/// Formats a Matrix user or DM display label from an optional display name and a
/// fallback MXID/room ID.
/// - Non-empty display names are returned trimmed (and stripped if MXID-formatted).
/// - Empty/missing display names fall back to `mxid_localpart(fallback)`.
pub fn format_display_label(display_name: Option<&str>, fallback: &str) -> String {
    if let Some(raw) = display_name {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            return mxid_localpart(trimmed).to_owned();
        }
    }
    mxid_localpart(fallback).to_owned()
}

/// Maximum byte length of a fully-qualified Matrix User ID (Matrix spec: 255 bytes).
pub const MAX_MXID_LEN: usize = 255;

/// Maximum byte size allowed when uploading a Space avatar image (8 MiB).
pub const MAX_SPACE_AVATAR_BYTES: usize = 8 * 1024 * 1024;

/// Maximum number of characters accepted for a user directory search term.
pub const MAX_USER_SEARCH_QUERY_CHARS: usize = 128;

/// Default and maximum result caps for `CoreCommand::SearchUsers`.
pub const DEFAULT_USER_SEARCH_LIMIT: u32 = 20;
pub const MAX_USER_SEARCH_LIMIT: u32 = 50;

/// Validates and normalizes a fully-qualified Matrix User ID (`@localpart:server[:port]`).
///
/// Pure, SDK-agnostic shape validation shared by `ratrix-core` reducers and `ratrix-ui` forms:
/// - trims surrounding whitespace and rejects interior whitespace / control characters,
/// - requires a leading `@`, a non-empty localpart without `:`, and a non-empty server name,
/// - validates the server name charset (`A-Z a-z 0-9 . - [ ] :`) and an optional numeric port,
/// - enforces the 255-byte spec limit.
pub fn validate_matrix_user_id(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("Enter a Matrix User ID (@user:server).".to_owned());
    }
    if trimmed.len() > MAX_MXID_LEN {
        return Err(format!(
            "Matrix User ID must be {MAX_MXID_LEN} bytes or fewer."
        ));
    }
    if trimmed.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err("Matrix User ID cannot contain spaces or control characters.".to_owned());
    }
    let Some(rest) = trimmed.strip_prefix('@') else {
        return Err(format!(
            "Invalid Matrix User ID `{trimmed}` (expected @user:server)."
        ));
    };
    let Some((localpart, server)) = rest.split_once(':') else {
        return Err(format!(
            "Matrix User ID `{trimmed}` must include `:server` (e.g. @alice:matrix.org)."
        ));
    };
    if localpart.is_empty() {
        return Err("Matrix User ID localpart cannot be empty.".to_owned());
    }
    if !is_valid_server_name(server) {
        return Err(format!(
            "Matrix User ID `{trimmed}` has an invalid server name `{server}`."
        ));
    }
    Ok(trimmed.to_owned())
}

/// Validates a Matrix server name (`host[:port]`, including bracketed IPv6 literals).
fn is_valid_server_name(server: &str) -> bool {
    if server.is_empty() {
        return false;
    }
    let (host, port) = if let Some(after_bracket) = server.strip_prefix('[') {
        let Some((ipv6, tail)) = after_bracket.split_once(']') else {
            return false;
        };
        if ipv6.is_empty()
            || !ipv6
                .chars()
                .all(|c| c.is_ascii_hexdigit() || c == ':' || c == '.')
        {
            return false;
        }
        match tail {
            "" => (ipv6, None),
            t => match t.strip_prefix(':') {
                Some(p) => (ipv6, Some(p)),
                None => return false,
            },
        }
    } else {
        match server.split_once(':') {
            Some((h, p)) => (h, Some(p)),
            None => (server, None),
        }
    };
    if !server.starts_with('[')
        && (host.is_empty()
            || !host
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-'))
    {
        return false;
    }
    match port {
        None => true,
        Some(p) => {
            !p.is_empty()
                && p.len() <= 5
                && p.chars().all(|c| c.is_ascii_digit())
                && p.parse::<u16>().is_ok_and(|num| num > 0)
        }
    }
}

/// Validates raw Space avatar image bytes by size cap and strict magic-byte sniffing.
///
/// Never relies on filename extensions: accepts only PNG, JPEG, and WebP payloads
/// up to [`MAX_SPACE_AVATAR_BYTES`] and returns the verified canonical MIME type.
pub fn validate_space_avatar_bytes(bytes: &[u8]) -> Result<&'static str, String> {
    if bytes.is_empty() {
        return Err("Space avatar image cannot be empty.".to_owned());
    }
    if bytes.len() > MAX_SPACE_AVATAR_BYTES {
        return Err(format!(
            "Space avatar image must be {} MiB or smaller.",
            MAX_SPACE_AVATAR_BYTES / (1024 * 1024)
        ));
    }
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        return Ok("image/png");
    }
    if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        return Ok("image/jpeg");
    }
    if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        return Ok("image/webp");
    }
    Err("Space avatar must be a valid PNG, JPEG, or WebP image.".to_owned())
}

/// Validates, trims, skips blank entries, and deduplicates a list of Matrix User IDs
/// (preserving first-seen order). Returns an error on the first malformed `@user:server`.
pub fn validate_space_invite_list<S: AsRef<str>>(raw_ids: &[S]) -> Result<Vec<String>, String> {
    let mut normalized = Vec::with_capacity(raw_ids.len());
    let mut seen = BTreeSet::new();
    for raw in raw_ids {
        let trimmed = raw.as_ref().trim();
        if trimmed.is_empty() {
            continue;
        }
        let valid = validate_matrix_user_id(trimmed)?;
        if seen.insert(valid.clone()) {
            normalized.push(valid);
        }
    }
    Ok(normalized)
}

/// Parses a comma-, semicolon-, or newline-delimited list of Space invite MXIDs and validates
/// every non-empty entry via [`validate_space_invite_list`].
pub fn parse_space_invite_input(raw: &str) -> Result<Vec<String>, String> {
    let entries: Vec<&str> = raw.split([',', '\n', '\r', ';']).collect();
    validate_space_invite_list(&entries)
}

/// Normalizes a free-form user directory search term (trimmed, non-empty, length-capped).
pub fn normalize_user_search_query(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    Some(trimmed.chars().take(MAX_USER_SEARCH_QUERY_CHARS).collect())
}

/// Single user directory hit returned by `CoreCommand::SearchUsers`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UserSearchResult {
    pub user_id: String,
    pub display_name: Option<String>,
    pub avatar_url: Option<String>,
}

impl UserSearchResult {
    /// Resolved display label (display name, else MXID localpart).
    pub fn display_label(&self) -> String {
        format_display_label(self.display_name.as_deref(), &self.user_id)
    }
}

/// Pending incoming room / DM / Space invite awaiting `[ACCEPT]` or `[DECLINE]`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingInvite {
    pub room_id: String,
    pub name: String,
    /// MXID of the user who sent the invite, when known.
    pub inviter: Option<String>,
    #[serde(default)]
    pub inviter_display_name: Option<String>,
    pub is_direct: bool,
    #[serde(default)]
    pub is_space: bool,
}

impl PendingInvite {
    /// Compact monospace kind tag (`[DM]`, `[SPACE]`, `[ROOM]`).
    pub const fn kind_tag(&self) -> &'static str {
        if self.is_direct {
            "[DM]"
        } else if self.is_space {
            "[SPACE]"
        } else {
            "[ROOM]"
        }
    }

    /// Resolved inviter label (display name, else MXID localpart), if the inviter is known.
    pub fn inviter_label(&self) -> Option<String> {
        self.inviter
            .as_deref()
            .map(|mxid| format_display_label(self.inviter_display_name.as_deref(), mxid))
    }
}

/// Outbound delivery status for timeline messages.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum DeliveryState {
    Sending { client_txn_id: String },
    Sent,
    Failed { error: String },
}

/// Compact inline preview of a replied-to event (`m.in_reply_to`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReplyPreview {
    pub target_event_id: String,
    pub sender: Option<String>,
    #[serde(default)]
    pub sender_display_name: Option<String>,
    pub snippet: String,
}

impl ReplyPreview {
    /// Returns the resolved display name for the replied-to sender, or `"event"` if unknown.
    pub fn display_sender(&self) -> String {
        match self.sender.as_deref() {
            Some(raw) => format_display_label(self.sender_display_name.as_deref(), raw),
            None => self
                .sender_display_name
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("event")
                .to_owned(),
        }
    }
}

/// Aggregated thread metadata attached to a thread root event (`m.thread`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThreadSummary {
    pub root_event_id: String,
    pub reply_count: usize,
    pub latest_reply_sender: Option<String>,
    #[serde(default)]
    pub latest_reply_sender_display_name: Option<String>,
    pub latest_reply_snippet: Option<String>,
}

/// Deterministic set of senders for a single reaction key (`m.reaction`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReactionGroup {
    pub key: String,
    pub senders: BTreeSet<String>,
}

/// Lightweight attachment metadata stored inside `AppState` (raw bytes stay out of `AppState`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttachmentMeta {
    pub filename: String,
    pub mime_type: String,
    pub size_bytes: Option<u64>,
    pub is_encrypted: bool,
    #[serde(default)]
    pub width: Option<u32>,
    #[serde(default)]
    pub height: Option<u32>,
}

/// Lightweight MSC2545 / Matrix `m.sticker` metadata stored in `AppState`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StickerMeta {
    pub body: String,
    pub mxc_uri: String,
    pub mime_type: String,
    pub width: Option<u32>,
    pub height: Option<u32>,
}

/// Content variant of a timeline item.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum TimelinePayload {
    Text {
        body: String,
        #[serde(default)]
        inline_emotes: BTreeMap<String, String>,
    },
    Sticker(StickerMeta),
    Attachment(AttachmentMeta),
    UnableToDecrypt {
        session_id: Option<String>,
    },
    Redacted,
}

impl TimelinePayload {
    pub fn short_snippet(&self) -> String {
        match self {
            Self::Text { body, .. } => {
                let trimmed = body.trim();
                let mut out: String = trimmed.chars().take(64).collect();
                if trimmed.chars().count() > 64 {
                    out.push_str("...");
                }
                out
            }
            Self::Sticker(meta) => format!("[sticker: {}]", meta.body),
            Self::Attachment(meta) => format!("[attachment: {}]", meta.filename),
            Self::UnableToDecrypt { .. } => "[encrypted message]".to_owned(),
            Self::Redacted => "[redacted]".to_owned(),
        }
    }
}

/// Normalized room timeline entry rendered without per-message card borders.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TimelineEventItem {
    pub event_id: String,
    pub room_id: String,
    pub sender: String,
    #[serde(default)]
    pub sender_display_name: Option<String>,
    pub timestamp_ms: u64,
    pub formatted_time: String,
    pub payload: TimelinePayload,
    pub in_reply_to: Option<ReplyPreview>,
    pub thread_root_id: Option<String>,
    pub thread_summary: Option<ThreadSummary>,
    pub reactions: Vec<ReactionGroup>,
    pub is_encrypted: bool,
    pub delivery: DeliveryState,
    #[serde(default)]
    pub is_edited: bool,
    #[serde(default)]
    pub latest_edit_ts_ms: Option<u64>,
}

impl TimelineEventItem {
    /// Returns the resolved member display name, falling back to the stripped MXID localpart.
    pub fn display_sender(&self) -> String {
        format_display_label(self.sender_display_name.as_deref(), &self.sender)
    }
}

/// Buffered `m.replace` edit received before its target timeline event was paginated in.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingEdit {
    pub edit_event_id: String,
    pub sender: String,
    pub new_body: String,
    #[serde(default)]
    pub inline_emotes: BTreeMap<String, String>,
    pub edited_ts_ms: u64,
}

/// Per-room timeline buffer and backward pagination cursor status.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoomTimelineState {
    pub items: Vec<TimelineEventItem>,
    pub has_more_back: bool,
    pub loading_back: bool,
    #[serde(default)]
    pub pending_edits: BTreeMap<String, PendingEdit>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secret_string_redacts_debug_and_zeroizes() {
        let mut secret = SecretString::new("EsTc-recovery-key-example");
        assert_eq!(format!("{secret:?}"), "\"[REDACTED]\"");
        assert_eq!(secret.expose(), "EsTc-recovery-key-example");
        assert!(!secret.is_empty());

        secret.zeroize();
        assert!(secret.is_empty());

        let mut buf = String::from("temporary-passphrase");
        zeroize_string(&mut buf);
        assert!(buf.is_empty());
    }

    #[test]
    fn recovery_state_tags_are_explicit() {
        assert_eq!(RecoveryState::Unknown.tag(), "RECOVERY: UNKNOWN");
        assert_eq!(RecoveryState::Disabled.tag(), "RECOVERY: DISABLED");
        assert_eq!(RecoveryState::Enabled.tag(), "RECOVERY: ENABLED");
        assert_eq!(RecoveryState::Incomplete.tag(), "RECOVERY: INCOMPLETE");
    }

    #[test]
    fn format_display_label_resolves_names_and_mxid_localparts() {
        // Display name present -> returned trimmed
        assert_eq!(
            format_display_label(Some("  Alice Smith  "), "@alice:matrix.org"),
            "Alice Smith"
        );
        // Display name is an MXID string -> stripped to localpart
        assert_eq!(
            format_display_label(Some("@bob:example.org:8448"), "@bob:example.org:8448"),
            "bob"
        );
        // Empty or missing display name -> stripped localpart from fallback MXID
        assert_eq!(
            format_display_label(Some("   "), "@carol:homeserver.net"),
            "carol"
        );
        assert_eq!(format_display_label(None, "@dave:localhost"), "dave");
        // Already-clean room name preserved
        assert_eq!(
            format_display_label(Some("General Chat"), "!room:matrix.org"),
            "General Chat"
        );
        // Non-MXID fallback preserved
        assert_eq!(
            format_display_label(None, "!room:matrix.org"),
            "!room:matrix.org"
        );
    }

    #[test]
    fn validate_matrix_user_id_accepts_well_formed_ids_and_trims() {
        assert_eq!(
            validate_matrix_user_id("  @alice:matrix.org  ").unwrap(),
            "@alice:matrix.org"
        );
        assert_eq!(
            validate_matrix_user_id("@bob:localhost:8008").unwrap(),
            "@bob:localhost:8008"
        );
        assert_eq!(
            validate_matrix_user_id("@carol.d_e=f/g+h:sub.example-host.org").unwrap(),
            "@carol.d_e=f/g+h:sub.example-host.org"
        );
        assert_eq!(
            validate_matrix_user_id("@v6:[::1]:8448").unwrap(),
            "@v6:[::1]:8448"
        );
        assert_eq!(validate_matrix_user_id("@v6:[::1]").unwrap(), "@v6:[::1]");
    }

    #[test]
    fn validate_matrix_user_id_rejects_malformed_ids() {
        for bad in [
            "",
            "   ",
            "alice:matrix.org",
            "@alice",
            "@:matrix.org",
            "@alice:",
            "@ali ce:matrix.org",
            "@alice:matrix.org:",
            "@alice:matrix.org:80a",
            "@alice:matrix.org:0",
            "@alice:matrix.org:99999",
            "@alice:matrix.org:123456",
            "@alice:matr!x.org",
            "@alice::8008",
            "@alice:[::1",
            "@alice:[]",
            "@alice:[::1]x",
            "!room:matrix.org",
            "#alias:matrix.org",
        ] {
            assert!(
                validate_matrix_user_id(bad).is_err(),
                "expected `{bad}` to be rejected"
            );
        }
        let too_long = format!("@{}:example.org", "a".repeat(MAX_MXID_LEN));
        assert!(validate_matrix_user_id(&too_long).is_err());
    }

    #[test]
    fn normalize_user_search_query_trims_and_caps() {
        assert_eq!(normalize_user_search_query("   "), None);
        assert_eq!(
            normalize_user_search_query("  alice ").as_deref(),
            Some("alice")
        );
        let long = "x".repeat(MAX_USER_SEARCH_QUERY_CHARS + 20);
        assert_eq!(
            normalize_user_search_query(&long).map(|q| q.chars().count()),
            Some(MAX_USER_SEARCH_QUERY_CHARS)
        );
    }

    #[test]
    fn pending_invite_and_search_result_labels() {
        let dm = PendingInvite {
            room_id: "!dm:hs".to_owned(),
            name: "Alice".to_owned(),
            inviter: Some("@alice:hs".to_owned()),
            inviter_display_name: None,
            is_direct: true,
            is_space: false,
        };
        assert_eq!(dm.kind_tag(), "[DM]");
        assert_eq!(dm.inviter_label().as_deref(), Some("alice"));

        let space = PendingInvite {
            is_direct: false,
            is_space: true,
            inviter: None,
            ..dm.clone()
        };
        assert_eq!(space.kind_tag(), "[SPACE]");
        assert_eq!(space.inviter_label(), None);

        let room = PendingInvite {
            is_direct: false,
            is_space: false,
            inviter_display_name: Some("Bob B".to_owned()),
            ..dm
        };
        assert_eq!(room.kind_tag(), "[ROOM]");
        assert_eq!(room.inviter_label().as_deref(), Some("Bob B"));

        let hit = UserSearchResult {
            user_id: "@carol:hs".to_owned(),
            display_name: Some("  ".to_owned()),
            avatar_url: None,
        };
        assert_eq!(hit.display_label(), "carol");
    }

    #[test]
    fn timeline_and_reply_display_sender_use_display_name_or_localpart() {
        let mut item = TimelineEventItem {
            event_id: "$e1".to_owned(),
            room_id: "!r:hs".to_owned(),
            sender: "@alice:hs".to_owned(),
            sender_display_name: Some("Alice".to_owned()),
            timestamp_ms: 1_000,
            formatted_time: "00:00:01".to_owned(),
            payload: TimelinePayload::Redacted,
            in_reply_to: None,
            thread_root_id: None,
            thread_summary: None,
            reactions: Vec::new(),
            is_encrypted: true,
            delivery: DeliveryState::Sent,
            is_edited: false,
            latest_edit_ts_ms: None,
        };
        assert_eq!(item.display_sender(), "Alice");
        item.sender_display_name = None;
        assert_eq!(item.display_sender(), "alice");

        let reply_named = ReplyPreview {
            target_event_id: "$e0".to_owned(),
            sender: Some("@bob:hs".to_owned()),
            sender_display_name: Some("Bobby".to_owned()),
            snippet: "hi".to_owned(),
        };
        assert_eq!(reply_named.display_sender(), "Bobby");

        let reply_localpart = ReplyPreview {
            target_event_id: "$e0".to_owned(),
            sender: Some("@bob:hs".to_owned()),
            sender_display_name: None,
            snippet: "hi".to_owned(),
        };
        assert_eq!(reply_localpart.display_sender(), "bob");

        let reply_unknown = ReplyPreview {
            target_event_id: "$e0".to_owned(),
            sender: None,
            sender_display_name: None,
            snippet: String::new(),
        };
        assert_eq!(reply_unknown.display_sender(), "event");
    }

    #[test]
    fn validate_space_avatar_bytes_checks_magic_bytes_and_size() {
        let png = b"\x89PNG\r\n\x1a\n\x00\x00\x00\x0dIHDR";
        assert_eq!(validate_space_avatar_bytes(png), Ok("image/png"));

        let jpeg = [0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10];
        assert_eq!(validate_space_avatar_bytes(&jpeg), Ok("image/jpeg"));

        let webp = b"RIFF\x24\x00\x00\x00WEBPVP8 ";
        assert_eq!(validate_space_avatar_bytes(webp), Ok("image/webp"));

        let mut max_png = vec![0u8; MAX_SPACE_AVATAR_BYTES];
        max_png[..8].copy_from_slice(b"\x89PNG\r\n\x1a\n");
        assert_eq!(validate_space_avatar_bytes(&max_png), Ok("image/png"));

        assert!(validate_space_avatar_bytes(&[]).is_err());

        let mut oversized = vec![0u8; MAX_SPACE_AVATAR_BYTES + 1];
        oversized[..8].copy_from_slice(b"\x89PNG\r\n\x1a\n");
        assert!(validate_space_avatar_bytes(&oversized).is_err());

        for bad in [
            b"<svg xmlns=\"http://www.w3.org/2000/svg\"></svg>".as_slice(),
            b"plain text disguised as image".as_slice(),
            b"GIF89a\x01\x00\x01\x00".as_slice(),
            b"RIFF\x24\x00\x00\x00WAVEfmt ".as_slice(),
            b"RIFF1234".as_slice(),
            &[0xFF, 0xD8],
        ] {
            assert!(
                validate_space_avatar_bytes(bad).is_err(),
                "expected non-PNG/JPEG/WebP payload to be rejected"
            );
        }
    }

    #[test]
    fn space_invite_list_parser_trims_skips_blanks_deduplicates_and_rejects_invalid() {
        let raw = vec![
            "  @alice:matrix.org  ".to_owned(),
            "   ".to_owned(),
            "".to_owned(),
            "@bob:localhost:8008".to_owned(),
            "@alice:matrix.org".to_owned(),
        ];
        assert_eq!(
            validate_space_invite_list(&raw).expect("valid invite list"),
            vec![
                "@alice:matrix.org".to_owned(),
                "@bob:localhost:8008".to_owned()
            ]
        );

        assert_eq!(
            parse_space_invite_input(
                " @alice:matrix.org, \n ; @carol:example.org , @alice:matrix.org "
            )
            .expect("parsed input"),
            vec![
                "@alice:matrix.org".to_owned(),
                "@carol:example.org".to_owned()
            ]
        );

        let err = validate_space_invite_list(&[
            "@alice:matrix.org".to_owned(),
            "not-an-mxid".to_owned(),
            "@bob:matrix.org".to_owned(),
        ])
        .expect_err("must reject invalid mxid");
        assert!(err.contains("not-an-mxid"));
    }
}
