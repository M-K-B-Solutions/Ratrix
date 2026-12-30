//! Pure SDK-agnostic domain types for Ratrix (`ratrix-core`).
//!
//! Zero `matrix-sdk` or `ruma` imports live here so `ratrix-ui` and pure reducer
//! unit tests never couple to protocol internals.

use std::{
    cmp::Ordering,
    collections::{BTreeMap, BTreeSet},
    fmt,
};

use serde::{Deserialize, Serialize};
use zeroize::{Zeroize, Zeroizing};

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

/// Redacting, drop-zeroizing secret wrapper for 4S recovery keys and passphrases.
///
/// Wraps [`Zeroizing<String>`] so backing memory is scrubbed on drop, intentionally
/// omits `Serialize`/`Deserialize`/`Display`, and always formats as `[REDACTED]` in `Debug`.
#[derive(Clone, PartialEq, Eq)]
pub struct RedactedSecret(Zeroizing<String>);

impl RedactedSecret {
    #[inline]
    pub fn new(value: impl Into<String>) -> Self {
        Self(Zeroizing::new(value.into()))
    }

    #[inline]
    pub fn as_str(&self) -> &str {
        self.0.as_str()
    }

    #[inline]
    pub fn expose(&self) -> &str {
        self.0.as_str()
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl From<String> for RedactedSecret {
    #[inline]
    fn from(value: String) -> Self {
        Self(Zeroizing::new(value))
    }
}

impl From<&str> for RedactedSecret {
    #[inline]
    fn from(value: &str) -> Self {
        Self(Zeroizing::new(value.to_owned()))
    }
}

impl From<SecretString> for RedactedSecret {
    #[inline]
    fn from(value: SecretString) -> Self {
        Self::new(value.expose())
    }
}

impl From<RedactedSecret> for SecretString {
    #[inline]
    fn from(value: RedactedSecret) -> Self {
        Self::new(value.as_str())
    }
}

impl fmt::Debug for RedactedSecret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[REDACTED]")
    }
}

impl Zeroize for RedactedSecret {
    fn zeroize(&mut self) {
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
            minimize_to_tray_on_close: true,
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
    #[serde(default)]
    pub oauth_create_account_supported: bool,
    #[serde(default)]
    pub account_management_url: Option<String>,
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

/// Canonical Matrix 4S Secret Storage & Key Backup state kind.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum RecoveryStateKind {
    #[default]
    Unknown,
    Enabled,
    Disabled,
    Incomplete,
}

impl RecoveryStateKind {
    #[inline]
    pub const fn tag(self) -> &'static str {
        match self {
            Self::Unknown => "RECOVERY: UNKNOWN",
            Self::Enabled => "RECOVERY: ENABLED",
            Self::Disabled => "RECOVERY: DISABLED",
            Self::Incomplete => "RECOVERY: INCOMPLETE",
        }
    }
}

impl From<RecoveryState> for RecoveryStateKind {
    #[inline]
    fn from(value: RecoveryState) -> Self {
        match value {
            RecoveryState::Unknown => Self::Unknown,
            RecoveryState::Enabled => Self::Enabled,
            RecoveryState::Disabled => Self::Disabled,
            RecoveryState::Incomplete => Self::Incomplete,
        }
    }
}

impl From<RecoveryStateKind> for RecoveryState {
    #[inline]
    fn from(value: RecoveryStateKind) -> Self {
        match value {
            RecoveryStateKind::Unknown => Self::Unknown,
            RecoveryStateKind::Enabled => Self::Enabled,
            RecoveryStateKind::Disabled => Self::Disabled,
            RecoveryStateKind::Incomplete => Self::Incomplete,
        }
    }
}

/// Unified 4S Secret Storage, Cross-Signing, and Key Backup status snapshot for UI modals.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecoveryStatusSnapshot {
    pub state: RecoveryStateKind,
    pub is_cross_signing_ready: bool,
    pub is_backup_enabled: bool,
    pub is_current_device_verified: bool,
    pub busy: bool,
    pub last_error: Option<String>,
    #[serde(skip)]
    pub generated_recovery_key: Option<RedactedSecret>,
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

/// Canonical phase of an interactive SAS / cross-signing verification flow.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum VerificationPhase {
    Requested,
    Ready,
    Started,
    Confirmed,
    Done,
    Cancelled { reason: String },
}

/// UI-ready interactive verification state tracked on [`AppState::active_verification`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActiveVerificationState {
    pub flow_id: String,
    pub other_user_id: String,
    pub other_device_id: Option<String>,
    pub is_self_verification: bool,
    pub phase: VerificationPhase,
    pub emojis: Vec<SasEmoji>,
    pub decimals: Option<[u16; 3]>,
}

impl ActiveVerificationState {
    /// Projects this state into the legacy [`VerificationSession`] representation.
    pub fn to_verification_session(&self, initiated_by_us: bool) -> VerificationSession {
        let stage = match &self.phase {
            VerificationPhase::Requested => VerificationStage::Requested { initiated_by_us },
            VerificationPhase::Ready => VerificationStage::Ready,
            VerificationPhase::Started => {
                let emojis = if self.emojis.len() == 7 {
                    let arr: Result<[SasEmoji; 7], _> = self.emojis.clone().try_into();
                    arr.ok().map(Box::new)
                } else {
                    None
                };
                let decimals = self
                    .decimals
                    .map(|[a, b, c]| (a, b, c))
                    .unwrap_or((0, 0, 0));
                VerificationStage::KeysExchanged { emojis, decimals }
            }
            VerificationPhase::Confirmed => VerificationStage::ConfirmedWaitingPeer,
            VerificationPhase::Done => VerificationStage::Done,
            VerificationPhase::Cancelled { reason } => VerificationStage::Cancelled {
                reason: reason.clone(),
            },
        };
        VerificationSession {
            flow_id: self.flow_id.clone(),
            other_user_id: self.other_user_id.clone(),
            other_device_id: self.other_device_id.clone(),
            stage,
        }
    }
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

/// Channel modality when creating a new channel inside a Space.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum SpaceChannelKind {
    Text,
    Voice,
}

impl From<SpaceChannelKind> for RoomKind {
    #[inline]
    fn from(kind: SpaceChannelKind) -> Self {
        match kind {
            SpaceChannelKind::Text => Self::Text,
            SpaceChannelKind::Voice => Self::Voice,
        }
    }
}

impl From<RoomKind> for SpaceChannelKind {
    #[inline]
    fn from(kind: RoomKind) -> Self {
        match kind {
            RoomKind::Text => Self::Text,
            RoomKind::Voice => Self::Voice,
        }
    }
}

/// Access / join-rule mode when creating a channel inside a Matrix Space.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum SpaceChannelAccess {
    /// Restricted to members of the parent Space (`join_rule: "restricted"`,
    /// `allow: [RoomMembership(space_id)]`). Default for Space channels per Matrix Space spec.
    #[default]
    SpaceMembers,
    /// Private invite-only channel (`join_rule: "invite"`).
    InviteOnly,
    /// Publicly joinable channel (`join_rule: "public"`).
    Public,
}

/// Space-scoped moderation action that can optionally cascade to joined child channels.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum SpaceModerationAction {
    Kick,
    Ban,
    Unban,
}

/// Per-room failure detail recorded during a Space-to-child-channel cascade operation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpaceCascadeFailure {
    pub room_id: String,
    pub room_name: String,
    pub error: String,
}

/// Aggregated outcome of an operation applied to a Space and optionally cascaded to child channels.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct SpaceCascadeReport {
    pub scope: String,
    pub space_id: String,
    pub target_user_id: String,
    pub summary: String,
    pub succeeded_rooms: Vec<String>,
    pub skipped_rooms: Vec<String>,
    pub failed_rooms: Vec<SpaceCascadeFailure>,
}

impl SpaceCascadeReport {
    /// Returns `true` when at least one child room failed during cascade.
    #[inline]
    pub fn has_failures(&self) -> bool {
        !self.failed_rooms.is_empty()
    }
}

/// Membership status of the remote peer in a joined 1:1 Direct Message room.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum DmPeerStatus {
    Joined,
    Invited,
    Left,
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
    #[serde(default)]
    pub last_activity_ts: Option<u64>,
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
    #[serde(default)]
    pub join_rule: Option<RoomJoinRuleMode>,
}

/// Active `m.space.child` entry surfaced in [`SpaceSettingsSnapshot`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpaceChildInfo {
    pub room_id: String,
    pub name: String,
    pub is_voice: bool,
    pub order: Option<String>,
    pub suggested: bool,
    pub via: Vec<String>,
}

const fn default_true() -> bool {
    true
}

/// Cached per-Space settings & child channel organization snapshot for Space Settings UI.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpaceSettingsSnapshot {
    pub space_id: String,
    pub name: String,
    pub topic: String,
    pub avatar_url: Option<String>,
    pub can_edit_profile: bool,
    pub can_manage_children: bool,
    #[serde(default)]
    pub can_edit_power_levels: bool,
    #[serde(default)]
    pub local_power_level: i64,
    #[serde(default)]
    pub power_levels: RoomPowerLevelsPolicy,
    #[serde(default)]
    pub join_rule: RoomJoinRuleMode,
    #[serde(default)]
    pub can_edit_join_rules: bool,
    #[serde(default)]
    pub history_visibility: RoomHistoryVisibility,
    #[serde(default)]
    pub can_edit_history_visibility: bool,
    #[serde(default)]
    pub guest_access: bool,
    #[serde(default)]
    pub can_edit_guest_access: bool,
    #[serde(default)]
    pub server_acl: Option<RoomServerAcl>,
    #[serde(default)]
    pub can_edit_server_acl: bool,
    #[serde(default)]
    pub room_version: Option<String>,
    #[serde(default = "default_true")]
    pub supports_knock: bool,
    #[serde(default = "default_true")]
    pub supports_knock_restricted: bool,
    pub children: Vec<SpaceChildInfo>,
    pub busy: bool,
    pub last_error: Option<String>,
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

/// Translates raw Matrix/SDK protocol error strings into concise, human-readable messages.
pub fn format_user_facing_error(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return "An unexpected error occurred.".to_owned();
    }

    let lower = trimmed.to_ascii_lowercase();
    if lower.contains("m.cross_signing.master")
        || lower.contains("the public key of the imported private key doesn't match")
        || (lower.contains("m.cross_signing.")
            && (lower.contains("doesn't match")
                || lower.contains("mismatch")
                || lower.contains("error while importing")
                || lower.contains("invalid mac")
                || lower.contains("could not decrypt")))
    {
        return "This recovery key does not match your account's current cross-signing master key (it may be an older key or from before a reset). Use \"Verify with Another Device (Emoji)\" from an already-verified session instead of resetting your recovery key.".to_owned();
    }
    if lower.contains("mac check for the secret storage key failed")
        || lower.contains("could not decrypt the secret using the secret storage key")
        || lower.contains("decoded secret storage key has an invalid prefix")
        || lower.contains("parity byte of the secret storage key")
        || lower.contains("base58 decoded key has an invalid length")
        || (lower.contains("encryption recovery failed")
            && (lower.contains("invalid character")
                || lower.contains("base58")
                || lower.contains("invalid mac")
                || lower.contains("invalid utf-8")))
    {
        return "That recovery key or passphrase could not decrypt your account's secret storage. Double-check the key, or use \"Verify with Another Device (Emoji)\" from an already-verified session.".to_owned();
    }
    if lower.contains("info about the secret key could not have been found") {
        return "No 4S recovery key is configured on this account yet. Verify from another device (Emoji) or enable recovery below.".to_owned();
    }
    if lower.contains("backup decryption key does not match") {
        return "The backup key in secret storage does not match the latest server key backup. Use \"Verify with Another Device (Emoji)\" from an already-verified session before resetting recovery.".to_owned();
    }
    if lower.contains("store passphrase unlock failed")
        || lower.contains("session envelope decryption failed")
        || lower.contains("file is not a database")
        || lower.contains("wrong passphrase")
        || lower.contains("incorrect passphrase")
    {
        return "Incorrect local store passphrase. Enter the local encryption password created for this device, or reset the local store to sign in fresh.".to_owned();
    }
    if lower.contains("mismatchedaccount") || lower.contains("account in the store doesn't match") {
        return "Local session store belonged to a different account or device — please sign in again.".to_owned();
    }
    if lower.contains("m_user_deactivated") {
        return "This Matrix account has been deactivated on the homeserver.".to_owned();
    }
    if lower.contains("m_forbidden") {
        if lower.contains("not in room") {
            return "Cannot send message: you are not a member of this room.".to_owned();
        }
        return "Permission denied by homeserver.".to_owned();
    }
    if lower.contains("m_limit_exceeded") {
        return "Rate limited by homeserver — please wait a moment and try again.".to_owned();
    }
    if lower.contains("m_not_found") {
        return "Room or user could not be found on the homeserver.".to_owned();
    }
    if lower.contains("m_unknown_token") {
        return "Session expired — please sign in again.".to_owned();
    }
    if lower.contains("timed out")
        || lower.contains("timeout")
        || lower.contains("connection refused")
        || lower.contains("connection reset")
        || lower.contains("dns")
        || lower.contains("error sending request")
        || lower.contains("failed to lookup")
        || lower.contains("network unreachable")
        || lower.contains("connect error")
    {
        return "Network error communicating with homeserver.".to_owned();
    }

    let mut cleaned = trimmed;
    for prefix in [
        "Matrix protocol error: the server returned an error: ",
        "Matrix protocol error: ",
        "the server returned an error: ",
        "Session restore failed: store error: ",
        "Session restore failed: ",
        "store error: ",
        "authentication error: ",
    ] {
        if let Some(rest) = cleaned.strip_prefix(prefix) {
            cleaned = rest.trim();
            break;
        }
    }

    const MAX_ERROR_CHARS: usize = 240;
    if cleaned.chars().count() > MAX_ERROR_CHARS {
        let mut out: String = cleaned.chars().take(MAX_ERROR_CHARS - 3).collect();
        out.push_str("...");
        out
    } else {
        cleaned.to_owned()
    }
}

/// Maximum byte size allowed when uploading a Space avatar image (8 MiB).
pub const MAX_SPACE_AVATAR_BYTES: usize = 8 * 1024 * 1024;

/// Maximum number of per-room composer drafts retained in `AppState` and persisted prefs.
pub const MAX_ROOM_DRAFTS: usize = 256;

/// Maximum UTF-8 byte length retained for a single room draft body.
pub const MAX_ROOM_DRAFT_BODY_BYTES: usize = 16_384;

/// Per-room composer draft (unsent message text + optional reply target event ID).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct RoomDraft {
    #[serde(default)]
    pub body: String,
    #[serde(default)]
    pub reply_to_event_id: Option<String>,
}

impl RoomDraft {
    /// Returns `true` when the draft has no non-whitespace body and no reply target.
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.body.trim().is_empty()
            && self
                .reply_to_event_id
                .as_deref()
                .map(str::trim)
                .is_none_or(str::is_empty)
    }

    /// Normalizes reply target, clears whitespace-only bodies, and enforces `MAX_ROOM_DRAFT_BODY_BYTES`.
    /// Returns `None` if the resulting draft is empty.
    pub fn sanitized(mut self) -> Option<Self> {
        self.reply_to_event_id = self
            .reply_to_event_id
            .map(|id| id.trim().to_owned())
            .filter(|id| !id.is_empty());

        if self.body.trim().is_empty() {
            self.body.clear();
        } else if self.body.len() > MAX_ROOM_DRAFT_BODY_BYTES {
            let mut end = MAX_ROOM_DRAFT_BODY_BYTES;
            while end > 0 && !self.body.is_char_boundary(end) {
                end -= 1;
            }
            self.body.truncate(end);
        }

        if self.body.is_empty() && self.reply_to_event_id.is_none() {
            None
        } else {
            Some(self)
        }
    }
}

/// Normalizes a map of room drafts: trims room IDs, prunes empty entries, and caps at `MAX_ROOM_DRAFTS`.
pub fn sanitize_room_drafts(drafts: BTreeMap<String, RoomDraft>) -> BTreeMap<String, RoomDraft> {
    let mut cleaned = BTreeMap::new();
    for (raw_room_id, draft) in drafts {
        let room_id = raw_room_id.trim().to_owned();
        if room_id.is_empty() {
            continue;
        }
        if let Some(sanitized) = draft.sanitized() {
            cleaned.insert(room_id, sanitized);
        }
    }
    while cleaned.len() > MAX_ROOM_DRAFTS {
        if let Some(first_key) = cleaned.keys().next().cloned() {
            cleaned.remove(&first_key);
        } else {
            break;
        }
    }
    cleaned
}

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

/// Validates raw avatar image bytes by size cap and strict magic-byte sniffing.
///
/// Never relies on filename extensions: accepts only Matrix-compatible PNG, JPEG, WebP, and GIF
/// payloads up to [`MAX_SPACE_AVATAR_BYTES`] and returns the verified canonical MIME type.
pub fn validate_space_avatar_bytes(bytes: &[u8]) -> Result<&'static str, String> {
    if bytes.is_empty() {
        return Err("Avatar image cannot be empty.".to_owned());
    }
    if bytes.len() > MAX_SPACE_AVATAR_BYTES {
        return Err(format!(
            "Avatar image must be {} MiB or smaller.",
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
    if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        return Ok("image/gif");
    }
    Err("Avatar must be a valid PNG, JPEG, WebP, or GIF image.".to_owned())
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

/// Canonicalized Matrix room or Space join target parsed from a raw ID/alias,
/// `matrix.to` URL, or `matrix:` URI (MSC2312).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ParsedMatrixJoinTarget {
    pub room_id_or_alias: String,
    pub via_servers: Vec<String>,
}

const ERR_EMPTY_JOIN_TARGET: &str = "Enter a Space link, #alias:server, or !id:server.";
const ERR_USER_JOIN_TARGET: &str = "That looks like a user link — use New DM to message a user.";
const ERR_INVALID_JOIN_TARGET: &str =
    "Invalid Space or room target — use a matrix.to link, #alias:server, or !id:server.";

fn percent_decode_utf8(input: &str) -> Result<String, String> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len() {
                return Err(ERR_INVALID_JOIN_TARGET.to_owned());
            }
            let hi = (bytes[i + 1] as char).to_digit(16);
            let lo = (bytes[i + 2] as char).to_digit(16);
            match (hi, lo) {
                (Some(h), Some(l)) => {
                    out.push(((h << 4) | l) as u8);
                    i += 3;
                }
                _ => return Err(ERR_INVALID_JOIN_TARGET.to_owned()),
            }
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).map_err(|_| ERR_INVALID_JOIN_TARGET.to_owned())
}

fn parse_via_query_params(query: &str) -> Vec<String> {
    let mut via_servers = Vec::new();
    let mut seen = BTreeSet::new();
    for pair in query.split('&') {
        let Some((key, val)) = pair.split_once('=') else {
            continue;
        };
        if !key.eq_ignore_ascii_case("via") {
            continue;
        }
        let Ok(decoded) = percent_decode_utf8(val) else {
            continue;
        };
        let server = decoded.trim();
        if !server.is_empty() && is_valid_server_name(server) && seen.insert(server.to_owned()) {
            via_servers.push(server.to_owned());
        }
    }
    via_servers
}

fn strip_ascii_prefix_ignore_case<'a>(input: &'a str, prefix: &str) -> Option<&'a str> {
    let prefix_len = prefix.len();
    if input.len() >= prefix_len && input.is_char_boundary(prefix_len) {
        let (head, tail) = input.split_at(prefix_len);
        if head.eq_ignore_ascii_case(prefix) {
            return Some(tail);
        }
    }
    None
}

/// Parses a Matrix room or Space join target from a raw `!id:server`, `#alias:server`,
/// `matrix.to` URL, or `matrix:` URI (MSC2312), extracting canonical ID/alias and `?via=` servers.
pub fn parse_matrix_join_target(raw: &str) -> Result<ParsedMatrixJoinTarget, String> {
    let mut trimmed = raw.trim();
    if trimmed.starts_with('<') && trimmed.ends_with('>') && trimmed.len() >= 2 {
        trimmed = trimmed[1..trimmed.len() - 1].trim();
    }
    if trimmed.is_empty() {
        return Err(ERR_EMPTY_JOIN_TARGET.to_owned());
    }

    let matrix_to_rest = strip_ascii_prefix_ignore_case(trimmed, "https://")
        .or_else(|| strip_ascii_prefix_ignore_case(trimmed, "http://"))
        .unwrap_or(trimmed);

    let (candidate, via_servers) =
        if let Some(after_host) = strip_ascii_prefix_ignore_case(matrix_to_rest, "matrix.to") {
            if !after_host.starts_with('/') && !after_host.starts_with('#') {
                return Err(ERR_INVALID_JOIN_TARGET.to_owned());
            }
            let Some((_, fragment)) = after_host.split_once('#') else {
                return Err(ERR_INVALID_JOIN_TARGET.to_owned());
            };
            let fragment = fragment.trim_start_matches('/');
            let (path_part, query_part) = match fragment.split_once('?') {
                Some((p, q)) => (p, Some(q)),
                None => (fragment, None),
            };
            let via_servers = query_part.map(parse_via_query_params).unwrap_or_default();
            let first_seg = path_part.split('/').next().unwrap_or("");
            if first_seg.is_empty() {
                return Err(ERR_INVALID_JOIN_TARGET.to_owned());
            }
            (percent_decode_utf8(first_seg)?, via_servers)
        } else if let Some(after_scheme) = strip_ascii_prefix_ignore_case(trimmed, "matrix:") {
            let path_and_more = if let Some(after_slashes) = after_scheme.strip_prefix("//") {
                let Some((_, rest)) = after_slashes.split_once('/') else {
                    return Err(ERR_INVALID_JOIN_TARGET.to_owned());
                };
                rest
            } else {
                after_scheme.trim_start_matches('/')
            };
            let without_frag = path_and_more.split('#').next().unwrap_or("");
            let (path_part, query_part) = match without_frag.split_once('?') {
                Some((p, q)) => (p, Some(q)),
                None => (without_frag, None),
            };
            let via_servers = query_part.map(parse_via_query_params).unwrap_or_default();
            let mut segments = path_part.split('/');
            let kind = segments.next().unwrap_or("");
            let raw_target = segments.next().unwrap_or("");
            if kind.eq_ignore_ascii_case("u") {
                return Err(ERR_USER_JOIN_TARGET.to_owned());
            } else if kind.eq_ignore_ascii_case("r") {
                if raw_target.is_empty() {
                    return Err(ERR_INVALID_JOIN_TARGET.to_owned());
                }
                let decoded = percent_decode_utf8(raw_target)?;
                let target = if decoded.starts_with('#') {
                    decoded
                } else {
                    format!("#{decoded}")
                };
                (target, via_servers)
            } else if kind.eq_ignore_ascii_case("roomid") {
                if raw_target.is_empty() {
                    return Err(ERR_INVALID_JOIN_TARGET.to_owned());
                }
                let decoded = percent_decode_utf8(raw_target)?;
                let target = if decoded.starts_with('!') {
                    decoded
                } else {
                    format!("!{decoded}")
                };
                (target, via_servers)
            } else {
                return Err(ERR_INVALID_JOIN_TARGET.to_owned());
            }
        } else {
            (trimmed.to_owned(), Vec::new())
        };

    let candidate = candidate.trim();
    if candidate.starts_with('@') {
        return Err(ERR_USER_JOIN_TARGET.to_owned());
    }
    if candidate.len() > MAX_MXID_LEN
        || candidate
            .chars()
            .any(|c| c.is_whitespace() || c.is_control())
    {
        return Err(ERR_INVALID_JOIN_TARGET.to_owned());
    }
    let Some(sigil) = candidate.chars().next().filter(|&c| c == '#' || c == '!') else {
        return Err(ERR_INVALID_JOIN_TARGET.to_owned());
    };
    let rest = &candidate[sigil.len_utf8()..];
    let Some((localpart, server)) = rest.split_once(':') else {
        return Err(ERR_INVALID_JOIN_TARGET.to_owned());
    };
    if localpart.is_empty() || !is_valid_server_name(server) {
        return Err(ERR_INVALID_JOIN_TARGET.to_owned());
    }

    Ok(ParsedMatrixJoinTarget {
        room_id_or_alias: candidate.to_owned(),
        via_servers,
    })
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

/// Classification of a synthesized or hydrated call-history timeline card.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CallNoticeKind {
    Missed,
    Declined,
    Ended,
    Cancelled,
}

