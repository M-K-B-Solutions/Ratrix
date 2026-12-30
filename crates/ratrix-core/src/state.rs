//! Pure deterministic `AppState` container and synchronous reducers.
//!
//! Zero `async`, zero `tokio`, and zero `matrix-sdk` imports: every protocol,
//! timeline, thread, reaction, and SAS verification transition is unit-tested
//! directly with mock commands and `BackendEvent`s.

use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    sync::Arc,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use serde::{Deserialize, Serialize};

use crate::{
    cache::{CacheSettings, CacheStats},
    domain::{
        apply_power_levels_policy_update, collect_recent_redactable_event_ids,
        extract_server_name_from_user_id, format_user_facing_error,
        is_privileged_creator_power_level, merge_room_search_results, mxid_localpart,
        normalize_public_rooms_server, normalize_user_search_query, parse_matrix_join_target,
        sanitize_room_drafts, search_timeline_messages, should_emit_desktop_notification,
        sort_account_devices, validate_assignable_power_level, validate_forward_source_item,
        validate_join_rule_for_room_version, validate_matrix_user_id, validate_room_alias,
        validate_room_id, validate_room_key_export_request, validate_room_key_import_request,
        validate_room_server_acl, validate_space_avatar_bytes, validate_space_invite_list,
        AccountDeviceItem, AccountProfileSnapshot, ActiveVerificationState, AuthState,
        BulkRedactReport, CallNoticeKind, CallPowerLevelModerationAction, DeliveryState,
        DmPeerStatus, E2eeBannerState, ForwardMessageState, HomeserverAuthDiscovery, LayoutMode,
        PendingEdit, PendingInvite, PendingKnockPrompt, PublicRoomDirectoryState, ReactionGroup,
        RecoveryState, RecoveryStateKind, RecoveryStatusSnapshot, ReplyPreview, RoomAliasAction,
        RoomDraft, RoomHistoryVisibility, RoomItem, RoomJoinRuleMode, RoomKeyBackupOpResult,
        RoomKeyBackupState, RoomKind, RoomMemberMembership, RoomMembersSnapshot,
        RoomNotificationMode, RoomPinnedSnapshot, RoomPowerLevelsPolicy, RoomReadState,
        RoomSearchState, RoomServerAcl, RoomSettingsSnapshot, RoomTimelineState, SecretString,
        SelectableUserStatus, SpaceCascadeReport, SpaceChildPreview, SpaceItem,
        SpaceModerationAction, SpaceSettingsSnapshot, StickerMeta, SyncLifecycle, SystemSettings,
        ThreadSummary, TimelineEventItem, TimelinePayload, TypingUser, UserPresenceStatus,
        UserSearchResult, VerificationPhase, VerificationSession, VerificationStage,
        DEFAULT_BULK_REDACT_LIMIT, DEFAULT_USER_SEARCH_LIMIT, MAX_BULK_REDACT_LIMIT,
        MAX_ROOM_DRAFTS, MAX_TRACKED_PEER_PRESENCE, MAX_USER_SEARCH_LIMIT, SYNTHETIC_DM_SPACE_ID,
    },
    image_pack::{
        resolve_packs_for_room, validate_shortcode, ImagePack, ImagePackUsage, ResolvedRoomPacks,
    },
    markdown::render_safe_matrix_html_with_mentions,
    protocol::{BackendEffect, BackendEvent, CoreCommand, CoreEvent, ReduceOutcome},
    soundboard_pack::{
        resolve_soundboard_for_room, validate_soundboard_audio_mime, ResolvedRoomSoundboard,
        SoundboardPack, MAX_SOUNDBOARD_UPLOAD_BYTES,
    },
};

pub const REMOTE_TYPING_EXPIRY_TTL: Duration = Duration::from_secs(35);
/// Maximum number of events retained in the active room's live timeline before
/// trimming the oldest non-protected items from the front.
pub const MAX_ACTIVE_TIMELINE_ITEMS: usize = 1000;
/// Generous active-room retention cap when the user has explicitly paginated backward
/// into older history so newly requested history pages are not immediately evicted.
pub const MAX_ACTIVE_HISTORY_BROWSE_ITEMS: usize = 5_000;
/// Number of recently visited inactive rooms whose trimmed timelines stay warm.
pub const MAX_WARM_INACTIVE_TIMELINES: usize = 5;
/// Number of newest items retained when trimming an inactive warm timeline.
pub const INACTIVE_TIMELINE_KEEP_ITEMS: usize = 100;
/// Backward pagination page size used when reloading an evicted room timeline.
pub const EVICTED_TIMELINE_RELOAD_LIMIT: u16 = 50;
pub const INCOMING_CALL_DEFAULT_LIFETIME_MS: u64 = 60_000;
pub const MAX_CALL_MEMBER_FUTURE_SKEW_MS: u64 = 30_000;
pub const MAX_CALL_NOTIFICATION_SENDER_TS_SKEW_MS: u64 = 20_000;
pub const MSC4075_RTC_NOTIFICATION_EVENT_TYPE: &str = "org.matrix.msc4075.rtc.notification";
pub const STABLE_RTC_NOTIFICATION_EVENT_TYPE: &str = "m.rtc.notification";
pub const LEGACY_CALL_NOTIFY_EVENT_TYPE: &str = "m.call.notify";
pub const MSC4310_RTC_DECLINE_EVENT_TYPE: &str = "org.matrix.msc4310.rtc.decline";
pub const STABLE_RTC_DECLINE_EVENT_TYPE: &str = "m.rtc.decline";
pub const RATRIX_CALL_SUMMARY_FIELD: &str = "ratrix.call_summary";

/// Maximum answered incoming-call notification IDs retained in memory to prevent
/// stale sync replays or races from marking an answered call as missed.
const MAX_ANSWERED_CALL_NOTIFICATIONS: usize = 256;

/// Ranks call-notice states so higher-specificity states never downgrade to lower ones.
#[inline]
const fn call_notice_rank(kind: CallNoticeKind) -> u8 {
    match kind {
        CallNoticeKind::Missed => 0,
        CallNoticeKind::Cancelled => 1,
        CallNoticeKind::Declined => 2,
        CallNoticeKind::Ended => 3,
    }
}

/// Returns `true` when `event_id` is a transient synthetic call-notice ID (`$...:call`,
/// `$...:call:...`, or `$call-declined-...`) rather than a real persisted Matrix event ID.
#[inline]
fn is_synthetic_call_notice_id(event_id: &str) -> bool {
    let trimmed = event_id.trim();
    trimmed.ends_with(":call")
        || trimmed.contains(":call:")
        || trimmed.starts_with("$call-declined-")
}

/// Returns `true` when a persisted `CallNoticeKind::Ended` summary at `ended_ts_ms`
/// (with optional `duration_secs`) covers an earlier call notice timestamp `notice_ts_ms`
/// (e.g. a ring at `T=0` followed by a 15-minute call ending at `T=905s`).
#[inline]
pub(crate) fn persisted_ended_covers_call_notice(
    ended_ts_ms: u64,
    duration_secs: Option<u64>,
    notice_ts_ms: u64,
) -> bool {
    if ended_ts_ms == 0 || notice_ts_ms == 0 {
        return false;
    }
    if let Some(dur) = duration_secs {
        let call_start_ms = ended_ts_ms.saturating_sub(dur.saturating_mul(1_000));
        notice_ts_ms >= call_start_ms.saturating_sub(90_000)
            && notice_ts_ms <= ended_ts_ms.saturating_add(5_000)
    } else {
        ended_ts_ms >= notice_ts_ms && ended_ts_ms <= notice_ts_ms.saturating_add(360_000)
    }
}

/// Formats a Unix millisecond timestamp as `HH:MM:SS` (UTC).
#[inline]
pub fn format_utc_hms_ms(timestamp_ms: u64) -> String {
    let total_secs = timestamp_ms / 1000;
    let hours = (total_secs / 3600) % 24;
    let mins = (total_secs / 60) % 60;
    let secs = total_secs % 60;
    format!("{hours:02}:{mins:02}:{secs:02}")
}

/// Builds a deterministic [`TimelineEventItem`] carrying [`TimelinePayload::SystemCallNotice`].
#[allow(clippy::too_many_arguments)]
pub fn build_call_notice_timeline_item(
    event_id: String,
    room_id: String,
    sender: String,
    sender_display_name: Option<String>,
    timestamp_ms: u64,
    kind: CallNoticeKind,
    caller_mxid: String,
    caller_display_name: Option<String>,
    duration_secs: Option<u64>,
    notification_event_id: Option<String>,
) -> TimelineEventItem {
    TimelineEventItem {
        event_id,
        room_id,
        sender,
        sender_display_name,
        timestamp_ms,
        formatted_time: format_utc_hms_ms(timestamp_ms),
        payload: TimelinePayload::SystemCallNotice {
            kind,
            caller_mxid,
            caller_display_name,
            duration_secs,
            notification_event_id,
        },
        in_reply_to: None,
        thread_root_id: None,
        thread_summary: None,
        reactions: Vec::new(),
        is_encrypted: false,
        delivery: DeliveryState::Sent,
        is_edited: false,
        latest_edit_ts_ms: None,
    }
}

/// Current wall-clock time as milliseconds since Unix epoch.
#[inline]
pub fn current_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// MSC4075 notification delivery mode (`ring` for 1:1 DMs, `notification` for group rooms).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CallNotificationType {
    Ring,
    Notify,
}

/// Maximum stale self `call.member` retractions performed during a single startup/reconnect sweep.
pub const MAX_STARTUP_SELF_ZOMBIE_RETRACTIONS: usize = 16;

/// Minimum single-shot wake-up delay (ms) for call-member / incoming-call expiry pruning so
/// already-due entries never spin in a busy loop.
pub const MIN_CALL_EXPIRY_WAKEUP_DELAY_MS: u64 = 1_000;

/// Selects joined room IDs containing a live/hydrated `call.member` record belonging to our own
/// `(local_user_id, local_device_id)` when no local RTC call is active (`active_local_call_room_id`
/// is `None`).
///
/// Bounded to [`MAX_STARTUP_SELF_ZOMBIE_RETRACTIONS`], never selects other users or other devices,
/// and returns empty whenever a local call is already active.
pub fn select_stale_self_call_member_rooms(
    active_call_members: &BTreeMap<String, Vec<ActiveCallMember>>,
    local_user_id: &str,
    local_device_id: &str,
    active_local_call_room_id: Option<&str>,
) -> Vec<String> {
    if active_local_call_room_id.is_some() {
        return Vec::new();
    }
    let uid = local_user_id.trim();
    let did = local_device_id.trim();
    if uid.is_empty() || did.is_empty() {
        return Vec::new();
    }
    let mut rooms = Vec::new();
    for (room_id, members) in active_call_members {
        if members
            .iter()
            .any(|m| m.user_id == uid && m.device_id == did)
        {
            rooms.push(room_id.clone());
            if rooms.len() >= MAX_STARTUP_SELF_ZOMBIE_RETRACTIONS {
                break;
            }
        }
    }
    rooms
}

/// Computes the single-shot sleep deadline `(deadline_ms, sleep_duration)` targeting the earliest
/// expiring call member or incoming call in `state` relative to `now_ms`.
///
/// Returns `None` when no active call members or incoming calls exist so the actor disarms its
/// timer completely (`0` idle wake-ups). Clamps the sleep duration to at least
/// [`MIN_CALL_EXPIRY_WAKEUP_DELAY_MS`] (`1 s`).
pub fn compute_next_call_expiry_wakeup(
    state: &AppState,
    now_ms: u64,
) -> Option<(u64, std::time::Duration)> {
    let deadline_ms = state.next_call_expiry_deadline_ms()?;
    let delay_ms = deadline_ms
        .saturating_sub(now_ms)
        .max(MIN_CALL_EXPIRY_WAKEUP_DELAY_MS);
    Some((deadline_ms, std::time::Duration::from_millis(delay_ms)))
}

/// Active deduplicated `m.call.member` / `org.matrix.msc3401.call.member` / `m.rtc.member` participant record.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActiveCallMember {
    pub user_id: String,
    pub device_id: String,
    pub created_ts_ms: u64,
    pub expires_ms: u64,
    #[serde(default)]
    pub display_name: Option<String>,
    #[serde(default)]
    pub avatar_url: Option<String>,
}

impl ActiveCallMember {
    /// Returns `true` when this membership has not passed its `created_ts_ms + expires_ms` TTL.
    #[inline]
    pub fn is_live_at(&self, now_ms: u64) -> bool {
        self.expires_ms > 0 && now_ms <= self.created_ts_ms.saturating_add(self.expires_ms)
    }
}

/// Raw `m.call.member` membership candidate prior to validation and deduplication.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActiveCallMemberCandidate {
    pub sender: String,
    pub device_id: String,
    pub is_room_call: bool,
    pub origin_ts_ms: u64,
    pub client_created_ts_ms: Option<u64>,
    pub expires_ms: u64,
}

/// Active incoming MSC4075 / legacy `m.call.notify` call prompt tracked by [`AppState`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IncomingCallState {
    pub event_id: String,
    pub room_id: String,
    pub room_name: String,
    pub is_direct: bool,
    pub caller_user_id: String,
    pub caller_display_name: String,
    pub notification_type: CallNotificationType,
    pub received_ts_ms: u64,
    pub expires_at_ms: u64,
    pub silenced: bool,
}

/// Validates, filters (`is_room_call`, expired, forged future timestamps), and deduplicates
/// MatrixRTC call members by `(sender, device_id)`.
pub fn deduplicate_active_call_members(
    candidates: &[ActiveCallMemberCandidate],
    now_ms: u64,
) -> Vec<ActiveCallMember> {
    let max_allowed_ts = now_ms.saturating_add(MAX_CALL_MEMBER_FUTURE_SKEW_MS);
    let mut deduped: BTreeMap<(String, String), ActiveCallMember> = BTreeMap::new();

    for cand in candidates {
        if !cand.is_room_call || cand.expires_ms == 0 {
            continue;
        }
        let sender = cand.sender.trim();
        let device_id = cand.device_id.trim();
        if sender.is_empty() || device_id.is_empty() {
            continue;
        }
        if cand
            .client_created_ts_ms
            .is_some_and(|ts| ts > max_allowed_ts)
        {
            continue;
        }
        if cand.origin_ts_ms > max_allowed_ts {
            continue;
        }
        let effective_ts = if cand.origin_ts_ms > 0 {
            cand.origin_ts_ms
        } else {
            match cand.client_created_ts_ms {
                Some(ts) if ts > 0 => ts,
                _ => continue,
            }
        };
        if now_ms > effective_ts.saturating_add(cand.expires_ms) {
            continue;
        }

        let key = (sender.to_owned(), device_id.to_owned());
        let replace = match deduped.get(&key) {
            Some(existing) => effective_ts > existing.created_ts_ms,
            None => true,
        };
        if replace {
            deduped.insert(
                key,
                ActiveCallMember {
                    user_id: sender.to_owned(),
                    device_id: device_id.to_owned(),
                    created_ts_ms: effective_ts,
                    expires_ms: cand.expires_ms,
                    display_name: None,
                    avatar_url: None,
                },
            );
        }
    }

    let mut out: Vec<ActiveCallMember> = deduped.into_values().collect();
    out.sort_by(|a, b| {
        a.created_ts_ms
            .cmp(&b.created_ts_ms)
            .then_with(|| a.user_id.cmp(&b.user_id))
            .then_with(|| a.device_id.cmp(&b.device_id))
    });
    out
}

/// Deduplicates multi-device users into one deterministic [`ActiveCallMember`] per unique
/// `user_id` without wall-clock expiry filtering (for pure deterministic reducers).
pub fn deduplicate_active_call_users_unfiltered(
    members: &[ActiveCallMember],
) -> Vec<ActiveCallMember> {
    let mut by_user: BTreeMap<String, ActiveCallMember> = BTreeMap::new();
    for member in members {
        let uid = member.user_id.trim();
        if uid.is_empty() {
            continue;
        }
        match by_user.get_mut(uid) {
            Some(existing) => {
                if member.created_ts_ms < existing.created_ts_ms {
                    existing.created_ts_ms = member.created_ts_ms;
                    existing.device_id = member.device_id.clone();
                }
                let existing_end = existing.created_ts_ms.saturating_add(existing.expires_ms);
                let cand_end = member.created_ts_ms.saturating_add(member.expires_ms);
                if cand_end > existing_end {
                    existing.expires_ms = cand_end.saturating_sub(existing.created_ts_ms);
                }
                if existing.display_name.is_none() && member.display_name.is_some() {
                    existing.display_name = member.display_name.clone();
                }
                if existing.avatar_url.is_none() && member.avatar_url.is_some() {
                    existing.avatar_url = member.avatar_url.clone();
                }
            }
            None => {
                by_user.insert(uid.to_owned(), member.clone());
            }
        }
    }
    let mut out: Vec<ActiveCallMember> = by_user.into_values().collect();
    out.sort_by(|a, b| {
        a.created_ts_ms
            .cmp(&b.created_ts_ms)
            .then_with(|| a.user_id.cmp(&b.user_id))
    });
    out
}

/// Filters out expired call memberships at `now_ms` and deduplicates multi-device users into
/// one deterministic [`ActiveCallMember`] per unique `user_id` (ordered by earliest join time).
pub fn deduplicate_active_call_users(
    members: &[ActiveCallMember],
    now_ms: u64,
) -> Vec<ActiveCallMember> {
    let live: Vec<ActiveCallMember> = members
        .iter()
        .filter(|m| m.is_live_at(now_ms))
        .cloned()
        .collect();
    deduplicate_active_call_users_unfiltered(&live)
}

/// Computes the MSC4075 expiration timestamp in ms, preferring `origin_server_ts` if
/// `sender_ts` diverges by more than 20s and clamping `lifetime_ms` to 60s max.
pub fn compute_msc4075_expiration_ms(
    origin_ts_ms: u64,
    sender_ts_ms: Option<u64>,
    lifetime_ms: u64,
) -> u64 {
    let clamped_lifetime = lifetime_ms.clamp(1_000, INCOMING_CALL_DEFAULT_LIFETIME_MS);
    let start_ts = match (origin_ts_ms, sender_ts_ms) {
        (origin, Some(sender)) if origin > 0 => {
            if sender.abs_diff(origin) <= MAX_CALL_NOTIFICATION_SENDER_TS_SKEW_MS {
                sender
            } else {
                origin
            }
        }
        (origin, None) => origin,
        (_, Some(sender)) => sender,
    };
    start_ts.saturating_add(clamped_lifetime)
}

/// Origin ranking bucket for in-memory Space invite candidates.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum SpaceInviteCandidateSource {
    DmFriend,
    SharedRoom,
}

/// Deduplicated friend or known-contact candidate for inviting to a Space.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpaceInviteCandidate {
    pub user_id: String,
    pub display_name: String,
    pub avatar_url: Option<String>,
    pub source: SpaceInviteCandidateSource,
}

/// Complete immutable-friendly UI state snapshot owned and reduced by `ratrix-core`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppState {
    pub layout: LayoutMode,
    pub system: SystemSettings,
    pub cache: CacheSettings,
    pub cache_stats: CacheStats,
    pub auth: AuthState,
    #[serde(default)]
    pub auth_discovery: Option<HomeserverAuthDiscovery>,
    #[serde(default)]
    pub oauth_generation: u64,
    pub sync: SyncLifecycle,
    pub e2ee: E2eeBannerState,
    pub session_verified: bool,
    #[serde(default)]
    pub recovery_state: RecoveryState,
    #[serde(default)]
    pub recovery_status: RecoveryStatusSnapshot,
    #[serde(default)]
    pub recovery_busy: bool,
    #[serde(default)]
    pub recovery_banner_dismissed: bool,
    #[serde(default)]
    pub forward_state: ForwardMessageState,
    #[serde(default)]
    pub public_rooms: PublicRoomDirectoryState,
    #[serde(default)]
    pub room_key_backup: RoomKeyBackupState,
    #[serde(with = "crate::arc_serde")]
    pub spaces: Arc<Vec<SpaceItem>>,
    #[serde(default)]
    pub space_topics: BTreeMap<String, String>,
    #[serde(default)]
    pub space_avatars: BTreeMap<String, String>,
    #[serde(default)]
    pub room_avatars: BTreeMap<String, String>,
    #[serde(default)]
    pub space_unjoined_rooms: BTreeMap<String, Vec<SpaceChildPreview>>,
    #[serde(default)]
    pub space_settings: Option<SpaceSettingsSnapshot>,
    #[serde(default)]
    pub last_space_cascade_report: Option<SpaceCascadeReport>,
    #[serde(default)]
    pub last_bulk_redact_report: Option<BulkRedactReport>,
    #[serde(with = "crate::arc_serde")]
    pub rooms: Arc<Vec<RoomItem>>,
    #[serde(default)]
    pub dm_peer_statuses: BTreeMap<String, DmPeerStatus>,
    #[serde(default, with = "crate::arc_serde::map_arc")]
    pub room_members: Arc<BTreeMap<String, Arc<RoomMembersSnapshot>>>,
    #[serde(default)]
    pub loading_members_room_id: Option<String>,
    #[serde(default, with = "crate::arc_serde::map_arc")]
    pub room_settings: Arc<BTreeMap<String, Arc<RoomSettingsSnapshot>>>,
    #[serde(default)]
    pub loading_room_settings_id: Option<String>,
    #[serde(default)]
    pub room_settings_last_error: Option<String>,
    #[serde(default)]
    pub pending_invites: Vec<PendingInvite>,
    #[serde(default)]
    pub knocked_room_ids: BTreeSet<String>,
    #[serde(default)]
    pub pending_knock_prompt: Option<PendingKnockPrompt>,
    #[serde(default)]
    pub user_search_query: String,
    #[serde(default)]
    pub user_search_results: Vec<UserSearchResult>,
    #[serde(default)]
    pub user_search_loading: bool,
    #[serde(with = "crate::arc_serde::map_arc")]
    pub timelines: Arc<BTreeMap<String, Arc<RoomTimelineState>>>,
    #[serde(with = "crate::arc_serde::map")]
    pub room_image_packs: Arc<BTreeMap<String, BTreeMap<String, ImagePack>>>,
    #[serde(with = "crate::arc_serde::map")]
    pub account_image_packs: Arc<BTreeMap<String, ImagePack>>,
    pub account_pack_rooms: BTreeMap<String, BTreeSet<String>>,
    #[serde(default, with = "crate::arc_serde::map")]
    pub room_soundboards: Arc<BTreeMap<String, BTreeMap<String, SoundboardPack>>>,
    #[serde(default)]
    pub account_soundboard_rooms: BTreeMap<String, BTreeSet<String>>,
    #[serde(default)]
    pub typing_users: BTreeMap<String, Vec<TypingUser>>,
    #[serde(default, with = "crate::arc_serde::map_arc")]
    pub room_read_states: Arc<BTreeMap<String, Arc<RoomReadState>>>,
    #[serde(default)]
    pub room_search: Option<RoomSearchState>,
    #[serde(default, with = "crate::arc_serde::map_arc")]
    pub room_pinned_messages: Arc<BTreeMap<String, Arc<RoomPinnedSnapshot>>>,
    #[serde(default)]
    pub loading_pinned_room_id: Option<String>,
    #[serde(skip)]
    pub pending_pin_ops: BTreeMap<(String, String), bool>,
    #[serde(skip)]
    pub room_pin_errors: BTreeMap<String, String>,
    #[serde(default)]
    pub room_notification_modes: BTreeMap<String, RoomNotificationMode>,
    #[serde(default)]
    pub room_drafts: BTreeMap<String, RoomDraft>,
    #[serde(default)]
    pub account_profile: Option<AccountProfileSnapshot>,
    #[serde(default)]
    pub account_avatar_last_error: Option<String>,
    #[serde(default)]
    pub account_devices: Vec<AccountDeviceItem>,
    #[serde(default)]
    pub loading_account_devices: bool,
    #[serde(default)]
    pub ignored_users: Vec<String>,
    #[serde(default)]
    pub user_status: SelectableUserStatus,
    #[serde(default)]
    pub user_presence: HashMap<String, UserPresenceStatus>,
    #[serde(default)]
    pub active_call_members: BTreeMap<String, Vec<ActiveCallMember>>,
    #[serde(default)]
    pub incoming_call: Option<IncomingCallState>,
    pub active_space_id: String,
    pub active_room_id: String,
    pub active_thread_root_id: Option<String>,
    pub active_reply_to_id: Option<String>,
    pub verification: Option<VerificationSession>,
    #[serde(default)]
    pub active_verification: Option<ActiveVerificationState>,
    pub right_chat_drawer_open: bool,
    pub mic_muted: bool,
    pub deafened: bool,
    pub last_error: Option<String>,
    #[serde(default)]
    pub has_received_topology: bool,
    #[serde(default)]
    pub timeline_loading_room_id: Option<String>,
    #[serde(default)]
    pub pending_action_status: Option<String>,
    #[serde(default)]
    pub loading_toast_dismissed: bool,
    #[serde(default)]
    last_raw_loading_status: Option<String>,
    #[serde(default)]
    pending_select_space_id: Option<String>,
    #[serde(default, skip)]
    pending_select_room: Option<(String, Option<String>)>,
    #[serde(default, skip)]
    pending_room_parent_space: Option<String>,
    #[serde(default, skip)]
    leaving_room_ids: BTreeSet<String>,
    #[serde(default, skip)]
    local_typing_room_id: Option<String>,
    #[serde(default, skip)]
    typing_updated_at: BTreeMap<String, Instant>,
    /// Most-recently-visited room IDs (newest first) for inactive timeline bounds.
    #[serde(default, skip)]
    room_lru: Vec<String>,
    /// Rooms whose cached timeline was evicted and must reload on next selection.
    #[serde(default, skip)]
    evicted_timeline_rooms: BTreeSet<String>,
    /// Active rooms where the user explicitly paginated backward into older history,
    /// allowing retention up to `MAX_ACTIVE_HISTORY_BROWSE_ITEMS` until room switch/eviction.
    #[serde(default, skip)]
    history_browse_rooms: BTreeSet<String>,
    /// Canonical `origin_server_ts` of the currently ringing `incoming_call`, kept alongside
    /// `incoming_call` so live missed-call notices use the exact same timestamp as history backfill.
    #[serde(default, skip)]
    incoming_call_origin_ts_ms: Option<u64>,
    /// Bounded set of incoming-call notification IDs answered/joined by the local user so
    /// subsequent expiry races or sync replays can never mark an answered call as missed.
    #[serde(default, skip)]
    answered_call_notification_ids: BTreeSet<String>,
}

impl Default for AppState {
    fn default() -> Self {
        Self::offline_shell()
    }
}

impl AppState {
    /// Constructs an empty logged-out `AppState` ready for `Login` or `RestoreSession`.
    pub fn empty_logged_out() -> Self {
        Self {
            layout: LayoutMode::LayoutA,
            system: SystemSettings::default(),
            cache: CacheSettings::default(),
            cache_stats: CacheStats::default(),
            auth: AuthState::LoggedOut,
            auth_discovery: None,
            oauth_generation: 0,
            sync: SyncLifecycle::Offline,
            e2ee: E2eeBannerState::Offline,
            session_verified: false,
            recovery_state: RecoveryState::Unknown,
            recovery_status: RecoveryStatusSnapshot::default(),
            recovery_busy: false,
            recovery_banner_dismissed: false,
            forward_state: ForwardMessageState::default(),
            public_rooms: PublicRoomDirectoryState::default(),
            room_key_backup: RoomKeyBackupState::default(),
            spaces: Arc::new(Vec::new()),
            space_topics: BTreeMap::new(),
            space_avatars: BTreeMap::new(),
            room_avatars: BTreeMap::new(),
            space_unjoined_rooms: BTreeMap::new(),
            space_settings: None,
            last_space_cascade_report: None,
            last_bulk_redact_report: None,
            rooms: Arc::new(Vec::new()),
            dm_peer_statuses: BTreeMap::new(),
            room_members: Arc::new(BTreeMap::new()),
            loading_members_room_id: None,
            room_settings: Arc::new(BTreeMap::new()),
            loading_room_settings_id: None,
            room_settings_last_error: None,
            pending_invites: Vec::new(),
            knocked_room_ids: BTreeSet::new(),
            pending_knock_prompt: None,
            user_search_query: String::new(),
            user_search_results: Vec::new(),
            user_search_loading: false,
            timelines: Arc::new(BTreeMap::new()),
            room_image_packs: Arc::new(BTreeMap::new()),
            account_image_packs: Arc::new(BTreeMap::new()),
            account_pack_rooms: BTreeMap::new(),
            room_soundboards: Arc::new(BTreeMap::new()),
            account_soundboard_rooms: BTreeMap::new(),
            typing_users: BTreeMap::new(),
            room_read_states: Arc::new(BTreeMap::new()),
            room_search: None,
            room_pinned_messages: Arc::new(BTreeMap::new()),
            loading_pinned_room_id: None,
            pending_pin_ops: BTreeMap::new(),
            room_pin_errors: BTreeMap::new(),
            room_notification_modes: BTreeMap::new(),
            room_drafts: BTreeMap::new(),
            account_profile: None,
            account_avatar_last_error: None,
            account_devices: Vec::new(),
            loading_account_devices: false,
            ignored_users: Vec::new(),
            user_status: SelectableUserStatus::Online,
            user_presence: HashMap::new(),
            active_call_members: BTreeMap::new(),
            incoming_call: None,
            active_space_id: String::new(),
            active_room_id: String::new(),
            active_thread_root_id: None,
            active_reply_to_id: None,
            verification: None,
            active_verification: None,
            right_chat_drawer_open: true,
            mic_muted: false,
            deafened: false,
            last_error: None,
            has_received_topology: false,
            timeline_loading_room_id: None,
            pending_action_status: None,
            loading_toast_dismissed: false,
            last_raw_loading_status: None,
            pending_select_space_id: None,
            pending_select_room: None,
            pending_room_parent_space: None,
            leaving_room_ids: BTreeSet::new(),
            local_typing_room_id: None,
            typing_updated_at: BTreeMap::new(),
            room_lru: Vec::new(),
            evicted_timeline_rooms: BTreeSet::new(),
            history_browse_rooms: BTreeSet::new(),
            incoming_call_origin_ts_ms: None,
            answered_call_notification_ids: BTreeSet::new(),
        }
    }

    /// Constructs the deterministic offline shell state (with placeholder preview channels
    /// replaced automatically upon `SessionEstablished` / `TopologyUpdated`).
    pub fn offline_shell() -> Self {
        let spaces = vec![
            SpaceItem {
                id: "space-ratrix".to_owned(),
                code: "RX".to_owned(),
                name: "RATRIX LABS".to_owned(),
                child_room_ids: vec![
                    "room-general".to_owned(),
                    "room-architecture".to_owned(),
                    "room-studio-voice".to_owned(),
                    "room-stream-stage".to_owned(),
                ],
                is_synthetic_dm_bucket: false,
            },
            SpaceItem {
                id: "space-systems".to_owned(),
                code: "SY".to_owned(),
                name: "SYSTEMS & CODECS".to_owned(),
                child_room_ids: vec!["room-pipewire".to_owned(), "room-bench-voice".to_owned()],
                is_synthetic_dm_bucket: false,
            },
            SpaceItem {
                id: "space-selfhost".to_owned(),
                code: "SH".to_owned(),
                name: "SELFHOST NODE".to_owned(),
                child_room_ids: vec!["room-synapse".to_owned()],
                is_synthetic_dm_bucket: false,
            },
        ];

        let rooms = vec![
            RoomItem {
                id: "room-general".to_owned(),
                space_id: "space-ratrix".to_owned(),
                name: "general".to_owned(),
                topic: "Pure monochrome GPUI shell — awaiting Matrix login".to_owned(),
                kind: RoomKind::Text,
                is_direct: false,
                dm_peer_mxid: None,
                is_encrypted: true,
                is_invited: false,
                unread_count: 0,
                active_participants: 0,
                last_activity_ts: None,
            },
            RoomItem {
                id: "room-architecture".to_owned(),
                space_id: "space-ratrix".to_owned(),
                name: "architecture".to_owned(),
                topic: "Tokio background actor <-> GPUI foreground executor via bounded flume"
                    .to_owned(),
                kind: RoomKind::Text,
                is_direct: false,
                dm_peer_mxid: None,
                is_encrypted: true,
                is_invited: false,
                unread_count: 0,
                active_participants: 0,
                last_activity_ts: None,
            },
            RoomItem {
                id: "room-studio-voice".to_owned(),
                space_id: "space-ratrix".to_owned(),
                name: "studio-voice".to_owned(),
                topic: "48 kHz Opus Studio/Pure voice room".to_owned(),
                kind: RoomKind::Voice,
                is_direct: false,
                dm_peer_mxid: None,
                is_encrypted: true,
                is_invited: false,
                unread_count: 0,
                active_participants: 0,
                last_activity_ts: None,
            },
            RoomItem {
                id: "room-stream-stage".to_owned(),
                space_id: "space-ratrix".to_owned(),
                name: "screenshare-stage".to_owned(),
                topic: "Wayland PipeWire / WGC hardware-encoded stream stage".to_owned(),
                kind: RoomKind::Voice,
                is_direct: false,
                dm_peer_mxid: None,
                is_encrypted: true,
                is_invited: false,
                unread_count: 0,
                active_participants: 0,
                last_activity_ts: None,
            },
            RoomItem {
                id: "room-pipewire".to_owned(),
                space_id: "space-systems".to_owned(),
                name: "pipewire-vaapi".to_owned(),
                topic: "Linux Wayland portal + VA-API / NVENC encoder notes".to_owned(),
                kind: RoomKind::Text,
                is_direct: false,
                dm_peer_mxid: None,
                is_encrypted: true,
                is_invited: false,
                unread_count: 0,
                active_participants: 0,
                last_activity_ts: None,
            },
            RoomItem {
                id: "room-bench-voice".to_owned(),
                space_id: "space-systems".to_owned(),
                name: "codec-bench".to_owned(),
                topic: "AV1 / VP9 / H.264 telemetry testing room".to_owned(),
                kind: RoomKind::Voice,
                is_direct: false,
                dm_peer_mxid: None,
                is_encrypted: true,
                is_invited: false,
                unread_count: 0,
                active_participants: 0,
                last_activity_ts: None,
            },
            RoomItem {
                id: "room-synapse".to_owned(),
                space_id: "space-selfhost".to_owned(),
                name: "synapse-livekit".to_owned(),
                topic: "Self-hosted Synapse + lk-jwt-service + LiveKit SFU deployment".to_owned(),
                kind: RoomKind::Text,
                is_direct: false,
                dm_peer_mxid: None,
                is_encrypted: true,
                is_invited: false,
                unread_count: 0,
                active_participants: 0,
                last_activity_ts: None,
            },
        ];

        let mut timelines = BTreeMap::new();
        timelines.insert(
            "room-general".to_owned(),
            Arc::new(RoomTimelineState {
                items: vec![
                    Self::seed_msg(
                        "msg-1",
                        "room-general",
                        1,
                        "20:00:01",
                        "@system:offline",
                        "Ratrix shell initialized. Authenticate via CoreCommand::Login to start Matrix Sliding Sync.",
                    ),
                    Self::seed_msg(
                        "msg-2",
                        "room-general",
                        2,
                        "20:00:04",
                        "@architect:offline",
                        "Every surface, border, and glyph uses neutral R == G == B tokens from ratrix-theme.",
                    ),
                    Self::seed_msg(
                        "msg-3",
                        "room-general",
                        3,
                        "20:00:09",
                        "@operator:offline",
                        "Open [SETTINGS] in the top bar or [CFG] in the bottom rail to switch live between Layouts A, B, and C.",
                    ),
                ],
                has_more_back: false,
                loading_back: false,
                pending_edits: BTreeMap::new(),
            }),
        );

        Self {
            layout: LayoutMode::LayoutA,
            system: SystemSettings::default(),
            cache: CacheSettings::default(),
            cache_stats: CacheStats::default(),
            auth: AuthState::LoggedOut,
            auth_discovery: None,
            oauth_generation: 0,
            sync: SyncLifecycle::Offline,
            e2ee: E2eeBannerState::Offline,
            session_verified: false,
            recovery_state: RecoveryState::Unknown,
            recovery_status: RecoveryStatusSnapshot::default(),
            recovery_busy: false,
            recovery_banner_dismissed: false,
            forward_state: ForwardMessageState::default(),
            public_rooms: PublicRoomDirectoryState::default(),
            room_key_backup: RoomKeyBackupState::default(),
            spaces: Arc::new(spaces),
            space_topics: BTreeMap::new(),
            space_avatars: BTreeMap::new(),
            room_avatars: BTreeMap::new(),
            space_unjoined_rooms: BTreeMap::new(),
            space_settings: None,
            last_space_cascade_report: None,
            last_bulk_redact_report: None,
            rooms: Arc::new(rooms),
            dm_peer_statuses: BTreeMap::new(),
            room_members: Arc::new(BTreeMap::new()),
            loading_members_room_id: None,
            room_settings: Arc::new(BTreeMap::new()),
            loading_room_settings_id: None,
            room_settings_last_error: None,
            pending_invites: Vec::new(),
            knocked_room_ids: BTreeSet::new(),
            pending_knock_prompt: None,
            user_search_query: String::new(),
            user_search_results: Vec::new(),
            user_search_loading: false,
            timelines: Arc::new(timelines),
            room_image_packs: Arc::new(BTreeMap::new()),
            account_image_packs: Arc::new(BTreeMap::new()),
            account_pack_rooms: BTreeMap::new(),
            room_soundboards: Arc::new(BTreeMap::new()),
            account_soundboard_rooms: BTreeMap::new(),
            typing_users: BTreeMap::new(),
            room_read_states: Arc::new(BTreeMap::new()),
            room_search: None,
            room_pinned_messages: Arc::new(BTreeMap::new()),
            loading_pinned_room_id: None,
            pending_pin_ops: BTreeMap::new(),
            room_pin_errors: BTreeMap::new(),
            room_notification_modes: BTreeMap::new(),
            room_drafts: BTreeMap::new(),
            account_profile: None,
            account_avatar_last_error: None,
            account_devices: Vec::new(),
            loading_account_devices: false,
            ignored_users: Vec::new(),
            user_status: SelectableUserStatus::Online,
            user_presence: HashMap::new(),
            active_call_members: BTreeMap::new(),
            incoming_call: None,
            active_space_id: "space-ratrix".to_owned(),
            active_room_id: "room-general".to_owned(),
            active_thread_root_id: None,
            active_reply_to_id: None,
            verification: None,
            active_verification: None,
            right_chat_drawer_open: true,
            mic_muted: false,
            deafened: false,
            last_error: None,
            has_received_topology: false,
            timeline_loading_room_id: None,
            pending_action_status: None,
            loading_toast_dismissed: false,
            last_raw_loading_status: None,
            pending_select_space_id: None,
            pending_select_room: None,
            pending_room_parent_space: None,
            leaving_room_ids: BTreeSet::new(),
            local_typing_room_id: None,
            typing_updated_at: BTreeMap::new(),
            room_lru: vec!["room-general".to_owned()],
            evicted_timeline_rooms: BTreeSet::new(),
            history_browse_rooms: BTreeSet::new(),
            incoming_call_origin_ts_ms: None,
            answered_call_notification_ids: BTreeSet::new(),
        }
    }

    fn seed_msg(
        id: &str,
        room_id: &str,
        ts: u64,
        time_str: &str,
        sender: &str,
        body: &str,
    ) -> TimelineEventItem {
        TimelineEventItem {
            event_id: id.to_owned(),
            room_id: room_id.to_owned(),
            sender: sender.to_owned(),
            sender_display_name: None,
            timestamp_ms: ts,
            formatted_time: time_str.to_owned(),
            payload: TimelinePayload::Text {
                body: body.to_owned(),
                inline_emotes: BTreeMap::new(),
            },
            in_reply_to: None,
            thread_root_id: None,
            thread_summary: None,
            reactions: Vec::new(),
            is_encrypted: false,
            delivery: DeliveryState::Sent,
            is_edited: false,
            latest_edit_ts_ms: None,
        }
    }

    pub fn active_space(&self) -> Option<&SpaceItem> {
        self.spaces.iter().find(|s| s.id == self.active_space_id)
    }

    pub fn space_topic(&self, space_id: &str) -> Option<&str> {
        self.space_topics.get(space_id).map(String::as_str)
    }

    pub fn space_avatar_url(&self, space_id: &str) -> Option<&str> {
        self.space_settings_for(space_id)
            .and_then(|s| s.avatar_url.as_deref())
            .or_else(|| self.space_avatars.get(space_id).map(String::as_str))
            .map(str::trim)
            .filter(|u| u.starts_with("mxc://"))
    }

    pub fn room_avatar_url(&self, room_id: &str) -> Option<&str> {
        self.room_settings_for(room_id)
            .and_then(|s| s.avatar_url.as_deref())
            .or_else(|| self.room_avatars.get(room_id).map(String::as_str))
            .map(str::trim)
            .filter(|u| u.starts_with("mxc://"))
    }

    pub fn dm_peer_status(&self, room_id: &str) -> Option<DmPeerStatus> {
        self.dm_peer_statuses.get(room_id).copied()
    }

    pub fn room_members_for(&self, room_id: &str) -> Option<&RoomMembersSnapshot> {
        self.room_members.get(room_id).map(Arc::as_ref)
    }

    pub fn room_settings_for(&self, room_id: &str) -> Option<&RoomSettingsSnapshot> {
        self.room_settings.get(room_id).map(Arc::as_ref)
    }

    pub fn space_settings_for(&self, space_id: &str) -> Option<&SpaceSettingsSnapshot> {
        self.space_settings
            .as_ref()
            .filter(|s| s.space_id == space_id)
    }

    /// Returns `true` when the local user has sufficient power level to send messages
    /// in `room_id` (`effective_pl >= events_default` or Room v12+ privileged creator).
    ///
    /// Defaults to `true` before power levels have been fetched for the room.
    pub fn can_send_messages_in_room(&self, room_id: &str) -> bool {
        if let Some(snap) = self.room_members.get(room_id) {
            return snap.can_local_send_messages();
        }
        if let Some(snap) = self.room_settings.get(room_id) {
            return is_privileged_creator_power_level(snap.local_power_level)
                || snap.local_power_level >= snap.power_levels.events_default;
        }
        true
    }

    /// Returns `true` when `room_id` is an already-joined room or Space.
    pub fn is_joined_room_or_space(&self, room_id: &str) -> bool {
        self.rooms.iter().any(|r| !r.is_invited && r.id == room_id)
            || self
                .spaces
                .iter()
                .any(|s| !s.is_synthetic_dm_bucket && s.id == room_id)
    }

    /// Validates both source event and target room eligibility before forwarding a message.
    pub fn validate_forward_request(
        &self,
        source_room_id: &str,
        event_id: &str,
        target_room_id: &str,
    ) -> Result<(), String> {
        if source_room_id.is_empty() || !source_room_id.starts_with('!') {
            return Err("Invalid source room ID.".to_owned());
        }
        if event_id.is_empty() || !event_id.starts_with('$') {
            return Err("Only delivered Matrix messages (`$...`) can be forwarded.".to_owned());
        }
        if target_room_id.is_empty() || !target_room_id.starts_with('!') {
            return Err("Choose a valid target room.".to_owned());
        }
        let Some(target_room) = self.rooms.iter().find(|r| r.id == target_room_id) else {
            return Err("Target room is not in your joined rooms list.".to_owned());
        };
        if target_room.is_invited {
            return Err("Cannot forward into a room you have not joined yet.".to_owned());
        }
        if self.leaving_room_ids.contains(target_room_id) {
            return Err("Cannot forward into a room you are leaving.".to_owned());
        }
        if !self.can_send_messages_in_room(target_room_id) {
            return Err("You do not have permission to send messages in that room.".to_owned());
        }
        if let Some(tl) = self.timelines.get(source_room_id) {
            if let Some(item) = tl.items.iter().find(|item| item.event_id == event_id) {
                validate_forward_source_item(item)?;
            }
        }
        Ok(())
    }

    /// Returns `true` when `room_id` is a known 1:1 Direct Message room (never a group room
    /// or Space voice channel).
    #[inline]
    pub fn is_direct_dm_room(&self, room_id: &str) -> bool {
        self.rooms
            .iter()
            .find(|r| r.id == room_id)
            .is_some_and(|r| r.is_direct && r.kind != RoomKind::Voice)
    }

    /// Returns `true` when `room_id` is present in topology and known to be a group room
    /// or Space voice channel (not a 1:1 DM).
    #[inline]
    fn is_known_non_dm_room(&self, room_id: &str) -> bool {
        self.rooms
            .iter()
            .find(|r| r.id == room_id)
            .is_some_and(|r| !r.is_direct || r.kind == RoomKind::Voice)
    }

    fn record_answered_call_notification(&mut self, notification_event_id: &str) {
        let trimmed = notification_event_id.trim();
        if trimmed.is_empty() {
            return;
        }
        if !self.answered_call_notification_ids.contains(trimmed)
            && self.answered_call_notification_ids.len() >= MAX_ANSWERED_CALL_NOTIFICATIONS
        {
            if let Some(oldest) = self.answered_call_notification_ids.iter().next().cloned() {
                self.answered_call_notification_ids.remove(&oldest);
            }
        }
        self.answered_call_notification_ids
            .insert(trimmed.to_owned());
    }

    /// Returns `true` only when `room_id` is a joined 1:1 DM where the local user still
    /// holds active room membership and permission to send regular room messages.
    pub fn can_send_call_summary(&self, room_id: &str) -> bool {
        let trimmed = room_id.trim();
        if trimmed.is_empty()
            || !matches!(self.auth, AuthState::LoggedIn(_))
            || self.leaving_room_ids.contains(trimmed)
        {
            return false;
        }
        let Some(room) = self.rooms.iter().find(|r| r.id == trimmed) else {
            return false;
        };
        if !room.is_direct || room.is_invited || room.kind == RoomKind::Voice {
            return false;
        }
        if let Some(snap) = self.room_members.get(trimmed) {
            if !snap.can_local_send_messages() {
                return false;
            }
            if let Some(local_uid) = self.auth.user_id() {
                if !snap.members.is_empty()
                    && !snap.members.iter().any(|m| {
                        m.user_id == local_uid && m.membership == RoomMemberMembership::Joined
                    })
                {
                    return false;
                }
            }
        }
        true
    }

    pub fn can_redact_others_in_room(&self, room_id: &str) -> bool {
        if let Some(snap) = self.room_members.get(room_id) {
            return snap.can_redact_others();
        }
        if let Some(snap) = self.room_settings.get(room_id) {
            return is_privileged_creator_power_level(snap.local_power_level)
                || snap.local_power_level >= snap.power_levels.redact;
        }
        false
    }

    /// Returns `true` when the local user has sufficient power level to trigger `@room`
    /// notifications in `room_id` (`notifications.room`). Always `false` in 1:1 DMs.
    pub fn can_notify_room(&self, room_id: &str) -> bool {
        if self.rooms.iter().any(|r| r.id == room_id && r.is_direct) {
            return false;
        }
        if let Some(snap) = self.room_members.get(room_id) {
            return snap.can_notify_room();
        }
        if let Some(snap) = self.room_settings.get(room_id) {
            return is_privileged_creator_power_level(snap.local_power_level)
                || snap.local_power_level >= snap.power_levels.notifications_room;
        }
        false
    }

    /// Returns `true` when `user_id` has sufficient power level to trigger `@room`
    /// notifications in `room_id` (`notifications.room`).
    pub fn can_user_notify_room(&self, room_id: &str, user_id: &str) -> bool {
        if let Some(snap) = self.room_members.get(room_id) {
            return snap.can_user_notify_room(user_id);
        }
        if let Some(snap) = self.room_settings.get(room_id) {
            if self.auth.user_id() == Some(user_id) {
                return is_privileged_creator_power_level(snap.local_power_level)
                    || snap.local_power_level >= snap.power_levels.notifications_room;
            }
            return snap.power_levels.users_default >= snap.power_levels.notifications_room;
        }
        false
    }

    /// Resolves known `user_id -> display_name` mappings for joined members of `room_id`
    /// for outbound HTML mention pills.
    pub fn mention_display_names_for_room(&self, room_id: &str) -> BTreeMap<String, String> {
        let mut names = BTreeMap::new();
        if let Some(snap) = self.room_members.get(room_id) {
            for m in &snap.members {
                if m.membership != RoomMemberMembership::Joined {
                    continue;
                }
                let uid = m.user_id.trim();
                let dn = m.display_name.trim();
                if !uid.is_empty() && !dn.is_empty() {
                    names.insert(uid.to_owned(), dn.to_owned());
                }
            }
            return names;
        }
        if let Some(room) = self.rooms.iter().find(|r| r.id == room_id && r.is_direct) {
            if let Some(peer_mxid) = room.dm_peer_mxid.as_deref().map(str::trim) {
                if !peer_mxid.is_empty() {
                    let room_name = room.name.trim();
                    let label = if !room_name.is_empty()
                        && room_name != room.id
                        && room_name != peer_mxid
                    {
                        room_name.to_owned()
                    } else {
                        mxid_localpart(peer_mxid).to_owned()
                    };
                    names.insert(peer_mxid.to_owned(), label);
                }
            }
        }
        names
    }

    fn mark_space_settings_busy(&mut self, space_id: &str) {
        if let Some(ref mut snap) = self.space_settings {
            if snap.space_id == space_id {
                snap.busy = true;
                snap.last_error = None;
            }
        }
    }

    fn set_space_settings_error(&mut self, space_id: &str, err: String) {
        if let Some(ref mut snap) = self.space_settings {
            if snap.space_id == space_id {
                snap.busy = false;
                snap.last_error = Some(err);
            }
        }
    }

    pub fn typing_users_for(&self, room_id: &str) -> &[TypingUser] {
        self.typing_users
            .get(room_id)
            .map(Vec::as_slice)
            .unwrap_or(&[])
    }

    /// Returns remote typing users for `room_id` without mutating state.
    ///
    /// Users are considered live until `ttl` has elapsed since the room's last typing update.
    /// Missing timestamps are treated as live so legacy/synthetic state is never hidden.
    pub fn active_typing_users_at(
        &self,
        room_id: &str,
        now: Instant,
        ttl: Duration,
    ) -> &[TypingUser] {
        let users = self.typing_users_for(room_id);
        if users.is_empty() {
            return users;
        }
        match self.typing_updated_at.get(room_id) {
            Some(&updated_at) if now.saturating_duration_since(updated_at) >= ttl => &[],
            _ => users,
        }
    }

    /// Returns `true` when at least one room has remote typing users older than `ttl`.
    pub fn has_expired_typing_users(&self, now: Instant, ttl: Duration) -> bool {
        self.typing_updated_at.iter().any(|(room_id, &updated_at)| {
            now.saturating_duration_since(updated_at) >= ttl
                && self
                    .typing_users
                    .get(room_id)
                    .is_some_and(|users| !users.is_empty())
        })
    }

    /// Prunes remote `typing_users` entries whose last update is at least `ttl` old.
    pub fn prune_expired_typing_users(&mut self, now: Instant, ttl: Duration) -> bool {
        let expired_rooms: Vec<String> = self
            .typing_updated_at
            .iter()
            .filter(|&(_, &updated_at)| now.saturating_duration_since(updated_at) >= ttl)
            .map(|(room_id, _)| room_id.clone())
            .collect();
        if expired_rooms.is_empty() {
            return false;
        }
        let mut changed = false;
        for room_id in expired_rooms {
            self.typing_updated_at.remove(&room_id);
            if self.typing_users.remove(&room_id).is_some() {
                changed = true;
            }
        }
        changed
    }

    pub fn room_read_state_for(&self, room_id: &str) -> Option<&RoomReadState> {
        self.room_read_states.get(room_id).map(Arc::as_ref)
    }

    pub fn room_pinned_for(&self, room_id: &str) -> Option<&RoomPinnedSnapshot> {
        self.room_pinned_messages.get(room_id).map(Arc::as_ref)
    }

    /// Returns `Some(true)` while pinning, `Some(false)` while unpinning, or `None` when idle.
    pub fn pending_pin_for(&self, room_id: &str, event_id: &str) -> Option<bool> {
        self.pending_pin_ops
            .get(&(room_id.to_owned(), event_id.to_owned()))
            .copied()
    }

    /// Returns any inline pin/unpin error notice for `room_id`.
    pub fn pin_error_for(&self, room_id: &str) -> Option<&str> {
        self.room_pin_errors.get(room_id).map(String::as_str)
    }

    pub fn room_notification_mode_for(&self, room_id: &str) -> RoomNotificationMode {
        self.room_notification_modes
            .get(room_id)
            .copied()
            .unwrap_or(RoomNotificationMode::All)
    }

    pub fn room_draft_for(&self, room_id: &str) -> Option<&RoomDraft> {
        self.room_drafts.get(room_id)
    }

    pub fn is_user_ignored(&self, user_id: &str) -> bool {
        self.ignored_users.iter().any(|u| u == user_id)
    }

    /// Returns the local user's effective presence status (`Offline` when logged out).
    #[inline]
    pub fn effective_user_presence(&self) -> UserPresenceStatus {
        if matches!(self.auth, AuthState::LoggedIn(_)) {
            self.user_status.as_presence_status()
        } else {
            UserPresenceStatus::Offline
        }
    }

    /// Returns `true` when logged in and the local user status is `DoNotDisturb`.
    #[inline]
    pub fn is_do_not_disturb(&self) -> bool {
        matches!(self.auth, AuthState::LoggedIn(_)) && self.user_status.is_dnd()
    }

    /// Returns known presence for `user_id` (`None` when the server has not provided peer
    /// presence so callers never render fake "offline" badges on presence-disabled servers).
    #[inline]
    pub fn peer_presence(&self, user_id: &str) -> Option<UserPresenceStatus> {
        if self.auth.user_id() == Some(user_id) {
            return Some(self.effective_user_presence());
        }
        self.user_presence.get(user_id).copied()
    }

    /// Inserts or updates a peer's presence while strictly enforcing [`MAX_TRACKED_PEER_PRESENCE`].
    pub(crate) fn upsert_peer_presence(
        &mut self,
        user_id: String,
        status: UserPresenceStatus,
    ) -> bool {
        if let Some(existing) = self.user_presence.get_mut(&user_id) {
            if *existing == status {
                return false;
            }
            *existing = status;
            return true;
        }
        if self.user_presence.len() >= MAX_TRACKED_PEER_PRESENCE {
            let evict_key = self
                .user_presence
                .iter()
                .find_map(|(k, v)| (*v == UserPresenceStatus::Offline).then(|| k.clone()))
                .or_else(|| self.user_presence.keys().next().cloned());
            if let Some(key) = evict_key {
                self.user_presence.remove(&key);
            }
        }
        self.user_presence.insert(user_id, status);
        true
    }

    /// Searches local known users (DMs, shared rooms/Spaces, timelines) combined with live
    /// homeserver `/user_directory/search` results, deduplicated by MXID and fuzzy-ranked.
    pub fn search_known_and_directory_people(
        &self,
        query: &str,
        extra_excluded: impl IntoIterator<Item = String>,
        limit: usize,
    ) -> Vec<crate::people_search::PeopleSearchCandidate> {
        let excluded = crate::people_search::build_people_exclude_set(self, extra_excluded);
        let local = crate::people_search::collect_local_known_people(self, &excluded);
        crate::people_search::merge_and_rank_people_candidates(
            &local,
            &self.user_search_results,
            query,
            &excluded,
            limit,
        )
    }

    /// Builds a deduplicated, filtered, and ranked list of known contacts to invite into
    /// `space_id` purely from in-memory state (DM peers, cached `room_members`, and timeline
    /// senders for rooms whose member list has not been fetched yet).
    pub fn known_space_invite_candidates(
        &self,
        space_id: &str,
        query: &str,
    ) -> Vec<SpaceInviteCandidate> {
        #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
        enum NameRank {
            Localpart = 0,
            TimelineSender = 1,
            DmRoomName = 2,
            RoomMember = 3,
        }

        struct Acc {
            user_id: String,
            display_name: String,
            display_name_rank: (NameRank, NameRank),
            avatar_url: Option<String>,
            avatar_rank: NameRank,
            source: SpaceInviteCandidateSource,
        }

        fn merge_candidate(
            map: &mut BTreeMap<String, Acc>,
            excluded: &BTreeSet<String>,
            raw_user_id: &str,
            raw_display_name: Option<&str>,
            raw_rank: NameRank,
            raw_avatar_url: Option<&str>,
            source: SpaceInviteCandidateSource,
        ) {
            let uid = raw_user_id.trim();
            if validate_matrix_user_id(uid).is_err() {
                return;
            }
            let key = uid.to_ascii_lowercase();
            if excluded.contains(&key) {
                return;
            }
            let localpart = mxid_localpart(uid);
            let (display_name, display_name_rank) = match raw_display_name.map(str::trim) {
                Some(name) if !name.is_empty() => {
                    if name.eq_ignore_ascii_case(uid) {
                        (
                            localpart.to_owned(),
                            (NameRank::Localpart, NameRank::Localpart),
                        )
                    } else if name.eq_ignore_ascii_case(localpart) {
                        (name.to_owned(), (NameRank::Localpart, raw_rank))
                    } else {
                        (name.to_owned(), (raw_rank, raw_rank))
                    }
                }
                _ => (
                    localpart.to_owned(),
                    (NameRank::Localpart, NameRank::Localpart),
                ),
            };
            let avatar_url = raw_avatar_url
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);

            if let Some(existing) = map.get_mut(&key) {
                if source < existing.source {
                    existing.source = source;
                }
                if display_name_rank > existing.display_name_rank {
                    existing.display_name = display_name;
                    existing.display_name_rank = display_name_rank;
                }
                if let Some(avatar) = avatar_url {
                    if existing.avatar_url.is_none() || raw_rank > existing.avatar_rank {
                        existing.avatar_url = Some(avatar);
                        existing.avatar_rank = raw_rank;
                    }
                }
            } else {
                map.insert(
                    key,
                    Acc {
                        user_id: uid.to_owned(),
                        display_name,
                        display_name_rank,
                        avatar_rank: if avatar_url.is_some() {
                            raw_rank
                        } else {
                            NameRank::Localpart
                        },
                        avatar_url,
                        source,
                    },
                );
            }
        }

        let mut excluded = BTreeSet::new();
        if let Some(self_id) = self.auth.user_id() {
            excluded.insert(self_id.trim().to_ascii_lowercase());
        }
        for ignored in &self.ignored_users {
            let trimmed = ignored.trim();
            if !trimmed.is_empty() {
                excluded.insert(trimmed.to_ascii_lowercase());
            }
        }
        if let Some(space_members) = self.room_members_for(space_id) {
            for member in &space_members.members {
                if matches!(
                    member.membership,
                    RoomMemberMembership::Joined | RoomMemberMembership::Invited
                ) {
                    excluded.insert(member.user_id.trim().to_ascii_lowercase());
                }
            }
        }

        let mut candidates: BTreeMap<String, Acc> = BTreeMap::new();

        // 1. Direct message peers (non-invited DMs).
        for room in self.rooms.iter() {
            if room.is_direct && !room.is_invited {
                if let Some(peer_mxid) = room.dm_peer_mxid.as_deref() {
                    merge_candidate(
                        &mut candidates,
                        &excluded,
                        peer_mxid,
                        Some(room.name.as_str()),
                        NameRank::DmRoomName,
                        None,
                        SpaceInviteCandidateSource::DmFriend,
                    );
                }
            }
        }

        // 2. Cached room_members across shared rooms and Spaces.
        for (room_id, snapshot) in self.room_members.iter() {
            if room_id == space_id {
                continue;
            }
            for member in &snapshot.members {
                merge_candidate(
                    &mut candidates,
                    &excluded,
                    &member.user_id,
                    Some(member.display_name.as_str()),
                    NameRank::RoomMember,
                    member.avatar_url.as_deref(),
                    SpaceInviteCandidateSource::SharedRoom,
                );
            }
        }

        // 3. Timeline senders as fallback for rooms whose member list hasn't been fetched yet.
        for (room_id, timeline) in self.timelines.iter() {
            if room_id == space_id || self.room_members.contains_key(room_id) {
                continue;
            }
            for item in timeline.items.iter().rev() {
                merge_candidate(
                    &mut candidates,
                    &excluded,
                    &item.sender,
                    item.sender_display_name.as_deref(),
                    NameRank::TimelineSender,
                    None,
                    SpaceInviteCandidateSource::SharedRoom,
                );
            }
        }

        let needle = query.trim().to_lowercase();
        let mut results: Vec<SpaceInviteCandidate> = candidates
            .into_values()
            .filter(|acc| {
                needle.is_empty()
                    || acc.display_name.to_lowercase().contains(&needle)
                    || acc.user_id.to_lowercase().contains(&needle)
            })
            .map(|acc| SpaceInviteCandidate {
                user_id: acc.user_id,
                display_name: acc.display_name,
                avatar_url: acc.avatar_url,
                source: acc.source,
            })
            .collect();

        results.sort_by(|a, b| {
            a.source
                .cmp(&b.source)
                .then_with(|| {
                    a.display_name
                        .to_lowercase()
                        .cmp(&b.display_name.to_lowercase())
                })
                .then_with(|| a.user_id.cmp(&b.user_id))
        });
        results
    }

    pub fn unjoined_rooms_for_space(&self, space_id: &str) -> &[SpaceChildPreview] {
        self.space_unjoined_rooms
            .get(space_id)
            .map(Vec::as_slice)
            .unwrap_or(&[])
    }

    pub fn rooms_for_active_space(&self) -> impl Iterator<Item = &RoomItem> {
        let active_space = self.active_space_id.as_str();
        self.rooms
            .iter()
            .filter(move |r| r.space_id == active_space)
    }

    pub fn active_room(&self) -> Option<&RoomItem> {
        self.rooms.iter().find(|r| r.id == self.active_room_id)
    }

    /// Returns main-timeline events for the active room (excluding thread-only replies unless
    /// a specific thread root is focused, in which case returns the root + its thread replies).
    pub fn visible_timeline_for_active_room(&self) -> Vec<&TimelineEventItem> {
        let Some(tl) = self.timelines.get(&self.active_room_id) else {
            return Vec::new();
        };

        if let Some(ref root_id) = self.active_thread_root_id {
            tl.items
                .iter()
                .filter(|item| {
                    item.event_id == *root_id
                        || item.thread_root_id.as_deref() == Some(root_id.as_str())
                })
                .collect()
        } else {
            tl.items
                .iter()
                .filter(|item| item.thread_root_id.is_none())
                .collect()
        }
    }

    /// Returns only top-level main timeline events for the active room (excluding thread replies).
    pub fn main_timeline_for_active_room(&self) -> Vec<&TimelineEventItem> {
        let Some(tl) = self.timelines.get(&self.active_room_id) else {
            return Vec::new();
        };
        tl.items
            .iter()
            .filter(|item| item.thread_root_id.is_none())
            .collect()
    }

    /// Returns the focused thread root and its replies for the active room, if a thread is open.
    pub fn thread_timeline_for_active_room(&self) -> Vec<&TimelineEventItem> {
        let Some(ref root_id) = self.active_thread_root_id else {
            return Vec::new();
        };
        let Some(tl) = self.timelines.get(&self.active_room_id) else {
            return Vec::new();
        };
        tl.items
            .iter()
            .filter(|item| {
                item.event_id == *root_id
                    || item.thread_root_id.as_deref() == Some(root_id.as_str())
            })
            .collect()
    }

    pub fn room_timeline(&self, room_id: &str) -> Option<&RoomTimelineState> {
        self.timelines.get(room_id).map(Arc::as_ref)
    }

    /// Mutable access to the shared timeline map (copy-on-write on first mutation).
    pub fn timelines_mut(&mut self) -> &mut BTreeMap<String, Arc<RoomTimelineState>> {
        Arc::make_mut(&mut self.timelines)
    }

    fn timeline_mut_in<'a>(
        timelines: &'a mut Arc<BTreeMap<String, Arc<RoomTimelineState>>>,
        room_id: &str,
    ) -> Option<&'a mut RoomTimelineState> {
        Arc::make_mut(timelines).get_mut(room_id).map(Arc::make_mut)
    }

    fn timeline_or_default_mut_in<'a>(
        timelines: &'a mut Arc<BTreeMap<String, Arc<RoomTimelineState>>>,
        room_id: &str,
    ) -> &'a mut RoomTimelineState {
        let map = Arc::make_mut(timelines);
        let entry = map
            .entry(room_id.to_owned())
            .or_insert_with(|| Arc::new(RoomTimelineState::default()));
        Arc::make_mut(entry)
    }

    fn read_state_mut_in<'a>(
        read_states: &'a mut Arc<BTreeMap<String, Arc<RoomReadState>>>,
        room_id: &str,
    ) -> Option<&'a mut RoomReadState> {
        Arc::make_mut(read_states)
            .get_mut(room_id)
            .map(Arc::make_mut)
    }

    fn read_state_or_default_mut_in<'a>(
        read_states: &'a mut Arc<BTreeMap<String, Arc<RoomReadState>>>,
        room_id: &str,
    ) -> &'a mut RoomReadState {
        let map = Arc::make_mut(read_states);
        let entry = map
            .entry(room_id.to_owned())
            .or_insert_with(|| Arc::new(RoomReadState::default()));
        Arc::make_mut(entry)
    }

    /// Resolves all inherited MSC2545 image packs, emoticons, and stickers for `room_id`.
    pub fn resolved_packs_for_room(&self, room_id: &str) -> ResolvedRoomPacks {
        resolve_packs_for_room(
            room_id,
            &self.spaces,
            &self.rooms,
            &self.room_image_packs,
            &self.account_image_packs,
            &self.account_pack_rooms,
        )
    }

    /// Resolves all inherited MSC2545 image packs for the currently active room.
    pub fn resolved_packs_for_active_room(&self) -> ResolvedRoomPacks {
        self.resolved_packs_for_room(&self.active_room_id)
    }

    /// Resolves all inherited MSC4577 soundboard packs and clips for `room_id`.
    pub fn resolved_soundboard_for_room(&self, room_id: &str) -> ResolvedRoomSoundboard {
        resolve_soundboard_for_room(
            room_id,
            &self.spaces,
            &self.rooms,
            &self.room_soundboards,
            &self.account_soundboard_rooms,
        )
    }

    /// Resolves all inherited MSC4577 soundboard packs and clips for the active room.
    pub fn resolved_soundboard_for_active_room(&self) -> ResolvedRoomSoundboard {
        self.resolved_soundboard_for_room(&self.active_room_id)
    }

    /// Derives the highest-priority active loading status before applying user dismissal.
    pub fn raw_loading_status(&self) -> Option<String> {
        if let Some(ref status) = self.pending_action_status {
            return Some(status.clone());
        }
        if !self.active_room_id.is_empty()
            && self.timeline_loading_room_id.as_deref() == Some(self.active_room_id.as_str())
        {
            return Some("Loading messages...".to_owned());
        }
        if matches!(self.auth, AuthState::LoggedIn(_)) && !self.has_received_topology {
            return Some("Syncing rooms...".to_owned());
        }
        None
    }

    /// Returns the loading toast message to display, or `None` when idle or dismissed.
    pub fn active_loading_toast(&self) -> Option<String> {
        if self.loading_toast_dismissed {
            return None;
        }
        self.raw_loading_status()
    }

    /// Reconciles `loading_toast_dismissed` and `last_raw_loading_status` after transitions
    /// that may change `raw_loading_status()`. Returns `true` if either field changed.
    fn reconcile_loading_toast(&mut self) -> bool {
        let current = self.raw_loading_status();
        if current.is_none() {
            let changed = self.last_raw_loading_status.is_some() || self.loading_toast_dismissed;
            self.last_raw_loading_status = None;
            self.loading_toast_dismissed = false;
            return changed;
        }
        if current == self.last_raw_loading_status {
            return false;
        }
        self.last_raw_loading_status = current;
        self.loading_toast_dismissed = false;
        true
    }

    /// Records a new user-initiated pending action status and re-shows the loading toast.
    fn set_pending_action_status(&mut self, status: &'static str) {
        self.pending_action_status = Some(status.to_owned());
        self.loading_toast_dismissed = false;
        self.last_raw_loading_status = self.raw_loading_status();
    }

    /// Records a validation error without emitting backend effects or setting a pending toast.
    fn reject_invalid_input(&mut self, scope: &str, message: impl Into<String>) -> ReduceOutcome {
        let message = message.into();
        self.last_error = Some(message.clone());
        ReduceOutcome {
            state_changed: true,
            effects: Vec::new(),
            edge_events: vec![CoreEvent::ErrorOccurred {
                scope: scope.to_owned(),
                message,
            }],
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn reduce_moderation_command(
        &mut self,
        scope: &str,
        self_action_msg: &str,
        pending_status: &'static str,
        room_id: String,
        user_id: String,
        reason: Option<String>,
        make_effect: impl FnOnce(String, String, Option<String>) -> BackendEffect,
    ) -> ReduceOutcome {
        let trimmed_room_id = room_id.trim().to_owned();
        if trimmed_room_id.is_empty() {
            return self.reject_invalid_input(scope, "Room ID cannot be empty.");
        }
        let normalized = match validate_matrix_user_id(&user_id) {
            Ok(valid) => valid,
            Err(err) => return self.reject_invalid_input(scope, err),
        };
        if self.auth.user_id() == Some(normalized.as_str()) {
            return self.reject_invalid_input(scope, self_action_msg);
        }
        let clean_reason = reason.and_then(|r| {
            let trimmed = r.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_owned())
        });
        self.last_error = None;
        self.set_pending_action_status(pending_status);
        ReduceOutcome::with_effect(true, make_effect(trimmed_room_id, normalized, clean_reason))
    }

    fn recompute_e2ee_banner(&mut self) {
        self.e2ee = match self.auth {
            AuthState::LoggedIn(_) => match self.active_room() {
                Some(room) if !room.is_encrypted => E2eeBannerState::Unencrypted,
                _ if self.session_verified => E2eeBannerState::Verified,
                _ => E2eeBannerState::Unverified,
            },
            _ => E2eeBannerState::Offline,
        };
    }

    fn maybe_freeze_unread_divider(&mut self, room_id: &str, force_if_has_last_read: bool) -> bool {
        let own_user = self.auth.user_id().map(str::to_owned);
        let Some(rs) = Self::read_state_mut_in(&mut self.room_read_states, room_id) else {
            return false;
        };
        if rs.unread_divider_after_event_id.is_some() {
            return false;
        }
        let Some(ref last_read) = rs.last_read_event_id else {
            return false;
        };
        let has_unread_remote_main = self.timelines.get(room_id).is_some_and(|tl| {
            tl.items
                .iter()
                .position(|item| item.event_id == *last_read)
                .is_some_and(|idx| {
                    tl.items[idx + 1..].iter().any(|item| {
                        own_user.as_deref().is_none_or(|me| item.sender != me)
                            && !matches!(item.delivery, DeliveryState::Sending { .. })
                            && item.thread_root_id.is_none()
                    })
                })
        });
        let should_freeze = force_if_has_last_read || has_unread_remote_main;
        if should_freeze {
            rs.unread_divider_after_event_id = Some(last_read.clone());
            tracing::info!(
                room_id = %room_id,
                last_read = %last_read,
                has_remote_after_last_read = has_unread_remote_main || force_if_has_last_read,
                "unread_divider_frozen"
            );
            true
        } else {
            false
        }
    }

    /// Returns live, non-expired, per-user deduplicated MatrixRTC call participants in `room_id`
    /// evaluated at `now_ms`.
    pub fn active_call_users_at(&self, room_id: &str, now_ms: u64) -> Vec<ActiveCallMember> {
        let Some(members) = self.active_call_members.get(room_id) else {
            return Vec::new();
        };
        deduplicate_active_call_users(members, now_ms)
    }

    /// Returns live, non-expired, per-user deduplicated MatrixRTC call participants in `room_id`.
    pub fn active_call_users(&self, room_id: &str) -> Vec<ActiveCallMember> {
        self.active_call_users_at(room_id, current_unix_ms())
    }

    /// Returns the number of live, non-expired, per-user deduplicated call members in `room_id`
    /// evaluated at `now_ms`, falling back to `RoomItem::active_participants` if `active_call_members`
    /// has no record for `room_id`.
    pub fn active_call_member_count_at(&self, room_id: &str, now_ms: u64) -> usize {
        if let Some(members) = self.active_call_members.get(room_id) {
            deduplicate_active_call_users(members, now_ms).len()
        } else {
            self.rooms
                .iter()
                .find(|r| r.id == room_id)
                .map(|r| r.active_participants)
                .unwrap_or(0)
        }
    }

    /// Returns the number of live deduplicated call users in `room_id`, falling back to
    /// `RoomItem::active_participants` from the latest topology snapshot.
    pub fn active_call_member_count(&self, room_id: &str) -> usize {
        self.active_call_member_count_at(room_id, current_unix_ms())
    }

    /// Returns the total active call participant count across all joined child rooms of `space_id`
    /// evaluated at `now_ms`.
    pub fn space_active_call_user_count_at(&self, space_id: &str, now_ms: u64) -> usize {
        let mut seen_rooms = BTreeSet::new();
        let mut total = 0usize;
        if let Some(space) = self.spaces.iter().find(|s| s.id == space_id) {
            for child_id in &space.child_room_ids {
                if let Some(room) = self
                    .rooms
                    .iter()
                    .find(|r| &r.id == child_id && !r.is_invited)
                {
                    if seen_rooms.insert(room.id.as_str()) {
                        total = total
                            .saturating_add(self.active_call_member_count_at(&room.id, now_ms));
                    }
                }
            }
        }
        for room in self.rooms.iter() {
            if !room.is_invited && room.space_id == space_id && seen_rooms.insert(room.id.as_str())
            {
                total = total.saturating_add(self.active_call_member_count_at(&room.id, now_ms));
            }
        }
        total
    }

    /// Returns `true` when any joined child room in `space_id` has an active call at `now_ms`.
    #[inline]
    pub fn space_has_active_call_at(&self, space_id: &str, now_ms: u64) -> bool {
        self.space_active_call_user_count_at(space_id, now_ms) > 0
    }

    /// Returns `true` when any joined child room in `space_id` currently has an active call.
    #[inline]
    pub fn space_has_active_call(&self, space_id: &str) -> bool {
        self.space_has_active_call_at(space_id, current_unix_ms())
    }

    /// Computes the earliest Unix-ms deadline at which any tracked `active_call_members` entry
    /// or `incoming_call` expires, or `None` when both are empty (so callers disarm timers).
    pub fn next_call_expiry_deadline_ms(&self) -> Option<u64> {
        let mut earliest: Option<u64> = None;
        for members in self.active_call_members.values() {
            for m in members {
                // `is_live_at(now)` returns false strictly when `now > created_ts_ms + expires_ms`
                // (or immediately when `expires_ms == 0`).
                let exp_ts = if m.expires_ms == 0 {
                    0
                } else {
                    m.created_ts_ms
                        .saturating_add(m.expires_ms)
                        .saturating_add(1)
                };
                earliest = Some(match earliest {
                    Some(cur) => cur.min(exp_ts),
                    None => exp_ts,
                });
            }
        }
        if let Some(ref inc) = self.incoming_call {
            earliest = Some(match earliest {
                Some(cur) => cur.min(inc.expires_at_ms),
                None => inc.expires_at_ms,
            });
        }
        earliest
    }

    /// Prunes expired `ActiveCallMember` entries (e.g., from peers that crashed without sending
    /// an empty `{}` leave event) across all rooms and synchronizes `RoomItem::active_participants`.
    /// Returns `true` if any state changed.
    pub fn prune_expired_call_members(&mut self, now_ms: u64) -> bool {
        if self.active_call_members.is_empty() {
            return false;
        }
        let mut changed = false;
        let mut affected_rooms: Vec<(String, usize)> = Vec::new();
        let mut empty_rooms: Vec<String> = Vec::new();

        for (room_id, members) in &mut self.active_call_members {
            let prev_len = members.len();
            members.retain(|m| m.is_live_at(now_ms));
            if members.len() != prev_len {
                changed = true;
                let unique_count = deduplicate_active_call_users(members, now_ms).len();
                affected_rooms.push((room_id.clone(), unique_count));
                if members.is_empty() {
                    empty_rooms.push(room_id.clone());
                }
            }
        }

        for room_id in empty_rooms {
            self.active_call_members.remove(&room_id);
        }

        if !affected_rooms.is_empty() {
            let rooms = Arc::make_mut(&mut self.rooms);
            for (room_id, count) in &affected_rooms {
                if let Some(room) = rooms.iter_mut().find(|r| &r.id == room_id) {
                    if room.active_participants != *count {
                        room.active_participants = *count;
                        changed = true;
                    }
                }
            }
            if let Some(ref inc) = self.incoming_call {
                let caller_still_live = self
                    .active_call_members
                    .get(&inc.room_id)
                    .is_some_and(|m| m.iter().any(|p| p.user_id == inc.caller_user_id));
                if affected_rooms.iter().any(|(rid, _)| rid == &inc.room_id) && !caller_still_live {
                    self.incoming_call = None;
                    self.incoming_call_origin_ts_ms = None;
                    changed = true;
                }
            }
        }

        changed
    }

    /// Clears `incoming_call` if its `expires_at_ms` deadline has passed at `now_ms`.
    pub fn expire_incoming_call_if_needed(&mut self, now_ms: u64) -> bool {
        let expired = self
            .incoming_call
            .as_ref()
            .is_some_and(|call| now_ms >= call.expires_at_ms);
        if expired {
            self.incoming_call = None;
            self.incoming_call_origin_ts_ms = None;
            true
        } else {
            false
        }
    }

    /// Pure deterministic reducer for incoming foreground UI [`CoreCommand`]s.
    pub fn reduce_command(&mut self, cmd: CoreCommand) -> ReduceOutcome {
        match cmd {
            CoreCommand::SetLayout(mode) => {
                if self.layout == mode {
                    return ReduceOutcome::noop();
                }
                self.layout = mode;
                ReduceOutcome::changed()
            }
            CoreCommand::SetMinimizeToTray(enabled) => {
                if self.system.minimize_to_tray_on_close == enabled {
                    return ReduceOutcome::noop();
                }
                self.system.minimize_to_tray_on_close = enabled;
                ReduceOutcome::changed()
            }
            CoreCommand::SetDesktopNotifications(enabled) => {
                if self.system.desktop_notifications == enabled {
                    return ReduceOutcome::noop();
                }
                self.system.desktop_notifications = enabled;
                ReduceOutcome::changed()
            }
            CoreCommand::SetUserStatus(status) => {
                let changed = self.user_status != status;
                self.user_status = status;
                if matches!(self.auth, AuthState::LoggedIn(_)) {
                    ReduceOutcome::with_effect(changed, BackendEffect::SetUserStatus { status })
                } else if changed {
                    ReduceOutcome::changed()
                } else {
                    ReduceOutcome::noop()
                }
            }
            CoreCommand::SetPrivateCacheMode(mode) => {
                if self.cache.private_mode == mode {
                    return ReduceOutcome::noop();
                }
                self.cache.private_mode = mode;
                ReduceOutcome::with_effect(true, BackendEffect::SetPrivateCacheMode(mode))
            }
            CoreCommand::SetPublicCacheMaxMb(max_mb) => {
                let clamped = max_mb.max(10);
                if self.cache.public_max_mb == clamped {
                    return ReduceOutcome::noop();
                }
                self.cache.public_max_mb = clamped;
                ReduceOutcome::with_effect(true, BackendEffect::SetPublicCacheMaxMb(clamped))
            }
            CoreCommand::ClearPublicCache => {
                ReduceOutcome::with_effect(false, BackendEffect::ClearPublicCache)
            }
            CoreCommand::WipePrivateCache => {
                ReduceOutcome::with_effect(false, BackendEffect::WipePrivateCache)
            }
            CoreCommand::WipePrivateRamCache => {
                ReduceOutcome::with_effect(false, BackendEffect::WipePrivateRamCache)
            }
            CoreCommand::TrimForTray => {
                let mut changed = false;
                if !self.public_rooms.rooms.is_empty() || self.public_rooms.next_batch.is_some() {
                    self.public_rooms = PublicRoomDirectoryState::default();
                    changed = true;
                }
                ReduceOutcome::with_effect(changed, BackendEffect::TrimForTray)
            }
            CoreCommand::SelectSpace(space_id) => {
                if self.active_space_id == space_id || !self.spaces.iter().any(|s| s.id == space_id)
                {
                    return ReduceOutcome::noop();
                }
                self.pending_select_space_id = None;
                self.pending_select_room = None;
                self.active_space_id = space_id.clone();
                self.last_error = None;
                self.recompute_e2ee_banner();
                if !space_id.is_empty() && space_id != SYNTHETIC_DM_SPACE_ID {
                    ReduceOutcome::with_effect(
                        true,
                        BackendEffect::FetchSpaceHierarchy { space_id },
                    )
                } else {
                    ReduceOutcome::changed()
                }
            }
            CoreCommand::SelectRoom(room_id) => {
                let Some((room_space_id, target_had_unread)) = self
                    .rooms
                    .iter()
                    .find(|r| r.id == room_id)
                    .map(|r| (r.space_id.clone(), r.unread_count > 0))
                else {
                    return ReduceOutcome::noop();
                };
                if self.active_room_id == room_id && self.active_space_id == room_space_id {
                    return ReduceOutcome::noop();
                }
                let prev_room_id = self.active_room_id.clone();
                let mut effects = Vec::new();
                if !prev_room_id.is_empty() && prev_room_id != room_id {
                    if let Some(prev_rs) =
                        Self::read_state_mut_in(&mut self.room_read_states, &prev_room_id)
                    {
                        prev_rs.unread_divider_after_event_id = None;
                    }
                    if self.local_typing_room_id.as_deref() == Some(prev_room_id.as_str()) {
                        self.local_typing_room_id = None;
                        effects.push(BackendEffect::SetTyping {
                            room_id: prev_room_id.clone(),
                            typing: false,
                        });
                    }
                }
                self.pending_select_space_id = None;
                self.pending_select_room = None;
                self.active_space_id = room_space_id;
                self.active_room_id = room_id.clone();
                self.active_thread_root_id = None;
                self.active_reply_to_id = None;
                self.last_error = None;
                if self
                    .room_search
                    .as_ref()
                    .is_some_and(|s| s.room_id != room_id)
                {
                    self.room_search = None;
                }
                if self.timeline_loading_room_id.as_deref() != Some(room_id.as_str()) {
                    self.timeline_loading_room_id = None;
                }
                if let Some(room) = Arc::make_mut(&mut self.rooms)
                    .iter_mut()
                    .find(|r| r.id == room_id)
                {
                    room.unread_count = 0;
                }
                self.maybe_freeze_unread_divider(&room_id, target_had_unread);
                self.handle_room_switch(&prev_room_id, &room_id, &mut effects);
                self.recompute_e2ee_banner();
                self.reconcile_loading_toast();
                ReduceOutcome {
                    state_changed: true,
                    effects,
                    edge_events: Vec::new(),
                }
            }
            CoreCommand::SelectThread(thread_root) => {
                if self.active_thread_root_id == thread_root {
                    return ReduceOutcome::noop();
                }
                self.active_thread_root_id = thread_root;
                ReduceOutcome::changed()
            }
            CoreCommand::SetReplyTarget(reply_id) => {
                if self.active_reply_to_id == reply_id {
                    return ReduceOutcome::noop();
                }
                self.active_reply_to_id = reply_id;
                ReduceOutcome::changed()
            }
            CoreCommand::ToggleRightChatDrawer => {
                self.right_chat_drawer_open = !self.right_chat_drawer_open;
                ReduceOutcome::changed()
            }
            CoreCommand::ToggleMicMute => {
                self.mic_muted = !self.mic_muted;
                if !self.mic_muted && self.deafened {
                    self.deafened = false;
                }
                ReduceOutcome::changed()
            }
            CoreCommand::ToggleDeafen => {
                self.deafened = !self.deafened;
                if self.deafened {
                    self.mic_muted = true;
                }
                ReduceOutcome::changed()
            }
            CoreCommand::DismissError => {
                if self.last_error.take().is_some() {
                    ReduceOutcome::changed()
                } else {
                    ReduceOutcome::noop()
                }
            }
            CoreCommand::DismissLoadingToast => {
                self.last_raw_loading_status = self.raw_loading_status();
                self.loading_toast_dismissed = true;
                ReduceOutcome::changed()
            }
            CoreCommand::DiscoverHomeserverAuth { homeserver_input } => {
                self.oauth_generation = self.oauth_generation.wrapping_add(1);
                self.auth = AuthState::Discovering {
                    homeserver_input: homeserver_input.clone(),
                };
                self.auth_discovery = None;
                self.last_error = None;
                self.recompute_e2ee_banner();
                self.reconcile_loading_toast();
                ReduceOutcome::with_effect(
                    true,
                    BackendEffect::DiscoverHomeserverAuth { homeserver_input },
                )
            }
            CoreCommand::StartOAuthLogin {
                homeserver_input,
                store_dir,
                store_passphrase,
                prompt_create,
            } => {
                self.oauth_generation = self.oauth_generation.wrapping_add(1);
                let generation = self.oauth_generation;
                self.auth = AuthState::Authenticating {
                    homeserver_url: homeserver_input.clone(),
                    username: if prompt_create {
                        "Starting account registration in browser...".to_owned()
                    } else {
                        "Starting OAuth 2.0 browser flow...".to_owned()
                    },
                };
                self.sync = SyncLifecycle::Connecting;
                self.last_error = None;
                self.recompute_e2ee_banner();
                self.reconcile_loading_toast();
                ReduceOutcome::with_effect(
                    true,
                    BackendEffect::StartOAuthLogin {
                        homeserver_input,
                        store_dir,
                        store_passphrase,
                        prompt_create,
                        generation,
                    },
                )
            }
            CoreCommand::CancelOAuthLogin => {
                self.oauth_generation = self.oauth_generation.wrapping_add(1);
                self.auth = AuthState::LoggedOut;
                self.sync = SyncLifecycle::Offline;
                self.has_received_topology = false;
                self.timeline_loading_room_id = None;
                self.pending_action_status = None;
                self.recompute_e2ee_banner();
                self.reconcile_loading_toast();
                ReduceOutcome::with_effect(true, BackendEffect::CancelOAuthLogin)
            }
            CoreCommand::Login {
                homeserver_url,
                username,
                password,
                store_dir,
                store_passphrase,
            } => {
                self.oauth_generation = self.oauth_generation.wrapping_add(1);
                self.auth = AuthState::Authenticating {
                    homeserver_url: homeserver_url.clone(),
                    username: username.clone(),
                };
                self.sync = SyncLifecycle::Connecting;
                self.last_error = None;
                self.recompute_e2ee_banner();
                self.reconcile_loading_toast();
                ReduceOutcome::with_effect(
                    true,
                    BackendEffect::Login {
                        homeserver_url,
                        username,
                        password,
                        store_dir,
                        store_passphrase,
                    },
                )
            }
            CoreCommand::RestoreSession {
                store_dir,
                store_passphrase,
            } => {
                self.oauth_generation = self.oauth_generation.wrapping_add(1);
                self.auth = AuthState::Authenticating {
                    homeserver_url: String::new(),
                    username: "Restoring encrypted session...".to_owned(),
                };
                self.sync = SyncLifecycle::Connecting;
                self.last_error = None;
                self.recompute_e2ee_banner();
                self.reconcile_loading_toast();
                ReduceOutcome::with_effect(
                    true,
                    BackendEffect::RestoreSession {
                        store_dir,
                        store_passphrase,
                    },
                )
            }
            CoreCommand::Logout => {
                let mut effects = Vec::new();
                if let Some(prev_room_id) = self.local_typing_room_id.take() {
                    effects.push(BackendEffect::SetTyping {
                        room_id: prev_room_id,
                        typing: false,
                    });
                }
                effects.push(BackendEffect::Logout);
                ReduceOutcome {
                    state_changed: false,
                    effects,
                    edge_events: Vec::new(),
                }
            }
            CoreCommand::CreateSpace {
                name,
                topic,
                invite_user_ids,
            } => {
                let trimmed_name = name.trim().to_owned();
                if trimmed_name.is_empty() {
                    return self
                        .reject_invalid_input("create_space", "Space name cannot be empty.");
                }
                let validated_invites = match validate_space_invite_list(&invite_user_ids) {
                    Ok(ids) => ids,
                    Err(reason) => return self.reject_invalid_input("create_space", reason),
                };
                if let Some(me) = self.auth.user_id() {
                    if validated_invites
                        .iter()
                        .any(|uid| uid.eq_ignore_ascii_case(me))
                    {
                        return self.reject_invalid_input(
                            "create_space",
                            "You cannot invite yourself to a Space you are creating.",
                        );
                    }
                }
                let normalized_topic = topic.map(|t| t.trim().to_owned()).filter(|t| !t.is_empty());
                self.last_error = None;
                self.set_pending_action_status("Creating space...");
                ReduceOutcome::with_effect(
                    true,
                    BackendEffect::CreateSpace {
                        name: trimmed_name,
                        topic: normalized_topic,
                        invite_user_ids: validated_invites,
                    },
                )
            }
            CoreCommand::UpdateSpaceProfile {
                space_id,
                name,
                topic,
            } => {
                let trimmed_space_id = space_id.trim().to_owned();
                if trimmed_space_id.is_empty() || trimmed_space_id == SYNTHETIC_DM_SPACE_ID {
                    return self.reject_invalid_input(
                        "update_space_profile",
                        "Select a valid Matrix Space to update.",
                    );
                }
                if name.is_none() && topic.is_none() {
                    return self.reject_invalid_input(
                        "update_space_profile",
                        "Specify a new Space name or topic to update.",
                    );
                }
                let normalized_name = match name {
                    Some(raw) => {
                        let trimmed = raw.trim().to_owned();
                        if trimmed.is_empty() {
                            return self.reject_invalid_input(
                                "update_space_profile",
                                "Space name cannot be empty.",
                            );
                        }
                        Some(trimmed)
                    }
                    None => None,
                };
                let normalized_topic = topic.map(|t| t.trim().to_owned());
                self.last_error = None;
                self.mark_space_settings_busy(&trimmed_space_id);
                self.set_pending_action_status("Updating space...");
                ReduceOutcome::with_effect(
                    true,
                    BackendEffect::UpdateSpaceProfile {
                        space_id: trimmed_space_id,
                        name: normalized_name,
                        topic: normalized_topic,
                    },
                )
            }
            CoreCommand::SetSpaceAvatar { space_id, path } => {
                let trimmed_space_id = space_id.trim().to_owned();
                if trimmed_space_id.is_empty() || trimmed_space_id == SYNTHETIC_DM_SPACE_ID {
                    return self.reject_invalid_input(
                        "set_space_avatar",
                        "Select a valid Matrix Space to update its avatar.",
                    );
                }
                if path.as_os_str().is_empty() || path.to_str().is_some_and(|s| s.trim().is_empty())
                {
                    return self.reject_invalid_input(
                        "set_space_avatar",
                        "Select an image file for the Space avatar.",
                    );
                }
                self.last_error = None;
                self.mark_space_settings_busy(&trimmed_space_id);
                self.set_pending_action_status("Updating space avatar...");
                ReduceOutcome::with_effect(
                    true,
                    BackendEffect::SetSpaceAvatar {
                        space_id: trimmed_space_id,
                        path,
                    },
                )
            }
            CoreCommand::AddRoomToSpace { space_id, room_id } => {
                let trimmed_space_id = space_id.trim().to_owned();
                let trimmed_room_id = room_id.trim().to_owned();
                if trimmed_space_id.is_empty() || trimmed_space_id == SYNTHETIC_DM_SPACE_ID {
                    return self
                        .reject_invalid_input("add_room_to_space", "Select a valid Matrix Space.");
                }
                if trimmed_room_id.is_empty() {
                    return self
                        .reject_invalid_input("add_room_to_space", "Room ID cannot be empty.");
                }
                if trimmed_room_id == trimmed_space_id {
                    return self.reject_invalid_input(
                        "add_room_to_space",
                        "A Space cannot be added as a child of itself.",
                    );
                }
                self.last_error = None;
                self.mark_space_settings_busy(&trimmed_space_id);
                self.set_pending_action_status("Adding room to space...");
                ReduceOutcome::with_effect(
                    true,
                    BackendEffect::AddRoomToSpace {
                        space_id: trimmed_space_id,
                        room_id: trimmed_room_id,
                    },
                )
            }
            CoreCommand::RemoveRoomFromSpace { space_id, room_id } => {
                let trimmed_space_id = space_id.trim().to_owned();
                let trimmed_room_id = room_id.trim().to_owned();
                if trimmed_space_id.is_empty() || trimmed_space_id == SYNTHETIC_DM_SPACE_ID {
                    return self.reject_invalid_input(
                        "remove_room_from_space",
                        "Select a valid Matrix Space.",
                    );
                }
                if trimmed_room_id.is_empty() {
                    return self.reject_invalid_input(
                        "remove_room_from_space",
                        "Room ID cannot be empty.",
                    );
                }
                self.last_error = None;
                self.mark_space_settings_busy(&trimmed_space_id);
                self.set_pending_action_status("Removing room from space...");
                ReduceOutcome::with_effect(
                    true,
                    BackendEffect::RemoveRoomFromSpace {
                        space_id: trimmed_space_id,
                        room_id: trimmed_room_id,
                    },
                )
            }
            CoreCommand::LeaveSpace { space_id } => {
                let trimmed_space_id = space_id.trim().to_owned();
                if trimmed_space_id.is_empty() || trimmed_space_id == SYNTHETIC_DM_SPACE_ID {
                    return self.reject_invalid_input(
                        "leave_space",
                        "Select a valid Matrix Space to leave.",
                    );
                }
                self.last_error = None;
                self.set_pending_action_status("Leaving space...");
                ReduceOutcome::with_effect(
                    true,
                    BackendEffect::LeaveSpace {
                        space_id: trimmed_space_id,
                    },
                )
            }
            CoreCommand::FetchSpaceHierarchy { space_id } => {
                let trimmed_space_id = space_id.trim().to_owned();
                if trimmed_space_id.is_empty() || trimmed_space_id == SYNTHETIC_DM_SPACE_ID {
                    return ReduceOutcome::noop();
                }
                ReduceOutcome::with_effect(
                    false,
                    BackendEffect::FetchSpaceHierarchy {
                        space_id: trimmed_space_id,
                    },
                )
            }
            CoreCommand::FetchSpaceSettings { space_id } => {
                let trimmed_space_id = space_id.trim().to_owned();
                if trimmed_space_id.is_empty() || trimmed_space_id == SYNTHETIC_DM_SPACE_ID {
                    return ReduceOutcome::noop();
                }
                if let Some(ref mut snap) = self.space_settings {
                    if snap.space_id == trimmed_space_id {
                        snap.busy = true;
                        snap.last_error = None;
                    } else {
                        let fallback_name = self
                            .spaces
                            .iter()
                            .find(|s| s.id == trimmed_space_id)
                            .map(|s| s.name.clone())
                            .unwrap_or_default();
                        let fallback_topic = self
                            .space_topics
                            .get(&trimmed_space_id)
                            .cloned()
                            .unwrap_or_default();
                        *snap = SpaceSettingsSnapshot {
                            space_id: trimmed_space_id.clone(),
                            name: fallback_name,
                            topic: fallback_topic,
                            avatar_url: None,
                            can_edit_profile: false,
                            can_manage_children: false,
                            can_edit_power_levels: false,
                            local_power_level: 0,
                            power_levels: RoomPowerLevelsPolicy::default(),
                            join_rule: RoomJoinRuleMode::Invite,
                            can_edit_join_rules: false,
                            history_visibility: RoomHistoryVisibility::Shared,
                            can_edit_history_visibility: false,
                            guest_access: false,
                            can_edit_guest_access: false,
                            server_acl: None,
                            can_edit_server_acl: false,
                            room_version: None,
                            supports_knock: true,
                            supports_knock_restricted: true,
                            children: Vec::new(),
                            busy: true,
                            last_error: None,
                        };
                    }
                } else {
                    let fallback_name = self
                        .spaces
                        .iter()
                        .find(|s| s.id == trimmed_space_id)
                        .map(|s| s.name.clone())
                        .unwrap_or_default();
                    let fallback_topic = self
                        .space_topics
                        .get(&trimmed_space_id)
                        .cloned()
                        .unwrap_or_default();
                    self.space_settings = Some(SpaceSettingsSnapshot {
                        space_id: trimmed_space_id.clone(),
                        name: fallback_name,
                        topic: fallback_topic,
                        avatar_url: None,
                        can_edit_profile: false,
                        can_manage_children: false,
                        can_edit_power_levels: false,
                        local_power_level: 0,
                        power_levels: RoomPowerLevelsPolicy::default(),
                        join_rule: RoomJoinRuleMode::Invite,
                        can_edit_join_rules: false,
                        history_visibility: RoomHistoryVisibility::Shared,
                        can_edit_history_visibility: false,
                        guest_access: false,
                        can_edit_guest_access: false,
                        server_acl: None,
                        can_edit_server_acl: false,
                        room_version: None,
                        supports_knock: true,
                        supports_knock_restricted: true,
                        children: Vec::new(),
                        busy: true,
                        last_error: None,
                    });
                }
                ReduceOutcome::with_effect(
                    true,
                    BackendEffect::FetchSpaceSettings {
                        space_id: trimmed_space_id,
                    },
                )
            }
            CoreCommand::UpdateSpaceAvatar {
                space_id,
                data,
                mime_type,
            } => {
                let trimmed_space_id = space_id.trim().to_owned();
                if trimmed_space_id.is_empty() || trimmed_space_id == SYNTHETIC_DM_SPACE_ID {
                    return self.reject_invalid_input(
                        "update_space_avatar",
                        "Select a valid Matrix Space to update its avatar.",
                    );
                }
                let sniffed_mime = match validate_space_avatar_bytes(&data) {
                    Ok(mime) => mime,
                    Err(err) => {
                        self.set_space_settings_error(&trimmed_space_id, err.clone());
                        return self.reject_invalid_input("update_space_avatar", err);
                    }
                };
                let trimmed_mime = mime_type.trim().to_ascii_lowercase();
                if !trimmed_mime.is_empty()
                    && !matches!(
                        trimmed_mime.as_str(),
                        "image/png" | "image/jpeg" | "image/jpg" | "image/webp" | "image/gif"
                    )
                {
                    let err = "Space avatar must be a PNG, JPEG, WebP, or GIF image.".to_owned();
                    self.set_space_settings_error(&trimmed_space_id, err.clone());
                    return self.reject_invalid_input("update_space_avatar", err);
                }
                self.last_error = None;
                self.mark_space_settings_busy(&trimmed_space_id);
                self.set_pending_action_status("Updating space avatar...");
                ReduceOutcome::with_effect(
                    true,
                    BackendEffect::UpdateSpaceAvatar {
                        space_id: trimmed_space_id,
                        data,
                        mime_type: sniffed_mime.to_owned(),
                    },
                )
            }
            CoreCommand::CreateSpaceChannel {
                space_id,
                name,
                topic,
                kind,
                encrypted,
                suggested,
                access,
            } => {
                let trimmed_space_id = space_id.trim().to_owned();
                if trimmed_space_id.is_empty() || trimmed_space_id == SYNTHETIC_DM_SPACE_ID {
                    return self.reject_invalid_input(
                        "create_space_channel",
                        "Select a valid Matrix Space.",
                    );
                }
                let trimmed_name = name.trim().to_owned();
                if trimmed_name.is_empty() {
                    let err = "Channel name cannot be empty.".to_owned();
                    self.set_space_settings_error(&trimmed_space_id, err.clone());
                    return self.reject_invalid_input("create_space_channel", err);
                }
                let normalized_topic = topic.map(|t| t.trim().to_owned()).filter(|t| !t.is_empty());
                self.last_error = None;
                self.pending_select_space_id = None;
                self.mark_space_settings_busy(&trimmed_space_id);
                self.set_pending_action_status("Creating channel...");
                ReduceOutcome::with_effect(
                    true,
                    BackendEffect::CreateSpaceChannel {
                        space_id: trimmed_space_id,
                        name: trimmed_name,
                        topic: normalized_topic,
                        kind,
                        encrypted,
                        suggested,
                        access,
                    },
                )
            }
            CoreCommand::AddSpaceChild {
                space_id,
                child_room_id,
                suggested,
            } => {
                let trimmed_space_id = space_id.trim().to_owned();
                if trimmed_space_id.is_empty() || trimmed_space_id == SYNTHETIC_DM_SPACE_ID {
                    return self
                        .reject_invalid_input("add_space_child", "Select a valid Matrix Space.");
                }
                let valid_child_id = match validate_room_id(&child_room_id) {
                    Ok(id) => id,
                    Err(err) => {
                        self.set_space_settings_error(&trimmed_space_id, err.clone());
                        return self.reject_invalid_input("add_space_child", err);
                    }
                };
                if valid_child_id == trimmed_space_id {
                    let err = "A Space cannot be added as a child of itself.".to_owned();
                    self.set_space_settings_error(&trimmed_space_id, err.clone());
                    return self.reject_invalid_input("add_space_child", err);
                }
                self.last_error = None;
                self.mark_space_settings_busy(&trimmed_space_id);
                self.set_pending_action_status("Adding channel to space...");
                ReduceOutcome::with_effect(
                    true,
                    BackendEffect::AddSpaceChild {
                        space_id: trimmed_space_id,
                        child_room_id: valid_child_id,
                        suggested,
                    },
                )
            }
            CoreCommand::RemoveSpaceChild {
                space_id,
                child_room_id,
            } => {
                let trimmed_space_id = space_id.trim().to_owned();
                let trimmed_child_id = child_room_id.trim().to_owned();
                if trimmed_space_id.is_empty() || trimmed_space_id == SYNTHETIC_DM_SPACE_ID {
                    return self.reject_invalid_input(
                        "remove_space_child",
                        "Select a valid Matrix Space.",
                    );
                }
                if trimmed_child_id.is_empty() {
                    let err = "Channel room ID cannot be empty.".to_owned();
                    self.set_space_settings_error(&trimmed_space_id, err.clone());
                    return self.reject_invalid_input("remove_space_child", err);
                }
                self.last_error = None;
                self.mark_space_settings_busy(&trimmed_space_id);
                self.set_pending_action_status("Removing channel from space...");
                ReduceOutcome::with_effect(
                    true,
                    BackendEffect::RemoveSpaceChild {
                        space_id: trimmed_space_id,
                        child_room_id: trimmed_child_id,
                    },
                )
            }
            CoreCommand::ReorderSpaceChild {
                space_id,
                child_room_id,
                new_index,
            } => {
                let trimmed_space_id = space_id.trim().to_owned();
                let trimmed_child_id = child_room_id.trim().to_owned();
                if trimmed_space_id.is_empty() || trimmed_space_id == SYNTHETIC_DM_SPACE_ID {
                    return self.reject_invalid_input(
                        "reorder_space_child",
                        "Select a valid Matrix Space.",
                    );
                }
                if trimmed_child_id.is_empty() {
                    let err = "Channel room ID cannot be empty.".to_owned();
                    self.set_space_settings_error(&trimmed_space_id, err.clone());
                    return self.reject_invalid_input("reorder_space_child", err);
                }
                self.last_error = None;
                self.mark_space_settings_busy(&trimmed_space_id);
                self.set_pending_action_status("Reordering channels...");
                ReduceOutcome::with_effect(
                    true,
                    BackendEffect::ReorderSpaceChild {
                        space_id: trimmed_space_id,
                        child_room_id: trimmed_child_id,
                        new_index,
                    },
                )
            }
            CoreCommand::SetSpaceChildSuggested {
                space_id,
                child_room_id,
                suggested,
            } => {
                let trimmed_space_id = space_id.trim().to_owned();
                let trimmed_child_id = child_room_id.trim().to_owned();
                if trimmed_space_id.is_empty() || trimmed_space_id == SYNTHETIC_DM_SPACE_ID {
                    return self.reject_invalid_input(
                        "set_space_child_suggested",
                        "Select a valid Matrix Space.",
                    );
                }
                if trimmed_child_id.is_empty() {
                    let err = "Channel room ID cannot be empty.".to_owned();
                    self.set_space_settings_error(&trimmed_space_id, err.clone());
                    return self.reject_invalid_input("set_space_child_suggested", err);
                }
                self.last_error = None;
                self.mark_space_settings_busy(&trimmed_space_id);
                self.set_pending_action_status("Updating channel settings...");
                ReduceOutcome::with_effect(
                    true,
                    BackendEffect::SetSpaceChildSuggested {
                        space_id: trimmed_space_id,
                        child_room_id: trimmed_child_id,
                        suggested,
                    },
                )
            }
            CoreCommand::CreateRoom {
                name,
                topic,
                parent_space_id,
                kind,
                encrypted,
                is_direct,
                invite_user_ids,
            } => {
                self.pending_room_parent_space = parent_space_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty() && *s != SYNTHETIC_DM_SPACE_ID)
                    .map(ToOwned::to_owned);
                self.set_pending_action_status("Creating room...");
                ReduceOutcome::with_effect(
                    true,
                    BackendEffect::CreateRoom {
                        name,
                        topic,
                        parent_space_id,
                        kind,
                        encrypted,
                        is_direct,
                        invite_user_ids,
                    },
                )
            }
            CoreCommand::JoinRoom { room_id } => {
                let parsed = match parse_matrix_join_target(&room_id) {
                    Ok(parsed) => parsed,
                    Err(msg) => return self.reject_invalid_input("join_room", &msg),
                };
                self.leaving_room_ids.remove(&parsed.room_id_or_alias);
                self.pending_knock_prompt = None;
                self.last_error = None;
                self.set_pending_action_status("Joining room...");
                ReduceOutcome::with_effect(
                    true,
                    BackendEffect::JoinRoom {
                        room_id: room_id.trim().to_owned(),
                    },
                )
            }
            CoreCommand::JoinSpaceRoom { room_id, via } => {
                let trimmed_room_id = room_id.trim().to_owned();
                if trimmed_room_id.is_empty() {
                    return self
                        .reject_invalid_input("join_space_room", "Room ID cannot be empty.");
                }
                let clean_via = merge_via_lists(via, Vec::new());
                self.leaving_room_ids.remove(&trimmed_room_id);
                self.pending_knock_prompt = None;
                self.last_error = None;
                self.set_pending_action_status("Joining room...");
                ReduceOutcome::with_effect(
                    true,
                    BackendEffect::JoinSpaceRoom {
                        room_id: trimmed_room_id,
                        via: clean_via,
                    },
                )
            }
            CoreCommand::KnockRoom {
                room_id_or_alias,
                via,
                reason,
            } => {
                let parsed = match parse_matrix_join_target(&room_id_or_alias) {
                    Ok(parsed) => parsed,
                    Err(msg) => return self.reject_invalid_input("knock_room", &msg),
                };
                let clean_via = merge_via_lists(via, parsed.via_servers);
                let normalized_reason = reason
                    .map(|r| r.trim().to_owned())
                    .filter(|r| !r.is_empty());
                self.pending_knock_prompt = None;
                self.last_error = None;
                self.set_pending_action_status("Requesting to join room...");
                ReduceOutcome::with_effect(
                    true,
                    BackendEffect::KnockRoom {
                        room_id_or_alias: parsed.room_id_or_alias,
                        via: clean_via,
                        reason: normalized_reason,
                    },
                )
            }
            CoreCommand::DismissKnockPrompt => {
                if self.pending_knock_prompt.take().is_some() {
                    ReduceOutcome::changed()
                } else {
                    ReduceOutcome::noop()
                }
            }
            CoreCommand::LeaveRoom { room_id } => {
                let trimmed_room_id = room_id.trim().to_owned();
                if trimmed_room_id.is_empty() {
                    return self.reject_invalid_input("leave_room", "Room ID cannot be empty.");
                }
                if let Some(room) = self.rooms.iter().find(|r| r.id == trimmed_room_id).cloned() {
                    let mut parent_space_ids: BTreeSet<String> = BTreeSet::new();
                    if !room.space_id.is_empty() && room.space_id != SYNTHETIC_DM_SPACE_ID {
                        parent_space_ids.insert(room.space_id.clone());
                    }
                    for space in self.spaces.iter() {
                        if !space.is_synthetic_dm_bucket
                            && space.id != SYNTHETIC_DM_SPACE_ID
                            && space.child_room_ids.iter().any(|id| id == &trimmed_room_id)
                        {
                            parent_space_ids.insert(space.id.clone());
                        }
                    }
                    let empty_excluded = BTreeSet::new();
                    for space_id in parent_space_ids {
                        let fallback_via = matrix_id_server_name(&room.id)
                            .or_else(|| matrix_id_server_name(&space_id))
                            .into_iter()
                            .collect();
                        let preview = SpaceChildPreview {
                            room_id: room.id.clone(),
                            space_id: space_id.clone(),
                            name: room.name.clone(),
                            topic: room.topic.clone(),
                            is_voice: room.kind == RoomKind::Voice,
                            via: fallback_via,
                            member_count: None,
                            join_rule: None,
                        };
                        let existing = self
                            .space_unjoined_rooms
                            .remove(&space_id)
                            .unwrap_or_default();
                        let merged = normalize_space_unjoined_previews(
                            &space_id,
                            existing.into_iter().chain(std::iter::once(preview)),
                            &empty_excluded,
                        );
                        if !merged.is_empty() {
                            self.space_unjoined_rooms.insert(space_id, merged);
                        }
                    }
                }
                self.leaving_room_ids.insert(trimmed_room_id.clone());
                Arc::make_mut(&mut self.rooms).retain(|r| r.id != trimmed_room_id);
                self.dm_peer_statuses.remove(&trimmed_room_id);
                Arc::make_mut(&mut self.room_members).remove(&trimmed_room_id);
                if self.loading_members_room_id.as_deref() == Some(trimmed_room_id.as_str()) {
                    self.loading_members_room_id = None;
                }
                Arc::make_mut(&mut self.room_settings).remove(&trimmed_room_id);
                if self.loading_room_settings_id.as_deref() == Some(trimmed_room_id.as_str()) {
                    self.loading_room_settings_id = None;
                }
                self.typing_users.remove(&trimmed_room_id);
                Arc::make_mut(&mut self.room_read_states).remove(&trimmed_room_id);
                Arc::make_mut(&mut self.room_pinned_messages).remove(&trimmed_room_id);
                self.pending_pin_ops
                    .retain(|(r, _), _| r != &trimmed_room_id);
                self.room_pin_errors.remove(&trimmed_room_id);
                self.room_notification_modes.remove(&trimmed_room_id);
                self.room_drafts.remove(&trimmed_room_id);
                if self.loading_pinned_room_id.as_deref() == Some(trimmed_room_id.as_str()) {
                    self.loading_pinned_room_id = None;
                }
                if self
                    .room_search
                    .as_ref()
                    .is_some_and(|s| s.room_id == trimmed_room_id)
                {
                    self.room_search = None;
                }
                if self.local_typing_room_id.as_deref() == Some(trimmed_room_id.as_str()) {
                    self.local_typing_room_id = None;
                }
                for space in Arc::make_mut(&mut self.spaces).iter_mut() {
                    space.child_room_ids.retain(|id| id != &trimmed_room_id);
                }
                if self.active_room_id == trimmed_room_id {
                    self.active_room_id.clear();
                    self.active_thread_root_id = None;
                    self.active_reply_to_id = None;
                    self.timeline_loading_room_id = None;
                    self.recompute_e2ee_banner();
                }
                self.last_error = None;
                self.set_pending_action_status("Leaving room...");
                ReduceOutcome::with_effect(
                    true,
                    BackendEffect::LeaveRoom {
                        room_id: trimmed_room_id,
                    },
                )
            }
            CoreCommand::SearchUsers { query, limit } => {
                let Some(normalized) = normalize_user_search_query(&query) else {
                    let changed = !self.user_search_query.is_empty()
                        || !self.user_search_results.is_empty()
                        || self.user_search_loading;
                    self.user_search_query.clear();
                    self.user_search_results.clear();
                    self.user_search_loading = false;
                    return if changed {
                        ReduceOutcome::changed()
                    } else {
                        ReduceOutcome::noop()
                    };
                };
                let capped_limit = if limit == 0 {
                    DEFAULT_USER_SEARCH_LIMIT
                } else {
                    limit.min(MAX_USER_SEARCH_LIMIT)
                };
                self.user_search_query = normalized.clone();
                self.user_search_loading = true;
                self.last_error = None;
                ReduceOutcome::with_effect(
                    true,
                    BackendEffect::SearchUsers {
                        query: normalized,
                        limit: capped_limit,
                    },
                )
            }
            CoreCommand::StartDirectMessage { user_id } => {
                match validate_matrix_user_id(&user_id) {
                    Ok(normalized) => {
                        self.last_error = None;
                        self.set_pending_action_status("Starting direct message...");
                        ReduceOutcome::with_effect(
                            true,
                            BackendEffect::StartDirectMessage {
                                user_id: normalized,
                            },
                        )
                    }
                    Err(reason) => {
                        self.last_error = Some(reason.clone());
                        ReduceOutcome {
                            state_changed: true,
                            effects: Vec::new(),
                            edge_events: vec![CoreEvent::ErrorOccurred {
                                scope: "direct_message".to_owned(),
                                message: reason,
                            }],
                        }
                    }
                }
            }
            CoreCommand::AcceptInvite { room_id } => {
                let trimmed = room_id.trim().to_owned();
                if trimmed.is_empty() {
                    let reason = "Invite room ID cannot be empty.".to_owned();
                    self.last_error = Some(reason.clone());
                    return ReduceOutcome {
                        state_changed: true,
                        effects: Vec::new(),
                        edge_events: vec![CoreEvent::ErrorOccurred {
                            scope: "invite".to_owned(),
                            message: reason,
                        }],
                    };
                }
                self.leaving_room_ids.remove(&trimmed);
                self.pending_invites.retain(|inv| inv.room_id != trimmed);
                self.set_pending_action_status("Accepting invite...");
                ReduceOutcome::with_effect(true, BackendEffect::AcceptInvite { room_id: trimmed })
            }
            CoreCommand::DeclineInvite { room_id } => {
                let trimmed = room_id.trim().to_owned();
                if trimmed.is_empty() {
                    let reason = "Invite room ID cannot be empty.".to_owned();
                    self.last_error = Some(reason.clone());
                    return ReduceOutcome {
                        state_changed: true,
                        effects: Vec::new(),
                        edge_events: vec![CoreEvent::ErrorOccurred {
                            scope: "invite".to_owned(),
                            message: reason,
                        }],
                    };
                }
                self.pending_invites.retain(|inv| inv.room_id != trimmed);
                self.set_pending_action_status("Declining invite...");
                ReduceOutcome::with_effect(true, BackendEffect::DeclineInvite { room_id: trimmed })
            }
            CoreCommand::FetchRoomMembers { room_id } => {
                let trimmed = room_id.trim().to_owned();
                if trimmed.is_empty() {
                    return ReduceOutcome::noop();
                }
                self.loading_members_room_id = Some(trimmed.clone());
                ReduceOutcome::with_effect(
                    true,
                    BackendEffect::FetchRoomMembers { room_id: trimmed },
                )
            }
            CoreCommand::InviteUserToRoom { room_id, user_id } => {
                let trimmed_room_id = room_id.trim().to_owned();
                if trimmed_room_id.is_empty() {
                    return self.reject_invalid_input("invite_user", "Room ID cannot be empty.");
                }
                match validate_matrix_user_id(&user_id) {
                    Ok(normalized) => {
                        if self
                            .auth
                            .user_id()
                            .is_some_and(|me| me.eq_ignore_ascii_case(&normalized))
                        {
                            return self.reject_invalid_input(
                                "invite_user",
                                "You cannot invite yourself.",
                            );
                        }
                        self.last_error = None;
                        self.set_pending_action_status("Inviting user...");
                        ReduceOutcome::with_effect(
                            true,
                            BackendEffect::InviteUserToRoom {
                                room_id: trimmed_room_id,
                                user_id: normalized,
                            },
                        )
                    }
                    Err(reason) => self.reject_invalid_input("invite_user", reason),
                }
            }
            CoreCommand::InviteUserToSpace {
                space_id,
                user_id,
                child_room_ids,
            } => {
                let trimmed_space_id = space_id.trim().to_owned();
                if trimmed_space_id.is_empty() || trimmed_space_id == SYNTHETIC_DM_SPACE_ID {
                    return self.reject_invalid_input(
                        "invite_user_to_space",
                        "Select a valid Matrix Space.",
                    );
                }
                let normalized_user = match validate_matrix_user_id(&user_id) {
                    Ok(valid) => valid,
                    Err(reason) => {
                        return self.reject_invalid_input("invite_user_to_space", reason)
                    }
                };
                if self
                    .auth
                    .user_id()
                    .is_some_and(|me| me.eq_ignore_ascii_case(&normalized_user))
                {
                    return self.reject_invalid_input(
                        "invite_user_to_space",
                        "You cannot invite yourself.",
                    );
                }
                let mut seen = BTreeSet::new();
                let mut dedup_children = Vec::with_capacity(child_room_ids.len());
                for raw_cid in child_room_ids {
                    let cid = raw_cid.trim().to_owned();
                    if !cid.is_empty() && cid != trimmed_space_id && seen.insert(cid.clone()) {
                        dedup_children.push(cid);
                    }
                }
                self.last_error = None;
                self.last_space_cascade_report = None;
                self.set_pending_action_status("Inviting user to space...");
                ReduceOutcome::with_effect(
                    true,
                    BackendEffect::InviteUserToSpace {
                        space_id: trimmed_space_id,
                        user_id: normalized_user,
                        child_room_ids: dedup_children,
                    },
                )
            }
            CoreCommand::KickUser {
                room_id,
                user_id,
                reason,
            } => self.reduce_moderation_command(
                "kick_user",
                "You cannot kick yourself from a room.",
                "Kicking user...",
                room_id,
                user_id,
                reason,
                |room_id, user_id, reason| BackendEffect::KickUser {
                    room_id,
                    user_id,
                    reason,
                },
            ),
            CoreCommand::BanUser {
                room_id,
                user_id,
                reason,
            } => self.reduce_moderation_command(
                "ban_user",
                "You cannot ban yourself from a room.",
                "Banning user...",
                room_id,
                user_id,
                reason,
                |room_id, user_id, reason| BackendEffect::BanUser {
                    room_id,
                    user_id,
                    reason,
                },
            ),
            CoreCommand::UnbanUser {
                room_id,
                user_id,
                reason,
            } => {
                let target_room = room_id.trim().to_owned();
                let outcome = self.reduce_moderation_command(
                    "unban_user",
                    "You cannot unban yourself.",
                    "Unbanning user...",
                    room_id,
                    user_id,
                    reason,
                    |room_id, user_id, reason| BackendEffect::UnbanUser {
                        room_id,
                        user_id,
                        reason,
                    },
                );
                if !outcome.effects.is_empty() && !target_room.is_empty() {
                    self.loading_members_room_id = Some(target_room);
                }
                outcome
            }
            CoreCommand::SetUserPowerLevel {
                room_id,
                user_id,
                power_level,
                cascade_child_room_ids,
            } => {
                let trimmed_room_id = room_id.trim().to_owned();
                if trimmed_room_id.is_empty() || trimmed_room_id == SYNTHETIC_DM_SPACE_ID {
                    return self.reject_invalid_input(
                        "set_user_power_level",
                        "Room or Space ID cannot be empty.",
                    );
                }
                let normalized_user = match validate_matrix_user_id(&user_id) {
                    Ok(valid) => valid,
                    Err(reason) => {
                        self.set_space_settings_error(&trimmed_room_id, reason.clone());
                        return self.reject_invalid_input("set_user_power_level", reason);
                    }
                };
                if let Err(reason) = validate_assignable_power_level(power_level) {
                    self.set_space_settings_error(&trimmed_room_id, reason.clone());
                    return self.reject_invalid_input("set_user_power_level", reason);
                }
                if let Some(snap) = self.room_members.get(&trimmed_room_id) {
                    if let Some(target) = snap
                        .members
                        .iter()
                        .find(|m| m.user_id.eq_ignore_ascii_case(&normalized_user))
                    {
                        if let Err(reason) =
                            snap.can_set_power_level(self.auth.user_id(), target, power_level)
                        {
                            self.set_space_settings_error(&trimmed_room_id, reason.clone());
                            return self.reject_invalid_input("set_user_power_level", reason);
                        }
                    } else if !snap.can_edit_power_levels() {
                        let reason = format!(
                            "You need power level {} or higher to manage roles.",
                            snap.power_levels_event_level
                        );
                        self.set_space_settings_error(&trimmed_room_id, reason.clone());
                        return self.reject_invalid_input("set_user_power_level", reason);
                    }
                }
                let mut seen = BTreeSet::new();
                let mut dedup_children = Vec::with_capacity(cascade_child_room_ids.len());
                for raw_cid in cascade_child_room_ids {
                    let cid = raw_cid.trim().to_owned();
                    if !cid.is_empty() && cid != trimmed_room_id && seen.insert(cid.clone()) {
                        dedup_children.push(cid);
                    }
                }
                self.last_error = None;
                self.last_space_cascade_report = None;
                self.mark_space_settings_busy(&trimmed_room_id);
                self.set_pending_action_status("Updating power level...");
                ReduceOutcome::with_effect(
                    true,
                    BackendEffect::SetUserPowerLevel {
                        room_id: trimmed_room_id,
                        user_id: normalized_user,
                        power_level,
                        cascade_child_room_ids: dedup_children,
                    },
                )
            }
            CoreCommand::UpdateRoomPowerLevelsPolicy { room_id, policy } => {
                let trimmed_room_id = room_id.trim().to_owned();
                if trimmed_room_id.is_empty() || trimmed_room_id == SYNTHETIC_DM_SPACE_ID {
                    return self.reject_invalid_input(
                        "update_room_power_levels_policy",
                        "Room or Space ID cannot be empty.",
                    );
                }
                let cached_policy_and_pl: Option<(RoomPowerLevelsPolicy, i64)> = self
                    .room_settings
                    .get(&trimmed_room_id)
                    .map(|s| (s.power_levels.clone(), s.local_power_level))
                    .or_else(|| {
                        self.space_settings
                            .as_ref()
                            .filter(|s| s.space_id == trimmed_room_id)
                            .map(|s| (s.power_levels.clone(), s.local_power_level))
                    });
                if let Some((current_policy, local_pl)) = cached_policy_and_pl {
                    if let Err(reason) =
                        apply_power_levels_policy_update(&current_policy, &policy, local_pl)
                    {
                        self.room_settings_last_error = Some(reason.clone());
                        self.set_space_settings_error(&trimmed_room_id, reason.clone());
                        return self
                            .reject_invalid_input("update_room_power_levels_policy", reason);
                    }
                } else if let Some(snap) = self.room_members.get(&trimmed_room_id) {
                    if !snap.can_edit_power_levels() {
                        let reason = format!(
                            "You need power level {} or higher to edit room permissions.",
                            snap.power_levels_event_level
                        );
                        self.room_settings_last_error = Some(reason.clone());
                        self.set_space_settings_error(&trimmed_room_id, reason.clone());
                        return self
                            .reject_invalid_input("update_room_power_levels_policy", reason);
                    }
                }
                self.last_error = None;
                self.room_settings_last_error = None;
                self.mark_space_settings_busy(&trimmed_room_id);
                self.set_pending_action_status("Updating room permissions...");
                ReduceOutcome::with_effect(
                    true,
                    BackendEffect::UpdateRoomPowerLevelsPolicy {
                        room_id: trimmed_room_id,
                        policy,
                    },
                )
            }
            CoreCommand::ModerateCallPowerLevel {
                room_id,
                user_id,
                action,
            } => {
                let trimmed_room_id = room_id.trim().to_owned();
                if trimmed_room_id.is_empty() || trimmed_room_id == SYNTHETIC_DM_SPACE_ID {
                    return self.reject_invalid_input(
                        "moderate_call_power_level",
                        "Room ID cannot be empty.",
                    );
                }
                if self
                    .rooms
                    .iter()
                    .find(|r| r.id == trimmed_room_id)
                    .is_some_and(|r| r.is_direct)
                {
                    return self.reject_invalid_input(
                        "moderate_call_power_level",
                        "Call moderation is not available in direct messages.",
                    );
                }
                let trimmed_user_id = match validate_matrix_user_id(&user_id) {
                    Ok(uid) => uid,
                    Err(reason) => {
                        return self.reject_invalid_input("moderate_call_power_level", reason);
                    }
                };
                let local_uid = self.auth.user_id();
                if local_uid == Some(trimmed_user_id.as_str()) {
                    return self.reject_invalid_input(
                        "moderate_call_power_level",
                        "You cannot apply call moderation to yourself.",
                    );
                }
                if let Some(snap) = self.room_members.get(&trimmed_room_id) {
                    if let Some(target) = snap.members.iter().find(|m| m.user_id == trimmed_user_id)
                    {
                        let allowed = match action {
                            CallPowerLevelModerationAction::MuteInCall => {
                                snap.can_mute_in_call(local_uid, target)
                            }
                            CallPowerLevelModerationAction::UnmuteInCall => {
                                snap.can_unmute_member(local_uid, target)
                            }
                        };
                        if !allowed {
                            return self.reject_invalid_input(
                                "moderate_call_power_level",
                                "You do not have permission to moderate this participant.",
                            );
                        }
                    } else if !snap.can_edit_power_levels() {
                        return self.reject_invalid_input(
                            "moderate_call_power_level",
                            format!(
                                "You need power level {} or higher to moderate call permissions.",
                                snap.power_levels_event_level
                            ),
                        );
                    }
                }
                self.last_error = None;
                self.set_pending_action_status(match action {
                    CallPowerLevelModerationAction::MuteInCall => "Muting participant in call...",
                    CallPowerLevelModerationAction::UnmuteInCall => {
                        "Unmuting participant in call..."
                    }
                });
                ReduceOutcome::with_effect(
                    true,
                    BackendEffect::ModerateCallPowerLevel {
                        room_id: trimmed_room_id,
                        user_id: trimmed_user_id,
                        action,
                    },
                )
            }
            CoreCommand::DisconnectCallParticipant {
                room_id,
                user_id,
                reason,
            } => {
                let trimmed_room_id = room_id.trim().to_owned();
                if trimmed_room_id.is_empty() || trimmed_room_id == SYNTHETIC_DM_SPACE_ID {
                    return self.reject_invalid_input(
                        "disconnect_call_participant",
                        "Room ID cannot be empty.",
                    );
                }
                if self
                    .rooms
                    .iter()
                    .find(|r| r.id == trimmed_room_id)
                    .is_some_and(|r| r.is_direct)
                {
                    return self.reject_invalid_input(
                        "disconnect_call_participant",
                        "Call moderation is not available in direct messages.",
                    );
                }
                let trimmed_user_id = match validate_matrix_user_id(&user_id) {
                    Ok(uid) => uid,
                    Err(reason) => {
                        return self.reject_invalid_input("disconnect_call_participant", reason);
                    }
                };
                let local_uid = self.auth.user_id();
                if local_uid == Some(trimmed_user_id.as_str()) {
                    return self.reject_invalid_input(
                        "disconnect_call_participant",
                        "You cannot disconnect yourself from a call via moderation.",
                    );
                }
                if let Some(snap) = self.room_members.get(&trimmed_room_id) {
                    if let Some(target) = snap.members.iter().find(|m| m.user_id == trimmed_user_id)
                    {
                        if !snap.can_redact(local_uid, target) {
                            return self.reject_invalid_input(
                                "disconnect_call_participant",
                                "You do not have permission to disconnect this participant.",
                            );
                        }
                    } else if !snap.can_redact_others() {
                        return self.reject_invalid_input(
                            "disconnect_call_participant",
                            format!(
                                "You need power level {} or higher to disconnect call participants.",
                                snap.redact_level
                            ),
                        );
                    }
                }
                let clean_reason = {
                    let t = reason.trim();
                    if t.is_empty() {
                        crate::domain::CALL_DISCONNECT_REASON.to_owned()
                    } else {
                        t.to_owned()
                    }
                };
                self.last_error = None;
                ReduceOutcome::with_effect(
                    true,
                    BackendEffect::DisconnectCallParticipant {
                        room_id: trimmed_room_id,
                        user_id: trimmed_user_id,
                        reason: clean_reason,
                    },
                )
            }
            CoreCommand::RedactUserRecentMessages {
                room_id,
                user_id,
                limit,
                reason,
            } => {
                let trimmed_room_id = room_id.trim().to_owned();
                if trimmed_room_id.is_empty() || trimmed_room_id == SYNTHETIC_DM_SPACE_ID {
                    return self.reject_invalid_input(
                        "redact_user_recent_messages",
                        "Room ID cannot be empty.",
                    );
                }
                let normalized_user = match validate_matrix_user_id(&user_id) {
                    Ok(valid) => valid,
                    Err(err) => {
                        return self.reject_invalid_input("redact_user_recent_messages", err);
                    }
                };
                let is_self = self
                    .auth
                    .user_id()
                    .is_some_and(|me| me.eq_ignore_ascii_case(&normalized_user));
                if !is_self {
                    if let Some(snap) = self.room_members.get(&trimmed_room_id) {
                        if !snap.can_redact_others() {
                            return self.reject_invalid_input(
                                "redact_user_recent_messages",
                                format!(
                                    "You need power level {} or higher to remove messages sent by others.",
                                    snap.redact_level
                                ),
                            );
                        }
                    } else if let Some(snap) = self.room_settings.get(&trimmed_room_id) {
                        if !is_privileged_creator_power_level(snap.local_power_level)
                            && snap.local_power_level < snap.power_levels.redact
                        {
                            return self.reject_invalid_input(
                                "redact_user_recent_messages",
                                format!(
                                    "You need power level {} or higher to remove messages sent by others.",
                                    snap.power_levels.redact
                                ),
                            );
                        }
                    }
                }
                let cap = limit
                    .unwrap_or(DEFAULT_BULK_REDACT_LIMIT)
                    .min(MAX_BULK_REDACT_LIMIT);
                let event_ids = self
                    .timelines
                    .get(&trimmed_room_id)
                    .map(|tl| collect_recent_redactable_event_ids(&tl.items, &normalized_user, cap))
                    .unwrap_or_default();
                let clean_reason = reason.and_then(|r| {
                    let t = r.trim();
                    (!t.is_empty()).then(|| t.to_owned())
                });
                if event_ids.is_empty() {
                    self.last_error = None;
                    self.last_bulk_redact_report = Some(BulkRedactReport::from_outcomes(
                        trimmed_room_id,
                        normalized_user,
                        0,
                        0,
                        &[],
                    ));
                    return ReduceOutcome::changed();
                }
                self.last_error = None;
                self.last_bulk_redact_report = None;
                self.set_pending_action_status("Removing recent messages...");
                ReduceOutcome::with_effect(
                    true,
                    BackendEffect::RedactUserRecentMessages {
                        room_id: trimmed_room_id,
                        user_id: normalized_user,
                        event_ids,
                        reason: clean_reason,
                    },
                )
            }
            CoreCommand::DismissBulkRedactReport => {
                if self.last_bulk_redact_report.take().is_some() {
                    ReduceOutcome::changed()
                } else {
                    ReduceOutcome::noop()
                }
            }
            CoreCommand::SpaceModerateUser {
                space_id,
                user_id,
                action,
                reason,
                cascade_child_room_ids,
            } => {
                let trimmed_space_id = space_id.trim().to_owned();
                if trimmed_space_id.is_empty() || trimmed_space_id == SYNTHETIC_DM_SPACE_ID {
                    return self.reject_invalid_input(
                        "space_moderate_user",
                        "Select a valid Matrix Space.",
                    );
                }
                let normalized_user = match validate_matrix_user_id(&user_id) {
                    Ok(valid) => valid,
                    Err(err) => {
                        self.set_space_settings_error(&trimmed_space_id, err.clone());
                        return self.reject_invalid_input("space_moderate_user", err);
                    }
                };
                if self
                    .auth
                    .user_id()
                    .is_some_and(|me| me.eq_ignore_ascii_case(&normalized_user))
                {
                    let err = match action {
                        SpaceModerationAction::Kick => "You cannot kick yourself from a Space.",
                        SpaceModerationAction::Ban => "You cannot ban yourself from a Space.",
                        SpaceModerationAction::Unban => "You cannot unban yourself.",
                    };
                    self.set_space_settings_error(&trimmed_space_id, err.to_owned());
                    return self.reject_invalid_input("space_moderate_user", err);
                }
                let clean_reason = reason.and_then(|r| {
                    let t = r.trim();
                    (!t.is_empty()).then(|| t.to_owned())
                });
                let mut seen = BTreeSet::new();
                let mut dedup_children = Vec::with_capacity(cascade_child_room_ids.len());
                for raw_cid in cascade_child_room_ids {
                    let cid = raw_cid.trim().to_owned();
                    if !cid.is_empty() && cid != trimmed_space_id && seen.insert(cid.clone()) {
                        dedup_children.push(cid);
                    }
                }
                self.last_error = None;
                self.last_space_cascade_report = None;
                self.mark_space_settings_busy(&trimmed_space_id);
                let pending = match action {
                    SpaceModerationAction::Kick => "Kicking user from space...",
                    SpaceModerationAction::Ban => "Banning user from space...",
                    SpaceModerationAction::Unban => "Unbanning user in space...",
                };
                self.set_pending_action_status(pending);
                ReduceOutcome::with_effect(
                    true,
                    BackendEffect::SpaceModerateUser {
                        space_id: trimmed_space_id,
                        user_id: normalized_user,
                        action,
                        reason: clean_reason,
                        cascade_child_room_ids: dedup_children,
                    },
                )
            }
            CoreCommand::DismissSpaceCascadeReport => {
                if self.last_space_cascade_report.take().is_some() {
                    ReduceOutcome::changed()
                } else {
                    ReduceOutcome::noop()
                }
            }
            CoreCommand::FetchRoomSettings { room_id } => {
                let trimmed = room_id.trim().to_owned();
                if trimmed.is_empty() {
                    return ReduceOutcome::noop();
                }
                self.loading_room_settings_id = Some(trimmed.clone());
                self.room_settings_last_error = None;
                ReduceOutcome::with_effect(
                    true,
                    BackendEffect::FetchRoomSettings { room_id: trimmed },
                )
            }
            CoreCommand::UpdateRoomProfile {
                room_id,
                name,
                topic,
            } => {
                let trimmed_room_id = room_id.trim().to_owned();
                if trimmed_room_id.is_empty() {
                    return self
                        .reject_invalid_input("update_room_profile", "Room ID cannot be empty.");
                }
                let trimmed_name = name.trim().to_owned();
                if trimmed_name.is_empty() {
                    return self
                        .reject_invalid_input("update_room_profile", "Room name cannot be empty.");
                }
                let normalized_topic = topic.map(|t| t.trim().to_owned()).filter(|t| !t.is_empty());
                self.last_error = None;
                self.set_pending_action_status("Saving room settings...");
                ReduceOutcome::with_effect(
                    true,
                    BackendEffect::UpdateRoomProfile {
                        room_id: trimmed_room_id,
                        name: trimmed_name,
                        topic: normalized_topic,
                    },
                )
            }
            CoreCommand::SetRoomAvatar { room_id, file_path } => {
                let trimmed_room_id = room_id.trim().to_owned();
                if trimmed_room_id.is_empty() {
                    return self
                        .reject_invalid_input("set_room_avatar", "Room ID cannot be empty.");
                }
                let trimmed_path = file_path.trim().to_owned();
                if trimmed_path.is_empty() {
                    return self.reject_invalid_input(
                        "set_room_avatar",
                        "Select an image file for the room avatar.",
                    );
                }
                self.last_error = None;
                self.room_settings_last_error = None;
                self.set_pending_action_status("Updating room avatar...");
                ReduceOutcome::with_effect(
                    true,
                    BackendEffect::SetRoomAvatar {
                        room_id: trimmed_room_id,
                        file_path: trimmed_path,
                    },
                )
            }
            CoreCommand::UpdateRoomAvatarBytes {
                room_id,
                data,
                mime_type,
            } => {
                let trimmed_room_id = room_id.trim().to_owned();
                if trimmed_room_id.is_empty() {
                    return self
                        .reject_invalid_input("set_room_avatar", "Room ID cannot be empty.");
                }
                let sniffed_mime = match validate_space_avatar_bytes(&data) {
                    Ok(mime) => mime,
                    Err(err) => {
                        self.room_settings_last_error = Some(err.clone());
                        return self.reject_invalid_input("set_room_avatar", err);
                    }
                };
                let trimmed_mime = mime_type.trim().to_ascii_lowercase();
                if !trimmed_mime.is_empty()
                    && !matches!(
                        trimmed_mime.as_str(),
                        "image/png" | "image/jpeg" | "image/jpg" | "image/webp" | "image/gif"
                    )
                {
                    let err = "Room avatar must be a PNG, JPEG, WebP, or GIF image.".to_owned();
                    self.room_settings_last_error = Some(err.clone());
                    return self.reject_invalid_input("set_room_avatar", err);
                }
                self.last_error = None;
                self.room_settings_last_error = None;
                self.set_pending_action_status("Updating room avatar...");
                ReduceOutcome::with_effect(
                    true,
                    BackendEffect::UpdateRoomAvatarBytes {
                        room_id: trimmed_room_id,
                        data,
                        mime_type: sniffed_mime.to_owned(),
                    },
                )
            }
            CoreCommand::UpdateRoomJoinRule { room_id, join_rule } => {
                let trimmed_room_id = room_id.trim().to_owned();
                if trimmed_room_id.is_empty() {
                    return self
                        .reject_invalid_input("update_room_join_rule", "Room ID cannot be empty.");
                }
                let (can_edit, room_version, supports_knock, supports_knock_restricted) =
                    if let Some(snap) = self.room_settings_for(&trimmed_room_id) {
                        (
                            snap.permissions.can_edit_join_rules,
                            snap.room_version.as_deref(),
                            snap.supports_knock,
                            snap.supports_knock_restricted,
                        )
                    } else if let Some(snap) = self.space_settings_for(&trimmed_room_id) {
                        (
                            snap.can_edit_join_rules,
                            snap.room_version.as_deref(),
                            snap.supports_knock,
                            snap.supports_knock_restricted,
                        )
                    } else {
                        (true, None, true, true)
                    };
                if !can_edit {
                    return self.reject_invalid_input(
                        "update_room_join_rule",
                        "You do not have permission to edit join rules in this room.",
                    );
                }
                let normalized_rule = match validate_join_rule_for_room_version(
                    join_rule,
                    room_version,
                    supports_knock,
                    supports_knock_restricted,
                ) {
                    Ok(valid) => valid,
                    Err(err) => return self.reject_invalid_input("update_room_join_rule", err),
                };
                self.last_error = None;
                self.room_settings_last_error = None;
                self.mark_space_settings_busy(&trimmed_room_id);
                self.set_pending_action_status("Updating join rules...");
                ReduceOutcome::with_effect(
                    true,
                    BackendEffect::UpdateRoomJoinRule {
                        room_id: trimmed_room_id,
                        join_rule: normalized_rule,
                    },
                )
            }
            CoreCommand::UpdateRoomHistoryVisibility {
                room_id,
                history_visibility,
            } => {
                let trimmed_room_id = room_id.trim().to_owned();
                if trimmed_room_id.is_empty() {
                    return self.reject_invalid_input(
                        "update_room_history_visibility",
                        "Room ID cannot be empty.",
                    );
                }
                if let Some(snap) = self.room_settings_for(&trimmed_room_id) {
                    if !snap.permissions.can_edit_history_visibility {
                        return self.reject_invalid_input(
                            "update_room_history_visibility",
                            "You do not have permission to change history visibility in this room.",
                        );
                    }
                } else if let Some(snap) = self.space_settings_for(&trimmed_room_id) {
                    if !snap.can_edit_history_visibility {
                        return self.reject_invalid_input(
                            "update_room_history_visibility",
                            "You do not have permission to change history visibility in this Space.",
                        );
                    }
                }
                self.last_error = None;
                self.room_settings_last_error = None;
                self.mark_space_settings_busy(&trimmed_room_id);
                self.set_pending_action_status("Updating history visibility...");
                ReduceOutcome::with_effect(
                    true,
                    BackendEffect::UpdateRoomHistoryVisibility {
                        room_id: trimmed_room_id,
                        history_visibility,
                    },
                )
            }
            CoreCommand::UpdateRoomGuestAccess {
                room_id,
                guest_access,
            } => {
                let trimmed_room_id = room_id.trim().to_owned();
                if trimmed_room_id.is_empty() {
                    return self.reject_invalid_input(
                        "update_room_guest_access",
                        "Room ID cannot be empty.",
                    );
                }
                if let Some(snap) = self.room_settings_for(&trimmed_room_id) {
                    if !snap.permissions.can_edit_guest_access {
                        return self.reject_invalid_input(
                            "update_room_guest_access",
                            "You do not have permission to change guest access in this room.",
                        );
                    }
                } else if let Some(snap) = self.space_settings_for(&trimmed_room_id) {
                    if !snap.can_edit_guest_access {
                        return self.reject_invalid_input(
                            "update_room_guest_access",
                            "You do not have permission to change guest access in this Space.",
                        );
                    }
                }
                self.last_error = None;
                self.room_settings_last_error = None;
                self.mark_space_settings_busy(&trimmed_room_id);
                self.set_pending_action_status("Updating guest access...");
                ReduceOutcome::with_effect(
                    true,
                    BackendEffect::UpdateRoomGuestAccess {
                        room_id: trimmed_room_id,
                        guest_access,
                    },
                )
            }
            CoreCommand::UpdateRoomServerAcl {
                room_id,
                allow,
                deny,
                allow_ip_literals,
            } => {
                let trimmed_room_id = room_id.trim().to_owned();
                if trimmed_room_id.is_empty() {
                    return self.reject_invalid_input(
                        "update_room_server_acl",
                        "Room ID cannot be empty.",
                    );
                }
                if let Some(snap) = self.room_settings_for(&trimmed_room_id) {
                    if !snap.permissions.can_edit_server_acl {
                        return self.reject_invalid_input(
                            "update_room_server_acl",
                            "You do not have permission to edit Server ACLs in this room.",
                        );
                    }
                } else if let Some(snap) = self.space_settings_for(&trimmed_room_id) {
                    if !snap.can_edit_server_acl {
                        return self.reject_invalid_input(
                            "update_room_server_acl",
                            "You do not have permission to edit Server ACLs in this Space.",
                        );
                    }
                }
                let Some(own_server) = self
                    .auth
                    .user_id()
                    .and_then(extract_server_name_from_user_id)
                else {
                    return self.reject_invalid_input(
                        "update_room_server_acl",
                        "Sign in before editing Server ACLs so your homeserver can be protected against lockout.",
                    );
                };
                let proposed = RoomServerAcl {
                    allow,
                    deny,
                    allow_ip_literals,
                };
                let validated = match validate_room_server_acl(&proposed, own_server) {
                    Ok(acl) => acl,
                    Err(err) => return self.reject_invalid_input("update_room_server_acl", err),
                };
                self.last_error = None;
                self.room_settings_last_error = None;
                self.mark_space_settings_busy(&trimmed_room_id);
                self.set_pending_action_status("Updating server ACLs...");
                ReduceOutcome::with_effect(
                    true,
                    BackendEffect::UpdateRoomServerAcl {
                        room_id: trimmed_room_id,
                        acl: validated,
                    },
                )
            }
            CoreCommand::ManageRoomAlias { room_id, action } => {
                let trimmed_room_id = room_id.trim().to_owned();
                if trimmed_room_id.is_empty() {
                    return self
                        .reject_invalid_input("manage_room_alias", "Room ID cannot be empty.");
                }
                let normalized_action = match action {
                    RoomAliasAction::Add { alias } => match validate_room_alias(&alias) {
                        Ok(valid) => RoomAliasAction::Add { alias: valid },
                        Err(err) => return self.reject_invalid_input("manage_room_alias", err),
                    },
                    RoomAliasAction::Remove { alias } => match validate_room_alias(&alias) {
                        Ok(valid) => RoomAliasAction::Remove { alias: valid },
                        Err(err) => return self.reject_invalid_input("manage_room_alias", err),
                    },
                    RoomAliasAction::SetCanonical { alias } => {
                        let normalized = match alias {
                            Some(raw) => match validate_room_alias(&raw) {
                                Ok(valid) => Some(valid),
                                Err(err) => {
                                    return self.reject_invalid_input("manage_room_alias", err)
                                }
                            },
                            None => None,
                        };
                        RoomAliasAction::SetCanonical { alias: normalized }
                    }
                };
                self.last_error = None;
                self.set_pending_action_status("Updating room aliases...");
                ReduceOutcome::with_effect(
                    true,
                    BackendEffect::ManageRoomAlias {
                        room_id: trimmed_room_id,
                        action: normalized_action,
                    },
                )
            }
            CoreCommand::EnableRoomEncryption { room_id } => {
                let trimmed_room_id = room_id.trim().to_owned();
                if trimmed_room_id.is_empty() {
                    return self.reject_invalid_input(
                        "enable_room_encryption",
                        "Room ID cannot be empty.",
                    );
                }
                if self
                    .room_settings_for(&trimmed_room_id)
                    .is_some_and(|snapshot| snapshot.is_encrypted)
                {
                    return ReduceOutcome::noop();
                }
                self.last_error = None;
                self.set_pending_action_status("Enabling encryption...");
                ReduceOutcome::with_effect(
                    true,
                    BackendEffect::EnableRoomEncryption {
                        room_id: trimmed_room_id,
                    },
                )
            }
            CoreCommand::PaginateBack { room_id, limit } => {
                let tl = Self::timeline_or_default_mut_in(&mut self.timelines, &room_id);
                if tl.loading_back {
                    return ReduceOutcome::noop();
                }
                tl.loading_back = true;
                if self.active_room_id == room_id {
                    self.history_browse_rooms.insert(room_id.clone());
                }
                self.timeline_loading_room_id = Some(room_id.clone());
                if self.active_room_id == room_id {
                    self.loading_toast_dismissed = false;
                    self.last_raw_loading_status = self.raw_loading_status();
                } else {
                    self.reconcile_loading_toast();
                }
                ReduceOutcome::with_effect(true, BackendEffect::PaginateBack { room_id, limit })
            }
            CoreCommand::SendMessage {
                room_id,
                client_txn_id,
                body,
                reply_to_event_id,
                thread_root_event_id,
            } => {
                if let Some(room) = self.rooms.iter().find(|r| r.id == room_id) {
                    if room.is_invited {
                        let reason = "Accept this invitation before sending messages.".to_owned();
                        self.last_error = Some(reason.clone());
                        return ReduceOutcome {
                            state_changed: true,
                            effects: Vec::new(),
                            edge_events: vec![CoreEvent::ErrorOccurred {
                                scope: "send_message".to_owned(),
                                message: reason,
                            }],
                        };
                    }
                    if room.is_direct
                        && self.dm_peer_status(&room_id) == Some(DmPeerStatus::Invited)
                    {
                        let peer_label = room.dm_peer_mxid.as_deref().unwrap_or(room.name.as_str());
                        let reason = format!(
                            "Waiting for {peer_label} to accept your DM invite before sending."
                        );
                        self.last_error = Some(reason.clone());
                        return ReduceOutcome {
                            state_changed: true,
                            effects: Vec::new(),
                            edge_events: vec![CoreEvent::ErrorOccurred {
                                scope: "send_message".to_owned(),
                                message: reason,
                            }],
                        };
                    }
                }
                if !self.can_send_messages_in_room(&room_id) {
                    let reason =
                        "You do not have permission to send messages in this room.".to_owned();
                    self.last_error = Some(reason.clone());
                    return ReduceOutcome {
                        state_changed: true,
                        effects: Vec::new(),
                        edge_events: vec![CoreEvent::ErrorOccurred {
                            scope: "send_message".to_owned(),
                            message: reason,
                        }],
                    };
                }
                let sender = self.auth.user_id().unwrap_or("@local:pending").to_owned();
                let sender_display_name = self.known_display_name_for_sender(&room_id, &sender);
                let is_encrypted = self
                    .rooms
                    .iter()
                    .find(|r| r.id == room_id)
                    .is_some_and(|r| r.is_encrypted);

                let in_reply_to = reply_to_event_id.as_ref().map(|target_id| {
                    let found = self
                        .timelines
                        .get(&room_id)
                        .and_then(|tl| tl.items.iter().find(|i| i.event_id == *target_id));
                    ReplyPreview {
                        target_event_id: target_id.clone(),
                        sender: found.map(|i| i.sender.clone()),
                        sender_display_name: found.and_then(|i| i.sender_display_name.clone()),
                        snippet: found.map(|i| i.payload.short_snippet()).unwrap_or_default(),
                    }
                });

                let formatted_html = {
                    let resolved = self.resolved_packs_for_room(&room_id);
                    let mention_names = self.mention_display_names_for_room(&room_id);
                    render_safe_matrix_html_with_mentions(
                        &body,
                        &resolved.emoticons,
                        &mention_names,
                    )
                };
                let inline_emotes = self
                    .resolved_packs_for_room(&room_id)
                    .emoticons
                    .into_iter()
                    .map(|(sc, r)| (sc, r.entry.mxc_uri))
                    .collect();

                let optimistic_item = TimelineEventItem {
                    event_id: client_txn_id.clone(),
                    room_id: room_id.clone(),
                    sender,
                    sender_display_name,
                    timestamp_ms: 0,
                    formatted_time: "--:--:--".to_owned(),
                    payload: TimelinePayload::Text {
                        body: body.clone(),
                        inline_emotes,
                    },
                    in_reply_to,
                    thread_root_id: thread_root_event_id.clone(),
                    thread_summary: None,
                    reactions: Vec::new(),
                    is_encrypted,
                    delivery: DeliveryState::Sending {
                        client_txn_id: client_txn_id.clone(),
                    },
                    is_edited: false,
                    latest_edit_ts_ms: None,
                };

                self.upsert_timeline_items(&room_id, vec![optimistic_item], false, None);
                self.room_drafts.remove(&room_id);
                if self.active_room_id == room_id {
                    self.active_reply_to_id = None;
                }
                if self.local_typing_room_id.as_deref() == Some(room_id.as_str()) {
                    self.local_typing_room_id = None;
                }
                if let Some(rs) = Self::read_state_mut_in(&mut self.room_read_states, &room_id) {
                    rs.unread_divider_after_event_id = None;
                }

                ReduceOutcome::with_effect(
                    true,
                    BackendEffect::SendMessage {
                        room_id,
                        client_txn_id,
                        body,
                        formatted_html,
                        reply_to_event_id,
                        thread_root_event_id,
                    },
                )
            }
            CoreCommand::RetryFailedMessage {
                room_id,
                message_id,
            } => {
                let Some(extracted) = self.timelines.get(&room_id).and_then(|tl| {
                    tl.items.iter().find_map(|item| {
                        if item.event_id == message_id
                            && matches!(item.delivery, DeliveryState::Failed { .. })
                        {
                            if let TimelinePayload::Text { body, .. } = &item.payload {
                                return Some((
                                    body.clone(),
                                    item.in_reply_to.as_ref().map(|r| r.target_event_id.clone()),
                                    item.thread_root_id.clone(),
                                    item.event_id.clone(),
                                ));
                            }
                        }
                        None
                    })
                }) else {
                    return ReduceOutcome::noop();
                };
                let (body, reply_to_event_id, thread_root_event_id, client_txn_id) = extracted;
                let formatted_html = {
                    let resolved = self.resolved_packs_for_room(&room_id);
                    let mention_names = self.mention_display_names_for_room(&room_id);
                    render_safe_matrix_html_with_mentions(
                        &body,
                        &resolved.emoticons,
                        &mention_names,
                    )
                };
                if let Some(tl) = Self::timeline_mut_in(&mut self.timelines, &room_id) {
                    if let Some(item) = tl.items.iter_mut().find(|item| {
                        item.event_id == message_id
                            && matches!(item.delivery, DeliveryState::Failed { .. })
                    }) {
                        item.delivery = DeliveryState::Sending {
                            client_txn_id: client_txn_id.clone(),
                        };
                    }
                }
                self.last_error = None;
                ReduceOutcome::with_effect(
                    true,
                    BackendEffect::SendMessage {
                        room_id,
                        client_txn_id,
                        body,
                        formatted_html,
                        reply_to_event_id,
                        thread_root_event_id,
                    },
                )
            }
            CoreCommand::DismissFailedMessage {
                room_id,
                message_id,
            } => {
                let Some(tl) = Self::timeline_mut_in(&mut self.timelines, &room_id) else {
                    return ReduceOutcome::noop();
                };
                let before = tl.items.len();
                tl.items.retain(|item| {
                    !(item.event_id == message_id
                        && matches!(item.delivery, DeliveryState::Failed { .. }))
                });
                if tl.items.len() == before {
                    return ReduceOutcome::noop();
                }
                Self::rebuild_room_relations(&mut tl.items);
                ReduceOutcome::changed()
            }
            CoreCommand::EditMessage {
                room_id,
                target_event_id,
                new_body,
            } => {
                if new_body.trim().is_empty() {
                    let msg = "Edited message body cannot be empty.".to_owned();
                    self.last_error = Some(msg.clone());
                    return ReduceOutcome {
                        state_changed: true,
                        effects: Vec::new(),
                        edge_events: vec![CoreEvent::ErrorOccurred {
                            scope: "edit".to_owned(),
                            message: msg,
                        }],
                    };
                }
                let own_user = self.auth.user_id().map(str::to_owned);
                let resolved = self.resolved_packs_for_room(&room_id);
                let mention_names = self.mention_display_names_for_room(&room_id);
                let formatted_html = render_safe_matrix_html_with_mentions(
                    &new_body,
                    &resolved.emoticons,
                    &mention_names,
                );
                let inline_emotes: BTreeMap<String, String> = resolved
                    .emoticons
                    .into_iter()
                    .map(|(sc, r)| (sc, r.entry.mxc_uri))
                    .collect();
                let mut state_changed = false;
                if let Some(tl) = Self::timeline_mut_in(&mut self.timelines, &room_id) {
                    if let Some(target) =
                        tl.items.iter_mut().find(|i| i.event_id == target_event_id)
                    {
                        if own_user.as_deref() != Some(target.sender.as_str()) {
                            let msg = "You can only edit your own messages.".to_owned();
                            self.last_error = Some(msg.clone());
                            return ReduceOutcome {
                                state_changed: true,
                                effects: Vec::new(),
                                edge_events: vec![CoreEvent::ErrorOccurred {
                                    scope: "edit".to_owned(),
                                    message: msg,
                                }],
                            };
                        }
                        if !matches!(target.payload, TimelinePayload::Text { .. }) {
                            let msg = "Only text messages can be edited inline.".to_owned();
                            self.last_error = Some(msg.clone());
                            return ReduceOutcome {
                                state_changed: true,
                                effects: Vec::new(),
                                edge_events: vec![CoreEvent::ErrorOccurred {
                                    scope: "edit".to_owned(),
                                    message: msg,
                                }],
                            };
                        }
                        target.payload = TimelinePayload::Text {
                            body: new_body.clone(),
                            inline_emotes,
                        };
                        target.is_edited = true;
                        Self::rebuild_room_relations(&mut tl.items);
                        state_changed = true;
                    }
                }
                ReduceOutcome::with_effect(
                    state_changed,
                    BackendEffect::EditMessage {
                        room_id,
                        target_event_id,
                        new_body,
                        formatted_html,
                    },
                )
            }
            CoreCommand::RedactMessage {
                room_id,
                target_event_id,
                reason,
            } => {
                let own_user = self.auth.user_id().map(str::to_owned);
                let can_redact_others = self.can_redact_others_in_room(&room_id);
                let mut state_changed = false;
                if let Some(tl) = Self::timeline_mut_in(&mut self.timelines, &room_id) {
                    if let Some(target) =
                        tl.items.iter_mut().find(|i| i.event_id == target_event_id)
                    {
                        if own_user.as_deref() != Some(target.sender.as_str()) && !can_redact_others
                        {
                            let msg = "You can only delete your own messages.".to_owned();
                            self.last_error = Some(msg.clone());
                            return ReduceOutcome {
                                state_changed: true,
                                effects: Vec::new(),
                                edge_events: vec![CoreEvent::ErrorOccurred {
                                    scope: "redact".to_owned(),
                                    message: msg,
                                }],
                            };
                        }
                        if !matches!(target.payload, TimelinePayload::Redacted) {
                            target.payload = TimelinePayload::Redacted;
                            target.reactions.clear();
                            Self::rebuild_room_relations(&mut tl.items);
                            state_changed = true;
                        }
                    }
                }
                ReduceOutcome::with_effect(
                    state_changed,
                    BackendEffect::RedactMessage {
                        room_id,
                        target_event_id,
                        reason,
                    },
                )
            }
            CoreCommand::ToggleReaction {
                room_id,
                target_event_id,
                key,
            } => ReduceOutcome::with_effect(
                false,
                BackendEffect::ToggleReaction {
                    room_id,
                    target_event_id,
                    key,
                },
            ),
            CoreCommand::SendAttachment {
                room_id,
                filename,
                mime_type,
                bytes,
                thread_root_event_id,
            } => {
                let mut effects = Vec::new();
                if self.local_typing_room_id.as_deref() == Some(room_id.as_str()) {
                    self.local_typing_room_id = None;
                    effects.push(BackendEffect::SetTyping {
                        room_id: room_id.clone(),
                        typing: false,
                    });
                }
                effects.push(BackendEffect::SendAttachment {
                    room_id,
                    filename,
                    mime_type,
                    bytes,
                    thread_root_event_id,
                });
                ReduceOutcome {
                    state_changed: false,
                    effects,
                    edge_events: Vec::new(),
                }
            }
            CoreCommand::SendVoiceNote {
                room_id,
                filename,
                mime_type,
                duration_ms,
                waveform,
                data,
                reply_to_event_id,
            } => {
                let trimmed_room_id = room_id.trim().to_owned();
                if trimmed_room_id.is_empty() {
                    return self
                        .reject_invalid_input("send_voice_note", "Room ID cannot be empty.");
                }
                if data.is_empty() || duration_ms == 0 {
                    return self.reject_invalid_input(
                        "send_voice_note",
                        "Voice note audio cannot be empty.",
                    );
                }
                let normalized_mime = {
                    let trimmed = mime_type.trim();
                    if trimmed.is_empty() {
                        "audio/wav".to_owned()
                    } else if trimmed.starts_with("audio/") {
                        trimmed.to_owned()
                    } else {
                        return self.reject_invalid_input(
                            "send_voice_note",
                            format!("Invalid voice note MIME type `{trimmed}`."),
                        );
                    }
                };
                let normalized_filename = {
                    let trimmed = filename.trim();
                    if trimmed.is_empty() {
                        "voice-note.wav".to_owned()
                    } else {
                        trimmed.to_owned()
                    }
                };
                let clamped_waveform: Vec<u16> =
                    waveform.into_iter().map(|v| v.min(1024)).collect();
                let clean_reply = reply_to_event_id
                    .map(|id| id.trim().to_owned())
                    .filter(|id| !id.is_empty());

                self.room_drafts.remove(&trimmed_room_id);
                if self.active_room_id == trimmed_room_id {
                    self.active_reply_to_id = None;
                }
                if self.local_typing_room_id.as_deref() == Some(trimmed_room_id.as_str()) {
                    self.local_typing_room_id = None;
                }
                self.last_error = None;

                ReduceOutcome::with_effect(
                    true,
                    BackendEffect::SendVoiceNote {
                        room_id: trimmed_room_id,
                        filename: normalized_filename,
                        mime_type: normalized_mime,
                        duration_ms,
                        waveform: clamped_waveform,
                        data,
                        reply_to_event_id: clean_reply,
                    },
                )
            }
            CoreCommand::SetRoomDraft {
                room_id,
                body,
                reply_to_event_id,
            } => {
                let trimmed_room_id = room_id.trim().to_owned();
                if trimmed_room_id.is_empty() {
                    return ReduceOutcome::noop();
                }
                let sanitized = RoomDraft {
                    body,
                    reply_to_event_id,
                }
                .sanitized();
                let changed = match sanitized {
                    Some(draft) => {
                        if self.room_drafts.get(&trimmed_room_id) == Some(&draft) {
                            false
                        } else {
                            if !self.room_drafts.contains_key(&trimmed_room_id)
                                && self.room_drafts.len() >= MAX_ROOM_DRAFTS
                            {
                                if let Some(first_key) = self.room_drafts.keys().next().cloned() {
                                    self.room_drafts.remove(&first_key);
                                }
                            }
                            self.room_drafts.insert(trimmed_room_id, draft);
                            true
                        }
                    }
                    None => self.room_drafts.remove(&trimmed_room_id).is_some(),
                };
                if changed {
                    ReduceOutcome::changed()
                } else {
                    ReduceOutcome::noop()
                }
            }
            CoreCommand::HydrateRoomDrafts { drafts } => {
                let sanitized = sanitize_room_drafts(drafts);
                if self.room_drafts == sanitized {
                    return ReduceOutcome::noop();
                }
                self.room_drafts = sanitized;
                ReduceOutcome::changed()
            }
            CoreCommand::DownloadAttachment { room_id, event_id } => ReduceOutcome::with_effect(
                false,
                BackendEffect::DownloadAttachment { room_id, event_id },
            ),
            CoreCommand::FetchPrivateImagePreview { room_id, event_id } => {
                ReduceOutcome::with_effect(
                    false,
                    BackendEffect::FetchPrivateImagePreview { room_id, event_id },
                )
            }
            CoreCommand::FetchLightboxImage { request_id, source } => ReduceOutcome::with_effect(
                false,
                BackendEffect::FetchLightboxImage { request_id, source },
            ),
            CoreCommand::SetTyping { room_id, typing } => {
                let trimmed = room_id.trim().to_owned();
                if trimmed.is_empty() {
                    return ReduceOutcome::noop();
                }
                if typing {
                    self.local_typing_room_id = Some(trimmed.clone());
                } else if self.local_typing_room_id.as_deref() == Some(trimmed.as_str()) {
                    self.local_typing_room_id = None;
                }
                ReduceOutcome::with_effect(
                    false,
                    BackendEffect::SetTyping {
                        room_id: trimmed,
                        typing,
                    },
                )
            }
            CoreCommand::MarkRoomAsRead { room_id, event_id } => {
                let trimmed = room_id.trim().to_owned();
                if trimmed.is_empty() {
                    return ReduceOutcome::noop();
                }
                let effective_event_id = event_id
                    .and_then(|e| {
                        let t = e.trim();
                        crate::pagination::is_server_context_event_id(t).then(|| t.to_owned())
                    })
                    .or_else(|| {
                        self.timelines.get(&trimmed).and_then(|tl| {
                            tl.items
                                .iter()
                                .rev()
                                .find(|i| {
                                    matches!(i.delivery, DeliveryState::Sent)
                                        && !matches!(
                                            i.payload,
                                            TimelinePayload::SystemPinNotice { .. }
                                                | TimelinePayload::SystemCallNotice { .. }
                                        )
                                        && crate::pagination::is_server_context_event_id(
                                            &i.event_id,
                                        )
                                })
                                .map(|i| i.event_id.clone())
                        })
                    });

                let entry =
                    Self::read_state_or_default_mut_in(&mut self.room_read_states, &trimmed);
                entry.unread_divider_after_event_id = None;
                if let Some(ref eid) = effective_event_id {
                    entry.last_read_event_id = Some(eid.clone());
                }
                if let Some(room) = Arc::make_mut(&mut self.rooms)
                    .iter_mut()
                    .find(|r| r.id == trimmed)
                {
                    room.unread_count = 0;
                }
                ReduceOutcome::with_effect(
                    true,
                    BackendEffect::MarkRoomAsRead {
                        room_id: trimmed,
                        event_id: effective_event_id,
                    },
                )
            }
            CoreCommand::SearchRoomMessages { room_id, query } => {
                let trimmed_room_id = room_id.trim().to_owned();
                let trimmed_query = query.trim().to_owned();
                if trimmed_room_id.is_empty() || trimmed_query.is_empty() {
                    let changed = self.room_search.take().is_some();
                    return if changed {
                        ReduceOutcome::changed()
                    } else {
                        ReduceOutcome::noop()
                    };
                }
                let local_results = self
                    .timelines
                    .get(&trimmed_room_id)
                    .map(|tl| {
                        search_timeline_messages(&trimmed_room_id, &tl.items, &trimmed_query, 100)
                    })
                    .unwrap_or_default();
                self.room_search = Some(RoomSearchState {
                    room_id: trimmed_room_id.clone(),
                    query: trimmed_query.clone(),
                    results: local_results,
                    is_loading: true,
                    server_search_used: false,
                });
                ReduceOutcome::with_effect(
                    true,
                    BackendEffect::SearchRoomMessages {
                        room_id: trimmed_room_id,
                        query: trimmed_query,
                    },
                )
            }
            CoreCommand::ClearRoomSearch => {
                if self.room_search.take().is_some() {
                    ReduceOutcome::changed()
                } else {
                    ReduceOutcome::noop()
                }
            }
            CoreCommand::FetchPinnedMessages { room_id } => {
                let trimmed = room_id.trim().to_owned();
                if trimmed.is_empty() {
                    return ReduceOutcome::noop();
                }
                self.loading_pinned_room_id = Some(trimmed.clone());
                ReduceOutcome::with_effect(
                    true,
                    BackendEffect::FetchPinnedMessages { room_id: trimmed },
                )
            }
            CoreCommand::PinMessage { room_id, event_id } => {
                let trimmed_room_id = room_id.trim().to_owned();
                if trimmed_room_id.is_empty() {
                    return self.reject_invalid_input("pin_message", "Room ID cannot be empty.");
                }
                let trimmed_event_id = event_id.trim().to_owned();
                if trimmed_event_id.is_empty() || !trimmed_event_id.starts_with('$') {
                    return self.reject_invalid_input(
                        "pin_message",
                        "Only delivered Matrix events (`$...`) can be pinned.",
                    );
                }
                self.last_error = None;
                self.room_pin_errors.remove(&trimmed_room_id);
                self.pending_pin_ops
                    .insert((trimmed_room_id.clone(), trimmed_event_id.clone()), true);
                self.set_pending_action_status("Pinning message...");
                ReduceOutcome::with_effect(
                    true,
                    BackendEffect::PinMessage {
                        room_id: trimmed_room_id,
                        event_id: trimmed_event_id,
                    },
                )
            }
            CoreCommand::UnpinMessage { room_id, event_id } => {
                let trimmed_room_id = room_id.trim().to_owned();
                if trimmed_room_id.is_empty() {
                    return self.reject_invalid_input("unpin_message", "Room ID cannot be empty.");
                }
                let trimmed_event_id = event_id.trim().to_owned();
                if trimmed_event_id.is_empty() || !trimmed_event_id.starts_with('$') {
                    return self.reject_invalid_input(
                        "unpin_message",
                        "Only delivered Matrix events (`$...`) can be unpinned.",
                    );
                }
                self.last_error = None;
                self.room_pin_errors.remove(&trimmed_room_id);
                self.pending_pin_ops
                    .insert((trimmed_room_id.clone(), trimmed_event_id.clone()), false);
                self.set_pending_action_status("Unpinning message...");
                ReduceOutcome::with_effect(
                    true,
                    BackendEffect::UnpinMessage {
                        room_id: trimmed_room_id,
                        event_id: trimmed_event_id,
                    },
                )
            }
            CoreCommand::ForwardMessage {
                source_room_id,
                event_id,
                target_room_id,
            } => {
                let src = source_room_id.trim().to_owned();
                let ev = event_id.trim().to_owned();
                let dst = target_room_id.trim().to_owned();
                if let Err(err) = self.validate_forward_request(&src, &ev, &dst) {
                    self.forward_state.busy = false;
                    self.forward_state.source_room_id = Some(src);
                    self.forward_state.event_id = Some(ev);
                    self.forward_state.target_room_id = Some(dst);
                    self.forward_state.last_succeeded_target_room_id = None;
                    self.forward_state.last_error = Some(err);
                    return ReduceOutcome::changed();
                }
                self.forward_state = ForwardMessageState {
                    busy: true,
                    source_room_id: Some(src.clone()),
                    event_id: Some(ev.clone()),
                    target_room_id: Some(dst.clone()),
                    last_succeeded_target_room_id: None,
                    last_error: None,
                };
                self.last_error = None;
                ReduceOutcome::with_effect(
                    true,
                    BackendEffect::ForwardMessage {
                        source_room_id: src,
                        event_id: ev,
                        target_room_id: dst,
                    },
                )
            }
            CoreCommand::ClearForwardState => {
                if self.forward_state == ForwardMessageState::default() {
                    ReduceOutcome::noop()
                } else {
                    self.forward_state = ForwardMessageState::default();
                    ReduceOutcome::changed()
                }
            }
            CoreCommand::FetchPublicRooms {
                server,
                search_term,
                since,
            } => {
                let normalized_server = match normalize_public_rooms_server(server.as_deref()) {
                    Ok(s) => s,
                    Err(err) => {
                        self.public_rooms.loading = false;
                        self.public_rooms.loading_more = false;
                        self.public_rooms.last_error = Some(err);
                        return ReduceOutcome::changed();
                    }
                };
                let normalized_query = search_term
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToOwned::to_owned);
                let normalized_since = since
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToOwned::to_owned);
                let is_more = normalized_since.is_some();
                self.public_rooms.server = normalized_server.clone();
                self.public_rooms.search_term = normalized_query.clone().unwrap_or_default();
                self.public_rooms.last_error = None;
                if is_more {
                    self.public_rooms.loading_more = true;
                } else {
                    self.public_rooms.loading = true;
                    self.public_rooms.loading_more = false;
                }
                ReduceOutcome::with_effect(
                    true,
                    BackendEffect::FetchPublicRooms {
                        server: normalized_server,
                        search_term: normalized_query,
                        since: normalized_since,
                    },
                )
            }
            CoreCommand::ClearPublicRooms => {
                if self.public_rooms == PublicRoomDirectoryState::default() {
                    ReduceOutcome::noop()
                } else {
                    self.public_rooms = PublicRoomDirectoryState::default();
                    ReduceOutcome::changed()
                }
            }
            CoreCommand::RetryMessageDecryption { room_id, event_id } => {
                let trimmed_room_id = room_id.trim().to_owned();
                if trimmed_room_id.is_empty() {
                    return self
                        .reject_invalid_input("retry_decryption", "Room ID cannot be empty.");
                }
                let trimmed_event_id = event_id.trim().to_owned();
                if trimmed_event_id.is_empty() || !trimmed_event_id.starts_with('$') {
                    return self.reject_invalid_input(
                        "retry_decryption",
                        "Only delivered Matrix events (`$...`) can retry decryption.",
                    );
                }
                self.last_error = None;
                self.set_pending_action_status("Retrying decryption...");
                ReduceOutcome::with_effect(
                    true,
                    BackendEffect::RetryMessageDecryption {
                        room_id: trimmed_room_id,
                        event_id: trimmed_event_id,
                    },
                )
            }
            CoreCommand::FetchRoomNotificationMode { room_id } => {
                let trimmed = room_id.trim().to_owned();
                if trimmed.is_empty() {
                    return ReduceOutcome::noop();
                }
                ReduceOutcome::with_effect(
                    false,
                    BackendEffect::FetchRoomNotificationMode { room_id: trimmed },
                )
            }
            CoreCommand::SetRoomNotificationMode { room_id, mode } => {
                let trimmed = room_id.trim().to_owned();
                if trimmed.is_empty() {
                    return ReduceOutcome::noop();
                }
                self.room_notification_modes.insert(trimmed.clone(), mode);
                self.last_error = None;
                self.set_pending_action_status("Updating room notifications...");
                ReduceOutcome::with_effect(
                    true,
                    BackendEffect::SetRoomNotificationMode {
                        room_id: trimmed,
                        mode,
                    },
                )
            }
            CoreCommand::FetchAccountProfile => {
                ReduceOutcome::with_effect(false, BackendEffect::FetchAccountProfile)
            }
            CoreCommand::UpdateOwnDisplayName { display_name } => {
                let trimmed = display_name.trim().to_owned();
                if trimmed.is_empty() {
                    return self.reject_invalid_input(
                        "update_own_display_name",
                        "Display name cannot be empty.",
                    );
                }
                self.last_error = None;
                self.set_pending_action_status("Updating display name...");
                ReduceOutcome::with_effect(
                    true,
                    BackendEffect::UpdateOwnDisplayName {
                        display_name: trimmed,
                    },
                )
            }
            CoreCommand::UpdateOwnAvatar { file_path } => {
                let trimmed = file_path.trim().to_owned();
                if trimmed.is_empty() {
                    return self.reject_invalid_input(
                        "update_own_avatar",
                        "Avatar file path cannot be empty.",
                    );
                }
                self.last_error = None;
                self.account_avatar_last_error = None;
                self.set_pending_action_status("Updating avatar...");
                ReduceOutcome::with_effect(
                    true,
                    BackendEffect::UpdateOwnAvatar { file_path: trimmed },
                )
            }
            CoreCommand::UpdateOwnAvatarBytes { data, mime_type } => {
                let sniffed_mime = match validate_space_avatar_bytes(&data) {
                    Ok(mime) => mime,
                    Err(err) => {
                        self.account_avatar_last_error = Some(err.clone());
                        return self.reject_invalid_input("update_own_avatar", err);
                    }
                };
                let trimmed_mime = mime_type.trim().to_ascii_lowercase();
                if !trimmed_mime.is_empty()
                    && !matches!(
                        trimmed_mime.as_str(),
                        "image/png" | "image/jpeg" | "image/jpg" | "image/webp" | "image/gif"
                    )
                {
                    let err = "Account avatar must be a PNG, JPEG, WebP, or GIF image.".to_owned();
                    self.account_avatar_last_error = Some(err.clone());
                    return self.reject_invalid_input("update_own_avatar", err);
                }
                self.last_error = None;
                self.account_avatar_last_error = None;
                self.set_pending_action_status("Updating avatar...");
                ReduceOutcome::with_effect(
                    true,
                    BackendEffect::UpdateOwnAvatarBytes {
                        data,
                        mime_type: sniffed_mime.to_owned(),
                    },
                )
            }
            CoreCommand::FetchAccountDevices => {
                self.loading_account_devices = true;
                ReduceOutcome::with_effect(true, BackendEffect::FetchAccountDevices)
            }
            CoreCommand::DeleteAccountDevice {
                device_id,
                password,
            } => {
                let trimmed = device_id.trim().to_owned();
                if trimmed.is_empty() {
                    return self.reject_invalid_input(
                        "delete_account_device",
                        "Device ID cannot be empty.",
                    );
                }
                let is_current = self.auth.session().is_some_and(|s| s.device_id == trimmed)
                    || self
                        .account_devices
                        .iter()
                        .any(|d| d.is_current && d.device_id == trimmed);
                if is_current {
                    return self.reject_invalid_input(
                        "delete_account_device",
                        "Use Sign Out to end your current session.",
                    );
                }
                self.last_error = None;
                self.set_pending_action_status("Revoking device...");
                ReduceOutcome::with_effect(
                    true,
                    BackendEffect::DeleteAccountDevice {
                        device_id: trimmed,
                        password,
                    },
                )
            }
            CoreCommand::FetchIgnoredUsers => {
                ReduceOutcome::with_effect(false, BackendEffect::FetchIgnoredUsers)
            }
            CoreCommand::IgnoreUser { user_id } => {
                let normalized = match validate_matrix_user_id(&user_id) {
                    Ok(valid) => valid,
                    Err(err) => return self.reject_invalid_input("ignore_user", err),
                };
                if self.auth.user_id() == Some(normalized.as_str()) {
                    return self.reject_invalid_input("ignore_user", "You cannot ignore yourself.");
                }
                self.last_error = None;
                self.set_pending_action_status("Ignoring user...");
                ReduceOutcome::with_effect(
                    true,
                    BackendEffect::IgnoreUser {
                        user_id: normalized,
                    },
                )
            }
            CoreCommand::UnignoreUser { user_id } => {
                let normalized = match validate_matrix_user_id(&user_id) {
                    Ok(valid) => valid,
                    Err(err) => return self.reject_invalid_input("unignore_user", err),
                };
                self.last_error = None;
                self.set_pending_action_status("Unignoring user...");
                ReduceOutcome::with_effect(
                    true,
                    BackendEffect::UnignoreUser {
                        user_id: normalized,
                    },
                )
            }
            CoreCommand::FetchPublicMedia { mxc_uri } => {
                ReduceOutcome::with_effect(false, BackendEffect::FetchPublicMedia { mxc_uri })
            }
            CoreCommand::SendSticker {
                room_id,
                client_txn_id,
                shortcode: _,
                body,
                mxc_uri,
                mime_type,
                width,
                height,
                thread_root_event_id,
            } => {
                let sender = self.auth.user_id().unwrap_or("@local:pending").to_owned();
                let sender_display_name = self.known_display_name_for_sender(&room_id, &sender);
                let is_encrypted = self
                    .rooms
                    .iter()
                    .find(|r| r.id == room_id)
                    .is_some_and(|r| r.is_encrypted);

                let optimistic_item = TimelineEventItem {
                    event_id: client_txn_id.clone(),
                    room_id: room_id.clone(),
                    sender,
                    sender_display_name,
                    timestamp_ms: 0,
                    formatted_time: "--:--:--".to_owned(),
                    payload: TimelinePayload::Sticker(StickerMeta {
                        body: body.clone(),
                        mxc_uri: mxc_uri.clone(),
                        mime_type: mime_type.clone(),
                        width,
                        height,
                    }),
                    in_reply_to: None,
                    thread_root_id: thread_root_event_id.clone(),
                    thread_summary: None,
                    reactions: Vec::new(),
                    is_encrypted,
                    delivery: DeliveryState::Sending {
                        client_txn_id: client_txn_id.clone(),
                    },
                    is_edited: false,
                    latest_edit_ts_ms: None,
                };

                self.upsert_timeline_items(&room_id, vec![optimistic_item], false, None);
                let mut effects = Vec::new();
                if self.local_typing_room_id.as_deref() == Some(room_id.as_str()) {
                    self.local_typing_room_id = None;
                    effects.push(BackendEffect::SetTyping {
                        room_id: room_id.clone(),
                        typing: false,
                    });
                }
                effects.push(BackendEffect::SendSticker {
                    room_id,
                    client_txn_id,
                    body,
                    mxc_uri,
                    mime_type,
                    width,
                    height,
                    thread_root_event_id,
                });
                ReduceOutcome {
                    state_changed: true,
                    effects,
                    edge_events: Vec::new(),
                }
            }
            CoreCommand::CreateImagePack {
                target_id,
                state_key,
                display_name,
                usage,
            } => {
                let existing = self
                    .room_image_packs
                    .get(&target_id)
                    .and_then(|m| m.get(&state_key))
                    .cloned();
                let mut pack = existing.unwrap_or_else(|| ImagePack {
                    state_key: state_key.clone(),
                    display_name: None,
                    avatar_url: None,
                    attribution: None,
                    default_usage: usage,
                    images: BTreeMap::new(),
                });
                if let Some(name) = display_name {
                    let trimmed = name.trim();
                    if !trimmed.is_empty() {
                        pack.display_name = Some(trimmed.to_owned());
                    }
                }
                pack.default_usage = usage;
                if pack.images.is_empty() {
                    // Matrix v1.19 `m.room.image_pack` requires at least one image or we keep it locally staged until first upload.
                    Arc::make_mut(&mut self.room_image_packs)
                        .entry(target_id)
                        .or_default()
                        .insert(state_key, pack);
                    return ReduceOutcome::changed();
                }
                ReduceOutcome::with_effect(
                    false,
                    BackendEffect::PutRoomImagePack {
                        target_id,
                        state_key,
                        pack: Some(pack),
                    },
                )
            }
            CoreCommand::DeleteImagePack {
                target_id,
                state_key,
            } => {
                let had_entries = self
                    .room_image_packs
                    .get(&target_id)
                    .and_then(|m| m.get(&state_key))
                    .is_some_and(|p| !p.images.is_empty());
                if let Some(map) = Arc::make_mut(&mut self.room_image_packs).get_mut(&target_id) {
                    map.remove(&state_key);
                }
                if had_entries {
                    ReduceOutcome::with_effect(
                        true,
                        BackendEffect::PutRoomImagePack {
                            target_id,
                            state_key,
                            pack: None,
                        },
                    )
                } else {
                    ReduceOutcome::changed()
                }
            }
            CoreCommand::UploadPackEntry {
                target_id,
                state_key,
                pack_display_name,
                shortcode,
                mime_type,
                bytes,
                width,
                height,
                usage,
            } => {
                if let Err(reason) = validate_shortcode(&shortcode) {
                    self.last_error = Some(reason.clone());
                    return ReduceOutcome {
                        state_changed: true,
                        effects: Vec::new(),
                        edge_events: vec![CoreEvent::ErrorOccurred {
                            scope: "image_pack".to_owned(),
                            message: reason,
                        }],
                    };
                }
                if usage.is_empty() {
                    let reason = "Select at least one usage: Emoticon or Sticker.".to_owned();
                    self.last_error = Some(reason.clone());
                    return ReduceOutcome {
                        state_changed: true,
                        effects: Vec::new(),
                        edge_events: vec![CoreEvent::ErrorOccurred {
                            scope: "image_pack".to_owned(),
                            message: reason,
                        }],
                    };
                }
                let mut base_pack = self
                    .room_image_packs
                    .get(&target_id)
                    .and_then(|m| m.get(&state_key))
                    .cloned()
                    .unwrap_or_else(|| ImagePack {
                        state_key: state_key.clone(),
                        display_name: pack_display_name,
                        avatar_url: None,
                        attribution: None,
                        default_usage: ImagePackUsage::BOTH,
                        images: BTreeMap::new(),
                    });
                if base_pack.display_name.is_none() {
                    base_pack.display_name = self
                        .rooms
                        .iter()
                        .find(|r| r.id == target_id)
                        .map(|r| r.name.clone())
                        .or_else(|| {
                            self.spaces
                                .iter()
                                .find(|s| s.id == target_id)
                                .map(|s| s.name.clone())
                        });
                }
                ReduceOutcome::with_effect(
                    false,
                    BackendEffect::UploadAndPutPackEntry {
                        target_id,
                        state_key,
                        base_pack,
                        shortcode,
                        mime_type,
                        bytes,
                        width,
                        height,
                        usage,
                    },
                )
            }
            CoreCommand::UpdatePackEntry {
                target_id,
                state_key,
                old_shortcode,
                new_shortcode,
                body,
                usage,
            } => {
                if let Err(reason) = validate_shortcode(&new_shortcode) {
                    self.last_error = Some(reason.clone());
                    return ReduceOutcome {
                        state_changed: true,
                        effects: Vec::new(),
                        edge_events: vec![CoreEvent::ErrorOccurred {
                            scope: "image_pack".to_owned(),
                            message: reason,
                        }],
                    };
                }
                if usage.is_empty() {
                    let reason = "Select at least one usage: Emoticon or Sticker.".to_owned();
                    self.last_error = Some(reason.clone());
                    return ReduceOutcome {
                        state_changed: true,
                        effects: Vec::new(),
                        edge_events: vec![CoreEvent::ErrorOccurred {
                            scope: "image_pack".to_owned(),
                            message: reason,
                        }],
                    };
                }
                let Some(mut pack) = self
                    .room_image_packs
                    .get(&target_id)
                    .and_then(|m| m.get(&state_key))
                    .cloned()
                else {
                    return ReduceOutcome::noop();
                };
                let Some(mut entry) = pack.images.remove(&old_shortcode) else {
                    return ReduceOutcome::noop();
                };
                entry.shortcode = new_shortcode.clone();
                entry.body = body.filter(|b| !b.trim().is_empty());
                entry.usage = usage;
                pack.images.insert(new_shortcode, entry);
                ReduceOutcome::with_effect(
                    false,
                    BackendEffect::PutRoomImagePack {
                        target_id,
                        state_key,
                        pack: Some(pack),
                    },
                )
            }
            CoreCommand::RemovePackEntry {
                target_id,
                state_key,
                shortcode,
            } => {
                let Some(mut pack) = self
                    .room_image_packs
                    .get(&target_id)
                    .and_then(|m| m.get(&state_key))
                    .cloned()
                else {
                    return ReduceOutcome::noop();
                };
                if pack.images.remove(&shortcode).is_none() {
                    return ReduceOutcome::noop();
                }
                let updated = if pack.images.is_empty() {
                    None
                } else {
                    Some(pack)
                };
                ReduceOutcome::with_effect(
                    false,
                    BackendEffect::PutRoomImagePack {
                        target_id,
                        state_key,
                        pack: updated,
                    },
                )
            }
            CoreCommand::UploadSoundboardClip {
                target_id,
                state_key,
                pack_display_name,
                shortcode,
                body,
                mime_type,
                duration_ms,
                bytes,
            } => {
                if target_id.trim().is_empty() {
                    let reason = "Select a valid room or Space before uploading a soundboard clip."
                        .to_owned();
                    self.last_error = Some(reason.clone());
                    return ReduceOutcome {
                        state_changed: true,
                        effects: Vec::new(),
                        edge_events: vec![CoreEvent::ErrorOccurred {
                            scope: "soundboard".to_owned(),
                            message: reason,
                        }],
                    };
                }
                if let Err(reason) = validate_shortcode(&shortcode) {
                    self.last_error = Some(reason.clone());
                    return ReduceOutcome {
                        state_changed: true,
                        effects: Vec::new(),
                        edge_events: vec![CoreEvent::ErrorOccurred {
                            scope: "soundboard".to_owned(),
                            message: reason,
                        }],
                    };
                }
                if let Err(reason) = validate_soundboard_audio_mime(&mime_type) {
                    self.last_error = Some(reason.clone());
                    return ReduceOutcome {
                        state_changed: true,
                        effects: Vec::new(),
                        edge_events: vec![CoreEvent::ErrorOccurred {
                            scope: "soundboard".to_owned(),
                            message: reason,
                        }],
                    };
                }
                if bytes.is_empty() || bytes.len() > MAX_SOUNDBOARD_UPLOAD_BYTES {
                    let reason = format!(
                        "Soundboard audio must be non-empty and <= {} MiB.",
                        MAX_SOUNDBOARD_UPLOAD_BYTES / (1024 * 1024)
                    );
                    self.last_error = Some(reason.clone());
                    return ReduceOutcome {
                        state_changed: true,
                        effects: Vec::new(),
                        edge_events: vec![CoreEvent::ErrorOccurred {
                            scope: "soundboard".to_owned(),
                            message: reason,
                        }],
                    };
                }

                let mut base_pack = self
                    .room_soundboards
                    .get(&target_id)
                    .and_then(|m| m.get(&state_key))
                    .cloned()
                    .unwrap_or_else(|| SoundboardPack {
                        state_key: state_key.clone(),
                        display_name: pack_display_name,
                        attribution: None,
                        sounds: BTreeMap::new(),
                    });
                if base_pack.display_name.is_none() {
                    base_pack.display_name = self
                        .rooms
                        .iter()
                        .find(|r| r.id == target_id)
                        .map(|r| r.name.clone())
                        .or_else(|| {
                            self.spaces
                                .iter()
                                .find(|s| s.id == target_id)
                                .map(|s| s.name.clone())
                        });
                }

                ReduceOutcome::with_effect(
                    false,
                    BackendEffect::UploadAndPutSoundboardClip {
                        target_id,
                        state_key,
                        base_pack,
                        shortcode,
                        body,
                        mime_type,
                        duration_ms,
                        bytes,
                    },
                )
            }
            CoreCommand::RemoveSoundboardClip {
                target_id,
                state_key,
                shortcode,
            } => {
                let Some(mut pack) = self
                    .room_soundboards
                    .get(&target_id)
                    .and_then(|m| m.get(&state_key))
                    .cloned()
                else {
                    return ReduceOutcome::noop();
                };
                if pack.sounds.remove(&shortcode).is_none() {
                    return ReduceOutcome::noop();
                }
                let updated = if pack.sounds.is_empty() {
                    None
                } else {
                    Some(pack)
                };
                ReduceOutcome::with_effect(
                    false,
                    BackendEffect::PutRoomSoundboard {
                        target_id,
                        state_key,
                        pack: updated,
                    },
                )
            }
            CoreCommand::RecoverEncryption {
                recovery_key,
                fix_backup,
            } => {
                self.recovery_busy = true;
                self.recovery_status.busy = true;
                self.recovery_status.last_error = None;
                self.recovery_status.generated_recovery_key = None;
                self.last_error = None;
                ReduceOutcome::with_effect(
                    true,
                    BackendEffect::RecoverEncryption {
                        recovery_key,
                        fix_backup,
                    },
                )
            }
            CoreCommand::EnableRecovery { passphrase } => {
                self.recovery_busy = true;
                self.recovery_status.busy = true;
                self.recovery_status.last_error = None;
                self.recovery_status.generated_recovery_key = None;
                self.last_error = None;
                ReduceOutcome::with_effect(true, BackendEffect::EnableRecovery { passphrase })
            }
            CoreCommand::FetchEncryptionRecoveryState => {
                self.recovery_busy = true;
                self.recovery_status.busy = true;
                self.recovery_status.last_error = None;
                self.last_error = None;
                ReduceOutcome::with_effect(true, BackendEffect::FetchEncryptionRecoveryState)
            }
            CoreCommand::RecoverWithKey { recovery_key } => {
                if recovery_key.as_str().trim().is_empty() {
                    self.recovery_busy = false;
                    self.recovery_status.busy = false;
                    let message = "Recovery key or passphrase is required.".to_owned();
                    self.recovery_status.last_error = Some(message.clone());
                    return ReduceOutcome {
                        state_changed: true,
                        effects: Vec::new(),
                        edge_events: vec![CoreEvent::ErrorOccurred {
                            scope: "recovery".to_owned(),
                            message,
                        }],
                    };
                }
                self.recovery_busy = true;
                self.recovery_status.busy = true;
                self.recovery_status.last_error = None;
                self.recovery_status.generated_recovery_key = None;
                self.last_error = None;
                ReduceOutcome::with_effect(true, BackendEffect::RecoverWithKey { recovery_key })
            }
            CoreCommand::ResetRecoveryKey => {
                self.recovery_busy = true;
                self.recovery_status.busy = true;
                self.recovery_status.last_error = None;
                self.recovery_status.generated_recovery_key = None;
                self.last_error = None;
                ReduceOutcome::with_effect(true, BackendEffect::ResetRecoveryKey)
            }
            CoreCommand::ExportRoomKeys { path, passphrase } => {
                if let Err(err) = validate_room_key_export_request(&path, &passphrase) {
                    self.room_key_backup.busy = false;
                    self.room_key_backup.last_result = None;
                    self.room_key_backup.last_error = Some(err);
                    return ReduceOutcome::changed();
                }
                self.room_key_backup.busy = true;
                self.room_key_backup.last_result = None;
                self.room_key_backup.last_error = None;
                self.last_error = None;
                ReduceOutcome::with_effect(true, BackendEffect::ExportRoomKeys { path, passphrase })
            }
            CoreCommand::ImportRoomKeys { path, passphrase } => {
                if let Err(err) = validate_room_key_import_request(&path, &passphrase) {
                    self.room_key_backup.busy = false;
                    self.room_key_backup.last_result = None;
                    self.room_key_backup.last_error = Some(err);
                    return ReduceOutcome::changed();
                }
                self.room_key_backup.busy = true;
                self.room_key_backup.last_result = None;
                self.room_key_backup.last_error = None;
                self.last_error = None;
                ReduceOutcome::with_effect(true, BackendEffect::ImportRoomKeys { path, passphrase })
            }
            CoreCommand::ClearRoomKeyBackupStatus => {
                if self.room_key_backup == RoomKeyBackupState::default() {
                    ReduceOutcome::noop()
                } else {
                    self.room_key_backup = RoomKeyBackupState::default();
                    ReduceOutcome::changed()
                }
            }
            CoreCommand::DismissRecoveryBanner => {
                if self.recovery_banner_dismissed {
                    ReduceOutcome::noop()
                } else {
                    self.recovery_banner_dismissed = true;
                    ReduceOutcome::changed()
                }
            }
            CoreCommand::BootstrapCrossSigning { password } => {
                ReduceOutcome::with_effect(false, BackendEffect::BootstrapCrossSigning { password })
            }
            CoreCommand::StartUserVerification { user_id } => {
                ReduceOutcome::with_effect(false, BackendEffect::StartUserVerification { user_id })
            }
            CoreCommand::StartDeviceVerification { user_id, device_id } => {
                ReduceOutcome::with_effect(
                    false,
                    BackendEffect::StartDeviceVerification { user_id, device_id },
                )
            }
            CoreCommand::RequestDeviceVerification { user_id, device_id } => {
                let normalized = match validate_matrix_user_id(&user_id) {
                    Ok(valid) => valid,
                    Err(err) => {
                        return self.reject_invalid_input("request_device_verification", err);
                    }
                };
                let trimmed_device_id = device_id.trim().to_owned();
                self.last_error = None;
                ReduceOutcome::with_effect(
                    false,
                    BackendEffect::RequestDeviceVerification {
                        user_id: normalized,
                        device_id: trimmed_device_id,
                    },
                )
            }
            CoreCommand::AcceptVerification { flow_id } => {
                ReduceOutcome::with_effect(false, BackendEffect::AcceptVerification { flow_id })
            }
            CoreCommand::ConfirmSas { flow_id } | CoreCommand::ConfirmSasMatch { flow_id } => {
                let trimmed_flow = flow_id.trim().to_owned();
                if trimmed_flow.is_empty() {
                    return self
                        .reject_invalid_input("confirm_sas", "Verification flow ID is required.");
                }
                let mut changed = false;
                if let Some(ref mut ver) = self.verification {
                    if ver.flow_id == trimmed_flow {
                        ver.stage = VerificationStage::ConfirmedWaitingPeer;
                        changed = true;
                    }
                }
                if let Some(ref mut active) = self.active_verification {
                    if active.flow_id == trimmed_flow {
                        active.phase = VerificationPhase::Confirmed;
                        changed = true;
                    }
                }
                ReduceOutcome::with_effect(
                    changed,
                    BackendEffect::ConfirmSas {
                        flow_id: trimmed_flow,
                    },
                )
            }
            CoreCommand::MismatchSas { flow_id } => {
                ReduceOutcome::with_effect(false, BackendEffect::MismatchSas { flow_id })
            }
            CoreCommand::CancelVerification { flow_id } => {
                ReduceOutcome::with_effect(false, BackendEffect::CancelVerification { flow_id })
            }
            CoreCommand::ClearActiveVerification => {
                let is_terminal = self.active_verification.as_ref().is_some_and(|v| {
                    matches!(
                        v.phase,
                        VerificationPhase::Done | VerificationPhase::Cancelled { .. }
                    )
                }) || self.verification.as_ref().is_some_and(|v| {
                    matches!(
                        v.stage,
                        VerificationStage::Done | VerificationStage::Cancelled { .. }
                    )
                });
                if is_terminal {
                    self.active_verification = None;
                    self.verification = None;
                    ReduceOutcome::changed()
                } else {
                    ReduceOutcome::noop()
                }
            }
            CoreCommand::ClearGeneratedRecoveryKey => {
                if self.recovery_status.generated_recovery_key.take().is_some() {
                    ReduceOutcome::changed()
                } else {
                    ReduceOutcome::noop()
                }
            }
            CoreCommand::SendCallNotification {
                room_id,
                notification_type,
            } => {
                let trimmed = room_id.trim().to_owned();
                if trimmed.is_empty() || !matches!(self.auth, AuthState::LoggedIn(_)) {
                    return ReduceOutcome::noop();
                }
                let bumped = self.bump_room_activity_ts(&trimmed, current_unix_ms());
                ReduceOutcome::with_effect(
                    bumped,
                    BackendEffect::SendCallNotification {
                        room_id: trimmed,
                        notification_type,
                        lifetime_ms: INCOMING_CALL_DEFAULT_LIFETIME_MS,
                    },
                )
            }
            CoreCommand::DeclineIncomingCall {
                room_id,
                notification_event_id,
            } => {
                let trimmed_room = room_id.trim().to_owned();
                let trimmed_notif = notification_event_id.trim().to_owned();
                if trimmed_room.is_empty() || !matches!(self.auth, AuthState::LoggedIn(_)) {
                    return ReduceOutcome::noop();
                }
                let now_ms = current_unix_ms();
                let mut changed = false;
                let existing_inc = self
                    .incoming_call
                    .as_ref()
                    .filter(|c| c.room_id == trimmed_room)
                    .cloned();
                let origin_ts_opt = if existing_inc.is_some() {
                    self.incoming_call = None;
                    changed = true;
                    self.incoming_call_origin_ts_ms.take()
                } else {
                    None
                };
                if self.bump_room_activity_ts(&trimmed_room, now_ms) {
                    changed = true;
                }
                let effective_notif = if !trimmed_notif.is_empty() {
                    trimmed_notif
                } else {
                    existing_inc
                        .as_ref()
                        .map(|c| c.event_id.clone())
                        .unwrap_or_default()
                };
                // Strictly 1:1 DMs only: never synthesize timeline call notices in group rooms
                // or Space voice channels.
                if let Some(inc) = existing_inc {
                    if self.is_direct_dm_room(&trimmed_room) {
                        let notice_event_id = if effective_notif.is_empty() {
                            format!("$call-declined-{now_ms}")
                        } else {
                            format!("{effective_notif}:call")
                        };
                        let notice_ts = origin_ts_opt.unwrap_or(inc.received_ts_ms).max(now_ms);
                        let item = build_call_notice_timeline_item(
                            notice_event_id,
                            trimmed_room.clone(),
                            inc.caller_user_id.clone(),
                            Some(inc.caller_display_name.clone()),
                            notice_ts,
                            CallNoticeKind::Declined,
                            inc.caller_user_id,
                            Some(inc.caller_display_name),
                            None,
                            (!effective_notif.is_empty()).then_some(effective_notif.clone()),
                        );
                        if self.upsert_or_upgrade_call_notice(&trimmed_room, item) {
                            changed = true;
                        }
                    }
                }
                if effective_notif.is_empty() {
                    if changed {
                        ReduceOutcome::changed()
                    } else {
                        ReduceOutcome::noop()
                    }
                } else {
                    ReduceOutcome::with_effect(
                        changed,
                        BackendEffect::SendCallDecline {
                            room_id: trimmed_room,
                            notification_event_id: effective_notif,
                        },
                    )
                }
            }
            CoreCommand::ExpireIncomingCall {
                room_id,
                notification_event_id,
            } => {
                let trimmed_room = room_id.trim();
                let trimmed_notif = notification_event_id.trim();
                let matches_active = self.incoming_call.as_ref().is_some_and(|inc| {
                    inc.room_id == trimmed_room
                        && (trimmed_notif.is_empty() || inc.event_id == trimmed_notif)
                });
                if !matches_active {
                    return ReduceOutcome::noop();
                }
                let Some(inc) = self.incoming_call.take() else {
                    return ReduceOutcome::noop();
                };
                let origin_ts_opt = self.incoming_call_origin_ts_ms.take();
                // Strictly 1:1 DMs only, and never mark an answered call as missed.
                if self.is_direct_dm_room(&inc.room_id)
                    && !self.answered_call_notification_ids.contains(&inc.event_id)
                {
                    let ts_ms = origin_ts_opt.unwrap_or(inc.received_ts_ms);
                    if ts_ms > 0 {
                        self.bump_room_activity_ts(&inc.room_id, ts_ms);
                        let item = build_call_notice_timeline_item(
                            format!("{}:call", inc.event_id),
                            inc.room_id.clone(),
                            inc.caller_user_id.clone(),
                            Some(inc.caller_display_name.clone()),
                            ts_ms,
                            CallNoticeKind::Missed,
                            inc.caller_user_id,
                            Some(inc.caller_display_name),
                            None,
                            Some(inc.event_id),
                        );
                        self.upsert_or_upgrade_call_notice(&inc.room_id, item);
                    }
                }
                ReduceOutcome::changed()
            }
            CoreCommand::DismissIncomingCall { room_id } => {
                let should_clear = match (&self.incoming_call, room_id.as_deref()) {
                    (Some(call), Some(rid)) => call.room_id == rid.trim(),
                    (Some(_), None) => true,
                    (None, _) => false,
                };
                if should_clear {
                    if let Some(inc) = self.incoming_call.take() {
                        // Dismissing on answer/join marks this notification answered so later
                        // sync/expiry races never synthesize a bogus "Missed call" notice.
                        self.record_answered_call_notification(&inc.event_id);
                    }
                    self.incoming_call_origin_ts_ms = None;
                    ReduceOutcome::changed()
                } else {
                    ReduceOutcome::noop()
                }
            }
            CoreCommand::SilenceIncomingCall => {
                if let Some(ref mut call) = self.incoming_call {
                    if !call.silenced {
                        call.silenced = true;
                        return ReduceOutcome::changed();
                    }
                }
                ReduceOutcome::noop()
            }
            CoreCommand::SendCallSummary {
                room_id,
                duration_secs,
                caller_mxid,
            } => {
                let trimmed_room = room_id.trim().to_owned();
                if !self.can_send_call_summary(&trimmed_room) {
                    return ReduceOutcome::noop();
                }
                let bumped = self.bump_room_activity_ts(&trimmed_room, current_unix_ms());
                ReduceOutcome::with_effect(
                    bumped,
                    BackendEffect::SendCallSummary {
                        room_id: trimmed_room,
                        duration_secs,
                        caller_mxid,
                    },
                )
            }
            CoreCommand::Shutdown => {
                ReduceOutcome::with_effect(false, BackendEffect::ShutdownActor)
            }
        }
    }

    /// Pure deterministic reducer for normalized [`BackendEvent`]s emitted by `MatrixBackend`.
    pub fn reduce_backend_event(&mut self, evt: BackendEvent) -> ReduceOutcome {
        match evt {
            BackendEvent::HomeserverDiscovered(discovery) => {
                self.auth_discovery = Some(discovery);
                if matches!(self.auth, AuthState::Discovering { .. }) {
                    self.auth = AuthState::LoggedOut;
                }
                self.recompute_e2ee_banner();
                self.reconcile_loading_toast();
                ReduceOutcome::changed()
            }
            BackendEvent::OAuthBrowserReady {
                homeserver_url,
                authorization_url,
                redirect_uri,
            } => {
                self.auth = AuthState::AwaitingOAuthBrowser {
                    homeserver_url,
                    authorization_url: authorization_url.clone(),
                    redirect_uri,
                };
                self.reconcile_loading_toast();
                ReduceOutcome {
                    state_changed: true,
                    effects: Vec::new(),
                    edge_events: vec![CoreEvent::OpenBrowserUrl {
                        url: authorization_url,
                    }],
                }
            }
            BackendEvent::OAuthCancelled { generation } => {
                if generation != self.oauth_generation {
                    return ReduceOutcome::noop();
                }
                self.auth = AuthState::LoggedOut;
                self.sync = SyncLifecycle::Offline;
                self.has_received_topology = false;
                self.timeline_loading_room_id = None;
                self.pending_action_status = None;
                self.recompute_e2ee_banner();
                self.reconcile_loading_toast();
                ReduceOutcome::changed()
            }
            BackendEvent::SessionEstablished(meta) => {
                let cross_signing_ready = meta.cross_signing_ready;
                self.oauth_generation = self.oauth_generation.wrapping_add(1);
                self.session_verified = false;
                self.auth = AuthState::LoggedIn(meta);
                self.auth_discovery = None;
                self.recovery_state = RecoveryState::Unknown;
                self.recovery_status = RecoveryStatusSnapshot {
                    is_cross_signing_ready: cross_signing_ready,
                    ..Default::default()
                };
                self.recovery_busy = false;
                self.recovery_banner_dismissed = false;
                self.active_verification = None;
                Arc::make_mut(&mut self.spaces).clear();
                self.space_topics.clear();
                self.space_avatars.clear();
                self.room_avatars.clear();
                self.space_unjoined_rooms.clear();
                self.space_settings = None;
                self.last_space_cascade_report = None;
                Arc::make_mut(&mut self.rooms).clear();
                self.dm_peer_statuses.clear();
                Arc::make_mut(&mut self.room_members).clear();
                self.loading_members_room_id = None;
                Arc::make_mut(&mut self.room_settings).clear();
                self.loading_room_settings_id = None;
                self.room_settings_last_error = None;
                self.pending_invites.clear();
                self.user_search_query.clear();
                self.user_search_results.clear();
                self.user_search_loading = false;
                Arc::make_mut(&mut self.timelines).clear();
                self.room_lru.clear();
                self.evicted_timeline_rooms.clear();
                self.history_browse_rooms.clear();
                Arc::make_mut(&mut self.room_image_packs).clear();
                Arc::make_mut(&mut self.account_image_packs).clear();
                self.account_pack_rooms.clear();
                Arc::make_mut(&mut self.room_soundboards).clear();
                self.account_soundboard_rooms.clear();
                self.typing_users.clear();
                Arc::make_mut(&mut self.room_read_states).clear();
                self.room_search = None;
                Arc::make_mut(&mut self.room_pinned_messages).clear();
                self.loading_pinned_room_id = None;
                self.pending_pin_ops.clear();
                self.room_pin_errors.clear();
                self.room_notification_modes.clear();
                // Preserve persisted `room_drafts` across session restore / establishment.
                self.account_profile = None;
                self.account_avatar_last_error = None;
                self.account_devices.clear();
                self.loading_account_devices = false;
                self.ignored_users.clear();
                self.user_presence.clear();
                self.active_call_members.clear();
                self.incoming_call = None;
                self.incoming_call_origin_ts_ms = None;
                self.answered_call_notification_ids.clear();
                self.local_typing_room_id = None;
                self.active_space_id.clear();
                self.active_room_id.clear();
                self.active_thread_root_id = None;
                self.active_reply_to_id = None;
                self.last_error = None;
                self.has_received_topology = false;
                self.timeline_loading_room_id = None;
                self.pending_action_status = None;
                self.loading_toast_dismissed = false;
                self.last_raw_loading_status = None;
                self.pending_select_space_id = None;
                self.pending_select_room = None;
                self.pending_room_parent_space = None;
                self.leaving_room_ids.clear();
                self.recompute_e2ee_banner();
                self.reconcile_loading_toast();
                ReduceOutcome::changed()
            }
            BackendEvent::SessionExpired {
                reason,
                soft_logout,
            } => {
                let prev_homeserver = match &self.auth {
                    AuthState::LoggedIn(meta) => meta.homeserver_url.clone(),
                    AuthState::Authenticating { homeserver_url, .. }
                    | AuthState::AwaitingOAuthBrowser { homeserver_url, .. }
                    | AuthState::Failed { homeserver_url, .. } => homeserver_url.clone(),
                    _ => String::new(),
                };
                let prev_user = self.auth.user_id().unwrap_or_default().to_owned();
                let preserved_layout = self.layout;
                let preserved_system = self.system;
                let preserved_cache = self.cache;
                let preserved_oauth_gen = self.oauth_generation.wrapping_add(1);
                let mut preserved_stats = self.cache_stats;
                preserved_stats.private_disk_bytes_used = 0;
                preserved_stats.private_ram_bytes_used = 0;
                *self = Self::empty_logged_out();
                self.layout = preserved_layout;
                self.system = preserved_system;
                self.cache = preserved_cache;
                self.cache_stats = preserved_stats;
                self.oauth_generation = preserved_oauth_gen;
                let formatted = if soft_logout {
                    format!("Session expired (soft logout): {reason}")
                } else {
                    format!("Session expired: {reason}")
                };
                self.auth = AuthState::Failed {
                    homeserver_url: prev_homeserver,
                    username: prev_user,
                    reason: formatted.clone(),
                };
                self.last_error = Some(formatted.clone());
                self.recompute_e2ee_banner();
                ReduceOutcome {
                    state_changed: true,
                    effects: Vec::new(),
                    edge_events: vec![CoreEvent::ErrorOccurred {
                        scope: "auth".to_owned(),
                        message: formatted,
                    }],
                }
            }
            BackendEvent::AuthFailed {
                homeserver_url,
                username,
                reason,
            } => {
                let formatted_reason = format_user_facing_error(&reason);
                self.recovery_busy = false;
                self.auth = AuthState::Failed {
                    homeserver_url,
                    username,
                    reason: formatted_reason.clone(),
                };
                self.sync = SyncLifecycle::Offline;
                self.session_verified = false;
                self.has_received_topology = false;
                self.timeline_loading_room_id = None;
                self.pending_action_status = None;
                self.loading_toast_dismissed = false;
                self.last_raw_loading_status = None;
                self.leaving_room_ids.clear();
                self.space_unjoined_rooms.clear();
                self.space_settings = None;
                self.last_space_cascade_report = None;
                self.dm_peer_statuses.clear();
                Arc::make_mut(&mut self.room_members).clear();
                self.loading_members_room_id = None;
                Arc::make_mut(&mut self.room_settings).clear();
                self.loading_room_settings_id = None;
                self.room_settings_last_error = None;
                self.knocked_room_ids.clear();
                self.pending_knock_prompt = None;
                self.typing_users.clear();
                Arc::make_mut(&mut self.room_read_states).clear();
                self.room_search = None;
                Arc::make_mut(&mut self.room_pinned_messages).clear();
                self.loading_pinned_room_id = None;
                self.pending_pin_ops.clear();
                self.room_pin_errors.clear();
                self.room_notification_modes.clear();
                self.room_lru.clear();
                self.evicted_timeline_rooms.clear();
                self.history_browse_rooms.clear();
                // Preserve persisted `room_drafts` when login/restore fails so drafts on disk are never wiped.
                self.account_profile = None;
                self.account_avatar_last_error = None;
                self.account_devices.clear();
                self.loading_account_devices = false;
                self.ignored_users.clear();
                self.user_presence.clear();
                self.active_call_members.clear();
                self.incoming_call = None;
                self.incoming_call_origin_ts_ms = None;
                self.answered_call_notification_ids.clear();
                self.local_typing_room_id = None;
                self.last_error = Some(formatted_reason.clone());
                self.recompute_e2ee_banner();
                ReduceOutcome {
                    state_changed: true,
                    effects: Vec::new(),
                    edge_events: vec![CoreEvent::ErrorOccurred {
                        scope: "auth".to_owned(),
                        message: formatted_reason,
                    }],
                }
            }
            BackendEvent::LoggedOut => {
                let preserved_layout = self.layout;
                let preserved_system = self.system;
                let preserved_cache = self.cache;
                let preserved_oauth_gen = self.oauth_generation.wrapping_add(1);
                let mut preserved_stats = self.cache_stats;
                preserved_stats.private_disk_bytes_used = 0;
                preserved_stats.private_ram_bytes_used = 0;
                *self = Self::empty_logged_out();
                self.layout = preserved_layout;
                self.system = preserved_system;
                self.cache = preserved_cache;
                self.cache_stats = preserved_stats;
                self.oauth_generation = preserved_oauth_gen;
                ReduceOutcome::changed()
            }
            BackendEvent::SyncLifecycleChanged(lifecycle) => {
                if self.sync == lifecycle {
                    return ReduceOutcome::noop();
                }
                self.sync = lifecycle;
                if matches!(
                    lifecycle,
                    SyncLifecycle::Offline | SyncLifecycle::Reconnecting
                ) {
                    self.typing_users.clear();
                    self.typing_updated_at.clear();
                    self.local_typing_room_id = None;
                }
                self.reconcile_loading_toast();
                ReduceOutcome::changed()
            }
            BackendEvent::TopologyUpdated {
                spaces,
                mut rooms,
                space_topics,
                space_unjoined_rooms,
                dm_peer_statuses,
            } => {
                // Reconcile optimistic leaves: once the server omits a leaving room, drop it
                // from `leaving_room_ids`; while it still appears in an in-flight sync, suppress it.
                if !self.leaving_room_ids.is_empty() {
                    let incoming_ids: BTreeSet<&str> =
                        rooms.iter().map(|r| r.id.as_str()).collect();
                    self.leaving_room_ids
                        .retain(|id| incoming_ids.contains(id.as_str()));
                    if !self.leaving_room_ids.is_empty() {
                        rooms.retain(|r| !self.leaving_room_ids.contains(&r.id));
                    }
                }

                // Partition rooms whose space_id does not belong to any explicit Space into the synthetic DM bucket.
                let known_space_ids: BTreeSet<&str> = spaces
                    .iter()
                    .filter(|s| s.id != SYNTHETIC_DM_SPACE_ID && !s.is_synthetic_dm_bucket)
                    .map(|s| s.id.as_str())
                    .collect();

                let filtered_space_topics: BTreeMap<String, String> = space_topics
                    .into_iter()
                    .filter_map(|(id, topic)| {
                        if !known_space_ids.contains(id.as_str()) {
                            return None;
                        }
                        let trimmed = topic.trim();
                        if trimmed.is_empty() {
                            None
                        } else {
                            Some((id, trimmed.to_owned()))
                        }
                    })
                    .collect();

                let active_room_ids: BTreeSet<&str> = rooms.iter().map(|r| r.id.as_str()).collect();
                let mut reconciled_unjoined: BTreeMap<String, Vec<SpaceChildPreview>> =
                    BTreeMap::new();
                for &space_id in &known_space_ids {
                    let existing = self
                        .space_unjoined_rooms
                        .get(space_id)
                        .cloned()
                        .unwrap_or_default();
                    let incoming = space_unjoined_rooms
                        .get(space_id)
                        .cloned()
                        .unwrap_or_default();
                    let merged = normalize_space_unjoined_previews(
                        space_id,
                        existing.into_iter().chain(incoming),
                        &active_room_ids,
                    );
                    if !merged.is_empty() {
                        reconciled_unjoined.insert(space_id.to_owned(), merged);
                    }
                }

                let filtered_dm_peer_statuses: BTreeMap<String, DmPeerStatus> = dm_peer_statuses
                    .into_iter()
                    .filter(|(room_id, _)| active_room_ids.contains(room_id.as_str()))
                    .collect();

                let prev_members_len = self.room_members.len();
                Arc::make_mut(&mut self.room_members).retain(|room_id, _| {
                    active_room_ids.contains(room_id.as_str())
                        || known_space_ids.contains(room_id.as_str())
                });
                let members_pruned = self.room_members.len() != prev_members_len;
                let loading_members_cleared =
                    self.loading_members_room_id.as_deref().is_some_and(|id| {
                        !active_room_ids.contains(id) && !known_space_ids.contains(id)
                    });
                if loading_members_cleared {
                    self.loading_members_room_id = None;
                }

                let prev_settings_len = self.room_settings.len();
                Arc::make_mut(&mut self.room_settings)
                    .retain(|room_id, _| active_room_ids.contains(room_id.as_str()));
                let settings_pruned = self.room_settings.len() != prev_settings_len;
                let loading_settings_cleared = self
                    .loading_room_settings_id
                    .as_deref()
                    .is_some_and(|id| !active_room_ids.contains(id));
                if loading_settings_cleared {
                    self.loading_room_settings_id = None;
                }

                let mut space_settings_updated = false;
                if let Some(ref mut snap) = self.space_settings {
                    if !known_space_ids.contains(snap.space_id.as_str()) {
                        self.space_settings = None;
                        space_settings_updated = true;
                    } else if !snap.busy {
                        if let Some(space) = spaces.iter().find(|s| s.id == snap.space_id) {
                            if snap.name != space.name {
                                snap.name = space.name.clone();
                                space_settings_updated = true;
                            }
                        }
                        let next_topic = filtered_space_topics
                            .get(&snap.space_id)
                            .cloned()
                            .unwrap_or_default();
                        if snap.topic != next_topic {
                            snap.topic = next_topic;
                            space_settings_updated = true;
                        }
                    }
                }

                let prev_typing_len = self.typing_users.len();
                self.typing_users
                    .retain(|room_id, _| active_room_ids.contains(room_id.as_str()));
                let typing_pruned = self.typing_users.len() != prev_typing_len;

                let prev_read_len = self.room_read_states.len();
                Arc::make_mut(&mut self.room_read_states)
                    .retain(|room_id, _| active_room_ids.contains(room_id.as_str()));
                let read_states_pruned = self.room_read_states.len() != prev_read_len;

                let prev_pinned_len = self.room_pinned_messages.len();
                Arc::make_mut(&mut self.room_pinned_messages)
                    .retain(|room_id, _| active_room_ids.contains(room_id.as_str()));
                self.pending_pin_ops
                    .retain(|(room_id, _), _| active_room_ids.contains(room_id.as_str()));
                self.room_pin_errors
                    .retain(|room_id, _| active_room_ids.contains(room_id.as_str()));
                let pinned_pruned = self.room_pinned_messages.len() != prev_pinned_len;

                let prev_call_members_len = self.active_call_members.len();
                self.active_call_members
                    .retain(|room_id, _| active_room_ids.contains(room_id.as_str()));
                let call_members_pruned = self.active_call_members.len() != prev_call_members_len;
                let incoming_call_pruned = self
                    .incoming_call
                    .as_ref()
                    .is_some_and(|c| !active_room_ids.contains(c.room_id.as_str()));
                if incoming_call_pruned {
                    self.incoming_call = None;
                }
                let prev_notif_len = self.room_notification_modes.len();
                self.room_notification_modes
                    .retain(|room_id, _| active_room_ids.contains(room_id.as_str()));
                let notification_modes_pruned =
                    self.room_notification_modes.len() != prev_notif_len;
                let loading_pinned_cleared = self
                    .loading_pinned_room_id
                    .as_deref()
                    .is_some_and(|id| !active_room_ids.contains(id));
                if loading_pinned_cleared {
                    self.loading_pinned_room_id = None;
                }
                let search_cleared = self
                    .room_search
                    .as_ref()
                    .is_some_and(|s| !active_room_ids.contains(s.room_id.as_str()));
                if search_cleared {
                    self.room_search = None;
                }

                if self
                    .local_typing_room_id
                    .as_deref()
                    .is_some_and(|id| !active_room_ids.contains(id))
                {
                    self.local_typing_room_id = None;
                }

                // If a Space channel creation is pending topology arrival, keep it parented to its Space.
                if let Some((ref pending_room_id, Some(ref expected_space_id))) =
                    self.pending_select_room
                {
                    if known_space_ids.contains(expected_space_id.as_str()) {
                        if let Some(room) = rooms.iter_mut().find(|r| r.id == *pending_room_id) {
                            if room.space_id.is_empty() || room.space_id == SYNTHETIC_DM_SPACE_ID {
                                room.space_id = expected_space_id.clone();
                            }
                        }
                    }
                }

                let mut unparented_ids = Vec::new();
                for room in &mut rooms {
                    let existing_ts = self
                        .rooms
                        .iter()
                        .find(|prev| prev.id == room.id)
                        .and_then(|prev| prev.last_activity_ts);
                    let timeline_ts = self
                        .timelines
                        .get(&room.id)
                        .and_then(|tl| tl.items.iter().map(|i| i.timestamp_ms).max())
                        .filter(|&ts| ts > 0);
                    room.last_activity_ts = [room.last_activity_ts, existing_ts, timeline_ts]
                        .into_iter()
                        .flatten()
                        .max();

                    if room.space_id.is_empty()
                        || room.space_id == SYNTHETIC_DM_SPACE_ID
                        || !known_space_ids.contains(room.space_id.as_str())
                    {
                        room.space_id = SYNTHETIC_DM_SPACE_ID.to_owned();
                        unparented_ids.push(room.id.clone());
                    }
                }

                let pending_room_repair =
                    self.pending_select_room.as_ref().and_then(|(rid, sid)| {
                        let space_id = sid.as_ref()?;
                        rooms
                            .iter()
                            .any(|r| r.id == *rid && r.space_id == *space_id)
                            .then(|| (rid.clone(), space_id.clone()))
                    });

                // Always include the synthetic DM bucket at index 0, even when there are 0 unparented rooms.
                let mut final_spaces = Vec::with_capacity(spaces.len() + 1);
                final_spaces.push(SpaceItem::synthetic_dm_bucket(unparented_ids));
                final_spaces.extend(
                    spaces
                        .into_iter()
                        .filter(|s| s.id != SYNTHETIC_DM_SPACE_ID && !s.is_synthetic_dm_bucket)
                        .map(|mut s| {
                            if !self.leaving_room_ids.is_empty() {
                                s.child_room_ids
                                    .retain(|id| !self.leaving_room_ids.contains(id));
                            }
                            if let Some((ref pending_rid, ref pending_sid)) = pending_room_repair {
                                if s.id == *pending_sid
                                    && !s.child_room_ids.iter().any(|id| id == pending_rid)
                                {
                                    s.child_room_ids.push(pending_rid.clone());
                                }
                            }
                            s
                        }),
                );

                let mut changed = false;
                if !self.has_received_topology {
                    self.has_received_topology = true;
                    changed = true;
                }
                if self.pending_action_status.take().is_some() {
                    changed = true;
                }
                if self.spaces.as_ref() != &final_spaces {
                    self.spaces = Arc::new(final_spaces);
                    changed = true;
                }
                if self.space_topics != filtered_space_topics {
                    self.space_topics = filtered_space_topics;
                    changed = true;
                }
                if self.space_unjoined_rooms != reconciled_unjoined {
                    self.space_unjoined_rooms = reconciled_unjoined;
                    changed = true;
                }
                if !self.public_rooms.rooms.is_empty() {
                    let joined_room_ids: BTreeSet<&str> = rooms
                        .iter()
                        .filter(|r| !r.is_invited)
                        .map(|r| r.id.as_str())
                        .collect();
                    let joined_space_ids: BTreeSet<&str> = self
                        .spaces
                        .iter()
                        .filter(|s| !s.is_synthetic_dm_bucket)
                        .map(|s| s.id.as_str())
                        .collect();
                    for entry in &mut self.public_rooms.rooms {
                        let joined = joined_room_ids.contains(entry.room_id.as_str())
                            || joined_space_ids.contains(entry.room_id.as_str());
                        if entry.already_joined != joined {
                            entry.already_joined = joined;
                            changed = true;
                        }
                    }
                }
                for room in &mut rooms {
                    if let Some(members) = self.active_call_members.get(&room.id) {
                        let live_users = deduplicate_active_call_users_unfiltered(members).len();
                        if room.active_participants == 0 {
                            room.active_participants = live_users;
                        }
                    }
                    if room.id == self.active_room_id
                        && self
                            .room_read_states
                            .get(&room.id)
                            .is_none_or(|rs| rs.unread_divider_after_event_id.is_none())
                    {
                        room.unread_count = 0;
                    }
                }
                if self.rooms.as_ref() != &rooms {
                    self.rooms = Arc::new(rooms);
                    changed = true;
                }
                // Strip any stray call notices from timelines of rooms confirmed to be non-DM
                // (group rooms or Space voice channels).
                let non_dm_ids_with_call_notices: Vec<String> = self
                    .rooms
                    .iter()
                    .filter(|r| !r.is_direct || r.kind == RoomKind::Voice)
                    .filter(|r| {
                        self.timelines.get(&r.id).is_some_and(|tl| {
                            tl.items.iter().any(|it| {
                                matches!(it.payload, TimelinePayload::SystemCallNotice { .. })
                            })
                        })
                    })
                    .map(|r| r.id.clone())
                    .collect();
                for non_dm_id in non_dm_ids_with_call_notices {
                    if let Some(tl) = Self::timeline_mut_in(&mut self.timelines, &non_dm_id) {
                        let before = tl.items.len();
                        tl.items.retain(|it| {
                            !matches!(it.payload, TimelinePayload::SystemCallNotice { .. })
                        });
                        if tl.items.len() != before {
                            changed = true;
                        }
                    }
                }
                if self.dm_peer_statuses != filtered_dm_peer_statuses {
                    self.dm_peer_statuses = filtered_dm_peer_statuses;
                    changed = true;
                }
                if members_pruned
                    || loading_members_cleared
                    || settings_pruned
                    || loading_settings_cleared
                    || space_settings_updated
                    || typing_pruned
                    || read_states_pruned
                    || pinned_pruned
                    || notification_modes_pruned
                    || loading_pinned_cleared
                    || search_cleared
                    || call_members_pruned
                    || incoming_call_pruned
                {
                    changed = true;
                }

                let mut effects = Vec::new();

                // If SpaceReady (or RoomEntered for a Space) arrived before TopologyUpdated, promote selection once the Space appears.
                if let Some(pending_space) = self.pending_select_space_id.clone() {
                    if let Some(space) = self
                        .spaces
                        .iter()
                        .find(|s| {
                            s.id == pending_space
                                && !s.is_synthetic_dm_bucket
                                && s.id != SYNTHETIC_DM_SPACE_ID
                        })
                        .cloned()
                    {
                        self.pending_select_space_id = None;
                        let first_child_room_id = self
                            .rooms
                            .iter()
                            .find(|r| r.space_id == pending_space)
                            .map(|r| r.id.clone())
                            .or_else(|| {
                                space.child_room_ids.iter().find_map(|cid| {
                                    self.rooms
                                        .iter()
                                        .find(|r| r.id == *cid)
                                        .map(|r| r.id.clone())
                                })
                            });
                        let next_room_id = first_child_room_id.unwrap_or_default();
                        if self.active_space_id != pending_space
                            || self.active_room_id != next_room_id
                        {
                            let prev_room_id = self.active_room_id.clone();
                            self.active_space_id = pending_space.clone();
                            self.active_room_id = next_room_id.clone();
                            self.active_thread_root_id = None;
                            self.active_reply_to_id = None;
                            if next_room_id.is_empty()
                                || self.timeline_loading_room_id.as_deref()
                                    != Some(next_room_id.as_str())
                            {
                                self.timeline_loading_room_id = None;
                            }
                            if !next_room_id.is_empty() {
                                if let Some(room) = Arc::make_mut(&mut self.rooms)
                                    .iter_mut()
                                    .find(|r| r.id == next_room_id)
                                {
                                    room.unread_count = 0;
                                }
                            }
                            self.handle_room_switch(&prev_room_id, &next_room_id, &mut effects);
                            changed = true;
                        }
                        effects.push(BackendEffect::FetchSpaceHierarchy {
                            space_id: pending_space,
                        });
                    } else if self.rooms.iter().any(|r| r.id == pending_space) {
                        self.pending_select_space_id = None;
                    }
                }

                // If SpaceChannelCreated (or RoomEntered with parent space) arrived before TopologyUpdated,
                // select the newly created channel inside its Space once it appears.
                if let Some((pending_room_id, maybe_space_id)) = self.pending_select_room.clone() {
                    if let Some(room_space_id) = self
                        .rooms
                        .iter()
                        .find(|r| r.id == pending_room_id)
                        .map(|r| r.space_id.clone())
                    {
                        self.pending_select_room = None;
                        let target_space_id = maybe_space_id
                            .filter(|sid| {
                                self.spaces
                                    .iter()
                                    .any(|s| s.id == *sid && !s.is_synthetic_dm_bucket)
                            })
                            .unwrap_or(room_space_id);
                        if self.select_room_in_space(
                            &pending_room_id,
                            &target_space_id,
                            &mut effects,
                        ) {
                            changed = true;
                        }
                    }
                }

                // Default active_space_id to SYNTHETIC_DM_SPACE_ID on startup or if current space disappeared.
                if self.active_space_id.is_empty()
                    || !self.spaces.iter().any(|s| s.id == self.active_space_id)
                {
                    self.active_space_id = SYNTHETIC_DM_SPACE_ID.to_owned();
                    changed = true;
                }

                // Leave active_room_id empty on startup; preserve existing room if still present,
                // or clear it if the active room disappeared (never auto-select another room).
                if !self.active_room_id.is_empty()
                    && !self.rooms.iter().any(|r| r.id == self.active_room_id)
                {
                    self.active_room_id.clear();
                    self.active_thread_root_id = None;
                    self.active_reply_to_id = None;
                    changed = true;
                }
                if self
                    .timeline_loading_room_id
                    .as_ref()
                    .is_some_and(|loading_room| !self.rooms.iter().any(|r| r.id == *loading_room))
                {
                    self.timeline_loading_room_id = None;
                    changed = true;
                }

                let prev_e2ee = self.e2ee;
                self.recompute_e2ee_banner();
                if self.e2ee != prev_e2ee {
                    changed = true;
                }
                if self.reconcile_loading_toast() {
                    changed = true;
                }

                if changed || !effects.is_empty() {
                    ReduceOutcome {
                        state_changed: changed,
                        effects,
                        edge_events: Vec::new(),
                    }
                } else {
                    ReduceOutcome::noop()
                }
            }
            BackendEvent::SpaceHierarchyUpdated {
                space_id,
                unjoined_rooms,
            } => {
                if space_id.is_empty()
                    || space_id == SYNTHETIC_DM_SPACE_ID
                    || !self
                        .spaces
                        .iter()
                        .any(|s| !s.is_synthetic_dm_bucket && s.id == space_id)
                {
                    return ReduceOutcome::noop();
                }
                let excluded: BTreeSet<&str> = self
                    .rooms
                    .iter()
                    .map(|r| r.id.as_str())
                    .filter(|id| !self.leaving_room_ids.contains(*id))
                    .collect();
                let normalized =
                    normalize_space_unjoined_previews(&space_id, unjoined_rooms, &excluded);
                let changed = if normalized.is_empty() {
                    self.space_unjoined_rooms.remove(&space_id).is_some()
                } else if self.space_unjoined_rooms.get(&space_id) == Some(&normalized) {
                    false
                } else {
                    self.space_unjoined_rooms.insert(space_id, normalized);
                    true
                };
                if changed {
                    ReduceOutcome::changed()
                } else {
                    ReduceOutcome::noop()
                }
            }
            BackendEvent::SpaceReady { space_id } => {
                let mut changed = self.pending_action_status.take().is_some();
                let in_topology = self.spaces.iter().any(|s| s.id == space_id);
                if in_topology {
                    if self.pending_select_space_id.take().is_some() {
                        changed = true;
                    }
                } else if self.pending_select_space_id.as_deref() != Some(space_id.as_str()) {
                    self.pending_select_space_id = Some(space_id.clone());
                    changed = true;
                }
                if self.active_space_id != space_id || !self.active_room_id.is_empty() {
                    self.active_space_id = space_id;
                    self.active_room_id.clear();
                    self.active_thread_root_id = None;
                    self.active_reply_to_id = None;
                    self.timeline_loading_room_id = None;
                    self.recompute_e2ee_banner();
                    changed = true;
                }
                if self.reconcile_loading_toast() {
                    changed = true;
                }
                if changed {
                    ReduceOutcome::changed()
                } else {
                    ReduceOutcome::noop()
                }
            }
            BackendEvent::RoomKnocked { room_id, target } => {
                let trimmed_room = room_id.trim().to_owned();
                let trimmed_target = target.trim().to_owned();
                if !trimmed_room.is_empty() {
                    self.knocked_room_ids.insert(trimmed_room);
                }
                if !trimmed_target.is_empty() {
                    self.knocked_room_ids.insert(trimmed_target);
                }
                self.pending_knock_prompt = None;
                self.pending_action_status = None;
                self.last_error = None;
                self.reconcile_loading_toast();
                ReduceOutcome::changed()
            }
            BackendEvent::KnockedRoomsUpdated { room_ids } => {
                if self.knocked_room_ids == room_ids {
                    return ReduceOutcome::noop();
                }
                self.knocked_room_ids = room_ids;
                ReduceOutcome::changed()
            }
            BackendEvent::JoinRequiresKnock {
                target,
                via,
                message,
            } => {
                self.pending_knock_prompt = Some(PendingKnockPrompt {
                    target,
                    via,
                    message,
                });
                self.pending_action_status = None;
                self.last_error = None;
                self.reconcile_loading_toast();
                ReduceOutcome::changed()
            }
            BackendEvent::RoomMembersUpdated { room_id, snapshot } => {
                let peer_joined = self.dm_peer_status(&room_id) == Some(DmPeerStatus::Invited)
                    && self.rooms.iter().any(|r| {
                        r.id == room_id
                            && r.is_direct
                            && r.dm_peer_mxid.as_deref().is_some_and(|peer| {
                                snapshot.members.iter().any(|m| {
                                    m.user_id == peer
                                        && m.membership == RoomMemberMembership::Joined
                                })
                            })
                    });
                if peer_joined {
                    self.dm_peer_statuses
                        .insert(room_id.clone(), DmPeerStatus::Joined);
                }
                Arc::make_mut(&mut self.room_members).insert(room_id.clone(), Arc::new(snapshot));
                if self.loading_members_room_id.as_deref() == Some(room_id.as_str()) {
                    self.loading_members_room_id = None;
                }
                if let Some(ref mut snap) = self.space_settings {
                    if snap.space_id == room_id {
                        snap.busy = false;
                    }
                }
                if matches!(
                    self.pending_action_status.as_deref(),
                    Some(
                        "Inviting user..."
                            | "Inviting user to space..."
                            | "Kicking user..."
                            | "Banning user..."
                            | "Unbanning user..."
                            | "Updating power level..."
                            | "Disconnecting participant..."
                            | "Muting participant in call..."
                            | "Unmuting participant in call..."
                            | "Kicking user from space..."
                            | "Banning user from space..."
                            | "Unbanning user in space..."
                    )
                ) {
                    self.pending_action_status = None;
                    self.reconcile_loading_toast();
                }
                ReduceOutcome::changed()
            }
            BackendEvent::SpaceCascadeCompleted(report) => {
                if let Some(ref mut snap) = self.space_settings {
                    if snap.space_id == report.space_id {
                        snap.busy = false;
                        if report.has_failures() {
                            snap.last_error = Some(report.summary.clone());
                        } else {
                            snap.last_error = None;
                        }
                    }
                }
                self.last_space_cascade_report = Some(report);
                self.pending_action_status = None;
                self.reconcile_loading_toast();
                ReduceOutcome::changed()
            }
            BackendEvent::BulkRedactCompleted {
                report,
                redacted_event_ids,
            } => {
                if !redacted_event_ids.is_empty() {
                    if let Some(tl) = Self::timeline_mut_in(&mut self.timelines, &report.room_id) {
                        let id_set: BTreeSet<&str> =
                            redacted_event_ids.iter().map(String::as_str).collect();
                        let mut touched = false;
                        for item in &mut tl.items {
                            if id_set.contains(item.event_id.as_str())
                                && !matches!(item.payload, TimelinePayload::Redacted)
                            {
                                item.payload = TimelinePayload::Redacted;
                                item.reactions.clear();
                                touched = true;
                            }
                        }
                        if touched {
                            Self::rebuild_room_relations(&mut tl.items);
                        }
                    }
                }
                if report.has_failures() {
                    self.last_error = Some(report.summary.clone());
                } else {
                    self.last_error = None;
                }
                self.last_bulk_redact_report = Some(report);
                self.pending_action_status = None;
                self.reconcile_loading_toast();
                ReduceOutcome::changed()
            }
            BackendEvent::AvatarUrlsSynced {
                space_avatars,
                room_avatars,
            } => {
                let mut changed = false;
                if self.space_avatars != space_avatars {
                    self.space_avatars = space_avatars;
                    changed = true;
                }
                if self.room_avatars != room_avatars {
                    self.room_avatars = room_avatars;
                    changed = true;
                }
                ReduceOutcome {
                    state_changed: changed,
                    effects: Vec::new(),
                    edge_events: Vec::new(),
                }
            }
            BackendEvent::SpaceSettingsLoaded(mut snapshot) => {
                snapshot.busy = false;
                snapshot.last_error = None;
                if let Some(ref url) = snapshot.avatar_url {
                    let trimmed = url.trim();
                    if trimmed.starts_with("mxc://") {
                        self.space_avatars
                            .insert(snapshot.space_id.clone(), trimmed.to_owned());
                    }
                } else {
                    self.space_avatars.remove(&snapshot.space_id);
                }
                self.space_settings = Some(snapshot);
                self.pending_action_status = None;
                self.last_error = None;
                self.reconcile_loading_toast();
                ReduceOutcome::changed()
            }
            BackendEvent::LocalRoomMembershipRevoked { room_id, .. } => {
                let trimmed = room_id.trim();
                if !trimmed.is_empty() {
                    Arc::make_mut(&mut self.room_members).remove(trimmed);
                    self.leaving_room_ids.insert(trimmed.to_owned());
                    Arc::make_mut(&mut self.rooms).retain(|r| r.id != trimmed);
                }
                ReduceOutcome::changed()
            }
            BackendEvent::LocalCallForceDisconnected { .. }
            | BackendEvent::LocalRoomPowerLevelsUpdated { .. } => ReduceOutcome::noop(),
            BackendEvent::RoomSettingsUpdated { room_id, snapshot } => {
                if let Some(ref url) = snapshot.avatar_url {
                    let trimmed = url.trim();
                    if trimmed.starts_with("mxc://") {
                        self.room_avatars
                            .insert(room_id.clone(), trimmed.to_owned());
                    }
                } else {
                    self.room_avatars.remove(&room_id);
                }
                Arc::make_mut(&mut self.room_settings).insert(room_id.clone(), Arc::new(snapshot));
                if self.loading_room_settings_id.as_deref() == Some(room_id.as_str()) {
                    self.loading_room_settings_id = None;
                }
                self.room_settings_last_error = None;
                self.pending_action_status = None;
                self.last_error = None;
                self.reconcile_loading_toast();
                ReduceOutcome::changed()
            }
            BackendEvent::SpaceChannelCreated { space_id, room_id } => {
                let trimmed_space = space_id.trim().to_owned();
                let trimmed_room = room_id.trim().to_owned();
                self.leaving_room_ids.remove(&trimmed_room);
                let mut changed = self.pending_action_status.take().is_some();
                if self.last_error.take().is_some() {
                    changed = true;
                }
                self.pending_select_space_id = None;

                let valid_space = !trimmed_space.is_empty()
                    && trimmed_space != SYNTHETIC_DM_SPACE_ID
                    && self
                        .spaces
                        .iter()
                        .any(|s| s.id == trimmed_space && !s.is_synthetic_dm_bucket);

                let mut effects = Vec::new();
                if !trimmed_room.is_empty() {
                    if valid_space {
                        repair_room_space_assignment(
                            Arc::make_mut(&mut self.spaces).as_mut_slice(),
                            Arc::make_mut(&mut self.rooms).as_mut_slice(),
                            &trimmed_room,
                            &trimmed_space,
                        );
                    }
                    if let Some(room_space_id) = self
                        .rooms
                        .iter()
                        .find(|r| r.id == trimmed_room)
                        .map(|r| r.space_id.clone())
                    {
                        self.pending_select_room = None;
                        let target_space_id = if valid_space {
                            trimmed_space
                        } else {
                            room_space_id
                        };
                        if self.select_room_in_space(&trimmed_room, &target_space_id, &mut effects)
                        {
                            changed = true;
                        }
                    } else {
                        let space_hint = (!trimmed_space.is_empty()
                            && trimmed_space != SYNTHETIC_DM_SPACE_ID)
                            .then_some(trimmed_space.clone());
                        if valid_space && self.active_space_id != trimmed_space {
                            self.active_space_id = trimmed_space;
                            self.recompute_e2ee_banner();
                            changed = true;
                        }
                        if self.pending_select_room.as_ref().map(|(r, _)| r.as_str())
                            != Some(trimmed_room.as_str())
                        {
                            self.pending_select_room = Some((trimmed_room, space_hint));
                            changed = true;
                        }
                    }
                }
                if self.reconcile_loading_toast() {
                    changed = true;
                }
                if changed || !effects.is_empty() {
                    ReduceOutcome {
                        state_changed: changed,
                        effects,
                        edge_events: Vec::new(),
                    }
                } else {
                    ReduceOutcome::noop()
                }
            }
            BackendEvent::RoomEntered { room_id } => {
                let trimmed = room_id.trim();
                self.leaving_room_ids.remove(trimmed);
                self.knocked_room_ids.remove(trimmed);
                if self
                    .pending_knock_prompt
                    .as_ref()
                    .is_some_and(|p| p.target == trimmed || p.target == room_id)
                {
                    self.pending_knock_prompt = None;
                }
                let mut changed = self.pending_action_status.take().is_some();
                if self.last_error.take().is_some() {
                    changed = true;
                }
                let mut empty_spaces = Vec::new();
                for (space_id, previews) in &mut self.space_unjoined_rooms {
                    let before = previews.len();
                    previews.retain(|p| p.room_id != room_id && p.room_id != trimmed);
                    if previews.len() != before {
                        changed = true;
                    }
                    if previews.is_empty() {
                        empty_spaces.push(space_id.clone());
                    }
                }
                for space_id in empty_spaces {
                    self.space_unjoined_rooms.remove(&space_id);
                }
                self.pending_select_space_id = None;
                self.pending_select_room = None;
                let parent_space_hint = self.pending_room_parent_space.take();
                if let Some(parent_sid) = parent_space_hint.as_deref() {
                    repair_room_space_assignment(
                        Arc::make_mut(&mut self.spaces).as_mut_slice(),
                        Arc::make_mut(&mut self.rooms).as_mut_slice(),
                        &room_id,
                        parent_sid,
                    );
                }
                let mut effects = Vec::new();
                if let Some(room_space_id) = self
                    .rooms
                    .iter()
                    .find(|r| r.id == room_id)
                    .map(|r| r.space_id.clone())
                {
                    let target_space_id = parent_space_hint
                        .filter(|sid| {
                            room_space_id == SYNTHETIC_DM_SPACE_ID
                                && self
                                    .spaces
                                    .iter()
                                    .any(|s| s.id == *sid && !s.is_synthetic_dm_bucket)
                        })
                        .unwrap_or(room_space_id);
                    if self.select_room_in_space(&room_id, &target_space_id, &mut effects) {
                        changed = true;
                    }
                } else if let Some(space) = self
                    .spaces
                    .iter()
                    .find(|s| {
                        s.id == room_id
                            && !s.is_synthetic_dm_bucket
                            && s.id != SYNTHETIC_DM_SPACE_ID
                    })
                    .cloned()
                {
                    let first_child_room_id = self
                        .rooms
                        .iter()
                        .find(|r| r.space_id == room_id)
                        .map(|r| r.id.clone())
                        .or_else(|| {
                            space.child_room_ids.iter().find_map(|cid| {
                                self.rooms
                                    .iter()
                                    .find(|r| r.id == *cid)
                                    .map(|r| r.id.clone())
                            })
                        });
                    let next_room_id = first_child_room_id.unwrap_or_default();
                    if self.active_space_id != room_id || self.active_room_id != next_room_id {
                        let prev_room_id = self.active_room_id.clone();
                        self.active_space_id = room_id.clone();
                        self.active_room_id = next_room_id.clone();
                        self.active_thread_root_id = None;
                        self.active_reply_to_id = None;
                        if next_room_id.is_empty()
                            || self.timeline_loading_room_id.as_deref()
                                != Some(next_room_id.as_str())
                        {
                            self.timeline_loading_room_id = None;
                        }
                        if !next_room_id.is_empty() {
                            if let Some(room) = Arc::make_mut(&mut self.rooms)
                                .iter_mut()
                                .find(|r| r.id == next_room_id)
                            {
                                room.unread_count = 0;
                            }
                        }
                        self.handle_room_switch(&prev_room_id, &next_room_id, &mut Vec::new());
                        self.recompute_e2ee_banner();
                        changed = true;
                    }
                    if self.reconcile_loading_toast() {
                        changed = true;
                    }
                    return ReduceOutcome::with_effect(
                        changed,
                        BackendEffect::FetchSpaceHierarchy { space_id: room_id },
                    );
                } else if !trimmed.is_empty() {
                    if let Some(parent_sid) = parent_space_hint {
                        if self
                            .spaces
                            .iter()
                            .any(|s| s.id == parent_sid && !s.is_synthetic_dm_bucket)
                            && self.active_space_id != parent_sid
                        {
                            self.active_space_id = parent_sid.clone();
                            self.recompute_e2ee_banner();
                        }
                        self.pending_select_room = Some((trimmed.to_owned(), Some(parent_sid)));
                    } else {
                        self.pending_select_space_id = Some(trimmed.to_owned());
                    }
                    changed = true;
                }
                if self.reconcile_loading_toast() {
                    changed = true;
                }
                if changed || !effects.is_empty() {
                    ReduceOutcome {
                        state_changed: changed,
                        effects,
                        edge_events: Vec::new(),
                    }
                } else {
                    ReduceOutcome::noop()
                }
            }
            BackendEvent::UserSearchResults { query, results } => {
                if self.user_search_loading
                    && !self.user_search_query.is_empty()
                    && self.user_search_query != query
                {
                    return ReduceOutcome::noop();
                }
                self.user_search_query = query;
                self.user_search_results = results;
                self.user_search_loading = false;
                ReduceOutcome::changed()
            }
            BackendEvent::PendingInvitesUpdated { invites } => {
                let mut changed = self.pending_action_status.take().is_some();
                if self.pending_invites != invites {
                    self.pending_invites = invites;
                    changed = true;
                }
                if self.reconcile_loading_toast() {
                    changed = true;
                }
                if changed {
                    ReduceOutcome::changed()
                } else {
                    ReduceOutcome::noop()
                }
            }
            BackendEvent::DirectMessageReady { room_id } => {
                self.leaving_room_ids.remove(room_id.trim());
                let mut changed = self.pending_action_status.take().is_some();
                self.pending_select_space_id = None;
                if let Some(room_space_id) = self
                    .rooms
                    .iter()
                    .find(|r| r.id == room_id)
                    .map(|r| r.space_id.clone())
                {
                    if self.active_room_id != room_id || self.active_space_id != room_space_id {
                        let prev_room_id = self.active_room_id.clone();
                        self.active_space_id = room_space_id;
                        self.active_room_id = room_id.clone();
                        self.active_thread_root_id = None;
                        self.active_reply_to_id = None;
                        if self.timeline_loading_room_id.as_deref() != Some(room_id.as_str()) {
                            self.timeline_loading_room_id = None;
                        }
                        if let Some(room) = Arc::make_mut(&mut self.rooms)
                            .iter_mut()
                            .find(|r| r.id == room_id)
                        {
                            room.unread_count = 0;
                        }
                        self.handle_room_switch(&prev_room_id, &room_id, &mut Vec::new());
                        changed = true;
                    }
                } else if self.active_room_id != room_id
                    || self.active_space_id != SYNTHETIC_DM_SPACE_ID
                {
                    let prev_room_id = self.active_room_id.clone();
                    self.active_space_id = SYNTHETIC_DM_SPACE_ID.to_owned();
                    self.active_room_id = room_id.clone();
                    self.active_thread_root_id = None;
                    self.active_reply_to_id = None;
                    if self.timeline_loading_room_id.as_deref() != Some(room_id.as_str()) {
                        self.timeline_loading_room_id = None;
                    }
                    self.handle_room_switch(&prev_room_id, &room_id, &mut Vec::new());
                    changed = true;
                }
                if changed {
                    self.recompute_e2ee_banner();
                }
                if self.reconcile_loading_toast() {
                    changed = true;
                }
                if changed {
                    ReduceOutcome::changed()
                } else {
                    ReduceOutcome::noop()
                }
            }
            BackendEvent::TimelineDiff {
                room_id,
                items,
                prepend_history,
                has_more_back,
            } => {
                let mut notifications = Vec::new();
                let own_user = self.auth.user_id().map(str::to_owned);
                let had_existing_timeline = self
                    .timelines
                    .get(&room_id)
                    .is_some_and(|tl| !tl.items.is_empty());
                let is_initial_history_burst =
                    !had_existing_timeline && (items.len() > 1 || has_more_back == Some(true));
                let should_notify = self.system.desktop_notifications
                    && self.sync == SyncLifecycle::Syncing
                    && !prepend_history
                    && !is_initial_history_burst;

                let mut typing_cleared = false;
                let mut latest_own_main_event_id: Option<String> = None;

                if !prepend_history {
                    if let Some(typing_list) = self.typing_users.get_mut(&room_id) {
                        let senders: BTreeSet<&str> =
                            items.iter().map(|i| i.sender.as_str()).collect();
                        let before = typing_list.len();
                        typing_list.retain(|u| !senders.contains(u.user_id.as_str()));
                        if typing_list.len() != before {
                            typing_cleared = true;
                        }
                        if typing_list.is_empty() {
                            self.typing_users.remove(&room_id);
                            self.typing_updated_at.remove(&room_id);
                        }
                    }
                    if let Some(ref me) = own_user {
                        for item in &items {
                            if item.sender == *me
                                && item.thread_root_id.is_none()
                                && !matches!(item.delivery, DeliveryState::Sending { .. })
                                && !matches!(
                                    item.payload,
                                    TimelinePayload::SystemPinNotice { .. }
                                        | TimelinePayload::SystemCallNotice { .. }
                                )
                                && crate::pagination::is_server_context_event_id(&item.event_id)
                            {
                                latest_own_main_event_id = Some(item.event_id.clone());
                            }
                        }
                    }
                }

                if should_notify {
                    let room_name = self
                        .rooms
                        .iter()
                        .find(|r| r.id == room_id)
                        .map(|r| r.name.clone())
                        .unwrap_or_else(|| room_id.clone());
                    let room_mode = self.room_notification_mode_for(&room_id);
                    let local_user_id = own_user.as_deref().unwrap_or("");
                    let local_display_name = self
                        .account_profile
                        .as_ref()
                        .map(|p| p.display_name.as_str())
                        .filter(|s| !s.trim().is_empty());

                    for item in &items {
                        if matches!(
                            item.payload,
                            TimelinePayload::UnableToDecrypt { .. }
                                | TimelinePayload::SystemPinNotice { .. }
                                | TimelinePayload::SystemCallNotice { .. }
                                | TimelinePayload::Redacted
                        ) {
                            continue;
                        }
                        let is_remote = own_user
                            .as_deref()
                            .is_none_or(|me| me != item.sender.as_str());
                        let existing_item = self
                            .timelines
                            .get(&room_id)
                            .and_then(|tl| tl.items.iter().find(|e| e.event_id == item.event_id));
                        let is_newly_visible = match existing_item {
                            None => true,
                            Some(prev) => {
                                matches!(prev.payload, TimelinePayload::UnableToDecrypt { .. })
                            }
                        };
                        let body = match &item.payload {
                            TimelinePayload::Text { body, .. } => body.as_str(),
                            TimelinePayload::Sticker(meta) => meta.body.as_str(),
                            TimelinePayload::Attachment(meta) => meta.filename.as_str(),
                            TimelinePayload::UnableToDecrypt { .. }
                            | TimelinePayload::SystemPinNotice { .. }
                            | TimelinePayload::SystemCallNotice { .. }
                            | TimelinePayload::Redacted => "",
                        };
                        if is_remote
                            && is_newly_visible
                            && !self.is_do_not_disturb()
                            && !self.is_user_ignored(&item.sender)
                            && should_emit_desktop_notification(
                                room_mode,
                                body,
                                local_user_id,
                                local_display_name,
                            )
                        {
                            notifications.push(CoreEvent::DesktopNotification {
                                room_id: room_id.clone(),
                                room_name: room_name.clone(),
                                sender: item
                                    .sender_display_name
                                    .clone()
                                    .unwrap_or_else(|| item.sender.clone()),
                                summary: item.payload.short_snippet(),
                            });
                        }
                    }
                }

                let peer_joined_via_message = !prepend_history
                    && !is_initial_history_burst
                    && self.dm_peer_status(&room_id) == Some(DmPeerStatus::Invited)
                    && self.rooms.iter().any(|r| {
                        r.id == room_id
                            && r.is_direct
                            && r.dm_peer_mxid
                                .as_deref()
                                .is_some_and(|peer| items.iter().any(|item| item.sender == peer))
                    });

                let max_item_ts = items
                    .iter()
                    .map(|item| item.timestamp_ms)
                    .max()
                    .unwrap_or(0);
                let mut changed =
                    self.upsert_timeline_items(&room_id, items, prepend_history, has_more_back);
                if self.bump_room_activity_ts(&room_id, max_item_ts) {
                    changed = true;
                }
                let mut effects = Vec::new();
                if peer_joined_via_message {
                    self.dm_peer_statuses
                        .insert(room_id.clone(), DmPeerStatus::Joined);
                    changed = true;
                    effects.push(BackendEffect::RefreshDmPeerStatus {
                        room_id: room_id.clone(),
                    });
                }
                if typing_cleared {
                    changed = true;
                }
                if let Some(own_eid) = latest_own_main_event_id {
                    let rs =
                        Self::read_state_or_default_mut_in(&mut self.room_read_states, &room_id);
                    if rs.last_read_event_id.as_ref() != Some(&own_eid) {
                        rs.last_read_event_id = Some(own_eid);
                        changed = true;
                    }
                }
                if self.active_room_id == room_id
                    && self.maybe_freeze_unread_divider(&room_id, false)
                {
                    changed = true;
                }
                if self.timeline_loading_room_id.as_deref() == Some(room_id.as_str()) {
                    self.timeline_loading_room_id = None;
                    changed = true;
                }
                if self.pending_action_status.as_deref() == Some("Retrying decryption...") {
                    self.pending_action_status = None;
                    changed = true;
                }
                if self.reconcile_loading_toast() {
                    changed = true;
                }

                ReduceOutcome {
                    state_changed: changed,
                    effects,
                    edge_events: notifications,
                }
            }
            BackendEvent::MessageDelivered {
                room_id,
                client_txn_id,
                event_id,
            } => {
                let Some(tl) = Self::timeline_mut_in(&mut self.timelines, &room_id) else {
                    return ReduceOutcome::noop();
                };

                // If Sliding Sync already inserted the server event_id, remove the pending txn echo.
                let server_already_exists = tl.items.iter().any(|i| i.event_id == event_id);
                if server_already_exists {
                    let before = tl.items.len();
                    tl.items.retain(|i| {
                        !matches!(&i.delivery, DeliveryState::Sending { client_txn_id: txn } if *txn == client_txn_id)
                            && i.event_id != client_txn_id
                    });
                    return if tl.items.len() != before {
                        Self::rebuild_room_relations(&mut tl.items);
                        ReduceOutcome::changed()
                    } else {
                        ReduceOutcome::noop()
                    };
                }

                if let Some(item) = tl.items.iter_mut().find(|i| {
                    i.event_id == client_txn_id
                        || matches!(&i.delivery, DeliveryState::Sending { client_txn_id: txn } if *txn == client_txn_id)
                }) {
                    item.event_id = event_id;
                    item.delivery = DeliveryState::Sent;
                    Self::rebuild_room_relations(&mut tl.items);
                    return ReduceOutcome::changed();
                }

                ReduceOutcome::noop()
            }
            BackendEvent::MessageDeliveryFailed {
                room_id,
                client_txn_id,
                error,
            } => {
                let formatted = format_user_facing_error(&error);
                let mut state_changed = false;
                if let Some(tl) = Self::timeline_mut_in(&mut self.timelines, &room_id) {
                    if let Some(item) = tl.items.iter_mut().find(|i| {
                        i.event_id == client_txn_id
                            || matches!(&i.delivery, DeliveryState::Sending { client_txn_id: txn } if *txn == client_txn_id)
                    }) {
                        item.delivery = DeliveryState::Failed {
                            error: formatted.clone(),
                        };
                        state_changed = true;
                    }
                }
                self.last_error = Some(formatted.clone());
                ReduceOutcome {
                    state_changed: true.max(state_changed),
                    effects: Vec::new(),
                    edge_events: vec![CoreEvent::ErrorOccurred {
                        scope: "send_message".to_owned(),
                        message: formatted,
                    }],
                }
            }
            BackendEvent::ReactionUpserted {
                room_id,
                target_event_id,
                sender,
                key,
            } => {
                let Some(tl) = Self::timeline_mut_in(&mut self.timelines, &room_id) else {
                    return ReduceOutcome::noop();
                };
                let Some(target) = tl.items.iter_mut().find(|i| i.event_id == target_event_id)
                else {
                    return ReduceOutcome::noop();
                };

                if let Some(group) = target.reactions.iter_mut().find(|g| g.key == key) {
                    if !group.senders.insert(sender) {
                        return ReduceOutcome::noop();
                    }
                } else {
                    let mut senders = BTreeSet::new();
                    senders.insert(sender);
                    target.reactions.push(ReactionGroup { key, senders });
                }
                ReduceOutcome::changed()
            }
            BackendEvent::ReactionRemoved {
                room_id,
                target_event_id,
                sender,
                key,
            } => {
                let Some(tl) = Self::timeline_mut_in(&mut self.timelines, &room_id) else {
                    return ReduceOutcome::noop();
                };
                let Some(target) = tl.items.iter_mut().find(|i| i.event_id == target_event_id)
                else {
                    return ReduceOutcome::noop();
                };

                let Some(group_idx) = target.reactions.iter().position(|g| g.key == key) else {
                    return ReduceOutcome::noop();
                };

                if !target.reactions[group_idx].senders.remove(&sender) {
                    return ReduceOutcome::noop();
                }
                if target.reactions[group_idx].senders.is_empty() {
                    target.reactions.remove(group_idx);
                }
                ReduceOutcome::changed()
            }
            BackendEvent::EventRedacted {
                room_id,
                target_event_id,
            } => {
                let Some(tl) = Self::timeline_mut_in(&mut self.timelines, &room_id) else {
                    return ReduceOutcome::noop();
                };
                tl.pending_edits.remove(&target_event_id);
                let Some(target) = tl.items.iter_mut().find(|i| i.event_id == target_event_id)
                else {
                    return ReduceOutcome::noop();
                };
                if matches!(target.payload, TimelinePayload::Redacted) {
                    return ReduceOutcome::noop();
                }
                target.payload = TimelinePayload::Redacted;
                target.reactions.clear();
                Self::rebuild_room_relations(&mut tl.items);
                ReduceOutcome::changed()
            }
            BackendEvent::MessageEdited {
                room_id,
                target_event_id,
                edit_event_id,
                sender,
                new_body,
                inline_emotes,
                edited_ts_ms,
            } => {
                let tl = Self::timeline_or_default_mut_in(&mut self.timelines, &room_id);
                if let Some(target) = tl.items.iter_mut().find(|i| i.event_id == target_event_id) {
                    if target.sender != sender
                        || matches!(target.payload, TimelinePayload::Redacted)
                    {
                        return ReduceOutcome::noop();
                    }
                    if target
                        .latest_edit_ts_ms
                        .is_some_and(|prev| edited_ts_ms < prev)
                    {
                        return ReduceOutcome::noop();
                    }
                    target.payload = TimelinePayload::Text {
                        body: new_body,
                        inline_emotes,
                    };
                    target.is_edited = true;
                    target.latest_edit_ts_ms = Some(edited_ts_ms);
                    Self::rebuild_room_relations(&mut tl.items);
                    ReduceOutcome::changed()
                } else {
                    let should_store = tl
                        .pending_edits
                        .get(&target_event_id)
                        .is_none_or(|prev| edited_ts_ms >= prev.edited_ts_ms);
                    if should_store {
                        tl.pending_edits.insert(
                            target_event_id,
                            PendingEdit {
                                edit_event_id,
                                sender,
                                new_body,
                                inline_emotes,
                                edited_ts_ms,
                            },
                        );
                    }
                    ReduceOutcome::noop()
                }
            }
            BackendEvent::AttachmentDecrypted {
                room_id,
                event_id,
                filename,
                mime_type,
                data,
            } => ReduceOutcome {
                state_changed: false,
                effects: Vec::new(),
                edge_events: vec![CoreEvent::AttachmentDownloaded {
                    room_id,
                    event_id,
                    filename,
                    mime_type,
                    data,
                }],
            },
            BackendEvent::PrivateImagePreviewReady {
                room_id,
                event_id,
                mime_type,
                data,
            } => ReduceOutcome {
                state_changed: false,
                effects: Vec::new(),
                edge_events: vec![CoreEvent::PrivateImagePreviewLoaded {
                    room_id,
                    event_id,
                    mime_type,
                    data,
                }],
            },
            BackendEvent::PrivateImagePreviewError {
                room_id,
                event_id,
                reason,
            } => ReduceOutcome {
                state_changed: false,
                effects: Vec::new(),
                edge_events: vec![CoreEvent::PrivateImagePreviewFailed {
                    room_id,
                    event_id,
                    reason,
                }],
            },
            BackendEvent::LightboxImageReady {
                request_id,
                mime_type,
                data,
            } => ReduceOutcome {
                state_changed: false,
                effects: Vec::new(),
                edge_events: vec![CoreEvent::LightboxImageLoaded {
                    request_id,
                    mime_type,
                    data,
                }],
            },
            BackendEvent::LightboxImageError { request_id, reason } => ReduceOutcome {
                state_changed: false,
                effects: Vec::new(),
                edge_events: vec![CoreEvent::LightboxImageFailed { request_id, reason }],
            },
            BackendEvent::VerificationUpdated(session) => {
                if matches!(session.stage, VerificationStage::Done) {
                    self.session_verified = true;
                    self.recompute_e2ee_banner();
                }
                let initiated_by_us = match &session.stage {
                    VerificationStage::Requested { initiated_by_us } => *initiated_by_us,
                    _ => false,
                };
                let is_self = self
                    .auth
                    .user_id()
                    .is_some_and(|me| me == session.other_user_id.as_str());
                let (prev_emojis, prev_decimals) = self
                    .active_verification
                    .as_ref()
                    .filter(|prev| prev.flow_id == session.flow_id)
                    .map(|prev| (prev.emojis.clone(), prev.decimals))
                    .unwrap_or_default();
                let (phase, emojis, decimals) = match &session.stage {
                    VerificationStage::Requested { .. } => {
                        (VerificationPhase::Requested, Vec::new(), None)
                    }
                    VerificationStage::Ready => (VerificationPhase::Ready, Vec::new(), None),
                    VerificationStage::KeysExchanged { emojis, decimals } => (
                        VerificationPhase::Started,
                        emojis.as_ref().map(|arr| arr.to_vec()).unwrap_or_default(),
                        Some([decimals.0, decimals.1, decimals.2]),
                    ),
                    VerificationStage::ConfirmedWaitingPeer => {
                        (VerificationPhase::Confirmed, prev_emojis, prev_decimals)
                    }
                    VerificationStage::Done => {
                        (VerificationPhase::Done, prev_emojis, prev_decimals)
                    }
                    VerificationStage::Cancelled { reason } => (
                        VerificationPhase::Cancelled {
                            reason: reason.clone(),
                        },
                        Vec::new(),
                        None,
                    ),
                };
                let _ = initiated_by_us;
                self.active_verification = Some(ActiveVerificationState {
                    flow_id: session.flow_id.clone(),
                    other_user_id: session.other_user_id.clone(),
                    other_device_id: session.other_device_id.clone(),
                    is_self_verification: is_self,
                    phase,
                    emojis,
                    decimals,
                });
                self.verification = Some(session);
                ReduceOutcome::changed()
            }
            BackendEvent::ActiveVerificationUpdated {
                mut state,
                initiated_by_us,
            } => {
                if matches!(
                    state.phase,
                    VerificationPhase::Confirmed | VerificationPhase::Done
                ) {
                    if let Some(prev) = self
                        .active_verification
                        .as_ref()
                        .filter(|p| p.flow_id == state.flow_id)
                    {
                        if state.emojis.is_empty() {
                            state.emojis = prev.emojis.clone();
                        }
                        if state.decimals.is_none() {
                            state.decimals = prev.decimals;
                        }
                    }
                } else if matches!(state.phase, VerificationPhase::Cancelled { .. }) {
                    state.emojis.clear();
                    state.decimals = None;
                }
                self.verification = Some(state.to_verification_session(initiated_by_us));
                if matches!(state.phase, VerificationPhase::Done) && state.is_self_verification {
                    self.recovery_status.last_error = None;
                    if self.recovery_status.is_cross_signing_ready {
                        self.session_verified = true;
                        self.recovery_status.is_current_device_verified = true;
                        for dev in &mut self.account_devices {
                            if dev.is_current
                                || state
                                    .other_device_id
                                    .as_deref()
                                    .is_some_and(|did| did == dev.device_id)
                            {
                                dev.is_verified = true;
                            }
                        }
                    } else if let Some(other_did) = state.other_device_id.as_deref() {
                        for dev in &mut self.account_devices {
                            if !dev.is_current && dev.device_id == other_did {
                                dev.is_verified = true;
                            }
                        }
                    }
                    self.recompute_e2ee_banner();
                }
                self.active_verification = Some(state);
                ReduceOutcome::changed()
            }
            BackendEvent::EncryptionStatusChanged {
                cross_signing_ready,
                verified,
            } => {
                let mut changed = false;
                if let AuthState::LoggedIn(ref mut meta) = self.auth {
                    if meta.cross_signing_ready != cross_signing_ready {
                        meta.cross_signing_ready = cross_signing_ready;
                        changed = true;
                    }
                }
                if self.recovery_status.is_cross_signing_ready != cross_signing_ready {
                    self.recovery_status.is_cross_signing_ready = cross_signing_ready;
                    changed = true;
                }
                let effective_verified = cross_signing_ready && verified;
                if self.recovery_status.is_current_device_verified != effective_verified {
                    self.recovery_status.is_current_device_verified = effective_verified;
                    changed = true;
                }
                if self.session_verified != effective_verified {
                    self.session_verified = effective_verified;
                    changed = true;
                }
                for dev in &mut self.account_devices {
                    if dev.is_current && dev.is_verified != effective_verified {
                        dev.is_verified = effective_verified;
                        changed = true;
                    }
                }
                let prev_banner = self.e2ee;
                self.recompute_e2ee_banner();
                if self.e2ee != prev_banner {
                    changed = true;
                }
                if changed {
                    ReduceOutcome::changed()
                } else {
                    ReduceOutcome::noop()
                }
            }
            BackendEvent::RecoveryStateChanged(state) => {
                let mut changed = self.recovery_busy || self.recovery_status.busy;
                self.recovery_busy = false;
                self.recovery_status.busy = false;
                if self.recovery_state != state {
                    self.recovery_state = state;
                    changed = true;
                }
                let mapped_kind = RecoveryStateKind::from(state);
                if self.recovery_status.state != mapped_kind {
                    self.recovery_status.state = mapped_kind;
                    changed = true;
                }
                if state == RecoveryState::Enabled && self.recovery_banner_dismissed {
                    self.recovery_banner_dismissed = false;
                    changed = true;
                }
                if changed {
                    ReduceOutcome::changed()
                } else {
                    ReduceOutcome::noop()
                }
            }
            BackendEvent::RecoveryStatusUpdated(mut snapshot) => {
                snapshot.is_current_device_verified &= snapshot.is_cross_signing_ready;
                if snapshot.generated_recovery_key.is_none() {
                    snapshot.generated_recovery_key =
                        self.recovery_status.generated_recovery_key.clone();
                }
                let edge_events = snapshot
                    .generated_recovery_key
                    .as_ref()
                    .filter(|_| {
                        self.recovery_status.generated_recovery_key.as_ref()
                            != snapshot.generated_recovery_key.as_ref()
                    })
                    .map(|k| {
                        vec![CoreEvent::RecoveryKeyGenerated {
                            recovery_key: SecretString::from(k.clone()),
                        }]
                    })
                    .unwrap_or_default();

                let mut changed = !edge_events.is_empty()
                    || self.recovery_status != snapshot
                    || self.recovery_busy != snapshot.busy;

                self.recovery_status = snapshot.clone();
                self.recovery_busy = snapshot.busy;
                let legacy_state = RecoveryState::from(snapshot.state);
                if self.recovery_state != legacy_state {
                    self.recovery_state = legacy_state;
                    changed = true;
                }
                if snapshot.state == RecoveryStateKind::Enabled && self.recovery_banner_dismissed {
                    self.recovery_banner_dismissed = false;
                    changed = true;
                }
                if let AuthState::LoggedIn(ref mut meta) = self.auth {
                    if meta.cross_signing_ready != snapshot.is_cross_signing_ready {
                        meta.cross_signing_ready = snapshot.is_cross_signing_ready;
                        changed = true;
                    }
                }
                let next_verified =
                    snapshot.is_cross_signing_ready && snapshot.is_current_device_verified;
                if self.session_verified != next_verified {
                    self.session_verified = next_verified;
                    changed = true;
                }
                for dev in &mut self.account_devices {
                    if dev.is_current && dev.is_verified != snapshot.is_current_device_verified {
                        dev.is_verified = snapshot.is_current_device_verified;
                        changed = true;
                    }
                }
                let prev_banner = self.e2ee;
                self.recompute_e2ee_banner();
                if self.e2ee != prev_banner {
                    changed = true;
                }

                ReduceOutcome {
                    state_changed: changed,
                    effects: Vec::new(),
                    edge_events,
                }
            }
            BackendEvent::RecoveryCompleted { generated_key } => {
                let mut changed = self.recovery_busy
                    || self.recovery_status.busy
                    || self.recovery_banner_dismissed;
                self.recovery_busy = false;
                self.recovery_status.busy = false;
                self.recovery_status.last_error = None;
                self.recovery_banner_dismissed = false;
                if let Some(ref k) = generated_key {
                    self.recovery_status.generated_recovery_key =
                        Some(crate::domain::RedactedSecret::from(k.clone()));
                }
                if generated_key.is_some() && self.recovery_state != RecoveryState::Enabled {
                    self.recovery_state = RecoveryState::Enabled;
                    self.recovery_status.state = RecoveryStateKind::Enabled;
                    changed = true;
                }
                ReduceOutcome {
                    state_changed: changed,
                    effects: Vec::new(),
                    edge_events: generated_key
                        .map(|recovery_key| vec![CoreEvent::RecoveryKeyGenerated { recovery_key }])
                        .unwrap_or_default(),
                }
            }
            BackendEvent::CacheStatsUpdated(stats) => {
                if self.cache_stats == stats {
                    return ReduceOutcome::noop();
                }
                self.cache_stats = stats;
                ReduceOutcome::changed()
            }
            BackendEvent::TypingUsersUpdated { room_id, users } => {
                let own_user = self.auth.user_id();
                let filtered: Vec<TypingUser> = users
                    .into_iter()
                    .filter(|u| own_user.is_none_or(|me| me != u.user_id.as_str()))
                    .collect();
                if filtered.is_empty() {
                    self.typing_updated_at.remove(&room_id);
                    if self.typing_users.remove(&room_id).is_some() {
                        ReduceOutcome::changed()
                    } else {
                        ReduceOutcome::noop()
                    }
                } else {
                    self.typing_updated_at
                        .insert(room_id.clone(), Instant::now());
                    if self.typing_users.get(&room_id) == Some(&filtered) {
                        ReduceOutcome::noop()
                    } else {
                        self.typing_users.insert(room_id, filtered);
                        ReduceOutcome::changed()
                    }
                }
            }
            BackendEvent::RoomReadStateUpdated {
                room_id,
                last_read_event_id,
                receipts_by_event,
            } => {
                const MAX_RECEIPT_EVENTS_PER_ROOM: usize = 64;
                let own_user = self.auth.user_id().map(str::to_owned);
                let effective_last_read = last_read_event_id.clone().or_else(|| {
                    self.room_read_states
                        .get(&room_id)
                        .and_then(|rs| rs.last_read_event_id.clone())
                });
                let divider_caught_up = effective_last_read.as_deref().is_some_and(|lr| {
                    self.timelines.get(&room_id).is_some_and(|tl| {
                        tl.items
                            .iter()
                            .position(|item| item.event_id == lr)
                            .is_some_and(|idx| {
                                !tl.items[idx + 1..].iter().any(|item| {
                                    own_user.as_deref().is_none_or(|me| item.sender != me)
                                        && !matches!(item.delivery, DeliveryState::Sending { .. })
                                        && item.thread_root_id.is_none()
                                })
                            })
                    })
                });
                let entry =
                    Self::read_state_or_default_mut_in(&mut self.room_read_states, &room_id);
                let mut changed = false;

                if let Some(eid) = last_read_event_id {
                    if entry.last_read_event_id.as_ref() != Some(&eid) {
                        entry.last_read_event_id = Some(eid);
                        changed = true;
                    }
                }
                if divider_caught_up && entry.unread_divider_after_event_id.take().is_some() {
                    changed = true;
                }

                if let Some(incoming) = receipts_by_event {
                    let mut filtered_incoming: Vec<(String, Vec<TypingUser>)> =
                        Vec::with_capacity(incoming.len());
                    let mut moved_users: BTreeSet<String> = BTreeSet::new();
                    for (eid, users) in incoming {
                        let remote_users: Vec<TypingUser> = users
                            .into_iter()
                            .filter(|u| {
                                own_user
                                    .as_deref()
                                    .is_none_or(|me| me != u.user_id.as_str())
                            })
                            .collect();
                        for u in &remote_users {
                            moved_users.insert(u.user_id.clone());
                        }
                        if !remote_users.is_empty() {
                            filtered_incoming.push((eid, remote_users));
                        }
                    }

                    if !moved_users.is_empty() {
                        for existing_users in entry.receipts_by_event.values_mut() {
                            let before = existing_users.len();
                            existing_users.retain(|u| !moved_users.contains(&u.user_id));
                            if existing_users.len() != before {
                                changed = true;
                            }
                        }
                        entry.receipts_by_event.retain(|_, users| !users.is_empty());
                    }

                    for (eid, users) in filtered_incoming {
                        let slot = entry.receipts_by_event.entry(eid).or_default();
                        for user in users {
                            if !slot.iter().any(|u| u.user_id == user.user_id) {
                                slot.push(user);
                                changed = true;
                            }
                        }
                    }

                    while entry.receipts_by_event.len() > MAX_RECEIPT_EVENTS_PER_ROOM {
                        entry.receipts_by_event.pop_first();
                        changed = true;
                    }
                }

                if changed {
                    ReduceOutcome::changed()
                } else {
                    ReduceOutcome::noop()
                }
            }
            BackendEvent::RoomSearchResultsUpdated {
                room_id,
                query,
                server_results,
                server_search_used,
            } => {
                let Some(existing) = self.room_search.as_ref() else {
                    return ReduceOutcome::noop();
                };
                if existing.room_id != room_id || existing.query != query {
                    return ReduceOutcome::noop();
                }
                let local_results = self
                    .timelines
                    .get(&room_id)
                    .map(|tl| search_timeline_messages(&room_id, &tl.items, &query, 100))
                    .unwrap_or_default();
                let merged = merge_room_search_results(local_results, server_results, 100);
                self.room_search = Some(RoomSearchState {
                    room_id,
                    query,
                    results: merged,
                    is_loading: false,
                    server_search_used,
                });
                ReduceOutcome::changed()
            }
            BackendEvent::RoomPinnedMessagesUpdated { room_id, snapshot } => {
                Arc::make_mut(&mut self.room_pinned_messages)
                    .insert(room_id.clone(), Arc::new(snapshot));
                self.pending_pin_ops.retain(|(r, _), _| r != &room_id);
                self.room_pin_errors.remove(&room_id);
                if self.loading_pinned_room_id.as_deref() == Some(room_id.as_str()) {
                    self.loading_pinned_room_id = None;
                }
                if matches!(
                    self.pending_action_status.as_deref(),
                    Some("Pinning message..." | "Unpinning message...")
                ) {
                    self.pending_action_status = None;
                    self.reconcile_loading_toast();
                }
                ReduceOutcome::changed()
            }
            BackendEvent::MessageForwarded {
                source_room_id,
                event_id,
                target_room_id,
                new_event_id: _,
            } => {
                self.forward_state = ForwardMessageState {
                    busy: false,
                    source_room_id: Some(source_room_id),
                    event_id: Some(event_id),
                    target_room_id: Some(target_room_id.clone()),
                    last_succeeded_target_room_id: Some(target_room_id),
                    last_error: None,
                };
                ReduceOutcome::changed()
            }
            BackendEvent::MessageForwardFailed {
                source_room_id,
                event_id,
                target_room_id,
                error,
            } => {
                self.forward_state = ForwardMessageState {
                    busy: false,
                    source_room_id: Some(source_room_id),
                    event_id: Some(event_id),
                    target_room_id: Some(target_room_id),
                    last_succeeded_target_room_id: None,
                    last_error: Some(format_user_facing_error(&error)),
                };
                ReduceOutcome::changed()
            }
            BackendEvent::PublicRoomsLoaded(mut page) => {
                for entry in &mut page.rooms {
                    entry.already_joined = self.is_joined_room_or_space(&entry.room_id);
                }
                self.public_rooms.server = page.server;
                self.public_rooms.search_term = page.search_term.unwrap_or_default();
                self.public_rooms.next_batch = page.next_batch;
                self.public_rooms.total_room_count_estimate = page.total_room_count_estimate;
                self.public_rooms.loading = false;
                self.public_rooms.loading_more = false;
                self.public_rooms.last_error = None;
                if page.append {
                    let existing: BTreeSet<String> = self
                        .public_rooms
                        .rooms
                        .iter()
                        .map(|r| r.room_id.clone())
                        .collect();
                    for entry in page.rooms {
                        if !existing.contains(&entry.room_id) {
                            self.public_rooms.rooms.push(entry);
                        }
                    }
                } else {
                    self.public_rooms.rooms = page.rooms;
                }
                ReduceOutcome::changed()
            }
            BackendEvent::PublicRoomsFailed { error } => {
                self.public_rooms.loading = false;
                self.public_rooms.loading_more = false;
                self.public_rooms.last_error = Some(format_user_facing_error(&error));
                ReduceOutcome::changed()
            }
            BackendEvent::RoomKeysExported { path } => {
                self.room_key_backup.busy = false;
                self.room_key_backup.last_error = None;
                self.room_key_backup.last_result = Some(RoomKeyBackupOpResult::Exported { path });
                ReduceOutcome::changed()
            }
            BackendEvent::RoomKeysImported {
                imported_count,
                total_count,
            } => {
                self.room_key_backup.busy = false;
                self.room_key_backup.last_error = None;
                self.room_key_backup.last_result = Some(RoomKeyBackupOpResult::Imported {
                    imported_count,
                    total_count,
                });
                ReduceOutcome::changed()
            }
            BackendEvent::RoomKeyBackupFailed { error } => {
                self.room_key_backup.busy = false;
                self.room_key_backup.last_result = None;
                self.room_key_backup.last_error = Some(format_user_facing_error(&error));
                ReduceOutcome::changed()
            }
            BackendEvent::RoomNotificationModeUpdated { room_id, mode } => {
                self.room_notification_modes.insert(room_id, mode);
                if self.pending_action_status.as_deref() == Some("Updating room notifications...") {
                    self.pending_action_status = None;
                    self.reconcile_loading_toast();
                }
                ReduceOutcome::changed()
            }
            BackendEvent::AccountProfileUpdated { profile } => {
                let updated_uid = profile.user_id.clone();
                let updated_avatar = profile.avatar_url.clone();
                let updated_name = profile.display_name.clone();
                self.account_profile = Some(profile);
                self.account_avatar_last_error = None;
                // Propagate the updated local avatar & display name into cached room member
                // snapshots so timelines, members panels, and user profile modals refresh
                // immediately without restarting or re-fetching every room.
                let room_members_map = Arc::make_mut(&mut self.room_members);
                for snap_arc in room_members_map.values_mut() {
                    if snap_arc.members.iter().any(|m| m.user_id == updated_uid) {
                        let snap = Arc::make_mut(snap_arc);
                        for member in &mut snap.members {
                            if member.user_id == updated_uid {
                                member.avatar_url = updated_avatar.clone();
                                if !updated_name.trim().is_empty() {
                                    member.display_name = updated_name.clone();
                                }
                            }
                        }
                    }
                }
                // Also propagate the updated local avatar & display name into cached active
                // call participant entries so sidebar/banner presence never displays stale avatars.
                for members in self.active_call_members.values_mut() {
                    for member in members.iter_mut() {
                        if member.user_id == updated_uid {
                            member.avatar_url = updated_avatar.clone();
                            if !updated_name.trim().is_empty() {
                                member.display_name = Some(updated_name.clone());
                            }
                        }
                    }
                }
                if matches!(
                    self.pending_action_status.as_deref(),
                    Some("Updating display name..." | "Updating avatar...")
                ) {
                    self.pending_action_status = None;
                    self.reconcile_loading_toast();
                }
                ReduceOutcome::changed()
            }
            BackendEvent::AccountDevicesUpdated { mut devices } => {
                let cross_signing_ready = self
                    .auth
                    .session()
                    .map_or(self.recovery_status.is_cross_signing_ready, |m| {
                        m.cross_signing_ready
                    });
                for dev in &mut devices {
                    if dev.is_current && !cross_signing_ready {
                        dev.is_verified = false;
                    }
                }
                sort_account_devices(&mut devices);
                self.account_devices = devices;
                self.loading_account_devices = false;
                if self.pending_action_status.as_deref() == Some("Revoking device...") {
                    self.pending_action_status = None;
                    self.reconcile_loading_toast();
                }
                ReduceOutcome::changed()
            }
            BackendEvent::IgnoredUsersUpdated { mut user_ids } => {
                user_ids.sort();
                user_ids.dedup();
                self.ignored_users = user_ids;
                if matches!(
                    self.pending_action_status.as_deref(),
                    Some("Ignoring user..." | "Unignoring user...")
                ) {
                    self.pending_action_status = None;
                    self.reconcile_loading_toast();
                }
                ReduceOutcome::changed()
            }
            BackendEvent::RoomImagePackUpdated {
                room_id,
                state_key,
                pack,
            } => {
                let changed = match pack {
                    Some(p) => {
                        let map = Arc::make_mut(&mut self.room_image_packs)
                            .entry(room_id)
                            .or_default();
                        if map.get(&state_key) == Some(&p) {
                            false
                        } else {
                            map.insert(state_key, p);
                            true
                        }
                    }
                    None => Arc::make_mut(&mut self.room_image_packs)
                        .get_mut(&room_id)
                        .is_some_and(|map| map.remove(&state_key).is_some()),
                };
                if changed {
                    ReduceOutcome::changed()
                } else {
                    ReduceOutcome::noop()
                }
            }
            BackendEvent::AccountImagePackUpdated { state_key, pack } => {
                let changed = match pack {
                    Some(p) => {
                        if self.account_image_packs.get(&state_key) == Some(&p) {
                            false
                        } else {
                            Arc::make_mut(&mut self.account_image_packs).insert(state_key, p);
                            true
                        }
                    }
                    None => Arc::make_mut(&mut self.account_image_packs)
                        .remove(&state_key)
                        .is_some(),
                };
                if changed {
                    ReduceOutcome::changed()
                } else {
                    ReduceOutcome::noop()
                }
            }
            BackendEvent::AccountPackRoomsUpdated(rooms_map) => {
                if self.account_pack_rooms == rooms_map {
                    return ReduceOutcome::noop();
                }
                self.account_pack_rooms = rooms_map;
                ReduceOutcome::changed()
            }
            BackendEvent::RoomSoundboardUpdated {
                room_id,
                state_key,
                pack,
            } => {
                let changed = match pack {
                    Some(p) => {
                        let map = Arc::make_mut(&mut self.room_soundboards)
                            .entry(room_id)
                            .or_default();
                        if map.get(&state_key) == Some(&p) {
                            false
                        } else {
                            map.insert(state_key, p);
                            true
                        }
                    }
                    None => Arc::make_mut(&mut self.room_soundboards)
                        .get_mut(&room_id)
                        .is_some_and(|map| map.remove(&state_key).is_some()),
                };
                if changed {
                    ReduceOutcome::changed()
                } else {
                    ReduceOutcome::noop()
                }
            }
            BackendEvent::AccountSoundboardRoomsUpdated(rooms_map) => {
                if self.account_soundboard_rooms == rooms_map {
                    return ReduceOutcome::noop();
                }
                self.account_soundboard_rooms = rooms_map;
                ReduceOutcome::changed()
            }
            BackendEvent::PublicMediaReady {
                mxc_uri,
                mime_type,
                data,
            } => ReduceOutcome {
                state_changed: false,
                effects: Vec::new(),
                edge_events: vec![CoreEvent::PublicMediaLoaded {
                    mxc_uri,
                    mime_type,
                    data,
                }],
            },
            BackendEvent::PublicMediaError { mxc_uri, reason } => ReduceOutcome {
                state_changed: false,
                effects: Vec::new(),
                edge_events: vec![CoreEvent::PublicMediaFailed { mxc_uri, reason }],
            },
            BackendEvent::RoomCallMembersUpdated { room_id, members } => {
                let mut changed = false;
                let existing = self
                    .active_call_members
                    .get(&room_id)
                    .cloned()
                    .unwrap_or_default();
                if existing != members {
                    if members.is_empty() {
                        self.active_call_members.remove(&room_id);
                    } else {
                        self.active_call_members
                            .insert(room_id.clone(), members.clone());
                    }
                    changed = true;
                }
                let unique_count = deduplicate_active_call_users_unfiltered(&members).len();
                if let Some(room) = Arc::make_mut(&mut self.rooms)
                    .iter_mut()
                    .find(|r| r.id == room_id)
                {
                    if room.active_participants != unique_count {
                        room.active_participants = unique_count;
                        changed = true;
                    }
                }
                let own_user_id = self.auth.user_id().map(str::to_owned);
                let own_joined = own_user_id
                    .as_deref()
                    .is_some_and(|me| members.iter().any(|m| m.user_id == me));
                let dismiss_incoming = self.incoming_call.as_ref().is_some_and(|inc| {
                    inc.room_id == room_id
                        && (members.is_empty()
                            || !members.iter().any(|m| m.user_id == inc.caller_user_id)
                            || own_joined)
                });
                if dismiss_incoming {
                    if let Some(inc) = self.incoming_call.take() {
                        let origin_ts_opt = self.incoming_call_origin_ts_ms.take();
                        if own_joined {
                            // Local user joined/answered this call — never mark it as missed.
                            self.record_answered_call_notification(&inc.event_id);
                        } else if self.is_direct_dm_room(&inc.room_id)
                            && !self.answered_call_notification_ids.contains(&inc.event_id)
                        {
                            let ts_ms = origin_ts_opt.unwrap_or(inc.received_ts_ms);
                            if ts_ms > 0 {
                                self.bump_room_activity_ts(&inc.room_id, ts_ms);
                                let notice = build_call_notice_timeline_item(
                                    format!("{}:call", inc.event_id),
                                    inc.room_id.clone(),
                                    inc.caller_user_id.clone(),
                                    Some(inc.caller_display_name.clone()),
                                    ts_ms,
                                    CallNoticeKind::Missed,
                                    inc.caller_user_id,
                                    Some(inc.caller_display_name),
                                    None,
                                    Some(inc.event_id),
                                );
                                self.upsert_or_upgrade_call_notice(&inc.room_id, notice);
                            }
                        }
                    }
                    changed = true;
                }
                if changed {
                    ReduceOutcome::changed()
                } else {
                    ReduceOutcome::noop()
                }
            }
            BackendEvent::ActiveCallMembersHydrated { by_room } => {
                let joined_room_ids: BTreeSet<&str> = self
                    .rooms
                    .iter()
                    .filter(|r| !r.is_invited && !self.leaving_room_ids.contains(&r.id))
                    .map(|r| r.id.as_str())
                    .collect();
                let mut next_map: BTreeMap<String, Vec<ActiveCallMember>> = BTreeMap::new();
                for (room_id, members) in by_room {
                    if !joined_room_ids.is_empty() && !joined_room_ids.contains(room_id.as_str()) {
                        continue;
                    }
                    if !members.is_empty() {
                        next_map.insert(room_id, members);
                    }
                }
                let mut changed = false;
                if self.active_call_members != next_map {
                    self.active_call_members = next_map;
                    changed = true;
                }
                let mut room_counts_changed = false;
                for room in self.rooms.iter() {
                    let expected = self
                        .active_call_members
                        .get(&room.id)
                        .map(|m| deduplicate_active_call_users_unfiltered(m).len())
                        .unwrap_or(0);
                    if room.active_participants != expected {
                        room_counts_changed = true;
                        break;
                    }
                }
                if room_counts_changed {
                    for room in Arc::make_mut(&mut self.rooms).iter_mut() {
                        room.active_participants = self
                            .active_call_members
                            .get(&room.id)
                            .map(|m| deduplicate_active_call_users_unfiltered(m).len())
                            .unwrap_or(0);
                    }
                    changed = true;
                }
                let own_user_id = self.auth.user_id().map(str::to_owned);
                let dismiss_incoming = self.incoming_call.as_ref().is_some_and(|inc| {
                    let live_members = self
                        .active_call_members
                        .get(&inc.room_id)
                        .map(Vec::as_slice)
                        .unwrap_or(&[]);
                    live_members.is_empty()
                        || !live_members.iter().any(|m| m.user_id == inc.caller_user_id)
                        || own_user_id
                            .as_deref()
                            .is_some_and(|me| live_members.iter().any(|m| m.user_id == me))
                });
                if dismiss_incoming {
                    if let Some(inc) = self.incoming_call.take() {
                        let own_joined = own_user_id.as_deref().is_some_and(|me| {
                            self.active_call_members
                                .get(&inc.room_id)
                                .is_some_and(|m| m.iter().any(|p| p.user_id == me))
                        });
                        if own_joined {
                            self.record_answered_call_notification(&inc.event_id);
                        }
                    }
                    self.incoming_call_origin_ts_ms = None;
                    changed = true;
                }
                if changed {
                    ReduceOutcome::changed()
                } else {
                    ReduceOutcome::noop()
                }
            }
            BackendEvent::IncomingCallNotification {
                event_id,
                room_id,
                sender,
                sender_device_id,
                sender_display_name,
                notification_type,
                origin_ts_ms,
                sender_ts_ms,
                lifetime_ms,
                now_ms,
            } => {
                let AuthState::LoggedIn(ref meta) = self.auth else {
                    return ReduceOutcome::noop();
                };
                if sender == meta.user_id
                    || sender_device_id.as_deref() == Some(meta.device_id.as_str())
                {
                    return ReduceOutcome::noop();
                }
                if self.ignored_users.iter().any(|u| u == &sender) {
                    return ReduceOutcome::noop();
                }
                if self.room_notification_mode_for(&room_id) == RoomNotificationMode::Muted {
                    return ReduceOutcome::noop();
                }
                let expires_at_ms =
                    compute_msc4075_expiration_ms(origin_ts_ms, sender_ts_ms, lifetime_ms);
                if (origin_ts_ms > 0
                    && now_ms.saturating_sub(origin_ts_ms) > INCOMING_CALL_DEFAULT_LIFETIME_MS)
                    || now_ms >= expires_at_ms
                    || self.answered_call_notification_ids.contains(&event_id)
                {
                    // Never synthesize "Missed call" from stale/replayed historical
                    // `m.call.notify` / `m.rtc.notification` events arriving during sync/backfill.
                    return ReduceOutcome::noop();
                }
                if self
                    .incoming_call
                    .as_ref()
                    .is_some_and(|inc| inc.event_id == event_id)
                {
                    return ReduceOutcome::noop();
                }
                let activity_ts = origin_ts_ms.max(now_ms);
                self.bump_room_activity_ts(&room_id, activity_ts);
                let (room_name, is_direct) = self
                    .rooms
                    .iter()
                    .find(|r| r.id == room_id)
                    .map(|r| (r.name.clone(), r.is_direct))
                    .unwrap_or_else(|| (sender_display_name.clone(), false));

                self.incoming_call_origin_ts_ms = (origin_ts_ms > 0).then_some(origin_ts_ms);
                self.incoming_call = Some(IncomingCallState {
                    event_id,
                    room_id: room_id.clone(),
                    room_name: room_name.clone(),
                    is_direct,
                    caller_user_id: sender.clone(),
                    caller_display_name: sender_display_name.clone(),
                    notification_type,
                    received_ts_ms: now_ms,
                    expires_at_ms,
                    silenced: false,
                });
                tracing::info!(
                    room_id = %room_id,
                    caller = %sender,
                    notification_type = ?notification_type,
                    "incoming_call_ring"
                );
                let mut edge_events = Vec::new();
                if self.system.desktop_notifications && !self.is_do_not_disturb() {
                    edge_events.push(CoreEvent::DesktopNotification {
                        room_id,
                        room_name,
                        sender: sender_display_name,
                        summary: "Incoming call".to_owned(),
                    });
                }
                ReduceOutcome {
                    state_changed: true,
                    effects: Vec::new(),
                    edge_events,
                }
            }
            BackendEvent::IncomingCallDeclined {
                event_id,
                room_id,
                sender,
                sender_display_name,
                notification_event_id,
                origin_ts_ms,
            } => {
                if !matches!(self.auth, AuthState::LoggedIn(_)) {
                    return ReduceOutcome::noop();
                }
                let mut changed = false;
                let matching_inc = self.incoming_call.as_ref().and_then(|inc| {
                    let same_room = inc.room_id == room_id;
                    let same_notif =
                        notification_event_id.is_empty() || inc.event_id == notification_event_id;
                    (same_room && same_notif).then(|| inc.clone())
                });
                if matching_inc.is_some() {
                    self.incoming_call = None;
                    self.incoming_call_origin_ts_ms = None;
                    changed = true;
                }
                let ts_ms = if origin_ts_ms > 0 {
                    origin_ts_ms
                } else {
                    current_unix_ms()
                };
                if self.bump_room_activity_ts(&room_id, ts_ms) {
                    changed = true;
                }
                // Strictly 1:1 DMs only: never synthesize declined-call timeline notices in
                // group rooms or Space voice channels.
                if self.is_direct_dm_room(&room_id) {
                    let (caller_mxid, caller_display_name) = if let Some(ref inc) = matching_inc {
                        (
                            inc.caller_user_id.clone(),
                            Some(inc.caller_display_name.clone()),
                        )
                    } else {
                        (sender.clone(), Some(sender_display_name.clone()))
                    };
                    let notice_event_id = if notification_event_id.is_empty() {
                        format!("{event_id}:call")
                    } else {
                        format!("{notification_event_id}:call")
                    };
                    let notice = build_call_notice_timeline_item(
                        notice_event_id,
                        room_id.clone(),
                        sender.clone(),
                        Some(sender_display_name.clone()),
                        ts_ms,
                        CallNoticeKind::Declined,
                        caller_mxid,
                        caller_display_name,
                        None,
                        (!notification_event_id.is_empty())
                            .then_some(notification_event_id.clone()),
                    );
                    if self.upsert_or_upgrade_call_notice(&room_id, notice) {
                        changed = true;
                    }
                }
                ReduceOutcome {
                    state_changed: changed,
                    effects: Vec::new(),
                    edge_events: vec![CoreEvent::CallDeclined {
                        room_id,
                        notification_event_id,
                        decliner_user_id: sender,
                        decliner_display_name: sender_display_name,
                    }],
                }
            }
            BackendEvent::UserStatusAccountDataLoaded { status } => {
                if !matches!(self.auth, AuthState::LoggedIn(_)) {
                    return ReduceOutcome::noop();
                }
                let changed = self.user_status != status;
                self.user_status = status;
                ReduceOutcome::with_effect(changed, BackendEffect::ApplyUserPresence { status })
            }
            BackendEvent::PeerPresenceUpdated { updates } => {
                if !matches!(self.auth, AuthState::LoggedIn(_)) {
                    return ReduceOutcome::noop();
                }
                let mut changed = false;
                for (user_id, status) in updates {
                    let trimmed = user_id.trim();
                    if trimmed.is_empty() {
                        continue;
                    }
                    if self.upsert_peer_presence(trimmed.to_owned(), status) {
                        changed = true;
                    }
                }
                if changed {
                    ReduceOutcome::changed()
                } else {
                    ReduceOutcome::noop()
                }
            }
            BackendEvent::Error { scope, message } => {
                let formatted = format_user_facing_error(&message);
                if scope == "recovery" {
                    self.recovery_busy = false;
                    self.recovery_status.busy = false;
                    self.recovery_status.last_error = Some(formatted.clone());
                } else if scope == "search_users" {
                    self.user_search_loading = false;
                } else if matches!(
                    scope.as_str(),
                    "fetch_room_members"
                        | "invite_user"
                        | "invite_user_to_space"
                        | "kick_user"
                        | "ban_user"
                        | "unban_user"
                        | "set_user_power_level"
                        | "moderate_call_power_level"
                        | "space_moderate_user"
                ) {
                    self.loading_members_room_id = None;
                    if let Some(ref mut snap) = self.space_settings {
                        snap.busy = false;
                        if matches!(
                            scope.as_str(),
                            "set_user_power_level"
                                | "space_moderate_user"
                                | "invite_user_to_space"
                                | "unban_user"
                        ) {
                            snap.last_error = Some(formatted.clone());
                        }
                    }
                    if matches!(scope.as_str(), "set_user_power_level" | "unban_user") {
                        self.room_settings_last_error = Some(formatted.clone());
                    }
                } else if matches!(
                    scope.as_str(),
                    "fetch_room_settings"
                        | "update_room_profile"
                        | "set_room_avatar"
                        | "update_room_join_rule"
                        | "update_room_history_visibility"
                        | "update_room_guest_access"
                        | "update_room_server_acl"
                        | "manage_room_alias"
                        | "enable_room_encryption"
                        | "update_room_power_levels_policy"
                ) {
                    self.loading_room_settings_id = None;
                    self.room_settings_last_error = Some(formatted.clone());
                    if matches!(
                        scope.as_str(),
                        "update_room_power_levels_policy"
                            | "update_room_join_rule"
                            | "update_room_history_visibility"
                            | "update_room_guest_access"
                            | "update_room_server_acl"
                    ) {
                        if let Some(ref mut snap) = self.space_settings {
                            snap.busy = false;
                            snap.last_error = Some(formatted.clone());
                        }
                    }
                } else if scope == "redact_user_recent_messages" {
                    self.last_bulk_redact_report = None;
                } else if matches!(
                    scope.as_str(),
                    "fetch_space_settings"
                        | "update_space_profile"
                        | "set_space_avatar"
                        | "update_space_avatar"
                        | "create_space_channel"
                        | "add_space_child"
                        | "remove_space_child"
                        | "reorder_space_child"
                        | "set_space_child_suggested"
                        | "add_room_to_space"
                        | "remove_room_from_space"
                ) {
                    if let Some(ref mut snap) = self.space_settings {
                        snap.busy = false;
                        snap.last_error = Some(formatted.clone());
                    }
                } else if scope == "fetch_pinned_messages" {
                    self.loading_pinned_room_id = None;
                } else if scope == "pin_message" || scope == "unpin_message" {
                    let is_pin = scope == "pin_message";
                    let friendly = crate::domain::format_pin_permission_error(is_pin, &message);
                    let mut failed_rooms = Vec::new();
                    self.pending_pin_ops.retain(|(r, _), desired_pin| {
                        if *desired_pin == is_pin {
                            if !failed_rooms.contains(r) {
                                failed_rooms.push(r.clone());
                            }
                            false
                        } else {
                            true
                        }
                    });
                    if failed_rooms.is_empty() && !self.active_room_id.trim().is_empty() {
                        failed_rooms.push(self.active_room_id.clone());
                    }
                    for r in failed_rooms {
                        self.room_pin_errors.insert(r, friendly.clone());
                    }
                } else if scope == "fetch_account_devices" {
                    self.loading_account_devices = false;
                } else if scope == "update_own_avatar" {
                    self.account_avatar_last_error = Some(formatted.clone());
                }
                self.leaving_room_ids.clear();
                self.pending_action_status = None;
                if scope == "create_room" {
                    self.pending_room_parent_space = None;
                }
                if let Some(loading_room) = self.timeline_loading_room_id.take() {
                    if let Some(tl) = Self::timeline_mut_in(&mut self.timelines, &loading_room) {
                        tl.loading_back = false;
                    }
                }
                if scope == "paginate_back" {
                    let stuck_rooms: Vec<String> = self
                        .timelines
                        .iter()
                        .filter(|(_, tl)| tl.loading_back)
                        .map(|(rid, _)| rid.clone())
                        .collect();
                    for rid in stuck_rooms {
                        if let Some(tl) = Self::timeline_mut_in(&mut self.timelines, &rid) {
                            tl.loading_back = false;
                        }
                    }
                }
                self.reconcile_loading_toast();
                if scope != "recovery" {
                    self.last_error = Some(formatted.clone());
                }
                ReduceOutcome {
                    state_changed: true,
                    effects: Vec::new(),
                    edge_events: vec![CoreEvent::ErrorOccurred {
                        scope,
                        message: formatted,
                    }],
                }
            }
        }
    }

    fn timeline_item_is_optimistic(item: &TimelineEventItem) -> bool {
        matches!(
            item.delivery,
            DeliveryState::Sending { .. } | DeliveryState::Failed { .. }
        )
    }

    fn timeline_has_optimistic_items(tl: &RoomTimelineState) -> bool {
        tl.items.iter().any(Self::timeline_item_is_optimistic)
    }

    /// Drops the oldest non-optimistic items until at most `keep_items` remain.
    /// Optimistic (`Sending` / `Failed`) items are always preserved.
    fn trim_timeline_items(items: &mut Vec<TimelineEventItem>, keep_items: usize) -> bool {
        if items.len() <= keep_items {
            return false;
        }
        let mut to_drop = items.len() - keep_items;
        let mut kept = Vec::with_capacity(items.len());
        for item in items.drain(..) {
            if to_drop > 0 && !Self::timeline_item_is_optimistic(&item) {
                to_drop -= 1;
                continue;
            }
            kept.push(item);
        }
        *items = kept;
        true
    }

    fn record_room_visit(&mut self, room_id: &str) {
        if room_id.is_empty() {
            return;
        }
        self.room_lru.retain(|id| id != room_id);
        self.room_lru.insert(0, room_id.to_owned());
        let max_lru = MAX_WARM_INACTIVE_TIMELINES + 1;
        self.room_lru.truncate(max_lru);
    }

    fn enforce_inactive_timeline_bounds(&mut self) {
        let active_room_id = self.active_room_id.clone();
        let warm_rooms: BTreeSet<String> = self
            .room_lru
            .iter()
            .filter(|id| id.as_str() != active_room_id.as_str())
            .take(MAX_WARM_INACTIVE_TIMELINES)
            .cloned()
            .collect();
        let room_ids: Vec<String> = self.timelines.keys().cloned().collect();
        let mut evicted = Vec::new();
        {
            let map = Arc::make_mut(&mut self.timelines);
            for room_id in room_ids {
                if room_id == active_room_id {
                    continue;
                }
                self.history_browse_rooms.remove(&room_id);
                if warm_rooms.contains(&room_id) {
                    if let Some(tl_arc) = map.get_mut(&room_id) {
                        let tl = Arc::make_mut(tl_arc);
                        let protected = !tl.pending_edits.is_empty()
                            || Self::timeline_has_optimistic_items(tl)
                            || tl.loading_back;
                        if !protected
                            && Self::trim_timeline_items(
                                &mut tl.items,
                                INACTIVE_TIMELINE_KEEP_ITEMS,
                            )
                        {
                            tl.has_more_back = true;
                            Self::rebuild_room_relations(&mut tl.items);
                        }
                    }
                } else {
                    let protected = map.get(&room_id).is_some_and(|tl| {
                        !tl.pending_edits.is_empty()
                            || Self::timeline_has_optimistic_items(tl)
                            || tl.loading_back
                    });
                    if !protected {
                        map.remove(&room_id);
                        evicted.push(room_id);
                    }
                }
            }
        }
        for room_id in evicted {
            self.evicted_timeline_rooms.insert(room_id);
        }
    }

    fn handle_room_switch(
        &mut self,
        prev_room_id: &str,
        new_room_id: &str,
        effects: &mut Vec<BackendEffect>,
    ) {
        if new_room_id.is_empty() {
            return;
        }
        self.record_room_visit(new_room_id);
        if self.evicted_timeline_rooms.remove(new_room_id) {
            let tl = Self::timeline_or_default_mut_in(&mut self.timelines, new_room_id);
            tl.loading_back = true;
            tl.has_more_back = true;
            self.timeline_loading_room_id = Some(new_room_id.to_owned());
            effects.push(BackendEffect::PaginateBack {
                room_id: new_room_id.to_owned(),
                limit: EVICTED_TIMELINE_RELOAD_LIMIT,
            });
        } else if !self.timelines.contains_key(new_room_id)
            && self
                .rooms
                .iter()
                .any(|r| r.id == new_room_id && !r.is_invited)
        {
            // Newly selected joined room with no hydrated timeline yet (e.g. older DM whose
            // initial Sliding Sync window had zero visible messages): keep backward history
            // reachable until `/messages` confirms terminal start-of-room.
            let tl = Self::timeline_or_default_mut_in(&mut self.timelines, new_room_id);
            tl.has_more_back = true;
        }
        if prev_room_id != new_room_id {
            self.enforce_inactive_timeline_bounds();
        }
        if self.dm_peer_status(new_room_id) == Some(DmPeerStatus::Invited)
            && self
                .rooms
                .iter()
                .any(|r| r.id == new_room_id && r.is_direct)
        {
            effects.push(BackendEffect::RefreshDmPeerStatus {
                room_id: new_room_id.to_owned(),
            });
        }
    }

    fn select_room_in_space(
        &mut self,
        room_id: &str,
        space_id: &str,
        effects: &mut Vec<BackendEffect>,
    ) -> bool {
        if self.active_room_id == room_id && self.active_space_id == space_id {
            return false;
        }
        let prev_room_id = self.active_room_id.clone();
        if !prev_room_id.is_empty() && prev_room_id != room_id {
            if let Some(prev_rs) =
                Self::read_state_mut_in(&mut self.room_read_states, &prev_room_id)
            {
                prev_rs.unread_divider_after_event_id = None;
            }
            if self.local_typing_room_id.as_deref() == Some(prev_room_id.as_str()) {
                self.local_typing_room_id = None;
                effects.push(BackendEffect::SetTyping {
                    room_id: prev_room_id.clone(),
                    typing: false,
                });
            }
        }
        self.active_space_id = space_id.to_owned();
        self.active_room_id = room_id.to_owned();
        self.active_thread_root_id = None;
        self.active_reply_to_id = None;
        if self
            .room_search
            .as_ref()
            .is_some_and(|s| s.room_id != room_id)
        {
            self.room_search = None;
        }
        if self.timeline_loading_room_id.as_deref() != Some(room_id) {
            self.timeline_loading_room_id = None;
        }
        if let Some(room) = Arc::make_mut(&mut self.rooms)
            .iter_mut()
            .find(|r| r.id == room_id)
        {
            room.unread_count = 0;
        }
        self.handle_room_switch(&prev_room_id, room_id, effects);
        self.recompute_e2ee_banner();
        true
    }

    fn apply_pending_edit_if_any(
        item: &mut TimelineEventItem,
        pending_edits: &mut BTreeMap<String, PendingEdit>,
    ) {
        let Some(pending) = pending_edits.get(&item.event_id) else {
            return;
        };
        if pending.sender != item.sender || matches!(item.payload, TimelinePayload::Redacted) {
            pending_edits.remove(&item.event_id);
            return;
        }
        if item
            .latest_edit_ts_ms
            .is_none_or(|prev| pending.edited_ts_ms >= prev)
        {
            if let Some(pending) = pending_edits.remove(&item.event_id) {
                item.payload = TimelinePayload::Text {
                    body: pending.new_body,
                    inline_emotes: pending.inline_emotes,
                };
                item.is_edited = true;
                item.latest_edit_ts_ms = Some(pending.edited_ts_ms);
            }
        } else {
            pending_edits.remove(&item.event_id);
        }
    }

    fn merge_timeline_item(
        existing: &TimelineEventItem,
        mut incoming: TimelineEventItem,
    ) -> TimelineEventItem {
        if incoming.sender_display_name.is_none() && existing.sender_display_name.is_some() {
            incoming.sender_display_name = existing.sender_display_name.clone();
        }
        if incoming.reactions.is_empty() && !existing.reactions.is_empty() {
            incoming.reactions = existing.reactions.clone();
        }
        // Never downgrade an already-decrypted or redacted item to UTD/unredacted during fallback overlap.
        if matches!(existing.payload, TimelinePayload::Redacted)
            && !matches!(incoming.payload, TimelinePayload::Redacted)
        {
            incoming.payload = TimelinePayload::Redacted;
            incoming.reactions.clear();
        } else if !matches!(existing.payload, TimelinePayload::UnableToDecrypt { .. })
            && matches!(incoming.payload, TimelinePayload::UnableToDecrypt { .. })
        {
            incoming.payload = existing.payload.clone();
            incoming.is_edited = existing.is_edited;
            incoming.latest_edit_ts_ms = existing.latest_edit_ts_ms;
        }
        if existing.is_edited
            && existing.sender == incoming.sender
            && !matches!(incoming.payload, TimelinePayload::Redacted)
            && matches!(existing.payload, TimelinePayload::Text { .. })
            && (!incoming.is_edited || existing.latest_edit_ts_ms > incoming.latest_edit_ts_ms)
        {
            incoming.payload = existing.payload.clone();
            incoming.is_edited = true;
            incoming.latest_edit_ts_ms = existing.latest_edit_ts_ms;
        }
        // Never downgrade a higher-specificity call notice (e.g. Declined/Ended -> Missed)
        // or destabilize its timestamp across backfill/Sliding Sync refreshes.
        if let (
            TimelinePayload::SystemCallNotice {
                kind: ex_kind,
                caller_mxid: ex_caller,
                caller_display_name: ex_name,
                duration_secs: ex_dur,
                notification_event_id: ex_notif,
            },
            TimelinePayload::SystemCallNotice {
                kind: in_kind,
                caller_mxid: ref mut in_caller,
                caller_display_name: ref mut in_name,
                duration_secs: ref mut in_dur,
                notification_event_id: ref mut in_notif,
            },
        ) = (&existing.payload, &mut incoming.payload)
        {
            if call_notice_rank(*ex_kind) > call_notice_rank(*in_kind) {
                incoming.payload = existing.payload.clone();
                incoming.timestamp_ms = existing.timestamp_ms;
                incoming.formatted_time = existing.formatted_time.clone();
            } else {
                if in_caller.trim().is_empty() && !ex_caller.trim().is_empty() {
                    *in_caller = ex_caller.clone();
                }
                if in_name.is_none() && ex_name.is_some() {
                    *in_name = ex_name.clone();
                }
                if in_dur.is_none() && ex_dur.is_some() {
                    *in_dur = *ex_dur;
                }
                if in_notif.is_none() && ex_notif.is_some() {
                    *in_notif = ex_notif.clone();
                }
                if call_notice_rank(*ex_kind) == call_notice_rank(*in_kind)
                    && existing.timestamp_ms > 0
                {
                    incoming.timestamp_ms = existing.timestamp_ms;
                    incoming.formatted_time = existing.formatted_time.clone();
                }
            }
        }
        incoming
    }

    /// Looks up the best known human-readable display name for `sender` from room member cache,
    /// hydrated active call members, room timeline items, DM peer metadata, own account profile,
    /// or other rooms' cached members/timelines.
    pub fn known_display_name_for_sender(&self, room_id: &str, sender: &str) -> Option<String> {
        let non_mxid = |name: &str| -> Option<String> {
            let trimmed = name.trim();
            (!trimmed.is_empty() && trimmed != sender).then(|| trimmed.to_owned())
        };
        if let Some(name) = self.room_members.get(room_id).and_then(|snap| {
            snap.members
                .iter()
                .find(|m| m.user_id == sender)
                .and_then(|m| non_mxid(&m.display_name))
        }) {
            return Some(name);
        }
        if let Some(name) = self.active_call_members.get(room_id).and_then(|members| {
            members
                .iter()
                .find(|m| m.user_id == sender)
                .and_then(|m| m.display_name.as_deref())
                .and_then(non_mxid)
        }) {
            return Some(name);
        }
        if let Some(name) = self.timelines.get(room_id).and_then(|tl| {
            tl.items
                .iter()
                .rev()
                .find(|i| i.sender == sender && i.sender_display_name.is_some())
                .and_then(|i| i.sender_display_name.clone())
        }) {
            return Some(name);
        }
        if let Some(room) = self.rooms.iter().find(|r| r.id == room_id && r.is_direct) {
            if room.dm_peer_mxid.as_deref() == Some(sender) {
                if let Some(name) = non_mxid(&room.name) {
                    return Some(name);
                }
            }
        }
        if self.auth.user_id() == Some(sender) {
            if let Some(name) = self
                .account_profile
                .as_ref()
                .and_then(|p| non_mxid(&p.display_name))
            {
                return Some(name);
            }
        }
        if let Some(name) = self.room_members.values().find_map(|snap| {
            snap.members
                .iter()
                .find(|m| m.user_id == sender)
                .and_then(|m| non_mxid(&m.display_name))
        }) {
            return Some(name);
        }
        if let Some(name) = self.active_call_members.values().find_map(|members| {
            members
                .iter()
                .find(|m| m.user_id == sender)
                .and_then(|m| m.display_name.as_deref())
                .and_then(non_mxid)
        }) {
            return Some(name);
        }
        self.timelines.values().find_map(|tl| {
            tl.items
                .iter()
                .rev()
                .find(|i| i.sender == sender && i.sender_display_name.is_some())
                .and_then(|i| i.sender_display_name.clone())
        })
    }

    /// Looks up the best known `mxc://` avatar URL for `user_id` across room member cache,
    /// hydrated active call members, own account profile, and other cached rooms.
    pub fn known_avatar_url_for_user(&self, room_id: &str, user_id: &str) -> Option<&str> {
        fn valid_mxc(url: Option<&str>) -> Option<&str> {
            url.map(str::trim).filter(|u| u.starts_with("mxc://"))
        }
        if let Some(url) = self.room_members.get(room_id).and_then(|snap| {
            snap.members
                .iter()
                .find(|m| m.user_id == user_id)
                .and_then(|m| valid_mxc(m.avatar_url.as_deref()))
        }) {
            return Some(url);
        }
        if let Some(url) = self.active_call_members.get(room_id).and_then(|members| {
            members
                .iter()
                .find(|m| m.user_id == user_id)
                .and_then(|m| valid_mxc(m.avatar_url.as_deref()))
        }) {
            return Some(url);
        }
        if self.auth.user_id() == Some(user_id) {
            if let Some(url) = self
                .account_profile
                .as_ref()
                .and_then(|p| valid_mxc(p.avatar_url.as_deref()))
            {
                return Some(url);
            }
        }
        if let Some(url) = self.room_members.values().find_map(|snap| {
            snap.members
                .iter()
                .find(|m| m.user_id == user_id)
                .and_then(|m| valid_mxc(m.avatar_url.as_deref()))
        }) {
            return Some(url);
        }
        self.active_call_members.values().find_map(|members| {
            members
                .iter()
                .find(|m| m.user_id == user_id)
                .and_then(|m| valid_mxc(m.avatar_url.as_deref()))
        })
    }

    fn bump_room_activity_ts(&mut self, room_id: &str, ts_ms: u64) -> bool {
        if ts_ms == 0 {
            return false;
        }
        let needs_update = self
            .rooms
            .iter()
            .find(|r| r.id == room_id)
            .is_some_and(|r| r.last_activity_ts.is_none_or(|prev| ts_ms > prev));
        if !needs_update {
            return false;
        }
        if let Some(room) = Arc::make_mut(&mut self.rooms)
            .iter_mut()
            .find(|r| r.id == room_id)
        {
            room.last_activity_ts = Some(ts_ms);
            return true;
        }
        false
    }

    fn upsert_or_upgrade_call_notice(
        &mut self,
        room_id: &str,
        notice_item: TimelineEventItem,
    ) -> bool {
        // Strictly 1:1 DMs only: never synthesize or insert call notices in group rooms
        // or Space voice channels.
        if !self.is_direct_dm_room(room_id) {
            return false;
        }
        if notice_item.timestamp_ms == 0 {
            return false;
        }
        if let TimelinePayload::SystemCallNotice {
            kind: incoming_kind,
            caller_mxid: ref incoming_caller,
            caller_display_name: ref incoming_name,
            duration_secs: incoming_duration,
            notification_event_id: ref incoming_notif_opt,
        } = notice_item.payload
        {
            if incoming_kind == CallNoticeKind::Missed {
                if let Some(ref notif_id) = incoming_notif_opt {
                    if self.answered_call_notification_ids.contains(notif_id) {
                        return false;
                    }
                }
                // Do not insert a transient Missed notice if a real persisted Ended summary
                // already covers this call window.
                let already_ended = self.timelines.get(room_id).is_some_and(|tl| {
                    tl.items.iter().any(|item| {
                        !is_synthetic_call_notice_id(&item.event_id)
                            && matches!(
                                item.payload,
                                TimelinePayload::SystemCallNotice {
                                    kind: CallNoticeKind::Ended,
                                    duration_secs,
                                    ..
                                } if persisted_ended_covers_call_notice(
                                    item.timestamp_ms,
                                    duration_secs,
                                    notice_item.timestamp_ms,
                                )
                            )
                    })
                });
                if already_ended {
                    return false;
                }
            }
            if let Some(ref target_notif_id) = incoming_notif_opt {
                let existing_idx = self.timelines.get(room_id).and_then(|tl| {
                    tl.items.iter().position(|item| {
                        matches!(
                            &item.payload,
                            TimelinePayload::SystemCallNotice {
                                notification_event_id: Some(eid),
                                ..
                            } if eid == target_notif_id
                        )
                    })
                });
                if let Some(idx) = existing_idx {
                    if let Some(tl) = Self::timeline_mut_in(&mut self.timelines, room_id) {
                        let mut ts_changed = false;
                        let mut modified = false;
                        if let Some(existing) = tl.items.get_mut(idx) {
                            if let TimelinePayload::SystemCallNotice {
                                ref mut kind,
                                ref mut caller_mxid,
                                ref mut caller_display_name,
                                ref mut duration_secs,
                                ..
                            } = existing.payload
                            {
                                if call_notice_rank(incoming_kind) > call_notice_rank(*kind) {
                                    *kind = incoming_kind;
                                    if !incoming_caller.is_empty() {
                                        *caller_mxid = incoming_caller.clone();
                                    }
                                    if incoming_name.is_some() {
                                        *caller_display_name = incoming_name.clone();
                                    }
                                    if notice_item.timestamp_ms > existing.timestamp_ms {
                                        existing.timestamp_ms = notice_item.timestamp_ms;
                                        existing.formatted_time = notice_item.formatted_time;
                                        ts_changed = true;
                                    }
                                    modified = true;
                                }
                                if incoming_duration.is_some()
                                    && *duration_secs != incoming_duration
                                {
                                    *duration_secs = incoming_duration;
                                    modified = true;
                                }
                            }
                        }
                        if ts_changed {
                            Self::ensure_chronological_timeline_order(&mut tl.items);
                        }
                        return modified;
                    }
                }
            }
        }
        self.upsert_timeline_items(room_id, vec![notice_item], false, None)
    }

    /// Deduplicates call notices in a DM timeline:
    /// - Drops synthetic `:call` `Missed` notices for calls the local user answered.
    /// - Prefers real persisted Matrix `m.notice` call summaries over transient synthetic `:call`
    ///   items covering the same call or timestamp window.
    /// - Merges duplicate synthetic `:call` items sharing the same `notification_event_id`.
    fn reconcile_call_notices_in_timeline(
        items: &mut Vec<TimelineEventItem>,
        answered_ids: &BTreeSet<String>,
    ) -> bool {
        let has_any_call_notice = items
            .iter()
            .any(|it| matches!(it.payload, TimelinePayload::SystemCallNotice { .. }));
        if !has_any_call_notice {
            return false;
        }

        // 1. Collect all real persisted Matrix SystemCallNotice summaries.
        let real_notices: Vec<(CallNoticeKind, u64, Option<u64>, Option<String>)> = items
            .iter()
            .filter_map(|it| {
                if is_synthetic_call_notice_id(&it.event_id) {
                    return None;
                }
                match &it.payload {
                    TimelinePayload::SystemCallNotice {
                        kind,
                        duration_secs,
                        notification_event_id,
                        ..
                    } => Some((
                        *kind,
                        it.timestamp_ms,
                        *duration_secs,
                        notification_event_id.clone(),
                    )),
                    _ => None,
                }
            })
            .collect();

        // 2. Track best synthetic item per `notification_event_id` (highest rank, earliest stable ts).
        let mut best_synth_by_notif: HashMap<String, (u8, u64, String)> = HashMap::new();
        for it in items.iter() {
            if !is_synthetic_call_notice_id(&it.event_id) {
                continue;
            }
            if let TimelinePayload::SystemCallNotice {
                kind,
                notification_event_id: Some(ref notif_id),
                ..
            } = it.payload
            {
                let cand = (call_notice_rank(kind), it.timestamp_ms, it.event_id.clone());
                match best_synth_by_notif.get(notif_id) {
                    Some(prev) => {
                        let better = cand.0 > prev.0
                            || (cand.0 == prev.0 && cand.1 < prev.1)
                            || (cand.0 == prev.0 && cand.1 == prev.1 && cand.2 < prev.2);
                        if better {
                            best_synth_by_notif.insert(notif_id.clone(), cand);
                        }
                    }
                    None => {
                        best_synth_by_notif.insert(notif_id.clone(), cand);
                    }
                }
            }
        }

        let before_len = items.len();
        items.retain(|it| {
            let TimelinePayload::SystemCallNotice {
                kind,
                notification_event_id: ref notif_opt,
                ..
            } = it.payload
            else {
                return true;
            };
            if !is_synthetic_call_notice_id(&it.event_id) {
                return true;
            }
            // Drop synthetic Missed notices for calls the local user answered.
            if kind == CallNoticeKind::Missed
                && notif_opt
                    .as_deref()
                    .is_some_and(|nid| answered_ids.contains(nid))
            {
                return false;
            }
            // Deduplicate multiple synthetic notices pointing at the same notification_event_id.
            if let Some(ref nid) = notif_opt {
                if let Some((_, _, ref best_id)) = best_synth_by_notif.get(nid) {
                    if &it.event_id != best_id {
                        return false;
                    }
                }
            }
            // Prefer real persisted Matrix call summary events over transient synthetic items.
            for (real_kind, real_ts, real_dur, real_notif) in &real_notices {
                if let (Some(a), Some(b)) = (notif_opt.as_deref(), real_notif.as_deref()) {
                    if a == b {
                        return false;
                    }
                }
                if *real_kind == CallNoticeKind::Ended
                    && persisted_ended_covers_call_notice(*real_ts, *real_dur, it.timestamp_ms)
                {
                    return false;
                }
                if call_notice_rank(*real_kind) >= call_notice_rank(kind)
                    && real_ts.abs_diff(it.timestamp_ms) <= 90_000
                {
                    return false;
                }
            }
            true
        });

        items.len() != before_len
    }

    fn upsert_timeline_items(
        &mut self,
        room_id: &str,
        incoming: Vec<TimelineEventItem>,
        prepend_history: bool,
        has_more_back: Option<bool>,
    ) -> bool {
        let is_non_dm = self.is_known_non_dm_room(room_id);
        let incoming: Vec<TimelineEventItem> = if is_non_dm {
            incoming
                .into_iter()
                .filter(|item| !matches!(item.payload, TimelinePayload::SystemCallNotice { .. }))
                .collect()
        } else {
            incoming
        };
        let dm_peer_hint = self
            .rooms
            .iter()
            .find(|r| r.id == room_id && r.is_direct)
            .and_then(|r| {
                let trimmed = r.name.trim();
                (!trimmed.is_empty()).then(|| {
                    r.dm_peer_mxid
                        .as_ref()
                        .map(|mxid| (mxid.clone(), trimmed.to_owned()))
                })?
            });
        let is_active_room = self.active_room_id == room_id;
        let is_new_timeline = !self.timelines.contains_key(room_id);
        if prepend_history && is_active_room && !incoming.is_empty() {
            self.history_browse_rooms.insert(room_id.to_owned());
        }
        let active_cap = if self.history_browse_rooms.contains(room_id) {
            MAX_ACTIVE_HISTORY_BROWSE_ITEMS
        } else {
            MAX_ACTIVE_TIMELINE_ITEMS
        };
        let tl = Self::timeline_or_default_mut_in(&mut self.timelines, room_id);
        let mut changed = false;

        if prepend_history {
            if tl.loading_back {
                tl.loading_back = false;
                changed = true;
            }
            if let Some(more) = has_more_back {
                if tl.has_more_back != more {
                    tl.has_more_back = more;
                    changed = true;
                }
            }

            let mut prepended: Vec<TimelineEventItem> = Vec::new();
            for mut item in incoming {
                Self::apply_pending_edit_if_any(&mut item, &mut tl.pending_edits);
                if let Some(existing) = tl.items.iter_mut().find(|e| e.event_id == item.event_id) {
                    let merged = Self::merge_timeline_item(existing, item);
                    if *existing != merged {
                        *existing = merged;
                        changed = true;
                    }
                } else if let Some(dup) = prepended.iter_mut().find(|e| e.event_id == item.event_id)
                {
                    let merged = Self::merge_timeline_item(dup, item);
                    if *dup != merged {
                        *dup = merged;
                    }
                } else {
                    prepended.push(item);
                    changed = true;
                }
            }
            if !prepended.is_empty() {
                prepended.append(&mut tl.items);
                tl.items = prepended;
            }
        } else {
            if let Some(more) = has_more_back {
                if tl.has_more_back != more {
                    tl.has_more_back = more;
                    changed = true;
                }
            } else if is_new_timeline && !tl.has_more_back {
                // First live/Sliding-Sync hydration for a room without an explicit pagination
                // bound: keep backward history reachable until `/messages` confirms start-of-room.
                tl.has_more_back = true;
                changed = true;
            }
            for mut item in incoming {
                Self::apply_pending_edit_if_any(&mut item, &mut tl.pending_edits);
                if let Some(existing) = tl.items.iter_mut().find(|e| e.event_id == item.event_id) {
                    let merged = Self::merge_timeline_item(existing, item);
                    if *existing != merged {
                        *existing = merged;
                        changed = true;
                    }
                } else {
                    tl.items.push(item);
                    changed = true;
                }
            }
            if is_active_room && tl.items.len() > active_cap {
                let pending_ids: BTreeSet<&str> =
                    tl.pending_edits.keys().map(String::as_str).collect();
                let before = tl.items.len();
                let mut to_drop = before - active_cap;
                let mut dropped = 0usize;
                let mut kept = Vec::with_capacity(before);
                for item in tl.items.drain(..) {
                    let protected = Self::timeline_item_is_optimistic(&item)
                        || pending_ids.contains(item.event_id.as_str());
                    if to_drop > 0 && !protected {
                        to_drop -= 1;
                        dropped += 1;
                        continue;
                    }
                    kept.push(item);
                }
                tl.items = kept;
                if dropped > 0 {
                    tl.has_more_back = true;
                    changed = true;
                }
            }
        }

        if Self::reconcile_call_notices_in_timeline(
            &mut tl.items,
            &self.answered_call_notification_ids,
        ) {
            changed = true;
        }
        if changed {
            Self::ensure_chronological_timeline_order(&mut tl.items);
            Self::backfill_sender_display_names(&mut tl.items, dm_peer_hint.as_ref());
            Self::rebuild_room_relations(&mut tl.items);
        }
        changed
    }

    /// Ensures delivered timeline items remain in strict non-decreasing chronological order
    /// across prepended history batches while keeping optimistic (`Sending`/`Failed`) items at
    /// the tail in their original relative order.
    fn ensure_chronological_timeline_order(items: &mut [TimelineEventItem]) {
        let mut prev_key: Option<(bool, u64)> = None;
        let mut needs_sort = false;
        for item in items.iter() {
            let key = (Self::timeline_item_is_optimistic(item), item.timestamp_ms);
            if let Some(prev) = prev_key {
                if key < prev {
                    needs_sort = true;
                    break;
                }
            }
            prev_key = Some(key);
        }
        if needs_sort {
            items.sort_by_key(|item| {
                let is_opt = Self::timeline_item_is_optimistic(item);
                (is_opt, if is_opt { 0 } else { item.timestamp_ms })
            });
        }
    }

    fn backfill_sender_display_names(
        items: &mut [TimelineEventItem],
        dm_peer_hint: Option<&(String, String)>,
    ) {
        let mut best_by_sender: BTreeMap<String, String> = BTreeMap::new();
        if let Some((peer_mxid, peer_name)) = dm_peer_hint {
            best_by_sender.insert(peer_mxid.clone(), peer_name.clone());
        }
        for item in items.iter() {
            if let Some(name) = item
                .sender_display_name
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                best_by_sender.insert(item.sender.clone(), name.to_owned());
            }
        }
        for item in items.iter_mut() {
            if item.sender_display_name.is_none() {
                if let Some(known) = best_by_sender.get(&item.sender) {
                    item.sender_display_name = Some(known.clone());
                }
            }
        }
    }

    /// Deterministically refreshes reply snippets and recomputes `ThreadSummary`
    /// counters across a room's cached timeline items.
    fn rebuild_room_relations(items: &mut [TimelineEventItem]) {
        let lookup: BTreeMap<String, (String, Option<String>, String)> = items
            .iter()
            .map(|i| {
                (
                    i.event_id.clone(),
                    (
                        i.sender.clone(),
                        i.sender_display_name.clone(),
                        i.payload.short_snippet(),
                    ),
                )
            })
            .collect();

        #[allow(clippy::type_complexity)]
        let mut thread_stats: BTreeMap<
            String,
            (usize, Option<String>, Option<String>, Option<String>),
        > = BTreeMap::new();

        for item in items.iter_mut() {
            if let Some(ref mut reply) = item.in_reply_to {
                if let Some((orig_sender, orig_display_name, orig_snippet)) =
                    lookup.get(&reply.target_event_id)
                {
                    reply.sender = Some(orig_sender.clone());
                    reply.sender_display_name = orig_display_name.clone();
                    reply.snippet = orig_snippet.clone();
                }
            }

            if let Some(ref root_id) = item.thread_root_id {
                let entry = thread_stats
                    .entry(root_id.clone())
                    .or_insert((0, None, None, None));
                entry.0 += 1;
                entry.1 = Some(item.sender.clone());
                entry.2 = item.sender_display_name.clone();
                entry.3 = Some(item.payload.short_snippet());
            }
        }

        for item in items.iter_mut() {
            if let Some((count, latest_sender, latest_display_name, latest_snippet)) =
                thread_stats.remove(&item.event_id)
            {
                item.thread_summary = Some(ThreadSummary {
                    root_event_id: item.event_id.clone(),
                    reply_count: count,
                    latest_reply_sender: latest_sender,
                    latest_reply_sender_display_name: latest_display_name,
                    latest_reply_snippet: latest_snippet,
                });
            } else {
                item.thread_summary = None;
            }
        }
    }
}

/// Extracts the server name portion (`server[:port]`) from a Matrix room or space ID (`!id:server`).
fn matrix_id_server_name(id: &str) -> Option<String> {
    let (_, server) = id.split_once(':')?;
    let trimmed = server.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_owned())
    }
}

/// Trims, skips empty entries, and deduplicates `via` server names preserving first-seen order.
fn merge_via_lists(primary: Vec<String>, secondary: Vec<String>) -> Vec<String> {
    let mut out = Vec::with_capacity(primary.len() + secondary.len());
    let mut seen = BTreeSet::new();
    for raw in primary.into_iter().chain(secondary) {
        let trimmed = raw.trim();
        if !trimmed.is_empty() && seen.insert(trimmed.to_owned()) {
            out.push(trimmed.to_owned());
        }
    }
    out
}

/// Merges two [`SpaceChildPreview`] records for the same `(space_id, room_id)`, preferring
/// richer metadata (non-ID fallback name, non-empty topic, voice flag, combined `via`, member count).
fn merge_space_child_preview(
    existing: SpaceChildPreview,
    incoming: SpaceChildPreview,
    space_id: &str,
) -> SpaceChildPreview {
    let room_id = incoming.room_id.trim().to_owned();
    let incoming_name = incoming.name.trim();
    let existing_name = existing.name.trim();
    let name = if !incoming_name.is_empty() && incoming_name != room_id {
        incoming_name.to_owned()
    } else if !existing_name.is_empty() && existing_name != room_id {
        existing_name.to_owned()
    } else if !incoming_name.is_empty() {
        incoming_name.to_owned()
    } else if !existing_name.is_empty() {
        existing_name.to_owned()
    } else {
        room_id.clone()
    };
    let topic = if !incoming.topic.trim().is_empty() {
        incoming.topic
    } else {
        existing.topic
    };
    SpaceChildPreview {
        room_id,
        space_id: space_id.to_owned(),
        name,
        topic,
        is_voice: incoming.is_voice || existing.is_voice,
        via: merge_via_lists(incoming.via, existing.via),
        member_count: incoming.member_count.or(existing.member_count),
        join_rule: incoming.join_rule.or(existing.join_rule),
    }
}

/// Filters out joined/invited rooms, deduplicates & merges previews by `room_id`,
/// and sorts deterministically by `name` then `room_id`.
fn normalize_space_unjoined_previews(
    space_id: &str,
    previews: impl IntoIterator<Item = SpaceChildPreview>,
    excluded_room_ids: &BTreeSet<&str>,
) -> Vec<SpaceChildPreview> {
    let mut by_room_id: BTreeMap<String, SpaceChildPreview> = BTreeMap::new();
    for mut preview in previews {
        let trimmed_room_id = preview.room_id.trim().to_owned();
        if trimmed_room_id.is_empty()
            || trimmed_room_id == space_id
            || excluded_room_ids.contains(trimmed_room_id.as_str())
        {
            continue;
        }
        preview.room_id = trimmed_room_id.clone();
        preview.space_id = space_id.to_owned();
        preview.via = merge_via_lists(preview.via, Vec::new());
        if preview.name.trim().is_empty() {
            preview.name = trimmed_room_id.clone();
        }
        if let Some(existing) = by_room_id.remove(&trimmed_room_id) {
            let merged = merge_space_child_preview(existing, preview, space_id);
            by_room_id.insert(trimmed_room_id, merged);
        } else {
            by_room_id.insert(trimmed_room_id, preview);
        }
    }
    let mut out: Vec<SpaceChildPreview> = by_room_id.into_values().collect();
    out.sort_by(|a, b| a.name.cmp(&b.name).then_with(|| a.room_id.cmp(&b.room_id)));
    out
}

/// Repairs a newly created channel's Space linkage when a stale sync snapshot temporarily placed it
/// in `SYNTHETIC_DM_SPACE_ID` instead of its parent `space_id`.
fn repair_room_space_assignment(
    spaces: &mut [SpaceItem],
    rooms: &mut [RoomItem],
    room_id: &str,
    space_id: &str,
) {
    if space_id.is_empty()
        || space_id == SYNTHETIC_DM_SPACE_ID
        || !spaces
            .iter()
            .any(|s| s.id == space_id && !s.is_synthetic_dm_bucket)
    {
        return;
    }
    let Some(room) = rooms.iter_mut().find(|r| r.id == room_id) else {
        return;
    };
    if room.space_id.is_empty() || room.space_id == SYNTHETIC_DM_SPACE_ID {
        room.space_id = space_id.to_owned();
        if let Some(dm_bucket) = spaces
            .iter_mut()
            .find(|s| s.is_synthetic_dm_bucket || s.id == SYNTHETIC_DM_SPACE_ID)
        {
            dm_bucket.child_room_ids.retain(|id| id != room_id);
        }
        if let Some(space) = spaces.iter_mut().find(|s| s.id == space_id) {
            if !space.child_room_ids.iter().any(|id| id == room_id) {
                space.child_room_ids.push(room_id.to_owned());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{collections::BTreeMap, path::PathBuf, sync::Arc};

    use crate::{
        domain::{
            AccountDeviceItem, AccountProfileSnapshot, ActiveVerificationState, AttachmentMeta,
            AuthState, DeliveryState, DmPeerStatus, E2eeBannerState, HomeserverAuthDiscovery,
            LayoutMode, RecoveryState, RecoveryStateKind, RecoveryStatusSnapshot, ReplyPreview,
            RoomHistoryVisibility, RoomItem, RoomJoinRuleMode, RoomKind, RoomNotificationMode,
            RoomPowerLevelsPolicy, RoomSettingsSnapshot, SasEmoji, SessionMeta, SpaceChannelKind,
            SpaceChildPreview, SpaceItem, SpaceSettingsSnapshot, SyncLifecycle, TimelineEventItem,
            TimelinePayload, TypingUser, VerificationPhase, VerificationSession, VerificationStage,
            SYNTHETIC_DM_SPACE_ID,
        },
        protocol::{BackendEffect, BackendEvent, CoreCommand, CoreEvent},
        soundboard_pack::{SoundboardClipEntry, SoundboardPack},
        state::{
            compute_next_call_expiry_wakeup, select_stale_self_call_member_rooms, ActiveCallMember,
            AppState, MAX_STARTUP_SELF_ZOMBIE_RETRACTIONS, MIN_CALL_EXPIRY_WAKEUP_DELAY_MS,
        },
    };

    #[test]
    fn soundboard_upload_remove_and_room_event_reducers() {
        let mut state = AppState::offline_shell();

        // Invalid shortcode emits scope = "soundboard" error without BackendEffect.
        let bad_sc = state.reduce_command(CoreCommand::UploadSoundboardClip {
            target_id: "room-studio-voice".to_owned(),
            state_key: "".to_owned(),
            pack_display_name: None,
            shortcode: "bad:name".to_owned(),
            body: None,
            mime_type: "audio/ogg".to_owned(),
            duration_ms: Some(500),
            bytes: Arc::from(*b"OggS1234"),
        });
        assert!(bad_sc.effects.is_empty());
        assert!(matches!(
            bad_sc.edge_events.as_slice(),
            [CoreEvent::ErrorOccurred { scope, .. }] if scope == "soundboard"
        ));

        // Invalid MIME rejected.
        let bad_mime = state.reduce_command(CoreCommand::UploadSoundboardClip {
            target_id: "room-studio-voice".to_owned(),
            state_key: "".to_owned(),
            pack_display_name: None,
            shortcode: "airhorn".to_owned(),
            body: None,
            mime_type: "image/png".to_owned(),
            duration_ms: None,
            bytes: Arc::from(*b"1234"),
        });
        assert!(bad_mime.effects.is_empty());

        // Valid upload produces UploadAndPutSoundboardClip.
        let ok_up = state.reduce_command(CoreCommand::UploadSoundboardClip {
            target_id: "room-studio-voice".to_owned(),
            state_key: "".to_owned(),
            pack_display_name: Some("Studio SFX".to_owned()),
            shortcode: "airhorn".to_owned(),
            body: Some("Airhorn".to_owned()),
            mime_type: "audio/wav".to_owned(),
            duration_ms: Some(900),
            bytes: Arc::from(*b"RIFF1234WAVE"),
        });
        assert!(matches!(
            ok_up.effects.as_slice(),
            [BackendEffect::UploadAndPutSoundboardClip { shortcode, .. }] if shortcode == "airhorn"
        ));

        // Incoming RoomSoundboardUpdated populates resolved clips.
        let mut sounds = BTreeMap::new();
        sounds.insert(
            "airhorn".to_owned(),
            SoundboardClipEntry {
                shortcode: "airhorn".to_owned(),
                mxc_uri: "mxc://hs/horn".to_owned(),
                body: Some("Airhorn".to_owned()),
                mime_type: Some("audio/wav".to_owned()),
                size_bytes: Some(12),
                duration_ms: Some(900),
            },
        );
        let ev_out = state.reduce_backend_event(BackendEvent::RoomSoundboardUpdated {
            room_id: "room-studio-voice".to_owned(),
            state_key: "".to_owned(),
            pack: Some(SoundboardPack {
                state_key: "".to_owned(),
                display_name: Some("Studio SFX".to_owned()),
                attribution: None,
                sounds,
            }),
        });
        assert!(ev_out.state_changed);
        assert!(state
            .resolved_soundboard_for_room("room-studio-voice")
            .clips
            .contains_key("airhorn"));

        // Removing only clip emits PutRoomSoundboard with pack: None.
        let rm = state.reduce_command(CoreCommand::RemoveSoundboardClip {
            target_id: "room-studio-voice".to_owned(),
            state_key: "".to_owned(),
            shortcode: "airhorn".to_owned(),
        });
        assert!(matches!(
            rm.effects.as_slice(),
            [BackendEffect::PutRoomSoundboard { pack: None, .. }]
        ));
    }

    fn sample_msg(event_id: &str, room_id: &str, sender: &str, body: &str) -> TimelineEventItem {
        TimelineEventItem {
            event_id: event_id.to_owned(),
            room_id: room_id.to_owned(),
            sender: sender.to_owned(),
            sender_display_name: None,
            timestamp_ms: 1_700_000_000_000,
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

    #[test]
    fn default_offline_shell_matches_spec_defaults() {
        let state = AppState::default();
        assert_eq!(state.layout, LayoutMode::LayoutA);
        assert_eq!(state.e2ee, E2eeBannerState::Offline);
        assert_eq!(state.e2ee.tag(), "[E2EE: OFFLINE]");
        assert!(state.system.minimize_to_tray_on_close);
        assert!(state.system.desktop_notifications);
        assert!(state.right_chat_drawer_open);
    }

    #[test]
    fn layout_and_system_toggles_reduce_deterministically() {
        let mut state = AppState::default();
        assert!(
            !state
                .reduce_command(CoreCommand::SetLayout(LayoutMode::LayoutA))
                .state_changed
        );

        assert!(
            state
                .reduce_command(CoreCommand::SetLayout(LayoutMode::LayoutB))
                .state_changed
        );
        assert_eq!(state.layout, LayoutMode::LayoutB);

        assert!(
            state
                .reduce_command(CoreCommand::SetMinimizeToTray(false))
                .state_changed
        );
        assert!(!state.system.minimize_to_tray_on_close);

        assert!(
            state
                .reduce_command(CoreCommand::SetMinimizeToTray(true))
                .state_changed
        );
        assert!(state.system.minimize_to_tray_on_close);

        assert!(
            state
                .reduce_command(CoreCommand::SetDesktopNotifications(false))
                .state_changed
        );
        assert!(!state.system.desktop_notifications);
    }

    #[test]
    fn auth_and_sas_verification_drive_honest_e2ee_banner() {
        let mut state = AppState::empty_logged_out();
        assert_eq!(state.e2ee, E2eeBannerState::Offline);

        let login_out = state.reduce_command(CoreCommand::Login {
            homeserver_url: "http://localhost:8008".to_owned(),
            username: "alice".to_owned(),
            password: crate::domain::SecretString::new("secret"),
            store_dir: PathBuf::from("/tmp/alice"),
            store_passphrase: crate::domain::SecretString::new("pass"),
        });
        assert!(login_out.state_changed);
        assert!(matches!(
            login_out.effects.as_slice(),
            [BackendEffect::Login { .. }]
        ));
        assert!(matches!(state.auth, AuthState::Authenticating { .. }));
        assert_eq!(state.e2ee, E2eeBannerState::Offline);

        // Session established -> Unverified until cross-signing / SAS completes
        state.reduce_backend_event(BackendEvent::SessionEstablished(SessionMeta {
            homeserver_url: "http://localhost:8008".to_owned(),
            user_id: "@alice:localhost:8008".to_owned(),
            device_id: "ALICEDEV".to_owned(),
            cross_signing_ready: true,
        }));
        assert_eq!(state.e2ee, E2eeBannerState::Unverified);

        // SAS KeysExchanged with 7 emojis & 3 decimals
        let emoji = SasEmoji {
            symbol: "🦀".to_owned(),
            description: "Crab".to_owned(),
        };
        state.reduce_backend_event(BackendEvent::VerificationUpdated(VerificationSession {
            flow_id: "flow-1".to_owned(),
            other_user_id: "@bob:localhost:8008".to_owned(),
            other_device_id: Some("BOBDEV".to_owned()),
            stage: VerificationStage::KeysExchanged {
                emojis: Some(Box::new(std::array::from_fn(|_| emoji.clone()))),
                decimals: (1024, 2048, 4096),
            },
        }));
        assert_eq!(state.e2ee, E2eeBannerState::Unverified);

        let confirm_out = state.reduce_command(CoreCommand::ConfirmSas {
            flow_id: "flow-1".to_owned(),
        });
        assert!(confirm_out.state_changed);
        assert_eq!(
            state.verification.as_ref().map(|v| &v.stage),
            Some(&VerificationStage::ConfirmedWaitingPeer)
        );

        // Verification Done -> E2EE banner transitions to [E2EE: VERIFIED]
        state.reduce_backend_event(BackendEvent::VerificationUpdated(VerificationSession {
            flow_id: "flow-1".to_owned(),
            other_user_id: "@bob:localhost:8008".to_owned(),
            other_device_id: Some("BOBDEV".to_owned()),
            stage: VerificationStage::Done,
        }));
        assert_eq!(state.e2ee, E2eeBannerState::Verified);
        assert_eq!(state.e2ee.tag(), "[E2EE: VERIFIED]");

        // Logout resets back to Offline while preserving layout
        state.reduce_command(CoreCommand::SetLayout(LayoutMode::LayoutC));
        state.reduce_backend_event(BackendEvent::LoggedOut);
        assert_eq!(state.e2ee, E2eeBannerState::Offline);
        assert_eq!(state.layout, LayoutMode::LayoutC);
    }

    #[test]
    fn e2ee_banner_is_room_aware_and_never_verified_in_unencrypted_room() {
        let mut state = AppState::empty_logged_out();
        assert_eq!(E2eeBannerState::Unencrypted.tag(), "[E2EE: NONE]");

        // 1. Authenticate -> logged in with no rooms yet is [E2EE: UNVERIFIED]
        state.reduce_backend_event(BackendEvent::SessionEstablished(SessionMeta {
            homeserver_url: "http://localhost:8008".to_owned(),
            user_id: "@alice:localhost:8008".to_owned(),
            device_id: "ALICEDEV".to_owned(),
            cross_signing_ready: true,
        }));
        assert_eq!(state.e2ee, E2eeBannerState::Unverified);

        // 2. Topology loads: Space 1 starts with an UNENCRYPTED room; Space 2 has an ENCRYPTED room.
        let spaces = vec![
            SpaceItem {
                id: "!space-plain:localhost".to_owned(),
                code: "PL".to_owned(),
                name: "Plain Space".to_owned(),
                child_room_ids: vec!["!plain:localhost".to_owned()],
                is_synthetic_dm_bucket: false,
            },
            SpaceItem {
                id: "!space-sec:localhost".to_owned(),
                code: "SC".to_owned(),
                name: "Secure Space".to_owned(),
                child_room_ids: vec!["!secret:localhost".to_owned()],
                is_synthetic_dm_bucket: false,
            },
        ];
        let rooms = vec![
            RoomItem {
                id: "!plain:localhost".to_owned(),
                space_id: "!space-plain:localhost".to_owned(),
                name: "public-lobby".to_owned(),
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
                id: "!secret:localhost".to_owned(),
                space_id: "!space-sec:localhost".to_owned(),
                name: "vault".to_owned(),
                topic: String::new(),
                kind: RoomKind::Text,
                is_direct: false,
                dm_peer_mxid: None,
                is_encrypted: true,
                is_invited: false,
                unread_count: 0,
                active_participants: 0,
                last_activity_ts: None,
            },
        ];
        state.reduce_backend_event(BackendEvent::TopologyUpdated {
            spaces: spaces.clone(),
            rooms: rooms.clone(),
            space_topics: BTreeMap::new(),
            space_unjoined_rooms: BTreeMap::new(),
            dm_peer_statuses: BTreeMap::new(),
        });
        assert_eq!(state.active_space_id, SYNTHETIC_DM_SPACE_ID);
        assert!(state.active_room_id.is_empty());

        // Explicitly select the unencrypted room; banner drops to [E2EE: NONE].
        let to_plain = state.reduce_command(CoreCommand::SelectRoom("!plain:localhost".to_owned()));
        assert!(to_plain.state_changed);
        assert_eq!(state.active_room_id, "!plain:localhost");
        assert_eq!(state.e2ee, E2eeBannerState::Unencrypted);
        assert_eq!(state.e2ee.tag(), "[E2EE: NONE]");

        // 3. Complete SAS + cross-signing verification while still focused on the UNENCRYPTED room:
        //    `session_verified` becomes true, but active room banner MUST NEVER claim [E2EE: VERIFIED].
        state.reduce_backend_event(BackendEvent::VerificationUpdated(VerificationSession {
            flow_id: "flow-plain".to_owned(),
            other_user_id: "@bob:localhost:8008".to_owned(),
            other_device_id: Some("BOBDEV".to_owned()),
            stage: VerificationStage::Done,
        }));
        state.reduce_backend_event(BackendEvent::EncryptionStatusChanged {
            cross_signing_ready: true,
            verified: true,
        });
        assert!(state.session_verified);
        assert_eq!(state.e2ee, E2eeBannerState::Unencrypted);
        assert_eq!(state.e2ee.tag(), "[E2EE: NONE]");

        // 4. Switching into encrypted room via SelectRoom unlocks [E2EE: VERIFIED]
        let to_secret =
            state.reduce_command(CoreCommand::SelectRoom("!secret:localhost".to_owned()));
        assert!(to_secret.state_changed);
        assert_eq!(state.e2ee, E2eeBannerState::Verified);
        assert_eq!(state.e2ee.tag(), "[E2EE: VERIFIED]");

        // 5. Switching Space via SelectSpace does not auto-select a different room; selecting
        //    the unencrypted room explicitly immediately drops back to [E2EE: NONE].
        let to_plain_space = state.reduce_command(CoreCommand::SelectSpace(
            "!space-plain:localhost".to_owned(),
        ));
        assert!(to_plain_space.state_changed);
        assert_eq!(state.active_space_id, "!space-plain:localhost");
        assert_eq!(state.active_room_id, "!secret:localhost");

        state.reduce_command(CoreCommand::SelectRoom("!plain:localhost".to_owned()));
        assert_eq!(state.active_room_id, "!plain:localhost");
        assert_eq!(state.e2ee, E2eeBannerState::Unencrypted);

        // 6. Selecting encrypted room and then downgrading active room encryption via TopologyUpdated
        state.reduce_command(CoreCommand::SelectRoom("!secret:localhost".to_owned()));
        assert_eq!(state.e2ee, E2eeBannerState::Verified);

        let mut downgraded_rooms = rooms;
        downgraded_rooms[1].is_encrypted = false;
        state.reduce_backend_event(BackendEvent::TopologyUpdated {
            spaces,
            rooms: downgraded_rooms,
            space_topics: BTreeMap::new(),
            space_unjoined_rooms: BTreeMap::new(),
            dm_peer_statuses: BTreeMap::new(),
        });
        assert_eq!(state.active_room_id, "!secret:localhost");
        assert_eq!(state.e2ee, E2eeBannerState::Unencrypted);
        assert_eq!(state.e2ee.tag(), "[E2EE: NONE]");
    }

    #[test]
    fn topology_groups_unparented_rooms_into_synthetic_dm_space() {
        let mut state = AppState::empty_logged_out();
        let spaces = vec![SpaceItem {
            id: "!space1:localhost".to_owned(),
            code: "HQ".to_owned(),
            name: "HQ Space".to_owned(),
            child_room_ids: vec!["!general:localhost".to_owned()],
            is_synthetic_dm_bucket: false,
        }];
        let rooms = vec![
            RoomItem {
                id: "!general:localhost".to_owned(),
                space_id: "!space1:localhost".to_owned(),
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
            },
            RoomItem {
                id: "!dm_bob:localhost".to_owned(),
                space_id: String::new(),
                name: "bob".to_owned(),
                topic: String::new(),
                kind: RoomKind::Text,
                is_direct: true,
                dm_peer_mxid: Some("@bob:localhost".to_owned()),
                is_encrypted: true,
                is_invited: false,
                unread_count: 2,
                active_participants: 2,
                last_activity_ts: None,
            },
        ];

        let out = state.reduce_backend_event(BackendEvent::TopologyUpdated {
            spaces,
            rooms,
            space_topics: BTreeMap::new(),
            space_unjoined_rooms: BTreeMap::new(),
            dm_peer_statuses: BTreeMap::new(),
        });
        assert!(out.state_changed);
        assert_eq!(state.spaces.len(), 2);
        assert_eq!(state.spaces[0].id, SYNTHETIC_DM_SPACE_ID);
        assert!(state.spaces[0].is_synthetic_dm_bucket);
        assert_eq!(state.spaces[1].id, "!space1:localhost");
        assert_eq!(state.active_space_id, SYNTHETIC_DM_SPACE_ID);
        assert!(state.active_room_id.is_empty());
        assert!(state.active_room().is_none());

        // Selecting the DM room switches active_space_id to SYNTHETIC_DM_SPACE_ID and clears unread_count
        state.reduce_command(CoreCommand::SelectRoom("!dm_bob:localhost".to_owned()));
        assert_eq!(state.active_space_id, SYNTHETIC_DM_SPACE_ID);
        assert_eq!(state.active_room_id, "!dm_bob:localhost");
        assert_eq!(state.active_room().unwrap().unread_count, 0);
    }

    #[test]
    fn optimistic_echo_replies_threads_reactions_and_redactions_reduce_cleanly() {
        let mut state = AppState::empty_logged_out();
        state.auth = AuthState::LoggedIn(SessionMeta {
            homeserver_url: "http://localhost:8008".to_owned(),
            user_id: "@alice:localhost:8008".to_owned(),
            device_id: "DEV1".to_owned(),
            cross_signing_ready: true,
        });
        state.active_room_id = "!room:localhost".to_owned();

        // 1. Optimistic send -> server delivery reconciliation
        state.reduce_command(CoreCommand::SendMessage {
            room_id: "!room:localhost".to_owned(),
            client_txn_id: "txn-001".to_owned(),
            body: "Root message".to_owned(),
            reply_to_event_id: None,
            thread_root_event_id: None,
        });
        assert_eq!(state.visible_timeline_for_active_room().len(), 1);
        assert!(matches!(
            state.visible_timeline_for_active_room()[0].delivery,
            DeliveryState::Sending { .. }
        ));

        state.reduce_backend_event(BackendEvent::MessageDelivered {
            room_id: "!room:localhost".to_owned(),
            client_txn_id: "txn-001".to_owned(),
            event_id: "$ev_root".to_owned(),
        });
        assert_eq!(
            state.visible_timeline_for_active_room()[0].event_id,
            "$ev_root"
        );
        assert_eq!(
            state.visible_timeline_for_active_room()[0].delivery,
            DeliveryState::Sent
        );

        // 2. Reply & Thread reply arrive via TimelineDiff
        let mut reply_item = sample_msg(
            "$ev_reply",
            "!room:localhost",
            "@bob:localhost:8008",
            "Inline reply",
        );
        reply_item.in_reply_to = Some(ReplyPreview {
            target_event_id: "$ev_root".to_owned(),
            sender: None,
            sender_display_name: None,
            snippet: String::new(),
        });

        let mut thread_item = sample_msg(
            "$ev_thread_1",
            "!room:localhost",
            "@bob:localhost:8008",
            "Thread response #1",
        );
        thread_item.thread_root_id = Some("$ev_root".to_owned());

        state.reduce_backend_event(BackendEvent::TimelineDiff {
            room_id: "!room:localhost".to_owned(),
            items: vec![reply_item, thread_item],
            prepend_history: false,
            has_more_back: Some(false),
        });

        // Main timeline hides thread replies (shows $ev_root + $ev_reply) and populates ThreadSummary + ReplyPreview!
        let main_view = state.visible_timeline_for_active_room();
        assert_eq!(main_view.len(), 2);
        assert_eq!(
            main_view[0].thread_summary.as_ref().map(|t| t.reply_count),
            Some(1)
        );
        assert_eq!(
            main_view[1]
                .in_reply_to
                .as_ref()
                .map(|r| r.snippet.as_str()),
            Some("Root message")
        );

        // Focusing the thread shows $ev_root + $ev_thread_1
        state.reduce_command(CoreCommand::SelectThread(Some("$ev_root".to_owned())));
        let thread_view = state.visible_timeline_for_active_room();
        assert_eq!(thread_view.len(), 2);
        assert_eq!(thread_view[1].event_id, "$ev_thread_1");
        state.reduce_command(CoreCommand::SelectThread(None));

        // 3. Reactions upsert & remove deterministically
        state.reduce_backend_event(BackendEvent::ReactionUpserted {
            room_id: "!room:localhost".to_owned(),
            target_event_id: "$ev_root".to_owned(),
            sender: "@bob:localhost:8008".to_owned(),
            key: "+1".to_owned(),
        });
        state.reduce_backend_event(BackendEvent::ReactionUpserted {
            room_id: "!room:localhost".to_owned(),
            target_event_id: "$ev_root".to_owned(),
            sender: "@alice:localhost:8008".to_owned(),
            key: "+1".to_owned(),
        });
        assert_eq!(
            state.visible_timeline_for_active_room()[0].reactions[0]
                .senders
                .len(),
            2
        );

        state.reduce_backend_event(BackendEvent::ReactionRemoved {
            room_id: "!room:localhost".to_owned(),
            target_event_id: "$ev_root".to_owned(),
            sender: "@bob:localhost:8008".to_owned(),
            key: "+1".to_owned(),
        });
        assert_eq!(
            state.visible_timeline_for_active_room()[0].reactions[0]
                .senders
                .len(),
            1
        );

        // 4. Redaction scrubs body and reactions
        state.reduce_backend_event(BackendEvent::EventRedacted {
            room_id: "!room:localhost".to_owned(),
            target_event_id: "$ev_root".to_owned(),
        });
        assert_eq!(
            state.visible_timeline_for_active_room()[0].payload,
            TimelinePayload::Redacted
        );
        assert!(state.visible_timeline_for_active_room()[0]
            .reactions
            .is_empty());
    }

    #[test]
    fn attachment_decryption_and_desktop_notifications_emit_edge_events() {
        let mut state = AppState::empty_logged_out();
        state.auth = AuthState::LoggedIn(SessionMeta {
            homeserver_url: "http://localhost:8008".to_owned(),
            user_id: "@alice:localhost:8008".to_owned(),
            device_id: "DEV1".to_owned(),
            cross_signing_ready: true,
        });
        state.sync = SyncLifecycle::Syncing;

        let mut file_item = sample_msg("$ev_file", "!room:localhost", "@bob:localhost:8008", "");
        file_item.payload = TimelinePayload::Attachment(AttachmentMeta {
            filename: "spec.pdf".to_owned(),
            mime_type: "application/pdf".to_owned(),
            size_bytes: Some(4),
            is_encrypted: true,
            width: None,
            height: None,
        });

        // Notifications enabled -> emits DesktopNotification for Bob's message
        let diff_out = state.reduce_backend_event(BackendEvent::TimelineDiff {
            room_id: "!room:localhost".to_owned(),
            items: vec![file_item],
            prepend_history: false,
            has_more_back: None,
        });
        assert_eq!(diff_out.edge_events.len(), 1);
        assert!(matches!(
            &diff_out.edge_events[0],
            CoreEvent::DesktopNotification { sender, .. } if sender == "@bob:localhost:8008"
        ));

        // Notifications disabled -> zero DesktopNotification events
        state.system.desktop_notifications = false;
        let diff_out_silent = state.reduce_backend_event(BackendEvent::TimelineDiff {
            room_id: "!room:localhost".to_owned(),
            items: vec![sample_msg(
                "$ev_2",
                "!room:localhost",
                "@bob:localhost:8008",
                "Quiet ping",
            )],
            prepend_history: false,
            has_more_back: None,
        });
        assert!(diff_out_silent.edge_events.is_empty());

        // Decrypted attachment bytes emit CoreEvent::AttachmentDownloaded without mutating AppState
        let raw_bytes: Arc<[u8]> = Arc::from([0x25_u8, 0x50, 0x44, 0x46]);
        let dl_out = state.reduce_backend_event(BackendEvent::AttachmentDecrypted {
            room_id: "!room:localhost".to_owned(),
            event_id: "$ev_file".to_owned(),
            filename: "spec.pdf".to_owned(),
            mime_type: "application/pdf".to_owned(),
            data: Arc::clone(&raw_bytes),
        });
        assert!(!dl_out.state_changed);
        assert_eq!(
            dl_out.edge_events,
            vec![CoreEvent::AttachmentDownloaded {
                room_id: "!room:localhost".to_owned(),
                event_id: "$ev_file".to_owned(),
                filename: "spec.pdf".to_owned(),
                mime_type: "application/pdf".to_owned(),
                data: raw_bytes,
            }]
        );
    }

    #[test]
    fn restore_session_transitions_and_recovers_on_auth_failed() {
        let mut state = AppState::empty_logged_out();
        let out = state.reduce_command(CoreCommand::RestoreSession {
            store_dir: PathBuf::from("/tmp/restore"),
            store_passphrase: crate::domain::SecretString::new("secret"),
        });
        assert!(out.state_changed);
        assert!(matches!(state.auth, AuthState::Authenticating { .. }));
        assert_eq!(state.sync, SyncLifecycle::Connecting);
        assert_eq!(state.e2ee, E2eeBannerState::Offline);

        let fail_out = state.reduce_backend_event(BackendEvent::AuthFailed {
            homeserver_url: String::new(),
            username: String::new(),
            reason: "corrupt session".to_owned(),
        });
        assert!(fail_out.state_changed);
        assert!(matches!(state.auth, AuthState::Failed { .. }));
        assert_eq!(state.sync, SyncLifecycle::Offline);
        assert_eq!(state.last_error.as_deref(), Some("corrupt session"));
    }

    #[test]
    fn main_and_thread_timelines_partition_simultaneously() {
        let mut state = AppState::empty_logged_out();
        state.active_room_id = "!room:localhost".to_owned();
        let root = sample_msg("$root", "!room:localhost", "@alice:localhost", "Root post");
        let mut reply = sample_msg(
            "$reply",
            "!room:localhost",
            "@bob:localhost",
            "Thread reply",
        );
        reply.thread_root_id = Some("$root".to_owned());

        state.reduce_backend_event(BackendEvent::TimelineDiff {
            room_id: "!room:localhost".to_owned(),
            items: vec![root, reply],
            prepend_history: false,
            has_more_back: Some(false),
        });
        state.reduce_command(CoreCommand::SelectThread(Some("$root".to_owned())));

        let main_items = state.main_timeline_for_active_room();
        assert_eq!(main_items.len(), 1);
        assert_eq!(main_items[0].event_id, "$root");

        let thread_items = state.thread_timeline_for_active_room();
        assert_eq!(thread_items.len(), 2);
        assert_eq!(thread_items[0].event_id, "$root");
        assert_eq!(thread_items[1].event_id, "$reply");
    }

    #[test]
    fn create_room_leave_room_wipe_ram_and_room_entered_reduce_cleanly() {
        let mut state = AppState::empty_logged_out();
        let create_out = state.reduce_command(CoreCommand::CreateRoom {
            name: "Dev Room".to_owned(),
            topic: None,
            parent_space_id: None,
            kind: RoomKind::Text,
            encrypted: false,
            is_direct: false,
            invite_user_ids: vec!["@bob:localhost:8008".to_owned()],
        });
        assert_eq!(
            create_out.effects,
            vec![BackendEffect::CreateRoom {
                name: "Dev Room".to_owned(),
                topic: None,
                parent_space_id: None,
                kind: RoomKind::Text,
                encrypted: false,
                is_direct: false,
                invite_user_ids: vec!["@bob:localhost:8008".to_owned()],
            }]
        );

        let leave_out = state.reduce_command(CoreCommand::LeaveRoom {
            room_id: "!inv:localhost:8008".to_owned(),
        });
        assert_eq!(
            leave_out.effects,
            vec![BackendEffect::LeaveRoom {
                room_id: "!inv:localhost:8008".to_owned(),
            }]
        );

        let wipe_out = state.reduce_command(CoreCommand::WipePrivateRamCache);
        assert_eq!(wipe_out.effects, vec![BackendEffect::WipePrivateRamCache]);

        let tray_trim_out = state.reduce_command(CoreCommand::TrimForTray);
        assert_eq!(tray_trim_out.effects, vec![BackendEffect::TrimForTray]);
        assert!(!tray_trim_out.state_changed);

        state.spaces = Arc::new(vec![SpaceItem {
            id: "sp1".to_owned(),
            name: "Space".to_owned(),
            code: "SP".to_owned(),
            child_room_ids: vec!["!r1:hs".to_owned(), "!r2:hs".to_owned()],
            is_synthetic_dm_bucket: false,
        }]);
        state.rooms = Arc::new(vec![
            RoomItem {
                id: "!r1:hs".to_owned(),
                space_id: "sp1".to_owned(),
                name: "one".to_owned(),
                topic: String::new(),
                kind: RoomKind::Text,
                unread_count: 0,
                active_participants: 0,
                is_encrypted: true,
                is_invited: false,
                is_direct: false,
                dm_peer_mxid: None,
                last_activity_ts: None,
            },
            RoomItem {
                id: "!r2:hs".to_owned(),
                space_id: "sp1".to_owned(),
                name: "two".to_owned(),
                topic: String::new(),
                kind: RoomKind::Text,
                unread_count: 2,
                active_participants: 0,
                is_encrypted: false,
                is_invited: false,
                is_direct: false,
                dm_peer_mxid: None,
                last_activity_ts: None,
            },
        ]);
        state.active_space_id = "sp1".to_owned();
        state.active_room_id = "!r1:hs".to_owned();

        let entered = state.reduce_backend_event(BackendEvent::RoomEntered {
            room_id: "!r2:hs".to_owned(),
        });
        assert!(entered.state_changed);
        assert_eq!(state.active_room_id, "!r2:hs");
        assert_eq!(state.rooms[1].unread_count, 0);
    }

    #[test]
    fn oauth_discovery_browser_cancel_and_session_expired_transitions() {
        let mut state = AppState::empty_logged_out();
        let disc_cmd = state.reduce_command(CoreCommand::DiscoverHomeserverAuth {
            homeserver_input: "matrix.org".to_owned(),
        });
        assert!(disc_cmd.state_changed);
        assert!(matches!(
            state.auth,
            AuthState::Discovering { ref homeserver_input } if homeserver_input == "matrix.org"
        ));

        let disc_evt = state.reduce_backend_event(BackendEvent::HomeserverDiscovered(
            HomeserverAuthDiscovery {
                input: "matrix.org".to_owned(),
                resolved_homeserver_url: "https://matrix-client.matrix.org".to_owned(),
                oauth_supported: true,
                oauth_issuer: Some("https://account.matrix.org".to_owned()),
                oauth_create_account_supported: true,
                account_management_url: Some("https://account.matrix.org/account".to_owned()),
                password_supported: false,
            },
        ));
        assert!(disc_evt.state_changed);
        assert!(matches!(state.auth, AuthState::LoggedOut));
        assert!(state
            .auth_discovery
            .as_ref()
            .is_some_and(|d| d.oauth_supported));

        let start_out = state.reduce_command(CoreCommand::StartOAuthLogin {
            homeserver_input: "matrix.org".to_owned(),
            store_dir: std::path::PathBuf::from("/tmp/store"),
            store_passphrase: crate::domain::SecretString::new("secret"),
            prompt_create: false,
        });
        assert!(start_out.state_changed);
        assert!(matches!(state.sync, SyncLifecycle::Connecting));

        let browser_out = state.reduce_backend_event(BackendEvent::OAuthBrowserReady {
            homeserver_url: "https://matrix-client.matrix.org".to_owned(),
            authorization_url: "https://account.matrix.org/authorize?state=xyz".to_owned(),
            redirect_uri: "http://127.0.0.1:41234/oauth/callback".to_owned(),
        });
        assert!(browser_out.state_changed);
        assert!(matches!(state.auth, AuthState::AwaitingOAuthBrowser { .. }));
        assert_eq!(
            browser_out.edge_events,
            vec![CoreEvent::OpenBrowserUrl {
                url: "https://account.matrix.org/authorize?state=xyz".to_owned(),
            }]
        );

        let cancel_out = state.reduce_command(CoreCommand::CancelOAuthLogin);
        assert!(cancel_out.state_changed);
        assert_eq!(state.auth, AuthState::LoggedOut);
        assert_eq!(state.sync, SyncLifecycle::Offline);

        state.reduce_backend_event(BackendEvent::SessionEstablished(SessionMeta {
            homeserver_url: "https://matrix-client.matrix.org".to_owned(),
            user_id: "@alice:matrix.org".to_owned(),
            device_id: "DEV1".to_owned(),
            cross_signing_ready: true,
        }));
        let expired = state.reduce_backend_event(BackendEvent::SessionExpired {
            reason: "Refresh token revoked".to_owned(),
            soft_logout: true,
        });
        assert!(expired.state_changed);
        assert!(matches!(state.auth, AuthState::Failed { .. }));
        assert_eq!(state.sync, SyncLifecycle::Offline);
        assert!(matches!(
            expired.edge_events.as_slice(),
            [CoreEvent::ErrorOccurred { scope, .. }] if scope == "auth"
        ));
    }

    #[test]
    fn recovery_state_banner_and_one_time_key_lifecycle() {
        let mut state = AppState::empty_logged_out();
        state.reduce_backend_event(BackendEvent::SessionEstablished(SessionMeta {
            homeserver_url: "https://matrix.org".to_owned(),
            user_id: "@alice:matrix.org".to_owned(),
            device_id: "DEV1".to_owned(),
            cross_signing_ready: false,
        }));

        state.reduce_backend_event(BackendEvent::RecoveryStateChanged(
            RecoveryState::Incomplete,
        ));
        assert_eq!(state.recovery_state, RecoveryState::Incomplete);
        assert!(!state.recovery_banner_dismissed);

        let dismiss = state.reduce_command(CoreCommand::DismissRecoveryBanner);
        assert!(dismiss.state_changed);
        assert!(state.recovery_banner_dismissed);
        assert!(
            !state
                .reduce_command(CoreCommand::DismissRecoveryBanner)
                .state_changed
        );

        let recover_cmd = state.reduce_command(CoreCommand::RecoverEncryption {
            recovery_key: crate::domain::SecretString::new("EsTc-test"),
            fix_backup: false,
        });
        assert!(recover_cmd.state_changed);
        assert!(state.recovery_busy);

        let err_out = state.reduce_backend_event(BackendEvent::Error {
            scope: "recovery".to_owned(),
            message: "Invalid recovery key".to_owned(),
        });
        assert!(err_out.state_changed);
        assert!(!state.recovery_busy);

        let enabled_out =
            state.reduce_backend_event(BackendEvent::RecoveryStateChanged(RecoveryState::Enabled));
        assert!(enabled_out.state_changed);
        assert_eq!(state.recovery_state, RecoveryState::Enabled);
        assert!(!state.recovery_banner_dismissed);

        let gen_cmd = state.reduce_command(CoreCommand::EnableRecovery { passphrase: None });
        assert!(gen_cmd.state_changed);
        assert!(state.recovery_busy);

        let gen_done = state.reduce_backend_event(BackendEvent::RecoveryCompleted {
            generated_key: Some(crate::domain::SecretString::new("EsTc-new-key")),
        });
        assert!(gen_done.state_changed);
        assert!(!state.recovery_busy);
        assert!(matches!(
            gen_done.edge_events.as_slice(),
            [CoreEvent::RecoveryKeyGenerated { recovery_key }] if recovery_key.expose() == "EsTc-new-key"
        ));
    }

    #[test]
    fn edit_redact_out_of_order_and_reply_quote_backfill() {
        let mut state = AppState::empty_logged_out();
        state.reduce_backend_event(BackendEvent::SessionEstablished(SessionMeta {
            homeserver_url: "http://localhost:8008".to_owned(),
            user_id: "@alice:localhost".to_owned(),
            device_id: "DEV1".to_owned(),
            cross_signing_ready: true,
        }));
        state.active_room_id = "!r1:localhost".to_owned();

        // Out-of-order edit arrives BEFORE parent message loads via pagination.
        let ooo = state.reduce_backend_event(BackendEvent::MessageEdited {
            room_id: "!r1:localhost".to_owned(),
            target_event_id: "$ev_alice".to_owned(),
            edit_event_id: "$edit_1".to_owned(),
            sender: "@alice:localhost".to_owned(),
            new_body: "Fixed typo **bold**".to_owned(),
            inline_emotes: BTreeMap::new(),
            edited_ts_ms: 200,
        });
        assert!(!ooo.state_changed);

        let alice_orig = sample_msg(
            "$ev_alice",
            "!r1:localhost",
            "@alice:localhost",
            "Orig body",
        );
        let mut bob_reply = sample_msg("$ev_bob", "!r1:localhost", "@bob:localhost", "Replying!");
        bob_reply.in_reply_to = Some(ReplyPreview {
            target_event_id: "$ev_alice".to_owned(),
            sender: Some("@alice:localhost".to_owned()),
            sender_display_name: None,
            snippet: "Orig body".to_owned(),
        });
        state.reduce_backend_event(BackendEvent::TimelineDiff {
            room_id: "!r1:localhost".to_owned(),
            items: vec![alice_orig, bob_reply],
            prepend_history: true,
            has_more_back: Some(false),
        });

        let tl = &state.timelines["!r1:localhost"].items;
        assert!(tl[0].is_edited);
        assert!(matches!(
            &tl[0].payload,
            TimelinePayload::Text { body, .. } if body == "Fixed typo **bold**"
        ));
        assert_eq!(
            tl[1].in_reply_to.as_ref().map(|r| r.snippet.as_str()),
            Some("Fixed typo **bold**")
        );

        // Spoofed edit from wrong sender is ignored.
        let spoof = state.reduce_backend_event(BackendEvent::MessageEdited {
            room_id: "!r1:localhost".to_owned(),
            target_event_id: "$ev_alice".to_owned(),
            edit_event_id: "$edit_spoof".to_owned(),
            sender: "@mallory:localhost".to_owned(),
            new_body: "Hacked".to_owned(),
            inline_emotes: BTreeMap::new(),
            edited_ts_ms: 300,
        });
        assert!(!spoof.state_changed);

        // Alice cannot edit Bob's message via command.
        let wrong_owner = state.reduce_command(CoreCommand::EditMessage {
            room_id: "!r1:localhost".to_owned(),
            target_event_id: "$ev_bob".to_owned(),
            new_body: "Nope".to_owned(),
        });
        assert!(wrong_owner.effects.is_empty());

        // Redacting Alice's message updates both the message and Bob's reply quote snippet.
        let redact_out = state.reduce_command(CoreCommand::RedactMessage {
            room_id: "!r1:localhost".to_owned(),
            target_event_id: "$ev_alice".to_owned(),
            reason: None,
        });
        assert!(redact_out.state_changed);
        let tl = &state.timelines["!r1:localhost"].items;
        assert_eq!(tl[0].payload, TimelinePayload::Redacted);
        assert_eq!(
            tl[1].in_reply_to.as_ref().map(|r| r.snippet.as_str()),
            Some("[redacted]")
        );
    }

    #[test]
    fn send_message_renders_safe_markdown_html_and_reactions_support_shortcodes() {
        let mut state = AppState::empty_logged_out();
        state.reduce_backend_event(BackendEvent::SessionEstablished(SessionMeta {
            homeserver_url: "http://localhost:8008".to_owned(),
            user_id: "@alice:localhost".to_owned(),
            device_id: "DEV1".to_owned(),
            cross_signing_ready: true,
        }));
        state.active_room_id = "!r1:localhost".to_owned();
        let msg = sample_msg("$ev1", "!r1:localhost", "@alice:localhost", "Hello");
        state.reduce_backend_event(BackendEvent::TimelineDiff {
            room_id: "!r1:localhost".to_owned(),
            items: vec![msg],
            prepend_history: false,
            has_more_back: None,
        });

        let send_out = state.reduce_command(CoreCommand::SendMessage {
            room_id: "!r1:localhost".to_owned(),
            client_txn_id: "txn-md".to_owned(),
            body: "Hi **bold** `code` https://ratrix.dev".to_owned(),
            reply_to_event_id: Some("$ev1".to_owned()),
            thread_root_event_id: None,
        });
        assert!(matches!(
            send_out.effects.as_slice(),
            [BackendEffect::SendMessage { formatted_html: Some(html), .. }]
                if html.contains("<strong>bold</strong>")
                    && html.contains("<code>code</code>")
                    && html.contains("href=\"https://ratrix.dev\"")
        ));

        state.reduce_backend_event(BackendEvent::ReactionUpserted {
            room_id: "!r1:localhost".to_owned(),
            target_event_id: "$ev1".to_owned(),
            sender: "@alice:localhost".to_owned(),
            key: ":wave:".to_owned(),
        });
        state.reduce_backend_event(BackendEvent::ReactionUpserted {
            room_id: "!r1:localhost".to_owned(),
            target_event_id: "$ev1".to_owned(),
            sender: "@bob:localhost".to_owned(),
            key: "🔥".to_owned(),
        });
        assert_eq!(state.timelines["!r1:localhost"].items[0].reactions.len(), 2);

        state.reduce_backend_event(BackendEvent::ReactionRemoved {
            room_id: "!r1:localhost".to_owned(),
            target_event_id: "$ev1".to_owned(),
            sender: "@alice:localhost".to_owned(),
            key: ":wave:".to_owned(),
        });
        assert_eq!(state.timelines["!r1:localhost"].items[0].reactions.len(), 1);
    }

    #[test]
    fn start_direct_message_validates_mxid_and_selects_room_on_ready() {
        let mut state = AppState::empty_logged_out();
        state.reduce_backend_event(BackendEvent::SessionEstablished(SessionMeta {
            homeserver_url: "https://matrix.org".to_owned(),
            user_id: "@alice:matrix.org".to_owned(),
            device_id: "DEV1".to_owned(),
            cross_signing_ready: true,
        }));

        // Malformed MXID produces an inline error and zero backend effects.
        let bad = state.reduce_command(CoreCommand::StartDirectMessage {
            user_id: "not-an-mxid".to_owned(),
        });
        assert!(bad.state_changed);
        assert!(bad.effects.is_empty());
        assert!(matches!(
            bad.edge_events.as_slice(),
            [CoreEvent::ErrorOccurred { scope, .. }] if scope == "direct_message"
        ));

        // Valid MXID is trimmed, sets pending action status, and emits BackendEffect::StartDirectMessage.
        let ok = state.reduce_command(CoreCommand::StartDirectMessage {
            user_id: "  @bob:matrix.org  ".to_owned(),
        });
        assert!(ok.state_changed);
        assert_eq!(
            state.pending_action_status.as_deref(),
            Some("Starting direct message...")
        );
        assert_eq!(
            ok.effects,
            vec![BackendEffect::StartDirectMessage {
                user_id: "@bob:matrix.org".to_owned(),
            }]
        );

        // Topology arrives with the DM room in the synthetic DM bucket and a regular Space.
        state.reduce_backend_event(BackendEvent::TopologyUpdated {
            spaces: vec![SpaceItem {
                id: "!space:matrix.org".to_owned(),
                code: "SP".to_owned(),
                name: "Space".to_owned(),
                child_room_ids: vec!["!general:matrix.org".to_owned()],
                is_synthetic_dm_bucket: false,
            }],
            rooms: vec![
                RoomItem {
                    id: "!general:matrix.org".to_owned(),
                    space_id: "!space:matrix.org".to_owned(),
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
                },
                RoomItem {
                    id: "!dm-bob:matrix.org".to_owned(),
                    space_id: String::new(),
                    name: "Bob".to_owned(),
                    topic: String::new(),
                    kind: RoomKind::Text,
                    is_direct: true,
                    dm_peer_mxid: Some("@bob:matrix.org".to_owned()),
                    is_encrypted: true,
                    is_invited: false,
                    unread_count: 3,
                    active_participants: 0,
                    last_activity_ts: None,
                },
            ],
            space_topics: BTreeMap::new(),
            space_unjoined_rooms: BTreeMap::new(),
            dm_peer_statuses: BTreeMap::new(),
        });
        assert_eq!(state.active_space_id, SYNTHETIC_DM_SPACE_ID);
        assert!(state.active_room_id.is_empty());

        // DirectMessageReady switches active space + room and clears unread count.
        let ready = state.reduce_backend_event(BackendEvent::DirectMessageReady {
            room_id: "!dm-bob:matrix.org".to_owned(),
        });
        assert!(ready.state_changed);
        assert_eq!(state.active_space_id, SYNTHETIC_DM_SPACE_ID);
        assert_eq!(state.active_room_id, "!dm-bob:matrix.org");
        assert!(state.pending_action_status.is_none());
        assert_eq!(
            state
                .rooms
                .iter()
                .find(|r| r.id == "!dm-bob:matrix.org")
                .map(|r| r.unread_count),
            Some(0)
        );
    }

    #[test]
    fn user_search_reducer_tracks_loading_results_stale_responses_and_clear() {
        use crate::domain::UserSearchResult;

        let mut state = AppState::empty_logged_out();

        // Search sets loading and caps limit.
        let out = state.reduce_command(CoreCommand::SearchUsers {
            query: "  alice  ".to_owned(),
            limit: 999,
        });
        assert!(out.state_changed);
        assert!(state.user_search_loading);
        assert_eq!(state.user_search_query, "alice");
        assert_eq!(
            out.effects,
            vec![BackendEffect::SearchUsers {
                query: "alice".to_owned(),
                limit: crate::domain::MAX_USER_SEARCH_LIMIT,
            }]
        );

        // Stale response for a different query while loading is ignored.
        let stale = state.reduce_backend_event(BackendEvent::UserSearchResults {
            query: "old-query".to_owned(),
            results: vec![UserSearchResult {
                user_id: "@old:matrix.org".to_owned(),
                display_name: Some("Old".to_owned()),
                avatar_url: None,
            }],
        });
        assert!(!stale.state_changed);
        assert!(state.user_search_loading);
        assert!(state.user_search_results.is_empty());

        // Matching response populates results and clears loading.
        let matched = state.reduce_backend_event(BackendEvent::UserSearchResults {
            query: "alice".to_owned(),
            results: vec![UserSearchResult {
                user_id: "@alice:matrix.org".to_owned(),
                display_name: Some("Alice".to_owned()),
                avatar_url: None,
            }],
        });
        assert!(matched.state_changed);
        assert!(!state.user_search_loading);
        assert_eq!(state.user_search_results.len(), 1);
        assert_eq!(state.user_search_results[0].user_id, "@alice:matrix.org");

        // Error with scope "search_users" clears loading flag.
        state.reduce_command(CoreCommand::SearchUsers {
            query: "bob".to_owned(),
            limit: 0,
        });
        assert!(state.user_search_loading);
        state.reduce_backend_event(BackendEvent::Error {
            scope: "search_users".to_owned(),
            message: "directory disabled".to_owned(),
        });
        assert!(!state.user_search_loading);

        // Empty query clears results and emits no effect.
        let cleared = state.reduce_command(CoreCommand::SearchUsers {
            query: "   ".to_owned(),
            limit: 20,
        });
        assert!(cleared.state_changed);
        assert!(cleared.effects.is_empty());
        assert!(state.user_search_results.is_empty());
        assert!(state.user_search_query.is_empty());
    }

    #[test]
    fn pending_invites_accept_and_decline_reducers() {
        use crate::domain::PendingInvite;

        let mut state = AppState::empty_logged_out();
        let inv1 = PendingInvite {
            room_id: "!dm1:hs".to_owned(),
            name: "Alice".to_owned(),
            inviter: Some("@alice:hs".to_owned()),
            inviter_display_name: Some("Alice".to_owned()),
            is_direct: true,
            is_space: false,
        };
        let inv2 = PendingInvite {
            room_id: "!room2:hs".to_owned(),
            name: "General".to_owned(),
            inviter: Some("@bob:hs".to_owned()),
            inviter_display_name: None,
            is_direct: false,
            is_space: false,
        };

        let upd = state.reduce_backend_event(BackendEvent::PendingInvitesUpdated {
            invites: vec![inv1.clone(), inv2.clone()],
        });
        assert!(upd.state_changed);
        assert_eq!(state.pending_invites.len(), 2);

        // Identical snapshot is a noop.
        let dup = state.reduce_backend_event(BackendEvent::PendingInvitesUpdated {
            invites: vec![inv1, inv2],
        });
        assert!(!dup.state_changed);

        // Accept removes the invite optimistically and emits BackendEffect::AcceptInvite.
        let acc = state.reduce_command(CoreCommand::AcceptInvite {
            room_id: "!dm1:hs".to_owned(),
        });
        assert!(acc.state_changed);
        assert_eq!(
            acc.effects,
            vec![BackendEffect::AcceptInvite {
                room_id: "!dm1:hs".to_owned(),
            }]
        );
        assert_eq!(state.pending_invites.len(), 1);
        assert_eq!(state.pending_invites[0].room_id, "!room2:hs");

        // Decline removes the remaining invite optimistically and emits BackendEffect::DeclineInvite.
        let dec = state.reduce_command(CoreCommand::DeclineInvite {
            room_id: "!room2:hs".to_owned(),
        });
        assert!(dec.state_changed);
        assert_eq!(
            dec.effects,
            vec![BackendEffect::DeclineInvite {
                room_id: "!room2:hs".to_owned(),
            }]
        );
        assert!(state.pending_invites.is_empty());
    }

    #[test]
    fn startup_topology_defaults_to_dm_space_at_index_zero_with_empty_chat_pane() {
        let mut state = AppState::empty_logged_out();
        state.reduce_backend_event(BackendEvent::SessionEstablished(SessionMeta {
            homeserver_url: "https://matrix.org".to_owned(),
            user_id: "@alice:matrix.org".to_owned(),
            device_id: "DEV1".to_owned(),
            cross_signing_ready: true,
        }));

        // 1. Joined Spaces with 0 DMs: synthetic DM space is still at index 0 and selected; room is empty.
        let spaces_only = vec![SpaceItem {
            id: "!space-hq:matrix.org".to_owned(),
            code: "HQ".to_owned(),
            name: "HQ Space".to_owned(),
            child_room_ids: vec!["!general:matrix.org".to_owned()],
            is_synthetic_dm_bucket: false,
        }];
        let space_rooms = vec![RoomItem {
            id: "!general:matrix.org".to_owned(),
            space_id: "!space-hq:matrix.org".to_owned(),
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
        let out = state.reduce_backend_event(BackendEvent::TopologyUpdated {
            spaces: spaces_only.clone(),
            rooms: space_rooms.clone(),
            space_topics: BTreeMap::new(),
            space_unjoined_rooms: BTreeMap::new(),
            dm_peer_statuses: BTreeMap::new(),
        });
        assert!(out.state_changed);
        assert!(state.has_received_topology);
        assert_eq!(state.spaces.len(), 2);
        assert_eq!(state.spaces[0].id, SYNTHETIC_DM_SPACE_ID);
        assert!(state.spaces[0].is_synthetic_dm_bucket);
        assert!(state.spaces[0].child_room_ids.is_empty());
        assert_eq!(state.spaces[1].id, "!space-hq:matrix.org");
        assert_eq!(state.active_space_id, SYNTHETIC_DM_SPACE_ID);
        assert!(state.active_room_id.is_empty());
        assert!(state.active_room().is_none());

        // Switching Space before clicking any room preserves the empty chat pane.
        let sw = state.reduce_command(CoreCommand::SelectSpace("!space-hq:matrix.org".to_owned()));
        assert!(sw.state_changed);
        assert_eq!(state.active_space_id, "!space-hq:matrix.org");
        assert!(state.active_room_id.is_empty());

        // 2. Fresh startup with BOTH joined Spaces and DMs still defaults to DM space + empty room.
        let mut state_with_dms = AppState::empty_logged_out();
        state_with_dms.reduce_backend_event(BackendEvent::SessionEstablished(SessionMeta {
            homeserver_url: "https://matrix.org".to_owned(),
            user_id: "@alice:matrix.org".to_owned(),
            device_id: "DEV1".to_owned(),
            cross_signing_ready: true,
        }));
        let mut mixed_rooms = space_rooms.clone();
        mixed_rooms.push(RoomItem {
            id: "!dm-bob:matrix.org".to_owned(),
            space_id: String::new(),
            name: "Bob".to_owned(),
            topic: String::new(),
            kind: RoomKind::Text,
            is_direct: true,
            dm_peer_mxid: Some("@bob:matrix.org".to_owned()),
            is_encrypted: true,
            is_invited: false,
            unread_count: 1,
            active_participants: 2,
            last_activity_ts: None,
        });
        state_with_dms.reduce_backend_event(BackendEvent::TopologyUpdated {
            spaces: spaces_only.clone(),
            rooms: mixed_rooms.clone(),
            space_topics: BTreeMap::new(),
            space_unjoined_rooms: BTreeMap::new(),
            dm_peer_statuses: BTreeMap::new(),
        });
        assert_eq!(state_with_dms.spaces[0].id, SYNTHETIC_DM_SPACE_ID);
        assert_eq!(
            state_with_dms.spaces[0].child_room_ids,
            vec!["!dm-bob:matrix.org".to_owned()]
        );
        assert_eq!(state_with_dms.active_space_id, SYNTHETIC_DM_SPACE_ID);
        assert!(state_with_dms.active_room_id.is_empty());
        assert!(state_with_dms.active_room().is_none());

        // 3. Subsequent TopologyUpdated preserves explicit Space + Room selection.
        state_with_dms.reduce_command(CoreCommand::SelectRoom("!general:matrix.org".to_owned()));
        assert_eq!(state_with_dms.active_space_id, "!space-hq:matrix.org");
        assert_eq!(state_with_dms.active_room_id, "!general:matrix.org");

        state_with_dms.reduce_backend_event(BackendEvent::TopologyUpdated {
            spaces: spaces_only.clone(),
            rooms: mixed_rooms,
            space_topics: BTreeMap::new(),
            space_unjoined_rooms: BTreeMap::new(),
            dm_peer_statuses: BTreeMap::new(),
        });
        assert_eq!(state_with_dms.active_space_id, "!space-hq:matrix.org");
        assert_eq!(state_with_dms.active_room_id, "!general:matrix.org");

        // When active room disappears in TopologyUpdated, clear it to empty rather than auto-selecting another room.
        let dm_only_rooms = vec![RoomItem {
            id: "!dm-bob:matrix.org".to_owned(),
            space_id: String::new(),
            name: "Bob".to_owned(),
            topic: String::new(),
            kind: RoomKind::Text,
            is_direct: true,
            dm_peer_mxid: Some("@bob:matrix.org".to_owned()),
            is_encrypted: true,
            is_invited: false,
            unread_count: 0,
            active_participants: 2,
            last_activity_ts: None,
        }];
        let removed_room_out = state_with_dms.reduce_backend_event(BackendEvent::TopologyUpdated {
            spaces: spaces_only,
            rooms: dm_only_rooms.clone(),
            space_topics: BTreeMap::new(),
            space_unjoined_rooms: BTreeMap::new(),
            dm_peer_statuses: BTreeMap::new(),
        });
        assert!(removed_room_out.state_changed);
        assert_eq!(state_with_dms.active_space_id, "!space-hq:matrix.org");
        assert!(state_with_dms.active_room_id.is_empty());
        assert!(state_with_dms.active_room().is_none());

        // When active space also disappears, fall back to SYNTHETIC_DM_SPACE_ID while keeping room empty.
        let removed_space_out =
            state_with_dms.reduce_backend_event(BackendEvent::TopologyUpdated {
                spaces: Vec::new(),
                rooms: dm_only_rooms,
                space_topics: BTreeMap::new(),
                space_unjoined_rooms: BTreeMap::new(),
                dm_peer_statuses: BTreeMap::new(),
            });
        assert!(removed_space_out.state_changed);
        assert_eq!(state_with_dms.active_space_id, SYNTHETIC_DM_SPACE_ID);
        assert!(state_with_dms.active_room_id.is_empty());
    }

    #[test]
    fn loading_toast_lifecycle_dismiss_retrigger_error_and_logout() {
        let mut state = AppState::empty_logged_out();
        assert_eq!(state.raw_loading_status(), None);
        assert_eq!(state.active_loading_toast(), None);

        // 1. Authenticated initial sync shows "Syncing rooms..." before first TopologyUpdated.
        state.reduce_backend_event(BackendEvent::SessionEstablished(SessionMeta {
            homeserver_url: "https://matrix.org".to_owned(),
            user_id: "@alice:matrix.org".to_owned(),
            device_id: "DEV1".to_owned(),
            cross_signing_ready: true,
        }));
        assert!(!state.has_received_topology);
        assert_eq!(
            state.raw_loading_status().as_deref(),
            Some("Syncing rooms...")
        );
        assert_eq!(
            state.active_loading_toast().as_deref(),
            Some("Syncing rooms...")
        );

        // 2. DismissLoadingToast hides current status purely in state with zero effects.
        let dismiss_out = state.reduce_command(CoreCommand::DismissLoadingToast);
        assert!(dismiss_out.state_changed);
        assert!(dismiss_out.effects.is_empty());
        assert!(state.loading_toast_dismissed);
        assert_eq!(
            state.raw_loading_status().as_deref(),
            Some("Syncing rooms...")
        );
        assert_eq!(state.active_loading_toast(), None);

        // SyncLifecycleChanged while still syncing the same initial status keeps toast dismissed.
        state.reduce_backend_event(BackendEvent::SyncLifecycleChanged(SyncLifecycle::Syncing));
        assert!(state.loading_toast_dismissed);
        assert_eq!(state.active_loading_toast(), None);

        // 3. Starting a new user-initiated operation re-shows the toast with higher priority.
        let dm_cmd = state.reduce_command(CoreCommand::StartDirectMessage {
            user_id: "@bob:matrix.org".to_owned(),
        });
        assert!(dm_cmd.state_changed);
        assert!(!state.loading_toast_dismissed);
        assert_eq!(
            state.active_loading_toast().as_deref(),
            Some("Starting direct message...")
        );

        // 4. First TopologyUpdated flips has_received_topology and auto-clears both sync & action status.
        let room_a = RoomItem {
            id: "!room-a:matrix.org".to_owned(),
            space_id: String::new(),
            name: "Bob".to_owned(),
            topic: String::new(),
            kind: RoomKind::Text,
            is_direct: true,
            dm_peer_mxid: Some("@bob:matrix.org".to_owned()),
            is_encrypted: true,
            is_invited: false,
            unread_count: 0,
            active_participants: 2,
            last_activity_ts: None,
        };
        let room_b = RoomItem {
            id: "!room-b:matrix.org".to_owned(),
            space_id: String::new(),
            name: "Carol".to_owned(),
            topic: String::new(),
            kind: RoomKind::Text,
            is_direct: true,
            dm_peer_mxid: Some("@carol:matrix.org".to_owned()),
            is_encrypted: true,
            is_invited: false,
            unread_count: 0,
            active_participants: 2,
            last_activity_ts: None,
        };
        state.reduce_backend_event(BackendEvent::TopologyUpdated {
            spaces: Vec::new(),
            rooms: vec![room_a, room_b],
            space_topics: BTreeMap::new(),
            space_unjoined_rooms: BTreeMap::new(),
            dm_peer_statuses: BTreeMap::new(),
        });
        assert!(state.has_received_topology);
        assert!(state.pending_action_status.is_none());
        assert!(!state.loading_toast_dismissed);
        assert_eq!(state.raw_loading_status(), None);
        assert_eq!(state.active_loading_toast(), None);

        // 5. CreateRoom & JoinRoom set concise statuses and clear on RoomEntered / Error.
        let create_out = state.reduce_command(CoreCommand::CreateRoom {
            name: "ops".to_owned(),
            topic: None,
            parent_space_id: None,
            kind: RoomKind::Text,
            encrypted: true,
            is_direct: false,
            invite_user_ids: Vec::new(),
        });
        assert!(create_out.state_changed);
        assert_eq!(
            state.active_loading_toast().as_deref(),
            Some("Creating room...")
        );
        state.reduce_backend_event(BackendEvent::RoomEntered {
            room_id: "!room-a:matrix.org".to_owned(),
        });
        assert_eq!(state.active_loading_toast(), None);

        let join_out = state.reduce_command(CoreCommand::JoinRoom {
            room_id: "!room-b:matrix.org".to_owned(),
        });
        assert!(join_out.state_changed);
        assert_eq!(
            state.active_loading_toast().as_deref(),
            Some("Joining room...")
        );
        // Backend error clears pending action status so it cannot get stuck.
        state.reduce_backend_event(BackendEvent::Error {
            scope: "join_room".to_owned(),
            message: "forbidden".to_owned(),
        });
        assert!(state.pending_action_status.is_none());
        assert_eq!(state.active_loading_toast(), None);

        // 6. AcceptInvite / DeclineInvite clear on PendingInvitesUpdated even with identical invite list.
        let decl_out = state.reduce_command(CoreCommand::DeclineInvite {
            room_id: "!inv:matrix.org".to_owned(),
        });
        assert!(decl_out.state_changed);
        assert_eq!(
            state.active_loading_toast().as_deref(),
            Some("Declining invite...")
        );
        let inv_done = state.reduce_backend_event(BackendEvent::PendingInvitesUpdated {
            invites: Vec::new(),
        });
        assert!(inv_done.state_changed);
        assert_eq!(state.active_loading_toast(), None);

        let acc_out = state.reduce_command(CoreCommand::AcceptInvite {
            room_id: "!inv2:matrix.org".to_owned(),
        });
        assert!(acc_out.state_changed);
        assert_eq!(
            state.active_loading_toast().as_deref(),
            Some("Accepting invite...")
        );
        state.reduce_backend_event(BackendEvent::PendingInvitesUpdated {
            invites: Vec::new(),
        });
        assert_eq!(state.active_loading_toast(), None);

        // 7. Timeline back-pagination shows "Loading messages..." for active room and clears on TimelineDiff,
        //    switching rooms, or backend error.
        state.reduce_command(CoreCommand::SelectRoom("!room-a:matrix.org".to_owned()));
        let pag_out = state.reduce_command(CoreCommand::PaginateBack {
            room_id: "!room-a:matrix.org".to_owned(),
            limit: 30,
        });
        assert!(pag_out.state_changed);
        assert_eq!(
            state.timeline_loading_room_id.as_deref(),
            Some("!room-a:matrix.org")
        );
        assert_eq!(
            state.active_loading_toast().as_deref(),
            Some("Loading messages...")
        );

        // Dismissing hides it; TimelineDiff clears it and resets dismissed flag.
        state.reduce_command(CoreCommand::DismissLoadingToast);
        assert_eq!(state.active_loading_toast(), None);
        state.reduce_backend_event(BackendEvent::TimelineDiff {
            room_id: "!room-a:matrix.org".to_owned(),
            items: Vec::new(),
            prepend_history: true,
            has_more_back: Some(false),
        });
        assert!(state.timeline_loading_room_id.is_none());
        assert!(!state.loading_toast_dismissed);
        assert_eq!(state.active_loading_toast(), None);

        // Switching away to another room clears timeline_loading_room_id.
        state.reduce_command(CoreCommand::PaginateBack {
            room_id: "!room-a:matrix.org".to_owned(),
            limit: 30,
        });
        assert_eq!(
            state.active_loading_toast().as_deref(),
            Some("Loading messages...")
        );
        state.reduce_command(CoreCommand::SelectRoom("!room-b:matrix.org".to_owned()));
        assert!(state.timeline_loading_room_id.is_none());
        assert_eq!(state.active_loading_toast(), None);

        // Backend error during pagination clears both timeline_loading_room_id and loading_back.
        state.reduce_command(CoreCommand::PaginateBack {
            room_id: "!room-b:matrix.org".to_owned(),
            limit: 30,
        });
        assert_eq!(
            state.active_loading_toast().as_deref(),
            Some("Loading messages...")
        );
        state.reduce_backend_event(BackendEvent::Error {
            scope: "paginate_back".to_owned(),
            message: "timeout".to_owned(),
        });
        assert!(state.timeline_loading_room_id.is_none());
        assert!(!state.timelines["!room-b:matrix.org"].loading_back);
        assert_eq!(state.active_loading_toast(), None);

        // 8. Logout resets all loading flags cleanly.
        state.reduce_command(CoreCommand::StartDirectMessage {
            user_id: "@carol:matrix.org".to_owned(),
        });
        state.reduce_command(CoreCommand::DismissLoadingToast);
        assert!(state.has_received_topology);
        assert!(state.pending_action_status.is_some());
        assert!(state.loading_toast_dismissed);

        state.reduce_backend_event(BackendEvent::LoggedOut);
        assert!(!state.has_received_topology);
        assert!(state.timeline_loading_room_id.is_none());
        assert!(state.pending_action_status.is_none());
        assert!(!state.loading_toast_dismissed);
        assert_eq!(state.raw_loading_status(), None);
        assert_eq!(state.active_loading_toast(), None);
    }

    #[test]
    fn space_management_reducers_validate_emit_effects_and_manage_loading_toast() {
        let mut state = AppState::empty_logged_out();
        state.reduce_backend_event(BackendEvent::SessionEstablished(SessionMeta {
            homeserver_url: "https://matrix.org".to_owned(),
            user_id: "@alice:matrix.org".to_owned(),
            device_id: "DEV1".to_owned(),
            cross_signing_ready: true,
        }));
        state.reduce_backend_event(BackendEvent::TopologyUpdated {
            spaces: Vec::new(),
            rooms: Vec::new(),
            space_topics: BTreeMap::new(),
            space_unjoined_rooms: BTreeMap::new(),
            dm_peer_statuses: BTreeMap::new(),
        });
        assert!(state.pending_action_status.is_none());

        // 1. CreateSpace rejects empty name and invalid invite MXIDs without effects or toast.
        let empty_name = state.reduce_command(CoreCommand::CreateSpace {
            name: "   ".to_owned(),
            topic: Some("Ignored".to_owned()),
            invite_user_ids: Vec::new(),
        });
        assert!(empty_name.effects.is_empty());
        assert!(state.last_error.is_some());
        assert!(state.pending_action_status.is_none());

        let bad_invite = state.reduce_command(CoreCommand::CreateSpace {
            name: "Ops".to_owned(),
            topic: None,
            invite_user_ids: vec!["@bob:matrix.org".to_owned(), "bad-user".to_owned()],
        });
        assert!(bad_invite.effects.is_empty());
        assert!(state.last_error.is_some());
        assert!(state.pending_action_status.is_none());

        // Valid CreateSpace trims/deduplicates, sets loading toast, and clears on SpaceReady.
        let create_ok = state.reduce_command(CoreCommand::CreateSpace {
            name: "  Ops HQ  ".to_owned(),
            topic: Some("  Infra  ".to_owned()),
            invite_user_ids: vec![
                " @bob:matrix.org ".to_owned(),
                "".to_owned(),
                "@bob:matrix.org".to_owned(),
            ],
        });
        assert!(create_ok.state_changed);
        assert!(state.last_error.is_none());
        assert_eq!(
            state.pending_action_status.as_deref(),
            Some("Creating space...")
        );
        assert_eq!(
            create_ok.effects,
            vec![BackendEffect::CreateSpace {
                name: "Ops HQ".to_owned(),
                topic: Some("Infra".to_owned()),
                invite_user_ids: vec!["@bob:matrix.org".to_owned()],
            }]
        );

        // SpaceReady arriving before TopologyUpdated clears toast, selects Space, keeps room empty.
        state.active_room_id = "!old:matrix.org".to_owned();
        let ready_out = state.reduce_backend_event(BackendEvent::SpaceReady {
            space_id: "!ops:matrix.org".to_owned(),
        });
        assert!(ready_out.state_changed);
        assert!(state.pending_action_status.is_none());
        assert_eq!(state.active_space_id, "!ops:matrix.org");
        assert!(state.active_room_id.is_empty());

        // Subsequent TopologyUpdated with the Space + topic preserves selection & records topic.
        let mut topics = BTreeMap::new();
        topics.insert("!ops:matrix.org".to_owned(), "Infra".to_owned());
        topics.insert(SYNTHETIC_DM_SPACE_ID.to_owned(), "ignored".to_owned());
        state.reduce_backend_event(BackendEvent::TopologyUpdated {
            spaces: vec![SpaceItem {
                id: "!ops:matrix.org".to_owned(),
                code: "OH".to_owned(),
                name: "Ops HQ".to_owned(),
                child_room_ids: Vec::new(),
                is_synthetic_dm_bucket: false,
            }],
            rooms: Vec::new(),
            space_topics: topics,
            space_unjoined_rooms: BTreeMap::new(),
            dm_peer_statuses: BTreeMap::new(),
        });
        assert_eq!(state.active_space_id, "!ops:matrix.org");
        assert!(state.active_room_id.is_empty());
        assert_eq!(state.space_topic("!ops:matrix.org"), Some("Infra"));
        assert_eq!(state.space_topic(SYNTHETIC_DM_SPACE_ID), None);

        // 2. UpdateSpaceProfile validation + valid update.
        for bad in [
            CoreCommand::UpdateSpaceProfile {
                space_id: "".to_owned(),
                name: Some("New".to_owned()),
                topic: None,
            },
            CoreCommand::UpdateSpaceProfile {
                space_id: SYNTHETIC_DM_SPACE_ID.to_owned(),
                name: Some("New".to_owned()),
                topic: None,
            },
            CoreCommand::UpdateSpaceProfile {
                space_id: "!ops:matrix.org".to_owned(),
                name: None,
                topic: None,
            },
            CoreCommand::UpdateSpaceProfile {
                space_id: "!ops:matrix.org".to_owned(),
                name: Some("   ".to_owned()),
                topic: Some("Keep".to_owned()),
            },
        ] {
            let out = state.reduce_command(bad);
            assert!(out.effects.is_empty());
            assert!(state.pending_action_status.is_none());
            assert!(state.last_error.is_some());
        }

        let upd_ok = state.reduce_command(CoreCommand::UpdateSpaceProfile {
            space_id: "!ops:matrix.org".to_owned(),
            name: Some("  Ops Core ".to_owned()),
            topic: Some("".to_owned()),
        });
        assert_eq!(
            state.pending_action_status.as_deref(),
            Some("Updating space...")
        );
        assert_eq!(
            upd_ok.effects,
            vec![BackendEffect::UpdateSpaceProfile {
                space_id: "!ops:matrix.org".to_owned(),
                name: Some("Ops Core".to_owned()),
                topic: Some(String::new()),
            }]
        );
        state.reduce_backend_event(BackendEvent::TopologyUpdated {
            spaces: vec![SpaceItem {
                id: "!ops:matrix.org".to_owned(),
                code: "OC".to_owned(),
                name: "Ops Core".to_owned(),
                child_room_ids: Vec::new(),
                is_synthetic_dm_bucket: false,
            }],
            rooms: Vec::new(),
            space_topics: BTreeMap::new(),
            space_unjoined_rooms: BTreeMap::new(),
            dm_peer_statuses: BTreeMap::new(),
        });
        assert!(state.pending_action_status.is_none());
        assert_eq!(state.space_topic("!ops:matrix.org"), None);

        // 3. SetSpaceAvatar validation + error clearing.
        for bad in [
            CoreCommand::SetSpaceAvatar {
                space_id: SYNTHETIC_DM_SPACE_ID.to_owned(),
                path: PathBuf::from("/tmp/a.png"),
            },
            CoreCommand::SetSpaceAvatar {
                space_id: "!ops:matrix.org".to_owned(),
                path: PathBuf::new(),
            },
        ] {
            let out = state.reduce_command(bad);
            assert!(out.effects.is_empty());
            assert!(state.pending_action_status.is_none());
        }
        let av_ok = state.reduce_command(CoreCommand::SetSpaceAvatar {
            space_id: "!ops:matrix.org".to_owned(),
            path: PathBuf::from("/tmp/icon.png"),
        });
        assert_eq!(
            state.pending_action_status.as_deref(),
            Some("Updating space avatar...")
        );
        assert_eq!(
            av_ok.effects,
            vec![BackendEffect::SetSpaceAvatar {
                space_id: "!ops:matrix.org".to_owned(),
                path: PathBuf::from("/tmp/icon.png"),
            }]
        );
        state.reduce_backend_event(BackendEvent::Error {
            scope: "set_space_avatar".to_owned(),
            message: "bad image".to_owned(),
        });
        assert!(state.pending_action_status.is_none());

        // 4. AddRoomToSpace rejects synthetic DM bucket, empty IDs, and self-parenting.
        for bad in [
            CoreCommand::AddRoomToSpace {
                space_id: SYNTHETIC_DM_SPACE_ID.to_owned(),
                room_id: "!r1:matrix.org".to_owned(),
            },
            CoreCommand::AddRoomToSpace {
                space_id: "!ops:matrix.org".to_owned(),
                room_id: "   ".to_owned(),
            },
            CoreCommand::AddRoomToSpace {
                space_id: "!ops:matrix.org".to_owned(),
                room_id: "!ops:matrix.org".to_owned(),
            },
        ] {
            let out = state.reduce_command(bad);
            assert!(out.effects.is_empty());
            assert!(state.pending_action_status.is_none());
        }
        let add_ok = state.reduce_command(CoreCommand::AddRoomToSpace {
            space_id: "!ops:matrix.org".to_owned(),
            room_id: "!r1:matrix.org".to_owned(),
        });
        assert_eq!(
            state.pending_action_status.as_deref(),
            Some("Adding room to space...")
        );
        assert_eq!(
            add_ok.effects,
            vec![BackendEffect::AddRoomToSpace {
                space_id: "!ops:matrix.org".to_owned(),
                room_id: "!r1:matrix.org".to_owned(),
            }]
        );

        // 5. RemoveRoomFromSpace validation + effect.
        let rem_bad = state.reduce_command(CoreCommand::RemoveRoomFromSpace {
            space_id: SYNTHETIC_DM_SPACE_ID.to_owned(),
            room_id: "!r1:matrix.org".to_owned(),
        });
        assert!(rem_bad.effects.is_empty());

        let rem_ok = state.reduce_command(CoreCommand::RemoveRoomFromSpace {
            space_id: "!ops:matrix.org".to_owned(),
            room_id: "!r1:matrix.org".to_owned(),
        });
        assert_eq!(
            state.pending_action_status.as_deref(),
            Some("Removing room from space...")
        );
        assert_eq!(
            rem_ok.effects,
            vec![BackendEffect::RemoveRoomFromSpace {
                space_id: "!ops:matrix.org".to_owned(),
                room_id: "!r1:matrix.org".to_owned(),
            }]
        );

        // 6. LeaveSpace rejects synthetic DM bucket, emits effect, and clears on topology + logout.
        let leave_bad = state.reduce_command(CoreCommand::LeaveSpace {
            space_id: SYNTHETIC_DM_SPACE_ID.to_owned(),
        });
        assert!(leave_bad.effects.is_empty());

        let leave_ok = state.reduce_command(CoreCommand::LeaveSpace {
            space_id: "!ops:matrix.org".to_owned(),
        });
        assert_eq!(
            state.pending_action_status.as_deref(),
            Some("Leaving space...")
        );
        assert_eq!(
            leave_ok.effects,
            vec![BackendEffect::LeaveSpace {
                space_id: "!ops:matrix.org".to_owned(),
            }]
        );
        state.reduce_backend_event(BackendEvent::TopologyUpdated {
            spaces: Vec::new(),
            rooms: Vec::new(),
            space_topics: BTreeMap::new(),
            space_unjoined_rooms: BTreeMap::new(),
            dm_peer_statuses: BTreeMap::new(),
        });
        assert!(state.pending_action_status.is_none());
        assert_eq!(state.active_space_id, SYNTHETIC_DM_SPACE_ID);
        assert!(state.active_room_id.is_empty());

        // Logout clears space_topics.
        let mut t2 = BTreeMap::new();
        t2.insert("!s2:matrix.org".to_owned(), "Keep".to_owned());
        state.reduce_backend_event(BackendEvent::TopologyUpdated {
            spaces: vec![SpaceItem {
                id: "!s2:matrix.org".to_owned(),
                code: "S2".to_owned(),
                name: "S2".to_owned(),
                child_room_ids: Vec::new(),
                is_synthetic_dm_bucket: false,
            }],
            rooms: Vec::new(),
            space_topics: t2,
            space_unjoined_rooms: BTreeMap::new(),
            dm_peer_statuses: BTreeMap::new(),
        });
        assert_eq!(state.space_topic("!s2:matrix.org"), Some("Keep"));
        state.reduce_backend_event(BackendEvent::LoggedOut);
        assert!(state.space_topics.is_empty());
    }

    #[test]
    fn leave_room_validates_sets_toast_and_clears_state_on_topology_or_error() {
        let mut state = AppState::empty_logged_out();
        state.reduce_backend_event(BackendEvent::SessionEstablished(SessionMeta {
            homeserver_url: "https://matrix.org".to_owned(),
            user_id: "@alice:matrix.org".to_owned(),
            device_id: "DEV1".to_owned(),
            cross_signing_ready: true,
        }));

        let dm_room = RoomItem {
            id: "!dm-bob:matrix.org".to_owned(),
            space_id: String::new(),
            name: "Bob".to_owned(),
            topic: String::new(),
            kind: RoomKind::Text,
            is_direct: true,
            dm_peer_mxid: Some("@bob:matrix.org".to_owned()),
            is_encrypted: true,
            is_invited: false,
            unread_count: 0,
            active_participants: 2,
            last_activity_ts: None,
        };
        let regular_room = RoomItem {
            id: "!general:matrix.org".to_owned(),
            space_id: "!ops:matrix.org".to_owned(),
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
        };
        let ops_space = SpaceItem {
            id: "!ops:matrix.org".to_owned(),
            code: "OP".to_owned(),
            name: "Ops".to_owned(),
            child_room_ids: vec!["!general:matrix.org".to_owned()],
            is_synthetic_dm_bucket: false,
        };
        state.reduce_backend_event(BackendEvent::TopologyUpdated {
            spaces: vec![ops_space.clone()],
            rooms: vec![dm_room.clone(), regular_room.clone()],
            space_topics: BTreeMap::new(),
            space_unjoined_rooms: BTreeMap::new(),
            dm_peer_statuses: BTreeMap::new(),
        });
        state.reduce_command(CoreCommand::SelectRoom("!dm-bob:matrix.org".to_owned()));
        state.reduce_command(CoreCommand::SelectThread(Some("$root1".to_owned())));
        state.reduce_command(CoreCommand::SetReplyTarget(Some("$msg1".to_owned())));

        // 1. Empty / whitespace room_id is rejected cleanly with zero effects and no toast.
        for bad_id in ["", "   \t  "] {
            let bad = state.reduce_command(CoreCommand::LeaveRoom {
                room_id: bad_id.to_owned(),
            });
            assert!(bad.state_changed);
            assert!(bad.effects.is_empty());
            assert!(state.last_error.is_some());
            assert!(state.pending_action_status.is_none());
            assert_eq!(state.active_loading_toast(), None);
            assert!(matches!(
                bad.edge_events.as_slice(),
                [CoreEvent::ErrorOccurred { scope, .. }] if scope == "leave_room"
            ));
        }

        // 2. Valid LeaveRoom trims whitespace, clears prior error, sets "Leaving room..." toast
        //    (even after prior dismissal), and emits BackendEffect::LeaveRoom.
        state.reduce_command(CoreCommand::DismissLoadingToast);
        assert!(state.loading_toast_dismissed);

        let leave_dm = state.reduce_command(CoreCommand::LeaveRoom {
            room_id: "  !dm-bob:matrix.org  ".to_owned(),
        });
        assert!(leave_dm.state_changed);
        assert!(state.last_error.is_none());
        assert!(!state.loading_toast_dismissed);
        assert_eq!(
            state.pending_action_status.as_deref(),
            Some("Leaving room...")
        );
        assert_eq!(
            state.active_loading_toast().as_deref(),
            Some("Leaving room...")
        );
        assert_eq!(
            leave_dm.effects,
            vec![BackendEffect::LeaveRoom {
                room_id: "!dm-bob:matrix.org".to_owned(),
            }]
        );

        // 3. TopologyUpdated without the left DM clears active_room_id, thread/reply state, and toast.
        let topo_after_dm = state.reduce_backend_event(BackendEvent::TopologyUpdated {
            spaces: vec![ops_space.clone()],
            rooms: vec![regular_room.clone()],
            space_topics: BTreeMap::new(),
            space_unjoined_rooms: BTreeMap::new(),
            dm_peer_statuses: BTreeMap::new(),
        });
        assert!(topo_after_dm.state_changed);
        assert!(state.active_room_id.is_empty());
        assert!(state.active_thread_root_id.is_none());
        assert!(state.active_reply_to_id.is_none());
        assert!(state.pending_action_status.is_none());
        assert_eq!(state.active_loading_toast(), None);

        // 4. Leaving a regular room that fails with BackendEvent::Error clears toast and sets last_error.
        state.reduce_command(CoreCommand::SelectRoom("!general:matrix.org".to_owned()));
        let leave_reg = state.reduce_command(CoreCommand::LeaveRoom {
            room_id: "!general:matrix.org".to_owned(),
        });
        assert!(leave_reg.state_changed);
        assert_eq!(
            state.active_loading_toast().as_deref(),
            Some("Leaving room...")
        );

        let err_out = state.reduce_backend_event(BackendEvent::Error {
            scope: "leave_room".to_owned(),
            message: "network timeout".to_owned(),
        });
        assert!(err_out.state_changed);
        assert!(state.pending_action_status.is_none());
        assert_eq!(state.active_loading_toast(), None);
        assert_eq!(
            state.last_error.as_deref(),
            Some("Network error communicating with homeserver.")
        );
        assert!(state.active_room_id.is_empty());
        assert!(state.leaving_room_ids.is_empty());
    }

    #[test]
    fn leave_room_optimistically_removes_and_suppresses_stale_topology_resurrection() {
        let mut state = AppState::empty_logged_out();
        state.reduce_backend_event(BackendEvent::SessionEstablished(SessionMeta {
            homeserver_url: "https://matrix.org".to_owned(),
            user_id: "@alice:matrix.org".to_owned(),
            device_id: "DEV1".to_owned(),
            cross_signing_ready: true,
        }));

        let dm_room = RoomItem {
            id: "!dm-bob:matrix.org".to_owned(),
            space_id: String::new(),
            name: "Bob".to_owned(),
            topic: String::new(),
            kind: RoomKind::Text,
            is_direct: true,
            dm_peer_mxid: Some("@bob:matrix.org".to_owned()),
            is_encrypted: true,
            is_invited: false,
            unread_count: 0,
            active_participants: 2,
            last_activity_ts: None,
        };
        let keep_room = RoomItem {
            id: "!general:matrix.org".to_owned(),
            space_id: "!ops:matrix.org".to_owned(),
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
        };
        let ops_space = SpaceItem {
            id: "!ops:matrix.org".to_owned(),
            code: "OP".to_owned(),
            name: "Ops".to_owned(),
            child_room_ids: vec!["!general:matrix.org".to_owned()],
            is_synthetic_dm_bucket: false,
        };

        state.reduce_backend_event(BackendEvent::TopologyUpdated {
            spaces: vec![ops_space.clone()],
            rooms: vec![dm_room.clone(), keep_room.clone()],
            space_topics: BTreeMap::new(),
            space_unjoined_rooms: BTreeMap::new(),
            dm_peer_statuses: BTreeMap::new(),
        });
        state.reduce_command(CoreCommand::SelectRoom("!dm-bob:matrix.org".to_owned()));
        state.reduce_command(CoreCommand::SelectThread(Some("$root1".to_owned())));
        state.reduce_command(CoreCommand::SetReplyTarget(Some("$msg1".to_owned())));
        state.timeline_loading_room_id = Some("!dm-bob:matrix.org".to_owned());

        let leave_out = state.reduce_command(CoreCommand::LeaveRoom {
            room_id: "!dm-bob:matrix.org".to_owned(),
        });
        assert!(leave_out.state_changed);
        assert!(state.rooms.iter().all(|r| r.id != "!dm-bob:matrix.org"));
        assert!(state.active_room_id.is_empty());
        assert!(state.active_thread_root_id.is_none());
        assert!(state.active_reply_to_id.is_none());
        assert!(state.timeline_loading_room_id.is_none());
        assert_eq!(
            state.pending_action_status.as_deref(),
            Some("Leaving room...")
        );
        assert!(state.leaving_room_ids.contains("!dm-bob:matrix.org"));

        // Stale in-flight TopologyUpdated still containing the left room must NOT resurrect it.
        state.reduce_backend_event(BackendEvent::TopologyUpdated {
            spaces: vec![ops_space],
            rooms: vec![dm_room, keep_room],
            space_topics: BTreeMap::new(),
            space_unjoined_rooms: BTreeMap::new(),
            dm_peer_statuses: BTreeMap::new(),
        });
        assert!(state.rooms.iter().all(|r| r.id != "!dm-bob:matrix.org"));
        assert_eq!(state.rooms.len(), 1);
        assert_eq!(state.rooms[0].id, "!general:matrix.org");
        assert!(state.leaving_room_ids.contains("!dm-bob:matrix.org"));
    }

    #[test]
    fn leave_room_clears_suppression_after_confirming_topology_allowing_rejoin() {
        let mut state = AppState::empty_logged_out();
        state.reduce_backend_event(BackendEvent::SessionEstablished(SessionMeta {
            homeserver_url: "https://matrix.org".to_owned(),
            user_id: "@alice:matrix.org".to_owned(),
            device_id: "DEV1".to_owned(),
            cross_signing_ready: true,
        }));

        let room = RoomItem {
            id: "!general:matrix.org".to_owned(),
            space_id: "!ops:matrix.org".to_owned(),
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
        };
        let ops_space = SpaceItem {
            id: "!ops:matrix.org".to_owned(),
            code: "OP".to_owned(),
            name: "Ops".to_owned(),
            child_room_ids: vec!["!general:matrix.org".to_owned()],
            is_synthetic_dm_bucket: false,
        };

        state.reduce_backend_event(BackendEvent::TopologyUpdated {
            spaces: vec![ops_space.clone()],
            rooms: vec![room.clone()],
            space_topics: BTreeMap::new(),
            space_unjoined_rooms: BTreeMap::new(),
            dm_peer_statuses: BTreeMap::new(),
        });
        state.reduce_command(CoreCommand::LeaveRoom {
            room_id: "!general:matrix.org".to_owned(),
        });
        assert!(state.leaving_room_ids.contains("!general:matrix.org"));

        // Confirming TopologyUpdated omits the room -> leaving_room_ids is cleared.
        state.reduce_backend_event(BackendEvent::TopologyUpdated {
            spaces: vec![SpaceItem {
                child_room_ids: Vec::new(),
                ..ops_space.clone()
            }],
            rooms: Vec::new(),
            space_topics: BTreeMap::new(),
            space_unjoined_rooms: BTreeMap::new(),
            dm_peer_statuses: BTreeMap::new(),
        });
        assert!(state.leaving_room_ids.is_empty());

        // Subsequent re-join via TopologyUpdated + RoomEntered displays and selects the room normally.
        state.reduce_backend_event(BackendEvent::TopologyUpdated {
            spaces: vec![ops_space],
            rooms: vec![room],
            space_topics: BTreeMap::new(),
            space_unjoined_rooms: BTreeMap::new(),
            dm_peer_statuses: BTreeMap::new(),
        });
        state.reduce_backend_event(BackendEvent::RoomEntered {
            room_id: "!general:matrix.org".to_owned(),
        });
        assert_eq!(state.rooms.len(), 1);
        assert_eq!(state.rooms[0].id, "!general:matrix.org");
        assert_eq!(state.active_room_id, "!general:matrix.org");
    }

    #[test]
    fn backend_error_clears_leaving_room_suppression_for_next_sync() {
        let mut state = AppState::empty_logged_out();
        state.reduce_backend_event(BackendEvent::SessionEstablished(SessionMeta {
            homeserver_url: "https://matrix.org".to_owned(),
            user_id: "@alice:matrix.org".to_owned(),
            device_id: "DEV1".to_owned(),
            cross_signing_ready: true,
        }));

        let room = RoomItem {
            id: "!general:matrix.org".to_owned(),
            space_id: "!ops:matrix.org".to_owned(),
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
        };
        let ops_space = SpaceItem {
            id: "!ops:matrix.org".to_owned(),
            code: "OP".to_owned(),
            name: "Ops".to_owned(),
            child_room_ids: vec!["!general:matrix.org".to_owned()],
            is_synthetic_dm_bucket: false,
        };

        state.reduce_backend_event(BackendEvent::TopologyUpdated {
            spaces: vec![ops_space.clone()],
            rooms: vec![room.clone()],
            space_topics: BTreeMap::new(),
            space_unjoined_rooms: BTreeMap::new(),
            dm_peer_statuses: BTreeMap::new(),
        });
        state.reduce_command(CoreCommand::LeaveRoom {
            room_id: "!general:matrix.org".to_owned(),
        });
        assert!(state.rooms.is_empty());
        assert!(state.leaving_room_ids.contains("!general:matrix.org"));

        // Leave fails on the homeserver -> BackendEvent::Error clears leaving_room_ids.
        state.reduce_backend_event(BackendEvent::Error {
            scope: "leave_room".to_owned(),
            message: "homeserver 502".to_owned(),
        });
        assert!(state.leaving_room_ids.is_empty());

        // Next TopologyUpdated restores the room cleanly instead of hiding it.
        state.reduce_backend_event(BackendEvent::TopologyUpdated {
            spaces: vec![ops_space],
            rooms: vec![room],
            space_topics: BTreeMap::new(),
            space_unjoined_rooms: BTreeMap::new(),
            dm_peer_statuses: BTreeMap::new(),
        });
        assert_eq!(state.rooms.len(), 1);
        assert_eq!(state.rooms[0].id, "!general:matrix.org");
    }

    #[test]
    fn leaving_space_voice_room_adds_rejoinable_preview_while_leaving_dm_does_not() {
        let mut state = AppState::empty_logged_out();
        state.reduce_backend_event(BackendEvent::SessionEstablished(SessionMeta {
            homeserver_url: "https://matrix.org".to_owned(),
            user_id: "@alice:matrix.org".to_owned(),
            device_id: "DEV1".to_owned(),
            cross_signing_ready: true,
        }));

        let voice_room = RoomItem {
            id: "!voice:matrix.org".to_owned(),
            space_id: "!ops:matrix.org".to_owned(),
            name: "Studio Voice".to_owned(),
            topic: "48 kHz Opus".to_owned(),
            kind: RoomKind::Voice,
            is_direct: false,
            dm_peer_mxid: None,
            is_encrypted: true,
            is_invited: false,
            unread_count: 0,
            active_participants: 2,
            last_activity_ts: None,
        };
        let dm_room = RoomItem {
            id: "!dm-bob:matrix.org".to_owned(),
            space_id: String::new(),
            name: "Bob".to_owned(),
            topic: String::new(),
            kind: RoomKind::Text,
            is_direct: true,
            dm_peer_mxid: Some("@bob:matrix.org".to_owned()),
            is_encrypted: true,
            is_invited: false,
            unread_count: 0,
            active_participants: 0,
            last_activity_ts: None,
        };
        let ops_space = SpaceItem {
            id: "!ops:matrix.org".to_owned(),
            code: "OP".to_owned(),
            name: "Ops".to_owned(),
            child_room_ids: vec!["!voice:matrix.org".to_owned()],
            is_synthetic_dm_bucket: false,
        };

        state.reduce_backend_event(BackendEvent::TopologyUpdated {
            spaces: vec![ops_space.clone()],
            rooms: vec![voice_room.clone(), dm_room.clone()],
            space_topics: BTreeMap::new(),
            space_unjoined_rooms: BTreeMap::new(),
            dm_peer_statuses: BTreeMap::new(),
        });

        // 1. Leaving the DM does NOT insert anything into space_unjoined_rooms.
        let leave_dm = state.reduce_command(CoreCommand::LeaveRoom {
            room_id: "!dm-bob:matrix.org".to_owned(),
        });
        assert!(leave_dm.state_changed);
        assert!(state.space_unjoined_rooms.is_empty());

        // 2. Leaving the Space voice room optimistically removes it from joined rooms
        //    and moves it into space_unjoined_rooms[space_id] with is_voice == true.
        let leave_voice = state.reduce_command(CoreCommand::LeaveRoom {
            room_id: "!voice:matrix.org".to_owned(),
        });
        assert!(leave_voice.state_changed);
        assert!(state.rooms.is_empty());
        assert!(state.leaving_room_ids.contains("!voice:matrix.org"));
        let previews = state.unjoined_rooms_for_space("!ops:matrix.org");
        assert_eq!(previews.len(), 1);
        assert_eq!(previews[0].room_id, "!voice:matrix.org");
        assert_eq!(previews[0].space_id, "!ops:matrix.org");
        assert_eq!(previews[0].name, "Studio Voice");
        assert_eq!(previews[0].topic, "48 kHz Opus");
        assert!(previews[0].is_voice);

        // 3. Stale in-flight TopologyUpdated still listing the voice room as joined
        //    keeps it suppressed in rooms and preserves its unjoined preview.
        state.reduce_backend_event(BackendEvent::TopologyUpdated {
            spaces: vec![ops_space],
            rooms: vec![voice_room],
            space_topics: BTreeMap::new(),
            space_unjoined_rooms: BTreeMap::new(),
            dm_peer_statuses: BTreeMap::new(),
        });
        assert!(state.rooms.is_empty());
        assert_eq!(state.unjoined_rooms_for_space("!ops:matrix.org").len(), 1);
        assert!(state.unjoined_rooms_for_space("!ops:matrix.org")[0].is_voice);
    }

    #[test]
    fn select_space_emits_hierarchy_fetch_and_space_hierarchy_updated_filters_joined_rooms() {
        let mut state = AppState::empty_logged_out();
        state.reduce_backend_event(BackendEvent::SessionEstablished(SessionMeta {
            homeserver_url: "https://matrix.org".to_owned(),
            user_id: "@alice:matrix.org".to_owned(),
            device_id: "DEV1".to_owned(),
            cross_signing_ready: true,
        }));

        let joined_room = RoomItem {
            id: "!general:matrix.org".to_owned(),
            space_id: "!ops:matrix.org".to_owned(),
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
        };
        let ops_space = SpaceItem {
            id: "!ops:matrix.org".to_owned(),
            code: "OP".to_owned(),
            name: "Ops".to_owned(),
            child_room_ids: vec!["!general:matrix.org".to_owned()],
            is_synthetic_dm_bucket: false,
        };

        state.reduce_backend_event(BackendEvent::TopologyUpdated {
            spaces: vec![ops_space],
            rooms: vec![joined_room],
            space_topics: BTreeMap::new(),
            space_unjoined_rooms: BTreeMap::new(),
            dm_peer_statuses: BTreeMap::new(),
        });
        assert_eq!(state.active_space_id, SYNTHETIC_DM_SPACE_ID);

        // 1. Selecting a real Space emits FetchSpaceHierarchy without flashing a toast.
        let to_real = state.reduce_command(CoreCommand::SelectSpace("!ops:matrix.org".to_owned()));
        assert!(to_real.state_changed);
        assert!(state.pending_action_status.is_none());
        assert_eq!(
            to_real.effects,
            vec![BackendEffect::FetchSpaceHierarchy {
                space_id: "!ops:matrix.org".to_owned(),
            }]
        );

        // 2. Switching back to SYNTHETIC_DM_SPACE_ID does NOT emit FetchSpaceHierarchy.
        let to_dm =
            state.reduce_command(CoreCommand::SelectSpace(SYNTHETIC_DM_SPACE_ID.to_owned()));
        assert!(to_dm.state_changed);
        assert!(to_dm.effects.is_empty());

        // 3. Explicit FetchSpaceHierarchy ignores empty / synthetic DM IDs and forwards real IDs.
        assert!(state
            .reduce_command(CoreCommand::FetchSpaceHierarchy {
                space_id: "   ".to_owned(),
            })
            .effects
            .is_empty());
        assert!(state
            .reduce_command(CoreCommand::FetchSpaceHierarchy {
                space_id: SYNTHETIC_DM_SPACE_ID.to_owned(),
            })
            .effects
            .is_empty());
        assert_eq!(
            state
                .reduce_command(CoreCommand::FetchSpaceHierarchy {
                    space_id: " !ops:matrix.org ".to_owned(),
                })
                .effects,
            vec![BackendEffect::FetchSpaceHierarchy {
                space_id: "!ops:matrix.org".to_owned(),
            }]
        );

        // 4. SpaceHierarchyUpdated excludes already-joined rooms and sorts remaining previews.
        let hierarchy_out = state.reduce_backend_event(BackendEvent::SpaceHierarchyUpdated {
            space_id: "!ops:matrix.org".to_owned(),
            unjoined_rooms: vec![
                SpaceChildPreview {
                    room_id: "!general:matrix.org".to_owned(),
                    space_id: "!ops:matrix.org".to_owned(),
                    name: "general".to_owned(),
                    topic: String::new(),
                    is_voice: false,
                    via: vec!["matrix.org".to_owned()],
                    member_count: Some(10),
                    join_rule: None,
                },
                SpaceChildPreview {
                    room_id: "!voice:matrix.org".to_owned(),
                    space_id: "!ops:matrix.org".to_owned(),
                    name: "Voice Stage".to_owned(),
                    topic: "Audio".to_owned(),
                    is_voice: true,
                    via: vec!["matrix.org".to_owned()],
                    member_count: Some(4),
                    join_rule: None,
                },
                SpaceChildPreview {
                    room_id: "!alpha:matrix.org".to_owned(),
                    space_id: "!ops:matrix.org".to_owned(),
                    name: "Alpha".to_owned(),
                    topic: "Main".to_owned(),
                    is_voice: false,
                    via: vec!["matrix.org".to_owned()],
                    member_count: Some(7),
                    join_rule: None,
                },
            ],
        });
        assert!(hierarchy_out.state_changed);
        let previews = state.unjoined_rooms_for_space("!ops:matrix.org");
        assert_eq!(previews.len(), 2);
        assert_eq!(previews[0].room_id, "!alpha:matrix.org");
        assert_eq!(previews[0].member_count, Some(7));
        assert_eq!(previews[1].room_id, "!voice:matrix.org");
        assert!(previews[1].is_voice);

        // Unknown space IDs are ignored cleanly.
        let unknown_out = state.reduce_backend_event(BackendEvent::SpaceHierarchyUpdated {
            space_id: "!missing:matrix.org".to_owned(),
            unjoined_rooms: vec![SpaceChildPreview {
                room_id: "!x:matrix.org".to_owned(),
                space_id: "!missing:matrix.org".to_owned(),
                name: "Ghost".to_owned(),
                topic: String::new(),
                is_voice: false,
                via: vec![],
                member_count: None,
                join_rule: None,
            }],
        });
        assert!(!unknown_out.state_changed);
        assert!(state
            .unjoined_rooms_for_space("!missing:matrix.org")
            .is_empty());

        // Logout clears space_unjoined_rooms.
        state.reduce_backend_event(BackendEvent::LoggedOut);
        assert!(state.space_unjoined_rooms.is_empty());
    }

    #[test]
    fn join_space_room_validates_clears_leaving_and_room_entered_removes_preview() {
        let mut state = AppState::empty_logged_out();
        state.reduce_backend_event(BackendEvent::SessionEstablished(SessionMeta {
            homeserver_url: "https://matrix.org".to_owned(),
            user_id: "@alice:matrix.org".to_owned(),
            device_id: "DEV1".to_owned(),
            cross_signing_ready: true,
        }));

        let voice_room = RoomItem {
            id: "!voice:matrix.org".to_owned(),
            space_id: "!ops:matrix.org".to_owned(),
            name: "Studio Voice".to_owned(),
            topic: "Audio".to_owned(),
            kind: RoomKind::Voice,
            is_direct: false,
            dm_peer_mxid: None,
            is_encrypted: true,
            is_invited: false,
            unread_count: 0,
            active_participants: 0,
            last_activity_ts: None,
        };
        let ops_space = SpaceItem {
            id: "!ops:matrix.org".to_owned(),
            code: "OP".to_owned(),
            name: "Ops".to_owned(),
            child_room_ids: vec!["!voice:matrix.org".to_owned()],
            is_synthetic_dm_bucket: false,
        };

        state.reduce_backend_event(BackendEvent::TopologyUpdated {
            spaces: vec![ops_space],
            rooms: vec![voice_room],
            space_topics: BTreeMap::new(),
            space_unjoined_rooms: BTreeMap::new(),
            dm_peer_statuses: BTreeMap::new(),
        });

        // Leave the voice room first so it enters leaving_room_ids and space_unjoined_rooms.
        state.reduce_command(CoreCommand::LeaveRoom {
            room_id: "!voice:matrix.org".to_owned(),
        });
        assert!(state.leaving_room_ids.contains("!voice:matrix.org"));
        assert_eq!(state.unjoined_rooms_for_space("!ops:matrix.org").len(), 1);

        // 1. Blank room_id is rejected with last_error + ErrorOccurred and zero effects.
        let bad = state.reduce_command(CoreCommand::JoinSpaceRoom {
            room_id: "   ".to_owned(),
            via: vec!["matrix.org".to_owned()],
        });
        assert!(bad.state_changed);
        assert!(bad.effects.is_empty());
        assert!(state.last_error.is_some());
        assert!(matches!(
            bad.edge_events.as_slice(),
            [CoreEvent::ErrorOccurred { scope, .. }] if scope == "join_space_room"
        ));

        // 2. Valid JoinSpaceRoom clears leaving_room_ids, sets "Joining room...", and emits JoinSpaceRoom.
        let join = state.reduce_command(CoreCommand::JoinSpaceRoom {
            room_id: " !voice:matrix.org ".to_owned(),
            via: vec![
                " voice.example.org ".to_owned(),
                "".to_owned(),
                "voice.example.org".to_owned(),
                "matrix.org".to_owned(),
            ],
        });
        assert!(join.state_changed);
        assert!(state.last_error.is_none());
        assert!(!state.leaving_room_ids.contains("!voice:matrix.org"));
        assert_eq!(
            state.pending_action_status.as_deref(),
            Some("Joining room...")
        );
        assert_eq!(
            join.effects,
            vec![BackendEffect::JoinSpaceRoom {
                room_id: "!voice:matrix.org".to_owned(),
                via: vec!["voice.example.org".to_owned(), "matrix.org".to_owned(),],
            }]
        );

        // 3. RoomEntered removes the rejoined room from space_unjoined_rooms and clears toast.
        let entered = state.reduce_backend_event(BackendEvent::RoomEntered {
            room_id: "!voice:matrix.org".to_owned(),
        });
        assert!(entered.state_changed);
        assert!(state.pending_action_status.is_none());
        assert!(state.unjoined_rooms_for_space("!ops:matrix.org").is_empty());
        assert!(state.space_unjoined_rooms.is_empty());
    }

    #[test]
    fn select_room_and_space_clear_last_error_and_backend_error_formats_message() {
        let mut state = AppState::empty_logged_out();
        state.reduce_backend_event(BackendEvent::SessionEstablished(SessionMeta {
            homeserver_url: "https://matrix.org".to_owned(),
            user_id: "@alice:matrix.org".to_owned(),
            device_id: "DEV".to_owned(),
            cross_signing_ready: false,
        }));
        state.reduce_backend_event(BackendEvent::TopologyUpdated {
            spaces: vec![SpaceItem {
                id: "!ops:matrix.org".to_owned(),
                code: "OP".to_owned(),
                name: "Ops".to_owned(),
                child_room_ids: vec!["!general:matrix.org".to_owned()],
                is_synthetic_dm_bucket: false,
            }],
            rooms: vec![RoomItem {
                id: "!general:matrix.org".to_owned(),
                space_id: "!ops:matrix.org".to_owned(),
                name: "general".to_owned(),
                topic: String::new(),
                kind: RoomKind::Text,
                is_direct: false,
                dm_peer_mxid: None,
                is_encrypted: false,
                is_invited: false,
                unread_count: 0,
                active_participants: 0,
                last_activity_ts: None,
            }],
            space_topics: BTreeMap::new(),
            space_unjoined_rooms: BTreeMap::new(),
            dm_peer_statuses: BTreeMap::new(),
        });

        let err_out = state.reduce_backend_event(BackendEvent::Error {
            scope: "send_message".to_owned(),
            message: "Matrix protocol error: the server returned an error: [403 / M_FORBIDDEN] User @alice:matrix.org not in room !bad:matrix.org".to_owned(),
        });
        assert!(err_out.state_changed);
        assert_eq!(
            state.last_error.as_deref(),
            Some("Cannot send message: you are not a member of this room.")
        );
        assert!(matches!(
            err_out.edge_events.as_slice(),
            [CoreEvent::ErrorOccurred { scope, message }]
                if scope == "send_message"
                    && message == "Cannot send message: you are not a member of this room."
        ));

        let sel_space =
            state.reduce_command(CoreCommand::SelectSpace("!ops:matrix.org".to_owned()));
        assert!(sel_space.state_changed);
        assert!(state.last_error.is_none());

        state.reduce_backend_event(BackendEvent::Error {
            scope: "room".to_owned(),
            message: "429 M_LIMIT_EXCEEDED".to_owned(),
        });
        assert_eq!(
            state.last_error.as_deref(),
            Some("Rate limited by homeserver — please wait a moment and try again.")
        );

        let sel_room =
            state.reduce_command(CoreCommand::SelectRoom("!general:matrix.org".to_owned()));
        assert!(sel_room.state_changed);
        assert!(state.last_error.is_none());
    }

    #[test]
    fn dm_peer_statuses_update_prune_and_reset_on_lifecycle_events() {
        let mut state = AppState::empty_logged_out();
        let meta = SessionMeta {
            homeserver_url: "https://matrix.org".to_owned(),
            user_id: "@alice:matrix.org".to_owned(),
            device_id: "DEV".to_owned(),
            cross_signing_ready: false,
        };
        state.reduce_backend_event(BackendEvent::SessionEstablished(meta.clone()));

        let dm_bob = RoomItem {
            id: "!dm-bob:matrix.org".to_owned(),
            space_id: SYNTHETIC_DM_SPACE_ID.to_owned(),
            name: "bob".to_owned(),
            topic: String::new(),
            kind: RoomKind::Text,
            is_direct: true,
            dm_peer_mxid: Some("@bob:matrix.org".to_owned()),
            is_encrypted: true,
            is_invited: false,
            unread_count: 0,
            active_participants: 0,
            last_activity_ts: None,
        };
        let dm_carol = RoomItem {
            id: "!dm-carol:matrix.org".to_owned(),
            space_id: SYNTHETIC_DM_SPACE_ID.to_owned(),
            name: "carol".to_owned(),
            topic: String::new(),
            kind: RoomKind::Text,
            is_direct: true,
            dm_peer_mxid: Some("@carol:matrix.org".to_owned()),
            is_encrypted: true,
            is_invited: false,
            unread_count: 0,
            active_participants: 0,
            last_activity_ts: None,
        };

        let mut statuses = BTreeMap::new();
        statuses.insert("!dm-bob:matrix.org".to_owned(), DmPeerStatus::Invited);
        statuses.insert("!dm-carol:matrix.org".to_owned(), DmPeerStatus::Joined);
        statuses.insert("!stale-dm:matrix.org".to_owned(), DmPeerStatus::Left);

        state.reduce_backend_event(BackendEvent::TopologyUpdated {
            spaces: Vec::new(),
            rooms: vec![dm_bob.clone(), dm_carol],
            space_topics: BTreeMap::new(),
            space_unjoined_rooms: BTreeMap::new(),
            dm_peer_statuses: statuses,
        });

        assert_eq!(
            state.dm_peer_status("!dm-bob:matrix.org"),
            Some(DmPeerStatus::Invited)
        );
        assert_eq!(
            state.dm_peer_status("!dm-carol:matrix.org"),
            Some(DmPeerStatus::Joined)
        );
        // Stale room not in `rooms` is pruned.
        assert_eq!(state.dm_peer_status("!stale-dm:matrix.org"), None);

        // Next TopologyUpdated drops !dm-carol -> its status is pruned.
        let mut next_statuses = BTreeMap::new();
        next_statuses.insert("!dm-bob:matrix.org".to_owned(), DmPeerStatus::Joined);
        state.reduce_backend_event(BackendEvent::TopologyUpdated {
            spaces: Vec::new(),
            rooms: vec![dm_bob.clone()],
            space_topics: BTreeMap::new(),
            space_unjoined_rooms: BTreeMap::new(),
            dm_peer_statuses: next_statuses,
        });
        assert_eq!(
            state.dm_peer_status("!dm-bob:matrix.org"),
            Some(DmPeerStatus::Joined)
        );
        assert_eq!(state.dm_peer_status("!dm-carol:matrix.org"), None);

        // Reset on SessionEstablished, SessionExpired, AuthFailed, LoggedOut.
        state.reduce_backend_event(BackendEvent::SessionEstablished(meta.clone()));
        assert!(state.dm_peer_statuses.is_empty());

        let mut one_status = BTreeMap::new();
        one_status.insert("!dm-bob:matrix.org".to_owned(), DmPeerStatus::Left);
        state.reduce_backend_event(BackendEvent::TopologyUpdated {
            spaces: Vec::new(),
            rooms: vec![dm_bob.clone()],
            space_topics: BTreeMap::new(),
            space_unjoined_rooms: BTreeMap::new(),
            dm_peer_statuses: one_status.clone(),
        });
        assert_eq!(
            state.dm_peer_status("!dm-bob:matrix.org"),
            Some(DmPeerStatus::Left)
        );

        state.reduce_backend_event(BackendEvent::SessionExpired {
            reason: "expired".to_owned(),
            soft_logout: false,
        });
        assert!(state.dm_peer_statuses.is_empty());

        state.reduce_backend_event(BackendEvent::SessionEstablished(meta));
        state.reduce_backend_event(BackendEvent::TopologyUpdated {
            spaces: Vec::new(),
            rooms: vec![dm_bob.clone()],
            space_topics: BTreeMap::new(),
            space_unjoined_rooms: BTreeMap::new(),
            dm_peer_statuses: one_status.clone(),
        });
        state.reduce_backend_event(BackendEvent::AuthFailed {
            homeserver_url: "https://matrix.org".to_owned(),
            username: "@alice:matrix.org".to_owned(),
            reason: "bad".to_owned(),
        });
        assert!(state.dm_peer_statuses.is_empty());

        state.reduce_backend_event(BackendEvent::TopologyUpdated {
            spaces: Vec::new(),
            rooms: vec![dm_bob],
            space_topics: BTreeMap::new(),
            space_unjoined_rooms: BTreeMap::new(),
            dm_peer_statuses: one_status,
        });
        assert!(!state.dm_peer_statuses.is_empty());
        state.reduce_backend_event(BackendEvent::LoggedOut);
        assert!(state.dm_peer_statuses.is_empty());
    }

    #[test]
    fn retry_and_dismiss_failed_message_handle_delivery_state_and_preserve_context() {
        let mut state = AppState::empty_logged_out();
        state.reduce_backend_event(BackendEvent::SessionEstablished(SessionMeta {
            homeserver_url: "https://matrix.org".to_owned(),
            user_id: "@alice:matrix.org".to_owned(),
            device_id: "DEV".to_owned(),
            cross_signing_ready: false,
        }));
        state.reduce_backend_event(BackendEvent::TopologyUpdated {
            spaces: Vec::new(),
            rooms: vec![RoomItem {
                id: "!room:matrix.org".to_owned(),
                space_id: SYNTHETIC_DM_SPACE_ID.to_owned(),
                name: "room".to_owned(),
                topic: String::new(),
                kind: RoomKind::Text,
                is_direct: false,
                dm_peer_mxid: None,
                is_encrypted: false,
                is_invited: false,
                unread_count: 0,
                active_participants: 0,
                last_activity_ts: None,
            }],
            space_topics: BTreeMap::new(),
            space_unjoined_rooms: BTreeMap::new(),
            dm_peer_statuses: BTreeMap::new(),
        });

        // Insert a sent message first so reply_to_event_id resolves cleanly.
        state.reduce_backend_event(BackendEvent::TimelineDiff {
            room_id: "!room:matrix.org".to_owned(),
            items: vec![TimelineEventItem {
                event_id: "$parent".to_owned(),
                room_id: "!room:matrix.org".to_owned(),
                sender: "@bob:matrix.org".to_owned(),
                sender_display_name: Some("Bob".to_owned()),
                timestamp_ms: 100,
                formatted_time: "12:00:00".to_owned(),
                payload: TimelinePayload::Text {
                    body: "hello".to_owned(),
                    inline_emotes: BTreeMap::new(),
                },
                in_reply_to: None,
                thread_root_id: None,
                thread_summary: None,
                reactions: Vec::new(),
                is_encrypted: false,
                delivery: DeliveryState::Sent,
                is_edited: false,
                latest_edit_ts_ms: None,
            }],
            prepend_history: false,
            has_more_back: None,
        });

        // Send a message with reply + thread context, then fail it.
        state.reduce_command(CoreCommand::SendMessage {
            room_id: "!room:matrix.org".to_owned(),
            client_txn_id: "txn-fail-1".to_owned(),
            body: "**retry** me".to_owned(),
            reply_to_event_id: Some("$parent".to_owned()),
            thread_root_event_id: Some("$thread-root".to_owned()),
        });
        state.reduce_backend_event(BackendEvent::MessageDeliveryFailed {
            room_id: "!room:matrix.org".to_owned(),
            client_txn_id: "txn-fail-1".to_owned(),
            error: "429 M_LIMIT_EXCEEDED".to_owned(),
        });
        assert!(state.last_error.is_some());

        // Retry unknown or non-failed message is a no-op.
        let noop_unknown = state.reduce_command(CoreCommand::RetryFailedMessage {
            room_id: "!room:matrix.org".to_owned(),
            message_id: "missing".to_owned(),
        });
        assert!(!noop_unknown.state_changed);
        assert!(noop_unknown.effects.is_empty());

        let noop_sent = state.reduce_command(CoreCommand::RetryFailedMessage {
            room_id: "!room:matrix.org".to_owned(),
            message_id: "$parent".to_owned(),
        });
        assert!(!noop_sent.state_changed);
        assert!(noop_sent.effects.is_empty());

        // Retry failed message transitions it back to Sending and re-emits SendMessage.
        let retry_out = state.reduce_command(CoreCommand::RetryFailedMessage {
            room_id: "!room:matrix.org".to_owned(),
            message_id: "txn-fail-1".to_owned(),
        });
        assert!(retry_out.state_changed);
        assert!(state.last_error.is_none());
        assert_eq!(
            retry_out.effects,
            vec![BackendEffect::SendMessage {
                room_id: "!room:matrix.org".to_owned(),
                client_txn_id: "txn-fail-1".to_owned(),
                body: "**retry** me".to_owned(),
                formatted_html: Some("<strong>retry</strong> me".to_owned()),
                reply_to_event_id: Some("$parent".to_owned()),
                thread_root_event_id: Some("$thread-root".to_owned()),
            }]
        );
        let retried_item = state.timelines["!room:matrix.org"]
            .items
            .iter()
            .find(|i| i.event_id == "txn-fail-1")
            .expect("retried item present");
        assert_eq!(
            retried_item.delivery,
            DeliveryState::Sending {
                client_txn_id: "txn-fail-1".to_owned()
            }
        );

        // Fail again and dismiss.
        state.reduce_backend_event(BackendEvent::MessageDeliveryFailed {
            room_id: "!room:matrix.org".to_owned(),
            client_txn_id: "txn-fail-1".to_owned(),
            error: "request timed out".to_owned(),
        });

        // Dismissing a sent message is a no-op.
        let dismiss_sent = state.reduce_command(CoreCommand::DismissFailedMessage {
            room_id: "!room:matrix.org".to_owned(),
            message_id: "$parent".to_owned(),
        });
        assert!(!dismiss_sent.state_changed);

        // Dismissing the failed message removes it cleanly while preserving sent messages.
        let dismiss_out = state.reduce_command(CoreCommand::DismissFailedMessage {
            room_id: "!room:matrix.org".to_owned(),
            message_id: "txn-fail-1".to_owned(),
        });
        assert!(dismiss_out.state_changed);
        let items = &state.timelines["!room:matrix.org"].items;
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].event_id, "$parent");
    }

    #[test]
    fn room_entered_for_space_selects_space_and_first_child_never_space_as_room() {
        let mut state = AppState::empty_logged_out();
        state.reduce_backend_event(BackendEvent::TopologyUpdated {
            spaces: vec![SpaceItem {
                id: "!space-empty:matrix.org".to_owned(),
                code: "SE".to_owned(),
                name: "Space Empty".to_owned(),
                child_room_ids: Vec::new(),
                is_synthetic_dm_bucket: false,
            }],
            rooms: Vec::new(),
            space_topics: BTreeMap::new(),
            space_unjoined_rooms: BTreeMap::new(),
            dm_peer_statuses: BTreeMap::new(),
        });

        let join_cmd = state.reduce_command(CoreCommand::JoinRoom {
            room_id: "https://matrix.to/#/#empty-space:matrix.org?via=matrix.org".to_owned(),
        });
        assert!(join_cmd.state_changed);
        assert_eq!(
            state.active_loading_toast().as_deref(),
            Some("Joining room...")
        );
        state.last_error = Some("stale error".to_owned());

        let entered = state.reduce_backend_event(BackendEvent::RoomEntered {
            room_id: "!space-empty:matrix.org".to_owned(),
        });
        assert!(entered.state_changed);
        assert_eq!(state.active_space_id, "!space-empty:matrix.org");
        assert!(state.active_room_id.is_empty());
        assert_ne!(state.active_room_id, "!space-empty:matrix.org");
        assert_eq!(state.active_loading_toast(), None);
        assert_eq!(state.last_error, None);
        assert_eq!(
            entered.effects,
            vec![BackendEffect::FetchSpaceHierarchy {
                space_id: "!space-empty:matrix.org".to_owned(),
            }]
        );

        // When the Space has joined child rooms, RoomEntered selects the Space and its first child.
        state.reduce_backend_event(BackendEvent::TopologyUpdated {
            spaces: vec![SpaceItem {
                id: "!space-with-kids:matrix.org".to_owned(),
                code: "SK".to_owned(),
                name: "Space Kids".to_owned(),
                child_room_ids: vec!["!child-a:matrix.org".to_owned()],
                is_synthetic_dm_bucket: false,
            }],
            rooms: vec![RoomItem {
                id: "!child-a:matrix.org".to_owned(),
                space_id: "!space-with-kids:matrix.org".to_owned(),
                name: "general".to_owned(),
                topic: String::new(),
                kind: RoomKind::Text,
                is_direct: false,
                dm_peer_mxid: None,
                is_encrypted: true,
                is_invited: false,
                unread_count: 3,
                active_participants: 0,
                last_activity_ts: None,
            }],
            space_topics: BTreeMap::new(),
            space_unjoined_rooms: BTreeMap::new(),
            dm_peer_statuses: BTreeMap::new(),
        });

        let entered_with_kids = state.reduce_backend_event(BackendEvent::RoomEntered {
            room_id: "!space-with-kids:matrix.org".to_owned(),
        });
        assert!(entered_with_kids.state_changed);
        assert_eq!(state.active_space_id, "!space-with-kids:matrix.org");
        assert_eq!(state.active_room_id, "!child-a:matrix.org");
        assert_eq!(state.rooms[0].unread_count, 0);
    }

    #[test]
    fn room_entered_before_topology_updated_promotes_space_cleanly() {
        let mut state = AppState::empty_logged_out();
        let entered = state.reduce_backend_event(BackendEvent::RoomEntered {
            room_id: "!new-space:matrix.org".to_owned(),
        });
        assert!(entered.state_changed);
        assert!(state.active_room_id.is_empty());

        let topo = state.reduce_backend_event(BackendEvent::TopologyUpdated {
            spaces: vec![SpaceItem {
                id: "!new-space:matrix.org".to_owned(),
                code: "NS".to_owned(),
                name: "New Space".to_owned(),
                child_room_ids: Vec::new(),
                is_synthetic_dm_bucket: false,
            }],
            rooms: Vec::new(),
            space_topics: BTreeMap::new(),
            space_unjoined_rooms: BTreeMap::new(),
            dm_peer_statuses: BTreeMap::new(),
        });
        assert!(topo.state_changed);
        assert_eq!(state.active_space_id, "!new-space:matrix.org");
        assert!(state.active_room_id.is_empty());
        assert_ne!(state.active_room_id, "!new-space:matrix.org");
    }

    #[test]
    fn room_members_and_moderation_reducers_validate_cache_prune_and_reset() {
        use crate::domain::{
            classify_member_role, RoomMemberItem, RoomMemberMembership, RoomMembersSnapshot,
        };

        let mut state = AppState::empty_logged_out();
        let meta = SessionMeta {
            homeserver_url: "https://matrix.org".to_owned(),
            user_id: "@alice:matrix.org".to_owned(),
            device_id: "DEV1".to_owned(),
            cross_signing_ready: true,
        };
        state.reduce_backend_event(BackendEvent::SessionEstablished(meta.clone()));
        state.reduce_backend_event(BackendEvent::TopologyUpdated {
            spaces: Vec::new(),
            rooms: vec![
                RoomItem {
                    id: "!r1:matrix.org".to_owned(),
                    space_id: String::new(),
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
                },
                RoomItem {
                    id: "!r2:matrix.org".to_owned(),
                    space_id: String::new(),
                    name: "ops".to_owned(),
                    topic: String::new(),
                    kind: RoomKind::Text,
                    is_direct: false,
                    dm_peer_mxid: None,
                    is_encrypted: true,
                    is_invited: false,
                    unread_count: 0,
                    active_participants: 0,
                    last_activity_ts: None,
                },
            ],
            space_topics: BTreeMap::new(),
            space_unjoined_rooms: BTreeMap::new(),
            dm_peer_statuses: BTreeMap::new(),
        });

        // 1. Blank FetchRoomMembers is a no-op
        assert!(
            !state
                .reduce_command(CoreCommand::FetchRoomMembers {
                    room_id: "   ".to_owned(),
                })
                .state_changed
        );
        assert!(state.loading_members_room_id.is_none());

        // 2. Valid FetchRoomMembers sets loading_members_room_id and emits effect
        let fetch_out = state.reduce_command(CoreCommand::FetchRoomMembers {
            room_id: " !r1:matrix.org ".to_owned(),
        });
        assert!(fetch_out.state_changed);
        assert_eq!(
            state.loading_members_room_id.as_deref(),
            Some("!r1:matrix.org")
        );
        assert_eq!(
            fetch_out.effects,
            vec![BackendEffect::FetchRoomMembers {
                room_id: "!r1:matrix.org".to_owned(),
            }]
        );

        // 3. Error with scope "fetch_room_members" clears loading_members_room_id
        state.reduce_backend_event(BackendEvent::Error {
            scope: "fetch_room_members".to_owned(),
            message: "timeout".to_owned(),
        });
        assert!(state.loading_members_room_id.is_none());

        // 4. InviteUserToRoom rejects invalid MXID without effects
        let bad_invite = state.reduce_command(CoreCommand::InviteUserToRoom {
            room_id: "!r1:matrix.org".to_owned(),
            user_id: "not-a-user".to_owned(),
        });
        assert!(bad_invite.effects.is_empty());
        assert!(state.last_error.is_some());

        // 5. KickUser / BanUser reject self-moderation
        let self_kick = state.reduce_command(CoreCommand::KickUser {
            room_id: "!r1:matrix.org".to_owned(),
            user_id: " @alice:matrix.org ".to_owned(),
            reason: None,
        });
        assert!(self_kick.effects.is_empty());
        assert!(state
            .last_error
            .as_deref()
            .is_some_and(|e| e.contains("kick yourself")));

        let self_ban = state.reduce_command(CoreCommand::BanUser {
            room_id: "!r1:matrix.org".to_owned(),
            user_id: "@alice:matrix.org".to_owned(),
            reason: Some("spam".to_owned()),
        });
        assert!(self_ban.effects.is_empty());
        assert!(state
            .last_error
            .as_deref()
            .is_some_and(|e| e.contains("ban yourself")));

        // 6. Valid KickUser normalizes reason, sets pending_action_status, and emits effect
        let kick_out = state.reduce_command(CoreCommand::KickUser {
            room_id: "!r1:matrix.org".to_owned(),
            user_id: " @bob:matrix.org ".to_owned(),
            reason: Some("   ".to_owned()),
        });
        assert!(state.last_error.is_none());
        assert_eq!(
            state.pending_action_status.as_deref(),
            Some("Kicking user...")
        );
        assert_eq!(
            kick_out.effects,
            vec![BackendEffect::KickUser {
                room_id: "!r1:matrix.org".to_owned(),
                user_id: "@bob:matrix.org".to_owned(),
                reason: None,
            }]
        );

        // 7. RoomMembersUpdated caches snapshot and clears loading + moderation toast
        state.loading_members_room_id = Some("!r1:matrix.org".to_owned());
        let snap = RoomMembersSnapshot {
            members: vec![RoomMemberItem {
                user_id: "@alice:matrix.org".to_owned(),
                display_name: "Alice".to_owned(),
                avatar_url: None,
                membership: RoomMemberMembership::Joined,
                power_level: 100,
                role: classify_member_role(100),
            }],
            local_power_level: 100,
            invite_level: 0,
            kick_level: 50,
            ban_level: 50,
            ..RoomMembersSnapshot::default()
        };
        state.reduce_backend_event(BackendEvent::RoomMembersUpdated {
            room_id: "!r1:matrix.org".to_owned(),
            snapshot: snap.clone(),
        });
        assert_eq!(state.room_members_for("!r1:matrix.org"), Some(&snap));
        assert!(state.loading_members_room_id.is_none());
        assert!(state.pending_action_status.is_none());

        // 8. Cache second room, then prune via LeaveRoom and TopologyUpdated
        state.reduce_backend_event(BackendEvent::RoomMembersUpdated {
            room_id: "!r2:matrix.org".to_owned(),
            snapshot: snap.clone(),
        });
        state.reduce_command(CoreCommand::LeaveRoom {
            room_id: "!r1:matrix.org".to_owned(),
        });
        assert!(state.room_members_for("!r1:matrix.org").is_none());
        assert!(state.room_members_for("!r2:matrix.org").is_some());

        state.reduce_backend_event(BackendEvent::TopologyUpdated {
            spaces: Vec::new(),
            rooms: Vec::new(),
            space_topics: BTreeMap::new(),
            space_unjoined_rooms: BTreeMap::new(),
            dm_peer_statuses: BTreeMap::new(),
        });
        assert!(state.room_members.is_empty());

        // 9. LoggedOut resets room_members and loading_members_room_id
        state.reduce_backend_event(BackendEvent::RoomMembersUpdated {
            room_id: "!r1:matrix.org".to_owned(),
            snapshot: snap,
        });
        state.loading_members_room_id = Some("!r1:matrix.org".to_owned());
        state.reduce_backend_event(BackendEvent::LoggedOut);
        assert!(state.room_members.is_empty());
        assert!(state.loading_members_room_id.is_none());
    }

    #[test]
    fn unban_user_tracks_busy_state_and_live_refresh_clears_banned_entry() {
        use crate::{BannedMemberItem, RoomMembersSnapshot};

        let mut state = AppState::empty_logged_out();
        state.auth = AuthState::LoggedIn(SessionMeta {
            user_id: "@admin:matrix.org".to_owned(),
            homeserver_url: "https://matrix.org".to_owned(),
            device_id: "DEV".to_owned(),
            cross_signing_ready: true,
        });

        let banned_bob = BannedMemberItem {
            user_id: "@bob:matrix.org".to_owned(),
            display_name: "Bob".to_owned(),
            avatar_url: None,
            reason: Some("Spam".to_owned()),
            power_level: 0,
        };
        let initial_snap = RoomMembersSnapshot {
            banned_members: vec![banned_bob],
            local_power_level: 100,
            ban_level: 50,
            ..RoomMembersSnapshot::default()
        };
        state.reduce_backend_event(BackendEvent::RoomMembersUpdated {
            room_id: "!r1:matrix.org".to_owned(),
            snapshot: initial_snap,
        });
        assert_eq!(
            state
                .room_members_for("!r1:matrix.org")
                .unwrap()
                .banned_members
                .len(),
            1
        );

        // Dispatching UnbanUser marks loading_members_room_id busy and emits BackendEffect::UnbanUser.
        let out = state.reduce_command(CoreCommand::UnbanUser {
            room_id: "!r1:matrix.org".to_owned(),
            user_id: "@bob:matrix.org".to_owned(),
            reason: None,
        });
        assert_eq!(
            state.loading_members_room_id.as_deref(),
            Some("!r1:matrix.org")
        );
        assert!(out.effects.iter().any(|e| matches!(
            e,
            BackendEffect::UnbanUser { room_id, user_id, .. }
            if room_id == "!r1:matrix.org" && user_id == "@bob:matrix.org"
        )));

        // Error clears busy state and records room_settings_last_error.
        state.reduce_backend_event(BackendEvent::Error {
            scope: "unban_user".to_owned(),
            message: "M_FORBIDDEN".to_owned(),
        });
        assert!(state.loading_members_room_id.is_none());
        assert!(state.room_settings_last_error.is_some());

        // Retry succeeds: live RoomMembersUpdated removes banned user and clears busy state.
        let _ = state.reduce_command(CoreCommand::UnbanUser {
            room_id: "!r1:matrix.org".to_owned(),
            user_id: "@bob:matrix.org".to_owned(),
            reason: None,
        });
        assert_eq!(
            state.loading_members_room_id.as_deref(),
            Some("!r1:matrix.org")
        );
        state.reduce_backend_event(BackendEvent::RoomMembersUpdated {
            room_id: "!r1:matrix.org".to_owned(),
            snapshot: RoomMembersSnapshot {
                banned_members: Vec::new(),
                local_power_level: 100,
                ban_level: 50,
                ..RoomMembersSnapshot::default()
            },
        });
        assert!(state.loading_members_room_id.is_none());
        assert!(state
            .room_members_for("!r1:matrix.org")
            .unwrap()
            .banned_members
            .is_empty());
    }

    #[test]
    fn room_settings_commands_validate_cache_and_prune_lifecycle() {
        use crate::domain::{
            RoomAliasAction, RoomJoinRuleMode, RoomSettingsPermissions, RoomSettingsSnapshot,
        };
        use crate::protocol::ReduceOutcome;

        let mut state = AppState::empty_logged_out();

        // 1. FetchRoomSettings ignores blank room_id and caches loading ID for valid room_id
        let noop = state.reduce_command(CoreCommand::FetchRoomSettings {
            room_id: "   ".to_owned(),
        });
        assert_eq!(noop, ReduceOutcome::noop());
        assert!(state.loading_room_settings_id.is_none());

        let fetch_out = state.reduce_command(CoreCommand::FetchRoomSettings {
            room_id: " !r1:matrix.org ".to_owned(),
        });
        assert!(fetch_out.state_changed);
        assert_eq!(
            fetch_out.effects,
            vec![BackendEffect::FetchRoomSettings {
                room_id: "!r1:matrix.org".to_owned()
            }]
        );
        assert_eq!(
            state.loading_room_settings_id.as_deref(),
            Some("!r1:matrix.org")
        );

        // Error with scope fetch_room_settings clears loading_room_settings_id
        state.reduce_backend_event(BackendEvent::Error {
            scope: "fetch_room_settings".to_owned(),
            message: "boom".to_owned(),
        });
        assert!(state.loading_room_settings_id.is_none());

        // 2. UpdateRoomProfile rejects empty name and normalizes empty topic to None
        let bad_profile = state.reduce_command(CoreCommand::UpdateRoomProfile {
            room_id: "!r1:matrix.org".to_owned(),
            name: "   ".to_owned(),
            topic: Some("hello".to_owned()),
        });
        assert!(bad_profile.effects.is_empty());
        assert!(state.last_error.is_some());

        let good_profile = state.reduce_command(CoreCommand::UpdateRoomProfile {
            room_id: " !r1:matrix.org ".to_owned(),
            name: "  General  ".to_owned(),
            topic: Some("   ".to_owned()),
        });
        assert_eq!(
            good_profile.effects,
            vec![BackendEffect::UpdateRoomProfile {
                room_id: "!r1:matrix.org".to_owned(),
                name: "General".to_owned(),
                topic: None,
            }]
        );
        assert_eq!(
            state.pending_action_status.as_deref(),
            Some("Saving room settings...")
        );
        assert!(state.last_error.is_none());

        // 3. SetRoomAvatar rejects blank path and emits effect for valid path
        let bad_avatar = state.reduce_command(CoreCommand::SetRoomAvatar {
            room_id: "!r1:matrix.org".to_owned(),
            file_path: "  ".to_owned(),
        });
        assert!(bad_avatar.effects.is_empty());
        assert!(state.last_error.is_some());

        let good_avatar = state.reduce_command(CoreCommand::SetRoomAvatar {
            room_id: "!r1:matrix.org".to_owned(),
            file_path: " /tmp/avatar.png ".to_owned(),
        });
        assert_eq!(
            good_avatar.effects,
            vec![BackendEffect::SetRoomAvatar {
                room_id: "!r1:matrix.org".to_owned(),
                file_path: "/tmp/avatar.png".to_owned(),
            }]
        );
        assert_eq!(
            state.pending_action_status.as_deref(),
            Some("Updating room avatar...")
        );

        // 4. UpdateRoomJoinRule allows Knock & KnockRestricted on supported versions, rejects Other and invalid Space IDs
        let good_knock = state.reduce_command(CoreCommand::UpdateRoomJoinRule {
            room_id: "!r1:matrix.org".to_owned(),
            join_rule: RoomJoinRuleMode::Knock,
        });
        assert_eq!(
            good_knock.effects,
            vec![BackendEffect::UpdateRoomJoinRule {
                room_id: "!r1:matrix.org".to_owned(),
                join_rule: RoomJoinRuleMode::Knock,
            }]
        );
        let bad_other = state.reduce_command(CoreCommand::UpdateRoomJoinRule {
            room_id: "!r1:matrix.org".to_owned(),
            join_rule: RoomJoinRuleMode::Other("custom".to_owned()),
        });
        assert!(bad_other.effects.is_empty());
        let bad_restricted = state.reduce_command(CoreCommand::UpdateRoomJoinRule {
            room_id: "!r1:matrix.org".to_owned(),
            join_rule: RoomJoinRuleMode::Restricted {
                allow_space_id: "#not-an-id:matrix.org".to_owned(),
            },
        });
        assert!(bad_restricted.effects.is_empty());
        assert!(state.last_error.is_some());

        let good_restricted = state.reduce_command(CoreCommand::UpdateRoomJoinRule {
            room_id: "!r1:matrix.org".to_owned(),
            join_rule: RoomJoinRuleMode::Restricted {
                allow_space_id: " !space:matrix.org ".to_owned(),
            },
        });
        assert_eq!(
            good_restricted.effects,
            vec![BackendEffect::UpdateRoomJoinRule {
                room_id: "!r1:matrix.org".to_owned(),
                join_rule: RoomJoinRuleMode::Restricted {
                    allow_space_id: "!space:matrix.org".to_owned(),
                },
            }]
        );

        // 5. ManageRoomAlias validates aliases
        let bad_alias = state.reduce_command(CoreCommand::ManageRoomAlias {
            room_id: "!r1:matrix.org".to_owned(),
            action: RoomAliasAction::Add {
                alias: "not-an-alias".to_owned(),
            },
        });
        assert!(bad_alias.effects.is_empty());
        assert!(state.last_error.is_some());

        let good_alias = state.reduce_command(CoreCommand::ManageRoomAlias {
            room_id: "!r1:matrix.org".to_owned(),
            action: RoomAliasAction::SetCanonical {
                alias: Some(" #gen:matrix.org ".to_owned()),
            },
        });
        assert_eq!(
            good_alias.effects,
            vec![BackendEffect::ManageRoomAlias {
                room_id: "!r1:matrix.org".to_owned(),
                action: RoomAliasAction::SetCanonical {
                    alias: Some("#gen:matrix.org".to_owned()),
                },
            }]
        );

        // 6. EnableRoomEncryption emits effect when unencrypted, then no-ops once cached encrypted
        let enc_out = state.reduce_command(CoreCommand::EnableRoomEncryption {
            room_id: "!r1:matrix.org".to_owned(),
        });
        assert_eq!(
            enc_out.effects,
            vec![BackendEffect::EnableRoomEncryption {
                room_id: "!r1:matrix.org".to_owned(),
            }]
        );

        let snap = RoomSettingsSnapshot {
            room_id: "!r1:matrix.org".to_owned(),
            name: "General".to_owned(),
            topic: String::new(),
            avatar_url: None,
            join_rule: RoomJoinRuleMode::Invite,
            canonical_alias: Some("#gen:matrix.org".to_owned()),
            alt_aliases: Vec::new(),
            is_encrypted: true,
            history_visibility: RoomHistoryVisibility::Shared,
            guest_access: false,
            server_acl: None,
            room_version: Some("11".to_owned()),
            supports_knock: true,
            supports_knock_restricted: true,
            permissions: RoomSettingsPermissions::default(),
            local_power_level: 100,
            power_levels: crate::domain::RoomPowerLevelsPolicy::default(),
        };
        state.loading_room_settings_id = Some("!r1:matrix.org".to_owned());
        state.last_error = Some("stale".to_owned());
        state.reduce_backend_event(BackendEvent::RoomSettingsUpdated {
            room_id: "!r1:matrix.org".to_owned(),
            snapshot: snap.clone(),
        });
        assert_eq!(state.room_settings_for("!r1:matrix.org"), Some(&snap));
        assert!(state.loading_room_settings_id.is_none());
        assert!(state.pending_action_status.is_none());
        assert!(state.last_error.is_none());

        let dup_enc = state.reduce_command(CoreCommand::EnableRoomEncryption {
            room_id: "!r1:matrix.org".to_owned(),
        });
        assert_eq!(dup_enc, ReduceOutcome::noop());

        // 7. Prune via LeaveRoom and TopologyUpdated, and reset on LoggedOut
        state.reduce_backend_event(BackendEvent::RoomSettingsUpdated {
            room_id: "!r2:matrix.org".to_owned(),
            snapshot: snap.clone(),
        });
        state.reduce_command(CoreCommand::LeaveRoom {
            room_id: "!r1:matrix.org".to_owned(),
        });
        assert!(state.room_settings_for("!r1:matrix.org").is_none());
        assert!(state.room_settings_for("!r2:matrix.org").is_some());

        state.reduce_backend_event(BackendEvent::TopologyUpdated {
            spaces: Vec::new(),
            rooms: Vec::new(),
            space_topics: BTreeMap::new(),
            space_unjoined_rooms: BTreeMap::new(),
            dm_peer_statuses: BTreeMap::new(),
        });
        assert!(state.room_settings.is_empty());

        state.reduce_backend_event(BackendEvent::RoomSettingsUpdated {
            room_id: "!r1:matrix.org".to_owned(),
            snapshot: snap,
        });
        state.loading_room_settings_id = Some("!r1:matrix.org".to_owned());
        state.reduce_backend_event(BackendEvent::LoggedOut);
        assert!(state.room_settings.is_empty());
        assert!(state.loading_room_settings_id.is_none());
    }

    #[test]
    fn typing_state_and_stop_typing_on_room_switch_and_send() {
        let mut state = AppState::empty_logged_out();
        state.reduce_backend_event(BackendEvent::SessionEstablished(SessionMeta {
            homeserver_url: "https://hs".to_owned(),
            user_id: "@me:hs".to_owned(),
            device_id: "DEV".to_owned(),
            cross_signing_ready: true,
        }));
        state.reduce_backend_event(BackendEvent::TopologyUpdated {
            spaces: Vec::new(),
            rooms: vec![
                RoomItem {
                    id: "!r1:hs".to_owned(),
                    space_id: SYNTHETIC_DM_SPACE_ID.to_owned(),
                    name: "r1".to_owned(),
                    topic: String::new(),
                    kind: RoomKind::Text,
                    is_direct: false,
                    dm_peer_mxid: None,
                    is_encrypted: true,
                    is_invited: false,
                    unread_count: 0,
                    active_participants: 0,
                    last_activity_ts: None,
                },
                RoomItem {
                    id: "!r2:hs".to_owned(),
                    space_id: SYNTHETIC_DM_SPACE_ID.to_owned(),
                    name: "r2".to_owned(),
                    topic: String::new(),
                    kind: RoomKind::Text,
                    is_direct: false,
                    dm_peer_mxid: None,
                    is_encrypted: true,
                    is_invited: false,
                    unread_count: 0,
                    active_participants: 0,
                    last_activity_ts: None,
                },
            ],
            space_topics: BTreeMap::new(),
            space_unjoined_rooms: BTreeMap::new(),
            dm_peer_statuses: BTreeMap::new(),
        });

        state.reduce_command(CoreCommand::SelectRoom("!r1:hs".to_owned()));

        // Remote typing filters out self
        let out = state.reduce_backend_event(BackendEvent::TypingUsersUpdated {
            room_id: "!r1:hs".to_owned(),
            users: vec![
                TypingUser {
                    user_id: "@me:hs".to_owned(),
                    display_name: "Me".to_owned(),
                },
                TypingUser {
                    user_id: "@bob:hs".to_owned(),
                    display_name: "Bob".to_owned(),
                },
            ],
        });
        assert!(out.state_changed);
        assert_eq!(state.typing_users_for("!r1:hs").len(), 1);
        assert_eq!(state.typing_users_for("!r1:hs")[0].user_id, "@bob:hs");

        // Local typing -> switching room emits SetTyping(false) for previous room
        let typing_out = state.reduce_command(CoreCommand::SetTyping {
            room_id: "!r1:hs".to_owned(),
            typing: true,
        });
        assert_eq!(
            typing_out.effects,
            vec![BackendEffect::SetTyping {
                room_id: "!r1:hs".to_owned(),
                typing: true,
            }]
        );

        let switch_out = state.reduce_command(CoreCommand::SelectRoom("!r2:hs".to_owned()));
        assert_eq!(
            switch_out.effects,
            vec![BackendEffect::SetTyping {
                room_id: "!r1:hs".to_owned(),
                typing: false,
            }]
        );

        // Switching again without local typing does NOT emit SetTyping(false)
        let switch_back = state.reduce_command(CoreCommand::SelectRoom("!r1:hs".to_owned()));
        assert!(switch_back.effects.is_empty());

        // Sending a message clears local typing so subsequent room switch doesn't emit stop-typing
        state.reduce_command(CoreCommand::SetTyping {
            room_id: "!r1:hs".to_owned(),
            typing: true,
        });
        state.reduce_command(CoreCommand::SendMessage {
            room_id: "!r1:hs".to_owned(),
            client_txn_id: "txn-1".to_owned(),
            body: "hello".to_owned(),
            reply_to_event_id: None,
            thread_root_event_id: None,
        });
        let switch_after_send = state.reduce_command(CoreCommand::SelectRoom("!r2:hs".to_owned()));
        assert!(switch_after_send.effects.is_empty());
    }

    #[test]
    fn read_receipts_unread_divider_freeze_prune_and_logout_reset() {
        let mut state = AppState::empty_logged_out();
        state.reduce_backend_event(BackendEvent::SessionEstablished(SessionMeta {
            homeserver_url: "https://hs".to_owned(),
            user_id: "@me:hs".to_owned(),
            device_id: "DEV".to_owned(),
            cross_signing_ready: true,
        }));
        state.reduce_backend_event(BackendEvent::TopologyUpdated {
            spaces: Vec::new(),
            rooms: vec![
                RoomItem {
                    id: "!r1:hs".to_owned(),
                    space_id: SYNTHETIC_DM_SPACE_ID.to_owned(),
                    name: "r1".to_owned(),
                    topic: String::new(),
                    kind: RoomKind::Text,
                    is_direct: false,
                    dm_peer_mxid: None,
                    is_encrypted: true,
                    is_invited: false,
                    unread_count: 2,
                    active_participants: 0,
                    last_activity_ts: None,
                },
                RoomItem {
                    id: "!r2:hs".to_owned(),
                    space_id: SYNTHETIC_DM_SPACE_ID.to_owned(),
                    name: "r2".to_owned(),
                    topic: String::new(),
                    kind: RoomKind::Text,
                    is_direct: false,
                    dm_peer_mxid: None,
                    is_encrypted: true,
                    is_invited: false,
                    unread_count: 0,
                    active_participants: 0,
                    last_activity_ts: None,
                },
            ],
            space_topics: BTreeMap::new(),
            space_unjoined_rooms: BTreeMap::new(),
            dm_peer_statuses: BTreeMap::new(),
        });

        // Known last_read_event_id for !r1:hs before entering
        state.reduce_backend_event(BackendEvent::RoomReadStateUpdated {
            room_id: "!r1:hs".to_owned(),
            last_read_event_id: Some("$e1".to_owned()),
            receipts_by_event: None,
        });

        // Entering unread room !r1:hs freezes the divider after $e1 and zeros unread_count
        state.reduce_command(CoreCommand::SelectRoom("!r1:hs".to_owned()));
        assert_eq!(
            state
                .room_read_state_for("!r1:hs")
                .and_then(|s| s.unread_divider_after_event_id.as_deref()),
            Some("$e1")
        );
        assert_eq!(
            state
                .rooms
                .iter()
                .find(|r| r.id == "!r1:hs")
                .unwrap()
                .unread_count,
            0
        );

        // Load timeline for !r1:hs with $e1 and $e2
        state.reduce_backend_event(BackendEvent::TimelineDiff {
            room_id: "!r1:hs".to_owned(),
            items: vec![
                AppState::seed_msg("$e1", "!r1:hs", 1, "00:00:01", "@bob:hs", "old"),
                AppState::seed_msg("$e2", "!r1:hs", 2, "00:00:02", "@bob:hs", "new"),
            ],
            prepend_history: false,
            has_more_back: Some(false),
        });

        // MarkRoomAsRead with None resolves to $e2 and clears divider
        let mark_out = state.reduce_command(CoreCommand::MarkRoomAsRead {
            room_id: "!r1:hs".to_owned(),
            event_id: None,
        });
        assert_eq!(
            mark_out.effects,
            vec![BackendEffect::MarkRoomAsRead {
                room_id: "!r1:hs".to_owned(),
                event_id: Some("$e2".to_owned()),
            }]
        );
        let rs = state.room_read_state_for("!r1:hs").unwrap();
        assert_eq!(rs.last_read_event_id.as_deref(), Some("$e2"));
        assert_eq!(rs.unread_divider_after_event_id, None);

        // Prune on LeaveRoom and TopologyUpdated
        state.reduce_backend_event(BackendEvent::TypingUsersUpdated {
            room_id: "!r2:hs".to_owned(),
            users: vec![TypingUser {
                user_id: "@bob:hs".to_owned(),
                display_name: "Bob".to_owned(),
            }],
        });
        state.reduce_command(CoreCommand::LeaveRoom {
            room_id: "!r1:hs".to_owned(),
        });
        assert!(state.room_read_state_for("!r1:hs").is_none());
        assert_eq!(state.typing_users_for("!r2:hs").len(), 1);

        state.reduce_backend_event(BackendEvent::TopologyUpdated {
            spaces: Vec::new(),
            rooms: Vec::new(),
            space_topics: BTreeMap::new(),
            space_unjoined_rooms: BTreeMap::new(),
            dm_peer_statuses: BTreeMap::new(),
        });
        assert!(state.typing_users.is_empty());

        // Reset on LoggedOut
        state.reduce_backend_event(BackendEvent::RoomReadStateUpdated {
            room_id: "!r2:hs".to_owned(),
            last_read_event_id: Some("$e9".to_owned()),
            receipts_by_event: None,
        });
        state.reduce_backend_event(BackendEvent::LoggedOut);
        assert!(state.room_read_states.is_empty());
        assert!(state.typing_users.is_empty());
    }

    #[test]
    fn room_search_reducers_provide_instant_local_results_ignore_stale_and_clear() {
        let mut state = AppState::empty_logged_out();
        state.reduce_backend_event(BackendEvent::SessionEstablished(SessionMeta {
            user_id: "@alice:hs".to_owned(),
            homeserver_url: "https://hs".to_owned(),
            device_id: "DEV".to_owned(),
            cross_signing_ready: true,
        }));
        state.reduce_backend_event(BackendEvent::TopologyUpdated {
            spaces: Vec::new(),
            rooms: vec![
                RoomItem {
                    id: "!r1:hs".to_owned(),
                    space_id: String::new(),
                    name: "r1".to_owned(),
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
                    id: "!r2:hs".to_owned(),
                    space_id: String::new(),
                    name: "r2".to_owned(),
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
            ],
            space_topics: BTreeMap::new(),
            space_unjoined_rooms: BTreeMap::new(),
            dm_peer_statuses: BTreeMap::new(),
        });
        state.reduce_command(CoreCommand::SelectRoom("!r1:hs".to_owned()));
        state.reduce_backend_event(BackendEvent::TimelineDiff {
            room_id: "!r1:hs".to_owned(),
            items: vec![TimelineEventItem {
                event_id: "$local1".to_owned(),
                room_id: "!r1:hs".to_owned(),
                sender: "@bob:hs".to_owned(),
                sender_display_name: Some("Bob".to_owned()),
                timestamp_ms: 200,
                formatted_time: "00:00:00".to_owned(),
                payload: TimelinePayload::Text {
                    body: "hello search world".to_owned(),
                    inline_emotes: BTreeMap::new(),
                },
                in_reply_to: None,
                thread_root_id: None,
                thread_summary: None,
                reactions: Vec::new(),
                is_encrypted: false,
                delivery: DeliveryState::Sent,
                is_edited: false,
                latest_edit_ts_ms: None,
            }],
            prepend_history: false,
            has_more_back: None,
        });

        let search_out = state.reduce_command(CoreCommand::SearchRoomMessages {
            room_id: "!r1:hs".to_owned(),
            query: "  search  ".to_owned(),
        });
        assert!(search_out.state_changed);
        assert_eq!(
            search_out.effects,
            vec![BackendEffect::SearchRoomMessages {
                room_id: "!r1:hs".to_owned(),
                query: "search".to_owned(),
            }]
        );
        let search_state = state.room_search.as_ref().expect("room_search");
        assert!(search_state.is_loading);
        assert_eq!(search_state.results.len(), 1);
        assert_eq!(search_state.results[0].event_id, "$local1");

        // Stale response for different query/room is ignored.
        let stale_out = state.reduce_backend_event(BackendEvent::RoomSearchResultsUpdated {
            room_id: "!r1:hs".to_owned(),
            query: "other".to_owned(),
            server_results: vec![],
            server_search_used: true,
        });
        assert!(!stale_out.state_changed);
        assert!(
            state
                .room_search
                .as_ref()
                .expect("still loading")
                .is_loading
        );

        // Matching server response merges and clears is_loading.
        let merge_out = state.reduce_backend_event(BackendEvent::RoomSearchResultsUpdated {
            room_id: "!r1:hs".to_owned(),
            query: "search".to_owned(),
            server_results: vec![crate::domain::RoomSearchResult {
                room_id: "!r1:hs".to_owned(),
                event_id: "$srv1".to_owned(),
                sender_id: "@carol:hs".to_owned(),
                sender_display_name: "Carol".to_owned(),
                body: "older search hit".to_owned(),
                timestamp_ms: 100,
                source: crate::domain::RoomSearchSource::Server,
            }],
            server_search_used: true,
        });
        assert!(merge_out.state_changed);
        let merged = state.room_search.as_ref().expect("merged");
        assert!(!merged.is_loading);
        assert!(merged.server_search_used);
        assert_eq!(merged.results.len(), 2);
        assert_eq!(merged.results[0].event_id, "$local1");
        assert_eq!(merged.results[1].event_id, "$srv1");

        // ClearRoomSearch clears room_search.
        assert!(
            state
                .reduce_command(CoreCommand::ClearRoomSearch)
                .state_changed
        );
        assert!(state.room_search.is_none());

        // Switching away from searched room clears room_search.
        state.reduce_command(CoreCommand::SearchRoomMessages {
            room_id: "!r1:hs".to_owned(),
            query: "search".to_owned(),
        });
        assert!(state.room_search.is_some());
        state.reduce_command(CoreCommand::SelectRoom("!r2:hs".to_owned()));
        assert!(state.room_search.is_none());
    }

    #[test]
    fn pinned_messages_reducers_validate_cache_prune_and_reset() {
        let mut state = AppState::empty_logged_out();
        state.reduce_backend_event(BackendEvent::SessionEstablished(SessionMeta {
            user_id: "@alice:hs".to_owned(),
            homeserver_url: "https://hs".to_owned(),
            device_id: "DEV".to_owned(),
            cross_signing_ready: true,
        }));
        state.reduce_backend_event(BackendEvent::TopologyUpdated {
            spaces: Vec::new(),
            rooms: vec![
                RoomItem {
                    id: "!r1:hs".to_owned(),
                    space_id: String::new(),
                    name: "r1".to_owned(),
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
                    id: "!r2:hs".to_owned(),
                    space_id: String::new(),
                    name: "r2".to_owned(),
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
            ],
            space_topics: BTreeMap::new(),
            space_unjoined_rooms: BTreeMap::new(),
            dm_peer_statuses: BTreeMap::new(),
        });

        let fetch_out = state.reduce_command(CoreCommand::FetchPinnedMessages {
            room_id: "!r1:hs".to_owned(),
        });
        assert_eq!(
            fetch_out.effects,
            vec![BackendEffect::FetchPinnedMessages {
                room_id: "!r1:hs".to_owned(),
            }]
        );
        assert_eq!(state.loading_pinned_room_id.as_deref(), Some("!r1:hs"));

        // Rejects non-`$` event IDs.
        let bad_pin = state.reduce_command(CoreCommand::PinMessage {
            room_id: "!r1:hs".to_owned(),
            event_id: "txn-123".to_owned(),
        });
        assert!(bad_pin.effects.is_empty());
        assert!(state.last_error.is_some());

        let bad_unpin = state.reduce_command(CoreCommand::UnpinMessage {
            room_id: "!r1:hs".to_owned(),
            event_id: "".to_owned(),
        });
        assert!(bad_unpin.effects.is_empty());
        assert!(state.last_error.is_some());

        // Valid PinMessage emits effect.
        let pin_out = state.reduce_command(CoreCommand::PinMessage {
            room_id: "!r1:hs".to_owned(),
            event_id: "$e1".to_owned(),
        });
        assert_eq!(
            pin_out.effects,
            vec![BackendEffect::PinMessage {
                room_id: "!r1:hs".to_owned(),
                event_id: "$e1".to_owned(),
            }]
        );
        assert_eq!(
            state.pending_action_status.as_deref(),
            Some("Pinning message...")
        );

        // RoomPinnedMessagesUpdated caches snapshot and clears loading/pending status.
        state.reduce_backend_event(BackendEvent::RoomPinnedMessagesUpdated {
            room_id: "!r1:hs".to_owned(),
            snapshot: crate::domain::RoomPinnedSnapshot {
                pinned_event_ids: vec!["$e1".to_owned()],
                items: vec![crate::domain::PinnedMessageItem {
                    event_id: "$e1".to_owned(),
                    sender_id: "@bob:hs".to_owned(),
                    sender_display_name: "Bob".to_owned(),
                    body: "Pinned".to_owned(),
                    timestamp_ms: 100,
                    is_loaded: true,
                }],
                can_pin: true,
            },
        });
        assert!(state.loading_pinned_room_id.is_none());
        assert!(state.pending_action_status.is_none());
        assert!(state
            .room_pinned_for("!r1:hs")
            .expect("pinned")
            .is_pinned("$e1"));

        // Pending pin state is recorded on command and cleared on permission error with inline notice.
        state.reduce_command(CoreCommand::PinMessage {
            room_id: "!r1:hs".to_owned(),
            event_id: "$e2".to_owned(),
        });
        assert_eq!(state.pending_pin_for("!r1:hs", "$e2"), Some(true));
        state.reduce_backend_event(BackendEvent::Error {
            scope: "pin_message".to_owned(),
            message: "M_FORBIDDEN: not enough power level".to_owned(),
        });
        assert_eq!(state.pending_pin_for("!r1:hs", "$e2"), None);
        let err = state.pin_error_for("!r1:hs").expect("inline pin error");
        assert!(err.contains("m.room.power_levels"));
        assert!(err.contains("m.room.pinned_events"));

        // Successful pinned update clears the inline error and pending state.
        state.reduce_command(CoreCommand::UnpinMessage {
            room_id: "!r1:hs".to_owned(),
            event_id: "$e1".to_owned(),
        });
        assert_eq!(state.pending_pin_for("!r1:hs", "$e1"), Some(false));
        state.reduce_backend_event(BackendEvent::RoomPinnedMessagesUpdated {
            room_id: "!r1:hs".to_owned(),
            snapshot: crate::domain::RoomPinnedSnapshot::default(),
        });
        assert_eq!(state.pending_pin_for("!r1:hs", "$e1"), None);
        assert_eq!(state.pin_error_for("!r1:hs"), None);

        // Cache second room, then prune via LeaveRoom and TopologyUpdated.
        state.reduce_backend_event(BackendEvent::RoomPinnedMessagesUpdated {
            room_id: "!r2:hs".to_owned(),
            snapshot: crate::domain::RoomPinnedSnapshot::default(),
        });
        state.reduce_command(CoreCommand::LeaveRoom {
            room_id: "!r1:hs".to_owned(),
        });
        assert!(state.room_pinned_for("!r1:hs").is_none());
        assert!(state.room_pinned_for("!r2:hs").is_some());

        state.reduce_backend_event(BackendEvent::TopologyUpdated {
            spaces: Vec::new(),
            rooms: Vec::new(),
            space_topics: BTreeMap::new(),
            space_unjoined_rooms: BTreeMap::new(),
            dm_peer_statuses: BTreeMap::new(),
        });
        assert!(state.room_pinned_messages.is_empty());

        // Reset on LoggedOut.
        state.reduce_backend_event(BackendEvent::RoomPinnedMessagesUpdated {
            room_id: "!r2:hs".to_owned(),
            snapshot: crate::domain::RoomPinnedSnapshot::default(),
        });
        state.reduce_backend_event(BackendEvent::LoggedOut);
        assert!(state.room_pinned_messages.is_empty());
        assert!(state.loading_pinned_room_id.is_none());
    }

    #[test]
    fn room_notification_modes_and_ignored_users_gate_desktop_notifications() {
        let mut state = AppState::empty_logged_out();
        let meta = SessionMeta {
            homeserver_url: "https://hs".to_owned(),
            user_id: "@alice:hs".to_owned(),
            device_id: "DEV_ALICE".to_owned(),
            cross_signing_ready: true,
        };
        state.reduce_backend_event(BackendEvent::SessionEstablished(meta));
        state.reduce_backend_event(BackendEvent::SyncLifecycleChanged(SyncLifecycle::Syncing));
        state.reduce_backend_event(BackendEvent::TopologyUpdated {
            spaces: Vec::new(),
            rooms: vec![RoomItem {
                id: "!r1:hs".to_owned(),
                space_id: String::new(),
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
            }],
            space_topics: BTreeMap::new(),
            space_unjoined_rooms: BTreeMap::new(),
            dm_peer_statuses: BTreeMap::new(),
        });
        state.reduce_backend_event(BackendEvent::AccountProfileUpdated {
            profile: AccountProfileSnapshot {
                user_id: "@alice:hs".to_owned(),
                display_name: "Alice".to_owned(),
                avatar_url: None,
            },
        });

        let make_msg = |event_id: &str, sender: &str, body: &str| TimelineEventItem {
            event_id: event_id.to_owned(),
            room_id: "!r1:hs".to_owned(),
            sender: sender.to_owned(),
            sender_display_name: None,
            timestamp_ms: 1000,
            formatted_time: "12:00".to_owned(),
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
        };

        // 1. Default mode is All -> emits notification for non-ignored sender.
        assert_eq!(
            state.room_notification_mode_for("!r1:hs"),
            RoomNotificationMode::All
        );
        let out_all = state.reduce_backend_event(BackendEvent::TimelineDiff {
            room_id: "!r1:hs".to_owned(),
            items: vec![make_msg("$m1", "@bob:hs", "hello room")],
            prepend_history: false,
            has_more_back: None,
        });
        assert_eq!(out_all.edge_events.len(), 1);

        // 2. Ignored sender -> suppressed even in All mode.
        state.reduce_backend_event(BackendEvent::IgnoredUsersUpdated {
            user_ids: vec!["@mallory:hs".to_owned()],
        });
        assert!(state.is_user_ignored("@mallory:hs"));
        let out_ignored = state.reduce_backend_event(BackendEvent::TimelineDiff {
            room_id: "!r1:hs".to_owned(),
            items: vec![make_msg("$m2", "@mallory:hs", "hey @Alice")],
            prepend_history: false,
            has_more_back: None,
        });
        assert!(out_ignored.edge_events.is_empty());

        // 3. MentionsOnly -> suppresses non-mentions, emits on mention.
        let set_mentions = state.reduce_command(CoreCommand::SetRoomNotificationMode {
            room_id: "!r1:hs".to_owned(),
            mode: RoomNotificationMode::MentionsOnly,
        });
        assert_eq!(
            set_mentions.effects,
            vec![BackendEffect::SetRoomNotificationMode {
                room_id: "!r1:hs".to_owned(),
                mode: RoomNotificationMode::MentionsOnly,
            }]
        );
        let out_no_mention = state.reduce_backend_event(BackendEvent::TimelineDiff {
            room_id: "!r1:hs".to_owned(),
            items: vec![make_msg("$m3", "@bob:hs", "no ping here")],
            prepend_history: false,
            has_more_back: None,
        });
        assert!(out_no_mention.edge_events.is_empty());

        let out_with_mention = state.reduce_backend_event(BackendEvent::TimelineDiff {
            room_id: "!r1:hs".to_owned(),
            items: vec![make_msg("$m4", "@bob:hs", "hi @Alice check this")],
            prepend_history: false,
            has_more_back: None,
        });
        assert_eq!(out_with_mention.edge_events.len(), 1);

        // 4. Muted -> suppresses even direct mentions.
        state.reduce_backend_event(BackendEvent::RoomNotificationModeUpdated {
            room_id: "!r1:hs".to_owned(),
            mode: RoomNotificationMode::Muted,
        });
        let out_muted = state.reduce_backend_event(BackendEvent::TimelineDiff {
            room_id: "!r1:hs".to_owned(),
            items: vec![make_msg("$m5", "@bob:hs", "@alice:hs urgent!")],
            prepend_history: false,
            has_more_back: None,
        });
        assert!(out_muted.edge_events.is_empty());
    }

    #[test]
    fn account_profile_devices_and_ignored_users_reducers_and_lifecycle() {
        let mut state = AppState::empty_logged_out();
        let meta = SessionMeta {
            homeserver_url: "https://hs".to_owned(),
            user_id: "@alice:hs".to_owned(),
            device_id: "DEV_CUR".to_owned(),
            cross_signing_ready: true,
        };
        state.reduce_backend_event(BackendEvent::SessionEstablished(meta.clone()));
        state.reduce_backend_event(BackendEvent::TopologyUpdated {
            spaces: Vec::new(),
            rooms: vec![
                RoomItem {
                    id: "!r1:hs".to_owned(),
                    space_id: String::new(),
                    name: "r1".to_owned(),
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
                    id: "!r2:hs".to_owned(),
                    space_id: String::new(),
                    name: "r2".to_owned(),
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
            ],
            space_topics: BTreeMap::new(),
            space_unjoined_rooms: BTreeMap::new(),
            dm_peer_statuses: BTreeMap::new(),
        });

        // Blank display name & blank avatar path rejected without effects.
        let bad_dn = state.reduce_command(CoreCommand::UpdateOwnDisplayName {
            display_name: "   ".to_owned(),
        });
        assert!(bad_dn.effects.is_empty());
        assert!(state.last_error.is_some());

        let bad_av = state.reduce_command(CoreCommand::UpdateOwnAvatar {
            file_path: "  ".to_owned(),
        });
        assert!(bad_av.effects.is_empty());
        assert!(state.last_error.is_some());

        let ok_dn = state.reduce_command(CoreCommand::UpdateOwnDisplayName {
            display_name: "  Alice B  ".to_owned(),
        });
        assert_eq!(
            ok_dn.effects,
            vec![BackendEffect::UpdateOwnDisplayName {
                display_name: "Alice B".to_owned(),
            }]
        );
        state.reduce_backend_event(BackendEvent::AccountProfileUpdated {
            profile: AccountProfileSnapshot {
                user_id: "@alice:hs".to_owned(),
                display_name: "Alice B".to_owned(),
                avatar_url: Some("mxc://hs/av1".to_owned()),
            },
        });
        assert_eq!(
            state
                .account_profile
                .as_ref()
                .map(|p| p.display_name.as_str()),
            Some("Alice B")
        );

        // FetchAccountDevices sets loading flag; error clears it.
        let fetch_devs = state.reduce_command(CoreCommand::FetchAccountDevices);
        assert!(state.loading_account_devices);
        assert_eq!(fetch_devs.effects, vec![BackendEffect::FetchAccountDevices]);
        state.reduce_backend_event(BackendEvent::Error {
            scope: "fetch_account_devices".to_owned(),
            message: "timeout".to_owned(),
        });
        assert!(!state.loading_account_devices);

        // AccountDevicesUpdated sorts devices; DeleteAccountDevice rejects current device.
        state.reduce_backend_event(BackendEvent::AccountDevicesUpdated {
            devices: vec![
                AccountDeviceItem {
                    device_id: "DEV_OTHER".to_owned(),
                    display_name: Some("Phone".to_owned()),
                    last_seen_ip: None,
                    last_seen_ts_ms: Some(100),
                    is_current: false,
                    is_verified: false,
                },
                AccountDeviceItem {
                    device_id: "DEV_CUR".to_owned(),
                    display_name: Some("Desktop".to_owned()),
                    last_seen_ip: None,
                    last_seen_ts_ms: Some(50),
                    is_current: true,
                    is_verified: true,
                },
            ],
        });
        assert_eq!(state.account_devices[0].device_id, "DEV_CUR");

        let del_cur = state.reduce_command(CoreCommand::DeleteAccountDevice {
            device_id: "DEV_CUR".to_owned(),
            password: None,
        });
        assert!(del_cur.effects.is_empty());
        assert_eq!(
            state.last_error.as_deref(),
            Some("Use Sign Out to end your current session.")
        );

        // Self-ignore rejected; valid ignore/unignore emits effects; IgnoredUsersUpdated dedups/sorts.
        let self_ign = state.reduce_command(CoreCommand::IgnoreUser {
            user_id: "@alice:hs".to_owned(),
        });
        assert!(self_ign.effects.is_empty());
        assert_eq!(
            state.last_error.as_deref(),
            Some("You cannot ignore yourself.")
        );

        state.reduce_backend_event(BackendEvent::IgnoredUsersUpdated {
            user_ids: vec![
                "@zoe:hs".to_owned(),
                "@bob:hs".to_owned(),
                "@zoe:hs".to_owned(),
            ],
        });
        assert_eq!(
            state.ignored_users,
            vec!["@bob:hs".to_owned(), "@zoe:hs".to_owned()]
        );

        // Prune room_notification_modes on LeaveRoom and TopologyUpdated.
        state.reduce_backend_event(BackendEvent::RoomNotificationModeUpdated {
            room_id: "!r1:hs".to_owned(),
            mode: RoomNotificationMode::Muted,
        });
        state.reduce_backend_event(BackendEvent::RoomNotificationModeUpdated {
            room_id: "!r2:hs".to_owned(),
            mode: RoomNotificationMode::MentionsOnly,
        });
        state.reduce_command(CoreCommand::LeaveRoom {
            room_id: "!r1:hs".to_owned(),
        });
        assert_eq!(
            state.room_notification_mode_for("!r1:hs"),
            RoomNotificationMode::All
        );
        assert_eq!(
            state.room_notification_mode_for("!r2:hs"),
            RoomNotificationMode::MentionsOnly
        );

        state.reduce_backend_event(BackendEvent::TopologyUpdated {
            spaces: Vec::new(),
            rooms: Vec::new(),
            space_topics: BTreeMap::new(),
            space_unjoined_rooms: BTreeMap::new(),
            dm_peer_statuses: BTreeMap::new(),
        });
        assert!(state.room_notification_modes.is_empty());

        // Reset on LoggedOut (and SessionEstablished / AuthFailed).
        state.reduce_backend_event(BackendEvent::LoggedOut);
        assert!(state.account_profile.is_none());
        assert!(state.account_devices.is_empty());
        assert!(!state.loading_account_devices);
        assert!(state.ignored_users.is_empty());
        assert!(state.room_notification_modes.is_empty());
    }

    #[test]
    fn retry_message_decryption_validates_inputs_and_clears_status_on_timeline_diff() {
        let mut state = AppState::empty_logged_out();
        let room_id = "!r1:hs".to_owned();
        Arc::make_mut(&mut state.timelines).insert(
            room_id.clone(),
            Arc::new(crate::domain::RoomTimelineState {
                items: vec![TimelineEventItem {
                    event_id: "$utd-1".to_owned(),
                    room_id: room_id.clone(),
                    sender: "@bob:hs".to_owned(),
                    sender_display_name: Some("Bob".to_owned()),
                    timestamp_ms: 100,
                    formatted_time: "00:00:00".to_owned(),
                    payload: TimelinePayload::UnableToDecrypt {
                        session_id: Some("sess-1".to_owned()),
                    },
                    in_reply_to: None,
                    thread_root_id: None,
                    thread_summary: None,
                    reactions: Vec::new(),
                    is_encrypted: true,
                    delivery: DeliveryState::Sent,
                    is_edited: false,
                    latest_edit_ts_ms: None,
                }],
                has_more_back: false,
                loading_back: false,
                pending_edits: BTreeMap::new(),
            }),
        );

        // Blank room_id rejected
        let bad_room = state.reduce_command(CoreCommand::RetryMessageDecryption {
            room_id: "   ".to_owned(),
            event_id: "$utd-1".to_owned(),
        });
        assert!(bad_room.effects.is_empty());
        assert!(state.last_error.is_some());

        // Non-$ event_id rejected
        let bad_ev = state.reduce_command(CoreCommand::RetryMessageDecryption {
            room_id: room_id.clone(),
            event_id: "local-1".to_owned(),
        });
        assert!(bad_ev.effects.is_empty());
        assert!(state.last_error.is_some());

        // Valid command sets pending_action_status and emits BackendEffect::RetryMessageDecryption
        let ok_out = state.reduce_command(CoreCommand::RetryMessageDecryption {
            room_id: format!(" {room_id} "),
            event_id: " $utd-1 ".to_owned(),
        });
        assert!(state.last_error.is_none());
        assert_eq!(
            state.pending_action_status.as_deref(),
            Some("Retrying decryption...")
        );
        assert_eq!(
            ok_out.effects,
            vec![BackendEffect::RetryMessageDecryption {
                room_id: room_id.clone(),
                event_id: "$utd-1".to_owned(),
            }]
        );

        // Decrypted TimelineDiff replaces UTD row and clears pending_action_status
        state.reduce_backend_event(BackendEvent::TimelineDiff {
            room_id: room_id.clone(),
            items: vec![TimelineEventItem {
                event_id: "$utd-1".to_owned(),
                room_id: room_id.clone(),
                sender: "@bob:hs".to_owned(),
                sender_display_name: Some("Bob".to_owned()),
                timestamp_ms: 100,
                formatted_time: "00:00:00".to_owned(),
                payload: TimelinePayload::Text {
                    body: "hello decrypted".to_owned(),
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
            }],
            prepend_history: false,
            has_more_back: None,
        });
        assert!(state.pending_action_status.is_none());
        let item = &state.timelines.get(&room_id).expect("tl").items[0];
        assert!(matches!(
            &item.payload,
            TimelinePayload::Text { body, .. } if body == "hello decrypted"
        ));
    }

    #[test]
    fn active_verification_state_lifecycle_and_cancellation_cleanup() {
        let mut state = AppState::empty_logged_out();
        state.reduce_backend_event(BackendEvent::SessionEstablished(SessionMeta {
            homeserver_url: "https://matrix.org".to_owned(),
            user_id: "@alice:matrix.org".to_owned(),
            device_id: "DEV_SELF".to_owned(),
            cross_signing_ready: true,
        }));
        state.reduce_backend_event(BackendEvent::AccountDevicesUpdated {
            devices: vec![
                AccountDeviceItem {
                    device_id: "DEV_SELF".to_owned(),
                    display_name: Some("Linux".to_owned()),
                    last_seen_ip: None,
                    last_seen_ts_ms: None,
                    is_current: true,
                    is_verified: false,
                },
                AccountDeviceItem {
                    device_id: "DEV_OTHER".to_owned(),
                    display_name: Some("Phone".to_owned()),
                    last_seen_ip: None,
                    last_seen_ts_ms: None,
                    is_current: false,
                    is_verified: false,
                },
            ],
        });

        let req_cmd = state.reduce_command(CoreCommand::RequestDeviceVerification {
            user_id: "@alice:matrix.org".to_owned(),
            device_id: "DEV_OTHER".to_owned(),
        });
        assert_eq!(
            req_cmd.effects,
            vec![BackendEffect::RequestDeviceVerification {
                user_id: "@alice:matrix.org".to_owned(),
                device_id: "DEV_OTHER".to_owned(),
            }]
        );

        // 1. Requested -> Ready -> Started (7 emojis + 3 decimals)
        state.reduce_backend_event(BackendEvent::ActiveVerificationUpdated {
            state: ActiveVerificationState {
                flow_id: "flow-sas-1".to_owned(),
                other_user_id: "@alice:matrix.org".to_owned(),
                other_device_id: Some("DEV_OTHER".to_owned()),
                is_self_verification: true,
                phase: VerificationPhase::Requested,
                emojis: Vec::new(),
                decimals: None,
            },
            initiated_by_us: true,
        });
        assert_eq!(
            state.active_verification.as_ref().map(|v| &v.phase),
            Some(&VerificationPhase::Requested)
        );

        state.reduce_backend_event(BackendEvent::ActiveVerificationUpdated {
            state: ActiveVerificationState {
                flow_id: "flow-sas-1".to_owned(),
                other_user_id: "@alice:matrix.org".to_owned(),
                other_device_id: Some("DEV_OTHER".to_owned()),
                is_self_verification: true,
                phase: VerificationPhase::Ready,
                emojis: Vec::new(),
                decimals: None,
            },
            initiated_by_us: true,
        });
        assert_eq!(
            state.active_verification.as_ref().map(|v| &v.phase),
            Some(&VerificationPhase::Ready)
        );

        let emojis: Vec<SasEmoji> = (0..7)
            .map(|i| SasEmoji {
                symbol: format!("E{i}"),
                description: format!("Emoji {i}"),
            })
            .collect();
        state.reduce_backend_event(BackendEvent::ActiveVerificationUpdated {
            state: ActiveVerificationState {
                flow_id: "flow-sas-1".to_owned(),
                other_user_id: "@alice:matrix.org".to_owned(),
                other_device_id: Some("DEV_OTHER".to_owned()),
                is_self_verification: true,
                phase: VerificationPhase::Started,
                emojis: emojis.clone(),
                decimals: Some([1111, 2222, 3333]),
            },
            initiated_by_us: true,
        });
        let started = state.active_verification.as_ref().expect("started");
        assert_eq!(started.phase, VerificationPhase::Started);
        assert_eq!(started.emojis.len(), 7);
        assert_eq!(started.decimals, Some([1111, 2222, 3333]));

        // 2. ConfirmSasMatch -> Confirmed (preserves emojis & decimals)
        let confirm = state.reduce_command(CoreCommand::ConfirmSasMatch {
            flow_id: "flow-sas-1".to_owned(),
        });
        assert!(confirm.state_changed);
        assert_eq!(
            confirm.effects,
            vec![BackendEffect::ConfirmSas {
                flow_id: "flow-sas-1".to_owned(),
            }]
        );
        let confirmed = state.active_verification.as_ref().expect("confirmed");
        assert_eq!(confirmed.phase, VerificationPhase::Confirmed);
        assert_eq!(confirmed.emojis.len(), 7);
        assert_eq!(confirmed.decimals, Some([1111, 2222, 3333]));

        // 3. Done -> marks own device & peer device verified
        state.reduce_backend_event(BackendEvent::ActiveVerificationUpdated {
            state: ActiveVerificationState {
                flow_id: "flow-sas-1".to_owned(),
                other_user_id: "@alice:matrix.org".to_owned(),
                other_device_id: Some("DEV_OTHER".to_owned()),
                is_self_verification: true,
                phase: VerificationPhase::Done,
                emojis: Vec::new(),
                decimals: None,
            },
            initiated_by_us: true,
        });
        assert!(state.session_verified);
        assert!(state.recovery_status.is_current_device_verified);
        assert_eq!(state.e2ee, E2eeBannerState::Verified);
        assert!(state.account_devices.iter().all(|d| d.is_verified));

        // 4. Non-self verification Done does NOT mark own device verified
        let mut peer_state = AppState::empty_logged_out();
        peer_state.reduce_backend_event(BackendEvent::SessionEstablished(SessionMeta {
            homeserver_url: "https://matrix.org".to_owned(),
            user_id: "@alice:matrix.org".to_owned(),
            device_id: "DEV_SELF".to_owned(),
            cross_signing_ready: true,
        }));
        peer_state.reduce_backend_event(BackendEvent::ActiveVerificationUpdated {
            state: ActiveVerificationState {
                flow_id: "flow-peer-1".to_owned(),
                other_user_id: "@bob:matrix.org".to_owned(),
                other_device_id: Some("BOB_DEV".to_owned()),
                is_self_verification: false,
                phase: VerificationPhase::Done,
                emojis: Vec::new(),
                decimals: None,
            },
            initiated_by_us: true,
        });
        assert!(!peer_state.session_verified);
        assert!(!peer_state.recovery_status.is_current_device_verified);

        // 5. Cancelled clears emojis and decimals
        state.reduce_backend_event(BackendEvent::ActiveVerificationUpdated {
            state: ActiveVerificationState {
                flow_id: "flow-sas-2".to_owned(),
                other_user_id: "@bob:matrix.org".to_owned(),
                other_device_id: Some("BOB_DEV".to_owned()),
                is_self_verification: false,
                phase: VerificationPhase::Cancelled {
                    reason: "mismatched".to_owned(),
                },
                emojis,
                decimals: Some([1234, 5678, 9012]),
            },
            initiated_by_us: false,
        });
        let cancelled = state.active_verification.as_ref().expect("cancelled");
        assert_eq!(
            cancelled.phase,
            VerificationPhase::Cancelled {
                reason: "mismatched".to_owned(),
            }
        );
        assert!(cancelled.emojis.is_empty());
        assert_eq!(cancelled.decimals, None);
    }

    #[test]
    fn recovery_status_snapshot_transitions_and_reset_key_surfacing() {
        use crate::domain::RedactedSecret;

        let mut state = AppState::empty_logged_out();
        state.reduce_backend_event(BackendEvent::SessionEstablished(SessionMeta {
            homeserver_url: "https://matrix.org".to_owned(),
            user_id: "@alice:matrix.org".to_owned(),
            device_id: "DEV1".to_owned(),
            cross_signing_ready: false,
        }));
        assert_eq!(state.recovery_status.state, RecoveryStateKind::Unknown);

        // 1. Incomplete status update
        state.reduce_backend_event(BackendEvent::RecoveryStatusUpdated(
            RecoveryStatusSnapshot {
                state: RecoveryStateKind::Incomplete,
                is_cross_signing_ready: true,
                is_backup_enabled: false,
                is_current_device_verified: false,
                busy: false,
                last_error: None,
                generated_recovery_key: None,
            },
        ));
        assert_eq!(state.recovery_status.state, RecoveryStateKind::Incomplete);
        assert_eq!(state.recovery_state, RecoveryState::Incomplete);
        assert!(state.recovery_status.is_cross_signing_ready);
        assert!(!state.session_verified);

        // 2. RecoverWithKey sets busy and clears error; Error sets last_error and clears busy
        let recover_out = state.reduce_command(CoreCommand::RecoverWithKey {
            recovery_key: RedactedSecret::new("EsTc-bad-key"),
        });
        assert!(recover_out.state_changed);
        assert!(state.recovery_status.busy);
        assert!(state.recovery_busy);

        let err_out = state.reduce_backend_event(BackendEvent::Error {
            scope: "recovery".to_owned(),
            message: "Invalid recovery key".to_owned(),
        });
        assert!(err_out.state_changed);
        assert!(!state.recovery_status.busy);
        assert_eq!(
            state.recovery_status.last_error.as_deref(),
            Some("Invalid recovery key")
        );

        // 3. Successful RecoveryStatusUpdated(Enabled) clears last_error and verifies device
        let ok_out = state.reduce_backend_event(BackendEvent::RecoveryStatusUpdated(
            RecoveryStatusSnapshot {
                state: RecoveryStateKind::Enabled,
                is_cross_signing_ready: true,
                is_backup_enabled: true,
                is_current_device_verified: true,
                busy: false,
                last_error: None,
                generated_recovery_key: None,
            },
        ));
        assert!(ok_out.state_changed);
        assert_eq!(state.recovery_status.state, RecoveryStateKind::Enabled);
        assert!(state.recovery_status.is_backup_enabled);
        assert!(state.recovery_status.is_current_device_verified);
        assert!(state.recovery_status.last_error.is_none());
        assert!(state.session_verified);
        assert_eq!(state.e2ee, E2eeBannerState::Verified);

        // 4. ResetRecoveryKey surfaces generated_recovery_key once and preserves across follow-up status
        let reset_cmd = state.reduce_command(CoreCommand::ResetRecoveryKey);
        assert!(reset_cmd.state_changed);
        assert!(state.recovery_status.busy);
        assert_eq!(reset_cmd.effects, vec![BackendEffect::ResetRecoveryKey]);

        let reset_done = state.reduce_backend_event(BackendEvent::RecoveryStatusUpdated(
            RecoveryStatusSnapshot {
                state: RecoveryStateKind::Enabled,
                is_cross_signing_ready: true,
                is_backup_enabled: true,
                is_current_device_verified: true,
                busy: false,
                last_error: None,
                generated_recovery_key: Some(RedactedSecret::new("EsTc-fresh-key")),
            },
        ));
        assert!(reset_done.state_changed);
        assert_eq!(
            state
                .recovery_status
                .generated_recovery_key
                .as_ref()
                .map(|k| k.as_str()),
            Some("EsTc-fresh-key")
        );
        assert!(matches!(
            reset_done.edge_events.as_slice(),
            [CoreEvent::RecoveryKeyGenerated { recovery_key }] if recovery_key.expose() == "EsTc-fresh-key"
        ));

        // Follow-up status update without generated_recovery_key preserves the surfaced key until logout/new reset
        let follow_up = state.reduce_backend_event(BackendEvent::RecoveryStatusUpdated(
            RecoveryStatusSnapshot {
                state: RecoveryStateKind::Enabled,
                is_cross_signing_ready: true,
                is_backup_enabled: true,
                is_current_device_verified: true,
                busy: false,
                last_error: None,
                generated_recovery_key: None,
            },
        ));
        assert!(follow_up.edge_events.is_empty());
        assert_eq!(
            state
                .recovery_status
                .generated_recovery_key
                .as_ref()
                .map(|k| k.as_str()),
            Some("EsTc-fresh-key")
        );

        // Logout clears generated_recovery_key and resets recovery_status
        state.reduce_backend_event(BackendEvent::LoggedOut);
        assert!(state.recovery_status.generated_recovery_key.is_none());
        assert_eq!(state.recovery_status.state, RecoveryStateKind::Unknown);
    }

    #[test]
    fn recovery_errors_stay_inline_without_populating_global_last_error_toast() {
        use crate::domain::RedactedSecret;

        let mut state = AppState::empty_logged_out();
        state.reduce_backend_event(BackendEvent::SessionEstablished(SessionMeta {
            homeserver_url: "https://matrix.org".to_owned(),
            user_id: "@alice:matrix.org".to_owned(),
            device_id: "DEV1".to_owned(),
            cross_signing_ready: false,
        }));
        assert!(state.last_error.is_none());

        // Blank key sets inline recovery error without setting global last_error.
        let blank_out = state.reduce_command(CoreCommand::RecoverWithKey {
            recovery_key: RedactedSecret::new("   "),
        });
        assert!(blank_out.state_changed);
        assert!(blank_out.effects.is_empty());
        assert_eq!(
            state.recovery_status.last_error.as_deref(),
            Some("Recovery key or passphrase is required.")
        );
        assert!(state.last_error.is_none());

        // Backend recovery error (m.cross_signing.master mismatch) maps to plain English inline
        // and does NOT duplicate into global last_error.
        let err_out = state.reduce_backend_event(BackendEvent::Error {
            scope: "recovery".to_owned(),
            message: "encryption recovery failed: Error while importing m.cross_signing.master: The public key of the imported private key doesn't match the publickey that was uploaded to the server".to_owned(),
        });
        assert!(err_out.state_changed);
        assert!(!state.recovery_status.busy);
        assert!(!state.recovery_busy);
        let inline_err = state
            .recovery_status
            .last_error
            .as_deref()
            .expect("inline recovery error");
        assert!(inline_err.contains("cross-signing master key"));
        assert!(inline_err.contains("Verify with Another Device (Emoji)"));
        assert!(state.last_error.is_none());

        // Non-recovery errors still populate global last_error.
        state.reduce_backend_event(BackendEvent::Error {
            scope: "send_message".to_owned(),
            message: "429 M_LIMIT_EXCEEDED".to_owned(),
        });
        assert!(state.last_error.is_some());

        // Completing SAS self-verification clears stale inline recovery error.
        state.reduce_backend_event(BackendEvent::ActiveVerificationUpdated {
            state: ActiveVerificationState {
                flow_id: "flow-self-sas".to_owned(),
                other_user_id: "@alice:matrix.org".to_owned(),
                other_device_id: Some("DEV_ELEMENT".to_owned()),
                is_self_verification: true,
                phase: VerificationPhase::Done,
                emojis: Vec::new(),
                decimals: None,
            },
            initiated_by_us: true,
        });
        assert!(state.recovery_status.last_error.is_none());
    }

    #[test]
    fn clear_active_verification_and_clear_generated_recovery_key_commands() {
        let mut state = AppState::empty_logged_out();
        let non_terminal_phases = [
            VerificationPhase::Requested,
            VerificationPhase::Ready,
            VerificationPhase::Started,
            VerificationPhase::Confirmed,
        ];
        for phase in non_terminal_phases {
            let active = ActiveVerificationState {
                flow_id: "flow-1".to_owned(),
                other_user_id: "@peer:example.org".to_owned(),
                other_device_id: Some("DEV1".to_owned()),
                is_self_verification: false,
                phase,
                emojis: Vec::new(),
                decimals: None,
            };
            state.verification = Some(active.to_verification_session(false));
            state.active_verification = Some(active);

            let out = state.reduce_command(CoreCommand::ClearActiveVerification);
            assert!(!out.state_changed);
            assert!(out.effects.is_empty());
            assert!(state.active_verification.is_some());
            assert!(state.verification.is_some());
        }

        for terminal in [
            VerificationPhase::Done,
            VerificationPhase::Cancelled {
                reason: "user".to_owned(),
            },
        ] {
            let active = ActiveVerificationState {
                flow_id: "flow-term".to_owned(),
                other_user_id: "@peer:example.org".to_owned(),
                other_device_id: Some("DEV1".to_owned()),
                is_self_verification: true,
                phase: terminal,
                emojis: Vec::new(),
                decimals: None,
            };
            state.verification = Some(active.to_verification_session(true));
            state.active_verification = Some(active);

            let out = state.reduce_command(CoreCommand::ClearActiveVerification);
            assert!(out.state_changed);
            assert!(out.effects.is_empty());
            assert!(state.active_verification.is_none());
            assert!(state.verification.is_none());
        }

        // ClearGeneratedRecoveryKey clears surfaced key and stays cleared on follow-up updates.
        assert!(
            !state
                .reduce_command(CoreCommand::ClearGeneratedRecoveryKey)
                .state_changed
        );

        state.reduce_backend_event(BackendEvent::RecoveryStatusUpdated(
            RecoveryStatusSnapshot {
                state: RecoveryStateKind::Enabled,
                is_cross_signing_ready: true,
                is_backup_enabled: true,
                is_current_device_verified: true,
                busy: false,
                last_error: None,
                generated_recovery_key: Some(crate::domain::RedactedSecret::new("EsTc-clear-me")),
            },
        ));
        assert!(state.recovery_status.generated_recovery_key.is_some());

        let clear_key = state.reduce_command(CoreCommand::ClearGeneratedRecoveryKey);
        assert!(clear_key.state_changed);
        assert!(clear_key.effects.is_empty());
        assert!(state.recovery_status.generated_recovery_key.is_none());

        state.reduce_backend_event(BackendEvent::RecoveryStatusUpdated(
            RecoveryStatusSnapshot {
                state: RecoveryStateKind::Enabled,
                is_cross_signing_ready: true,
                is_backup_enabled: true,
                is_current_device_verified: true,
                busy: false,
                last_error: None,
                generated_recovery_key: None,
            },
        ));
        assert!(state.recovery_status.generated_recovery_key.is_none());
    }

    #[test]
    fn current_device_verification_consistency_forbids_verified_when_cross_signing_missing() {
        let mut state = AppState::empty_logged_out();
        state.reduce_backend_event(BackendEvent::SessionEstablished(SessionMeta {
            homeserver_url: "https://matrix.org".to_owned(),
            user_id: "@alice:matrix.org".to_owned(),
            device_id: "DEV_CUR".to_owned(),
            cross_signing_ready: false,
        }));
        state.reduce_backend_event(BackendEvent::AccountDevicesUpdated {
            devices: vec![
                AccountDeviceItem {
                    device_id: "DEV_CUR".to_owned(),
                    display_name: Some("Ratrix".to_owned()),
                    last_seen_ip: None,
                    last_seen_ts_ms: Some(100),
                    is_current: true,
                    is_verified: true,
                },
                AccountDeviceItem {
                    device_id: "DEV_ZAM".to_owned(),
                    display_name: Some("Zam".to_owned()),
                    last_seen_ip: None,
                    last_seen_ts_ms: Some(50),
                    is_current: false,
                    is_verified: false,
                },
            ],
        });

        // Cross-Signing Missing: current device MUST NOT be marked verified anywhere.
        assert!(!state.session_verified);
        assert!(!state.recovery_status.is_current_device_verified);
        assert!(
            !state
                .account_devices
                .iter()
                .find(|d| d.is_current)
                .expect("current device")
                .is_verified
        );

        // Even if EncryptionStatusChanged or RecoveryStatusUpdated or SAS Done reports verified
        // while cross-signing is missing, all three flags stay false.
        state.reduce_backend_event(BackendEvent::EncryptionStatusChanged {
            cross_signing_ready: false,
            verified: true,
        });
        assert!(!state.session_verified);
        assert!(!state.recovery_status.is_current_device_verified);

        state.reduce_backend_event(BackendEvent::RecoveryStatusUpdated(
            RecoveryStatusSnapshot {
                state: RecoveryStateKind::Incomplete,
                is_cross_signing_ready: false,
                is_backup_enabled: false,
                is_current_device_verified: true,
                busy: false,
                last_error: None,
                generated_recovery_key: None,
            },
        ));
        assert!(!state.session_verified);
        assert!(!state.recovery_status.is_current_device_verified);

        state.reduce_backend_event(BackendEvent::ActiveVerificationUpdated {
            state: ActiveVerificationState {
                flow_id: "flow-no-cs".to_owned(),
                other_user_id: "@alice:matrix.org".to_owned(),
                other_device_id: Some("DEV_ZAM".to_owned()),
                is_self_verification: true,
                phase: VerificationPhase::Done,
                emojis: Vec::new(),
                decimals: None,
            },
            initiated_by_us: true,
        });
        assert!(!state.session_verified);
        assert!(!state.recovery_status.is_current_device_verified);
        assert!(
            !state
                .account_devices
                .iter()
                .find(|d| d.is_current)
                .expect("current device")
                .is_verified
        );

        // Once recovery/cross-signing completes and fresh devices arrive, all agree 100%.
        state.reduce_backend_event(BackendEvent::RecoveryStatusUpdated(
            RecoveryStatusSnapshot {
                state: RecoveryStateKind::Enabled,
                is_cross_signing_ready: true,
                is_backup_enabled: true,
                is_current_device_verified: true,
                busy: false,
                last_error: None,
                generated_recovery_key: None,
            },
        ));
        state.reduce_backend_event(BackendEvent::AccountDevicesUpdated {
            devices: vec![
                AccountDeviceItem {
                    device_id: "DEV_CUR".to_owned(),
                    display_name: Some("Ratrix".to_owned()),
                    last_seen_ip: None,
                    last_seen_ts_ms: Some(100),
                    is_current: true,
                    is_verified: true,
                },
                AccountDeviceItem {
                    device_id: "DEV_ZAM".to_owned(),
                    display_name: Some("Zam".to_owned()),
                    last_seen_ip: None,
                    last_seen_ts_ms: Some(50),
                    is_current: false,
                    is_verified: true,
                },
            ],
        });
        assert!(state.session_verified);
        assert!(state.recovery_status.is_current_device_verified);
        assert!(state.account_devices.iter().all(|d| d.is_verified));
    }

    #[test]
    fn space_settings_commands_and_events_manage_busy_validation_and_sync() {
        let mut state = AppState::empty_logged_out();
        state.spaces = Arc::new(vec![
            SpaceItem::synthetic_dm_bucket(Vec::new()),
            SpaceItem {
                id: "!ops:matrix.org".to_owned(),
                code: "OP".to_owned(),
                name: "Ops".to_owned(),
                child_room_ids: vec!["!general:matrix.org".to_owned()],
                is_synthetic_dm_bucket: false,
            },
        ]);
        state
            .space_topics
            .insert("!ops:matrix.org".to_owned(), "Infra".to_owned());

        // 1. FetchSpaceSettings ignores empty & synthetic DM space
        assert!(state
            .reduce_command(CoreCommand::FetchSpaceSettings {
                space_id: String::new(),
            })
            .effects
            .is_empty());
        assert!(state
            .reduce_command(CoreCommand::FetchSpaceSettings {
                space_id: SYNTHETIC_DM_SPACE_ID.to_owned(),
            })
            .effects
            .is_empty());

        // 2. FetchSpaceSettings seeds busy placeholder with known name/topic
        let fetch_out = state.reduce_command(CoreCommand::FetchSpaceSettings {
            space_id: " !ops:matrix.org ".to_owned(),
        });
        assert_eq!(
            fetch_out.effects,
            vec![BackendEffect::FetchSpaceSettings {
                space_id: "!ops:matrix.org".to_owned(),
            }]
        );
        let snap = state
            .space_settings_for("!ops:matrix.org")
            .expect("placeholder");
        assert!(snap.busy);
        assert_eq!(snap.name, "Ops");
        assert_eq!(snap.topic, "Infra");
        assert!(snap.last_error.is_none());

        // 3. SpaceSettingsLoaded populates snapshot and clears busy/error
        state.reduce_backend_event(BackendEvent::SpaceSettingsLoaded(SpaceSettingsSnapshot {
            space_id: "!ops:matrix.org".to_owned(),
            name: "Ops".to_owned(),
            topic: "Infra".to_owned(),
            avatar_url: None,
            can_edit_profile: true,
            can_manage_children: true,
            can_edit_power_levels: true,
            local_power_level: 100,
            power_levels: crate::domain::RoomPowerLevelsPolicy::default(),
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
            children: vec![crate::domain::SpaceChildInfo {
                room_id: "!general:matrix.org".to_owned(),
                name: "general".to_owned(),
                is_voice: false,
                order: Some("O".to_owned()),
                suggested: false,
                via: vec!["matrix.org".to_owned()],
            }],
            busy: true,
            last_error: Some("stale".to_owned()),
        }));
        let loaded = state.space_settings_for("!ops:matrix.org").expect("loaded");
        assert!(!loaded.busy);
        assert!(loaded.last_error.is_none());
        assert_eq!(loaded.children.len(), 1);

        // 4. UpdateSpaceAvatar rejects invalid bytes/mime and accepts valid PNG
        let bad_bytes = state.reduce_command(CoreCommand::UpdateSpaceAvatar {
            space_id: "!ops:matrix.org".to_owned(),
            data: b"not-an-image".to_vec(),
            mime_type: "image/png".to_owned(),
        });
        assert!(bad_bytes.effects.is_empty());
        assert!(state
            .space_settings_for("!ops:matrix.org")
            .expect("snap")
            .last_error
            .is_some());

        let png_bytes = b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR".to_vec();
        let bad_mime = state.reduce_command(CoreCommand::UpdateSpaceAvatar {
            space_id: "!ops:matrix.org".to_owned(),
            data: png_bytes.clone(),
            mime_type: "image/svg+xml".to_owned(),
        });
        assert!(bad_mime.effects.is_empty());

        let ok_avatar = state.reduce_command(CoreCommand::UpdateSpaceAvatar {
            space_id: "!ops:matrix.org".to_owned(),
            data: png_bytes.clone(),
            mime_type: String::new(),
        });
        assert_eq!(
            ok_avatar.effects,
            vec![BackendEffect::UpdateSpaceAvatar {
                space_id: "!ops:matrix.org".to_owned(),
                data: png_bytes,
                mime_type: "image/png".to_owned(),
            }]
        );
        assert!(state.space_settings_for("!ops:matrix.org").unwrap().busy);

        // 5. CreateSpaceChannel, AddSpaceChild, ReorderSpaceChild, SetSpaceChildSuggested, RemoveSpaceChild
        let bad_chan = state.reduce_command(CoreCommand::CreateSpaceChannel {
            space_id: "!ops:matrix.org".to_owned(),
            name: "   ".to_owned(),
            topic: None,
            kind: SpaceChannelKind::Text,
            encrypted: false,
            suggested: false,
            access: crate::domain::SpaceChannelAccess::SpaceMembers,
        });
        assert!(bad_chan.effects.is_empty());

        let ok_chan = state.reduce_command(CoreCommand::CreateSpaceChannel {
            space_id: "!ops:matrix.org".to_owned(),
            name: " Voice Lounge ".to_owned(),
            topic: Some(" Hangout ".to_owned()),
            kind: SpaceChannelKind::Voice,
            encrypted: false,
            suggested: true,
            access: crate::domain::SpaceChannelAccess::SpaceMembers,
        });
        assert_eq!(
            ok_chan.effects,
            vec![BackendEffect::CreateSpaceChannel {
                space_id: "!ops:matrix.org".to_owned(),
                name: "Voice Lounge".to_owned(),
                topic: Some("Hangout".to_owned()),
                kind: SpaceChannelKind::Voice,
                encrypted: false,
                suggested: true,
                access: crate::domain::SpaceChannelAccess::SpaceMembers,
            }]
        );

        let self_child = state.reduce_command(CoreCommand::AddSpaceChild {
            space_id: "!ops:matrix.org".to_owned(),
            child_room_id: "!ops:matrix.org".to_owned(),
            suggested: false,
        });
        assert!(self_child.effects.is_empty());

        let ok_add = state.reduce_command(CoreCommand::AddSpaceChild {
            space_id: "!ops:matrix.org".to_owned(),
            child_room_id: " !extra:matrix.org ".to_owned(),
            suggested: true,
        });
        assert_eq!(
            ok_add.effects,
            vec![BackendEffect::AddSpaceChild {
                space_id: "!ops:matrix.org".to_owned(),
                child_room_id: "!extra:matrix.org".to_owned(),
                suggested: true,
            }]
        );

        let ok_reorder = state.reduce_command(CoreCommand::ReorderSpaceChild {
            space_id: "!ops:matrix.org".to_owned(),
            child_room_id: "!extra:matrix.org".to_owned(),
            new_index: 0,
        });
        assert_eq!(
            ok_reorder.effects,
            vec![BackendEffect::ReorderSpaceChild {
                space_id: "!ops:matrix.org".to_owned(),
                child_room_id: "!extra:matrix.org".to_owned(),
                new_index: 0,
            }]
        );

        let ok_suggested = state.reduce_command(CoreCommand::SetSpaceChildSuggested {
            space_id: "!ops:matrix.org".to_owned(),
            child_room_id: "!extra:matrix.org".to_owned(),
            suggested: false,
        });
        assert_eq!(
            ok_suggested.effects,
            vec![BackendEffect::SetSpaceChildSuggested {
                space_id: "!ops:matrix.org".to_owned(),
                child_room_id: "!extra:matrix.org".to_owned(),
                suggested: false,
            }]
        );

        let ok_remove = state.reduce_command(CoreCommand::RemoveSpaceChild {
            space_id: "!ops:matrix.org".to_owned(),
            child_room_id: "!extra:matrix.org".to_owned(),
        });
        assert_eq!(
            ok_remove.effects,
            vec![BackendEffect::RemoveSpaceChild {
                space_id: "!ops:matrix.org".to_owned(),
                child_room_id: "!extra:matrix.org".to_owned(),
            }]
        );

        // 6. BackendEvent::Error clears busy and records last_error on space_settings
        state.reduce_backend_event(BackendEvent::Error {
            scope: "reorder_space_child".to_owned(),
            message: "M_FORBIDDEN".to_owned(),
        });
        let after_err = state.space_settings_for("!ops:matrix.org").unwrap();
        assert!(!after_err.busy);
        assert!(after_err.last_error.is_some());

        // 7. TopologyUpdated syncs Space name/topic and clears space_settings if Space is left
        let mut topics = BTreeMap::new();
        topics.insert("!ops:matrix.org".to_owned(), "Updated Infra".to_owned());
        state.reduce_backend_event(BackendEvent::TopologyUpdated {
            spaces: vec![SpaceItem {
                id: "!ops:matrix.org".to_owned(),
                code: "OP".to_owned(),
                name: "Ops v2".to_owned(),
                child_room_ids: vec!["!general:matrix.org".to_owned()],
                is_synthetic_dm_bucket: false,
            }],
            rooms: Vec::new(),
            space_topics: topics,
            space_unjoined_rooms: BTreeMap::new(),
            dm_peer_statuses: BTreeMap::new(),
        });
        let synced = state.space_settings_for("!ops:matrix.org").unwrap();
        assert_eq!(synced.name, "Ops v2");
        assert_eq!(synced.topic, "Updated Infra");

        state.reduce_backend_event(BackendEvent::TopologyUpdated {
            spaces: Vec::new(),
            rooms: Vec::new(),
            space_topics: BTreeMap::new(),
            space_unjoined_rooms: BTreeMap::new(),
            dm_peer_statuses: BTreeMap::new(),
        });
        assert!(state.space_settings.is_none());
    }

    #[test]
    fn creating_text_or_voice_channel_inside_active_space_stays_in_space_and_never_jumps_to_home() {
        let mut state = AppState::empty_logged_out();
        state.reduce_backend_event(BackendEvent::SessionEstablished(SessionMeta {
            homeserver_url: "https://matrix.org".to_owned(),
            user_id: "@alice:matrix.org".to_owned(),
            device_id: "DEV1".to_owned(),
            cross_signing_ready: true,
        }));
        state.reduce_backend_event(BackendEvent::TopologyUpdated {
            spaces: vec![SpaceItem {
                id: "!ops:matrix.org".to_owned(),
                code: "OP".to_owned(),
                name: "Ops".to_owned(),
                child_room_ids: vec!["!general:matrix.org".to_owned()],
                is_synthetic_dm_bucket: false,
            }],
            rooms: vec![RoomItem {
                id: "!general:matrix.org".to_owned(),
                space_id: "!ops:matrix.org".to_owned(),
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
            }],
            space_topics: BTreeMap::new(),
            space_unjoined_rooms: BTreeMap::new(),
            dm_peer_statuses: BTreeMap::new(),
        });
        state.reduce_command(CoreCommand::SelectSpace("!ops:matrix.org".to_owned()));
        state.reduce_command(CoreCommand::SelectRoom("!general:matrix.org".to_owned()));
        assert_eq!(state.active_space_id, "!ops:matrix.org");

        // 1. Create text channel inside !ops:matrix.org: TopologyUpdated arrives before SpaceChannelCreated.
        let create_text = state.reduce_command(CoreCommand::CreateSpaceChannel {
            space_id: "!ops:matrix.org".to_owned(),
            name: "incidents".to_owned(),
            topic: None,
            kind: SpaceChannelKind::Text,
            encrypted: true,
            suggested: false,
            access: crate::domain::SpaceChannelAccess::SpaceMembers,
        });
        assert_eq!(create_text.effects.len(), 1);
        assert_eq!(state.active_space_id, "!ops:matrix.org");

        state.reduce_backend_event(BackendEvent::TopologyUpdated {
            spaces: vec![SpaceItem {
                id: "!ops:matrix.org".to_owned(),
                code: "OP".to_owned(),
                name: "Ops".to_owned(),
                child_room_ids: vec![
                    "!general:matrix.org".to_owned(),
                    "!incidents:matrix.org".to_owned(),
                ],
                is_synthetic_dm_bucket: false,
            }],
            rooms: vec![
                RoomItem {
                    id: "!general:matrix.org".to_owned(),
                    space_id: "!ops:matrix.org".to_owned(),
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
                },
                RoomItem {
                    id: "!incidents:matrix.org".to_owned(),
                    space_id: "!ops:matrix.org".to_owned(),
                    name: "incidents".to_owned(),
                    topic: String::new(),
                    kind: RoomKind::Text,
                    is_direct: false,
                    dm_peer_mxid: None,
                    is_encrypted: true,
                    is_invited: false,
                    unread_count: 0,
                    active_participants: 0,
                    last_activity_ts: None,
                },
            ],
            space_topics: BTreeMap::new(),
            space_unjoined_rooms: BTreeMap::new(),
            dm_peer_statuses: BTreeMap::new(),
        });
        state.reduce_backend_event(BackendEvent::SpaceChannelCreated {
            space_id: "!ops:matrix.org".to_owned(),
            room_id: "!incidents:matrix.org".to_owned(),
        });
        assert_eq!(state.active_space_id, "!ops:matrix.org");
        assert_ne!(state.active_space_id, SYNTHETIC_DM_SPACE_ID);
        assert_eq!(state.active_room_id, "!incidents:matrix.org");

        // 2. Create voice channel inside !ops:matrix.org: SpaceChannelCreated arrives before TopologyUpdated,
        // and even if a stale TopologyUpdated lists the new voice room as unparented, state stays in !ops:matrix.org.
        state.reduce_command(CoreCommand::CreateSpaceChannel {
            space_id: "!ops:matrix.org".to_owned(),
            name: "War Room".to_owned(),
            topic: None,
            kind: SpaceChannelKind::Voice,
            encrypted: false,
            suggested: false,
            access: crate::domain::SpaceChannelAccess::SpaceMembers,
        });
        state.reduce_backend_event(BackendEvent::SpaceChannelCreated {
            space_id: "!ops:matrix.org".to_owned(),
            room_id: "!war-room:matrix.org".to_owned(),
        });
        assert_eq!(state.active_space_id, "!ops:matrix.org");
        assert_ne!(state.active_space_id, SYNTHETIC_DM_SPACE_ID);

        state.reduce_backend_event(BackendEvent::TopologyUpdated {
            spaces: vec![SpaceItem {
                id: "!ops:matrix.org".to_owned(),
                code: "OP".to_owned(),
                name: "Ops".to_owned(),
                child_room_ids: vec![
                    "!general:matrix.org".to_owned(),
                    "!incidents:matrix.org".to_owned(),
                ],
                is_synthetic_dm_bucket: false,
            }],
            rooms: vec![
                RoomItem {
                    id: "!general:matrix.org".to_owned(),
                    space_id: "!ops:matrix.org".to_owned(),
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
                },
                RoomItem {
                    id: "!incidents:matrix.org".to_owned(),
                    space_id: "!ops:matrix.org".to_owned(),
                    name: "incidents".to_owned(),
                    topic: String::new(),
                    kind: RoomKind::Text,
                    is_direct: false,
                    dm_peer_mxid: None,
                    is_encrypted: true,
                    is_invited: false,
                    unread_count: 0,
                    active_participants: 0,
                    last_activity_ts: None,
                },
                RoomItem {
                    id: "!war-room:matrix.org".to_owned(),
                    space_id: SYNTHETIC_DM_SPACE_ID.to_owned(),
                    name: "War Room".to_owned(),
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
            ],
            space_topics: BTreeMap::new(),
            space_unjoined_rooms: BTreeMap::new(),
            dm_peer_statuses: BTreeMap::new(),
        });
        assert_eq!(state.active_space_id, "!ops:matrix.org");
        assert_ne!(state.active_space_id, SYNTHETIC_DM_SPACE_ID);
        assert_eq!(state.active_room_id, "!war-room:matrix.org");
        assert_eq!(
            state
                .rooms
                .iter()
                .find(|r| r.id == "!war-room:matrix.org")
                .unwrap()
                .space_id,
            "!ops:matrix.org"
        );
        assert!(state
            .spaces
            .iter()
            .find(|s| s.id == "!ops:matrix.org")
            .unwrap()
            .child_room_ids
            .contains(&"!war-room:matrix.org".to_owned()));

        // Selecting the newly created channel keeps active_space_id pinned to !ops:matrix.org.
        state.reduce_command(CoreCommand::SelectRoom("!incidents:matrix.org".to_owned()));
        assert_eq!(state.active_space_id, "!ops:matrix.org");
        state.reduce_command(CoreCommand::SelectRoom("!war-room:matrix.org".to_owned()));
        assert_eq!(state.active_space_id, "!ops:matrix.org");
    }

    #[test]
    fn room_drafts_set_prune_bounds_and_clear_on_send_or_leave() {
        use crate::domain::{RoomDraft, MAX_ROOM_DRAFTS};
        let mut state = AppState::empty_logged_out();
        state.auth = AuthState::LoggedIn(SessionMeta {
            homeserver_url: "https://example.org".to_owned(),
            user_id: "@alice:example.org".to_owned(),
            device_id: "DEV1".to_owned(),
            cross_signing_ready: true,
        });

        // 1. Setting an empty/whitespace draft is a no-op and removes any existing entry.
        let noop = state.reduce_command(CoreCommand::SetRoomDraft {
            room_id: "!r1:example.org".to_owned(),
            body: "   \n\t ".to_owned(),
            reply_to_event_id: None,
        });
        assert!(!noop.state_changed);
        assert!(state.room_drafts.is_empty());

        // 2. Setting a non-empty draft stores it; setting whitespace+None removes it.
        let set_out = state.reduce_command(CoreCommand::SetRoomDraft {
            room_id: " !r1:example.org ".to_owned(),
            body: "hello draft".to_owned(),
            reply_to_event_id: Some(" $ev1 ".to_owned()),
        });
        assert!(set_out.state_changed);
        assert_eq!(
            state.room_draft_for("!r1:example.org"),
            Some(&RoomDraft {
                body: "hello draft".to_owned(),
                reply_to_event_id: Some("$ev1".to_owned()),
            })
        );

        let cleared = state.reduce_command(CoreCommand::SetRoomDraft {
            room_id: "!r1:example.org".to_owned(),
            body: "   ".to_owned(),
            reply_to_event_id: None,
        });
        assert!(cleared.state_changed);
        assert!(state.room_draft_for("!r1:example.org").is_none());

        // 3. UTF-8 truncation at MAX_ROOM_DRAFT_BODY_BYTES (16_384).
        let huge_body = "é".repeat(10_000); // 20_000 bytes
        state.reduce_command(CoreCommand::SetRoomDraft {
            room_id: "!r1:example.org".to_owned(),
            body: huge_body,
            reply_to_event_id: None,
        });
        let stored = state.room_draft_for("!r1:example.org").unwrap();
        assert!(stored.body.len() <= crate::domain::MAX_ROOM_DRAFT_BODY_BYTES);
        assert!(stored.body.is_char_boundary(stored.body.len()));

        // 4. SendMessage clears the room's draft automatically.
        state.reduce_command(CoreCommand::SendMessage {
            room_id: "!r1:example.org".to_owned(),
            client_txn_id: "txn-1".to_owned(),
            body: "actual message".to_owned(),
            reply_to_event_id: None,
            thread_root_event_id: None,
        });
        assert!(state.room_draft_for("!r1:example.org").is_none());

        // 5. SendVoiceNote clears the room's draft and emits BackendEffect::SendVoiceNote.
        state.reduce_command(CoreCommand::SetRoomDraft {
            room_id: "!r2:example.org".to_owned(),
            body: "unsent".to_owned(),
            reply_to_event_id: Some("$ev2".to_owned()),
        });
        let vn_out = state.reduce_command(CoreCommand::SendVoiceNote {
            room_id: "!r2:example.org".to_owned(),
            filename: "note.wav".to_owned(),
            mime_type: "audio/wav".to_owned(),
            duration_ms: 500,
            waveform: vec![10, 2000],
            data: vec![1, 2, 3],
            reply_to_event_id: Some("$ev2".to_owned()),
        });
        assert!(state.room_draft_for("!r2:example.org").is_none());
        assert!(matches!(
            vn_out.effects.as_slice(),
            [BackendEffect::SendVoiceNote { waveform, .. }] if waveform == &[10, 1024]
        ));

        // 6. LeaveRoom clears the room's draft and 256-room cap is enforced.
        state.reduce_command(CoreCommand::SetRoomDraft {
            room_id: "!r3:example.org".to_owned(),
            body: "bye".to_owned(),
            reply_to_event_id: None,
        });
        state.reduce_command(CoreCommand::LeaveRoom {
            room_id: "!r3:example.org".to_owned(),
        });
        assert!(state.room_draft_for("!r3:example.org").is_none());

        for idx in 0..(MAX_ROOM_DRAFTS + 12) {
            state.reduce_command(CoreCommand::SetRoomDraft {
                room_id: format!("!room{idx:04}:example.org"),
                body: "x".to_owned(),
                reply_to_event_id: None,
            });
        }
        assert_eq!(state.room_drafts.len(), MAX_ROOM_DRAFTS);

        // 7. SendVoiceNote rejects empty audio or non-audio MIME cleanly.
        let bad_vn = state.reduce_command(CoreCommand::SendVoiceNote {
            room_id: "!r1:example.org".to_owned(),
            filename: "bad.png".to_owned(),
            mime_type: "image/png".to_owned(),
            duration_ms: 500,
            waveform: vec![],
            data: vec![1, 2],
            reply_to_event_id: None,
        });
        assert!(bad_vn.effects.is_empty());
        assert!(state.last_error.is_some());
    }

    #[test]
    fn session_established_and_auth_failed_preserve_hydrated_room_drafts() {
        use crate::domain::RoomDraft;

        let mut state = AppState::empty_logged_out();
        let mut hydrated = BTreeMap::new();
        hydrated.insert(
            "!general:example.org".to_owned(),
            RoomDraft {
                body: "unsent launch draft".to_owned(),
                reply_to_event_id: Some("$reply1".to_owned()),
            },
        );
        state.reduce_command(CoreCommand::HydrateRoomDrafts {
            drafts: hydrated.clone(),
        });
        assert_eq!(state.room_drafts, hydrated);

        // AuthFailed (e.g. wrong passphrase or temporary offline restore failure) must NOT wipe drafts.
        let fail_out = state.reduce_backend_event(BackendEvent::AuthFailed {
            homeserver_url: "https://example.org".to_owned(),
            username: "@alice:example.org".to_owned(),
            reason: "Session restore failed: store error: store passphrase unlock failed: bad key"
                .to_owned(),
        });
        assert!(fail_out.state_changed);
        assert_eq!(state.room_drafts, hydrated);
        assert!(
            state
                .last_error
                .as_deref()
                .is_some_and(|e| e.contains("Incorrect local store passphrase")),
            "AuthFailed should route raw backend error through format_user_facing_error"
        );

        // SessionEstablished (startup restore or login) must NOT wipe drafts.
        let est_out = state.reduce_backend_event(BackendEvent::SessionEstablished(SessionMeta {
            homeserver_url: "https://example.org".to_owned(),
            user_id: "@alice:example.org".to_owned(),
            device_id: "DEV1".to_owned(),
            cross_signing_ready: true,
        }));
        assert!(est_out.state_changed);
        assert_eq!(state.room_drafts, hydrated);
    }

    #[test]
    fn oauth_generation_guard_drops_stale_cancelled_events_and_wires_prompt_create() {
        let mut state = AppState::empty_logged_out();

        // Start OAuth attempt #1 with `prompt_create: true` (account creation).
        let out1 = state.reduce_command(CoreCommand::StartOAuthLogin {
            homeserver_input: "matrix.org".to_owned(),
            store_dir: std::path::PathBuf::from("/tmp/store"),
            store_passphrase: crate::domain::SecretString::new("secret"),
            prompt_create: true,
        });
        let gen1 = match out1.effects.as_slice() {
            [BackendEffect::StartOAuthLogin {
                prompt_create: true,
                generation,
                ..
            }] => *generation,
            other => panic!("expected StartOAuthLogin with prompt_create=true, got {other:?}"),
        };

        // Start OAuth attempt #2 before attempt #1's cancellation arrives.
        let out2 = state.reduce_command(CoreCommand::StartOAuthLogin {
            homeserver_input: "matrix.org".to_owned(),
            store_dir: std::path::PathBuf::from("/tmp/store"),
            store_passphrase: crate::domain::SecretString::new("secret"),
            prompt_create: false,
        });
        let gen2 = match out2.effects.as_slice() {
            [BackendEffect::StartOAuthLogin {
                prompt_create: false,
                generation,
                ..
            }] => *generation,
            other => panic!("expected StartOAuthLogin gen2, got {other:?}"),
        };
        assert_ne!(gen1, gen2);

        state.reduce_backend_event(BackendEvent::OAuthBrowserReady {
            homeserver_url: "https://matrix-client.matrix.org".to_owned(),
            authorization_url: "https://account.matrix.org/authorize?state=gen2".to_owned(),
            redirect_uri: "http://127.0.0.1:41234/oauth/callback".to_owned(),
        });
        assert!(matches!(state.auth, AuthState::AwaitingOAuthBrowser { .. }));

        // Stale OAuthCancelled from attempt #1 must be ignored!
        let stale = state.reduce_backend_event(BackendEvent::OAuthCancelled { generation: gen1 });
        assert!(!stale.state_changed);
        assert!(matches!(state.auth, AuthState::AwaitingOAuthBrowser { .. }));

        // Matching-generation OAuthCancelled from attempt #2 transitions cleanly to LoggedOut.
        let current = state.reduce_backend_event(BackendEvent::OAuthCancelled { generation: gen2 });
        assert!(current.state_changed);
        assert_eq!(state.auth, AuthState::LoggedOut);
    }

    #[test]
    fn typing_teardown_clears_on_message_arrival_disconnect_expiry_and_sends() {
        use crate::state::{Duration, Instant, REMOTE_TYPING_EXPIRY_TTL};
        let mut state = AppState::empty_logged_out();
        state.auth = AuthState::LoggedIn(SessionMeta {
            user_id: "@me:hs".to_owned(),
            homeserver_url: "https://hs".to_owned(),
            device_id: "DEV".to_owned(),
            cross_signing_ready: true,
        });
        state.sync = SyncLifecycle::Syncing;
        state.reduce_backend_event(BackendEvent::TopologyUpdated {
            spaces: vec![],
            rooms: vec![
                RoomItem {
                    id: "!r1:hs".to_owned(),
                    space_id: SYNTHETIC_DM_SPACE_ID.to_owned(),
                    name: "r1".to_owned(),
                    topic: String::new(),
                    kind: RoomKind::Text,
                    unread_count: 0,
                    is_encrypted: false,
                    is_direct: false,
                    is_invited: false,
                    dm_peer_mxid: None,
                    active_participants: 0,
                    last_activity_ts: None,
                },
                RoomItem {
                    id: "!r2:hs".to_owned(),
                    space_id: SYNTHETIC_DM_SPACE_ID.to_owned(),
                    name: "r2".to_owned(),
                    topic: String::new(),
                    kind: RoomKind::Text,
                    unread_count: 0,
                    is_encrypted: false,
                    is_direct: false,
                    is_invited: false,
                    dm_peer_mxid: None,
                    active_participants: 0,
                    last_activity_ts: None,
                },
            ],
            space_topics: BTreeMap::new(),
            space_unjoined_rooms: BTreeMap::new(),
            dm_peer_statuses: BTreeMap::new(),
        });
        state.reduce_command(CoreCommand::SelectRoom("!r1:hs".to_owned()));

        // Remote typing cleared immediately when a message from that sender arrives
        state.reduce_backend_event(BackendEvent::TypingUsersUpdated {
            room_id: "!r1:hs".to_owned(),
            users: vec![
                TypingUser {
                    user_id: "@bob:hs".to_owned(),
                    display_name: "Bob".to_owned(),
                },
                TypingUser {
                    user_id: "@carol:hs".to_owned(),
                    display_name: "Carol".to_owned(),
                },
            ],
        });
        assert_eq!(state.typing_users_for("!r1:hs").len(), 2);

        let mut bob_msg = AppState::seed_msg("$m1", "!r1:hs", 1000, "00:00:01", "@bob:hs", "yo");
        bob_msg.delivery = DeliveryState::Sent;
        state.reduce_backend_event(BackendEvent::TimelineDiff {
            room_id: "!r1:hs".to_owned(),
            items: vec![bob_msg],
            prepend_history: false,
            has_more_back: Some(false),
        });
        assert_eq!(state.typing_users_for("!r1:hs").len(), 1);
        assert_eq!(state.typing_users_for("!r1:hs")[0].user_id, "@carol:hs");

        // 35s client-side expiry safety net prunes stale typing users
        assert!(!state.prune_expired_typing_users(
            Instant::now() + Duration::from_secs(10),
            REMOTE_TYPING_EXPIRY_TTL
        ));
        assert!(state.prune_expired_typing_users(
            Instant::now() + Duration::from_secs(36),
            REMOTE_TYPING_EXPIRY_TTL
        ));
        assert!(state.typing_users_for("!r1:hs").is_empty());

        // Reconnecting / Offline clears typing_users
        state.reduce_backend_event(BackendEvent::TypingUsersUpdated {
            room_id: "!r1:hs".to_owned(),
            users: vec![TypingUser {
                user_id: "@bob:hs".to_owned(),
                display_name: "Bob".to_owned(),
            }],
        });
        state.reduce_backend_event(BackendEvent::SyncLifecycleChanged(
            SyncLifecycle::Reconnecting,
        ));
        assert!(state.typing_users.is_empty());

        // SendSticker, SendAttachment, and Logout emit SetTyping(false)
        state.reduce_command(CoreCommand::SetTyping {
            room_id: "!r1:hs".to_owned(),
            typing: true,
        });
        let stk_out = state.reduce_command(CoreCommand::SendSticker {
            room_id: "!r1:hs".to_owned(),
            client_txn_id: "txn-stk".to_owned(),
            shortcode: "wave".to_owned(),
            body: "wave".to_owned(),
            mxc_uri: "mxc://hs/stk".to_owned(),
            mime_type: "image/png".to_owned(),
            width: None,
            height: None,
            thread_root_event_id: None,
        });
        assert!(stk_out.effects.contains(&BackendEffect::SetTyping {
            room_id: "!r1:hs".to_owned(),
            typing: false,
        }));

        state.reduce_command(CoreCommand::SetTyping {
            room_id: "!r1:hs".to_owned(),
            typing: true,
        });
        let att_out = state.reduce_command(CoreCommand::SendAttachment {
            room_id: "!r1:hs".to_owned(),
            filename: "a.txt".to_owned(),
            mime_type: "text/plain".to_owned(),
            bytes: std::sync::Arc::from(b"hi".as_slice()),
            thread_root_event_id: None,
        });
        assert!(att_out.effects.contains(&BackendEffect::SetTyping {
            room_id: "!r1:hs".to_owned(),
            typing: false,
        }));

        state.reduce_command(CoreCommand::SetTyping {
            room_id: "!r1:hs".to_owned(),
            typing: true,
        });
        let logout_out = state.reduce_command(CoreCommand::Logout);
        assert_eq!(
            logout_out.effects,
            vec![
                BackendEffect::SetTyping {
                    room_id: "!r1:hs".to_owned(),
                    typing: false,
                },
                BackendEffect::Logout,
            ]
        );
    }

    #[test]
    fn own_message_echo_before_receipt_never_triggers_unread_divider_and_receipt_clears_frozen_divider(
    ) {
        use crate::StickerMeta;
        let mut state = AppState::empty_logged_out();
        state.auth = AuthState::LoggedIn(SessionMeta {
            user_id: "@me:hs".to_owned(),
            homeserver_url: "https://hs".to_owned(),
            device_id: "DEV".to_owned(),
            cross_signing_ready: true,
        });
        state.sync = SyncLifecycle::Syncing;
        state.reduce_backend_event(BackendEvent::TopologyUpdated {
            spaces: vec![],
            rooms: vec![
                RoomItem {
                    id: "!r1:hs".to_owned(),
                    space_id: SYNTHETIC_DM_SPACE_ID.to_owned(),
                    name: "r1".to_owned(),
                    topic: String::new(),
                    kind: RoomKind::Text,
                    unread_count: 0,
                    is_encrypted: false,
                    is_direct: false,
                    is_invited: false,
                    dm_peer_mxid: None,
                    active_participants: 0,
                    last_activity_ts: None,
                },
                RoomItem {
                    id: "!r2:hs".to_owned(),
                    space_id: SYNTHETIC_DM_SPACE_ID.to_owned(),
                    name: "r2".to_owned(),
                    topic: String::new(),
                    kind: RoomKind::Text,
                    unread_count: 2,
                    is_encrypted: false,
                    is_direct: false,
                    is_invited: false,
                    dm_peer_mxid: None,
                    active_participants: 0,
                    last_activity_ts: None,
                },
            ],
            space_topics: BTreeMap::new(),
            space_unjoined_rooms: BTreeMap::new(),
            dm_peer_statuses: BTreeMap::new(),
        });
        state.reduce_command(CoreCommand::SelectRoom("!r1:hs".to_owned()));

        let mut remote1 = AppState::seed_msg("$e1", "!r1:hs", 1000, "00:00:01", "@bob:hs", "hi");
        remote1.delivery = DeliveryState::Sent;
        state.reduce_backend_event(BackendEvent::TimelineDiff {
            room_id: "!r1:hs".to_owned(),
            items: vec![remote1],
            prepend_history: false,
            has_more_back: Some(false),
        });
        state.reduce_backend_event(BackendEvent::RoomReadStateUpdated {
            room_id: "!r1:hs".to_owned(),
            last_read_event_id: Some("$e1".to_owned()),
            receipts_by_event: None,
        });

        // Own message echo arrives via TimelineDiff BEFORE RoomReadStateUpdated (text, sticker, attachment, voice, thread)
        let mut own_text = AppState::seed_msg("$e2", "!r1:hs", 2000, "00:00:02", "@me:hs", "mine");
        own_text.delivery = DeliveryState::Sent;
        let mut own_stk = AppState::seed_msg("$e3", "!r1:hs", 2001, "00:00:02", "@me:hs", "stk");
        own_stk.payload = TimelinePayload::Sticker(StickerMeta {
            body: "wave".to_owned(),
            mxc_uri: "mxc://hs/stk".to_owned(),
            mime_type: "image/png".to_owned(),
            width: None,
            height: None,
        });
        own_stk.delivery = DeliveryState::Sent;
        let mut own_thread =
            AppState::seed_msg("$e4", "!r1:hs", 2002, "00:00:02", "@me:hs", "thread");
        own_thread.thread_root_id = Some("$e1".to_owned());
        own_thread.delivery = DeliveryState::Sent;

        state.reduce_backend_event(BackendEvent::TimelineDiff {
            room_id: "!r1:hs".to_owned(),
            items: vec![own_text, own_stk, own_thread],
            prepend_history: false,
            has_more_back: Some(false),
        });
        assert_eq!(
            state
                .room_read_state_for("!r1:hs")
                .and_then(|rs| rs.unread_divider_after_event_id.as_deref()),
            None
        );

        // Remote message freezes divider after $e3; RoomReadStateUpdated catching up clears it
        let mut remote2 = AppState::seed_msg("$e5", "!r1:hs", 3000, "00:00:03", "@bob:hs", "new");
        remote2.delivery = DeliveryState::Sent;
        state.reduce_backend_event(BackendEvent::TimelineDiff {
            room_id: "!r1:hs".to_owned(),
            items: vec![remote2],
            prepend_history: false,
            has_more_back: Some(false),
        });
        assert_eq!(
            state
                .room_read_state_for("!r1:hs")
                .and_then(|rs| rs.unread_divider_after_event_id.as_deref()),
            Some("$e3")
        );

        state.reduce_backend_event(BackendEvent::RoomReadStateUpdated {
            room_id: "!r1:hs".to_owned(),
            last_read_event_id: Some("$e5".to_owned()),
            receipts_by_event: None,
        });
        assert_eq!(
            state
                .room_read_state_for("!r1:hs")
                .and_then(|rs| rs.unread_divider_after_event_id.as_deref()),
            None
        );

        // TopologyUpdated does not resurrect unread_count on active_room_id
        state.reduce_backend_event(BackendEvent::TopologyUpdated {
            spaces: vec![],
            rooms: vec![RoomItem {
                id: "!r1:hs".to_owned(),
                space_id: SYNTHETIC_DM_SPACE_ID.to_owned(),
                name: "r1".to_owned(),
                topic: String::new(),
                kind: RoomKind::Text,
                unread_count: 5,
                is_encrypted: false,
                is_direct: false,
                is_invited: false,
                dm_peer_mxid: None,
                active_participants: 0,
                last_activity_ts: None,
            }],
            space_topics: BTreeMap::new(),
            space_unjoined_rooms: BTreeMap::new(),
            dm_peer_statuses: BTreeMap::new(),
        });
        assert_eq!(state.active_room().map(|r| r.unread_count), Some(0));
    }

    #[test]
    fn desktop_notifications_suppress_initial_burst_utd_redacted_and_notify_on_utd_decrypt() {
        let mut state = AppState::empty_logged_out();
        state.auth = AuthState::LoggedIn(SessionMeta {
            user_id: "@me:hs".to_owned(),
            homeserver_url: "https://hs".to_owned(),
            device_id: "DEV".to_owned(),
            cross_signing_ready: true,
        });
        state.system.desktop_notifications = true;
        state.sync = SyncLifecycle::Syncing;
        state.reduce_backend_event(BackendEvent::TopologyUpdated {
            spaces: vec![],
            rooms: vec![RoomItem {
                id: "!r1:hs".to_owned(),
                space_id: SYNTHETIC_DM_SPACE_ID.to_owned(),
                name: "general".to_owned(),
                topic: String::new(),
                kind: RoomKind::Text,
                unread_count: 0,
                is_encrypted: true,
                is_direct: false,
                is_invited: false,
                dm_peer_mxid: None,
                active_participants: 0,
                last_activity_ts: None,
            }],
            space_topics: BTreeMap::new(),
            space_unjoined_rooms: BTreeMap::new(),
            dm_peer_statuses: BTreeMap::new(),
        });
        state.reduce_backend_event(BackendEvent::RoomNotificationModeUpdated {
            room_id: "!r1:hs".to_owned(),
            mode: RoomNotificationMode::MentionsOnly,
        });

        // 1. Initial room hydration burst while SyncLifecycle::Syncing -> suppressed (no historical burst)
        let mut hist1 =
            AppState::seed_msg("$h1", "!r1:hs", 100, "00:00:01", "@bob:hs", "hey @me:hs");
        hist1.delivery = DeliveryState::Sent;
        let mut hist2 =
            AppState::seed_msg("$h2", "!r1:hs", 101, "00:00:01", "@bob:hs", "ping @me:hs");
        hist2.delivery = DeliveryState::Sent;
        let out_hist = state.reduce_backend_event(BackendEvent::TimelineDiff {
            room_id: "!r1:hs".to_owned(),
            items: vec![hist1, hist2],
            prepend_history: false,
            has_more_back: Some(false),
        });
        assert!(out_hist.edge_events.is_empty());

        // 2. UnableToDecrypt and Redacted -> suppressed even in All mode
        state.reduce_backend_event(BackendEvent::RoomNotificationModeUpdated {
            room_id: "!r1:hs".to_owned(),
            mode: RoomNotificationMode::All,
        });
        let mut utd = AppState::seed_msg("$u1", "!r1:hs", 200, "00:00:02", "@bob:hs", "");
        utd.payload = TimelinePayload::UnableToDecrypt {
            session_id: Some("sess1".to_owned()),
        };
        let mut red = AppState::seed_msg("$red1", "!r1:hs", 201, "00:00:02", "@bob:hs", "");
        red.payload = TimelinePayload::Redacted;
        let out_utd = state.reduce_backend_event(BackendEvent::TimelineDiff {
            room_id: "!r1:hs".to_owned(),
            items: vec![utd, red],
            prepend_history: false,
            has_more_back: Some(false),
        });
        assert!(out_utd.edge_events.is_empty());

        // 3. Previously UTD event later decrypts with a mention -> notifies properly
        state.reduce_backend_event(BackendEvent::RoomNotificationModeUpdated {
            room_id: "!r1:hs".to_owned(),
            mode: RoomNotificationMode::MentionsOnly,
        });
        let mut decrypted =
            AppState::seed_msg("$u1", "!r1:hs", 200, "00:00:02", "@bob:hs", "ping @me:hs");
        decrypted.delivery = DeliveryState::Sent;
        let out_dec = state.reduce_backend_event(BackendEvent::TimelineDiff {
            room_id: "!r1:hs".to_owned(),
            items: vec![decrypted],
            prepend_history: false,
            has_more_back: Some(false),
        });
        assert_eq!(out_dec.edge_events.len(), 1);
    }

    #[test]
    fn deduplicate_active_call_members_filters_room_call_forged_future_ts_and_expired() {
        use super::{
            deduplicate_active_call_members, ActiveCallMemberCandidate,
            MAX_CALL_MEMBER_FUTURE_SKEW_MS,
        };
        let now = 1_733_130_100_000u64;
        let candidates = vec![
            // Duplicate (sender, device) from MSC3401 + stable m.call.member -> keeps latest ts
            ActiveCallMemberCandidate {
                sender: "@bob:hs".to_owned(),
                device_id: "BDEV1".to_owned(),
                is_room_call: true,
                origin_ts_ms: now - 5_000,
                client_created_ts_ms: Some(now - 5_000),
                expires_ms: 60_000,
            },
            ActiveCallMemberCandidate {
                sender: "@bob:hs".to_owned(),
                device_id: "BDEV1".to_owned(),
                is_room_call: true,
                origin_ts_ms: now - 2_000,
                client_created_ts_ms: Some(now - 2_000),
                expires_ms: 60_000,
            },
            // Non-room call -> ignored
            ActiveCallMemberCandidate {
                sender: "@carol:hs".to_owned(),
                device_id: "CDEV".to_owned(),
                is_room_call: false,
                origin_ts_ms: now - 1_000,
                client_created_ts_ms: None,
                expires_ms: 60_000,
            },
            // Forged future client created_ts -> rejected
            ActiveCallMemberCandidate {
                sender: "@mallory:hs".to_owned(),
                device_id: "MDEV".to_owned(),
                is_room_call: true,
                origin_ts_ms: now - 1_000,
                client_created_ts_ms: Some(now + MAX_CALL_MEMBER_FUTURE_SKEW_MS + 10_000),
                expires_ms: 60_000,
            },
            // Expired -> rejected
            ActiveCallMemberCandidate {
                sender: "@old:hs".to_owned(),
                device_id: "ODEV".to_owned(),
                is_room_call: true,
                origin_ts_ms: now - 120_000,
                client_created_ts_ms: None,
                expires_ms: 60_000,
            },
        ];

        let out = deduplicate_active_call_members(&candidates, now);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].user_id, "@bob:hs");
        assert_eq!(out[0].device_id, "BDEV1");
        assert_eq!(out[0].created_ts_ms, now - 2_000);
    }

    #[test]
    fn incoming_call_notification_filters_and_auto_dismisses() {
        use super::{ActiveCallMember, CallNotificationType};

        let mut state = AppState::empty_logged_out();
        state.auth = AuthState::LoggedIn(SessionMeta {
            user_id: "@alice:hs".to_owned(),
            homeserver_url: "https://hs".to_owned(),
            device_id: "ADEV".to_owned(),
            cross_signing_ready: true,
        });
        state.system.desktop_notifications = true;
        state.reduce_backend_event(BackendEvent::TopologyUpdated {
            spaces: vec![],
            rooms: vec![
                RoomItem {
                    id: "!dm:hs".to_owned(),
                    space_id: SYNTHETIC_DM_SPACE_ID.to_owned(),
                    name: "Bob".to_owned(),
                    topic: String::new(),
                    kind: RoomKind::Text,
                    is_direct: true,
                    dm_peer_mxid: Some("@bob:hs".to_owned()),
                    is_encrypted: true,
                    is_invited: false,
                    unread_count: 0,
                    active_participants: 0,
                    last_activity_ts: None,
                },
                RoomItem {
                    id: "!muted:hs".to_owned(),
                    space_id: SYNTHETIC_DM_SPACE_ID.to_owned(),
                    name: "Muted".to_owned(),
                    topic: String::new(),
                    kind: RoomKind::Text,
                    is_direct: false,
                    dm_peer_mxid: None,
                    is_encrypted: true,
                    is_invited: false,
                    unread_count: 0,
                    active_participants: 0,
                    last_activity_ts: None,
                },
            ],
            space_topics: BTreeMap::new(),
            space_unjoined_rooms: BTreeMap::new(),
            dm_peer_statuses: BTreeMap::new(),
        });
        state.reduce_backend_event(BackendEvent::IgnoredUsersUpdated {
            user_ids: vec!["@ignored:hs".to_owned()],
        });
        state.reduce_backend_event(BackendEvent::RoomNotificationModeUpdated {
            room_id: "!muted:hs".to_owned(),
            mode: RoomNotificationMode::Muted,
        });

        let now = 1_733_130_100_000u64;
        // Own user -> ignored
        state.reduce_backend_event(BackendEvent::IncomingCallNotification {
            event_id: "$self".to_owned(),
            room_id: "!dm:hs".to_owned(),
            sender: "@alice:hs".to_owned(),
            sender_device_id: Some("OTHER".to_owned()),
            sender_display_name: "Alice".to_owned(),
            notification_type: CallNotificationType::Ring,
            origin_ts_ms: now,
            sender_ts_ms: Some(now),
            lifetime_ms: 60_000,
            now_ms: now,
        });
        assert!(state.incoming_call.is_none());

        // Ignored user -> ignored
        state.reduce_backend_event(BackendEvent::IncomingCallNotification {
            event_id: "$ign".to_owned(),
            room_id: "!dm:hs".to_owned(),
            sender: "@ignored:hs".to_owned(),
            sender_device_id: None,
            sender_display_name: "Ignored".to_owned(),
            notification_type: CallNotificationType::Ring,
            origin_ts_ms: now,
            sender_ts_ms: Some(now),
            lifetime_ms: 60_000,
            now_ms: now,
        });
        assert!(state.incoming_call.is_none());

        // Muted room -> ignored
        state.reduce_backend_event(BackendEvent::IncomingCallNotification {
            event_id: "$mut".to_owned(),
            room_id: "!muted:hs".to_owned(),
            sender: "@bob:hs".to_owned(),
            sender_device_id: None,
            sender_display_name: "Bob".to_owned(),
            notification_type: CallNotificationType::Ring,
            origin_ts_ms: now,
            sender_ts_ms: Some(now),
            lifetime_ms: 60_000,
            now_ms: now,
        });
        assert!(state.incoming_call.is_none());

        // Stale (>60s old) -> ignored
        state.reduce_backend_event(BackendEvent::IncomingCallNotification {
            event_id: "$old".to_owned(),
            room_id: "!dm:hs".to_owned(),
            sender: "@bob:hs".to_owned(),
            sender_device_id: None,
            sender_display_name: "Bob".to_owned(),
            notification_type: CallNotificationType::Ring,
            origin_ts_ms: now - 70_000,
            sender_ts_ms: Some(now - 70_000),
            lifetime_ms: 60_000,
            now_ms: now,
        });
        assert!(state.incoming_call.is_none());

        // Valid incoming ring -> accepted + DesktopNotification emitted
        let out = state.reduce_backend_event(BackendEvent::IncomingCallNotification {
            event_id: "$ok1".to_owned(),
            room_id: "!dm:hs".to_owned(),
            sender: "@bob:hs".to_owned(),
            sender_device_id: Some("BDEV".to_owned()),
            sender_display_name: "Bob".to_owned(),
            notification_type: CallNotificationType::Ring,
            origin_ts_ms: now - 1_000,
            sender_ts_ms: Some(now - 1_000),
            lifetime_ms: 60_000,
            now_ms: now,
        });
        assert!(state.incoming_call.is_some());
        assert_eq!(out.edge_events.len(), 1);

        // Silence toggles silenced without dismissing
        state.reduce_command(CoreCommand::SilenceIncomingCall);
        assert!(state.incoming_call.as_ref().unwrap().silenced);

        // Caller hangup (empty m.call.member) auto-dismisses
        state.reduce_backend_event(BackendEvent::RoomCallMembersUpdated {
            room_id: "!dm:hs".to_owned(),
            members: vec![],
        });
        assert!(state.incoming_call.is_none());

        // Another own device answering in m.call.member auto-dismisses
        state.reduce_backend_event(BackendEvent::IncomingCallNotification {
            event_id: "$ok2".to_owned(),
            room_id: "!dm:hs".to_owned(),
            sender: "@bob:hs".to_owned(),
            sender_device_id: Some("BDEV".to_owned()),
            sender_display_name: "Bob".to_owned(),
            notification_type: CallNotificationType::Ring,
            origin_ts_ms: now,
            sender_ts_ms: Some(now),
            lifetime_ms: 60_000,
            now_ms: now,
        });
        assert!(state.incoming_call.is_some());
        state.reduce_backend_event(BackendEvent::RoomCallMembersUpdated {
            room_id: "!dm:hs".to_owned(),
            members: vec![
                ActiveCallMember {
                    user_id: "@bob:hs".to_owned(),
                    device_id: "BDEV".to_owned(),
                    created_ts_ms: now,
                    expires_ms: 60_000,
                    display_name: None,
                    avatar_url: None,
                },
                ActiveCallMember {
                    user_id: "@alice:hs".to_owned(),
                    device_id: "OTHER_OWN".to_owned(),
                    created_ts_ms: now + 500,
                    expires_ms: 60_000,
                    display_name: None,
                    avatar_url: None,
                },
            ],
        });
        assert!(state.incoming_call.is_none());

        // Timeout expiry
        state.reduce_backend_event(BackendEvent::IncomingCallNotification {
            event_id: "$ok3".to_owned(),
            room_id: "!dm:hs".to_owned(),
            sender: "@bob:hs".to_owned(),
            sender_device_id: Some("BDEV".to_owned()),
            sender_display_name: "Bob".to_owned(),
            notification_type: CallNotificationType::Ring,
            origin_ts_ms: now,
            sender_ts_ms: Some(now),
            lifetime_ms: 60_000,
            now_ms: now,
        });
        assert!(state.expire_incoming_call_if_needed(now + 60_000));
        assert!(state.incoming_call.is_none());
    }

    #[test]
    fn msc4310_decline_clears_rings_updates_activity_and_synthesizes_call_notices() {
        use super::CallNotificationType;
        use crate::domain::CallNoticeKind;

        let mut state = AppState::empty_logged_out();
        state.auth = AuthState::LoggedIn(SessionMeta {
            user_id: "@alice:hs".to_owned(),
            homeserver_url: "https://hs".to_owned(),
            device_id: "ADEV".to_owned(),
            cross_signing_ready: true,
        });
        state.reduce_backend_event(BackendEvent::TopologyUpdated {
            spaces: vec![],
            rooms: vec![RoomItem {
                id: "!dm:hs".to_owned(),
                space_id: SYNTHETIC_DM_SPACE_ID.to_owned(),
                name: "Bob".to_owned(),
                topic: String::new(),
                kind: RoomKind::Text,
                is_direct: true,
                dm_peer_mxid: Some("@bob:hs".to_owned()),
                is_encrypted: true,
                is_invited: false,
                unread_count: 0,
                active_participants: 0,
                last_activity_ts: Some(1_000),
            }],
            space_topics: BTreeMap::new(),
            space_unjoined_rooms: BTreeMap::new(),
            dm_peer_statuses: BTreeMap::new(),
        });

        let now = 1_733_130_100_000u64;
        // 1. Incoming ring bumps last_activity_ts
        state.reduce_backend_event(BackendEvent::IncomingCallNotification {
            event_id: "$ring-decline".to_owned(),
            room_id: "!dm:hs".to_owned(),
            sender: "@bob:hs".to_owned(),
            sender_device_id: Some("BDEV".to_owned()),
            sender_display_name: "Bob".to_owned(),
            notification_type: CallNotificationType::Ring,
            origin_ts_ms: now,
            sender_ts_ms: Some(now),
            lifetime_ms: 60_000,
            now_ms: now,
        });
        assert!(state.incoming_call.is_some());
        assert_eq!(state.rooms[0].last_activity_ts, Some(now));

        // 2. Callee clicks [DECLINE] -> clears incoming_call, emits SendCallDecline, adds Declined notice
        let dec_out = state.reduce_command(CoreCommand::DeclineIncomingCall {
            room_id: "!dm:hs".to_owned(),
            notification_event_id: "$ring-decline".to_owned(),
        });
        assert!(state.incoming_call.is_none());
        assert!(dec_out.effects.contains(&BackendEffect::SendCallDecline {
            room_id: "!dm:hs".to_owned(),
            notification_event_id: "$ring-decline".to_owned(),
        }));
        let tl = state.timelines.get("!dm:hs").expect("dm timeline");
        assert!(tl.items.iter().any(|it| matches!(
            &it.payload,
            TimelinePayload::SystemCallNotice {
                kind: CallNoticeKind::Declined,
                notification_event_id: Some(eid),
                ..
            } if eid == "$ring-decline"
        )));

        // 3. Unanswered ring expiring via ExpireIncomingCall synthesizes Missed,
        //    then inbound IncomingCallDeclined upgrades it to Declined and emits CallDeclined.
        state.reduce_backend_event(BackendEvent::IncomingCallNotification {
            event_id: "$ring-miss".to_owned(),
            room_id: "!dm:hs".to_owned(),
            sender: "@bob:hs".to_owned(),
            sender_device_id: Some("BDEV".to_owned()),
            sender_display_name: "Bob".to_owned(),
            notification_type: CallNotificationType::Ring,
            origin_ts_ms: now + 10_000,
            sender_ts_ms: Some(now + 10_000),
            lifetime_ms: 60_000,
            now_ms: now + 10_000,
        });
        assert!(state.incoming_call.is_some());
        state.reduce_command(CoreCommand::ExpireIncomingCall {
            room_id: "!dm:hs".to_owned(),
            notification_event_id: "$ring-miss".to_owned(),
        });
        assert!(state.incoming_call.is_none());
        let missed_count = state.timelines["!dm:hs"]
            .items
            .iter()
            .filter(|it| {
                matches!(
                    &it.payload,
                    TimelinePayload::SystemCallNotice {
                        kind: CallNoticeKind::Missed,
                        notification_event_id: Some(eid),
                        ..
                    } if eid == "$ring-miss"
                )
            })
            .count();
        assert_eq!(missed_count, 1);

        // Inbound MSC4310 decline upgrades the same notification notice to Declined and emits CoreEvent::CallDeclined
        let inbound_dec = state.reduce_backend_event(BackendEvent::IncomingCallDeclined {
            event_id: "$dec-ev".to_owned(),
            room_id: "!dm:hs".to_owned(),
            sender: "@bob:hs".to_owned(),
            sender_display_name: "Bob".to_owned(),
            notification_event_id: "$ring-miss".to_owned(),
            origin_ts_ms: now + 80_000,
        });
        assert!(inbound_dec.edge_events.iter().any(
            |e| matches!(e, CoreEvent::CallDeclined { room_id, notification_event_id, .. }
                if room_id == "!dm:hs" && notification_event_id == "$ring-miss")
        ));
        let matching_notices: Vec<&TimelineEventItem> = state.timelines["!dm:hs"]
            .items
            .iter()
            .filter(|it| {
                matches!(
                    &it.payload,
                    TimelinePayload::SystemCallNotice {
                        notification_event_id: Some(eid),
                        ..
                    } if eid == "$ring-miss"
                )
            })
            .collect();
        assert_eq!(matching_notices.len(), 1);
        assert!(matches!(
            matching_notices[0].payload,
            TimelinePayload::SystemCallNotice {
                kind: CallNoticeKind::Declined,
                ..
            }
        ));

        // 4. Inbound MSC4310 decline while another device is still ringing dismisses incoming_call
        state.reduce_backend_event(BackendEvent::IncomingCallNotification {
            event_id: "$ring-other-dev".to_owned(),
            room_id: "!dm:hs".to_owned(),
            sender: "@bob:hs".to_owned(),
            sender_device_id: Some("BDEV".to_owned()),
            sender_display_name: "Bob".to_owned(),
            notification_type: CallNotificationType::Ring,
            origin_ts_ms: now + 90_000,
            sender_ts_ms: Some(now + 90_000),
            lifetime_ms: 60_000,
            now_ms: now + 90_000,
        });
        assert!(state.incoming_call.is_some());
        state.reduce_backend_event(BackendEvent::IncomingCallDeclined {
            event_id: "$dec-own-other".to_owned(),
            room_id: "!dm:hs".to_owned(),
            sender: "@alice:hs".to_owned(),
            sender_display_name: "Alice".to_owned(),
            notification_event_id: "$ring-other-dev".to_owned(),
            origin_ts_ms: now + 91_000,
        });
        assert!(state.incoming_call.is_none());
    }

    #[test]
    fn active_typing_users_at_reads_live_and_expired_without_mutating_state() {
        use crate::state::{Duration, Instant, REMOTE_TYPING_EXPIRY_TTL};
        let mut state = AppState::empty_logged_out();
        state.reduce_backend_event(BackendEvent::TypingUsersUpdated {
            room_id: "!r1:hs".to_owned(),
            users: vec![TypingUser {
                user_id: "@bob:hs".to_owned(),
                display_name: "Bob".to_owned(),
            }],
        });
        let before_users = state.typing_users.clone();
        let before_updated = state.typing_updated_at.clone();
        let now = Instant::now();

        // Live before the TTL.
        let live = state.active_typing_users_at(
            "!r1:hs",
            now + Duration::from_secs(10),
            REMOTE_TYPING_EXPIRY_TTL,
        );
        assert_eq!(live.len(), 1);
        assert_eq!(live[0].user_id, "@bob:hs");
        assert!(!state
            .has_expired_typing_users(now + Duration::from_secs(10), REMOTE_TYPING_EXPIRY_TTL));

        // Expired at/after the TTL, hidden from the read helper without mutating AppState.
        assert!(state
            .active_typing_users_at(
                "!r1:hs",
                now + REMOTE_TYPING_EXPIRY_TTL,
                REMOTE_TYPING_EXPIRY_TTL,
            )
            .is_empty());
        assert!(state
            .has_expired_typing_users(now + REMOTE_TYPING_EXPIRY_TTL, REMOTE_TYPING_EXPIRY_TTL));
        assert_eq!(state.typing_users, before_users);
        assert_eq!(state.typing_updated_at, before_updated);
        assert_eq!(state.typing_users_for("!r1:hs").len(), 1);

        // Unknown room is always empty and never marks any other room expired.
        assert!(state
            .active_typing_users_at("!missing:hs", now, REMOTE_TYPING_EXPIRY_TTL)
            .is_empty());
    }

    fn timeline_state_for_test(room_ids: &[&str]) -> AppState {
        let mut state = AppState::empty_logged_out();
        state.reduce_backend_event(BackendEvent::SessionEstablished(SessionMeta {
            homeserver_url: "https://hs".to_owned(),
            user_id: "@me:hs".to_owned(),
            device_id: "DEV".to_owned(),
            cross_signing_ready: true,
        }));
        let rooms: Vec<RoomItem> = room_ids
            .iter()
            .map(|rid| RoomItem {
                id: (*rid).to_owned(),
                space_id: SYNTHETIC_DM_SPACE_ID.to_owned(),
                name: (*rid).to_owned(),
                topic: String::new(),
                kind: RoomKind::Text,
                is_direct: false,
                dm_peer_mxid: None,
                is_encrypted: false,
                is_invited: false,
                unread_count: 0,
                active_participants: 0,
                last_activity_ts: None,
            })
            .collect();
        state.reduce_backend_event(BackendEvent::TopologyUpdated {
            spaces: Vec::new(),
            rooms,
            space_topics: BTreeMap::new(),
            space_unjoined_rooms: BTreeMap::new(),
            dm_peer_statuses: BTreeMap::new(),
        });
        state
    }

    fn seed_event(room_id: &str, idx: usize, delivery: DeliveryState) -> TimelineEventItem {
        TimelineEventItem {
            event_id: format!("$e{idx}"),
            room_id: room_id.to_owned(),
            sender: "@bob:hs".to_owned(),
            sender_display_name: Some("Bob".to_owned()),
            timestamp_ms: idx as u64,
            formatted_time: "00:00:00".to_owned(),
            payload: TimelinePayload::Text {
                body: format!("msg {idx}"),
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
        }
    }

    #[test]
    fn app_state_arc_fields_serialize_round_trip_identically() {
        let mut state = timeline_state_for_test(&["!r1:hs", "!r2:hs"]);
        state.reduce_command(CoreCommand::SelectRoom("!r1:hs".to_owned()));
        state.reduce_backend_event(BackendEvent::TimelineDiff {
            room_id: "!r1:hs".to_owned(),
            items: vec![
                seed_event("!r1:hs", 1, DeliveryState::Sent),
                seed_event("!r1:hs", 2, DeliveryState::Sent),
            ],
            prepend_history: false,
            has_more_back: Some(true),
        });
        state.reduce_backend_event(BackendEvent::RoomReadStateUpdated {
            room_id: "!r1:hs".to_owned(),
            last_read_event_id: Some("$e1".to_owned()),
            receipts_by_event: Some(BTreeMap::from([(
                "$e1".to_owned(),
                vec![TypingUser {
                    user_id: "@bob:hs".to_owned(),
                    display_name: "Bob".to_owned(),
                }],
            )])),
        });
        let json = serde_json::to_value(&state).expect("serialize AppState");
        assert!(json.get("timelines").and_then(|v| v.as_object()).is_some());
        assert!(json.get("rooms").and_then(|v| v.as_array()).is_some());
        assert!(json.get("spaces").and_then(|v| v.as_array()).is_some());
        let decoded: AppState = serde_json::from_value(json.clone()).expect("deserialize AppState");
        assert_eq!(
            serde_json::to_value(&decoded).expect("re-serialize AppState"),
            json
        );
        assert_eq!(decoded.timelines["!r1:hs"].items.len(), 2);
        assert!(decoded.timelines["!r1:hs"].has_more_back);
        assert_eq!(
            decoded.room_read_states["!r1:hs"]
                .last_read_event_id
                .as_deref(),
            Some("$e1")
        );
    }

    #[test]
    fn app_state_clone_shares_arc_pointers_for_unchanged_collections() {
        let mut state = timeline_state_for_test(&["!r1:hs", "!r2:hs"]);
        state.reduce_command(CoreCommand::SelectRoom("!r1:hs".to_owned()));
        state.reduce_backend_event(BackendEvent::TimelineDiff {
            room_id: "!r1:hs".to_owned(),
            items: vec![seed_event("!r1:hs", 1, DeliveryState::Sent)],
            prepend_history: false,
            has_more_back: Some(false),
        });
        state.reduce_backend_event(BackendEvent::RoomImagePackUpdated {
            room_id: "!r1:hs".to_owned(),
            state_key: "pack".to_owned(),
            pack: None,
        });
        let cloned = state.clone();
        assert!(Arc::ptr_eq(&state.rooms, &cloned.rooms));
        assert!(Arc::ptr_eq(&state.spaces, &cloned.spaces));
        assert!(Arc::ptr_eq(&state.timelines, &cloned.timelines));
        assert!(Arc::ptr_eq(&state.room_members, &cloned.room_members));
        assert!(Arc::ptr_eq(
            &state.room_image_packs,
            &cloned.room_image_packs
        ));
        assert!(Arc::ptr_eq(
            &state.room_read_states,
            &cloned.room_read_states
        ));
        assert!(Arc::ptr_eq(&state.room_settings, &cloned.room_settings));
        assert!(Arc::ptr_eq(
            &state.room_pinned_messages,
            &cloned.room_pinned_messages
        ));
        assert!(Arc::ptr_eq(
            &state.room_soundboards,
            &cloned.room_soundboards
        ));
        assert!(Arc::ptr_eq(
            &state.account_image_packs,
            &cloned.account_image_packs
        ));

        let mut mutated = state.clone();
        mutated.reduce_command(CoreCommand::SetRoomDraft {
            room_id: "!r1:hs".to_owned(),
            body: "draft".to_owned(),
            reply_to_event_id: None,
        });
        mutated.reduce_command(CoreCommand::SetTyping {
            room_id: "!r1:hs".to_owned(),
            typing: true,
        });
        assert!(Arc::ptr_eq(&state.rooms, &mutated.rooms));
        assert!(Arc::ptr_eq(&state.timelines, &mutated.timelines));
        assert!(Arc::ptr_eq(&state.room_members, &mutated.room_members));
        assert!(Arc::ptr_eq(
            &state.room_image_packs,
            &mutated.room_image_packs
        ));
    }

    #[test]
    fn mutating_one_room_timeline_only_copies_that_rooms_arc() {
        let mut state = timeline_state_for_test(&["!r1:hs", "!r2:hs", "!r3:hs"]);
        state.reduce_command(CoreCommand::SelectRoom("!r1:hs".to_owned()));
        for (idx, room_id) in ["!r1:hs", "!r2:hs", "!r3:hs"].iter().enumerate() {
            state.reduce_backend_event(BackendEvent::TimelineDiff {
                room_id: (*room_id).to_owned(),
                items: vec![seed_event(room_id, idx + 1, DeliveryState::Sent)],
                prepend_history: false,
                has_more_back: Some(false),
            });
        }
        let before = state.clone();
        assert!(Arc::ptr_eq(
            &before.timelines["!r1:hs"],
            &state.timelines["!r1:hs"]
        ));
        assert!(Arc::ptr_eq(
            &before.timelines["!r2:hs"],
            &state.timelines["!r2:hs"]
        ));
        assert!(Arc::ptr_eq(
            &before.timelines["!r3:hs"],
            &state.timelines["!r3:hs"]
        ));

        state.reduce_backend_event(BackendEvent::TimelineDiff {
            room_id: "!r2:hs".to_owned(),
            items: vec![seed_event("!r2:hs", 9, DeliveryState::Sent)],
            prepend_history: false,
            has_more_back: None,
        });
        assert!(Arc::ptr_eq(
            &before.timelines["!r1:hs"],
            &state.timelines["!r1:hs"]
        ));
        assert!(!Arc::ptr_eq(
            &before.timelines["!r2:hs"],
            &state.timelines["!r2:hs"]
        ));
        assert!(Arc::ptr_eq(
            &before.timelines["!r3:hs"],
            &state.timelines["!r3:hs"]
        ));
        assert_eq!(state.timelines["!r2:hs"].items.len(), 2);
    }

    #[test]
    fn active_room_timeline_cap_sets_has_more_back_and_preserves_newest_and_unsent() {
        let mut state = timeline_state_for_test(&["!r1:hs"]);
        state.reduce_command(CoreCommand::SelectRoom("!r1:hs".to_owned()));
        let cap = crate::state::MAX_ACTIVE_TIMELINE_ITEMS;
        let mut items: Vec<TimelineEventItem> = (0..cap + 25)
            .map(|i| seed_event("!r1:hs", i, DeliveryState::Sent))
            .collect();
        let failed = TimelineEventItem {
            event_id: "local-failed".to_owned(),
            delivery: DeliveryState::Failed {
                error: "offline".to_owned(),
            },
            ..seed_event("!r1:hs", 0, DeliveryState::Sent)
        };
        let sending = TimelineEventItem {
            event_id: "local-sending".to_owned(),
            delivery: DeliveryState::Sending {
                client_txn_id: "txn-1".to_owned(),
            },
            ..seed_event("!r1:hs", 0, DeliveryState::Sent)
        };
        items.insert(0, failed);
        items.push(sending);
        state.reduce_backend_event(BackendEvent::TimelineDiff {
            room_id: "!r1:hs".to_owned(),
            items,
            prepend_history: false,
            has_more_back: Some(false),
        });
        let tl = state.room_timeline("!r1:hs").expect("timeline");
        assert!(tl.has_more_back);
        assert!(tl.items.len() <= cap + 2);
        assert!(tl.items.iter().any(|i| i.event_id == "local-failed"));
        assert!(tl.items.iter().any(|i| i.event_id == "local-sending"));
        assert!(tl
            .items
            .iter()
            .any(|i| i.event_id == format!("$e{}", cap + 24)));
        assert!(!tl.items.iter().any(|i| i.event_id == "$e0"));
    }

    #[test]
    fn multi_page_backward_pagination_retains_history_above_live_cap_while_room_switch_evicts() {
        let mut state = timeline_state_for_test(&["!dm:matrix.org", "!other:matrix.org"]);
        state.reduce_command(CoreCommand::SelectRoom("!dm:matrix.org".to_owned()));

        // Newly selected joined DM with 0 hydrated items starts with `has_more_back = true`.
        assert!(state
            .room_timeline("!dm:matrix.org")
            .is_some_and(|tl| tl.has_more_back && !tl.loading_back));

        // Initial Sliding Sync window arrives with `has_more_back: None` (15 recent messages).
        let cap = crate::state::MAX_ACTIVE_TIMELINE_ITEMS;
        let initial_start = cap + 185;
        let initial_items: Vec<TimelineEventItem> = (initial_start..initial_start + 15)
            .map(|i| seed_event("!dm:matrix.org", i, DeliveryState::Sent))
            .collect();
        state.reduce_backend_event(BackendEvent::TimelineDiff {
            room_id: "!dm:matrix.org".to_owned(),
            items: initial_items,
            prepend_history: false,
            has_more_back: None,
        });
        assert!(state.room_timeline("!dm:matrix.org").unwrap().has_more_back);

        // User paginates backward in multiple pages totaling > MAX_ACTIVE_TIMELINE_ITEMS (1200 items).
        let mut cursor = initial_start;
        while cursor > 0 {
            let next_start = cursor.saturating_sub(200);
            state.reduce_command(CoreCommand::PaginateBack {
                room_id: "!dm:matrix.org".to_owned(),
                limit: 200,
            });
            let mut page: Vec<TimelineEventItem> = (next_start..cursor)
                .map(|i| seed_event("!dm:matrix.org", i, DeliveryState::Sent))
                .collect();
            // Inject an overlapping duplicate event from the previous page to verify deduplication.
            page.push(seed_event("!dm:matrix.org", cursor, DeliveryState::Sent));
            state.reduce_backend_event(BackendEvent::TimelineDiff {
                room_id: "!dm:matrix.org".to_owned(),
                items: page,
                prepend_history: true,
                has_more_back: Some(next_start > 0),
            });
            cursor = next_start;
        }

        // Terminal start-of-room sets `has_more_back = false`, and ALL 1200 items are retained
        // in strict chronological order without eviction under `MAX_ACTIVE_TIMELINE_ITEMS`.
        let tl = state.room_timeline("!dm:matrix.org").expect("dm timeline");
        assert!(!tl.has_more_back);
        assert!(!tl.loading_back);
        assert_eq!(tl.items.len(), initial_start + 15);
        assert_eq!(tl.items.first().unwrap().event_id, "$e0");
        assert_eq!(
            tl.items.last().unwrap().event_id,
            format!("$e{}", initial_start + 14)
        );
        assert!(tl
            .items
            .windows(2)
            .all(|w| w[0].timestamp_ms <= w[1].timestamp_ms));

        // Incoming live message while actively browsing history MUST NOT evict the older messages.
        state.reduce_backend_event(BackendEvent::TimelineDiff {
            room_id: "!dm:matrix.org".to_owned(),
            items: vec![seed_event(
                "!dm:matrix.org",
                initial_start + 15,
                DeliveryState::Sent,
            )],
            prepend_history: false,
            has_more_back: None,
        });
        let tl_after_live = state.room_timeline("!dm:matrix.org").expect("dm timeline");
        assert_eq!(tl_after_live.items.len(), initial_start + 16);
        assert_eq!(tl_after_live.items.first().unwrap().event_id, "$e0");

        // Switching to another room immediately trims the now-inactive DM back to INACTIVE_TIMELINE_KEEP_ITEMS
        // and restores `has_more_back = true` so RAM stays tight.
        state.reduce_command(CoreCommand::SelectRoom("!other:matrix.org".to_owned()));
        let tl_trimmed = state
            .room_timeline("!dm:matrix.org")
            .expect("warm trimmed dm");
        assert_eq!(
            tl_trimmed.items.len(),
            crate::state::INACTIVE_TIMELINE_KEEP_ITEMS
        );
        assert!(tl_trimmed.has_more_back);
    }

    #[test]
    fn prepend_dedup_chronological_order_and_utd_protection() {
        let mut state = timeline_state_for_test(&["!dm:matrix.org"]);
        state.reduce_command(CoreCommand::SelectRoom("!dm:matrix.org".to_owned()));

        // Existing decrypted message $e20 + optimistic sending message at tail.
        let mut decrypted_e20 = seed_event("!dm:matrix.org", 20, DeliveryState::Sent);
        decrypted_e20.timestamp_ms = 20_000;
        let mut optimistic = seed_event(
            "!dm:matrix.org",
            999,
            DeliveryState::Sending {
                client_txn_id: "txn-1".to_owned(),
            },
        );
        optimistic.event_id = "local-txn-1".to_owned();
        optimistic.timestamp_ms = 0;

        state.reduce_backend_event(BackendEvent::TimelineDiff {
            room_id: "!dm:matrix.org".to_owned(),
            items: vec![decrypted_e20, optimistic],
            prepend_history: false,
            has_more_back: None,
        });

        // Prepend batch containing an older message, an out-of-order timestamp, a duplicate within
        // the batch, and a UTD duplicate of already-decrypted $e20.
        let mut e10 = seed_event("!dm:matrix.org", 10, DeliveryState::Sent);
        e10.timestamp_ms = 10_000;
        let mut e15 = seed_event("!dm:matrix.org", 15, DeliveryState::Sent);
        e15.timestamp_ms = 15_000;
        let mut utd_dup_e20 = seed_event("!dm:matrix.org", 20, DeliveryState::Sent);
        utd_dup_e20.timestamp_ms = 20_000;
        utd_dup_e20.payload = TimelinePayload::UnableToDecrypt {
            session_id: Some("sess-1".to_owned()),
        };

        state.reduce_backend_event(BackendEvent::TimelineDiff {
            room_id: "!dm:matrix.org".to_owned(),
            items: vec![e15.clone(), e10, e15, utd_dup_e20],
            prepend_history: true,
            has_more_back: Some(true),
        });

        let tl = state.room_timeline("!dm:matrix.org").expect("timeline");
        let ids: Vec<&str> = tl.items.iter().map(|i| i.event_id.as_str()).collect();
        assert_eq!(ids, vec!["$e10", "$e15", "$e20", "local-txn-1"]);
        // Already-decrypted $e20 was NOT downgraded to UTD.
        assert!(matches!(tl.items[2].payload, TimelinePayload::Text { .. }));
    }

    #[test]
    fn paginate_back_error_clears_loading_back_even_after_room_switch() {
        let mut state = timeline_state_for_test(&["!r1:hs", "!r2:hs"]);
        state.reduce_command(CoreCommand::SelectRoom("!r1:hs".to_owned()));
        state.reduce_command(CoreCommand::PaginateBack {
            room_id: "!r1:hs".to_owned(),
            limit: 50,
        });
        assert!(state.room_timeline("!r1:hs").unwrap().loading_back);
        state.reduce_command(CoreCommand::SelectRoom("!r2:hs".to_owned()));
        state.reduce_backend_event(BackendEvent::Error {
            scope: "paginate_back".to_owned(),
            message: "network timeout".to_owned(),
        });
        assert!(!state.room_timeline("!r1:hs").unwrap().loading_back);
    }

    #[test]
    fn room_switching_trims_warm_inactive_and_evicts_beyond_lru_window() {
        let room_ids: Vec<String> = (0..9).map(|i| format!("!r{i}:hs")).collect();
        let refs: Vec<&str> = room_ids.iter().map(String::as_str).collect();
        let mut state = timeline_state_for_test(&refs);
        let warm = crate::state::MAX_WARM_INACTIVE_TIMELINES;
        let keep = crate::state::INACTIVE_TIMELINE_KEEP_ITEMS;
        for room_id in &room_ids {
            state.reduce_command(CoreCommand::SelectRoom(room_id.clone()));
            let items: Vec<TimelineEventItem> = (0..keep + 30)
                .map(|i| seed_event(room_id, i, DeliveryState::Sent))
                .collect();
            state.reduce_backend_event(BackendEvent::TimelineDiff {
                room_id: room_id.clone(),
                items,
                prepend_history: false,
                has_more_back: Some(false),
            });
        }
        // Active room is last visited and remains intact.
        let active = room_ids[8].clone();
        let tl_active = state.room_timeline(&active).expect("active timeline");
        assert_eq!(tl_active.items.len(), keep + 30);

        // Recently visited inactive room is trimmed to keep with has_more_back = true.
        let warm_recent = &room_ids[7];
        let tl_warm = state.room_timeline(warm_recent).expect("warm timeline");
        assert_eq!(tl_warm.items.len(), keep);
        assert!(tl_warm.has_more_back);

        // Older inactive rooms beyond the warm window are evicted.
        assert!(state.room_timeline(&room_ids[0]).is_none());
        assert!(state.evicted_timeline_rooms.contains(&room_ids[0]));
        assert_eq!(
            state
                .timelines
                .keys()
                .filter(|k| k.as_str() != active.as_str())
                .count(),
            warm
        );

        // Revisiting an evicted room requests timeline reload cleanly.
        let out = state.reduce_command(CoreCommand::SelectRoom(room_ids[0].clone()));
        assert_eq!(
            out.effects,
            vec![BackendEffect::PaginateBack {
                room_id: room_ids[0].clone(),
                limit: crate::state::EVICTED_TIMELINE_RELOAD_LIMIT,
            }]
        );
        assert_eq!(
            state.timeline_loading_room_id.as_deref(),
            Some(room_ids[0].as_str())
        );
        assert!(state
            .room_timeline(&room_ids[0])
            .is_some_and(|tl| tl.loading_back));
    }

    #[test]
    fn inactive_eviction_never_drops_pending_edits_or_optimistic_items() {
        let room_ids: Vec<String> = (0..8).map(|i| format!("!r{i}:hs")).collect();
        let refs: Vec<&str> = room_ids.iter().map(String::as_str).collect();
        let mut state = timeline_state_for_test(&refs);
        let keep = crate::state::INACTIVE_TIMELINE_KEEP_ITEMS;
        for room_id in &room_ids {
            state.reduce_command(CoreCommand::SelectRoom(room_id.clone()));
            let mut items: Vec<TimelineEventItem> = (0..keep + 10)
                .map(|i| seed_event(room_id, i, DeliveryState::Sent))
                .collect();
            if room_id == &room_ids[0] {
                items.push(TimelineEventItem {
                    event_id: "local-failed".to_owned(),
                    delivery: DeliveryState::Failed {
                        error: "offline".to_owned(),
                    },
                    ..seed_event(room_id, 0, DeliveryState::Sent)
                });
            }
            state.reduce_backend_event(BackendEvent::TimelineDiff {
                room_id: room_id.clone(),
                items,
                prepend_history: false,
                has_more_back: Some(false),
            });
        }
        assert!(state.room_timeline(&room_ids[0]).is_some());
        assert!(state
            .room_timeline(&room_ids[0])
            .expect("protected room")
            .items
            .iter()
            .any(|i| i.event_id == "local-failed"));
    }

    #[test]
    fn send_message_blocked_for_invited_room_and_unaccepted_outgoing_dm() {
        let mut state = AppState::default();
        let mut statuses = BTreeMap::new();
        statuses.insert("!dm-out:matrix.org".to_owned(), DmPeerStatus::Invited);
        state.reduce_backend_event(BackendEvent::TopologyUpdated {
            spaces: Vec::new(),
            rooms: vec![
                RoomItem {
                    id: "!inv:matrix.org".to_owned(),
                    space_id: SYNTHETIC_DM_SPACE_ID.to_owned(),
                    name: "Alice".to_owned(),
                    topic: String::new(),
                    kind: RoomKind::Text,
                    is_direct: true,
                    dm_peer_mxid: Some("@alice:matrix.org".to_owned()),
                    is_encrypted: true,
                    is_invited: true,
                    unread_count: 0,
                    active_participants: 0,
                    last_activity_ts: None,
                },
                RoomItem {
                    id: "!dm-out:matrix.org".to_owned(),
                    space_id: SYNTHETIC_DM_SPACE_ID.to_owned(),
                    name: "Bob".to_owned(),
                    topic: String::new(),
                    kind: RoomKind::Text,
                    is_direct: true,
                    dm_peer_mxid: Some("@bob:matrix.org".to_owned()),
                    is_encrypted: true,
                    is_invited: false,
                    unread_count: 0,
                    active_participants: 0,
                    last_activity_ts: None,
                },
            ],
            space_topics: BTreeMap::new(),
            space_unjoined_rooms: BTreeMap::new(),
            dm_peer_statuses: statuses,
        });

        let inv_out = state.reduce_command(CoreCommand::SendMessage {
            room_id: "!inv:matrix.org".to_owned(),
            client_txn_id: "txn-1".to_owned(),
            body: "hello".to_owned(),
            reply_to_event_id: None,
            thread_root_event_id: None,
        });
        assert!(inv_out.effects.is_empty());
        assert!(state.last_error.as_deref().unwrap().contains("Accept"));

        let dm_out = state.reduce_command(CoreCommand::SendMessage {
            room_id: "!dm-out:matrix.org".to_owned(),
            client_txn_id: "txn-2".to_owned(),
            body: "hello".to_owned(),
            reply_to_event_id: None,
            thread_root_event_id: None,
        });
        assert!(dm_out.effects.is_empty());
        assert!(state.last_error.as_deref().unwrap().contains("accept"));
    }

    #[test]
    fn dm_invited_unlocks_on_peer_message_and_refreshes_on_room_switch_without_error() {
        let mut state = AppState::empty_logged_out();
        state.reduce_backend_event(BackendEvent::SessionEstablished(SessionMeta {
            homeserver_url: "https://matrix.org".to_owned(),
            user_id: "@alice:matrix.org".to_owned(),
            device_id: "DEV".to_owned(),
            cross_signing_ready: true,
        }));
        let mut statuses = BTreeMap::new();
        statuses.insert("!dm-out:matrix.org".to_owned(), DmPeerStatus::Invited);
        state.reduce_backend_event(BackendEvent::TopologyUpdated {
            spaces: Vec::new(),
            rooms: vec![RoomItem {
                id: "!dm-out:matrix.org".to_owned(),
                space_id: SYNTHETIC_DM_SPACE_ID.to_owned(),
                name: "Bob".to_owned(),
                topic: String::new(),
                kind: RoomKind::Text,
                is_direct: true,
                dm_peer_mxid: Some("@bob:matrix.org".to_owned()),
                is_encrypted: true,
                is_invited: false,
                unread_count: 0,
                active_participants: 0,
                last_activity_ts: None,
            }],
            space_topics: BTreeMap::new(),
            space_unjoined_rooms: BTreeMap::new(),
            dm_peer_statuses: statuses,
        });

        // Switching to a DM stuck on Invited schedules a silent RefreshDmPeerStatus effect.
        let sel_out =
            state.reduce_command(CoreCommand::SelectRoom("!dm-out:matrix.org".to_owned()));
        assert!(sel_out
            .effects
            .contains(&BackendEffect::RefreshDmPeerStatus {
                room_id: "!dm-out:matrix.org".to_owned(),
            }));
        assert!(state.last_error.is_none());

        // Own message or paginated history from peer does NOT unlock Invited -> Joined.
        let own_diff = state.reduce_backend_event(BackendEvent::TimelineDiff {
            room_id: "!dm-out:matrix.org".to_owned(),
            items: vec![sample_msg(
                "$self-1",
                "!dm-out:matrix.org",
                "@alice:matrix.org",
                "hey",
            )],
            prepend_history: false,
            has_more_back: None,
        });
        assert!(own_diff.effects.is_empty());
        assert_eq!(
            state.dm_peer_status("!dm-out:matrix.org"),
            Some(DmPeerStatus::Invited)
        );

        let hist_diff = state.reduce_backend_event(BackendEvent::TimelineDiff {
            room_id: "!dm-out:matrix.org".to_owned(),
            items: vec![sample_msg(
                "$peer-old",
                "!dm-out:matrix.org",
                "@bob:matrix.org",
                "old",
            )],
            prepend_history: true,
            has_more_back: Some(false),
        });
        assert!(hist_diff.effects.is_empty());
        assert_eq!(
            state.dm_peer_status("!dm-out:matrix.org"),
            Some(DmPeerStatus::Invited)
        );

        // Live message from peer immediately flips Invited -> Joined and unlocks SendMessage.
        let live_diff = state.reduce_backend_event(BackendEvent::TimelineDiff {
            room_id: "!dm-out:matrix.org".to_owned(),
            items: vec![sample_msg(
                "$peer-live",
                "!dm-out:matrix.org",
                "@bob:matrix.org",
                "accepted!",
            )],
            prepend_history: false,
            has_more_back: None,
        });
        assert!(live_diff.state_changed);
        assert!(live_diff
            .effects
            .contains(&BackendEffect::RefreshDmPeerStatus {
                room_id: "!dm-out:matrix.org".to_owned(),
            }));
        assert_eq!(
            state.dm_peer_status("!dm-out:matrix.org"),
            Some(DmPeerStatus::Joined)
        );

        let send_out = state.reduce_command(CoreCommand::SendMessage {
            room_id: "!dm-out:matrix.org".to_owned(),
            client_txn_id: "txn-unlocked".to_owned(),
            body: "welcome!".to_owned(),
            reply_to_event_id: None,
            thread_root_event_id: None,
        });
        assert!(send_out
            .effects
            .iter()
            .any(|e| matches!(e, BackendEffect::SendMessage { .. })));

        // RoomMembersUpdated also unlocks Invited -> Joined when peer is listed as Joined.
        let mut reset_statuses = BTreeMap::new();
        reset_statuses.insert("!dm-out:matrix.org".to_owned(), DmPeerStatus::Invited);
        state.reduce_backend_event(BackendEvent::TopologyUpdated {
            spaces: Vec::new(),
            rooms: vec![RoomItem {
                id: "!dm-out:matrix.org".to_owned(),
                space_id: SYNTHETIC_DM_SPACE_ID.to_owned(),
                name: "Bob".to_owned(),
                topic: String::new(),
                kind: RoomKind::Text,
                is_direct: true,
                dm_peer_mxid: Some("@bob:matrix.org".to_owned()),
                is_encrypted: true,
                is_invited: false,
                unread_count: 0,
                active_participants: 0,
                last_activity_ts: None,
            }],
            space_topics: BTreeMap::new(),
            space_unjoined_rooms: BTreeMap::new(),
            dm_peer_statuses: reset_statuses,
        });
        assert_eq!(
            state.dm_peer_status("!dm-out:matrix.org"),
            Some(DmPeerStatus::Invited)
        );
        state.reduce_backend_event(BackendEvent::RoomMembersUpdated {
            room_id: "!dm-out:matrix.org".to_owned(),
            snapshot: crate::domain::RoomMembersSnapshot {
                members: vec![crate::domain::RoomMemberItem {
                    user_id: "@bob:matrix.org".to_owned(),
                    display_name: "Bob".to_owned(),
                    avatar_url: None,
                    membership: crate::domain::RoomMemberMembership::Joined,
                    power_level: 100,
                    role: crate::domain::classify_member_role(100),
                }],
                local_power_level: 100,
                invite_level: 0,
                kick_level: 50,
                ban_level: 50,
                ..crate::domain::RoomMembersSnapshot::default()
            },
        });
        assert_eq!(
            state.dm_peer_status("!dm-out:matrix.org"),
            Some(DmPeerStatus::Joined)
        );
    }

    #[test]
    fn known_space_invite_candidates_dedupes_merges_ranks_filters_and_excludes() {
        use super::{SpaceInviteCandidate, SpaceInviteCandidateSource};
        use crate::domain::{
            classify_member_role, RoomMemberItem, RoomMemberMembership, RoomMembersSnapshot,
            RoomTimelineState,
        };

        let mut state = AppState::empty_logged_out();
        state.auth = AuthState::LoggedIn(crate::domain::SessionMeta {
            homeserver_url: "https://matrix.org".to_owned(),
            user_id: "@me:matrix.org".to_owned(),
            device_id: "DEV".to_owned(),
            cross_signing_ready: true,
        });
        state.ignored_users = vec!["@ignored:matrix.org".to_owned()];

        let make_room =
            |id: &str, name: &str, is_direct: bool, is_invited: bool, peer: Option<&str>| {
                RoomItem {
                    id: id.to_owned(),
                    space_id: if is_direct {
                        SYNTHETIC_DM_SPACE_ID.to_owned()
                    } else {
                        "!other:matrix.org".to_owned()
                    },
                    name: name.to_owned(),
                    topic: String::new(),
                    kind: RoomKind::Text,
                    is_direct,
                    dm_peer_mxid: peer.map(str::to_owned),
                    is_encrypted: true,
                    is_invited,
                    unread_count: 0,
                    active_participants: 0,
                    last_activity_ts: None,
                }
            };

        state.rooms = Arc::new(vec![
            make_room(
                "!dm-zoe:matrix.org",
                "Zoe DM",
                true,
                false,
                Some("@zoe:matrix.org"),
            ),
            make_room(
                "!dm-alice:matrix.org",
                "alice",
                true,
                false,
                Some("@alice:matrix.org"),
            ),
            make_room(
                "!dm-invited:matrix.org",
                "Invited Only",
                true,
                true,
                Some("@pending-dm:matrix.org"),
            ),
            make_room(
                "!dm-ignored:matrix.org",
                "Ignored Friend",
                true,
                false,
                Some("@Ignored:matrix.org"),
            ),
            make_room("!shared-a:matrix.org", "general", false, false, None),
            make_room("!shared-b:matrix.org", "fallback", false, false, None),
        ]);

        let mut members_map = BTreeMap::new();
        members_map.insert(
            "!space:matrix.org".to_owned(),
            Arc::new(RoomMembersSnapshot {
                members: vec![
                    RoomMemberItem {
                        user_id: "@already-joined:matrix.org".to_owned(),
                        display_name: "Joined".to_owned(),
                        avatar_url: None,
                        membership: RoomMemberMembership::Joined,
                        power_level: 0,
                        role: classify_member_role(0),
                    },
                    RoomMemberItem {
                        user_id: "@Already-Invited:matrix.org".to_owned(),
                        display_name: "Already Invited".to_owned(),
                        avatar_url: None,
                        membership: RoomMemberMembership::Invited,
                        power_level: 0,
                        role: classify_member_role(0),
                    },
                ],
                local_power_level: 100,
                invite_level: 0,
                kick_level: 50,
                ban_level: 50,
                ..RoomMembersSnapshot::default()
            }),
        );
        members_map.insert(
            "!shared-a:matrix.org".to_owned(),
            Arc::new(RoomMembersSnapshot {
                members: vec![
                    // Case-variant duplicate of DM peer Zoe with richer metadata from room_members.
                    RoomMemberItem {
                        user_id: "@Zoe:matrix.org".to_owned(),
                        display_name: "Zoe Zimmer".to_owned(),
                        avatar_url: Some("mxc://matrix.org/zoe".to_owned()),
                        membership: RoomMemberMembership::Joined,
                        power_level: 0,
                        role: classify_member_role(0),
                    },
                    // room_members entry carrying only localpart should NOT clobber richer DM name.
                    RoomMemberItem {
                        user_id: "@alice:matrix.org".to_owned(),
                        display_name: "alice".to_owned(),
                        avatar_url: Some("mxc://matrix.org/alice".to_owned()),
                        membership: RoomMemberMembership::Joined,
                        power_level: 0,
                        role: classify_member_role(0),
                    },
                    RoomMemberItem {
                        user_id: "@bob:matrix.org".to_owned(),
                        display_name: "Bob Shared".to_owned(),
                        avatar_url: Some("mxc://matrix.org/bob".to_owned()),
                        membership: RoomMemberMembership::Joined,
                        power_level: 0,
                        role: classify_member_role(0),
                    },
                    // Excluded members
                    RoomMemberItem {
                        user_id: "@me:matrix.org".to_owned(),
                        display_name: "Me".to_owned(),
                        avatar_url: None,
                        membership: RoomMemberMembership::Joined,
                        power_level: 100,
                        role: classify_member_role(100),
                    },
                    RoomMemberItem {
                        user_id: "@already-joined:matrix.org".to_owned(),
                        display_name: "Joined".to_owned(),
                        avatar_url: None,
                        membership: RoomMemberMembership::Joined,
                        power_level: 0,
                        role: classify_member_role(0),
                    },
                    RoomMemberItem {
                        user_id: "@already-invited:matrix.org".to_owned(),
                        display_name: "Already Invited".to_owned(),
                        avatar_url: None,
                        membership: RoomMemberMembership::Invited,
                        power_level: 0,
                        role: classify_member_role(0),
                    },
                ],
                local_power_level: 0,
                invite_level: 0,
                kick_level: 50,
                ban_level: 50,
                ..RoomMembersSnapshot::default()
            }),
        );
        state.room_members = Arc::new(members_map);

        let make_msg =
            |event_id: &str, room_id: &str, sender: &str, dn: Option<&str>| TimelineEventItem {
                event_id: event_id.to_owned(),
                room_id: room_id.to_owned(),
                sender: sender.to_owned(),
                sender_display_name: dn.map(str::to_owned),
                timestamp_ms: 10,
                formatted_time: "12:00".to_owned(),
                payload: TimelinePayload::Text {
                    body: "hi".to_owned(),
                    inline_emotes: BTreeMap::new(),
                },
                in_reply_to: None,
                thread_root_id: None,
                thread_summary: None,
                reactions: Vec::new(),
                is_encrypted: false,
                delivery: DeliveryState::Sent,
                is_edited: false,
                latest_edit_ts_ms: None,
            };
        let mut timelines = BTreeMap::new();
        // Room !shared-a has room_members fetched, so departed timeline sender must NOT appear.
        timelines.insert(
            "!shared-a:matrix.org".to_owned(),
            Arc::new(RoomTimelineState {
                items: vec![
                    make_msg(
                        "$e0",
                        "!shared-a:matrix.org",
                        "@departed:matrix.org",
                        Some("Departed"),
                    ),
                    make_msg(
                        "$e1",
                        "!shared-a:matrix.org",
                        "@zoe:matrix.org",
                        Some("Zoe Old"),
                    ),
                ],
                has_more_back: false,
                loading_back: false,
                pending_edits: BTreeMap::new(),
            }),
        );
        // Room !shared-b does NOT have room_members fetched, so timeline senders act as fallback.
        timelines.insert(
            "!shared-b:matrix.org".to_owned(),
            Arc::new(RoomTimelineState {
                items: vec![
                    make_msg(
                        "$e2",
                        "!shared-b:matrix.org",
                        "@carol:matrix.org",
                        Some("Carol Fallback"),
                    ),
                    make_msg("$e3", "!shared-b:matrix.org", "@dan:matrix.org", None),
                ],
                has_more_back: false,
                loading_back: false,
                pending_edits: BTreeMap::new(),
            }),
        );
        state.timelines = Arc::new(timelines);

        // Full list: DM friends first (Alice, Zoe), then SharedRoom (Bob, Carol, dan).
        let all = state.known_space_invite_candidates("!space:matrix.org", "");
        assert_eq!(
            all,
            vec![
                SpaceInviteCandidate {
                    user_id: "@alice:matrix.org".to_owned(),
                    display_name: "alice".to_owned(),
                    avatar_url: Some("mxc://matrix.org/alice".to_owned()),
                    source: SpaceInviteCandidateSource::DmFriend,
                },
                SpaceInviteCandidate {
                    user_id: "@zoe:matrix.org".to_owned(),
                    display_name: "Zoe Zimmer".to_owned(),
                    avatar_url: Some("mxc://matrix.org/zoe".to_owned()),
                    source: SpaceInviteCandidateSource::DmFriend,
                },
                SpaceInviteCandidate {
                    user_id: "@bob:matrix.org".to_owned(),
                    display_name: "Bob Shared".to_owned(),
                    avatar_url: Some("mxc://matrix.org/bob".to_owned()),
                    source: SpaceInviteCandidateSource::SharedRoom,
                },
                SpaceInviteCandidate {
                    user_id: "@carol:matrix.org".to_owned(),
                    display_name: "Carol Fallback".to_owned(),
                    avatar_url: None,
                    source: SpaceInviteCandidateSource::SharedRoom,
                },
                SpaceInviteCandidate {
                    user_id: "@dan:matrix.org".to_owned(),
                    display_name: "dan".to_owned(),
                    avatar_url: None,
                    source: SpaceInviteCandidateSource::SharedRoom,
                },
            ]
        );

        // Case-insensitive display name filter
        let by_name = state.known_space_invite_candidates("!space:matrix.org", "ZIMMER");
        assert_eq!(by_name.len(), 1);
        assert_eq!(by_name[0].user_id, "@zoe:matrix.org");

        // Case-insensitive MXID filter
        let by_mxid = state.known_space_invite_candidates("!space:matrix.org", "@CAROL:MATRIX");
        assert_eq!(by_mxid.len(), 1);
        assert_eq!(by_mxid[0].user_id, "@carol:matrix.org");

        // Timeline sender display name beats raw localpart when DM had only localpart.
        let mut state_dm_vs_tl = state.clone();
        Arc::make_mut(&mut state_dm_vs_tl.rooms).push(make_room(
            "!dm-eva:matrix.org",
            "eva",
            true,
            false,
            Some("@eva:matrix.org"),
        ));
        Arc::make_mut(&mut state_dm_vs_tl.timelines).insert(
            "!shared-c:matrix.org".to_owned(),
            Arc::new(RoomTimelineState {
                items: vec![make_msg(
                    "$e4",
                    "!shared-c:matrix.org",
                    "@eva:matrix.org",
                    Some("Eva Timeline"),
                )],
                has_more_back: false,
                loading_back: false,
                pending_edits: BTreeMap::new(),
            }),
        );
        let eva = state_dm_vs_tl.known_space_invite_candidates("!space:matrix.org", "eva");
        assert_eq!(eva.len(), 1);
        assert_eq!(eva[0].display_name, "Eva Timeline");
        assert_eq!(eva[0].source, SpaceInviteCandidateSource::DmFriend);

        // DM room.name beats room_members localpart when room_members had no real display name.
        let mut state_dm_vs_rm = state;
        Arc::make_mut(&mut state_dm_vs_rm.rooms).push(make_room(
            "!dm-finn:matrix.org",
            "Finn Real",
            true,
            false,
            Some("@finn:matrix.org"),
        ));
        Arc::make_mut(&mut state_dm_vs_rm.room_members).insert(
            "!shared-d:matrix.org".to_owned(),
            Arc::new(RoomMembersSnapshot {
                members: vec![RoomMemberItem {
                    user_id: "@finn:matrix.org".to_owned(),
                    display_name: "finn".to_owned(),
                    avatar_url: Some("mxc://matrix.org/finn".to_owned()),
                    membership: RoomMemberMembership::Joined,
                    power_level: 0,
                    role: classify_member_role(0),
                }],
                local_power_level: 0,
                invite_level: 0,
                kick_level: 50,
                ban_level: 50,
                ..RoomMembersSnapshot::default()
            }),
        );
        let finn = state_dm_vs_rm.known_space_invite_candidates("!space:matrix.org", "finn");
        assert_eq!(finn.len(), 1);
        assert_eq!(finn[0].display_name, "Finn Real");
        assert_eq!(finn[0].avatar_url.as_deref(), Some("mxc://matrix.org/finn"));
        assert_eq!(finn[0].source, SpaceInviteCandidateSource::DmFriend);
    }

    #[test]
    fn topology_updated_preserves_space_members_and_fetches_hierarchy_on_pending_space_join() {
        use crate::domain::{RoomMemberItem, RoomMemberMembership, RoomMembersSnapshot};
        let mut state = AppState::empty_logged_out();
        state.auth = AuthState::LoggedIn(crate::domain::SessionMeta {
            homeserver_url: "https://matrix.org".to_owned(),
            user_id: "@alice:matrix.org".to_owned(),
            device_id: "DEV".to_owned(),
            cross_signing_ready: true,
        });

        // 1. Accept Space invite -> RoomEntered arrives before TopologyUpdated, staging pending_select_space_id.
        let entered = state.reduce_backend_event(BackendEvent::RoomEntered {
            room_id: "!ops:matrix.org".to_owned(),
        });
        assert!(entered.state_changed);

        // 2. Cache Space members for !ops:matrix.org.
        state.reduce_backend_event(BackendEvent::RoomMembersUpdated {
            room_id: "!ops:matrix.org".to_owned(),
            snapshot: RoomMembersSnapshot {
                members: vec![RoomMemberItem {
                    user_id: "@alice:matrix.org".to_owned(),
                    display_name: "Alice".to_owned(),
                    avatar_url: None,
                    membership: RoomMemberMembership::Joined,
                    power_level: 100,
                    role: crate::domain::classify_member_role(100),
                }],
                local_power_level: 100,
                invite_level: 0,
                kick_level: 50,
                ban_level: 50,
                ..RoomMembersSnapshot::default()
            },
        });
        assert!(state.room_members_for("!ops:matrix.org").is_some());

        // 3. TopologyUpdated arrives with !ops:matrix.org in `spaces` (NOT `rooms`).
        //    Space members MUST be retained, and promoting pending_select_space_id MUST emit FetchSpaceHierarchy!
        let topo = state.reduce_backend_event(BackendEvent::TopologyUpdated {
            spaces: vec![SpaceItem {
                id: "!ops:matrix.org".to_owned(),
                code: "OP".to_owned(),
                name: "Ops".to_owned(),
                child_room_ids: Vec::new(),
                is_synthetic_dm_bucket: false,
            }],
            rooms: Vec::new(),
            space_topics: BTreeMap::new(),
            space_unjoined_rooms: BTreeMap::new(),
            dm_peer_statuses: BTreeMap::new(),
        });
        assert_eq!(state.active_space_id, "!ops:matrix.org");
        assert!(
            state.room_members_for("!ops:matrix.org").is_some(),
            "TopologyUpdated must NOT prune cached room_members for joined Spaces"
        );
        assert!(
            topo.effects.contains(&BackendEffect::FetchSpaceHierarchy {
                space_id: "!ops:matrix.org".to_owned(),
            }),
            "Promoting newly joined Space must immediately fetch Space hierarchy"
        );
    }

    #[test]
    fn space_invite_power_level_and_moderation_reducers_validate_and_track_cascade_reports() {
        use crate::domain::{RoomMemberItem, RoomMemberMembership, RoomMembersSnapshot};
        let mut state = AppState::empty_logged_out();
        state.auth = AuthState::LoggedIn(crate::domain::SessionMeta {
            homeserver_url: "https://matrix.org".to_owned(),
            user_id: "@admin:matrix.org".to_owned(),
            device_id: "DEV".to_owned(),
            cross_signing_ready: true,
        });

        // Self-invite rejected across CreateSpace, InviteUserToRoom, InviteUserToSpace
        let self_create = state.reduce_command(CoreCommand::CreateSpace {
            name: "Ops".to_owned(),
            topic: None,
            invite_user_ids: vec!["@ADMIN:matrix.org".to_owned()],
        });
        assert!(self_create.effects.is_empty());

        let self_room_inv = state.reduce_command(CoreCommand::InviteUserToRoom {
            room_id: "!r:matrix.org".to_owned(),
            user_id: "@admin:matrix.org".to_owned(),
        });
        assert!(self_room_inv.effects.is_empty());

        let self_space_inv = state.reduce_command(CoreCommand::InviteUserToSpace {
            space_id: "!sp:matrix.org".to_owned(),
            user_id: "@admin:matrix.org".to_owned(),
            child_room_ids: vec!["!c1:matrix.org".to_owned()],
        });
        assert!(self_space_inv.effects.is_empty());

        // Valid InviteUserToSpace deduplicates children and strips space_id itself
        let ok_inv = state.reduce_command(CoreCommand::InviteUserToSpace {
            space_id: "!sp:matrix.org".to_owned(),
            user_id: " @bob:matrix.org ".to_owned(),
            child_room_ids: vec![
                "!sp:matrix.org".to_owned(),
                "!c1:matrix.org".to_owned(),
                "!c1:matrix.org".to_owned(),
                " !c2:matrix.org ".to_owned(),
            ],
        });
        assert_eq!(
            ok_inv.effects,
            vec![BackendEffect::InviteUserToSpace {
                space_id: "!sp:matrix.org".to_owned(),
                user_id: "@bob:matrix.org".to_owned(),
                child_room_ids: vec!["!c1:matrix.org".to_owned(), "!c2:matrix.org".to_owned()],
            }]
        );

        // SetUserPowerLevel respects Room v12 creator immunity from cached snapshot
        state.reduce_backend_event(BackendEvent::RoomMembersUpdated {
            room_id: "!sp:matrix.org".to_owned(),
            snapshot: RoomMembersSnapshot {
                members: vec![
                    RoomMemberItem {
                        user_id: "@creator:matrix.org".to_owned(),
                        display_name: "Creator".to_owned(),
                        avatar_url: None,
                        membership: RoomMemberMembership::Joined,
                        power_level: crate::domain::PRIVILEGED_CREATOR_POWER_LEVEL,
                        role: crate::domain::classify_member_role(
                            crate::domain::PRIVILEGED_CREATOR_POWER_LEVEL,
                        ),
                    },
                    RoomMemberItem {
                        user_id: "@bob:matrix.org".to_owned(),
                        display_name: "Bob".to_owned(),
                        avatar_url: None,
                        membership: RoomMemberMembership::Joined,
                        power_level: 0,
                        role: crate::domain::classify_member_role(0),
                    },
                ],
                local_power_level: 100,
                power_levels_event_level: 100,
                ..RoomMembersSnapshot::default()
            },
        });
        let creator_pl = state.reduce_command(CoreCommand::SetUserPowerLevel {
            room_id: "!sp:matrix.org".to_owned(),
            user_id: "@creator:matrix.org".to_owned(),
            power_level: 50,
            cascade_child_room_ids: Vec::new(),
        });
        assert!(creator_pl.effects.is_empty());

        let promote_bob = state.reduce_command(CoreCommand::SetUserPowerLevel {
            room_id: "!sp:matrix.org".to_owned(),
            user_id: "@bob:matrix.org".to_owned(),
            power_level: 50,
            cascade_child_room_ids: vec!["!c1:matrix.org".to_owned()],
        });
        assert_eq!(
            promote_bob.effects,
            vec![BackendEffect::SetUserPowerLevel {
                room_id: "!sp:matrix.org".to_owned(),
                user_id: "@bob:matrix.org".to_owned(),
                power_level: 50,
                cascade_child_room_ids: vec!["!c1:matrix.org".to_owned()],
            }]
        );

        // SpaceCascadeCompleted records report and clears busy
        let report = crate::domain::SpaceCascadeReport {
            scope: "set_user_power_level".to_owned(),
            space_id: "!sp:matrix.org".to_owned(),
            target_user_id: "@bob:matrix.org".to_owned(),
            summary: "Set power level to 50 in Space (0 updated, 0 skipped, 1 failed).".to_owned(),
            succeeded_rooms: Vec::new(),
            skipped_rooms: Vec::new(),
            failed_rooms: vec![crate::domain::SpaceCascadeFailure {
                room_id: "!c1:matrix.org".to_owned(),
                room_name: "general".to_owned(),
                error: "M_FORBIDDEN".to_owned(),
            }],
        };
        state.reduce_backend_event(BackendEvent::SpaceCascadeCompleted(report.clone()));
        assert_eq!(state.last_space_cascade_report.as_ref(), Some(&report));
        state.reduce_command(CoreCommand::DismissSpaceCascadeReport);
        assert!(state.last_space_cascade_report.is_none());

        // RoomSettings error sets room_settings_last_error and clears loading_room_settings_id
        state.loading_room_settings_id = Some("!c1:matrix.org".to_owned());
        state.reduce_backend_event(BackendEvent::Error {
            scope: "update_room_profile".to_owned(),
            message: "M_FORBIDDEN".to_owned(),
        });
        assert!(state.loading_room_settings_id.is_none());
        assert!(state.room_settings_last_error.is_some());
    }

    #[test]
    fn v050_power_levels_policy_mute_composer_gating_bulk_redact_and_revoke_invite() {
        use crate::domain::{
            classify_member_role, BulkRedactReport, RoomMemberItem, RoomMemberMembership,
            RoomMembersSnapshot, RoomPowerLevelsPolicy, RoomSettingsPermissions,
            RoomSettingsSnapshot, CALL_MEMBER_MSC3401_EVENT_TYPE, CALL_MEMBER_STABLE_EVENT_TYPE,
        };

        let mut state = AppState::empty_logged_out();
        state.reduce_backend_event(BackendEvent::SessionEstablished(SessionMeta {
            homeserver_url: "https://matrix.org".to_owned(),
            user_id: "@alice:matrix.org".to_owned(),
            device_id: "DEV1".to_owned(),
            cross_signing_ready: true,
        }));
        state.active_room_id = "!mod:matrix.org".to_owned();

        // 1. Muted / read-only room composer gating via RoomMembersUpdated
        state.reduce_backend_event(BackendEvent::RoomMembersUpdated {
            room_id: "!mod:matrix.org".to_owned(),
            snapshot: RoomMembersSnapshot {
                local_power_level: -1,
                events_default: 0,
                redact_level: 50,
                ..RoomMembersSnapshot::default()
            },
        });
        assert!(!state.can_send_messages_in_room("!mod:matrix.org"));
        let blocked_send = state.reduce_command(CoreCommand::SendMessage {
            room_id: "!mod:matrix.org".to_owned(),
            client_txn_id: "txn-muted".to_owned(),
            body: "hello?".to_owned(),
            reply_to_event_id: None,
            thread_root_event_id: None,
        });
        assert!(blocked_send.effects.is_empty());
        assert!(state
            .last_error
            .as_deref()
            .is_some_and(|e| e.contains("permission to send messages")));

        // Low-PL user cannot bulk redact another user's messages
        let denied_bulk = state.reduce_command(CoreCommand::RedactUserRecentMessages {
            room_id: "!mod:matrix.org".to_owned(),
            user_id: "@spammer:matrix.org".to_owned(),
            limit: Some(20),
            reason: None,
        });
        assert!(denied_bulk.effects.is_empty());

        // 2. Promote Alice to PL 100 admin with an invited user and timeline messages from @spammer
        let invited = RoomMemberItem {
            user_id: "@invited:matrix.org".to_owned(),
            display_name: "Invited".to_owned(),
            avatar_url: None,
            membership: RoomMemberMembership::Invited,
            power_level: 0,
            role: classify_member_role(0),
        };
        state.reduce_backend_event(BackendEvent::RoomMembersUpdated {
            room_id: "!mod:matrix.org".to_owned(),
            snapshot: RoomMembersSnapshot {
                members: vec![invited.clone()],
                local_power_level: 100,
                kick_level: 50,
                ban_level: 50,
                redact_level: 50,
                events_default: 0,
                users_default: 0,
                power_levels_event_level: 100,
                ..RoomMembersSnapshot::default()
            },
        });
        assert!(state.can_send_messages_in_room("!mod:matrix.org"));
        assert!(state
            .room_members_for("!mod:matrix.org")
            .unwrap()
            .can_revoke_invite(Some("@alice:matrix.org"), &invited));

        // Revoke pending invite dispatches KickUser and subsequent RoomMembersUpdated clears invited entry
        let revoke_out = state.reduce_command(CoreCommand::KickUser {
            room_id: "!mod:matrix.org".to_owned(),
            user_id: "@invited:matrix.org".to_owned(),
            reason: Some("revoked".to_owned()),
        });
        assert_eq!(
            revoke_out.effects,
            vec![BackendEffect::KickUser {
                room_id: "!mod:matrix.org".to_owned(),
                user_id: "@invited:matrix.org".to_owned(),
                reason: Some("revoked".to_owned()),
            }]
        );

        // 3. Granular UpdateRoomPowerLevelsPolicy client-side authorization & dispatch
        let mut initial_policy = RoomPowerLevelsPolicy::default();
        initial_policy
            .events
            .insert("m.room.power_levels".to_owned(), 100);
        initial_policy
            .events
            .insert(CALL_MEMBER_MSC3401_EVENT_TYPE.to_owned(), 0);
        initial_policy
            .events
            .insert(CALL_MEMBER_STABLE_EVENT_TYPE.to_owned(), 0);
        state.reduce_backend_event(BackendEvent::RoomSettingsUpdated {
            room_id: "!mod:matrix.org".to_owned(),
            snapshot: RoomSettingsSnapshot {
                room_id: "!mod:matrix.org".to_owned(),
                name: "Mod Room".to_owned(),
                topic: String::new(),
                avatar_url: None,
                join_rule: crate::domain::RoomJoinRuleMode::Invite,
                canonical_alias: None,
                alt_aliases: Vec::new(),
                is_encrypted: false,
                history_visibility: RoomHistoryVisibility::Shared,
                guest_access: false,
                server_acl: None,
                room_version: Some("11".to_owned()),
                supports_knock: true,
                supports_knock_restricted: true,
                permissions: RoomSettingsPermissions {
                    can_edit_power_levels: true,
                    ..Default::default()
                },
                local_power_level: 100,
                power_levels: initial_policy.clone(),
            },
        });
        let mut too_high = initial_policy.to_update(false);
        too_high.ban = 150;
        let rej = state.reduce_command(CoreCommand::UpdateRoomPowerLevelsPolicy {
            room_id: "!mod:matrix.org".to_owned(),
            policy: too_high,
        });
        assert!(rej.effects.is_empty());
        assert!(state.room_settings_last_error.is_some());

        let mut valid_update = initial_policy.to_update(false);
        valid_update.events_default = 50;
        valid_update.call_member_level = Some(50);
        let ok_pl = state.reduce_command(CoreCommand::UpdateRoomPowerLevelsPolicy {
            room_id: "!mod:matrix.org".to_owned(),
            policy: valid_update.clone(),
        });
        assert_eq!(
            ok_pl.effects,
            vec![BackendEffect::UpdateRoomPowerLevelsPolicy {
                room_id: "!mod:matrix.org".to_owned(),
                policy: valid_update,
            }]
        );

        // 4. Bulk redact selects only non-redacted target events & updates timeline on BulkRedactCompleted
        state.reduce_backend_event(BackendEvent::TimelineDiff {
            room_id: "!mod:matrix.org".to_owned(),
            items: vec![
                sample_msg("$s1", "!mod:matrix.org", "@spammer:matrix.org", "spam 1"),
                sample_msg("$a1", "!mod:matrix.org", "@alice:matrix.org", "ok"),
                sample_msg("$s2", "!mod:matrix.org", "@spammer:matrix.org", "spam 2"),
            ],
            prepend_history: false,
            has_more_back: None,
        });
        let bulk_out = state.reduce_command(CoreCommand::RedactUserRecentMessages {
            room_id: "!mod:matrix.org".to_owned(),
            user_id: "@spammer:matrix.org".to_owned(),
            limit: Some(20),
            reason: Some("spam".to_owned()),
        });
        assert_eq!(
            bulk_out.effects,
            vec![BackendEffect::RedactUserRecentMessages {
                room_id: "!mod:matrix.org".to_owned(),
                user_id: "@spammer:matrix.org".to_owned(),
                event_ids: vec!["$s2".to_owned(), "$s1".to_owned()],
                reason: Some("spam".to_owned()),
            }]
        );

        let report = BulkRedactReport::from_outcomes(
            "!mod:matrix.org".to_owned(),
            "@spammer:matrix.org".to_owned(),
            2,
            1,
            &["M_FORBIDDEN".to_owned()],
        );
        state.reduce_backend_event(BackendEvent::BulkRedactCompleted {
            report: report.clone(),
            redacted_event_ids: vec!["$s2".to_owned()],
        });
        assert_eq!(state.last_bulk_redact_report.as_ref(), Some(&report));
        let tl = &state.timelines["!mod:matrix.org"].items;
        assert!(matches!(tl[2].payload, TimelinePayload::Redacted));
        assert!(!matches!(tl[0].payload, TimelinePayload::Redacted));
        state.reduce_command(CoreCommand::DismissBulkRedactReport);
        assert!(state.last_bulk_redact_report.is_none());
    }

    #[test]
    fn avatar_bytes_commands_and_post_upload_state_propagation() {
        use crate::domain::{
            RoomJoinRuleMode, RoomMemberMembership, RoomMembersSnapshot, RoomPowerLevelsPolicy,
            RoomSettingsSnapshot,
        };
        let mut state = AppState::empty_logged_out();
        let gif_bytes = b"GIF89a\x01\x00\x01\x00\x00\x00\x00;".to_vec();

        // 1. UpdateOwnAvatarBytes accepts animated GIF bytes and emits effect
        let own_out = state.reduce_command(CoreCommand::UpdateOwnAvatarBytes {
            data: gif_bytes.clone(),
            mime_type: "image/gif".to_owned(),
        });
        assert_eq!(
            own_out.effects,
            vec![BackendEffect::UpdateOwnAvatarBytes {
                data: gif_bytes.clone(),
                mime_type: "image/gif".to_owned(),
            }]
        );
        assert!(state.account_avatar_last_error.is_none());

        // 2. UpdateOwnAvatarBytes rejects invalid bytes and records account_avatar_last_error
        let bad_own = state.reduce_command(CoreCommand::UpdateOwnAvatarBytes {
            data: b"not-an-image".to_vec(),
            mime_type: "image/png".to_owned(),
        });
        assert!(bad_own.effects.is_empty());
        assert!(state.account_avatar_last_error.is_some());

        // 3. AccountProfileUpdated clears error and propagates new avatar_url into room_members
        //    and active_call_members so sidebar/banner call presence never shows stale avatars.
        Arc::make_mut(&mut state.room_members).insert(
            "!r1:matrix.org".to_owned(),
            Arc::new(RoomMembersSnapshot {
                local_power_level: 100,
                members: vec![crate::domain::RoomMemberItem {
                    user_id: "@alice:matrix.org".to_owned(),
                    display_name: "Alice Old".to_owned(),
                    avatar_url: Some("mxc://matrix.org/old_avatar".to_owned()),
                    power_level: 100,
                    role: crate::domain::RoomMemberRole::Admin,
                    membership: RoomMemberMembership::Joined,
                }],
                ..RoomMembersSnapshot::default()
            }),
        );
        state.active_call_members.insert(
            "!r1:matrix.org".to_owned(),
            vec![super::ActiveCallMember {
                user_id: "@alice:matrix.org".to_owned(),
                device_id: "DEV1".to_owned(),
                created_ts_ms: 1_760_000_000_000,
                expires_ms: 60_000,
                display_name: Some("Alice Old".to_owned()),
                avatar_url: Some("mxc://matrix.org/old_avatar".to_owned()),
            }],
        );
        state.reduce_backend_event(BackendEvent::AccountProfileUpdated {
            profile: AccountProfileSnapshot {
                user_id: "@alice:matrix.org".to_owned(),
                display_name: "Alice New".to_owned(),
                avatar_url: Some("mxc://matrix.org/new_gif_avatar".to_owned()),
            },
        });
        assert!(state.account_avatar_last_error.is_none());
        assert_eq!(
            state.room_members_for("!r1:matrix.org").unwrap().members[0]
                .avatar_url
                .as_deref(),
            Some("mxc://matrix.org/new_gif_avatar")
        );
        assert_eq!(
            state.room_members_for("!r1:matrix.org").unwrap().members[0].display_name,
            "Alice New"
        );
        assert_eq!(
            state.active_call_members["!r1:matrix.org"][0]
                .avatar_url
                .as_deref(),
            Some("mxc://matrix.org/new_gif_avatar")
        );
        assert_eq!(
            state.active_call_members["!r1:matrix.org"][0]
                .display_name
                .as_deref(),
            Some("Alice New")
        );

        // 4. UpdateRoomAvatarBytes + RoomSettingsUpdated updates room_avatars map
        let room_out = state.reduce_command(CoreCommand::UpdateRoomAvatarBytes {
            room_id: "!r1:matrix.org".to_owned(),
            data: gif_bytes.clone(),
            mime_type: "image/gif".to_owned(),
        });
        assert_eq!(
            room_out.effects,
            vec![BackendEffect::UpdateRoomAvatarBytes {
                room_id: "!r1:matrix.org".to_owned(),
                data: gif_bytes.clone(),
                mime_type: "image/gif".to_owned(),
            }]
        );
        state.reduce_backend_event(BackendEvent::RoomSettingsUpdated {
            room_id: "!r1:matrix.org".to_owned(),
            snapshot: RoomSettingsSnapshot {
                room_id: "!r1:matrix.org".to_owned(),
                name: "General".to_owned(),
                topic: String::new(),
                avatar_url: Some("mxc://matrix.org/room_av2".to_owned()),
                join_rule: RoomJoinRuleMode::Invite,
                canonical_alias: None,
                alt_aliases: Vec::new(),
                is_encrypted: true,
                history_visibility: RoomHistoryVisibility::Shared,
                guest_access: false,
                server_acl: None,
                room_version: Some("11".to_owned()),
                supports_knock: true,
                supports_knock_restricted: true,
                local_power_level: 100,
                power_levels: RoomPowerLevelsPolicy::default(),
                permissions: crate::domain::RoomSettingsPermissions::default(),
            },
        });
        assert_eq!(
            state.room_avatar_url("!r1:matrix.org"),
            Some("mxc://matrix.org/room_av2")
        );

        // 5. UpdateSpaceAvatar accepts GIF bytes and SpaceSettingsLoaded updates space_avatars
        let sp_out = state.reduce_command(CoreCommand::UpdateSpaceAvatar {
            space_id: "!sp1:matrix.org".to_owned(),
            data: gif_bytes.clone(),
            mime_type: "image/gif".to_owned(),
        });
        assert_eq!(
            sp_out.effects,
            vec![BackendEffect::UpdateSpaceAvatar {
                space_id: "!sp1:matrix.org".to_owned(),
                data: gif_bytes,
                mime_type: "image/gif".to_owned(),
            }]
        );
        state.reduce_backend_event(BackendEvent::SpaceSettingsLoaded(SpaceSettingsSnapshot {
            space_id: "!sp1:matrix.org".to_owned(),
            name: "HQ".to_owned(),
            topic: String::new(),
            avatar_url: Some("mxc://matrix.org/space_av2".to_owned()),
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
            children: Vec::new(),
            busy: false,
            last_error: None,
        }));
        assert_eq!(
            state.space_avatar_url("!sp1:matrix.org"),
            Some("mxc://matrix.org/space_av2")
        );

        // 6. Backend error for update_own_avatar populates account_avatar_last_error
        state.reduce_backend_event(BackendEvent::Error {
            scope: "update_own_avatar".to_owned(),
            message: "M_TOO_LARGE".to_owned(),
        });
        assert!(state
            .account_avatar_last_error
            .as_deref()
            .is_some_and(|e| e.contains("M_TOO_LARGE")));
    }

    #[test]
    fn security_privacy_reducers_gate_history_guest_knock_versions_and_server_acl_lockout() {
        use crate::domain::{RoomServerAcl, RoomSettingsPermissions};

        let mut state = AppState::empty_logged_out();
        state.reduce_backend_event(BackendEvent::SessionEstablished(SessionMeta {
            homeserver_url: "https://matrix.org".to_owned(),
            user_id: "@alice:matrix.org".to_owned(),
            device_id: "DEV1".to_owned(),
            cross_signing_ready: true,
        }));

        // Seed room settings for a v6 room (no knock/knock_restricted) with read-only history/guest/ACL.
        let v6_ro = RoomSettingsSnapshot {
            room_id: "!old:matrix.org".to_owned(),
            name: "Legacy".to_owned(),
            topic: String::new(),
            avatar_url: None,
            join_rule: RoomJoinRuleMode::Invite,
            canonical_alias: None,
            alt_aliases: Vec::new(),
            is_encrypted: false,
            history_visibility: RoomHistoryVisibility::Shared,
            guest_access: false,
            server_acl: None,
            room_version: Some("6".to_owned()),
            supports_knock: false,
            supports_knock_restricted: false,
            permissions: RoomSettingsPermissions {
                can_edit_join_rules: true,
                can_edit_history_visibility: false,
                can_edit_guest_access: false,
                can_edit_server_acl: false,
                ..Default::default()
            },
            local_power_level: 50,
            power_levels: RoomPowerLevelsPolicy::default(),
        };
        state.reduce_backend_event(BackendEvent::RoomSettingsUpdated {
            room_id: "!old:matrix.org".to_owned(),
            snapshot: v6_ro,
        });

        // v6 rejects Knock and KnockRestricted with clear version diagnostic.
        let v6_knock = state.reduce_command(CoreCommand::UpdateRoomJoinRule {
            room_id: "!old:matrix.org".to_owned(),
            join_rule: RoomJoinRuleMode::Knock,
        });
        assert!(v6_knock.effects.is_empty());
        assert!(state
            .last_error
            .as_deref()
            .is_some_and(|e| e.contains("version 7")));

        // Lacking permissions blocks history_visibility, guest_access, server_acl.
        assert!(state
            .reduce_command(CoreCommand::UpdateRoomHistoryVisibility {
                room_id: "!old:matrix.org".to_owned(),
                history_visibility: RoomHistoryVisibility::Joined,
            })
            .effects
            .is_empty());
        assert!(state
            .reduce_command(CoreCommand::UpdateRoomGuestAccess {
                room_id: "!old:matrix.org".to_owned(),
                guest_access: true,
            })
            .effects
            .is_empty());
        assert!(state
            .reduce_command(CoreCommand::UpdateRoomServerAcl {
                room_id: "!old:matrix.org".to_owned(),
                allow: vec!["*".to_owned()],
                deny: Vec::new(),
                allow_ip_literals: true,
            })
            .effects
            .is_empty());

        // Seed a v11 room with full admin permissions.
        let v11_admin = RoomSettingsSnapshot {
            room_id: "!v11:matrix.org".to_owned(),
            name: "Modern".to_owned(),
            topic: String::new(),
            avatar_url: None,
            join_rule: RoomJoinRuleMode::Public,
            canonical_alias: None,
            alt_aliases: Vec::new(),
            is_encrypted: true,
            history_visibility: RoomHistoryVisibility::Shared,
            guest_access: false,
            server_acl: None,
            room_version: Some("11".to_owned()),
            supports_knock: true,
            supports_knock_restricted: true,
            permissions: RoomSettingsPermissions {
                can_edit_name: true,
                can_edit_topic: true,
                can_edit_avatar: true,
                can_edit_join_rules: true,
                can_edit_aliases: true,
                can_enable_encryption: true,
                can_edit_power_levels: true,
                can_edit_history_visibility: true,
                can_edit_guest_access: true,
                can_edit_server_acl: true,
            },
            local_power_level: 100,
            power_levels: RoomPowerLevelsPolicy::default(),
        };
        state.reduce_backend_event(BackendEvent::RoomSettingsUpdated {
            room_id: "!v11:matrix.org".to_owned(),
            snapshot: v11_admin,
        });

        // KnockRestricted succeeds on v11 with valid Space ID.
        let kr_out = state.reduce_command(CoreCommand::UpdateRoomJoinRule {
            room_id: "!v11:matrix.org".to_owned(),
            join_rule: RoomJoinRuleMode::KnockRestricted {
                allow_space_id: "!space:matrix.org".to_owned(),
            },
        });
        assert_eq!(
            kr_out.effects,
            vec![BackendEffect::UpdateRoomJoinRule {
                room_id: "!v11:matrix.org".to_owned(),
                join_rule: RoomJoinRuleMode::KnockRestricted {
                    allow_space_id: "!space:matrix.org".to_owned(),
                },
            }]
        );

        // History visibility & guest access emit exact effects when permitted.
        let hv_out = state.reduce_command(CoreCommand::UpdateRoomHistoryVisibility {
            room_id: "!v11:matrix.org".to_owned(),
            history_visibility: RoomHistoryVisibility::Invited,
        });
        assert_eq!(
            hv_out.effects,
            vec![BackendEffect::UpdateRoomHistoryVisibility {
                room_id: "!v11:matrix.org".to_owned(),
                history_visibility: RoomHistoryVisibility::Invited,
            }]
        );
        let ga_out = state.reduce_command(CoreCommand::UpdateRoomGuestAccess {
            room_id: "!v11:matrix.org".to_owned(),
            guest_access: true,
        });
        assert_eq!(
            ga_out.effects,
            vec![BackendEffect::UpdateRoomGuestAccess {
                room_id: "!v11:matrix.org".to_owned(),
                guest_access: true,
            }]
        );

        // Server ACL rejects empty allow and self-lockout, accepts safe ACL.
        let empty_acl = state.reduce_command(CoreCommand::UpdateRoomServerAcl {
            room_id: "!v11:matrix.org".to_owned(),
            allow: Vec::new(),
            deny: Vec::new(),
            allow_ip_literals: true,
        });
        assert!(empty_acl.effects.is_empty());

        let lockout_acl = state.reduce_command(CoreCommand::UpdateRoomServerAcl {
            room_id: "!v11:matrix.org".to_owned(),
            allow: vec!["*".to_owned()],
            deny: vec!["matrix.org".to_owned()],
            allow_ip_literals: true,
        });
        assert!(lockout_acl.effects.is_empty());
        assert!(state
            .last_error
            .as_deref()
            .is_some_and(|e| e.contains("matrix.org")));

        let safe_acl = state.reduce_command(CoreCommand::UpdateRoomServerAcl {
            room_id: "!v11:matrix.org".to_owned(),
            allow: vec!["*".to_owned()],
            deny: vec!["bad.server".to_owned()],
            allow_ip_literals: false,
        });
        assert_eq!(
            safe_acl.effects,
            vec![BackendEffect::UpdateRoomServerAcl {
                room_id: "!v11:matrix.org".to_owned(),
                acl: RoomServerAcl {
                    allow: vec!["*".to_owned()],
                    deny: vec!["bad.server".to_owned()],
                    allow_ip_literals: false,
                },
            }]
        );

        // Requester knock lifecycle: JoinRequiresKnock -> KnockRoom -> RoomKnocked -> RoomEntered.
        state.reduce_backend_event(BackendEvent::JoinRequiresKnock {
            target: "#club:matrix.org".to_owned(),
            via: vec!["matrix.org".to_owned()],
            message: "Approval required".to_owned(),
        });
        assert_eq!(
            state
                .pending_knock_prompt
                .as_ref()
                .map(|p| p.target.as_str()),
            Some("#club:matrix.org")
        );
        let knock_out = state.reduce_command(CoreCommand::KnockRoom {
            room_id_or_alias: "#club:matrix.org".to_owned(),
            via: vec!["matrix.org".to_owned()],
            reason: Some("  Hello moderators  ".to_owned()),
        });
        assert!(state.pending_knock_prompt.is_none());
        assert_eq!(
            knock_out.effects,
            vec![BackendEffect::KnockRoom {
                room_id_or_alias: "#club:matrix.org".to_owned(),
                via: vec!["matrix.org".to_owned()],
                reason: Some("Hello moderators".to_owned()),
            }]
        );
        state.reduce_backend_event(BackendEvent::RoomKnocked {
            room_id: "!club:matrix.org".to_owned(),
            target: "#club:matrix.org".to_owned(),
        });
        assert!(state.knocked_room_ids.contains("!club:matrix.org"));
        state.reduce_backend_event(BackendEvent::RoomEntered {
            room_id: "!club:matrix.org".to_owned(),
        });
        assert!(!state.knocked_room_ids.contains("!club:matrix.org"));
    }

    #[test]
    fn multi_room_active_call_hydration_dedup_leave_expiry_and_space_aggregation() {
        use super::{deduplicate_active_call_users, ActiveCallMember};

        let now = 1_760_000_100_000_u64;
        let mut state = AppState::empty_logged_out();
        state.auth = AuthState::LoggedIn(SessionMeta {
            user_id: "@me:hs".to_owned(),
            homeserver_url: "https://hs".to_owned(),
            device_id: "ME_DEV".to_owned(),
            cross_signing_ready: true,
        });

        let space_eng = SpaceItem {
            id: "!space-eng:hs".to_owned(),
            code: "EN".to_owned(),
            name: "Engineering".to_owned(),
            child_room_ids: vec!["!voice-a:hs".to_owned(), "!text-b:hs".to_owned()],
            is_synthetic_dm_bucket: false,
        };
        let space_ops = SpaceItem {
            id: "!space-ops:hs".to_owned(),
            code: "OP".to_owned(),
            name: "Ops".to_owned(),
            child_room_ids: vec!["!voice-ops:hs".to_owned()],
            is_synthetic_dm_bucket: false,
        };

        state.reduce_backend_event(BackendEvent::TopologyUpdated {
            spaces: vec![space_eng, space_ops],
            rooms: vec![
                RoomItem {
                    id: "!voice-a:hs".to_owned(),
                    space_id: "!space-eng:hs".to_owned(),
                    name: "lounge".to_owned(),
                    topic: String::new(),
                    kind: RoomKind::Voice,
                    is_direct: false,
                    dm_peer_mxid: None,
                    is_encrypted: true,
                    is_invited: false,
                    unread_count: 0,
                    active_participants: 0,
                    last_activity_ts: None,
                },
                RoomItem {
                    id: "!text-b:hs".to_owned(),
                    space_id: "!space-eng:hs".to_owned(),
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
                },
                RoomItem {
                    id: "!voice-ops:hs".to_owned(),
                    space_id: "!space-ops:hs".to_owned(),
                    name: "war-room".to_owned(),
                    topic: String::new(),
                    kind: RoomKind::Voice,
                    is_direct: false,
                    dm_peer_mxid: None,
                    is_encrypted: true,
                    is_invited: false,
                    unread_count: 0,
                    active_participants: 0,
                    last_activity_ts: None,
                },
                RoomItem {
                    id: "!dm-bob:hs".to_owned(),
                    space_id: SYNTHETIC_DM_SPACE_ID.to_owned(),
                    name: "Bob".to_owned(),
                    topic: String::new(),
                    kind: RoomKind::Text,
                    is_direct: true,
                    dm_peer_mxid: Some("@bob:hs".to_owned()),
                    is_encrypted: true,
                    is_invited: false,
                    unread_count: 0,
                    active_participants: 0,
                    last_activity_ts: None,
                },
            ],
            space_topics: BTreeMap::new(),
            space_unjoined_rooms: BTreeMap::new(),
            dm_peer_statuses: BTreeMap::new(),
        });

        // 1. Initial multi-room hydration across unopened rooms + multi-device user dedup.
        let mut by_room = BTreeMap::new();
        by_room.insert(
            "!voice-a:hs".to_owned(),
            vec![
                ActiveCallMember {
                    user_id: "@alice:hs".to_owned(),
                    device_id: "ADEV1".to_owned(),
                    created_ts_ms: now - 10_000,
                    expires_ms: 60_000,
                    display_name: Some("Alice".to_owned()),
                    avatar_url: Some("mxc://hs/alice".to_owned()),
                },
                // Same user on a second device with shorter TTL -> deduplicates to 1 user
                ActiveCallMember {
                    user_id: "@alice:hs".to_owned(),
                    device_id: "ADEV2".to_owned(),
                    created_ts_ms: now - 5_000,
                    expires_ms: 90_000,
                    display_name: None,
                    avatar_url: None,
                },
                // Short-lived crashed peer that will expire soon
                ActiveCallMember {
                    user_id: "@crashed:hs".to_owned(),
                    device_id: "CDEV".to_owned(),
                    created_ts_ms: now - 8_000,
                    expires_ms: 15_000,
                    display_name: Some("Crashed Peer".to_owned()),
                    avatar_url: None,
                },
            ],
        );
        by_room.insert(
            "!dm-bob:hs".to_owned(),
            vec![ActiveCallMember {
                user_id: "@bob:hs".to_owned(),
                device_id: "BDEV".to_owned(),
                created_ts_ms: now - 2_000,
                expires_ms: 60_000,
                display_name: Some("Bob".to_owned()),
                avatar_url: Some("mxc://hs/bob".to_owned()),
            }],
        );
        let hydrate_out =
            state.reduce_backend_event(BackendEvent::ActiveCallMembersHydrated { by_room });
        assert!(hydrate_out.state_changed);

        // Multi-device dedup produces 2 unique users in !voice-a:hs (Alice + Crashed Peer)
        let voice_users = state.active_call_users_at("!voice-a:hs", now);
        assert_eq!(voice_users.len(), 2);
        assert_eq!(voice_users[0].user_id, "@alice:hs");
        assert_eq!(voice_users[0].display_name.as_deref(), Some("Alice"));
        assert_eq!(voice_users[0].avatar_url.as_deref(), Some("mxc://hs/alice"));
        assert_eq!(state.active_call_member_count_at("!voice-a:hs", now), 2);
        assert_eq!(
            state
                .rooms
                .iter()
                .find(|r| r.id == "!voice-a:hs")
                .unwrap()
                .active_participants,
            2
        );

        // Display name & avatar resolve for unopened rooms from hydrated call members
        assert_eq!(
            state
                .known_display_name_for_sender("!voice-a:hs", "@alice:hs")
                .as_deref(),
            Some("Alice")
        );
        assert_eq!(
            state.known_avatar_url_for_user("!voice-a:hs", "@alice:hs"),
            Some("mxc://hs/alice")
        );

        // Space-level active-call aggregation
        assert!(state.space_has_active_call_at("!space-eng:hs", now));
        assert_eq!(
            state.space_active_call_user_count_at("!space-eng:hs", now),
            2
        );
        assert!(!state.space_has_active_call_at("!space-ops:hs", now));
        assert!(state.space_has_active_call_at(SYNTHETIC_DM_SPACE_ID, now));
        assert_eq!(
            state.space_active_call_user_count_at(SYNTHETIC_DM_SPACE_ID, now),
            1
        );

        // 2. Empty `{}` leave update in !dm-bob:hs immediately removes Bob & clears DM Space indicator
        let leave_out = state.reduce_backend_event(BackendEvent::RoomCallMembersUpdated {
            room_id: "!dm-bob:hs".to_owned(),
            members: Vec::new(),
        });
        assert!(leave_out.state_changed);
        assert_eq!(state.active_call_member_count_at("!dm-bob:hs", now), 0);
        assert!(!state.space_has_active_call_at(SYNTHETIC_DM_SPACE_ID, now));

        // 3. TTL expiry pruning: after Crashed Peer's TTL passes (now + 10_000 > created + 15_000),
        //    prune_expired_call_members removes only the crashed peer and keeps Alice.
        let t_after_crash = now + 10_000;
        assert_eq!(
            deduplicate_active_call_users(&state.active_call_members["!voice-a:hs"], t_after_crash)
                .len(),
            1
        );
        assert!(state.prune_expired_call_members(t_after_crash));
        assert_eq!(
            state.active_call_member_count_at("!voice-a:hs", t_after_crash),
            1
        );
        assert_eq!(
            state.space_active_call_user_count_at("!space-eng:hs", t_after_crash),
            1
        );

        // 4. After Alice's longest device TTL also expires, pruning removes the room entry and
        //    clears the Space active-call indicator completely.
        let t_all_expired = now + 200_000;
        assert!(state.prune_expired_call_members(t_all_expired));
        assert!(!state.active_call_members.contains_key("!voice-a:hs"));
        assert!(!state.space_has_active_call_at("!space-eng:hs", t_all_expired));
        assert_eq!(
            state
                .rooms
                .iter()
                .find(|r| r.id == "!voice-a:hs")
                .unwrap()
                .active_participants,
            0
        );
        // Second prune at same timestamp is a no-op
        assert!(!state.prune_expired_call_members(t_all_expired));
    }

    #[test]
    fn send_and_edit_message_emit_escaped_matrix_to_mention_pills() {
        let mut state = AppState {
            auth: AuthState::LoggedIn(SessionMeta {
                homeserver_url: "https://hs".to_owned(),
                user_id: "@me:hs".to_owned(),
                device_id: "DEV".to_owned(),
                cross_signing_ready: true,
            }),
            rooms: Arc::new(vec![RoomItem {
                id: "!dm:hs".to_owned(),
                space_id: SYNTHETIC_DM_SPACE_ID.to_owned(),
                name: "Alice <Dev>".to_owned(),
                topic: String::new(),
                kind: RoomKind::Text,
                is_encrypted: true,
                is_direct: true,
                dm_peer_mxid: Some("@alice:hs".to_owned()),
                is_invited: false,
                unread_count: 0,
                active_participants: 0,
                last_activity_ts: None,
            }]),
            ..AppState::default()
        };

        let send_outcome = state.reduce_command(CoreCommand::SendMessage {
            room_id: "!dm:hs".to_owned(),
            client_txn_id: "txn-1".to_owned(),
            body: "Hi @alice:hs!".to_owned(),
            reply_to_event_id: None,
            thread_root_event_id: None,
        });
        let send_html = send_outcome
            .effects
            .iter()
            .find_map(|eff| match eff {
                BackendEffect::SendMessage { formatted_html, .. } => formatted_html.clone(),
                _ => None,
            })
            .expect("send effect should include HTML mention pill");
        assert_eq!(
            send_html,
            "Hi <a href=\"https://matrix.to/#/@alice:hs\">Alice &lt;Dev&gt;</a>!"
        );

        let edit_outcome = state.reduce_command(CoreCommand::EditMessage {
            room_id: "!dm:hs".to_owned(),
            target_event_id: "txn-1".to_owned(),
            new_body: "Updated ping @alice:hs".to_owned(),
        });
        let edit_html = edit_outcome
            .effects
            .iter()
            .find_map(|eff| match eff {
                BackendEffect::EditMessage { formatted_html, .. } => formatted_html.clone(),
                _ => None,
            })
            .expect("edit effect should include HTML mention pill");
        assert_eq!(
            edit_html,
            "Updated ping <a href=\"https://matrix.to/#/@alice:hs\">Alice &lt;Dev&gt;</a>"
        );
    }

    #[test]
    fn disconnect_call_participant_and_send_call_summary_moderation_guards() {
        use crate::domain::{
            CallPowerLevelModerationAction, RoomMemberItem, RoomMemberMembership, RoomMemberRole,
            RoomMembersSnapshot, PRIVILEGED_CREATOR_POWER_LEVEL,
        };

        let mut state = AppState::empty_logged_out();
        state.reduce_backend_event(BackendEvent::SessionEstablished(SessionMeta {
            homeserver_url: "https://hs".to_owned(),
            user_id: "@mod:hs".to_owned(),
            device_id: "MODDEV".to_owned(),
            cross_signing_ready: false,
        }));
        state.reduce_backend_event(BackendEvent::TopologyUpdated {
            spaces: vec![SpaceItem {
                id: "!space:hs".to_owned(),
                code: "TM".to_owned(),
                name: "Team".to_owned(),
                child_room_ids: vec!["!voice:hs".to_owned()],
                is_synthetic_dm_bucket: false,
            }],
            rooms: vec![
                RoomItem {
                    id: "!voice:hs".to_owned(),
                    space_id: "!space:hs".to_owned(),
                    name: "Voice".to_owned(),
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
                RoomItem {
                    id: "!dm:hs".to_owned(),
                    space_id: SYNTHETIC_DM_SPACE_ID.to_owned(),
                    name: "Bob".to_owned(),
                    topic: String::new(),
                    kind: RoomKind::Text,
                    is_direct: true,
                    dm_peer_mxid: Some("@bob:hs".to_owned()),
                    is_encrypted: true,
                    is_invited: false,
                    unread_count: 0,
                    active_participants: 0,
                    last_activity_ts: None,
                },
            ],
            space_topics: BTreeMap::new(),
            space_unjoined_rooms: BTreeMap::new(),
            dm_peer_statuses: BTreeMap::new(),
        });

        let snap = RoomMembersSnapshot {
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
                    user_id: "@bob:hs".to_owned(),
                    display_name: "Bob".to_owned(),
                    avatar_url: None,
                    membership: RoomMemberMembership::Joined,
                    power_level: 0,
                    role: RoomMemberRole::Member,
                },
                RoomMemberItem {
                    user_id: "@creator:hs".to_owned(),
                    display_name: "Creator".to_owned(),
                    avatar_url: None,
                    membership: RoomMemberMembership::Joined,
                    power_level: PRIVILEGED_CREATOR_POWER_LEVEL,
                    role: RoomMemberRole::Admin,
                },
            ],
            local_power_level: 50,
            redact_level: 50,
            events_default: 0,
            ..Default::default()
        };
        state.reduce_backend_event(BackendEvent::RoomMembersUpdated {
            room_id: "!voice:hs".to_owned(),
            snapshot: snap.clone(),
        });
        state.reduce_backend_event(BackendEvent::RoomMembersUpdated {
            room_id: "!dm:hs".to_owned(),
            snapshot: snap,
        });

        // 1. Valid call-only disconnect in non-DM emits DisconnectCallParticipant (never KickUser/PL).
        let ok = state.reduce_command(CoreCommand::DisconnectCallParticipant {
            room_id: "!voice:hs".to_owned(),
            user_id: "@bob:hs".to_owned(),
            reason: "Disconnected from call".to_owned(),
        });
        assert_eq!(
            ok.effects,
            vec![BackendEffect::DisconnectCallParticipant {
                room_id: "!voice:hs".to_owned(),
                user_id: "@bob:hs".to_owned(),
                reason: "Disconnected from call".to_owned(),
            }]
        );

        // 2. S4: DM rooms reject DisconnectCallParticipant and ModerateCallPowerLevel.
        let dm_disc = state.reduce_command(CoreCommand::DisconnectCallParticipant {
            room_id: "!dm:hs".to_owned(),
            user_id: "@bob:hs".to_owned(),
            reason: "Disconnected from call".to_owned(),
        });
        assert!(dm_disc.effects.is_empty());

        let dm_mute = state.reduce_command(CoreCommand::ModerateCallPowerLevel {
            room_id: "!dm:hs".to_owned(),
            user_id: "@bob:hs".to_owned(),
            action: CallPowerLevelModerationAction::MuteInCall,
        });
        assert!(dm_mute.effects.is_empty());

        // 3. Room v12+ creator cannot be disconnected.
        let creator_disc = state.reduce_command(CoreCommand::DisconnectCallParticipant {
            room_id: "!voice:hs".to_owned(),
            user_id: "@creator:hs".to_owned(),
            reason: "Disconnected from call".to_owned(),
        });
        assert!(creator_disc.effects.is_empty());

        // 4. S7: SendCallSummary fires ONLY for joined DMs with send permission, never non-DMs or revoked rooms.
        assert!(!state.can_send_call_summary("!voice:hs"));
        let non_dm_summary = state.reduce_command(CoreCommand::SendCallSummary {
            room_id: "!voice:hs".to_owned(),
            duration_secs: 42,
            caller_mxid: "@mod:hs".to_owned(),
        });
        assert!(non_dm_summary.effects.is_empty());

        assert!(state.can_send_call_summary("!dm:hs"));
        let dm_summary = state.reduce_command(CoreCommand::SendCallSummary {
            room_id: "!dm:hs".to_owned(),
            duration_secs: 42,
            caller_mxid: "@mod:hs".to_owned(),
        });
        assert!(matches!(
            dm_summary.effects.as_slice(),
            [BackendEffect::SendCallSummary { room_id, duration_secs: 42, .. }] if room_id == "!dm:hs"
        ));

        // Revoking membership immediately blocks SendCallSummary (prevents spurious M_FORBIDDEN).
        state.reduce_backend_event(BackendEvent::LocalRoomMembershipRevoked {
            room_id: "!dm:hs".to_owned(),
            banned: false,
            reason: None,
        });
        assert!(!state.can_send_call_summary("!dm:hs"));
        let revoked_summary = state.reduce_command(CoreCommand::SendCallSummary {
            room_id: "!dm:hs".to_owned(),
            duration_secs: 42,
            caller_mxid: "@mod:hs".to_owned(),
        });
        assert!(revoked_summary.effects.is_empty());
    }

    #[test]
    fn single_shot_call_expiry_wakeup_computes_earliest_deadline_prunes_and_disarms() {
        let mut state = AppState::default();
        // Empty state disarms timer completely (0 wakeups).
        assert_eq!(state.next_call_expiry_deadline_ms(), None);
        assert_eq!(compute_next_call_expiry_wakeup(&state, 10_000), None);

        let r1 = RoomItem {
            id: "!r1:hs".to_owned(),
            space_id: "!sp:hs".to_owned(),
            name: "Voice 1".to_owned(),
            topic: String::new(),
            kind: RoomKind::Voice,
            is_direct: false,
            dm_peer_mxid: None,
            is_encrypted: false,
            is_invited: false,
            unread_count: 0,
            active_participants: 2,
            last_activity_ts: None,
        };
        let r2 = RoomItem {
            id: "!r2:hs".to_owned(),
            active_participants: 1,
            ..r1.clone()
        };
        state.rooms = Arc::new(vec![r1, r2]);
        state.active_call_members.insert(
            "!r1:hs".to_owned(),
            vec![
                ActiveCallMember {
                    user_id: "@bob:hs".to_owned(),
                    device_id: "BDEV".to_owned(),
                    created_ts_ms: 100_000,
                    expires_ms: 120_000, // expires at 220_001
                    display_name: None,
                    avatar_url: None,
                },
                ActiveCallMember {
                    user_id: "@carol:hs".to_owned(),
                    device_id: "CDEV".to_owned(),
                    created_ts_ms: 100_000,
                    expires_ms: 60_000, // earliest: expires at 160_001
                    display_name: None,
                    avatar_url: None,
                },
            ],
        );
        state.active_call_members.insert(
            "!r2:hs".to_owned(),
            vec![ActiveCallMember {
                user_id: "@dave:hs".to_owned(),
                device_id: "DDEV".to_owned(),
                created_ts_ms: 150_000,
                expires_ms: 120_000, // expires at 270_001
                display_name: None,
                avatar_url: None,
            }],
        );

        let (deadline1, sleep1) =
            compute_next_call_expiry_wakeup(&state, 120_000).expect("armed for earliest member");
        assert_eq!(deadline1, 160_001);
        assert_eq!(sleep1, std::time::Duration::from_millis(40_001));

        // Already-due deadline clamps to minimum 1 s so timer never busy-loops.
        let (deadline_past, sleep_past) =
            compute_next_call_expiry_wakeup(&state, 160_500).expect("armed for past deadline");
        assert_eq!(deadline_past, 160_001);
        assert_eq!(
            sleep_past,
            std::time::Duration::from_millis(MIN_CALL_EXPIRY_WAKEUP_DELAY_MS)
        );

        // Pruning at deadline1 removes Carol only and advances next deadline to Bob (220_001).
        assert!(state.prune_expired_call_members(deadline1));
        assert_eq!(state.active_call_members["!r1:hs"].len(), 1);
        assert_eq!(state.active_call_members["!r1:hs"][0].user_id, "@bob:hs");
        assert_eq!(state.rooms[0].active_participants, 1);
        let (deadline2, sleep2) =
            compute_next_call_expiry_wakeup(&state, deadline1).expect("armed for Bob");
        assert_eq!(deadline2, 220_001);
        assert_eq!(sleep2, std::time::Duration::from_millis(60_000));

        // Pruning past Dave's expiry empties active_call_members and disarms timer completely.
        assert!(state.prune_expired_call_members(270_001));
        assert!(state.active_call_members.is_empty());
        assert_eq!(state.rooms[0].active_participants, 0);
        assert_eq!(state.rooms[1].active_participants, 0);
        assert_eq!(compute_next_call_expiry_wakeup(&state, 270_001), None);
    }

    #[test]
    fn startup_self_zombie_room_selector_isolates_local_device_and_respects_active_call() {
        let mut by_room: BTreeMap<String, Vec<ActiveCallMember>> = BTreeMap::new();
        by_room.insert(
            "!stale-self:hs".to_owned(),
            vec![
                ActiveCallMember {
                    user_id: "@alice:hs".to_owned(),
                    device_id: "DEV_LOCAL".to_owned(),
                    created_ts_ms: 1_000,
                    expires_ms: 120_000,
                    display_name: None,
                    avatar_url: None,
                },
                ActiveCallMember {
                    user_id: "@bob:hs".to_owned(),
                    device_id: "DEV_BOB".to_owned(),
                    created_ts_ms: 1_000,
                    expires_ms: 120_000,
                    display_name: None,
                    avatar_url: None,
                },
            ],
        );
        // Same user on a DIFFERENT device must NEVER be touched.
        by_room.insert(
            "!other-device:hs".to_owned(),
            vec![ActiveCallMember {
                user_id: "@alice:hs".to_owned(),
                device_id: "DEV_PHONE".to_owned(),
                created_ts_ms: 2_000,
                expires_ms: 120_000,
                display_name: None,
                avatar_url: None,
            }],
        );
        // Another user only must NEVER be touched.
        by_room.insert(
            "!other-user:hs".to_owned(),
            vec![ActiveCallMember {
                user_id: "@bob:hs".to_owned(),
                device_id: "DEV_LOCAL".to_owned(),
                created_ts_ms: 3_000,
                expires_ms: 120_000,
                display_name: None,
                avatar_url: None,
            }],
        );

        // When RTC is idle (`None`), selects ONLY `!stale-self:hs`.
        assert_eq!(
            select_stale_self_call_member_rooms(&by_room, "@alice:hs", "DEV_LOCAL", None),
            vec!["!stale-self:hs".to_owned()]
        );

        // When a local call is already active, returns empty (never risks retracting active call).
        assert!(select_stale_self_call_member_rooms(
            &by_room,
            "@alice:hs",
            "DEV_LOCAL",
            Some("!stale-self:hs")
        )
        .is_empty());
        assert!(select_stale_self_call_member_rooms(
            &by_room,
            "@alice:hs",
            "DEV_LOCAL",
            Some("!another-call:hs")
        )
        .is_empty());

        // Enforces bounded MAX_STARTUP_SELF_ZOMBIE_RETRACTIONS cap.
        let mut many: BTreeMap<String, Vec<ActiveCallMember>> = BTreeMap::new();
        for idx in 0..(MAX_STARTUP_SELF_ZOMBIE_RETRACTIONS + 8) {
            many.insert(
                format!("!r{idx:02}:hs"),
                vec![ActiveCallMember {
                    user_id: "@alice:hs".to_owned(),
                    device_id: "DEV_LOCAL".to_owned(),
                    created_ts_ms: 1_000,
                    expires_ms: 120_000,
                    display_name: None,
                    avatar_url: None,
                }],
            );
        }
        assert_eq!(
            select_stale_self_call_member_rooms(&many, "@alice:hs", "DEV_LOCAL", None).len(),
            MAX_STARTUP_SELF_ZOMBIE_RETRACTIONS
        );
    }

    #[test]
    fn user_status_reducer_dnd_suppresses_notifications_and_bounds_peer_presence() {
        use crate::{
            domain::{SelectableUserStatus, UserPresenceStatus, MAX_TRACKED_PEER_PRESENCE},
            state::CallNotificationType,
        };

        let mut state = AppState::empty_logged_out();
        state.reduce_backend_event(BackendEvent::SessionEstablished(SessionMeta {
            homeserver_url: "https://matrix.org".to_owned(),
            user_id: "@alice:matrix.org".to_owned(),
            device_id: "DEV1".to_owned(),
            cross_signing_ready: true,
        }));
        state.reduce_backend_event(BackendEvent::SyncLifecycleChanged(SyncLifecycle::Syncing));
        state.reduce_backend_event(BackendEvent::TopologyUpdated {
            spaces: vec![],
            rooms: vec![RoomItem {
                id: "!dm:matrix.org".to_owned(),
                space_id: SYNTHETIC_DM_SPACE_ID.to_owned(),
                name: "Bob".to_owned(),
                topic: String::new(),
                kind: RoomKind::Text,
                is_direct: true,
                dm_peer_mxid: Some("@bob:matrix.org".to_owned()),
                is_encrypted: true,
                is_invited: false,
                unread_count: 0,
                active_participants: 0,
                last_activity_ts: None,
            }],
            space_topics: BTreeMap::new(),
            space_unjoined_rooms: BTreeMap::new(),
            dm_peer_statuses: BTreeMap::new(),
        });

        // 1. Server `dev.ratrix.presence` account data overwrites local pre-sync status and
        //    emits ApplyUserPresence without rewriting account data.
        let loaded = state.reduce_backend_event(BackendEvent::UserStatusAccountDataLoaded {
            status: SelectableUserStatus::DoNotDisturb,
        });
        assert!(loaded.state_changed);
        assert_eq!(state.user_status, SelectableUserStatus::DoNotDisturb);
        assert!(state.is_do_not_disturb());
        assert_eq!(
            loaded.effects,
            vec![BackendEffect::ApplyUserPresence {
                status: SelectableUserStatus::DoNotDisturb
            }]
        );

        // 2. While DND, remote timeline messages and incoming call notifications produce ZERO
        //    DesktopNotification events, while incoming_call banner still appears silently in-app.
        let msg_dnd = state.reduce_backend_event(BackendEvent::TimelineDiff {
            room_id: "!dm:matrix.org".to_owned(),
            items: vec![TimelineEventItem {
                event_id: "$e1".to_owned(),
                room_id: "!dm:matrix.org".to_owned(),
                sender: "@bob:matrix.org".to_owned(),
                sender_display_name: Some("Bob".to_owned()),
                timestamp_ms: 10_000,
                formatted_time: "00:00:10".to_owned(),
                payload: TimelinePayload::Text {
                    body: "hello during dnd".to_owned(),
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
            }],
            prepend_history: false,
            has_more_back: None,
        });
        assert!(msg_dnd.edge_events.is_empty());

        let call_dnd = state.reduce_backend_event(BackendEvent::IncomingCallNotification {
            event_id: "$ring1".to_owned(),
            room_id: "!dm:matrix.org".to_owned(),
            sender: "@bob:matrix.org".to_owned(),
            sender_device_id: Some("BOBDEV".to_owned()),
            sender_display_name: "Bob".to_owned(),
            notification_type: CallNotificationType::Ring,
            origin_ts_ms: 20_000,
            sender_ts_ms: Some(20_000),
            lifetime_ms: 60_000,
            now_ms: 20_500,
        });
        assert!(state.incoming_call.is_some());
        assert!(call_dnd.edge_events.is_empty());

        // 3. Switching to Invisible (and Online) preserves normal DesktopNotification rules.
        let set_inv =
            state.reduce_command(CoreCommand::SetUserStatus(SelectableUserStatus::Invisible));
        assert!(set_inv.state_changed);
        assert_eq!(
            set_inv.effects,
            vec![BackendEffect::SetUserStatus {
                status: SelectableUserStatus::Invisible
            }]
        );
        let msg_inv = state.reduce_backend_event(BackendEvent::TimelineDiff {
            room_id: "!dm:matrix.org".to_owned(),
            items: vec![TimelineEventItem {
                event_id: "$e2".to_owned(),
                room_id: "!dm:matrix.org".to_owned(),
                sender: "@bob:matrix.org".to_owned(),
                sender_display_name: Some("Bob".to_owned()),
                timestamp_ms: 30_000,
                formatted_time: "00:00:30".to_owned(),
                payload: TimelinePayload::Text {
                    body: "hello while invisible".to_owned(),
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
            }],
            prepend_history: false,
            has_more_back: None,
        });
        assert!(msg_inv
            .edge_events
            .iter()
            .any(|e| matches!(e, CoreEvent::DesktopNotification { .. })));

        // 4. Peer presence returns None when unknown (never fake offline) and enforces cap.
        assert_eq!(state.peer_presence("@unknown:matrix.org"), None);
        let updates: Vec<(String, UserPresenceStatus)> = (0..(MAX_TRACKED_PEER_PRESENCE + 32))
            .map(|i| (format!("@u{i}:matrix.org"), UserPresenceStatus::Online))
            .collect();
        let peer_out = state.reduce_backend_event(BackendEvent::PeerPresenceUpdated { updates });
        assert!(peer_out.state_changed);
        assert_eq!(state.user_presence.len(), MAX_TRACKED_PEER_PRESENCE);

        // 5. Logout clears peer presence and resets local status.
        state.reduce_backend_event(BackendEvent::LoggedOut);
        assert!(state.user_presence.is_empty());
        assert_eq!(state.effective_user_presence(), UserPresenceStatus::Offline);
    }

    #[test]
    fn m6_forward_message_public_rooms_and_room_key_backup_reducers() {
        use crate::domain::{
            ForwardMessageState, PublicRoomDirectoryState, RoomKeyBackupOpResult,
            RoomKeyBackupState, RoomMembersSnapshot, SecretString,
        };
        let mut state = AppState::empty_logged_out();
        state.reduce_backend_event(BackendEvent::SessionEstablished(SessionMeta {
            homeserver_url: "https://matrix.org".to_owned(),
            user_id: "@alice:matrix.org".to_owned(),
            device_id: "DEV1".to_owned(),
            cross_signing_ready: true,
        }));

        let joined_room = RoomItem {
            id: "!joined:matrix.org".to_owned(),
            space_id: SYNTHETIC_DM_SPACE_ID.to_owned(),
            name: "General".to_owned(),
            topic: String::new(),
            kind: RoomKind::Text,
            is_direct: false,
            dm_peer_mxid: None,
            is_encrypted: true,
            is_invited: false,
            unread_count: 0,
            active_participants: 0,
            last_activity_ts: Some(100),
        };
        let invited_room = RoomItem {
            id: "!invited:matrix.org".to_owned(),
            is_invited: true,
            name: "Invited".to_owned(),
            ..joined_room.clone()
        };
        let readonly_room = RoomItem {
            id: "!readonly:matrix.org".to_owned(),
            name: "Announcements".to_owned(),
            ..joined_room.clone()
        };
        state.reduce_backend_event(BackendEvent::TopologyUpdated {
            spaces: vec![SpaceItem {
                id: "!space1:matrix.org".to_owned(),
                code: "SP".to_owned(),
                name: "Rust Space".to_owned(),
                child_room_ids: vec![],
                is_synthetic_dm_bucket: false,
            }],
            rooms: vec![joined_room, invited_room, readonly_room],
            space_topics: BTreeMap::new(),
            space_unjoined_rooms: BTreeMap::new(),
            dm_peer_statuses: BTreeMap::new(),
        });
        state.reduce_backend_event(BackendEvent::RoomMembersUpdated {
            room_id: "!readonly:matrix.org".to_owned(),
            snapshot: RoomMembersSnapshot {
                local_power_level: 0,
                events_default: 50,
                ..RoomMembersSnapshot::default()
            },
        });

        // Put a valid message and a redacted message in source room timeline.
        state.reduce_backend_event(BackendEvent::TimelineDiff {
            room_id: "!joined:matrix.org".to_owned(),
            items: vec![
                TimelineEventItem {
                    event_id: "$ok:matrix.org".to_owned(),
                    room_id: "!joined:matrix.org".to_owned(),
                    sender: "@alice:matrix.org".to_owned(),
                    sender_display_name: None,
                    timestamp_ms: 1000,
                    formatted_time: "00:00".to_owned(),
                    payload: TimelinePayload::Text {
                        body: "Forward me".to_owned(),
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
                },
                TimelineEventItem {
                    event_id: "$redacted:matrix.org".to_owned(),
                    room_id: "!joined:matrix.org".to_owned(),
                    sender: "@alice:matrix.org".to_owned(),
                    sender_display_name: None,
                    timestamp_ms: 1001,
                    formatted_time: "00:01".to_owned(),
                    payload: TimelinePayload::Redacted,
                    in_reply_to: None,
                    thread_root_id: None,
                    thread_summary: None,
                    reactions: Vec::new(),
                    is_encrypted: true,
                    delivery: DeliveryState::Sent,
                    is_edited: false,
                    latest_edit_ts_ms: None,
                },
            ],
            prepend_history: false,
            has_more_back: Some(false),
        });

        // Forwarding to invited or read-only rooms or forwarding a redacted event is blocked.
        let inv_out = state.reduce_command(CoreCommand::ForwardMessage {
            source_room_id: "!joined:matrix.org".to_owned(),
            event_id: "$ok:matrix.org".to_owned(),
            target_room_id: "!invited:matrix.org".to_owned(),
        });
        assert!(inv_out.effects.is_empty());
        assert!(state.forward_state.last_error.is_some());

        let ro_out = state.reduce_command(CoreCommand::ForwardMessage {
            source_room_id: "!joined:matrix.org".to_owned(),
            event_id: "$ok:matrix.org".to_owned(),
            target_room_id: "!readonly:matrix.org".to_owned(),
        });
        assert!(ro_out.effects.is_empty());
        assert!(state.forward_state.last_error.is_some());

        let red_out = state.reduce_command(CoreCommand::ForwardMessage {
            source_room_id: "!joined:matrix.org".to_owned(),
            event_id: "$redacted:matrix.org".to_owned(),
            target_room_id: "!joined:matrix.org".to_owned(),
        });
        assert!(red_out.effects.is_empty());
        assert!(state.forward_state.last_error.is_some());

        // Valid forward dispatches BackendEffect::ForwardMessage and succeeds cleanly.
        let ok_out = state.reduce_command(CoreCommand::ForwardMessage {
            source_room_id: "!joined:matrix.org".to_owned(),
            event_id: "$ok:matrix.org".to_owned(),
            target_room_id: "!joined:matrix.org".to_owned(),
        });
        assert_eq!(
            ok_out.effects,
            vec![BackendEffect::ForwardMessage {
                source_room_id: "!joined:matrix.org".to_owned(),
                event_id: "$ok:matrix.org".to_owned(),
                target_room_id: "!joined:matrix.org".to_owned(),
            }]
        );
        assert!(state.forward_state.busy);

        state.reduce_backend_event(BackendEvent::MessageForwarded {
            source_room_id: "!joined:matrix.org".to_owned(),
            event_id: "$ok:matrix.org".to_owned(),
            target_room_id: "!joined:matrix.org".to_owned(),
            new_event_id: "$new:matrix.org".to_owned(),
        });
        assert!(!state.forward_state.busy);
        assert_eq!(
            state.forward_state.last_succeeded_target_room_id.as_deref(),
            Some("!joined:matrix.org")
        );

        // Public Room Directory: search, pagination append, deduplication, and already_joined detection.
        let pr_out = state.reduce_command(CoreCommand::FetchPublicRooms {
            server: Some("https://Matrix.org/".to_owned()),
            search_term: Some("rust".to_owned()),
            since: None,
        });
        assert_eq!(
            pr_out.effects,
            vec![BackendEffect::FetchPublicRooms {
                server: Some("matrix.org".to_owned()),
                search_term: Some("rust".to_owned()),
                since: None,
            }]
        );
        assert!(state.public_rooms.loading);

        state.reduce_backend_event(BackendEvent::PublicRoomsLoaded(
            crate::domain::PublicRoomDirectoryPage {
                server: Some("matrix.org".to_owned()),
                search_term: Some("rust".to_owned()),
                append: false,
                rooms: vec![
                    crate::domain::PublicRoomEntry {
                        room_id: "!joined:matrix.org".to_owned(),
                        name: "General".to_owned(),
                        canonical_alias: Some("#general:matrix.org".to_owned()),
                        topic: None,
                        avatar_url: None,
                        num_joined_members: 42,
                        is_space: false,
                        world_readable: true,
                        guest_can_join: false,
                        join_rule: Some(RoomJoinRuleMode::Public),
                        already_joined: false,
                    },
                    crate::domain::PublicRoomEntry {
                        room_id: "!space1:matrix.org".to_owned(),
                        name: "Rust Space".to_owned(),
                        canonical_alias: None,
                        topic: None,
                        avatar_url: None,
                        num_joined_members: 100,
                        is_space: true,
                        world_readable: false,
                        guest_can_join: false,
                        join_rule: Some(RoomJoinRuleMode::Public),
                        already_joined: false,
                    },
                ],
                next_batch: Some("tok_page_2".to_owned()),
                total_room_count_estimate: Some(3),
            },
        ));
        assert!(!state.public_rooms.loading);
        assert_eq!(state.public_rooms.rooms.len(), 2);
        assert!(state.public_rooms.rooms[0].already_joined);
        assert!(state.public_rooms.rooms[1].already_joined);

        // Page 2 appends and deduplicates.
        state.reduce_backend_event(BackendEvent::PublicRoomsLoaded(
            crate::domain::PublicRoomDirectoryPage {
                server: Some("matrix.org".to_owned()),
                search_term: Some("rust".to_owned()),
                append: true,
                rooms: vec![
                    crate::domain::PublicRoomEntry {
                        room_id: "!joined:matrix.org".to_owned(),
                        name: "General".to_owned(),
                        canonical_alias: None,
                        topic: None,
                        avatar_url: None,
                        num_joined_members: 42,
                        is_space: false,
                        world_readable: true,
                        guest_can_join: false,
                        join_rule: Some(RoomJoinRuleMode::Public),
                        already_joined: false,
                    },
                    crate::domain::PublicRoomEntry {
                        room_id: "!newpub:matrix.org".to_owned(),
                        name: "Rust Async".to_owned(),
                        canonical_alias: Some("#async:matrix.org".to_owned()),
                        topic: Some("Async discussion".to_owned()),
                        avatar_url: None,
                        num_joined_members: 12,
                        is_space: false,
                        world_readable: true,
                        guest_can_join: true,
                        join_rule: Some(RoomJoinRuleMode::Public),
                        already_joined: false,
                    },
                ],
                next_batch: None,
                total_room_count_estimate: Some(3),
            },
        ));
        assert_eq!(state.public_rooms.rooms.len(), 3);
        assert!(!state.public_rooms.rooms[2].already_joined);

        // Room key backup reducer + logout clears all M6 state.
        let exp_err = state.reduce_command(CoreCommand::ExportRoomKeys {
            path: std::path::PathBuf::from("/tmp/k.txt"),
            passphrase: SecretString::new(""),
        });
        assert!(exp_err.effects.is_empty());
        assert!(state.room_key_backup.last_error.is_some());

        state.reduce_backend_event(BackendEvent::RoomKeysImported {
            imported_count: 5,
            total_count: 7,
        });
        assert_eq!(
            state.room_key_backup.last_result,
            Some(RoomKeyBackupOpResult::Imported {
                imported_count: 5,
                total_count: 7,
            })
        );

        state.reduce_backend_event(BackendEvent::LoggedOut);
        assert_eq!(state.forward_state, ForwardMessageState::default());
        assert_eq!(state.public_rooms, PublicRoomDirectoryState::default());
        assert_eq!(state.room_key_backup, RoomKeyBackupState::default());
    }

    #[test]
    fn mark_room_as_read_skips_synthetic_call_and_pin_event_ids() {
        let mut state = AppState::default();
        let room_id = "!dm:matrix.org".to_owned();
        state.reduce_backend_event(BackendEvent::TimelineDiff {
            room_id: room_id.clone(),
            items: vec![
                TimelineEventItem {
                    event_id: "$real_msg_1".to_owned(),
                    room_id: room_id.clone(),
                    sender: "@bob:matrix.org".to_owned(),
                    sender_display_name: Some("Bob".to_owned()),
                    timestamp_ms: 100,
                    formatted_time: "00:00:00".to_owned(),
                    payload: TimelinePayload::Text {
                        body: "hello".to_owned(),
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
                },
                TimelineEventItem {
                    event_id: "$notif99:call".to_owned(),
                    room_id: room_id.clone(),
                    sender: "@bob:matrix.org".to_owned(),
                    sender_display_name: Some("Bob".to_owned()),
                    timestamp_ms: 200,
                    formatted_time: "00:00:01".to_owned(),
                    payload: TimelinePayload::SystemCallNotice {
                        kind: crate::domain::CallNoticeKind::Missed,
                        caller_mxid: "@bob:matrix.org".to_owned(),
                        caller_display_name: Some("Bob".to_owned()),
                        duration_secs: None,
                        notification_event_id: Some("$notif99".to_owned()),
                    },
                    in_reply_to: None,
                    thread_root_id: None,
                    thread_summary: None,
                    reactions: Vec::new(),
                    is_encrypted: true,
                    delivery: DeliveryState::Sent,
                    is_edited: false,
                    latest_edit_ts_ms: None,
                },
            ],
            prepend_history: false,
            has_more_back: Some(false),
        });

        // Passing a synthetic `$...:call` ID explicitly must never leak into BackendEffect::MarkRoomAsRead;
        // it must fall back to the newest real server event (`$real_msg_1`).
        let out_explicit = state.reduce_command(CoreCommand::MarkRoomAsRead {
            room_id: room_id.clone(),
            event_id: Some("$notif99:call".to_owned()),
        });
        assert_eq!(
            out_explicit.effects,
            vec![BackendEffect::MarkRoomAsRead {
                room_id: room_id.clone(),
                event_id: Some("$real_msg_1".to_owned()),
            }]
        );

        // Passing `None` must also skip `$notif99:call` and choose `$real_msg_1`.
        let out_none = state.reduce_command(CoreCommand::MarkRoomAsRead {
            room_id,
            event_id: None,
        });
        assert_eq!(
            out_none.effects,
            vec![BackendEffect::MarkRoomAsRead {
                room_id: "!dm:matrix.org".to_owned(),
                event_id: Some("$real_msg_1".to_owned()),
            }]
        );
    }

    #[test]
    fn group_rooms_and_space_voice_channels_never_generate_call_notices() {
        use super::{build_call_notice_timeline_item, ActiveCallMember, CallNotificationType};
        use crate::domain::CallNoticeKind;

        let mut state = AppState::empty_logged_out();
        state.auth = AuthState::LoggedIn(SessionMeta {
            user_id: "@alice:hs".to_owned(),
            homeserver_url: "https://hs".to_owned(),
            device_id: "ADEV".to_owned(),
            cross_signing_ready: true,
        });
        state.reduce_backend_event(BackendEvent::TopologyUpdated {
            spaces: vec![],
            rooms: vec![
                RoomItem {
                    id: "!group:hs".to_owned(),
                    space_id: "!space:hs".to_owned(),
                    name: "General".to_owned(),
                    topic: String::new(),
                    kind: RoomKind::Text,
                    is_direct: false,
                    dm_peer_mxid: None,
                    is_encrypted: true,
                    is_invited: false,
                    unread_count: 0,
                    active_participants: 0,
                    last_activity_ts: None,
                },
                RoomItem {
                    id: "!voice:hs".to_owned(),
                    space_id: "!space:hs".to_owned(),
                    name: "Voice Lobby".to_owned(),
                    topic: String::new(),
                    kind: RoomKind::Voice,
                    is_direct: false,
                    dm_peer_mxid: None,
                    is_encrypted: true,
                    is_invited: false,
                    unread_count: 0,
                    active_participants: 0,
                    last_activity_ts: None,
                },
            ],
            space_topics: BTreeMap::new(),
            space_unjoined_rooms: BTreeMap::new(),
            dm_peer_statuses: BTreeMap::new(),
        });

        let now = 1_733_200_000_000u64;
        for room_id in ["!group:hs", "!voice:hs"] {
            // 1. Outbound SendCallSummary is rejected cleanly.
            let sum_out = state.reduce_command(CoreCommand::SendCallSummary {
                room_id: room_id.to_owned(),
                duration_secs: 95,
                caller_mxid: "@alice:hs".to_owned(),
            });
            assert!(sum_out.effects.is_empty());

            // 2. Incoming ring -> ExpireIncomingCall clears ring but NEVER inserts Missed call.
            state.reduce_backend_event(BackendEvent::IncomingCallNotification {
                event_id: format!("$ring-exp-{room_id}"),
                room_id: room_id.to_owned(),
                sender: "@bob:hs".to_owned(),
                sender_device_id: Some("BDEV".to_owned()),
                sender_display_name: "Bob".to_owned(),
                notification_type: CallNotificationType::Notify,
                origin_ts_ms: now,
                sender_ts_ms: Some(now),
                lifetime_ms: 60_000,
                now_ms: now,
            });
            state.reduce_command(CoreCommand::ExpireIncomingCall {
                room_id: room_id.to_owned(),
                notification_event_id: format!("$ring-exp-{room_id}"),
            });
            assert!(state.incoming_call.is_none());

            // 3. Incoming ring -> caller leaves call (`RoomCallMembersUpdated` empty) NEVER inserts Missed call.
            state.reduce_backend_event(BackendEvent::IncomingCallNotification {
                event_id: format!("$ring-left-{room_id}"),
                room_id: room_id.to_owned(),
                sender: "@bob:hs".to_owned(),
                sender_device_id: Some("BDEV".to_owned()),
                sender_display_name: "Bob".to_owned(),
                notification_type: CallNotificationType::Notify,
                origin_ts_ms: now + 10_000,
                sender_ts_ms: Some(now + 10_000),
                lifetime_ms: 60_000,
                now_ms: now + 10_000,
            });
            state.reduce_backend_event(BackendEvent::RoomCallMembersUpdated {
                room_id: room_id.to_owned(),
                members: vec![ActiveCallMember {
                    user_id: "@carol:hs".to_owned(),
                    device_id: "CDEV".to_owned(),
                    created_ts_ms: now + 11_000,
                    expires_ms: 60_000,
                    display_name: None,
                    avatar_url: None,
                }],
            });

            // 4. Stale historical IncomingCallNotification replay NEVER inserts Missed call.
            state.reduce_backend_event(BackendEvent::IncomingCallNotification {
                event_id: format!("$ring-stale-{room_id}"),
                room_id: room_id.to_owned(),
                sender: "@bob:hs".to_owned(),
                sender_device_id: None,
                sender_display_name: "Bob".to_owned(),
                notification_type: CallNotificationType::Notify,
                origin_ts_ms: now - 120_000,
                sender_ts_ms: Some(now - 120_000),
                lifetime_ms: 60_000,
                now_ms: now,
            });

            // 5. Inbound Decline & TimelineDiff carrying SystemCallNotice are stripped in non-DMs.
            state.reduce_backend_event(BackendEvent::IncomingCallDeclined {
                event_id: format!("$dec-{room_id}"),
                room_id: room_id.to_owned(),
                sender: "@bob:hs".to_owned(),
                sender_display_name: "Bob".to_owned(),
                notification_event_id: format!("$ring-exp-{room_id}"),
                origin_ts_ms: now + 20_000,
            });
            state.reduce_backend_event(BackendEvent::TimelineDiff {
                room_id: room_id.to_owned(),
                items: vec![build_call_notice_timeline_item(
                    format!("$real-sum-{room_id}"),
                    room_id.to_owned(),
                    "@bob:hs".to_owned(),
                    Some("Bob".to_owned()),
                    now + 30_000,
                    CallNoticeKind::Ended,
                    "@bob:hs".to_owned(),
                    Some("Bob".to_owned()),
                    Some(45),
                    None,
                )],
                prepend_history: false,
                has_more_back: None,
            });

            let call_notices: usize = state
                .timelines
                .get(room_id)
                .map(|tl| {
                    tl.items
                        .iter()
                        .filter(|it| matches!(it.payload, TimelinePayload::SystemCallNotice { .. }))
                        .count()
                })
                .unwrap_or(0);
            assert_eq!(
                call_notices, 0,
                "non-DM room `{room_id}` must never contain call notices"
            );
        }
    }

    #[test]
    fn dm_call_notices_deduplicate_never_mark_answered_as_missed_and_stay_stable_across_sync() {
        use super::{
            build_call_notice_timeline_item, format_utc_hms_ms, ActiveCallMember,
            CallNotificationType,
        };
        use crate::domain::CallNoticeKind;

        let mut state = AppState::empty_logged_out();
        state.auth = AuthState::LoggedIn(SessionMeta {
            user_id: "@alice:hs".to_owned(),
            homeserver_url: "https://hs".to_owned(),
            device_id: "ADEV".to_owned(),
            cross_signing_ready: true,
        });
        state.reduce_backend_event(BackendEvent::TopologyUpdated {
            spaces: vec![],
            rooms: vec![RoomItem {
                id: "!dm:hs".to_owned(),
                space_id: SYNTHETIC_DM_SPACE_ID.to_owned(),
                name: "Bob".to_owned(),
                topic: String::new(),
                kind: RoomKind::Text,
                is_direct: true,
                dm_peer_mxid: Some("@bob:hs".to_owned()),
                is_encrypted: true,
                is_invited: false,
                unread_count: 0,
                active_participants: 0,
                last_activity_ts: None,
            }],
            space_topics: BTreeMap::new(),
            space_unjoined_rooms: BTreeMap::new(),
            dm_peer_statuses: BTreeMap::new(),
        });

        let t0 = 1_733_300_000_000u64;

        // 1. Answered call: local user joins via RoomCallMembersUpdated -> never marked missed,
        //    even if a stale replay of the same notification arrives later during sync.
        state.reduce_backend_event(BackendEvent::IncomingCallNotification {
            event_id: "$ring-answered".to_owned(),
            room_id: "!dm:hs".to_owned(),
            sender: "@bob:hs".to_owned(),
            sender_device_id: Some("BDEV".to_owned()),
            sender_display_name: "Bob".to_owned(),
            notification_type: CallNotificationType::Ring,
            origin_ts_ms: t0,
            sender_ts_ms: Some(t0),
            lifetime_ms: 60_000,
            now_ms: t0 + 1_000,
        });
        state.reduce_backend_event(BackendEvent::RoomCallMembersUpdated {
            room_id: "!dm:hs".to_owned(),
            members: vec![
                ActiveCallMember {
                    user_id: "@bob:hs".to_owned(),
                    device_id: "BDEV".to_owned(),
                    created_ts_ms: t0,
                    expires_ms: 60_000,
                    display_name: None,
                    avatar_url: None,
                },
                ActiveCallMember {
                    user_id: "@alice:hs".to_owned(),
                    device_id: "ADEV".to_owned(),
                    created_ts_ms: t0 + 3_000,
                    expires_ms: 60_000,
                    display_name: None,
                    avatar_url: None,
                },
            ],
        });
        // Stale replay of "$ring-answered" after expiry must be a strict noop.
        let replay = state.reduce_backend_event(BackendEvent::IncomingCallNotification {
            event_id: "$ring-answered".to_owned(),
            room_id: "!dm:hs".to_owned(),
            sender: "@bob:hs".to_owned(),
            sender_device_id: Some("BDEV".to_owned()),
            sender_display_name: "Bob".to_owned(),
            notification_type: CallNotificationType::Ring,
            origin_ts_ms: t0,
            sender_ts_ms: Some(t0),
            lifetime_ms: 60_000,
            now_ms: t0 + 120_000,
        });
        assert!(!replay.state_changed);
        assert!(state
            .timelines
            .get("!dm:hs")
            .is_none_or(|tl| tl.items.is_empty()));

        // 2. Real persisted Matrix `Call ended` (20-minute call!) supersedes any transient
        //    synthetic `:call` Missed notice for that call without duplication.
        let call2_start = t0 + 200_000;
        let call2_end = call2_start + 1_200_000; // 20 minutes later
        state.reduce_backend_event(BackendEvent::TimelineDiff {
            room_id: "!dm:hs".to_owned(),
            items: vec![build_call_notice_timeline_item(
                "$ring-long:call".to_owned(),
                "!dm:hs".to_owned(),
                "@bob:hs".to_owned(),
                Some("Bob".to_owned()),
                call2_start,
                CallNoticeKind::Missed,
                "@bob:hs".to_owned(),
                Some("Bob".to_owned()),
                None,
                Some("$ring-long".to_owned()),
            )],
            prepend_history: false,
            has_more_back: None,
        });
        state.reduce_backend_event(BackendEvent::TimelineDiff {
            room_id: "!dm:hs".to_owned(),
            items: vec![build_call_notice_timeline_item(
                "$real-ended-long".to_owned(),
                "!dm:hs".to_owned(),
                "@alice:hs".to_owned(),
                Some("Alice".to_owned()),
                call2_end,
                CallNoticeKind::Ended,
                "@bob:hs".to_owned(),
                Some("Bob".to_owned()),
                Some(1_200),
                None,
            )],
            prepend_history: false,
            has_more_back: None,
        });
        let tl = &state.timelines["!dm:hs"];
        assert_eq!(tl.items.len(), 1);
        assert_eq!(tl.items[0].event_id, "$real-ended-long");
        assert!(matches!(
            tl.items[0].payload,
            TimelinePayload::SystemCallNotice {
                kind: CallNoticeKind::Ended,
                duration_secs: Some(1_200),
                ..
            }
        ));

        // 3. Genuine missed call uses canonical `origin_ts_ms`, stays chronologically ordered
        //    with text messages, and does NOT duplicate or jump on repeated sync/backfill refreshes.
        let miss_ts = call2_end + 100_000;
        let msg_after_ts = miss_ts + 10_000;
        state.reduce_backend_event(BackendEvent::TimelineDiff {
            room_id: "!dm:hs".to_owned(),
            items: vec![TimelineEventItem {
                event_id: "$msg-after".to_owned(),
                room_id: "!dm:hs".to_owned(),
                sender: "@bob:hs".to_owned(),
                sender_display_name: Some("Bob".to_owned()),
                timestamp_ms: msg_after_ts,
                formatted_time: format_utc_hms_ms(msg_after_ts),
                payload: TimelinePayload::Text {
                    body: "call me back".to_owned(),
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
            }],
            prepend_history: false,
            has_more_back: None,
        });
        state.reduce_backend_event(BackendEvent::IncomingCallNotification {
            event_id: "$ring-genuine-miss".to_owned(),
            room_id: "!dm:hs".to_owned(),
            sender: "@bob:hs".to_owned(),
            sender_device_id: Some("BDEV".to_owned()),
            sender_display_name: "Bob".to_owned(),
            notification_type: CallNotificationType::Ring,
            origin_ts_ms: miss_ts,
            sender_ts_ms: Some(miss_ts),
            lifetime_ms: 60_000,
            now_ms: miss_ts + 2_000,
        });
        state.reduce_command(CoreCommand::ExpireIncomingCall {
            room_id: "!dm:hs".to_owned(),
            notification_event_id: "$ring-genuine-miss".to_owned(),
        });

        let expected_order = vec!["$real-ended-long", "$ring-genuine-miss:call", "$msg-after"];
        let actual_ids = |s: &AppState| -> Vec<String> {
            s.timelines["!dm:hs"]
                .items
                .iter()
                .map(|it| it.event_id.clone())
                .collect()
        };
        assert_eq!(actual_ids(&state), expected_order);
        assert_eq!(state.timelines["!dm:hs"].items[1].timestamp_ms, miss_ts);

        // Simulated Sliding Sync / backfill refresh re-delivering the exact same synthetic notice
        // keeps order, count, and timestamp 100% stable.
        state.reduce_backend_event(BackendEvent::TimelineDiff {
            room_id: "!dm:hs".to_owned(),
            items: vec![build_call_notice_timeline_item(
                "$ring-genuine-miss:call".to_owned(),
                "!dm:hs".to_owned(),
                "@bob:hs".to_owned(),
                Some("Bob".to_owned()),
                miss_ts,
                CallNoticeKind::Missed,
                "@bob:hs".to_owned(),
                Some("Bob".to_owned()),
                None,
                Some("$ring-genuine-miss".to_owned()),
            )],
            prepend_history: true,
            has_more_back: Some(false),
        });
        assert_eq!(actual_ids(&state), expected_order);
        assert_eq!(state.timelines["!dm:hs"].items[1].timestamp_ms, miss_ts);
    }
}