/// Formats a call duration in seconds as `MM:SS` (with hours rolled into minutes if >= 60m).
#[inline]
pub fn format_call_duration_mm_ss(duration_secs: u64) -> String {
    let mins = duration_secs / 60;
    let secs = duration_secs % 60;
    format!("{mins:02}:{secs:02}")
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
    SystemPinNotice {
        target_event_id: String,
    },
    SystemCallNotice {
        kind: CallNoticeKind,
        caller_mxid: String,
        #[serde(default)]
        caller_display_name: Option<String>,
        #[serde(default)]
        duration_secs: Option<u64>,
        #[serde(default)]
        notification_event_id: Option<String>,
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
            Self::SystemPinNotice { .. } => "pinned a message".to_owned(),
            Self::SystemCallNotice {
                kind,
                duration_secs,
                ..
            } => match kind {
                CallNoticeKind::Missed => "Missed call".to_owned(),
                CallNoticeKind::Declined => "Call declined".to_owned(),
                CallNoticeKind::Ended => match duration_secs {
                    Some(secs) => format!("Call ended · {}", format_call_duration_mm_ss(*secs)),
                    None => "Call ended".to_owned(),
                },
                CallNoticeKind::Cancelled => "Call cancelled".to_owned(),
            },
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

/// Role derived from a Matrix room member's power level.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum RoomMemberRole {
    Admin,
    Moderator,
    Member,
}

/// Membership state for a member entry in the room members panel.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum RoomMemberMembership {
    Joined,
    Invited,
}

/// Sentinel power level representing a Matrix Room v12+ privileged creator (`UserPowerLevel::Infinite`).
pub const PRIVILEGED_CREATOR_POWER_LEVEL: i64 = i64::MAX;

/// Minimum finite Matrix power level representable in canonical JSON (`-(2^53 - 1)`).
pub const MIN_SAFE_POWER_LEVEL: i64 = -9_007_199_254_740_991;

/// Maximum finite Matrix power level representable in canonical JSON (`2^53 - 1`).
pub const MAX_SAFE_POWER_LEVEL: i64 = 9_007_199_254_740_991;

/// Returns `true` when `power_level` represents an immutable Matrix Room v12+ privileged creator.
#[inline]
pub const fn is_privileged_creator_power_level(power_level: i64) -> bool {
    power_level == PRIVILEGED_CREATOR_POWER_LEVEL
}

/// Validates and parses a custom Matrix power level string into a safe finite integer.
pub fn parse_custom_power_level(raw: &str) -> Result<i64, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("Enter a numeric power level (e.g. 0, 50, or 100).".to_owned());
    }
    let parsed = trimmed
        .parse::<i64>()
        .map_err(|_| format!("Invalid power level `{trimmed}` — enter a whole number."))?;
    validate_assignable_power_level(parsed)
}

/// Validates that `level` is a finite Matrix power level within safe canonical JSON integer bounds.
pub fn validate_assignable_power_level(level: i64) -> Result<i64, String> {
    if is_privileged_creator_power_level(level)
        || !(MIN_SAFE_POWER_LEVEL..=MAX_SAFE_POWER_LEVEL).contains(&level)
    {
        return Err(format!(
            "Power level must be between {MIN_SAFE_POWER_LEVEL} and {MAX_SAFE_POWER_LEVEL}."
        ));
    }
    Ok(level)
}

const fn default_state_power_level() -> i64 {
    50
}

const fn default_admin_power_level() -> i64 {
    100
}

/// Cached room member entry with resolved display label and Matrix power level.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoomMemberItem {
    pub user_id: String,
    pub display_name: String,
    pub avatar_url: Option<String>,
    pub membership: RoomMemberMembership,
    pub power_level: i64,
    pub role: RoomMemberRole,
}

impl RoomMemberItem {
    /// Returns `true` when this member is an immutable Matrix Room v12+ privileged creator.
    #[inline]
    pub const fn is_privileged_creator(&self) -> bool {
        is_privileged_creator_power_level(self.power_level)
    }
}

/// Cached banned user entry (`m.room.member` with `membership == "ban"`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BannedMemberItem {
    pub user_id: String,
    pub display_name: String,
    pub avatar_url: Option<String>,
    pub reason: Option<String>,
    pub power_level: i64,
}

/// Sorts banned members deterministically by case-insensitive display name, then user ID.
pub fn sort_banned_members(members: &mut [BannedMemberItem]) {
    members.sort_by(|a, b| {
        a.display_name
            .to_lowercase()
            .cmp(&b.display_name.to_lowercase())
            .then_with(|| a.user_id.cmp(&b.user_id))
    });
}

/// Cached pending join-request user entry (`m.room.member` with `membership == "knock"`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KnockedMemberItem {
    pub user_id: String,
    pub display_name: String,
    pub avatar_url: Option<String>,
    pub reason: Option<String>,
    pub power_level: i64,
}

/// Sorts pending knock requests deterministically by case-insensitive display name, then user ID.
pub fn sort_knocked_members(members: &mut [KnockedMemberItem]) {
    members.sort_by(|a, b| {
        a.display_name
            .to_lowercase()
            .cmp(&b.display_name.to_lowercase())
            .then_with(|| a.user_id.cmp(&b.user_id))
    });
}

/// Prompt surfaced when joining a `knock` / `knock_restricted` room fails with `M_FORBIDDEN`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingKnockPrompt {
    pub target: String,
    #[serde(default)]
    pub via: Vec<String>,
    pub message: String,
}

/// Standard MatrixRTC MSC3401 call membership state event type.
pub const CALL_MEMBER_MSC3401_EVENT_TYPE: &str = "org.matrix.msc3401.call.member";

/// Standard stable MatrixRTC call membership state event type.
pub const CALL_MEMBER_STABLE_EVENT_TYPE: &str = "m.call.member";

/// MatrixRTC v2 / MSC4143 call membership state event type.
pub const CALL_MEMBER_RTC_EVENT_TYPE: &str = "m.rtc.member";

/// Reason string sent when disconnecting a participant from a call via `call.member` redaction.
pub const CALL_DISCONNECT_REASON: &str = "Disconnected from call";

/// Standard Matrix Space child link state event type.
pub const SPACE_CHILD_EVENT_TYPE: &str = "m.space.child";

/// Key room state event types exposed in the granular `m.room.power_levels` editor.
pub const ROOM_POLICY_EVENT_TYPES: [&str; 10] = [
    "m.room.name",
    "m.room.topic",
    "m.room.avatar",
    "m.room.canonical_alias",
    "m.room.history_visibility",
    "m.room.power_levels",
    "m.room.encryption",
    "m.room.tombstone",
    "m.room.server_acl",
    "m.room.pinned_events",
];

/// Default bounded cap for bulk recent-message redaction (`CoreCommand::RedactUserRecentMessages`).
pub const DEFAULT_BULK_REDACT_LIMIT: usize = 50;

/// Hard maximum cap for bulk recent-message redaction.
pub const MAX_BULK_REDACT_LIMIT: usize = 50;

/// Full authoritative `m.room.power_levels` policy exposed to Room Settings and Space Settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoomPowerLevelsPolicy {
    #[serde(default)]
    pub users_default: i64,
    #[serde(default)]
    pub events_default: i64,
    #[serde(default = "default_state_power_level")]
    pub state_default: i64,
    #[serde(default)]
    pub invite: i64,
    #[serde(default = "default_state_power_level")]
    pub kick: i64,
    #[serde(default = "default_state_power_level")]
    pub ban: i64,
    #[serde(default = "default_state_power_level")]
    pub redact: i64,
    #[serde(default = "default_state_power_level")]
    pub notifications_room: i64,
    #[serde(default)]
    pub events: BTreeMap<String, i64>,
}

impl Default for RoomPowerLevelsPolicy {
    fn default() -> Self {
        Self {
            users_default: 0,
            events_default: 0,
            state_default: 50,
            invite: 0,
            kick: 50,
            ban: 50,
            redact: 50,
            notifications_room: 50,
            events: BTreeMap::new(),
        }
    }
}

impl RoomPowerLevelsPolicy {
    /// Resolves the effective power level required to send a state event of `event_type`.
    #[inline]
    pub fn effective_state_event_level(&self, event_type: &str) -> i64 {
        self.events
            .get(event_type)
            .copied()
            .unwrap_or(self.state_default)
    }

    /// Resolves the effective power level required to edit `m.room.power_levels`.
    #[inline]
    pub fn power_levels_event_level(&self) -> i64 {
        self.effective_state_event_level("m.room.power_levels")
    }

    /// Resolves the effective power level for MatrixRTC voice/call participation
    /// (`m.call.member` / `org.matrix.msc3401.call.member` / `m.rtc.member`).
    #[inline]
    pub fn effective_call_member_level(&self) -> i64 {
        self.events
            .get(CALL_MEMBER_STABLE_EVENT_TYPE)
            .or_else(|| self.events.get(CALL_MEMBER_MSC3401_EVENT_TYPE))
            .or_else(|| self.events.get(CALL_MEMBER_RTC_EVENT_TYPE))
            .copied()
            .unwrap_or(self.state_default)
    }

    /// Returns `true` when any MatrixRTC `call.member` event threshold is explicitly configured.
    #[inline]
    pub fn has_explicit_call_member_level(&self) -> bool {
        self.events.contains_key(CALL_MEMBER_STABLE_EVENT_TYPE)
            || self.events.contains_key(CALL_MEMBER_MSC3401_EVENT_TYPE)
            || self.events.contains_key(CALL_MEMBER_RTC_EVENT_TYPE)
    }

    /// Returns `true` when `local_power_level` can edit `m.room.power_levels`.
    #[inline]
    pub fn can_edit_power_levels(&self, local_power_level: i64) -> bool {
        local_power_level >= self.power_levels_event_level()
    }

    /// Returns `true` when `local_power_level` is authorized to modify a threshold currently set to `current_level`.
    #[inline]
    pub fn can_modify_threshold(&self, local_power_level: i64, current_level: i64) -> bool {
        self.can_edit_power_levels(local_power_level)
            && (is_privileged_creator_power_level(local_power_level)
                || current_level <= local_power_level)
    }

    /// Returns `true` when the room is configured in Announcement / Read-Only mode (`events_default >= 50`).
    #[inline]
    pub const fn is_announcement_read_only(&self) -> bool {
        self.events_default >= 50
    }

    /// Builds a [`RoomPowerLevelsPolicyUpdate`] from this policy's core defaults and tracked event overrides.
    pub fn to_update(&self, include_space_child: bool) -> RoomPowerLevelsPolicyUpdate {
        let mut events = BTreeMap::new();
        for event_type in ROOM_POLICY_EVENT_TYPES {
            events.insert(
                event_type.to_owned(),
                self.effective_state_event_level(event_type),
            );
        }
        if include_space_child {
            events.insert(
                SPACE_CHILD_EVENT_TYPE.to_owned(),
                self.effective_state_event_level(SPACE_CHILD_EVENT_TYPE),
            );
        }
        RoomPowerLevelsPolicyUpdate {
            users_default: self.users_default,
            events_default: self.events_default,
            state_default: self.state_default,
            invite: self.invite,
            kick: self.kick,
            ban: self.ban,
            redact: self.redact,
            notifications_room: self.notifications_room,
            events,
            call_member_level: Some(self.effective_call_member_level()),
        }
    }
}

/// Desired `m.room.power_levels` policy update applied via read-modify-write.
///
/// Untouched `users` entries and unknown `events` keys already on the homeserver
/// are always preserved.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoomPowerLevelsPolicyUpdate {
    pub users_default: i64,
    pub events_default: i64,
    pub state_default: i64,
    pub invite: i64,
    pub kick: i64,
    pub ban: i64,
    pub redact: i64,
    pub notifications_room: i64,
    #[serde(default)]
    pub events: BTreeMap<String, i64>,
    /// Synchronized threshold written to BOTH `org.matrix.msc3401.call.member` and `m.call.member`.
    #[serde(default)]
    pub call_member_level: Option<i64>,
}

fn validate_threshold_change(
    label: &str,
    old_val: i64,
    new_val: i64,
    local_power_level: i64,
) -> Result<(), String> {
    validate_assignable_power_level(new_val)?;
    if new_val == old_val {
        return Ok(());
    }
    if is_privileged_creator_power_level(local_power_level) {
        return Ok(());
    }
    if old_val > local_power_level {
        return Err(format!(
            "Cannot modify `{label}` because its current level ({old_val}) exceeds your power level ({local_power_level})."
        ));
    }
    if new_val > local_power_level {
        return Err(format!(
            "Cannot set `{label}` to {new_val} (above your power level {local_power_level})."
        ));
    }
    Ok(())
}

/// Validates and merges `update` onto `current` using Matrix `m.room.power_levels`
/// authorization rules:
/// - Acting user must satisfy `local_power_level >= current.power_levels_event_level()`.
/// - Unless acting user is a Room v12+ privileged creator, no modified threshold may
///   currently exceed `local_power_level` or be raised above `local_power_level`.
/// - All unknown keys in `current.events` are preserved verbatim.
/// - `org.matrix.msc3401.call.member` and `m.call.member` are always kept synchronized.
pub fn apply_power_levels_policy_update(
    current: &RoomPowerLevelsPolicy,
    update: &RoomPowerLevelsPolicyUpdate,
    local_power_level: i64,
) -> Result<RoomPowerLevelsPolicy, String> {
    let required_pl = current.power_levels_event_level();
    if local_power_level < required_pl {
        return Err(format!(
            "You need power level {required_pl} or higher to edit room permissions."
        ));
    }

    validate_threshold_change(
        "users_default",
        current.users_default,
        update.users_default,
        local_power_level,
    )?;
    validate_threshold_change(
        "events_default",
        current.events_default,
        update.events_default,
        local_power_level,
    )?;
    validate_threshold_change(
        "state_default",
        current.state_default,
        update.state_default,
        local_power_level,
    )?;
    validate_threshold_change("invite", current.invite, update.invite, local_power_level)?;
    validate_threshold_change("kick", current.kick, update.kick, local_power_level)?;
    validate_threshold_change("ban", current.ban, update.ban, local_power_level)?;
    validate_threshold_change("redact", current.redact, update.redact, local_power_level)?;
    validate_threshold_change(
        "notifications.room",
        current.notifications_room,
        update.notifications_room,
        local_power_level,
    )?;

    let mut next = current.clone();
    next.users_default = update.users_default;
    next.events_default = update.events_default;
    next.state_default = update.state_default;
    next.invite = update.invite;
    next.kick = update.kick;
    next.ban = update.ban;
    next.redact = update.redact;
    next.notifications_room = update.notifications_room;

    let mut synced_call_level = update.call_member_level;

    for (event_type, &new_val) in &update.events {
        let key = event_type.trim();
        if key.is_empty() {
            return Err("Event type key in power levels cannot be empty.".to_owned());
        }
        if key == CALL_MEMBER_MSC3401_EVENT_TYPE
            || key == CALL_MEMBER_STABLE_EVENT_TYPE
            || key == CALL_MEMBER_RTC_EVENT_TYPE
        {
            if synced_call_level.is_none() {
                synced_call_level = Some(new_val);
            }
            continue;
        }
        let old_val = current.effective_state_event_level(key);
        validate_threshold_change(key, old_val, new_val, local_power_level)?;
        let already_explicit = current.events.contains_key(key);
        if already_explicit || new_val != next.state_default {
            next.events.insert(key.to_owned(), new_val);
        }
    }

    if let Some(call_level) = synced_call_level {
        let old_msc = current.effective_state_event_level(CALL_MEMBER_MSC3401_EVENT_TYPE);
        let old_stable = current.effective_state_event_level(CALL_MEMBER_STABLE_EVENT_TYPE);
        let old_rtc = current.effective_state_event_level(CALL_MEMBER_RTC_EVENT_TYPE);
        validate_threshold_change(
            CALL_MEMBER_MSC3401_EVENT_TYPE,
            old_msc,
            call_level,
            local_power_level,
        )?;
        validate_threshold_change(
            CALL_MEMBER_STABLE_EVENT_TYPE,
            old_stable,
            call_level,
            local_power_level,
        )?;
        validate_threshold_change(
            CALL_MEMBER_RTC_EVENT_TYPE,
            old_rtc,
            call_level,
            local_power_level,
        )?;
        let any_explicit = current.has_explicit_call_member_level();
        if any_explicit || call_level != next.state_default {
            next.events
                .insert(CALL_MEMBER_MSC3401_EVENT_TYPE.to_owned(), call_level);
            next.events
                .insert(CALL_MEMBER_STABLE_EVENT_TYPE.to_owned(), call_level);
            next.events
                .insert(CALL_MEMBER_RTC_EVENT_TYPE.to_owned(), call_level);
        }
    }

    Ok(next)
}

/// Power-level moderation action executed on a call participant via `m.room.power_levels`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CallPowerLevelModerationAction {
    /// Apply standard Matrix PL mute (`events_default - 1`) while keeping `call.member <= events_default - 1`
    /// so the target remains permitted to stay in the call (force-muted, not disconnected).
    MuteInCall,
    /// Restore a call-muted target's power level to `users_default`.
    UnmuteInCall,
}

/// Strategy resolved for `[DISCONNECT]` on a remote call participant.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CallDisconnectStrategy {
    /// Redact the target participant's active MatrixRTC `call.member` state event(s) without
    /// kicking them from the room or modifying `m.room.power_levels`.
    RedactCallMembership { reason: String },
}

/// Validated atomic `m.room.power_levels` mutation plan for a call moderation action.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CallModerationPowerLevelPlan {
    pub target_power_level: i64,
    /// Synchronized threshold to write to `org.matrix.msc3401.call.member`, `m.call.member`,
    /// and `m.rtc.member`, if `call.member` thresholds must be initialized or adjusted.
    pub call_member_threshold: Option<i64>,
}

/// Authoritative local membership / power-level / call-redaction update forwarded from
/// `ratrix-core` to `ratrix-rtc` for immediate mid-call enforcement.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum LocalCallModerationUpdate {
    /// Local user's `m.room.member` in `room_id` transitioned to `Leave` or `Ban`.
    MembershipRevoked {
        room_id: String,
        banned: bool,
        reason: Option<String>,
    },
    /// Another user redacted or cleared the local user's active MatrixRTC `call.member` state event.
    CallMembershipRedacted {
        room_id: String,
        moderator_id: String,
        reason: Option<String>,
    },
    /// Authoritative local power levels updated in `room_id`.
    PowerLevelsUpdated {
        room_id: String,
        local_power_level: i64,
        events_default: i64,
        call_member_level: i64,
    },
}

/// Computes and validates the atomic `m.room.power_levels` update for a call moderation action.
pub fn compute_call_moderation_power_levels(
    current: &RoomPowerLevelsPolicy,
    local_user_id: &str,
    local_power_level: i64,
    target_user_id: &str,
    target_power_level: i64,
    action: CallPowerLevelModerationAction,
) -> Result<CallModerationPowerLevelPlan, String> {
    if local_user_id == target_user_id {
        return Err("You cannot apply call moderation to yourself.".to_owned());
    }
    if is_privileged_creator_power_level(target_power_level) {
        return Err("Room creator power levels cannot be modified.".to_owned());
    }
    let required_pl = current.power_levels_event_level();
    if local_power_level < required_pl {
        return Err(format!(
            "You need power level {required_pl} or higher to moderate call permissions."
        ));
    }
    if local_power_level <= target_power_level {
        return Err("You cannot moderate a member with equal or higher permissions.".to_owned());
    }

    let validate_call_member_threshold = |threshold: i64| -> Result<(), String> {
        let old_msc = current.effective_state_event_level(CALL_MEMBER_MSC3401_EVENT_TYPE);
        let old_stable = current.effective_state_event_level(CALL_MEMBER_STABLE_EVENT_TYPE);
        let old_rtc = current.effective_state_event_level(CALL_MEMBER_RTC_EVENT_TYPE);
        validate_threshold_change(
            CALL_MEMBER_MSC3401_EVENT_TYPE,
            old_msc,
            threshold,
            local_power_level,
        )?;
        validate_threshold_change(
            CALL_MEMBER_STABLE_EVENT_TYPE,
            old_stable,
            threshold,
            local_power_level,
        )?;
        validate_threshold_change(
            CALL_MEMBER_RTC_EVENT_TYPE,
            old_rtc,
            threshold,
            local_power_level,
        )?;
        Ok(())
    };

    match action {
        CallPowerLevelModerationAction::MuteInCall => {
            let mute_pl = current.events_default.saturating_sub(1);
            validate_assignable_power_level(mute_pl)?;
            if !is_privileged_creator_power_level(local_power_level) && mute_pl > local_power_level
            {
                return Err("Cannot assign a power level higher than your own.".to_owned());
            }
            let effective_call_pl = current.effective_call_member_level();
            let call_threshold =
                if !current.has_explicit_call_member_level() || effective_call_pl > mute_pl {
                    let synced = effective_call_pl.min(mute_pl);
                    validate_call_member_threshold(synced)?;
                    Some(synced)
                } else {
                    // Keep all three call.member keys synchronized at the existing threshold (<= mute_pl).
                    validate_call_member_threshold(effective_call_pl)?;
                    Some(effective_call_pl)
                };
            Ok(CallModerationPowerLevelPlan {
                target_power_level: mute_pl,
                call_member_threshold: call_threshold,
            })
        }
        CallPowerLevelModerationAction::UnmuteInCall => {
            // Restore at least `events_default` (and `users_default` when higher) so the target
            // reliably regains voice transmission even in rooms where `events_default > users_default`.
            let unmute_pl = current.users_default.max(current.events_default);
            validate_assignable_power_level(unmute_pl)?;
            if !is_privileged_creator_power_level(local_power_level)
                && unmute_pl > local_power_level
            {
                return Err("Cannot assign a power level higher than your own.".to_owned());
            }
            Ok(CallModerationPowerLevelPlan {
                target_power_level: unmute_pl,
                call_member_threshold: None,
            })
        }
    }
}

/// Aggregated result of a bounded bulk redaction (`CoreCommand::RedactUserRecentMessages`).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct BulkRedactReport {
    pub room_id: String,
    pub target_user_id: String,
    pub attempted: usize,
    pub removed: usize,
    pub failed: usize,
    pub first_error: Option<String>,
    pub summary: String,
}

impl BulkRedactReport {
    /// Builds a concise, user-facing report from bulk redaction counts and optional error list.
    pub fn from_outcomes(
        room_id: String,
        target_user_id: String,
        attempted: usize,
        removed: usize,
        errors: &[String],
    ) -> Self {
        let failed = attempted.saturating_sub(removed);
        let first_error = errors.first().cloned();
        let summary = if attempted == 0 {
            "No recent messages found to remove.".to_owned()
        } else if failed == 0 {
            format!("Removed {removed} of {attempted} messages")
        } else if let Some(ref err) = first_error {
            format!("Removed {removed} of {attempted} messages ({failed} failed: {err})")
        } else {
            format!("Removed {removed} of {attempted} messages ({failed} failed)")
        };
        Self {
            room_id,
            target_user_id,
            attempted,
            removed,
            failed,
            first_error,
            summary,
        }
    }

    #[inline]
    pub fn has_failures(&self) -> bool {
        self.failed > 0
    }
}

/// Collects up to `limit` (clamped to [`MAX_BULK_REDACT_LIMIT`]) most-recent non-redacted,
/// server-delivered event IDs sent by `target_user_id` in `items` (newest first).
pub fn collect_recent_redactable_event_ids(
    items: &[TimelineEventItem],
    target_user_id: &str,
    limit: usize,
) -> Vec<String> {
    let target = target_user_id.trim();
    let cap = limit.min(MAX_BULK_REDACT_LIMIT);
    if target.is_empty() || cap == 0 {
        return Vec::new();
    }
    let mut out = Vec::new();
    let mut seen = BTreeSet::new();
    for item in items.iter().rev() {
        if out.len() >= cap {
            break;
        }
        if !item.sender.eq_ignore_ascii_case(target) {
            continue;
        }
        if matches!(item.payload, TimelinePayload::Redacted) {
            continue;
        }
        if !matches!(item.delivery, DeliveryState::Sent) {
            continue;
        }
        let eid = item.event_id.trim();
        if eid.is_empty() || !eid.starts_with('$') {
            continue;
        }
        if seen.insert(eid.to_owned()) {
            out.push(eid.to_owned());
        }
    }
    out
}

/// Cached room/space members list, banned users, pending knock requests, and power-level thresholds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoomMembersSnapshot {
    pub members: Vec<RoomMemberItem>,
    #[serde(default)]
    pub banned_members: Vec<BannedMemberItem>,
    #[serde(default)]
    pub knocked_members: Vec<KnockedMemberItem>,
    pub local_power_level: i64,
    pub invite_level: i64,
    pub kick_level: i64,
    pub ban_level: i64,
    #[serde(default = "default_state_power_level")]
    pub redact_level: i64,
    #[serde(default)]
    pub events_default: i64,
    #[serde(default = "default_state_power_level")]
    pub state_default: i64,
    #[serde(default)]
    pub users_default: i64,
    #[serde(default = "default_admin_power_level")]
    pub power_levels_event_level: i64,
    #[serde(default = "default_state_power_level")]
    pub space_child_event_level: i64,
    #[serde(default = "default_state_power_level")]
    pub call_member_level: i64,
    #[serde(default)]
    pub call_member_explicit: bool,
    #[serde(default = "default_state_power_level")]
    pub notifications_room: i64,
}

impl Default for RoomMembersSnapshot {
    fn default() -> Self {
        Self {
            members: Vec::new(),
            banned_members: Vec::new(),
            knocked_members: Vec::new(),
            local_power_level: 0,
            invite_level: 0,
            kick_level: 50,
            ban_level: 50,
            redact_level: 50,
            events_default: 0,
            state_default: 50,
            users_default: 0,
            power_levels_event_level: 100,
            space_child_event_level: 50,
            call_member_level: 50,
            call_member_explicit: false,
            notifications_room: 50,
        }
    }
}

/// Classifies a Matrix power level into a coarse UI role (`Admin`, `Moderator`, `Member`).
pub fn classify_member_role(power_level: i64) -> RoomMemberRole {
    if power_level >= 100 {
        RoomMemberRole::Admin
    } else if power_level >= 50 {
        RoomMemberRole::Moderator
    } else {
        RoomMemberRole::Member
    }
}

/// Sorts room members deterministically:
/// `Joined` before `Invited`, then `role` (`Admin`, `Moderator`, `Member`),
/// then `power_level` descending, then case-insensitive `display_name` ascending,
/// then `user_id` ascending.
pub fn sort_room_members(members: &mut [RoomMemberItem]) {
    members.sort_by(|a, b| {
        a.membership
            .cmp(&b.membership)
            .then_with(|| a.role.cmp(&b.role))
            .then_with(|| b.power_level.cmp(&a.power_level))
            .then_with(|| {
                a.display_name
                    .to_lowercase()
                    .cmp(&b.display_name.to_lowercase())
            })
            .then_with(|| a.user_id.cmp(&b.user_id))
    });
}

impl RoomMembersSnapshot {
    /// Returns `true` when the local user is an immutable Matrix Room v12+ privileged creator.
    #[inline]
    pub const fn is_local_privileged_creator(&self) -> bool {
        is_privileged_creator_power_level(self.local_power_level)
    }

    /// Power level required by Matrix spec to unban users (`max(ban, kick)`).
    #[inline]
    pub fn unban_level(&self) -> i64 {
        self.ban_level.max(self.kick_level)
    }

    /// Returns `true` if the local user has sufficient power level to invite users.
    #[inline]
    pub fn can_invite(&self) -> bool {
        self.local_power_level >= self.invite_level
    }

    /// Returns `true` if the local user can send `m.space.child` events.
    #[inline]
    pub fn can_manage_space_children(&self) -> bool {
        self.local_power_level >= self.space_child_event_level
    }

    /// Returns `true` if the local user can send `m.room.power_levels` state events.
    #[inline]
    pub fn can_edit_power_levels(&self) -> bool {
        self.local_power_level >= self.power_levels_event_level
    }

    /// Returns `true` if the local user can send regular room messages (`local_power_level >= events_default`).
    #[inline]
    pub fn can_local_send_messages(&self) -> bool {
        self.is_local_privileged_creator() || self.local_power_level >= self.events_default
    }

    /// Returns `true` if the local user has sufficient power level to join/remain in a MatrixRTC call
    /// (`local_power_level >= call_member_level` or Room v12+ creator).
    #[inline]
    pub fn can_local_join_call(&self) -> bool {
        self.is_local_privileged_creator() || self.local_power_level >= self.call_member_level
    }

    /// Returns `true` if the local user is allowed to speak in an active call
    /// (`local_power_level >= events_default` or Room v12+ creator).
    #[inline]
    pub fn can_local_speak_in_call(&self) -> bool {
        self.can_local_send_messages()
    }

    /// Returns `true` if the local user can redact events/state belonging to `target`
    /// (cannot target self or Room v12+ creator; requires `local_power_level >= redact_level`
    /// and strictly higher `local_power_level > target.power_level`).
    pub fn can_redact(&self, local_user_id: Option<&str>, target: &RoomMemberItem) -> bool {
        self.can_moderate_target_pl(
            local_user_id,
            &target.user_id,
            target.power_level,
            self.redact_level,
        )
    }

    /// Resolves how `[DISCONNECT]` should operate on `target`, or `None` if the room is a 1:1 DM
    /// or the local user lacks permission (`can_redact`, strict `local_pl > target_pl`,
    /// no self-targeting, and Room v12+ creator immutability).
    ///
    /// `[DISCONNECT]` ONLY redacts active MatrixRTC `call.member` state events—it never kicks
    /// from the room and never demotes `m.room.power_levels`.
    pub fn resolve_call_disconnect_strategy(
        &self,
        local_user_id: Option<&str>,
        target: &RoomMemberItem,
        is_direct: bool,
    ) -> Option<CallDisconnectStrategy> {
        if is_direct || !self.can_redact(local_user_id, target) {
            return None;
        }
        Some(CallDisconnectStrategy::RedactCallMembership {
            reason: CALL_DISCONNECT_REASON.to_owned(),
        })
    }

    /// Resolves whether the local user can mute or unmute `target` in an active call,
    /// returning `None` for 1:1 DMs, self-targeting, Room v12+ creators, or insufficient permissions.
    pub fn resolve_call_mute_action(
        &self,
        local_user_id: Option<&str>,
        target: &RoomMemberItem,
        is_direct: bool,
    ) -> Option<CallPowerLevelModerationAction> {
        if is_direct {
            return None;
        }
        if self.can_mute_in_call(local_user_id, target) {
            Some(CallPowerLevelModerationAction::MuteInCall)
        } else if self.can_unmute_member(local_user_id, target) {
            Some(CallPowerLevelModerationAction::UnmuteInCall)
        } else {
            None
        }
    }

    /// Returns `true` if the local user can mute `target` in an active call (`events_default - 1`)
    /// while ensuring `call.member <= events_default - 1` so the target stays in the call force-muted.
    pub fn can_mute_in_call(&self, local_user_id: Option<&str>, target: &RoomMemberItem) -> bool {
        if !self.can_mute_member(local_user_id, target) {
            return false;
        }
        let mute_pl = self.mute_power_level();
        if !self.call_member_explicit || self.call_member_level > mute_pl {
            let synced_call_pl = self.call_member_level.min(mute_pl);
            if validate_assignable_power_level(synced_call_pl).is_err() {
                return false;
            }
            if !self.is_local_privileged_creator()
                && (self.call_member_level > self.local_power_level
                    || synced_call_pl > self.local_power_level)
            {
                return false;
            }
        }
        true
    }

    /// Returns `true` if the local user can redact messages sent by other users (`local_power_level >= redact_level`).
    #[inline]
    pub fn can_redact_others(&self) -> bool {
        self.is_local_privileged_creator() || self.local_power_level >= self.redact_level
    }

    /// Returns `true` if the local user has sufficient power level to trigger `@room` notifications
    /// (`local_power_level >= notifications_room`).
    #[inline]
    pub fn can_notify_room(&self) -> bool {
        self.is_local_privileged_creator() || self.local_power_level >= self.notifications_room
    }

    /// Returns `true` if `user_id` has sufficient power level to trigger `@room` notifications
    /// in this room (`effective_pl >= notifications_room`).
    #[inline]
    pub fn can_user_notify_room(&self, user_id: &str) -> bool {
        match self.members.iter().find(|m| m.user_id == user_id) {
            Some(member) => {
                member.is_privileged_creator() || member.power_level >= self.notifications_room
            }
            None => self.users_default >= self.notifications_room,
        }
    }

    /// Returns `true` when `target` is silenced by power levels (`effective_pl < events_default`).
    #[inline]
    pub fn is_member_muted(&self, target: &RoomMemberItem) -> bool {
        !target.is_privileged_creator() && target.power_level < self.events_default
    }

    /// Standard Matrix power-level mute target (`events_default - 1`, e.g. `-1` when `events_default == 0`).
    #[inline]
    pub fn mute_power_level(&self) -> i64 {
        self.events_default.saturating_sub(1)
    }

    /// Standard Matrix power-level unmute target (`max(users_default, events_default)` so
    /// unmuting always clears `power_level < events_default`, removing explicit `users` override
    /// whenever `users_default >= events_default`).
    #[inline]
    pub fn unmute_power_level(&self) -> i64 {
        self.users_default.max(self.events_default)
    }

    /// Returns `true` if the local user can mute `target` in this room via power levels.
    pub fn can_mute_member(&self, local_user_id: Option<&str>, target: &RoomMemberItem) -> bool {
        local_user_id != Some(target.user_id.as_str())
            && !self.is_member_muted(target)
            && self
                .can_set_power_level(local_user_id, target, self.mute_power_level())
                .is_ok()
    }

    /// Returns `true` if the local user can unmute `target` (restore to `users_default`).
    pub fn can_unmute_member(&self, local_user_id: Option<&str>, target: &RoomMemberItem) -> bool {
        local_user_id != Some(target.user_id.as_str())
            && self.is_member_muted(target)
            && target.power_level != self.unmute_power_level()
            && self
                .can_set_power_level(local_user_id, target, self.unmute_power_level())
                .is_ok()
    }

    /// Returns `true` if `target` is an invited user whose pending invite can be revoked by the local user.
    pub fn can_revoke_invite(&self, local_user_id: Option<&str>, target: &RoomMemberItem) -> bool {
        target.membership == RoomMemberMembership::Invited && self.can_kick(local_user_id, target)
    }

    fn can_moderate_target_pl(
        &self,
        local_user_id: Option<&str>,
        target_user_id: &str,
        target_power_level: i64,
        required_level: i64,
    ) -> bool {
        if local_user_id == Some(target_user_id) {
            return false;
        }
        if is_privileged_creator_power_level(target_power_level) {
            return false;
        }
        self.local_power_level >= required_level && self.local_power_level > target_power_level
    }

    /// Returns `true` if the local user can kick `target` (cannot kick self or Room v12 creator;
    /// requires `local_power_level >= kick_level` and strictly higher power level than `target`).
    pub fn can_kick(&self, local_user_id: Option<&str>, target: &RoomMemberItem) -> bool {
        self.can_moderate_target_pl(
            local_user_id,
            &target.user_id,
            target.power_level,
            self.kick_level,
        )
    }

    /// Returns `true` if the local user can ban `target` (cannot ban self or Room v12 creator;
    /// requires `local_power_level >= ban_level` and strictly higher power level than `target`).
    pub fn can_ban(&self, local_user_id: Option<&str>, target: &RoomMemberItem) -> bool {
        self.can_moderate_target_pl(
            local_user_id,
            &target.user_id,
            target.power_level,
            self.ban_level,
        )
    }

    /// Returns `true` if the local user can unban `target` (requires `local_power_level >= max(ban, kick)`
    /// and strictly higher power level than `target`, never targeting a Room v12 creator).
    pub fn can_unban(&self, local_user_id: Option<&str>, target: &BannedMemberItem) -> bool {
        self.can_moderate_target_pl(
            local_user_id,
            &target.user_id,
            target.power_level,
            self.unban_level(),
        )
    }

    /// Returns `true` if the local user can approve a join request (sends `invite`, requires `can_invite`).
    pub fn can_approve_knock(
        &self,
        local_user_id: Option<&str>,
        target: &KnockedMemberItem,
    ) -> bool {
        local_user_id != Some(target.user_id.as_str()) && self.can_invite()
    }

    /// Returns `true` if the local user can deny a join request (sends `kick`, requires `can_kick`
    /// and strictly higher power level than `target`).
    pub fn can_deny_knock(&self, local_user_id: Option<&str>, target: &KnockedMemberItem) -> bool {
        self.can_moderate_target_pl(
            local_user_id,
            &target.user_id,
            target.power_level,
            self.kick_level,
        )
    }

    /// Returns `true` if the local user can ban a knocking user (requires `can_ban` and strictly
    /// higher power level than `target`).
    pub fn can_ban_knock(&self, local_user_id: Option<&str>, target: &KnockedMemberItem) -> bool {
        self.can_moderate_target_pl(
            local_user_id,
            &target.user_id,
            target.power_level,
            self.ban_level,
        )
    }

    /// Returns `true` if the local user is allowed to edit `target`'s power level at all.
    ///
    /// - Requires `local_power_level >= power_levels_event_level`.
    /// - Never allows modifying a Matrix Room v12 privileged creator (even self).
    /// - Allows self-demotion for non-creator admins/mods who can send `m.room.power_levels`.
    /// - For other users, requires strictly higher `local_power_level > target.power_level`.
    pub fn can_change_power_level(
        &self,
        local_user_id: Option<&str>,
        target: &RoomMemberItem,
    ) -> bool {
        if !self.can_edit_power_levels() || target.is_privileged_creator() {
            return false;
        }
        if local_user_id == Some(target.user_id.as_str()) {
            return true;
        }
        self.local_power_level > target.power_level
    }

    /// Validates whether the local user can assign `new_level` to `target`.
    pub fn can_set_power_level(
        &self,
        local_user_id: Option<&str>,
        target: &RoomMemberItem,
        new_level: i64,
    ) -> Result<(), String> {
        validate_assignable_power_level(new_level)?;
        if !self.can_edit_power_levels() {
            return Err(format!(
                "You need power level {} or higher to manage roles.",
                self.power_levels_event_level
            ));
        }
        if target.is_privileged_creator() {
            return Err("Room creator power levels cannot be modified.".to_owned());
        }
        let is_self = local_user_id == Some(target.user_id.as_str());
        if is_self {
            if new_level > self.local_power_level {
                return Err("You cannot raise your own power level.".to_owned());
            }
            return Ok(());
        }
        if self.local_power_level <= target.power_level {
            return Err(
                "You cannot change the power level of a member with equal or higher permissions."
                    .to_owned(),
            );
        }
        if new_level > self.local_power_level {
            return Err("You cannot assign a power level higher than your own.".to_owned());
        }
        Ok(())
    }

    /// Returns `true` when setting `target` to `new_level` would demote the acting user.
    pub fn is_self_demotion(
        &self,
        local_user_id: Option<&str>,
        target: &RoomMemberItem,
        new_level: i64,
    ) -> bool {
        local_user_id == Some(target.user_id.as_str())
            && !target.is_privileged_creator()
            && new_level < self.local_power_level
    }
}

/// Matrix room join rule mode exposed in the Room Settings modal.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum RoomJoinRuleMode {
    #[default]
    Invite,
    Public,
    Restricted {
        allow_space_id: String,
    },
    Knock,
    KnockRestricted {
        allow_space_id: String,
    },
    Other(String),
}

/// Matrix `m.room.history_visibility` policy (`world_readable`, `shared`, `invited`, `joined`).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum RoomHistoryVisibility {
    WorldReadable,
    #[default]
    Shared,
    Invited,
    Joined,
}

impl RoomHistoryVisibility {
    pub const ALL: [Self; 4] = [
        Self::WorldReadable,
        Self::Shared,
        Self::Invited,
        Self::Joined,
    ];

    /// Element-parity notice explaining that history visibility only affects future messages.
    pub const FUTURE_MESSAGES_NOTE: &'static str =
        "Changes to who can read history will only apply to future messages in this room. The visibility of existing history will be unchanged.";

    /// Element-parity option label for Room Settings -> Security & Privacy.
    #[inline]
    pub const fn label(self) -> &'static str {
        match self {
            Self::WorldReadable => "Anyone",
            Self::Shared => "Members only (since room creation)",
            Self::Invited => "Members only (since they were invited)",
            Self::Joined => "Members only (since they joined)",
        }
    }

    /// Canonical Matrix spec wire value.
    #[inline]
    pub const fn as_spec_str(self) -> &'static str {
        match self {
            Self::WorldReadable => "world_readable",
            Self::Shared => "shared",
            Self::Invited => "invited",
            Self::Joined => "joined",
        }
    }
}

/// Matrix `m.room.server_acl` federation policy.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoomServerAcl {
    pub allow: Vec<String>,
    pub deny: Vec<String>,
    pub allow_ip_literals: bool,
}

impl RoomServerAcl {
    /// Safe default for creating a new Server ACL (`allow: ["*"]`, no denials, IP literals allowed).
    pub fn default_allow_all() -> Self {
        Self {
            allow: vec!["*".to_owned()],
            deny: Vec::new(),
            allow_ip_literals: true,
        }
    }
}

impl Default for RoomServerAcl {
    fn default() -> Self {
        Self::default_allow_all()
    }
}

/// Extracts the homeserver name (`host[:port]`) from a Matrix User ID (`@localpart:server[:port]`).
pub fn extract_server_name_from_user_id(user_id: &str) -> Option<&str> {
    let rest = user_id.trim().strip_prefix('@')?;
    let (localpart, server) = rest.split_once(':')?;
    if localpart.is_empty() || server.is_empty() {
        return None;
    }
    Some(server)
}

/// Splits a comma-, semicolon-, or newline-delimited list of Server ACL glob patterns into
/// trimmed, non-empty, deduplicated entries preserving first-seen order.
pub fn parse_server_acl_patterns(raw: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = BTreeSet::new();
    for entry in raw.split([',', ';', '\n', '\r']) {
        let trimmed = entry.trim();
        if trimmed.is_empty() {
            continue;
        }
        if seen.insert(trimmed.to_ascii_lowercase()) {
            out.push(trimmed.to_owned());
        }
    }
    out
}

fn server_name_host_and_is_ip(server_name: &str) -> (&str, bool) {
    let trimmed = server_name.trim();
    if let Some(end_bracket) = trimmed.find(']') {
        let host = &trimmed[..=end_bracket];
        return (host, trimmed.starts_with('['));
    }
    // Unbracketed bare IPv6 literal (e.g. `2001:db8::1`) has >= 2 colons.
    if trimmed.parse::<std::net::Ipv6Addr>().is_ok() {
        return (trimmed, true);
    }
    let host = match trimmed.find(':') {
        Some(idx) => &trimmed[..idx],
        None => trimmed,
    };
    let is_ip = host.parse::<std::net::Ipv4Addr>().is_ok();
    (host, is_ip)
}

/// Pure, non-backtracking Matrix Server ACL glob matcher (`*` matches 0+ chars, `?` matches 1 char,
/// case-insensitive ASCII hostname matching).
pub fn server_acl_glob_matches(pattern: &str, host: &str) -> bool {
    let pat: Vec<char> = pattern.chars().map(|c| c.to_ascii_lowercase()).collect();
    let txt: Vec<char> = host.chars().map(|c| c.to_ascii_lowercase()).collect();
    let (mut p_idx, mut t_idx) = (0usize, 0usize);
    let mut star_pat: Option<usize> = None;
    let mut star_txt: usize = 0;

    while t_idx < txt.len() {
        if p_idx < pat.len() && (pat[p_idx] == '?' || pat[p_idx] == txt[t_idx]) {
            p_idx += 1;
            t_idx += 1;
        } else if p_idx < pat.len() && pat[p_idx] == '*' {
            star_pat = Some(p_idx);
            star_txt = t_idx;
            p_idx += 1;
        } else if let Some(sp) = star_pat {
            p_idx = sp + 1;
            star_txt += 1;
            t_idx = star_txt;
        } else {
            return false;
        }
    }
    while p_idx < pat.len() && pat[p_idx] == '*' {
        p_idx += 1;
    }
    p_idx == pat.len()
}

/// Evaluates whether `server_name` (`host[:port]`) is permitted by `acl` per the Matrix
/// `m.room.server_acl` specification:
/// - Strips any `:port` before matching hostnames case-insensitively.
/// - Rejects IPv4/IPv6 literals when `!acl.allow_ip_literals`.
/// - `deny` rules take precedence over `allow` rules.
/// - Returns `false` if no `allow` pattern matches (including when `allow` is empty).
pub fn server_acl_allows_server(acl: &RoomServerAcl, server_name: &str) -> bool {
    let trimmed = server_name.trim();
    if trimmed.is_empty() {
        return false;
    }
    let (host, is_ip) = server_name_host_and_is_ip(trimmed);
    if host.is_empty() {
        return false;
    }
    if !acl.allow_ip_literals && is_ip {
        return false;
    }
    if acl
        .deny
        .iter()
        .any(|pattern| !pattern.trim().is_empty() && server_acl_glob_matches(pattern.trim(), host))
    {
        return false;
    }
    acl.allow
        .iter()
        .any(|pattern| !pattern.trim().is_empty() && server_acl_glob_matches(pattern.trim(), host))
}

/// Validates and normalizes a proposed `m.room.server_acl` with the mandatory self-lockout guard:
/// - Rejects empty `allow` lists (Matrix spec: permanently bricks the room for every server).
/// - Rejects any ACL where `!server_acl_allows_server(&normalized, own_homeserver_name)`.
pub fn validate_room_server_acl(
    proposed: &RoomServerAcl,
    own_homeserver_name: &str,
) -> Result<RoomServerAcl, String> {
    let normalize = |entries: &[String]| -> Vec<String> {
        let mut out = Vec::with_capacity(entries.len());
        let mut seen = BTreeSet::new();
        for raw in entries {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                continue;
            }
            if seen.insert(trimmed.to_ascii_lowercase()) {
                out.push(trimmed.to_owned());
            }
        }
        out
    };
    let normalized = RoomServerAcl {
        allow: normalize(&proposed.allow),
        deny: normalize(&proposed.deny),
        allow_ip_literals: proposed.allow_ip_literals,
    };

    if normalized.allow.is_empty() {
        return Err(
            "Server ACL `allow` list cannot be empty — an empty allow list permanently bricks the room for every server, including your own. Include `*` or your homeserver domain."
                .to_owned(),
        );
    }

    let own = own_homeserver_name.trim();
    if own.is_empty() {
        return Err(
            "Cannot validate Server ACL: unable to determine your own homeserver name.".to_owned(),
        );
    }
    if !server_acl_allows_server(&normalized, own) {
        return Err(format!(
            "Refused to save Server ACL: your own homeserver `{own}` would be blocked by these rules, which would permanently lock you out of this room."
        ));
    }
    Ok(normalized)
}

/// Returns `true` when a Matrix room version string supports the `knock` join rule (room v7+).
pub fn room_version_supports_knock(version: &str) -> bool {
    let trimmed = version.trim();
    if let Ok(num) = trimmed.parse::<u32>() {
        return num >= 7;
    }
    // Known MSC / Hydra experimental versions based on v10+ / v12+.
    trimmed.starts_with("org.matrix.hydra.") || trimmed.starts_with("org.matrix.msc3787")
}

/// Returns `true` when a Matrix room version string supports `knock_restricted` (room v10+).
pub fn room_version_supports_knock_restricted(version: &str) -> bool {
    let trimmed = version.trim();
    if let Ok(num) = trimmed.parse::<u32>() {
        return num >= 10;
    }
    trimmed.starts_with("org.matrix.hydra.") || trimmed.starts_with("org.matrix.msc3787")
}

/// Validates a desired [`RoomJoinRuleMode`] against room-version capabilities and Space ID format.
pub fn validate_join_rule_for_room_version(
    join_rule: RoomJoinRuleMode,
    room_version: Option<&str>,
    supports_knock: bool,
    supports_knock_restricted: bool,
) -> Result<RoomJoinRuleMode, String> {
    let version_suffix = room_version
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .map(|v| format!(" (room version v{v})"))
        .unwrap_or_default();
    match join_rule {
        RoomJoinRuleMode::Invite => Ok(RoomJoinRuleMode::Invite),
        RoomJoinRuleMode::Public => Ok(RoomJoinRuleMode::Public),
        RoomJoinRuleMode::Restricted { allow_space_id } => {
            let valid_space_id = validate_room_id(&allow_space_id)?;
            Ok(RoomJoinRuleMode::Restricted {
                allow_space_id: valid_space_id,
            })
        }
        RoomJoinRuleMode::Knock => {
            if !supports_knock {
                return Err(format!(
                    "Ask to Join (`knock`) is not supported by this room{version_suffix}. Matrix room version 7 or newer is required."
                ));
            }
            Ok(RoomJoinRuleMode::Knock)
        }
        RoomJoinRuleMode::KnockRestricted { allow_space_id } => {
            if !supports_knock_restricted {
                return Err(format!(
                    "Space-restricted Ask to Join (`knock_restricted`) is not supported by this room{version_suffix}. Matrix room version 10 or newer is required."
                ));
            }
            let valid_space_id = validate_room_id(&allow_space_id)?;
            Ok(RoomJoinRuleMode::KnockRestricted {
                allow_space_id: valid_space_id,
            })
        }
        RoomJoinRuleMode::Other(_) => Err(
            "Unsupported join rule: choose Invite-only, Ask to Join, Space-restricted, Space-restricted + Ask to Join, or Public."
                .to_owned(),
        ),
    }
}

/// Action requested against a room's directory aliases or `m.room.canonical_alias` state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum RoomAliasAction {
    Add { alias: String },
    Remove { alias: String },
    SetCanonical { alias: Option<String> },
}

/// Power-level-derived edit permissions for the Room Settings modal.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct RoomSettingsPermissions {
    pub can_edit_name: bool,
    pub can_edit_topic: bool,
    pub can_edit_avatar: bool,
    pub can_edit_join_rules: bool,
    pub can_edit_aliases: bool,
    pub can_enable_encryption: bool,
    #[serde(default)]
    pub can_edit_power_levels: bool,
    #[serde(default)]
    pub can_edit_history_visibility: bool,
    #[serde(default)]
    pub can_edit_guest_access: bool,
    #[serde(default)]
    pub can_edit_server_acl: bool,
}

/// Cached per-room settings snapshot fetched from the Matrix SDK / homeserver.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoomSettingsSnapshot {
    pub room_id: String,
    pub name: String,
    pub topic: String,
    pub avatar_url: Option<String>,
    pub join_rule: RoomJoinRuleMode,
    pub canonical_alias: Option<String>,
    pub alt_aliases: Vec<String>,
    pub is_encrypted: bool,
    #[serde(default)]
    pub history_visibility: RoomHistoryVisibility,
    #[serde(default)]
    pub guest_access: bool,
    #[serde(default)]
    pub server_acl: Option<RoomServerAcl>,
    #[serde(default)]
    pub room_version: Option<String>,
    #[serde(default = "default_true")]
    pub supports_knock: bool,
    #[serde(default = "default_true")]
    pub supports_knock_restricted: bool,
    pub permissions: RoomSettingsPermissions,
    #[serde(default)]
    pub local_power_level: i64,
    #[serde(default)]
    pub power_levels: RoomPowerLevelsPolicy,
}

impl RoomSettingsSnapshot {
    #[inline]
    pub const fn can_edit_history_visibility(&self) -> bool {
        self.permissions.can_edit_history_visibility
    }

    #[inline]
    pub const fn can_edit_guest_access(&self) -> bool {
        self.permissions.can_edit_guest_access
    }

    #[inline]
    pub const fn can_edit_server_acl(&self) -> bool {
        self.permissions.can_edit_server_acl
    }
}

fn validate_sigil_matrix_id(
    raw: &str,
    sigil: char,
    label: &str,
    example: &str,
) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(format!("Enter a {label} ({example})."));
    }
    if trimmed.len() > MAX_MXID_LEN {
        return Err(format!("{label} must be {MAX_MXID_LEN} bytes or fewer."));
    }
    if trimmed.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err(format!(
            "{label} cannot contain spaces or control characters."
        ));
    }
    let Some(rest) = trimmed.strip_prefix(sigil) else {
        return Err(format!("Invalid {label} `{trimmed}` (expected {example})."));
    };
    let Some((localpart, server)) = rest.split_once(':') else {
        return Err(format!(
            "{label} `{trimmed}` must include `:server` (e.g. {example})."
        ));
    };
    if localpart.is_empty() {
        return Err(format!("{label} localpart cannot be empty."));
    }
    if !is_valid_server_name(server) {
        return Err(format!(
            "{label} `{trimmed}` has an invalid server name `{server}`."
        ));
    }
    Ok(trimmed.to_owned())
}

/// Validates and normalizes a Matrix room alias (`#localpart:server[:port]`).
pub fn validate_room_alias(raw: &str) -> Result<String, String> {
    validate_sigil_matrix_id(raw, '#', "room alias", "#room:server")
}

/// Validates and normalizes a Matrix room or Space ID (`!id:server[:port]`).
pub fn validate_room_id(raw: &str) -> Result<String, String> {
    validate_sigil_matrix_id(raw, '!', "Space or room ID", "!id:server")
}

/// Computes Room Settings edit permissions from the local user's power level,
/// the room's `state_default`, and per-state-event overrides.
pub fn compute_room_settings_permissions(
    local_power_level: i64,
    state_default: i64,
    event_levels: &BTreeMap<String, i64>,
) -> RoomSettingsPermissions {
    let can_send_state = |event_type: &str| {
        let required = event_levels
            .get(event_type)
            .copied()
            .unwrap_or(state_default);
        local_power_level >= required
    };
    RoomSettingsPermissions {
        can_edit_name: can_send_state("m.room.name"),
        can_edit_topic: can_send_state("m.room.topic"),
        can_edit_avatar: can_send_state("m.room.avatar"),
        can_edit_join_rules: can_send_state("m.room.join_rules"),
        can_edit_aliases: can_send_state("m.room.canonical_alias"),
        can_enable_encryption: can_send_state("m.room.encryption"),
        can_edit_power_levels: can_send_state("m.room.power_levels"),
        can_edit_history_visibility: can_send_state("m.room.history_visibility"),
        can_edit_guest_access: can_send_state("m.room.guest_access"),
        can_edit_server_acl: can_send_state("m.room.server_acl"),
    }
}

/// Computes `(can_edit_profile, can_manage_children)` for a Space from the local user's
/// power level, `state_default`, and per-state-event overrides.
///
/// - `can_edit_profile`: power to send `m.room.name`, `m.room.topic`, or `m.room.avatar`.
/// - `can_manage_children`: power to send `m.space.child`.
pub fn compute_space_settings_permissions(
    local_power_level: i64,
    state_default: i64,
    event_levels: &BTreeMap<String, i64>,
) -> (bool, bool) {
    let can_send_state = |event_type: &str| {
        let required = event_levels
            .get(event_type)
            .copied()
            .unwrap_or(state_default);
        local_power_level >= required
    };
    let can_edit_profile = can_send_state("m.room.name")
        || can_send_state("m.room.topic")
        || can_send_state("m.room.avatar");
    let can_manage_children = can_send_state("m.space.child");
    (can_edit_profile, can_manage_children)
}

/// Active typing participant in a room (`m.typing`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TypingUser {
    pub user_id: String,
    pub display_name: String,
}

/// Per-room read receipt and `"NEW MESSAGES"` divider tracking state.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct RoomReadState {
    /// Last event ID confirmed read by the local user (m.read / m.fully_read).
    pub last_read_event_id: Option<String>,
    /// Frozen event ID directly preceding unread messages when entering a room,
    /// allowing the UI to render a `"NEW MESSAGES"` divider after this event
    /// until marked read or dismissed.
    pub unread_divider_after_event_id: Option<String>,
    /// Bounded map of event_id -> remote users whose latest m.read receipt is on that event.
    pub receipts_by_event: BTreeMap<String, Vec<TypingUser>>,
}

/// Formats a concise human-readable typing indicator summary for a room.
pub fn format_typing_summary(users: &[TypingUser]) -> Option<String> {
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
        [first] => Some(format!("{} is typing...", label(first))),
        [first, second] => Some(format!(
            "{} and {} are typing...",
            label(first),
            label(second)
        )),
        [first, second, rest @ ..] => {
            let n = rest.len();
            let suffix = if n == 1 {
                "1 other".to_owned()
            } else {
                format!("{n} others")
            };
            Some(format!(
                "{}, {}, and {suffix} are typing...",
                label(first),
                label(second)
            ))
        }
    }
}

const MAX_MENTIONED_USER_IDS: usize = 64;

#[inline]
fn is_mention_boundary_word_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_' || c == '-'
}

#[inline]
fn is_trailing_mention_punct(c: char) -> bool {
    matches!(c, '.' | ',' | '!' | '?' | ')' | ']' | ';' | ':')
}

/// Scans `body` for well-formed Matrix user IDs (`@localpart:server`), respecting token
/// boundaries, stripping trailing sentence punctuation, deduplicating in first-seen order,
/// and capping at 64 entries.
pub fn extract_mentioned_user_ids(body: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = BTreeSet::new();

    for (idx, ch) in body.char_indices() {
        if ch != '@' {
            continue;
        }
        let prev_char = body[..idx].chars().next_back();
        if prev_char.is_some_and(is_mention_boundary_word_char) {
            continue;
        }
        let rest = &body[idx..];
        let end_offset = rest
            .char_indices()
            .find(|&(_, c)| {
                c.is_whitespace() || c.is_control() || matches!(c, '<' | '>' | '"' | '\'' | '`')
            })
            .map(|(i, _)| i)
            .unwrap_or(rest.len());
        let mut candidate = &rest[..end_offset];
        while let Some(last) = candidate.chars().next_back() {
            if !is_trailing_mention_punct(last) {
                break;
            }
            if last == ']' && candidate.matches(']').count() <= candidate.matches('[').count() {
                break;
            }
            candidate = &candidate[..candidate.len() - last.len_utf8()];
        }
        if let Ok(valid) = validate_matrix_user_id(candidate) {
            if seen.insert(valid.clone()) {
                out.push(valid);
                if out.len() >= MAX_MENTIONED_USER_IDS {
                    break;
                }
            }
        }
    }

    out
}

fn contains_at_mention_token(body_lower: &str, needle: &str) -> bool {
    let needle_trimmed = needle.trim();
    if needle_trimmed.is_empty() {
        return false;
    }
    let needle_lower = needle_trimmed.to_lowercase();
    for (idx, ch) in body_lower.char_indices() {
        if ch != '@' {
            continue;
        }
        let prev_char = body_lower[..idx].chars().next_back();
        if prev_char.is_some_and(is_mention_boundary_word_char) {
            continue;
        }
        let after_at = &body_lower[idx + '@'.len_utf8()..];
        if let Some(after_needle) = after_at.strip_prefix(&needle_lower) {
            let next_char = after_needle.chars().next();
            if next_char.is_none_or(|c| !is_mention_boundary_word_char(c)) {
                return true;
            }
        }
    }
    false
}

/// Returns `true` if `body` contains a standalone `@room` mention token (case-insensitive),
/// rejecting emails (`user@room.com`), words (`@roommate`), and full MXIDs (`@room:matrix.org`).
pub fn body_contains_room_mention(body: &str) -> bool {
    let body_lower = body.to_lowercase();
    for (idx, ch) in body_lower.char_indices() {
        if ch != '@' {
            continue;
        }
        let prev_char = body_lower[..idx].chars().next_back();
        if prev_char.is_some_and(is_mention_boundary_word_char) {
            continue;
        }
        let after_at = &body_lower[idx + '@'.len_utf8()..];
        if let Some(after_room) = after_at.strip_prefix("room") {
            let next_char = after_room.chars().next();
            if next_char.is_none_or(|c| !is_mention_boundary_word_char(c) && c != ':') {
                return true;
            }
        }
    }
    false
}

/// Returns `true` if `body` mentions `user_id` by full MXID, `@localpart`, or `@display_name`.
pub fn message_mentions_user(body: &str, user_id: &str, display_name: Option<&str>) -> bool {
    if extract_mentioned_user_ids(body)
        .iter()
        .any(|id| id == user_id)
    {
        return true;
    }
    let body_lower = body.to_lowercase();
    let localpart = mxid_localpart(user_id);
    if !localpart.is_empty() && contains_at_mention_token(&body_lower, localpart) {
        return true;
    }
    if let Some(dn) = display_name {
        let trimmed = dn.trim();
        if !trimmed.is_empty() && contains_at_mention_token(&body_lower, trimmed) {
            return true;
        }
    }
    false
}

/// Origin of an in-room message search hit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum RoomSearchSource {
    Local,
    Server,
}

/// Normalized in-room search match ready for jump-to-event navigation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoomSearchResult {
    pub room_id: String,
    pub event_id: String,
    pub sender_id: String,
    pub sender_display_name: String,
    pub body: String,
    pub timestamp_ms: i64,
    pub source: RoomSearchSource,
}

/// Active in-room message search state for the current room.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct RoomSearchState {
    pub room_id: String,
    pub query: String,
    pub results: Vec<RoomSearchResult>,
    pub is_loading: bool,
    pub server_search_used: bool,
}

/// Resolved (or placeholder) pinned message entry from `m.room.pinned_events`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PinnedMessageItem {
    pub event_id: String,
    pub sender_id: String,
    pub sender_display_name: String,
    pub body: String,
    pub timestamp_ms: i64,
    pub is_loaded: bool,
}

/// Cached per-room pinned messages state and pin/unpin permission flag.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct RoomPinnedSnapshot {
    pub pinned_event_ids: Vec<String>,
    pub items: Vec<PinnedMessageItem>,
    pub can_pin: bool,
}

impl RoomPinnedSnapshot {
    /// Returns `true` if `event_id` is currently pinned in this room.
    pub fn is_pinned(&self, event_id: &str) -> bool {
        self.pinned_event_ids.iter().any(|id| id == event_id)
    }
}

/// Returns `true` if a user with `local_power_level` meets or exceeds `pinned_events_level`.
pub fn can_user_pin_events(local_power_level: i64, pinned_events_level: i64) -> bool {
    local_power_level >= pinned_events_level
}

/// Diff between previous and updated `m.room.pinned_events` `content.pinned` lists.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PinnedEventsDiff {
    pub added: Vec<String>,
    pub removed: Vec<String>,
}

/// Diffs `prev_pinned` against `next_pinned` while deduplicating and preserving order.
///
/// Reordering the same set of event IDs produces an empty diff (`added` and `removed` empty).
pub fn diff_pinned_events(prev_pinned: &[String], next_pinned: &[String]) -> PinnedEventsDiff {
    let mut prev_set = std::collections::BTreeSet::new();
    let mut prev_ordered = Vec::new();
    for id in prev_pinned {
        let trimmed = id.trim();
        if !trimmed.is_empty() && prev_set.insert(trimmed) {
            prev_ordered.push(trimmed);
        }
    }

    let mut next_set = std::collections::BTreeSet::new();
    let mut added = Vec::new();
    for id in next_pinned {
        let trimmed = id.trim();
        if !trimmed.is_empty() && next_set.insert(trimmed) && !prev_set.contains(trimmed) {
            added.push(trimmed.to_owned());
        }
    }

    let mut removed = Vec::new();
    for id in prev_ordered {
        if !next_set.contains(id) {
            removed.push(id.to_owned());
        }
    }

    PinnedEventsDiff { added, removed }
}

/// Formats a pin/unpin failure into a clear inline notice when caused by restrictive `m.room.power_levels`.
pub fn format_pin_permission_error(is_pin: bool, raw_error: &str) -> String {
    let trimmed = raw_error.trim();
    let lower = trimmed.to_ascii_lowercase();
    let is_permission_denied = lower.contains("m_forbidden")
        || lower.contains("forbidden")
        || lower.contains("power level")
        || lower.contains("not enough power")
        || lower.contains("403")
        || lower.contains("permission");
    if is_permission_denied {
        let verb = if is_pin { "pin" } else { "unpin" };
        format!(
            "Cannot {verb} message: room power levels (m.room.power_levels) restrict m.room.pinned_events."
        )
    } else if trimmed.is_empty() {
        let verb = if is_pin { "pin" } else { "unpin" };
        format!("Failed to {verb} message.")
    } else {
        trimmed.to_owned()
    }
}

/// Searches already-loaded timeline messages in `room_id` for all whitespace-separated
/// case-insensitive tokens in `query`, ordered newest-first and capped at `limit`.
pub fn search_timeline_messages(
    room_id: &str,
    messages: &[TimelineEventItem],
    query: &str,
    limit: usize,
) -> Vec<RoomSearchResult> {
    if limit == 0 {
        return Vec::new();
    }
    let tokens: Vec<String> = query.split_whitespace().map(str::to_lowercase).collect();
    if tokens.is_empty() {
        return Vec::new();
    }

    let mut matches = Vec::new();
    for msg in messages {
        if msg.event_id.trim().is_empty() || !matches!(msg.delivery, DeliveryState::Sent) {
            continue;
        }
        let body = match &msg.payload {
            TimelinePayload::Text { body, .. } => body.as_str(),
            TimelinePayload::Sticker(meta) => meta.body.as_str(),
            TimelinePayload::Attachment(meta) => meta.filename.as_str(),
            TimelinePayload::UnableToDecrypt { .. }
            | TimelinePayload::SystemPinNotice { .. }
            | TimelinePayload::SystemCallNotice { .. }
            | TimelinePayload::Redacted => continue,
        };

        let sender_display_name = msg.display_sender();
        let body_lower = body.to_lowercase();
        let sender_display_lower = sender_display_name.to_lowercase();
        let sender_id_lower = msg.sender.to_lowercase();

        let all_match = tokens.iter().all(|tok| {
            body_lower.contains(tok)
                || sender_display_lower.contains(tok)
                || sender_id_lower.contains(tok)
        });
        if !all_match {
            continue;
        }

        matches.push(RoomSearchResult {
            room_id: room_id.to_owned(),
            event_id: msg.event_id.clone(),
            sender_id: msg.sender.clone(),
            sender_display_name,
            body: body.to_owned(),
            timestamp_ms: i64::try_from(msg.timestamp_ms).unwrap_or(i64::MAX),
            source: RoomSearchSource::Local,
        });
    }

    matches.sort_by(|a, b| {
        b.timestamp_ms
            .cmp(&a.timestamp_ms)
            .then_with(|| a.event_id.cmp(&b.event_id))
    });
    matches.truncate(limit);
    matches
}

/// Merges local and server room search results, deduplicating by `event_id`
/// (preferring `RoomSearchSource::Local`), ordered newest-first and capped at `limit`.
pub fn merge_room_search_results(
    local: Vec<RoomSearchResult>,
    server: Vec<RoomSearchResult>,
    limit: usize,
) -> Vec<RoomSearchResult> {
    if limit == 0 {
        return Vec::new();
    }
    let mut by_id: BTreeMap<String, RoomSearchResult> = BTreeMap::new();
    for item in local {
        by_id.entry(item.event_id.clone()).or_insert(item);
    }
    for item in server {
        match by_id.get(&item.event_id) {
            Some(existing) if existing.source == RoomSearchSource::Local => {}
            _ => {
                by_id.entry(item.event_id.clone()).or_insert(item);
            }
        }
    }

    let mut merged: Vec<RoomSearchResult> = by_id.into_values().collect();
    merged.sort_by(|a, b| {
        b.timestamp_ms
            .cmp(&a.timestamp_ms)
            .then_with(|| a.event_id.cmp(&b.event_id))
    });
    merged.truncate(limit);
    merged
}

/// Per-room notification mode backed by Matrix push rules and enforced locally.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum RoomNotificationMode {
    #[default]
    All,
    MentionsOnly,
    Muted,
}

/// Snapshot of the local user's Matrix account profile.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct AccountProfileSnapshot {
    pub user_id: String,
    pub display_name: String,
    pub avatar_url: Option<String>,
}

/// Active Matrix session/device entry owned by the local account.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccountDeviceItem {
    pub device_id: String,
    pub display_name: Option<String>,
    pub last_seen_ip: Option<String>,
    pub last_seen_ts_ms: Option<i64>,
    pub is_current: bool,
    pub is_verified: bool,
}

/// Sorts account devices with the current device first, then `last_seen_ts_ms` descending
/// (`Some` before `None`), then `device_id` ascending.
pub fn sort_account_devices(devices: &mut [AccountDeviceItem]) {
    devices.sort_by(|a, b| {
        b.is_current
            .cmp(&a.is_current)
            .then_with(|| match (a.last_seen_ts_ms, b.last_seen_ts_ms) {
                (Some(at), Some(bt)) => bt.cmp(&at),
                (Some(_), None) => Ordering::Less,
                (None, Some(_)) => Ordering::Greater,
                (None, None) => Ordering::Equal,
            })
            .then_with(|| a.device_id.cmp(&b.device_id))
    });
}

/// Returns `true` if a desktop notification should be emitted for an incoming message body
/// given the room's [`RoomNotificationMode`] and the local user's identity.
pub fn should_emit_desktop_notification(
    mode: RoomNotificationMode,
    body: &str,
    local_user_id: &str,
    local_display_name: Option<&str>,
) -> bool {
    match mode {
        RoomNotificationMode::Muted => false,
        RoomNotificationMode::All => true,
        RoomNotificationMode::MentionsOnly => {
            message_mentions_user(body, local_user_id, local_display_name)
        }
    }
}

/// Custom Matrix global account data event type storing the user's persisted profile status.
pub const RATRIX_PRESENCE_EVENT_TYPE: &str = "dev.ratrix.presence";

/// Matrix `/_matrix/client/versions` unstable feature advertising MSC3026 `busy` presence.
pub const MSC3026_BUSY_PRESENCE_FEATURE: &str = "org.matrix.msc3026.busy_presence";

/// Wire presence state value defined by MSC3026 for Do Not Disturb / Busy.
pub const MSC3026_BUSY_PRESENCE_STATE: &str = "org.matrix.msc3026.busy";

/// Fallback presence `status_msg` sent with `unavailable` when MSC3026 is not supported.
pub const DND_FALLBACK_STATUS_MSG: &str = "Do Not Disturb";

/// Hard upper bound on tracked peer presence entries in [`crate::AppState::user_presence`].
pub const MAX_TRACKED_PEER_PRESENCE: usize = 2048;

/// Displayable presence status for both the local account and remote peers.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum UserPresenceStatus {
    #[default]
    Online,
    DoNotDisturb,
    Invisible,
    Offline,
}

impl UserPresenceStatus {
    #[inline]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Online => "Online",
            Self::DoNotDisturb => "Do Not Disturb",
            Self::Invisible => "Invisible",
            Self::Offline => "Offline",
        }
    }

    #[inline]
    pub const fn is_dnd(self) -> bool {
        matches!(self, Self::DoNotDisturb)
    }
}

/// User-selectable profile status persisted in Matrix global account data (`dev.ratrix.presence`).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum SelectableUserStatus {
    #[default]
    Online,
    DoNotDisturb,
    Invisible,
}

impl SelectableUserStatus {
    pub const ALL: [Self; 3] = [Self::Online, Self::DoNotDisturb, Self::Invisible];

    #[inline]
    pub const fn as_wire_str(self) -> &'static str {
        match self {
            Self::Online => "online",
            Self::DoNotDisturb => "dnd",
            Self::Invisible => "invisible",
        }
    }

    pub fn from_wire_str(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "online" => Some(Self::Online),
            "dnd" | "do_not_disturb" | "busy" => Some(Self::DoNotDisturb),
            "invisible" => Some(Self::Invisible),
            _ => None,
        }
    }

    #[inline]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Online => "Online",
            Self::DoNotDisturb => "Do Not Disturb",
            Self::Invisible => "Invisible",
        }
    }

    #[inline]
    pub const fn subtitle(self) -> Option<&'static str> {
        match self {
            Self::Online => None,
            Self::DoNotDisturb => Some("Mutes notifications & call rings"),
            Self::Invisible => Some("Appear offline to others"),
        }
    }

    #[inline]
    pub const fn as_presence_status(self) -> UserPresenceStatus {
        match self {
            Self::Online => UserPresenceStatus::Online,
            Self::DoNotDisturb => UserPresenceStatus::DoNotDisturb,
            Self::Invisible => UserPresenceStatus::Invisible,
        }
    }

    #[inline]
    pub const fn is_dnd(self) -> bool {
        matches!(self, Self::DoNotDisturb)
    }
}

impl From<SelectableUserStatus> for UserPresenceStatus {
    #[inline]
    fn from(value: SelectableUserStatus) -> Self {
        value.as_presence_status()
    }
}

/// Serializes a [`SelectableUserStatus`] into the `dev.ratrix.presence` account data JSON body.
pub fn serialize_ratrix_presence_json(status: SelectableUserStatus) -> serde_json::Value {
    serde_json::json!({ "status": status.as_wire_str() })
}

/// Parses a `dev.ratrix.presence` global account data JSON body, returning `None` for
/// malformed or unknown payloads.
pub fn parse_ratrix_presence_json(value: &serde_json::Value) -> Option<SelectableUserStatus> {
    value
        .get("status")
        .and_then(|v| v.as_str())
        .and_then(SelectableUserStatus::from_wire_str)
}

/// Resolved Matrix Presence API target for a [`SelectableUserStatus`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MatrixPresenceTarget {
    /// Presence value sent to `PUT /_matrix/client/v3/presence/{userId}/status`.
    pub presence: String,
    /// Optional status message accompanying the PUT presence payload.
    pub status_msg: Option<String>,
    /// Default presence configured on `/sync` (`set_presence`) so periodic syncs stay aligned.
    pub sync_presence: String,
}

/// Maps a local [`SelectableUserStatus`] and homeserver MSC3026 capability flag to the wire
/// Matrix presence state, optional fallback `status_msg`, and `/sync` default presence.
pub fn resolve_matrix_presence_target(
    status: SelectableUserStatus,
    msc3026_busy_supported: bool,
) -> MatrixPresenceTarget {
    match status {
        SelectableUserStatus::Online => MatrixPresenceTarget {
            presence: "online".to_owned(),
            status_msg: None,
            sync_presence: "online".to_owned(),
        },
        SelectableUserStatus::DoNotDisturb => {
            if msc3026_busy_supported {
                MatrixPresenceTarget {
                    presence: MSC3026_BUSY_PRESENCE_STATE.to_owned(),
                    status_msg: None,
                    sync_presence: MSC3026_BUSY_PRESENCE_STATE.to_owned(),
                }
            } else {
                MatrixPresenceTarget {
                    presence: "unavailable".to_owned(),
                    status_msg: Some(DND_FALLBACK_STATUS_MSG.to_owned()),
                    sync_presence: "unavailable".to_owned(),
                }
            }
        }
        SelectableUserStatus::Invisible => MatrixPresenceTarget {
            presence: "offline".to_owned(),
            status_msg: None,
            sync_presence: "offline".to_owned(),
        },
    }
}

/// Returns `true` when clean shutdown or logout should publish a best-effort `offline` presence
/// update (skipped when logged out or already `Invisible`, incurring `0 ms` overhead).
#[inline]
pub const fn should_publish_offline_on_shutdown(
    is_logged_in: bool,
    status: SelectableUserStatus,
) -> bool {
    is_logged_in && !matches!(status, SelectableUserStatus::Invisible)
}

/// Maps a remote peer's `m.presence` wire state and optional `status_msg` to [`UserPresenceStatus`].
pub fn map_matrix_peer_presence(presence: &str, status_msg: Option<&str>) -> UserPresenceStatus {
    match presence.trim().to_ascii_lowercase().as_str() {
        "online" | "org.continuwuity.presence_v2.msc4532.active" => UserPresenceStatus::Online,
        "org.matrix.msc3026.busy" | "org.continuwuity.presence_v2.msc4532.busy" | "busy" => {
            UserPresenceStatus::DoNotDisturb
        }
        "unavailable" => {
            let is_dnd_msg = status_msg.is_some_and(|m| {
                let lower = m.trim().to_ascii_lowercase();
                lower == "do not disturb" || lower == "dnd" || lower == "busy"
            });
            if is_dnd_msg {
                UserPresenceStatus::DoNotDisturb
            } else {
                UserPresenceStatus::Offline
            }
        }
        _ => UserPresenceStatus::Offline,
    }
}

/// Classifies whether a Matrix presence PUT failure indicates the homeserver has presence
/// disabled (`403`/`404`/`405`/`501` or `M_UNRECOGNIZED`/`M_FORBIDDEN`/`M_NOT_FOUND`).
pub fn is_presence_api_disabled_error(
    status_code: Option<u16>,
    errcode: Option<&str>,
    raw_message: &str,
) -> bool {
    if matches!(status_code, Some(403 | 404 | 405 | 501)) {
        return true;
    }
    if let Some(code) = errcode {
        if matches!(
            code.trim().to_ascii_uppercase().as_str(),
            "M_UNRECOGNIZED" | "M_FORBIDDEN" | "M_NOT_FOUND"
        ) {
            return true;
        }
    }
    let upper = raw_message.to_ascii_uppercase();
    upper.contains("M_UNRECOGNIZED")
        || upper.contains("M_FORBIDDEN")
        || (upper.contains("PRESENCE")
            && (upper.contains("DISABLED") || upper.contains("NOT ENABLED")))
}

// ---------------------------------------------------------------------------
// M6: Message Forwarding, Public Room Directory & E2EE Room Key Export/Import
// ---------------------------------------------------------------------------

/// Default page size for Matrix `/_matrix/client/v3/publicRooms` queries.
pub const DEFAULT_PUBLIC_ROOMS_LIMIT: u32 = 25;

/// Hard maximum file size accepted for E2EE room key import files (`64 MiB`).
pub const MAX_ROOM_KEY_IMPORT_BYTES: u64 = 64 * 1024 * 1024;

/// Tracks active and recent message-forwarding state for the Forward Message modal.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ForwardMessageState {
    pub busy: bool,
    pub source_room_id: Option<String>,
    pub event_id: Option<String>,
    pub target_room_id: Option<String>,
    pub last_succeeded_target_room_id: Option<String>,
    pub last_error: Option<String>,
}

/// Sanitized plain + optional HTML payload ready to send when forwarding a text/notice/emote message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForwardedTextPayload {
    pub body: String,
    pub formatted_html: Option<String>,
}

/// Strategy used when forwarding a media attachment between rooms.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MediaForwardStrategy {
    /// Decrypt/download original bytes and re-encrypt with a fresh key for the target E2EE room.
    ReencryptForEncryptedTarget,
    /// Decrypt/download original bytes and upload plaintext media for an unencrypted target room.
    ReuploadPlaintextForUnencryptedTarget,
}

/// Classifies the media re-upload strategy for forwarding between source and target rooms.
///
/// We never reuse an existing `EncryptedFile` key across rooms and never leak a plaintext `mxc://`
/// into an encrypted room: media is always downloaded/decrypted to RAM and re-uploaded cleanly for
/// the target room's encryption mode.
#[inline]
pub const fn classify_media_forward_strategy(
    _source_encrypted: bool,
    target_encrypted: bool,
) -> MediaForwardStrategy {
    if target_encrypted {
        MediaForwardStrategy::ReencryptForEncryptedTarget
    } else {
        MediaForwardStrategy::ReuploadPlaintextForUnencryptedTarget
    }
}

/// Validates whether a timeline item is eligible for message forwarding.
///
/// Rejects unsent/failed messages, redacted events, unable-to-decrypt (UTD) placeholders,
/// system notices, and empty text payloads.
pub fn validate_forward_source_item(item: &TimelineEventItem) -> Result<(), String> {
    if item.event_id.trim().is_empty() {
        return Err("Cannot forward a message without a server event ID.".to_owned());
    }
    match &item.delivery {
        DeliveryState::Sent => {}
        DeliveryState::Sending { .. } => {
            return Err("Cannot forward a message that is still sending.".to_owned());
        }
        DeliveryState::Failed { .. } => {
            return Err("Cannot forward a message that failed to send.".to_owned());
        }
    }
    match &item.payload {
        TimelinePayload::Text { body, .. } => {
            if body.trim().is_empty() {
                Err("Cannot forward an empty message.".to_owned())
            } else {
                Ok(())
            }
        }
        TimelinePayload::Attachment(_) | TimelinePayload::Sticker(_) => Ok(()),
        TimelinePayload::Redacted => Err("Cannot forward a deleted/redacted message.".to_owned()),
        TimelinePayload::UnableToDecrypt { .. } => {
            Err("Cannot forward a message that could not be decrypted.".to_owned())
        }
        TimelinePayload::SystemPinNotice { .. } | TimelinePayload::SystemCallNotice { .. } => {
            Err("System notices cannot be forwarded.".to_owned())
        }
    }
}

/// Builds a sanitized forwarded text payload preserving both plain body and optional HTML formatting.
pub fn build_forwarded_text_payload(
    body: &str,
    formatted_html: Option<&str>,
) -> Result<ForwardedTextPayload, String> {
    if body.trim().is_empty() {
        return Err("Cannot forward an empty message.".to_owned());
    }
    let clean_html = formatted_html
        .map(str::trim)
        .filter(|h| !h.is_empty())
        .map(ToOwned::to_owned);
    Ok(ForwardedTextPayload {
        body: body.to_owned(),
        formatted_html: clean_html,
    })
}

/// Single room or Space entry returned by Matrix `/_matrix/client/v3/publicRooms`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PublicRoomEntry {
    pub room_id: String,
    pub name: String,
    pub canonical_alias: Option<String>,
    pub topic: Option<String>,
    pub avatar_url: Option<String>,
    pub num_joined_members: u64,
    pub is_space: bool,
    pub world_readable: bool,
    pub guest_can_join: bool,
    pub join_rule: Option<RoomJoinRuleMode>,
    pub already_joined: bool,
}

/// One page of `/publicRooms` results returned by the backend.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PublicRoomDirectoryPage {
    pub server: Option<String>,
    pub search_term: Option<String>,
    pub append: bool,
    pub rooms: Vec<PublicRoomEntry>,
    pub next_batch: Option<String>,
    pub total_room_count_estimate: Option<u64>,
}

/// Cached UI state for the Public Room Directory browser.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PublicRoomDirectoryState {
    pub server: Option<String>,
    pub search_term: String,
    pub rooms: Vec<PublicRoomEntry>,
    pub next_batch: Option<String>,
    pub total_room_count_estimate: Option<u64>,
    pub loading: bool,
    pub loading_more: bool,
    pub last_error: Option<String>,
}

/// Normalizes an optional federated server name for `/publicRooms` queries.
///
/// Empty/whitespace input maps to `Ok(None)` (query the local homeserver).
/// Strips optional `https://` / `http://` scheme and trailing `/` before validating.
pub fn normalize_public_rooms_server(raw: Option<&str>) -> Result<Option<String>, String> {
    let Some(raw_str) = raw else {
        return Ok(None);
    };
    let trimmed = raw_str.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    let stripped = trimmed
        .strip_prefix("https://")
        .or_else(|| trimmed.strip_prefix("http://"))
        .unwrap_or(trimmed)
        .trim_end_matches('/');
    if stripped.is_empty() {
        return Ok(None);
    }
    if stripped.chars().any(char::is_whitespace) || stripped.contains('/') || stripped.contains('@')
    {
        return Err(format!(
            "Invalid server name `{trimmed}` (expected e.g. `matrix.org`)."
        ));
    }
    Ok(Some(stripped.to_ascii_lowercase()))
}

/// Outcome of the most recent manual E2EE room key export or import operation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum RoomKeyBackupOpResult {
    Exported {
        path: String,
    },
    Imported {
        imported_count: u64,
        total_count: u64,
    },
}

/// UI state for Manual E2EE Room Key Backup (Export / Import) in Settings → Security.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoomKeyBackupState {
    pub busy: bool,
    pub last_result: Option<RoomKeyBackupOpResult>,
    pub last_error: Option<String>,
}

/// Validates a room key export request (non-empty path and non-empty passphrase).
pub fn validate_room_key_export_request(
    path: &std::path::Path,
    passphrase: &SecretString,
) -> Result<(), String> {
    if path.as_os_str().is_empty() {
        return Err("Choose a destination file before exporting room keys.".to_owned());
    }
    if passphrase.expose().trim().is_empty() {
        return Err("Enter a non-empty passphrase to encrypt exported room keys.".to_owned());
    }
    Ok(())
}

/// Validates a room key import request (non-empty passphrase, readable file, and `<= 64 MiB` cap).
pub fn validate_room_key_import_request(
    path: &std::path::Path,
    passphrase: &SecretString,
) -> Result<u64, String> {
    if path.as_os_str().is_empty() {
        return Err("Choose a room key backup file to import.".to_owned());
    }
    if passphrase.expose().trim().is_empty() {
        return Err("Enter the backup passphrase to decrypt room keys.".to_owned());
    }
    let meta = std::fs::metadata(path)
        .map_err(|err| format!("Cannot read key backup file `{}`: {err}", path.display()))?;
    if !meta.is_file() {
        return Err(format!(
            "Selected path `{}` is not a regular file.",
            path.display()
        ));
    }
    let len = meta.len();
    if len == 0 {
        return Err("Selected room key backup file is empty.".to_owned());
    }
    if len > MAX_ROOM_KEY_IMPORT_BYTES {
        return Err(format!(
            "Key backup file exceeds the 64 MiB safety limit ({:.1} MiB).",
            len as f64 / (1024.0 * 1024.0)
        ));
    }
    Ok(len)
}

/// Enforces `0600` owner-only permissions on exported E2EE key files on Linux.
#[cfg(target_os = "linux")]
pub fn enforce_private_key_file_permissions(path: &std::path::Path) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt;
    let perms = std::fs::Permissions::from_mode(0o600);
    std::fs::set_permissions(path, perms)
        .map_err(|err| format!("Failed to set 0600 permissions on exported key file: {err}"))
}

/// No-op on Windows where NTFS inherits user-scoped ACLs on created files.
#[cfg(target_os = "windows")]
pub fn enforce_private_key_file_permissions(_path: &std::path::Path) -> Result<(), String> {
    Ok(())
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

        let gif89 = b"GIF89a\x01\x00\x01\x00";
        assert_eq!(validate_space_avatar_bytes(gif89), Ok("image/gif"));

        let gif87 = b"GIF87a\x01\x00\x01\x00";
        assert_eq!(validate_space_avatar_bytes(gif87), Ok("image/gif"));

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
            b"RIFF\x24\x00\x00\x00WAVEfmt ".as_slice(),
            b"RIFF1234".as_slice(),
            &[0xFF, 0xD8],
        ] {
            assert!(
                validate_space_avatar_bytes(bad).is_err(),
                "expected non-PNG/JPEG/WebP/GIF payload to be rejected"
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

    #[test]
    fn format_user_facing_error_translates_matrix_and_network_errors() {
        assert_eq!(
            format_user_facing_error("   "),
            "An unexpected error occurred."
        );
        assert_eq!(
            format_user_facing_error(
                "Matrix protocol error: the server returned an error: [403 / M_FORBIDDEN] User @alice:hs not in room !r:hs"
            ),
            "Cannot send message: you are not a member of this room."
        );
        assert_eq!(
            format_user_facing_error("M_FORBIDDEN: You do not have permission to ban users"),
            "Permission denied by homeserver."
        );
        assert_eq!(
            format_user_facing_error("429 M_LIMIT_EXCEEDED: Too Many Requests"),
            "Rate limited by homeserver — please wait a moment and try again."
        );
        assert_eq!(
            format_user_facing_error("404 M_NOT_FOUND: Unknown room"),
            "Room or user could not be found on the homeserver."
        );
        assert_eq!(
            format_user_facing_error("401 M_UNKNOWN_TOKEN: Invalid access token passed."),
            "Session expired — please sign in again."
        );
        assert_eq!(
            format_user_facing_error("reqwest error sending request for url: dns error"),
            "Network error communicating with homeserver."
        );
        assert_eq!(
            format_user_facing_error("request timed out after 30s"),
            "Network error communicating with homeserver."
        );
        assert!(format_user_facing_error(
            "Session restore failed: store error: store passphrase unlock failed: decryption error"
        )
        .contains("Incorrect local store passphrase"));
        assert!(format_user_facing_error(
            "Session restore failed: store error: file is not a database"
        )
        .contains("Incorrect local store passphrase"));
        assert!(format_user_facing_error(
            "CryptoStoreError::MismatchedAccount: account in the store doesn't match"
        )
        .contains("different account or device"));
        assert_eq!(
            format_user_facing_error(
                "Matrix protocol error: the server returned an error: Room alias already taken"
            ),
            "Room alias already taken"
        );
        let giant = format!("Matrix protocol error: {}", "x".repeat(300));
        let capped = format_user_facing_error(&giant);
        assert_eq!(capped.chars().count(), 240);
        assert!(capped.ends_with("..."));
    }

    #[test]
    fn format_user_facing_error_explains_cross_signing_master_mismatch_and_secret_storage_errors() {
        let master_mismatch = format_user_facing_error(
            "encryption recovery failed: Error while importing m.cross_signing.master: The public key of the imported private key doesn't match the publickey that was uploaded to the server",
        );
        assert!(master_mismatch.contains("cross-signing master key"));
        assert!(master_mismatch.contains("recovery key"));
        assert!(master_mismatch.contains("Verify with Another Device (Emoji)"));
        assert!(!master_mismatch.contains("m.cross_signing.master"));
        assert!(!master_mismatch.contains("publickey"));

        let master_mac = format_user_facing_error(
            "encryption recovery failed: Error while importing m.cross_signing.master: Could not decrypt the secret using the secret storage key, invalid MAC.",
        );
        assert!(master_mac.contains("cross-signing master key"));
        assert!(master_mac.contains("Verify with Another Device (Emoji)"));

        let secret_mac = format_user_facing_error(
            "encryption recovery failed: The MAC check for the secret storage key failed",
        );
        assert!(secret_mac.contains("could not decrypt your account's secret storage"));
        assert!(secret_mac.contains("Verify with Another Device (Emoji)"));

        let missing_info = format_user_facing_error(
            "encryption recovery failed: The info about the secret key could not have been found in the account data of the user",
        );
        assert!(missing_info.contains("No 4S recovery key is configured"));

        let backup_mismatch = format_user_facing_error(
            "encryption recovery failed: The backup decryption key does not match the latest backup version",
        );
        assert!(backup_mismatch.contains("latest server key backup"));
        assert!(backup_mismatch.contains("Verify with Another Device (Emoji)"));
    }

    #[test]
    fn parse_matrix_join_target_accepts_raw_matrix_to_and_matrix_uris() {
        assert_eq!(
            parse_matrix_join_target("  !abc123:example.org  ").unwrap(),
            ParsedMatrixJoinTarget {
                room_id_or_alias: "!abc123:example.org".to_owned(),
                via_servers: Vec::new(),
            }
        );
        assert_eq!(
            parse_matrix_join_target("#my-space:example.org").unwrap(),
            ParsedMatrixJoinTarget {
                room_id_or_alias: "#my-space:example.org".to_owned(),
                via_servers: Vec::new(),
            }
        );
        assert_eq!(
            parse_matrix_join_target("<https://matrix.to/#/#space:matrix.org>").unwrap(),
            ParsedMatrixJoinTarget {
                room_id_or_alias: "#space:matrix.org".to_owned(),
                via_servers: Vec::new(),
            }
        );
        assert_eq!(
            parse_matrix_join_target(
                "https://matrix.to/#/%23space%3Amatrix.org?via=matrix.org&via=element.io&via=matrix.org"
            )
            .unwrap(),
            ParsedMatrixJoinTarget {
                room_id_or_alias: "#space:matrix.org".to_owned(),
                via_servers: vec!["matrix.org".to_owned(), "element.io".to_owned()],
            }
        );
        assert_eq!(
            parse_matrix_join_target(
                "https://matrix.to/#/!abc:example.org/$event123?via=example.org"
            )
            .unwrap(),
            ParsedMatrixJoinTarget {
                room_id_or_alias: "!abc:example.org".to_owned(),
                via_servers: vec!["example.org".to_owned()],
            }
        );
        assert_eq!(
            parse_matrix_join_target("matrix:r/space:matrix.org?via=matrix.org").unwrap(),
            ParsedMatrixJoinTarget {
                room_id_or_alias: "#space:matrix.org".to_owned(),
                via_servers: vec!["matrix.org".to_owned()],
            }
        );
        assert_eq!(
            parse_matrix_join_target("matrix:roomid/abc:matrix.org?via=a.org&via=b.org").unwrap(),
            ParsedMatrixJoinTarget {
                room_id_or_alias: "!abc:matrix.org".to_owned(),
                via_servers: vec!["a.org".to_owned(), "b.org".to_owned()],
            }
        );
    }

    #[test]
    fn parse_matrix_join_target_rejects_empty_user_links_and_malformed_inputs() {
        for empty in ["", "   ", "<   >"] {
            assert_eq!(
                parse_matrix_join_target(empty).unwrap_err(),
                "Enter a Space link, #alias:server, or !id:server."
            );
        }
        for user_link in [
            "@user:matrix.org",
            "https://matrix.to/#/@user:matrix.org",
            "https://matrix.to/#/%40user%3Amatrix.org",
            "matrix:u/user:matrix.org",
        ] {
            assert_eq!(
                parse_matrix_join_target(user_link).unwrap_err(),
                "That looks like a user link — use New DM to message a user.",
                "expected user link error for {user_link}"
            );
        }
        for bad in [
            "not-a-room",
            "#missing-server",
            "!missing-server:",
            "https://matrix.to/",
            "https://matrix.to/#/not-a-room",
            "https://matrix.to/#/%ZZ",
            "matrix:unknown/foo:matrix.org",
            "matrix:r/",
        ] {
            assert_eq!(
                parse_matrix_join_target(bad).unwrap_err(),
                "Invalid Space or room target — use a matrix.to link, #alias:server, or !id:server.",
                "expected invalid target error for {bad}"
            );
        }
    }

    fn make_member(
        user_id: &str,
        display_name: &str,
        membership: RoomMemberMembership,
        power_level: i64,
    ) -> RoomMemberItem {
        RoomMemberItem {
            user_id: user_id.to_owned(),
            display_name: display_name.to_owned(),
            avatar_url: None,
            membership,
            power_level,
            role: classify_member_role(power_level),
        }
    }

    #[test]
    fn classify_member_role_boundaries() {
        assert_eq!(classify_member_role(i64::MAX), RoomMemberRole::Admin);
        assert_eq!(classify_member_role(150), RoomMemberRole::Admin);
        assert_eq!(classify_member_role(100), RoomMemberRole::Admin);
        assert_eq!(classify_member_role(99), RoomMemberRole::Moderator);
        assert_eq!(classify_member_role(50), RoomMemberRole::Moderator);
        assert_eq!(classify_member_role(49), RoomMemberRole::Member);
        assert_eq!(classify_member_role(0), RoomMemberRole::Member);
        assert_eq!(classify_member_role(-10), RoomMemberRole::Member);
    }

    #[test]
    fn room_members_snapshot_permission_helpers_enforce_thresholds_and_self_guard() {
        let local = "@mod:hs";
        let self_member = make_member(local, "Mod", RoomMemberMembership::Joined, 50);
        let peer_mod = make_member("@mod2:hs", "Mod 2", RoomMemberMembership::Joined, 50);
        let admin = make_member("@admin:hs", "Admin", RoomMemberMembership::Joined, 100);
        let regular = make_member("@alice:hs", "Alice", RoomMemberMembership::Joined, 0);

        let snap = RoomMembersSnapshot {
            members: vec![
                self_member.clone(),
                peer_mod.clone(),
                admin.clone(),
                regular.clone(),
            ],
            local_power_level: 50,
            invite_level: 50,
            kick_level: 50,
            ban_level: 60,
            ..RoomMembersSnapshot::default()
        };

        assert!(snap.can_invite());
        // Cannot kick self even when local_power_level >= kick_level
        assert!(!snap.can_kick(Some(local), &self_member));
        // Cannot kick equal or higher power level
        assert!(!snap.can_kick(Some(local), &peer_mod));
        assert!(!snap.can_kick(Some(local), &admin));
        // Can kick strictly lower power level
        assert!(snap.can_kick(Some(local), &regular));
        // Cannot ban when local_power_level < ban_level
        assert!(!snap.can_ban(Some(local), &regular));
        assert!(!snap.can_ban(Some(local), &self_member));

        let low_invite_snap = RoomMembersSnapshot {
            local_power_level: 10,
            invite_level: 50,
            kick_level: 50,
            ban_level: 50,
            members: vec![regular.clone()],
            ..RoomMembersSnapshot::default()
        };
        assert!(!low_invite_snap.can_invite());
        assert!(!low_invite_snap.can_kick(Some(local), &regular));
        assert!(!low_invite_snap.can_ban(Some(local), &regular));

        let admin_snap = RoomMembersSnapshot {
            local_power_level: 100,
            invite_level: 0,
            kick_level: 50,
            ban_level: 50,
            members: vec![peer_mod.clone(), admin.clone(), regular.clone()],
            ..RoomMembersSnapshot::default()
        };
        assert!(admin_snap.can_invite());
        assert!(admin_snap.can_kick(Some("@admin:hs"), &peer_mod));
        assert!(admin_snap.can_ban(Some("@admin:hs"), &peer_mod));
        assert!(admin_snap.can_ban(Some("@admin:hs"), &regular));
        assert!(!admin_snap.can_ban(Some("@admin:hs"), &admin));
    }

    #[test]
    fn sort_room_members_orders_deterministically() {
        let mut members = vec![
            make_member("@inv_admin:hs", "Zed", RoomMemberMembership::Invited, 100),
            make_member("@mem_b:hs", "bob", RoomMemberMembership::Joined, 0),
            make_member("@mem_a2:hs", "Alice", RoomMemberMembership::Joined, 0),
            make_member("@mem_a1:hs", "alice", RoomMemberMembership::Joined, 0),
            make_member("@mod_low:hs", "Charlie", RoomMemberMembership::Joined, 50),
            make_member("@mod_high:hs", "Dave", RoomMemberMembership::Joined, 75),
            make_member("@admin_b:hs", "Beta", RoomMemberMembership::Joined, 100),
            make_member("@admin_a:hs", "Alpha", RoomMemberMembership::Joined, 120),
            make_member("@inv_mem:hs", "Amy", RoomMemberMembership::Invited, 0),
        ];

        sort_room_members(&mut members);

        let ids: Vec<&str> = members.iter().map(|m| m.user_id.as_str()).collect();
        assert_eq!(
            ids,
            vec![
                "@admin_a:hs",
                "@admin_b:hs",
                "@mod_high:hs",
                "@mod_low:hs",
                "@mem_a1:hs",
                "@mem_a2:hs",
                "@mem_b:hs",
                "@inv_admin:hs",
                "@inv_mem:hs",
            ]
        );
    }

    #[test]
    fn validate_room_alias_and_room_id_enforce_matrix_format() {
        assert_eq!(
            validate_room_alias("  #general:matrix.org  ").unwrap(),
            "#general:matrix.org"
        );
        assert_eq!(
            validate_room_alias("#voice-1:hs.example.com:8448").unwrap(),
            "#voice-1:hs.example.com:8448"
        );
        assert!(validate_room_alias("").is_err());
        assert!(validate_room_alias("general:matrix.org").is_err());
        assert!(validate_room_alias("#:matrix.org").is_err());
        assert!(validate_room_alias("#general").is_err());
        assert!(validate_room_alias("#bad alias:matrix.org").is_err());
        assert!(validate_room_alias("#general:bad server").is_err());
        let overlong = format!("#{}:matrix.org", "a".repeat(250));
        assert!(validate_room_alias(&overlong).is_err());

        assert_eq!(
            validate_room_id("  !space123:matrix.org ").unwrap(),
            "!space123:matrix.org"
        );
        assert!(validate_room_id("#alias:matrix.org").is_err());
        assert!(validate_room_id("!space123").is_err());
        assert!(validate_room_id("!:matrix.org").is_err());
    }

    #[test]
    fn compute_room_settings_permissions_uses_state_default_and_overrides() {
        let mut overrides = BTreeMap::new();
        overrides.insert("m.room.topic".to_owned(), 10);
        overrides.insert("m.room.encryption".to_owned(), 100);

        let mod_perms = compute_room_settings_permissions(50, 50, &overrides);
        assert!(mod_perms.can_edit_name);
        assert!(mod_perms.can_edit_topic);
        assert!(mod_perms.can_edit_avatar);
        assert!(mod_perms.can_edit_join_rules);
        assert!(mod_perms.can_edit_aliases);
        assert!(!mod_perms.can_enable_encryption);

        let member_perms = compute_room_settings_permissions(20, 50, &overrides);
        assert!(!member_perms.can_edit_name);
        assert!(member_perms.can_edit_topic);
        assert!(!member_perms.can_edit_avatar);
        assert!(!member_perms.can_edit_join_rules);
        assert!(!member_perms.can_edit_aliases);
        assert!(!member_perms.can_enable_encryption);

        let admin_perms = compute_room_settings_permissions(100, 50, &overrides);
        assert!(admin_perms.can_enable_encryption);
    }

    #[test]
    fn room_settings_snapshot_serde_roundtrip() {
        let snapshot = RoomSettingsSnapshot {
            room_id: "!room:matrix.org".to_owned(),
            name: "General".to_owned(),
            topic: "Topic".to_owned(),
            avatar_url: Some("mxc://matrix.org/abc".to_owned()),
            join_rule: RoomJoinRuleMode::Restricted {
                allow_space_id: "!space:matrix.org".to_owned(),
            },
            canonical_alias: Some("#general:matrix.org".to_owned()),
            alt_aliases: vec!["#alt:matrix.org".to_owned()],
            is_encrypted: true,
            history_visibility: RoomHistoryVisibility::Invited,
            guest_access: false,
            server_acl: Some(RoomServerAcl {
                allow: vec!["*".to_owned()],
                deny: vec!["bad.example".to_owned()],
                allow_ip_literals: false,
            }),
            room_version: Some("11".to_owned()),
            supports_knock: true,
            supports_knock_restricted: true,
            permissions: RoomSettingsPermissions {
                can_edit_name: true,
                can_edit_topic: true,
                can_edit_avatar: false,
                can_edit_join_rules: true,
                can_edit_aliases: false,
                can_enable_encryption: true,
                can_edit_power_levels: true,
                can_edit_history_visibility: true,
                can_edit_guest_access: true,
                can_edit_server_acl: true,
            },
            local_power_level: 100,
            power_levels: RoomPowerLevelsPolicy::default(),
        };
        let json = serde_json::to_string(&snapshot).unwrap();
        let decoded: RoomSettingsSnapshot = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded, snapshot);
    }

    #[test]
    fn space_settings_snapshot_serde_and_permissions() {
        let mut overrides = BTreeMap::new();
        assert_eq!(
            compute_space_settings_permissions(50, 50, &overrides),
            (true, true)
        );
        assert_eq!(
            compute_space_settings_permissions(0, 50, &overrides),
            (false, false)
        );
        overrides.insert("m.space.child".to_owned(), 75);
        assert_eq!(
            compute_space_settings_permissions(50, 50, &overrides),
            (true, false)
        );
        overrides.insert("m.room.name".to_owned(), 100);
        overrides.insert("m.room.topic".to_owned(), 100);
        overrides.insert("m.room.avatar".to_owned(), 50);
        assert_eq!(
            compute_space_settings_permissions(50, 50, &overrides),
            (true, false)
        );

        let snapshot = SpaceSettingsSnapshot {
            space_id: "!space:matrix.org".to_owned(),
            name: "Ops".to_owned(),
            topic: "Infra".to_owned(),
            avatar_url: Some("mxc://matrix.org/space".to_owned()),
            can_edit_profile: true,
            can_manage_children: true,
            can_edit_power_levels: true,
            local_power_level: 100,
            power_levels: RoomPowerLevelsPolicy::default(),
            join_rule: RoomJoinRuleMode::Invite,
            can_edit_join_rules: true,
            history_visibility: RoomHistoryVisibility::Shared,
            can_edit_history_visibility: true,
            guest_access: false,
            can_edit_guest_access: true,
            server_acl: None,
            can_edit_server_acl: true,
            room_version: Some("11".to_owned()),
            supports_knock: true,
            supports_knock_restricted: true,
            children: vec![SpaceChildInfo {
                room_id: "!general:matrix.org".to_owned(),
                name: "general".to_owned(),
                is_voice: false,
                order: Some("O".to_owned()),
                suggested: true,
                via: vec!["matrix.org".to_owned()],
            }],
            busy: false,
            last_error: None,
        };
        let json = serde_json::to_string(&snapshot).unwrap();
        let decoded: SpaceSettingsSnapshot = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded, snapshot);
    }

    #[test]
    fn format_typing_summary_handles_zero_one_two_and_many_users() {
        let user = |id: &str, name: &str| TypingUser {
            user_id: id.to_owned(),
            display_name: name.to_owned(),
        };

        assert_eq!(format_typing_summary(&[]), None);
        assert_eq!(
            format_typing_summary(&[user("@alice:hs", "Alice")]),
            Some("Alice is typing...".to_owned())
        );
        assert_eq!(
            format_typing_summary(&[user("@alice:hs", "  ")]),
            Some("alice is typing...".to_owned())
        );
        assert_eq!(
            format_typing_summary(&[user("@alice:hs", "Alice"), user("@bob:hs", "Bob")]),
            Some("Alice and Bob are typing...".to_owned())
        );
        assert_eq!(
            format_typing_summary(&[
                user("@alice:hs", "Alice"),
                user("@bob:hs", "Bob"),
                user("@carol:hs", "Carol"),
            ]),
            Some("Alice, Bob, and 1 other are typing...".to_owned())
        );
        assert_eq!(
            format_typing_summary(&[
                user("@alice:hs", "Alice"),
                user("@bob:hs", "Bob"),
                user("@carol:hs", "Carol"),
                user("@dave:hs", "Dave"),
            ]),
            Some("Alice, Bob, and 2 others are typing...".to_owned())
        );
    }

    #[test]
    fn extract_mentioned_user_ids_parses_dedups_and_rejects_emails() {
        let body = "Hey @alice:matrix.org, cc (@bob:localhost:8008)! Also @alice:matrix.org. \
                    Ignore foo@bar:8080 and not_a_user@example.org:443 and [@carol:hs]. \
                    IPv6 [@v6:[::1]:8448] works.";
        assert_eq!(
            extract_mentioned_user_ids(body),
            vec![
                "@alice:matrix.org".to_owned(),
                "@bob:localhost:8008".to_owned(),
                "@carol:hs".to_owned(),
                "@v6:[::1]:8448".to_owned(),
            ]
        );

        let many = (0..80)
            .map(|i| format!("@u{i}:hs"))
            .collect::<Vec<_>>()
            .join(" ");
        assert_eq!(extract_mentioned_user_ids(&many).len(), 64);
    }

    #[test]
    fn message_mentions_user_matches_mxid_localpart_and_display_name() {
        assert!(message_mentions_user(
            "ping @alice:matrix.org!",
            "@alice:matrix.org",
            Some("Alice Smith")
        ));
        assert!(message_mentions_user(
            "hey @ALICE, check this",
            "@alice:matrix.org",
            Some("Alice Smith")
        ));
        assert!(message_mentions_user(
            "cc @alice smith?",
            "@alice:matrix.org",
            Some("Alice Smith")
        ));
        assert!(!message_mentions_user(
            "email foo@alice:matrix.org or @alicia",
            "@alice:matrix.org",
            Some("Alice Smith")
        ));
        assert!(!message_mentions_user(
            "hello @",
            "@alice:matrix.org",
            Some("")
        ));
    }

    #[test]
    fn body_contains_room_mention_and_power_level_gating() {
        assert!(body_contains_room_mention("@room deploy starting"));
        assert!(body_contains_room_mention("Attention (@ROOM)!"));
        assert!(!body_contains_room_mention("email user@room.com"));
        assert!(!body_contains_room_mention("my @roommate is here"));
        assert!(!body_contains_room_mention("ping @room:matrix.org"));

        let regular = RoomMembersSnapshot {
            local_power_level: 0,
            notifications_room: 50,
            members: vec![
                RoomMemberItem {
                    user_id: "@mod:hs".to_owned(),
                    display_name: "Mod".to_owned(),
                    avatar_url: None,
                    membership: RoomMemberMembership::Joined,
                    power_level: 50,
                    role: RoomMemberRole::Moderator,
                },
                RoomMemberItem {
                    user_id: "@user:hs".to_owned(),
                    display_name: "User".to_owned(),
                    avatar_url: None,
                    membership: RoomMemberMembership::Joined,
                    power_level: 0,
                    role: RoomMemberRole::Member,
                },
            ],
            ..RoomMembersSnapshot::default()
        };
        assert!(!regular.can_notify_room());
        assert!(regular.can_user_notify_room("@mod:hs"));
        assert!(!regular.can_user_notify_room("@user:hs"));

        let moderator = RoomMembersSnapshot {
            local_power_level: 50,
            notifications_room: 50,
            ..RoomMembersSnapshot::default()
        };
        assert!(moderator.can_notify_room());

        let creator = RoomMembersSnapshot {
            local_power_level: PRIVILEGED_CREATOR_POWER_LEVEL,
            notifications_room: 100,
            ..RoomMembersSnapshot::default()
        };
        assert!(creator.can_notify_room());
    }

    fn make_timeline_item(
        event_id: &str,
        sender: &str,
        sender_display_name: Option<&str>,
        timestamp_ms: u64,
        payload: TimelinePayload,
        delivery: DeliveryState,
    ) -> TimelineEventItem {
        TimelineEventItem {
            event_id: event_id.to_owned(),
            room_id: "!r:hs".to_owned(),
            sender: sender.to_owned(),
            sender_display_name: sender_display_name.map(str::to_owned),
            timestamp_ms,
            formatted_time: "12:00:00".to_owned(),
            payload,
            in_reply_to: None,
            thread_root_id: None,
            thread_summary: None,
            reactions: Vec::new(),
            is_encrypted: false,
            delivery,
            is_edited: false,
            latest_edit_ts_ms: None,
        }
    }

    #[test]
    fn search_timeline_messages_filters_orders_and_caps_matches() {
        let messages = vec![
            make_timeline_item(
                "$e1",
                "@alice:hs",
                Some("Alice Smith"),
                100,
                TimelinePayload::Text {
                    body: "Deploying Rust service today".to_owned(),
                    inline_emotes: BTreeMap::new(),
                },
                DeliveryState::Sent,
            ),
            make_timeline_item(
                "$e2",
                "@bob:hs",
                Some("Bob"),
                200,
                TimelinePayload::Text {
                    body: "Rust service deployed".to_owned(),
                    inline_emotes: BTreeMap::new(),
                },
                DeliveryState::Sent,
            ),
            make_timeline_item(
                "$e3",
                "@alice:hs",
                Some("Alice Smith"),
                300,
                TimelinePayload::Redacted,
                DeliveryState::Sent,
            ),
            make_timeline_item(
                "txn-1",
                "@alice:hs",
                Some("Alice Smith"),
                400,
                TimelinePayload::Text {
                    body: "Rust optimistic unsent".to_owned(),
                    inline_emotes: BTreeMap::new(),
                },
                DeliveryState::Sending {
                    client_txn_id: "txn-1".to_owned(),
                },
            ),
            make_timeline_item(
                "",
                "@alice:hs",
                Some("Alice Smith"),
                500,
                TimelinePayload::Text {
                    body: "Rust empty id".to_owned(),
                    inline_emotes: BTreeMap::new(),
                },
                DeliveryState::Sent,
            ),
        ];

        assert!(search_timeline_messages("!r:hs", &messages, "   ", 10).is_empty());

        let hits = search_timeline_messages("!r:hs", &messages, "  RUST  service ", 10);
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0].event_id, "$e2");
        assert_eq!(hits[0].source, RoomSearchSource::Local);
        assert_eq!(hits[1].event_id, "$e1");

        // Multi-token across sender display name + body
        let sender_hits = search_timeline_messages("!r:hs", &messages, "alice deploying", 10);
        assert_eq!(sender_hits.len(), 1);
        assert_eq!(sender_hits[0].event_id, "$e1");
        assert_eq!(sender_hits[0].sender_display_name, "Alice Smith");

        // Limit respected
        let capped = search_timeline_messages("!r:hs", &messages, "rust", 1);
        assert_eq!(capped.len(), 1);
        assert_eq!(capped[0].event_id, "$e2");
    }

    #[test]
    fn merge_room_search_results_deduplicates_preferring_local_and_sorts() {
        let local = vec![RoomSearchResult {
            room_id: "!r:hs".to_owned(),
            event_id: "$e2".to_owned(),
            sender_id: "@bob:hs".to_owned(),
            sender_display_name: "Bob".to_owned(),
            body: "local copy".to_owned(),
            timestamp_ms: 200,
            source: RoomSearchSource::Local,
        }];
        let server = vec![
            RoomSearchResult {
                room_id: "!r:hs".to_owned(),
                event_id: "$e2".to_owned(),
                sender_id: "@bob:hs".to_owned(),
                sender_display_name: "Bob".to_owned(),
                body: "server copy".to_owned(),
                timestamp_ms: 200,
                source: RoomSearchSource::Server,
            },
            RoomSearchResult {
                room_id: "!r:hs".to_owned(),
                event_id: "$e3".to_owned(),
                sender_id: "@carol:hs".to_owned(),
                sender_display_name: "Carol".to_owned(),
                body: "older or newer server".to_owned(),
                timestamp_ms: 300,
                source: RoomSearchSource::Server,
            },
            RoomSearchResult {
                room_id: "!r:hs".to_owned(),
                event_id: "$e1".to_owned(),
                sender_id: "@alice:hs".to_owned(),
                sender_display_name: "Alice".to_owned(),
                body: "oldest server".to_owned(),
                timestamp_ms: 100,
                source: RoomSearchSource::Server,
            },
        ];

        let merged = merge_room_search_results(local, server, 2);
        assert_eq!(merged.len(), 2);
        assert_eq!(merged[0].event_id, "$e3");
        assert_eq!(merged[0].source, RoomSearchSource::Server);
        assert_eq!(merged[1].event_id, "$e2");
        assert_eq!(merged[1].source, RoomSearchSource::Local);
        assert_eq!(merged[1].body, "local copy");
    }

    #[test]
    fn pin_helpers_check_power_level_and_membership() {
        assert!(!can_user_pin_events(0, 50));
        assert!(can_user_pin_events(50, 50));
        assert!(can_user_pin_events(100, 50));

        let snap = RoomPinnedSnapshot {
            pinned_event_ids: vec!["$e1".to_owned(), "$e2".to_owned()],
            items: Vec::new(),
            can_pin: true,
        };
        assert!(snap.is_pinned("$e1"));
        assert!(!snap.is_pinned("$e999"));
    }

    #[test]
    fn diff_pinned_events_detects_adds_removes_and_noops() {
        // Added pins only.
        let added = diff_pinned_events(&["$e1".to_owned()], &["$e1".to_owned(), "$e2".to_owned()]);
        assert_eq!(added.added, vec!["$e2".to_owned()]);
        assert!(added.removed.is_empty());

        // Removed pins only.
        let removed =
            diff_pinned_events(&["$e1".to_owned(), "$e2".to_owned()], &["$e2".to_owned()]);
        assert!(removed.added.is_empty());
        assert_eq!(removed.removed, vec!["$e1".to_owned()]);

        // Reordered same set is a no-op.
        let noop = diff_pinned_events(
            &["$e1".to_owned(), "$e2".to_owned(), "$e2".to_owned()],
            &["$e2".to_owned(), "$e1".to_owned()],
        );
        assert!(noop.added.is_empty());
        assert!(noop.removed.is_empty());
    }

    #[test]
    fn format_pin_permission_error_explains_power_levels() {
        let msg = format_pin_permission_error(
            true,
            "M_FORBIDDEN: You don't have permission to post that event",
        );
        assert!(msg.contains("m.room.power_levels"));
        assert!(msg.contains("m.room.pinned_events"));

        let unpin_msg = format_pin_permission_error(false, "403 Forbidden: power level too low");
        assert!(unpin_msg.contains("Cannot unpin message"));

        assert_eq!(
            format_pin_permission_error(true, "network timeout"),
            "network timeout"
        );
    }

    #[test]
    fn sort_account_devices_orders_current_then_recent_then_id() {
        let mut devices = vec![
            AccountDeviceItem {
                device_id: "DEV_NONE_B".to_owned(),
                display_name: None,
                last_seen_ip: None,
                last_seen_ts_ms: None,
                is_current: false,
                is_verified: false,
            },
            AccountDeviceItem {
                device_id: "DEV_OLD".to_owned(),
                display_name: Some("Laptop".to_owned()),
                last_seen_ip: Some("10.0.0.2".to_owned()),
                last_seen_ts_ms: Some(1_000),
                is_current: false,
                is_verified: true,
            },
            AccountDeviceItem {
                device_id: "DEV_CURRENT".to_owned(),
                display_name: Some("Desktop".to_owned()),
                last_seen_ip: Some("10.0.0.1".to_owned()),
                last_seen_ts_ms: None,
                is_current: true,
                is_verified: true,
            },
            AccountDeviceItem {
                device_id: "DEV_NEW".to_owned(),
                display_name: Some("Phone".to_owned()),
                last_seen_ip: Some("10.0.0.3".to_owned()),
                last_seen_ts_ms: Some(5_000),
                is_current: false,
                is_verified: false,
            },
            AccountDeviceItem {
                device_id: "DEV_NONE_A".to_owned(),
                display_name: None,
                last_seen_ip: None,
                last_seen_ts_ms: None,
                is_current: false,
                is_verified: false,
            },
        ];

        sort_account_devices(&mut devices);

        let ordered_ids: Vec<&str> = devices.iter().map(|d| d.device_id.as_str()).collect();
        assert_eq!(
            ordered_ids,
            vec![
                "DEV_CURRENT",
                "DEV_NEW",
                "DEV_OLD",
                "DEV_NONE_A",
                "DEV_NONE_B",
            ]
        );
    }

    #[test]
    fn should_emit_desktop_notification_enforces_mode_and_mentions() {
        assert!(should_emit_desktop_notification(
            RoomNotificationMode::All,
            "hello everyone",
            "@alice:hs",
            Some("Alice"),
        ));
        assert!(!should_emit_desktop_notification(
            RoomNotificationMode::Muted,
            "hey @alice:hs!",
            "@alice:hs",
            Some("Alice"),
        ));
        assert!(should_emit_desktop_notification(
            RoomNotificationMode::MentionsOnly,
            "ping @Alice check this",
            "@alice:hs",
            Some("Alice"),
        ));
        assert!(should_emit_desktop_notification(
            RoomNotificationMode::MentionsOnly,
            "ping @alice:hs check this",
            "@alice:hs",
            Some("Alice"),
        ));
        assert!(!should_emit_desktop_notification(
            RoomNotificationMode::MentionsOnly,
            "general chatter without mention",
            "@alice:hs",
            Some("Alice"),
        ));
    }

    #[test]
    fn power_level_permission_matrix_enforces_roles_self_demotion_and_room_v12_creators() {
        let creator = RoomMemberItem {
            user_id: "@creator:hs".to_owned(),
            display_name: "Creator".to_owned(),
            avatar_url: None,
            membership: RoomMemberMembership::Joined,
            power_level: PRIVILEGED_CREATOR_POWER_LEVEL,
            role: classify_member_role(PRIVILEGED_CREATOR_POWER_LEVEL),
        };
        let admin = RoomMemberItem {
            user_id: "@admin:hs".to_owned(),
            display_name: "Admin".to_owned(),
            avatar_url: None,
            membership: RoomMemberMembership::Joined,
            power_level: 100,
            role: classify_member_role(100),
        };
        let peer_admin = RoomMemberItem {
            user_id: "@admin2:hs".to_owned(),
            display_name: "Admin 2".to_owned(),
            avatar_url: None,
            membership: RoomMemberMembership::Joined,
            power_level: 100,
            role: classify_member_role(100),
        };
        let mod_user = RoomMemberItem {
            user_id: "@mod:hs".to_owned(),
            display_name: "Mod".to_owned(),
            avatar_url: None,
            membership: RoomMemberMembership::Joined,
            power_level: 50,
            role: classify_member_role(50),
        };
        let member = RoomMemberItem {
            user_id: "@bob:hs".to_owned(),
            display_name: "Bob".to_owned(),
            avatar_url: None,
            membership: RoomMemberMembership::Joined,
            power_level: 0,
            role: classify_member_role(0),
        };
        let banned_bob = BannedMemberItem {
            user_id: "@banned:hs".to_owned(),
            display_name: "Banned".to_owned(),
            avatar_url: None,
            reason: Some("spam".to_owned()),
            power_level: 0,
        };
        let banned_creator = BannedMemberItem {
            user_id: "@creator:hs".to_owned(),
            display_name: "Creator".to_owned(),
            avatar_url: None,
            reason: None,
            power_level: PRIVILEGED_CREATOR_POWER_LEVEL,
        };

        // 1. Standard PL 100 Admin perspective
        let admin_snap = RoomMembersSnapshot {
            members: vec![
                creator.clone(),
                admin.clone(),
                peer_admin.clone(),
                mod_user.clone(),
                member.clone(),
            ],
            banned_members: vec![banned_bob.clone(), banned_creator.clone()],
            knocked_members: Vec::new(),
            local_power_level: 100,
            invite_level: 0,
            kick_level: 50,
            ban_level: 60,
            redact_level: 50,
            events_default: 0,
            state_default: 50,
            users_default: 0,
            power_levels_event_level: 100,
            space_child_event_level: 50,
            notifications_room: 50,
            ..Default::default()
        };

        assert!(!admin_snap.is_local_privileged_creator());
        assert_eq!(admin_snap.unban_level(), 60);
        assert!(admin_snap.can_manage_space_children());
        assert!(admin_snap.can_edit_power_levels());
        // Cannot touch Room v12 privileged creator in any way
        assert!(!admin_snap.can_kick(Some("@admin:hs"), &creator));
        assert!(!admin_snap.can_ban(Some("@admin:hs"), &creator));
        assert!(!admin_snap.can_unban(Some("@admin:hs"), &banned_creator));
        assert!(!admin_snap.can_change_power_level(Some("@admin:hs"), &creator));
        assert!(admin_snap
            .can_set_power_level(Some("@admin:hs"), &creator, 0)
            .is_err());
        // Cannot modify equal-PL peer admin
        assert!(!admin_snap.can_change_power_level(Some("@admin:hs"), &peer_admin));
        assert!(admin_snap
            .can_set_power_level(Some("@admin:hs"), &peer_admin, 50)
            .is_err());
        // Can promote/demote lower-PL members up to own PL (100), not above
        assert!(admin_snap.can_change_power_level(Some("@admin:hs"), &member));
        assert!(admin_snap
            .can_set_power_level(Some("@admin:hs"), &member, 50)
            .is_ok());
        assert!(admin_snap
            .can_set_power_level(Some("@admin:hs"), &member, 100)
            .is_ok());
        assert!(admin_snap
            .can_set_power_level(Some("@admin:hs"), &member, 101)
            .is_err());
        // Self-demotion allowed (and detected), self-promotion rejected
        assert!(admin_snap.can_change_power_level(Some("@admin:hs"), &admin));
        assert!(admin_snap.is_self_demotion(Some("@admin:hs"), &admin, 50));
        assert!(!admin_snap.is_self_demotion(Some("@admin:hs"), &admin, 100));
        assert!(admin_snap
            .can_set_power_level(Some("@admin:hs"), &admin, 50)
            .is_ok());
        assert!(admin_snap
            .can_set_power_level(Some("@admin:hs"), &admin, 150)
            .is_err());
        // Unban checks max(ban, kick)
        assert!(admin_snap.can_unban(Some("@admin:hs"), &banned_bob));

        // 2. Room v12 Privileged Creator perspective
        let creator_snap = RoomMembersSnapshot {
            local_power_level: PRIVILEGED_CREATOR_POWER_LEVEL,
            ..admin_snap.clone()
        };
        assert!(creator_snap.is_local_privileged_creator());
        // Creator can promote/demote even PL 100 admins
        assert!(creator_snap.can_change_power_level(Some("@creator:hs"), &admin));
        assert!(creator_snap
            .can_set_power_level(Some("@creator:hs"), &admin, 50)
            .is_ok());
        // Creator cannot demote themselves (immutable Room v12 creator)
        assert!(!creator_snap.can_change_power_level(Some("@creator:hs"), &creator));
        assert!(!creator_snap.is_self_demotion(Some("@creator:hs"), &creator, 0));
        assert!(creator_snap
            .can_set_power_level(Some("@creator:hs"), &creator, 0)
            .is_err());

        // 3. Moderator perspective (PL 50, power_levels_event_level = 100, ban = 60, kick = 50)
        let mod_snap = RoomMembersSnapshot {
            local_power_level: 50,
            ..admin_snap
        };
        assert!(!mod_snap.can_edit_power_levels());
        assert!(!mod_snap.can_change_power_level(Some("@mod:hs"), &member));
        assert!(mod_snap.can_kick(Some("@mod:hs"), &member));
        assert!(!mod_snap.can_ban(Some("@mod:hs"), &member));
        assert!(!mod_snap.can_unban(Some("@mod:hs"), &banned_bob));

        // Custom PL parsing & safe integer bounds
        assert_eq!(parse_custom_power_level(" 75 "), Ok(75));
        assert_eq!(parse_custom_power_level("-5"), Ok(-5));
        assert!(parse_custom_power_level("").is_err());
        assert!(parse_custom_power_level("abc").is_err());
        assert!(validate_assignable_power_level(PRIVILEGED_CREATOR_POWER_LEVEL).is_err());
        assert!(validate_assignable_power_level(MAX_SAFE_POWER_LEVEL + 1).is_err());
        assert!(validate_assignable_power_level(MAX_SAFE_POWER_LEVEL).is_ok());
    }

    #[test]
    fn power_levels_policy_read_modify_write_preserves_unknown_events_syncs_calls_and_enforces_pl()
    {
        let mut current = RoomPowerLevelsPolicy::default();
        current.events.insert("m.room.power_levels".to_owned(), 50);
        current.events.insert("m.room.server_acl".to_owned(), 100);
        current
            .events
            .insert("com.example.bot.command".to_owned(), 75);
        current
            .events
            .insert(CALL_MEMBER_MSC3401_EVENT_TYPE.to_owned(), 0);
        current
            .events
            .insert(CALL_MEMBER_STABLE_EVENT_TYPE.to_owned(), 0);

        // 1. Moderator (PL 50) can update thresholds <= 50 and sync call.member keys,
        //    while untouched unknown custom bot keys remain preserved verbatim.
        let mut update = current.to_update(false);
        update.events_default = 50; // Announcement / Read-Only toggle
        update.kick = 25;
        update.notifications_room = 50;
        update.call_member_level = Some(50);

        let merged = apply_power_levels_policy_update(&current, &update, 50)
            .expect("PL 50 mod should be allowed to edit <= 50 thresholds");
        assert_eq!(merged.events_default, 50);
        assert_eq!(merged.kick, 25);
        assert_eq!(merged.events.get("com.example.bot.command"), Some(&75));
        assert_eq!(merged.events.get("m.room.server_acl"), Some(&100));
        assert_eq!(merged.events.get(CALL_MEMBER_MSC3401_EVENT_TYPE), Some(&50));
        assert_eq!(merged.events.get(CALL_MEMBER_STABLE_EVENT_TYPE), Some(&50));

        // 2. Moderator (PL 50) cannot raise any threshold above 50
        let mut raise_above = current.to_update(false);
        raise_above.ban = 75;
        assert!(apply_power_levels_policy_update(&current, &raise_above, 50).is_err());

        // 3. Moderator (PL 50) cannot modify a threshold currently above 50 (`m.room.server_acl = 100`)
        let mut touch_above = current.to_update(false);
        touch_above
            .events
            .insert("m.room.server_acl".to_owned(), 50);
        assert!(apply_power_levels_policy_update(&current, &touch_above, 50).is_err());

        // 4. Regular member (PL 0 < m.room.power_levels 50) is rejected outright
        assert!(apply_power_levels_policy_update(&current, &update, 0).is_err());

        // 5. Room v12 Privileged Creator can modify any threshold including > 100
        let mut creator_update = current.to_update(true);
        creator_update
            .events
            .insert("m.room.server_acl".to_owned(), 200);
        creator_update
            .events
            .insert(SPACE_CHILD_EVENT_TYPE.to_owned(), 100);
        creator_update.call_member_level = Some(0);
        let creator_merged = apply_power_levels_policy_update(
            &current,
            &creator_update,
            PRIVILEGED_CREATOR_POWER_LEVEL,
        )
        .expect("Room v12 privileged creator may edit any threshold");
        assert_eq!(creator_merged.events.get("m.room.server_acl"), Some(&200));
        assert_eq!(
            creator_merged.events.get(SPACE_CHILD_EVENT_TYPE),
            Some(&100)
        );
        assert_eq!(
            creator_merged.events.get(CALL_MEMBER_MSC3401_EVENT_TYPE),
            Some(&0)
        );
        assert_eq!(
            creator_merged.events.get(CALL_MEMBER_STABLE_EVENT_TYPE),
            Some(&0)
        );
        assert_eq!(
            creator_merged.events.get("com.example.bot.command"),
            Some(&75)
        );
    }

    #[test]
    fn mute_unmute_revoke_invite_and_bulk_redact_helpers() {
        let mk_member = |uid: &str, m: RoomMemberMembership, pl: i64| RoomMemberItem {
            user_id: uid.to_owned(),
            display_name: uid.to_owned(),
            avatar_url: None,
            membership: m,
            power_level: pl,
            role: classify_member_role(pl),
        };
        let bob = mk_member("@bob:hs", RoomMemberMembership::Joined, 0);
        let muted_carol = mk_member("@carol:hs", RoomMemberMembership::Joined, -1);
        let invited_dave = mk_member("@dave:hs", RoomMemberMembership::Invited, 0);
        let creator = mk_member(
            "@creator:hs",
            RoomMemberMembership::Joined,
            PRIVILEGED_CREATOR_POWER_LEVEL,
        );

        let snap = RoomMembersSnapshot {
            members: vec![
                bob.clone(),
                muted_carol.clone(),
                invited_dave.clone(),
                creator.clone(),
            ],
            local_power_level: 100,
            kick_level: 50,
            redact_level: 50,
            events_default: 0,
            users_default: 0,
            power_levels_event_level: 100,
            ..Default::default()
        };

        assert_eq!(snap.mute_power_level(), -1);
        assert_eq!(snap.unmute_power_level(), 0);
        assert!(!snap.is_member_muted(&bob));
        assert!(snap.is_member_muted(&muted_carol));
        assert!(!snap.is_member_muted(&creator));
        assert!(snap.can_mute_member(Some("@admin:hs"), &bob));
        assert!(!snap.can_unmute_member(Some("@admin:hs"), &bob));
        assert!(!snap.can_mute_member(Some("@admin:hs"), &muted_carol));
        assert!(snap.can_unmute_member(Some("@admin:hs"), &muted_carol));
        assert!(!snap.can_mute_member(Some("@admin:hs"), &creator));
        assert!(snap.can_revoke_invite(Some("@admin:hs"), &invited_dave));
        assert!(!snap.can_revoke_invite(Some("@admin:hs"), &bob));
        assert!(snap.can_local_send_messages());
        assert!(snap.can_redact_others());

        // Muted local user cannot send messages
        let muted_local = RoomMembersSnapshot {
            local_power_level: -1,
            events_default: 0,
            ..snap.clone()
        };
        assert!(!muted_local.can_local_send_messages());

        // Bulk redact collection bounds to limit, skips redacted/pending/other senders, newest first
        let mut items = Vec::new();
        for i in 0..60 {
            items.push(TimelineEventItem {
                event_id: format!("$ev{i}"),
                room_id: "!r:hs".to_owned(),
                sender: if i % 5 == 0 {
                    "@other:hs".to_owned()
                } else {
                    "@bob:hs".to_owned()
                },
                sender_display_name: None,
                timestamp_ms: i as u64,
                formatted_time: "00:00".to_owned(),
                payload: if i == 58 {
                    TimelinePayload::Redacted
                } else {
                    TimelinePayload::Text {
                        body: format!("msg {i}"),
                        inline_emotes: BTreeMap::new(),
                    }
                },
                in_reply_to: None,
                thread_root_id: None,
                thread_summary: None,
                reactions: Vec::new(),
                is_encrypted: false,
                delivery: if i == 59 {
                    DeliveryState::Sending {
                        client_txn_id: "txn".to_owned(),
                    }
                } else {
                    DeliveryState::Sent
                },
                is_edited: false,
                latest_edit_ts_ms: None,
            });
        }
        let selected = collect_recent_redactable_event_ids(&items, "@bob:hs", 10);
        assert_eq!(selected.len(), 10);
        // $ev59 is Sending (skipped), $ev58 is Redacted (skipped) -> newest valid is $ev57
        assert_eq!(selected[0], "$ev57");
        assert!(!selected.contains(&"$ev58".to_owned()));
        assert!(!selected.contains(&"$ev59".to_owned()));
        assert!(!selected.contains(&"$ev55".to_owned())); // @other:hs

        // Hard cap MAX_BULK_REDACT_LIMIT
        let capped = collect_recent_redactable_event_ids(&items, "@bob:hs", 999);
        assert!(capped.len() <= MAX_BULK_REDACT_LIMIT);

        let partial = BulkRedactReport::from_outcomes(
            "!r:hs".to_owned(),
            "@bob:hs".to_owned(),
            5,
            3,
            &["M_FORBIDDEN".to_owned(), "M_NOT_FOUND".to_owned()],
        );
        assert_eq!(partial.removed, 3);
        assert_eq!(partial.failed, 2);
        assert!(partial.has_failures());
        assert!(partial.summary.contains("Removed 3 of 5 messages"));
    }

    #[test]
    fn server_acl_glob_rules_ip_literals_deny_precedence_and_self_lockout_guard() {
        // 1. Default allow-all permits regular domains and IP literals.
        let default_acl = RoomServerAcl::default_allow_all();
        assert_eq!(default_acl.allow, vec!["*".to_owned()]);
        assert!(default_acl.deny.is_empty());
        assert!(default_acl.allow_ip_literals);
        assert!(server_acl_allows_server(&default_acl, "matrix.org"));
        assert!(server_acl_allows_server(&default_acl, "127.0.0.1:8008"));
        assert!(server_acl_allows_server(&default_acl, "[2001:db8::1]:8448"));

        // 2. Glob matching (`*`, `?`, exact, case-insensitive, port stripping) + deny overrides allow.
        let acl = RoomServerAcl {
            allow: vec![
                "*.example.org".to_owned(),
                "node?.matrix.net".to_owned(),
                "Exact.Host".to_owned(),
            ],
            deny: vec![
                "evil.example.org".to_owned(),
                "*.spam.example.org".to_owned(),
            ],
            allow_ip_literals: false,
        };
        assert!(server_acl_allows_server(&acl, "chat.example.org:8448"));
        assert!(server_acl_allows_server(&acl, "CHAT.EXAMPLE.ORG"));
        assert!(server_acl_allows_server(&acl, "node1.matrix.net"));
        assert!(!server_acl_allows_server(&acl, "node12.matrix.net")); // `?` matches 1 char only
        assert!(server_acl_allows_server(&acl, "exact.host:443"));
        assert!(!server_acl_allows_server(&acl, "evil.example.org")); // deny overrides allow
        assert!(!server_acl_allows_server(&acl, "EVIL.EXAMPLE.ORG:8448"));
        assert!(!server_acl_allows_server(&acl, "bot.spam.example.org"));
        assert!(!server_acl_allows_server(&acl, "other.org"));

        // 3. IP literals blocked when `allow_ip_literals == false` even if `allow` contains `*`.
        let no_ip_acl = RoomServerAcl {
            allow: vec!["*".to_owned()],
            deny: Vec::new(),
            allow_ip_literals: false,
        };
        assert!(server_acl_allows_server(&no_ip_acl, "matrix.org"));
        assert!(!server_acl_allows_server(&no_ip_acl, "127.0.0.1"));
        assert!(!server_acl_allows_server(&no_ip_acl, "127.0.0.1:8008"));
        assert!(!server_acl_allows_server(&no_ip_acl, "[::1]:8008"));
        assert!(!server_acl_allows_server(&no_ip_acl, "2001:db8::1"));

        // 4. Empty allow rejects EVERY server (Matrix spec footgun).
        let empty_allow = RoomServerAcl {
            allow: Vec::new(),
            deny: Vec::new(),
            allow_ip_literals: true,
        };
        assert!(!server_acl_allows_server(&empty_allow, "matrix.org"));
        let err_empty = validate_room_server_acl(&empty_allow, "matrix.org").unwrap_err();
        assert!(err_empty.to_ascii_lowercase().contains("empty"));

        // 5. Hard self-lockout guard rejects ACLs that block own homeserver (via allow, deny, or IP rule).
        let blocked_by_allow = RoomServerAcl {
            allow: vec!["other.org".to_owned()],
            deny: Vec::new(),
            allow_ip_literals: true,
        };
        assert!(validate_room_server_acl(&blocked_by_allow, "matrix.org").is_err());

        let blocked_by_deny = RoomServerAcl {
            allow: vec!["*".to_owned()],
            deny: vec!["*.matrix.org".to_owned(), "matrix.org".to_owned()],
            allow_ip_literals: true,
        };
        assert!(validate_room_server_acl(&blocked_by_deny, "matrix.org:8448").is_err());

        assert!(validate_room_server_acl(&no_ip_acl, "127.0.0.1:8008").is_err());

        // 6. Valid ACL normalizes, trims, and deduplicates case-insensitively.
        let valid = RoomServerAcl {
            allow: vec![" * ".to_owned(), "".to_owned(), "*".to_owned()],
            deny: vec![
                " bad.org ".to_owned(),
                "BAD.ORG".to_owned(),
                "*.spam.net".to_owned(),
            ],
            allow_ip_literals: false,
        };
        let normalized = validate_room_server_acl(&valid, "matrix.org").expect("valid ACL");
        assert_eq!(normalized.allow, vec!["*".to_owned()]);
        assert_eq!(
            normalized.deny,
            vec!["bad.org".to_owned(), "*.spam.net".to_owned()]
        );
        assert!(!normalized.allow_ip_literals);

        assert_eq!(
            extract_server_name_from_user_id("@alice:matrix.org:8448"),
            Some("matrix.org:8448")
        );
        assert_eq!(
            parse_server_acl_patterns(" *, *.org;\nBAD.ORG, * "),
            vec!["*".to_owned(), "*.org".to_owned(), "BAD.ORG".to_owned()]
        );
    }

    #[test]
    fn join_rule_room_version_validation_gates_knock_and_knock_restricted() {
        assert!(!room_version_supports_knock("6"));
        assert!(room_version_supports_knock("7"));
        assert!(room_version_supports_knock("11"));
        assert!(!room_version_supports_knock_restricted("9"));
        assert!(room_version_supports_knock_restricted("10"));
        assert!(room_version_supports_knock_restricted("12"));

        // v6 rejects both knock and knock_restricted
        assert!(validate_join_rule_for_room_version(
            RoomJoinRuleMode::Knock,
            Some("6"),
            false,
            false
        )
        .is_err());
        assert!(validate_join_rule_for_room_version(
            RoomJoinRuleMode::KnockRestricted {
                allow_space_id: "!space:matrix.org".to_owned(),
            },
            Some("6"),
            false,
            false
        )
        .is_err());

        // v9 allows knock, rejects knock_restricted
        assert_eq!(
            validate_join_rule_for_room_version(RoomJoinRuleMode::Knock, Some("9"), true, false),
            Ok(RoomJoinRuleMode::Knock)
        );
        assert!(validate_join_rule_for_room_version(
            RoomJoinRuleMode::KnockRestricted {
                allow_space_id: "!space:matrix.org".to_owned(),
            },
            Some("9"),
            true,
            false
        )
        .is_err());

        // v10+ allows knock_restricted with valid space ID, rejects invalid space ID
        assert!(validate_join_rule_for_room_version(
            RoomJoinRuleMode::KnockRestricted {
                allow_space_id: "#not-a-room-id:matrix.org".to_owned(),
            },
            Some("10"),
            true,
            true
        )
        .is_err());
        assert_eq!(
            validate_join_rule_for_room_version(
                RoomJoinRuleMode::KnockRestricted {
                    allow_space_id: " !space:matrix.org ".to_owned(),
                },
                Some("11"),
                true,
                true
            ),
            Ok(RoomJoinRuleMode::KnockRestricted {
                allow_space_id: "!space:matrix.org".to_owned(),
            })
        );
    }

    #[test]
    fn knock_permissions_and_settings_permissions_cover_security_state_events() {
        let mut overrides = BTreeMap::new();
        overrides.insert("m.room.history_visibility".to_owned(), 50);
        overrides.insert("m.room.guest_access".to_owned(), 50);
        overrides.insert("m.room.server_acl".to_owned(), 100);

        let mod_perms = compute_room_settings_permissions(50, 50, &overrides);
        assert!(mod_perms.can_edit_history_visibility);
        assert!(mod_perms.can_edit_guest_access);
        assert!(!mod_perms.can_edit_server_acl);

        let admin_perms = compute_room_settings_permissions(100, 50, &overrides);
        assert!(admin_perms.can_edit_history_visibility);
        assert!(admin_perms.can_edit_guest_access);
        assert!(admin_perms.can_edit_server_acl);

        let requester = KnockedMemberItem {
            user_id: "@guest:other.org".to_owned(),
            display_name: "Guest".to_owned(),
            avatar_url: None,
            reason: Some("Let me in please".to_owned()),
            power_level: 0,
        };
        let mod_snap = RoomMembersSnapshot {
            knocked_members: vec![requester.clone()],
            local_power_level: 50,
            invite_level: 50,
            kick_level: 50,
            ban_level: 75,
            ..Default::default()
        };
        assert!(mod_snap.can_approve_knock(Some("@mod:hs"), &requester));
        assert!(mod_snap.can_deny_knock(Some("@mod:hs"), &requester));
        assert!(!mod_snap.can_ban_knock(Some("@mod:hs"), &requester));

        let member_snap = RoomMembersSnapshot {
            knocked_members: vec![requester.clone()],
            local_power_level: 0,
            invite_level: 50,
            kick_level: 50,
            ban_level: 50,
            ..Default::default()
        };
        assert!(!member_snap.can_approve_knock(Some("@user:hs"), &requester));
        assert!(!member_snap.can_deny_knock(Some("@user:hs"), &requester));
        assert!(!member_snap.can_ban_knock(Some("@user:hs"), &requester));
    }

    #[test]
    fn call_moderation_disconnect_strategy_and_pl_math_non_overlap() {
        let regular = RoomMemberItem {
            user_id: "@bob:hs".to_owned(),
            display_name: "Bob".to_owned(),
            avatar_url: None,
            membership: RoomMemberMembership::Joined,
            power_level: 0,
            role: RoomMemberRole::Member,
        };
        let peer_mod = RoomMemberItem {
            user_id: "@mod2:hs".to_owned(),
            display_name: "Mod2".to_owned(),
            avatar_url: None,
            membership: RoomMemberMembership::Joined,
            power_level: 50,
            role: RoomMemberRole::Moderator,
        };
        let muted_regular = RoomMemberItem {
            user_id: "@muted:hs".to_owned(),
            display_name: "Muted".to_owned(),
            avatar_url: None,
            membership: RoomMemberMembership::Joined,
            power_level: -1,
            role: RoomMemberRole::Member,
        };
        let creator = RoomMemberItem {
            user_id: "@creator:hs".to_owned(),
            display_name: "Creator".to_owned(),
            avatar_url: None,
            membership: RoomMemberMembership::Joined,
            power_level: PRIVILEGED_CREATOR_POWER_LEVEL,
            role: RoomMemberRole::Admin,
        };

        // 1. Standard moderator (PL 50, redact_level 50) in non-DM room (voice OR text) ->
        //    RedactCallMembership (never kick, never PL demotion).
        let mod_snap = RoomMembersSnapshot {
            members: vec![regular.clone(), peer_mod.clone(), creator.clone()],
            local_power_level: 50,
            kick_level: 50,
            redact_level: 50,
            power_levels_event_level: 100,
            events_default: 0,
            call_member_level: 0,
            call_member_explicit: true,
            ..Default::default()
        };
        assert_eq!(
            mod_snap.resolve_call_disconnect_strategy(Some("@mod:hs"), &regular, false),
            Some(CallDisconnectStrategy::RedactCallMembership {
                reason: CALL_DISCONNECT_REASON.to_owned(),
            })
        );
        // Strict hierarchy: PL 50 mod cannot disconnect another PL 50 mod or self.
        assert_eq!(
            mod_snap.resolve_call_disconnect_strategy(Some("@mod:hs"), &peer_mod, false),
            None
        );
        assert_eq!(
            mod_snap.resolve_call_disconnect_strategy(Some("@bob:hs"), &regular, false),
            None
        );
        // Moderator without PL edit permission cannot server-mute.
        assert_eq!(
            mod_snap.resolve_call_mute_action(Some("@mod:hs"), &regular, false),
            None
        );

        // Regular member (PL 0) or moderator lacking redact_level cannot disconnect.
        let low_redact_mod = RoomMembersSnapshot {
            redact_level: 75,
            ..mod_snap.clone()
        };
        assert_eq!(
            low_redact_mod.resolve_call_disconnect_strategy(Some("@mod:hs"), &regular, false),
            None
        );
        let regular_snap = RoomMembersSnapshot {
            local_power_level: 0,
            ..mod_snap.clone()
        };
        assert_eq!(
            regular_snap.resolve_call_disconnect_strategy(Some("@alice:hs"), &regular, false),
            None
        );

        // 2. Admin (PL 100) in non-DM room -> RedactCallMembership + Mute/Unmute in call.
        let admin_snap = RoomMembersSnapshot {
            members: vec![
                regular.clone(),
                peer_mod.clone(),
                muted_regular.clone(),
                creator.clone(),
            ],
            local_power_level: 100,
            kick_level: 50,
            redact_level: 50,
            power_levels_event_level: 100,
            events_default: 0,
            users_default: 0,
            call_member_level: 0,
            call_member_explicit: true,
            ..Default::default()
        };
        assert_eq!(
            admin_snap.resolve_call_disconnect_strategy(Some("@admin:hs"), &regular, false),
            Some(CallDisconnectStrategy::RedactCallMembership {
                reason: CALL_DISCONNECT_REASON.to_owned(),
            })
        );
        assert_eq!(
            admin_snap.resolve_call_disconnect_strategy(Some("@admin:hs"), &peer_mod, false),
            Some(CallDisconnectStrategy::RedactCallMembership {
                reason: CALL_DISCONNECT_REASON.to_owned(),
            })
        );
        assert_eq!(
            admin_snap.resolve_call_mute_action(Some("@admin:hs"), &regular, false),
            Some(CallPowerLevelModerationAction::MuteInCall)
        );
        assert_eq!(
            admin_snap.resolve_call_mute_action(Some("@admin:hs"), &muted_regular, false),
            Some(CallPowerLevelModerationAction::UnmuteInCall)
        );

        // 3. S4: 1:1 DMs (`is_direct == true`) ALWAYS exclude both disconnect and mute/unmute,
        //    even for PL 100 admins and Room v12+ creators.
        assert_eq!(
            admin_snap.resolve_call_disconnect_strategy(Some("@admin:hs"), &regular, true),
            None
        );
        assert_eq!(
            admin_snap.resolve_call_mute_action(Some("@admin:hs"), &regular, true),
            None
        );
        assert_eq!(
            admin_snap.resolve_call_mute_action(Some("@admin:hs"), &muted_regular, true),
            None
        );
        let creator_local_snap = RoomMembersSnapshot {
            local_power_level: PRIVILEGED_CREATOR_POWER_LEVEL,
            ..admin_snap.clone()
        };
        assert_eq!(
            creator_local_snap.resolve_call_disconnect_strategy(
                Some("@creator:hs"),
                &regular,
                true
            ),
            None
        );
        assert_eq!(
            creator_local_snap.resolve_call_mute_action(Some("@creator:hs"), &regular, true),
            None
        );

        // 4. Room v12+ creator immutability blocks both disconnect and mute even for PL 100 admin
        //    and even for another privileged creator.
        assert_eq!(
            admin_snap.resolve_call_disconnect_strategy(Some("@admin:hs"), &creator, false),
            None
        );
        assert_eq!(
            creator_local_snap.resolve_call_disconnect_strategy(
                Some("@creator2:hs"),
                &creator,
                false
            ),
            None
        );
        assert_eq!(
            admin_snap.resolve_call_mute_action(Some("@admin:hs"), &creator, false),
            None
        );

        // 5. Pure PL calculation: MuteInCall keeps call.member <= target_pl < events_default (no disconnect!),
        //    and UnmuteInCall restores users_default without touching call.member thresholds.
        let mut policy = RoomPowerLevelsPolicy::default();
        policy
            .events
            .insert(CALL_MEMBER_MSC3401_EVENT_TYPE.to_owned(), 0);
        policy
            .events
            .insert(CALL_MEMBER_STABLE_EVENT_TYPE.to_owned(), 0);
        policy
            .events
            .insert(CALL_MEMBER_RTC_EVENT_TYPE.to_owned(), 0);

        let mute_plan = compute_call_moderation_power_levels(
            &policy,
            "@admin:hs",
            100,
            "@bob:hs",
            0,
            CallPowerLevelModerationAction::MuteInCall,
        )
        .expect("mute plan");
        assert_eq!(mute_plan.target_power_level, -1);
        assert_eq!(mute_plan.call_member_threshold, Some(-1));
        assert!(mute_plan.target_power_level >= mute_plan.call_member_threshold.unwrap());
        assert!(mute_plan.target_power_level < policy.events_default);

        let unmute_plan = compute_call_moderation_power_levels(
            &policy,
            "@admin:hs",
            100,
            "@bob:hs",
            -1,
            CallPowerLevelModerationAction::UnmuteInCall,
        )
        .expect("unmute plan");
        assert_eq!(unmute_plan.target_power_level, 0);
        assert_eq!(unmute_plan.call_member_threshold, None);

        // Custom-PL room (`events_default = 10 > users_default = 0`): UnmuteInCall restores PL >= events_default.
        let custom_policy = RoomPowerLevelsPolicy {
            events_default: 10,
            users_default: 0,
            ..policy.clone()
        };
        let custom_unmute = compute_call_moderation_power_levels(
            &custom_policy,
            "@admin:hs",
            100,
            "@bob:hs",
            9,
            CallPowerLevelModerationAction::UnmuteInCall,
        )
        .expect("custom-PL unmute plan");
        assert_eq!(custom_unmute.target_power_level, 10);
        assert!(custom_unmute.target_power_level >= custom_policy.events_default);

        // Creator immutability enforced in compute_call_moderation_power_levels.
        assert!(compute_call_moderation_power_levels(
            &policy,
            "@admin:hs",
            100,
            "@creator:hs",
            PRIVILEGED_CREATOR_POWER_LEVEL,
            CallPowerLevelModerationAction::MuteInCall,
        )
        .is_err());
    }

    #[test]
    fn ratrix_presence_account_data_round_trip_and_malformed_fallback() {
        for (status, expected_wire) in [
            (SelectableUserStatus::Online, "online"),
            (SelectableUserStatus::DoNotDisturb, "dnd"),
            (SelectableUserStatus::Invisible, "invisible"),
        ] {
            let json = serialize_ratrix_presence_json(status);
            assert_eq!(json, serde_json::json!({ "status": expected_wire }));
            assert_eq!(parse_ratrix_presence_json(&json), Some(status));
        }

        // Case/whitespace tolerance for known values
        assert_eq!(
            parse_ratrix_presence_json(&serde_json::json!({ "status": "  DND  " })),
            Some(SelectableUserStatus::DoNotDisturb)
        );
        assert_eq!(
            parse_ratrix_presence_json(&serde_json::json!({ "status": "INVISIBLE" })),
            Some(SelectableUserStatus::Invisible)
        );

        // Graceful None fallback on malformed, missing, or unknown payloads
        assert_eq!(parse_ratrix_presence_json(&serde_json::json!({})), None);
        assert_eq!(
            parse_ratrix_presence_json(&serde_json::json!({ "status": 123 })),
            None
        );
        assert_eq!(
            parse_ratrix_presence_json(&serde_json::json!({ "status": "unknown_state" })),
            None
        );
        assert_eq!(
            parse_ratrix_presence_json(&serde_json::json!("not-an-object")),
            None
        );
    }

    #[test]
    fn matrix_presence_mapping_handles_msc3026_fallback_and_sync_alignment() {
        let online = resolve_matrix_presence_target(SelectableUserStatus::Online, true);
        assert_eq!(online.presence, "online");
        assert_eq!(online.status_msg, None);
        assert_eq!(online.sync_presence, "online");

        // DND with MSC3026 supported -> org.matrix.msc3026.busy
        let dnd_busy = resolve_matrix_presence_target(SelectableUserStatus::DoNotDisturb, true);
        assert_eq!(dnd_busy.presence, MSC3026_BUSY_PRESENCE_STATE);
        assert_eq!(dnd_busy.status_msg, None);
        assert_eq!(dnd_busy.sync_presence, MSC3026_BUSY_PRESENCE_STATE);

        // DND without MSC3026 -> unavailable + "Do Not Disturb" status_msg + sync unavailable
        let dnd_fallback =
            resolve_matrix_presence_target(SelectableUserStatus::DoNotDisturb, false);
        assert_eq!(dnd_fallback.presence, "unavailable");
        assert_eq!(
            dnd_fallback.status_msg.as_deref(),
            Some(DND_FALLBACK_STATUS_MSG)
        );
        assert_eq!(dnd_fallback.sync_presence, "unavailable");

        // Invisible -> offline with sync set_presence = offline
        let invisible = resolve_matrix_presence_target(SelectableUserStatus::Invisible, true);
        assert_eq!(invisible.presence, "offline");
        assert_eq!(invisible.status_msg, None);
        assert_eq!(invisible.sync_presence, "offline");
    }

    #[test]
    fn shutdown_offline_predicate_and_presence_disabled_error_classifier() {
        assert!(should_publish_offline_on_shutdown(
            true,
            SelectableUserStatus::Online
        ));
        assert!(should_publish_offline_on_shutdown(
            true,
            SelectableUserStatus::DoNotDisturb
        ));
        assert!(!should_publish_offline_on_shutdown(
            true,
            SelectableUserStatus::Invisible
        ));
        assert!(!should_publish_offline_on_shutdown(
            false,
            SelectableUserStatus::Online
        ));

        // 403 / 404 / M_UNRECOGNIZED classify as presence-API-disabled
        assert!(is_presence_api_disabled_error(
            Some(403),
            Some("M_FORBIDDEN"),
            "Forbidden"
        ));
        assert!(is_presence_api_disabled_error(
            Some(404),
            Some("M_UNRECOGNIZED"),
            "Unrecognized request"
        ));
        assert!(is_presence_api_disabled_error(
            None,
            None,
            "homeserver returned M_UNRECOGNIZED"
        ));
        assert!(!is_presence_api_disabled_error(
            Some(500),
            None,
            "temporary gateway timeout"
        ));

        // Peer presence mapping
        assert_eq!(
            map_matrix_peer_presence("online", None),
            UserPresenceStatus::Online
        );
        assert_eq!(
            map_matrix_peer_presence("org.matrix.msc3026.busy", None),
            UserPresenceStatus::DoNotDisturb
        );
        assert_eq!(
            map_matrix_peer_presence("unavailable", Some("Do Not Disturb")),
            UserPresenceStatus::DoNotDisturb
        );
        assert_eq!(
            map_matrix_peer_presence("offline", None),
            UserPresenceStatus::Offline
        );
    }

    fn sample_timeline_item(
        payload: TimelinePayload,
        delivery: DeliveryState,
    ) -> TimelineEventItem {
        TimelineEventItem {
            event_id: "$ev1:matrix.org".to_owned(),
            room_id: "!src:matrix.org".to_owned(),
            sender: "@alice:matrix.org".to_owned(),
            sender_display_name: Some("Alice".to_owned()),
            timestamp_ms: 1_700_000_000_000,
            formatted_time: "12:00".to_owned(),
            payload,
            in_reply_to: None,
            thread_root_id: None,
            thread_summary: None,
            reactions: Vec::new(),
            is_encrypted: true,
            delivery,
            is_edited: false,
            latest_edit_ts_ms: None,
        }
    }

    #[test]
    fn forward_source_validation_and_payload_builders_enforce_safety() {
        let text_ok = sample_timeline_item(
            TimelinePayload::Text {
                body: "hello world".to_owned(),
                inline_emotes: BTreeMap::new(),
            },
            DeliveryState::Sent,
        );
        assert!(validate_forward_source_item(&text_ok).is_ok());

        let attachment_ok = sample_timeline_item(
            TimelinePayload::Attachment(AttachmentMeta {
                filename: "report.pdf".to_owned(),
                mime_type: "application/pdf".to_owned(),
                size_bytes: Some(1024),
                is_encrypted: true,
                width: None,
                height: None,
            }),
            DeliveryState::Sent,
        );
        assert!(validate_forward_source_item(&attachment_ok).is_ok());

        // Reject redacted, UTD, empty, unsent, failed, and system notices.
        assert!(validate_forward_source_item(&sample_timeline_item(
            TimelinePayload::Redacted,
            DeliveryState::Sent,
        ))
        .is_err());
        assert!(validate_forward_source_item(&sample_timeline_item(
            TimelinePayload::UnableToDecrypt {
                session_id: Some("sess".to_owned()),
            },
            DeliveryState::Sent,
        ))
        .is_err());
        assert!(validate_forward_source_item(&sample_timeline_item(
            TimelinePayload::Text {
                body: "   ".to_owned(),
                inline_emotes: BTreeMap::new(),
            },
            DeliveryState::Sent,
        ))
        .is_err());
        assert!(validate_forward_source_item(&sample_timeline_item(
            TimelinePayload::Text {
                body: "sending".to_owned(),
                inline_emotes: BTreeMap::new(),
            },
            DeliveryState::Sending {
                client_txn_id: "txn1".to_owned(),
            },
        ))
        .is_err());
        assert!(validate_forward_source_item(&sample_timeline_item(
            TimelinePayload::Text {
                body: "failed".to_owned(),
                inline_emotes: BTreeMap::new(),
            },
            DeliveryState::Failed {
                error: "timeout".to_owned(),
            },
        ))
        .is_err());
        assert!(validate_forward_source_item(&sample_timeline_item(
            TimelinePayload::SystemPinNotice {
                target_event_id: "$ev0:matrix.org".to_owned(),
            },
            DeliveryState::Sent,
        ))
        .is_err());

        // Forwarded text payload preserves both plain and HTML cleanly and rejects blank.
        let p = build_forwarded_text_payload("hello *world*", Some("hello <em>world</em>"))
            .expect("valid text payload");
        assert_eq!(p.body, "hello *world*");
        assert_eq!(p.formatted_html.as_deref(), Some("hello <em>world</em>"));
        assert!(build_forwarded_text_payload("   ", None).is_err());

        // Media strategy always re-encrypts for encrypted targets and uploads fresh plaintext for unencrypted targets.
        assert_eq!(
            classify_media_forward_strategy(false, true),
            MediaForwardStrategy::ReencryptForEncryptedTarget
        );
        assert_eq!(
            classify_media_forward_strategy(true, true),
            MediaForwardStrategy::ReencryptForEncryptedTarget
        );
        assert_eq!(
            classify_media_forward_strategy(true, false),
            MediaForwardStrategy::ReuploadPlaintextForUnencryptedTarget
        );
        assert_eq!(
            classify_media_forward_strategy(false, false),
            MediaForwardStrategy::ReuploadPlaintextForUnencryptedTarget
        );
    }

    #[test]
    fn public_rooms_server_normalization_handles_local_federated_and_invalid_inputs() {
        assert_eq!(normalize_public_rooms_server(None).unwrap(), None);
        assert_eq!(normalize_public_rooms_server(Some("   ")).unwrap(), None);
        assert_eq!(
            normalize_public_rooms_server(Some("  https://Matrix.Org/ ")).unwrap(),
            Some("matrix.org".to_owned())
        );
        assert_eq!(
            normalize_public_rooms_server(Some("http://localhost:8008/")).unwrap(),
            Some("localhost:8008".to_owned())
        );
        assert!(normalize_public_rooms_server(Some("matrix.org/rooms")).is_err());
        assert!(normalize_public_rooms_server(Some("bad server")).is_err());
        assert!(normalize_public_rooms_server(Some("@user:matrix.org")).is_err());
    }

    #[test]
    fn room_key_backup_validation_rejects_empty_passphrase_oversized_file_and_enforces_0600() {
        let dir = tempfile::tempdir().expect("tempdir");
        let export_file = dir.path().join("keys.txt");
        let empty_pass = SecretString::new("   ");
        let valid_pass = SecretString::new("correct-horse-battery-staple");

        assert!(validate_room_key_export_request(&export_file, &empty_pass).is_err());
        assert!(validate_room_key_export_request(std::path::Path::new(""), &valid_pass).is_err());
        assert!(validate_room_key_export_request(&export_file, &valid_pass).is_ok());

        // Missing file & empty file rejected for import.
        assert!(validate_room_key_import_request(&export_file, &valid_pass).is_err());
        std::fs::write(&export_file, b"").expect("write empty file");
        assert!(validate_room_key_import_request(&export_file, &valid_pass).is_err());

        // Non-empty file accepted with valid passphrase, rejected with empty passphrase.
        std::fs::write(&export_file, b"encrypted-payload").expect("write small file");
        assert!(validate_room_key_import_request(&export_file, &empty_pass).is_err());
        assert_eq!(
            validate_room_key_import_request(&export_file, &valid_pass).unwrap(),
            17
        );

        // Oversized file (> 64 MiB) rejected without loading into RAM.
        let oversized = dir.path().join("oversized.txt");
        let f = std::fs::File::create(&oversized).expect("create oversized");
        f.set_len(MAX_ROOM_KEY_IMPORT_BYTES + 1)
            .expect("sparse oversized len");
        let err = validate_room_key_import_request(&oversized, &valid_pass)
            .expect_err("oversized file must be rejected");
        assert!(err.contains("64 MiB"));

        // Linux 0600 permission enforcement.
        enforce_private_key_file_permissions(&export_file).expect("enforce permissions");
        #[cfg(target_os = "linux")]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&export_file)
                .expect("metadata")
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600);
        }
    }
}
