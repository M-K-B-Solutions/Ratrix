//! `matrix-sdk` (`0.20`) + `vodozemac` + encrypted SQLite implementation of [`MatrixBackend`].

use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque},
    io::Read as _,
    path::{Path, PathBuf},
    pin::pin,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc, Mutex as StdMutex,
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use futures_util::StreamExt;
use matrix_sdk::{
    attachment::{
        AttachmentConfig, AttachmentInfo, BaseAudioInfo, BaseFileInfo, BaseImageInfo, BaseVideoInfo,
    },
    authentication::{
        matrix::MatrixSession,
        oauth::{
            registration::{ApplicationType, ClientMetadata, Localized, OAuthGrantType},
            ClientId, ClientRegistrationData, CsrfToken, OAuthSession, UserSession,
        },
    },
    config::SyncSettings,
    cross_process_lock::CrossProcessLockConfig,
    deserialized_responses::{RawAnySyncOrStrippedState, SyncOrStrippedState},
    encryption::{
        recovery::RecoveryState as SdkRecoveryState,
        verification::{
            SasState, SasVerification, Verification, VerificationRequest, VerificationRequestState,
        },
        BackupDownloadStrategy, EncryptionSettings, VerificationState,
    },
    media::{MediaEventContent, MediaFormat, MediaRequestParameters},
    notification_settings::{
        IsEncrypted, IsOneToOne, RoomNotificationMode as SdkRoomNotificationMode,
    },
    reqwest::Url,
    room::{
        edit::EditedContent,
        reply::{EnforceThread, Reply},
        MessagesOptions, Room,
    },
    ruma::{
        api::{
            client::{
                directory::get_public_rooms_filtered::v3 as public_rooms_v3,
                discovery::get_authorization_server_metadata::v1::{
                    AuthorizationServerMetadata, Prompt as OAuthPrompt,
                },
                receipt::create_receipt::v3::ReceiptType as CreateReceiptType,
                room::create_room::{
                    v3::{CreationContent, Request as CreateRoomApiRequest, RoomPreset},
                    RoomPowerLevelsContentOverride,
                },
                search::search_events::v3 as search_events_v3,
                session::get_login_types::v3::LoginType,
                space::get_hierarchy::v1 as space_hierarchy_v1,
                state::get_state_event_for_key::v3 as get_state_event_for_key_v3,
                sync::sync_events::msc4186 as sliding_sync_v5,
                typing::create_typing_event::v3 as create_typing_event_v3,
                uiaa,
            },
            error::ErrorKind,
            SupportedVersions,
        },
        directory::{Filter as PublicRoomsFilter, PublicRoomsChunk},
        events::{
            direct::{DirectEvent, DirectEventContent},
            fully_read::FullyReadEventContent,
            ignored_user_list::IgnoredUserListEventContent,
            key::verification::{
                request::ToDeviceKeyVerificationRequestEvent,
                start::{OriginalSyncKeyVerificationStartEvent, ToDeviceKeyVerificationStartEvent},
                VerificationMethod,
            },
            presence::PresenceEvent,
            reaction::{OriginalSyncReactionEvent, ReactionEventContent, SyncReactionEvent},
            receipt::{ReceiptEventContent, ReceiptThread, ReceiptType},
            relation::{Annotation, Thread},
            room::{
                canonical_alias::RoomCanonicalAliasEventContent,
                encrypted::OriginalSyncRoomEncryptedEvent,
                encryption::RoomEncryptionEventContent,
                guest_access::{GuestAccess, RoomGuestAccessEventContent},
                history_visibility::{HistoryVisibility, RoomHistoryVisibilityEventContent},
                join_rules::{AllowRule, JoinRule, RoomJoinRulesEventContent},
                member::{MembershipState, OriginalSyncRoomMemberEvent},
                message::{
                    AddMentions, MessageFormat, MessageType, OriginalSyncRoomMessageEvent,
                    Relation, ReplyWithinThread, RoomMessageEvent, RoomMessageEventContent,
                    RoomMessageEventContentWithoutRelation, SyncRoomMessageEvent,
                },
                pinned_events::{OriginalSyncRoomPinnedEventsEvent, RoomPinnedEventsEventContent},
                power_levels::{
                    RoomPowerLevels, RoomPowerLevelsEventContent, RoomPowerLevelsSource,
                    UserPowerLevel,
                },
                redaction::{OriginalSyncRoomRedactionEvent, SyncRoomRedactionEvent},
                server_acl::RoomServerAclEventContent,
                ImageInfo, MediaSource,
            },
            space::{child::SpaceChildEventContent, parent::SpaceParentEventContent},
            sticker::{
                OriginalSyncStickerEvent, StickerEventContent, StickerMediaSource, SyncStickerEvent,
            },
            typing::TypingEventContent,
            AnyGlobalAccountDataEvent, AnyGlobalAccountDataEventContent, AnyInitialStateEvent,
            AnyMessageLikeEvent, AnySyncMessageLikeEvent, AnySyncStateEvent, AnySyncTimelineEvent,
            AnyTimelineEvent, GlobalAccountDataEventType, InitialStateEvent, Mentions,
            StateEventType, SyncEphemeralRoomEvent, TimelineEventType,
        },
        presence::PresenceState,
        room::{JoinRuleKind, JoinRuleSummary, RoomType},
        serde::Raw,
        DirectUserIdentifier, EventId, Int, MxcUri, OwnedDeviceId, OwnedEventId, OwnedRoomAliasId,
        OwnedRoomId, OwnedServerName, OwnedUserId, RoomAliasId, RoomId, RoomOrAliasId,
        RoomVersionId, ServerName, SpaceChildOrder, TransactionId, UInt, UserId,
    },
    sliding_sync::{
        SlidingSyncList, SlidingSyncMode, Version as SlidingSyncVersion,
        VersionBuilder as SlidingSyncVersionBuilder,
    },
    utils::UrlOrQuery,
    AuthApi, AuthSession, Client, EncryptionState, RoomMemberships, RoomState, SessionChange,
    SessionMeta as SdkSessionMeta, SessionTokens, SqliteStoreConfig,
};
use mime::Mime;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::{watch, Notify, RwLock, Semaphore},
    task::{AbortHandle, JoinHandle, JoinSet},
};

use crate::{
    backend::{
        compute_account_device_verified, compute_own_device_verified, BackendError,
        CreateRoomRequest, CreateSpaceChannelRequest, DownloadedAttachment, EditMessageRequest,
        LoginConfig, MatrixBackend, OAuthLoginConfig, PaginatedBatch, RestoreConfig,
        SendAttachmentRequest, SendMessageRequest, SendStickerRequest, SendVoiceNoteRequest,
    },
    cache::MAX_PUBLIC_SINGLE_ASSET_BYTES,
    domain::{
        apply_power_levels_policy_update, body_contains_room_mention, build_forwarded_text_payload,
        can_user_pin_events, classify_media_forward_strategy, classify_member_role,
        compute_call_moderation_power_levels, compute_room_settings_permissions,
        compute_space_settings_permissions, diff_pinned_events,
        enforce_private_key_file_permissions, extract_mentioned_user_ids,
        format_call_duration_mm_ss, format_display_label, is_presence_api_disabled_error,
        is_privileged_creator_power_level, map_matrix_peer_presence, normalize_public_rooms_server,
        normalize_user_search_query, parse_matrix_join_target, parse_ratrix_presence_json,
        resolve_matrix_presence_target, serialize_ratrix_presence_json,
        should_publish_offline_on_shutdown, sort_account_devices, sort_banned_members,
        sort_knocked_members, sort_room_members, validate_assignable_power_level,
        validate_join_rule_for_room_version, validate_matrix_user_id, validate_room_alias,
        validate_room_key_export_request, validate_room_key_import_request,
        validate_room_server_acl, validate_space_avatar_bytes, validate_space_invite_list,
        AccountDeviceItem, AccountProfileSnapshot, ActiveVerificationState, AttachmentMeta,
        BannedMemberItem, BulkRedactReport, CallNoticeKind, CallPowerLevelModerationAction,
        DeliveryState, DmPeerStatus, HomeserverAuthDiscovery, KnockedMemberItem, PendingInvite,
        PinnedMessageItem, PublicRoomDirectoryPage, PublicRoomEntry, RecoveryState,
        RecoveryStateKind, RecoveryStatusSnapshot, RedactedSecret, ReplyPreview, RoomAliasAction,
        RoomHistoryVisibility, RoomItem, RoomJoinRuleMode, RoomKind, RoomMemberItem,
        RoomMemberMembership, RoomMembersSnapshot, RoomNotificationMode, RoomPinnedSnapshot,
        RoomPowerLevelsPolicy, RoomPowerLevelsPolicyUpdate, RoomSearchResult, RoomSearchSource,
        RoomServerAcl, RoomSettingsSnapshot, SasEmoji, SecretString, SelectableUserStatus,
        SessionMeta, SpaceCascadeFailure, SpaceCascadeReport, SpaceChannelAccess, SpaceChildInfo,
        SpaceChildPreview, SpaceItem, SpaceModerationAction, SpaceSettingsSnapshot, StickerMeta,
        SyncLifecycle, TimelineEventItem, TimelinePayload, TypingUser, UserSearchResult,
        VerificationPhase, DEFAULT_PUBLIC_ROOMS_LIMIT, DEFAULT_USER_SEARCH_LIMIT,
        MAX_BULK_REDACT_LIMIT, MAX_SPACE_AVATAR_BYTES, MAX_USER_SEARCH_LIMIT,
        MSC3026_BUSY_PRESENCE_FEATURE, RATRIX_PRESENCE_EVENT_TYPE, SYNTHETIC_DM_SPACE_ID,
    },
    image_pack::{
        extract_html_inline_emotes, parse_account_pack_rooms_json, parse_image_pack_json,
        serialize_image_pack_json, validate_mxc_uri, ImagePack,
    },
    markdown::{render_safe_matrix_html_with_mentions, strip_matrix_reply_fallback},
    oauth_callback::{
        build_monochrome_callback_html_response, build_plain_http_status_response,
        build_registered_loopback_uri, build_runtime_loopback_uri, is_browser_blocked_port,
        oauth_state_matches, parse_http_callback_request, resolve_oauth_client_uri,
        CallbackOutcome, CallbackParseResult, MAX_CALLBACK_REQUEST_BYTES, OAUTH_CLIENT_NAME,
    },
    pagination::{
        compute_next_cursor, is_server_context_event_id, page_has_items_older_than_anchor,
        plan_backfill_start, resolve_fallback_backfill_token, run_backfill_page_loop,
        BackfillAnchor, BackfillStartPlan, BoundedBackPaginationCursors, RawBackfillPage,
        MAX_CONSECUTIVE_EMPTY_BACKFILL_PAGES,
    },
    protocol::BackendEvent,
    session_envelope::{
        read_encrypted_session_file, PersistedAuthSession, PersistedSessionMeta,
        PersistedSessionTokens, SessionEnvelopeV2, SessionPersistenceGuard,
        SESSION_ENVELOPE_FILENAME,
    },
    soundboard_pack::{
        parse_account_soundboard_rooms_json, parse_soundboard_pack_json,
        serialize_soundboard_pack_json, sniff_audio_mime, SoundboardPack,
        ACCOUNT_SOUNDBOARD_ROOMS_EVENT_TYPE, ROOM_SOUNDBOARD_EVENT_TYPE,
    },
    space_order::{
        compare_space_child_order, compute_reorder_updates, next_append_order_key,
        sort_topology_rooms_by_space_order, SpaceOrderEntry,
    },
    state::{
        build_call_notice_timeline_item, deduplicate_active_call_members,
        deduplicate_active_call_users_unfiltered, persisted_ended_covers_call_notice,
        ActiveCallMember, ActiveCallMemberCandidate, CallNotificationType,
        INCOMING_CALL_DEFAULT_LIFETIME_MS, LEGACY_CALL_NOTIFY_EVENT_TYPE,
        MSC4075_RTC_NOTIFICATION_EVENT_TYPE, MSC4310_RTC_DECLINE_EVENT_TYPE,
        RATRIX_CALL_SUMMARY_FIELD, STABLE_RTC_DECLINE_EVENT_TYPE,
        STABLE_RTC_NOTIFICATION_EVENT_TYPE,
    },
};

const CALL_MEMBER_MSC3401_EVENT_TYPE: &str = "org.matrix.msc3401.call.member";
const CALL_MEMBER_STABLE_EVENT_TYPE: &str = "m.call.member";
const RTC_MEMBER_EVENT_TYPE: &str = "m.rtc.member";
const MSC4143_RTC_MEMBER_EVENT_TYPE: &str = "org.matrix.msc4143.rtc.member";
const DEFAULT_CALL_MEMBER_EXPIRES_MS: u64 = 14_400_000;
const FALLBACK_CALL_MEMBER_TTL_MS: u64 = 120_000;
const DEFAULT_MATRIX_RTC_SLOT_ID: &str = "m.call";
const PRE_FANOUT_REFRESH_GATE_TIMEOUT: Duration = Duration::from_secs(5);

#[inline]
fn compute_call_member_expires_at_ms(
    origin_ts_ms: u64,
    client_created_ts_ms: Option<u64>,
    expires_ms: u64,
) -> u64 {
    let expiry_base_ms = match (origin_ts_ms, client_created_ts_ms) {
        (o, Some(c)) if o > 0 && c > 0 => c.min(o),
        (o, _) if o > 0 => o,
        (_, Some(c)) => c,
        _ => 0,
    };
    let spec_deadline_ms = expiry_base_ms.saturating_add(expires_ms);
    let origin_floor_ms = if origin_ts_ms > 0 {
        origin_ts_ms.saturating_add(expires_ms.min(FALLBACK_CALL_MEMBER_TTL_MS))
    } else {
        0
    };
    spec_deadline_ms.max(origin_floor_ms)
}

#[inline]
fn persisted_auth_has_refresh_token(auth: &PersistedAuthSession) -> bool {
    match auth {
        PersistedAuthSession::Matrix { tokens, .. }
        | PersistedAuthSession::OAuth { tokens, .. } => tokens
            .refresh_token
            .as_deref()
            .is_some_and(|t| !t.trim().is_empty()),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PreFanoutRefreshGateOutcome {
    SkippedNoRefreshToken,
    Validated,
    TimedOut,
    TransientError,
}

async fn run_pre_fanout_refresh_gate<F, Fut, T, E>(
    has_refresh_token: bool,
    timeout: Duration,
    probe: F,
) -> PreFanoutRefreshGateOutcome
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = Result<T, E>>,
    E: std::fmt::Display,
{
    if !has_refresh_token {
        return PreFanoutRefreshGateOutcome::SkippedNoRefreshToken;
    }
    match tokio::time::timeout(timeout, probe()).await {
        Ok(Ok(_)) => {
            tracing::debug!("Pre-fanout session refresh gate succeeded");
            PreFanoutRefreshGateOutcome::Validated
        }
        Ok(Err(err)) => {
            tracing::warn!(
                %err,
                "Pre-fanout session refresh gate returned non-fatal error; continuing session startup"
            );
            PreFanoutRefreshGateOutcome::TransientError
        }
        Err(_) => {
            tracing::warn!(
                timeout_secs = timeout.as_secs(),
                "Pre-fanout session refresh gate timed out; continuing session startup"
            );
            PreFanoutRefreshGateOutcome::TimedOut
        }
    }
}

#[inline]
fn is_call_member_state_event_type(ev_type: &str) -> bool {
    matches!(
        ev_type,
        CALL_MEMBER_MSC3401_EVENT_TYPE
            | CALL_MEMBER_STABLE_EVENT_TYPE
            | RTC_MEMBER_EVENT_TYPE
            | MSC4143_RTC_MEMBER_EVENT_TYPE
    )
}

const VOICE_ROOM_CUSTOM_TYPE: &str = "org.matrix.msc3417.call";
const SYNC_SHUTDOWN_GRACE_SECS: u64 = 3;
const MAX_CACHED_UTD_EVENTS: usize = 512;
const MAX_KNOWN_CALL_MEMBER_EVENTS: usize = 1024;
const MAX_EMITTED_ROOM_POWER_LEVELS: usize = 2048;
const OAUTH_LOGIN_TIMEOUT_SECS: u64 = 300;
const MAX_CONCURRENT_OAUTH_CALLBACK_CONNS: usize = 16;
const PUBLIC_MEDIA_DOWNLOAD_TIMEOUT_SECS: u64 = 15;
const SPACE_HIERARCHY_CACHE_TTL_SECS: u64 = 30;
const SPACE_HIERARCHY_ERROR_COOLDOWN_SECS: u64 = 10;
const TYPING_DEBOUNCE_WINDOW: Duration = Duration::from_secs(4);
const TYPING_SERVER_TTL: Duration = Duration::from_secs(30);
const MAX_RECEIPT_EVENTS_PER_ROOM: usize = 64;
const TOPOLOGY_BURST_MIN_INTERVAL: Duration = Duration::from_millis(150);
const MAX_MEMBER_DISPLAY_NAME_CACHE_ENTRIES: usize = 2048;
const POSITIVE_DISPLAY_NAME_TTL: Duration = Duration::from_secs(300);
const NEGATIVE_DISPLAY_NAME_TTL: Duration = Duration::from_secs(60);
const UTD_RETRY_MAX_ATTEMPTS: u8 = 3;
const UTD_RETRY_BACKOFFS: [Duration; 3] = [
    Duration::from_secs(2),
    Duration::from_secs(8),
    Duration::from_secs(30),
];
const UTD_RETRY_TRACKER_MAX_ENTRIES: usize = 512;
const BACKUP_KEY_NEGATIVE_CACHE_MAX_ENTRIES: usize = 512;
const BACKUP_KEY_FETCH_MAX_CONCURRENCY: usize = 2;
const BACKUP_KEY_429_DEFAULT_COOLDOWN: Duration = Duration::from_secs(10);
const BACKUP_KEY_429_MAX_COOLDOWN: Duration = Duration::from_secs(60);
const MAX_CACHED_MEDIA_SOURCES: usize = 4096;
const MAX_SPACE_HIERARCHY_CACHE_ENTRIES: usize = 256;
const SQLITE_POOL_MAX_SIZE: usize = 4;
const SQLITE_CACHE_SIZE_BYTES: u32 = 500_000;
const SQLITE_JOURNAL_SIZE_LIMIT_BYTES: u32 = 2_000_000;

#[inline]
fn current_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

#[inline]
fn is_voice_room_type(room_type: Option<&RoomType>) -> bool {
    room_type.is_some_and(|rt| rt.as_str() == VOICE_ROOM_CUSTOM_TYPE)
}

/// Returns `true` only when `room` is a joined 1:1 Direct Message room (never a Space,
/// group room, or Space voice channel).
async fn is_direct_dm_room(room: &Room) -> bool {
    room.state() == RoomState::Joined
        && !room.is_space()
        && !is_voice_room_type(room.room_type().as_ref())
        && room.is_direct().await.unwrap_or(false)
}

fn build_typing_request(
    user_id: OwnedUserId,
    room_id: OwnedRoomId,
    typing: bool,
) -> create_typing_event_v3::Request {
    let state = if typing {
        create_typing_event_v3::Typing::Yes(create_typing_event_v3::TypingInfo::new(
            TYPING_SERVER_TTL,
        ))
    } else {
        create_typing_event_v3::Typing::No
    };
    create_typing_event_v3::Request::new(user_id, room_id, state)
}

#[inline]
fn lock_maps(maps: &StdMutex<SdkRuntimeMaps>) -> std::sync::MutexGuard<'_, SdkRuntimeMaps> {
    maps.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Never auto-bootstrap cross-signing on background login/sync: a new device logging into an
/// existing account must never race or overwrite the user's server-side cross-signing identity.
/// Cross-signing is bootstrapped explicitly (and only when absent on the server) inside
/// `enable_recovery` / `bootstrap_cross_signing`.
///
/// Uses `BackupDownloadStrategy::Manual` so all Megolm key backup downloads are strictly routed
/// through Ratrix's deduplicated, concurrency-capped (`<= 2`), negative-cached, active-room
/// `BackupKeyFetchCoordinator` instead of firing uncontrolled concurrent HTTP bursts during sync.
#[inline]
fn ratrix_encryption_settings() -> EncryptionSettings {
    EncryptionSettings {
        auto_enable_cross_signing: false,
        auto_enable_backups: true,
        backup_download_strategy: BackupDownloadStrategy::Manual,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BackupKeyFetchOutcome {
    Downloaded,
    BackupsNotEnabled,
    NotFound,
    CachedNotFound,
    RateLimited(Duration),
    TransientError,
}

fn is_backup_key_not_found_detail(is_not_found_kind: bool, detail: &str) -> bool {
    if is_not_found_kind {
        return true;
    }
    let lower = detail.to_ascii_lowercase();
    lower.contains("m_not_found")
        || lower.contains("no room_keys found")
        || lower.contains("404 not found")
}

fn is_backup_key_not_found_error(err: &matrix_sdk::Error) -> bool {
    let is_not_found_kind = matches!(err.client_api_error_kind(), Some(ErrorKind::NotFound));
    is_backup_key_not_found_detail(is_not_found_kind, &err.to_string())
}

fn extract_backup_rate_limit_cooldown(err: &matrix_sdk::Error) -> Option<Duration> {
    if let Some(ErrorKind::LimitExceeded(data)) = err.client_api_error_kind() {
        let dur = match &data.retry_after {
            Some(matrix_sdk::ruma::api::error::RetryAfter::Delay(d)) => *d,
            Some(matrix_sdk::ruma::api::error::RetryAfter::DateTime(ts)) => ts
                .duration_since(SystemTime::now())
                .unwrap_or(BACKUP_KEY_429_DEFAULT_COOLDOWN),
            None => BACKUP_KEY_429_DEFAULT_COOLDOWN,
        };
        return Some(dur.clamp(Duration::from_secs(1), BACKUP_KEY_429_MAX_COOLDOWN));
    }
    let msg = err.to_string();
    if msg.contains("M_LIMIT_EXCEEDED") || msg.contains("429") || msg.contains("Too Many Requests")
    {
        return Some(BACKUP_KEY_429_DEFAULT_COOLDOWN);
    }
    None
}

#[derive(Default)]
struct BackupKeyCoordinatorState {
    in_flight: HashMap<(String, String), watch::Sender<Option<BackupKeyFetchOutcome>>>,
    not_found_cache: HashSet<(String, String)>,
    not_found_order: VecDeque<(String, String)>,
    rate_limited_until: Option<Instant>,
}

/// Session-scoped coordinator for `GET /_matrix/client/v3/room_keys/keys/{room}/{session}`.
///
/// Enforces:
/// 1. Strict singleflight deduplication by `(room_id, session_id)` (zero duplicate concurrent HTTP).
/// 2. Bounded FIFO negative cache (`<= 512` entries) for `404 NotFound` / `"No room_keys found"`,
///    cleared on logout, 4S recovery, or manual room-key import.
/// 3. Concurrency cap (`<= 2` simultaneous fetches) and automatic `429` cooldown pacing.
struct BackupKeyFetchCoordinator {
    state: Arc<StdMutex<BackupKeyCoordinatorState>>,
    semaphore: Arc<Semaphore>,
    max_negative_entries: usize,
}

impl Default for BackupKeyFetchCoordinator {
    fn default() -> Self {
        Self::new(
            BACKUP_KEY_NEGATIVE_CACHE_MAX_ENTRIES,
            BACKUP_KEY_FETCH_MAX_CONCURRENCY,
        )
    }
}

enum BackupKeyFlightSlot {
    Leader(BackupKeyInFlightGuard),
    Follower(watch::Receiver<Option<BackupKeyFetchOutcome>>),
}

struct BackupKeyInFlightGuard {
    state: Arc<StdMutex<BackupKeyCoordinatorState>>,
    key: (String, String),
    tx: Option<watch::Sender<Option<BackupKeyFetchOutcome>>>,
    max_negative_entries: usize,
    registered: bool,
}

impl BackupKeyInFlightGuard {
    fn finish(mut self, outcome: BackupKeyFetchOutcome) -> BackupKeyFetchOutcome {
        {
            let mut st = self.state.lock().unwrap_or_else(|p| p.into_inner());
            if self.registered {
                st.in_flight.remove(&self.key);
                self.registered = false;
            }
            match outcome {
                BackupKeyFetchOutcome::NotFound => {
                    if !st.not_found_cache.contains(&self.key) {
                        while st.not_found_order.len() >= self.max_negative_entries {
                            if let Some(evicted) = st.not_found_order.pop_front() {
                                st.not_found_cache.remove(&evicted);
                            }
                        }
                        st.not_found_order.push_back(self.key.clone());
                        st.not_found_cache.insert(self.key.clone());
                    }
                }
                BackupKeyFetchOutcome::Downloaded => {
                    if st.not_found_cache.remove(&self.key) {
                        st.not_found_order.retain(|k| k != &self.key);
                    }
                }
                BackupKeyFetchOutcome::RateLimited(dur) => {
                    let until = Instant::now() + dur;
                    st.rate_limited_until = Some(
                        st.rate_limited_until
                            .map(|prev| prev.max(until))
                            .unwrap_or(until),
                    );
                }
                BackupKeyFetchOutcome::BackupsNotEnabled
                | BackupKeyFetchOutcome::CachedNotFound
                | BackupKeyFetchOutcome::TransientError => {}
            }
        }
        if let Some(tx) = self.tx.take() {
            let _ = tx.send(Some(outcome));
        }
        outcome
    }
}

impl Drop for BackupKeyInFlightGuard {
    fn drop(&mut self) {
        if self.registered {
            self.state
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .in_flight
                .remove(&self.key);
            self.registered = false;
        }
    }
}

impl BackupKeyFetchCoordinator {
    fn new(max_negative_entries: usize, max_concurrency: usize) -> Self {
        Self {
            state: Arc::new(StdMutex::new(BackupKeyCoordinatorState::default())),
            semaphore: Arc::new(Semaphore::new(max_concurrency.max(1))),
            max_negative_entries: max_negative_entries.max(1),
        }
    }

    fn is_negatively_cached(&self, room_id: &str, session_id: &str) -> bool {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .not_found_cache
            .contains(&(room_id.to_owned(), session_id.to_owned()))
    }

    fn is_rate_limited_now(&self) -> bool {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .rate_limited_until
            .is_some_and(|until| Instant::now() < until)
    }

    fn record_rate_limit(&self, dur: Duration) {
        let mut st = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let until = Instant::now() + dur;
        st.rate_limited_until = Some(
            st.rate_limited_until
                .map(|prev| prev.max(until))
                .unwrap_or(until),
        );
    }

    fn clear_negative_cache(&self) {
        let mut st = self.state.lock().unwrap_or_else(|p| p.into_inner());
        st.not_found_cache.clear();
        st.not_found_order.clear();
        st.rate_limited_until = None;
    }

    #[cfg(test)]
    fn negative_cache_len(&self) -> usize {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .not_found_cache
            .len()
    }

    async fn fetch_room_key<F, Fut>(
        &self,
        room_id: &str,
        session_id: &str,
        bypass_negative_cache: bool,
        fetcher: F,
    ) -> BackupKeyFetchOutcome
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = BackupKeyFetchOutcome>,
    {
        let key = (room_id.to_owned(), session_id.to_owned());
        let slot = {
            let mut st = self.state.lock().unwrap_or_else(|p| p.into_inner());
            if !bypass_negative_cache && st.not_found_cache.contains(&key) {
                return BackupKeyFetchOutcome::CachedNotFound;
            }
            if !bypass_negative_cache {
                if let Some(until) = st.rate_limited_until {
                    let now = Instant::now();
                    if now < until {
                        return BackupKeyFetchOutcome::RateLimited(
                            until.saturating_duration_since(now),
                        );
                    }
                    st.rate_limited_until = None;
                }
            }
            if let Some(existing_tx) = st.in_flight.get(&key) {
                BackupKeyFlightSlot::Follower(existing_tx.subscribe())
            } else {
                let (tx, _rx) = watch::channel(None);
                st.in_flight.insert(key.clone(), tx.clone());
                BackupKeyFlightSlot::Leader(BackupKeyInFlightGuard {
                    state: Arc::clone(&self.state),
                    key,
                    tx: Some(tx),
                    max_negative_entries: self.max_negative_entries,
                    registered: true,
                })
            }
        };

        match slot {
            BackupKeyFlightSlot::Leader(guard) => {
                let Ok(_permit) = self.semaphore.acquire().await else {
                    return guard.finish(BackupKeyFetchOutcome::TransientError);
                };
                if !bypass_negative_cache {
                    let active_cooldown = {
                        let st = self.state.lock().unwrap_or_else(|p| p.into_inner());
                        st.rate_limited_until.and_then(|until| {
                            let now = Instant::now();
                            (now < until).then(|| until.saturating_duration_since(now))
                        })
                    };
                    if let Some(rem) = active_cooldown {
                        return guard.finish(BackupKeyFetchOutcome::RateLimited(rem));
                    }
                }
                let outcome = fetcher().await;
                guard.finish(outcome)
            }
            BackupKeyFlightSlot::Follower(mut rx) => loop {
                if let Some(outcome) = *rx.borrow() {
                    return outcome;
                }
                if rx.changed().await.is_err() {
                    return BackupKeyFetchOutcome::TransientError;
                }
            },
        }
    }
}

async fn download_backup_room_key_coordinated(
    client: &Client,
    coordinator: &BackupKeyFetchCoordinator,
    room_id: &RoomId,
    session_id: &str,
    bypass_negative_cache: bool,
) -> BackupKeyFetchOutcome {
    let rid_str = room_id.to_string();
    let sid_owned = session_id.to_owned();
    let client = client.clone();
    let room_id_owned = room_id.to_owned();
    coordinator
        .fetch_room_key(&rid_str, session_id, bypass_negative_cache, move || async move {
            match client
                .encryption()
                .backups()
                .download_room_key(&room_id_owned, &sid_owned)
                .await
            {
                Ok(true) => BackupKeyFetchOutcome::Downloaded,
                Ok(false) => BackupKeyFetchOutcome::BackupsNotEnabled,
                Err(err) => {
                    if let Some(cooldown) = extract_backup_rate_limit_cooldown(&err) {
                        tracing::warn!(
                            room_id = %room_id_owned,
                            session_id = %sid_owned,
                            cooldown_ms = cooldown.as_millis() as u64,
                            "Room key backup fetch hit 429 rate limit; pacing further fetches"
                        );
                        BackupKeyFetchOutcome::RateLimited(cooldown)
                    } else if is_backup_key_not_found_error(&err) {
                        tracing::debug!(
                            room_id = %room_id_owned,
                            session_id = %sid_owned,
                            "Room key not found in server backup (404); negative-caching for session"
                        );
                        BackupKeyFetchOutcome::NotFound
                    } else {
                        tracing::debug!(
                            ?err,
                            room_id = %room_id_owned,
                            session_id = %sid_owned,
                            "Room key backup fetch returned transient error"
                        );
                        BackupKeyFetchOutcome::TransientError
                    }
                }
            }
        })
        .await
}

#[derive(Clone)]
struct CachedMediaEntry {
    filename: String,
    mime_type: String,
    source: MediaSource,
}

#[derive(Clone)]
struct CachedUtdEvent {
    room_id: String,
    event_id: String,
    session_id: Option<String>,
    raw: Raw<OriginalSyncRoomEncryptedEvent>,
}

const PENDING_TOPOLOGY_OVERLAY_TTL: Duration = Duration::from_secs(30);
const DM_MEMBER_REFRESH_COOLDOWN: Duration = Duration::from_secs(15);
const MAX_OBSERVED_DM_PEER_JOINED_ENTRIES: usize = 512;
const MAX_DM_MEMBER_REFRESH_ENTRIES: usize = 256;

#[derive(Debug, Clone, PartialEq, Eq)]
struct SyncedSpaceChild {
    via: Vec<String>,
    order: Option<String>,
    suggested: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum PendingSpaceChildAction {
    Upsert {
        via: Vec<String>,
        order: Option<String>,
        suggested: bool,
    },
    Remove,
}

#[derive(Debug, Clone)]
struct PendingSpaceChildOverlay {
    action: PendingSpaceChildAction,
    recorded_at: Instant,
}

#[derive(Debug, Clone)]
struct PendingCreatedRoomMeta {
    space_id: Option<String>,
    name: String,
    topic: String,
    kind: RoomKind,
    is_encrypted: bool,
    recorded_at: Instant,
}

#[derive(Debug, Clone)]
struct PendingCreatedSpaceMeta {
    name: String,
    topic: String,
    recorded_at: Instant,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct PendingDirectRoomMeta {
    peer_mxid: String,
    status: DmPeerStatus,
    recorded_at: Instant,
}

/// Pure, unit-testable throttle that emits the first topology snapshot immediately and
/// coalesces rapid follow-up bursts within `min_interval`.
#[derive(Debug, Clone)]
struct TopologyBurstThrottle {
    min_interval: Duration,
    last_emitted: Option<Instant>,
    pending: bool,
}

impl TopologyBurstThrottle {
    fn new(min_interval: Duration) -> Self {
        Self {
            min_interval,
            last_emitted: None,
            pending: false,
        }
    }

    fn should_emit(&mut self, now: Instant) -> bool {
        match self.last_emitted {
            None => {
                self.last_emitted = Some(now);
                self.pending = false;
                true
            }
            Some(last) if now.saturating_duration_since(last) >= self.min_interval => {
                self.last_emitted = Some(now);
                self.pending = false;
                true
            }
            Some(_) => {
                self.pending = true;
                false
            }
        }
    }

    #[cfg(test)]
    fn has_pending(&self) -> bool {
        self.pending
    }

    fn remaining_cooldown(&self, now: Instant) -> Option<Duration> {
        if !self.pending {
            return None;
        }
        Some(match self.last_emitted {
            None => Duration::ZERO,
            Some(last) => self
                .min_interval
                .saturating_sub(now.saturating_duration_since(last)),
        })
    }

    fn mark_emitted(&mut self, now: Instant) {
        self.last_emitted = Some(now);
        self.pending = false;
    }
}

#[derive(Debug, Clone, Copy)]
struct UtdRetryEntry {
    attempts: u8,
    next_allowed_at: Instant,
}

/// Bounded exponential-backoff tracker (`2s -> 8s -> 30s`, max 3 attempts) preventing tight-loop
/// UTD retries on permanently undecryptable historical events.
#[derive(Debug)]
struct UtdRetryTracker {
    entries: HashMap<(String, String), UtdRetryEntry>,
    order: VecDeque<(String, String)>,
    max_entries: usize,
}

impl Default for UtdRetryTracker {
    fn default() -> Self {
        Self::new(UTD_RETRY_TRACKER_MAX_ENTRIES)
    }
}

impl UtdRetryTracker {
    fn new(max_entries: usize) -> Self {
        Self {
            entries: HashMap::new(),
            order: VecDeque::new(),
            max_entries: max_entries.max(1),
        }
    }

    fn can_attempt(&self, key: &(String, String), now: Instant) -> bool {
        match self.entries.get(key) {
            None => true,
            Some(entry) => entry.attempts < UTD_RETRY_MAX_ATTEMPTS && now >= entry.next_allowed_at,
        }
    }

    fn record_attempt(&mut self, key: (String, String), now: Instant) -> Option<Duration> {
        let current_attempts = self.entries.get(&key).map(|e| e.attempts).unwrap_or(0);
        if current_attempts >= UTD_RETRY_MAX_ATTEMPTS {
            return None;
        }
        let next_attempts = current_attempts.saturating_add(1);
        let backoff_idx =
            usize::from(next_attempts.saturating_sub(1)).min(UTD_RETRY_BACKOFFS.len() - 1);
        let backoff = UTD_RETRY_BACKOFFS[backoff_idx];

        if !self.entries.contains_key(&key) {
            while self.order.len() >= self.max_entries {
                if let Some(evicted) = self.order.pop_front() {
                    self.entries.remove(&evicted);
                }
            }
            self.order.push_back(key.clone());
        }
        self.entries.insert(
            key,
            UtdRetryEntry {
                attempts: next_attempts,
                next_allowed_at: now + backoff,
            },
        );
        Some(backoff)
    }

    fn record_success(&mut self, key: &(String, String)) {
        if self.entries.remove(key).is_some() {
            self.order.retain(|k| k != key);
        }
    }

    #[cfg(test)]
    fn attempts(&self, key: &(String, String)) -> u8 {
        self.entries.get(key).map(|e| e.attempts).unwrap_or(0)
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.entries.len()
    }
}

/// Maximum number of concurrent per-room entries tracked by an in-flight sync coalescer.
const MAX_IN_FLIGHT_ROOM_TASKS: usize = 256;

/// Bounded per-room in-flight deduplication set with RAII remove-on-drop guards.
///
/// Prevents rapid sync event bursts from spawning redundant duplicate SQLite/network queries
/// against `matrix-sdk-sqlite`'s deadpool for the same room.
#[derive(Default, Clone)]
struct InFlightRoomSet {
    in_flight: Arc<StdMutex<HashSet<OwnedRoomId>>>,
}

impl InFlightRoomSet {
    fn try_acquire(&self, room_id: OwnedRoomId) -> Option<InFlightRoomGuard> {
        let mut guard = self.in_flight.lock().unwrap_or_else(|p| p.into_inner());
        if guard.contains(&room_id) || guard.len() >= MAX_IN_FLIGHT_ROOM_TASKS {
            return None;
        }
        guard.insert(room_id.clone());
        Some(InFlightRoomGuard {
            in_flight: Arc::clone(&self.in_flight),
            room_id,
        })
    }

    fn clear(&self) {
        self.in_flight
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clear();
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.in_flight
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .len()
    }
}

/// RAII guard that removes `room_id` from [`InFlightRoomSet`] on drop (even on early return,
/// error, or task cancellation/panic).
struct InFlightRoomGuard {
    in_flight: Arc<StdMutex<HashSet<OwnedRoomId>>>,
    room_id: OwnedRoomId,
}

impl Drop for InFlightRoomGuard {
    fn drop(&mut self) {
        self.in_flight
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&self.room_id);
    }
}

type SingleflightTx<T> = watch::Sender<Option<Result<T, BackendError>>>;
type SingleflightRx<T> = watch::Receiver<Option<Result<T, BackendError>>>;

/// Bounded per-room singleflight coalescer for request/response queries (`fetch_room_members`,
/// `fetch_pinned_messages`, `fetch_space_settings`).
///
/// Concurrent callers for the same `OwnedRoomId` await the leader's result instead of issuing
/// duplicate SQLite/network queries. An RAII guard guarantees slot release on early return,
/// error, or cancellation.
struct InFlightRoomSingleflight<T: Clone + Send + Sync + 'static> {
    in_flight: Arc<StdMutex<HashMap<OwnedRoomId, SingleflightTx<T>>>>,
}

impl<T: Clone + Send + Sync + 'static> Default for InFlightRoomSingleflight<T> {
    fn default() -> Self {
        Self {
            in_flight: Arc::new(StdMutex::new(HashMap::new())),
        }
    }
}

impl<T: Clone + Send + Sync + 'static> Clone for InFlightRoomSingleflight<T> {
    fn clone(&self) -> Self {
        Self {
            in_flight: Arc::clone(&self.in_flight),
        }
    }
}

enum SingleflightSlot<T: Clone + Send + Sync + 'static> {
    Leader(InFlightSingleflightGuard<T>),
    Follower(SingleflightRx<T>),
}

struct InFlightSingleflightGuard<T: Clone + Send + Sync + 'static> {
    in_flight: Arc<StdMutex<HashMap<OwnedRoomId, SingleflightTx<T>>>>,
    room_id: OwnedRoomId,
    tx: Option<SingleflightTx<T>>,
    registered: bool,
}

impl<T: Clone + Send + Sync + 'static> InFlightSingleflightGuard<T> {
    fn finish(mut self, result: Result<T, BackendError>) -> Result<T, BackendError> {
        if self.registered {
            self.in_flight
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .remove(&self.room_id);
            self.registered = false;
        }
        if let Some(tx) = self.tx.take() {
            let _ = tx.send(Some(result.clone()));
        }
        result
    }
}

impl<T: Clone + Send + Sync + 'static> Drop for InFlightSingleflightGuard<T> {
    fn drop(&mut self) {
        if self.registered {
            self.in_flight
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .remove(&self.room_id);
            self.registered = false;
        }
    }
}

impl<T: Clone + Send + Sync + 'static> InFlightRoomSingleflight<T> {
    fn acquire(&self, room_id: OwnedRoomId) -> SingleflightSlot<T> {
        let mut guard = self.in_flight.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(existing_tx) = guard.get(&room_id) {
            return SingleflightSlot::Follower(existing_tx.subscribe());
        }
        let (tx, _rx) = watch::channel(None);
        let registered = if guard.len() < MAX_IN_FLIGHT_ROOM_TASKS {
            guard.insert(room_id.clone(), tx.clone());
            true
        } else {
            false
        };
        SingleflightSlot::Leader(InFlightSingleflightGuard {
            in_flight: Arc::clone(&self.in_flight),
            room_id,
            tx: Some(tx),
            registered,
        })
    }

    async fn run<F, Fut>(&self, room_id: OwnedRoomId, work: F) -> Result<T, BackendError>
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = Result<T, BackendError>>,
    {
        match self.acquire(room_id) {
            SingleflightSlot::Leader(guard) => {
                let res = work().await;
                guard.finish(res)
            }
            SingleflightSlot::Follower(mut rx) => loop {
                if let Some(res) = rx.borrow().clone() {
                    return res;
                }
                if rx.changed().await.is_err() {
                    return Err(BackendError::Protocol(
                        "in-flight room request cancelled".to_owned(),
                    ));
                }
            },
        }
    }

    fn clear(&self) {
        self.in_flight
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clear();
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.in_flight
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .len()
    }
}

#[derive(Default)]
struct SdkRuntimeMaps {
    ver_requests: HashMap<String, VerificationRequest>,
    sas_verifications: HashMap<String, SasVerification>,
    media_sources: HashMap<(String, String), CachedMediaEntry>,
    media_source_order: VecDeque<(String, String)>,
    utd_events: HashMap<(String, String), CachedUtdEvent>,
    utd_order: VecDeque<(String, String)>,
    utd_retry_tracker: UtdRetryTracker,
    backup_key_coordinator: Arc<BackupKeyFetchCoordinator>,
    active_room_id: Arc<StdMutex<Option<String>>>,
    /// `(room_id, target_event_id, key) -> own reaction OwnedEventId`
    own_reactions: HashMap<(String, String, String), OwnedEventId>,
    /// `(room_id, reaction_event_id) -> (target_event_id, sender, key)`
    reaction_by_event_id: HashMap<(String, String), (String, String, String)>,
    /// Cached resolved display names (`@user:server` -> display name) across rooms/heroes.
    display_name_cache: HashMap<String, String>,
    /// Bounded TTL cache for per-room member display-name lookups (including negative `None` hits).
    member_display_name_cache: HashMap<(String, String), (Option<String>, Instant)>,
    member_display_name_order: VecDeque<(String, String)>,
    synced_pack_rooms: HashSet<String>,
    synced_account_packs: bool,
    /// Per-space cached hierarchy previews `(expires_at, previews)` for rate-limit-safe refreshes.
    space_hierarchy_cache: HashMap<String, (Instant, Vec<SpaceChildPreview>)>,
    space_hierarchy_order: VecDeque<String>,
    /// Optimistic `m.space.child` overlays bridging local state writes until Sliding Sync echoes them back.
    pending_space_children: HashMap<(String, String), PendingSpaceChildOverlay>,
    /// Newly created room metadata bridging local `create_room` / `create_space_channel` until sync hydrates it.
    pending_created_rooms: HashMap<String, PendingCreatedRoomMeta>,
    /// Newly created Space metadata bridging local `create_space` until sync hydrates it.
    pending_created_spaces: HashMap<String, PendingCreatedSpaceMeta>,
    /// Optimistic 1:1 DM metadata bridging `start_direct_message` / direct `accept_invite`
    /// until `m.direct` echoes back into `room.is_direct()`.
    pending_direct_rooms: HashMap<String, PendingDirectRoomMeta>,
    /// Coalesces redundant sync-triggered `build_room_members_snapshot_no_sync` spawns per room.
    in_flight_room_members_no_sync: InFlightRoomSet,
    /// Coalesces redundant sync-triggered `build_space_settings_snapshot` spawns per space.
    in_flight_space_settings_sync: InFlightRoomSet,
    /// Bounded index `(room_id, event_id) -> state_key` of known active MatrixRTC `call.member`
    /// state events so live `m.room.redaction` events can immediately detect force-disconnects
    /// and clear ghost participants from the sidebar without extra network queries.
    known_call_member_events: HashMap<(String, String), String>,
    /// Last emitted `(local_power_level, events_default, call_member_level)` per room so initial
    /// sync / topology refreshes hydrate `rtc_host` without redundant channel traffic.
    emitted_room_power_levels: HashMap<String, (i64, i64, i64)>,
    /// Bounded proof map `(room_id, peer_mxid) -> observed_at` for peers proven joined via invite
    /// acceptance or live message while `m.room.member` state lags.
    observed_dm_peer_joined: HashMap<(String, String), Instant>,
    /// Per-room cooldown timestamps throttling silent `room.sync_members()` self-heal requests.
    dm_member_refresh_at: HashMap<String, Instant>,
    /// Bounded per-room backward pagination cursors preserving `/messages` `end` tokens across pages.
    room_back_pagination_cursors: BoundedBackPaginationCursors,
    /// Wakes the active sync loop to emit a throttled topology snapshot after live DM/member events.
    topology_notify: Arc<Notify>,
    watcher_aborts: Vec<AbortHandle>,
}

impl SdkRuntimeMaps {
    fn push_watcher_abort(&mut self, handle: AbortHandle) {
        self.watcher_aborts.retain(|h| !h.is_finished());
        self.watcher_aborts.push(handle);
    }

    fn record_utd(&mut self, entry: CachedUtdEvent) {
        let key = (entry.room_id.clone(), entry.event_id.clone());
        if !self.utd_events.contains_key(&key) {
            while self.utd_order.len() >= MAX_CACHED_UTD_EVENTS {
                if let Some(evicted) = self.utd_order.pop_front() {
                    self.utd_events.remove(&evicted);
                }
            }
            self.utd_order.push_back(key.clone());
        }
        self.utd_events.insert(key, entry);
    }

    fn take_utds_for_session(&mut self, room_id: &str, session_id: &str) -> Vec<CachedUtdEvent> {
        let matching_keys: Vec<(String, String)> = self
            .utd_events
            .iter()
            .filter_map(|(key, ev)| {
                if key.0 == room_id && ev.session_id.as_deref().is_none_or(|sid| sid == session_id)
                {
                    Some(key.clone())
                } else {
                    None
                }
            })
            .collect();
        let mut out = Vec::with_capacity(matching_keys.len());
        if !matching_keys.is_empty() {
            for key in &matching_keys {
                if let Some(ev) = self.utd_events.remove(key) {
                    out.push(ev);
                }
            }
            self.utd_order.retain(|k| self.utd_events.contains_key(k));
        }
        out
    }

    fn utd_room_ids(&self) -> Vec<OwnedRoomId> {
        let mut unique = HashSet::new();
        for (room_id, _) in self.utd_events.keys() {
            unique.insert(room_id.clone());
        }
        unique
            .into_iter()
            .filter_map(|r| RoomId::parse(&r).ok())
            .collect()
    }

    fn utds_for_room(&self, room_id: &str) -> Vec<CachedUtdEvent> {
        self.utd_events
            .values()
            .filter(|ev| ev.room_id == room_id)
            .cloned()
            .collect()
    }

    fn get_utd(&self, room_id: &str, event_id: &str) -> Option<CachedUtdEvent> {
        self.utd_events
            .get(&(room_id.to_owned(), event_id.to_owned()))
            .cloned()
    }

    fn remove_utd(&mut self, room_id: &str, event_id: &str) {
        let key = (room_id.to_owned(), event_id.to_owned());
        if self.utd_events.remove(&key).is_some() {
            self.utd_order.retain(|k| k != &key);
        }
    }

    fn get_cached_member_display_name(
        &mut self,
        room_id: &str,
        sender: &str,
        now: Instant,
    ) -> Option<Option<String>> {
        let key = (room_id.to_owned(), sender.to_owned());
        if let Some((value, expires_at)) = self.member_display_name_cache.get(&key) {
            if now < *expires_at {
                return Some(value.clone());
            }
            self.member_display_name_cache.remove(&key);
            self.member_display_name_order.retain(|k| k != &key);
        }
        None
    }

    fn record_member_display_name(
        &mut self,
        room_id: &str,
        sender: &str,
        name: Option<String>,
        now: Instant,
    ) {
        let ttl = if name.is_some() {
            POSITIVE_DISPLAY_NAME_TTL
        } else {
            NEGATIVE_DISPLAY_NAME_TTL
        };
        let key = (room_id.to_owned(), sender.to_owned());
        if !self.member_display_name_cache.contains_key(&key) {
            while self.member_display_name_order.len() >= MAX_MEMBER_DISPLAY_NAME_CACHE_ENTRIES {
                if let Some(evicted) = self.member_display_name_order.pop_front() {
                    self.member_display_name_cache.remove(&evicted);
                }
            }
            self.member_display_name_order.push_back(key.clone());
        }
        if let Some(ref resolved) = name {
            if self.display_name_cache.len() >= MAX_MEMBER_DISPLAY_NAME_CACHE_ENTRIES
                && !self.display_name_cache.contains_key(sender)
            {
                if let Some(oldest_sender) = self.display_name_cache.keys().next().cloned() {
                    self.display_name_cache.remove(&oldest_sender);
                }
            }
            self.display_name_cache
                .insert(sender.to_owned(), resolved.clone());
        }
        self.member_display_name_cache
            .insert(key, (name, now + ttl));
    }

    fn record_media_source(&mut self, room_id: String, event_id: String, entry: CachedMediaEntry) {
        let key = (room_id, event_id);
        if !self.media_sources.contains_key(&key) {
            while self.media_source_order.len() >= MAX_CACHED_MEDIA_SOURCES {
                if let Some(evicted) = self.media_source_order.pop_front() {
                    self.media_sources.remove(&evicted);
                }
            }
            self.media_source_order.push_back(key.clone());
        }
        self.media_sources.insert(key, entry);
    }

    fn get_cached_space_hierarchy(
        &self,
        space_id: &str,
        now: Instant,
    ) -> Option<Vec<SpaceChildPreview>> {
        self.space_hierarchy_cache
            .get(space_id)
            .and_then(|(expires_at, previews)| {
                if now < *expires_at {
                    Some(previews.clone())
                } else {
                    None
                }
            })
    }

    fn set_cached_space_hierarchy(
        &mut self,
        space_id: String,
        previews: Vec<SpaceChildPreview>,
        expires_at: Instant,
    ) {
        let now = Instant::now();
        let Self {
            space_hierarchy_cache,
            space_hierarchy_order,
            ..
        } = self;
        space_hierarchy_cache.retain(|_, (entry_expires_at, _)| *entry_expires_at > now);
        space_hierarchy_order.retain(|id| space_hierarchy_cache.contains_key(id));
        if !space_hierarchy_cache.contains_key(&space_id) {
            while space_hierarchy_order.len() >= MAX_SPACE_HIERARCHY_CACHE_ENTRIES {
                if let Some(evicted) = space_hierarchy_order.pop_front() {
                    space_hierarchy_cache.remove(&evicted);
                }
            }
            space_hierarchy_order.push_back(space_id.clone());
        }
        space_hierarchy_cache.insert(space_id, (expires_at, previews));
    }

    fn invalidate_space_hierarchy(&mut self, space_id: &str) {
        self.space_hierarchy_cache.remove(space_id);
        self.space_hierarchy_order.retain(|id| id != space_id);
    }

    fn invalidate_all_space_hierarchies(&mut self) {
        self.space_hierarchy_cache.clear();
        self.space_hierarchy_order.clear();
    }

    /// Clears and shrinks only safely reconstructible lookup caches for close-to-tray trimming.
    ///
    /// Preserves `media_sources` / `media_source_order` (already capped metadata needed to
    /// re-download attachments, voice notes, and encrypted images after `TrimForTray` wipes the
    /// private RAM cache without re-fetching timelines), plus UTD tracking, reaction maps,
    /// verification flows, optimistic space/room overlays, pack sync markers, and watcher abort
    /// handles so active sync and E2EE are undisturbed.
    fn trim_transient_caches(&mut self) {
        self.display_name_cache.clear();
        self.display_name_cache.shrink_to_fit();
        self.member_display_name_cache.clear();
        self.member_display_name_cache.shrink_to_fit();
        self.member_display_name_order.clear();
        self.member_display_name_order.shrink_to_fit();
        self.space_hierarchy_cache.clear();
        self.space_hierarchy_cache.shrink_to_fit();
        self.space_hierarchy_order.clear();
        self.space_hierarchy_order.shrink_to_fit();
    }

    fn record_pending_space_child(
        &mut self,
        space_id: String,
        child_id: String,
        action: PendingSpaceChildAction,
        now: Instant,
    ) {
        self.pending_space_children.insert(
            (space_id, child_id),
            PendingSpaceChildOverlay {
                action,
                recorded_at: now,
            },
        );
    }

    fn record_pending_created_room(&mut self, room_id: String, meta: PendingCreatedRoomMeta) {
        self.pending_created_rooms.insert(room_id, meta);
    }

    fn record_pending_created_space(&mut self, space_id: String, meta: PendingCreatedSpaceMeta) {
        self.pending_created_spaces.insert(space_id, meta);
    }

    fn remove_pending_created_space(&mut self, space_id: &str) {
        self.pending_created_spaces.remove(space_id);
    }

    fn remove_pending_created_room(&mut self, room_id: &str) {
        self.pending_created_rooms.remove(room_id);
    }

    fn clear_created_room_space(&mut self, space_id: &str, room_id: &str) {
        if let Some(meta) = self.pending_created_rooms.get_mut(room_id) {
            if meta.space_id.as_deref() == Some(space_id) {
                meta.space_id = None;
            }
        }
    }

    fn record_pending_direct_room(
        &mut self,
        room_id: String,
        peer_mxid: String,
        status: DmPeerStatus,
        now: Instant,
    ) {
        self.pending_direct_rooms.insert(
            room_id,
            PendingDirectRoomMeta {
                peer_mxid,
                status,
                recorded_at: now,
            },
        );
    }

    fn remove_pending_direct_room(&mut self, room_id: &str) -> bool {
        self.pending_direct_rooms.remove(room_id).is_some()
    }

    fn has_pending_direct_room(&self, room_id: &str) -> bool {
        self.pending_direct_rooms.contains_key(room_id)
    }

    fn pending_direct_room_peer(&mut self, room_id: &str, now: Instant) -> Option<String> {
        self.prune_expired_topology_overlays(now);
        self.pending_direct_rooms
            .get(room_id)
            .map(|meta| meta.peer_mxid.clone())
    }

    fn pending_direct_room_matches_peer(
        &mut self,
        room_id: &str,
        peer_mxid: &str,
        now: Instant,
    ) -> bool {
        self.prune_expired_topology_overlays(now);
        self.pending_direct_rooms
            .get(room_id)
            .is_some_and(|meta| meta.peer_mxid == peer_mxid)
    }

    fn update_pending_direct_room_status(
        &mut self,
        room_id: &str,
        peer_mxid: &str,
        status: DmPeerStatus,
    ) {
        if let Some(meta) = self.pending_direct_rooms.get_mut(room_id) {
            if meta.peer_mxid == peer_mxid {
                meta.status = status;
            }
        }
    }

    fn reconcile_direct_room(
        &mut self,
        room_id: &str,
        synced_is_direct: bool,
        now: Instant,
    ) -> Option<PendingDirectRoomMeta> {
        self.prune_expired_topology_overlays(now);
        if synced_is_direct {
            self.pending_direct_rooms.remove(room_id);
            None
        } else {
            self.pending_direct_rooms.get(room_id).cloned()
        }
    }

    fn record_dm_peer_proven_joined(&mut self, room_id: String, peer_mxid: String, now: Instant) {
        let key = (room_id, peer_mxid);
        if !self.observed_dm_peer_joined.contains_key(&key)
            && self.observed_dm_peer_joined.len() >= MAX_OBSERVED_DM_PEER_JOINED_ENTRIES
        {
            if let Some(oldest) = self
                .observed_dm_peer_joined
                .iter()
                .min_by_key(|(_, ts)| **ts)
                .map(|(k, _)| k.clone())
            {
                self.observed_dm_peer_joined.remove(&oldest);
            }
        }
        self.observed_dm_peer_joined.insert(key, now);
    }

    fn is_dm_peer_proven_joined(&self, room_id: &str, peer_mxid: &str) -> bool {
        self.observed_dm_peer_joined
            .contains_key(&(room_id.to_owned(), peer_mxid.to_owned()))
    }

    fn clear_dm_peer_proven_joined(&mut self, room_id: &str, peer_mxid: &str) {
        self.observed_dm_peer_joined
            .remove(&(room_id.to_owned(), peer_mxid.to_owned()));
    }

    fn clear_dm_peer_proven_joined_for_room(&mut self, room_id: &str) {
        self.observed_dm_peer_joined
            .retain(|(rid, _), _| rid != room_id);
    }

    fn try_begin_dm_member_refresh(&mut self, room_id: &str, now: Instant) -> bool {
        self.dm_member_refresh_at
            .retain(|_, ts| now.saturating_duration_since(*ts) < DM_MEMBER_REFRESH_COOLDOWN);
        if self.dm_member_refresh_at.contains_key(room_id) {
            return false;
        }
        if self.dm_member_refresh_at.len() >= MAX_DM_MEMBER_REFRESH_ENTRIES {
            if let Some(oldest) = self
                .dm_member_refresh_at
                .iter()
                .min_by_key(|(_, ts)| **ts)
                .map(|(k, _)| k.clone())
            {
                self.dm_member_refresh_at.remove(&oldest);
            }
        }
        self.dm_member_refresh_at.insert(room_id.to_owned(), now);
        true
    }

    fn prune_expired_topology_overlays(&mut self, now: Instant) {
        self.pending_space_children.retain(|_, overlay| {
            now.saturating_duration_since(overlay.recorded_at) < PENDING_TOPOLOGY_OVERLAY_TTL
        });
        self.pending_created_rooms.retain(|_, meta| {
            now.saturating_duration_since(meta.recorded_at) < PENDING_TOPOLOGY_OVERLAY_TTL
        });
        self.pending_created_spaces.retain(|_, meta| {
            now.saturating_duration_since(meta.recorded_at) < PENDING_TOPOLOGY_OVERLAY_TTL
        });
        self.pending_direct_rooms.retain(|_, meta| {
            now.saturating_duration_since(meta.recorded_at) < PENDING_TOPOLOGY_OVERLAY_TTL
        });
    }

    fn reconcile_space_children(
        &mut self,
        space_id: &str,
        synced: &BTreeMap<String, SyncedSpaceChild>,
        now: Instant,
    ) -> BTreeMap<String, SyncedSpaceChild> {
        self.prune_expired_topology_overlays(now);
        let mut merged = synced.clone();
        let keys: Vec<(String, String)> = self
            .pending_space_children
            .keys()
            .filter(|(sid, _)| sid == space_id)
            .cloned()
            .collect();
        for key in keys {
            let Some(overlay) = self.pending_space_children.get(&key).cloned() else {
                continue;
            };
            let child_id = &key.1;
            match overlay.action {
                PendingSpaceChildAction::Upsert {
                    via,
                    order,
                    suggested,
                } => {
                    let synced_matches = synced.get(child_id).is_some_and(|entry| {
                        entry.via == via && entry.order == order && entry.suggested == suggested
                    });
                    if synced_matches {
                        self.pending_space_children.remove(&key);
                    } else {
                        merged.insert(
                            child_id.clone(),
                            SyncedSpaceChild {
                                via,
                                order,
                                suggested,
                            },
                        );
                    }
                }
                PendingSpaceChildAction::Remove => {
                    if !synced.contains_key(child_id) {
                        self.pending_space_children.remove(&key);
                    } else {
                        merged.remove(child_id);
                    }
                }
            }
        }
        merged
    }

    fn reconcile_created_room(
        &mut self,
        room_id: &str,
        synced_has_name: bool,
        synced_kind: RoomKind,
        now: Instant,
    ) -> Option<PendingCreatedRoomMeta> {
        self.prune_expired_topology_overlays(now);
        let meta = self.pending_created_rooms.get(room_id)?.clone();
        let kind_synced = meta.kind == RoomKind::Text || synced_kind == meta.kind;
        if synced_has_name && kind_synced {
            self.pending_created_rooms.remove(room_id);
            None
        } else {
            Some(meta)
        }
    }

    fn get_pending_created_room(
        &mut self,
        room_id: &str,
        now: Instant,
    ) -> Option<PendingCreatedRoomMeta> {
        self.prune_expired_topology_overlays(now);
        self.pending_created_rooms.get(room_id).cloned()
    }

    fn remaining_pending_created_rooms(
        &mut self,
        seen_room_ids: &HashSet<String>,
        now: Instant,
    ) -> Vec<(String, PendingCreatedRoomMeta)> {
        self.prune_expired_topology_overlays(now);
        self.pending_created_rooms
            .iter()
            .filter(|(room_id, _)| !seen_room_ids.contains(*room_id))
            .map(|(room_id, meta)| (room_id.clone(), meta.clone()))
            .collect()
    }

    fn reconcile_created_space(
        &mut self,
        space_id: &str,
        synced_has_name: bool,
        now: Instant,
    ) -> Option<PendingCreatedSpaceMeta> {
        self.prune_expired_topology_overlays(now);
        let meta = self.pending_created_spaces.get(space_id)?.clone();
        if synced_has_name {
            self.pending_created_spaces.remove(space_id);
            None
        } else {
            Some(meta)
        }
    }

    fn remaining_pending_created_spaces(
        &mut self,
        seen_space_ids: &HashSet<String>,
        now: Instant,
    ) -> Vec<(String, PendingCreatedSpaceMeta)> {
        self.prune_expired_topology_overlays(now);
        self.pending_created_spaces
            .iter()
            .filter(|(space_id, _)| !seen_space_ids.contains(*space_id))
            .map(|(space_id, meta)| (space_id.clone(), meta.clone()))
            .collect()
    }
}

struct PendingOAuthState {
    generation: u64,
    cancel_tx: watch::Sender<bool>,
    client: Option<Client>,
    csrf_state: Option<CsrfToken>,
}

struct ActiveSdkSession {
    client: Client,
    homeserver_url: String,
    store_dir: PathBuf,
    persistence_guard: Arc<StdMutex<SessionPersistenceGuard>>,
    e2ee_init_rx: watch::Receiver<bool>,
    sync_shutdown_tx: watch::Sender<bool>,
    sync_join: Option<JoinHandle<()>>,
    evt_tx: flume::Sender<BackendEvent>,
    maps: Arc<StdMutex<SdkRuntimeMaps>>,
    /// Cached once per session from `/_matrix/client/versions` (`unstable_features["org.matrix.msc4140"]`).
    msc4140_supported: Arc<StdMutex<Option<bool>>>,
    /// Cached once per session from the same `/_matrix/client/versions` probe
    /// (`unstable_features["org.matrix.msc3026.busy_presence"] == true`).
    msc3026_busy_supported: Arc<StdMutex<Option<bool>>>,
    /// Latched to `true` for the session if the homeserver rejects presence PUTs (`403`/`404`/`M_UNRECOGNIZED`).
    presence_api_disabled: Arc<AtomicBool>,
    /// Current desired user status tracked for presence application and shutdown `Offline`.
    current_status: Arc<StdMutex<SelectableUserStatus>>,
    /// Ensures best-effort shutdown/logout `Offline` PUT runs at most once per session.
    shutdown_offline_sent: Arc<AtomicBool>,
}

impl ActiveSdkSession {
    async fn stop_background_tasks(&mut self) {
        let _ = self.sync_shutdown_tx.send(true);
        {
            let mut guard = lock_maps(&self.maps);
            guard.in_flight_room_members_no_sync.clear();
            guard.in_flight_space_settings_sync.clear();
            for handle in guard.watcher_aborts.drain(..) {
                handle.abort();
            }
        }
        if let Some(join) = self.sync_join.take() {
            let abort_handle = join.abort_handle();
            if tokio::time::timeout(Duration::from_secs(SYNC_SHUTDOWN_GRACE_SECS), join)
                .await
                .is_err()
            {
                tracing::debug!("Background Matrix sync exceeded shutdown grace window; aborting");
                abort_handle.abort();
            }
        }
    }
}

impl Drop for ActiveSdkSession {
    fn drop(&mut self) {
        let _ = self.sync_shutdown_tx.send(true);
        if let Some(join) = self.sync_join.take() {
            join.abort();
        }
        let mut guard = lock_maps(&self.maps);
        guard.in_flight_room_members_no_sync.clear();
        guard.in_flight_space_settings_sync.clear();
        for handle in guard.watcher_aborts.drain(..) {
            handle.abort();
        }
    }
}

/// Production [`MatrixBackend`] wrapping `matrix_sdk::Client` with encrypted SQLite storage,
/// `StoreCipher`-encrypted session persistence, OAuth 2.0 / MAS, MSC4186 Sliding Sync, and `vodozemac` E2EE.
#[derive(Default, Clone)]
pub struct MatrixSdkBackend {
    active: Arc<RwLock<Option<ActiveSdkSession>>>,
    pending_oauth: Arc<RwLock<Option<PendingOAuthState>>>,
    oauth_generation: Arc<AtomicU64>,
    typing_debounce: Arc<StdMutex<HashMap<String, (bool, Instant)>>>,
    in_flight_fetch_room_members: InFlightRoomSingleflight<RoomMembersSnapshot>,
    in_flight_fetch_pinned_messages: InFlightRoomSingleflight<RoomPinnedSnapshot>,
    in_flight_fetch_space_settings: InFlightRoomSingleflight<SpaceSettingsSnapshot>,
    /// Currently active local RTC call room (updated by `rtc_host` / `MatrixSdkSignalling`) so
    /// startup/reconnect self-zombie sweeps never touch a call we just joined.
    active_local_call_room: Arc<StdMutex<Option<String>>>,
    /// Currently focused UI room ID (updated by `actor.rs`) so automatic UTD backup key fetches
    /// prioritize the active room instead of bursting across background rooms at startup.
    active_room_id: Arc<StdMutex<Option<String>>>,
    /// Local pre-sync fallback status hydrated from prefs so initial `/sync` respects `Invisible`
    /// even before `dev.ratrix.presence` account data arrives from the homeserver.
    initial_user_status: Arc<StdMutex<SelectableUserStatus>>,
}

impl MatrixSdkBackend {
    fn clear_in_flight_coalescers(&self) {
        self.in_flight_fetch_room_members.clear();
        self.in_flight_fetch_pinned_messages.clear();
        self.in_flight_fetch_space_settings.clear();
    }
}

fn map_sdk_recovery_state(state: SdkRecoveryState) -> RecoveryState {
    match state {
        SdkRecoveryState::Unknown => RecoveryState::Unknown,
        SdkRecoveryState::Disabled => RecoveryState::Disabled,
        SdkRecoveryState::Enabled => RecoveryState::Enabled,
        SdkRecoveryState::Incomplete => RecoveryState::Incomplete,
    }
}

fn map_sdk_recovery_state_kind(state: SdkRecoveryState) -> RecoveryStateKind {
    match state {
        SdkRecoveryState::Unknown => RecoveryStateKind::Unknown,
        SdkRecoveryState::Disabled => RecoveryStateKind::Disabled,
        SdkRecoveryState::Enabled => RecoveryStateKind::Enabled,
        SdkRecoveryState::Incomplete => RecoveryStateKind::Incomplete,
    }
}

async fn refresh_own_crypto_identity(client: &Client) {
    if let Some(uid) = client.user_id() {
        let _ = client.encryption().request_user_identity(uid).await;
    }
}

async fn build_recovery_status_snapshot(
    client: &Client,
    state_override: Option<RecoveryStateKind>,
    generated_recovery_key: Option<RedactedSecret>,
) -> RecoveryStatusSnapshot {
    let state = state_override
        .unwrap_or_else(|| map_sdk_recovery_state_kind(client.encryption().recovery().state()));
    let is_cross_signing_ready = client
        .encryption()
        .cross_signing_status()
        .await
        .is_some_and(|st| st.is_complete());
    let is_backup_enabled = client.encryption().backups().are_enabled().await;
    let is_current_device_verified = client
        .encryption()
        .get_own_device()
        .await
        .ok()
        .flatten()
        .is_some_and(|dev| {
            compute_own_device_verified(
                is_cross_signing_ready,
                dev.is_verified_with_cross_signing(),
            )
        });

    RecoveryStatusSnapshot {
        state,
        is_cross_signing_ready,
        is_backup_enabled,
        is_current_device_verified,
        busy: false,
        last_error: None,
        generated_recovery_key,
    }
}

async fn emit_recovery_status_snapshot(
    client: &Client,
    evt_tx: &flume::Sender<BackendEvent>,
    state_override: Option<RecoveryStateKind>,
    generated_recovery_key: Option<RedactedSecret>,
) {
    let snapshot =
        build_recovery_status_snapshot(client, state_override, generated_recovery_key).await;
    let _ = evt_tx
        .send_async(BackendEvent::RecoveryStatusUpdated(snapshot))
        .await;
}

async fn collect_account_devices(client: &Client) -> Result<Vec<AccountDeviceItem>, BackendError> {
    let own_user_id = client
        .user_id()
        .ok_or(BackendError::NotAuthenticated)?
        .to_owned();
    let current_device_id = client.device_id().map(|d| d.as_str().to_owned());
    let resp = client
        .devices()
        .await
        .map_err(|e| BackendError::Protocol(e.to_string()))?;

    refresh_own_crypto_identity(client).await;
    let is_cross_signing_ready = client
        .encryption()
        .cross_signing_status()
        .await
        .is_some_and(|st| st.is_complete());

    let mut items = Vec::with_capacity(resp.devices.len());
    for dev in resp.devices {
        let is_current = current_device_id.as_deref() == Some(dev.device_id.as_str());
        let is_verified = client
            .encryption()
            .get_device(&own_user_id, &dev.device_id)
            .await
            .ok()
            .flatten()
            .is_some_and(|d| {
                compute_account_device_verified(
                    is_current,
                    is_cross_signing_ready,
                    d.is_verified_with_cross_signing(),
                    d.is_verified(),
                )
            });
        let last_seen_ts_ms = dev.last_seen_ts.map(|ts| i64::from(ts.0));
        items.push(AccountDeviceItem {
            device_id: dev.device_id.to_string(),
            display_name: dev.display_name,
            last_seen_ip: dev.last_seen_ip,
            last_seen_ts_ms,
            is_current,
            is_verified,
        });
    }
    sort_account_devices(&mut items);
    Ok(items)
}

async fn emit_account_devices_refresh(client: &Client, evt_tx: &flume::Sender<BackendEvent>) {
    if let Ok(devices) = collect_account_devices(client).await {
        let _ = evt_tx
            .send_async(BackendEvent::AccountDevicesUpdated { devices })
            .await;
    }
}

fn spawn_account_devices_refresh(client: Client, evt_tx: flume::Sender<BackendEvent>) {
    tokio::spawn(async move {
        emit_account_devices_refresh(&client, &evt_tx).await;
    });
}

async fn refresh_e2ee_status_and_devices(
    client: &Client,
    evt_tx: &flume::Sender<BackendEvent>,
    state_override: Option<RecoveryStateKind>,
    generated_recovery_key: Option<RedactedSecret>,
) -> RecoveryStatusSnapshot {
    refresh_own_crypto_identity(client).await;
    emit_encryption_status(client, evt_tx).await;
    let snapshot =
        build_recovery_status_snapshot(client, state_override, generated_recovery_key).await;
    let _ = evt_tx
        .send_async(BackendEvent::RecoveryStatusUpdated(snapshot.clone()))
        .await;
    emit_account_devices_refresh(client, evt_tx).await;
    snapshot
}

/// Downloads backup room keys ONLY for rooms that actually have cached UTD events (prioritizing
/// the currently active room first), rather than blindly re-downloading keys for up to 64 already-
/// cached encrypted rooms on every startup.
///
/// Called only after explicit 4S recovery or a fresh `Unverified -> Verified` transition, so it
/// clears the session negative cache before attempting downloads and immediately stops on `429`.
async fn download_room_keys_for_known_rooms(client: &Client, maps: &Arc<StdMutex<SdkRuntimeMaps>>) {
    let (coordinator, mut download_rooms, active_room_id) = {
        let guard = lock_maps(maps);
        let active = guard
            .active_room_id
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        (
            Arc::clone(&guard.backup_key_coordinator),
            guard.utd_room_ids(),
            active,
        )
    };
    coordinator.clear_negative_cache();
    if download_rooms.is_empty() {
        return;
    }
    if let Some(ref active_rid) = active_room_id {
        if let Some(pos) = download_rooms
            .iter()
            .position(|rid| rid.as_str() == active_rid.as_str())
        {
            let active = download_rooms.remove(pos);
            download_rooms.insert(0, active);
        }
    }
    for rid in download_rooms {
        if coordinator.is_rate_limited_now() {
            tracing::debug!(
                room_id = %rid,
                "Skipping remaining room key backup downloads while 429 cooldown is active"
            );
            break;
        }
        if let Err(err) = client
            .encryption()
            .backups()
            .download_room_keys_for_room(&rid)
            .await
        {
            if let Some(cooldown) = extract_backup_rate_limit_cooldown(&err) {
                coordinator.record_rate_limit(cooldown);
                tracing::warn!(
                    room_id = %rid,
                    cooldown_ms = cooldown.as_millis() as u64,
                    "Room key backup download hit 429; halting batch"
                );
                break;
            }
            tracing::debug!(
                ?err,
                room_id = %rid,
                "Room key backup download finished with non-fatal status"
            );
        }
    }
}

/// Fetches missing Megolm backup keys for cached UTD events in a single room (typically the newly
/// selected active room), strictly deduplicated by `(room_id, session_id)` and paced to `<= 2`
/// concurrent requests via [`BackupKeyFetchCoordinator`].
async fn hydrate_room_utd_backup_keys(
    client: Client,
    maps: Arc<StdMutex<SdkRuntimeMaps>>,
    evt_tx: flume::Sender<BackendEvent>,
    room_id: String,
) {
    let Ok(parsed_rid) = RoomId::parse(&room_id) else {
        return;
    };
    let Some(room) = client.get_room(&parsed_rid) else {
        return;
    };
    let (coordinator, sessions_to_fetch) = {
        let mut guard = lock_maps(&maps);
        let coordinator = Arc::clone(&guard.backup_key_coordinator);
        if coordinator.is_rate_limited_now() {
            return;
        }
        let now = Instant::now();
        let utds = guard.utds_for_room(&room_id);
        let mut seen = HashSet::new();
        let mut sessions = Vec::new();
        for utd in utds {
            let Some(sid) = utd.session_id else {
                continue;
            };
            if !seen.insert(sid.clone()) || coordinator.is_negatively_cached(&room_id, &sid) {
                continue;
            }
            let retry_key = (room_id.clone(), sid.clone());
            if guard.utd_retry_tracker.can_attempt(&retry_key, now)
                && guard
                    .utd_retry_tracker
                    .record_attempt(retry_key, now)
                    .is_some()
            {
                sessions.push(sid);
            }
        }
        (coordinator, sessions)
    };
    if sessions_to_fetch.is_empty() {
        return;
    }
    let is_encrypted = matches!(room.encryption_state(), EncryptionState::Encrypted);
    for sid in sessions_to_fetch {
        if evt_tx.is_disconnected() || coordinator.is_rate_limited_now() {
            break;
        }
        let outcome =
            download_backup_room_key_coordinated(&client, &coordinator, &parsed_rid, &sid, false)
                .await;
        match outcome {
            BackupKeyFetchOutcome::Downloaded => {
                let candidates = lock_maps(&maps).take_utds_for_session(&room_id, &sid);
                for utd in candidates {
                    if let Ok(tl_ev) = room.decrypt_event(&utd.raw, None).await {
                        if dispatch_decrypted_timeline_event(
                            &client,
                            &room_id,
                            &tl_ev,
                            is_encrypted,
                            &maps,
                            &evt_tx,
                        )
                        .await
                        {
                            let mut guard = lock_maps(&maps);
                            guard
                                .utd_retry_tracker
                                .record_success(&(room_id.clone(), sid.clone()));
                            guard
                                .utd_retry_tracker
                                .record_success(&(room_id.clone(), utd.event_id.clone()));
                        } else {
                            lock_maps(&maps).record_utd(utd);
                        }
                    } else {
                        lock_maps(&maps).record_utd(utd);
                    }
                }
            }
            BackupKeyFetchOutcome::RateLimited(_) => break,
            BackupKeyFetchOutcome::BackupsNotEnabled => break,
            BackupKeyFetchOutcome::NotFound
            | BackupKeyFetchOutcome::CachedNotFound
            | BackupKeyFetchOutcome::TransientError => {}
        }
    }
}

fn auth_session_to_envelope(
    homeserver_url: &str,
    session: &AuthSession,
) -> Option<SessionEnvelopeV2> {
    let auth = match session {
        AuthSession::Matrix(m) => PersistedAuthSession::Matrix {
            meta: PersistedSessionMeta {
                user_id: m.meta.user_id.to_string(),
                device_id: m.meta.device_id.to_string(),
            },
            tokens: PersistedSessionTokens {
                access_token: m.tokens.access_token.clone(),
                refresh_token: m.tokens.refresh_token.clone(),
            },
        },
        AuthSession::OAuth(o) => PersistedAuthSession::OAuth {
            client_id: o.client_id.as_str().to_owned(),
            meta: PersistedSessionMeta {
                user_id: o.user.meta.user_id.to_string(),
                device_id: o.user.meta.device_id.to_string(),
            },
            tokens: PersistedSessionTokens {
                access_token: o.user.tokens.access_token.clone(),
                refresh_token: o.user.tokens.refresh_token.clone(),
            },
        },
        _ => return None,
    };
    Some(SessionEnvelopeV2::new(homeserver_url.to_owned(), auth))
}

fn ratrix_cross_process_lock_config() -> CrossProcessLockConfig {
    CrossProcessLockConfig::SingleProcess
}

fn ratrix_sqlite_store_config(store_dir: &Path, passphrase: &str) -> SqliteStoreConfig {
    // Keep the passphrase-based cipher (PBKDF2-derived) and default `Synchronous::Full`
    // for E2EE/state durability; bound pool, page cache and WAL size instead.
    SqliteStoreConfig::new(store_dir)
        .passphrase(Some(passphrase))
        .pool_max_size(SQLITE_POOL_MAX_SIZE)
        .cache_size(SQLITE_CACHE_SIZE_BYTES)
        .journal_size_limit(SQLITE_JOURNAL_SIZE_LIMIT_BYTES)
}

async fn build_sdk_client(
    server_or_url: &str,
    exact_homeserver_url: bool,
    store_dir: &Path,
    passphrase: &str,
) -> Result<Client, BackendError> {
    let builder = if exact_homeserver_url {
        Client::builder().homeserver_url(server_or_url)
    } else {
        Client::builder().server_name_or_homeserver_url(server_or_url)
    };
    builder
        .sqlite_store_with_config_and_cache_path(
            ratrix_sqlite_store_config(store_dir, passphrase),
            None::<&Path>,
        )
        .cross_process_store_config(ratrix_cross_process_lock_config())
        .with_event_cache(false)
        .handle_refresh_tokens()
        .with_encryption_settings(ratrix_encryption_settings())
        .build()
        .await
        .map_err(|e| BackendError::Store(e.to_string()))
}

fn attach_session_callbacks(
    client: &Client,
    persistence_guard: Arc<StdMutex<SessionPersistenceGuard>>,
) -> Result<(), BackendError> {
    let reload_guard = Arc::clone(&persistence_guard);
    let save_guard = persistence_guard;
    client
        .set_session_callbacks(
            Box::new(move |_client| {
                let guard = reload_guard.lock().unwrap_or_else(|p| p.into_inner());
                let maybe_tokens = guard
                    .reload_tokens()
                    .map_err(|e| -> Box<dyn std::error::Error + Send + Sync> { e.into() })?;
                let Some(tokens) = maybe_tokens else {
                    return Err("session unavailable or already logged out".into());
                };
                Ok(SessionTokens {
                    access_token: tokens.access_token.clone(),
                    refresh_token: tokens.refresh_token.clone(),
                })
            }),
            Box::new(move |client| {
                let Some(auth_session) = client.session() else {
                    return Ok(());
                };
                let mut guard = save_guard.lock().unwrap_or_else(|p| p.into_inner());
                if guard.is_logged_out() {
                    return Ok(());
                }
                let Some(envelope) =
                    auth_session_to_envelope(guard.homeserver_url(), &auth_session)
                else {
                    return Ok(());
                };
                guard
                    .save(&envelope)
                    .map_err(|e| -> Box<dyn std::error::Error + Send + Sync> { e.into() })
            }),
        )
        .map_err(|e| BackendError::Store(format!("failed to register session callbacks: {e}")))
}

async fn check_password_login_supported(client: &Client) -> bool {
    match client.matrix_auth().get_login_types().await {
        Ok(resp) => resp
            .flows
            .iter()
            .any(|flow| matches!(flow, LoginType::Password(_))),
        Err(_) => false,
    }
}

async fn bind_loopback_listener() -> Result<(TcpListener, u16), BackendError> {
    for _ in 0..16 {
        let listener = TcpListener::bind("127.0.0.1:0").await.map_err(|e| {
            BackendError::Auth(format!("failed binding OAuth loopback listener: {e}"))
        })?;
        let port = listener
            .local_addr()
            .map_err(|e| BackendError::Auth(format!("loopback local_addr failed: {e}")))?
            .port();
        if !is_browser_blocked_port(port) {
            return Ok((listener, port));
        }
    }
    Err(BackendError::Auth(
        "could not bind an unblocked ephemeral port on 127.0.0.1".to_owned(),
    ))
}

fn build_oauth_registration_data(
    redirect_uri: &str,
    client_uri: &Url,
) -> Result<ClientRegistrationData, BackendError> {
    let parsed_redirect = Url::parse(redirect_uri)
        .map_err(|e| BackendError::InvalidInput(format!("invalid OAuth redirect URI: {e}")))?;
    let mut metadata = ClientMetadata::new(
        ApplicationType::Native,
        vec![OAuthGrantType::AuthorizationCode {
            redirect_uris: vec![parsed_redirect],
        }],
        Localized::new(client_uri.clone(), []),
    );
    metadata.client_name = Some(Localized::new(OAUTH_CLIENT_NAME.to_owned(), []));
    let raw_meta = Raw::new(&metadata)
        .map_err(|e| BackendError::Auth(format!("failed serializing OAuth metadata: {e}")))?;
    Ok(ClientRegistrationData::from(raw_meta))
}

fn homeserver_discovery_from_oauth_metadata(
    input: &str,
    resolved_homeserver_url: String,
    meta: &AuthorizationServerMetadata,
    password_supported: bool,
) -> HomeserverAuthDiscovery {
    let oauth_create_account_supported =
        meta.prompt_values_supported.contains(&OAuthPrompt::Create);
    let account_management_url = meta
        .account_management_uri
        .as_ref()
        .map(ToString::to_string);
    HomeserverAuthDiscovery {
        input: input.to_owned(),
        resolved_homeserver_url,
        oauth_supported: true,
        oauth_issuer: Some(meta.issuer.to_string()),
        oauth_create_account_supported,
        account_management_url,
        password_supported,
    }
}

async fn handle_oauth_callback_connection(
    mut stream: TcpStream,
    expected_state: String,
) -> Option<(SecretString, CallbackOutcome)> {
    let mut buf = vec![0u8; MAX_CALLBACK_REQUEST_BYTES + 1];
    let mut total = 0usize;
    let read_deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while total < MAX_CALLBACK_REQUEST_BYTES + 1 {
        let n = match tokio::time::timeout_at(read_deadline, stream.read(&mut buf[total..])).await {
            Ok(Ok(0)) | Err(_) => break,
            Ok(Ok(n)) => n,
            Ok(Err(_)) => break,
        };
        total += n;
        if buf[..total].windows(4).any(|w| w == b"\r\n\r\n") {
            break;
        }
    }

    // Idle browser preconnect sockets send zero bytes and must be discarded silently.
    if total == 0 {
        let _ = stream.shutdown().await;
        return None;
    }

    match parse_http_callback_request(&buf[..total]) {
        CallbackParseResult::IgnoreProbe => {
            let _ = stream
                .write_all(&build_plain_http_status_response(404, "Not Found"))
                .await;
            let _ = stream.shutdown().await;
            None
        }
        CallbackParseResult::Reject { status, reason } => {
            let _ = stream
                .write_all(&build_plain_http_status_response(status, reason))
                .await;
            let _ = stream.shutdown().await;
            None
        }
        CallbackParseResult::Callback { raw_query, outcome } => {
            let callback_state = match &outcome {
                CallbackOutcome::Code { state, .. } => Some(state.expose()),
                CallbackOutcome::Error { state, .. } => state.as_ref().map(SecretString::expose),
                CallbackOutcome::MissingParams => None,
            };
            if !callback_state.is_some_and(|s| oauth_state_matches(s, &expected_state)) {
                tracing::warn!(
                    "Ignored OAuth loopback callback with missing or mismatched CSRF state"
                );
                let _ = stream
                    .write_all(&build_plain_http_status_response(
                        400,
                        "Invalid or mismatched OAuth state",
                    ))
                    .await;
                let _ = stream.shutdown().await;
                return None;
            }

            let (ok, headline, detail) = match &outcome {
                CallbackOutcome::Code { .. } => (
                    true,
                    "Return to Ratrix Desktop",
                    "Authorization complete. You may close this tab and return to Ratrix Desktop."
                        .to_owned(),
                ),
                CallbackOutcome::Error {
                    error,
                    error_description,
                    ..
                } => {
                    let desc = error_description.as_deref().unwrap_or(error.as_str());
                    (
                        false,
                        "Authorization failed",
                        format!("Authorization was not completed: {desc}"),
                    )
                }
                CallbackOutcome::MissingParams => (
                    false,
                    "Missing callback parameters",
                    "Callback missing authorization parameters. Please retry in Ratrix.".to_owned(),
                ),
            };
            let resp = build_monochrome_callback_html_response(ok, headline, &detail);
            let _ = stream.write_all(&resp).await;
            let _ = stream.shutdown().await;
            Some((raw_query, outcome))
        }
    }
}

async fn wait_for_oauth_callback(
    listener: TcpListener,
    expected_state: &str,
    mut cancel_rx: watch::Receiver<bool>,
) -> Result<(SecretString, CallbackOutcome), BackendError> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(OAUTH_LOGIN_TIMEOUT_SECS);
    let mut conn_tasks: JoinSet<Option<(SecretString, CallbackOutcome)>> = JoinSet::new();

    loop {
        if *cancel_rx.borrow() {
            conn_tasks.abort_all();
            return Err(BackendError::Cancelled);
        }

        tokio::select! {
            biased;
            _ = cancel_rx.changed() => {
                if *cancel_rx.borrow() {
                    conn_tasks.abort_all();
                    return Err(BackendError::Cancelled);
                }
            }
            _ = tokio::time::sleep_until(deadline) => {
                conn_tasks.abort_all();
                return Err(BackendError::Auth("OAuth browser authorization timed out".to_owned()));
            }
            Some(done) = conn_tasks.join_next(), if !conn_tasks.is_empty() => {
                if let Ok(Some(valid)) = done {
                    conn_tasks.abort_all();
                    return Ok(valid);
                }
            }
            accept_res = listener.accept() => {
                if let Ok((stream, _addr)) = accept_res {
                    if conn_tasks.len() < MAX_CONCURRENT_OAUTH_CALLBACK_CONNS {
                        conn_tasks.spawn(handle_oauth_callback_connection(
                            stream,
                            expected_state.to_owned(),
                        ));
                    } else {
                        drop(stream);
                    }
                }
            }
        }
    }
}

fn spawn_session_change_watcher(
    client: Client,
    active: Arc<RwLock<Option<ActiveSdkSession>>>,
    store_dir: PathBuf,
    persistence_guard: Arc<StdMutex<SessionPersistenceGuard>>,
    sync_shutdown_tx: watch::Sender<bool>,
    evt_tx: flume::Sender<BackendEvent>,
) -> AbortHandle {
    let mut rx = client.subscribe_to_session_changes();
    tokio::spawn(async move {
        loop {
            match rx.recv().await {
                Ok(SessionChange::UnknownToken(data)) => {
                    {
                        let mut g = persistence_guard.lock().unwrap_or_else(|p| p.into_inner());
                        g.mark_logged_out();
                    }
                    let _ = sync_shutdown_tx.send(true);
                    let soft_logout = data.soft_logout;
                    // Drop our own `Client` clone before spawning detached cleanup so all
                    // SQLite file handles are released prior to deleting stale store files.
                    drop(rx);
                    drop(client);
                    tokio::spawn(async move {
                        let prev = {
                            let mut guard = active.write().await;
                            guard.take()
                        };
                        if let Some(mut session) = prev {
                            session.stop_background_tasks().await;
                            drop(session);
                        }
                        if !soft_logout {
                            let dir = store_dir;
                            let _ = tokio::task::spawn_blocking(move || {
                                clean_session_store_files(&dir);
                            })
                            .await;
                        }
                        let _ = evt_tx
                            .send_async(BackendEvent::SessionExpired {
                                reason: "Access and refresh tokens rejected by homeserver"
                                    .to_owned(),
                                soft_logout,
                            })
                            .await;
                    });
                    break;
                }
                Ok(SessionChange::TokensRefreshed) => {
                    tracing::debug!("Homeserver session tokens refreshed cleanly");
                }
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
            }
        }
    })
    .abort_handle()
}

fn spawn_recovery_watcher(client: Client, evt_tx: flume::Sender<BackendEvent>) -> AbortHandle {
    tokio::spawn(async move {
        let initial = client.encryption().recovery().state();
        let initial_mapped = map_sdk_recovery_state(initial);
        let _ = evt_tx
            .send_async(BackendEvent::RecoveryStateChanged(initial_mapped))
            .await;
        emit_recovery_status_snapshot(
            &client,
            &evt_tx,
            Some(map_sdk_recovery_state_kind(initial)),
            None,
        )
        .await;
        let mut stream = pin!(client.encryption().recovery().state_stream());
        while let Some(next_state) = stream.next().await {
            let mapped = map_sdk_recovery_state(next_state);
            if evt_tx
                .send_async(BackendEvent::RecoveryStateChanged(mapped))
                .await
                .is_err()
            {
                break;
            }
            emit_recovery_status_snapshot(
                &client,
                &evt_tx,
                Some(map_sdk_recovery_state_kind(next_state)),
                None,
            )
            .await;
            if matches!(next_state, SdkRecoveryState::Enabled) {
                emit_encryption_status(&client, &evt_tx).await;
                spawn_account_devices_refresh(client.clone(), evt_tx.clone());
            }
        }
    })
    .abort_handle()
}

fn should_emit_verification_state_change(
    last_state: &mut Option<VerificationState>,
    next_state: VerificationState,
) -> bool {
    let previous = *last_state;
    if previous == Some(next_state) {
        return false;
    }
    *last_state = Some(next_state);
    !(previous.is_none() && matches!(next_state, VerificationState::Unknown))
}

async fn drive_verification_state_stream<S, F, Fut>(stream: S, mut on_transition: F)
where
    S: futures_util::Stream<Item = VerificationState>,
    F: FnMut(VerificationState) -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    let mut stream = pin!(stream);
    let mut last_state: Option<VerificationState> = None;
    while let Some(ver_state) = stream.next().await {
        if !should_emit_verification_state_change(&mut last_state, ver_state) {
            continue;
        }
        if !on_transition(ver_state).await {
            break;
        }
    }
}

/// Returns `true` only when the device actually transitions INTO `Verified` from an unverified
/// or unknown prior state (NOT on initial startup hydration of an already-verified session).
#[inline]
fn should_download_room_keys_on_verification_transition(
    prev_state: Option<VerificationState>,
    next_state: VerificationState,
) -> bool {
    matches!(
        (prev_state, next_state),
        (
            Some(VerificationState::Unverified | VerificationState::Unknown),
            VerificationState::Verified
        )
    )
}

fn spawn_verification_state_watcher(
    client: Client,
    maps: Arc<StdMutex<SdkRuntimeMaps>>,
    evt_tx: flume::Sender<BackendEvent>,
) -> AbortHandle {
    tokio::spawn(async move {
        let subscriber = client.encryption().verification_state();
        let mut prev_observed: Option<VerificationState> = None;
        drive_verification_state_stream(subscriber, |ver_state| {
            let should_download =
                should_download_room_keys_on_verification_transition(prev_observed, ver_state);
            prev_observed = Some(ver_state);
            let client = client.clone();
            let maps = Arc::clone(&maps);
            let evt_tx = evt_tx.clone();
            async move {
                if evt_tx.is_disconnected() {
                    return false;
                }
                tracing::info!(
                    verification_state = ?ver_state,
                    "E2EE device verification state changed"
                );
                // Emit local snapshots without calling `request_user_identity` (`/keys/query`),
                // because `matrix-sdk` calls `verification_state.set(...)` unconditionally after
                // own-device `/keys/query` responses, which would otherwise re-notify this watcher.
                emit_encryption_status(&client, &evt_tx).await;
                emit_recovery_status_snapshot(&client, &evt_tx, None, None).await;
                if matches!(ver_state, VerificationState::Verified) {
                    spawn_account_devices_refresh(client.clone(), evt_tx.clone());
                    if should_download {
                        download_room_keys_for_known_rooms(&client, &maps).await;
                    }
                }
                !evt_tx.is_disconnected()
            }
        })
        .await;
    })
    .abort_handle()
}

fn spawn_room_keys_watcher(
    client: Client,
    maps: Arc<StdMutex<SdkRuntimeMaps>>,
    evt_tx: flume::Sender<BackendEvent>,
) -> AbortHandle {
    tokio::spawn(async move {
        let Some(stream) = client.encryption().room_keys_received_stream().await else {
            return;
        };
        let mut stream = pin!(stream);
        while let Some(batch_res) = stream.next().await {
            let Ok(keys) = batch_res else {
                continue;
            };
            for key_info in keys {
                let room_id_str = key_info.room_id.to_string();
                let candidates = {
                    let mut guard = lock_maps(&maps);
                    guard.take_utds_for_session(&room_id_str, &key_info.session_id)
                };
                if candidates.is_empty() {
                    continue;
                }
                let Some(room) = client.get_room(&key_info.room_id) else {
                    continue;
                };
                let is_encrypted = matches!(room.encryption_state(), EncryptionState::Encrypted);
                for utd in candidates {
                    if let Ok(tl_ev) = room.decrypt_event(&utd.raw, None).await {
                        if dispatch_decrypted_timeline_event(
                            &client,
                            &room_id_str,
                            &tl_ev,
                            is_encrypted,
                            &maps,
                            &evt_tx,
                        )
                        .await
                        {
                            let mut guard = lock_maps(&maps);
                            guard.utd_retry_tracker.record_success(&(
                                room_id_str.clone(),
                                key_info.session_id.clone(),
                            ));
                            guard
                                .utd_retry_tracker
                                .record_success(&(room_id_str.clone(), utd.event_id.clone()));
                        } else {
                            lock_maps(&maps).record_utd(utd);
                        }
                    } else {
                        lock_maps(&maps).record_utd(utd);
                    }
                }
            }
        }
    })
    .abort_handle()
}

impl MatrixSdkBackend {
    pub fn new() -> Self {
        Self::default()
    }

    async fn install_session(
        &self,
        client: Client,
        homeserver_url: String,
        store_dir: PathBuf,
        persistence_guard: Arc<StdMutex<SessionPersistenceGuard>>,
        evt_tx: flume::Sender<BackendEvent>,
    ) -> Result<SessionMeta, BackendError> {
        // Shut down any prior session cleanly before installing the new one.
        self.stop_existing_session().await;

        let user_id = client
            .user_id()
            .ok_or(BackendError::NotAuthenticated)?
            .to_string();
        let device_id = client
            .device_id()
            .ok_or(BackendError::NotAuthenticated)?
            .to_string();

        let cross_signing_ready = client
            .encryption()
            .cross_signing_status()
            .await
            .is_some_and(|st| st.is_complete());

        let maps = Arc::new(StdMutex::new(SdkRuntimeMaps {
            active_room_id: Arc::clone(&self.active_room_id),
            ..SdkRuntimeMaps::default()
        }));
        register_client_handlers(&client, &maps, &evt_tx);

        // Warm own display name into `display_name_cache` without blocking session setup.
        {
            let client_own = client.clone();
            let maps_own = Arc::clone(&maps);
            let own_uid = user_id.clone();
            let own_name_abort = tokio::spawn(async move {
                if let Ok(Some(name)) = client_own.account().get_display_name().await {
                    let trimmed = name.trim();
                    if !trimmed.is_empty() {
                        lock_maps(&maps_own)
                            .display_name_cache
                            .insert(own_uid, trimmed.to_owned());
                    }
                }
            })
            .abort_handle();
            lock_maps(&maps).watcher_aborts.push(own_name_abort);
        }

        let (e2ee_init_tx, e2ee_init_rx) = watch::channel(false);
        let e2ee_init_abort = {
            let client_e2ee = client.clone();
            let evt_tx_e2ee = evt_tx.clone();
            tokio::spawn(async move {
                // Consume SDK E2EE initialization in a single tracked task so background sync
                // and recovery commands never contend with `setup_e2ee` on `cache.account` /
                // `private_identity` async mutexes (AB-BA deadlock in matrix-sdk-crypto 0.19.1)
                // or compete over the one-shot `setup_e2ee.take()` handle.
                client_e2ee
                    .encryption()
                    .wait_for_e2ee_initialization_tasks()
                    .await;
                let _ = e2ee_init_tx.send(true);
                emit_encryption_status(&client_e2ee, &evt_tx_e2ee).await;
                emit_recovery_status_snapshot(&client_e2ee, &evt_tx_e2ee, None, None).await;
            })
            .abort_handle()
        };

        let (sync_shutdown_tx, sync_shutdown_rx) = watch::channel(false);
        let session_change_abort = spawn_session_change_watcher(
            client.clone(),
            Arc::clone(&self.active),
            store_dir.clone(),
            Arc::clone(&persistence_guard),
            sync_shutdown_tx.clone(),
            evt_tx.clone(),
        );
        let recovery_abort = spawn_recovery_watcher(client.clone(), evt_tx.clone());
        let verification_state_abort =
            spawn_verification_state_watcher(client.clone(), Arc::clone(&maps), evt_tx.clone());
        let room_keys_abort =
            spawn_room_keys_watcher(client.clone(), Arc::clone(&maps), evt_tx.clone());
        {
            let mut guard = lock_maps(&maps);
            guard.watcher_aborts.push(e2ee_init_abort);
            guard.watcher_aborts.push(session_change_abort);
            guard.watcher_aborts.push(recovery_abort);
            guard.watcher_aborts.push(verification_state_abort);
            guard.watcher_aborts.push(room_keys_abort);
        }

        let msc4140_supported = Arc::new(StdMutex::new(None));
        let msc3026_busy_supported = Arc::new(StdMutex::new(None));
        let presence_api_disabled = Arc::new(AtomicBool::new(false));
        let shutdown_offline_sent = Arc::new(AtomicBool::new(false));

        // Seed initial sync presence BEFORE starting background sync so an `Invisible` or `DND`
        // account never flashes `online` on its very first `/sync` request.
        let mut seeded_status = *self
            .initial_user_status
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let ev_type = GlobalAccountDataEventType::from(RATRIX_PRESENCE_EVENT_TYPE);
        if let Ok(Some(raw_content)) = client.account().account_data_raw(ev_type).await {
            if let Ok(content) = serde_json::from_str::<serde_json::Value>(raw_content.json().get())
            {
                if let Some(parsed) = parse_ratrix_presence_json(&content) {
                    seeded_status = parsed;
                    let _ = evt_tx
                        .send_async(BackendEvent::UserStatusAccountDataLoaded { status: parsed })
                        .await;
                }
            }
        }
        let initial_target = resolve_matrix_presence_target(seeded_status, false);
        let _ = client
            .set_presence(
                PresenceState::from(initial_target.sync_presence.as_str()),
                None,
                false,
            )
            .await;
        let current_status = Arc::new(StdMutex::new(seeded_status));

        let sync_join = spawn_background_sync(
            client.clone(),
            Arc::clone(&maps),
            evt_tx.clone(),
            e2ee_init_rx.clone(),
            sync_shutdown_rx,
            Arc::clone(&msc4140_supported),
            Arc::clone(&msc3026_busy_supported),
            Arc::clone(&presence_api_disabled),
            Arc::clone(&current_status),
            Arc::clone(&self.active_local_call_room),
        );

        let meta = SessionMeta {
            homeserver_url: homeserver_url.clone(),
            user_id,
            device_id,
            cross_signing_ready,
        };

        let mut guard = self.active.write().await;
        *guard = Some(ActiveSdkSession {
            client,
            homeserver_url,
            store_dir,
            persistence_guard,
            e2ee_init_rx,
            sync_shutdown_tx,
            sync_join: Some(sync_join),
            evt_tx,
            maps,
            msc4140_supported,
            msc3026_busy_supported,
            presence_api_disabled,
            current_status,
            shutdown_offline_sent,
        });

        Ok(meta)
    }

    async fn clear_pending_oauth_if_generation(&self, generation: u64) {
        let mut guard = self.pending_oauth.write().await;
        if guard.as_ref().is_some_and(|p| p.generation == generation) {
            *guard = None;
        }
    }

    async fn stop_existing_session(&self) {
        self.clear_in_flight_coalescers();
        let prev = {
            let mut guard = self.active.write().await;
            guard.take()
        };
        if let Some(mut session) = prev {
            session.stop_background_tasks().await;
            drop(session);
        }
    }

    /// Exposes the currently authenticated `matrix_sdk::Client` so `ratrix-rtc` can reuse the
    /// single Sliding Sync session, encrypted SQLite store, and `vodozemac` Olm machine.
    pub async fn sdk_client(&self) -> Option<Client> {
        let guard = self.active.read().await;
        guard.as_ref().map(|active| active.client.clone())
    }

    /// Updates the currently active local RTC call room (`Some(room_id)` while joining/connected,
    /// `None` when idle) so startup/reconnect self-zombie sweeps never touch an active local call.
    pub fn set_local_call_room(&self, room_id: Option<String>) {
        *self
            .active_local_call_room
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = room_id.filter(|r| !r.trim().is_empty());
    }

    /// Returns the currently active local RTC call room, if any.
    pub fn active_local_call_room(&self) -> Option<String> {
        self.active_local_call_room
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    /// Sets the local pre-sync fallback user status loaded from `rtc_prefs.json` before
    /// session restore begins. Always overwritten once `dev.ratrix.presence` syncs from server.
    pub fn set_initial_user_status(&self, status: SelectableUserStatus) {
        *self
            .initial_user_status
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = status;
    }

    /// Returns whether the active session's homeserver advertises
    /// `unstable_features["org.matrix.msc4140"] == true` in `/_matrix/client/versions`.
    ///
    /// Queries `/_matrix/client/versions` at most once per session (cached on `ActiveSdkSession`,
    /// reusing the initial sync version discovery with zero repeated polling).
    pub async fn supports_msc4140_delayed_events(&self) -> bool {
        let (client, cache, msc3026_cache) = {
            let guard = self.active.read().await;
            let Some(active) = guard.as_ref() else {
                return false;
            };
            if let Some(cached) = *active
                .msc4140_supported
                .lock()
                .unwrap_or_else(|p| p.into_inner())
            {
                return cached;
            }
            (
                active.client.clone(),
                Arc::clone(&active.msc4140_supported),
                Arc::clone(&active.msc3026_busy_supported),
            )
        };

        match client.supported_versions().await {
            Ok(supported) => {
                let enabled = supports_msc4140_from_versions(&supported);
                let msc3026_busy = supports_msc3026_busy_from_versions(&supported);
                *cache.lock().unwrap_or_else(|p| p.into_inner()) = Some(enabled);
                *msc3026_cache.lock().unwrap_or_else(|p| p.into_inner()) = Some(msc3026_busy);
                tracing::debug!(
                    msc4140_supported = enabled,
                    msc3026_busy_supported = msc3026_busy,
                    "Cached homeserver capabilities from /_matrix/client/versions"
                );
                enabled
            }
            Err(err) => {
                tracing::debug!(
                    ?err,
                    "Failed querying /_matrix/client/versions for MSC4140 capability; falling back to short TTL"
                );
                false
            }
        }
    }

    /// Reads the local user's authoritative call power-level tuple
    /// `(local_power_level, events_default, call_member_level)` for `room_id`, consulting the
    /// `matrix-sdk` local store first and querying the homeserver `m.room.power_levels` state
    /// event if not yet cached. Used by `rtc_host` before enabling outbound mic publishing on
    /// cold-join so server-muted users cannot bypass their mute on restart/first join.
    pub async fn local_room_call_power_levels(&self, room_id: &str) -> Option<(i64, i64, i64)> {
        let trimmed = room_id.trim();
        if trimmed.is_empty() {
            return None;
        }
        let parsed = RoomId::parse(trimmed).ok()?;
        let (client, maps) = {
            let guard = self.active.read().await;
            let active = guard.as_ref()?;
            (active.client.clone(), Arc::clone(&active.maps))
        };
        let me = client.user_id()?;
        let room = client
            .get_room(&parsed)
            .filter(|r| r.state() == RoomState::Joined && !r.is_space())?;
        let power_levels = fetch_authoritative_power_levels(&client, &room).await;
        let tuple = extract_room_call_power_levels_tuple(&power_levels, me);
        record_emitted_room_power_levels(&maps, trimmed, tuple);
        Some(tuple)
    }

    async fn wait_for_active_e2ee_init(&self) -> Result<(), BackendError> {
        let mut e2ee_init_rx = {
            let guard = self.active.read().await;
            let active = guard.as_ref().ok_or(BackendError::NotAuthenticated)?;
            active.e2ee_init_rx.clone()
        };
        if wait_for_e2ee_init(&mut e2ee_init_rx).await {
            Ok(())
        } else {
            Err(BackendError::NotAuthenticated)
        }
    }

    async fn with_client<F, Fut, T>(&self, f: F) -> Result<T, BackendError>
    where
        F: FnOnce(
            Client,
            Arc<StdMutex<SdkRuntimeMaps>>,
            flume::Sender<BackendEvent>,
            String,
        ) -> Fut,
        Fut: std::future::Future<Output = Result<T, BackendError>>,
    {
        let (client, maps, evt_tx, hs) = {
            let guard = self.active.read().await;
            let active = guard.as_ref().ok_or(BackendError::NotAuthenticated)?;
            (
                active.client.clone(),
                Arc::clone(&active.maps),
                active.evt_tx.clone(),
                active.homeserver_url.clone(),
            )
        };
        f(client, maps, evt_tx, hs).await
    }
}

impl MatrixBackend for MatrixSdkBackend {
    async fn trim_transient_caches(&self) {
        let maps = {
            let guard = self.active.read().await;
            guard.as_ref().map(|active| Arc::clone(&active.maps))
        };
        if let Some(maps) = maps {
            let mut guard = maps.lock().unwrap_or_else(|e| e.into_inner());
            guard.trim_transient_caches();
        }
    }

    async fn discover_homeserver_auth(
        &self,
        input: &str,
    ) -> Result<HomeserverAuthDiscovery, BackendError> {
        let trimmed = input.trim();
        if trimmed.is_empty() {
            return Err(BackendError::InvalidInput(
                "homeserver URL or domain is required".to_owned(),
            ));
        }

        let client = Client::builder()
            .server_name_or_homeserver_url(trimmed)
            .build()
            .await
            .map_err(|e| BackendError::Auth(format!("homeserver discovery failed: {e}")))?;

        let resolved_homeserver_url = client.homeserver().to_string();
        match client.oauth().server_metadata().await {
            Ok(meta) => {
                let password_supported = check_password_login_supported(&client).await;
                Ok(homeserver_discovery_from_oauth_metadata(
                    trimmed,
                    resolved_homeserver_url,
                    &meta,
                    password_supported,
                ))
            }
            Err(err) if err.is_not_supported() => {
                let password_supported = check_password_login_supported(&client).await;
                Ok(HomeserverAuthDiscovery {
                    input: trimmed.to_owned(),
                    resolved_homeserver_url,
                    oauth_supported: false,
                    oauth_issuer: None,
                    oauth_create_account_supported: false,
                    account_management_url: None,
                    password_supported,
                })
            }
            Err(err) => {
                // Self-hosted proxies often return non-404 errors (403/405/500/HTML) for OAuth
                // discovery; probe legacy password login flows before failing discovery.
                let password_supported = check_password_login_supported(&client).await;
                if password_supported {
                    tracing::info!(
                        ?err,
                        homeserver = %resolved_homeserver_url,
                        "OAuth metadata discovery returned non-404 error; falling back to password login"
                    );
                    Ok(HomeserverAuthDiscovery {
                        input: trimmed.to_owned(),
                        resolved_homeserver_url,
                        oauth_supported: false,
                        oauth_issuer: None,
                        oauth_create_account_supported: false,
                        account_management_url: None,
                        password_supported: true,
                    })
                } else {
                    Err(BackendError::Auth(format!("OAuth discovery failed: {err}")))
                }
            }
        }
    }

    async fn start_oauth_login(
        &self,
        cfg: OAuthLoginConfig,
        evt_tx: flume::Sender<BackendEvent>,
    ) -> Result<SessionMeta, BackendError> {
        // Register pending OAuth with a monotonic generation ID BEFORE any awaitable setup
        // (listener bind, SDK client build, or `oauth.login().build().await`) so an early
        // cancel cannot race past registration.
        let generation = self.oauth_generation.fetch_add(1, Ordering::SeqCst) + 1;
        let (cancel_tx, mut cancel_rx) = watch::channel(false);
        let prior_pending = {
            let mut guard = self.pending_oauth.write().await;
            guard.replace(PendingOAuthState {
                generation,
                cancel_tx,
                client: None,
                csrf_state: None,
            })
        };
        if let Some(prev) = prior_pending {
            let _ = prev.cancel_tx.send(true);
            if let (Some(prev_client), Some(prev_state)) = (prev.client, prev.csrf_state) {
                prev_client.oauth().abort_login(&prev_state).await;
            }
        }

        // Stop any active session and remove stale store files before opening a fresh store
        // so a new device_id never hits `CryptoStoreError::MismatchedAccount`.
        self.stop_existing_session().await;
        if *cancel_rx.borrow() {
            self.clear_pending_oauth_if_generation(generation).await;
            return Err(BackendError::Cancelled);
        }

        std::fs::create_dir_all(&cfg.store_dir)
            .map_err(|e| BackendError::Store(format!("failed to create store dir: {e}")))?;
        let store_dir_for_clean = cfg.store_dir.clone();
        let _ = tokio::task::spawn_blocking(move || {
            clean_session_store_files(&store_dir_for_clean);
        })
        .await;

        let (listener, port) = tokio::select! {
            biased;
            _ = cancel_rx.changed() => {
                self.clear_pending_oauth_if_generation(generation).await;
                return Err(BackendError::Cancelled);
            }
            res = bind_loopback_listener() => match res {
                Ok(bound) => bound,
                Err(err) => {
                    self.clear_pending_oauth_if_generation(generation).await;
                    return Err(err);
                }
            },
        };
        let runtime_redirect_uri = build_runtime_loopback_uri(port);
        let runtime_redirect_url = Url::parse(&runtime_redirect_uri)
            .map_err(|e| BackendError::InvalidInput(format!("invalid redirect URI: {e}")))?;

        let client = tokio::select! {
            biased;
            _ = cancel_rx.changed() => {
                self.clear_pending_oauth_if_generation(generation).await;
                return Err(BackendError::Cancelled);
            }
            res = build_sdk_client(
                cfg.homeserver_input.trim(),
                false,
                &cfg.store_dir,
                cfg.store_passphrase.expose(),
            ) => match res {
                Ok(client) => client,
                Err(err) => {
                    self.clear_pending_oauth_if_generation(generation).await;
                    return Err(err);
                }
            },
        };

        let resolved_homeserver_url = client.homeserver().to_string();
        let persistence_guard = Arc::new(StdMutex::new(SessionPersistenceGuard::new(
            cfg.store_dir.clone(),
            cfg.store_passphrase.expose().to_owned(),
            resolved_homeserver_url.clone(),
        )));
        attach_session_callbacks(&client, Arc::clone(&persistence_guard))?;

        let client_uri_str =
            resolve_oauth_client_uri(std::env::var("RATRIX_OAUTH_CLIENT_URI").ok().as_deref());
        let client_uri = Url::parse(&client_uri_str)
            .map_err(|e| BackendError::InvalidInput(format!("invalid client_uri: {e}")))?;

        let portless_reg =
            build_oauth_registration_data(&build_registered_loopback_uri(), &client_uri)?;
        let oauth = client.oauth();

        let build_auth_fut = async {
            let mut primary =
                oauth.login(runtime_redirect_url.clone(), None, Some(portless_reg), None);
            if cfg.prompt_create {
                primary = primary.prompt(vec![OAuthPrompt::Create]);
            }
            match primary.build().await {
                Ok(data) => Ok(data),
                Err(err)
                    if err
                        .to_string()
                        .to_ascii_lowercase()
                        .contains("invalid_redirect_uri") =>
                {
                    let exact_reg =
                        build_oauth_registration_data(&runtime_redirect_uri, &client_uri)?;
                    let mut fallback =
                        oauth.login(runtime_redirect_url.clone(), None, Some(exact_reg), None);
                    if cfg.prompt_create {
                        fallback = fallback.prompt(vec![OAuthPrompt::Create]);
                    }
                    fallback
                        .build()
                        .await
                        .map_err(|e| BackendError::Auth(format!("OAuth login init failed: {e}")))
                }
                Err(err) => Err(BackendError::Auth(format!(
                    "OAuth login init failed: {e}",
                    e = err
                ))),
            }
        };

        let auth_data = tokio::select! {
            biased;
            _ = cancel_rx.changed() => {
                self.clear_pending_oauth_if_generation(generation).await;
                return Err(BackendError::Cancelled);
            }
            res = build_auth_fut => match res {
                Ok(data) => data,
                Err(err) => {
                    self.clear_pending_oauth_if_generation(generation).await;
                    return Err(err);
                }
            },
        };

        let still_current = {
            let mut guard = self.pending_oauth.write().await;
            if let Some(pending) = guard.as_mut().filter(|p| p.generation == generation) {
                if *cancel_rx.borrow() {
                    *guard = None;
                    false
                } else {
                    pending.client = Some(client.clone());
                    pending.csrf_state = Some(auth_data.state.clone());
                    true
                }
            } else {
                false
            }
        };
        if !still_current {
            oauth.abort_login(&auth_data.state).await;
            return Err(BackendError::Cancelled);
        }

        let _ = evt_tx
            .send_async(BackendEvent::OAuthBrowserReady {
                homeserver_url: resolved_homeserver_url.clone(),
                authorization_url: auth_data.url.to_string(),
                redirect_uri: runtime_redirect_uri,
            })
            .await;

        let callback_res =
            wait_for_oauth_callback(listener, auth_data.state.secret(), cancel_rx).await;
        self.clear_pending_oauth_if_generation(generation).await;

        let (raw_query, outcome) = match callback_res {
            Ok(pair) => pair,
            Err(err) => {
                oauth.abort_login(&auth_data.state).await;
                return Err(err);
            }
        };

        if matches!(outcome, CallbackOutcome::MissingParams) {
            oauth.abort_login(&auth_data.state).await;
            return Err(BackendError::Auth(
                "OAuth callback missing code/state query parameters".to_owned(),
            ));
        }

        if let Err(err) = oauth
            .finish_login(UrlOrQuery::Query(raw_query.expose().to_owned()))
            .await
        {
            oauth.abort_login(&auth_data.state).await;
            let msg = err.to_string();
            if msg.to_ascii_lowercase().contains("cancelled") {
                return Err(BackendError::Cancelled);
            }
            return Err(BackendError::Auth(format!(
                "OAuth token exchange failed: {msg}"
            )));
        }

        let auth_session = client
            .session()
            .ok_or_else(|| BackendError::Auth("missing session after OAuth login".to_owned()))?;
        if let Some(envelope) = auth_session_to_envelope(&resolved_homeserver_url, &auth_session) {
            save_persistence_guard_blocking(Arc::clone(&persistence_guard), envelope).await?;
        }

        self.install_session(
            client,
            resolved_homeserver_url,
            cfg.store_dir,
            persistence_guard,
            evt_tx,
        )
        .await
    }

    async fn cancel_oauth_login(&self) -> Result<(), BackendError> {
        let pending = {
            let mut guard = self.pending_oauth.write().await;
            guard.take()
        };
        if let Some(p) = pending {
            let _ = p.cancel_tx.send(true);
            if let (Some(client), Some(state)) = (p.client, p.csrf_state) {
                client.oauth().abort_login(&state).await;
            }
        }
        Ok(())
    }

    async fn login(
        &self,
        cfg: LoginConfig,
        evt_tx: flume::Sender<BackendEvent>,
    ) -> Result<SessionMeta, BackendError> {
        let _ = self.cancel_oauth_login().await;
        // Stop any active session and clean stale SQLite/session files before fresh login
        // so a new device_id or account never triggers `CryptoStoreError::MismatchedAccount`.
        self.stop_existing_session().await;

        std::fs::create_dir_all(&cfg.store_dir)
            .map_err(|e| BackendError::Store(format!("failed to create store dir: {e}")))?;
        let store_dir_for_clean = cfg.store_dir.clone();
        let _ = tokio::task::spawn_blocking(move || {
            clean_session_store_files(&store_dir_for_clean);
        })
        .await;

        let client = build_sdk_client(
            cfg.homeserver_url.trim(),
            false,
            &cfg.store_dir,
            cfg.store_passphrase.expose(),
        )
        .await?;

        let resolved_homeserver_url = client.homeserver().to_string();
        let persistence_guard = Arc::new(StdMutex::new(SessionPersistenceGuard::new(
            cfg.store_dir.clone(),
            cfg.store_passphrase.expose().to_owned(),
            resolved_homeserver_url.clone(),
        )));
        attach_session_callbacks(&client, Arc::clone(&persistence_guard))?;

        let login_res = client
            .matrix_auth()
            .login_username(&cfg.username, cfg.password.expose())
            .initial_device_display_name("Ratrix Desktop")
            .request_refresh_token()
            .await;

        if let Err(err) = login_res {
            // Fall back smoothly without `refresh_token` if a Synapse/Dendrite node rejects it.
            let msg = err.to_string();
            if msg.contains("M_INVALID_PARAM") || msg.contains("M_UNRECOGNIZED") {
                client
                    .matrix_auth()
                    .login_username(&cfg.username, cfg.password.expose())
                    .initial_device_display_name("Ratrix Desktop")
                    .await
                    .map_err(|e| BackendError::Auth(e.to_string()))?;
            } else {
                return Err(BackendError::Auth(msg));
            }
        }

        let auth_session = client
            .session()
            .ok_or_else(|| BackendError::Auth("missing session after login".to_owned()))?;
        if let Some(envelope) = auth_session_to_envelope(&resolved_homeserver_url, &auth_session) {
            save_persistence_guard_blocking(Arc::clone(&persistence_guard), envelope).await?;
        }

        self.install_session(
            client,
            resolved_homeserver_url,
            cfg.store_dir,
            persistence_guard,
            evt_tx,
        )
        .await
    }

    async fn restore_session(
        &self,
        cfg: RestoreConfig,
        evt_tx: flume::Sender<BackendEvent>,
    ) -> Result<SessionMeta, BackendError> {
        let store_dir_for_read = cfg.store_dir.clone();
        let store_pass_for_read = cfg.store_passphrase.clone();
        let envelope = tokio::task::spawn_blocking(move || {
            read_encrypted_session_file(&store_dir_for_read, store_pass_for_read.expose())
        })
        .await
        .map_err(|e| BackendError::Store(format!("session read task panicked: {e}")))?
        .map_err(BackendError::Store)?;

        let client = build_sdk_client(
            &envelope.homeserver_url,
            true,
            &cfg.store_dir,
            cfg.store_passphrase.expose(),
        )
        .await?;

        let persistence_guard = Arc::new(StdMutex::new(SessionPersistenceGuard::new(
            cfg.store_dir.clone(),
            cfg.store_passphrase.expose().to_owned(),
            envelope.homeserver_url.clone(),
        )));
        attach_session_callbacks(&client, Arc::clone(&persistence_guard))?;

        let has_refresh_token = persisted_auth_has_refresh_token(&envelope.auth);
        let auth_session: AuthSession = match &envelope.auth {
            PersistedAuthSession::Matrix { meta, tokens } => {
                let user_id: OwnedUserId = UserId::parse(&meta.user_id)
                    .map_err(|e| BackendError::Store(format!("invalid restored user_id: {e}")))?;
                let device_id: OwnedDeviceId = OwnedDeviceId::from(meta.device_id.as_str());
                AuthSession::Matrix(MatrixSession {
                    meta: SdkSessionMeta { user_id, device_id },
                    tokens: SessionTokens {
                        access_token: tokens.access_token.clone(),
                        refresh_token: tokens.refresh_token.clone(),
                    },
                })
            }
            PersistedAuthSession::OAuth {
                client_id,
                meta,
                tokens,
            } => {
                let user_id: OwnedUserId = UserId::parse(&meta.user_id)
                    .map_err(|e| BackendError::Store(format!("invalid restored user_id: {e}")))?;
                let device_id: OwnedDeviceId = OwnedDeviceId::from(meta.device_id.as_str());
                AuthSession::OAuth(Box::new(OAuthSession {
                    client_id: ClientId::new(client_id.clone()),
                    user: UserSession {
                        meta: SdkSessionMeta { user_id, device_id },
                        tokens: SessionTokens {
                            access_token: tokens.access_token.clone(),
                            refresh_token: tokens.refresh_token.clone(),
                        },
                    },
                }))
            }
        };

        client
            .restore_session(auth_session)
            .await
            .map_err(|e| BackendError::Store(format!("failed to restore session: {e}")))?;

        let _ =
            run_pre_fanout_refresh_gate(has_refresh_token, PRE_FANOUT_REFRESH_GATE_TIMEOUT, || {
                client.whoami()
            })
            .await;

        let meta = self
            .install_session(
                client,
                envelope.homeserver_url.clone(),
                cfg.store_dir,
                persistence_guard,
                evt_tx,
            )
            .await?;
        tracing::info!(
            user_id = %meta.user_id,
            device_id = %meta.device_id,
            "session_auto_restored"
        );
        Ok(meta)
    }

    async fn logout(&self) -> Result<(), BackendError> {
        let _ = self.cancel_oauth_login().await;
        self.clear_in_flight_coalescers();
        self.typing_debounce
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clear();
        *self
            .active_room_id
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = None;
        let prev = {
            let mut guard = self.active.write().await;
            guard.take()
        };
        if let Some(mut active) = prev {
            lock_maps(&active.maps)
                .backup_key_coordinator
                .clear_negative_cache();
            {
                let mut pg = active
                    .persistence_guard
                    .lock()
                    .unwrap_or_else(|p| p.into_inner());
                pg.mark_logged_out();
            }
            active.stop_background_tasks().await;
            match active.client.auth_api() {
                Some(AuthApi::OAuth(oauth)) => {
                    if let Err(err) = oauth.logout().await {
                        tracing::debug!(?err, "OAuth logout returned non-fatal error");
                    }
                }
                Some(AuthApi::Matrix(matrix_auth)) => {
                    if let Err(err) = matrix_auth.logout().await {
                        tracing::debug!(?err, "Homeserver logout returned non-fatal error");
                    }
                }
                Some(_) | None => {}
            }
            let store_dir = active.store_dir.clone();
            // Drop Client and SQLite handles before deleting session envelope and DB files.
            drop(active);
            clean_session_store_files(&store_dir);
        }
        Ok(())
    }

    async fn shutdown(&self) -> Result<(), BackendError> {
        self.clear_in_flight_coalescers();
        self.typing_debounce
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clear();
        *self
            .active_room_id
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = None;
        self.stop_existing_session().await;
        Ok(())
    }

    async fn create_space(
        &self,
        name: String,
        topic: Option<String>,
        invite_user_ids: Vec<String>,
    ) -> Result<String, BackendError> {
        let pending_name = name.trim().to_owned();
        let pending_topic = topic.as_deref().map(str::trim).unwrap_or("").to_owned();
        let req = build_create_space_request(&name, topic.as_deref(), &invite_user_ids)?;
        self.with_client(|client, maps, evt_tx, _hs| async move {
            if let Some(me) = client.user_id() {
                if req.invite.iter().any(|uid| uid == me) {
                    return Err(BackendError::InvalidInput(
                        "You cannot invite yourself to a Space you are creating.".to_owned(),
                    ));
                }
            }
            let room = client
                .create_room(req)
                .await
                .map_err(|e| BackendError::Protocol(e.to_string()))?;

            let space_id = room.room_id().to_string();
            lock_maps(&maps).record_pending_created_space(
                space_id.clone(),
                PendingCreatedSpaceMeta {
                    name: pending_name,
                    topic: pending_topic,
                    recorded_at: Instant::now(),
                },
            );
            emit_topology_snapshot(&client, &maps, &evt_tx).await;
            Ok(space_id)
        })
        .await
    }

    async fn update_space_profile(
        &self,
        space_id: &str,
        name: Option<String>,
        topic: Option<String>,
    ) -> Result<(), BackendError> {
        let space_id_owned = space_id.trim().to_owned();
        if space_id_owned.is_empty() || space_id_owned == SYNTHETIC_DM_SPACE_ID {
            return Err(BackendError::InvalidInput(
                "invalid space_id for profile update".to_owned(),
            ));
        }
        if name.is_none() && topic.is_none() {
            return Err(BackendError::InvalidInput(
                "specify a new Space name or topic to update".to_owned(),
            ));
        }
        let normalized_name = match name {
            Some(raw) => {
                let trimmed = raw.trim().to_owned();
                if trimmed.is_empty() {
                    return Err(BackendError::InvalidInput(
                        "Space name cannot be empty".to_owned(),
                    ));
                }
                Some(trimmed)
            }
            None => None,
        };
        let normalized_topic = topic.map(|t| t.trim().to_owned());

        self.with_client(|client, maps, evt_tx, _hs| async move {
            let parsed = RoomId::parse(&space_id_owned).map_err(|e| {
                BackendError::InvalidInput(format!("invalid space_id `{space_id_owned}`: {e}"))
            })?;
            let room = client
                .get_room(&parsed)
                .filter(|r| r.state() == RoomState::Joined)
                .ok_or_else(|| BackendError::RoomNotFound(space_id_owned.clone()))?;

            if let Some(new_name) = normalized_name {
                let current_name = room.name().unwrap_or_default();
                if new_name != current_name {
                    room.set_name(new_name)
                        .await
                        .map_err(|e| BackendError::Protocol(e.to_string()))?;
                }
            }
            if let Some(new_topic) = normalized_topic {
                let current_topic = room.topic().unwrap_or_default();
                if new_topic != current_topic {
                    room.set_room_topic(&new_topic)
                        .await
                        .map_err(|e| BackendError::Protocol(e.to_string()))?;
                }
            }

            emit_topology_snapshot(&client, &maps, &evt_tx).await;
            Ok(())
        })
        .await
    }

    async fn set_space_avatar(&self, space_id: &str, path: PathBuf) -> Result<(), BackendError> {
        let space_id_owned = space_id.trim().to_owned();
        if space_id_owned.is_empty() || space_id_owned == SYNTHETIC_DM_SPACE_ID {
            return Err(BackendError::InvalidInput(
                "invalid space_id for avatar update".to_owned(),
            ));
        }
        if path.as_os_str().is_empty() || path.to_str().is_some_and(|s| s.trim().is_empty()) {
            return Err(BackendError::InvalidInput(
                "avatar file path cannot be empty".to_owned(),
            ));
        }

        let (bytes, mime_str) =
            tokio::task::spawn_blocking(move || read_and_validate_space_avatar(&path))
                .await
                .map_err(|e| {
                    BackendError::Protocol(format!("failed to join avatar read task: {e}"))
                })??;
        let mime: Mime = mime_str.parse().map_err(|e| {
            BackendError::InvalidInput(format!("invalid avatar MIME `{mime_str}`: {e}"))
        })?;

        self.with_client(|client, maps, evt_tx, _hs| async move {
            let parsed = RoomId::parse(&space_id_owned).map_err(|e| {
                BackendError::InvalidInput(format!("invalid space_id `{space_id_owned}`: {e}"))
            })?;
            let room = client
                .get_room(&parsed)
                .filter(|r| r.state() == RoomState::Joined)
                .ok_or_else(|| BackendError::RoomNotFound(space_id_owned.clone()))?;

            room.upload_avatar(&mime, bytes, None)
                .await
                .map_err(|e| BackendError::Protocol(e.to_string()))?;

            emit_topology_snapshot(&client, &maps, &evt_tx).await;
            Ok(())
        })
        .await
    }

    async fn add_room_to_space(&self, space_id: &str, room_id: &str) -> Result<(), BackendError> {
        self.add_space_child(space_id, room_id, false).await
    }

    async fn remove_room_from_space(
        &self,
        space_id: &str,
        room_id: &str,
    ) -> Result<(), BackendError> {
        self.remove_space_child(space_id, room_id).await
    }

    async fn leave_space(&self, space_id: &str) -> Result<(), BackendError> {
        let space_id_owned = space_id.trim().to_owned();
        if space_id_owned.is_empty() || space_id_owned == SYNTHETIC_DM_SPACE_ID {
            return Err(BackendError::InvalidInput(
                "invalid space_id to leave".to_owned(),
            ));
        }
        self.with_client(|client, maps, evt_tx, _hs| async move {
            let parsed = RoomId::parse(&space_id_owned).map_err(|e| {
                BackendError::InvalidInput(format!("invalid space_id `{space_id_owned}`: {e}"))
            })?;
            let room = client
                .get_room(&parsed)
                .ok_or_else(|| BackendError::RoomNotFound(space_id_owned.clone()))?;
            room.leave()
                .await
                .map_err(|e| BackendError::Protocol(e.to_string()))?;
            {
                let mut guard = lock_maps(&maps);
                guard.remove_pending_created_space(&space_id_owned);
                guard.invalidate_space_hierarchy(&space_id_owned);
            }
            emit_topology_snapshot(&client, &maps, &evt_tx).await;
            Ok(())
        })
        .await
    }

    async fn fetch_space_hierarchy(
        &self,
        space_id: &str,
    ) -> Result<Vec<SpaceChildPreview>, BackendError> {
        let space_id_owned = space_id.trim().to_owned();
        if space_id_owned.is_empty() || space_id_owned == SYNTHETIC_DM_SPACE_ID {
            return Ok(Vec::new());
        }
        self.with_client(|client, maps, _evt_tx, _hs| async move {
            let parsed_space = RoomId::parse(&space_id_owned).map_err(|e| {
                BackendError::InvalidInput(format!("invalid space_id `{space_id_owned}`: {e}"))
            })?;

            let now = Instant::now();
            if let Some(cached) = lock_maps(&maps).get_cached_space_hierarchy(&space_id_owned, now)
            {
                return Ok(cached);
            }

            let mut req = space_hierarchy_v1::Request::new(parsed_space.clone());
            req.max_depth = Some(UInt::from(1u32));
            req.suggested_only = false;

            let local_space_room = client.get_room(&parsed_space);
            match client.send(req).await {
                Ok(resp) => {
                    let mut child_via: HashMap<OwnedRoomId, Vec<String>> = HashMap::new();
                    for chunk in &resp.rooms {
                        if chunk.summary.room_id != parsed_space {
                            continue;
                        }
                        for raw_child in &chunk.children_state {
                            if let Ok(ev) = raw_child.deserialize() {
                                if ev.content.via.is_empty() {
                                    continue;
                                }
                                let entry = child_via.entry(ev.state_key).or_default();
                                for server in ev.content.via {
                                    let s = server.to_string();
                                    if !entry.contains(&s) {
                                        entry.push(s);
                                    }
                                }
                            }
                        }
                    }

                    if let Some(ref space_room) = local_space_room {
                        if let Ok(raw_children) = space_room
                            .get_state_events_static::<SpaceChildEventContent>()
                            .await
                        {
                            for raw_ev in raw_children {
                                if let Ok(deserialized) = raw_ev.deserialize() {
                                    if let Some(original) =
                                        deserialized.as_sync().and_then(|s| s.as_original())
                                    {
                                        if original.content.via.is_empty() {
                                            continue;
                                        }
                                        let entry = child_via
                                            .entry(original.state_key.clone())
                                            .or_default();
                                        for server in &original.content.via {
                                            let s = server.to_string();
                                            if !entry.contains(&s) {
                                                entry.push(s);
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }

                    let space_server_fallback = parsed_space.server_name().map(ToString::to_string);
                    let mut by_room_id: BTreeMap<String, SpaceChildPreview> = BTreeMap::new();
                    for chunk in resp.rooms {
                        let summary = chunk.summary;
                        if summary.room_id == parsed_space {
                            continue;
                        }
                        if matches!(summary.room_type, Some(RoomType::Space)) {
                            continue;
                        }
                        if client.get_room(&summary.room_id).is_some_and(|r| {
                            matches!(r.state(), RoomState::Joined | RoomState::Invited)
                        }) {
                            continue;
                        }

                        let room_id_str = summary.room_id.to_string();
                        let name = summary
                            .name
                            .as_deref()
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(ToOwned::to_owned)
                            .or_else(|| summary.canonical_alias.as_ref().map(ToString::to_string))
                            .unwrap_or_else(|| room_id_str.clone());
                        let topic = summary.topic.unwrap_or_default();
                        let is_voice = is_voice_room_type(summary.room_type.as_ref());
                        let member_count = Some(u64::from(summary.num_joined_members));

                        let mut via = child_via.remove(&summary.room_id).unwrap_or_default();
                        if let Some(ref fallback) = space_server_fallback {
                            if !via.contains(fallback) {
                                via.push(fallback.clone());
                            }
                        }
                        if via.is_empty() {
                            if let Some(room_server) = summary.room_id.server_name() {
                                via.push(room_server.to_string());
                            }
                        }

                        by_room_id.insert(
                            room_id_str.clone(),
                            SpaceChildPreview {
                                room_id: room_id_str,
                                space_id: space_id_owned.clone(),
                                name,
                                topic,
                                is_voice,
                                via,
                                member_count,
                                join_rule: Some(map_sdk_join_rule_summary(&summary.join_rule)),
                            },
                        );
                    }

                    let mut previews: Vec<SpaceChildPreview> = by_room_id.into_values().collect();
                    previews.sort_by(|a, b| {
                        a.name.cmp(&b.name).then_with(|| a.room_id.cmp(&b.room_id))
                    });
                    lock_maps(&maps).set_cached_space_hierarchy(
                        space_id_owned,
                        previews.clone(),
                        Instant::now() + Duration::from_secs(SPACE_HIERARCHY_CACHE_TTL_SECS),
                    );
                    Ok(previews)
                }
                Err(err) => {
                    tracing::warn!(
                        space_id = %space_id_owned,
                        %err,
                        "Space hierarchy query failed; falling back to local m.space.child snapshot"
                    );
                    let fallback = if let Some(ref space_room) = local_space_room {
                        collect_local_space_unjoined_previews(&client, &maps, space_room).await
                    } else {
                        Vec::new()
                    };
                    lock_maps(&maps).set_cached_space_hierarchy(
                        space_id_owned,
                        fallback.clone(),
                        Instant::now() + Duration::from_secs(SPACE_HIERARCHY_ERROR_COOLDOWN_SECS),
                    );
                    Ok(fallback)
                }
            }
        })
        .await
    }

    async fn fetch_space_settings(
        &self,
        space_id: &str,
    ) -> Result<SpaceSettingsSnapshot, BackendError> {
        let space_id_owned = space_id.trim().to_owned();
        if space_id_owned.is_empty() || space_id_owned == SYNTHETIC_DM_SPACE_ID {
            return Err(BackendError::InvalidInput(
                "invalid space_id for Space settings".to_owned(),
            ));
        }
        let parsed = RoomId::parse(&space_id_owned).map_err(|e| {
            BackendError::InvalidInput(format!("invalid space_id `{space_id_owned}`: {e}"))
        })?;
        self.in_flight_fetch_space_settings
            .run(parsed.clone(), || async move {
                self.with_client(|client, maps, _evt_tx, _hs| async move {
                    let space_room = client
                        .get_room(&parsed)
                        .filter(|r| r.state() == RoomState::Joined && r.is_space())
                        .ok_or_else(|| BackendError::RoomNotFound(space_id_owned.clone()))?;
                    Ok(build_space_settings_snapshot(&client, &maps, &space_room).await)
                })
                .await
            })
            .await
    }

    async fn update_space_avatar(
        &self,
        space_id: &str,
        data: Vec<u8>,
        mime_type: String,
    ) -> Result<(), BackendError> {
        let space_id_owned = space_id.trim().to_owned();
        if space_id_owned.is_empty() || space_id_owned == SYNTHETIC_DM_SPACE_ID {
            return Err(BackendError::InvalidInput(
                "invalid space_id for avatar update".to_owned(),
            ));
        }
        let sniffed_mime =
            validate_space_avatar_bytes(&data).map_err(BackendError::InvalidInput)?;
        let effective_mime = if mime_type.trim().is_empty() {
            sniffed_mime
        } else {
            let lower = mime_type.trim().to_ascii_lowercase();
            match lower.as_str() {
                "image/png" | "image/jpeg" | "image/jpg" | "image/webp" | "image/gif" => {
                    sniffed_mime
                }
                _ => {
                    return Err(BackendError::InvalidInput(
                        "Space avatar must be a PNG, JPEG, WebP, or GIF image.".to_owned(),
                    ));
                }
            }
        };
        let mime: Mime = effective_mime.parse().map_err(|e| {
            BackendError::InvalidInput(format!("invalid avatar MIME `{effective_mime}`: {e}"))
        })?;

        self.with_client(|client, maps, evt_tx, _hs| async move {
            let parsed = RoomId::parse(&space_id_owned).map_err(|e| {
                BackendError::InvalidInput(format!("invalid space_id `{space_id_owned}`: {e}"))
            })?;
            let room = client
                .get_room(&parsed)
                .filter(|r| r.state() == RoomState::Joined)
                .ok_or_else(|| BackendError::RoomNotFound(space_id_owned.clone()))?;

            room.upload_avatar(&mime, data, None)
                .await
                .map_err(|e| BackendError::Protocol(e.to_string()))?;

            emit_topology_snapshot(&client, &maps, &evt_tx).await;
            Ok(())
        })
        .await
    }

    async fn create_space_channel(
        &self,
        req: CreateSpaceChannelRequest,
    ) -> Result<String, BackendError> {
        let space_id_owned = req.space_id.trim().to_owned();
        if space_id_owned.is_empty() || space_id_owned == SYNTHETIC_DM_SPACE_ID {
            return Err(BackendError::InvalidInput(
                "invalid space_id for channel creation".to_owned(),
            ));
        }
        let trimmed_name = req.name.trim().to_owned();
        if trimmed_name.is_empty() {
            return Err(BackendError::InvalidInput(
                "Channel name cannot be empty.".to_owned(),
            ));
        }
        let normalized_topic = req
            .topic
            .map(|t| t.trim().to_owned())
            .filter(|t| !t.is_empty());

        self.with_client(|client, maps, evt_tx, _hs| async move {
            let parsed_space = RoomId::parse(&space_id_owned).map_err(|e| {
                BackendError::InvalidInput(format!("invalid space_id `{space_id_owned}`: {e}"))
            })?;
            let space_room = client
                .get_room(&parsed_space)
                .filter(|r| r.state() == RoomState::Joined && r.is_space())
                .ok_or_else(|| BackendError::RoomNotFound(space_id_owned.clone()))?;

            // Pre-check m.space.child permission BEFORE creating the room so we never create orphaned rooms.
            let space_power_levels = fetch_authoritative_power_levels(&client, &space_room).await;
            if let Some(me) = client.user_id() {
                if !space_power_levels.user_can_send_state(me, StateEventType::SpaceChild) {
                    return Err(BackendError::Forbidden(
                        "You do not have permission to create or link channels in this Space."
                            .to_owned(),
                    ));
                }
            }

            let existing_children = collect_space_children(&client, &maps, &space_room).await;
            let order_refs: Vec<Option<&str>> = existing_children
                .iter()
                .map(|c| c.order.as_deref())
                .collect();
            let append_order = next_append_order_key(&order_refs);

            let pending_name = trimmed_name.clone();
            let pending_topic = normalized_topic.clone().unwrap_or_default();
            let pending_kind = RoomKind::from(req.kind);

            let room_version_override = if req.access == SpaceChannelAccess::SpaceMembers {
                resolve_restricted_room_version_for_client(&client).await
            } else {
                None
            };
            let api_req = build_space_channel_create_request(
                trimmed_name,
                normalized_topic,
                pending_kind,
                req.encrypted,
                req.access,
                Some(&parsed_space),
                Vec::new(),
                false,
                room_version_override,
            )?;

            let created_room = client
                .create_room(api_req)
                .await
                .map_err(|e| BackendError::Protocol(e.to_string()))?;

            let hs_url = client.homeserver();
            let child_via =
                resolve_child_via_servers(created_room.room_id(), client.user_id(), &hs_url)?;
            let child_via_strings: Vec<String> =
                child_via.iter().map(ToString::to_string).collect();
            let parent_via = resolve_child_via_servers(&parsed_space, client.user_id(), &hs_url)?;

            let mut parent_content = SpaceParentEventContent::new(parent_via);
            parent_content.canonical = true;
            if let Err(err) = created_room
                .send_state_event_for_key(&parsed_space, parent_content)
                .await
            {
                tracing::debug!(
                    ?err,
                    "Non-fatal m.space.parent write failure on new channel"
                );
            }

            let child_content =
                build_space_child_content(child_via, append_order.as_deref(), req.suggested)?;
            space_room
                .send_state_event_for_key(created_room.room_id(), child_content)
                .await
                .map_err(|e| BackendError::Protocol(e.to_string()))?;

            let created_room_id_str = created_room.room_id().to_string();
            let now = Instant::now();
            {
                let mut guard = lock_maps(&maps);
                guard.record_pending_space_child(
                    space_id_owned.clone(),
                    created_room_id_str.clone(),
                    PendingSpaceChildAction::Upsert {
                        via: child_via_strings,
                        order: append_order,
                        suggested: req.suggested,
                    },
                    now,
                );
                guard.record_pending_created_room(
                    created_room_id_str.clone(),
                    PendingCreatedRoomMeta {
                        space_id: Some(space_id_owned.clone()),
                        name: pending_name,
                        topic: pending_topic,
                        kind: pending_kind,
                        is_encrypted: req.encrypted,
                        recorded_at: now,
                    },
                );
                guard.invalidate_space_hierarchy(&space_id_owned);
            }
            emit_topology_snapshot(&client, &maps, &evt_tx).await;
            Ok(created_room_id_str)
        })
        .await
    }

    async fn add_space_child(
        &self,
        space_id: &str,
        child_room_id: &str,
        suggested: bool,
    ) -> Result<(), BackendError> {
        let space_id_owned = space_id.trim().to_owned();
        let child_id_owned = child_room_id.trim().to_owned();
        if space_id_owned.is_empty() || space_id_owned == SYNTHETIC_DM_SPACE_ID {
            return Err(BackendError::InvalidInput(
                "invalid space_id for m.space.child".to_owned(),
            ));
        }
        if child_id_owned.is_empty() || child_id_owned == space_id_owned {
            return Err(BackendError::InvalidInput(
                "invalid child room_id for m.space.child".to_owned(),
            ));
        }

        self.with_client(|client, maps, evt_tx, _hs| async move {
            let parsed_space = RoomId::parse(&space_id_owned).map_err(|e| {
                BackendError::InvalidInput(format!("invalid space_id `{space_id_owned}`: {e}"))
            })?;
            let parsed_child = RoomId::parse(&child_id_owned).map_err(|e| {
                BackendError::InvalidInput(format!("invalid room_id `{child_id_owned}`: {e}"))
            })?;
            let space_room = client
                .get_room(&parsed_space)
                .filter(|r| r.state() == RoomState::Joined)
                .ok_or_else(|| BackendError::RoomNotFound(space_id_owned.clone()))?;

            let space_pl = fetch_authoritative_power_levels(&client, &space_room).await;
            if let Some(me) = client.user_id() {
                if !space_pl.user_can_send_state(me, StateEventType::SpaceChild) {
                    return Err(BackendError::Forbidden(
                        "You do not have permission to link channels in this Space.".to_owned(),
                    ));
                }
            }

            let existing_children = collect_space_children(&client, &maps, &space_room).await;
            let hs_url = client.homeserver();
            let existing = existing_children
                .iter()
                .find(|c| c.room_id == child_id_owned);

            let (via, order_str) = if let Some(found) = existing {
                let via =
                    parse_via_or_fallback(&found.via, &parsed_child, client.user_id(), &hs_url)?;
                (via, found.order.clone())
            } else {
                let via = resolve_child_via_servers(&parsed_child, client.user_id(), &hs_url)?;
                let order_refs: Vec<Option<&str>> = existing_children
                    .iter()
                    .map(|c| c.order.as_deref())
                    .collect();
                (via, next_append_order_key(&order_refs))
            };

            let via_strings: Vec<String> = via.iter().map(ToString::to_string).collect();
            let content = build_space_child_content(via, order_str.as_deref(), suggested)?;
            space_room
                .send_state_event_for_key(&parsed_child, content)
                .await
                .map_err(|e| BackendError::Protocol(e.to_string()))?;

            // Also establish canonical `m.space.parent` on the child room when joined & permitted.
            if let Some(child_room) = client
                .get_room(&parsed_child)
                .filter(|r| r.state() == RoomState::Joined && !r.is_space())
            {
                let child_pl = fetch_authoritative_power_levels(&client, &child_room).await;
                let can_set_parent = client.user_id().is_some_and(|me| {
                    child_pl.user_can_send_state(me, StateEventType::SpaceParent)
                });
                if can_set_parent {
                    if let Ok(parent_via) =
                        resolve_child_via_servers(&parsed_space, client.user_id(), &hs_url)
                    {
                        let mut parent_content = SpaceParentEventContent::new(parent_via);
                        parent_content.canonical = true;
                        if let Err(err) = child_room
                            .send_state_event_for_key(&parsed_space, parent_content)
                            .await
                        {
                            tracing::debug!(
                                ?err,
                                "Non-fatal m.space.parent write failure on add_space_child"
                            );
                        }
                    }
                }
            }

            {
                let mut guard = lock_maps(&maps);
                guard.record_pending_space_child(
                    space_id_owned.clone(),
                    child_id_owned.clone(),
                    PendingSpaceChildAction::Upsert {
                        via: via_strings,
                        order: order_str,
                        suggested,
                    },
                    Instant::now(),
                );
                guard.invalidate_space_hierarchy(&space_id_owned);
            }
            emit_topology_snapshot(&client, &maps, &evt_tx).await;
            Ok(())
        })
        .await
    }

    async fn remove_space_child(
        &self,
        space_id: &str,
        child_room_id: &str,
    ) -> Result<(), BackendError> {
        let space_id_owned = space_id.trim().to_owned();
        let child_id_owned = child_room_id.trim().to_owned();
        if space_id_owned.is_empty() || space_id_owned == SYNTHETIC_DM_SPACE_ID {
            return Err(BackendError::InvalidInput(
                "invalid space_id for m.space.child removal".to_owned(),
            ));
        }
        if child_id_owned.is_empty() {
            return Err(BackendError::InvalidInput(
                "invalid child room_id for m.space.child removal".to_owned(),
            ));
        }

        self.with_client(|client, maps, evt_tx, _hs| async move {
            let parsed_space = RoomId::parse(&space_id_owned).map_err(|e| {
                BackendError::InvalidInput(format!("invalid space_id `{space_id_owned}`: {e}"))
            })?;
            let parsed_child = RoomId::parse(&child_id_owned).map_err(|e| {
                BackendError::InvalidInput(format!("invalid room_id `{child_id_owned}`: {e}"))
            })?;
            let space_room = client
                .get_room(&parsed_space)
                .filter(|r| r.state() == RoomState::Joined)
                .ok_or_else(|| BackendError::RoomNotFound(space_id_owned.clone()))?;

            let space_pl = fetch_authoritative_power_levels(&client, &space_room).await;
            if let Some(me) = client.user_id() {
                if !space_pl.user_can_send_state(me, StateEventType::SpaceChild) {
                    return Err(BackendError::Forbidden(
                        "You do not have permission to unlink channels in this Space.".to_owned(),
                    ));
                }
            }

            // Matrix Space spec (MSC1772): remove a child link by sending empty JSON `{}`.
            space_room
                .send_state_event_raw(
                    "m.space.child",
                    parsed_child.as_str(),
                    build_space_child_remove_json(),
                )
                .await
                .map_err(|e| BackendError::Protocol(e.to_string()))?;

            // Best-effort clear `m.space.parent` with empty `{}` if joined and permitted.
            if let Some(child_room) = client
                .get_room(&parsed_child)
                .filter(|r| r.state() == RoomState::Joined && !r.is_space())
            {
                let child_pl = fetch_authoritative_power_levels(&client, &child_room).await;
                let can_clear_parent = client.user_id().is_some_and(|me| {
                    child_pl.user_can_send_state(me, StateEventType::SpaceParent)
                });
                if can_clear_parent {
                    if let Err(err) = child_room
                        .send_state_event_raw(
                            "m.space.parent",
                            parsed_space.as_str(),
                            build_space_child_remove_json(),
                        )
                        .await
                    {
                        tracing::debug!(
                            ?err,
                            "Non-fatal m.space.parent clear failure on remove_space_child"
                        );
                    }
                }
            }

            {
                let mut guard = lock_maps(&maps);
                guard.record_pending_space_child(
                    space_id_owned.clone(),
                    child_id_owned.clone(),
                    PendingSpaceChildAction::Remove,
                    Instant::now(),
                );
                guard.clear_created_room_space(&space_id_owned, &child_id_owned);
                guard.invalidate_space_hierarchy(&space_id_owned);
            }
            emit_topology_snapshot(&client, &maps, &evt_tx).await;
            Ok(())
        })
        .await
    }

    async fn reorder_space_child(
        &self,
        space_id: &str,
        child_room_id: &str,
        new_index: usize,
    ) -> Result<(), BackendError> {
        let space_id_owned = space_id.trim().to_owned();
        let child_id_owned = child_room_id.trim().to_owned();
        if space_id_owned.is_empty() || space_id_owned == SYNTHETIC_DM_SPACE_ID {
            return Err(BackendError::InvalidInput(
                "invalid space_id for channel reorder".to_owned(),
            ));
        }
        if child_id_owned.is_empty() {
            return Err(BackendError::InvalidInput(
                "invalid child room_id for channel reorder".to_owned(),
            ));
        }

        self.with_client(|client, maps, evt_tx, _hs| async move {
            let parsed_space = RoomId::parse(&space_id_owned).map_err(|e| {
                BackendError::InvalidInput(format!("invalid space_id `{space_id_owned}`: {e}"))
            })?;
            let space_room = client
                .get_room(&parsed_space)
                .filter(|r| r.state() == RoomState::Joined)
                .ok_or_else(|| BackendError::RoomNotFound(space_id_owned.clone()))?;

            let children = collect_space_children(&client, &maps, &space_room).await;
            if !children.iter().any(|c| c.room_id == child_id_owned) {
                return Err(BackendError::RoomNotFound(child_id_owned));
            }

            let order_entries: Vec<SpaceOrderEntry<'_>> = children
                .iter()
                .map(|c| SpaceOrderEntry {
                    room_id: c.room_id.as_str(),
                    order: c.order.as_deref(),
                })
                .collect();
            let updates = compute_reorder_updates(&order_entries, &child_id_owned, new_index);
            if updates.is_empty() {
                return Ok(());
            }

            let hs_url = client.homeserver();
            let mut pending_overlays = Vec::with_capacity(updates.len());
            for update in updates {
                let parsed_child = RoomId::parse(&update.room_id).map_err(|e| {
                    BackendError::InvalidInput(format!("invalid room_id `{}`: {e}", update.room_id))
                })?;
                let existing = children
                    .iter()
                    .find(|c| c.room_id == update.room_id)
                    .ok_or_else(|| BackendError::RoomNotFound(update.room_id.clone()))?;
                let via =
                    parse_via_or_fallback(&existing.via, &parsed_child, client.user_id(), &hs_url)?;
                let via_strings: Vec<String> = via.iter().map(ToString::to_string).collect();
                let content = build_space_child_content(
                    via,
                    Some(update.order.as_str()),
                    existing.suggested,
                )?;
                space_room
                    .send_state_event_for_key(&parsed_child, content)
                    .await
                    .map_err(|e| BackendError::Protocol(e.to_string()))?;
                pending_overlays.push((
                    update.room_id,
                    PendingSpaceChildAction::Upsert {
                        via: via_strings,
                        order: Some(update.order),
                        suggested: existing.suggested,
                    },
                ));
            }

            {
                let mut guard = lock_maps(&maps);
                let now = Instant::now();
                for (child_id, action) in pending_overlays {
                    guard.record_pending_space_child(space_id_owned.clone(), child_id, action, now);
                }
                guard.invalidate_space_hierarchy(&space_id_owned);
            }
            emit_topology_snapshot(&client, &maps, &evt_tx).await;
            Ok(())
        })
        .await
    }

    async fn set_space_child_suggested(
        &self,
        space_id: &str,
        child_room_id: &str,
        suggested: bool,
    ) -> Result<(), BackendError> {
        let space_id_owned = space_id.trim().to_owned();
        let child_id_owned = child_room_id.trim().to_owned();
        if space_id_owned.is_empty() || space_id_owned == SYNTHETIC_DM_SPACE_ID {
            return Err(BackendError::InvalidInput(
                "invalid space_id for m.space.child".to_owned(),
            ));
        }
        if child_id_owned.is_empty() {
            return Err(BackendError::InvalidInput(
                "invalid child room_id for m.space.child".to_owned(),
            ));
        }

        self.with_client(|client, maps, evt_tx, _hs| async move {
            let parsed_space = RoomId::parse(&space_id_owned).map_err(|e| {
                BackendError::InvalidInput(format!("invalid space_id `{space_id_owned}`: {e}"))
            })?;
            let parsed_child = RoomId::parse(&child_id_owned).map_err(|e| {
                BackendError::InvalidInput(format!("invalid room_id `{child_id_owned}`: {e}"))
            })?;
            let space_room = client
                .get_room(&parsed_space)
                .filter(|r| r.state() == RoomState::Joined)
                .ok_or_else(|| BackendError::RoomNotFound(space_id_owned.clone()))?;

            let children = collect_space_children(&client, &maps, &space_room).await;
            let existing = children
                .iter()
                .find(|c| c.room_id == child_id_owned)
                .ok_or_else(|| BackendError::RoomNotFound(child_id_owned.clone()))?;

            if existing.suggested == suggested {
                return Ok(());
            }

            let hs_url = client.homeserver();
            let via =
                parse_via_or_fallback(&existing.via, &parsed_child, client.user_id(), &hs_url)?;
            let via_strings: Vec<String> = via.iter().map(ToString::to_string).collect();
            let content = build_space_child_content(via, existing.order.as_deref(), suggested)?;
            space_room
                .send_state_event_for_key(&parsed_child, content)
                .await
                .map_err(|e| BackendError::Protocol(e.to_string()))?;

            {
                let mut guard = lock_maps(&maps);
                guard.record_pending_space_child(
                    space_id_owned.clone(),
                    child_id_owned.clone(),
                    PendingSpaceChildAction::Upsert {
                        via: via_strings,
                        order: existing.order.clone(),
                        suggested,
                    },
                    Instant::now(),
                );
                guard.invalidate_space_hierarchy(&space_id_owned);
            }
            emit_topology_snapshot(&client, &maps, &evt_tx).await;
            Ok(())
        })
        .await
    }

    async fn create_room(&self, req: CreateRoomRequest) -> Result<String, BackendError> {
        self.with_client(|client, maps, evt_tx, _hs| async move {
            let mut invites: Vec<OwnedUserId> = Vec::with_capacity(req.invite_user_ids.len());
            for raw_uid in &req.invite_user_ids {
                let parsed = UserId::parse(raw_uid).map_err(|e| {
                    BackendError::InvalidInput(format!("invalid user_id `{raw_uid}`: {e}"))
                })?;
                if client.user_id().is_some_and(|me| me == parsed) {
                    return Err(BackendError::InvalidInput(
                        "You cannot invite yourself to a room you are creating.".to_owned(),
                    ));
                }
                invites.push(parsed);
            }

            let validated_parent: Option<(String, OwnedRoomId, Room)> =
                if let Some(ref parent_space_str) = req.parent_space_id {
                    let trimmed_parent = parent_space_str.trim();
                    if trimmed_parent.is_empty() || trimmed_parent == SYNTHETIC_DM_SPACE_ID {
                        None
                    } else {
                        let parent_id = RoomId::parse(trimmed_parent).map_err(|e| {
                            BackendError::InvalidInput(format!(
                                "invalid space_id `{trimmed_parent}`: {e}"
                            ))
                        })?;
                        let space_room = client
                            .get_room(&parent_id)
                            .filter(|r| r.state() == RoomState::Joined && r.is_space())
                            .ok_or_else(|| BackendError::RoomNotFound(trimmed_parent.to_owned()))?;
                        let space_pl = fetch_authoritative_power_levels(&client, &space_room).await;
                        if let Some(me) = client.user_id() {
                            if !space_pl.user_can_send_state(me, StateEventType::SpaceChild) {
                                return Err(BackendError::Forbidden(
                                    "You do not have permission to add channels to this Space."
                                        .to_owned(),
                                ));
                            }
                        }
                        Some((trimmed_parent.to_owned(), parent_id, space_room))
                    }
                } else {
                    None
                };

            let pending_name = req.name.clone();
            let pending_topic = req.topic.clone().unwrap_or_default();
            let pending_kind = req.kind;
            let pending_encrypted = req.encrypted;

            let (access, room_version_override) = if !req.is_direct && validated_parent.is_some() {
                (
                    SpaceChannelAccess::SpaceMembers,
                    resolve_restricted_room_version_for_client(&client).await,
                )
            } else {
                (SpaceChannelAccess::InviteOnly, None)
            };

            let api_req = build_space_channel_create_request(
                req.name,
                req.topic,
                req.kind,
                req.encrypted,
                access,
                validated_parent.as_ref().map(|(_, pid, _)| pid.as_ref()),
                invites,
                req.is_direct,
                room_version_override,
            )?;

            let created_room = client
                .create_room(api_req)
                .await
                .map_err(|e| BackendError::Protocol(e.to_string()))?;
            let created_room_id_str = created_room.room_id().to_string();
            let now = Instant::now();
            let mut linked_space_id = None;

            if let Some((parent_space_str, parent_id, space_room)) = validated_parent {
                let hs_url = client.homeserver();
                let child_via =
                    resolve_child_via_servers(created_room.room_id(), client.user_id(), &hs_url)?;
                let child_via_strings: Vec<String> =
                    child_via.iter().map(ToString::to_string).collect();
                let parent_via = resolve_child_via_servers(&parent_id, client.user_id(), &hs_url)?;
                let mut parent_content = SpaceParentEventContent::new(parent_via);
                parent_content.canonical = true;
                if let Err(err) = created_room
                    .send_state_event_for_key(&parent_id, parent_content)
                    .await
                {
                    tracing::debug!(
                        ?err,
                        "Non-fatal m.space.parent write failure on create_room"
                    );
                }
                let existing_children = collect_space_children(&client, &maps, &space_room).await;
                let order_refs: Vec<Option<&str>> = existing_children
                    .iter()
                    .map(|c| c.order.as_deref())
                    .collect();
                let append_order = next_append_order_key(&order_refs);
                let child_content =
                    build_space_child_content(child_via, append_order.as_deref(), false)?;
                space_room
                    .send_state_event_for_key(created_room.room_id(), child_content)
                    .await
                    .map_err(|e| BackendError::Protocol(e.to_string()))?;

                linked_space_id = Some(parent_space_str.clone());
                lock_maps(&maps).record_pending_space_child(
                    parent_space_str,
                    created_room_id_str.clone(),
                    PendingSpaceChildAction::Upsert {
                        via: child_via_strings,
                        order: append_order,
                        suggested: false,
                    },
                    now,
                );
            }

            {
                let mut guard = lock_maps(&maps);
                if !req.is_direct {
                    guard.record_pending_created_room(
                        created_room_id_str.clone(),
                        PendingCreatedRoomMeta {
                            space_id: linked_space_id.clone(),
                            name: pending_name,
                            topic: pending_topic,
                            kind: pending_kind,
                            is_encrypted: pending_encrypted,
                            recorded_at: now,
                        },
                    );
                }
                if linked_space_id.is_some() {
                    guard.invalidate_all_space_hierarchies();
                }
            }
            emit_topology_snapshot(&client, &maps, &evt_tx).await;
            Ok(created_room_id_str)
        })
        .await
    }

    async fn join_room(&self, room_id_or_alias: &str) -> Result<String, BackendError> {
        let parsed_target =
            parse_matrix_join_target(room_id_or_alias).map_err(BackendError::InvalidInput)?;
        self.with_client(|client, maps, evt_tx, _hs| async move {
            let parsed = RoomOrAliasId::parse(&parsed_target.room_id_or_alias).map_err(|e| {
                BackendError::InvalidInput(format!(
                    "invalid room ID or alias `{}`: {e}",
                    parsed_target.room_id_or_alias
                ))
            })?;

            let mut via: Vec<OwnedServerName> =
                Vec::with_capacity(parsed_target.via_servers.len() + 1);
            let mut seen_via = HashSet::new();
            for raw_server in &parsed_target.via_servers {
                if let Ok(server) = ServerName::parse(raw_server.trim()) {
                    if seen_via.insert(server.to_string()) {
                        via.push(server);
                    }
                }
            }
            if let Some(server) = parsed.server_name() {
                if seen_via.insert(server.to_string()) {
                    via.push(server.to_owned());
                }
            }

            let joined_room = if let Ok(room_id) = RoomId::parse(parsed.as_str()) {
                // Pre-fetch the inviter's device & cross-signing keys before joining so an in-room
                // `m.key.verification.request` arriving in the first post-join Sliding Sync response
                // is never discarded by `OlmMachine` for missing sender device data.
                let is_local_invite = if let Some(invited_room) = client.get_room(&room_id) {
                    if invited_room.state() == RoomState::Invited {
                        if let Ok(details) = invited_room.invite_details().await {
                            if let Some(inviter) = details.inviter {
                                if let Err(err) = client
                                    .encryption()
                                    .request_user_identity(inviter.user_id())
                                    .await
                                {
                                    tracing::debug!(
                                        ?err,
                                        inviter = %inviter.user_id(),
                                        "Non-fatal error pre-fetching inviter device keys before join"
                                    );
                                }
                            }
                        }
                        true
                    } else {
                        false
                    }
                } else {
                    false
                };

                let join_res = if is_local_invite {
                    client.join_room_by_id(&room_id).await
                } else {
                    if let Some(server) = room_id.server_name() {
                        if seen_via.insert(server.to_string()) {
                            via.push(server.to_owned());
                        }
                    }
                    client.join_room_by_id_or_alias(&parsed, &via).await
                };
                match join_res {
                    Ok(room) => room,
                    Err(err) => {
                        return Err(classify_join_error_or_knock(
                            &client,
                            &parsed,
                            &via,
                            err,
                        )
                        .await);
                    }
                }
            } else {
                match client.join_room_by_id_or_alias(&parsed, &via).await {
                    Ok(room) => room,
                    Err(err) => {
                        return Err(classify_join_error_or_knock(
                            &client,
                            &parsed,
                            &via,
                            err,
                        )
                        .await);
                    }
                }
            };

            let joined_id = joined_room.room_id().to_string();
            lock_maps(&maps).invalidate_all_space_hierarchies();
            emit_topology_snapshot(&client, &maps, &evt_tx).await;
            Ok(joined_id)
        })
        .await
    }

    async fn join_space_room(&self, room_id: &str, via: &[String]) -> Result<String, BackendError> {
        let room_id_owned = room_id.trim().to_owned();
        if room_id_owned.is_empty() {
            return Err(BackendError::InvalidInput(
                "invalid room_id to join".to_owned(),
            ));
        }
        let via_owned: Vec<String> = via.to_vec();
        self.with_client(|client, maps, evt_tx, _hs| async move {
            let parsed_room_id = RoomId::parse(&room_id_owned).map_err(|e| {
                BackendError::InvalidInput(format!("invalid room_id `{room_id_owned}`: {e}"))
            })?;
            let mut via_servers: Vec<OwnedServerName> = Vec::with_capacity(via_owned.len());
            let mut seen_via = HashSet::new();
            for raw_server in &via_owned {
                let trimmed = raw_server.trim();
                if trimmed.is_empty() {
                    continue;
                }
                if let Ok(server) = ServerName::parse(trimmed) {
                    if seen_via.insert(server.to_string()) {
                        via_servers.push(server);
                    }
                }
            }

            let room_or_alias: &RoomOrAliasId = (&*parsed_room_id).into();
            let join_res = if via_servers.is_empty() {
                client.join_room_by_id(&parsed_room_id).await
            } else {
                client
                    .join_room_by_id_or_alias(room_or_alias, &via_servers)
                    .await
            };
            let joined_room = match join_res {
                Ok(room) => room,
                Err(err) => {
                    return Err(classify_join_error_or_knock(
                        &client,
                        room_or_alias,
                        &via_servers,
                        err,
                    )
                    .await);
                }
            };

            let joined_id = joined_room.room_id().to_string();
            lock_maps(&maps).invalidate_all_space_hierarchies();
            emit_topology_snapshot(&client, &maps, &evt_tx).await;
            Ok(joined_id)
        })
        .await
    }

    async fn knock_room(
        &self,
        room_id_or_alias: &str,
        via: &[String],
        reason: Option<String>,
    ) -> Result<String, BackendError> {
        let parsed_target =
            parse_matrix_join_target(room_id_or_alias).map_err(BackendError::InvalidInput)?;
        let via_extra: Vec<String> = via.to_vec();
        let reason_clean = reason
            .map(|r| r.trim().to_owned())
            .filter(|r| !r.is_empty());
        self.with_client(|client, maps, evt_tx, _hs| async move {
            let parsed = RoomOrAliasId::parse(&parsed_target.room_id_or_alias).map_err(|e| {
                BackendError::InvalidInput(format!(
                    "invalid room ID or alias `{}`: {e}",
                    parsed_target.room_id_or_alias
                ))
            })?;

            let mut via_servers: Vec<OwnedServerName> =
                Vec::with_capacity(via_extra.len() + parsed_target.via_servers.len() + 1);
            let mut seen_via = HashSet::new();
            for raw_server in via_extra.iter().chain(parsed_target.via_servers.iter()) {
                let trimmed = raw_server.trim();
                if trimmed.is_empty() {
                    continue;
                }
                if let Ok(server) = ServerName::parse(trimmed) {
                    if seen_via.insert(server.to_string()) {
                        via_servers.push(server);
                    }
                }
            }
            if let Some(server) = parsed.server_name() {
                if seen_via.insert(server.to_string()) {
                    via_servers.push(server.to_owned());
                }
            }

            let knocked_room = client
                .knock(parsed, reason_clean, via_servers)
                .await
                .map_err(|e| BackendError::Protocol(e.to_string()))?;
            let knocked_id = knocked_room.room_id().to_string();
            lock_maps(&maps).invalidate_all_space_hierarchies();
            emit_topology_snapshot(&client, &maps, &evt_tx).await;
            Ok(knocked_id)
        })
        .await
    }

    async fn leave_room(&self, room_id: &str) -> Result<(), BackendError> {
        let room_id_owned = room_id.trim().to_owned();
        if room_id_owned.is_empty() {
            return Err(BackendError::InvalidInput(
                "invalid room_id to leave".to_owned(),
            ));
        }
        self.with_client(|client, maps, evt_tx, _hs| async move {
            let parsed = RoomId::parse(&room_id_owned).map_err(|e| {
                BackendError::InvalidInput(format!("invalid room_id `{room_id_owned}`: {e}"))
            })?;
            let room = client
                .get_room(&parsed)
                .ok_or_else(|| BackendError::RoomNotFound(room_id_owned.clone()))?;
            tracing::info!(room_id = %room_id_owned, "Leaving Matrix room");
            room.leave()
                .await
                .map_err(|e| BackendError::Protocol(e.to_string()))?;
            {
                let mut guard = lock_maps(&maps);
                guard.remove_pending_created_room(&room_id_owned);
                guard.remove_pending_direct_room(&room_id_owned);
                guard.clear_dm_peer_proven_joined_for_room(&room_id_owned);
                guard.emitted_room_power_levels.remove(&room_id_owned);
                guard.invalidate_all_space_hierarchies();
            }
            emit_topology_snapshot(&client, &maps, &evt_tx).await;
            Ok(())
        })
        .await
    }

    async fn search_users(
        &self,
        query: &str,
        limit: u32,
    ) -> Result<Vec<UserSearchResult>, BackendError> {
        let Some(normalized) = normalize_user_search_query(query) else {
            return Ok(Vec::new());
        };
        let capped_limit = if limit == 0 {
            DEFAULT_USER_SEARCH_LIMIT
        } else {
            limit.min(MAX_USER_SEARCH_LIMIT)
        };
        self.with_client(|client, _maps, _evt_tx, _hs| async move {
            let resp = client
                .search_users(&normalized, u64::from(capped_limit))
                .await
                .map_err(|e| BackendError::Protocol(e.to_string()))?;
            let results = resp
                .results
                .into_iter()
                .map(|u| UserSearchResult {
                    user_id: u.user_id.to_string(),
                    display_name: u
                        .display_name
                        .map(|n| n.trim().to_owned())
                        .filter(|n| !n.is_empty()),
                    avatar_url: u.avatar_url.map(|m| m.to_string()),
                })
                .collect();
            Ok(results)
        })
        .await
    }

    async fn start_direct_message(&self, user_id: &str) -> Result<String, BackendError> {
        let normalized = validate_matrix_user_id(user_id).map_err(BackendError::InvalidInput)?;
        self.with_client(|client, maps, evt_tx, _hs| async move {
            let parsed_uid = UserId::parse(&normalized).map_err(|e| {
                BackendError::InvalidInput(format!("invalid user_id `{normalized}`: {e}"))
            })?;

            // 1. Reuse an already-joined 1:1 DM room (matching `m.direct` or 2-member direct room).
            if let Some(existing) = find_existing_joined_dm_room(&client, &parsed_uid).await {
                let room_id = existing.room_id().to_string();
                let peer_uid_ref: &UserId = &parsed_uid;
                let direct_id = <&DirectUserIdentifier>::from(peer_uid_ref);
                if !existing.direct_targets().contains(direct_id) {
                    ensure_direct_account_data(&client, &parsed_uid, existing.room_id()).await;
                }
                emit_topology_snapshot(&client, &maps, &evt_tx).await;
                return Ok(room_id);
            }

            // 2. If there is a pending incoming DM invite from this peer, accept & reuse it
            //    instead of creating a duplicate DM room.
            if let Some(invited) = find_existing_invited_dm_room(&client, &parsed_uid).await {
                if let Err(err) = client
                    .encryption()
                    .request_user_identity(&parsed_uid)
                    .await
                {
                    tracing::debug!(
                        ?err,
                        inviter = %parsed_uid,
                        "Non-fatal error pre-fetching inviter device keys before accepting DM invite"
                    );
                }
                invited
                    .join()
                    .await
                    .map_err(|e| BackendError::Protocol(e.to_string()))?;
                let room_id = invited.room_id().to_string();
                let now = Instant::now();
                {
                    let mut guard = lock_maps(&maps);
                    guard.record_pending_direct_room(
                        room_id.clone(),
                        parsed_uid.to_string(),
                        DmPeerStatus::Joined,
                        now,
                    );
                    guard.record_dm_peer_proven_joined(
                        room_id.clone(),
                        parsed_uid.to_string(),
                        now,
                    );
                }
                ensure_direct_account_data(&client, &parsed_uid, invited.room_id()).await;
                emit_topology_snapshot(&client, &maps, &evt_tx).await;
                return Ok(room_id);
            }

            // `client.create_dm` delegates to `client.create_room`, which already calls
            // `client.account().mark_as_dm(...)` via fresh server fetch under `mark_as_dm_lock`.
            let created_room = client
                .create_dm(&parsed_uid)
                .await
                .map_err(|e| BackendError::Protocol(e.to_string()))?;
            let room_id = created_room.room_id().to_string();
            lock_maps(&maps).record_pending_direct_room(
                room_id.clone(),
                parsed_uid.to_string(),
                DmPeerStatus::Invited,
                Instant::now(),
            );
            emit_topology_snapshot(&client, &maps, &evt_tx).await;
            Ok(room_id)
        })
        .await
    }

    async fn accept_invite(&self, room_id: &str) -> Result<String, BackendError> {
        let room_id_owned = room_id.trim().to_owned();
        self.with_client(|client, maps, evt_tx, _hs| async move {
            let parsed = RoomId::parse(&room_id_owned).map_err(|e| {
                BackendError::InvalidInput(format!("invalid room_id `{room_id_owned}`: {e}"))
            })?;
            let room = client
                .get_room(&parsed)
                .ok_or_else(|| BackendError::RoomNotFound(room_id_owned.clone()))?;

            let mut dm_inviter_uid: Option<OwnedUserId> = None;
            let was_direct_invite = room.is_direct().await.unwrap_or(false);
            if room.state() == RoomState::Invited {
                if let Ok(details) = room.invite_details().await {
                    if let Some(inviter) = details.inviter {
                        dm_inviter_uid = Some(inviter.user_id().to_owned());
                        if let Err(err) = client
                            .encryption()
                            .request_user_identity(inviter.user_id())
                            .await
                        {
                            tracing::debug!(
                                ?err,
                                inviter = %inviter.user_id(),
                                "Non-fatal error pre-fetching inviter device keys before accepting invite"
                            );
                        }
                    }
                }
            }

            room.join()
                .await
                .map_err(|e| BackendError::Protocol(e.to_string()))?;
            let joined_id = room.room_id().to_string();
            if was_direct_invite {
                if let Some(peer_uid) = dm_inviter_uid {
                    let now = Instant::now();
                    {
                        let mut guard = lock_maps(&maps);
                        guard.record_pending_direct_room(
                            joined_id.clone(),
                            peer_uid.to_string(),
                            DmPeerStatus::Joined,
                            now,
                        );
                        guard.record_dm_peer_proven_joined(
                            joined_id.clone(),
                            peer_uid.to_string(),
                            now,
                        );
                    }
                    ensure_direct_account_data(&client, &peer_uid, room.room_id()).await;
                }
            }
            lock_maps(&maps).invalidate_all_space_hierarchies();
            emit_topology_snapshot(&client, &maps, &evt_tx).await;
            Ok(joined_id)
        })
        .await
    }

    async fn decline_invite(&self, room_id: &str) -> Result<(), BackendError> {
        let room_id_owned = room_id.trim().to_owned();
        self.with_client(|client, maps, evt_tx, _hs| async move {
            let parsed = RoomId::parse(&room_id_owned).map_err(|e| {
                BackendError::InvalidInput(format!("invalid room_id `{room_id_owned}`: {e}"))
            })?;
            let room = client
                .get_room(&parsed)
                .ok_or_else(|| BackendError::RoomNotFound(room_id_owned.clone()))?;
            if let Err(err) = room.leave().await {
                if !matches!(err.client_api_error_kind(), Some(ErrorKind::NotFound)) {
                    emit_pending_invites_snapshot(&client, &evt_tx).await;
                    return Err(BackendError::Protocol(err.to_string()));
                }
            }
            {
                let mut guard = lock_maps(&maps);
                guard.remove_pending_direct_room(&room_id_owned);
                guard.clear_dm_peer_proven_joined_for_room(&room_id_owned);
                guard.invalidate_all_space_hierarchies();
            }
            emit_topology_snapshot(&client, &maps, &evt_tx).await;
            Ok(())
        })
        .await
    }

    async fn fetch_room_members(&self, room_id: &str) -> Result<RoomMembersSnapshot, BackendError> {
        let room_id_owned = room_id.trim().to_owned();
        if room_id_owned.is_empty() {
            return Err(BackendError::InvalidInput(
                "room_id cannot be empty".to_owned(),
            ));
        }
        let parsed = RoomId::parse(&room_id_owned).map_err(|e| {
            BackendError::InvalidInput(format!("invalid room_id `{room_id_owned}`: {e}"))
        })?;
        self.in_flight_fetch_room_members
            .run(parsed.clone(), || async move {
                self.with_client(|client, _maps, _evt_tx, _hs| async move {
                    let room = client
                        .get_room(&parsed)
                        .ok_or_else(|| BackendError::RoomNotFound(room_id_owned.clone()))?;
                    build_room_members_snapshot(&client, &room).await
                })
                .await
            })
            .await
    }

    async fn refresh_dm_peer_status(&self, room_id: &str) {
        let room_id_owned = room_id.trim().to_owned();
        if room_id_owned.is_empty() {
            return;
        }
        let session = {
            let guard = self.active.read().await;
            guard
                .as_ref()
                .map(|s| (s.client.clone(), Arc::clone(&s.maps)))
        };
        let Some((client, maps)) = session else {
            return;
        };
        let Ok(parsed) = RoomId::parse(&room_id_owned) else {
            return;
        };
        let Some(room) = client.get_room(&parsed) else {
            return;
        };
        if room.is_space() || room.state() != RoomState::Joined {
            return;
        }
        let now = Instant::now();
        let synced_is_direct = room.is_direct().await.unwrap_or(false);
        let peer_mxid = if synced_is_direct {
            let targets = room.direct_targets();
            if targets.len() == 1 {
                targets.into_iter().next().map(|u| u.to_string())
            } else {
                None
            }
        } else {
            lock_maps(&maps).pending_direct_room_peer(&room_id_owned, now)
        };
        let Some(peer_mxid) = peer_mxid else {
            return;
        };
        if room_has_joined_member(&room, &peer_mxid).await {
            notify_topology_refresh(&maps);
            return;
        }
        if !lock_maps(&maps).try_begin_dm_member_refresh(&room_id_owned, now) {
            return;
        }
        if let Err(err) = room.sync_members().await {
            tracing::debug!(
                room_id = %room_id_owned,
                ?err,
                "Silent DM peer membership refresh failed"
            );
            return;
        }
        notify_topology_refresh(&maps);
    }

    async fn invite_user_to_room(&self, room_id: &str, user_id: &str) -> Result<(), BackendError> {
        let (parsed_room, parsed_user) = parse_room_and_user_ids(room_id, user_id)?;
        let room_id_owned = parsed_room.to_string();
        self.with_client(|client, _maps, _evt_tx, _hs| async move {
            if client.user_id().is_some_and(|me| me == parsed_user) {
                return Err(BackendError::InvalidInput(
                    "You cannot invite yourself.".to_owned(),
                ));
            }
            let room = client
                .get_room(&parsed_room)
                .ok_or(BackendError::RoomNotFound(room_id_owned))?;
            room.invite_user_by_id(&parsed_user)
                .await
                .map_err(|e| BackendError::Protocol(e.to_string()))?;
            Ok(())
        })
        .await
    }

    async fn invite_user_to_space(
        &self,
        space_id: &str,
        user_id: &str,
        child_room_ids: &[String],
    ) -> Result<SpaceCascadeReport, BackendError> {
        let (parsed_space, parsed_user) = parse_room_and_user_ids(space_id, user_id)?;
        let space_id_owned = parsed_space.to_string();
        let user_id_owned = parsed_user.to_string();
        let children: Vec<String> = child_room_ids.to_vec();
        self.with_client(|client, _maps, _evt_tx, _hs| async move {
            if client.user_id().is_some_and(|me| me == parsed_user) {
                return Err(BackendError::InvalidInput(
                    "You cannot invite yourself.".to_owned(),
                ));
            }
            let space_room = client
                .get_room(&parsed_space)
                .filter(|r| r.state() == RoomState::Joined && r.is_space())
                .ok_or_else(|| BackendError::RoomNotFound(space_id_owned.clone()))?;

            // Invite to Space first (unless already joined/invited).
            let already_in_space = space_room
                .get_member_no_sync(&parsed_user)
                .await
                .ok()
                .flatten()
                .is_some_and(|m| {
                    matches!(
                        m.membership(),
                        MembershipState::Join | MembershipState::Invite
                    )
                });
            if !already_in_space {
                space_room
                    .invite_user_by_id(&parsed_user)
                    .await
                    .map_err(|e| BackendError::Protocol(e.to_string()))?;
            }

            let mut succeeded_rooms = Vec::new();
            let mut skipped_rooms = Vec::new();
            let mut failed_rooms = Vec::new();

            for raw_child in children {
                let Ok(parsed_child) = RoomId::parse(raw_child.trim()) else {
                    failed_rooms.push(SpaceCascadeFailure {
                        room_id: raw_child.clone(),
                        room_name: raw_child,
                        error: "Invalid child room ID.".to_owned(),
                    });
                    continue;
                };
                let Some(child_room) = client
                    .get_room(&parsed_child)
                    .filter(|r| r.state() == RoomState::Joined && !r.is_space())
                else {
                    skipped_rooms.push(raw_child);
                    continue;
                };
                let room_name = child_room
                    .name()
                    .filter(|n| !n.trim().is_empty())
                    .unwrap_or_else(|| parsed_child.to_string());

                let already_member = child_room
                    .get_member_no_sync(&parsed_user)
                    .await
                    .ok()
                    .flatten()
                    .is_some_and(|m| {
                        matches!(
                            m.membership(),
                            MembershipState::Join | MembershipState::Invite
                        )
                    });
                if already_member {
                    skipped_rooms.push(room_name);
                    continue;
                }

                let child_pl = fetch_authoritative_power_levels(&client, &child_room).await;
                let can_invite = client
                    .user_id()
                    .is_some_and(|me| child_pl.user_can_invite(me));
                if !can_invite {
                    skipped_rooms.push(format!("{room_name} (no invite permission)"));
                    continue;
                }

                match child_room.invite_user_by_id(&parsed_user).await {
                    Ok(()) => succeeded_rooms.push(room_name),
                    Err(err) => failed_rooms.push(SpaceCascadeFailure {
                        room_id: parsed_child.to_string(),
                        room_name,
                        error: err.to_string(),
                    }),
                }
            }

            let summary = build_cascade_summary(
                "Invited to Space",
                succeeded_rooms.len(),
                skipped_rooms.len(),
                failed_rooms.len(),
            );
            Ok(SpaceCascadeReport {
                scope: "invite_user_to_space".to_owned(),
                space_id: space_id_owned,
                target_user_id: user_id_owned,
                summary,
                succeeded_rooms,
                skipped_rooms,
                failed_rooms,
            })
        })
        .await
    }

    async fn kick_user(
        &self,
        room_id: &str,
        user_id: &str,
        reason: Option<String>,
    ) -> Result<(), BackendError> {
        let (parsed_room, parsed_user) = parse_room_and_user_ids(room_id, user_id)?;
        let room_id_owned = parsed_room.to_string();
        let clean_reason = normalize_optional_reason(reason);
        self.with_client(|client, _maps, _evt_tx, _hs| async move {
            let room = client
                .get_room(&parsed_room)
                .ok_or(BackendError::RoomNotFound(room_id_owned))?;
            room.kick_user(&parsed_user, clean_reason.as_deref())
                .await
                .map_err(|e| BackendError::Protocol(e.to_string()))?;
            Ok(())
        })
        .await
    }

    async fn ban_user(
        &self,
        room_id: &str,
        user_id: &str,
        reason: Option<String>,
    ) -> Result<(), BackendError> {
        let (parsed_room, parsed_user) = parse_room_and_user_ids(room_id, user_id)?;
        let room_id_owned = parsed_room.to_string();
        let clean_reason = normalize_optional_reason(reason);
        self.with_client(|client, _maps, _evt_tx, _hs| async move {
            let room = client
                .get_room(&parsed_room)
                .ok_or(BackendError::RoomNotFound(room_id_owned))?;
            room.ban_user(&parsed_user, clean_reason.as_deref())
                .await
                .map_err(|e| BackendError::Protocol(e.to_string()))?;
            Ok(())
        })
        .await
    }

    async fn unban_user(
        &self,
        room_id: &str,
        user_id: &str,
        reason: Option<String>,
    ) -> Result<(), BackendError> {
        let (parsed_room, parsed_user) = parse_room_and_user_ids(room_id, user_id)?;
        let room_id_owned = parsed_room.to_string();
        let clean_reason = normalize_optional_reason(reason);
        self.with_client(|client, _maps, _evt_tx, _hs| async move {
            let room = client
                .get_room(&parsed_room)
                .ok_or(BackendError::RoomNotFound(room_id_owned))?;
            room.unban_user(&parsed_user, clean_reason.as_deref())
                .await
                .map_err(|e| BackendError::Protocol(e.to_string()))?;
            Ok(())
        })
        .await
    }

    async fn set_user_power_level(
        &self,
        room_id: &str,
        user_id: &str,
        power_level: i64,
        cascade_child_room_ids: &[String],
    ) -> Result<Option<SpaceCascadeReport>, BackendError> {
        let (parsed_room, parsed_user) = parse_room_and_user_ids(room_id, user_id)?;
        validate_assignable_power_level(power_level).map_err(BackendError::InvalidInput)?;
        let room_id_owned = parsed_room.to_string();
        let user_id_owned = parsed_user.to_string();
        let children: Vec<String> = cascade_child_room_ids.to_vec();

        self.with_client(|client, _maps, _evt_tx, _hs| async move {
            let room = client
                .get_room(&parsed_room)
                .filter(|r| r.state() == RoomState::Joined)
                .ok_or_else(|| BackendError::RoomNotFound(room_id_owned.clone()))?;

            apply_power_level_update_to_room(&client, &room, &parsed_user, power_level).await?;

            if children.is_empty() {
                return Ok(None);
            }

            let mut succeeded_rooms = Vec::new();
            let mut skipped_rooms = Vec::new();
            let mut failed_rooms = Vec::new();

            for raw_child in children {
                let Ok(parsed_child) = RoomId::parse(raw_child.trim()) else {
                    failed_rooms.push(SpaceCascadeFailure {
                        room_id: raw_child.clone(),
                        room_name: raw_child,
                        error: "Invalid child room ID.".to_owned(),
                    });
                    continue;
                };
                let Some(child_room) = client
                    .get_room(&parsed_child)
                    .filter(|r| r.state() == RoomState::Joined && !r.is_space())
                else {
                    skipped_rooms.push(raw_child);
                    continue;
                };
                let room_name = child_room
                    .name()
                    .filter(|n| !n.trim().is_empty())
                    .unwrap_or_else(|| parsed_child.to_string());

                match apply_power_level_update_to_room(
                    &client,
                    &child_room,
                    &parsed_user,
                    power_level,
                )
                .await
                {
                    Ok(()) => succeeded_rooms.push(room_name),
                    Err(BackendError::Forbidden(reason)) => {
                        skipped_rooms.push(format!("{room_name} ({reason})"));
                    }
                    Err(err) => failed_rooms.push(SpaceCascadeFailure {
                        room_id: parsed_child.to_string(),
                        room_name,
                        error: err.to_string(),
                    }),
                }
            }

            let summary = build_cascade_summary(
                &format!("Set power level to {power_level} in Space"),
                succeeded_rooms.len(),
                skipped_rooms.len(),
                failed_rooms.len(),
            );
            Ok(Some(SpaceCascadeReport {
                scope: "set_user_power_level".to_owned(),
                space_id: room_id_owned,
                target_user_id: user_id_owned,
                summary,
                succeeded_rooms,
                skipped_rooms,
                failed_rooms,
            }))
        })
        .await
    }

    async fn update_room_power_levels_policy(
        &self,
        room_id: &str,
        policy: RoomPowerLevelsPolicyUpdate,
    ) -> Result<(), BackendError> {
        let room_id_owned = room_id.trim().to_owned();
        if room_id_owned.is_empty() {
            return Err(BackendError::InvalidInput(
                "room_id cannot be empty".to_owned(),
            ));
        }
        let parsed_room = RoomId::parse(&room_id_owned).map_err(|e| {
            BackendError::InvalidInput(format!("invalid room_id `{room_id_owned}`: {e}"))
        })?;
        self.with_client(|client, _maps, _evt_tx, _hs| async move {
            let room = client
                .get_room(&parsed_room)
                .filter(|r| r.state() == RoomState::Joined)
                .ok_or_else(|| BackendError::RoomNotFound(room_id_owned.clone()))?;
            apply_power_levels_policy_update_to_room(&client, &room, &policy).await
        })
        .await
    }

    async fn moderate_call_power_level(
        &self,
        room_id: &str,
        user_id: &str,
        action: CallPowerLevelModerationAction,
    ) -> Result<(), BackendError> {
        let (parsed_room, parsed_user) = parse_room_and_user_ids(room_id, user_id)?;
        let room_id_owned = parsed_room.to_string();
        self.with_client(|client, _maps, _evt_tx, _hs| async move {
            let room = client
                .get_room(&parsed_room)
                .filter(|r| r.state() == RoomState::Joined)
                .ok_or_else(|| BackendError::RoomNotFound(room_id_owned.clone()))?;
            if room.is_direct().await.unwrap_or(false) {
                return Err(BackendError::Forbidden(
                    "Call moderation is not available in direct messages.".to_owned(),
                ));
            }
            apply_call_moderation_power_level_to_room(&client, &room, &parsed_user, action).await
        })
        .await
    }

    async fn disconnect_call_participant(
        &self,
        room_id: &str,
        user_id: &str,
        reason: &str,
    ) -> Result<(), BackendError> {
        let (parsed_room, parsed_user) = parse_room_and_user_ids(room_id, user_id)?;
        let room_id_owned = parsed_room.to_string();
        let clean_reason = {
            let trimmed = reason.trim();
            if trimmed.is_empty() {
                crate::domain::CALL_DISCONNECT_REASON.to_owned()
            } else {
                trimmed.to_owned()
            }
        };
        self.with_client(|client, maps, evt_tx, _hs| async move {
            let me = client.user_id().ok_or(BackendError::NotAuthenticated)?;
            if me == parsed_user {
                return Err(BackendError::InvalidInput(
                    "You cannot disconnect yourself from a call via moderation.".to_owned(),
                ));
            }
            let room = client
                .get_room(&parsed_room)
                .filter(|r| r.state() == RoomState::Joined && !r.is_space())
                .ok_or_else(|| BackendError::RoomNotFound(room_id_owned.clone()))?;
            if room.is_direct().await.unwrap_or(false) {
                return Err(BackendError::Forbidden(
                    "Call moderation is not available in direct messages.".to_owned(),
                ));
            }

            let power_levels = fetch_authoritative_power_levels(&client, &room).await;
            let target_pl_raw = power_levels.for_user(&parsed_user);
            if matches!(target_pl_raw, UserPowerLevel::Infinite) {
                return Err(BackendError::Forbidden(
                    "Room creator cannot be disconnected from a call.".to_owned(),
                ));
            }
            let local_i64 = user_power_level_to_i64(power_levels.for_user(me));
            let target_i64 = user_power_level_to_i64(target_pl_raw);
            let redact_level = i64::from(power_levels.redact);
            if local_i64 < redact_level {
                return Err(BackendError::Forbidden(format!(
                    "You need power level {redact_level} or higher to disconnect call participants."
                )));
            }
            if local_i64 <= target_i64 {
                return Err(BackendError::Forbidden(
                    "You cannot disconnect a participant with equal or higher permissions."
                        .to_owned(),
                ));
            }

            let mut raw_vals = Vec::new();
            for ev_type in [
                CALL_MEMBER_MSC3401_EVENT_TYPE,
                CALL_MEMBER_STABLE_EVENT_TYPE,
                RTC_MEMBER_EVENT_TYPE,
                MSC4143_RTC_MEMBER_EVENT_TYPE,
            ] {
                let Ok(raw_events) = room.get_state_events(StateEventType::from(ev_type)).await
                else {
                    continue;
                };
                for raw_ev in raw_events {
                    let RawAnySyncOrStrippedState::Sync(raw) = raw_ev else {
                        continue;
                    };
                    if let Ok(val) = serde_json::from_str::<serde_json::Value>(raw.json().get()) {
                        raw_vals.push(val);
                    }
                }
            }

            let target_event_ids =
                collect_active_call_member_event_ids_for_user(&raw_vals, parsed_user.as_str());
            if target_event_ids.is_empty() {
                return Ok(());
            }

            let mut redacted_any = false;
            let mut first_err: Option<String> = None;
            let mut redacted_ids: HashSet<String> = HashSet::new();
            for raw_eid in &target_event_ids {
                match EventId::parse(raw_eid) {
                    Ok(eid) => match room.redact(&eid, Some(&clean_reason), None).await {
                        Ok(_) => {
                            redacted_any = true;
                            redacted_ids.insert(raw_eid.clone());
                        }
                        Err(err) => {
                            if first_err.is_none() {
                                first_err = Some(err.to_string());
                            }
                        }
                    },
                    Err(err) => {
                        if first_err.is_none() {
                            first_err = Some(format!("invalid event_id `{raw_eid}`: {err}"));
                        }
                    }
                }
            }

            if !redacted_any {
                return Err(BackendError::Protocol(first_err.unwrap_or_else(|| {
                    "Failed to redact call membership state event.".to_owned()
                })));
            }

            {
                let mut guard = lock_maps(&maps);
                for eid in &redacted_ids {
                    guard
                        .known_call_member_events
                        .remove(&(room_id_owned.clone(), eid.clone()));
                }
            }
            let mut members = collect_active_call_members(&room, &maps).await;
            members.retain(|m| !m.user_id.eq_ignore_ascii_case(parsed_user.as_str()));
            let _ = evt_tx
                .send_async(BackendEvent::RoomCallMembersUpdated {
                    room_id: room_id_owned,
                    members,
                })
                .await;
            Ok(())
        })
        .await
    }

    async fn redact_user_recent_messages(
        &self,
        room_id: &str,
        user_id: &str,
        event_ids: &[String],
        reason: Option<String>,
    ) -> Result<(BulkRedactReport, Vec<String>), BackendError> {
        let (parsed_room, parsed_user) = parse_room_and_user_ids(room_id, user_id)?;
        let room_id_owned = parsed_room.to_string();
        let user_id_owned = parsed_user.to_string();
        let clean_reason = normalize_optional_reason(reason);
        let targets: Vec<String> = event_ids
            .iter()
            .take(MAX_BULK_REDACT_LIMIT)
            .cloned()
            .collect();

        self.with_client(|client, _maps, _evt_tx, _hs| async move {
            let me = client.user_id().ok_or(BackendError::NotAuthenticated)?;
            let room = client
                .get_room(&parsed_room)
                .filter(|r| r.state() == RoomState::Joined)
                .ok_or_else(|| BackendError::RoomNotFound(room_id_owned.clone()))?;

            if me != parsed_user {
                let power_levels = fetch_authoritative_power_levels(&client, &room).await;
                let local_i64 = user_power_level_to_i64(power_levels.for_user(me));
                if local_i64 < i64::from(power_levels.redact) {
                    return Err(BackendError::Forbidden(
                        "insufficient power level to remove messages sent by others".to_owned(),
                    ));
                }
            }

            let attempted = targets.len();
            let mut removed_ids = Vec::with_capacity(attempted);
            let mut errors = Vec::new();
            for raw_eid in targets {
                match EventId::parse(&raw_eid) {
                    Ok(eid) => match room.redact(&eid, clean_reason.as_deref(), None).await {
                        Ok(_) => removed_ids.push(raw_eid),
                        Err(err) => errors.push(err.to_string()),
                    },
                    Err(err) => errors.push(format!("invalid event_id `{raw_eid}`: {err}")),
                }
            }

            let report = BulkRedactReport::from_outcomes(
                room_id_owned,
                user_id_owned,
                attempted,
                removed_ids.len(),
                &errors,
            );
            Ok((report, removed_ids))
        })
        .await
    }

    async fn space_moderate_user(
        &self,
        space_id: &str,
        user_id: &str,
        action: SpaceModerationAction,
        reason: Option<String>,
        cascade_child_room_ids: &[String],
    ) -> Result<SpaceCascadeReport, BackendError> {
        let (parsed_space, parsed_user) = parse_room_and_user_ids(space_id, user_id)?;
        let space_id_owned = parsed_space.to_string();
        let user_id_owned = parsed_user.to_string();
        let clean_reason = normalize_optional_reason(reason);
        let children: Vec<String> = cascade_child_room_ids.to_vec();

        self.with_client(|client, _maps, _evt_tx, _hs| async move {
            if client.user_id().is_some_and(|me| me == parsed_user) {
                return Err(BackendError::InvalidInput(
                    "You cannot moderate yourself.".to_owned(),
                ));
            }
            let space_room = client
                .get_room(&parsed_space)
                .filter(|r| r.state() == RoomState::Joined && r.is_space())
                .ok_or_else(|| BackendError::RoomNotFound(space_id_owned.clone()))?;

            apply_moderation_action_to_room(
                &client,
                &space_room,
                &parsed_user,
                action,
                clean_reason.as_deref(),
            )
            .await?;

            let mut succeeded_rooms = Vec::new();
            let mut skipped_rooms = Vec::new();
            let mut failed_rooms = Vec::new();

            for raw_child in children {
                let Ok(parsed_child) = RoomId::parse(raw_child.trim()) else {
                    failed_rooms.push(SpaceCascadeFailure {
                        room_id: raw_child.clone(),
                        room_name: raw_child,
                        error: "Invalid child room ID.".to_owned(),
                    });
                    continue;
                };
                let Some(child_room) = client
                    .get_room(&parsed_child)
                    .filter(|r| r.state() == RoomState::Joined && !r.is_space())
                else {
                    skipped_rooms.push(raw_child);
                    continue;
                };
                let room_name = child_room
                    .name()
                    .filter(|n| !n.trim().is_empty())
                    .unwrap_or_else(|| parsed_child.to_string());

                match apply_moderation_action_to_room(
                    &client,
                    &child_room,
                    &parsed_user,
                    action,
                    clean_reason.as_deref(),
                )
                .await
                {
                    Ok(()) => succeeded_rooms.push(room_name),
                    Err(BackendError::Forbidden(msg)) => {
                        skipped_rooms.push(format!("{room_name} ({msg})"));
                    }
                    Err(err) => failed_rooms.push(SpaceCascadeFailure {
                        room_id: parsed_child.to_string(),
                        room_name,
                        error: err.to_string(),
                    }),
                }
            }

            let action_verb = match action {
                SpaceModerationAction::Kick => "Kicked from Space",
                SpaceModerationAction::Ban => "Banned from Space",
                SpaceModerationAction::Unban => "Unbanned in Space",
            };
            let summary = build_cascade_summary(
                action_verb,
                succeeded_rooms.len(),
                skipped_rooms.len(),
                failed_rooms.len(),
            );
            Ok(SpaceCascadeReport {
                scope: "space_moderate_user".to_owned(),
                space_id: space_id_owned,
                target_user_id: user_id_owned,
                summary,
                succeeded_rooms,
                skipped_rooms,
                failed_rooms,
            })
        })
        .await
    }

    async fn fetch_room_settings(
        &self,
        room_id: &str,
    ) -> Result<RoomSettingsSnapshot, BackendError> {
        let room_id_owned = room_id.trim().to_owned();
        if room_id_owned.is_empty() {
            return Err(BackendError::InvalidInput(
                "room_id cannot be empty".to_owned(),
            ));
        }
        self.with_client(|client, _maps, _evt_tx, _hs| async move {
            let parsed = RoomId::parse(&room_id_owned).map_err(|e| {
                BackendError::InvalidInput(format!("invalid room_id `{room_id_owned}`: {e}"))
            })?;
            let room = client
                .get_room(&parsed)
                .filter(|r| r.state() == RoomState::Joined)
                .ok_or_else(|| BackendError::RoomNotFound(room_id_owned.clone()))?;
            Ok(build_room_settings_snapshot(&client, &room).await)
        })
        .await
    }

    async fn update_room_profile(
        &self,
        room_id: &str,
        name: String,
        topic: Option<String>,
    ) -> Result<(), BackendError> {
        let room_id_owned = room_id.trim().to_owned();
        if room_id_owned.is_empty() {
            return Err(BackendError::InvalidInput(
                "room_id cannot be empty".to_owned(),
            ));
        }
        let trimmed_name = name.trim().to_owned();
        if trimmed_name.is_empty() {
            return Err(BackendError::InvalidInput(
                "Room name cannot be empty".to_owned(),
            ));
        }
        let desired_topic = topic
            .map(|t| t.trim().to_owned())
            .filter(|t| !t.is_empty())
            .unwrap_or_default();

        self.with_client(|client, maps, evt_tx, _hs| async move {
            let parsed = RoomId::parse(&room_id_owned).map_err(|e| {
                BackendError::InvalidInput(format!("invalid room_id `{room_id_owned}`: {e}"))
            })?;
            let room = client
                .get_room(&parsed)
                .filter(|r| r.state() == RoomState::Joined)
                .ok_or_else(|| BackendError::RoomNotFound(room_id_owned.clone()))?;

            let current_name = room.name().unwrap_or_default();
            if trimmed_name != current_name {
                room.set_name(trimmed_name)
                    .await
                    .map_err(|e| BackendError::Protocol(e.to_string()))?;
            }
            let current_topic = room.topic().unwrap_or_default();
            if desired_topic != current_topic {
                room.set_room_topic(&desired_topic)
                    .await
                    .map_err(|e| BackendError::Protocol(e.to_string()))?;
            }

            emit_topology_snapshot(&client, &maps, &evt_tx).await;
            Ok(())
        })
        .await
    }

    async fn set_room_avatar(&self, room_id: &str, file_path: PathBuf) -> Result<(), BackendError> {
        let room_id_owned = room_id.trim().to_owned();
        if room_id_owned.is_empty() {
            return Err(BackendError::InvalidInput(
                "room_id cannot be empty".to_owned(),
            ));
        }
        if file_path.as_os_str().is_empty()
            || file_path.to_str().is_some_and(|s| s.trim().is_empty())
        {
            return Err(BackendError::InvalidInput(
                "avatar file path cannot be empty".to_owned(),
            ));
        }

        let (bytes, mime_str) =
            tokio::task::spawn_blocking(move || read_and_validate_space_avatar(&file_path))
                .await
                .map_err(|e| {
                    BackendError::Protocol(format!("failed to join avatar read task: {e}"))
                })??;
        let mime: Mime = mime_str.parse().map_err(|e| {
            BackendError::InvalidInput(format!("invalid avatar MIME `{mime_str}`: {e}"))
        })?;

        self.with_client(|client, maps, evt_tx, _hs| async move {
            let parsed = RoomId::parse(&room_id_owned).map_err(|e| {
                BackendError::InvalidInput(format!("invalid room_id `{room_id_owned}`: {e}"))
            })?;
            let room = client
                .get_room(&parsed)
                .filter(|r| r.state() == RoomState::Joined)
                .ok_or_else(|| BackendError::RoomNotFound(room_id_owned.clone()))?;

            room.upload_avatar(&mime, bytes, None)
                .await
                .map_err(|e| BackendError::Protocol(e.to_string()))?;

            emit_topology_snapshot(&client, &maps, &evt_tx).await;
            Ok(())
        })
        .await
    }

    async fn update_room_avatar_bytes(
        &self,
        room_id: &str,
        data: Vec<u8>,
        mime_type: String,
    ) -> Result<(), BackendError> {
        let room_id_owned = room_id.trim().to_owned();
        if room_id_owned.is_empty() {
            return Err(BackendError::InvalidInput(
                "room_id cannot be empty".to_owned(),
            ));
        }
        let sniffed_mime =
            validate_space_avatar_bytes(&data).map_err(BackendError::InvalidInput)?;
        let effective_mime = if mime_type.trim().is_empty() {
            sniffed_mime
        } else {
            let lower = mime_type.trim().to_ascii_lowercase();
            match lower.as_str() {
                "image/png" | "image/jpeg" | "image/jpg" | "image/webp" | "image/gif" => {
                    sniffed_mime
                }
                _ => {
                    return Err(BackendError::InvalidInput(
                        "Room avatar must be a PNG, JPEG, WebP, or GIF image.".to_owned(),
                    ));
                }
            }
        };
        let mime: Mime = effective_mime.parse().map_err(|e| {
            BackendError::InvalidInput(format!("invalid avatar MIME `{effective_mime}`: {e}"))
        })?;

        self.with_client(|client, maps, evt_tx, _hs| async move {
            let parsed = RoomId::parse(&room_id_owned).map_err(|e| {
                BackendError::InvalidInput(format!("invalid room_id `{room_id_owned}`: {e}"))
            })?;
            let room = client
                .get_room(&parsed)
                .filter(|r| r.state() == RoomState::Joined)
                .ok_or_else(|| BackendError::RoomNotFound(room_id_owned.clone()))?;

            room.upload_avatar(&mime, data, None)
                .await
                .map_err(|e| BackendError::Protocol(e.to_string()))?;

            emit_topology_snapshot(&client, &maps, &evt_tx).await;
            Ok(())
        })
        .await
    }

    async fn update_room_join_rule(
        &self,
        room_id: &str,
        join_rule: RoomJoinRuleMode,
    ) -> Result<(), BackendError> {
        let room_id_owned = room_id.trim().to_owned();
        if room_id_owned.is_empty() {
            return Err(BackendError::InvalidInput(
                "room_id cannot be empty".to_owned(),
            ));
        }

        self.with_client(|client, _maps, _evt_tx, _hs| async move {
            let parsed = RoomId::parse(&room_id_owned).map_err(|e| {
                BackendError::InvalidInput(format!("invalid room_id `{room_id_owned}`: {e}"))
            })?;
            let room = client
                .get_room(&parsed)
                .filter(|r| r.state() == RoomState::Joined)
                .ok_or_else(|| BackendError::RoomNotFound(room_id_owned.clone()))?;

            let info = room.clone_info();
            let room_version = info.room_version().map(|v| v.as_str().to_owned());
            let rules = info.room_version_rules_or_default();
            let validated_rule = validate_join_rule_for_room_version(
                join_rule,
                room_version.as_deref(),
                rules.authorization.knocking,
                rules.authorization.knock_restricted_join_rule,
            )
            .map_err(BackendError::InvalidInput)?;

            let content = match validated_rule {
                RoomJoinRuleMode::Invite => RoomJoinRulesEventContent::new(JoinRule::Invite),
                RoomJoinRuleMode::Public => RoomJoinRulesEventContent::new(JoinRule::Public),
                RoomJoinRuleMode::Knock => RoomJoinRulesEventContent::new(JoinRule::Knock),
                RoomJoinRuleMode::Restricted { allow_space_id } => {
                    let parsed_space_id = RoomId::parse(&allow_space_id).map_err(|e| {
                        BackendError::InvalidInput(format!(
                            "invalid Space ID `{allow_space_id}`: {e}"
                        ))
                    })?;
                    RoomJoinRulesEventContent::restricted(vec![AllowRule::room_membership(
                        parsed_space_id,
                    )])
                }
                RoomJoinRuleMode::KnockRestricted { allow_space_id } => {
                    let parsed_space_id = RoomId::parse(&allow_space_id).map_err(|e| {
                        BackendError::InvalidInput(format!(
                            "invalid Space ID `{allow_space_id}`: {e}"
                        ))
                    })?;
                    RoomJoinRulesEventContent::knock_restricted(vec![AllowRule::room_membership(
                        parsed_space_id,
                    )])
                }
                RoomJoinRuleMode::Other(_) => {
                    return Err(BackendError::InvalidInput(
                        "Unsupported join rule.".to_owned(),
                    ));
                }
            };

            room.send_state_event(content)
                .await
                .map_err(|e| BackendError::Protocol(e.to_string()))?;
            Ok(())
        })
        .await
    }

    async fn update_room_history_visibility(
        &self,
        room_id: &str,
        history_visibility: RoomHistoryVisibility,
    ) -> Result<(), BackendError> {
        let room_id_owned = room_id.trim().to_owned();
        if room_id_owned.is_empty() {
            return Err(BackendError::InvalidInput(
                "room_id cannot be empty".to_owned(),
            ));
        }
        let sdk_visibility = match history_visibility {
            RoomHistoryVisibility::WorldReadable => HistoryVisibility::WorldReadable,
            RoomHistoryVisibility::Shared => HistoryVisibility::Shared,
            RoomHistoryVisibility::Invited => HistoryVisibility::Invited,
            RoomHistoryVisibility::Joined => HistoryVisibility::Joined,
        };
        self.with_client(|client, _maps, _evt_tx, _hs| async move {
            let parsed = RoomId::parse(&room_id_owned).map_err(|e| {
                BackendError::InvalidInput(format!("invalid room_id `{room_id_owned}`: {e}"))
            })?;
            let room = client
                .get_room(&parsed)
                .filter(|r| r.state() == RoomState::Joined)
                .ok_or_else(|| BackendError::RoomNotFound(room_id_owned.clone()))?;
            room.send_state_event(RoomHistoryVisibilityEventContent::new(sdk_visibility))
                .await
                .map_err(|e| BackendError::Protocol(e.to_string()))?;
            Ok(())
        })
        .await
    }

    async fn update_room_guest_access(
        &self,
        room_id: &str,
        guest_access: bool,
    ) -> Result<(), BackendError> {
        let room_id_owned = room_id.trim().to_owned();
        if room_id_owned.is_empty() {
            return Err(BackendError::InvalidInput(
                "room_id cannot be empty".to_owned(),
            ));
        }
        let sdk_guest_access = if guest_access {
            GuestAccess::CanJoin
        } else {
            GuestAccess::Forbidden
        };
        self.with_client(|client, _maps, _evt_tx, _hs| async move {
            let parsed = RoomId::parse(&room_id_owned).map_err(|e| {
                BackendError::InvalidInput(format!("invalid room_id `{room_id_owned}`: {e}"))
            })?;
            let room = client
                .get_room(&parsed)
                .filter(|r| r.state() == RoomState::Joined)
                .ok_or_else(|| BackendError::RoomNotFound(room_id_owned.clone()))?;
            room.send_state_event(RoomGuestAccessEventContent::new(sdk_guest_access))
                .await
                .map_err(|e| BackendError::Protocol(e.to_string()))?;
            Ok(())
        })
        .await
    }

    async fn update_room_server_acl(
        &self,
        room_id: &str,
        acl: RoomServerAcl,
    ) -> Result<(), BackendError> {
        let room_id_owned = room_id.trim().to_owned();
        if room_id_owned.is_empty() {
            return Err(BackendError::InvalidInput(
                "room_id cannot be empty".to_owned(),
            ));
        }
        self.with_client(|client, _maps, _evt_tx, _hs| async move {
            let own_server = client
                .user_id()
                .map(|u| u.server_name().as_str().to_owned())
                .ok_or(BackendError::NotAuthenticated)?;
            let validated =
                validate_room_server_acl(&acl, &own_server).map_err(BackendError::InvalidInput)?;

            let parsed = RoomId::parse(&room_id_owned).map_err(|e| {
                BackendError::InvalidInput(format!("invalid room_id `{room_id_owned}`: {e}"))
            })?;
            let room = client
                .get_room(&parsed)
                .filter(|r| r.state() == RoomState::Joined)
                .ok_or_else(|| BackendError::RoomNotFound(room_id_owned.clone()))?;

            let content = RoomServerAclEventContent::new(
                validated.allow_ip_literals,
                validated.allow,
                validated.deny,
            );
            room.send_state_event(content)
                .await
                .map_err(|e| BackendError::Protocol(e.to_string()))?;
            Ok(())
        })
        .await
    }

    async fn manage_room_alias(
        &self,
        room_id: &str,
        action: RoomAliasAction,
    ) -> Result<(), BackendError> {
        let room_id_owned = room_id.trim().to_owned();
        if room_id_owned.is_empty() {
            return Err(BackendError::InvalidInput(
                "room_id cannot be empty".to_owned(),
            ));
        }
        let parsed_alias: Option<OwnedRoomAliasId> = match &action {
            RoomAliasAction::Add { alias } | RoomAliasAction::Remove { alias } => {
                let valid = validate_room_alias(alias).map_err(BackendError::InvalidInput)?;
                Some(RoomAliasId::parse(&valid).map_err(|e| {
                    BackendError::InvalidInput(format!("invalid room alias `{valid}`: {e}"))
                })?)
            }
            RoomAliasAction::SetCanonical { alias } => match alias {
                Some(raw) => {
                    let valid = validate_room_alias(raw).map_err(BackendError::InvalidInput)?;
                    Some(RoomAliasId::parse(&valid).map_err(|e| {
                        BackendError::InvalidInput(format!("invalid room alias `{valid}`: {e}"))
                    })?)
                }
                None => None,
            },
        };

        self.with_client(|client, _maps, _evt_tx, _hs| async move {
            let parsed_room = RoomId::parse(&room_id_owned).map_err(|e| {
                BackendError::InvalidInput(format!("invalid room_id `{room_id_owned}`: {e}"))
            })?;
            let room = client
                .get_room(&parsed_room)
                .filter(|r| r.state() == RoomState::Joined)
                .ok_or_else(|| BackendError::RoomNotFound(room_id_owned.clone()))?;

            let (next_canonical, next_alt, state_changed) = apply_canonical_alias_action(
                room.canonical_alias(),
                room.alt_aliases(),
                &action,
                parsed_alias.clone(),
            );

            match action {
                RoomAliasAction::Add { .. } => {
                    let alias_id = parsed_alias.ok_or_else(|| {
                        BackendError::InvalidInput("missing room alias".to_owned())
                    })?;
                    client
                        .create_room_alias(&alias_id, room.room_id())
                        .await
                        .map_err(|e| BackendError::Protocol(e.to_string()))?;
                    if state_changed {
                        let mut content = RoomCanonicalAliasEventContent::new();
                        content.alias = next_canonical;
                        content.alt_aliases = next_alt;
                        room.send_state_event(content)
                            .await
                            .map_err(|e| BackendError::Protocol(e.to_string()))?;
                    }
                }
                RoomAliasAction::Remove { .. } => {
                    let alias_id = parsed_alias.ok_or_else(|| {
                        BackendError::InvalidInput("missing room alias".to_owned())
                    })?;
                    if state_changed {
                        let mut content = RoomCanonicalAliasEventContent::new();
                        content.alias = next_canonical;
                        content.alt_aliases = next_alt;
                        room.send_state_event(content)
                            .await
                            .map_err(|e| BackendError::Protocol(e.to_string()))?;
                    }
                    if let Err(err) = client.remove_room_alias(&alias_id).await {
                        if !matches!(err.client_api_error_kind(), Some(ErrorKind::NotFound)) {
                            return Err(BackendError::Protocol(err.to_string()));
                        }
                    }
                }
                RoomAliasAction::SetCanonical { .. } => {
                    if state_changed {
                        let mut content = RoomCanonicalAliasEventContent::new();
                        content.alias = next_canonical;
                        content.alt_aliases = next_alt;
                        room.send_state_event(content)
                            .await
                            .map_err(|e| BackendError::Protocol(e.to_string()))?;
                    }
                }
            }

            Ok(())
        })
        .await
    }

    async fn enable_room_encryption(&self, room_id: &str) -> Result<(), BackendError> {
        let room_id_owned = room_id.trim().to_owned();
        if room_id_owned.is_empty() {
            return Err(BackendError::InvalidInput(
                "room_id cannot be empty".to_owned(),
            ));
        }
        self.with_client(|client, maps, evt_tx, _hs| async move {
            let parsed = RoomId::parse(&room_id_owned).map_err(|e| {
                BackendError::InvalidInput(format!("invalid room_id `{room_id_owned}`: {e}"))
            })?;
            let room = client
                .get_room(&parsed)
                .filter(|r| r.state() == RoomState::Joined)
                .ok_or_else(|| BackendError::RoomNotFound(room_id_owned.clone()))?;

            if matches!(room.encryption_state(), EncryptionState::Encrypted) {
                return Ok(());
            }
            room.enable_encryption()
                .await
                .map_err(|e| BackendError::Protocol(e.to_string()))?;
            emit_topology_snapshot(&client, &maps, &evt_tx).await;
            Ok(())
        })
        .await
    }

    async fn paginate_back(
        &self,
        room_id: &str,
        limit: u16,
    ) -> Result<PaginatedBatch, BackendError> {
        self.paginate_back_anchored(room_id, limit, BackfillAnchor::default())
            .await
    }

    async fn paginate_back_anchored(
        &self,
        room_id: &str,
        limit: u16,
        anchor: BackfillAnchor,
    ) -> Result<PaginatedBatch, BackendError> {
        let room_id_owned = room_id.to_owned();
        self.with_client(|client, maps, evt_tx, _hs| async move {
            let parsed = RoomId::parse(&room_id_owned).map_err(|e| {
                BackendError::InvalidInput(format!("invalid room_id `{room_id_owned}`: {e}"))
            })?;
            let room = client
                .get_room(&parsed)
                .ok_or_else(|| BackendError::RoomNotFound(room_id_owned.clone()))?;
            if room.state() == RoomState::Joined && !room.is_space() {
                if let (Some(me), Ok(pl)) = (client.user_id(), room.power_levels().await) {
                    let tuple = extract_room_call_power_levels_tuple(&pl, me);
                    if record_emitted_room_power_levels(&maps, &room_id_owned, tuple) {
                        let _ = evt_tx
                            .send_async(BackendEvent::LocalRoomPowerLevelsUpdated {
                                room_id: room_id_owned.clone(),
                                local_power_level: tuple.0,
                                events_default: tuple.1,
                                call_member_level: tuple.2,
                            })
                            .await;
                    }
                }
            }

            let cached_cursor = lock_maps(&maps)
                .room_back_pagination_cursors
                .get(&room_id_owned)
                .cloned();
            let start_plan = plan_backfill_start(cached_cursor.as_ref(), &anchor);
            let (initial_from, strictly_before_anchor, used_cached_cursor) = match start_plan {
                BackfillStartPlan::AlreadyExhausted => {
                    return Ok(PaginatedBatch {
                        items: Vec::new(),
                        has_more_back: false,
                    });
                }
                BackfillStartPlan::CachedCursor(tok) => (Some(tok), true, true),
                BackfillStartPlan::ResolveFreshAnchor => {
                    let resolved = resolve_room_backfill_token(&room, &anchor).await;
                    (resolved.from_token, resolved.strictly_before_anchor, false)
                }
            };

            let loop_res = execute_sdk_backfill_loop(
                &client,
                &room,
                &room_id_owned,
                limit,
                &anchor,
                initial_from,
                strictly_before_anchor,
                &maps,
                &evt_tx,
            )
            .await;

            let outcome = match loop_res {
                Ok(out) => out,
                Err(_err) if used_cached_cursor => {
                    // Cached token may be stale/expired after a homeserver restart or sync reset;
                    // drop the cached cursor and retry once from a freshly resolved anchor.
                    lock_maps(&maps)
                        .room_back_pagination_cursors
                        .remove(&room_id_owned);
                    let resolved = resolve_room_backfill_token(&room, &anchor).await;
                    execute_sdk_backfill_loop(
                        &client,
                        &room,
                        &room_id_owned,
                        limit,
                        &anchor,
                        resolved.from_token,
                        resolved.strictly_before_anchor,
                        &maps,
                        &evt_tx,
                    )
                    .await?
                }
                Err(err) => return Err(err),
            };

            let next_cursor = compute_next_cursor(
                &anchor,
                &outcome.items,
                outcome.next_from_token,
                outcome.has_more_back,
            );
            lock_maps(&maps)
                .room_back_pagination_cursors
                .insert(room_id_owned.clone(), next_cursor);

            let items = outcome.items;

            let fully_read_eid = room
                .account_data_static::<FullyReadEventContent>()
                .await
                .ok()
                .flatten()
                .and_then(|raw| raw.deserialize().ok())
                .map(|ev| ev.content.event_id.to_string());
            let mut public_read: Option<(String, Option<u64>)> = None;
            let mut private_read: Option<(String, Option<u64>)> = None;
            if let Some(me) = client.user_id() {
                if let Ok(Some((eid, receipt))) = room
                    .load_user_receipt(ReceiptType::Read, &ReceiptThread::Unthreaded, me)
                    .await
                {
                    public_read = Some((eid.to_string(), receipt.ts.map(|t| u64::from(t.0))));
                }
                if let Ok(Some((eid, receipt))) = room
                    .load_user_receipt(ReceiptType::ReadPrivate, &ReceiptThread::Unthreaded, me)
                    .await
                {
                    private_read = Some((eid.to_string(), receipt.ts.map(|t| u64::from(t.0))));
                }
            }
            let last_read_event_id =
                resolve_newer_last_read_event_id(&items, fully_read_eid, public_read, private_read);
            if let Some(last_read) = last_read_event_id {
                let _ = evt_tx
                    .send_async(BackendEvent::RoomReadStateUpdated {
                        room_id: room_id_owned.clone(),
                        last_read_event_id: Some(last_read),
                        receipts_by_event: None,
                    })
                    .await;
            }

            Ok(PaginatedBatch {
                items,
                has_more_back: outcome.has_more_back,
            })
        })
        .await
    }

    async fn send_message(&self, req: SendMessageRequest) -> Result<String, BackendError> {
        let room_id_for_debounce = req.room_id.clone();
        let event_id = self
            .with_client(|client, _maps, _evt_tx, _hs| async move {
                let parsed_room = RoomId::parse(&req.room_id).map_err(|e| {
                    BackendError::InvalidInput(format!("invalid room_id `{}`: {e}", req.room_id))
                })?;
                let room = client
                    .get_room(&parsed_room)
                    .ok_or_else(|| BackendError::RoomNotFound(req.room_id.clone()))?;

                let resolved_html =
                    resolve_outbound_formatted_html(&req.body, req.formatted_html.as_deref());
                let base_content = match resolved_html.as_deref() {
                    Some(html) => {
                        RoomMessageEventContentWithoutRelation::text_html(&req.body, html)
                    }
                    None => RoomMessageEventContentWithoutRelation::text_plain(&req.body),
                };

                let mut content: RoomMessageEventContent = match (
                    req.thread_root_event_id.as_deref(),
                    req.reply_to_event_id.as_deref(),
                ) {
                    (Some(root_str), maybe_reply_str) => {
                        let target_str = maybe_reply_str.unwrap_or(root_str);
                        let target_id = EventId::parse(target_str).map_err(|e| {
                            BackendError::InvalidInput(format!(
                                "invalid event_id `{target_str}`: {e}"
                            ))
                        })?;
                        let is_reply = if maybe_reply_str.is_some() {
                            ReplyWithinThread::Yes
                        } else {
                            ReplyWithinThread::No
                        };
                        match room
                            .make_reply_event(
                                base_content.clone(),
                                Reply {
                                    event_id: target_id.clone(),
                                    enforce_thread: EnforceThread::Threaded(is_reply),
                                    add_mentions: AddMentions::Yes,
                                },
                            )
                            .await
                        {
                            Ok(built) => built,
                            Err(_) => {
                                let root_id = EventId::parse(root_str).map_err(|e| {
                                    BackendError::InvalidInput(format!(
                                        "invalid root `{root_str}`: {e}"
                                    ))
                                })?;
                                let mut fallback = match resolved_html.as_deref() {
                                    Some(html) => {
                                        RoomMessageEventContent::text_html(&req.body, html)
                                    }
                                    None => RoomMessageEventContent::text_plain(&req.body),
                                };
                                fallback.relates_to =
                                    Some(Relation::Thread(Thread::plain(root_id, target_id)));
                                fallback
                            }
                        }
                    }
                    (None, Some(reply_str)) => {
                        let reply_id = EventId::parse(reply_str).map_err(|e| {
                            BackendError::InvalidInput(format!("invalid reply `{reply_str}`: {e}"))
                        })?;
                        room.make_reply_event(
                            base_content,
                            Reply {
                                event_id: reply_id,
                                enforce_thread: EnforceThread::MaybeThreaded,
                                add_mentions: AddMentions::Yes,
                            },
                        )
                        .await
                        .map_err(|e| BackendError::Protocol(e.to_string()))?
                    }
                    (None, None) => match resolved_html.as_deref() {
                        Some(html) => RoomMessageEventContent::text_html(&req.body, html),
                        None => RoomMessageEventContent::text_plain(&req.body),
                    },
                };

                let can_notify_room = room_can_notify_room(&room, client.user_id()).await;
                let joined_member_ids = room_joined_member_ids_for_mentions(&room, &req.body).await;
                if let Some(mentions) =
                    build_outbound_mentions(&req.body, can_notify_room, &joined_member_ids)
                {
                    content = content.add_mentions(mentions);
                }

                let txn_id: &TransactionId = req.client_txn_id.as_str().into();
                let resp = room
                    .send(content)
                    .with_transaction_id(txn_id.into())
                    .await
                    .map_err(|e| BackendError::Protocol(e.to_string()))?;

                Ok(resp.response.event_id.to_string())
            })
            .await?;
        self.typing_debounce
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&room_id_for_debounce);
        Ok(event_id)
    }

    async fn toggle_reaction(
        &self,
        room_id: &str,
        target_event_id: &str,
        key: &str,
    ) -> Result<(), BackendError> {
        let room_id_owned = room_id.to_owned();
        let target_owned = target_event_id.to_owned();
        let key_owned = key.to_owned();

        self.with_client(|client, maps, evt_tx, _hs| async move {
            let parsed_room = RoomId::parse(&room_id_owned).map_err(|e| {
                BackendError::InvalidInput(format!("invalid room_id `{room_id_owned}`: {e}"))
            })?;
            let room = client
                .get_room(&parsed_room)
                .ok_or_else(|| BackendError::RoomNotFound(room_id_owned.clone()))?;

            let existing_reaction_id = {
                let mut guard = lock_maps(&maps);
                guard.own_reactions.remove(&(
                    room_id_owned.clone(),
                    target_owned.clone(),
                    key_owned.clone(),
                ))
            };

            if let Some(reaction_ev_id) = existing_reaction_id {
                room.redact(&reaction_ev_id, None, None)
                    .await
                    .map_err(|e| BackendError::Protocol(e.to_string()))?;
                if let Some(me) = client.user_id() {
                    let _ = evt_tx
                        .send_async(BackendEvent::ReactionRemoved {
                            room_id: room_id_owned,
                            target_event_id: target_owned,
                            sender: me.to_string(),
                            key: key_owned,
                        })
                        .await;
                }
            } else {
                let target_id = EventId::parse(&target_owned).map_err(|e| {
                    BackendError::InvalidInput(format!(
                        "invalid target event `{target_owned}`: {e}"
                    ))
                })?;
                let content =
                    ReactionEventContent::new(Annotation::new(target_id, key_owned.clone()));
                let resp = room
                    .send(content)
                    .await
                    .map_err(|e| BackendError::Protocol(e.to_string()))?;
                let me_str = client.user_id().map(|u| u.to_string()).unwrap_or_default();
                {
                    let mut guard = lock_maps(&maps);
                    guard.own_reactions.insert(
                        (
                            room_id_owned.clone(),
                            target_owned.clone(),
                            key_owned.clone(),
                        ),
                        resp.response.event_id.clone(),
                    );
                    guard.reaction_by_event_id.insert(
                        (room_id_owned.clone(), resp.response.event_id.to_string()),
                        (target_owned.clone(), me_str.clone(), key_owned.clone()),
                    );
                }
                if !me_str.is_empty() {
                    let _ = evt_tx
                        .send_async(BackendEvent::ReactionUpserted {
                            room_id: room_id_owned,
                            target_event_id: target_owned,
                            sender: me_str,
                            key: key_owned,
                        })
                        .await;
                }
            }

            Ok(())
        })
        .await
    }

    async fn send_attachment(&self, req: SendAttachmentRequest) -> Result<String, BackendError> {
        self.with_client(|client, _maps, _evt_tx, _hs| async move {
            let parsed_room = RoomId::parse(&req.room_id).map_err(|e| {
                BackendError::InvalidInput(format!("invalid room_id `{}`: {e}", req.room_id))
            })?;
            let room = client
                .get_room(&parsed_room)
                .ok_or_else(|| BackendError::RoomNotFound(req.room_id.clone()))?;

            let content_type: Mime = req
                .mime_type
                .parse()
                .unwrap_or(mime::APPLICATION_OCTET_STREAM);

            let size = UInt::new(req.bytes.len() as u64);
            let att_info = if content_type.type_() == mime::IMAGE {
                let dims = sniff_image_dimensions(&req.bytes);
                AttachmentInfo::Image(BaseImageInfo {
                    height: dims.map(|(_, h)| UInt::from(h)),
                    width: dims.map(|(w, _)| UInt::from(w)),
                    size,
                    blurhash: None,
                    is_animated: None,
                })
            } else {
                AttachmentInfo::File(BaseFileInfo { size })
            };

            let mut config = AttachmentConfig::new().info(att_info);
            if let Some(ref root_str) = req.thread_root_event_id {
                let root_id = EventId::parse(root_str).map_err(|e| {
                    BackendError::InvalidInput(format!("invalid thread root `{root_str}`: {e}"))
                })?;
                config = config.reply(Some(Reply {
                    event_id: root_id,
                    enforce_thread: EnforceThread::Threaded(ReplyWithinThread::No),
                    add_mentions: AddMentions::No,
                }));
            }

            let resp = room
                .send_attachment(&req.filename, &content_type, req.bytes.to_vec(), config)
                .await
                .map_err(|e| BackendError::Protocol(e.to_string()))?;

            Ok(resp.event_id.to_string())
        })
        .await
    }

    async fn send_voice_note(&self, req: SendVoiceNoteRequest) -> Result<String, BackendError> {
        let room_id_for_debounce = req.room_id.clone();
        let event_id = self
            .with_client(|client, _maps, _evt_tx, _hs| async move {
                let parsed_room = RoomId::parse(&req.room_id).map_err(|e| {
                    BackendError::InvalidInput(format!("invalid room_id `{}`: {e}", req.room_id))
                })?;
                let room = client
                    .get_room(&parsed_room)
                    .ok_or_else(|| BackendError::RoomNotFound(req.room_id.clone()))?;

                let content_type: Mime = req
                    .mime_type
                    .parse()
                    .map_err(|e| BackendError::InvalidInput(format!("invalid mime_type: {e}")))?;
                if content_type.type_() != mime::AUDIO {
                    return Err(BackendError::InvalidInput(format!(
                        "voice note must use audio/* MIME type, got `{content_type}`"
                    )));
                }

                let unit_waveform = normalize_msc3245_waveform_to_unit(&req.waveform);
                let att_info = AttachmentInfo::Voice(BaseAudioInfo {
                    duration: Some(Duration::from_millis(req.duration_ms)),
                    size: UInt::new(req.data.len() as u64),
                    waveform: Some(unit_waveform),
                });

                let mut config = AttachmentConfig::new().info(att_info);
                if let Some(ref reply_str) = req.reply_to_event_id {
                    let reply_id = EventId::parse(reply_str).map_err(|e| {
                        BackendError::InvalidInput(format!("invalid reply `{reply_str}`: {e}"))
                    })?;
                    config = config.reply(Some(Reply {
                        event_id: reply_id,
                        enforce_thread: EnforceThread::MaybeThreaded,
                        add_mentions: AddMentions::Yes,
                    }));
                }

                let resp = room
                    .send_attachment(&req.filename, &content_type, req.data, config)
                    .await
                    .map_err(|e| BackendError::Protocol(e.to_string()))?;

                Ok(resp.event_id.to_string())
            })
            .await?;
        self.typing_debounce
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&room_id_for_debounce);
        Ok(event_id)
    }

    async fn download_attachment(
        &self,
        room_id: &str,
        event_id: &str,
    ) -> Result<DownloadedAttachment, BackendError> {
        let room_id_owned = room_id.to_owned();
        let event_id_owned = event_id.to_owned();

        self.with_client(|client, maps, _evt_tx, _hs| async move {
            let entry = {
                let guard = lock_maps(&maps);
                guard
                    .media_sources
                    .get(&(room_id_owned.clone(), event_id_owned.clone()))
                    .cloned()
            }
            .ok_or_else(|| BackendError::AttachmentNotFound(event_id_owned.clone()))?;

            // `use_cache = false` keeps decrypted private room attachments strictly in RAM
            // rather than writing plaintext into matrix-sdk's default SQLite media table.
            let bytes = client
                .media()
                .get_media_content(
                    &MediaRequestParameters {
                        source: entry.source,
                        format: MediaFormat::File,
                    },
                    false,
                )
                .await
                .map_err(|e| BackendError::Protocol(e.to_string()))?;

            Ok(DownloadedAttachment {
                room_id: room_id_owned,
                event_id: event_id_owned,
                filename: entry.filename,
                mime_type: entry.mime_type,
                data: Arc::from(bytes),
            })
        })
        .await
    }

    async fn edit_message(&self, req: EditMessageRequest) -> Result<String, BackendError> {
        self.with_client(|client, _maps, _evt_tx, _hs| async move {
            let parsed_room = RoomId::parse(&req.room_id).map_err(|e| {
                BackendError::InvalidInput(format!("invalid room_id `{}`: {e}", req.room_id))
            })?;
            let room = client
                .get_room(&parsed_room)
                .ok_or_else(|| BackendError::RoomNotFound(req.room_id.clone()))?;
            let target_id = EventId::parse(&req.target_event_id).map_err(|e| {
                BackendError::InvalidInput(format!(
                    "invalid event_id `{}`: {e}",
                    req.target_event_id
                ))
            })?;

            let resolved_html =
                resolve_outbound_formatted_html(&req.new_body, req.formatted_html.as_deref());
            let mut base_content = match resolved_html.as_deref() {
                Some(html) => {
                    RoomMessageEventContentWithoutRelation::text_html(&req.new_body, html)
                }
                None => RoomMessageEventContentWithoutRelation::text_plain(&req.new_body),
            };
            let can_notify_room = room_can_notify_room(&room, client.user_id()).await;
            let joined_member_ids = room_joined_member_ids_for_mentions(&room, &req.new_body).await;
            if let Some(mentions) =
                build_outbound_mentions(&req.new_body, can_notify_room, &joined_member_ids)
            {
                base_content = base_content.add_mentions(mentions);
            }
            let edit_content = room
                .make_edit_event(&target_id, EditedContent::RoomMessage(base_content))
                .await
                .map_err(|e| BackendError::Protocol(e.to_string()))?;
            let resp = room
                .send(edit_content)
                .await
                .map_err(|e| BackendError::Protocol(e.to_string()))?;
            Ok(resp.response.event_id.to_string())
        })
        .await
    }

    async fn redact_message(
        &self,
        room_id: &str,
        target_event_id: &str,
        reason: Option<String>,
    ) -> Result<(), BackendError> {
        let room_id_owned = room_id.to_owned();
        let target_owned = target_event_id.to_owned();
        self.with_client(|client, _maps, _evt_tx, _hs| async move {
            let parsed_room = RoomId::parse(&room_id_owned).map_err(|e| {
                BackendError::InvalidInput(format!("invalid room_id `{room_id_owned}`: {e}"))
            })?;
            let room = client
                .get_room(&parsed_room)
                .ok_or_else(|| BackendError::RoomNotFound(room_id_owned.clone()))?;
            let target_id = EventId::parse(&target_owned).map_err(|e| {
                BackendError::InvalidInput(format!("invalid event_id `{target_owned}`: {e}"))
            })?;
            room.redact(&target_id, reason.as_deref(), None)
                .await
                .map_err(|e| BackendError::Protocol(e.to_string()))?;
            Ok(())
        })
        .await
    }

    async fn recover_encryption(
        &self,
        recovery_key: SecretString,
        fix_backup: bool,
    ) -> Result<(), BackendError> {
        self.wait_for_active_e2ee_init().await?;
        self.with_client(|client, maps, evt_tx, _hs| async move {
            let trimmed = recovery_key.expose().trim();
            if trimmed.is_empty() {
                return Err(BackendError::InvalidInput(
                    "recovery key or passphrase is required".to_owned(),
                ));
            }
            let recovery = client.encryption().recovery();
            let res = if fix_backup {
                recovery.recover_and_fix_backup(trimmed).await
            } else {
                recovery.recover(trimmed).await
            };
            drop(recovery_key);
            res.map_err(|e| {
                tracing::warn!(error = %e, "4S secret storage recovery failed");
                BackendError::Auth(format!("encryption recovery failed: {e}"))
            })?;

            let current_state = recovery.state();
            let _ = evt_tx
                .send_async(BackendEvent::RecoveryStateChanged(map_sdk_recovery_state(
                    current_state,
                )))
                .await;

            download_room_keys_for_known_rooms(&client, &maps).await;
            let _ = refresh_e2ee_status_and_devices(
                &client,
                &evt_tx,
                Some(map_sdk_recovery_state_kind(current_state)),
                None,
            )
            .await;
            Ok(())
        })
        .await
    }

    async fn enable_recovery(
        &self,
        passphrase: Option<SecretString>,
    ) -> Result<SecretString, BackendError> {
        self.wait_for_active_e2ee_init().await?;
        self.with_client(|client, _maps, evt_tx, _hs| async move {
            client
                .encryption()
                .bootstrap_cross_signing_if_needed(None)
                .await
                .map_err(|e| {
                    BackendError::Protocol(format!(
                        "cross-signing bootstrap failed before enabling recovery: {e}"
                    ))
                })?;

            let recovery = client.encryption().recovery();
            let mut enable_fut = recovery.enable();
            if let Some(ref pass) = passphrase {
                let trimmed = pass.expose().trim();
                if !trimmed.is_empty() {
                    enable_fut = enable_fut.with_passphrase(trimmed);
                }
            }
            let generated = enable_fut
                .await
                .map_err(|e| BackendError::Protocol(format!("enable recovery failed: {e}")))?;
            drop(passphrase);

            let current_state = recovery.state();
            let _ = evt_tx
                .send_async(BackendEvent::RecoveryStateChanged(map_sdk_recovery_state(
                    current_state,
                )))
                .await;
            let _ = refresh_e2ee_status_and_devices(
                &client,
                &evt_tx,
                Some(map_sdk_recovery_state_kind(current_state)),
                None,
            )
            .await;

            Ok(SecretString::new(generated))
        })
        .await
    }

    async fn fetch_encryption_recovery_state(
        &self,
    ) -> Result<RecoveryStatusSnapshot, BackendError> {
        self.wait_for_active_e2ee_init().await?;
        self.with_client(|client, _maps, _evt_tx, _hs| async move {
            Ok(build_recovery_status_snapshot(&client, None, None).await)
        })
        .await
    }

    async fn recover_with_key(
        &self,
        recovery_key: RedactedSecret,
    ) -> Result<RecoveryStatusSnapshot, BackendError> {
        self.wait_for_active_e2ee_init().await?;
        self.with_client(|client, maps, evt_tx, _hs| async move {
            let trimmed = recovery_key.as_str().trim();
            if trimmed.is_empty() {
                return Err(BackendError::InvalidInput(
                    "recovery key or passphrase is required".to_owned(),
                ));
            }
            let recovery = client.encryption().recovery();
            let res = recovery.recover(trimmed).await;
            drop(recovery_key);
            res.map_err(|e| {
                tracing::warn!(error = %e, "4S secret storage recovery failed");
                BackendError::Auth(format!("encryption recovery failed: {e}"))
            })?;

            let current_state = recovery.state();
            let _ = evt_tx
                .send_async(BackendEvent::RecoveryStateChanged(map_sdk_recovery_state(
                    current_state,
                )))
                .await;

            download_room_keys_for_known_rooms(&client, &maps).await;
            let snapshot = refresh_e2ee_status_and_devices(
                &client,
                &evt_tx,
                Some(map_sdk_recovery_state_kind(current_state)),
                None,
            )
            .await;

            Ok(snapshot)
        })
        .await
    }

    async fn reset_recovery_key(&self) -> Result<RecoveryStatusSnapshot, BackendError> {
        self.wait_for_active_e2ee_init().await?;
        self.with_client(|client, _maps, evt_tx, _hs| async move {
            let recovery = client.encryption().recovery();
            let generated = match recovery.state() {
                SdkRecoveryState::Disabled | SdkRecoveryState::Unknown => {
                    client
                        .encryption()
                        .bootstrap_cross_signing_if_needed(None)
                        .await
                        .map_err(|e| {
                            BackendError::Protocol(format!(
                                "cross-signing bootstrap failed before enabling recovery: {e}"
                            ))
                        })?;
                    recovery.enable().await.map_err(|e| {
                        BackendError::Protocol(format!("enable recovery failed: {e}"))
                    })?
                }
                SdkRecoveryState::Enabled | SdkRecoveryState::Incomplete => {
                    recovery.reset_key().await.map_err(|e| {
                        BackendError::Protocol(format!("reset recovery key failed: {e}"))
                    })?
                }
            };

            let redacted = RedactedSecret::new(generated);
            let current_state = recovery.state();
            let _ = evt_tx
                .send_async(BackendEvent::RecoveryStateChanged(map_sdk_recovery_state(
                    current_state,
                )))
                .await;
            let snapshot = refresh_e2ee_status_and_devices(
                &client,
                &evt_tx,
                Some(map_sdk_recovery_state_kind(current_state)),
                Some(redacted),
            )
            .await;

            Ok(snapshot)
        })
        .await
    }

    async fn bootstrap_cross_signing(
        &self,
        password: Option<SecretString>,
    ) -> Result<(), BackendError> {
        self.with_client(|client, _maps, evt_tx, _hs| async move {
            if let Err(err) = client.encryption().bootstrap_cross_signing(None).await {
                if let (Some(uiaa_info), Some(pw)) = (err.as_uiaa_response(), password) {
                    let uid = client
                        .user_id()
                        .ok_or(BackendError::NotAuthenticated)?
                        .to_string();
                    let mut auth_pw = uiaa::Password::new(
                        uiaa::UserIdentifier::Matrix(uiaa::MatrixUserIdentifier::new(uid)),
                        pw.expose().to_owned(),
                    );
                    drop(pw);
                    auth_pw.session = uiaa_info.session.clone();
                    client
                        .encryption()
                        .bootstrap_cross_signing(Some(uiaa::AuthData::Password(auth_pw)))
                        .await
                        .map_err(|e| BackendError::Protocol(e.to_string()))?;
                } else {
                    return Err(BackendError::Protocol(err.to_string()));
                }
            }

            let _ = refresh_e2ee_status_and_devices(&client, &evt_tx, None, None).await;
            Ok(())
        })
        .await
    }

    async fn request_user_verification(&self, user_id: &str) -> Result<String, BackendError> {
        self.wait_for_active_e2ee_init().await?;
        let uid_owned = user_id.to_owned();
        self.with_client(|client, maps, evt_tx, _hs| async move {
            let parsed_uid = UserId::parse(&uid_owned).map_err(|e| {
                BackendError::InvalidInput(format!("invalid user_id `{uid_owned}`: {e}"))
            })?;

            let is_self = client.user_id().is_some_and(|me| me == &*parsed_uid);
            let identity = if is_self {
                match client.encryption().request_user_identity(&parsed_uid).await {
                    Ok(Some(id)) => id,
                    Ok(None) | Err(_) => client
                        .encryption()
                        .get_user_identity(&parsed_uid)
                        .await
                        .map_err(|e| BackendError::Protocol(e.to_string()))?
                        .ok_or_else(|| {
                            BackendError::Protocol(format!(
                                "user `{uid_owned}` has no cross-signing identity published"
                            ))
                        })?,
                }
            } else {
                match client
                    .encryption()
                    .get_user_identity(&parsed_uid)
                    .await
                    .map_err(|e| BackendError::Protocol(e.to_string()))?
                {
                    Some(id) => id,
                    None => client
                        .encryption()
                        .request_user_identity(&parsed_uid)
                        .await
                        .map_err(|e| BackendError::Protocol(e.to_string()))?
                        .ok_or_else(|| {
                            BackendError::Protocol(format!(
                                "user `{uid_owned}` has no cross-signing identity published"
                            ))
                        })?,
                }
            };

            let req = identity
                .request_verification_with_methods(vec![VerificationMethod::SasV1])
                .await
                .map_err(|e| BackendError::Protocol(e.to_string()))?;

            let flow_id = req.flow_id().to_owned();
            track_verification_request(client, req, None, maps, evt_tx).await;
            Ok(flow_id)
        })
        .await
    }

    async fn request_device_verification(
        &self,
        user_id: &str,
        device_id: &str,
    ) -> Result<String, BackendError> {
        self.wait_for_active_e2ee_init().await?;
        let uid_owned = user_id.trim().to_owned();
        let dev_owned = device_id.trim().to_owned();
        if dev_owned.is_empty() {
            return self.request_user_verification(&uid_owned).await;
        }
        self.with_client(|client, maps, evt_tx, _hs| async move {
            let parsed_uid = UserId::parse(&uid_owned).map_err(|e| {
                BackendError::InvalidInput(format!("invalid user_id `{uid_owned}`: {e}"))
            })?;
            let device = match client
                .encryption()
                .get_device(&parsed_uid, dev_owned.as_str().into())
                .await
                .map_err(|e| BackendError::Protocol(e.to_string()))?
            {
                Some(dev) => dev,
                None => {
                    let _ = client.encryption().request_user_identity(&parsed_uid).await;
                    client
                        .encryption()
                        .get_device(&parsed_uid, dev_owned.as_str().into())
                        .await
                        .map_err(|e| BackendError::Protocol(e.to_string()))?
                        .ok_or_else(|| {
                            BackendError::Protocol(format!(
                                "device `{dev_owned}` for `{uid_owned}` not found"
                            ))
                        })?
                }
            };

            let req = device
                .request_verification_with_methods(vec![VerificationMethod::SasV1])
                .await
                .map_err(|e| BackendError::Protocol(e.to_string()))?;

            let flow_id = req.flow_id().to_owned();
            track_verification_request(client, req, Some(dev_owned), maps, evt_tx).await;
            Ok(flow_id)
        })
        .await
    }

    async fn accept_verification(&self, flow_id: &str) -> Result<(), BackendError> {
        let flow_owned = flow_id.to_owned();
        self.with_client(|client, maps, evt_tx, _hs| async move {
            let req_opt = {
                let guard = lock_maps(&maps);
                guard.ver_requests.get(&flow_owned).cloned()
            };
            if let Some(req) = req_opt {
                if req.is_ready() {
                    match req.start_sas().await {
                        Ok(Some(sas)) => {
                            spawn_sas_watcher(client, sas, flow_owned, maps, evt_tx, true).await;
                        }
                        Ok(None) => {
                            tracing::debug!(
                                flow_id = %flow_owned,
                                "start_sas returned None on Ready verification request"
                            );
                        }
                        Err(err) => {
                            tracing::warn!(
                                flow_id = %flow_owned,
                                error = %err,
                                "Failed to start SAS verification"
                            );
                            return Err(BackendError::Protocol(err.to_string()));
                        }
                    }
                    return Ok(());
                }
                req.accept_with_methods(vec![VerificationMethod::SasV1])
                    .await
                    .map_err(|e| BackendError::Protocol(e.to_string()))?;
                if req.is_ready() && req.we_started() {
                    match req.start_sas().await {
                        Ok(Some(sas)) => {
                            spawn_sas_watcher(client, sas, flow_owned, maps, evt_tx, true).await;
                        }
                        Ok(None) => {
                            tracing::debug!(
                                flow_id = %flow_owned,
                                "start_sas returned None immediately after accept"
                            );
                        }
                        Err(err) => {
                            tracing::warn!(
                                flow_id = %flow_owned,
                                error = %err,
                                "Failed to start SAS verification after accept"
                            );
                        }
                    }
                }
                return Ok(());
            }

            let sas = {
                let guard = lock_maps(&maps);
                guard.sas_verifications.get(&flow_owned).cloned()
            }
            .ok_or_else(|| BackendError::VerificationNotFound(flow_owned.clone()))?;

            sas.accept()
                .await
                .map_err(|e| BackendError::Protocol(e.to_string()))
        })
        .await
    }

    async fn confirm_sas(&self, flow_id: &str) -> Result<(), BackendError> {
        let flow_owned = flow_id.to_owned();
        self.with_client(|_client, maps, _evt_tx, _hs| async move {
            let sas = {
                let guard = lock_maps(&maps);
                guard.sas_verifications.get(&flow_owned).cloned()
            }
            .ok_or_else(|| BackendError::VerificationNotFound(flow_owned.clone()))?;

            sas.confirm()
                .await
                .map_err(|e| BackendError::Protocol(e.to_string()))
        })
        .await
    }

    async fn mismatch_sas(&self, flow_id: &str) -> Result<(), BackendError> {
        let flow_owned = flow_id.to_owned();
        self.with_client(|_client, maps, _evt_tx, _hs| async move {
            let sas = {
                let guard = lock_maps(&maps);
                guard.sas_verifications.get(&flow_owned).cloned()
            }
            .ok_or_else(|| BackendError::VerificationNotFound(flow_owned.clone()))?;

            sas.mismatch()
                .await
                .map_err(|e| BackendError::Protocol(e.to_string()))
        })
        .await
    }

    async fn cancel_verification(&self, flow_id: &str) -> Result<(), BackendError> {
        let flow_owned = flow_id.to_owned();
        self.with_client(|_client, maps, _evt_tx, _hs| async move {
            let sas_opt = {
                let guard = lock_maps(&maps);
                guard.sas_verifications.get(&flow_owned).cloned()
            };
            if let Some(sas) = sas_opt {
                return sas
                    .cancel()
                    .await
                    .map_err(|e| BackendError::Protocol(e.to_string()));
            }
            let req = {
                let guard = lock_maps(&maps);
                guard.ver_requests.get(&flow_owned).cloned()
            }
            .ok_or(BackendError::VerificationNotFound(flow_owned))?;

            req.cancel()
                .await
                .map_err(|e| BackendError::Protocol(e.to_string()))
        })
        .await
    }

    async fn download_public_media(
        &self,
        mxc_uri: &str,
    ) -> Result<(String, Vec<u8>), BackendError> {
        self.download_public_media_capped(mxc_uri, MAX_PUBLIC_SINGLE_ASSET_BYTES)
            .await
    }

    async fn download_public_media_capped(
        &self,
        mxc_uri: &str,
        max_bytes: usize,
    ) -> Result<(String, Vec<u8>), BackendError> {
        validate_mxc_uri(mxc_uri).map_err(BackendError::InvalidInput)?;
        let owned_mxc = <&MxcUri>::from(mxc_uri).to_owned();
        self.with_client(|client, _maps, _evt_tx, _hs| async move {
            let bytes = stream_bounded_mxc_download(&client, &owned_mxc, max_bytes).await?;
            let mime = sniff_media_mime(&bytes).to_owned();
            Ok((mime, bytes))
        })
        .await
    }

    async fn upload_public_media(
        &self,
        mime_type: &str,
        bytes: Vec<u8>,
    ) -> Result<String, BackendError> {
        let content_type: Mime = mime_type.parse().unwrap_or(mime::APPLICATION_OCTET_STREAM);
        self.with_client(|client, _maps, _evt_tx, _hs| async move {
            let resp = client
                .media()
                .upload(&content_type, bytes, None)
                .await
                .map_err(|e| BackendError::Protocol(e.to_string()))?;
            Ok(resp.content_uri.to_string())
        })
        .await
    }

    async fn put_room_image_pack(
        &self,
        target_id: &str,
        state_key: &str,
        pack: Option<ImagePack>,
    ) -> Result<(), BackendError> {
        let target_owned = target_id.to_owned();
        let state_key_owned = state_key.to_owned();
        self.with_client(|client, _maps, _evt_tx, _hs| async move {
            let parsed_room = RoomId::parse(&target_owned).map_err(|e| {
                BackendError::InvalidInput(format!("invalid room_id `{target_owned}`: {e}"))
            })?;
            let room = client
                .get_room(&parsed_room)
                .ok_or_else(|| BackendError::RoomNotFound(target_owned.clone()))?;

            let json_val = serialize_image_pack_json(pack.as_ref());
            let raw_json = serde_json::value::to_raw_value(&json_val)
                .map_err(|e| BackendError::Protocol(e.to_string()))?;

            if let Err(err) = room
                .send_state_event_raw("m.room.image_pack", &state_key_owned, raw_json)
                .await
            {
                if matches!(err.client_api_error_kind(), Some(ErrorKind::Forbidden)) {
                    return Err(BackendError::Forbidden(format!(
                        "Missing power level to edit image packs in `{target_owned}` (requires room/Space state event permission)."
                    )));
                }
                return Err(BackendError::Protocol(err.to_string()));
            }
            Ok(())
        })
        .await
    }

    async fn put_room_soundboard(
        &self,
        target_id: &str,
        state_key: &str,
        pack: Option<SoundboardPack>,
    ) -> Result<(), BackendError> {
        let target_owned = target_id.to_owned();
        let state_key_owned = state_key.to_owned();
        self.with_client(|client, _maps, _evt_tx, _hs| async move {
            let parsed_room = RoomId::parse(&target_owned).map_err(|e| {
                BackendError::InvalidInput(format!("invalid room_id `{target_owned}`: {e}"))
            })?;
            let room = client
                .get_room(&parsed_room)
                .ok_or_else(|| BackendError::RoomNotFound(target_owned.clone()))?;

            let json_val = serialize_soundboard_pack_json(pack.as_ref());
            let raw_json = serde_json::value::to_raw_value(&json_val)
                .map_err(|e| BackendError::Protocol(e.to_string()))?;

            if let Err(err) = room
                .send_state_event_raw(ROOM_SOUNDBOARD_EVENT_TYPE, &state_key_owned, raw_json)
                .await
            {
                if matches!(err.client_api_error_kind(), Some(ErrorKind::Forbidden)) {
                    return Err(BackendError::Forbidden(format!(
                        "403 M_FORBIDDEN: Missing power level to edit soundboard in `{target_owned}` (requires moderator / state event permission)."
                    )));
                }
                return Err(BackendError::Protocol(err.to_string()));
            }
            Ok(())
        })
        .await
    }

    async fn send_sticker(&self, req: SendStickerRequest) -> Result<String, BackendError> {
        validate_mxc_uri(&req.mxc_uri).map_err(BackendError::InvalidInput)?;
        self.with_client(|client, _maps, _evt_tx, _hs| async move {
            let parsed_room = RoomId::parse(&req.room_id).map_err(|e| {
                BackendError::InvalidInput(format!("invalid room_id `{}`: {e}", req.room_id))
            })?;
            let room = client
                .get_room(&parsed_room)
                .ok_or_else(|| BackendError::RoomNotFound(req.room_id.clone()))?;

            let mut info = ImageInfo::new();
            info.mimetype = Some(req.mime_type);
            info.width = req.width.map(UInt::from);
            info.height = req.height.map(UInt::from);

            let owned_mxc = <&MxcUri>::from(req.mxc_uri.as_str()).to_owned();
            let mut content = StickerEventContent::new(req.body, info, owned_mxc);
            if let Some(ref root_str) = req.thread_root_event_id {
                let root_id = EventId::parse(root_str).map_err(|e| {
                    BackendError::InvalidInput(format!("invalid thread root `{root_str}`: {e}"))
                })?;
                content.relates_to =
                    Some(Relation::Thread(Thread::plain(root_id.clone(), root_id)));
            }

            let txn_id: &TransactionId = req.client_txn_id.as_str().into();
            let resp = room
                .send(content)
                .with_transaction_id(txn_id.into())
                .await
                .map_err(|e| BackendError::Protocol(e.to_string()))?;

            Ok(resp.response.event_id.to_string())
        })
        .await
    }

    async fn set_typing(&self, room_id: &str, typing: bool) -> Result<(), BackendError> {
        let room_id_owned = room_id.trim().to_owned();
        if room_id_owned.is_empty() {
            return Ok(());
        }
        let now = Instant::now();
        {
            let guard = self
                .typing_debounce
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            if let Some(&(prev_typing, prev_ts)) = guard.get(&room_id_owned) {
                if typing && prev_typing && now.duration_since(prev_ts) < TYPING_DEBOUNCE_WINDOW {
                    return Ok(());
                }
                if !typing && !prev_typing {
                    return Ok(());
                }
            } else if !typing {
                return Ok(());
            }
        }

        let room_id_for_call = room_id_owned.clone();
        self.with_client(|client, _maps, _evt_tx, _hs| async move {
            let parsed_room = RoomId::parse(&room_id_for_call).map_err(|e| {
                BackendError::InvalidInput(format!("invalid room_id `{room_id_for_call}`: {e}"))
            })?;
            let _room = client
                .get_room(&parsed_room)
                .ok_or_else(|| BackendError::RoomNotFound(room_id_for_call.clone()))?;
            let own_user = client
                .user_id()
                .ok_or(BackendError::NotAuthenticated)?
                .to_owned();
            let req = build_typing_request(own_user, parsed_room, typing);
            client
                .send(req)
                .await
                .map_err(|e| BackendError::Protocol(e.to_string()))?;
            let timeout_ms = if typing {
                TYPING_SERVER_TTL.as_millis() as u64
            } else {
                0
            };
            tracing::info!(
                room_id = %room_id_for_call,
                typing,
                timeout_ms,
                "typing_notice_sent"
            );
            Ok(())
        })
        .await?;

        self.typing_debounce
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(room_id_owned, (typing, Instant::now()));
        Ok(())
    }

    async fn mark_room_as_read(
        &self,
        room_id: &str,
        event_id: Option<&str>,
    ) -> Result<Option<String>, BackendError> {
        self.mark_room_as_read_with_receipt_kind(room_id, event_id, false)
            .await
    }

    async fn search_room_messages(
        &self,
        room_id: &str,
        query: &str,
    ) -> Result<(Vec<RoomSearchResult>, bool), BackendError> {
        let room_id_owned = room_id.trim().to_owned();
        let query_owned = query.trim().to_owned();
        if room_id_owned.is_empty() || query_owned.is_empty() {
            return Ok((Vec::new(), false));
        }

        self.with_client(|client, maps, _evt_tx, _hs| async move {
            let parsed_room = RoomId::parse(&room_id_owned).map_err(|e| {
                BackendError::InvalidInput(format!("invalid room_id `{room_id_owned}`: {e}"))
            })?;
            let room = client
                .get_room(&parsed_room)
                .ok_or_else(|| BackendError::RoomNotFound(room_id_owned.clone()))?;

            if matches!(room.encryption_state(), EncryptionState::Encrypted) {
                return Ok((Vec::new(), false));
            }

            let mut filter = matrix_sdk::ruma::api::client::filter::RoomEventFilter::default();
            filter.rooms = Some(vec![parsed_room]);
            filter.limit = UInt::new(50);
            let mut room_events = search_events_v3::Criteria::new(query_owned.clone());
            room_events.filter = filter;
            room_events.order_by = Some(search_events_v3::OrderBy::Recent);
            let mut criteria = search_events_v3::Categories::new();
            criteria.room_events = Some(room_events);
            let request = search_events_v3::Request::new(criteria);

            let response = match client.send(request).await {
                Ok(resp) => resp,
                Err(err) => {
                    tracing::debug!(
                        room_id = %room_id_owned,
                        query = %query_owned,
                        %err,
                        "Homeserver room search failed; keeping local timeline results"
                    );
                    return Ok((Vec::new(), false));
                }
            };

            let room_events_res = response.search_categories.room_events;

            let mut display_cache: HashMap<OwnedUserId, Option<String>> = HashMap::new();
            let mut results = Vec::new();
            for hit in room_events_res.results.into_iter().take(50) {
                let Some(raw_ev) = hit.result else {
                    continue;
                };
                let Ok(AnyTimelineEvent::MessageLike(AnyMessageLikeEvent::RoomMessage(
                    RoomMessageEvent::Original(ev),
                ))) = raw_ev.deserialize()
                else {
                    continue;
                };
                let Some(body) = extract_searchable_message_body(&ev.content.msgtype) else {
                    continue;
                };
                let resolved_name = resolve_member_display_name_cached(
                    Some(&room),
                    &ev.sender,
                    &mut display_cache,
                    &maps,
                )
                .await;
                let sender_display_name =
                    format_display_label(resolved_name.as_deref(), ev.sender.as_str());
                results.push(RoomSearchResult {
                    room_id: room_id_owned.clone(),
                    event_id: ev.event_id.to_string(),
                    sender_id: ev.sender.to_string(),
                    sender_display_name,
                    body,
                    timestamp_ms: i64::try_from(u64::from(ev.origin_server_ts.0))
                        .unwrap_or(i64::MAX),
                    source: RoomSearchSource::Server,
                });
            }

            Ok((results, true))
        })
        .await
    }

    async fn fetch_pinned_messages(
        &self,
        room_id: &str,
    ) -> Result<RoomPinnedSnapshot, BackendError> {
        let room_id_owned = room_id.trim().to_owned();
        if room_id_owned.is_empty() {
            return Err(BackendError::InvalidInput(
                "room_id cannot be empty".to_owned(),
            ));
        }

        let parsed_room = RoomId::parse(&room_id_owned).map_err(|e| {
            BackendError::InvalidInput(format!("invalid room_id `{room_id_owned}`: {e}"))
        })?;
        self.in_flight_fetch_pinned_messages
            .run(parsed_room.clone(), || async move {
                self.with_client(|client, maps, _evt_tx, _hs| async move {
                    let room = client
                        .get_room(&parsed_room)
                        .ok_or_else(|| BackendError::RoomNotFound(room_id_owned.clone()))?;

                    fetch_pinned_snapshot_for_room(&client, &room, &maps).await
                })
                .await
            })
            .await
    }

    async fn pin_message(&self, room_id: &str, event_id: &str) -> Result<(), BackendError> {
        let room_id_owned = room_id.trim().to_owned();
        let event_id_owned = event_id.trim().to_owned();
        if !is_server_context_event_id(&event_id_owned) {
            return Err(BackendError::InvalidInput(format!(
                "cannot pin synthetic or local event_id `{event_id_owned}`"
            )));
        }
        self.with_client(|client, _maps, _evt_tx, _hs| async move {
            let parsed_room = RoomId::parse(&room_id_owned).map_err(|e| {
                BackendError::InvalidInput(format!("invalid room_id `{room_id_owned}`: {e}"))
            })?;
            let parsed_event = EventId::parse(&event_id_owned).map_err(|e| {
                BackendError::InvalidInput(format!("invalid event_id `{event_id_owned}`: {e}"))
            })?;
            let room = client
                .get_room(&parsed_room)
                .ok_or_else(|| BackendError::RoomNotFound(room_id_owned.clone()))?;

            room.pin_event(&parsed_event)
                .await
                .map_err(|e| BackendError::Protocol(e.to_string()))?;
            Ok(())
        })
        .await
    }

    async fn unpin_message(&self, room_id: &str, event_id: &str) -> Result<(), BackendError> {
        let room_id_owned = room_id.trim().to_owned();
        let event_id_owned = event_id.trim().to_owned();
        if !is_server_context_event_id(&event_id_owned) {
            return Err(BackendError::InvalidInput(format!(
                "cannot unpin synthetic or local event_id `{event_id_owned}`"
            )));
        }
        self.with_client(|client, _maps, _evt_tx, _hs| async move {
            let parsed_room = RoomId::parse(&room_id_owned).map_err(|e| {
                BackendError::InvalidInput(format!("invalid room_id `{room_id_owned}`: {e}"))
            })?;
            let parsed_event = EventId::parse(&event_id_owned).map_err(|e| {
                BackendError::InvalidInput(format!("invalid event_id `{event_id_owned}`: {e}"))
            })?;
            let room = client
                .get_room(&parsed_room)
                .ok_or_else(|| BackendError::RoomNotFound(room_id_owned.clone()))?;

            room.unpin_event(&parsed_event)
                .await
                .map_err(|e| BackendError::Protocol(e.to_string()))?;
            Ok(())
        })
        .await
    }

    async fn fetch_room_notification_mode(
        &self,
        room_id: &str,
    ) -> Result<RoomNotificationMode, BackendError> {
        let room_id_owned = room_id.trim().to_owned();
        if room_id_owned.is_empty() {
            return Err(BackendError::InvalidInput(
                "room_id cannot be empty".to_owned(),
            ));
        }
        self.with_client(|client, _maps, _evt_tx, _hs| async move {
            let parsed_room = RoomId::parse(&room_id_owned).map_err(|e| {
                BackendError::InvalidInput(format!("invalid room_id `{room_id_owned}`: {e}"))
            })?;
            let settings = client.notification_settings().await;
            let sdk_mode = match settings
                .get_user_defined_room_notification_mode(&parsed_room)
                .await
            {
                Some(mode) => mode,
                None => {
                    let (is_encrypted, is_one_to_one) =
                        if let Some(room) = client.get_room(&parsed_room) {
                            let enc = IsEncrypted::from(matches!(
                                room.encryption_state(),
                                EncryptionState::Encrypted
                            ));
                            let one_to_one = IsOneToOne::from(
                                room.is_direct().await.unwrap_or(false)
                                    || room.active_members_count() == 2,
                            );
                            (enc, one_to_one)
                        } else {
                            (IsEncrypted::No, IsOneToOne::No)
                        };
                    settings
                        .get_default_room_notification_mode(is_encrypted, is_one_to_one)
                        .await
                }
            };
            Ok(map_sdk_notification_mode(sdk_mode))
        })
        .await
    }

    async fn set_room_notification_mode(
        &self,
        room_id: &str,
        mode: RoomNotificationMode,
    ) -> Result<(), BackendError> {
        let room_id_owned = room_id.trim().to_owned();
        if room_id_owned.is_empty() {
            return Err(BackendError::InvalidInput(
                "room_id cannot be empty".to_owned(),
            ));
        }
        self.with_client(|client, _maps, _evt_tx, _hs| async move {
            let parsed_room = RoomId::parse(&room_id_owned).map_err(|e| {
                BackendError::InvalidInput(format!("invalid room_id `{room_id_owned}`: {e}"))
            })?;
            let sdk_mode = match mode {
                RoomNotificationMode::All => SdkRoomNotificationMode::AllMessages,
                RoomNotificationMode::MentionsOnly => {
                    SdkRoomNotificationMode::MentionsAndKeywordsOnly
                }
                RoomNotificationMode::Muted => SdkRoomNotificationMode::Mute,
            };
            client
                .notification_settings()
                .await
                .set_room_notification_mode(&parsed_room, sdk_mode)
                .await
                .map_err(|e| BackendError::Protocol(e.to_string()))?;
            Ok(())
        })
        .await
    }

    async fn fetch_account_profile(&self) -> Result<AccountProfileSnapshot, BackendError> {
        self.with_client(|client, _maps, _evt_tx, _hs| async move {
            let user_id = client
                .user_id()
                .ok_or(BackendError::NotAuthenticated)?
                .to_string();
            let raw_display_name = client.account().get_display_name().await.ok().flatten();
            let avatar_url = client
                .account()
                .get_avatar_url()
                .await
                .ok()
                .flatten()
                .map(|uri| uri.to_string());
            let display_name = format_display_label(raw_display_name.as_deref(), &user_id);
            Ok(AccountProfileSnapshot {
                user_id,
                display_name,
                avatar_url,
            })
        })
        .await
    }

    async fn update_own_display_name(&self, display_name: &str) -> Result<(), BackendError> {
        let trimmed = display_name.trim().to_owned();
        if trimmed.is_empty() {
            return Err(BackendError::InvalidInput(
                "display name cannot be empty".to_owned(),
            ));
        }
        self.with_client(|client, _maps, _evt_tx, _hs| async move {
            client
                .account()
                .set_display_name(Some(&trimmed))
                .await
                .map_err(|e| BackendError::Protocol(e.to_string()))?;
            Ok(())
        })
        .await
    }

    async fn update_own_avatar(&self, file_path: PathBuf) -> Result<(), BackendError> {
        if file_path.as_os_str().is_empty()
            || file_path.to_str().is_some_and(|s| s.trim().is_empty())
        {
            return Err(BackendError::InvalidInput(
                "avatar file path cannot be empty".to_owned(),
            ));
        }
        let (bytes, mime_str) =
            tokio::task::spawn_blocking(move || read_and_validate_space_avatar(&file_path))
                .await
                .map_err(|e| {
                    BackendError::Protocol(format!("failed to join avatar read task: {e}"))
                })??;
        let mime: Mime = mime_str.parse().map_err(|e| {
            BackendError::InvalidInput(format!("invalid avatar MIME `{mime_str}`: {e}"))
        })?;
        self.with_client(|client, _maps, _evt_tx, _hs| async move {
            client
                .account()
                .upload_avatar(&mime, bytes)
                .await
                .map_err(|e| BackendError::Protocol(e.to_string()))?;
            Ok(())
        })
        .await
    }

    async fn update_own_avatar_bytes(
        &self,
        data: Vec<u8>,
        mime_type: String,
    ) -> Result<(), BackendError> {
        let sniffed_mime =
            validate_space_avatar_bytes(&data).map_err(BackendError::InvalidInput)?;
        let effective_mime = if mime_type.trim().is_empty() {
            sniffed_mime
        } else {
            let lower = mime_type.trim().to_ascii_lowercase();
            match lower.as_str() {
                "image/png" | "image/jpeg" | "image/jpg" | "image/webp" | "image/gif" => {
                    sniffed_mime
                }
                _ => {
                    return Err(BackendError::InvalidInput(
                        "Account avatar must be a PNG, JPEG, WebP, or GIF image.".to_owned(),
                    ));
                }
            }
        };
        let mime: Mime = effective_mime.parse().map_err(|e| {
            BackendError::InvalidInput(format!("invalid avatar MIME `{effective_mime}`: {e}"))
        })?;
        self.with_client(|client, _maps, _evt_tx, _hs| async move {
            client
                .account()
                .upload_avatar(&mime, data)
                .await
                .map_err(|e| BackendError::Protocol(e.to_string()))?;
            Ok(())
        })
        .await
    }

    async fn fetch_account_devices(&self) -> Result<Vec<AccountDeviceItem>, BackendError> {
        self.with_client(|client, _maps, _evt_tx, _hs| async move {
            collect_account_devices(&client).await
        })
        .await
    }

    async fn delete_account_device(
        &self,
        device_id: &str,
        password: Option<SecretString>,
    ) -> Result<(), BackendError> {
        let trimmed = device_id.trim().to_owned();
        if trimmed.is_empty() {
            return Err(BackendError::InvalidInput(
                "device_id cannot be empty".to_owned(),
            ));
        }
        self.with_client(|client, _maps, _evt_tx, _hs| async move {
            if client.device_id().is_some_and(|d| d.as_str() == trimmed) {
                return Err(BackendError::InvalidInput(
                    "Use Sign Out to end your current session.".to_owned(),
                ));
            }
            let parsed_device_id = OwnedDeviceId::from(trimmed.as_str());
            if let Err(err) = client
                .delete_devices(std::slice::from_ref(&parsed_device_id), None)
                .await
            {
                if let Some(uiaa_info) = err.as_uiaa_response() {
                    let supports_password = uiaa_info
                        .flows
                        .iter()
                        .any(|flow| flow.stages.contains(&uiaa::AuthType::Password));
                    if !supports_password {
                        return Err(BackendError::Protocol(
                            "This homeserver manages sessions via its OAuth account portal — revoke devices in your account web settings."
                                .to_owned(),
                        ));
                    }
                    let Some(pw) = password.filter(|p| !p.expose().is_empty()) else {
                        return Err(BackendError::Protocol(
                            "Password confirmation required to revoke this device.".to_owned(),
                        ));
                    };
                    let uid = client
                        .user_id()
                        .ok_or(BackendError::NotAuthenticated)?
                        .to_string();
                    let mut auth_pw = uiaa::Password::new(
                        uiaa::UserIdentifier::Matrix(uiaa::MatrixUserIdentifier::new(uid)),
                        pw.expose().to_owned(),
                    );
                    drop(pw);
                    auth_pw.session = uiaa_info.session.clone();
                    client
                        .delete_devices(&[parsed_device_id], Some(uiaa::AuthData::Password(auth_pw)))
                        .await
                        .map_err(|e| BackendError::Protocol(e.to_string()))?;
                } else {
                    return Err(BackendError::Protocol(err.to_string()));
                }
            }
            Ok(())
        })
        .await
    }

    async fn fetch_ignored_users(&self) -> Result<Vec<String>, BackendError> {
        self.with_client(|client, _maps, _evt_tx, _hs| async move {
            let raw = client
                .account()
                .account_data::<IgnoredUserListEventContent>()
                .await
                .map_err(|e| BackendError::Protocol(e.to_string()))?;
            let Some(raw) = raw else {
                return Ok(Vec::new());
            };
            let content = raw
                .deserialize()
                .map_err(|e| BackendError::Protocol(e.to_string()))?;
            let mut user_ids: Vec<String> = content
                .ignored_users
                .into_keys()
                .map(|uid| uid.to_string())
                .collect();
            user_ids.sort();
            user_ids.dedup();
            Ok(user_ids)
        })
        .await
    }

    async fn ignore_user(&self, user_id: &str) -> Result<(), BackendError> {
        let trimmed = user_id.trim().to_owned();
        let parsed = UserId::parse(&trimmed)
            .map_err(|e| BackendError::InvalidInput(format!("invalid user_id `{trimmed}`: {e}")))?;
        self.with_client(|client, _maps, _evt_tx, _hs| async move {
            client
                .account()
                .ignore_user(&parsed)
                .await
                .map_err(|e| BackendError::Protocol(e.to_string()))?;
            Ok(())
        })
        .await
    }

    async fn unignore_user(&self, user_id: &str) -> Result<(), BackendError> {
        let trimmed = user_id.trim().to_owned();
        let parsed = UserId::parse(&trimmed)
            .map_err(|e| BackendError::InvalidInput(format!("invalid user_id `{trimmed}`: {e}")))?;
        self.with_client(|client, _maps, _evt_tx, _hs| async move {
            client
                .account()
                .unignore_user(&parsed)
                .await
                .map_err(|e| BackendError::Protocol(e.to_string()))?;
            Ok(())
        })
        .await
    }

    async fn retry_message_decryption(
        &self,
        room_id: &str,
        event_id: &str,
    ) -> Result<bool, BackendError> {
        let rid_str = room_id.trim().to_owned();
        let eid_str = event_id.trim().to_owned();
        if !is_server_context_event_id(&eid_str) {
            return Err(BackendError::InvalidInput(format!(
                "cannot retry decryption on synthetic or local event_id `{eid_str}`"
            )));
        }
        let rid = RoomId::parse(&rid_str)
            .map_err(|e| BackendError::InvalidInput(format!("invalid room_id `{rid_str}`: {e}")))?;
        let eid = EventId::parse(&eid_str).map_err(|e| {
            BackendError::InvalidInput(format!("invalid event_id `{eid_str}`: {e}"))
        })?;

        self.with_client(|client, maps, evt_tx, _hs| async move {
            let room = client
                .get_room(&rid)
                .ok_or_else(|| BackendError::RoomNotFound(rid_str.clone()))?;
            let is_encrypted = matches!(room.encryption_state(), EncryptionState::Encrypted);
            let (cached_utd, coordinator) = {
                let guard = lock_maps(&maps);
                (
                    guard.get_utd(&rid_str, &eid_str),
                    Arc::clone(&guard.backup_key_coordinator),
                )
            };

            if let Some(ref sid) = cached_utd.as_ref().and_then(|u| u.session_id.clone()) {
                let _ = download_backup_room_key_coordinated(&client, &coordinator, &rid, sid, true)
                    .await;
            } else if !coordinator.is_rate_limited_now() {
                if let Err(err) = client
                    .encryption()
                    .backups()
                    .download_room_keys_for_room(&rid)
                    .await
                {
                    if let Some(cooldown) = extract_backup_rate_limit_cooldown(&err) {
                        coordinator.record_rate_limit(cooldown);
                    }
                }
            }

            if let Some(ref utd) = cached_utd {
                if let Ok(tl_ev) = room.decrypt_event(&utd.raw, None).await {
                    if dispatch_decrypted_timeline_event(
                        &client,
                        &rid_str,
                        &tl_ev,
                        is_encrypted,
                        &maps,
                        &evt_tx,
                    )
                    .await
                    {
                        let mut guard = lock_maps(&maps);
                        guard.remove_utd(&rid_str, &eid_str);
                        if let Some(ref sid) = utd.session_id {
                            guard
                                .utd_retry_tracker
                                .record_success(&(rid_str.clone(), sid.clone()));
                        }
                        guard
                            .utd_retry_tracker
                            .record_success(&(rid_str.clone(), eid_str.clone()));
                        return Ok(true);
                    }
                }
            }

            let fetched = room
                .event(&eid, None)
                .await
                .map_err(|e| BackendError::Protocol(format!("failed to fetch event: {e}")))?;
            if dispatch_decrypted_timeline_event(
                &client,
                &rid_str,
                &fetched,
                is_encrypted,
                &maps,
                &evt_tx,
            )
            .await
            {
                let mut guard = lock_maps(&maps);
                guard.remove_utd(&rid_str, &eid_str);
                if let Some(ref sid) = cached_utd.as_ref().and_then(|u| u.session_id.clone()) {
                    guard
                        .utd_retry_tracker
                        .record_success(&(rid_str.clone(), sid.clone()));
                }
                guard
                    .utd_retry_tracker
                    .record_success(&(rid_str.clone(), eid_str.clone()));
                return Ok(true);
            }

            let extracted_sid = serde_json::from_str::<serde_json::Value>(fetched.raw().json().get())
                .ok()
                .and_then(|v| {
                    v.get("content")
                        .and_then(|c| c.get("session_id"))
                        .and_then(|s| s.as_str())
                        .map(str::to_owned)
                });
            if let Some(ref sid) = extracted_sid {
                if cached_utd
                    .as_ref()
                    .and_then(|u| u.session_id.as_ref())
                    != Some(sid)
                {
                    let _ = download_backup_room_key_coordinated(
                        &client,
                        &coordinator,
                        &rid,
                        sid,
                        true,
                    )
                    .await;
                    if let Ok(raw_enc) = serde_json::from_str::<Raw<OriginalSyncRoomEncryptedEvent>>(
                        fetched.raw().json().get(),
                    ) {
                        if let Ok(tl_ev) = room.decrypt_event(&raw_enc, None).await {
                            if dispatch_decrypted_timeline_event(
                                &client,
                                &rid_str,
                                &tl_ev,
                                is_encrypted,
                                &maps,
                                &evt_tx,
                            )
                            .await
                            {
                                let mut guard = lock_maps(&maps);
                                guard.remove_utd(&rid_str, &eid_str);
                                guard
                                    .utd_retry_tracker
                                    .record_success(&(rid_str.clone(), sid.clone()));
                                guard
                                    .utd_retry_tracker
                                    .record_success(&(rid_str.clone(), eid_str.clone()));
                                return Ok(true);
                            }
                        }
                    }
                }
            }

            Ok(false)
        })
        .await
    }

    async fn send_call_notification(
        &self,
        room_id: &str,
        is_ring: bool,
        lifetime_ms: u64,
    ) -> Result<(), BackendError> {
        let room_id_owned = room_id.trim().to_owned();
        if room_id_owned.is_empty() {
            return Err(BackendError::InvalidInput("room_id is required".to_owned()));
        }
        let parsed_room = RoomId::parse(&room_id_owned).map_err(|e| {
            BackendError::InvalidInput(format!("invalid room_id `{room_id_owned}`: {e}"))
        })?;
        let now_ms = current_unix_ms();
        let clamped_lifetime = lifetime_ms.clamp(1_000, INCOMING_CALL_DEFAULT_LIFETIME_MS);
        let notification_type = if is_ring { "ring" } else { "notification" };
        let content = serde_json::json!({
            "sender_ts": now_ms,
            "lifetime": clamped_lifetime,
            "notification_type": notification_type,
            "m.call.intent": "audio",
            "m.mentions": { "room": true },
        });
        self.with_client(|client, _maps, _evt_tx, _hs| async move {
            let room = client
                .get_room(&parsed_room)
                .ok_or_else(|| BackendError::RoomNotFound(room_id_owned.clone()))?;
            room.send_raw(MSC4075_RTC_NOTIFICATION_EVENT_TYPE, content)
                .await
                .map_err(|e| BackendError::Protocol(format!("send_raw MSC4075 failed: {e}")))?;
            Ok(())
        })
        .await
    }

    async fn send_call_decline(
        &self,
        room_id: &str,
        notification_event_id: &str,
    ) -> Result<(), BackendError> {
        let room_id_owned = room_id.trim().to_owned();
        let notif_owned = notification_event_id.trim().to_owned();
        if room_id_owned.is_empty() || notif_owned.is_empty() {
            return Err(BackendError::InvalidInput(
                "room_id and notification_event_id are required".to_owned(),
            ));
        }
        let parsed_room = RoomId::parse(&room_id_owned).map_err(|e| {
            BackendError::InvalidInput(format!("invalid room_id `{room_id_owned}`: {e}"))
        })?;
        let content = build_msc4310_decline_content(&notif_owned);
        self.with_client(|client, _maps, _evt_tx, _hs| async move {
            let room = client
                .get_room(&parsed_room)
                .ok_or_else(|| BackendError::RoomNotFound(room_id_owned.clone()))?;
            room.send_raw(MSC4310_RTC_DECLINE_EVENT_TYPE, content)
                .await
                .map_err(|e| BackendError::Protocol(format!("send_raw MSC4310 failed: {e}")))?;
            Ok(())
        })
        .await
    }

    async fn send_call_summary(
        &self,
        room_id: &str,
        duration_secs: u64,
        caller_mxid: &str,
    ) -> Result<(), BackendError> {
        let room_id_owned = room_id.trim().to_owned();
        if room_id_owned.is_empty() {
            return Err(BackendError::InvalidInput("room_id is required".to_owned()));
        }
        let parsed_room = RoomId::parse(&room_id_owned).map_err(|e| {
            BackendError::InvalidInput(format!("invalid room_id `{room_id_owned}`: {e}"))
        })?;
        let caller_owned = caller_mxid.trim().to_owned();
        let content = build_call_summary_message_content(duration_secs, &caller_owned);
        self.with_client(|client, _maps, _evt_tx, _hs| async move {
            let Some(me) = client.user_id() else {
                return Ok(());
            };
            let Some(room) = client
                .get_room(&parsed_room)
                .filter(|r| r.state() == RoomState::Joined && !r.is_space())
            else {
                return Ok(());
            };
            // S7: Call summaries are only emitted for joined 1:1 DMs (never group rooms or Space
            // voice channels) where the local user still has permission to send `m.room.message`.
            if !is_direct_dm_room(&room).await {
                return Ok(());
            }
            if let Ok(power_levels) = room.power_levels().await {
                let local_i64 = user_power_level_to_i64(power_levels.for_user(me));
                let msg_level = power_levels
                    .events
                    .get(&TimelineEventType::RoomMessage)
                    .map(|v| i64::from(*v))
                    .unwrap_or_else(|| i64::from(power_levels.events_default));
                if !is_privileged_creator_power_level(local_i64) && local_i64 < msg_level {
                    return Ok(());
                }
            }
            room.send_raw("m.room.message", content)
                .await
                .map_err(|e| {
                    BackendError::Protocol(format!("send_raw call summary failed: {e}"))
                })?;
            Ok(())
        })
        .await
    }

    async fn set_user_status(&self, status: SelectableUserStatus) -> Result<(), BackendError> {
        *self
            .initial_user_status
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = status;
        let (client, msc3026_cache, presence_disabled, current_status) = {
            let guard = self.active.read().await;
            let Some(active) = guard.as_ref() else {
                return Err(BackendError::NotAuthenticated);
            };
            *active
                .current_status
                .lock()
                .unwrap_or_else(|p| p.into_inner()) = status;
            (
                active.client.clone(),
                Arc::clone(&active.msc3026_busy_supported),
                Arc::clone(&active.presence_api_disabled),
                Arc::clone(&active.current_status),
            )
        };

        // 1. Persist `dev.ratrix.presence` in Matrix global account data (works even when
        //    homeserver Presence API is disabled, e.g. matrix.org).
        let payload = serialize_ratrix_presence_json(status);
        let raw = Raw::new(&payload)
            .map_err(|e| BackendError::Protocol(format!("serialize dev.ratrix.presence: {e}")))?
            .cast_unchecked::<AnyGlobalAccountDataEventContent>();
        let ev_type = GlobalAccountDataEventType::from(RATRIX_PRESENCE_EVENT_TYPE);
        let save_res = client
            .account()
            .set_account_data_raw(ev_type, raw)
            .await
            .map(|_| ())
            .map_err(|e| BackendError::Protocol(format!("save dev.ratrix.presence: {e}")));

        // 2. Apply best-effort Matrix presence + sync default presence regardless of whether
        //    presence API is enabled.
        let msc3026_busy = msc3026_cache
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .unwrap_or(false);
        let _ = current_status;
        apply_matrix_presence_best_effort(&client, status, msc3026_busy, &presence_disabled).await;
        save_res
    }

    async fn apply_user_presence(&self, status: SelectableUserStatus) -> Result<(), BackendError> {
        *self
            .initial_user_status
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = status;
        let (client, msc3026_busy, presence_disabled) = {
            let guard = self.active.read().await;
            let Some(active) = guard.as_ref() else {
                return Ok(());
            };
            *active
                .current_status
                .lock()
                .unwrap_or_else(|p| p.into_inner()) = status;
            let busy = active
                .msc3026_busy_supported
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .unwrap_or(false);
            (
                active.client.clone(),
                busy,
                Arc::clone(&active.presence_api_disabled),
            )
        };
        apply_matrix_presence_best_effort(&client, status, msc3026_busy, &presence_disabled).await;
        Ok(())
    }

    async fn publish_shutdown_offline(&self, current_status: SelectableUserStatus) {
        if !should_publish_offline_on_shutdown(true, current_status) {
            return;
        }
        let (client, presence_disabled, shutdown_sent) = {
            let guard = self.active.read().await;
            let Some(active) = guard.as_ref() else {
                return;
            };
            (
                active.client.clone(),
                Arc::clone(&active.presence_api_disabled),
                Arc::clone(&active.shutdown_offline_sent),
            )
        };
        if presence_disabled.load(Ordering::Relaxed) || shutdown_sent.swap(true, Ordering::Relaxed)
        {
            return;
        }
        // Best-effort bounded offline update (<= 800 ms); NEVER touches `dev.ratrix.presence`.
        let put_fut = client.set_presence(PresenceState::Offline, None, true);
        match tokio::time::timeout(Duration::from_millis(800), put_fut).await {
            Ok(Ok(())) => {
                tracing::debug!("Published best-effort Matrix Offline presence on shutdown");
            }
            Ok(Err(err)) => {
                handle_presence_put_error(&err, &presence_disabled);
            }
            Err(_) => {
                tracing::debug!("Timed out publishing Matrix Offline presence on shutdown");
            }
        }
    }

    async fn forward_message(
        &self,
        source_room_id: &str,
        event_id: &str,
        target_room_id: &str,
    ) -> Result<String, BackendError> {
        let src_id = source_room_id.to_owned();
        let ev_id = event_id.to_owned();
        let dst_id = target_room_id.to_owned();
        if !is_server_context_event_id(&ev_id) {
            return Err(BackendError::InvalidInput(format!(
                "cannot forward synthetic or local event_id `{ev_id}`"
            )));
        }

        self.with_client(|client, _maps, _evt_tx, _hs| async move {
            let parsed_src = RoomId::parse(&src_id).map_err(|e| {
                BackendError::InvalidInput(format!("invalid source room_id `{src_id}`: {e}"))
            })?;
            let parsed_ev = EventId::parse(&ev_id).map_err(|e| {
                BackendError::InvalidInput(format!("invalid event_id `{ev_id}`: {e}"))
            })?;
            let parsed_dst = RoomId::parse(&dst_id).map_err(|e| {
                BackendError::InvalidInput(format!("invalid target room_id `{dst_id}`: {e}"))
            })?;

            let source_room = client
                .get_room(&parsed_src)
                .ok_or_else(|| BackendError::RoomNotFound(src_id.clone()))?;
            let target_room = client
                .get_room(&parsed_dst)
                .ok_or_else(|| BackendError::RoomNotFound(dst_id.clone()))?;

            if target_room.state() != RoomState::Joined {
                return Err(BackendError::Forbidden(
                    "Cannot forward into a room you have not joined.".to_owned(),
                ));
            }
            if let Some(me) = client.user_id() {
                if let Ok(pl) = target_room.power_levels().await {
                    let user_pl = pl.for_user(me);
                    let required = UserPowerLevel::Int(pl.events_default);
                    if user_pl < required {
                        return Err(BackendError::Forbidden(
                            "You do not have permission to send messages in the target room."
                                .to_owned(),
                        ));
                    }
                }
            }

            let timeline_ev = source_room
                .event(&parsed_ev, None)
                .await
                .map_err(|e| BackendError::Protocol(format!("Failed to load message: {e}")))?;

            let raw_event = timeline_ev
                .raw()
                .deserialize()
                .map_err(|e| BackendError::Protocol(format!("Failed to decode message: {e}")))?;

            let source_encrypted =
                matches!(source_room.encryption_state(), EncryptionState::Encrypted);
            let target_encrypted =
                matches!(target_room.encryption_state(), EncryptionState::Encrypted);

            match raw_event {
                AnySyncTimelineEvent::MessageLike(AnySyncMessageLikeEvent::RoomMessage(
                    SyncRoomMessageEvent::Original(orig),
                )) => match orig.content.msgtype {
                    MessageType::Text(text) => {
                        let html = text
                            .formatted
                            .as_ref()
                            .filter(|f| f.format == MessageFormat::Html)
                            .map(|f| f.body.as_str());
                        let payload = build_forwarded_text_payload(&text.body, html)
                            .map_err(BackendError::InvalidInput)?;
                        let content = match payload.formatted_html.as_deref() {
                            Some(h) => RoomMessageEventContent::text_html(&payload.body, h),
                            None => RoomMessageEventContent::text_plain(&payload.body),
                        };
                        let resp = target_room
                            .send(content)
                            .await
                            .map_err(|e| BackendError::Protocol(e.to_string()))?;
                        Ok(resp.response.event_id.to_string())
                    }
                    MessageType::Notice(notice) => {
                        let html = notice
                            .formatted
                            .as_ref()
                            .filter(|f| f.format == MessageFormat::Html)
                            .map(|f| f.body.as_str());
                        let payload = build_forwarded_text_payload(&notice.body, html)
                            .map_err(BackendError::InvalidInput)?;
                        let content = match payload.formatted_html.as_deref() {
                            Some(h) => RoomMessageEventContent::notice_html(&payload.body, h),
                            None => RoomMessageEventContent::notice_plain(&payload.body),
                        };
                        let resp = target_room
                            .send(content)
                            .await
                            .map_err(|e| BackendError::Protocol(e.to_string()))?;
                        Ok(resp.response.event_id.to_string())
                    }
                    MessageType::Emote(emote) => {
                        let html = emote
                            .formatted
                            .as_ref()
                            .filter(|f| f.format == MessageFormat::Html)
                            .map(|f| f.body.as_str());
                        let payload = build_forwarded_text_payload(&emote.body, html)
                            .map_err(BackendError::InvalidInput)?;
                        let content = match payload.formatted_html.as_deref() {
                            Some(h) => RoomMessageEventContent::emote_html(&payload.body, h),
                            None => RoomMessageEventContent::emote_plain(&payload.body),
                        };
                        let resp = target_room
                            .send(content)
                            .await
                            .map_err(|e| BackendError::Protocol(e.to_string()))?;
                        Ok(resp.response.event_id.to_string())
                    }
                    MessageType::Image(img) => {
                        let _strategy =
                            classify_media_forward_strategy(source_encrypted, target_encrypted);
                        let bytes = client
                            .media()
                            .get_media_content(
                                &MediaRequestParameters {
                                    source: img.source.clone(),
                                    format: MediaFormat::File,
                                },
                                false,
                            )
                            .await
                            .map_err(|e| BackendError::Protocol(e.to_string()))?;
                        let mime_str = img
                            .info
                            .as_deref()
                            .and_then(|i| i.mimetype.as_deref())
                            .unwrap_or("image/png");
                        let content_type: Mime = mime_str.parse().unwrap_or(mime::IMAGE_PNG);
                        let dims = sniff_image_dimensions(&bytes);
                        let info = AttachmentInfo::Image(BaseImageInfo {
                            height: img
                                .info
                                .as_deref()
                                .and_then(|i| i.height)
                                .or_else(|| dims.map(|(_, h)| UInt::from(h))),
                            width: img
                                .info
                                .as_deref()
                                .and_then(|i| i.width)
                                .or_else(|| dims.map(|(w, _)| UInt::from(w))),
                            size: UInt::new(bytes.len() as u64),
                            blurhash: img.info.as_deref().and_then(|i| i.blurhash.clone()),
                            is_animated: img.info.as_deref().and_then(|i| i.is_animated),
                        });
                        let filename = img.filename().to_owned();
                        let resp = target_room
                            .send_attachment(
                                &filename,
                                &content_type,
                                bytes,
                                AttachmentConfig::new().info(info),
                            )
                            .await
                            .map_err(|e| BackendError::Protocol(e.to_string()))?;
                        Ok(resp.event_id.to_string())
                    }
                    MessageType::File(file) => {
                        let _strategy =
                            classify_media_forward_strategy(source_encrypted, target_encrypted);
                        let bytes = client
                            .media()
                            .get_media_content(
                                &MediaRequestParameters {
                                    source: file.source.clone(),
                                    format: MediaFormat::File,
                                },
                                false,
                            )
                            .await
                            .map_err(|e| BackendError::Protocol(e.to_string()))?;
                        let mime_str = file
                            .info
                            .as_deref()
                            .and_then(|i| i.mimetype.as_deref())
                            .unwrap_or("application/octet-stream");
                        let content_type: Mime =
                            mime_str.parse().unwrap_or(mime::APPLICATION_OCTET_STREAM);
                        let info = AttachmentInfo::File(BaseFileInfo {
                            size: UInt::new(bytes.len() as u64),
                        });
                        let filename = file.filename().to_owned();
                        let resp = target_room
                            .send_attachment(
                                &filename,
                                &content_type,
                                bytes,
                                AttachmentConfig::new().info(info),
                            )
                            .await
                            .map_err(|e| BackendError::Protocol(e.to_string()))?;
                        Ok(resp.event_id.to_string())
                    }
                    MessageType::Audio(audio) => {
                        let _strategy =
                            classify_media_forward_strategy(source_encrypted, target_encrypted);
                        let bytes = client
                            .media()
                            .get_media_content(
                                &MediaRequestParameters {
                                    source: audio.source.clone(),
                                    format: MediaFormat::File,
                                },
                                false,
                            )
                            .await
                            .map_err(|e| BackendError::Protocol(e.to_string()))?;
                        let mime_str = audio
                            .info
                            .as_deref()
                            .and_then(|i| i.mimetype.as_deref())
                            .unwrap_or("audio/ogg");
                        let content_type: Mime =
                            mime_str.parse().unwrap_or(mime::APPLICATION_OCTET_STREAM);
                        let info = AttachmentInfo::Audio(BaseAudioInfo {
                            duration: audio.info.as_deref().and_then(|i| i.duration),
                            size: UInt::new(bytes.len() as u64),
                            waveform: None,
                        });
                        let filename = audio.filename().to_owned();
                        let resp = target_room
                            .send_attachment(
                                &filename,
                                &content_type,
                                bytes,
                                AttachmentConfig::new().info(info),
                            )
                            .await
                            .map_err(|e| BackendError::Protocol(e.to_string()))?;
                        Ok(resp.event_id.to_string())
                    }
                    MessageType::Video(video) => {
                        let _strategy =
                            classify_media_forward_strategy(source_encrypted, target_encrypted);
                        let bytes = client
                            .media()
                            .get_media_content(
                                &MediaRequestParameters {
                                    source: video.source.clone(),
                                    format: MediaFormat::File,
                                },
                                false,
                            )
                            .await
                            .map_err(|e| BackendError::Protocol(e.to_string()))?;
                        let mime_str = video
                            .info
                            .as_deref()
                            .and_then(|i| i.mimetype.as_deref())
                            .unwrap_or("video/mp4");
                        let content_type: Mime =
                            mime_str.parse().unwrap_or(mime::APPLICATION_OCTET_STREAM);
                        let info = AttachmentInfo::Video(BaseVideoInfo {
                            duration: video.info.as_deref().and_then(|i| i.duration),
                            height: video.info.as_deref().and_then(|i| i.height),
                            width: video.info.as_deref().and_then(|i| i.width),
                            size: UInt::new(bytes.len() as u64),
                            blurhash: video.info.as_deref().and_then(|i| i.blurhash.clone()),
                        });
                        let filename = video.filename().to_owned();
                        let resp = target_room
                            .send_attachment(
                                &filename,
                                &content_type,
                                bytes,
                                AttachmentConfig::new().info(info),
                            )
                            .await
                            .map_err(|e| BackendError::Protocol(e.to_string()))?;
                        Ok(resp.event_id.to_string())
                    }
                    _ => Err(BackendError::InvalidInput(
                        "This message type cannot be forwarded.".to_owned(),
                    )),
                },
                AnySyncTimelineEvent::MessageLike(AnySyncMessageLikeEvent::Sticker(
                    SyncStickerEvent::Original(orig),
                )) => match orig.content.source {
                    StickerMediaSource::Plain(url) => {
                        let content = StickerEventContent::new(
                            orig.content.body.clone(),
                            orig.content.info.clone(),
                            url,
                        );
                        let resp = target_room
                            .send(content)
                            .await
                            .map_err(|e| BackendError::Protocol(e.to_string()))?;
                        Ok(resp.response.event_id.to_string())
                    }
                    StickerMediaSource::Encrypted(file) => {
                        let _strategy =
                            classify_media_forward_strategy(source_encrypted, target_encrypted);
                        let bytes = client
                            .media()
                            .get_media_content(
                                &MediaRequestParameters {
                                    source: MediaSource::Encrypted(file),
                                    format: MediaFormat::File,
                                },
                                false,
                            )
                            .await
                            .map_err(|e| BackendError::Protocol(e.to_string()))?;
                        let mime_str = orig.content.info.mimetype.as_deref().unwrap_or("image/png");
                        let content_type: Mime = mime_str.parse().unwrap_or(mime::IMAGE_PNG);
                        let info = AttachmentInfo::Image(BaseImageInfo {
                            height: orig.content.info.height,
                            width: orig.content.info.width,
                            size: UInt::new(bytes.len() as u64),
                            blurhash: orig.content.info.blurhash,
                            is_animated: orig.content.info.is_animated,
                        });
                        let resp = target_room
                            .send_attachment(
                                &orig.content.body,
                                &content_type,
                                bytes,
                                AttachmentConfig::new().info(info),
                            )
                            .await
                            .map_err(|e| BackendError::Protocol(e.to_string()))?;
                        Ok(resp.event_id.to_string())
                    }
                    _ => Err(BackendError::InvalidInput(
                        "Unsupported sticker media source.".to_owned(),
                    )),
                },
                AnySyncTimelineEvent::MessageLike(AnySyncMessageLikeEvent::RoomEncrypted(_)) => {
                    Err(BackendError::InvalidInput(
                        "Cannot forward a message that could not be decrypted.".to_owned(),
                    ))
                }
                AnySyncTimelineEvent::MessageLike(AnySyncMessageLikeEvent::RoomMessage(
                    SyncRoomMessageEvent::Redacted(_),
                )) => Err(BackendError::InvalidInput(
                    "Cannot forward a deleted/redacted message.".to_owned(),
                )),
                _ => Err(BackendError::InvalidInput(
                    "Only text, media, and sticker messages can be forwarded.".to_owned(),
                )),
            }
        })
        .await
    }

    async fn fetch_public_rooms(
        &self,
        server: Option<String>,
        search_term: Option<String>,
        since: Option<String>,
    ) -> Result<PublicRoomDirectoryPage, BackendError> {
        let normalized_server =
            normalize_public_rooms_server(server.as_deref()).map_err(BackendError::InvalidInput)?;
        let normalized_search = search_term
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
        let normalized_since = since
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
        let append = normalized_since.is_some();

        self.with_client(|client, _maps, _evt_tx, _hs| async move {
            let mut request = public_rooms_v3::Request::new();
            request.limit = Some(UInt::from(DEFAULT_PUBLIC_ROOMS_LIMIT));
            request.since = normalized_since;
            if let Some(ref srv) = normalized_server {
                let parsed_srv = ServerName::parse(srv).map_err(|e| {
                    BackendError::InvalidInput(format!("Invalid server name `{srv}`: {e}"))
                })?;
                request.server = Some(parsed_srv);
            }
            let mut filter = PublicRoomsFilter::new();
            filter.generic_search_term = normalized_search.clone();
            request.filter = filter;

            let response = client
                .public_rooms_filtered(request)
                .await
                .map_err(|e| BackendError::Protocol(e.to_string()))?;

            let rooms = response
                .chunk
                .into_iter()
                .map(map_public_room_chunk)
                .collect();

            Ok(PublicRoomDirectoryPage {
                server: normalized_server,
                search_term: normalized_search,
                append,
                rooms,
                next_batch: response.next_batch,
                total_room_count_estimate: response.total_room_count_estimate.map(u64::from),
            })
        })
        .await
    }

    async fn export_room_keys(
        &self,
        path: PathBuf,
        passphrase: SecretString,
    ) -> Result<(), BackendError> {
        validate_room_key_export_request(&path, &passphrase).map_err(BackendError::InvalidInput)?;

        self.with_client(|client, _maps, _evt_tx, _hs| async move {
            precreate_private_key_file(&path).map_err(BackendError::Store)?;
            client
                .encryption()
                .export_room_keys(path.clone(), passphrase.expose(), |_| true)
                .await
                .map_err(|e| BackendError::Store(format!("Failed to export room keys: {e}")))?;
            enforce_private_key_file_permissions(&path).map_err(BackendError::Store)?;
            Ok(())
        })
        .await
    }

    async fn import_room_keys(
        &self,
        path: PathBuf,
        passphrase: SecretString,
    ) -> Result<(u64, u64), BackendError> {
        validate_room_key_import_request(&path, &passphrase).map_err(BackendError::InvalidInput)?;

        self.with_client(|client, maps, _evt_tx, _hs| async move {
            let res = client
                .encryption()
                .import_room_keys(path, passphrase.expose())
                .await
                .map_err(|e| BackendError::Store(format!("Failed to import room keys: {e}")))?;
            lock_maps(&maps)
                .backup_key_coordinator
                .clear_negative_cache();
            Ok((res.imported_count as u64, res.total_count as u64))
        })
        .await
    }

    fn set_active_room(&self, room_id: Option<&str>) {
        let next = room_id
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let changed = {
            let mut guard = self
                .active_room_id
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            if *guard == next {
                false
            } else {
                *guard = next.clone();
                true
            }
        };
        if !changed {
            return;
        }
        let Some(target_room_id) = next else {
            return;
        };
        let active = Arc::clone(&self.active);
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            let active_for_spawn = Arc::clone(&active);
            handle.spawn(async move {
                let session_parts = {
                    let guard = active_for_spawn.read().await;
                    guard
                        .as_ref()
                        .map(|s| (s.client.clone(), Arc::clone(&s.maps), s.evt_tx.clone()))
                };
                if let Some((client, maps, evt_tx)) = session_parts {
                    let maps_abort = Arc::clone(&maps);
                    let abort = tokio::spawn(async move {
                        hydrate_room_utd_backup_keys(client, maps, evt_tx, target_room_id).await;
                    })
                    .abort_handle();
                    lock_maps(&maps_abort).push_watcher_abort(abort);
                }
            });
        }
    }
}

pub(crate) fn map_public_room_chunk(chunk: PublicRoomsChunk) -> PublicRoomEntry {
    let canonical_alias = chunk.canonical_alias.map(|a| a.to_string());
    let name = chunk
        .name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .or_else(|| canonical_alias.clone())
        .unwrap_or_else(|| chunk.room_id.to_string());
    let topic = chunk
        .topic
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);
    let join_rule = match chunk.join_rule {
        JoinRuleKind::Public => Some(RoomJoinRuleMode::Public),
        JoinRuleKind::Knock => Some(RoomJoinRuleMode::Knock),
        _ => None,
    };
    PublicRoomEntry {
        room_id: chunk.room_id.to_string(),
        name,
        canonical_alias,
        topic,
        avatar_url: chunk.avatar_url.map(|u| u.to_string()),
        num_joined_members: u64::from(chunk.num_joined_members),
        is_space: matches!(chunk.room_type, Some(RoomType::Space)),
        world_readable: chunk.world_readable,
        guest_can_join: chunk.guest_can_join,
        join_rule,
        already_joined: false,
    }
}

/// Pre-creates the key export file with owner-only `0600` permissions on Linux so key material is
/// never written to a world-readable file even momentarily.
#[cfg(target_os = "linux")]
fn precreate_private_key_file(path: &Path) -> Result<(), String> {
    use std::os::unix::fs::OpenOptionsExt;
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("Failed to create export directory: {e}"))?;
        }
    }
    std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .mode(0o600)
        .open(path)
        .map_err(|e| format!("Failed to create key export file: {e}"))?;
    enforce_private_key_file_permissions(path)
}

#[cfg(target_os = "windows")]
fn precreate_private_key_file(path: &Path) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("Failed to create export directory: {e}"))?;
        }
    }
    Ok(())
}

async fn resolve_room_backfill_token(
    room: &Room,
    anchor: &BackfillAnchor,
) -> crate::pagination::ResolvedBackfillToken {
    let context_prev_batch = if let Some(ref oldest_eid_str) = anchor.oldest_event_id {
        if is_server_context_event_id(oldest_eid_str) {
            if let Ok(parsed_eid) = EventId::parse(oldest_eid_str) {
                room.event_with_context(&parsed_eid, true, UInt::from(0u32), None)
                    .await
                    .ok()
                    .and_then(|ctx| ctx.prev_batch_token)
            } else {
                None
            }
        } else {
            None
        }
    } else {
        None
    };
    resolve_fallback_backfill_token(anchor, context_prev_batch, room.last_prev_batch())
}

#[allow(clippy::too_many_arguments)]
async fn execute_sdk_backfill_loop(
    client: &Client,
    room: &Room,
    room_id: &str,
    limit: u16,
    anchor: &BackfillAnchor,
    initial_from: Option<String>,
    strictly_before_anchor: bool,
    maps: &Arc<StdMutex<SdkRuntimeMaps>>,
    evt_tx: &flume::Sender<BackendEvent>,
) -> Result<crate::pagination::BackfillLoopOutcome<TimelineEventItem>, BackendError> {
    let anchor_clone = anchor.clone();
    run_backfill_page_loop(
        initial_from,
        MAX_CONSECUTIVE_EMPTY_BACKFILL_PAGES,
        move |page_items| {
            if strictly_before_anchor {
                !page_items.is_empty()
            } else {
                page_has_items_older_than_anchor(page_items, &anchor_clone)
            }
        },
        |from_token| {
            let client = client.clone();
            let room = room.clone();
            let room_id_owned = room_id.to_owned();
            let maps = Arc::clone(maps);
            let evt_tx = evt_tx.clone();
            async move {
                let mut opts = MessagesOptions::backward();
                opts.limit = limit.into();
                opts.from = from_token;
                let resp = room
                    .messages(opts)
                    .await
                    .map_err(|e| BackendError::Protocol(e.to_string()))?;

                let raw_chunk_len = resp.chunk.len();
                let end_token = resp.end;
                let is_dm = is_direct_dm_room(&room).await;
                let local_uid_owned = client.user_id().map(|u| u.as_str().to_owned());
                let mut items: Vec<TimelineEventItem> = Vec::new();
                let mut msc4075_notifications: Vec<ParsedCallNotification> = Vec::new();
                let mut msc4310_declines: BTreeMap<String, ParsedCallDecline> = BTreeMap::new();
                let mut local_call_join_timestamps_ms: Vec<u64> = Vec::new();
                let mut member_name_cache: HashMap<OwnedUserId, Option<String>> = HashMap::new();

                // `backward()` returns newest-first; reverse so prepended slice is chronological.
                for tl_event in resp.chunk.into_iter().rev() {
                    let is_encrypted = tl_event.encryption_info().is_some();
                    match tl_event.raw().deserialize() {
                        Ok(AnySyncTimelineEvent::MessageLike(
                            AnySyncMessageLikeEvent::RoomMessage(SyncRoomMessageEvent::Original(
                                orig,
                            )),
                        )) => {
                            if let Some(Relation::Replacement(repl)) = &orig.content.relates_to {
                                if let Some((new_body, inline_emotes)) =
                                    extract_replacement_body(&repl.new_content.msgtype)
                                {
                                    let target_id = repl.event_id.to_string();
                                    let edit_ts = u64::from(orig.origin_server_ts.0);
                                    let sender_str = orig.sender.to_string();
                                    if let Some(target_item) =
                                        items.iter_mut().find(|it| it.event_id == target_id)
                                    {
                                        if target_item.sender == sender_str
                                            && !matches!(
                                                target_item.payload,
                                                TimelinePayload::Redacted
                                            )
                                            && target_item
                                                .latest_edit_ts_ms
                                                .is_none_or(|prev| edit_ts >= prev)
                                        {
                                            target_item.payload = TimelinePayload::Text {
                                                body: new_body,
                                                inline_emotes,
                                            };
                                            target_item.is_edited = true;
                                            target_item.latest_edit_ts_ms = Some(edit_ts);
                                        }
                                    } else {
                                        let _ = evt_tx
                                            .send_async(BackendEvent::MessageEdited {
                                                room_id: room_id_owned.clone(),
                                                target_event_id: target_id,
                                                edit_event_id: orig.event_id.to_string(),
                                                sender: sender_str,
                                                new_body,
                                                inline_emotes,
                                                edited_ts_ms: edit_ts,
                                            })
                                            .await;
                                    }
                                }
                            } else {
                                let sender_display_name = resolve_member_display_name_cached(
                                    Some(&room),
                                    &orig.sender,
                                    &mut member_name_cache,
                                    &maps,
                                )
                                .await;
                                let parsed_summary = serde_json::from_str::<serde_json::Value>(
                                    tl_event.raw().json().get(),
                                )
                                .ok()
                                .and_then(|val| parse_call_summary_from_json(&val));
                                if let Some(summary) = parsed_summary {
                                    // Strictly 1:1 DMs only: suppress call-summary notices in
                                    // group rooms and Space voice channels.
                                    if is_dm {
                                        items.push(build_call_notice_timeline_item(
                                            orig.event_id.to_string(),
                                            room_id_owned.clone(),
                                            orig.sender.to_string(),
                                            sender_display_name.clone(),
                                            u64::from(orig.origin_server_ts.0),
                                            summary.kind,
                                            summary.caller_mxid,
                                            sender_display_name,
                                            summary.duration_secs,
                                            None,
                                        ));
                                    }
                                } else if let Some(item) = convert_timeline_message(
                                    &room_id_owned,
                                    orig.event_id.as_str(),
                                    orig.sender.as_str(),
                                    sender_display_name,
                                    u64::from(orig.origin_server_ts.0),
                                    &orig.content,
                                    is_encrypted,
                                    &maps,
                                ) {
                                    items.push(item);
                                }
                            }
                        }
                        Ok(AnySyncTimelineEvent::MessageLike(
                            AnySyncMessageLikeEvent::Sticker(SyncStickerEvent::Original(orig)),
                        )) => {
                            let sender_display_name = resolve_member_display_name_cached(
                                Some(&room),
                                &orig.sender,
                                &mut member_name_cache,
                                &maps,
                            )
                            .await;
                            if let Some(item) = convert_sticker_message(
                                &room_id_owned,
                                orig.event_id.as_str(),
                                orig.sender.as_str(),
                                sender_display_name,
                                u64::from(orig.origin_server_ts.0),
                                &orig.content,
                                is_encrypted,
                            ) {
                                items.push(item);
                            }
                        }
                        Ok(AnySyncTimelineEvent::MessageLike(
                            AnySyncMessageLikeEvent::Reaction(SyncReactionEvent::Original(orig)),
                        )) => {
                            let target_id = orig.content.relates_to.event_id.to_string();
                            let key = orig.content.relates_to.key.clone();
                            let sender = orig.sender.to_string();
                            {
                                let mut guard = lock_maps(&maps);
                                guard.reaction_by_event_id.insert(
                                    (room_id_owned.clone(), orig.event_id.to_string()),
                                    (target_id.clone(), sender.clone(), key.clone()),
                                );
                                if client.user_id().is_some_and(|me| me == orig.sender) {
                                    guard.own_reactions.insert(
                                        (room_id_owned.clone(), target_id.clone(), key.clone()),
                                        orig.event_id.clone(),
                                    );
                                }
                            }
                            if let Some(target_item) =
                                items.iter_mut().find(|it| it.event_id == target_id)
                            {
                                upsert_reaction_group(&mut target_item.reactions, &key, &sender);
                            } else {
                                let _ = evt_tx
                                    .send_async(BackendEvent::ReactionUpserted {
                                        room_id: room_id_owned.clone(),
                                        target_event_id: target_id,
                                        sender,
                                        key,
                                    })
                                    .await;
                            }
                        }
                        Ok(AnySyncTimelineEvent::MessageLike(
                            AnySyncMessageLikeEvent::RoomRedaction(
                                SyncRoomRedactionEvent::Original(orig),
                            ),
                        )) => {
                            if let Some(redacted_id) = orig.content.redacts.or(orig.redacts) {
                                let redacted_str = redacted_id.to_string();
                                let removed_reaction = {
                                    let mut guard = lock_maps(&maps);
                                    let rx = guard
                                        .reaction_by_event_id
                                        .remove(&(room_id_owned.clone(), redacted_str.clone()));
                                    if let Some((ref target_id, ref sender, ref key)) = rx {
                                        if client.user_id().is_some_and(|me| me.as_str() == sender)
                                        {
                                            guard.own_reactions.remove(&(
                                                room_id_owned.clone(),
                                                target_id.clone(),
                                                key.clone(),
                                            ));
                                        }
                                    }
                                    rx
                                };
                                if let Some((target_event_id, sender, key)) = removed_reaction {
                                    if let Some(target_item) =
                                        items.iter_mut().find(|it| it.event_id == target_event_id)
                                    {
                                        remove_reaction_from_groups(
                                            &mut target_item.reactions,
                                            &key,
                                            &sender,
                                        );
                                    } else {
                                        let _ = evt_tx
                                            .send_async(BackendEvent::ReactionRemoved {
                                                room_id: room_id_owned.clone(),
                                                target_event_id,
                                                sender,
                                                key,
                                            })
                                            .await;
                                    }
                                } else if let Some(target_item) =
                                    items.iter_mut().find(|it| it.event_id == redacted_str)
                                {
                                    target_item.payload = TimelinePayload::Redacted;
                                    target_item.reactions.clear();
                                } else {
                                    let _ = evt_tx
                                        .send_async(BackendEvent::EventRedacted {
                                            room_id: room_id_owned.clone(),
                                            target_event_id: redacted_str,
                                        })
                                        .await;
                                }
                            }
                        }
                        Ok(AnySyncTimelineEvent::MessageLike(
                            AnySyncMessageLikeEvent::RoomEncrypted(_),
                        )) => {
                            let raw_enc = tl_event
                                .raw()
                                .clone()
                                .cast_unchecked::<OriginalSyncRoomEncryptedEvent>();
                            let sender_display_name = match extract_raw_encrypted_sender(&raw_enc)
                                .and_then(|s| UserId::parse(&s).ok())
                            {
                                Some(uid) => {
                                    resolve_member_display_name_cached(
                                        Some(&room),
                                        &uid,
                                        &mut member_name_cache,
                                        &maps,
                                    )
                                    .await
                                }
                                None => None,
                            };
                            if let Some(item) =
                                utd_from_raw(&room_id_owned, raw_enc, sender_display_name, &maps)
                            {
                                items.push(item);
                            }
                        }
                        _ => {
                            if is_dm {
                                if let Ok(val) = serde_json::from_str::<serde_json::Value>(
                                    tl_event.raw().json().get(),
                                ) {
                                    if let Some(parsed) =
                                        parse_incoming_call_notification_json(&val)
                                    {
                                        msc4075_notifications.push(parsed);
                                    } else if let Some(decline) = parse_call_decline_json(&val) {
                                        msc4310_declines
                                            .insert(decline.notification_event_id.clone(), decline);
                                    } else if let Some(join_ts) =
                                        extract_local_call_member_join_ts_ms(
                                            &val,
                                            local_uid_owned.as_deref(),
                                        )
                                    {
                                        local_call_join_timestamps_ms.push(join_ts);
                                    }
                                }
                            }
                        }
                    }
                }

                if is_dm && !msc4075_notifications.is_empty() {
                    let mut resolved_names: HashMap<String, Option<String>> = HashMap::new();
                    for notif in &msc4075_notifications {
                        if !resolved_names.contains_key(&notif.sender) {
                            let name = match UserId::parse(&notif.sender) {
                                Ok(uid) => {
                                    resolve_member_display_name_cached(
                                        Some(&room),
                                        &uid,
                                        &mut member_name_cache,
                                        &maps,
                                    )
                                    .await
                                }
                                Err(_) => None,
                            };
                            resolved_names.insert(notif.sender.clone(), name);
                        }
                    }
                    for decline in msc4310_declines.values() {
                        if !resolved_names.contains_key(&decline.sender) {
                            let name = match UserId::parse(&decline.sender) {
                                Ok(uid) => {
                                    resolve_member_display_name_cached(
                                        Some(&room),
                                        &uid,
                                        &mut member_name_cache,
                                        &maps,
                                    )
                                    .await
                                }
                                Err(_) => None,
                            };
                            resolved_names.insert(decline.sender.clone(), name);
                        }
                    }
                    let synthesized = synthesize_call_notices_from_history(
                        &room_id_owned,
                        is_dm,
                        local_uid_owned.as_deref(),
                        &items,
                        &msc4075_notifications,
                        &msc4310_declines,
                        &local_call_join_timestamps_ms,
                        current_unix_ms(),
                        &resolved_names,
                    );
                    items.extend(synthesized);
                    items.sort_by_key(|it| it.timestamp_ms);
                }

                Ok(RawBackfillPage {
                    raw_chunk_len,
                    visible_items: items,
                    end_token,
                })
            }
        },
    )
    .await
}

async fn fetch_newest_room_event_id(room: &Room) -> Option<OwnedEventId> {
    let mut options = MessagesOptions::backward();
    options.limit = UInt::from(1u32);
    let response = room.messages(options).await.ok()?;
    response
        .chunk
        .into_iter()
        .find_map(|event| event.event_id().map(ToOwned::to_owned))
}

fn select_receipt_target_event_id(
    explicit: Option<OwnedEventId>,
    latest_event: Option<OwnedEventId>,
    fallback: Option<OwnedEventId>,
) -> Option<OwnedEventId> {
    explicit.or(latest_event).or(fallback)
}

impl MatrixSdkBackend {
    async fn mark_room_as_read_with_receipt_kind(
        &self,
        room_id: &str,
        event_id: Option<&str>,
        private_receipt: bool,
    ) -> Result<Option<String>, BackendError> {
        let room_id_owned = room_id.trim().to_owned();
        let event_id_owned = event_id
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        self.with_client(|client, _maps, _evt_tx, _hs| async move {
            let parsed_room = RoomId::parse(&room_id_owned).map_err(|e| {
                BackendError::InvalidInput(format!("invalid room_id `{room_id_owned}`: {e}"))
            })?;
            let room = client
                .get_room(&parsed_room)
                .ok_or_else(|| BackendError::RoomNotFound(room_id_owned.clone()))?;

            let explicit_event_id: Option<OwnedEventId> = match event_id_owned {
                Some(raw) if is_server_context_event_id(&raw) => {
                    Some(EventId::parse(&raw).map_err(|e| {
                        BackendError::InvalidInput(format!("invalid event_id `{raw}`: {e}"))
                    })?)
                }
                // Synthetic IDs (`$...:call`, `$...:pin:...`) or optimistic local IDs are never
                // valid homeserver receipt targets; fall back to `room.latest_event()`.
                Some(_) | None => None,
            };
            let latest_event_id = if explicit_event_id.is_none() {
                room.latest_event().event_id()
            } else {
                None
            };
            let fallback_event_id = if explicit_event_id.is_none() && latest_event_id.is_none() {
                fetch_newest_room_event_id(&room).await
            } else {
                None
            };
            let target_event_id = select_receipt_target_event_id(
                explicit_event_id,
                latest_event_id,
                fallback_event_id,
            );

            let Some(eid) = target_event_id else {
                return Ok(None);
            };

            room.send_single_receipt(
                read_receipt_type(private_receipt),
                ReceiptThread::Unthreaded,
                eid.clone(),
            )
            .await
            .map_err(|e| BackendError::Protocol(e.to_string()))?;

            let _ = room
                .send_single_receipt(
                    CreateReceiptType::FullyRead,
                    ReceiptThread::Unthreaded,
                    eid.clone(),
                )
                .await;

            Ok(Some(eid.to_string()))
        })
        .await
    }
}

#[inline]
fn read_receipt_type(private_receipt: bool) -> CreateReceiptType {
    if private_receipt {
        CreateReceiptType::ReadPrivate
    } else {
        CreateReceiptType::Read
    }
}

fn resolve_newer_last_read_event_id(
    items: &[TimelineEventItem],
    fully_read: Option<String>,
    public_read: Option<(String, Option<u64>)>,
    private_read: Option<(String, Option<u64>)>,
) -> Option<String> {
    let newer_receipt = match (public_read, private_read) {
        (Some((pub_id, pub_ts)), Some((priv_id, priv_ts))) => {
            let pub_pos = items.iter().position(|i| i.event_id == pub_id);
            let priv_pos = items.iter().position(|i| i.event_id == priv_id);
            match (pub_pos, priv_pos) {
                (Some(a), Some(b)) => {
                    if b > a {
                        Some(priv_id)
                    } else {
                        Some(pub_id)
                    }
                }
                (None, Some(_)) => Some(priv_id),
                (Some(_), None) => Some(pub_id),
                (None, None) => match (pub_ts, priv_ts) {
                    (Some(a), Some(b)) if b > a => Some(priv_id),
                    (None, Some(_)) => Some(priv_id),
                    _ => Some(pub_id),
                },
            }
        }
        (Some((id, _)), None) | (None, Some((id, _))) => Some(id),
        (None, None) => None,
    };

    match (fully_read, newer_receipt) {
        (Some(fr), Some(rc)) => {
            if fr == rc {
                return Some(fr);
            }
            let fr_pos = items.iter().position(|i| i.event_id == fr);
            let rc_pos = items.iter().position(|i| i.event_id == rc);
            match (fr_pos, rc_pos) {
                (Some(a), Some(b)) => {
                    if b >= a {
                        Some(rc)
                    } else {
                        Some(fr)
                    }
                }
                (None, Some(_)) => Some(rc),
                (Some(_), None) => Some(fr),
                (None, None) => Some(rc),
            }
        }
        (Some(fr), None) => Some(fr),
        (None, Some(rc)) => Some(rc),
        (None, None) => None,
    }
}

async fn emit_initial_room_notification_modes(
    client: &Client,
    evt_tx: &flume::Sender<BackendEvent>,
) {
    let settings = client.notification_settings().await;
    for room in client.rooms() {
        if room.state() != RoomState::Joined || room.is_space() {
            continue;
        }
        let sdk_mode = match settings
            .get_user_defined_room_notification_mode(room.room_id())
            .await
        {
            Some(mode) => mode,
            None => {
                let is_encrypted = IsEncrypted::from(matches!(
                    room.encryption_state(),
                    EncryptionState::Encrypted
                ));
                let is_one_to_one = IsOneToOne::from(
                    room.is_direct().await.unwrap_or(false) || room.active_members_count() == 2,
                );
                settings
                    .get_default_room_notification_mode(is_encrypted, is_one_to_one)
                    .await
            }
        };
        let mode = map_sdk_notification_mode(sdk_mode);
        let _ = evt_tx
            .send_async(BackendEvent::RoomNotificationModeUpdated {
                room_id: room.room_id().to_string(),
                mode,
            })
            .await;
    }
}

fn map_sdk_notification_mode(mode: SdkRoomNotificationMode) -> RoomNotificationMode {
    match mode {
        SdkRoomNotificationMode::AllMessages => RoomNotificationMode::All,
        SdkRoomNotificationMode::MentionsAndKeywordsOnly => RoomNotificationMode::MentionsOnly,
        SdkRoomNotificationMode::Mute => RoomNotificationMode::Muted,
    }
}

fn extract_searchable_message_body(msgtype: &MessageType) -> Option<String> {
    match msgtype {
        MessageType::Text(t) => Some(t.body.clone()),
        MessageType::Notice(n) => Some(n.body.clone()),
        MessageType::Emote(e) => Some(format!("* {}", e.body)),
        MessageType::File(f) => Some(f.filename().to_owned()),
        MessageType::Image(i) => Some(i.filename().to_owned()),
        MessageType::Video(v) => Some(v.filename().to_owned()),
        MessageType::Audio(a) => Some(a.filename().to_owned()),
        _ => None,
    }
}

async fn fetch_pinned_snapshot_for_room(
    client: &Client,
    room: &Room,
    maps: &Arc<StdMutex<SdkRuntimeMaps>>,
) -> Result<RoomPinnedSnapshot, BackendError> {
    let mut raw_ids = room.pinned_event_ids().unwrap_or_default();
    if raw_ids.is_empty() {
        if let Ok(Some(state_ev)) = room
            .get_state_event_static::<RoomPinnedEventsEventContent>()
            .await
        {
            if let Ok(SyncOrStrippedState::Sync(sync_ev)) = state_ev.deserialize() {
                if let Some(orig) = sync_ev.as_original() {
                    raw_ids = orig.content.pinned.clone();
                }
            }
        }
    }

    let mut seen = HashSet::new();
    let mut pinned_event_ids = Vec::new();
    let mut ordered_eids = Vec::new();
    for eid in raw_ids {
        let s = eid.to_string();
        if seen.insert(s.clone()) {
            pinned_event_ids.push(s);
            ordered_eids.push(eid);
            if ordered_eids.len() >= 50 {
                break;
            }
        }
    }

    let power_levels = room.power_levels_or_default().await;
    let local_power_level = client
        .user_id()
        .map(|uid| user_power_level_to_i64(power_levels.for_user(uid)))
        .unwrap_or_else(|| i64::from(power_levels.users_default));
    let pinned_events_level = i64::from(power_levels.for_state(StateEventType::RoomPinnedEvents));
    let can_pin = can_user_pin_events(local_power_level, pinned_events_level);

    let mut display_cache: HashMap<OwnedUserId, Option<String>> = HashMap::new();
    let mut items = Vec::with_capacity(ordered_eids.len());
    for eid in ordered_eids {
        let eid_str = eid.to_string();
        let mut resolved = None;
        if let Ok(tl_ev) = room.event(&eid, None).await {
            if let Ok(AnySyncTimelineEvent::MessageLike(AnySyncMessageLikeEvent::RoomMessage(
                SyncRoomMessageEvent::Original(ev),
            ))) = tl_ev.raw().deserialize()
            {
                let body = extract_searchable_message_body(&ev.content.msgtype)
                    .unwrap_or_else(|| "[message]".to_owned());
                let dn = resolve_member_display_name_cached(
                    Some(room),
                    &ev.sender,
                    &mut display_cache,
                    maps,
                )
                .await;
                let sender_display_name = format_display_label(dn.as_deref(), ev.sender.as_str());
                resolved = Some(PinnedMessageItem {
                    event_id: eid_str.clone(),
                    sender_id: ev.sender.to_string(),
                    sender_display_name,
                    body,
                    timestamp_ms: i64::try_from(u64::from(ev.origin_server_ts.0))
                        .unwrap_or(i64::MAX),
                    is_loaded: true,
                });
            }
        }
        items.push(resolved.unwrap_or(PinnedMessageItem {
            event_id: eid_str,
            sender_id: String::new(),
            sender_display_name: "Unknown".to_owned(),
            body: "[Unable to load pinned message]".to_owned(),
            timestamp_ms: 0,
            is_loaded: false,
        }));
    }

    Ok(RoomPinnedSnapshot {
        pinned_event_ids,
        items,
        can_pin,
    })
}

fn clean_session_store_files(store_dir: &Path) {
    let Ok(entries) = std::fs::read_dir(store_dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if name.starts_with(SESSION_ENVELOPE_FILENAME) || name.contains(".sqlite") {
            if let Err(err) = std::fs::remove_file(&path) {
                tracing::warn!(
                    ?err,
                    path = %path.display(),
                    "Failed to remove stale session/SQLite file during logout"
                );
            }
        }
    }
}

fn register_client_handlers(
    client: &Client,
    maps: &Arc<StdMutex<SdkRuntimeMaps>>,
    evt_tx: &flume::Sender<BackendEvent>,
) {
    // 1. Live room message events (text, replies, threads, encrypted attachments, in-room SAS)
    {
        let maps = Arc::clone(maps);
        let evt_tx = evt_tx.clone();
        client.add_event_handler(
            move |raw_ev: Raw<OriginalSyncRoomMessageEvent>, room: Room, client: Client| {
                let maps = Arc::clone(&maps);
                let evt_tx = evt_tx.clone();
                async move {
                    let raw_json =
                        serde_json::from_str::<serde_json::Value>(raw_ev.json().get()).ok();
                    let Ok(ev) = raw_ev.deserialize() else {
                        return;
                    };
                    maybe_heal_dm_peer_on_message(&client, &room, &ev.sender, &maps).await;

                    if let Some(summary) = raw_json.as_ref().and_then(parse_call_summary_from_json)
                    {
                        if !is_direct_dm_room(&room).await {
                            return;
                        }
                        let sender_display_name =
                            resolve_member_display_name(Some(&room), &ev.sender, &maps).await;
                        let item = build_call_notice_timeline_item(
                            ev.event_id.to_string(),
                            room.room_id().to_string(),
                            ev.sender.to_string(),
                            sender_display_name.clone(),
                            u64::from(ev.origin_server_ts.0),
                            summary.kind,
                            summary.caller_mxid,
                            sender_display_name,
                            summary.duration_secs,
                            None,
                        );
                        let _ = evt_tx
                            .send_async(BackendEvent::TimelineDiff {
                                room_id: room.room_id().to_string(),
                                items: vec![item],
                                prepend_history: false,
                                has_more_back: None,
                            })
                            .await;
                        return;
                    }

                    if matches!(ev.content.msgtype, MessageType::VerificationRequest(_)) {
                        if client.user_id().is_some_and(|me| me == ev.sender) {
                            return;
                        }
                        if let Some(req) = client
                            .encryption()
                            .get_verification_request(&ev.sender, &ev.event_id)
                            .await
                        {
                            track_verification_request(client, req, None, maps, evt_tx).await;
                        }
                        return;
                    }

                    if let Some(Relation::Replacement(repl)) = &ev.content.relates_to {
                        if let Some((new_body, inline_emotes)) =
                            extract_replacement_body(&repl.new_content.msgtype)
                        {
                            let _ = evt_tx
                                .send_async(BackendEvent::MessageEdited {
                                    room_id: room.room_id().to_string(),
                                    target_event_id: repl.event_id.to_string(),
                                    edit_event_id: ev.event_id.to_string(),
                                    sender: ev.sender.to_string(),
                                    new_body,
                                    inline_emotes,
                                    edited_ts_ms: u64::from(ev.origin_server_ts.0),
                                })
                                .await;
                        }
                        return;
                    }

                    let is_encrypted =
                        matches!(room.encryption_state(), EncryptionState::Encrypted);
                    let sender_display_name =
                        resolve_member_display_name(Some(&room), &ev.sender, &maps).await;
                    if let Some(item) = convert_timeline_message(
                        room.room_id().as_str(),
                        ev.event_id.as_str(),
                        ev.sender.as_str(),
                        sender_display_name,
                        u64::from(ev.origin_server_ts.0),
                        &ev.content,
                        is_encrypted,
                        &maps,
                    ) {
                        let _ = evt_tx
                            .send_async(BackendEvent::TimelineDiff {
                                room_id: room.room_id().to_string(),
                                items: vec![item],
                                prepend_history: false,
                                has_more_back: None,
                            })
                            .await;
                    }
                }
            },
        );
    }

    // 2. Live reaction annotations (`m.reaction`)
    {
        let maps = Arc::clone(maps);
        let evt_tx = evt_tx.clone();
        client.add_event_handler(
            move |ev: OriginalSyncReactionEvent, room: Room, client: Client| {
                let maps = Arc::clone(&maps);
                let evt_tx = evt_tx.clone();
                async move {
                    let room_id = room.room_id().to_string();
                    let target_id = ev.content.relates_to.event_id.to_string();
                    let key = ev.content.relates_to.key.clone();
                    let sender = ev.sender.to_string();

                    {
                        let mut guard = lock_maps(&maps);
                        guard.reaction_by_event_id.insert(
                            (room_id.clone(), ev.event_id.to_string()),
                            (target_id.clone(), sender.clone(), key.clone()),
                        );
                        if client.user_id().is_some_and(|me| me == ev.sender) {
                            guard.own_reactions.insert(
                                (room_id.clone(), target_id.clone(), key.clone()),
                                ev.event_id.clone(),
                            );
                        }
                    }

                    let _ = evt_tx
                        .send_async(BackendEvent::ReactionUpserted {
                            room_id,
                            target_event_id: target_id,
                            sender,
                            key,
                        })
                        .await;
                }
            },
        );
    }

    // 3. Redactions (message redactions, reaction removals, and MatrixRTC call.member disconnects)
    {
        let maps = Arc::clone(maps);
        let evt_tx = evt_tx.clone();
        client.add_event_handler(
            move |ev: OriginalSyncRoomRedactionEvent, room: Room, client: Client| {
                let maps = Arc::clone(&maps);
                let evt_tx = evt_tx.clone();
                async move {
                    let Some(redacted_id) = ev.content.redacts.or(ev.redacts) else {
                        return;
                    };
                    let room_id = room.room_id().to_string();
                    let redacted_str = redacted_id.to_string();

                    let mut redacted_call_member_state_key = {
                        let mut guard = lock_maps(&maps);
                        guard
                            .known_call_member_events
                            .remove(&(room_id.clone(), redacted_str.clone()))
                    };
                    if redacted_call_member_state_key.is_none() {
                        redacted_call_member_state_key =
                            find_call_member_state_key_by_event_id(&room, &redacted_str).await;
                    }

                    if let Some(state_key) = redacted_call_member_state_key {
                        if let Some(me) = client.user_id() {
                            if ev.sender.as_str() != me.as_str()
                                && call_member_state_key_belongs_to_user(&state_key, me.as_str())
                            {
                                let reason = ev
                                    .content
                                    .reason
                                    .as_deref()
                                    .map(str::trim)
                                    .filter(|s| !s.is_empty())
                                    .map(ToOwned::to_owned);
                                let _ = evt_tx
                                    .send_async(BackendEvent::LocalCallForceDisconnected {
                                        room_id: room_id.clone(),
                                        moderator_id: ev.sender.to_string(),
                                        reason,
                                    })
                                    .await;
                            }
                        }
                        let members = collect_active_call_members(&room, &maps).await;
                        let _ = evt_tx
                            .send_async(BackendEvent::RoomCallMembersUpdated {
                                room_id: room_id.clone(),
                                members,
                            })
                            .await;
                    }

                    let removed_reaction = {
                        let mut guard = lock_maps(&maps);
                        let rx = guard
                            .reaction_by_event_id
                            .remove(&(room_id.clone(), redacted_str.clone()));
                        if let Some((ref target_event_id, ref sender, ref key)) = rx {
                            if client.user_id().is_some_and(|me| me.as_str() == sender) {
                                guard.own_reactions.remove(&(
                                    room_id.clone(),
                                    target_event_id.clone(),
                                    key.clone(),
                                ));
                            }
                        }
                        rx
                    };

                    if let Some((target_event_id, sender, key)) = removed_reaction {
                        let _ = evt_tx
                            .send_async(BackendEvent::ReactionRemoved {
                                room_id,
                                target_event_id,
                                sender,
                                key,
                            })
                            .await;
                    } else {
                        let _ = evt_tx
                            .send_async(BackendEvent::EventRedacted {
                                room_id,
                                target_event_id: redacted_str,
                            })
                            .await;
                    }
                }
            },
        );
    }

    // 4. Live sticker events (`m.sticker`)
    {
        let maps = Arc::clone(maps);
        let evt_tx = evt_tx.clone();
        client.add_event_handler(
            move |ev: OriginalSyncStickerEvent, room: Room, client: Client| {
                let maps = Arc::clone(&maps);
                let evt_tx = evt_tx.clone();
                async move {
                    maybe_heal_dm_peer_on_message(&client, &room, &ev.sender, &maps).await;
                    let is_encrypted =
                        matches!(room.encryption_state(), EncryptionState::Encrypted);
                    let sender_display_name =
                        resolve_member_display_name(Some(&room), &ev.sender, &maps).await;
                    if let Some(item) = convert_sticker_message(
                        room.room_id().as_str(),
                        ev.event_id.as_str(),
                        ev.sender.as_str(),
                        sender_display_name,
                        u64::from(ev.origin_server_ts.0),
                        &ev.content,
                        is_encrypted,
                    ) {
                        let _ = evt_tx
                            .send_async(BackendEvent::TimelineDiff {
                                room_id: room.room_id().to_string(),
                                items: vec![item],
                                prepend_history: false,
                                has_more_back: None,
                            })
                            .await;
                    }
                }
            },
        );
    }

    // 4b. Undecrypted live `m.room.encrypted` events (retained in bounded UTD cache)
    {
        let maps = Arc::clone(maps);
        let evt_tx = evt_tx.clone();
        client.add_event_handler(
            move |ev: Raw<OriginalSyncRoomEncryptedEvent>, room: Room, client: Client| {
                let maps = Arc::clone(&maps);
                let evt_tx = evt_tx.clone();
                async move {
                    let room_id = room.room_id().to_string();
                    let sender_display_name = match extract_raw_encrypted_sender(&ev)
                        .and_then(|s| UserId::parse(&s).ok())
                    {
                        Some(uid) => {
                            maybe_heal_dm_peer_on_message(&client, &room, &uid, &maps).await;
                            resolve_member_display_name(Some(&room), &uid, &maps).await
                        }
                        None => None,
                    };
                    if let Some(item) =
                        utd_from_raw(&room_id, ev.clone(), sender_display_name, &maps)
                    {
                        let event_id = item.event_id.clone();
                        let session_id = match &item.payload {
                            TimelinePayload::UnableToDecrypt { session_id } => session_id.clone(),
                            _ => None,
                        };
                        let _ = evt_tx
                            .send_async(BackendEvent::TimelineDiff {
                                room_id: room_id.clone(),
                                items: vec![item],
                                prepend_history: false,
                                has_more_back: None,
                            })
                            .await;

                        // Only trigger an immediate backup key lookup for the currently active room
                        // so initial Sliding Sync never fires a 429-inducing burst across every
                        // background room. Background UTDs stay queued in `maps.utd_events` and
                        // hydrate on demand when the user selects that room.
                        let fetch_plan = if let Some(ref sid) = session_id {
                            let mut guard = lock_maps(&maps);
                            let is_active_room = guard
                                .active_room_id
                                .lock()
                                .unwrap_or_else(|p| p.into_inner())
                                .as_deref()
                                == Some(room_id.as_str());
                            let coordinator = Arc::clone(&guard.backup_key_coordinator);
                            let retry_key = (room_id.clone(), sid.clone());
                            let now = Instant::now();
                            if is_active_room
                                && !coordinator.is_negatively_cached(&room_id, sid)
                                && !coordinator.is_rate_limited_now()
                                && guard.utd_retry_tracker.can_attempt(&retry_key, now)
                                && guard
                                    .utd_retry_tracker
                                    .record_attempt(retry_key.clone(), now)
                                    .is_some()
                            {
                                Some((coordinator, sid.clone(), retry_key))
                            } else {
                                None
                            }
                        } else {
                            None
                        };
                        if let Some((coordinator, sid, retry_key)) = fetch_plan {
                            let maps_bg = Arc::clone(&maps);
                            let evt_tx_bg = evt_tx.clone();
                            let abort = tokio::spawn(async move {
                                let outcome = download_backup_room_key_coordinated(
                                    &client,
                                    &coordinator,
                                    room.room_id(),
                                    &sid,
                                    false,
                                )
                                .await;
                                if outcome != BackupKeyFetchOutcome::Downloaded {
                                    return;
                                }
                                let is_encrypted =
                                    matches!(room.encryption_state(), EncryptionState::Encrypted);
                                if let Ok(tl_ev) = room.decrypt_event(&ev, None).await {
                                    if dispatch_decrypted_timeline_event(
                                        &client,
                                        &room_id,
                                        &tl_ev,
                                        is_encrypted,
                                        &maps_bg,
                                        &evt_tx_bg,
                                    )
                                    .await
                                    {
                                        let mut guard = lock_maps(&maps_bg);
                                        guard.remove_utd(&room_id, &event_id);
                                        guard.utd_retry_tracker.record_success(&retry_key);
                                    }
                                }
                            })
                            .abort_handle();
                            lock_maps(&maps).push_watcher_abort(abort);
                        }
                    }
                }
            },
        );
    }

    // 5. Live state event updates (MSC2545 image packs, soundboards, MatrixRTC call members,
    //    Space children/parents, power levels, and room/Space metadata)
    {
        let maps = Arc::clone(maps);
        let evt_tx = evt_tx.clone();
        client.add_event_handler(
            move |ev: Raw<AnySyncStateEvent>, room: Room, client: Client| {
                let maps = Arc::clone(&maps);
                let evt_tx = evt_tx.clone();
                async move {
                    if let Ok(val) = serde_json::from_str::<serde_json::Value>(ev.json().get()) {
                        let ev_type = val.get("type").and_then(|v| v.as_str()).unwrap_or("");
                        if ev_type == "m.room.image_pack" || ev_type == "im.ponies.room_emotes" {
                            let state_key = val
                                .get("state_key")
                                .and_then(|v| v.as_str())
                                .unwrap_or("")
                                .to_owned();
                            let content = val
                                .get("content")
                                .cloned()
                                .unwrap_or_else(|| serde_json::json!({}));
                            let pack = parse_image_pack_json(state_key.clone(), &content);
                            let _ = evt_tx
                                .send_async(BackendEvent::RoomImagePackUpdated {
                                    room_id: room.room_id().to_string(),
                                    state_key,
                                    pack,
                                })
                                .await;
                        } else if ev_type == ROOM_SOUNDBOARD_EVENT_TYPE {
                            let state_key = val
                                .get("state_key")
                                .and_then(|v| v.as_str())
                                .unwrap_or("")
                                .to_owned();
                            let content = val
                                .get("content")
                                .cloned()
                                .unwrap_or_else(|| serde_json::json!({}));
                            let pack = parse_soundboard_pack_json(state_key.clone(), &content);
                            let _ = evt_tx
                                .send_async(BackendEvent::RoomSoundboardUpdated {
                                    room_id: room.room_id().to_string(),
                                    state_key,
                                    pack,
                                })
                                .await;
                        } else if is_call_member_state_event_type(ev_type) {
                            let room_id_str = room.room_id().to_string();
                            if let Some(event_id) = val.get("event_id").and_then(|v| v.as_str()) {
                                let state_key =
                                    val.get("state_key").and_then(|v| v.as_str()).unwrap_or("");
                                let content_is_empty =
                                    val.get("content").is_none_or(is_empty_call_member_content);
                                let mut guard = lock_maps(&maps);
                                if content_is_empty {
                                    guard
                                        .known_call_member_events
                                        .remove(&(room_id_str.clone(), event_id.to_owned()));
                                } else {
                                    if guard.known_call_member_events.len()
                                        >= MAX_KNOWN_CALL_MEMBER_EVENTS
                                    {
                                        guard.known_call_member_events.clear();
                                    }
                                    guard.known_call_member_events.insert(
                                        (room_id_str.clone(), event_id.to_owned()),
                                        state_key.to_owned(),
                                    );
                                }
                            }
                            if let Some(me) = client.user_id() {
                                if let Some((moderator_id, reason)) =
                                    detect_external_call_member_removal(&val, me.as_str())
                                {
                                    let _ = evt_tx
                                        .send_async(BackendEvent::LocalCallForceDisconnected {
                                            room_id: room_id_str.clone(),
                                            moderator_id,
                                            reason,
                                        })
                                        .await;
                                }
                            }
                            let members = collect_active_call_members(&room, &maps).await;
                            let _ = evt_tx
                                .send_async(BackendEvent::RoomCallMembersUpdated {
                                    room_id: room_id_str,
                                    members,
                                })
                                .await;
                        } else if ev_type == "m.space.child" || ev_type == "m.space.parent" {
                            let room_id_str = room.room_id().to_string();
                            {
                                let mut guard = lock_maps(&maps);
                                if ev_type == "m.space.child" {
                                    guard.invalidate_space_hierarchy(&room_id_str);
                                } else {
                                    guard.invalidate_all_space_hierarchies();
                                }
                            }
                            notify_topology_refresh(&maps);
                            if room.is_space() && room.state() == RoomState::Joined {
                                let space_guard = lock_maps(&maps)
                                    .in_flight_space_settings_sync
                                    .try_acquire(room.room_id().to_owned());
                                if let Some(_space_guard) = space_guard {
                                    let maps_bg = Arc::clone(&maps);
                                    let evt_bg = evt_tx.clone();
                                    let client_bg = client.clone();
                                    let room_bg = room.clone();
                                    tokio::spawn(async move {
                                        let _guard = _space_guard;
                                        let snap = build_space_settings_snapshot(
                                            &client_bg, &maps_bg, &room_bg,
                                        )
                                        .await;
                                        let _ = evt_bg
                                            .send_async(BackendEvent::SpaceSettingsLoaded(snap))
                                            .await;
                                    });
                                }
                            }
                        } else if ev_type == "m.room.power_levels" {
                            if room.state() == RoomState::Joined {
                                let owned_room_id = room.room_id().to_owned();
                                let (members_guard, space_guard) = {
                                    let guard = lock_maps(&maps);
                                    let mg = guard
                                        .in_flight_room_members_no_sync
                                        .try_acquire(owned_room_id.clone());
                                    let sg = if room.is_space() {
                                        guard
                                            .in_flight_space_settings_sync
                                            .try_acquire(owned_room_id)
                                    } else {
                                        None
                                    };
                                    (mg, sg)
                                };
                                let maps_bg = Arc::clone(&maps);
                                let evt_bg = evt_tx.clone();
                                let client_bg = client.clone();
                                let room_bg = room.clone();
                                tokio::spawn(async move {
                                    let room_id = room_bg.room_id().to_string();
                                    if !room_bg.is_space() {
                                        if let Some(me) = client_bg.user_id() {
                                            let pl = fetch_authoritative_power_levels(
                                                &client_bg, &room_bg,
                                            )
                                            .await;
                                            let tuple =
                                                extract_room_call_power_levels_tuple(&pl, me);
                                            record_emitted_room_power_levels(
                                                &maps_bg, &room_id, tuple,
                                            );
                                            let _ = evt_bg
                                                .send_async(
                                                    BackendEvent::LocalRoomPowerLevelsUpdated {
                                                        room_id: room_id.clone(),
                                                        local_power_level: tuple.0,
                                                        events_default: tuple.1,
                                                        call_member_level: tuple.2,
                                                    },
                                                )
                                                .await;
                                        }
                                    }
                                    if let Some(_members_guard) = members_guard {
                                        if let Ok(members_snap) =
                                            build_room_members_snapshot_no_sync(
                                                &client_bg, &room_bg,
                                            )
                                            .await
                                        {
                                            let _ = evt_bg
                                                .send_async(BackendEvent::RoomMembersUpdated {
                                                    room_id: room_id.clone(),
                                                    snapshot: members_snap,
                                                })
                                                .await;
                                        }
                                    }
                                    if room_bg.is_space() {
                                        if let Some(_space_guard) = space_guard {
                                            let snap = build_space_settings_snapshot(
                                                &client_bg, &maps_bg, &room_bg,
                                            )
                                            .await;
                                            let _ = evt_bg
                                                .send_async(BackendEvent::SpaceSettingsLoaded(snap))
                                                .await;
                                        }
                                    } else {
                                        let snap =
                                            build_room_settings_snapshot(&client_bg, &room_bg)
                                                .await;
                                        let _ = evt_bg
                                            .send_async(BackendEvent::RoomSettingsUpdated {
                                                room_id,
                                                snapshot: snap,
                                            })
                                            .await;
                                    }
                                });
                            }
                        } else if matches!(
                            ev_type,
                            "m.room.name"
                                | "m.room.topic"
                                | "m.room.avatar"
                                | "m.room.join_rules"
                                | "m.room.history_visibility"
                                | "m.room.guest_access"
                                | "m.room.server_acl"
                                | "m.room.canonical_alias"
                                | "m.room.encryption"
                        ) {
                            notify_topology_refresh(&maps);
                            if room.state() == RoomState::Joined {
                                if room.is_space() {
                                    let space_guard = lock_maps(&maps)
                                        .in_flight_space_settings_sync
                                        .try_acquire(room.room_id().to_owned());
                                    if let Some(_space_guard) = space_guard {
                                        let maps_bg = Arc::clone(&maps);
                                        let evt_bg = evt_tx.clone();
                                        let client_bg = client.clone();
                                        let room_bg = room.clone();
                                        tokio::spawn(async move {
                                            let _guard = _space_guard;
                                            let snap = build_space_settings_snapshot(
                                                &client_bg, &maps_bg, &room_bg,
                                            )
                                            .await;
                                            let _ = evt_bg
                                                .send_async(BackendEvent::SpaceSettingsLoaded(snap))
                                                .await;
                                        });
                                    }
                                } else {
                                    let evt_bg = evt_tx.clone();
                                    let client_bg = client.clone();
                                    let room_bg = room.clone();
                                    tokio::spawn(async move {
                                        let room_id = room_bg.room_id().to_string();
                                        let snap =
                                            build_room_settings_snapshot(&client_bg, &room_bg)
                                                .await;
                                        let _ = evt_bg
                                            .send_async(BackendEvent::RoomSettingsUpdated {
                                                room_id,
                                                snapshot: snap,
                                            })
                                            .await;
                                    });
                                }
                            }
                        }
                    }
                }
            },
        );
    }

    // 5b. Live MSC4075 (`org.matrix.msc4075.rtc.notification` / `m.rtc.notification`),
    // MSC4310 (`org.matrix.msc4310.rtc.decline` / `m.rtc.decline`), and legacy `m.call.notify`
    {
        let maps = Arc::clone(maps);
        let evt_tx = evt_tx.clone();
        client.add_event_handler(move |ev: Raw<AnySyncMessageLikeEvent>, room: Room| {
            let maps = Arc::clone(&maps);
            let evt_tx = evt_tx.clone();
            async move {
                if let Ok(val) = serde_json::from_str::<serde_json::Value>(ev.json().get()) {
                    if let Some(parsed) = parse_incoming_call_notification_json(&val) {
                        emit_parsed_incoming_call_notification(Some(&room), parsed, &maps, &evt_tx)
                            .await;
                    } else if let Some(decline) = parse_call_decline_json(&val) {
                        emit_parsed_call_decline(Some(&room), decline, &maps, &evt_tx).await;
                    }
                }
            }
        });
    }

    // 6. Live user global account data (`m.image_pack`, `im.ponies.user_emotes`, `m.image_pack.rooms`, `dev.ratrix.presence`)
    {
        let evt_tx = evt_tx.clone();
        client.add_event_handler(move |ev: Raw<AnyGlobalAccountDataEvent>| {
            let evt_tx = evt_tx.clone();
            async move {
                if let Ok(val) = serde_json::from_str::<serde_json::Value>(ev.json().get()) {
                    emit_account_pack_from_json(&val, &evt_tx).await;
                }
            }
        });
    }

    // 6b. Peer presence (`m.presence`) when delivered by the homeserver (never synthesizes offline)
    {
        let evt_tx = evt_tx.clone();
        client.add_event_handler(move |ev: PresenceEvent| {
            let evt_tx = evt_tx.clone();
            async move {
                let uid = ev.sender.to_string();
                let status = map_matrix_peer_presence(
                    ev.content.presence.as_str(),
                    ev.content.status_msg.as_deref(),
                );
                let _ = evt_tx.try_send(BackendEvent::PeerPresenceUpdated {
                    updates: vec![(uid, status)],
                });
            }
        });
    }

    // 7. Incoming To-Device & In-Room interactive verification requests and direct SAS starts
    {
        let maps = Arc::clone(maps);
        let evt_tx = evt_tx.clone();
        client.add_event_handler(
            move |ev: ToDeviceKeyVerificationRequestEvent, client: Client| {
                let maps = Arc::clone(&maps);
                let evt_tx = evt_tx.clone();
                async move {
                    if let Some(req) = client
                        .encryption()
                        .get_verification_request(&ev.sender, &ev.content.transaction_id)
                        .await
                    {
                        track_verification_request(
                            client,
                            req,
                            Some(ev.content.from_device.to_string()),
                            maps,
                            evt_tx,
                        )
                        .await;
                    }
                }
            },
        );
    }
    {
        let maps = Arc::clone(maps);
        let evt_tx = evt_tx.clone();
        client.add_event_handler(
            move |ev: ToDeviceKeyVerificationStartEvent, client: Client| {
                let maps = Arc::clone(&maps);
                let evt_tx = evt_tx.clone();
                async move {
                    let flow_id = ev.content.transaction_id.as_str().to_owned();
                    if let Some(Verification::SasV1(sas)) = client
                        .encryption()
                        .get_verification(&ev.sender, &flow_id)
                        .await
                    {
                        let auto_accept = !sas.we_started() && sas.started_from_request();
                        spawn_sas_watcher(client, sas, flow_id, maps, evt_tx, auto_accept).await;
                    }
                }
            },
        );
    }
    {
        let maps = Arc::clone(maps);
        let evt_tx = evt_tx.clone();
        client.add_event_handler(
            move |ev: OriginalSyncKeyVerificationStartEvent, client: Client| {
                let maps = Arc::clone(&maps);
                let evt_tx = evt_tx.clone();
                async move {
                    if client.user_id().is_some_and(|me| me == ev.sender) {
                        return;
                    }
                    let flow_id = ev.content.relates_to.event_id.as_str().to_owned();
                    if let Some(Verification::SasV1(sas)) = client
                        .encryption()
                        .get_verification(&ev.sender, &flow_id)
                        .await
                    {
                        let auto_accept = !sas.we_started() && sas.started_from_request();
                        spawn_sas_watcher(client, sas, flow_id, maps, evt_tx, auto_accept).await;
                    }
                }
            },
        );
    }

    // 8. Live ephemeral typing notices (`m.typing`)
    {
        let maps = Arc::clone(maps);
        let evt_tx = evt_tx.clone();
        client.add_event_handler(
            move |ev: SyncEphemeralRoomEvent<TypingEventContent>, room: Room, client: Client| {
                let maps = Arc::clone(&maps);
                let evt_tx = evt_tx.clone();
                async move {
                    let own_user_id = client.user_id();
                    let mut member_name_cache: HashMap<OwnedUserId, Option<String>> =
                        HashMap::new();
                    let mut users = Vec::new();
                    for uid in &ev.content.user_ids {
                        if own_user_id.is_some_and(|me| me == uid) {
                            continue;
                        }
                        let resolved = resolve_member_display_name_cached(
                            Some(&room),
                            uid,
                            &mut member_name_cache,
                            &maps,
                        )
                        .await;
                        let uid_str = uid.to_string();
                        let display_name = format_display_label(resolved.as_deref(), &uid_str);
                        users.push(TypingUser {
                            user_id: uid_str,
                            display_name,
                        });
                    }
                    users.sort_by(|a, b| {
                        a.display_name
                            .to_ascii_lowercase()
                            .cmp(&b.display_name.to_ascii_lowercase())
                            .then_with(|| a.user_id.cmp(&b.user_id))
                    });
                    let _ = evt_tx
                        .send_async(BackendEvent::TypingUsersUpdated {
                            room_id: room.room_id().to_string(),
                            users,
                        })
                        .await;
                }
            },
        );
    }

    // 9. Live ephemeral read receipts (`m.receipt`)
    {
        let maps = Arc::clone(maps);
        let evt_tx = evt_tx.clone();
        client.add_event_handler(
            move |ev: SyncEphemeralRoomEvent<ReceiptEventContent>, room: Room, client: Client| {
                let maps = Arc::clone(&maps);
                let evt_tx = evt_tx.clone();
                async move {
                    let own_user_id = client.user_id();
                    let mut member_name_cache: HashMap<OwnedUserId, Option<String>> =
                        HashMap::new();
                    let mut last_read_event_id: Option<String> = None;
                    let mut receipts_by_event: BTreeMap<String, Vec<TypingUser>> = BTreeMap::new();

                    for (event_id, receipts) in &ev.content.0 {
                        let eid_str = event_id.to_string();
                        if let Some(me) = own_user_id {
                            if receipts
                                .get(&ReceiptType::Read)
                                .is_some_and(|users| users.contains_key(me))
                                || receipts
                                    .get(&ReceiptType::ReadPrivate)
                                    .is_some_and(|users| users.contains_key(me))
                            {
                                last_read_event_id = Some(eid_str.clone());
                            }
                        }

                        if let Some(read_users) = receipts.get(&ReceiptType::Read) {
                            let mut remote_users = Vec::new();
                            for uid in read_users.keys() {
                                if own_user_id.is_some_and(|me| me == uid) {
                                    continue;
                                }
                                let resolved = resolve_member_display_name_cached(
                                    Some(&room),
                                    uid,
                                    &mut member_name_cache,
                                    &maps,
                                )
                                .await;
                                let uid_str = uid.to_string();
                                let display_name =
                                    format_display_label(resolved.as_deref(), &uid_str);
                                remote_users.push(TypingUser {
                                    user_id: uid_str,
                                    display_name,
                                });
                            }
                            if !remote_users.is_empty() {
                                remote_users.sort_by(|a, b| {
                                    a.display_name
                                        .to_ascii_lowercase()
                                        .cmp(&b.display_name.to_ascii_lowercase())
                                        .then_with(|| a.user_id.cmp(&b.user_id))
                                });
                                receipts_by_event.insert(eid_str, remote_users);
                                while receipts_by_event.len() > MAX_RECEIPT_EVENTS_PER_ROOM {
                                    receipts_by_event.pop_first();
                                }
                            }
                        }
                    }

                    if last_read_event_id.is_some() || !receipts_by_event.is_empty() {
                        let _ = evt_tx
                            .send_async(BackendEvent::RoomReadStateUpdated {
                                room_id: room.room_id().to_string(),
                                last_read_event_id,
                                receipts_by_event: (!receipts_by_event.is_empty())
                                    .then_some(receipts_by_event),
                            })
                            .await;
                    }
                }
            },
        );
    }

    // 10. Live pinned-events state updates (`m.room.pinned_events`)
    {
        let maps = Arc::clone(maps);
        let evt_tx = evt_tx.clone();
        client.add_event_handler(
            move |ev: OriginalSyncRoomPinnedEventsEvent, room: Room, client: Client| {
                let maps = Arc::clone(&maps);
                let evt_tx = evt_tx.clone();
                async move {
                    let prev_ids: Vec<String> = ev
                        .unsigned
                        .prev_content
                        .as_ref()
                        .and_then(|c| c.pinned.as_ref())
                        .map(|p| p.iter().map(ToString::to_string).collect())
                        .unwrap_or_default();
                    let next_ids: Vec<String> =
                        ev.content.pinned.iter().map(ToString::to_string).collect();
                    let diff = diff_pinned_events(&prev_ids, &next_ids);
                    let state_event_id = ev.event_id.to_string();
                    let sender = ev.sender.clone();
                    let timestamp_ms = u64::from(ev.origin_server_ts.0);

                    tokio::spawn(async move {
                        let room_id = room.room_id().to_string();
                        if !diff.added.is_empty() {
                            let mut display_cache = HashMap::new();
                            let sender_display_name = resolve_member_display_name_cached(
                                Some(&room),
                                &sender,
                                &mut display_cache,
                                &maps,
                            )
                            .await;
                            let notice_items = build_pin_notice_timeline_items(
                                &room_id,
                                &state_event_id,
                                sender.as_str(),
                                sender_display_name,
                                timestamp_ms,
                                &diff.added,
                            );
                            let _ = evt_tx
                                .send_async(BackendEvent::TimelineDiff {
                                    room_id: room_id.clone(),
                                    items: notice_items,
                                    prepend_history: false,
                                    has_more_back: None,
                                })
                                .await;
                        }
                        if let Ok(snapshot) =
                            fetch_pinned_snapshot_for_room(&client, &room, &maps).await
                        {
                            let _ = evt_tx
                                .send_async(BackendEvent::RoomPinnedMessagesUpdated {
                                    room_id,
                                    snapshot,
                                })
                                .await;
                        }
                    });
                }
            },
        );
    }

    // 11. Live `m.direct` account data updates -> throttled topology refresh.
    {
        let maps = Arc::clone(maps);
        client.add_event_handler(move |_ev: DirectEvent| {
            let maps = Arc::clone(&maps);
            async move {
                notify_topology_refresh(&maps);
            }
        });
    }

    // 12. Live `m.room.member` transitions: reconcile DM peer status AND refresh cached member lists
    //     for Spaces & joined rooms when join/invite/leave/ban membership changes arrive.
    {
        let maps = Arc::clone(maps);
        let evt_tx = evt_tx.clone();
        client.add_event_handler(
            move |ev: OriginalSyncRoomMemberEvent, room: Room, client: Client| {
                let maps = Arc::clone(&maps);
                let evt_tx = evt_tx.clone();
                async move {
                    let room_id_str = room.room_id().to_string();
                    let is_own_member = client
                        .user_id()
                        .is_some_and(|me| me.as_str() == ev.state_key.as_str());
                    let prev_membership = ev.unsigned.prev_content.as_ref().map(|c| &c.membership);
                    let membership_changed = prev_membership != Some(&ev.content.membership);
                    let touches_knock = ev.content.membership == MembershipState::Knock
                        || prev_membership == Some(&MembershipState::Knock);
                    let touches_ban = ev.content.membership == MembershipState::Ban
                        || prev_membership == Some(&MembershipState::Ban);

                    if is_own_member
                        && !room.is_space()
                        && matches!(
                            ev.content.membership,
                            MembershipState::Leave | MembershipState::Ban
                        )
                    {
                        let banned = ev.content.membership == MembershipState::Ban;
                        let reason = ev
                            .content
                            .reason
                            .as_deref()
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(ToOwned::to_owned);
                        let _ = evt_tx
                            .send_async(BackendEvent::LocalRoomMembershipRevoked {
                                room_id: room_id_str.clone(),
                                banned,
                                reason,
                            })
                            .await;
                    }

                    if room.is_space() {
                        if is_own_member && (membership_changed || touches_knock) {
                            notify_topology_refresh(&maps);
                        }
                        if room.state() == RoomState::Joined
                            && (membership_changed || touches_knock || touches_ban)
                        {
                            let members_guard = lock_maps(&maps)
                                .in_flight_room_members_no_sync
                                .try_acquire(room.room_id().to_owned());
                            if let Some(_members_guard) = members_guard {
                                let client_bg = client.clone();
                                let room_bg = room.clone();
                                let evt_bg = evt_tx.clone();
                                tokio::spawn(async move {
                                    let _guard = _members_guard;
                                    if let Ok(snapshot) =
                                        build_room_members_snapshot_no_sync(&client_bg, &room_bg)
                                            .await
                                    {
                                        let _ = evt_bg
                                            .send_async(BackendEvent::RoomMembersUpdated {
                                                room_id: room_id_str,
                                                snapshot,
                                            })
                                            .await;
                                    }
                                });
                            }
                        }
                        return;
                    }

                    let is_direct = room.is_direct().await.unwrap_or(false);
                    let target_uid: &UserId = &ev.state_key;
                    let target_direct_id = <&DirectUserIdentifier>::from(target_uid);
                    let matches_direct_target =
                        is_direct && room.direct_targets().contains(target_direct_id);
                    let should_refresh = {
                        let mut guard = lock_maps(&maps);
                        apply_dm_member_transition(
                            &mut guard,
                            &room_id_str,
                            ev.state_key.as_str(),
                            is_own_member,
                            is_direct,
                            matches_direct_target,
                            prev_membership,
                            &ev.content.membership,
                            Instant::now(),
                        )
                    };
                    if should_refresh || (is_own_member && touches_knock) {
                        notify_topology_refresh(&maps);
                    }
                    if room.state() == RoomState::Joined
                        && (membership_changed || touches_knock || touches_ban)
                    {
                        let members_guard = lock_maps(&maps)
                            .in_flight_room_members_no_sync
                            .try_acquire(room.room_id().to_owned());
                        if let Some(_members_guard) = members_guard {
                            let client_bg = client.clone();
                            let room_bg = room.clone();
                            let evt_bg = evt_tx.clone();
                            tokio::spawn(async move {
                                let _guard = _members_guard;
                                if let Ok(snapshot) =
                                    build_room_members_snapshot_no_sync(&client_bg, &room_bg).await
                                {
                                    let _ = evt_bg
                                        .send_async(BackendEvent::RoomMembersUpdated {
                                            room_id: room_id_str,
                                            snapshot,
                                        })
                                        .await;
                                }
                            });
                        }
                    }
                }
            },
        );
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SyncTransportMode {
    /// Homeserver advertises MSC4186 (`org.matrix.simplified_msc3575`).
    /// Strictly stay on native Sliding Sync for the lifetime of this session/store.
    NativeSlidingSync,
    /// Homeserver does not advertise native Sliding Sync; use `/sync` v2 exclusively.
    LegacySyncV2,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SlidingSyncErrorAction {
    /// Server rejected `pos` with `M_UNKNOWN_POS`; expire the Sliding Sync session and reconnect.
    ExpireAndReconnect,
    /// Transient transport/server error; back off and restart the Sliding Sync stream.
    BackoffAndReconnect,
}

/// Returns `true` when `/_matrix/client/versions` advertises
/// `unstable_features["org.matrix.msc4140"] == true`.
pub(crate) fn supports_msc4140_from_versions(supported: &SupportedVersions) -> bool {
    supported
        .features
        .iter()
        .any(|f| f.as_str() == "org.matrix.msc4140")
}

/// Returns `true` when `/_matrix/client/versions` advertises
/// `unstable_features["org.matrix.msc3026.busy_presence"] == true`.
pub(crate) fn supports_msc3026_busy_from_versions(supported: &SupportedVersions) -> bool {
    supported
        .features
        .iter()
        .any(|f| f.as_str() == MSC3026_BUSY_PRESENCE_FEATURE)
}

fn handle_presence_put_error(err: &matrix_sdk::Error, presence_api_disabled: &AtomicBool) {
    let status_code = err
        .as_client_api_error()
        .map(|api_err| api_err.status_code.as_u16());
    let errcode = err.client_api_error_kind().map(|k| match k {
        ErrorKind::Unrecognized => "M_UNRECOGNIZED",
        ErrorKind::Forbidden => "M_FORBIDDEN",
        ErrorKind::NotFound => "M_NOT_FOUND",
        _ => "",
    });
    let err_str = err.to_string();
    if is_presence_api_disabled_error(status_code, errcode.filter(|s| !s.is_empty()), &err_str) {
        if !presence_api_disabled.swap(true, Ordering::Relaxed) {
            tracing::debug!(
                ?status_code,
                ?err,
                "Homeserver Matrix presence API is disabled; suppressing further presence PUTs for this session"
            );
        }
    } else {
        tracing::debug!(?err, "Best-effort Matrix presence PUT failed");
    }
}

async fn apply_matrix_presence_best_effort(
    client: &Client,
    status: SelectableUserStatus,
    msc3026_busy_supported: bool,
    presence_api_disabled: &AtomicBool,
) {
    let target = resolve_matrix_presence_target(status, msc3026_busy_supported);
    let sync_presence = PresenceState::from(target.sync_presence.as_str());
    // Always keep SDK sync default presence aligned so periodic `/sync` never flips Invisible
    // or DoNotDisturb back to `online`.
    let _ = client.set_presence(sync_presence, None, false).await;

    if presence_api_disabled.load(Ordering::Relaxed) {
        return;
    }

    let put_presence = PresenceState::from(target.presence.as_str());
    if let Err(err) = client
        .set_presence(put_presence, target.status_msg, true)
        .await
    {
        handle_presence_put_error(&err, presence_api_disabled);
    }
}

fn select_sync_transport_mode(supported: &SupportedVersions) -> SyncTransportMode {
    match SlidingSyncVersionBuilder::Discover.build(Some(supported)) {
        Ok(SlidingSyncVersion::Stable | SlidingSyncVersion::Unstable) => {
            SyncTransportMode::NativeSlidingSync
        }
        Ok(SlidingSyncVersion::None) | Err(_) => SyncTransportMode::LegacySyncV2,
    }
}

fn classify_sliding_sync_error_kind(kind: Option<&ErrorKind>) -> SlidingSyncErrorAction {
    if matches!(kind, Some(ErrorKind::UnknownPos)) {
        SlidingSyncErrorAction::ExpireAndReconnect
    } else {
        SlidingSyncErrorAction::BackoffAndReconnect
    }
}

fn build_native_sliding_sync_extensions() -> (
    sliding_sync_v5::request::E2EE,
    sliding_sync_v5::request::ToDevice,
    sliding_sync_v5::request::AccountData,
) {
    let mut e2ee = sliding_sync_v5::request::E2EE::default();
    e2ee.enabled = true;

    let mut to_device = sliding_sync_v5::request::ToDevice::default();
    to_device.enabled = true;

    let mut account_data = sliding_sync_v5::request::AccountData::default();
    account_data.enabled = Some(true);

    (e2ee, to_device, account_data)
}

/// Computes capped exponential backoff for consecutive `M_UNKNOWN_POS` Sliding Sync expirations
/// so duplicate or expired sessions never tight-loop against the homeserver.
///
/// Schedule: 1 -> 500ms, 2 -> 1s, 3 -> 2s, 4 -> 4s, 5 -> 8s, 6 -> 16s, 7+ -> 30s.
fn compute_unknown_pos_backoff(consecutive_attempts: u32) -> Duration {
    const BASE_MS: u64 = 500;
    const MAX_MS: u64 = 30_000;
    let exp = consecutive_attempts.saturating_sub(1).min(6);
    let delay_ms = BASE_MS.saturating_mul(1u64 << exp).min(MAX_MS);
    Duration::from_millis(delay_ms)
}

/// Computes capped exponential backoff for transient sync transport errors.
///
/// Schedule: 1 -> 2s, 2 -> 4s, 3 -> 8s, 4 -> 16s, 5+ -> 30s.
fn compute_transient_sync_backoff(consecutive_attempts: u32) -> Duration {
    const BASE_SECS: u64 = 2;
    const MAX_SECS: u64 = 30;
    let exp = consecutive_attempts.saturating_sub(1).min(4);
    let delay_secs = BASE_SECS.saturating_mul(1u64 << exp).min(MAX_SECS);
    Duration::from_secs(delay_secs)
}

async fn sleep_or_shutdown(duration: Duration, shutdown_rx: &mut watch::Receiver<bool>) -> bool {
    if *shutdown_rx.borrow() {
        return true;
    }
    tokio::select! {
        biased;
        res = shutdown_rx.changed() => res.is_err() || *shutdown_rx.borrow(),
        _ = tokio::time::sleep(duration) => false,
    }
}

async fn save_persistence_guard_blocking(
    persistence_guard: Arc<StdMutex<SessionPersistenceGuard>>,
    envelope: SessionEnvelopeV2,
) -> Result<(), BackendError> {
    tokio::task::spawn_blocking(move || {
        let mut g = persistence_guard.lock().unwrap_or_else(|p| p.into_inner());
        g.save(&envelope)
    })
    .await
    .map_err(|e| BackendError::Store(format!("session save task panicked: {e}")))?
    .map_err(BackendError::Store)
}

async fn wait_for_e2ee_init(e2ee_init_rx: &mut watch::Receiver<bool>) -> bool {
    loop {
        if *e2ee_init_rx.borrow() {
            return true;
        }
        if e2ee_init_rx.changed().await.is_err() {
            return *e2ee_init_rx.borrow();
        }
    }
}

async fn wait_for_e2ee_init_or_shutdown(
    e2ee_init_rx: &mut watch::Receiver<bool>,
    shutdown_rx: &mut watch::Receiver<bool>,
) -> bool {
    loop {
        if *shutdown_rx.borrow() {
            return false;
        }
        if *e2ee_init_rx.borrow() {
            return true;
        }
        tokio::select! {
            biased;
            res = shutdown_rx.changed() => {
                if res.is_err() || *shutdown_rx.borrow() {
                    return false;
                }
            }
            res = e2ee_init_rx.changed() => {
                match res {
                    Ok(()) => {
                        if *e2ee_init_rx.borrow() {
                            return true;
                        }
                    }
                    Err(_) => {
                        // Closed sender on logout/shutdown: return true only if already signaled ready
                        // and not shutting down, avoiding any tight spin.
                        return *e2ee_init_rx.borrow() && !*shutdown_rx.borrow();
                    }
                }
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn spawn_background_sync(
    client: Client,
    maps: Arc<StdMutex<SdkRuntimeMaps>>,
    evt_tx: flume::Sender<BackendEvent>,
    mut e2ee_init_rx: watch::Receiver<bool>,
    mut shutdown_rx: watch::Receiver<bool>,
    msc4140_supported: Arc<StdMutex<Option<bool>>>,
    msc3026_busy_supported: Arc<StdMutex<Option<bool>>>,
    presence_api_disabled: Arc<AtomicBool>,
    current_status: Arc<StdMutex<SelectableUserStatus>>,
    active_local_call_room: Arc<StdMutex<Option<String>>>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        if *shutdown_rx.borrow() {
            return;
        }
        if evt_tx
            .send_async(BackendEvent::SyncLifecycleChanged(
                SyncLifecycle::Connecting,
            ))
            .await
            .is_err()
        {
            return;
        }

        if !wait_for_e2ee_init_or_shutdown(&mut e2ee_init_rx, &mut shutdown_rx).await {
            return;
        }

        emit_encryption_status(&client, &evt_tx).await;

        let Some((mode, supported_versions)) = discover_sync_transport_mode(
            &client,
            &evt_tx,
            &mut shutdown_rx,
            &msc4140_supported,
            &msc3026_busy_supported,
        )
        .await
        else {
            return;
        };

        // Apply best-effort presence asynchronously once `/_matrix/client/versions` has cached
        // MSC3026 support so `/presence` PUT latency never delays initial Sliding Sync startup.
        {
            let status_now = *current_status.lock().unwrap_or_else(|p| p.into_inner());
            let busy_supported = msc3026_busy_supported
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .unwrap_or(false);
            let client_presence = client.clone();
            let presence_disabled = Arc::clone(&presence_api_disabled);
            let abort = tokio::spawn(async move {
                apply_matrix_presence_best_effort(
                    &client_presence,
                    status_now,
                    busy_supported,
                    &presence_disabled,
                )
                .await;
            })
            .abort_handle();
            lock_maps(&maps).watcher_aborts.push(abort);
        }

        // Never mix MSC4186 Sliding Sync and `/sync` v2 on the same session/store:
        // `/sync` v2 persists `s...` next_batch tokens into the crypto store that break
        // Synapse's integer `extensions.to_device.since` parameter in MSC4186.
        match mode {
            SyncTransportMode::NativeSlidingSync => {
                tracing::info!("Homeserver advertises MSC4186; starting native Sliding Sync");
                run_native_sliding_sync_loop(
                    &client,
                    &maps,
                    &evt_tx,
                    &mut shutdown_rx,
                    &active_local_call_room,
                    &supported_versions,
                )
                .await;
            }
            SyncTransportMode::LegacySyncV2 => {
                tracing::info!(
                    "Homeserver does not advertise MSC4186; falling back to /sync v2 exclusively"
                );
                run_legacy_sync_v2_loop(
                    &client,
                    &maps,
                    &evt_tx,
                    &mut shutdown_rx,
                    &active_local_call_room,
                )
                .await;
            }
        }
    })
}

async fn discover_sync_transport_mode(
    client: &Client,
    evt_tx: &flume::Sender<BackendEvent>,
    shutdown_rx: &mut watch::Receiver<bool>,
    msc4140_supported: &Arc<StdMutex<Option<bool>>>,
    msc3026_busy_supported: &Arc<StdMutex<Option<bool>>>,
) -> Option<(SyncTransportMode, SupportedVersions)> {
    let mut consecutive_errors: u32 = 0;
    loop {
        if *shutdown_rx.borrow() || evt_tx.is_disconnected() {
            return None;
        }
        let versions_res = tokio::select! {
            biased;
            res = shutdown_rx.changed() => {
                if res.is_err() || *shutdown_rx.borrow() {
                    return None;
                }
                continue;
            }
            res = client.supported_versions() => res,
        };
        match versions_res {
            Ok(supported) => {
                let msc4140 = supports_msc4140_from_versions(&supported);
                let msc3026_busy = supports_msc3026_busy_from_versions(&supported);
                *msc4140_supported.lock().unwrap_or_else(|p| p.into_inner()) = Some(msc4140);
                *msc3026_busy_supported
                    .lock()
                    .unwrap_or_else(|p| p.into_inner()) = Some(msc3026_busy);
                tracing::debug!(
                    msc4140_supported = msc4140,
                    msc3026_busy_supported = msc3026_busy,
                    "Discovered homeserver capabilities from /_matrix/client/versions"
                );
                let mode = select_sync_transport_mode(&supported);
                return Some((mode, supported));
            }
            Err(err) => {
                consecutive_errors = consecutive_errors.saturating_add(1);
                let backoff = compute_transient_sync_backoff(consecutive_errors);
                tracing::warn!(
                    ?err,
                    attempt = consecutive_errors,
                    backoff_ms = backoff.as_millis() as u64,
                    "Failed to query /_matrix/client/versions before starting sync; retrying"
                );
                if evt_tx
                    .send_async(BackendEvent::SyncLifecycleChanged(
                        SyncLifecycle::Reconnecting,
                    ))
                    .await
                    .is_err()
                {
                    return None;
                }
                if sleep_or_shutdown(backoff, shutdown_rx).await {
                    return None;
                }
            }
        }
    }
}

async fn run_native_sliding_sync_loop(
    client: &Client,
    maps: &Arc<StdMutex<SdkRuntimeMaps>>,
    evt_tx: &flume::Sender<BackendEvent>,
    shutdown_rx: &mut watch::Receiver<bool>,
    active_local_call_room: &Arc<StdMutex<Option<String>>>,
    supported_versions: &SupportedVersions,
) {
    let mut build_errors: u32 = 0;
    let sliding_sync = loop {
        if *shutdown_rx.borrow() || evt_tx.is_disconnected() {
            return;
        }
        let build_res = tokio::select! {
            biased;
            res = shutdown_rx.changed() => {
                if res.is_err() || *shutdown_rx.borrow() {
                    return;
                }
                continue;
            }
            res = build_native_sliding_sync(client, supported_versions) => res,
        };
        match build_res {
            Ok(ss) => break ss,
            Err(err) => {
                build_errors = build_errors.saturating_add(1);
                let backoff = compute_transient_sync_backoff(build_errors);
                tracing::warn!(
                    ?err,
                    attempt = build_errors,
                    backoff_ms = backoff.as_millis() as u64,
                    "Failed to build MSC4186 Sliding Sync; retrying"
                );
                if evt_tx
                    .send_async(BackendEvent::SyncLifecycleChanged(
                        SyncLifecycle::Reconnecting,
                    ))
                    .await
                    .is_err()
                {
                    return;
                }
                if sleep_or_shutdown(backoff, shutdown_rx).await {
                    return;
                }
            }
        }
    };

    let mut consecutive_unknown_pos: u32 = 0;
    let mut consecutive_transient_errors: u32 = 0;
    let mut first_sync_logged = false;
    let mut topology_throttle = TopologyBurstThrottle::new(TOPOLOGY_BURST_MIN_INTERVAL);
    let topology_notify = Arc::clone(&lock_maps(maps).topology_notify);
    let mut lifecycle_gate = SyncLifecycleGate::default();
    let mut initial_snapshots_emitted = false;
    let mut self_zombie_sweep_pending = true;

    loop {
        if *shutdown_rx.borrow() || evt_tx.is_disconnected() {
            return;
        }

        // `SlidingSync::sync()` terminates its stream on the first `Err`, so each
        // retry creates a fresh stream after the previous stream is dropped.
        let stream_err = {
            let stream = sliding_sync.sync();
            let mut stream = pin!(stream);
            let mut err_out = None;

            loop {
                if *shutdown_rx.borrow() || evt_tx.is_disconnected() {
                    return;
                }
                let pending_delay = topology_throttle.remaining_cooldown(Instant::now());
                let maybe_step = tokio::select! {
                    biased;
                    res = shutdown_rx.changed() => {
                        if res.is_err() || *shutdown_rx.borrow() {
                            return;
                        }
                        continue;
                    }
                    _ = async {
                        if let Some(delay) = pending_delay {
                            tokio::time::sleep(delay).await;
                        }
                    }, if pending_delay.is_some() => {
                        emit_topology_snapshot(client, maps, evt_tx).await;
                        topology_throttle.mark_emitted(Instant::now());
                        continue;
                    }
                    _ = topology_notify.notified() => {
                        if topology_throttle.should_emit(Instant::now()) {
                            emit_topology_snapshot(client, maps, evt_tx).await;
                        }
                        continue;
                    }
                    step = stream.next() => step,
                };
                let Some(step) = maybe_step else {
                    break;
                };
                if *shutdown_rx.borrow() || evt_tx.is_disconnected() {
                    return;
                }
                match step {
                    Ok(summary) => {
                        consecutive_unknown_pos = 0;
                        consecutive_transient_errors = 0;
                        if lifecycle_gate.should_emit_syncing()
                            && evt_tx
                                .send_async(BackendEvent::SyncLifecycleChanged(
                                    SyncLifecycle::Syncing,
                                ))
                                .await
                                .is_err()
                        {
                            return;
                        }
                        // Topology has no dedicated SDK room-list/space watcher in
                        // `install_session`, so it stays on the throttled scan path.
                        let hydrated_call_members = if topology_throttle.should_emit(Instant::now())
                        {
                            Some(emit_topology_snapshot(client, maps, evt_tx).await)
                        } else {
                            None
                        };
                        if !first_sync_logged {
                            first_sync_logged = true;
                            tracing::info!("Initial Matrix sync topology ready");
                            let client_notif = client.clone();
                            let evt_tx_notif = evt_tx.clone();
                            let abort = tokio::spawn(async move {
                                emit_initial_room_notification_modes(&client_notif, &evt_tx_notif)
                                    .await;
                            })
                            .abort_handle();
                            lock_maps(maps).watcher_aborts.push(abort);
                        }
                        if self_zombie_sweep_pending {
                            if let Some(hydrated) = hydrated_call_members {
                                self_zombie_sweep_pending = false;
                                let client_sweep = client.clone();
                                let maps_sweep = Arc::clone(maps);
                                let evt_tx_sweep = evt_tx.clone();
                                let active_call_sweep = Arc::clone(active_local_call_room);
                                let shutdown_sweep = shutdown_rx.clone();
                                let abort = tokio::spawn(async move {
                                    sweep_stale_self_call_members(
                                        &client_sweep,
                                        &maps_sweep,
                                        &evt_tx_sweep,
                                        &hydrated,
                                        &active_call_sweep,
                                        &shutdown_sweep,
                                    )
                                    .await;
                                })
                                .abort_handle();
                                lock_maps(maps).watcher_aborts.push(abort);
                            }
                        }
                        let has_updates = !summary.rooms.is_empty() || !summary.lists.is_empty();
                        if should_emit_keepalive_snapshots(initial_snapshots_emitted, has_updates) {
                            emit_initial_image_packs(client, maps, evt_tx).await;
                            emit_encryption_status(client, evt_tx).await;
                            initial_snapshots_emitted = true;
                        }
                    }
                    Err(err) => {
                        err_out = Some(err);
                        break;
                    }
                }
            }

            err_out
        };

        if *shutdown_rx.borrow() || evt_tx.is_disconnected() {
            return;
        }

        match stream_err {
            Some(err) => match classify_sliding_sync_error_kind(err.client_api_error_kind()) {
                SlidingSyncErrorAction::ExpireAndReconnect => {
                    consecutive_transient_errors = 0;
                    consecutive_unknown_pos = consecutive_unknown_pos.saturating_add(1);
                    let backoff = compute_unknown_pos_backoff(consecutive_unknown_pos);
                    tracing::warn!(
                        ?err,
                        attempt = consecutive_unknown_pos,
                        backoff_ms = backoff.as_millis() as u64,
                        "Sliding Sync session expired (M_UNKNOWN_POS); expiring session and backing off"
                    );
                    sliding_sync.expire_session().await;
                    lifecycle_gate.on_reconnecting();
                    self_zombie_sweep_pending = true;
                    if evt_tx
                        .send_async(BackendEvent::SyncLifecycleChanged(
                            SyncLifecycle::Reconnecting,
                        ))
                        .await
                        .is_err()
                    {
                        return;
                    }
                    if sleep_or_shutdown(backoff, shutdown_rx).await {
                        return;
                    }
                }
                SlidingSyncErrorAction::BackoffAndReconnect => {
                    consecutive_unknown_pos = 0;
                    consecutive_transient_errors = consecutive_transient_errors.saturating_add(1);
                    let backoff = compute_transient_sync_backoff(consecutive_transient_errors);
                    tracing::warn!(
                        ?err,
                        attempt = consecutive_transient_errors,
                        backoff_ms = backoff.as_millis() as u64,
                        "Transient Sliding Sync error; backing off before reconnect"
                    );
                    lifecycle_gate.on_reconnecting();
                    self_zombie_sweep_pending = true;
                    if evt_tx
                        .send_async(BackendEvent::SyncLifecycleChanged(
                            SyncLifecycle::Reconnecting,
                        ))
                        .await
                        .is_err()
                    {
                        return;
                    }
                    if sleep_or_shutdown(backoff, shutdown_rx).await {
                        return;
                    }
                }
            },
            None => {
                if *shutdown_rx.borrow() || evt_tx.is_disconnected() {
                    return;
                }
                if sleep_or_shutdown(Duration::from_millis(250), shutdown_rx).await {
                    return;
                }
            }
        }
    }
}

#[derive(Default)]
struct SyncLifecycleGate {
    syncing_emitted: bool,
}

impl SyncLifecycleGate {
    fn on_reconnecting(&mut self) {
        self.syncing_emitted = false;
    }

    fn should_emit_syncing(&mut self) -> bool {
        if self.syncing_emitted {
            false
        } else {
            self.syncing_emitted = true;
            true
        }
    }
}

fn should_emit_keepalive_snapshots(
    initial_snapshots_emitted: bool,
    has_sync_updates: bool,
) -> bool {
    !initial_snapshots_emitted || has_sync_updates
}

fn legacy_sync_has_updates(rooms_empty: bool, account_data_empty: bool) -> bool {
    !rooms_empty || !account_data_empty
}

async fn run_legacy_sync_v2_loop(
    client: &Client,
    maps: &Arc<StdMutex<SdkRuntimeMaps>>,
    evt_tx: &flume::Sender<BackendEvent>,
    shutdown_rx: &mut watch::Receiver<bool>,
    active_local_call_room: &Arc<StdMutex<Option<String>>>,
) {
    let mut settings = SyncSettings::default().timeout(Duration::from_secs(15));
    let mut consecutive_errors: u32 = 0;
    let mut first_sync_logged = false;
    let mut topology_throttle = TopologyBurstThrottle::new(TOPOLOGY_BURST_MIN_INTERVAL);
    let topology_notify = Arc::clone(&lock_maps(maps).topology_notify);
    let mut lifecycle_gate = SyncLifecycleGate::default();
    let mut initial_snapshots_emitted = false;
    let mut self_zombie_sweep_pending = true;
    loop {
        if *shutdown_rx.borrow() || evt_tx.is_disconnected() {
            return;
        }
        let pending_delay = topology_throttle.remaining_cooldown(Instant::now());
        let sync_res = tokio::select! {
            biased;
            res = shutdown_rx.changed() => {
                if res.is_err() || *shutdown_rx.borrow() {
                    return;
                }
                continue;
            }
            _ = async {
                if let Some(delay) = pending_delay {
                    tokio::time::sleep(delay).await;
                }
            }, if pending_delay.is_some() => {
                emit_topology_snapshot(client, maps, evt_tx).await;
                topology_throttle.mark_emitted(Instant::now());
                continue;
            }
            _ = topology_notify.notified() => {
                if topology_throttle.should_emit(Instant::now()) {
                    emit_topology_snapshot(client, maps, evt_tx).await;
                }
                continue;
            }
            res = client.sync_once(settings.clone()) => res,
        };
        match sync_res {
            Ok(resp) => {
                consecutive_errors = 0;
                settings = settings.token(resp.next_batch);
                if *shutdown_rx.borrow() {
                    return;
                }
                if lifecycle_gate.should_emit_syncing()
                    && evt_tx
                        .send_async(BackendEvent::SyncLifecycleChanged(SyncLifecycle::Syncing))
                        .await
                        .is_err()
                {
                    return;
                }
                // Topology has no dedicated SDK room-list/space watcher in
                // `install_session`, so it stays on the throttled sync-driven path.
                let hydrated_call_members = if topology_throttle.should_emit(Instant::now()) {
                    Some(emit_topology_snapshot(client, maps, evt_tx).await)
                } else {
                    None
                };
                if !first_sync_logged {
                    first_sync_logged = true;
                    tracing::info!("Initial Matrix sync topology ready");
                    let client_notif = client.clone();
                    let evt_tx_notif = evt_tx.clone();
                    let abort = tokio::spawn(async move {
                        emit_initial_room_notification_modes(&client_notif, &evt_tx_notif).await;
                    })
                    .abort_handle();
                    lock_maps(maps).watcher_aborts.push(abort);
                }
                if self_zombie_sweep_pending {
                    if let Some(hydrated) = hydrated_call_members {
                        self_zombie_sweep_pending = false;
                        let client_sweep = client.clone();
                        let maps_sweep = Arc::clone(maps);
                        let evt_tx_sweep = evt_tx.clone();
                        let active_call_sweep = Arc::clone(active_local_call_room);
                        let shutdown_sweep = shutdown_rx.clone();
                        let abort = tokio::spawn(async move {
                            sweep_stale_self_call_members(
                                &client_sweep,
                                &maps_sweep,
                                &evt_tx_sweep,
                                &hydrated,
                                &active_call_sweep,
                                &shutdown_sweep,
                            )
                            .await;
                        })
                        .abort_handle();
                        lock_maps(maps).watcher_aborts.push(abort);
                    }
                }
                let has_updates =
                    legacy_sync_has_updates(resp.rooms.is_empty(), resp.account_data.is_empty());
                if should_emit_keepalive_snapshots(initial_snapshots_emitted, has_updates) {
                    emit_initial_image_packs(client, maps, evt_tx).await;
                    emit_encryption_status(client, evt_tx).await;
                    initial_snapshots_emitted = true;
                }
            }
            Err(err) => {
                consecutive_errors = consecutive_errors.saturating_add(1);
                let backoff = compute_transient_sync_backoff(consecutive_errors);
                tracing::warn!(
                    ?err,
                    attempt = consecutive_errors,
                    backoff_ms = backoff.as_millis() as u64,
                    "Legacy /sync v2 iteration failed; backing off"
                );
                lifecycle_gate.on_reconnecting();
                self_zombie_sweep_pending = true;
                if evt_tx
                    .send_async(BackendEvent::SyncLifecycleChanged(
                        SyncLifecycle::Reconnecting,
                    ))
                    .await
                    .is_err()
                {
                    return;
                }
                if sleep_or_shutdown(backoff, shutdown_rx).await {
                    return;
                }
            }
        }
    }
}

fn build_pin_notice_timeline_items(
    room_id: &str,
    state_event_id: &str,
    sender: &str,
    sender_display_name: Option<String>,
    timestamp_ms: u64,
    added_event_ids: &[String],
) -> Vec<TimelineEventItem> {
    let formatted_time = format_utc_hms(timestamp_ms);
    added_event_ids
        .iter()
        .map(|target_event_id| TimelineEventItem {
            event_id: format!("{state_event_id}:pin:{target_event_id}"),
            room_id: room_id.to_owned(),
            sender: sender.to_owned(),
            sender_display_name: sender_display_name.clone(),
            timestamp_ms,
            formatted_time: formatted_time.clone(),
            payload: TimelinePayload::SystemPinNotice {
                target_event_id: target_event_id.clone(),
            },
            in_reply_to: None,
            thread_root_id: None,
            thread_summary: None,
            reactions: Vec::new(),
            is_encrypted: false,
            delivery: DeliveryState::Sent,
            is_edited: false,
            latest_edit_ts_ms: None,
        })
        .collect()
}

fn build_native_sliding_sync_required_state() -> Vec<(StateEventType, String)> {
    vec![
        (StateEventType::RoomEncryption, String::new()),
        (StateEventType::SpaceChild, "*".to_owned()),
        (StateEventType::SpaceParent, "*".to_owned()),
        (StateEventType::RoomCreate, String::new()),
        (StateEventType::RoomName, String::new()),
        (StateEventType::RoomTopic, String::new()),
        (StateEventType::RoomAvatar, String::new()),
        (StateEventType::RoomJoinRules, String::new()),
        (StateEventType::RoomHistoryVisibility, String::new()),
        (StateEventType::RoomGuestAccess, String::new()),
        (StateEventType::RoomServerAcl, String::new()),
        (StateEventType::RoomCanonicalAlias, String::new()),
        (StateEventType::RoomPowerLevels, String::new()),
        (StateEventType::RoomPinnedEvents, String::new()),
        (StateEventType::RoomTombstone, String::new()),
        (StateEventType::RoomMember, "$LAZY".to_owned()),
        (StateEventType::RoomMember, "$ME".to_owned()),
        (StateEventType::CallMember, "*".to_owned()),
        (
            StateEventType::from(CALL_MEMBER_STABLE_EVENT_TYPE),
            "*".to_owned(),
        ),
        (StateEventType::from(RTC_MEMBER_EVENT_TYPE), "*".to_owned()),
        (
            StateEventType::from(MSC4143_RTC_MEMBER_EVENT_TYPE),
            "*".to_owned(),
        ),
        (StateEventType::from("m.room.image_pack"), "*".to_owned()),
        (
            StateEventType::from("im.ponies.room_emotes"),
            "*".to_owned(),
        ),
        (
            StateEventType::from(ROOM_SOUNDBOARD_EVENT_TYPE),
            "*".to_owned(),
        ),
    ]
}

async fn build_native_sliding_sync(
    client: &Client,
    supported: &SupportedVersions,
) -> Result<matrix_sdk::SlidingSync, matrix_sdk::Error> {
    let list = SlidingSyncList::builder("all_rooms")
        .sync_mode(SlidingSyncMode::new_growing(20))
        .timeline_limit(15)
        .required_state(build_native_sliding_sync_required_state());

    let (e2ee, to_device, account_data) = build_native_sliding_sync_extensions();
    let mut typing = sliding_sync_v5::request::Typing::default();
    typing.enabled = Some(true);
    let mut receipts = sliding_sync_v5::request::Receipts::default();
    receipts.enabled = Some(true);

    let version = SlidingSyncVersionBuilder::Discover
        .build(Some(supported))
        .unwrap_or(SlidingSyncVersion::Unstable);

    client
        .sliding_sync("ratrix-main")?
        .version(version)
        .with_e2ee_extension(e2ee)
        .with_to_device_extension(to_device)
        .with_account_data_extension(account_data)
        .with_typing_extension(typing)
        .with_receipt_extension(receipts)
        .add_list(list)
        .build()
        .await
}

/// Builds a [`SpaceChildPreview`] from a locally cached non-joined, non-invited room
/// (e.g. `RoomState::Left` right after leaving a Space text/voice channel) with zero network I/O.
fn build_local_space_child_preview(
    space_id: &str,
    child_room: &Room,
    via_servers: Vec<String>,
) -> Option<SpaceChildPreview> {
    if child_room.is_space() || matches!(child_room.state(), RoomState::Joined | RoomState::Invited)
    {
        return None;
    }
    let room_id_str = child_room.room_id().to_string();
    let name = child_room
        .name()
        .as_deref()
        .map(str::trim)
        .filter(|n| !n.is_empty())
        .map(ToOwned::to_owned)
        .or_else(|| child_room.canonical_alias().map(|a| a.to_string()))
        .unwrap_or_else(|| room_id_str.clone());
    let topic = child_room.topic().unwrap_or_default();
    let is_voice = is_voice_room_type(child_room.room_type().as_ref());
    Some(SpaceChildPreview {
        room_id: room_id_str,
        space_id: space_id.to_owned(),
        name,
        topic,
        is_voice,
        via: via_servers,
        member_count: None,
        join_rule: Some(map_sdk_join_rule(child_room.join_rule())),
    })
}

/// Collects synced `m.space.child` entries for a single Space from the local store.
async fn collect_synced_space_children(space_room: &Room) -> BTreeMap<String, SyncedSpaceChild> {
    let mut synced = BTreeMap::new();
    let Ok(raw_children) = space_room
        .get_state_events_static::<SpaceChildEventContent>()
        .await
    else {
        return synced;
    };
    for raw_ev in raw_children {
        let Ok(deserialized) = raw_ev.deserialize() else {
            continue;
        };
        let Some(original) = deserialized.as_sync().and_then(|s| s.as_original()) else {
            continue;
        };
        if original.content.via.is_empty() || original.state_key == space_room.room_id() {
            continue;
        }
        let child_id = original.state_key.to_string();
        let order = original
            .content
            .order
            .as_ref()
            .map(|o| o.as_str().to_owned());
        let suggested = original.content.suggested;
        let via = original
            .content
            .via
            .iter()
            .map(ToString::to_string)
            .collect();
        synced.insert(
            child_id,
            SyncedSpaceChild {
                via,
                order,
                suggested,
            },
        );
    }
    synced
}

/// Collects locally-known unjoined/left `m.space.child` previews for a single Space with zero network I/O.
async fn collect_local_space_unjoined_previews(
    client: &Client,
    maps: &Arc<StdMutex<SdkRuntimeMaps>>,
    space_room: &Room,
) -> Vec<SpaceChildPreview> {
    let space_id_str = space_room.room_id().to_string();
    let synced = collect_synced_space_children(space_room).await;
    let reconciled =
        lock_maps(maps).reconcile_space_children(&space_id_str, &synced, Instant::now());
    let mut by_room_id: BTreeMap<String, SpaceChildPreview> = BTreeMap::new();
    for (child_id, entry) in reconciled {
        if let Ok(parsed_child) = RoomId::parse(&child_id) {
            if let Some(child_room) = client.get_room(&parsed_child) {
                if let Some(preview) =
                    build_local_space_child_preview(&space_id_str, &child_room, entry.via)
                {
                    by_room_id.insert(preview.room_id.clone(), preview);
                }
            }
        }
    }
    let mut previews: Vec<SpaceChildPreview> = by_room_id.into_values().collect();
    previews.sort_by(|a, b| a.name.cmp(&b.name).then_with(|| a.room_id.cmp(&b.room_id)));
    previews
}

async fn find_existing_joined_dm_room(client: &Client, target_uid: &UserId) -> Option<Room> {
    let direct_id = <&DirectUserIdentifier>::from(target_uid);
    // Pass 1: exact single-target `m.direct` match.
    if let Some(room) = client.joined_rooms().into_iter().find(|room| {
        let targets = room.direct_targets();
        targets.len() == 1 && targets.contains(direct_id)
    }) {
        return Some(room);
    }
    // Pass 2: 2-member direct room whose `m.direct` entry may not have synced/written yet.
    for room in client.joined_rooms() {
        if !room.is_direct().await.unwrap_or(false) {
            continue;
        }
        let total = room
            .joined_members_count()
            .saturating_add(room.invited_members_count());
        if total != 2 {
            continue;
        }
        if let Ok(Some(member)) = room.get_member_no_sync(target_uid).await {
            if matches!(
                member.membership(),
                MembershipState::Join | MembershipState::Invite
            ) {
                return Some(room);
            }
        }
    }
    None
}

async fn find_existing_invited_dm_room(client: &Client, target_uid: &UserId) -> Option<Room> {
    let direct_id = <&DirectUserIdentifier>::from(target_uid);
    for room in client.invited_rooms() {
        if room.is_space() {
            continue;
        }
        let is_direct = room.is_direct().await.unwrap_or(false);
        let targets_match = room.direct_targets().contains(direct_id);
        let inviter_matches = room
            .invite_details()
            .await
            .ok()
            .and_then(|d| d.inviter)
            .is_some_and(|inv| inv.user_id() == target_uid);
        if targets_match || (is_direct && inviter_matches) {
            return Some(room);
        }
    }
    None
}

fn notify_topology_refresh(maps: &Arc<StdMutex<SdkRuntimeMaps>>) {
    let notify = Arc::clone(&lock_maps(maps).topology_notify);
    notify.notify_one();
}

fn direct_content_contains_room(
    content: &DirectEventContent,
    peer_uid: &UserId,
    room_id: &RoomId,
) -> bool {
    let direct_key = <&DirectUserIdentifier>::from(peer_uid);
    content
        .0
        .get(direct_key)
        .is_some_and(|rooms| rooms.iter().any(|existing| existing == room_id))
}

async fn ensure_direct_account_data(client: &Client, peer_uid: &UserId, room_id: &RoomId) {
    // Always fetch server-side `m.direct` instead of reading a potentially stale/empty local cache
    // so concurrent `m.direct` updates on other clients are never clobbered.
    let raw_content = match client
        .account()
        .fetch_account_data_static::<DirectEventContent>()
        .await
    {
        Ok(raw) => raw,
        Err(err) => {
            tracing::warn!(
                ?err,
                peer = %peer_uid,
                %room_id,
                "Non-fatal error fetching server m.direct account data; skipping update to avoid clobbering"
            );
            return;
        }
    };
    if let Some(raw) = raw_content {
        let content = match raw.deserialize() {
            Ok(content) => content,
            Err(err) => {
                tracing::warn!(
                    ?err,
                    peer = %peer_uid,
                    %room_id,
                    "Non-fatal error deserializing server m.direct account data; skipping update to avoid clobbering"
                );
                return;
            }
        };
        if direct_content_contains_room(&content, peer_uid, room_id) {
            return;
        }
    }
    if let Err(err) = client
        .account()
        .mark_as_dm(room_id, &[peer_uid.to_owned()])
        .await
    {
        tracing::warn!(
            ?err,
            peer = %peer_uid,
            %room_id,
            "Non-fatal error updating m.direct account data via mark_as_dm"
        );
    }
}

fn is_dm_member_transition(
    prev_membership: Option<&MembershipState>,
    new_membership: &MembershipState,
) -> bool {
    match prev_membership {
        Some(prev) => prev != new_membership,
        None => matches!(
            new_membership,
            MembershipState::Join
                | MembershipState::Invite
                | MembershipState::Leave
                | MembershipState::Ban
        ),
    }
}

#[allow(clippy::too_many_arguments)]
fn apply_dm_member_transition(
    maps: &mut SdkRuntimeMaps,
    room_id: &str,
    target_user_id: &str,
    is_own_member: bool,
    is_direct: bool,
    matches_direct_target: bool,
    prev_membership: Option<&MembershipState>,
    new_membership: &MembershipState,
    now: Instant,
) -> bool {
    maps.prune_expired_topology_overlays(now);
    if is_own_member {
        if matches!(
            new_membership,
            MembershipState::Leave | MembershipState::Ban
        ) {
            let had_pending = maps.remove_pending_direct_room(room_id);
            maps.clear_dm_peer_proven_joined_for_room(room_id);
            return is_direct || had_pending;
        }
        return false;
    }

    let has_pending = maps.has_pending_direct_room(room_id);
    if !is_direct && !has_pending {
        return false;
    }
    if !is_dm_member_transition(prev_membership, new_membership) {
        return false;
    }

    let matches_pending_peer = maps.pending_direct_room_matches_peer(room_id, target_user_id, now);
    let is_dm_peer = matches_direct_target || matches_pending_peer;
    match new_membership {
        MembershipState::Join => {
            if is_dm_peer {
                maps.update_pending_direct_room_status(
                    room_id,
                    target_user_id,
                    DmPeerStatus::Joined,
                );
                maps.record_dm_peer_proven_joined(
                    room_id.to_owned(),
                    target_user_id.to_owned(),
                    now,
                );
            }
        }
        MembershipState::Invite => {
            if is_dm_peer {
                maps.clear_dm_peer_proven_joined(room_id, target_user_id);
                maps.update_pending_direct_room_status(
                    room_id,
                    target_user_id,
                    DmPeerStatus::Invited,
                );
            }
        }
        MembershipState::Leave | MembershipState::Ban | _ => {
            if is_dm_peer {
                maps.clear_dm_peer_proven_joined(room_id, target_user_id);
                maps.update_pending_direct_room_status(room_id, target_user_id, DmPeerStatus::Left);
            }
        }
    }
    is_dm_peer
}

fn resolve_topology_dm_classification(
    maps: &mut SdkRuntimeMaps,
    room_id: &str,
    synced_is_direct: bool,
    synced_targets: &[String],
    now: Instant,
) -> (bool, Option<String>, Option<DmPeerStatus>) {
    let pending = maps.reconcile_direct_room(room_id, synced_is_direct, now);
    if synced_is_direct {
        let peer_mxid = (synced_targets.len() == 1).then(|| synced_targets[0].clone());
        (true, peer_mxid, None)
    } else if let Some(meta) = pending {
        (true, Some(meta.peer_mxid), Some(meta.status))
    } else {
        (false, None, None)
    }
}

fn resolve_dm_peer_status_from_facts(
    cached_membership: Option<&MembershipState>,
    joined_members_count: u64,
    invited_members_count: u64,
    pending_fallback_status: Option<DmPeerStatus>,
    peer_proven_joined: bool,
) -> DmPeerStatus {
    match cached_membership {
        Some(MembershipState::Join) => DmPeerStatus::Joined,
        Some(MembershipState::Invite) => {
            if peer_proven_joined || joined_members_count >= 2 {
                DmPeerStatus::Joined
            } else {
                DmPeerStatus::Invited
            }
        }
        Some(MembershipState::Leave | MembershipState::Ban | _) => DmPeerStatus::Left,
        None => {
            if peer_proven_joined
                || joined_members_count >= 2
                || pending_fallback_status == Some(DmPeerStatus::Joined)
            {
                DmPeerStatus::Joined
            } else if invited_members_count >= 1 {
                DmPeerStatus::Invited
            } else if let Some(fallback) = pending_fallback_status {
                fallback
            } else {
                DmPeerStatus::Left
            }
        }
    }
}

async fn room_has_joined_member(room: &Room, peer_mxid: &str) -> bool {
    let Ok(peer_uid) = UserId::parse(peer_mxid) else {
        return false;
    };
    matches!(
        room.get_member_no_sync(&peer_uid).await,
        Ok(Some(member)) if *member.membership() == MembershipState::Join
    )
}

async fn maybe_heal_dm_peer_on_message(
    client: &Client,
    room: &Room,
    sender: &UserId,
    maps: &Arc<StdMutex<SdkRuntimeMaps>>,
) {
    if client.user_id().is_some_and(|me| me == sender) {
        return;
    }
    if room.is_space() || room.state() != RoomState::Joined {
        return;
    }
    let room_id_str = room.room_id().to_string();
    let now = Instant::now();
    let sender_direct_id = <&DirectUserIdentifier>::from(sender);
    let synced_is_direct = room.is_direct().await.unwrap_or(false);
    let is_dm_peer = if synced_is_direct {
        room.direct_targets().contains(sender_direct_id)
    } else {
        lock_maps(maps).pending_direct_room_matches_peer(&room_id_str, sender.as_str(), now)
    };
    if !is_dm_peer {
        return;
    }
    if matches!(
        room.get_member_no_sync(sender).await,
        Ok(Some(member)) if *member.membership() == MembershipState::Join
    ) {
        lock_maps(maps).clear_dm_peer_proven_joined(&room_id_str, sender.as_str());
        return;
    }

    let should_sync_members = {
        let mut guard = lock_maps(maps);
        guard.update_pending_direct_room_status(
            &room_id_str,
            sender.as_str(),
            DmPeerStatus::Joined,
        );
        guard.record_dm_peer_proven_joined(room_id_str.clone(), sender.to_string(), now);
        guard.try_begin_dm_member_refresh(&room_id_str, now)
    };
    notify_topology_refresh(maps);

    if should_sync_members {
        let room_bg = room.clone();
        let maps_bg = Arc::clone(maps);
        tokio::spawn(async move {
            if let Err(err) = room_bg.sync_members().await {
                tracing::debug!(
                    room_id = %room_bg.room_id(),
                    ?err,
                    "Background DM member refresh after peer message failed"
                );
                return;
            }
            notify_topology_refresh(&maps_bg);
        });
    }
}

async fn resolve_dm_peer_status(
    room: &Room,
    peer_mxid: &str,
    pending_fallback_status: Option<DmPeerStatus>,
    peer_proven_joined: bool,
) -> DmPeerStatus {
    let cached_membership = if let Ok(peer_uid) = UserId::parse(peer_mxid) {
        room.get_member_no_sync(&peer_uid)
            .await
            .ok()
            .flatten()
            .map(|member| member.membership().clone())
    } else {
        None
    };
    resolve_dm_peer_status_from_facts(
        cached_membership.as_ref(),
        room.joined_members_count(),
        room.invited_members_count(),
        pending_fallback_status,
        peer_proven_joined,
    )
}

async fn emit_topology_snapshot(
    client: &Client,
    maps: &Arc<StdMutex<SdkRuntimeMaps>>,
    evt_tx: &flume::Sender<BackendEvent>,
) -> BTreeMap<String, Vec<ActiveCallMember>> {
    let now = Instant::now();
    let all_rooms = client.rooms();
    let mut spaces = Vec::new();
    let mut space_topics: BTreeMap<String, String> = BTreeMap::new();
    let mut space_avatars: BTreeMap<String, String> = BTreeMap::new();
    let mut room_avatars: BTreeMap<String, String> = BTreeMap::new();
    let mut space_unjoined_rooms: BTreeMap<String, Vec<SpaceChildPreview>> = BTreeMap::new();
    let mut child_to_parent: HashMap<OwnedRoomId, String> = HashMap::new();
    let mut child_orders: BTreeMap<(String, String), Option<String>> = BTreeMap::new();

    // First pass: collect joined Spaces and their `m.space.child` links (reconciled with pending local writes).
    let mut seen_space_ids: HashSet<String> = HashSet::new();
    for room in &all_rooms {
        if room.state() == RoomState::Joined && room.is_space() {
            let space_id_str = room.room_id().to_string();
            seen_space_ids.insert(space_id_str.clone());
            if let Some(av) = room.avatar_url() {
                let s = av.to_string();
                if s.starts_with("mxc://") {
                    space_avatars.insert(space_id_str.clone(), s);
                }
            }
            let synced_name = room
                .name()
                .map(|n| n.trim().to_owned())
                .filter(|n| !n.is_empty());
            let pending_space_meta =
                lock_maps(maps).reconcile_created_space(&space_id_str, synced_name.is_some(), now);
            let space_name = synced_name
                .or_else(|| pending_space_meta.as_ref().map(|m| m.name.clone()))
                .filter(|n| !n.is_empty())
                .unwrap_or_else(|| space_id_str.clone());
            let synced_topic = room
                .topic()
                .map(|t| t.trim().to_owned())
                .filter(|t| !t.is_empty());
            if let Some(topic) = synced_topic.or_else(|| {
                pending_space_meta
                    .map(|m| m.topic)
                    .filter(|t| !t.is_empty())
            }) {
                space_topics.insert(space_id_str.clone(), topic);
            }

            let synced_children = collect_synced_space_children(room).await;
            let reconciled_children =
                lock_maps(maps).reconcile_space_children(&space_id_str, &synced_children, now);

            let mut child_entries: Vec<(String, Option<String>)> = Vec::new();
            let mut unjoined_orders: BTreeMap<String, Option<String>> = BTreeMap::new();
            let mut local_unjoined: BTreeMap<String, SpaceChildPreview> = BTreeMap::new();
            for (child_id_str, entry) in reconciled_children {
                let Ok(parsed_child_id) = RoomId::parse(&child_id_str) else {
                    continue;
                };
                child_to_parent
                    .entry(parsed_child_id.clone())
                    .or_insert_with(|| space_id_str.clone());
                child_orders.insert(
                    (space_id_str.clone(), child_id_str.clone()),
                    entry.order.clone(),
                );
                child_entries.push((child_id_str.clone(), entry.order.clone()));

                if parsed_child_id != room.room_id() {
                    if let Some(child_room) = client.get_room(&parsed_child_id) {
                        if let Some(preview) =
                            build_local_space_child_preview(&space_id_str, &child_room, entry.via)
                        {
                            unjoined_orders.insert(preview.room_id.clone(), entry.order);
                            local_unjoined.insert(preview.room_id.clone(), preview);
                        }
                    }
                }
            }

            if !local_unjoined.is_empty() {
                let mut previews: Vec<SpaceChildPreview> = local_unjoined.into_values().collect();
                previews.sort_by(|a, b| {
                    let ord_a = unjoined_orders.get(&a.room_id).and_then(|o| o.as_deref());
                    let ord_b = unjoined_orders.get(&b.room_id).and_then(|o| o.as_deref());
                    match (ord_a, ord_b) {
                        (Some(oa), Some(ob)) => oa
                            .cmp(ob)
                            .then_with(|| a.name.cmp(&b.name))
                            .then_with(|| a.room_id.cmp(&b.room_id)),
                        (Some(_), None) => std::cmp::Ordering::Less,
                        (None, Some(_)) => std::cmp::Ordering::Greater,
                        (None, None) => a.name.cmp(&b.name).then_with(|| a.room_id.cmp(&b.room_id)),
                    }
                });
                space_unjoined_rooms.insert(space_id_str.clone(), previews);
            }

            child_entries.sort_by(|(id_a, ord_a), (id_b, ord_b)| {
                compare_space_child_order(ord_a.as_deref(), id_a, ord_b.as_deref(), id_b)
            });
            let child_ids: Vec<String> = child_entries.into_iter().map(|(id, _)| id).collect();
            spaces.push(SpaceItem {
                code: SpaceItem::derive_code(&space_name),
                id: space_id_str,
                name: space_name,
                child_room_ids: child_ids,
                is_synthetic_dm_bucket: false,
            });
        }
    }

    // Synthesize any brand-new created Space not yet echoed back by `client.rooms()`.
    for (space_id_str, meta) in
        lock_maps(maps).remaining_pending_created_spaces(&seen_space_ids, now)
    {
        if !meta.topic.is_empty() {
            space_topics
                .entry(space_id_str.clone())
                .or_insert(meta.topic);
        }
        spaces.push(SpaceItem {
            code: SpaceItem::derive_code(&meta.name),
            id: space_id_str,
            name: meta.name,
            child_room_ids: Vec::new(),
            is_synthetic_dm_bucket: false,
        });
    }

    spaces.sort_by(|a, b| a.name.cmp(&b.name).then_with(|| a.id.cmp(&b.id)));

    // Second pass: collect ONLY joined non-Space rooms (unaccepted invites stay in pending_invites).
    let mut rooms = Vec::new();
    let mut seen_room_ids: HashSet<String> = HashSet::new();
    let mut dm_peer_statuses: BTreeMap<String, DmPeerStatus> = BTreeMap::new();
    let mut active_call_members_by_room: BTreeMap<String, Vec<ActiveCallMember>> = BTreeMap::new();
    for room in &all_rooms {
        if room.is_space() {
            continue;
        }
        if room.state() != RoomState::Joined {
            if matches!(room.state(), RoomState::Left | RoomState::Banned) {
                let left_id = room.room_id().to_string();
                let mut guard = lock_maps(maps);
                guard.remove_pending_direct_room(&left_id);
                guard.clear_dm_peer_proven_joined_for_room(&left_id);
                guard.room_back_pagination_cursors.remove(&left_id);
            }
            continue;
        }

        let room_id_str = room.room_id().to_string();
        seen_room_ids.insert(room_id_str.clone());
        if let Some(av) = room.avatar_url() {
            let s = av.to_string();
            if s.starts_with("mxc://") {
                room_avatars.insert(room_id_str.clone(), s);
            }
        }
        let topic = room.topic().unwrap_or_default();
        let synced_is_direct = room.is_direct().await.unwrap_or(false);
        let synced_targets: Vec<String> = if synced_is_direct {
            room.direct_targets()
                .into_iter()
                .map(|u| u.to_string())
                .collect()
        } else {
            Vec::new()
        };
        let (is_direct, dm_peer_mxid, pending_direct_status) = {
            let mut guard = lock_maps(maps);
            resolve_topology_dm_classification(
                &mut guard,
                &room_id_str,
                synced_is_direct,
                &synced_targets,
                now,
            )
        };
        if is_direct {
            if let Some(ref peer_mxid) = dm_peer_mxid {
                let peer_proven_joined =
                    lock_maps(maps).is_dm_peer_proven_joined(&room_id_str, peer_mxid);
                let status = resolve_dm_peer_status(
                    room,
                    peer_mxid,
                    pending_direct_status,
                    peer_proven_joined,
                )
                .await;
                if status == DmPeerStatus::Joined
                    && peer_proven_joined
                    && room_has_joined_member(room, peer_mxid).await
                {
                    lock_maps(maps).clear_dm_peer_proven_joined(&room_id_str, peer_mxid);
                }
                dm_peer_statuses.insert(room_id_str.clone(), status);
            }
        }
        let synced_room_name = room
            .name()
            .map(|n| n.trim().to_owned())
            .filter(|n| !n.is_empty());
        let raw_display_name = room
            .display_name()
            .await
            .ok()
            .map(|d| d.to_string())
            .filter(|n| !n.is_empty());
        let is_encrypted_synced = matches!(room.encryption_state(), EncryptionState::Encrypted);
        let is_voice_synced = is_voice_room_type(room.room_type().as_ref());
        let synced_kind = if is_voice_synced {
            RoomKind::Voice
        } else {
            RoomKind::Text
        };
        let pending_meta = if is_direct {
            None
        } else {
            lock_maps(maps).reconcile_created_room(
                &room_id_str,
                synced_room_name.is_some(),
                synced_kind,
                now,
            )
        };

        let name = if is_direct {
            format_display_label(
                raw_display_name.as_deref(),
                dm_peer_mxid.as_deref().unwrap_or(&room_id_str),
            )
        } else if let Some(ref meta) = pending_meta {
            synced_room_name.unwrap_or_else(|| meta.name.clone())
        } else {
            raw_display_name.unwrap_or_else(|| room_id_str.clone())
        };
        let topic = if topic.is_empty() {
            pending_meta
                .as_ref()
                .map(|m| m.topic.clone())
                .unwrap_or_default()
        } else {
            topic
        };
        let is_encrypted =
            is_encrypted_synced || pending_meta.as_ref().is_some_and(|m| m.is_encrypted);
        let kind = if is_voice_synced {
            RoomKind::Voice
        } else {
            pending_meta
                .as_ref()
                .map(|m| m.kind)
                .unwrap_or(RoomKind::Text)
        };

        let parent_space = child_to_parent
            .get(room.room_id())
            .cloned()
            .or_else(|| pending_meta.and_then(|m| m.space_id))
            .unwrap_or_else(|| SYNTHETIC_DM_SPACE_ID.to_owned());

        if let (Some(me), Ok(pl)) = (client.user_id(), room.power_levels().await) {
            let tuple = extract_room_call_power_levels_tuple(&pl, me);
            if record_emitted_room_power_levels(maps, &room_id_str, tuple) {
                let _ = evt_tx
                    .send_async(BackendEvent::LocalRoomPowerLevelsUpdated {
                        room_id: room_id_str.clone(),
                        local_power_level: tuple.0,
                        events_default: tuple.1,
                        call_member_level: tuple.2,
                    })
                    .await;
            }
        }

        let room_call_members = collect_active_call_members(room, maps).await;
        let active_participants =
            deduplicate_active_call_users_unfiltered(&room_call_members).len();
        if !room_call_members.is_empty() {
            active_call_members_by_room.insert(room_id_str.clone(), room_call_members);
        }

        rooms.push(RoomItem {
            id: room_id_str,
            space_id: parent_space,
            name,
            topic,
            kind,
            is_direct,
            dm_peer_mxid,
            is_encrypted,
            is_invited: false,
            unread_count: room
                .unread_notification_counts()
                .notification_count
                .try_into()
                .unwrap_or(u32::MAX),
            active_participants,
            last_activity_ts: room.latest_event().timestamp().map(|t| u64::from(t.0)),
        });
    }

    // Synthesize any brand-new created room not yet returned by `client.rooms()` so it is never orphaned.
    for (room_id_str, meta) in lock_maps(maps).remaining_pending_created_rooms(&seen_room_ids, now)
    {
        let Ok(parsed_room_id) = RoomId::parse(&room_id_str) else {
            continue;
        };
        if client
            .get_room(&parsed_room_id)
            .is_some_and(|r| r.state() != RoomState::Joined || r.is_space())
        {
            continue;
        }
        let parent_space = child_to_parent
            .get(&parsed_room_id)
            .cloned()
            .or(meta.space_id)
            .unwrap_or_else(|| SYNTHETIC_DM_SPACE_ID.to_owned());
        rooms.push(RoomItem {
            id: room_id_str,
            space_id: parent_space,
            name: meta.name,
            topic: meta.topic,
            kind: meta.kind,
            is_direct: false,
            dm_peer_mxid: None,
            is_encrypted: meta.is_encrypted,
            is_invited: false,
            unread_count: 0,
            active_participants: 0,
            last_activity_ts: None,
        });
    }

    sort_topology_rooms_by_space_order(&mut rooms, &child_orders);

    let _ = evt_tx
        .send_async(BackendEvent::TopologyUpdated {
            spaces,
            rooms,
            space_topics,
            space_unjoined_rooms,
            dm_peer_statuses,
        })
        .await;
    let _ = evt_tx
        .send_async(BackendEvent::AvatarUrlsSynced {
            space_avatars,
            room_avatars,
        })
        .await;
    let _ = evt_tx
        .send_async(BackendEvent::ActiveCallMembersHydrated {
            by_room: active_call_members_by_room.clone(),
        })
        .await;
    emit_pending_invites_snapshot(client, evt_tx).await;
    let knocked_room_ids: BTreeSet<String> = all_rooms
        .iter()
        .filter(|r| r.state() == RoomState::Knocked)
        .map(|r| r.room_id().to_string())
        .collect();
    let _ = evt_tx
        .send_async(BackendEvent::KnockedRoomsUpdated {
            room_ids: knocked_room_ids,
        })
        .await;
    active_call_members_by_room
}

async fn emit_pending_invites_snapshot(client: &Client, evt_tx: &flume::Sender<BackendEvent>) {
    let mut invites = Vec::new();
    for room in client.invited_rooms() {
        let room_id = room.room_id().to_string();
        let is_space = room.is_space();
        let is_direct = room.is_direct().await.unwrap_or(false);
        let (inviter, inviter_display_name) = match room.invite_details().await {
            Ok(details) => match details.inviter {
                Some(member) => (
                    Some(member.user_id().to_string()),
                    member
                        .display_name()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(ToOwned::to_owned),
                ),
                None => (None, None),
            },
            Err(_) => (None, None),
        };
        let raw_display_name = room
            .display_name()
            .await
            .ok()
            .map(|d| d.to_string())
            .map(|n| n.trim().to_owned())
            .filter(|n| !n.is_empty());
        let name = if is_direct {
            format_display_label(
                raw_display_name
                    .as_deref()
                    .or(inviter_display_name.as_deref()),
                inviter.as_deref().unwrap_or(&room_id),
            )
        } else {
            raw_display_name.unwrap_or_else(|| room_id.clone())
        };
        invites.push(PendingInvite {
            room_id,
            name,
            inviter,
            inviter_display_name,
            is_direct,
            is_space,
        });
    }
    invites.sort_by(|a, b| {
        b.is_direct
            .cmp(&a.is_direct)
            .then_with(|| a.name.cmp(&b.name))
            .then_with(|| a.room_id.cmp(&b.room_id))
    });
    let _ = evt_tx
        .send_async(BackendEvent::PendingInvitesUpdated { invites })
        .await;
}

fn json_u64_lenient(val: &serde_json::Value) -> Option<u64> {
    if let Some(u) = val.as_u64() {
        return Some(u);
    }
    let f = val.as_f64()?;
    if f.is_finite() && f >= 0.0 && f.fract() == 0.0 && f <= (u64::MAX as f64) {
        Some(f as u64)
    } else {
        None
    }
}

fn parse_call_member_state_key_device_id(sender: &str, state_key: &str) -> Option<String> {
    let trimmed_sender = sender.trim();
    let trimmed_key = state_key.trim();
    if trimmed_sender.is_empty() || trimmed_key.is_empty() {
        return None;
    }
    let without_prefix = trimmed_key
        .strip_prefix('_')
        .unwrap_or(trimmed_key)
        .strip_prefix(trimmed_sender)?
        .strip_prefix('_')?;
    if without_prefix.is_empty() {
        return None;
    }
    let candidate = without_prefix
        .rsplit_once("_m.call")
        .map(|(head, _)| head)
        .unwrap_or_else(|| without_prefix.split('_').next().unwrap_or(without_prefix))
        .trim();
    (!candidate.is_empty() && candidate.trim() == candidate).then(|| candidate.to_owned())
}

/// Returns `true` if a MatrixRTC `call.member` `state_key` belongs to `user_id` across both
/// legacy (`@user:hs`) and MSC4143 per-device (`_@user:hs_DEV`, `_@user:hs_DEV_m.call`,
/// `@user:hs_DEV`) formats without prefix-colliding on other MXIDs.
fn call_member_state_key_belongs_to_user(state_key: &str, user_id: &str) -> bool {
    let trimmed_key = state_key.trim();
    let trimmed_uid = user_id.trim();
    if trimmed_key.is_empty() || trimmed_uid.is_empty() {
        return false;
    }
    let stripped = trimmed_key.strip_prefix('_').unwrap_or(trimmed_key);
    if stripped == trimmed_uid {
        return true;
    }
    stripped
        .strip_prefix(trimmed_uid)
        .is_some_and(|rest| rest.starts_with('_'))
}

/// Returns `true` when a `call.member` state event's `content` represents an inactive/redacted
/// membership (`{}`, non-object, or `{"memberships": []}`).
fn is_empty_call_member_content(content: &serde_json::Value) -> bool {
    let Some(obj) = content.as_object() else {
        return true;
    };
    if obj.is_empty() {
        return true;
    }
    if obj.len() == 1 {
        if let Some(arr) = obj.get("memberships").and_then(|v| v.as_array()) {
            return arr.is_empty();
        }
    }
    false
}

/// Retraction target `(event_type, state_key)` for a stale self `call.member` state event
/// owned exclusively by `(local_user_id, local_device_id)`.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct StaleSelfCallMemberTarget {
    event_type: String,
    state_key: String,
}

/// Pure selector identifying non-empty per-device MatrixRTC `call.member` state events owned
/// exclusively by `(local_user_id, local_device_id)` so startup/reconnect self-zombie sweeps
/// never touch other users, other devices, or shared legacy `memberships` state keys.
fn collect_stale_self_call_member_targets(
    raw_events: &[serde_json::Value],
    local_user_id: &str,
    local_device_id: &str,
) -> Vec<StaleSelfCallMemberTarget> {
    let uid = local_user_id.trim();
    let did = local_device_id.trim();
    if uid.is_empty() || did.is_empty() {
        return Vec::new();
    }
    let mut seen: BTreeSet<StaleSelfCallMemberTarget> = BTreeSet::new();
    for val in raw_events {
        let Some(ev_type) = val
            .get("type")
            .and_then(|v| v.as_str())
            .filter(|t| is_call_member_state_event_type(t))
        else {
            continue;
        };
        let Some(sender) = val.get("sender").and_then(|v| v.as_str()) else {
            continue;
        };
        if sender != uid {
            continue;
        }
        let state_key = val.get("state_key").and_then(|v| v.as_str()).unwrap_or("");
        let Some(content) = val.get("content") else {
            continue;
        };
        if is_empty_call_member_content(content) {
            continue;
        }
        // Never overwrite a legacy shared-across-devices `memberships` array state event.
        if content.get("memberships").is_some() {
            continue;
        }
        let matches_device = parse_call_member_state_key_device_id(uid, state_key).as_deref()
            == Some(did)
            && content
                .get("device_id")
                .and_then(|v| v.as_str())
                .is_none_or(|d| d == did);
        if !matches_device {
            continue;
        }
        seen.insert(StaleSelfCallMemberTarget {
            event_type: ev_type.to_owned(),
            state_key: state_key.to_owned(),
        });
        if seen.len() >= crate::state::MAX_STARTUP_SELF_ZOMBIE_RETRACTIONS {
            break;
        }
    }
    seen.into_iter().collect()
}

/// Startup & reconnect self-zombie sweep (Layer 3):
/// Scans hydrated `active_call_members` while no local RTC call is active (`rtc` idle) and
/// publishes empty `{}` state-event retractions for any stale `(local_user_id, local_device_id)`
/// `call.member` state events left behind by a crashed or abruptly disconnected prior session.
async fn sweep_stale_self_call_members(
    client: &Client,
    maps: &Arc<StdMutex<SdkRuntimeMaps>>,
    evt_tx: &flume::Sender<BackendEvent>,
    hydrated_call_members: &BTreeMap<String, Vec<ActiveCallMember>>,
    active_local_call_room: &Arc<StdMutex<Option<String>>>,
    shutdown_rx: &watch::Receiver<bool>,
) {
    if *shutdown_rx.borrow() {
        return;
    }
    let active_room = active_local_call_room
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .clone();
    if active_room.is_some() {
        return;
    }
    let (Some(user_id), Some(device_id)) = (client.user_id(), client.device_id()) else {
        return;
    };
    let candidate_rooms = crate::state::select_stale_self_call_member_rooms(
        hydrated_call_members,
        user_id.as_str(),
        device_id.as_str(),
        active_room.as_deref(),
    );
    if candidate_rooms.is_empty() {
        return;
    }

    let Ok(empty_raw) = serde_json::value::to_raw_value(&serde_json::json!({})) else {
        return;
    };
    let mut remaining_budget = crate::state::MAX_STARTUP_SELF_ZOMBIE_RETRACTIONS;

    for room_id_str in candidate_rooms {
        if remaining_budget == 0 || *shutdown_rx.borrow() {
            break;
        }
        // Re-check before touching each room so an active join started mid-sweep is never touched.
        if active_local_call_room
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .is_some()
        {
            break;
        }
        let Ok(parsed_room) = RoomId::parse(&room_id_str) else {
            continue;
        };
        let Some(room) = client
            .get_room(&parsed_room)
            .filter(|r| r.state() == RoomState::Joined && !r.is_space())
        else {
            continue;
        };

        let mut raw_vals = Vec::new();
        for ev_type in [
            CALL_MEMBER_MSC3401_EVENT_TYPE,
            CALL_MEMBER_STABLE_EVENT_TYPE,
            RTC_MEMBER_EVENT_TYPE,
            MSC4143_RTC_MEMBER_EVENT_TYPE,
        ] {
            let Ok(raw_events) = room.get_state_events(StateEventType::from(ev_type)).await else {
                continue;
            };
            for raw_ev in raw_events {
                let RawAnySyncOrStrippedState::Sync(raw) = raw_ev else {
                    continue;
                };
                if let Ok(val) = serde_json::from_str::<serde_json::Value>(raw.json().get()) {
                    raw_vals.push(val);
                }
            }
        }

        let targets =
            collect_stale_self_call_member_targets(&raw_vals, user_id.as_str(), device_id.as_str());
        if targets.is_empty() {
            continue;
        }

        let mut retracted_any = false;
        for target in targets {
            if remaining_budget == 0 || *shutdown_rx.borrow() {
                break;
            }
            if active_local_call_room
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .is_some()
            {
                break;
            }
            remaining_budget -= 1;
            match tokio::time::timeout(
                Duration::from_secs(3),
                room.send_state_event_raw(&target.event_type, &target.state_key, empty_raw.clone()),
            )
            .await
            {
                Ok(Ok(_)) => {
                    retracted_any = true;
                    tracing::info!(
                        room_id = %room_id_str,
                        event_type = %target.event_type,
                        state_key = %target.state_key,
                        "Retracted stale self call.member zombie on startup/reconnect sweep"
                    );
                }
                Ok(Err(err)) => {
                    tracing::debug!(
                        ?err,
                        room_id = %room_id_str,
                        event_type = %target.event_type,
                        state_key = %target.state_key,
                        "Failed retracting stale self call.member zombie; skipping"
                    );
                }
                Err(_) => {
                    tracing::debug!(
                        room_id = %room_id_str,
                        event_type = %target.event_type,
                        "Timed out retracting stale self call.member zombie; skipping"
                    );
                }
            }
        }

        if retracted_any {
            let mut refreshed = collect_active_call_members(&room, maps).await;
            refreshed
                .retain(|m| !(m.user_id == user_id.as_str() && m.device_id == device_id.as_str()));
            let _ = evt_tx
                .send_async(BackendEvent::RoomCallMembersUpdated {
                    room_id: room_id_str,
                    members: refreshed,
                })
                .await;
        }
    }
}

/// Collects deduplicated `event_id`s of active (non-empty) MatrixRTC `call.member` state events
/// belonging to `target_user_id` from raw room state event JSON values.
fn collect_active_call_member_event_ids_for_user(
    raw_events: &[serde_json::Value],
    target_user_id: &str,
) -> Vec<String> {
    let target = target_user_id.trim();
    if target.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for val in raw_events {
        let state_key = val.get("state_key").and_then(|v| v.as_str()).unwrap_or("");
        if !call_member_state_key_belongs_to_user(state_key, target) {
            continue;
        }
        let Some(content) = val.get("content") else {
            continue;
        };
        if is_empty_call_member_content(content) {
            continue;
        }
        let Some(eid) = val
            .get("event_id")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        if seen.insert(eid.to_owned()) {
            out.push(eid.to_owned());
        }
    }
    out
}

/// Detects when a synced MatrixRTC `call.member` state event belonging to `local_user_id`
/// was redacted or overwritten with empty content `{}` by **another** user (`sender != local_user_id`).
/// Returns `Some((moderator_id, reason))`, or `None` for normal self-disconnect / self-redaction.
fn detect_external_call_member_removal(
    ev_json: &serde_json::Value,
    local_user_id: &str,
) -> Option<(String, Option<String>)> {
    let ev_type = ev_json.get("type").and_then(|v| v.as_str())?;
    if !is_call_member_state_event_type(ev_type) {
        return None;
    }
    let state_key = ev_json.get("state_key").and_then(|v| v.as_str())?;
    if !call_member_state_key_belongs_to_user(state_key, local_user_id) {
        return None;
    }
    if ev_json
        .get("content")
        .is_some_and(|c| !is_empty_call_member_content(c))
    {
        return None;
    }
    if let Some(rb) = ev_json
        .get("unsigned")
        .and_then(|u| u.get("redacted_because"))
    {
        let mod_id = rb
            .get("sender")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())?;
        if mod_id == local_user_id {
            return None;
        }
        let reason = rb
            .get("content")
            .and_then(|c| c.get("reason"))
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
        return Some((mod_id.to_owned(), reason));
    }
    let sender = ev_json
        .get("sender")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())?;
    if sender == local_user_id {
        return None;
    }
    Some((sender.to_owned(), None))
}

async fn find_call_member_state_key_by_event_id(room: &Room, event_id: &str) -> Option<String> {
    for ev_type in [
        CALL_MEMBER_MSC3401_EVENT_TYPE,
        CALL_MEMBER_STABLE_EVENT_TYPE,
        RTC_MEMBER_EVENT_TYPE,
        MSC4143_RTC_MEMBER_EVENT_TYPE,
    ] {
        let Ok(raw_events) = room.get_state_events(StateEventType::from(ev_type)).await else {
            continue;
        };
        for raw_ev in raw_events {
            let RawAnySyncOrStrippedState::Sync(raw) = raw_ev else {
                continue;
            };
            let Ok(val) = serde_json::from_str::<serde_json::Value>(raw.json().get()) else {
                continue;
            };
            if val.get("event_id").and_then(|v| v.as_str()) == Some(event_id) {
                return val
                    .get("state_key")
                    .and_then(|v| v.as_str())
                    .map(ToOwned::to_owned);
            }
        }
    }
    None
}

fn extract_room_call_power_levels_tuple(
    power_levels: &RoomPowerLevels,
    me: &UserId,
) -> (i64, i64, i64) {
    let local_power_level = user_power_level_to_i64(power_levels.for_user(me));
    let events_default = i64::from(power_levels.events_default);
    let call_member_level = power_levels
        .events
        .get(&TimelineEventType::from(CALL_MEMBER_STABLE_EVENT_TYPE))
        .or_else(|| {
            power_levels
                .events
                .get(&TimelineEventType::from(CALL_MEMBER_MSC3401_EVENT_TYPE))
        })
        .or_else(|| {
            power_levels
                .events
                .get(&TimelineEventType::from(RTC_MEMBER_EVENT_TYPE))
        })
        .map(|v| i64::from(*v))
        .unwrap_or_else(|| i64::from(power_levels.state_default));
    (local_power_level, events_default, call_member_level)
}

fn record_emitted_room_power_levels(
    maps: &Arc<StdMutex<SdkRuntimeMaps>>,
    room_id: &str,
    tuple: (i64, i64, i64),
) -> bool {
    let mut guard = lock_maps(maps);
    if guard.emitted_room_power_levels.get(room_id) == Some(&tuple) {
        return false;
    }
    if guard.emitted_room_power_levels.len() >= MAX_EMITTED_ROOM_POWER_LEVELS
        && !guard.emitted_room_power_levels.contains_key(room_id)
    {
        guard.emitted_room_power_levels.clear();
    }
    guard
        .emitted_room_power_levels
        .insert(room_id.to_owned(), tuple);
    true
}

fn is_room_call_membership_entry(entry: &serde_json::Map<String, serde_json::Value>) -> bool {
    if let Some(slot_id) = entry.get("slot_id").and_then(|v| v.as_str()) {
        return slot_id.eq_ignore_ascii_case(DEFAULT_MATRIX_RTC_SLOT_ID);
    }
    let Some(app) = entry.get("application").and_then(|v| v.as_str()) else {
        return false;
    };
    if app != "m.call" {
        return false;
    }
    match entry.get("scope").and_then(|v| v.as_str()) {
        Some("m.room") => true,
        Some(_) => false,
        None => match entry.get("call_id").and_then(|v| v.as_str()) {
            None | Some("") => true,
            Some(other) => other.eq_ignore_ascii_case(DEFAULT_MATRIX_RTC_SLOT_ID),
        },
    }
}

fn parse_call_member_entry_candidate(
    sender: &str,
    state_key: &str,
    origin_ts_ms: u64,
    entry: &serde_json::Map<String, serde_json::Value>,
    out: &mut Vec<ActiveCallMemberCandidate>,
) {
    let is_room_call = is_room_call_membership_entry(entry);
    let device_id = entry
        .get("device_id")
        .and_then(|v| v.as_str())
        .filter(|d| !d.trim().is_empty() && d.trim() == *d)
        .map(str::to_owned)
        .or_else(|| {
            entry
                .get("member")
                .and_then(|m| {
                    m.get("claimed_device_id")
                        .or_else(|| m.get("device_id"))
                        .and_then(|v| v.as_str())
                })
                .filter(|d| !d.trim().is_empty() && d.trim() == *d)
                .map(str::to_owned)
        })
        .or_else(|| parse_call_member_state_key_device_id(sender, state_key));
    let Some(device_id) = device_id else {
        return;
    };

    let client_created_ts_ms = entry.get("created_ts").and_then(json_u64_lenient);
    let effective_ts = if origin_ts_ms > 0 {
        origin_ts_ms
    } else {
        client_created_ts_ms.unwrap_or(0)
    };
    let raw_expires_ms = if let Some(exp) = entry.get("expires").and_then(json_u64_lenient) {
        exp
    } else if let Some(exp_ts) = entry.get("expires_ts").and_then(json_u64_lenient) {
        let expiry_base_ms = match (origin_ts_ms, client_created_ts_ms) {
            (o, Some(c)) if o > 0 && c > 0 => c.min(o),
            (o, _) if o > 0 => o,
            (_, Some(c)) => c,
            _ => 0,
        };
        exp_ts.saturating_sub(expiry_base_ms)
    } else {
        DEFAULT_CALL_MEMBER_EXPIRES_MS
    };
    let expires_at_ms =
        compute_call_member_expires_at_ms(origin_ts_ms, client_created_ts_ms, raw_expires_ms);
    let expires_ms = expires_at_ms.saturating_sub(effective_ts);

    out.push(ActiveCallMemberCandidate {
        sender: sender.to_owned(),
        device_id,
        is_room_call,
        origin_ts_ms,
        client_created_ts_ms,
        expires_ms,
    });
}

/// Parses both legacy `memberships` arrays and MSC4143 per-device `org.matrix.msc3401.call.member`,
/// `m.call.member`, `m.rtc.member`, and `org.matrix.msc4143.rtc.member` state event `content` JSON.
/// Empty `{}` content (leave events) emits zero candidates.
fn parse_call_member_state_event_candidates(
    sender: &str,
    state_key: &str,
    origin_ts_ms: u64,
    content: &serde_json::Value,
    out: &mut Vec<ActiveCallMemberCandidate>,
) {
    let Some(obj) = content.as_object() else {
        return;
    };
    if obj.is_empty() {
        return;
    }
    if let Some(memberships) = obj.get("memberships").and_then(|v| v.as_array()) {
        for item in memberships {
            if let Some(entry) = item.as_object() {
                parse_call_member_entry_candidate(sender, state_key, origin_ts_ms, entry, out);
            }
        }
        return;
    }
    parse_call_member_entry_candidate(sender, state_key, origin_ts_ms, obj, out);
}

async fn resolve_call_member_profile_from_room(
    room: &Room,
    maps: &Arc<StdMutex<SdkRuntimeMaps>>,
    user_id: &str,
) -> (Option<String>, Option<String>) {
    let mut display_name: Option<String> = None;
    let mut avatar_url: Option<String> = None;

    if let Ok(parsed_uid) = UserId::parse(user_id) {
        if let Ok(Some(member)) = room.get_member_no_sync(&parsed_uid).await {
            display_name = member
                .display_name()
                .map(str::trim)
                .filter(|s| !s.is_empty() && *s != user_id)
                .map(str::to_owned);
            avatar_url = member
                .avatar_url()
                .map(|u| u.as_str().trim().to_owned())
                .filter(|u| u.starts_with("mxc://"));
        }

        if display_name.is_none() || avatar_url.is_none() {
            let info = room.clone_info();
            if let Some(hero) = info.heroes().iter().find(|h| h.user_id == parsed_uid) {
                if display_name.is_none() {
                    display_name = hero
                        .display_name
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty() && *s != user_id)
                        .map(str::to_owned);
                }
                if avatar_url.is_none() {
                    avatar_url = hero
                        .avatar_url
                        .as_ref()
                        .map(|u| u.as_str().trim().to_owned())
                        .filter(|u| u.starts_with("mxc://"));
                }
            }
        }
    }

    if display_name.is_none() {
        display_name = lock_maps(maps)
            .display_name_cache
            .get(user_id)
            .map(|s| s.trim())
            .filter(|s| !s.is_empty() && *s != user_id)
            .map(str::to_owned);
    }

    if display_name.is_none() && room.is_direct().await.unwrap_or(false) {
        let is_peer = room
            .direct_targets()
            .into_iter()
            .any(|t| t.as_str() == user_id);
        if is_peer {
            if let Ok(room_name) = room.display_name().await {
                let candidate = room_name.to_string();
                let trimmed = candidate.trim();
                if !trimmed.is_empty() && trimmed != user_id && !trimmed.starts_with('!') {
                    display_name = Some(trimmed.to_owned());
                }
            }
        }
    }

    (display_name, avatar_url)
}

async fn collect_active_call_members(
    room: &Room,
    maps: &Arc<StdMutex<SdkRuntimeMaps>>,
) -> Vec<ActiveCallMember> {
    if room.state() != RoomState::Joined {
        return Vec::new();
    }
    let room_id_str = room.room_id().to_string();
    let mut candidates = Vec::new();
    let mut active_event_keys: Vec<(String, String)> = Vec::new();

    for ev_type in [
        CALL_MEMBER_MSC3401_EVENT_TYPE,
        CALL_MEMBER_STABLE_EVENT_TYPE,
        RTC_MEMBER_EVENT_TYPE,
        MSC4143_RTC_MEMBER_EVENT_TYPE,
    ] {
        let Ok(raw_events) = room.get_state_events(StateEventType::from(ev_type)).await else {
            continue;
        };
        for raw_ev in raw_events {
            let RawAnySyncOrStrippedState::Sync(raw) = raw_ev else {
                continue;
            };
            let Ok(val) = serde_json::from_str::<serde_json::Value>(raw.json().get()) else {
                continue;
            };
            let Some(sender) = val.get("sender").and_then(|v| v.as_str()) else {
                continue;
            };
            let state_key = val.get("state_key").and_then(|v| v.as_str()).unwrap_or("");
            let origin_ts_ms = val
                .get("origin_server_ts")
                .and_then(json_u64_lenient)
                .unwrap_or(0);
            let Some(content_val) = val.get("content") else {
                continue;
            };
            if !is_empty_call_member_content(content_val) {
                if let Some(event_id) = val.get("event_id").and_then(|v| v.as_str()) {
                    active_event_keys.push((event_id.to_owned(), state_key.to_owned()));
                }
            }
            parse_call_member_state_event_candidates(
                sender,
                state_key,
                origin_ts_ms,
                content_val,
                &mut candidates,
            );
        }
    }

    {
        let mut guard = lock_maps(maps);
        guard
            .known_call_member_events
            .retain(|(rid, _), _| rid != &room_id_str);
        if guard.known_call_member_events.len() + active_event_keys.len()
            > MAX_KNOWN_CALL_MEMBER_EVENTS
        {
            guard.known_call_member_events.clear();
        }
        for (event_id, state_key) in active_event_keys {
            guard
                .known_call_member_events
                .insert((room_id_str.clone(), event_id), state_key);
        }
    }

    let mut members = deduplicate_active_call_members(&candidates, current_unix_ms());
    if members.is_empty() {
        return members;
    }

    let mut resolved_profiles: HashMap<String, (Option<String>, Option<String>)> = HashMap::new();
    for member in &mut members {
        if !resolved_profiles.contains_key(&member.user_id) {
            let profile = resolve_call_member_profile_from_room(room, maps, &member.user_id).await;
            resolved_profiles.insert(member.user_id.clone(), profile);
        }
        if let Some((name, avatar)) = resolved_profiles.get(&member.user_id) {
            member.display_name = name.clone();
            member.avatar_url = avatar.clone();
        }
    }

    members
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ParsedCallNotification {
    event_id: String,
    sender: String,
    sender_device_id: Option<String>,
    notification_type: CallNotificationType,
    origin_ts_ms: u64,
    sender_ts_ms: Option<u64>,
    lifetime_ms: u64,
}

fn parse_incoming_call_notification_json(
    val: &serde_json::Value,
) -> Option<ParsedCallNotification> {
    let ev_type = val.get("type").and_then(|v| v.as_str())?;
    if ev_type != MSC4075_RTC_NOTIFICATION_EVENT_TYPE
        && ev_type != STABLE_RTC_NOTIFICATION_EVENT_TYPE
        && ev_type != LEGACY_CALL_NOTIFY_EVENT_TYPE
    {
        return None;
    }
    let event_id = val
        .get("event_id")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())?
        .to_owned();
    let sender = val
        .get("sender")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())?
        .to_owned();
    let origin_ts_ms = val
        .get("origin_server_ts")
        .and_then(|v| v.as_u64())
        .unwrap_or(0);
    let content = val.get("content")?.as_object()?;

    if ev_type == LEGACY_CALL_NOTIFY_EVENT_TYPE {
        if content.get("application").and_then(|v| v.as_str()) != Some("m.call") {
            return None;
        }
        let notify_type = match content
            .get("notify_type")
            .and_then(|v| v.as_str())
            .unwrap_or("ring")
        {
            "ring" => CallNotificationType::Ring,
            "notify" | "notification" => CallNotificationType::Notify,
            _ => return None,
        };
        let sender_device_id = content
            .get("device_id")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        return Some(ParsedCallNotification {
            event_id,
            sender,
            sender_device_id,
            notification_type: notify_type,
            origin_ts_ms,
            sender_ts_ms: None,
            lifetime_ms: INCOMING_CALL_DEFAULT_LIFETIME_MS,
        });
    }

    let notification_type = match content
        .get("notification_type")
        .and_then(|v| v.as_str())
        .unwrap_or("ring")
    {
        "ring" => CallNotificationType::Ring,
        "notification" | "notify" => CallNotificationType::Notify,
        _ => return None,
    };
    let sender_ts_ms = content.get("sender_ts").and_then(|v| v.as_u64());
    let lifetime_ms = content
        .get("lifetime")
        .and_then(|v| v.as_u64())
        .unwrap_or(INCOMING_CALL_DEFAULT_LIFETIME_MS);
    let sender_device_id = content
        .get("device_id")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);

    Some(ParsedCallNotification {
        event_id,
        sender,
        sender_device_id,
        notification_type,
        origin_ts_ms,
        sender_ts_ms,
        lifetime_ms,
    })
}

async fn emit_parsed_incoming_call_notification(
    room: Option<&Room>,
    parsed: ParsedCallNotification,
    maps: &Arc<StdMutex<SdkRuntimeMaps>>,
    evt_tx: &flume::Sender<BackendEvent>,
) {
    let Some(room) = room else {
        return;
    };
    if room.state() != RoomState::Joined {
        return;
    }
    let sender_display_name = if let Ok(uid) = UserId::parse(&parsed.sender) {
        resolve_member_display_name(Some(room), &uid, maps)
            .await
            .unwrap_or_else(|| format_display_label(None, &parsed.sender))
    } else {
        format_display_label(None, &parsed.sender)
    };
    let _ = evt_tx
        .send_async(BackendEvent::IncomingCallNotification {
            event_id: parsed.event_id,
            room_id: room.room_id().to_string(),
            sender: parsed.sender,
            sender_device_id: parsed.sender_device_id,
            sender_display_name,
            notification_type: parsed.notification_type,
            origin_ts_ms: parsed.origin_ts_ms,
            sender_ts_ms: parsed.sender_ts_ms,
            lifetime_ms: parsed.lifetime_ms,
            now_ms: current_unix_ms(),
        })
        .await;
}

/// Builds the MSC4310 `org.matrix.msc4310.rtc.decline` content referencing `notification_event_id`.
fn build_msc4310_decline_content(notification_event_id: &str) -> serde_json::Value {
    serde_json::json!({
        "m.relates_to": {
            "rel_type": "m.reference",
            "event_id": notification_event_id,
        }
    })
}

/// Builds a standard `m.room.message` (`msgtype: "m.notice"`) carrying structured `ratrix.call_summary`
/// metadata alongside a readable fallback body (`Call ended · MM:SS`).
fn build_call_summary_message_content(duration_secs: u64, caller_mxid: &str) -> serde_json::Value {
    let formatted = format_call_duration_mm_ss(duration_secs);
    serde_json::json!({
        "msgtype": "m.notice",
        "body": format!("Call ended · {formatted}"),
        RATRIX_CALL_SUMMARY_FIELD: {
            "status": "ended",
            "duration_secs": duration_secs,
            "caller_mxid": caller_mxid,
        }
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ParsedCallDecline {
    event_id: String,
    sender: String,
    notification_event_id: String,
    origin_ts_ms: u64,
}

fn parse_call_decline_json(val: &serde_json::Value) -> Option<ParsedCallDecline> {
    let ev_type = val.get("type").and_then(|v| v.as_str())?;
    if ev_type != MSC4310_RTC_DECLINE_EVENT_TYPE && ev_type != STABLE_RTC_DECLINE_EVENT_TYPE {
        return None;
    }
    let event_id = val
        .get("event_id")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())?
        .to_owned();
    let sender = val
        .get("sender")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())?
        .to_owned();
    let origin_ts_ms = val
        .get("origin_server_ts")
        .and_then(|v| v.as_u64())
        .unwrap_or(0);
    let relates = val.get("content")?.get("m.relates_to")?.as_object()?;
    if relates.get("rel_type").and_then(|v| v.as_str()) != Some("m.reference") {
        return None;
    }
    let notification_event_id = relates
        .get("event_id")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())?
        .to_owned();
    Some(ParsedCallDecline {
        event_id,
        sender,
        notification_event_id,
        origin_ts_ms,
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ParsedCallSummary {
    kind: CallNoticeKind,
    duration_secs: Option<u64>,
    caller_mxid: String,
}

fn parse_call_summary_from_json(val: &serde_json::Value) -> Option<ParsedCallSummary> {
    let content = val.get("content")?;
    let summary = content.get(RATRIX_CALL_SUMMARY_FIELD)?.as_object()?;
    let status = summary.get("status").and_then(|v| v.as_str())?;
    let kind = match status {
        "ended" => CallNoticeKind::Ended,
        "missed" => CallNoticeKind::Missed,
        "declined" => CallNoticeKind::Declined,
        "cancelled" => CallNoticeKind::Cancelled,
        _ => return None,
    };
    let duration_secs = summary.get("duration_secs").and_then(|v| v.as_u64());
    let caller_mxid = summary
        .get("caller_mxid")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| val.get("sender").and_then(|v| v.as_str()).map(str::trim))
        .unwrap_or("")
        .to_owned();
    Some(ParsedCallSummary {
        kind,
        duration_secs,
        caller_mxid,
    })
}

/// Extracts `origin_server_ts` when `val` is a non-empty call membership join state event
/// authored by `local_user_id` (used to avoid marking calls answered by the local user as missed).
fn extract_local_call_member_join_ts_ms(
    val: &serde_json::Value,
    local_user_id: Option<&str>,
) -> Option<u64> {
    let me = local_user_id?;
    let ev_type = val.get("type").and_then(|v| v.as_str())?;
    if !is_call_member_state_event_type(ev_type) {
        return None;
    }
    if val.get("sender").and_then(|v| v.as_str()) != Some(me) {
        return None;
    }
    let content = val.get("content")?.as_object()?;
    let has_active_membership = content
        .get("memberships")
        .and_then(|v| v.as_array())
        .is_some_and(|arr| !arr.is_empty())
        || (content.get("application").is_some() || content.get("slot_id").is_some());
    if !has_active_membership {
        return None;
    }
    val.get("origin_server_ts")
        .and_then(|v| v.as_u64())
        .filter(|&ts| ts > 0)
}

#[allow(clippy::too_many_arguments)]
fn synthesize_call_notices_from_history(
    room_id: &str,
    is_direct: bool,
    local_user_id: Option<&str>,
    existing_items: &[TimelineEventItem],
    notifications: &[ParsedCallNotification],
    declines: &BTreeMap<String, ParsedCallDecline>,
    local_call_join_timestamps_ms: &[u64],
    now_ms: u64,
    resolved_names: &HashMap<String, Option<String>>,
) -> Vec<TimelineEventItem> {
    // Strictly 1:1 DMs only: group rooms and Space voice channels NEVER synthesize call notices.
    if !is_direct {
        return Vec::new();
    }
    let mut out = Vec::new();
    let mut seen_notification_ids: HashSet<&str> = HashSet::new();
    for notif in notifications {
        if notif.origin_ts_ms == 0 || !seen_notification_ids.insert(notif.event_id.as_str()) {
            continue;
        }
        let already_referenced = existing_items.iter().any(|item| {
            matches!(
                &item.payload,
                TimelinePayload::SystemCallNotice {
                    notification_event_id: Some(eid),
                    ..
                } if eid == &notif.event_id
            )
        });
        if already_referenced {
            continue;
        }
        let expires_at = notif.origin_ts_ms.saturating_add(notif.lifetime_ms);
        if let Some(decline) = declines.get(&notif.event_id) {
            let ts_ms = decline.origin_ts_ms.max(notif.origin_ts_ms);
            let decliner_name = resolved_names.get(&decline.sender).cloned().flatten();
            out.push(build_call_notice_timeline_item(
                format!("{}:call", notif.event_id),
                room_id.to_owned(),
                decline.sender.clone(),
                decliner_name.clone(),
                ts_ms,
                CallNoticeKind::Declined,
                decline.sender.clone(),
                decliner_name,
                None,
                Some(notif.event_id.clone()),
            ));
            continue;
        }
        if now_ms < expires_at {
            continue;
        }
        // Never mark a call initiated by the local user as "Missed call".
        if local_user_id.is_some_and(|me| me == notif.sender) {
            continue;
        }
        // Never mark a call as missed if the local user joined/answered it during the ring window.
        let local_user_joined_call = local_call_join_timestamps_ms.iter().any(|&join_ts| {
            join_ts >= notif.origin_ts_ms.saturating_sub(5_000)
                && join_ts <= expires_at.saturating_add(30_000)
        });
        if local_user_joined_call {
            continue;
        }
        // Never mark a call as missed if a persisted Call ended (of any duration) or other
        // call notice already covers this notification's ring/call window.
        let covered_by_existing_notice = existing_items.iter().any(|item| match item.payload {
            TimelinePayload::SystemCallNotice {
                kind: CallNoticeKind::Ended,
                duration_secs,
                ..
            } => persisted_ended_covers_call_notice(
                item.timestamp_ms,
                duration_secs,
                notif.origin_ts_ms,
            ),
            TimelinePayload::SystemCallNotice { .. } => {
                item.timestamp_ms.abs_diff(notif.origin_ts_ms) <= 90_000
            }
            _ => false,
        });
        if covered_by_existing_notice {
            continue;
        }
        let caller_name = resolved_names.get(&notif.sender).cloned().flatten();
        out.push(build_call_notice_timeline_item(
            format!("{}:call", notif.event_id),
            room_id.to_owned(),
            notif.sender.clone(),
            caller_name.clone(),
            notif.origin_ts_ms,
            CallNoticeKind::Missed,
            notif.sender.clone(),
            caller_name,
            None,
            Some(notif.event_id.clone()),
        ));
    }
    out
}

async fn emit_parsed_call_decline(
    room: Option<&Room>,
    decline: ParsedCallDecline,
    maps: &Arc<StdMutex<SdkRuntimeMaps>>,
    evt_tx: &flume::Sender<BackendEvent>,
) {
    let Some(room) = room else {
        return;
    };
    if room.state() != RoomState::Joined {
        return;
    }
    let sender_display_name = if let Ok(uid) = UserId::parse(&decline.sender) {
        resolve_member_display_name(Some(room), &uid, maps)
            .await
            .unwrap_or_else(|| format_display_label(None, &decline.sender))
    } else {
        format_display_label(None, &decline.sender)
    };
    let _ = evt_tx
        .send_async(BackendEvent::IncomingCallDeclined {
            event_id: decline.event_id,
            room_id: room.room_id().to_string(),
            sender: decline.sender,
            sender_display_name,
            notification_event_id: decline.notification_event_id,
            origin_ts_ms: decline.origin_ts_ms,
        })
        .await;
}

async fn emit_encryption_status(client: &Client, evt_tx: &flume::Sender<BackendEvent>) {
    let cross_signing_ready = client
        .encryption()
        .cross_signing_status()
        .await
        .is_some_and(|st| st.is_complete());

    let own_device_verified = client
        .encryption()
        .get_own_device()
        .await
        .ok()
        .flatten()
        .is_some_and(|dev| {
            compute_own_device_verified(cross_signing_ready, dev.is_verified_with_cross_signing())
        });

    let _ = evt_tx
        .send_async(BackendEvent::EncryptionStatusChanged {
            cross_signing_ready,
            verified: own_device_verified,
        })
        .await;
}

async fn schedule_post_self_verification_refresh(
    client: &Client,
    maps: &Arc<StdMutex<SdkRuntimeMaps>>,
    evt_tx: &flume::Sender<BackendEvent>,
) {
    let snap = refresh_e2ee_status_and_devices(client, evt_tx, None, None).await;
    if snap.is_cross_signing_ready && snap.is_current_device_verified {
        download_room_keys_for_known_rooms(client, maps).await;
        return;
    }

    let client = client.clone();
    let maps_clone = Arc::clone(maps);
    let evt_tx = evt_tx.clone();
    let join = tokio::spawn(async move {
        for delay_ms in [1500_u64, 4000_u64] {
            tokio::time::sleep(Duration::from_millis(delay_ms)).await;
            let snap = refresh_e2ee_status_and_devices(&client, &evt_tx, None, None).await;
            if snap.is_cross_signing_ready && snap.is_current_device_verified {
                download_room_keys_for_known_rooms(&client, &maps_clone).await;
                break;
            }
        }
    });
    lock_maps(maps).watcher_aborts.push(join.abort_handle());
}

async fn track_verification_request(
    client: Client,
    req: VerificationRequest,
    initial_device_id: Option<String>,
    maps: Arc<StdMutex<SdkRuntimeMaps>>,
    evt_tx: flume::Sender<BackendEvent>,
) {
    let flow_id = req.flow_id().to_owned();
    let other_user_id = req.other_user_id().to_string();
    let is_self_verification = req.is_self_verification();
    let initiated_by_us = req.we_started();

    {
        let mut guard = lock_maps(&maps);
        if guard.ver_requests.contains_key(&flow_id) {
            return;
        }
        guard.ver_requests.insert(flow_id.clone(), req.clone());
    }

    tracing::info!(
        flow_id = %flow_id,
        is_self_verification,
        initiated_by_us,
        "Tracking interactive verification request (Requested)"
    );

    let _ = evt_tx
        .send_async(BackendEvent::ActiveVerificationUpdated {
            state: ActiveVerificationState {
                flow_id: flow_id.clone(),
                other_user_id: other_user_id.clone(),
                other_device_id: initial_device_id.clone(),
                is_self_verification,
                phase: VerificationPhase::Requested,
                emojis: Vec::new(),
                decimals: None,
            },
            initiated_by_us,
        })
        .await;

    let maps_for_abort = Arc::clone(&maps);
    let join = tokio::spawn(async move {
        let mut stream = req.changes();
        // Inspect current state first before awaiting incremental updates.
        let initial_state = req.state();
        handle_ver_req_state(
            &client,
            &req,
            initial_state,
            &flow_id,
            &other_user_id,
            &initial_device_id,
            is_self_verification,
            initiated_by_us,
            &maps,
            &evt_tx,
        )
        .await;

        while let Some(state) = stream.next().await {
            let terminal = matches!(
                state,
                VerificationRequestState::Transitioned { .. }
                    | VerificationRequestState::Done
                    | VerificationRequestState::Cancelled(_)
            );
            handle_ver_req_state(
                &client,
                &req,
                state,
                &flow_id,
                &other_user_id,
                &initial_device_id,
                is_self_verification,
                initiated_by_us,
                &maps,
                &evt_tx,
            )
            .await;
            if terminal {
                break;
            }
        }
    });
    lock_maps(&maps_for_abort)
        .watcher_aborts
        .push(join.abort_handle());
}

#[allow(clippy::too_many_arguments)]
async fn handle_ver_req_state(
    client: &Client,
    req: &VerificationRequest,
    state: VerificationRequestState,
    flow_id: &str,
    other_user_id: &str,
    initial_device_id: &Option<String>,
    is_self_verification: bool,
    initiated_by_us: bool,
    maps: &Arc<StdMutex<SdkRuntimeMaps>>,
    evt_tx: &flume::Sender<BackendEvent>,
) {
    match state {
        VerificationRequestState::Created { .. } | VerificationRequestState::Requested { .. } => {}
        VerificationRequestState::Ready {
            other_device_data, ..
        } => {
            let dev_id = Some(other_device_data.device_id().to_string());
            tracing::info!(
                flow_id = %flow_id,
                is_self_verification,
                initiated_by_us,
                other_device_id = ?dev_id,
                "Verification request Ready"
            );
            let _ = evt_tx
                .send_async(BackendEvent::ActiveVerificationUpdated {
                    state: ActiveVerificationState {
                        flow_id: flow_id.to_owned(),
                        other_user_id: other_user_id.to_owned(),
                        other_device_id: dev_id,
                        is_self_verification,
                        phase: VerificationPhase::Ready,
                        emojis: Vec::new(),
                        decimals: None,
                    },
                    initiated_by_us,
                })
                .await;

            // The initiator drives the transition from Ready -> SAS v1.
            if req.we_started() {
                match req.start_sas().await {
                    Ok(Some(sas)) => {
                        spawn_sas_watcher(
                            client.clone(),
                            sas,
                            flow_id.to_owned(),
                            Arc::clone(maps),
                            evt_tx.clone(),
                            true,
                        )
                        .await;
                    }
                    Ok(None) => {
                        tracing::debug!(
                            flow_id = %flow_id,
                            "start_sas returned None on Ready verification request"
                        );
                    }
                    Err(err) => {
                        tracing::warn!(
                            flow_id = %flow_id,
                            error = %err,
                            "Failed to start SAS verification on Ready request"
                        );
                    }
                }
            }
        }
        VerificationRequestState::Transitioned {
            verification: Verification::SasV1(sas),
        } => {
            let auto_accept = !sas.we_started() && sas.started_from_request();
            spawn_sas_watcher(
                client.clone(),
                sas,
                flow_id.to_owned(),
                Arc::clone(maps),
                evt_tx.clone(),
                auto_accept,
            )
            .await;
        }
        VerificationRequestState::Transitioned { .. } => {}
        VerificationRequestState::Done => {
            tracing::info!(
                flow_id = %flow_id,
                is_self_verification,
                initiated_by_us,
                "Verification request Done"
            );
            {
                let mut guard = lock_maps(maps);
                guard.ver_requests.remove(flow_id);
                guard.sas_verifications.remove(flow_id);
            }
            let _ = evt_tx
                .send_async(BackendEvent::ActiveVerificationUpdated {
                    state: ActiveVerificationState {
                        flow_id: flow_id.to_owned(),
                        other_user_id: other_user_id.to_owned(),
                        other_device_id: initial_device_id.clone(),
                        is_self_verification,
                        phase: VerificationPhase::Done,
                        emojis: Vec::new(),
                        decimals: None,
                    },
                    initiated_by_us,
                })
                .await;
            if is_self_verification {
                schedule_post_self_verification_refresh(client, maps, evt_tx).await;
            } else {
                let _ = refresh_e2ee_status_and_devices(client, evt_tx, None, None).await;
            }
        }
        VerificationRequestState::Cancelled(info) => {
            tracing::info!(
                flow_id = %flow_id,
                is_self_verification,
                reason = %info.reason(),
                "Verification request Cancelled"
            );
            {
                let mut guard = lock_maps(maps);
                guard.ver_requests.remove(flow_id);
                guard.sas_verifications.remove(flow_id);
            }
            let _ = evt_tx
                .send_async(BackendEvent::ActiveVerificationUpdated {
                    state: ActiveVerificationState {
                        flow_id: flow_id.to_owned(),
                        other_user_id: other_user_id.to_owned(),
                        other_device_id: initial_device_id.clone(),
                        is_self_verification,
                        phase: VerificationPhase::Cancelled {
                            reason: info.reason().to_owned(),
                        },
                        emojis: Vec::new(),
                        decimals: None,
                    },
                    initiated_by_us,
                })
                .await;
        }
    }
}

async fn spawn_sas_watcher(
    client: Client,
    sas: SasVerification,
    flow_id: String,
    maps: Arc<StdMutex<SdkRuntimeMaps>>,
    evt_tx: flume::Sender<BackendEvent>,
    auto_accept: bool,
) {
    {
        let mut guard = lock_maps(&maps);
        if guard.sas_verifications.contains_key(&flow_id) {
            return;
        }
        guard.sas_verifications.insert(flow_id.clone(), sas.clone());
    }

    let other_uid = sas.other_user_id().to_string();
    let other_dev = Some(sas.other_device().device_id().to_string());
    let is_self_verification = sas.is_self_verification();
    let initiated_by_us = sas.we_started();

    // Responder accepts the SAS start automatically only when it came from an already-accepted request.
    if auto_accept && !initiated_by_us {
        let _ = sas.accept().await;
    } else if !initiated_by_us {
        let _ = evt_tx
            .send_async(BackendEvent::ActiveVerificationUpdated {
                state: ActiveVerificationState {
                    flow_id: flow_id.clone(),
                    other_user_id: other_uid.clone(),
                    other_device_id: other_dev.clone(),
                    is_self_verification,
                    phase: VerificationPhase::Requested,
                    emojis: Vec::new(),
                    decimals: None,
                },
                initiated_by_us: false,
            })
            .await;
    }

    let maps_for_abort = Arc::clone(&maps);
    let join = tokio::spawn(async move {
        let mut stream = sas.changes();

        let initial = sas.state();
        handle_sas_state(
            &client,
            &sas,
            initial,
            &flow_id,
            &other_uid,
            &other_dev,
            is_self_verification,
            initiated_by_us,
            auto_accept,
            &maps,
            &evt_tx,
        )
        .await;

        while let Some(state) = stream.next().await {
            let done = matches!(state, SasState::Done { .. } | SasState::Cancelled(_));
            handle_sas_state(
                &client,
                &sas,
                state,
                &flow_id,
                &other_uid,
                &other_dev,
                is_self_verification,
                initiated_by_us,
                auto_accept,
                &maps,
                &evt_tx,
            )
            .await;
            if done {
                break;
            }
        }
    });
    lock_maps(&maps_for_abort)
        .watcher_aborts
        .push(join.abort_handle());
}

#[allow(clippy::too_many_arguments)]
async fn handle_sas_state(
    client: &Client,
    sas: &SasVerification,
    state: SasState,
    flow_id: &str,
    other_uid: &str,
    other_dev: &Option<String>,
    is_self_verification: bool,
    initiated_by_us: bool,
    auto_accept: bool,
    maps: &Arc<StdMutex<SdkRuntimeMaps>>,
    evt_tx: &flume::Sender<BackendEvent>,
) {
    match state {
        SasState::Started { .. } if auto_accept && !sas.we_started() => {
            let _ = sas.accept().await;
        }
        SasState::KeysExchanged { decimals, .. } => {
            let emojis: Vec<SasEmoji> = sas
                .emoji()
                .map(|arr| {
                    arr.into_iter()
                        .map(|em| SasEmoji {
                            symbol: em.symbol.to_owned(),
                            description: em.description.to_owned(),
                        })
                        .collect()
                })
                .unwrap_or_default();
            tracing::info!(
                flow_id = %flow_id,
                is_self_verification,
                emoji_count = emojis.len(),
                "SAS keys exchanged; emoji/decimal comparison ready"
            );
            let _ = evt_tx
                .send_async(BackendEvent::ActiveVerificationUpdated {
                    state: ActiveVerificationState {
                        flow_id: flow_id.to_owned(),
                        other_user_id: other_uid.to_owned(),
                        other_device_id: other_dev.clone(),
                        is_self_verification,
                        phase: VerificationPhase::Started,
                        emojis,
                        decimals: Some([decimals.0, decimals.1, decimals.2]),
                    },
                    initiated_by_us,
                })
                .await;
        }
        SasState::Confirmed => {
            let _ = evt_tx
                .send_async(BackendEvent::ActiveVerificationUpdated {
                    state: ActiveVerificationState {
                        flow_id: flow_id.to_owned(),
                        other_user_id: other_uid.to_owned(),
                        other_device_id: other_dev.clone(),
                        is_self_verification,
                        phase: VerificationPhase::Confirmed,
                        emojis: Vec::new(),
                        decimals: None,
                    },
                    initiated_by_us,
                })
                .await;
        }
        SasState::Done { .. } => {
            tracing::info!(
                flow_id = %flow_id,
                is_self_verification,
                initiated_by_us,
                "SAS verification Done"
            );
            {
                let mut guard = lock_maps(maps);
                guard.ver_requests.remove(flow_id);
                guard.sas_verifications.remove(flow_id);
            }
            let _ = evt_tx
                .send_async(BackendEvent::ActiveVerificationUpdated {
                    state: ActiveVerificationState {
                        flow_id: flow_id.to_owned(),
                        other_user_id: other_uid.to_owned(),
                        other_device_id: other_dev.clone(),
                        is_self_verification,
                        phase: VerificationPhase::Done,
                        emojis: Vec::new(),
                        decimals: None,
                    },
                    initiated_by_us,
                })
                .await;
            if is_self_verification {
                schedule_post_self_verification_refresh(client, maps, evt_tx).await;
            } else {
                let _ = refresh_e2ee_status_and_devices(client, evt_tx, None, None).await;
            }
        }
        SasState::Cancelled(info) => {
            tracing::info!(
                flow_id = %flow_id,
                is_self_verification,
                reason = %info.reason(),
                "SAS verification Cancelled"
            );
            {
                let mut guard = lock_maps(maps);
                guard.ver_requests.remove(flow_id);
                guard.sas_verifications.remove(flow_id);
            }
            let _ = evt_tx
                .send_async(BackendEvent::ActiveVerificationUpdated {
                    state: ActiveVerificationState {
                        flow_id: flow_id.to_owned(),
                        other_user_id: other_uid.to_owned(),
                        other_device_id: other_dev.clone(),
                        is_self_verification,
                        phase: VerificationPhase::Cancelled {
                            reason: info.reason().to_owned(),
                        },
                        emojis: Vec::new(),
                        decimals: None,
                    },
                    initiated_by_us,
                })
                .await;
        }
        SasState::Created { .. } | SasState::Started { .. } | SasState::Accepted { .. } => {}
    }
}

fn extract_replacement_body(
    msgtype: &MessageType,
) -> Option<(String, std::collections::BTreeMap<String, String>)> {
    match msgtype {
        MessageType::Text(t) => {
            let inline_emotes = t
                .formatted
                .as_ref()
                .filter(|f| f.format == MessageFormat::Html)
                .map(|f| extract_html_inline_emotes(&f.body))
                .unwrap_or_default();
            Some((t.body.clone(), inline_emotes))
        }
        MessageType::Notice(n) => {
            let inline_emotes = n
                .formatted
                .as_ref()
                .filter(|f| f.format == MessageFormat::Html)
                .map(|f| extract_html_inline_emotes(&f.body))
                .unwrap_or_default();
            Some((n.body.clone(), inline_emotes))
        }
        MessageType::Emote(e) => {
            let inline_emotes = e
                .formatted
                .as_ref()
                .filter(|f| f.format == MessageFormat::Html)
                .map(|f| extract_html_inline_emotes(&f.body))
                .unwrap_or_default();
            Some((format!("* {}", e.body), inline_emotes))
        }
        _ => None,
    }
}

fn upsert_reaction_group(groups: &mut Vec<crate::domain::ReactionGroup>, key: &str, sender: &str) {
    if let Some(group) = groups.iter_mut().find(|g| g.key == key) {
        group.senders.insert(sender.to_owned());
    } else {
        groups.push(crate::domain::ReactionGroup {
            key: key.to_owned(),
            senders: [sender.to_owned()].into_iter().collect(),
        });
    }
}

fn remove_reaction_from_groups(
    groups: &mut Vec<crate::domain::ReactionGroup>,
    key: &str,
    sender: &str,
) {
    if let Some(idx) = groups.iter().position(|g| g.key == key) {
        groups[idx].senders.remove(sender);
        if groups[idx].senders.is_empty() {
            groups.remove(idx);
        }
    }
}

fn extract_raw_encrypted_sender(raw: &Raw<OriginalSyncRoomEncryptedEvent>) -> Option<String> {
    let val: serde_json::Value = serde_json::from_str(raw.json().get()).ok()?;
    val.get("sender")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

fn utd_from_raw(
    room_id: &str,
    raw: Raw<OriginalSyncRoomEncryptedEvent>,
    sender_display_name: Option<String>,
    maps: &Arc<StdMutex<SdkRuntimeMaps>>,
) -> Option<TimelineEventItem> {
    let val: serde_json::Value = serde_json::from_str(raw.json().get()).ok()?;
    let event_id = val.get("event_id").and_then(|v| v.as_str())?.to_owned();
    let sender = val
        .get("sender")
        .and_then(|v| v.as_str())
        .unwrap_or("@unknown")
        .to_owned();
    let timestamp_ms = val
        .get("origin_server_ts")
        .and_then(|v| v.as_u64())
        .unwrap_or(0);
    let session_id = val
        .get("content")
        .and_then(|c| c.get("session_id"))
        .and_then(|s| s.as_str())
        .map(str::to_owned);

    let resolved_name = select_resolved_display_name(
        sender_display_name.as_deref(),
        None,
        lock_maps(maps)
            .display_name_cache
            .get(&sender)
            .map(String::as_str),
    );

    lock_maps(maps).record_utd(CachedUtdEvent {
        room_id: room_id.to_owned(),
        event_id: event_id.clone(),
        session_id: session_id.clone(),
        raw,
    });

    Some(TimelineEventItem {
        event_id,
        room_id: room_id.to_owned(),
        sender,
        sender_display_name: resolved_name,
        timestamp_ms,
        formatted_time: format_utc_hms(timestamp_ms),
        payload: TimelinePayload::UnableToDecrypt { session_id },
        in_reply_to: None,
        thread_root_id: None,
        thread_summary: None,
        reactions: Vec::new(),
        is_encrypted: true,
        delivery: DeliveryState::Sent,
        is_edited: false,
        latest_edit_ts_ms: None,
    })
}

async fn dispatch_decrypted_timeline_event(
    client: &Client,
    room_id: &str,
    tl_ev: &matrix_sdk::deserialized_responses::TimelineEvent,
    is_encrypted: bool,
    maps: &Arc<StdMutex<SdkRuntimeMaps>>,
    evt_tx: &flume::Sender<BackendEvent>,
) -> bool {
    match tl_ev.raw().deserialize() {
        Ok(AnySyncTimelineEvent::MessageLike(AnySyncMessageLikeEvent::RoomMessage(
            SyncRoomMessageEvent::Original(orig),
        ))) => {
            if let Some(Relation::Replacement(repl)) = &orig.content.relates_to {
                if let Some((new_body, inline_emotes)) =
                    extract_replacement_body(&repl.new_content.msgtype)
                {
                    let _ = evt_tx
                        .send_async(BackendEvent::MessageEdited {
                            room_id: room_id.to_owned(),
                            target_event_id: repl.event_id.to_string(),
                            edit_event_id: orig.event_id.to_string(),
                            sender: orig.sender.to_string(),
                            new_body,
                            inline_emotes,
                            edited_ts_ms: u64::from(orig.origin_server_ts.0),
                        })
                        .await;
                }
            } else {
                let room = RoomId::parse(room_id)
                    .ok()
                    .and_then(|rid| client.get_room(&rid));
                let sender_display_name =
                    resolve_member_display_name(room.as_ref(), &orig.sender, maps).await;
                let parsed_summary =
                    serde_json::from_str::<serde_json::Value>(tl_ev.raw().json().get())
                        .ok()
                        .and_then(|val| parse_call_summary_from_json(&val));
                if let Some(summary) = parsed_summary {
                    let is_dm = match room.as_ref() {
                        Some(r) => is_direct_dm_room(r).await,
                        None => false,
                    };
                    if is_dm {
                        let item = build_call_notice_timeline_item(
                            orig.event_id.to_string(),
                            room_id.to_owned(),
                            orig.sender.to_string(),
                            sender_display_name.clone(),
                            u64::from(orig.origin_server_ts.0),
                            summary.kind,
                            summary.caller_mxid,
                            sender_display_name,
                            summary.duration_secs,
                            None,
                        );
                        let _ = evt_tx
                            .send_async(BackendEvent::TimelineDiff {
                                room_id: room_id.to_owned(),
                                items: vec![item],
                                prepend_history: false,
                                has_more_back: None,
                            })
                            .await;
                    }
                } else if let Some(item) = convert_timeline_message(
                    room_id,
                    orig.event_id.as_str(),
                    orig.sender.as_str(),
                    sender_display_name,
                    u64::from(orig.origin_server_ts.0),
                    &orig.content,
                    is_encrypted,
                    maps,
                ) {
                    let _ = evt_tx
                        .send_async(BackendEvent::TimelineDiff {
                            room_id: room_id.to_owned(),
                            items: vec![item],
                            prepend_history: false,
                            has_more_back: None,
                        })
                        .await;
                }
            }
            true
        }
        Ok(AnySyncTimelineEvent::MessageLike(AnySyncMessageLikeEvent::Sticker(
            SyncStickerEvent::Original(orig),
        ))) => {
            let room = RoomId::parse(room_id)
                .ok()
                .and_then(|rid| client.get_room(&rid));
            let sender_display_name =
                resolve_member_display_name(room.as_ref(), &orig.sender, maps).await;
            if let Some(item) = convert_sticker_message(
                room_id,
                orig.event_id.as_str(),
                orig.sender.as_str(),
                sender_display_name,
                u64::from(orig.origin_server_ts.0),
                &orig.content,
                is_encrypted,
            ) {
                let _ = evt_tx
                    .send_async(BackendEvent::TimelineDiff {
                        room_id: room_id.to_owned(),
                        items: vec![item],
                        prepend_history: false,
                        has_more_back: None,
                    })
                    .await;
            }
            true
        }
        Ok(AnySyncTimelineEvent::MessageLike(AnySyncMessageLikeEvent::Reaction(
            SyncReactionEvent::Original(orig),
        ))) => {
            let target_id = orig.content.relates_to.event_id.to_string();
            let key = orig.content.relates_to.key.clone();
            let sender = orig.sender.to_string();
            {
                let mut guard = lock_maps(maps);
                guard.reaction_by_event_id.insert(
                    (room_id.to_owned(), orig.event_id.to_string()),
                    (target_id.clone(), sender.clone(), key.clone()),
                );
                if client.user_id().is_some_and(|me| me == orig.sender) {
                    guard.own_reactions.insert(
                        (room_id.to_owned(), target_id.clone(), key.clone()),
                        orig.event_id.clone(),
                    );
                }
            }
            let _ = evt_tx
                .send_async(BackendEvent::ReactionUpserted {
                    room_id: room_id.to_owned(),
                    target_event_id: target_id,
                    sender,
                    key,
                })
                .await;
            true
        }
        Ok(AnySyncTimelineEvent::MessageLike(AnySyncMessageLikeEvent::RoomEncrypted(_))) => false,
        Ok(_) => {
            if let Ok(val) = serde_json::from_str::<serde_json::Value>(tl_ev.raw().json().get()) {
                let room = RoomId::parse(room_id)
                    .ok()
                    .and_then(|rid| client.get_room(&rid));
                if let Some(parsed) = parse_incoming_call_notification_json(&val) {
                    emit_parsed_incoming_call_notification(room.as_ref(), parsed, maps, evt_tx)
                        .await;
                } else if let Some(decline) = parse_call_decline_json(&val) {
                    emit_parsed_call_decline(room.as_ref(), decline, maps, evt_tx).await;
                }
            }
            true
        }
        Err(_) => false,
    }
}

/// Sniffs pixel `(width, height)` for PNG, GIF, JPEG, and WebP headers without external deps.
/// Normalizes MSC3245 `0..=1024` integer waveform samples into `[0.0, 1.0]` for `matrix-sdk`.
fn normalize_msc3245_waveform_to_unit(waveform: &[u16]) -> Vec<f32> {
    waveform
        .iter()
        .map(|&sample| f32::from(sample.min(1024)) / 1024.0)
        .collect()
}

fn sniff_image_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    // PNG: 8-byte signature + IHDR chunk (length, "IHDR", width u32 BE, height u32 BE)
    if bytes.len() >= 24 && bytes.starts_with(b"\x89PNG\r\n\x1a\n") && &bytes[12..16] == b"IHDR" {
        let w = u32::from_be_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);
        let h = u32::from_be_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]);
        if w > 0 && h > 0 {
            return Some((w, h));
        }
    }
    // GIF87a / GIF89a
    if bytes.len() >= 10 && (bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a")) {
        let w = u32::from(u16::from_le_bytes([bytes[6], bytes[7]]));
        let h = u32::from(u16::from_le_bytes([bytes[8], bytes[9]]));
        if w > 0 && h > 0 {
            return Some((w, h));
        }
    }
    // WebP (RIFF....WEBPVP8 / VP8L / VP8X)
    if bytes.len() >= 30 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        if &bytes[12..16] == b"VP8X" {
            let w = 1
                + (u32::from(bytes[24])
                    | (u32::from(bytes[25]) << 8)
                    | (u32::from(bytes[26]) << 16));
            let h = 1
                + (u32::from(bytes[27])
                    | (u32::from(bytes[28]) << 8)
                    | (u32::from(bytes[29]) << 16));
            return Some((w, h));
        }
        if &bytes[12..16] == b"VP8 " && bytes.len() >= 30 {
            let w = u32::from(u16::from_le_bytes([bytes[26], bytes[27]]) & 0x3FFF);
            let h = u32::from(u16::from_le_bytes([bytes[28], bytes[29]]) & 0x3FFF);
            if w > 0 && h > 0 {
                return Some((w, h));
            }
        }
    }
    // JPEG SOFn marker scan
    if bytes.len() >= 4 && bytes[0] == 0xFF && bytes[1] == 0xD8 {
        let mut idx = 2usize;
        while idx + 4 < bytes.len() {
            if bytes[idx] != 0xFF {
                idx += 1;
                continue;
            }
            while idx < bytes.len() && bytes[idx] == 0xFF {
                idx += 1;
            }
            if idx >= bytes.len() {
                break;
            }
            let marker = bytes[idx];
            idx += 1;
            if marker == 0xD9 || marker == 0xDA {
                break;
            }
            if marker == 0x01 || (0xD0..=0xD7).contains(&marker) {
                continue;
            }
            if idx + 2 > bytes.len() {
                break;
            }
            let seg_len = usize::from(u16::from_be_bytes([bytes[idx], bytes[idx + 1]]));
            if seg_len < 2 || idx + seg_len > bytes.len() {
                break;
            }
            let is_sof = matches!(
                marker,
                0xC0..=0xC3 | 0xC5..=0xC7 | 0xC9..=0xCB | 0xCD..=0xCF
            );
            if is_sof && seg_len >= 7 {
                let h = u32::from(u16::from_be_bytes([bytes[idx + 3], bytes[idx + 4]]));
                let w = u32::from(u16::from_be_bytes([bytes[idx + 5], bytes[idx + 6]]));
                if w > 0 && h > 0 {
                    return Some((w, h));
                }
            }
            idx += seg_len;
        }
    }
    None
}

fn select_resolved_display_name(
    member_name: Option<&str>,
    hero_name: Option<&str>,
    cached_name: Option<&str>,
) -> Option<String> {
    [member_name, hero_name, cached_name]
        .into_iter()
        .flatten()
        .map(str::trim)
        .find(|s| !s.is_empty())
        .map(str::to_owned)
}

async fn resolve_member_display_name(
    room: Option<&Room>,
    sender: &UserId,
    maps: &Arc<StdMutex<SdkRuntimeMaps>>,
) -> Option<String> {
    let room_key = room.map(|r| r.room_id().as_str()).unwrap_or("").to_owned();
    let now = Instant::now();
    if let Some(cached) =
        lock_maps(maps).get_cached_member_display_name(&room_key, sender.as_str(), now)
    {
        return cached;
    }

    let member_name = if let Some(room) = room {
        room.get_member_no_sync(sender)
            .await
            .ok()
            .flatten()
            .and_then(|member| {
                member
                    .display_name()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
            })
    } else {
        None
    };

    let hero_name = if member_name.is_none() {
        room.and_then(|r| {
            r.clone_info()
                .heroes()
                .iter()
                .find(|h| h.user_id == sender)
                .and_then(|h| {
                    h.display_name
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned)
                })
        })
    } else {
        None
    };

    let cached_name = if member_name.is_none() && hero_name.is_none() {
        lock_maps(maps)
            .display_name_cache
            .get(sender.as_str())
            .cloned()
    } else {
        None
    };

    let resolved = select_resolved_display_name(
        member_name.as_deref(),
        hero_name.as_deref(),
        cached_name.as_deref(),
    );

    lock_maps(maps).record_member_display_name(&room_key, sender.as_str(), resolved.clone(), now);

    resolved
}

async fn resolve_member_display_name_cached(
    room: Option<&Room>,
    sender: &UserId,
    cache: &mut HashMap<OwnedUserId, Option<String>>,
    maps: &Arc<StdMutex<SdkRuntimeMaps>>,
) -> Option<String> {
    if let Some(cached) = cache.get(sender) {
        return cached.clone();
    }
    let resolved = resolve_member_display_name(room, sender, maps).await;
    cache.insert(sender.to_owned(), resolved.clone());
    resolved
}

#[allow(clippy::too_many_arguments)]
fn convert_timeline_message(
    room_id: &str,
    event_id: &str,
    sender: &str,
    sender_display_name: Option<String>,
    timestamp_ms: u64,
    content: &RoomMessageEventContent,
    is_encrypted: bool,
    maps: &Arc<StdMutex<SdkRuntimeMaps>>,
) -> Option<TimelineEventItem> {
    let mut in_reply_to = None;
    let mut thread_root_id = None;

    match &content.relates_to {
        Some(Relation::Reply(reply_rel)) => {
            in_reply_to = Some(ReplyPreview {
                target_event_id: reply_rel.in_reply_to.event_id.to_string(),
                sender: None,
                sender_display_name: None,
                snippet: String::new(),
            });
        }
        Some(Relation::Thread(thread)) => {
            thread_root_id = Some(thread.event_id.to_string());
            if !thread.is_falling_back {
                if let Some(ref reply_rel) = thread.in_reply_to {
                    in_reply_to = Some(ReplyPreview {
                        target_event_id: reply_rel.event_id.to_string(),
                        sender: None,
                        sender_display_name: None,
                        snippet: String::new(),
                    });
                }
            }
        }
        _ => {}
    }

    let payload = match &content.msgtype {
        MessageType::Text(t) => {
            let inline_emotes = t
                .formatted
                .as_ref()
                .filter(|f| f.format == MessageFormat::Html)
                .map(|f| extract_html_inline_emotes(&f.body))
                .unwrap_or_default();
            let clean_body = if in_reply_to.is_some() {
                strip_matrix_reply_fallback(&t.body).to_owned()
            } else {
                t.body.clone()
            };
            TimelinePayload::Text {
                body: clean_body,
                inline_emotes,
            }
        }
        MessageType::Notice(n) => {
            let inline_emotes = n
                .formatted
                .as_ref()
                .filter(|f| f.format == MessageFormat::Html)
                .map(|f| extract_html_inline_emotes(&f.body))
                .unwrap_or_default();
            let clean_body = if in_reply_to.is_some() {
                strip_matrix_reply_fallback(&n.body).to_owned()
            } else {
                n.body.clone()
            };
            TimelinePayload::Text {
                body: clean_body,
                inline_emotes,
            }
        }
        MessageType::Emote(e) => {
            let inline_emotes = e
                .formatted
                .as_ref()
                .filter(|f| f.format == MessageFormat::Html)
                .map(|f| extract_html_inline_emotes(&f.body))
                .unwrap_or_default();
            let clean = if in_reply_to.is_some() {
                strip_matrix_reply_fallback(&e.body)
            } else {
                e.body.as_str()
            };
            TimelinePayload::Text {
                body: format!("* {clean}"),
                inline_emotes,
            }
        }
        MessageType::File(f) => {
            let mime_str = f
                .info
                .as_ref()
                .and_then(|i| i.mimetype.clone())
                .unwrap_or_else(|| "application/octet-stream".to_owned());
            let size_bytes = f.info.as_ref().and_then(|i| i.size.map(u64::from));
            cache_attachment_source(
                maps,
                room_id,
                event_id,
                f.filename().to_owned(),
                mime_str,
                size_bytes,
                None,
                None,
                f.source(),
            )
        }
        MessageType::Image(i) => {
            let mime_str = i
                .info
                .as_ref()
                .and_then(|inf| inf.mimetype.clone())
                .unwrap_or_else(|| "image/png".to_owned());
            let size_bytes = i.info.as_ref().and_then(|inf| inf.size.map(u64::from));
            let width = i
                .info
                .as_ref()
                .and_then(|inf| inf.width)
                .and_then(|u| u32::try_from(u64::from(u)).ok());
            let height = i
                .info
                .as_ref()
                .and_then(|inf| inf.height)
                .and_then(|u| u32::try_from(u64::from(u)).ok());
            cache_attachment_source(
                maps,
                room_id,
                event_id,
                i.filename().to_owned(),
                mime_str,
                size_bytes,
                width,
                height,
                i.source(),
            )
        }
        MessageType::Audio(a) => {
            let mime_str = a
                .info
                .as_ref()
                .and_then(|inf| inf.mimetype.clone())
                .unwrap_or_else(|| "audio/ogg".to_owned());
            let size_bytes = a.info.as_ref().and_then(|inf| inf.size.map(u64::from));
            cache_attachment_source(
                maps,
                room_id,
                event_id,
                a.filename().to_owned(),
                mime_str,
                size_bytes,
                None,
                None,
                a.source(),
            )
        }
        MessageType::Video(v) => {
            let mime_str = v
                .info
                .as_ref()
                .and_then(|inf| inf.mimetype.clone())
                .unwrap_or_else(|| "video/mp4".to_owned());
            let size_bytes = v.info.as_ref().and_then(|inf| inf.size.map(u64::from));
            cache_attachment_source(
                maps,
                room_id,
                event_id,
                v.filename().to_owned(),
                mime_str,
                size_bytes,
                None,
                None,
                v.source(),
            )
        }
        _ => return None,
    };

    Some(TimelineEventItem {
        event_id: event_id.to_owned(),
        room_id: room_id.to_owned(),
        sender: sender.to_owned(),
        sender_display_name,
        timestamp_ms,
        formatted_time: format_utc_hms(timestamp_ms),
        payload,
        in_reply_to,
        thread_root_id,
        thread_summary: None,
        reactions: Vec::new(),
        is_encrypted,
        delivery: DeliveryState::Sent,
        is_edited: false,
        latest_edit_ts_ms: None,
    })
}

#[allow(clippy::too_many_arguments)]
fn cache_attachment_source(
    maps: &Arc<StdMutex<SdkRuntimeMaps>>,
    room_id: &str,
    event_id: &str,
    filename: String,
    mime_type: String,
    size_bytes: Option<u64>,
    width: Option<u32>,
    height: Option<u32>,
    source: Option<MediaSource>,
) -> TimelinePayload {
    let media_encrypted = matches!(&source, Some(MediaSource::Encrypted(_)));
    if let Some(src) = source {
        let mut guard = lock_maps(maps);
        guard.record_media_source(
            room_id.to_owned(),
            event_id.to_owned(),
            CachedMediaEntry {
                filename: filename.clone(),
                mime_type: mime_type.clone(),
                source: src,
            },
        );
    }

    TimelinePayload::Attachment(AttachmentMeta {
        filename,
        mime_type,
        size_bytes,
        is_encrypted: media_encrypted,
        width,
        height,
    })
}

fn format_utc_hms(timestamp_ms: u64) -> String {
    let total_secs = timestamp_ms / 1000;
    let hours = (total_secs / 3600) % 24;
    let mins = (total_secs / 60) % 60;
    let secs = total_secs % 60;
    format!("{hours:02}:{mins:02}:{secs:02}")
}

fn convert_sticker_message(
    room_id: &str,
    event_id: &str,
    sender: &str,
    sender_display_name: Option<String>,
    timestamp_ms: u64,
    content: &StickerEventContent,
    is_encrypted: bool,
) -> Option<TimelineEventItem> {
    let mxc_uri = match &content.source {
        StickerMediaSource::Plain(uri) => uri.to_string(),
        #[allow(unreachable_patterns)]
        _ => return None,
    };
    if validate_mxc_uri(&mxc_uri).is_err() {
        return None;
    }

    let mut thread_root_id = None;
    let mut in_reply_to = None;
    if let Some(relates) = &content.relates_to {
        match relates {
            Relation::Thread(thread) => {
                thread_root_id = Some(thread.event_id.to_string());
                if !thread.is_falling_back {
                    if let Some(ref reply_rel) = thread.in_reply_to {
                        in_reply_to = Some(ReplyPreview {
                            target_event_id: reply_rel.event_id.to_string(),
                            sender: None,
                            sender_display_name: None,
                            snippet: String::new(),
                        });
                    }
                }
            }
            Relation::Reply(reply_rel) => {
                in_reply_to = Some(ReplyPreview {
                    target_event_id: reply_rel.in_reply_to.event_id.to_string(),
                    sender: None,
                    sender_display_name: None,
                    snippet: String::new(),
                });
            }
            _ => {}
        }
    }

    let mime_type = content
        .info
        .mimetype
        .clone()
        .unwrap_or_else(|| "image/png".to_owned());
    let width = content
        .info
        .width
        .and_then(|u| u32::try_from(u64::from(u)).ok());
    let height = content
        .info
        .height
        .and_then(|u| u32::try_from(u64::from(u)).ok());

    Some(TimelineEventItem {
        event_id: event_id.to_owned(),
        room_id: room_id.to_owned(),
        sender: sender.to_owned(),
        sender_display_name,
        timestamp_ms,
        formatted_time: format_utc_hms(timestamp_ms),
        payload: TimelinePayload::Sticker(StickerMeta {
            body: content.body.clone(),
            mxc_uri,
            mime_type,
            width,
            height,
        }),
        in_reply_to,
        thread_root_id,
        thread_summary: None,
        reactions: Vec::new(),
        is_encrypted,
        delivery: DeliveryState::Sent,
        is_edited: false,
        latest_edit_ts_ms: None,
    })
}

async fn emit_initial_image_packs(
    client: &Client,
    maps: &Arc<StdMutex<SdkRuntimeMaps>>,
    evt_tx: &flume::Sender<BackendEvent>,
) {
    let rooms_to_scan: Vec<Room> = {
        let mut guard = lock_maps(maps);
        client
            .rooms()
            .into_iter()
            .filter(|r| {
                r.state() == RoomState::Joined
                    && guard.synced_pack_rooms.insert(r.room_id().to_string())
            })
            .collect()
    };

    for room in rooms_to_scan {
        let room_id = room.room_id().to_string();
        for ev_type in [
            StateEventType::from("m.room.image_pack"),
            StateEventType::from("im.ponies.room_emotes"),
        ] {
            if let Ok(raw_events) = room.get_state_events(ev_type).await {
                for raw in raw_events {
                    let val_res = match &raw {
                        RawAnySyncOrStrippedState::Sync(r) => {
                            serde_json::from_str::<serde_json::Value>(r.json().get())
                        }
                        RawAnySyncOrStrippedState::Stripped(r) => {
                            serde_json::from_str::<serde_json::Value>(r.json().get())
                        }
                    };
                    if let Ok(val) = val_res {
                        let state_key = val
                            .get("state_key")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_owned();
                        let content = val
                            .get("content")
                            .cloned()
                            .unwrap_or_else(|| serde_json::json!({}));
                        let pack = parse_image_pack_json(state_key.clone(), &content);
                        let _ = evt_tx
                            .send_async(BackendEvent::RoomImagePackUpdated {
                                room_id: room_id.clone(),
                                state_key,
                                pack,
                            })
                            .await;
                    }
                }
            }
        }

        if let Ok(raw_events) = room
            .get_state_events(StateEventType::from(ROOM_SOUNDBOARD_EVENT_TYPE))
            .await
        {
            for raw in raw_events {
                let val_res = match &raw {
                    RawAnySyncOrStrippedState::Sync(r) => {
                        serde_json::from_str::<serde_json::Value>(r.json().get())
                    }
                    RawAnySyncOrStrippedState::Stripped(r) => {
                        serde_json::from_str::<serde_json::Value>(r.json().get())
                    }
                };
                if let Ok(val) = val_res {
                    let state_key = val
                        .get("state_key")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_owned();
                    let content = val
                        .get("content")
                        .cloned()
                        .unwrap_or_else(|| serde_json::json!({}));
                    let pack = parse_soundboard_pack_json(state_key.clone(), &content);
                    let _ = evt_tx
                        .send_async(BackendEvent::RoomSoundboardUpdated {
                            room_id: room_id.clone(),
                            state_key,
                            pack,
                        })
                        .await;
                }
            }
        }
    }

    let should_scan_account = {
        let mut guard = lock_maps(maps);
        if guard.synced_account_packs {
            false
        } else {
            guard.synced_account_packs = true;
            true
        }
    };

    if should_scan_account {
        for raw_type in [
            "m.image_pack",
            "im.ponies.user_emotes",
            "m.image_pack.rooms",
            ACCOUNT_SOUNDBOARD_ROOMS_EVENT_TYPE,
            RATRIX_PRESENCE_EVENT_TYPE,
        ] {
            let ev_type = GlobalAccountDataEventType::from(raw_type);
            if let Ok(Some(raw_content)) = client.account().account_data_raw(ev_type).await {
                if let Ok(content) =
                    serde_json::from_str::<serde_json::Value>(raw_content.json().get())
                {
                    emit_account_pack_content(raw_type, &content, evt_tx).await;
                }
            }
        }
    }
}

async fn emit_account_pack_from_json(
    ev_val: &serde_json::Value,
    evt_tx: &flume::Sender<BackendEvent>,
) {
    let Some(ev_type) = ev_val.get("type").and_then(|v| v.as_str()) else {
        return;
    };
    let Some(content) = ev_val.get("content") else {
        return;
    };
    emit_account_pack_content(ev_type, content, evt_tx).await;
}

async fn emit_account_pack_content(
    ev_type: &str,
    content: &serde_json::Value,
    evt_tx: &flume::Sender<BackendEvent>,
) {
    match ev_type {
        "m.image_pack" | "im.ponies.user_emotes" => {
            let pack = parse_image_pack_json(ev_type.to_owned(), content);
            let _ = evt_tx
                .send_async(BackendEvent::AccountImagePackUpdated {
                    state_key: ev_type.to_owned(),
                    pack,
                })
                .await;
        }
        "m.image_pack.rooms" => {
            let parsed = parse_account_pack_rooms_json(content);
            let _ = evt_tx
                .send_async(BackendEvent::AccountPackRoomsUpdated(parsed))
                .await;
        }
        ACCOUNT_SOUNDBOARD_ROOMS_EVENT_TYPE => {
            let parsed = parse_account_soundboard_rooms_json(content);
            let _ = evt_tx
                .send_async(BackendEvent::AccountSoundboardRoomsUpdated(parsed))
                .await;
        }
        RATRIX_PRESENCE_EVENT_TYPE => {
            if let Some(status) = parse_ratrix_presence_json(content) {
                let _ = evt_tx
                    .send_async(BackendEvent::UserStatusAccountDataLoaded { status })
                    .await;
            }
        }
        _ => {}
    }
}

#[cfg(test)]
fn build_mxc_download_url(
    homeserver: &Url,
    mxc_uri: &MxcUri,
    use_auth: bool,
) -> Result<Url, BackendError> {
    let (server_name, media_id) = mxc_uri
        .parts()
        .map_err(|e| BackendError::InvalidInput(format!("invalid mxc URI: {e}")))?;
    let mut url = homeserver.clone();
    url.set_query(None);
    url.set_fragment(None);
    {
        let mut segs = url
            .path_segments_mut()
            .map_err(|_| BackendError::Protocol("homeserver URL cannot be a base".to_owned()))?;
        segs.pop_if_empty();
        if use_auth {
            segs.extend([
                "_matrix",
                "client",
                "v1",
                "media",
                "download",
                server_name.as_str(),
                media_id,
            ]);
        } else {
            segs.extend([
                "_matrix",
                "media",
                "v3",
                "download",
                server_name.as_str(),
                media_id,
            ]);
        }
    }
    Ok(url)
}

#[cfg(test)]
async fn read_bounded_response_bytes(
    mut resp: matrix_sdk::reqwest::Response,
    max_bytes: usize,
) -> Result<Vec<u8>, BackendError> {
    let status = resp.status();
    if !status.is_success() {
        return Err(BackendError::Protocol(format!(
            "upstream media server returned HTTP {}",
            status.as_u16()
        )));
    }
    if let Some(declared_len) = resp.content_length() {
        if declared_len > max_bytes as u64 {
            return Err(BackendError::InvalidInput(format!(
                "public media Content-Length ({declared_len} bytes) exceeds {max_bytes} byte cap"
            )));
        }
    }
    let initial_cap = resp
        .content_length()
        .and_then(|n| usize::try_from(n).ok())
        .unwrap_or(0)
        .min(max_bytes)
        .min(64 * 1024);
    let mut buf = Vec::with_capacity(initial_cap);
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|e| BackendError::Protocol(format!("media stream error: {e}")))?
    {
        if buf.len().saturating_add(chunk.len()) > max_bytes {
            return Err(BackendError::InvalidInput(format!(
                "public media stream exceeds {max_bytes} byte cap"
            )));
        }
        buf.extend_from_slice(&chunk);
    }
    Ok(buf)
}

async fn stream_bounded_mxc_download(
    client: &Client,
    mxc_uri: &MxcUri,
    max_bytes: usize,
) -> Result<Vec<u8>, BackendError> {
    let request = MediaRequestParameters {
        source: MediaSource::Plain(mxc_uri.to_owned()),
        format: MediaFormat::File,
    };
    let bytes = tokio::time::timeout(
        Duration::from_secs(PUBLIC_MEDIA_DOWNLOAD_TIMEOUT_SECS),
        client.media().get_media_content(&request, true),
    )
    .await
    .map_err(|_| BackendError::Protocol("public media request timed out".to_owned()))?
    .map_err(|e| BackendError::Protocol(format!("public media request failed: {e}")))?;
    if bytes.len() > max_bytes {
        return Err(BackendError::InvalidInput(format!(
            "Downloaded media exceeds maximum allowed size ({max_bytes} bytes)"
        )));
    }
    Ok(bytes)
}

fn sniff_media_mime(bytes: &[u8]) -> &'static str {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        "image/png"
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        "image/gif"
    } else if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        "image/webp"
    } else if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        "image/jpeg"
    } else if let Some(audio_mime) = sniff_audio_mime(bytes) {
        audio_mime
    } else {
        "application/octet-stream"
    }
}

/// Converts `ruma`'s `UserPowerLevel` into a plain `i64` for `RoomMembersSnapshot`.
fn user_power_level_to_i64(level: UserPowerLevel) -> i64 {
    match level {
        UserPowerLevel::Infinite => i64::MAX,
        UserPowerLevel::Int(v) => i64::from(v),
        _ => 0,
    }
}

fn parse_room_and_user_ids(
    room_id: &str,
    user_id: &str,
) -> Result<(OwnedRoomId, OwnedUserId), BackendError> {
    let trimmed_room = room_id.trim();
    if trimmed_room.is_empty() {
        return Err(BackendError::InvalidInput(
            "room_id cannot be empty".to_owned(),
        ));
    }
    let normalized_user = validate_matrix_user_id(user_id).map_err(BackendError::InvalidInput)?;
    let parsed_room = RoomId::parse(trimmed_room).map_err(|e| {
        BackendError::InvalidInput(format!("invalid room_id `{trimmed_room}`: {e}"))
    })?;
    let parsed_user = UserId::parse(&normalized_user).map_err(|e| {
        BackendError::InvalidInput(format!("invalid user_id `{normalized_user}`: {e}"))
    })?;
    Ok((parsed_room, parsed_user))
}

fn normalize_optional_reason(reason: Option<String>) -> Option<String> {
    reason.and_then(|r| {
        let trimmed = r.trim();
        (!trimmed.is_empty()).then(|| trimmed.to_owned())
    })
}

/// Builds a `power_level_content_override` granting PL 0 for MatrixRTC `call.member` state events
/// while preserving all standard Matrix room governance event power levels.
fn build_matrix_rtc_power_level_override(
) -> Result<Raw<RoomPowerLevelsContentOverride>, BackendError> {
    let val = serde_json::json!({
        "events": {
            "m.room.name": 50,
            "m.room.power_levels": 100,
            "m.room.history_visibility": 100,
            "m.room.canonical_alias": 50,
            "m.room.avatar": 50,
            "m.room.tombstone": 100,
            "m.room.server_acl": 100,
            "m.room.encryption": 100,
            "org.matrix.msc3401.call.member": 0,
            "m.call.member": 0
        }
    });
    let raw_str = serde_json::to_string(&val).map_err(|e| BackendError::Protocol(e.to_string()))?;
    Raw::from_json_string(raw_str).map_err(|e| BackendError::Protocol(e.to_string()))
}

fn build_create_space_request(
    name: &str,
    topic: Option<&str>,
    invite_user_ids: &[String],
) -> Result<CreateRoomApiRequest, BackendError> {
    let trimmed_name = name.trim().to_owned();
    if trimmed_name.is_empty() {
        return Err(BackendError::InvalidInput(
            "Space name cannot be empty.".to_owned(),
        ));
    }
    let validated_invites =
        validate_space_invite_list(invite_user_ids).map_err(BackendError::InvalidInput)?;
    let mut invites: Vec<OwnedUserId> = Vec::with_capacity(validated_invites.len());
    for uid in &validated_invites {
        let parsed = UserId::parse(uid)
            .map_err(|e| BackendError::InvalidInput(format!("invalid user_id `{uid}`: {e}")))?;
        invites.push(parsed);
    }

    let mut creation = CreationContent::new();
    creation.room_type = Some(RoomType::Space);

    let mut req = CreateRoomApiRequest::new();
    req.name = Some(trimmed_name);
    req.topic = topic
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .map(ToOwned::to_owned);
    req.invite = invites;
    req.preset = Some(RoomPreset::PrivateChat);
    req.creation_content =
        Some(Raw::new(&creation).map_err(|e| BackendError::Protocol(e.to_string()))?);
    Ok(req)
}

fn resolve_space_child_via(
    user_id: Option<&UserId>,
    homeserver_url: &Url,
) -> Result<OwnedServerName, BackendError> {
    if let Some(uid) = user_id {
        return Ok(uid.server_name().to_owned());
    }
    let host = homeserver_url.host_str().ok_or_else(|| {
        BackendError::Protocol("cannot derive `via` server name from homeserver URL".to_owned())
    })?;
    let server_str = match homeserver_url.port() {
        Some(port) => format!("{host}:{port}"),
        None => host.to_owned(),
    };
    ServerName::parse(&server_str).map_err(|e| {
        BackendError::Protocol(format!(
            "invalid homeserver server name `{server_str}`: {e}"
        ))
    })
}

fn resolve_child_via_servers(
    target_room_id: &RoomId,
    user_id: Option<&UserId>,
    homeserver_url: &Url,
) -> Result<Vec<OwnedServerName>, BackendError> {
    let mut via: Vec<OwnedServerName> = Vec::new();
    if let Some(server) = target_room_id.server_name() {
        via.push(server.to_owned());
    }
    if let Ok(own_server) = resolve_space_child_via(user_id, homeserver_url) {
        if !via.contains(&own_server) {
            via.push(own_server);
        }
    }
    if via.is_empty() {
        return Err(BackendError::Protocol(
            "cannot derive `via` server name for m.space.child".to_owned(),
        ));
    }
    Ok(via)
}

fn parse_via_or_fallback(
    raw_via: &[String],
    target_room_id: &RoomId,
    user_id: Option<&UserId>,
    homeserver_url: &Url,
) -> Result<Vec<OwnedServerName>, BackendError> {
    let mut parsed: Vec<OwnedServerName> = raw_via
        .iter()
        .filter_map(|s| ServerName::parse(s).ok())
        .collect();
    if parsed.is_empty() {
        parsed = resolve_child_via_servers(target_room_id, user_id, homeserver_url)?;
    }
    Ok(parsed)
}

fn build_space_child_content(
    via: Vec<OwnedServerName>,
    order: Option<&str>,
    suggested: bool,
) -> Result<SpaceChildEventContent, BackendError> {
    let mut content = SpaceChildEventContent::new(via);
    content.suggested = suggested;
    if let Some(ord) = order {
        let parsed = SpaceChildOrder::parse(ord).map_err(|e| {
            BackendError::InvalidInput(format!("invalid m.space.child order `{ord}`: {e}"))
        })?;
        content.order = Some(parsed);
    }
    Ok(content)
}

#[cfg(test)]
fn build_space_child_content_add(via: OwnedServerName) -> SpaceChildEventContent {
    SpaceChildEventContent::new(vec![via])
}

/// Matrix Space spec (MSC1772 / v1.2+): removing a child link sends an empty JSON object `{}`.
fn build_space_child_remove_json() -> serde_json::Value {
    serde_json::json!({})
}

/// Selects a Matrix room version that supports `restricted` join rules (Room v8+) when the
/// server's default version does not already support it.
fn select_restricted_room_version(
    default_version: &RoomVersionId,
    available: &BTreeMap<
        RoomVersionId,
        matrix_sdk::ruma::api::client::discovery::get_capabilities::v3::RoomVersionStability,
    >,
) -> Option<RoomVersionId> {
    use matrix_sdk::ruma::api::client::discovery::get_capabilities::v3::RoomVersionStability;
    if default_version
        .rules()
        .is_some_and(|r| r.authorization.restricted_join_rule)
    {
        return None;
    }
    let preferred = [
        RoomVersionId::V12,
        RoomVersionId::V11,
        RoomVersionId::V10,
        RoomVersionId::V9,
        RoomVersionId::V8,
    ];
    preferred
        .into_iter()
        .find(|candidate| available.get(candidate) == Some(&RoomVersionStability::Stable))
}

async fn resolve_restricted_room_version_for_client(client: &Client) -> Option<RoomVersionId> {
    match client.homeserver_capabilities().room_versions().await {
        Ok(caps) => select_restricted_room_version(&caps.default, &caps.available),
        Err(err) => {
            tracing::debug!(
                ?err,
                "Could not query room_versions capability; using homeserver default room version"
            );
            None
        }
    }
}

/// Pure, unit-testable builder for creating a room or Space channel with proper
/// `restricted` / `invite` / `public` join rules, optional E2EE, Voice room type,
/// and MatrixRTC `call.member` power-level overrides.
#[allow(clippy::too_many_arguments)]
fn build_space_channel_create_request(
    name: String,
    topic: Option<String>,
    kind: RoomKind,
    encrypted: bool,
    access: SpaceChannelAccess,
    parent_space_id: Option<&RoomId>,
    invites: Vec<OwnedUserId>,
    is_direct: bool,
    room_version_override: Option<RoomVersionId>,
) -> Result<CreateRoomApiRequest, BackendError> {
    let mut api_req = CreateRoomApiRequest::new();
    api_req.name = Some(name);
    api_req.topic = topic;
    api_req.is_direct = is_direct;
    api_req.invite = invites;
    api_req.room_version = room_version_override;

    api_req.preset = Some(if is_direct {
        RoomPreset::TrustedPrivateChat
    } else if access == SpaceChannelAccess::Public {
        RoomPreset::PublicChat
    } else {
        RoomPreset::PrivateChat
    });

    if kind == RoomKind::Voice {
        let mut creation = CreationContent::new();
        creation.room_type = Some(RoomType::from(VOICE_ROOM_CUSTOM_TYPE));
        api_req.creation_content =
            Some(Raw::new(&creation).map_err(|e| BackendError::Protocol(e.to_string()))?);
    }

    let mut initial_state: Vec<Raw<AnyInitialStateEvent>> = Vec::new();
    if !is_direct && access == SpaceChannelAccess::SpaceMembers {
        if let Some(space_id) = parent_space_id {
            let restricted =
                RoomJoinRulesEventContent::restricted(vec![AllowRule::room_membership(
                    space_id.to_owned(),
                )]);
            initial_state.push(InitialStateEvent::with_empty_state_key(restricted).to_raw_any());
        }
    }

    if encrypted {
        initial_state.push(
            InitialStateEvent::with_empty_state_key(
                RoomEncryptionEventContent::with_recommended_defaults(),
            )
            .to_raw_any(),
        );
    }

    if !initial_state.is_empty() {
        api_req.initial_state = initial_state;
    }

    api_req.power_level_content_override = Some(build_matrix_rtc_power_level_override()?);
    Ok(api_req)
}

/// Fetches authoritative `RoomPowerLevels` for `room`, consulting the local store first and
/// querying the homeserver `m.room.power_levels` state event if not yet cached (e.g. Sliding Sync),
/// while always honoring Matrix Room v12+ privileged creator semantics.
async fn fetch_authoritative_power_levels(client: &Client, room: &Room) -> RoomPowerLevels {
    if let Ok(local_pl) = room.power_levels().await {
        return local_pl;
    }
    let req = get_state_event_for_key_v3::Request::new(
        room.room_id().to_owned(),
        StateEventType::RoomPowerLevels,
        String::new(),
    );
    if let Ok(resp) = client.send(req).await {
        if let Ok(content) =
            serde_json::from_str::<RoomPowerLevelsEventContent>(resp.event_or_content.get())
        {
            let rules = room.clone_info().room_version_rules_or_default();
            let creators = room.creators().unwrap_or_default();
            return RoomPowerLevels::new(
                RoomPowerLevelsSource::Original(content),
                &rules.authorization,
                creators,
            );
        }
    }
    room.power_levels_or_default().await
}

fn build_cascade_summary(
    action_label: &str,
    succeeded: usize,
    skipped: usize,
    failed: usize,
) -> String {
    if succeeded == 0 && skipped == 0 && failed == 0 {
        format!("{action_label}.")
    } else if failed == 0 && skipped == 0 {
        format!("{action_label} and {succeeded} child channel(s).")
    } else if failed == 0 {
        format!("{action_label} ({succeeded} child channel(s) updated, {skipped} skipped).")
    } else {
        format!(
            "{action_label} ({succeeded} updated, {skipped} skipped, {failed} failed — see details)."
        )
    }
}

/// Fetches the latest server `m.room.power_levels` state event directly when possible
/// (falling back to local store), guaranteeing read-modify-write never clobbers recent edits.
async fn fetch_latest_power_levels_for_write(client: &Client, room: &Room) -> RoomPowerLevels {
    let req = get_state_event_for_key_v3::Request::new(
        room.room_id().to_owned(),
        StateEventType::RoomPowerLevels,
        String::new(),
    );
    if let Ok(resp) = client.send(req).await {
        if let Ok(content) =
            serde_json::from_str::<RoomPowerLevelsEventContent>(resp.event_or_content.get())
        {
            let rules = room.clone_info().room_version_rules_or_default();
            let creators = room.creators().unwrap_or_default();
            return RoomPowerLevels::new(
                RoomPowerLevelsSource::Original(content),
                &rules.authorization,
                creators,
            );
        }
    }
    fetch_authoritative_power_levels(client, room).await
}

fn power_levels_to_policy(power_levels: &RoomPowerLevels) -> RoomPowerLevelsPolicy {
    let events: BTreeMap<String, i64> = power_levels
        .events
        .iter()
        .map(|(k, v)| (k.to_string(), i64::from(*v)))
        .collect();
    RoomPowerLevelsPolicy {
        users_default: i64::from(power_levels.users_default),
        events_default: i64::from(power_levels.events_default),
        state_default: i64::from(power_levels.state_default),
        invite: i64::from(power_levels.invite),
        kick: i64::from(power_levels.kick),
        ban: i64::from(power_levels.ban),
        redact: i64::from(power_levels.redact),
        notifications_room: i64::from(power_levels.notifications.room),
        events,
    }
}

fn i64_to_ruma_int(val: i64) -> Result<Int, BackendError> {
    Int::new(val).ok_or_else(|| {
        BackendError::InvalidInput(format!("power level `{val}` is out of valid range"))
    })
}

async fn apply_power_levels_policy_update_to_room(
    client: &Client,
    room: &Room,
    update: &RoomPowerLevelsPolicyUpdate,
) -> Result<(), BackendError> {
    let me = client.user_id().ok_or(BackendError::NotAuthenticated)?;
    let mut power_levels = fetch_latest_power_levels_for_write(client, room).await;
    let local_i64 = user_power_level_to_i64(power_levels.for_user(me));
    let current_policy = power_levels_to_policy(&power_levels);

    let next_policy = apply_power_levels_policy_update(&current_policy, update, local_i64)
        .map_err(BackendError::Forbidden)?;

    power_levels.users_default = i64_to_ruma_int(next_policy.users_default)?;
    power_levels.events_default = i64_to_ruma_int(next_policy.events_default)?;
    power_levels.state_default = i64_to_ruma_int(next_policy.state_default)?;
    power_levels.invite = i64_to_ruma_int(next_policy.invite)?;
    power_levels.kick = i64_to_ruma_int(next_policy.kick)?;
    power_levels.ban = i64_to_ruma_int(next_policy.ban)?;
    power_levels.redact = i64_to_ruma_int(next_policy.redact)?;
    power_levels.notifications.room = i64_to_ruma_int(next_policy.notifications_room)?;

    // Merge updated event thresholds while preserving all existing unknown event keys.
    for (event_type, level) in &next_policy.events {
        power_levels.events.insert(
            TimelineEventType::from(event_type.as_str()),
            i64_to_ruma_int(*level)?,
        );
    }

    // Room v12 invariant: privileged creators must never appear in `users` map.
    if let Some(creators) = room.creators() {
        let rules = room.clone_info().room_version_rules_or_default();
        if rules.authorization.explicitly_privilege_room_creators {
            for creator in creators {
                power_levels.users.remove(&creator);
            }
        }
    }

    let content = RoomPowerLevelsEventContent::try_from(power_levels)
        .map_err(|e| BackendError::Protocol(format!("invalid power levels state: {e}")))?;
    room.send_state_event(content)
        .await
        .map_err(|e| BackendError::Protocol(e.to_string()))?;
    Ok(())
}

async fn apply_call_moderation_power_level_to_room(
    client: &Client,
    room: &Room,
    target_user: &UserId,
    action: CallPowerLevelModerationAction,
) -> Result<(), BackendError> {
    let me = client.user_id().ok_or(BackendError::NotAuthenticated)?;
    let mut power_levels = fetch_latest_power_levels_for_write(client, room).await;
    let current_policy = power_levels_to_policy(&power_levels);
    let local_i64 = user_power_level_to_i64(power_levels.for_user(me));
    let target_i64 = user_power_level_to_i64(power_levels.for_user(target_user));

    let plan = compute_call_moderation_power_levels(
        &current_policy,
        me.as_str(),
        local_i64,
        target_user.as_str(),
        target_i64,
        action,
    )
    .map_err(BackendError::Forbidden)?;

    let new_int = i64_to_ruma_int(plan.target_power_level)?;
    if new_int == power_levels.users_default {
        power_levels.users.remove(target_user);
    } else {
        power_levels.users.insert(target_user.to_owned(), new_int);
    }

    if let Some(threshold) = plan.call_member_threshold {
        let threshold_int = i64_to_ruma_int(threshold)?;
        power_levels.events.insert(
            TimelineEventType::from(CALL_MEMBER_MSC3401_EVENT_TYPE),
            threshold_int,
        );
        power_levels.events.insert(
            TimelineEventType::from(CALL_MEMBER_STABLE_EVENT_TYPE),
            threshold_int,
        );
        power_levels.events.insert(
            TimelineEventType::from(RTC_MEMBER_EVENT_TYPE),
            threshold_int,
        );
    }

    // Room v12 invariant: privileged creators must never appear in `users` map.
    if let Some(creators) = room.creators() {
        let rules = room.clone_info().room_version_rules_or_default();
        if rules.authorization.explicitly_privilege_room_creators {
            for creator in creators {
                power_levels.users.remove(&creator);
            }
        }
    }

    let content = RoomPowerLevelsEventContent::try_from(power_levels)
        .map_err(|e| BackendError::Protocol(format!("invalid power levels state: {e}")))?;
    room.send_state_event(content)
        .await
        .map_err(|e| BackendError::Protocol(e.to_string()))?;
    Ok(())
}

async fn apply_power_level_update_to_room(
    client: &Client,
    room: &Room,
    target_user: &UserId,
    new_level: i64,
) -> Result<(), BackendError> {
    let new_int = Int::new(new_level).ok_or_else(|| {
        BackendError::InvalidInput(format!("power level `{new_level}` is out of valid range"))
    })?;
    let mut power_levels = fetch_authoritative_power_levels(client, room).await;
    let me = client.user_id().ok_or(BackendError::NotAuthenticated)?;

    if !power_levels.user_can_send_state(me, StateEventType::RoomPowerLevels) {
        return Err(BackendError::Forbidden(
            "insufficient power level to edit roles".to_owned(),
        ));
    }

    let target_current = power_levels.for_user(target_user);
    if matches!(target_current, UserPowerLevel::Infinite) {
        return Err(BackendError::Forbidden(
            "Room creator power levels cannot be modified".to_owned(),
        ));
    }

    let local_current = power_levels.for_user(me);
    let target_i64 = user_power_level_to_i64(target_current);
    let local_i64 = user_power_level_to_i64(local_current);

    if me == target_user {
        if new_level > local_i64 {
            return Err(BackendError::Forbidden(
                "cannot raise your own power level".to_owned(),
            ));
        }
    } else {
        if local_i64 <= target_i64 {
            return Err(BackendError::Forbidden(
                "cannot modify a member with equal or higher power level".to_owned(),
            ));
        }
        if new_level > local_i64 {
            return Err(BackendError::Forbidden(
                "cannot assign a power level higher than your own".to_owned(),
            ));
        }
    }

    if new_int == power_levels.users_default {
        power_levels.users.remove(target_user);
    } else {
        power_levels.users.insert(target_user.to_owned(), new_int);
    }

    // Room v12 invariant: privileged creators must never appear in `users` map.
    if let Some(creators) = room.creators() {
        let rules = room.clone_info().room_version_rules_or_default();
        if rules.authorization.explicitly_privilege_room_creators {
            for creator in creators {
                power_levels.users.remove(&creator);
            }
        }
    }

    let content = RoomPowerLevelsEventContent::try_from(power_levels)
        .map_err(|e| BackendError::Protocol(format!("invalid power levels state: {e}")))?;
    room.send_state_event(content)
        .await
        .map_err(|e| BackendError::Protocol(e.to_string()))?;
    Ok(())
}

async fn apply_moderation_action_to_room(
    client: &Client,
    room: &Room,
    target_user: &UserId,
    action: SpaceModerationAction,
    reason: Option<&str>,
) -> Result<(), BackendError> {
    let me = client.user_id().ok_or(BackendError::NotAuthenticated)?;
    let power_levels = fetch_authoritative_power_levels(client, room).await;
    let target_pl = power_levels.for_user(target_user);
    if matches!(target_pl, UserPowerLevel::Infinite) {
        return Err(BackendError::Forbidden(
            "cannot moderate a Room creator".to_owned(),
        ));
    }
    let allowed = match action {
        SpaceModerationAction::Kick => power_levels.user_can_kick_user(me, target_user),
        SpaceModerationAction::Ban => power_levels.user_can_ban_user(me, target_user),
        SpaceModerationAction::Unban => power_levels.user_can_unban_user(me, target_user),
    };
    if !allowed {
        return Err(BackendError::Forbidden(
            "insufficient permissions in room".to_owned(),
        ));
    }

    match action {
        SpaceModerationAction::Kick => room
            .kick_user(target_user, reason)
            .await
            .map_err(|e| BackendError::Protocol(e.to_string())),
        SpaceModerationAction::Ban => room
            .ban_user(target_user, reason)
            .await
            .map_err(|e| BackendError::Protocol(e.to_string())),
        SpaceModerationAction::Unban => room
            .unban_user(target_user, reason)
            .await
            .map_err(|e| BackendError::Protocol(e.to_string())),
    }
}

async fn build_room_members_snapshot_inner(
    client: &Client,
    room: &Room,
    sync_from_server: bool,
) -> Result<RoomMembersSnapshot, BackendError> {
    let room_id_str = room.room_id().to_string();
    let active_memberships = RoomMemberships::JOIN | RoomMemberships::INVITE;
    let raw_members = if sync_from_server {
        match room.members(active_memberships).await {
            Ok(members) => members,
            Err(sync_err) => {
                tracing::warn!(
                    room_id = %room_id_str,
                    error = %sync_err,
                    "room.members() failed; falling back to local members_no_sync()"
                );
                let cached = room
                    .members_no_sync(active_memberships)
                    .await
                    .map_err(|_| BackendError::Protocol(sync_err.to_string()))?;
                if cached.is_empty() {
                    return Err(BackendError::Protocol(sync_err.to_string()));
                }
                cached
            }
        }
    } else {
        room.members_no_sync(active_memberships)
            .await
            .map_err(|e| BackendError::Protocol(e.to_string()))?
    };

    let raw_banned = if sync_from_server {
        match room.members(RoomMemberships::BAN).await {
            Ok(banned) => banned,
            Err(_) => room
                .members_no_sync(RoomMemberships::BAN)
                .await
                .unwrap_or_default(),
        }
    } else {
        room.members_no_sync(RoomMemberships::BAN)
            .await
            .unwrap_or_default()
    };
    let raw_knocked = room
        .members_no_sync(RoomMemberships::KNOCK)
        .await
        .unwrap_or_default();

    let power_levels = fetch_authoritative_power_levels(client, room).await;
    let local_power_level = client
        .user_id()
        .map(|uid| user_power_level_to_i64(power_levels.for_user(uid)))
        .unwrap_or_else(|| i64::from(power_levels.users_default));

    let mut members: Vec<RoomMemberItem> = raw_members
        .into_iter()
        .map(|member| {
            let power_level = user_power_level_to_i64(power_levels.for_user(member.user_id()));
            let membership = match member.membership() {
                MembershipState::Invite => RoomMemberMembership::Invited,
                _ => RoomMemberMembership::Joined,
            };
            RoomMemberItem {
                user_id: member.user_id().to_string(),
                display_name: format_display_label(
                    member.display_name(),
                    member.user_id().as_str(),
                ),
                avatar_url: member.avatar_url().map(ToString::to_string),
                membership,
                power_level,
                role: classify_member_role(power_level),
            }
        })
        .collect();

    let mut banned_members: Vec<BannedMemberItem> = raw_banned
        .into_iter()
        .map(|member| {
            let power_level = user_power_level_to_i64(power_levels.for_user(member.user_id()));
            let reason = member
                .event()
                .reason()
                .map(str::trim)
                .filter(|r| !r.is_empty())
                .map(ToOwned::to_owned);
            BannedMemberItem {
                user_id: member.user_id().to_string(),
                display_name: format_display_label(
                    member.display_name(),
                    member.user_id().as_str(),
                ),
                avatar_url: member.avatar_url().map(ToString::to_string),
                reason,
                power_level,
            }
        })
        .collect();

    let mut knocked_members: Vec<KnockedMemberItem> = raw_knocked
        .into_iter()
        .map(|member| {
            let power_level = user_power_level_to_i64(power_levels.for_user(member.user_id()));
            let reason = member
                .event()
                .reason()
                .map(str::trim)
                .filter(|r| !r.is_empty())
                .map(ToOwned::to_owned);
            KnockedMemberItem {
                user_id: member.user_id().to_string(),
                display_name: format_display_label(
                    member.display_name(),
                    member.user_id().as_str(),
                ),
                avatar_url: member.avatar_url().map(ToString::to_string),
                reason,
                power_level,
            }
        })
        .collect();

    sort_room_members(&mut members);
    sort_banned_members(&mut banned_members);
    sort_knocked_members(&mut knocked_members);

    let power_levels_event_level =
        i64::from(power_levels.for_state(StateEventType::RoomPowerLevels));
    let space_child_event_level = i64::from(power_levels.for_state(StateEventType::SpaceChild));
    let call_member_explicit_val = power_levels
        .events
        .get(&TimelineEventType::from(CALL_MEMBER_STABLE_EVENT_TYPE))
        .or_else(|| {
            power_levels
                .events
                .get(&TimelineEventType::from(CALL_MEMBER_MSC3401_EVENT_TYPE))
        })
        .or_else(|| {
            power_levels
                .events
                .get(&TimelineEventType::from(RTC_MEMBER_EVENT_TYPE))
        })
        .map(|v| i64::from(*v));
    let call_member_explicit = call_member_explicit_val.is_some();
    let call_member_level =
        call_member_explicit_val.unwrap_or_else(|| i64::from(power_levels.state_default));

    Ok(RoomMembersSnapshot {
        members,
        banned_members,
        knocked_members,
        local_power_level,
        invite_level: i64::from(power_levels.invite),
        kick_level: i64::from(power_levels.kick),
        ban_level: i64::from(power_levels.ban),
        redact_level: i64::from(power_levels.redact),
        events_default: i64::from(power_levels.events_default),
        state_default: i64::from(power_levels.state_default),
        users_default: i64::from(power_levels.users_default),
        power_levels_event_level,
        space_child_event_level,
        call_member_level,
        call_member_explicit,
        notifications_room: i64::from(power_levels.notifications.room),
    })
}

async fn build_room_members_snapshot(
    client: &Client,
    room: &Room,
) -> Result<RoomMembersSnapshot, BackendError> {
    build_room_members_snapshot_inner(client, room, true).await
}

async fn build_room_members_snapshot_no_sync(
    client: &Client,
    room: &Room,
) -> Result<RoomMembersSnapshot, BackendError> {
    build_room_members_snapshot_inner(client, room, false).await
}

async fn fetch_room_server_acl(room: &Room) -> Option<RoomServerAcl> {
    let raw = room
        .get_state_event_static::<RoomServerAclEventContent>()
        .await
        .ok()??;
    let ev = raw.deserialize().ok()?;
    let content = ev.as_sync()?.as_original()?.content.clone();
    Some(RoomServerAcl {
        allow: content.allow,
        deny: content.deny,
        allow_ip_literals: content.allow_ip_literals,
    })
}

fn map_sdk_history_visibility(vis: HistoryVisibility) -> RoomHistoryVisibility {
    match vis {
        HistoryVisibility::WorldReadable => RoomHistoryVisibility::WorldReadable,
        HistoryVisibility::Shared => RoomHistoryVisibility::Shared,
        HistoryVisibility::Invited => RoomHistoryVisibility::Invited,
        HistoryVisibility::Joined => RoomHistoryVisibility::Joined,
        _ => RoomHistoryVisibility::Shared,
    }
}

async fn build_room_settings_snapshot(client: &Client, room: &Room) -> RoomSettingsSnapshot {
    let room_id_owned = room.room_id().to_string();
    let name = room
        .name()
        .or_else(|| room.cached_display_name().map(|d| d.to_string()))
        .unwrap_or_default();
    let topic = room.topic().unwrap_or_default();
    let avatar_url = room.avatar_url().map(|u| u.to_string());
    let is_encrypted = matches!(room.encryption_state(), EncryptionState::Encrypted);
    let join_rule = map_sdk_join_rule(room.join_rule());
    let canonical_alias = room.canonical_alias().map(|a| a.to_string());
    let alt_aliases = room
        .alt_aliases()
        .into_iter()
        .map(|a| a.to_string())
        .collect();
    let history_visibility = map_sdk_history_visibility(room.history_visibility_or_default());
    let guest_access = matches!(room.guest_access(), GuestAccess::CanJoin);
    let server_acl = fetch_room_server_acl(room).await;
    let info = room.clone_info();
    let room_version = info.room_version().map(|v| v.as_str().to_owned());
    let rules = info.room_version_rules_or_default();
    let supports_knock = rules.authorization.knocking;
    let supports_knock_restricted = rules.authorization.knock_restricted_join_rule;

    let power_levels = fetch_authoritative_power_levels(client, room).await;
    let local_power_level = client
        .user_id()
        .map(|uid| user_power_level_to_i64(power_levels.for_user(uid)))
        .unwrap_or_else(|| i64::from(power_levels.users_default));
    let policy = power_levels_to_policy(&power_levels);
    let permissions =
        compute_room_settings_permissions(local_power_level, policy.state_default, &policy.events);

    RoomSettingsSnapshot {
        room_id: room_id_owned,
        name,
        topic,
        avatar_url,
        join_rule,
        canonical_alias,
        alt_aliases,
        is_encrypted,
        history_visibility,
        guest_access,
        server_acl,
        room_version,
        supports_knock,
        supports_knock_restricted,
        permissions,
        local_power_level,
        power_levels: policy,
    }
}

async fn collect_space_children(
    client: &Client,
    maps: &Arc<StdMutex<SdkRuntimeMaps>>,
    space_room: &matrix_sdk::Room,
) -> Vec<SpaceChildInfo> {
    let space_id_str = space_room.room_id().to_string();
    let synced = collect_synced_space_children(space_room).await;
    let now = Instant::now();
    let reconciled = lock_maps(maps).reconcile_space_children(&space_id_str, &synced, now);
    let mut children = Vec::with_capacity(reconciled.len());
    for (child_id, entry) in reconciled {
        let pending_meta = lock_maps(maps).get_pending_created_room(&child_id, now);
        let (name, is_voice) = if let Some(child_room) = RoomId::parse(&child_id)
            .ok()
            .and_then(|parsed| client.get_room(&parsed))
        {
            let synced_name = child_room
                .name()
                .filter(|n| !n.trim().is_empty())
                .or_else(|| {
                    child_room
                        .cached_display_name()
                        .map(|d| d.to_string())
                        .filter(|n| !n.trim().is_empty())
                });
            let resolved_name = synced_name
                .or_else(|| pending_meta.as_ref().map(|m| m.name.clone()))
                .unwrap_or_else(|| child_id.clone());
            let voice = is_voice_room_type(child_room.room_type().as_ref())
                || pending_meta
                    .as_ref()
                    .is_some_and(|m| m.kind == RoomKind::Voice);
            (resolved_name, voice)
        } else if let Some(meta) = pending_meta {
            (meta.name, meta.kind == RoomKind::Voice)
        } else {
            (child_id.clone(), false)
        };
        children.push(SpaceChildInfo {
            room_id: child_id,
            name,
            is_voice,
            order: entry.order,
            suggested: entry.suggested,
            via: entry.via,
        });
    }
    children.sort_by(|a, b| {
        compare_space_child_order(
            a.order.as_deref(),
            &a.room_id,
            b.order.as_deref(),
            &b.room_id,
        )
    });
    children
}

async fn build_space_settings_snapshot(
    client: &Client,
    maps: &Arc<StdMutex<SdkRuntimeMaps>>,
    space_room: &matrix_sdk::Room,
) -> SpaceSettingsSnapshot {
    let space_id = space_room.room_id().to_string();
    let name = space_room
        .name()
        .or_else(|| space_room.cached_display_name().map(|d| d.to_string()))
        .unwrap_or_default();
    let topic = space_room.topic().unwrap_or_default();
    let avatar_url = space_room.avatar_url().map(|u| u.to_string());

    let power_levels = fetch_authoritative_power_levels(client, space_room).await;
    let local_power_level = client
        .user_id()
        .map(|uid| user_power_level_to_i64(power_levels.for_user(uid)))
        .unwrap_or_else(|| i64::from(power_levels.users_default));
    let policy = power_levels_to_policy(&power_levels);
    let (can_edit_profile, can_manage_children) =
        compute_space_settings_permissions(local_power_level, policy.state_default, &policy.events);
    let room_perms =
        compute_room_settings_permissions(local_power_level, policy.state_default, &policy.events);
    let can_edit_power_levels = policy.can_edit_power_levels(local_power_level);
    let join_rule = map_sdk_join_rule(space_room.join_rule());
    let history_visibility = map_sdk_history_visibility(space_room.history_visibility_or_default());
    let guest_access = matches!(space_room.guest_access(), GuestAccess::CanJoin);
    let server_acl = fetch_room_server_acl(space_room).await;
    let info = space_room.clone_info();
    let room_version = info.room_version().map(|v| v.as_str().to_owned());
    let rules = info.room_version_rules_or_default();
    let supports_knock = rules.authorization.knocking;
    let supports_knock_restricted = rules.authorization.knock_restricted_join_rule;
    let children = collect_space_children(client, maps, space_room).await;

    SpaceSettingsSnapshot {
        space_id,
        name,
        topic,
        avatar_url,
        can_edit_profile,
        can_manage_children,
        can_edit_power_levels,
        local_power_level,
        power_levels: policy,
        join_rule,
        can_edit_join_rules: room_perms.can_edit_join_rules,
        history_visibility,
        can_edit_history_visibility: room_perms.can_edit_history_visibility,
        guest_access,
        can_edit_guest_access: room_perms.can_edit_guest_access,
        server_acl,
        can_edit_server_acl: room_perms.can_edit_server_acl,
        room_version,
        supports_knock,
        supports_knock_restricted,
        children,
        busy: false,
        last_error: None,
    }
}

fn read_and_validate_space_avatar(path: &Path) -> Result<(Vec<u8>, &'static str), BackendError> {
    let normalized =
        crate::avatar_convert::normalize_local_pathbuf(path).map_err(BackendError::InvalidInput)?;
    let file = std::fs::File::open(&normalized).map_err(|e| {
        BackendError::InvalidInput(format!(
            "Could not read avatar `{}`: {e}",
            normalized.display()
        ))
    })?;
    if let Ok(meta) = file.metadata() {
        if meta.len() > MAX_SPACE_AVATAR_BYTES as u64 {
            return Err(BackendError::InvalidInput(format!(
                "Avatar image must be {} MiB or smaller.",
                MAX_SPACE_AVATAR_BYTES / (1024 * 1024)
            )));
        }
    }
    let mut bytes = Vec::new();
    file.take((MAX_SPACE_AVATAR_BYTES + 1) as u64)
        .read_to_end(&mut bytes)
        .map_err(|e| {
            BackendError::InvalidInput(format!(
                "Could not read avatar `{}`: {e}",
                normalized.display()
            ))
        })?;
    let mime_str = validate_space_avatar_bytes(&bytes).map_err(BackendError::InvalidInput)?;
    Ok((bytes, mime_str))
}

fn map_sdk_join_rule(rule: Option<JoinRule>) -> RoomJoinRuleMode {
    match rule {
        None | Some(JoinRule::Invite) => RoomJoinRuleMode::Invite,
        Some(JoinRule::Public) => RoomJoinRuleMode::Public,
        Some(JoinRule::Knock) => RoomJoinRuleMode::Knock,
        Some(JoinRule::Restricted(restricted)) => restricted
            .allow
            .into_iter()
            .find_map(|allow| match allow {
                AllowRule::RoomMembership(membership) => Some(RoomJoinRuleMode::Restricted {
                    allow_space_id: membership.room_id.to_string(),
                }),
                _ => None,
            })
            .unwrap_or_else(|| RoomJoinRuleMode::Other("restricted".to_owned())),
        Some(JoinRule::KnockRestricted(restricted)) => restricted
            .allow
            .into_iter()
            .find_map(|allow| match allow {
                AllowRule::RoomMembership(membership) => Some(RoomJoinRuleMode::KnockRestricted {
                    allow_space_id: membership.room_id.to_string(),
                }),
                _ => None,
            })
            .unwrap_or_else(|| RoomJoinRuleMode::Other("knock_restricted".to_owned())),
        Some(other) => RoomJoinRuleMode::Other(other.as_str().to_owned()),
    }
}

fn map_sdk_join_rule_summary(summary: &JoinRuleSummary) -> RoomJoinRuleMode {
    match summary {
        JoinRuleSummary::Invite => RoomJoinRuleMode::Invite,
        JoinRuleSummary::Public => RoomJoinRuleMode::Public,
        JoinRuleSummary::Knock => RoomJoinRuleMode::Knock,
        JoinRuleSummary::Restricted(restricted) => restricted
            .allowed_room_ids
            .first()
            .map(|rid| RoomJoinRuleMode::Restricted {
                allow_space_id: rid.to_string(),
            })
            .unwrap_or_else(|| RoomJoinRuleMode::Other("restricted".to_owned())),
        JoinRuleSummary::KnockRestricted(restricted) => restricted
            .allowed_room_ids
            .first()
            .map(|rid| RoomJoinRuleMode::KnockRestricted {
                allow_space_id: rid.to_string(),
            })
            .unwrap_or_else(|| RoomJoinRuleMode::Other("knock_restricted".to_owned())),
        other => RoomJoinRuleMode::Other(other.kind().as_str().to_owned()),
    }
}

async fn classify_join_error_or_knock(
    client: &Client,
    target: &RoomOrAliasId,
    via: &[OwnedServerName],
    err: matrix_sdk::Error,
) -> BackendError {
    let err_str = err.to_string();
    let is_forbidden = matches!(err.client_api_error_kind(), Some(ErrorKind::Forbidden))
        || err_str.to_ascii_lowercase().contains("m_forbidden");
    if is_forbidden {
        let preview_knockable = match client.get_room_preview(target, via.to_vec()).await {
            Ok(preview) => matches!(
                preview.join_rule,
                Some(JoinRuleSummary::Knock | JoinRuleSummary::KnockRestricted(_))
            ),
            Err(_) => {
                let lower = err_str.to_ascii_lowercase();
                lower.contains("knock") || lower.contains("not invited")
            }
        };
        if preview_knockable {
            return BackendError::KnockRequired {
                target: target.to_string(),
                via: via.iter().map(ToString::to_string).collect(),
                message:
                    "This room requires approval to join. You can send a join request (knock)."
                        .to_owned(),
            };
        }
    }
    BackendError::Protocol(err_str)
}

fn apply_canonical_alias_action(
    current_canonical: Option<OwnedRoomAliasId>,
    current_alt: Vec<OwnedRoomAliasId>,
    action: &RoomAliasAction,
    parsed_alias: Option<OwnedRoomAliasId>,
) -> (Option<OwnedRoomAliasId>, Vec<OwnedRoomAliasId>, bool) {
    let orig_canonical = current_canonical.clone();
    let orig_alt = current_alt.clone();
    let mut next_canonical = current_canonical;
    let mut next_alt = current_alt;

    match action {
        RoomAliasAction::Add { .. } => {
            if let Some(alias) = parsed_alias {
                if next_canonical.as_ref() != Some(&alias) && !next_alt.contains(&alias) {
                    next_alt.push(alias);
                }
            }
        }
        RoomAliasAction::Remove { .. } => {
            if let Some(alias) = parsed_alias {
                if next_canonical.as_ref() == Some(&alias) {
                    next_canonical = None;
                }
                next_alt.retain(|a| a != &alias);
            }
        }
        RoomAliasAction::SetCanonical { .. } => {
            if let Some(prev) = next_canonical.take() {
                if parsed_alias.as_ref() != Some(&prev) && !next_alt.contains(&prev) {
                    next_alt.push(prev);
                }
            }
            if let Some(ref next) = parsed_alias {
                next_alt.retain(|a| a != next);
            }
            next_canonical = parsed_alias;
        }
    }

    let changed = next_canonical != orig_canonical || next_alt != orig_alt;
    (next_canonical, next_alt, changed)
}

/// Builds Matrix `m.mentions` payload for outbound sends and edits, combining explicit
/// `@user:server` user IDs (strictly filtered to `joined_member_ids` of the target room)
/// with `@room` (strictly gated on `can_notify_room`).
fn build_outbound_mentions(
    body: &str,
    can_notify_room: bool,
    joined_member_ids: &BTreeSet<OwnedUserId>,
) -> Option<Mentions> {
    let user_ids: Vec<OwnedUserId> = extract_mentioned_user_ids(body)
        .into_iter()
        .filter_map(|id| UserId::parse(&id).ok())
        .filter(|uid| joined_member_ids.contains(uid))
        .collect();
    let room_mention = can_notify_room && body_contains_room_mention(body);
    if user_ids.is_empty() && !room_mention {
        return None;
    }
    let mut mentions = if room_mention {
        Mentions::with_room_mention()
    } else {
        Mentions::new()
    };
    if !user_ids.is_empty() {
        mentions.user_ids.extend(user_ids);
    }
    Some(mentions)
}

/// Fetches the set of currently joined member user IDs for `room` only when `body`
/// contains at least one `@user:server` token, avoiding extra store/network work on
/// regular messages without user mentions.
async fn room_joined_member_ids_for_mentions(room: &Room, body: &str) -> BTreeSet<OwnedUserId> {
    if extract_mentioned_user_ids(body).is_empty() {
        return BTreeSet::new();
    }
    let members = match room.members(RoomMemberships::JOIN).await {
        Ok(members) => members,
        Err(_) => room
            .members_no_sync(RoomMemberships::JOIN)
            .await
            .unwrap_or_default(),
    };
    members
        .into_iter()
        .map(|m| m.user_id().to_owned())
        .collect()
}

/// Ensures outbound messages containing `@user:server` mentions emit standard Matrix HTML
/// `matrix.to` pills even if the caller did not pre-render `formatted_html`.
fn resolve_outbound_formatted_html(body: &str, formatted_html: Option<&str>) -> Option<String> {
    if let Some(html) = formatted_html {
        return Some(html.to_owned());
    }
    let empty_emotes = BTreeMap::new();
    let empty_names = BTreeMap::new();
    render_safe_matrix_html_with_mentions(body, &empty_emotes, &empty_names)
}

/// Checks whether the local user has sufficient power level to send `@room` notifications
/// in `room` (`local_power_level >= notifications.room` or privileged creator).
async fn room_can_notify_room(room: &Room, local_user_id: Option<&UserId>) -> bool {
    let Some(me) = local_user_id else {
        return false;
    };
    if room.is_direct().await.unwrap_or(false) {
        return false;
    }
    let Ok(power_levels) = room.power_levels().await else {
        return false;
    };
    let local_pl = user_power_level_to_i64(power_levels.for_user(me));
    is_privileged_creator_power_level(local_pl)
        || local_pl >= i64::from(power_levels.notifications.room)
}

#[cfg(test)]
mod tests {
    use matrix_sdk::ruma::api::client::discovery::get_supported_versions;

    use super::*;

    #[test]
    fn outbound_mentions_gate_room_on_power_level_and_emit_html_fallback() {
        let joined: BTreeSet<OwnedUserId> = [
            UserId::parse("@alice:hs").expect("alice"),
            UserId::parse("@bob:hs").expect("bob"),
        ]
        .into_iter()
        .collect();

        let user_only =
            build_outbound_mentions("hi @alice:hs, @outsider:hs and @room", false, &joined)
                .expect("explicit joined user mention present");
        assert!(!user_only.room);
        assert_eq!(user_only.user_ids.len(), 1);
        assert!(user_only.user_ids.iter().any(|u| u.as_str() == "@alice:hs"));
        assert!(!user_only
            .user_ids
            .iter()
            .any(|u| u.as_str() == "@outsider:hs"));

        let non_member_only = build_outbound_mentions("hi @outsider:hs", false, &joined);
        assert!(
            non_member_only.is_none(),
            "non-member user IDs must never leak into outgoing m.mentions"
        );

        let room_denied = build_outbound_mentions("@room wake up", false, &joined);
        assert!(room_denied.is_none());

        let room_allowed = build_outbound_mentions("@room and @bob:hs @stranger:hs", true, &joined)
            .expect("room + joined user mentions present");
        assert!(room_allowed.room);
        assert_eq!(room_allowed.user_ids.len(), 1);
        assert!(room_allowed
            .user_ids
            .iter()
            .any(|u| u.as_str() == "@bob:hs"));

        // Fallback HTML emits matrix.to pill when caller omits formatted_html.
        let fallback_html = resolve_outbound_formatted_html("ping @alice:hs!", None)
            .expect("fallback html generated");
        assert_eq!(
            fallback_html,
            "ping <a href=\"https://matrix.to/#/@alice:hs\">@alice:hs</a>!"
        );
        assert_eq!(resolve_outbound_formatted_html("plain text", None), None);
    }

    #[test]
    fn transport_mode_selects_native_sliding_sync_only_when_msc4186_advertised() {
        let mut resp_native = get_supported_versions::Response::new(vec![]);
        resp_native.unstable_features = [("org.matrix.simplified_msc3575".to_owned(), true)].into();
        assert_eq!(
            select_sync_transport_mode(&resp_native.as_supported_versions()),
            SyncTransportMode::NativeSlidingSync
        );

        let mut resp_disabled = get_supported_versions::Response::new(vec![]);
        resp_disabled.unstable_features =
            [("org.matrix.simplified_msc3575".to_owned(), false)].into();
        assert_eq!(
            select_sync_transport_mode(&resp_disabled.as_supported_versions()),
            SyncTransportMode::LegacySyncV2
        );

        let resp_absent = get_supported_versions::Response::new(vec![]);
        assert_eq!(
            select_sync_transport_mode(&resp_absent.as_supported_versions()),
            SyncTransportMode::LegacySyncV2
        );
    }

    #[test]
    fn sliding_sync_error_classifier_routes_unknown_pos_to_expire_session() {
        assert_eq!(
            classify_sliding_sync_error_kind(Some(&ErrorKind::UnknownPos)),
            SlidingSyncErrorAction::ExpireAndReconnect
        );
        assert_eq!(
            classify_sliding_sync_error_kind(Some(&ErrorKind::InvalidParam)),
            SlidingSyncErrorAction::BackoffAndReconnect
        );
        assert_eq!(
            classify_sliding_sync_error_kind(None),
            SlidingSyncErrorAction::BackoffAndReconnect
        );
    }

    #[test]
    fn native_sliding_sync_extensions_enable_e2ee_to_device_and_account_data() {
        let (e2ee, to_device, account_data) = build_native_sliding_sync_extensions();
        assert!(e2ee.enabled);
        assert!(to_device.enabled);
        assert!(
            to_device.since.is_none(),
            "to_device.since must be restored solely from MSC4186 crypto store state"
        );
        assert_eq!(account_data.enabled, Some(true));
        assert!(account_data.lists.is_none());
        assert!(account_data.rooms.is_none());
    }

    #[test]
    fn logout_cleanup_removes_session_envelope_and_sqlite_files_only() {
        let dir = tempfile::TempDir::new().expect("tempdir");
        let p_enc = dir.path().join(SESSION_ENVELOPE_FILENAME);
        let p_db = dir.path().join("matrix-sdk-state.sqlite3");
        let p_wal = dir.path().join("matrix-sdk-state.sqlite3-wal");
        let p_crypto = dir.path().join("matrix-sdk-crypto.sqlite3");
        let p_keep = dir.path().join("unrelated.txt");

        for p in [&p_enc, &p_db, &p_wal, &p_crypto, &p_keep] {
            std::fs::write(p, b"test").expect("write");
        }

        clean_session_store_files(dir.path());

        assert!(!p_enc.exists());
        assert!(!p_db.exists());
        assert!(!p_wal.exists());
        assert!(!p_crypto.exists());
        assert!(p_keep.exists());
    }

    #[test]
    fn matrix_rtc_power_level_override_allows_call_member_at_pl_zero() {
        let raw = build_matrix_rtc_power_level_override().expect("power levels override");
        let val: serde_json::Value = serde_json::from_str(raw.json().get()).expect("valid json");
        assert_eq!(val["events"]["org.matrix.msc3401.call.member"], 0);
        assert_eq!(val["events"]["m.call.member"], 0);
        assert_eq!(val["events"]["m.room.power_levels"], 100);
        assert_eq!(val["events"]["m.room.encryption"], 100);
    }

    #[test]
    fn unknown_pos_and_transient_backoffs_grow_exponentially_with_cap() {
        assert_eq!(compute_unknown_pos_backoff(1), Duration::from_millis(500));
        assert_eq!(compute_unknown_pos_backoff(2), Duration::from_secs(1));
        assert_eq!(compute_unknown_pos_backoff(3), Duration::from_secs(2));
        assert_eq!(compute_unknown_pos_backoff(4), Duration::from_secs(4));
        assert_eq!(compute_unknown_pos_backoff(5), Duration::from_secs(8));
        assert_eq!(compute_unknown_pos_backoff(6), Duration::from_secs(16));
        assert_eq!(compute_unknown_pos_backoff(7), Duration::from_secs(30));
        assert_eq!(compute_unknown_pos_backoff(50), Duration::from_secs(30));

        assert_eq!(compute_transient_sync_backoff(1), Duration::from_secs(2));
        assert_eq!(compute_transient_sync_backoff(2), Duration::from_secs(4));
        assert_eq!(compute_transient_sync_backoff(3), Duration::from_secs(8));
        assert_eq!(compute_transient_sync_backoff(4), Duration::from_secs(16));
        assert_eq!(compute_transient_sync_backoff(5), Duration::from_secs(30));
        assert_eq!(compute_transient_sync_backoff(99), Duration::from_secs(30));
    }

    #[test]
    fn utd_cache_evicts_oldest_entries_at_512_cap() {
        let mut maps = SdkRuntimeMaps::default();
        let dummy_raw: Raw<OriginalSyncRoomEncryptedEvent> =
            serde_json::from_str(r#"{"event_id":"$e","type":"m.room.encrypted"}"#)
                .expect("dummy raw");
        for i in 0..(MAX_CACHED_UTD_EVENTS + 10) {
            maps.record_utd(CachedUtdEvent {
                room_id: "!r:hs".to_owned(),
                event_id: format!("$ev_{i}"),
                session_id: Some(format!("sess_{}", i % 4)),
                raw: dummy_raw.clone(),
            });
        }
        assert_eq!(maps.utd_events.len(), MAX_CACHED_UTD_EVENTS);
        assert!(!maps
            .utd_events
            .contains_key(&("!r:hs".to_owned(), "$ev_0".to_owned())));
        assert!(!maps
            .utd_events
            .contains_key(&("!r:hs".to_owned(), "$ev_9".to_owned())));
        assert!(maps
            .utd_events
            .contains_key(&("!r:hs".to_owned(), "$ev_10".to_owned())));
    }

    #[test]
    fn sniffs_png_and_gif_dimensions_cleanly() {
        let mut png = Vec::from(*b"\x89PNG\r\n\x1a\n\x00\x00\x00\x0dIHDR");
        png.extend_from_slice(&320u32.to_be_bytes());
        png.extend_from_slice(&240u32.to_be_bytes());
        assert_eq!(sniff_image_dimensions(&png), Some((320, 240)));

        let gif = b"GIF89a\x40\x01\xc8\x00";
        assert_eq!(sniff_image_dimensions(gif), Some((320, 200)));
        assert_eq!(sniff_image_dimensions(b"not-an-image"), None);
    }

    #[test]
    fn encryption_settings_disable_background_auto_cross_signing() {
        let settings = ratrix_encryption_settings();
        assert!(!settings.auto_enable_cross_signing);
    }

    #[test]
    fn utd_events_resolve_consistent_sender_display_names_from_member_hero_or_cache() {
        // Priority order: cached room member -> room hero -> fallback cross-room cache.
        assert_eq!(
            select_resolved_display_name(Some("  Sam  "), Some("hero"), Some("cached")),
            Some("Sam".to_owned())
        );
        assert_eq!(
            select_resolved_display_name(Some("   "), Some("Sam"), Some("cached")),
            Some("Sam".to_owned())
        );
        assert_eq!(
            select_resolved_display_name(None, None, Some("Alice")),
            Some("Alice".to_owned())
        );
        assert_eq!(select_resolved_display_name(None, Some(""), None), None);

        let maps = Arc::new(StdMutex::new(SdkRuntimeMaps::default()));
        let raw_peer: Raw<OriginalSyncRoomEncryptedEvent> = serde_json::from_str(
            r#"{
                "event_id": "$utd_peer",
                "sender": "@sam_demo:example.org",
                "origin_server_ts": 1733130000000,
                "type": "m.room.encrypted",
                "content": {"session_id": "sess_1"}
            }"#,
        )
        .expect("raw utd peer");
        assert_eq!(
            extract_raw_encrypted_sender(&raw_peer).as_deref(),
            Some("@sam_demo:example.org")
        );

        let peer_item = utd_from_raw("!dm:matrix.org", raw_peer, Some("Sam".to_owned()), &maps)
            .expect("utd item");
        assert_eq!(peer_item.sender_display_name.as_deref(), Some("Sam"));
        assert_eq!(peer_item.display_sender(), "Sam");

        // When room member lookup is absent, cached own display name prevents fallback to raw localpart.
        lock_maps(&maps)
            .display_name_cache
            .insert("@alice_demo:example.org".to_owned(), "Alice".to_owned());
        let raw_self: Raw<OriginalSyncRoomEncryptedEvent> = serde_json::from_str(
            r#"{
                "event_id": "$utd_self",
                "sender": "@alice_demo:example.org",
                "origin_server_ts": 1733130005000,
                "type": "m.room.encrypted",
                "content": {"session_id": "sess_2"}
            }"#,
        )
        .expect("raw utd self");
        let self_item = utd_from_raw("!dm:matrix.org", raw_self, None, &maps).expect("utd self");
        assert_eq!(self_item.sender_display_name.as_deref(), Some("Alice"));
        assert_eq!(self_item.display_sender(), "Alice");
    }

    #[tokio::test]
    async fn e2ee_init_gate_unblocks_when_ready() {
        let (init_tx, mut init_rx) = watch::channel(false);
        let (_shutdown_tx, mut shutdown_rx) = watch::channel(false);

        let gate_task = tokio::spawn(async move {
            wait_for_e2ee_init_or_shutdown(&mut init_rx, &mut shutdown_rx).await
        });

        tokio::task::yield_now().await;
        assert!(!gate_task.is_finished());

        init_tx.send(true).expect("signal init ready");
        assert!(gate_task.await.expect("gate task finishes"));
    }

    #[tokio::test]
    async fn e2ee_init_gate_exits_cleanly_on_shutdown_or_closed_sender() {
        let (_init_tx, mut init_rx) = watch::channel(false);
        let (shutdown_tx, mut shutdown_rx) = watch::channel(false);
        let gate_task = tokio::spawn(async move {
            wait_for_e2ee_init_or_shutdown(&mut init_rx, &mut shutdown_rx).await
        });
        shutdown_tx.send(true).expect("signal shutdown");
        assert!(!gate_task.await.expect("shutdown gate returns false"));

        let (closed_tx, mut closed_rx) = watch::channel(false);
        let (_shutdown2_tx, mut shutdown2_rx) = watch::channel(false);
        let gate_closed_task = tokio::spawn(async move {
            wait_for_e2ee_init_or_shutdown(&mut closed_rx, &mut shutdown2_rx).await
        });
        drop(closed_tx);
        assert!(!gate_closed_task
            .await
            .expect("closed unfinished gate returns false"));

        let (ready_then_closed_tx, mut ready_then_closed_rx) = watch::channel(false);
        ready_then_closed_tx.send(true).expect("mark ready");
        drop(ready_then_closed_tx);
        let (_shutdown3_tx, mut shutdown3_rx) = watch::channel(false);
        assert!(wait_for_e2ee_init_or_shutdown(&mut ready_then_closed_rx, &mut shutdown3_rx).await);
    }

    #[test]
    fn build_mxc_download_url_builds_auth_and_legacy_endpoints_safely() {
        let hs = Url::parse("https://matrix.example.org/").expect("valid hs");
        let mxc = <&MxcUri>::from("mxc://remote.example/clip_123");
        let auth_url = build_mxc_download_url(&hs, mxc, true).expect("auth url");
        assert_eq!(
            auth_url.as_str(),
            "https://matrix.example.org/_matrix/client/v1/media/download/remote.example/clip_123"
        );
        let legacy_url = build_mxc_download_url(&hs, mxc, false).expect("legacy url");
        assert_eq!(
            legacy_url.as_str(),
            "https://matrix.example.org/_matrix/media/v3/download/remote.example/clip_123"
        );
    }

    #[tokio::test]
    async fn wait_for_oauth_callback_rejects_mismatched_state_before_closing_listener() {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let (_cancel_tx, cancel_rx) = watch::channel(false);

        let srv = tokio::spawn(async move {
            wait_for_oauth_callback(listener, "expected_csrf_state", cancel_rx).await
        });

        // 1. Send wrong-state callback -> must get 400 and keep listener alive!
        let mut bad_client = tokio::net::TcpStream::connect(addr)
            .await
            .expect("connect bad");
        bad_client
            .write_all(b"GET /oauth/callback?code=evil&state=wrong_state HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n")
            .await
            .expect("write bad");
        let mut bad_resp = String::new();
        bad_client
            .read_to_string(&mut bad_resp)
            .await
            .expect("read bad");
        assert!(bad_resp.starts_with("HTTP/1.1 400 Bad Request\r\n"));
        assert!(!bad_resp.contains("[AUTH: COMPLETE]"));

        // 2. Send matching-state callback -> must succeed with 200 and security headers.
        let mut ok_client = tokio::net::TcpStream::connect(addr)
            .await
            .expect("connect ok");
        ok_client
            .write_all(b"GET /oauth/callback?code=good_code&state=expected_csrf_state HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n")
            .await
            .expect("write ok");
        let mut ok_resp = String::new();
        ok_client
            .read_to_string(&mut ok_resp)
            .await
            .expect("read ok");
        assert!(ok_resp.starts_with("HTTP/1.1 200 OK\r\n"));
        assert!(ok_resp.contains("Content-Security-Policy:"));
        assert!(ok_resp.contains("[AUTH: COMPLETE]"));

        let (raw_query, outcome) = srv.await.expect("join").expect("callback ok");
        assert_eq!(
            raw_query.expose(),
            "code=good_code&state=expected_csrf_state"
        );
        assert!(matches!(
            outcome,
            CallbackOutcome::Code { ref code, ref state }
                if code.expose() == "good_code" && state.expose() == "expected_csrf_state"
        ));
    }

    #[tokio::test]
    async fn read_bounded_response_bytes_enforces_2mib_cap_before_buffering() {
        use crate::soundboard_pack::MAX_SOUNDBOARD_UPLOAD_BYTES;

        async fn serve_once(response: Vec<u8>) -> String {
            let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
            let addr = listener.local_addr().expect("addr");
            tokio::spawn(async move {
                if let Ok((mut stream, _)) = listener.accept().await {
                    let mut req_buf = [0u8; 1024];
                    let _ = stream.read(&mut req_buf).await;
                    let _ = stream.write_all(&response).await;
                    let _ = stream.shutdown().await;
                }
            });
            format!("http://127.0.0.1:{}/media", addr.port())
        }

        let http = matrix_sdk::reqwest::Client::new();

        // 1. Declared Content-Length > 2 MiB is rejected immediately.
        let oversized_len = MAX_SOUNDBOARD_UPLOAD_BYTES + 1;
        let hdr_only = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {oversized_len}\r\nConnection: close\r\n\r\n"
        );
        let url1 = serve_once(hdr_only.into_bytes()).await;
        let resp1 = http.get(&url1).send().await.expect("send 1");
        let err1 = read_bounded_response_bytes(resp1, MAX_SOUNDBOARD_UPLOAD_BYTES)
            .await
            .expect_err("oversized Content-Length must reject");
        assert!(matches!(err1, BackendError::InvalidInput(_)));

        // 2. Chunked stream without Content-Length exceeding 2 MiB aborts mid-stream.
        let mut chunked_resp =
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n".to_vec();
        let big_chunk = vec![b'A'; MAX_SOUNDBOARD_UPLOAD_BYTES + 64];
        chunked_resp.extend_from_slice(format!("{:X}\r\n", big_chunk.len()).as_bytes());
        chunked_resp.extend_from_slice(&big_chunk);
        chunked_resp.extend_from_slice(b"\r\n0\r\n\r\n");
        let url2 = serve_once(chunked_resp).await;
        let resp2 = http.get(&url2).send().await.expect("send 2");
        let err2 = read_bounded_response_bytes(resp2, MAX_SOUNDBOARD_UPLOAD_BYTES)
            .await
            .expect_err("oversized chunked stream must abort");
        assert!(matches!(err2, BackendError::InvalidInput(_)));

        // 3. Valid <= 2 MiB payload succeeds intact.
        let payload = b"OggS\x00\x02valid-soundboard-clip";
        let mut ok_resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            payload.len()
        )
        .into_bytes();
        ok_resp.extend_from_slice(payload);
        let url3 = serve_once(ok_resp).await;
        let resp3 = http.get(&url3).send().await.expect("send 3");
        let bytes = read_bounded_response_bytes(resp3, MAX_SOUNDBOARD_UPLOAD_BYTES)
            .await
            .expect("valid payload succeeds");
        assert_eq!(bytes, payload);
    }

    #[test]
    fn create_space_request_sets_space_type_preset_topic_and_invites() {
        let req = build_create_space_request(
            "  Ops HQ  ",
            Some("  Infra coordination  "),
            &[
                " @bob:example.org ".to_owned(),
                "   ".to_owned(),
                "@bob:example.org".to_owned(),
                "@carol:matrix.org".to_owned(),
            ],
        )
        .expect("valid create_space request");

        assert_eq!(req.name.as_deref(), Some("Ops HQ"));
        assert_eq!(req.topic.as_deref(), Some("Infra coordination"));
        assert_eq!(req.preset, Some(RoomPreset::PrivateChat));
        let invite_strs: Vec<String> = req.invite.iter().map(ToString::to_string).collect();
        assert_eq!(
            invite_strs,
            vec![
                "@bob:example.org".to_owned(),
                "@carol:matrix.org".to_owned()
            ]
        );
        let raw_creation = req.creation_content.expect("creation_content set");
        let creation_val: serde_json::Value =
            serde_json::from_str(raw_creation.json().get()).expect("valid creation_content JSON");
        assert_eq!(creation_val["type"], "m.space");

        // Blank topic is omitted; empty name and invalid invites are rejected.
        let req_no_topic =
            build_create_space_request("Minimal", Some("   "), &[]).expect("minimal space");
        assert!(req_no_topic.topic.is_none());
        assert!(req_no_topic.invite.is_empty());

        assert!(matches!(
            build_create_space_request("   ", None, &[]),
            Err(BackendError::InvalidInput(_))
        ));
        assert!(matches!(
            build_create_space_request("Ops", None, &["invalid-mxid".to_owned()]),
            Err(BackendError::InvalidInput(_))
        ));
    }

    #[test]
    fn space_child_content_and_via_resolution_serialize_add_and_remove() {
        let hs = Url::parse("https://matrix.example.org:8448/").expect("hs url");
        let uid = UserId::parse("@alice:user-domain.org").expect("uid");
        let via_from_user = resolve_space_child_via(Some(&uid), &hs).expect("via from user");
        assert_eq!(via_from_user.as_str(), "user-domain.org");

        let via_from_hs = resolve_space_child_via(None, &hs).expect("via from hs");
        assert_eq!(via_from_hs.as_str(), "matrix.example.org:8448");

        let add_content = build_space_child_content_add(via_from_user);
        let add_json = serde_json::to_value(&add_content).expect("serialize add");
        assert_eq!(add_json["via"], serde_json::json!(["user-domain.org"]));

        let remove_json = build_space_child_remove_json();
        assert_eq!(remove_json, serde_json::json!({}));
    }

    #[test]
    fn read_and_validate_space_avatar_enforces_magic_bytes_ignoring_extension() {
        let dir = tempfile::TempDir::new().expect("tempdir");

        let png_path = dir.path().join("avatar.dat");
        std::fs::write(&png_path, b"\x89PNG\r\n\x1a\n\x00\x00\x00\x0dIHDR").expect("write png");
        let (bytes, mime) = read_and_validate_space_avatar(&png_path).expect("valid png");
        assert_eq!(mime, "image/png");
        assert_eq!(bytes.len(), 16);

        let fake_png_path = dir.path().join("spoofed.png");
        std::fs::write(&fake_png_path, b"<svg>not a png</svg>").expect("write spoof");
        assert!(matches!(
            read_and_validate_space_avatar(&fake_png_path),
            Err(BackendError::InvalidInput(_))
        ));
    }

    #[test]
    fn space_hierarchy_cache_respects_ttl_invalidation_and_voice_type_detection() {
        assert!(is_voice_room_type(Some(&RoomType::from(
            VOICE_ROOM_CUSTOM_TYPE
        ))));
        assert!(!is_voice_room_type(Some(&RoomType::Space)));
        assert!(!is_voice_room_type(None));

        let mut maps = SdkRuntimeMaps::default();
        let now = Instant::now();
        let preview = SpaceChildPreview {
            room_id: "!voice:matrix.org".to_owned(),
            space_id: "!ops:matrix.org".to_owned(),
            name: "War Room".to_owned(),
            topic: "48 kHz".to_owned(),
            is_voice: true,
            via: vec!["matrix.org".to_owned()],
            member_count: Some(3),
            join_rule: None,
        };
        maps.set_cached_space_hierarchy(
            "!ops:matrix.org".to_owned(),
            vec![preview.clone()],
            now + Duration::from_secs(SPACE_HIERARCHY_CACHE_TTL_SECS),
        );

        assert_eq!(
            maps.get_cached_space_hierarchy("!ops:matrix.org", now + Duration::from_secs(5)),
            Some(vec![preview.clone()])
        );
        assert_eq!(
            maps.get_cached_space_hierarchy(
                "!ops:matrix.org",
                now + Duration::from_secs(SPACE_HIERARCHY_CACHE_TTL_SECS)
            ),
            None
        );

        maps.invalidate_space_hierarchy("!ops:matrix.org");
        assert_eq!(
            maps.get_cached_space_hierarchy("!ops:matrix.org", now),
            None
        );

        maps.set_cached_space_hierarchy(
            "!ops:matrix.org".to_owned(),
            vec![preview],
            now + Duration::from_secs(SPACE_HIERARCHY_CACHE_TTL_SECS),
        );
        maps.invalidate_all_space_hierarchies();
        assert_eq!(
            maps.get_cached_space_hierarchy("!ops:matrix.org", now),
            None
        );
    }

    #[test]
    fn map_sdk_join_rule_maps_all_variants() {
        use matrix_sdk::ruma::events::room::join_rules::Restricted;
        use matrix_sdk::ruma::owned_room_id;

        assert_eq!(map_sdk_join_rule(None), RoomJoinRuleMode::Invite);
        assert_eq!(
            map_sdk_join_rule(Some(JoinRule::Invite)),
            RoomJoinRuleMode::Invite
        );
        assert_eq!(
            map_sdk_join_rule(Some(JoinRule::Public)),
            RoomJoinRuleMode::Public
        );
        assert_eq!(
            map_sdk_join_rule(Some(JoinRule::Knock)),
            RoomJoinRuleMode::Knock
        );

        let restricted = JoinRule::Restricted(Restricted::new(vec![AllowRule::room_membership(
            owned_room_id!("!space:matrix.org"),
        )]));
        assert_eq!(
            map_sdk_join_rule(Some(restricted)),
            RoomJoinRuleMode::Restricted {
                allow_space_id: "!space:matrix.org".to_owned(),
            }
        );

        let empty_restricted = JoinRule::Restricted(Restricted::new(Vec::new()));
        assert_eq!(
            map_sdk_join_rule(Some(empty_restricted)),
            RoomJoinRuleMode::Other("restricted".to_owned())
        );
    }

    #[test]
    fn apply_canonical_alias_action_maintains_canonical_and_alt_invariants() {
        use matrix_sdk::ruma::owned_room_alias_id;

        let a1 = owned_room_alias_id!("#one:matrix.org");
        let a2 = owned_room_alias_id!("#two:matrix.org");

        // Add alias to alt_aliases
        let (canon, alt, changed) = apply_canonical_alias_action(
            None,
            Vec::new(),
            &RoomAliasAction::Add {
                alias: a1.to_string(),
            },
            Some(a1.clone()),
        );
        assert!(changed);
        assert_eq!(canon, None);
        assert_eq!(alt, vec![a1.clone()]);

        // SetCanonical promotes a2 and moves a1 to alt_aliases (already in alt, no dup)
        let (canon, alt, changed) = apply_canonical_alias_action(
            Some(a1.clone()),
            vec![a2.clone()],
            &RoomAliasAction::SetCanonical {
                alias: Some(a2.to_string()),
            },
            Some(a2.clone()),
        );
        assert!(changed);
        assert_eq!(canon, Some(a2.clone()));
        assert_eq!(alt, vec![a1.clone()]);

        // Remove canonical clears it
        let (canon, alt, changed) = apply_canonical_alias_action(
            canon,
            alt,
            &RoomAliasAction::Remove {
                alias: a2.to_string(),
            },
            Some(a2.clone()),
        );
        assert!(changed);
        assert_eq!(canon, None);
        assert_eq!(alt, vec![a1]);
    }

    #[test]
    fn utd_retry_tracker_enforces_backoff_max_attempts_reset_and_capacity() {
        let mut tracker = UtdRetryTracker::new(3);
        let t0 = Instant::now();
        let k1 = ("!r1:hs".to_owned(), "sess-1".to_owned());
        let k2 = ("!r1:hs".to_owned(), "sess-2".to_owned());
        let k3 = ("!r1:hs".to_owned(), "sess-3".to_owned());
        let k4 = ("!r1:hs".to_owned(), "sess-4".to_owned());

        // Attempt 1 -> 2s backoff
        assert!(tracker.can_attempt(&k1, t0));
        assert_eq!(
            tracker.record_attempt(k1.clone(), t0),
            Some(Duration::from_secs(2))
        );
        assert_eq!(tracker.attempts(&k1), 1);
        assert!(!tracker.can_attempt(&k1, t0 + Duration::from_secs(1)));
        assert!(tracker.can_attempt(&k1, t0 + Duration::from_secs(2)));

        // Attempt 2 -> 8s backoff
        let t2 = t0 + Duration::from_secs(2);
        assert_eq!(
            tracker.record_attempt(k1.clone(), t2),
            Some(Duration::from_secs(8))
        );
        assert_eq!(tracker.attempts(&k1), 2);
        assert!(!tracker.can_attempt(&k1, t2 + Duration::from_secs(7)));
        assert!(tracker.can_attempt(&k1, t2 + Duration::from_secs(8)));

        // Attempt 3 -> 30s backoff (max attempts = 3)
        let t3 = t2 + Duration::from_secs(8);
        assert_eq!(
            tracker.record_attempt(k1.clone(), t3),
            Some(Duration::from_secs(30))
        );
        assert_eq!(tracker.attempts(&k1), 3);
        assert!(!tracker.can_attempt(&k1, t3 + Duration::from_secs(60)));
        assert_eq!(
            tracker.record_attempt(k1.clone(), t3 + Duration::from_secs(60)),
            None
        );

        // Reset on success allows retries again
        tracker.record_success(&k1);
        assert_eq!(tracker.attempts(&k1), 0);
        assert!(tracker.can_attempt(&k1, t3 + Duration::from_secs(60)));

        // Bounded capacity evicts oldest entry
        assert!(tracker.record_attempt(k1.clone(), t0).is_some());
        assert!(tracker.record_attempt(k2.clone(), t0).is_some());
        assert!(tracker.record_attempt(k3.clone(), t0).is_some());
        assert_eq!(tracker.len(), 3);
        assert!(tracker.record_attempt(k4.clone(), t0).is_some());
        assert_eq!(tracker.len(), 3);
        assert_eq!(tracker.attempts(&k1), 0);
        assert_eq!(tracker.attempts(&k4), 1);
    }

    #[test]
    fn topology_burst_throttle_emits_immediately_then_coalesces_until_cooldown() {
        let mut throttle = TopologyBurstThrottle::new(Duration::from_millis(150));
        let t0 = Instant::now();

        // First emission fires immediately with zero delay
        assert!(throttle.should_emit(t0));
        assert!(!throttle.has_pending());
        assert_eq!(throttle.remaining_cooldown(t0), None);

        // Rapid burst within 150ms cooldown coalesces
        assert!(!throttle.should_emit(t0 + Duration::from_millis(10)));
        assert!(throttle.has_pending());
        assert_eq!(
            throttle.remaining_cooldown(t0 + Duration::from_millis(10)),
            Some(Duration::from_millis(140))
        );
        assert!(!throttle.should_emit(t0 + Duration::from_millis(100)));
        assert!(throttle.has_pending());

        // Post-cooldown emission fires cleanly
        assert!(throttle.should_emit(t0 + Duration::from_millis(150)));
        assert!(!throttle.has_pending());
        assert_eq!(
            throttle.remaining_cooldown(t0 + Duration::from_millis(150)),
            None
        );
    }

    #[test]
    fn member_display_name_cache_stores_negative_hits_and_enforces_cap() {
        let mut maps = SdkRuntimeMaps::default();
        let t0 = Instant::now();

        // Positive hit
        maps.record_member_display_name("!r1:hs", "@alice:hs", Some("Alice".to_owned()), t0);
        assert_eq!(
            maps.get_cached_member_display_name(
                "!r1:hs",
                "@alice:hs",
                t0 + Duration::from_secs(10)
            ),
            Some(Some("Alice".to_owned()))
        );

        // Negative hit cached within NEGATIVE_DISPLAY_NAME_TTL, expires after
        maps.record_member_display_name("!r1:hs", "@ghost:hs", None, t0);
        assert_eq!(
            maps.get_cached_member_display_name(
                "!r1:hs",
                "@ghost:hs",
                t0 + Duration::from_secs(10)
            ),
            Some(None)
        );
        assert_eq!(
            maps.get_cached_member_display_name(
                "!r1:hs",
                "@ghost:hs",
                t0 + NEGATIVE_DISPLAY_NAME_TTL
            ),
            None
        );

        // Bounded capacity
        for idx in 0..(MAX_MEMBER_DISPLAY_NAME_CACHE_ENTRIES + 16) {
            maps.record_member_display_name(
                "!r1:hs",
                &format!("@u{idx}:hs"),
                Some(format!("User {idx}")),
                t0,
            );
        }
        assert_eq!(
            maps.member_display_name_cache.len(),
            MAX_MEMBER_DISPLAY_NAME_CACHE_ENTRIES
        );
        assert!(maps.display_name_cache.len() <= MAX_MEMBER_DISPLAY_NAME_CACHE_ENTRIES);
    }

    #[test]
    fn pending_space_child_and_created_room_overlays_bridge_until_sync_and_expire() {
        let mut maps = SdkRuntimeMaps::default();
        let t0 = Instant::now();

        maps.record_pending_space_child(
            "!space:hs".to_owned(),
            "!voice:hs".to_owned(),
            PendingSpaceChildAction::Upsert {
                via: vec!["hs".to_owned()],
                order: Some("000010".to_owned()),
                suggested: true,
            },
            t0,
        );
        maps.record_pending_created_room(
            "!voice:hs".to_owned(),
            PendingCreatedRoomMeta {
                space_id: Some("!space:hs".to_owned()),
                name: "Lounge".to_owned(),
                topic: "Voice".to_owned(),
                kind: RoomKind::Voice,
                is_encrypted: false,
                recorded_at: t0,
            },
        );

        // Before sync catches up, reconciled children inject the new channel into !space:hs.
        let empty_synced = BTreeMap::new();
        let merged =
            maps.reconcile_space_children("!space:hs", &empty_synced, t0 + Duration::from_secs(1));
        assert_eq!(
            merged.get("!voice:hs"),
            Some(&SyncedSpaceChild {
                via: vec!["hs".to_owned()],
                order: Some("000010".to_owned()),
                suggested: true,
            })
        );

        // Before room_type/name syncs, created-room metadata preserves Voice kind & name.
        assert!(maps
            .reconcile_created_room(
                "!voice:hs",
                false,
                RoomKind::Text,
                t0 + Duration::from_secs(1)
            )
            .is_some());
        // If room wasn't in `client.rooms()` yet, remaining_pending_created_rooms surfaces it.
        let remaining =
            maps.remaining_pending_created_rooms(&HashSet::new(), t0 + Duration::from_secs(1));
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].0, "!voice:hs");

        // Once sync delivers matching m.space.child and hydrated RoomInfo, overlays clear.
        let mut synced = BTreeMap::new();
        synced.insert(
            "!voice:hs".to_owned(),
            SyncedSpaceChild {
                via: vec!["hs".to_owned()],
                order: Some("000010".to_owned()),
                suggested: true,
            },
        );
        let after_sync =
            maps.reconcile_space_children("!space:hs", &synced, t0 + Duration::from_secs(2));
        assert_eq!(after_sync, synced);
        assert!(maps.pending_space_children.is_empty());
        assert!(maps
            .reconcile_created_room(
                "!voice:hs",
                true,
                RoomKind::Voice,
                t0 + Duration::from_secs(2)
            )
            .is_none());
        assert!(maps.pending_created_rooms.is_empty());

        // Pending remove overrides stale synced entry until sync drops it, and TTL expires stale overlays.
        maps.record_pending_space_child(
            "!space:hs".to_owned(),
            "!voice:hs".to_owned(),
            PendingSpaceChildAction::Remove,
            t0 + Duration::from_secs(3),
        );
        let after_remove =
            maps.reconcile_space_children("!space:hs", &synced, t0 + Duration::from_secs(4));
        assert!(!after_remove.contains_key("!voice:hs"));

        let after_ttl = maps.reconcile_space_children(
            "!space:hs",
            &synced,
            t0 + Duration::from_secs(3) + PENDING_TOPOLOGY_OVERLAY_TTL,
        );
        assert!(after_ttl.contains_key("!voice:hs"));
    }

    #[test]
    fn native_sliding_sync_required_state_uses_lazy_and_me_member_filters_only() {
        let required = build_native_sliding_sync_required_state();
        assert!(
            required.contains(&(StateEventType::RoomMember, "$LAZY".to_owned())),
            "Sliding Sync required_state must request (m.room.member, $LAZY)"
        );
        assert!(
            required.contains(&(StateEventType::RoomMember, "$ME".to_owned())),
            "Sliding Sync required_state must request (m.room.member, $ME)"
        );
        assert!(
            !required.contains(&(StateEventType::RoomMember, "*".to_owned())),
            "Sliding Sync required_state must NEVER request (m.room.member, *)"
        );
    }

    #[test]
    fn pending_direct_rooms_cover_new_dm_and_accept_invite_before_m_direct_syncs() {
        let mut maps = SdkRuntimeMaps::default();
        let t0 = Instant::now();

        // 1. Outgoing DM creation: before `m.direct` echoes back, room is still classified as DM/Invited.
        maps.record_pending_direct_room(
            "!dm-new:hs".to_owned(),
            "@bob:hs".to_owned(),
            DmPeerStatus::Invited,
            t0,
        );
        let (is_direct, peer, pending_status) = resolve_topology_dm_classification(
            &mut maps,
            "!dm-new:hs",
            false,
            &[],
            t0 + Duration::from_secs(1),
        );
        assert!(is_direct);
        assert_eq!(peer.as_deref(), Some("@bob:hs"));
        assert_eq!(pending_status, Some(DmPeerStatus::Invited));
        // Brand-new local room has 0 hydrated members/counts; fallback preserves Invited (never Left).
        assert_eq!(
            resolve_dm_peer_status_from_facts(None, 0, 0, pending_status, false),
            DmPeerStatus::Invited
        );

        // Once `m.direct` echoes back, pending overlay clears cleanly and uses synced targets.
        let synced_targets = vec!["@bob:hs".to_owned()];
        let (is_direct_synced, peer_synced, pending_after) = resolve_topology_dm_classification(
            &mut maps,
            "!dm-new:hs",
            true,
            &synced_targets,
            t0 + Duration::from_secs(2),
        );
        assert!(is_direct_synced);
        assert_eq!(peer_synced.as_deref(), Some("@bob:hs"));
        assert_eq!(pending_after, None);
        assert!(!maps.has_pending_direct_room("!dm-new:hs"));

        // 2. Direct invite acceptance: before `m.direct` echoes back, room stays DM/Joined.
        maps.record_pending_direct_room(
            "!dm-accepted:hs".to_owned(),
            "@carol:hs".to_owned(),
            DmPeerStatus::Joined,
            t0,
        );
        maps.record_dm_peer_proven_joined("!dm-accepted:hs".to_owned(), "@carol:hs".to_owned(), t0);
        let (acc_direct, acc_peer, acc_status) = resolve_topology_dm_classification(
            &mut maps,
            "!dm-accepted:hs",
            false,
            &[],
            t0 + Duration::from_secs(1),
        );
        assert!(acc_direct);
        assert_eq!(acc_peer.as_deref(), Some("@carol:hs"));
        assert_eq!(acc_status, Some(DmPeerStatus::Joined));
        assert_eq!(
            resolve_dm_peer_status_from_facts(None, 1, 1, acc_status, true),
            DmPeerStatus::Joined
        );

        // Even if `m.direct` echoes back while `m.room.member` is still lagging, proven-joined keeps Joined.
        let carol_targets = vec!["@carol:hs".to_owned()];
        let (acc_direct_synced, acc_peer_synced, acc_pending_after) =
            resolve_topology_dm_classification(
                &mut maps,
                "!dm-accepted:hs",
                true,
                &carol_targets,
                t0 + Duration::from_secs(2),
            );
        assert!(acc_direct_synced);
        assert_eq!(acc_peer_synced.as_deref(), Some("@carol:hs"));
        assert_eq!(acc_pending_after, None);
        assert_eq!(
            resolve_dm_peer_status_from_facts(
                Some(&MembershipState::Invite),
                1,
                1,
                None,
                maps.is_dm_peer_proven_joined("!dm-accepted:hs", "@carol:hs"),
            ),
            DmPeerStatus::Joined
        );

        // Pending direct room expires after PENDING_TOPOLOGY_OVERLAY_TTL if never echoed.
        maps.record_pending_direct_room(
            "!dm-exp:hs".to_owned(),
            "@dave:hs".to_owned(),
            DmPeerStatus::Invited,
            t0,
        );
        let (exp_direct, exp_peer, exp_status) = resolve_topology_dm_classification(
            &mut maps,
            "!dm-exp:hs",
            false,
            &[],
            t0 + PENDING_TOPOLOGY_OVERLAY_TTL,
        );
        assert!(!exp_direct);
        assert_eq!(exp_peer, None);
        assert_eq!(exp_status, None);
    }

    #[test]
    fn dm_member_transitions_and_self_healing_status_reconcile_cleanly() {
        let mut maps = SdkRuntimeMaps::default();
        let t0 = Instant::now();
        maps.record_pending_direct_room(
            "!dm:hs".to_owned(),
            "@bob:hs".to_owned(),
            DmPeerStatus::Invited,
            t0,
        );

        // Non-DM room membership events never trigger DM refresh.
        assert!(!apply_dm_member_transition(
            &mut maps,
            "!space-room:hs",
            "@stranger:hs",
            false,
            false,
            false,
            Some(&MembershipState::Invite),
            &MembershipState::Join,
            t0,
        ));

        // Profile edit (Join -> Join) does not trigger refresh.
        assert!(!apply_dm_member_transition(
            &mut maps,
            "!dm:hs",
            "@bob:hs",
            false,
            true,
            true,
            Some(&MembershipState::Join),
            &MembershipState::Join,
            t0,
        ));

        // Peer Invite -> Join flips pending status to Joined and records proof.
        assert!(apply_dm_member_transition(
            &mut maps,
            "!dm:hs",
            "@bob:hs",
            false,
            false,
            false,
            Some(&MembershipState::Invite),
            &MembershipState::Join,
            t0 + Duration::from_secs(1),
        ));
        assert!(maps.is_dm_peer_proven_joined("!dm:hs", "@bob:hs"));
        assert_eq!(
            maps.pending_direct_rooms.get("!dm:hs").map(|m| m.status),
            Some(DmPeerStatus::Joined)
        );

        // Lagging member state (Invite) self-heals to Joined when peer is proven joined or joined_count >= 2.
        assert_eq!(
            resolve_dm_peer_status_from_facts(Some(&MembershipState::Invite), 1, 1, None, true),
            DmPeerStatus::Joined
        );
        assert_eq!(
            resolve_dm_peer_status_from_facts(Some(&MembershipState::Invite), 2, 0, None, false),
            DmPeerStatus::Joined
        );
        assert_eq!(
            resolve_dm_peer_status_from_facts(Some(&MembershipState::Invite), 1, 1, None, false),
            DmPeerStatus::Invited
        );

        // Peer Join -> Leave clears proof and marks pending status Left.
        assert!(apply_dm_member_transition(
            &mut maps,
            "!dm:hs",
            "@bob:hs",
            false,
            true,
            true,
            Some(&MembershipState::Join),
            &MembershipState::Leave,
            t0 + Duration::from_secs(2),
        ));
        assert!(!maps.is_dm_peer_proven_joined("!dm:hs", "@bob:hs"));
        assert_eq!(
            maps.pending_direct_rooms.get("!dm:hs").map(|m| m.status),
            Some(DmPeerStatus::Left)
        );

        // Re-invite clears any stale proof and moves back to Invited.
        maps.record_dm_peer_proven_joined(
            "!dm:hs".to_owned(),
            "@bob:hs".to_owned(),
            t0 + Duration::from_secs(3),
        );
        assert!(apply_dm_member_transition(
            &mut maps,
            "!dm:hs",
            "@bob:hs",
            false,
            true,
            true,
            Some(&MembershipState::Leave),
            &MembershipState::Invite,
            t0 + Duration::from_secs(4),
        ));
        assert!(!maps.is_dm_peer_proven_joined("!dm:hs", "@bob:hs"));
        assert_eq!(
            maps.pending_direct_rooms.get("!dm:hs").map(|m| m.status),
            Some(DmPeerStatus::Invited)
        );

        // Own Leave clears pending overlay and proof map.
        assert!(apply_dm_member_transition(
            &mut maps,
            "!dm:hs",
            "@alice:hs",
            true,
            false,
            false,
            Some(&MembershipState::Join),
            &MembershipState::Leave,
            t0 + Duration::from_secs(5),
        ));
        assert!(!maps.has_pending_direct_room("!dm:hs"));
    }

    #[test]
    fn direct_content_contains_room_and_dm_member_refresh_cooldown_behave_correctly() {
        let peer_uid = UserId::parse("@bob:hs").expect("peer uid");
        let room_a = RoomId::parse("!dm-a:hs").expect("room a");
        let room_b = RoomId::parse("!dm-b:hs").expect("room b");
        let mut content = DirectEventContent::default();
        content
            .0
            .entry(peer_uid.clone().into())
            .or_default()
            .push(room_a.clone());
        assert!(direct_content_contains_room(&content, &peer_uid, &room_a));
        assert!(!direct_content_contains_room(&content, &peer_uid, &room_b));

        let mut maps = SdkRuntimeMaps::default();
        let t0 = Instant::now();
        assert!(maps.try_begin_dm_member_refresh("!dm-a:hs", t0));
        assert!(!maps.try_begin_dm_member_refresh("!dm-a:hs", t0 + Duration::from_secs(5)));
        assert!(maps.try_begin_dm_member_refresh("!dm-a:hs", t0 + DM_MEMBER_REFRESH_COOLDOWN));
    }

    #[test]
    fn msc3245_voice_note_metadata_serializes_msc3245_and_msc1767_fields() {
        use matrix_sdk::ruma::events::room::{
            message::{
                AudioMessageEventContent, UnstableAmplitude, UnstableAudioDetailsContentBlock,
                UnstableVoiceContentBlock,
            },
            MediaSource,
        };

        let unit = normalize_msc3245_waveform_to_unit(&[0, 512, 1024, 2000]);
        assert_eq!(unit, vec![0.0, 0.5, 1.0, 1.0]);

        let waveform: Vec<UnstableAmplitude> = unit
            .iter()
            .map(|v| ((*v).clamp(0.0, 1.0) * f32::from(UnstableAmplitude::MAX)) as u16)
            .map(Into::into)
            .collect();
        let mut content = AudioMessageEventContent::new(
            "voice-note.wav".to_owned(),
            MediaSource::Plain("mxc://example.org/voice123".into()),
        );
        content.audio = Some(UnstableAudioDetailsContentBlock::new(
            Duration::from_millis(1_500),
            waveform,
        ));
        content.voice = Some(UnstableVoiceContentBlock::new());

        let wrapped = RoomMessageEventContent::new(MessageType::Audio(content));
        let json = serde_json::to_value(&wrapped).expect("serialize voice note content");
        assert_eq!(json["msgtype"], "m.audio");
        assert_eq!(json["org.matrix.msc3245.voice"], serde_json::json!({}));
        assert_eq!(json["org.matrix.msc1767.audio"]["duration"], 1500);
        assert_eq!(
            json["org.matrix.msc1767.audio"]["waveform"],
            serde_json::json!([0, 512, 1024, 1024])
        );
    }

    #[test]
    fn homeserver_discovery_parses_prompt_create_and_account_management_uri() {
        let meta_with_create: AuthorizationServerMetadata =
            serde_json::from_value(serde_json::json!({
                "issuer": "https://account.matrix.org/",
                "authorization_endpoint": "https://account.matrix.org/oauth2/authorize",
                "token_endpoint": "https://account.matrix.org/oauth2/token",
                "registration_endpoint": "https://account.matrix.org/oauth2/registration",
                "response_types_supported": ["code"],
                "response_modes_supported": ["query", "fragment"],
                "grant_types_supported": ["authorization_code", "refresh_token"],
                "revocation_endpoint": "https://account.matrix.org/oauth2/revoke",
                "code_challenge_methods_supported": ["S256"],
                "account_management_uri": "https://account.matrix.org/account",
                "prompt_values_supported": ["create"]
            }))
            .expect("deserialize metadata with create prompt");

        let disc = homeserver_discovery_from_oauth_metadata(
            "matrix.org",
            "https://matrix-client.matrix.org".to_owned(),
            &meta_with_create,
            false,
        );
        assert!(disc.oauth_supported);
        assert!(disc.oauth_create_account_supported);
        assert_eq!(
            disc.account_management_url.as_deref(),
            Some("https://account.matrix.org/account")
        );

        let meta_without_create: AuthorizationServerMetadata =
            serde_json::from_value(serde_json::json!({
                "issuer": "https://auth.example.org/",
                "authorization_endpoint": "https://auth.example.org/authorize",
                "token_endpoint": "https://auth.example.org/token",
                "response_types_supported": ["code"],
                "response_modes_supported": ["query", "fragment"],
                "grant_types_supported": ["authorization_code", "refresh_token"],
                "revocation_endpoint": "https://auth.example.org/revoke",
                "code_challenge_methods_supported": ["S256"]
            }))
            .expect("deserialize metadata without create prompt");

        let disc2 = homeserver_discovery_from_oauth_metadata(
            "example.org",
            "https://matrix.example.org".to_owned(),
            &meta_without_create,
            true,
        );
        assert!(disc2.oauth_supported);
        assert!(!disc2.oauth_create_account_supported);
        assert_eq!(disc2.account_management_url, None);
    }

    #[tokio::test]
    async fn wait_for_oauth_callback_does_not_stall_on_idle_preconnect_socket() {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind loopback");
        let addr = listener.local_addr().expect("local_addr");
        let (_cancel_tx, cancel_rx) = watch::channel(false);

        let server_task = tokio::spawn(async move {
            wait_for_oauth_callback(listener, "expected-csrf-state-123", cancel_rx).await
        });

        // Open an idle browser preconnect socket that sends zero bytes and stays open.
        let _idle_preconnect = TcpStream::connect(addr).await.expect("preconnect");
        tokio::time::sleep(Duration::from_millis(20)).await;

        // Open a second socket delivering the real OAuth redirect callback.
        let mut callback_sock = TcpStream::connect(addr).await.expect("callback connect");
        callback_sock
            .write_all(
                b"GET /oauth/callback?code=authcode999&state=expected-csrf-state-123 HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n",
            )
            .await
            .expect("write callback");

        let result = tokio::time::timeout(Duration::from_secs(2), server_task)
            .await
            .expect("callback must complete without 5s preconnect stall")
            .expect("join server task")
            .expect("valid oauth callback");

        assert!(matches!(result.1, CallbackOutcome::Code { .. }));
    }

    #[test]
    fn clean_session_store_files_removes_stale_store_while_preserving_drafts_prefs() {
        let dir = tempfile::TempDir::new().expect("tempdir");
        let enc = dir.path().join(SESSION_ENVELOPE_FILENAME);
        let crypto_db = dir.path().join("matrix-sdk-crypto.sqlite3");
        let state_wal = dir.path().join("matrix-sdk-state.sqlite3-wal");
        let prefs = dir.path().join("rtc_prefs.json");
        std::fs::write(&enc, b"enc").expect("write enc");
        std::fs::write(&crypto_db, b"db").expect("write db");
        std::fs::write(&state_wal, b"wal").expect("write wal");
        std::fs::write(
            &prefs,
            b"{\"room_drafts\":{\"!r:hs\":{\"body\":\"draft\"}}}",
        )
        .expect("write prefs");

        clean_session_store_files(dir.path());

        assert!(!enc.exists());
        assert!(!crypto_db.exists());
        assert!(!state_wal.exists());
        assert!(
            prefs.is_file(),
            "rtc_prefs.json with room_drafts must remain intact"
        );
    }

    #[test]
    fn typing_request_sets_30s_ttl_and_read_receipt_helpers_resolve_newer_event() {
        assert!(TYPING_DEBOUNCE_WINDOW < Duration::from_secs(15));
        assert!(Duration::from_secs(15) < TYPING_SERVER_TTL);
        assert_eq!(TYPING_SERVER_TTL, Duration::from_secs(30));

        let uid = matrix_sdk::ruma::user_id!("@alice:matrix.org").to_owned();
        let rid = matrix_sdk::ruma::room_id!("!room1:matrix.org").to_owned();

        let yes_req = build_typing_request(uid.clone(), rid.clone(), true);
        match yes_req.state {
            create_typing_event_v3::Typing::Yes(info) => {
                assert_eq!(info.timeout, Duration::from_secs(30));
            }
            other => panic!("expected Typing::Yes(30s), got {other:?}"),
        }

        let no_req = build_typing_request(uid, rid, false);
        assert!(matches!(no_req.state, create_typing_event_v3::Typing::No));

        assert_eq!(read_receipt_type(true), CreateReceiptType::ReadPrivate);
        assert_eq!(read_receipt_type(false), CreateReceiptType::Read);

        let mk_item = |eid: &str| TimelineEventItem {
            event_id: eid.to_owned(),
            room_id: "!r:hs".to_owned(),
            sender: "@bob:hs".to_owned(),
            sender_display_name: None,
            timestamp_ms: 1000,
            formatted_time: "00:00:01".to_owned(),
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
        let items = vec![mk_item("$e1"), mk_item("$e2"), mk_item("$e3")];
        assert_eq!(
            resolve_newer_last_read_event_id(
                &items,
                Some("$e1".to_owned()),
                Some(("$e2".to_owned(), Some(100))),
                Some(("$e3".to_owned(), Some(200))),
            ),
            Some("$e3".to_owned())
        );
        assert_eq!(
            resolve_newer_last_read_event_id(
                &items,
                Some("$e3".to_owned()),
                Some(("$e1".to_owned(), Some(100))),
                None,
            ),
            Some("$e3".to_owned())
        );
    }

    #[test]
    fn parse_incoming_call_notification_json_handles_msc4075_and_legacy_call_notify() {
        let msc4075_ring = serde_json::json!({
            "type": MSC4075_RTC_NOTIFICATION_EVENT_TYPE,
            "event_id": "$call1",
            "sender": "@bob:matrix.org",
            "origin_server_ts": 1_733_130_000_000u64,
            "content": {
                "sender_ts": 1_733_130_001_000u64,
                "lifetime": 60_000u64,
                "notification_type": "ring",
                "m.mentions": { "room": true }
            }
        });
        let parsed = parse_incoming_call_notification_json(&msc4075_ring).expect("msc4075 ring");
        assert_eq!(parsed.event_id, "$call1");
        assert_eq!(parsed.sender, "@bob:matrix.org");
        assert_eq!(parsed.notification_type, CallNotificationType::Ring);
        assert_eq!(parsed.lifetime_ms, 60_000);

        let stable_notify = serde_json::json!({
            "type": STABLE_RTC_NOTIFICATION_EVENT_TYPE,
            "event_id": "$call2",
            "sender": "@carol:matrix.org",
            "origin_server_ts": 1_733_130_000_000u64,
            "content": {
                "sender_ts": 1_733_130_000_500u64,
                "lifetime": 30_000u64,
                "notification_type": "notification"
            }
        });
        let parsed_stable =
            parse_incoming_call_notification_json(&stable_notify).expect("stable notify");
        assert_eq!(
            parsed_stable.notification_type,
            CallNotificationType::Notify
        );
        assert_eq!(parsed_stable.lifetime_ms, 30_000);

        let legacy = serde_json::json!({
            "type": LEGACY_CALL_NOTIFY_EVENT_TYPE,
            "event_id": "$call3",
            "sender": "@dave:matrix.org",
            "origin_server_ts": 1_733_130_000_000u64,
            "content": {
                "call_id": "abc",
                "application": "m.call",
                "notify_type": "ring",
                "m.mentions": { "room": true }
            }
        });
        let parsed_legacy = parse_incoming_call_notification_json(&legacy).expect("legacy notify");
        assert_eq!(parsed_legacy.notification_type, CallNotificationType::Ring);

        let unrelated = serde_json::json!({
            "type": "m.room.message",
            "event_id": "$msg1",
            "sender": "@bob:matrix.org",
            "content": { "msgtype": "m.text", "body": "hi" }
        });
        assert!(parse_incoming_call_notification_json(&unrelated).is_none());
    }

    #[test]
    fn msc4310_decline_payload_and_call_summary_history_synthesis() {
        let content = build_msc4310_decline_content("$ring42");
        assert_eq!(content["m.relates_to"]["rel_type"], "m.reference");
        assert_eq!(content["m.relates_to"]["event_id"], "$ring42");

        let decline_ev = serde_json::json!({
            "type": MSC4310_RTC_DECLINE_EVENT_TYPE,
            "event_id": "$dec1",
            "sender": "@bob:matrix.org",
            "origin_server_ts": 1_733_130_005_000u64,
            "content": content,
        });
        let parsed_decline = parse_call_decline_json(&decline_ev).expect("valid msc4310 decline");
        assert_eq!(parsed_decline.notification_event_id, "$ring42");
        assert_eq!(parsed_decline.sender, "@bob:matrix.org");

        let stable_decline_ev = serde_json::json!({
            "type": STABLE_RTC_DECLINE_EVENT_TYPE,
            "event_id": "$dec2",
            "sender": "@bob:matrix.org",
            "origin_server_ts": 1_733_130_006_000u64,
            "content": {
                "m.relates_to": {
                    "rel_type": "m.reference",
                    "event_id": "$ring99"
                }
            }
        });
        assert_eq!(
            parse_call_decline_json(&stable_decline_ev)
                .expect("stable decline")
                .notification_event_id,
            "$ring99"
        );

        let bad_rel = serde_json::json!({
            "type": MSC4310_RTC_DECLINE_EVENT_TYPE,
            "event_id": "$dec_bad",
            "sender": "@bob:matrix.org",
            "content": { "m.relates_to": { "rel_type": "m.replace", "event_id": "$ring42" } }
        });
        assert!(parse_call_decline_json(&bad_rel).is_none());

        // Call summary m.notice construction & parsing
        let summary_content = build_call_summary_message_content(252, "@alice:matrix.org");
        assert_eq!(summary_content["msgtype"], "m.notice");
        assert_eq!(summary_content["body"], "Call ended · 04:12");
        let summary_ev = serde_json::json!({
            "type": "m.room.message",
            "event_id": "$sum1",
            "sender": "@alice:matrix.org",
            "origin_server_ts": 1_733_130_260_000u64,
            "content": summary_content,
        });
        let parsed_summary = parse_call_summary_from_json(&summary_ev).expect("call summary");
        assert_eq!(parsed_summary.kind, CallNoticeKind::Ended);
        assert_eq!(parsed_summary.duration_secs, Some(252));
        assert_eq!(parsed_summary.caller_mxid, "@alice:matrix.org");

        // History synthesis: declined ring -> Declined, expired unanswered ring -> Missed,
        // ring followed by Ended summary -> skipped.
        let notifications = vec![
            ParsedCallNotification {
                event_id: "$ring42".to_owned(),
                sender: "@alice:matrix.org".to_owned(),
                sender_device_id: None,
                notification_type: CallNotificationType::Ring,
                origin_ts_ms: 1_733_130_000_000,
                sender_ts_ms: None,
                lifetime_ms: 60_000,
            },
            ParsedCallNotification {
                event_id: "$ring_missed".to_owned(),
                sender: "@alice:matrix.org".to_owned(),
                sender_device_id: None,
                notification_type: CallNotificationType::Ring,
                origin_ts_ms: 1_733_120_000_000,
                sender_ts_ms: None,
                lifetime_ms: 60_000,
            },
            ParsedCallNotification {
                event_id: "$ring_answered".to_owned(),
                sender: "@alice:matrix.org".to_owned(),
                sender_device_id: None,
                notification_type: CallNotificationType::Ring,
                origin_ts_ms: 1_733_130_200_000,
                sender_ts_ms: None,
                lifetime_ms: 60_000,
            },
        ];
        let mut declines = BTreeMap::new();
        declines.insert("$ring42".to_owned(), parsed_decline);
        let existing_items = vec![build_call_notice_timeline_item(
            "$sum1".to_owned(),
            "!dm:matrix.org".to_owned(),
            "@alice:matrix.org".to_owned(),
            Some("Alice".to_owned()),
            1_733_130_260_000,
            CallNoticeKind::Ended,
            "@alice:matrix.org".to_owned(),
            Some("Alice".to_owned()),
            Some(252),
            None,
        )];
        let names = HashMap::from([
            ("@alice:matrix.org".to_owned(), Some("Alice".to_owned())),
            ("@bob:matrix.org".to_owned(), Some("Bob".to_owned())),
        ]);
        let synthesized = synthesize_call_notices_from_history(
            "!dm:matrix.org",
            true,
            Some("@bob:matrix.org"),
            &existing_items,
            &notifications,
            &declines,
            &[],
            1_733_140_000_000,
            &names,
        );
        assert_eq!(synthesized.len(), 2);
        assert!(matches!(
            &synthesized[0].payload,
            TimelinePayload::SystemCallNotice {
                kind: CallNoticeKind::Declined,
                notification_event_id: Some(eid),
                ..
            } if eid == "$ring42"
        ));
        assert!(matches!(
            &synthesized[1].payload,
            TimelinePayload::SystemCallNotice {
                kind: CallNoticeKind::Missed,
                notification_event_id: Some(eid),
                ..
            } if eid == "$ring_missed"
        ));
    }

    #[test]
    fn history_call_notice_synthesis_strictly_dm_only_skips_answered_self_initiated_and_long_calls()
    {
        let base_ts = 1_733_500_000_000u64;
        let notifications = vec![
            // 1. Self-initiated outbound ring (sender == local_user_id) -> NEVER Missed.
            ParsedCallNotification {
                event_id: "$ring-self".to_owned(),
                sender: "@bob:matrix.org".to_owned(),
                sender_device_id: None,
                notification_type: CallNotificationType::Ring,
                origin_ts_ms: base_ts,
                sender_ts_ms: None,
                lifetime_ms: 60_000,
            },
            // 2. Incoming ring answered via local call.member join (no Call ended summary) -> NEVER Missed.
            ParsedCallNotification {
                event_id: "$ring-joined".to_owned(),
                sender: "@alice:matrix.org".to_owned(),
                sender_device_id: None,
                notification_type: CallNotificationType::Ring,
                origin_ts_ms: base_ts + 200_000,
                sender_ts_ms: None,
                lifetime_ms: 60_000,
            },
            // 3. Incoming ring answered with a 25-minute persisted Call ended summary -> NEVER Missed.
            ParsedCallNotification {
                event_id: "$ring-long-call".to_owned(),
                sender: "@alice:matrix.org".to_owned(),
                sender_device_id: None,
                notification_type: CallNotificationType::Ring,
                origin_ts_ms: base_ts + 500_000,
                sender_ts_ms: None,
                lifetime_ms: 60_000,
            },
            // 4. Duplicate genuine missed ring -> emitted EXACTLY once.
            ParsedCallNotification {
                event_id: "$ring-real-miss".to_owned(),
                sender: "@alice:matrix.org".to_owned(),
                sender_device_id: None,
                notification_type: CallNotificationType::Ring,
                origin_ts_ms: base_ts + 3_000_000,
                sender_ts_ms: None,
                lifetime_ms: 60_000,
            },
            ParsedCallNotification {
                event_id: "$ring-real-miss".to_owned(),
                sender: "@alice:matrix.org".to_owned(),
                sender_device_id: None,
                notification_type: CallNotificationType::Ring,
                origin_ts_ms: base_ts + 3_000_000,
                sender_ts_ms: None,
                lifetime_ms: 60_000,
            },
        ];
        let existing_items = vec![build_call_notice_timeline_item(
            "$sum-long".to_owned(),
            "!dm:matrix.org".to_owned(),
            "@alice:matrix.org".to_owned(),
            Some("Alice".to_owned()),
            base_ts + 500_000 + 1_505_000, // 25 min 5 sec after ring
            CallNoticeKind::Ended,
            "@alice:matrix.org".to_owned(),
            Some("Alice".to_owned()),
            Some(1_500), // 25 min duration
            None,
        )];
        let local_joins = vec![base_ts + 205_000];
        let names = HashMap::from([
            ("@alice:matrix.org".to_owned(), Some("Alice".to_owned())),
            ("@bob:matrix.org".to_owned(), Some("Bob".to_owned())),
        ]);

        // Group room / Space voice channel (`is_direct == false`) -> ZERO notices.
        let group_out = synthesize_call_notices_from_history(
            "!voice:matrix.org",
            false,
            Some("@bob:matrix.org"),
            &existing_items,
            &notifications,
            &BTreeMap::new(),
            &local_joins,
            base_ts + 4_000_000,
            &names,
        );
        assert!(group_out.is_empty());

        // 1:1 DM (`is_direct == true`) -> ONLY the single deduplicated `$ring-real-miss`.
        let dm_out = synthesize_call_notices_from_history(
            "!dm:matrix.org",
            true,
            Some("@bob:matrix.org"),
            &existing_items,
            &notifications,
            &BTreeMap::new(),
            &local_joins,
            base_ts + 4_000_000,
            &names,
        );
        assert_eq!(dm_out.len(), 1);
        assert_eq!(dm_out[0].event_id, "$ring-real-miss:call");
        assert_eq!(dm_out[0].timestamp_ms, base_ts + 3_000_000);
        assert!(matches!(
            dm_out[0].payload,
            TimelinePayload::SystemCallNotice {
                kind: CallNoticeKind::Missed,
                ..
            }
        ));
    }

    #[tokio::test]
    async fn verification_state_watcher_deduplicates_repeated_unknown_emits_transitions_and_exits_on_stream_end(
    ) {
        // Unit check on transition helper: initial Unknown and repeated identical states do not emit.
        let mut last_state = None;
        assert!(!should_emit_verification_state_change(
            &mut last_state,
            VerificationState::Unknown
        ));
        assert!(!should_emit_verification_state_change(
            &mut last_state,
            VerificationState::Unknown
        ));
        assert!(should_emit_verification_state_change(
            &mut last_state,
            VerificationState::Unverified
        ));
        assert!(!should_emit_verification_state_change(
            &mut last_state,
            VerificationState::Unverified
        ));
        assert!(should_emit_verification_state_change(
            &mut last_state,
            VerificationState::Verified
        ));
        assert!(!should_emit_verification_state_change(
            &mut last_state,
            VerificationState::Verified
        ));
        // Transitioning back to Unknown emits once, then deduplicates subsequent Unknowns.
        assert!(should_emit_verification_state_change(
            &mut last_state,
            VerificationState::Unknown
        ));
        assert!(!should_emit_verification_state_change(
            &mut last_state,
            VerificationState::Unknown
        ));

        // Channel-backed stream check: repeated Unknown never spins, real transitions emit
        // immediately, and closing the stream (`None`) terminates the task cleanly.
        let (state_tx, state_rx) = tokio::sync::mpsc::unbounded_channel();
        let (emitted_tx, mut emitted_rx) = tokio::sync::mpsc::unbounded_channel();

        let stream = futures_util::stream::unfold(state_rx, |mut rx| async move {
            rx.recv().await.map(|state| (state, rx))
        });
        let handle = tokio::spawn(drive_verification_state_stream(stream, move |state| {
            let emitted_tx = emitted_tx.clone();
            async move { emitted_tx.send(state).is_ok() }
        }));

        for _ in 0..5 {
            state_tx.send(VerificationState::Unknown).unwrap();
        }
        state_tx.send(VerificationState::Unverified).unwrap();
        state_tx.send(VerificationState::Unverified).unwrap();
        state_tx.send(VerificationState::Verified).unwrap();
        state_tx.send(VerificationState::Verified).unwrap();

        let first = tokio::time::timeout(Duration::from_secs(1), emitted_rx.recv())
            .await
            .expect("Unverified transition should emit immediately");
        assert_eq!(first, Some(VerificationState::Unverified));

        let second = tokio::time::timeout(Duration::from_secs(1), emitted_rx.recv())
            .await
            .expect("Verified transition should emit immediately");
        assert_eq!(second, Some(VerificationState::Verified));

        // Dropping the sender yields `None` on the stream and must terminate the watcher task.
        drop(state_tx);
        tokio::time::timeout(Duration::from_secs(1), handle)
            .await
            .expect("watcher task should terminate on stream end")
            .expect("watcher task should not panic");
        assert!(emitted_rx.try_recv().is_err());
    }

    #[test]
    fn single_process_lock_and_bounded_sqlite_store_config_use_expected_constants() {
        let lock_config = ratrix_cross_process_lock_config();
        assert!(matches!(lock_config, CrossProcessLockConfig::SingleProcess));
        assert_eq!(lock_config.holder_name(), None);

        assert_eq!(SQLITE_POOL_MAX_SIZE, 4);
        assert_eq!(SQLITE_CACHE_SIZE_BYTES, 500_000);
        assert_eq!(SQLITE_JOURNAL_SIZE_LIMIT_BYTES, 2_000_000);
        let _config = ratrix_sqlite_store_config(Path::new("/tmp/ratrix-store"), "test-passphrase");
    }

    #[test]
    fn mark_read_target_prefers_explicit_latest_and_falls_back_to_messages_query() {
        let explicit = EventId::parse("$explicit").expect("explicit id");
        let latest = EventId::parse("$latest").expect("latest id");
        let fallback = EventId::parse("$fallback").expect("fallback id");

        assert_eq!(
            select_receipt_target_event_id(
                Some(explicit.clone()),
                Some(latest.clone()),
                Some(fallback.clone())
            ),
            Some(explicit)
        );
        assert_eq!(
            select_receipt_target_event_id(None, Some(latest.clone()), Some(fallback.clone())),
            Some(latest)
        );
        assert_eq!(
            select_receipt_target_event_id(None, None, Some(fallback.clone())),
            Some(fallback)
        );
        assert_eq!(select_receipt_target_event_id(None, None, None), None);
    }

    #[test]
    fn sync_lifecycle_gate_deduplicates_syncing_until_reconnecting() {
        let mut gate = SyncLifecycleGate::default();
        assert!(gate.should_emit_syncing());
        assert!(!gate.should_emit_syncing());
        assert!(!gate.should_emit_syncing());
        gate.on_reconnecting();
        assert!(gate.should_emit_syncing());
        assert!(!gate.should_emit_syncing());
    }

    #[test]
    fn empty_keepalive_syncs_emit_initial_snapshot_then_skip_until_updates() {
        // First sync response always emits the initial image-pack/encryption snapshot.
        let mut initial_snapshots_emitted = false;
        assert!(should_emit_keepalive_snapshots(
            initial_snapshots_emitted,
            false
        ));
        initial_snapshots_emitted = true;
        // Empty keepalive (no room/list updates) skips redundant emitters.
        assert!(!should_emit_keepalive_snapshots(
            initial_snapshots_emitted,
            false
        ));
        // Non-empty room/list update emits again.
        assert!(should_emit_keepalive_snapshots(
            initial_snapshots_emitted,
            true
        ));

        // Legacy /sync predicate: rooms or account-data updates count as updates.
        assert!(!legacy_sync_has_updates(true, true));
        assert!(legacy_sync_has_updates(false, true));
        assert!(legacy_sync_has_updates(true, false));
        assert!(legacy_sync_has_updates(false, false));
    }

    #[test]
    fn media_sources_and_space_hierarchy_caches_are_bounded_and_prune_expired() {
        let mut maps = SdkRuntimeMaps::default();
        let t0 = Instant::now();
        for idx in 0..(MAX_CACHED_MEDIA_SOURCES + 8) {
            maps.record_media_source(
                "!r:hs".to_owned(),
                format!("$ev{idx}"),
                CachedMediaEntry {
                    filename: "file.bin".to_owned(),
                    mime_type: "application/octet-stream".to_owned(),
                    source: MediaSource::Plain("mxc://example.org/id".into()),
                },
            );
        }
        assert_eq!(maps.media_sources.len(), MAX_CACHED_MEDIA_SOURCES);
        assert!(!maps
            .media_sources
            .contains_key(&("!r:hs".to_owned(), "$ev0".to_owned())));
        assert!(maps.media_sources.contains_key(&(
            "!r:hs".to_owned(),
            format!("$ev{}", MAX_CACHED_MEDIA_SOURCES + 7)
        )));

        // Expired entry is pruned when a new hierarchy is cached.
        let expired_at = t0.checked_sub(Duration::from_secs(1)).unwrap_or(t0);
        maps.set_cached_space_hierarchy("!expired:hs".to_owned(), Vec::new(), expired_at);
        for idx in 0..(MAX_SPACE_HIERARCHY_CACHE_ENTRIES + 8) {
            maps.set_cached_space_hierarchy(
                format!("!space{idx}:hs"),
                Vec::new(),
                t0 + Duration::from_secs(60),
            );
        }
        assert_eq!(
            maps.space_hierarchy_cache.len(),
            MAX_SPACE_HIERARCHY_CACHE_ENTRIES
        );
        assert!(!maps.space_hierarchy_cache.contains_key("!expired:hs"));
        assert!(!maps.space_hierarchy_cache.contains_key("!space0:hs"));
        assert!(maps.space_hierarchy_cache.contains_key(&format!(
            "!space{}:hs",
            MAX_SPACE_HIERARCHY_CACHE_ENTRIES + 7
        )));
    }

    #[test]
    fn trim_transient_caches_clears_reconstructible_maps_and_preserves_sync_state() {
        let mut maps = SdkRuntimeMaps::default();
        let now = Instant::now();
        maps.record_media_source(
            "!r:hs".to_owned(),
            "$ev1".to_owned(),
            CachedMediaEntry {
                filename: "file.bin".to_owned(),
                mime_type: "application/octet-stream".to_owned(),
                source: MediaSource::Plain("mxc://example.org/id".into()),
            },
        );
        maps.record_member_display_name("!r:hs", "@alice:hs", Some("Alice".to_owned()), now);
        maps.set_cached_space_hierarchy(
            "!space:hs".to_owned(),
            Vec::new(),
            now + Duration::from_secs(60),
        );
        let dummy_raw = Raw::<OriginalSyncRoomEncryptedEvent>::from_json_string("{}".to_owned())
            .expect("dummy raw");
        maps.record_utd(CachedUtdEvent {
            room_id: "!r:hs".to_owned(),
            event_id: "$utd1".to_owned(),
            session_id: Some("sess1".to_owned()),
            raw: dummy_raw,
        });
        maps.synced_pack_rooms.insert("!r:hs".to_owned());

        maps.trim_transient_caches();

        // `media_sources` must remain intact so attachments/voice notes/inline images can still
        // be re-downloaded after close-to-tray wipes the private RAM cache.
        assert_eq!(maps.media_sources.len(), 1);
        assert_eq!(maps.media_source_order.len(), 1);
        assert!(maps
            .media_sources
            .contains_key(&("!r:hs".to_owned(), "$ev1".to_owned())));
        assert!(maps.display_name_cache.is_empty());
        assert!(maps.member_display_name_cache.is_empty());
        assert!(maps.member_display_name_order.is_empty());
        assert!(maps.space_hierarchy_cache.is_empty());
        assert!(maps.space_hierarchy_order.is_empty());
        // Sync & E2EE state must remain intact.
        assert_eq!(maps.utd_events.len(), 1);
        assert_eq!(maps.utd_order.len(), 1);
        assert!(maps.synced_pack_rooms.contains("!r:hs"));
    }

    #[test]
    fn space_channel_create_request_sets_restricted_join_rules_and_room_version() {
        use matrix_sdk::ruma::api::client::discovery::get_capabilities::v3::RoomVersionStability;

        let space_id = RoomId::parse("!hq:example.org").expect("space id");

        // 1. SpaceMembers access sets `m.room.join_rules` = restricted allowing parent Space
        let req = build_space_channel_create_request(
            "general".to_owned(),
            Some("Main channel".to_owned()),
            RoomKind::Text,
            true,
            SpaceChannelAccess::SpaceMembers,
            Some(&space_id),
            Vec::new(),
            false,
            Some(RoomVersionId::V11),
        )
        .expect("build restricted space channel request");
        assert_eq!(req.preset, Some(RoomPreset::PrivateChat));
        assert_eq!(req.room_version, Some(RoomVersionId::V11));

        let state_jsons: Vec<serde_json::Value> = req
            .initial_state
            .iter()
            .map(|raw| serde_json::from_str(raw.json().get()).expect("valid initial_state json"))
            .collect();
        let join_rule_ev = state_jsons
            .iter()
            .find(|v| v["type"] == "m.room.join_rules")
            .expect("must include m.room.join_rules");
        assert_eq!(join_rule_ev["content"]["join_rule"], "restricted");
        assert_eq!(
            join_rule_ev["content"]["allow"],
            serde_json::json!([{
                "type": "m.room_membership",
                "room_id": "!hq:example.org"
            }])
        );
        assert!(
            state_jsons.iter().any(|v| v["type"] == "m.room.encryption"),
            "encrypted flag must include m.room.encryption"
        );

        // 2. InviteOnly omits restricted join rule and keeps PrivateChat preset
        let invite_req = build_space_channel_create_request(
            "secret".to_owned(),
            None,
            RoomKind::Voice,
            false,
            SpaceChannelAccess::InviteOnly,
            Some(&space_id),
            Vec::new(),
            false,
            None,
        )
        .expect("build invite-only channel request");
        assert_eq!(invite_req.preset, Some(RoomPreset::PrivateChat));
        assert!(invite_req.initial_state.is_empty());
        assert!(invite_req.creation_content.is_some());

        // 3. Public uses PublicChat preset
        let public_req = build_space_channel_create_request(
            "lobby".to_owned(),
            None,
            RoomKind::Text,
            false,
            SpaceChannelAccess::Public,
            Some(&space_id),
            Vec::new(),
            false,
            None,
        )
        .expect("build public channel request");
        assert_eq!(public_req.preset, Some(RoomPreset::PublicChat));

        // 4. Room version selection upgrades legacy default (< v8) to highest stable >= v8,
        //    and leaves v10/v11/v12 defaults untouched.
        let mut available = BTreeMap::new();
        available.insert(RoomVersionId::V6, RoomVersionStability::Stable);
        available.insert(RoomVersionId::V10, RoomVersionStability::Stable);
        available.insert(RoomVersionId::V11, RoomVersionStability::Stable);
        assert_eq!(
            select_restricted_room_version(&RoomVersionId::V6, &available),
            Some(RoomVersionId::V11)
        );
        assert_eq!(
            select_restricted_room_version(&RoomVersionId::V11, &available),
            None
        );
        assert_eq!(
            select_restricted_room_version(&RoomVersionId::V12, &available),
            None
        );
    }

    #[test]
    fn sliding_sync_required_state_includes_power_levels_join_rules_and_space_parent() {
        let required = build_native_sliding_sync_required_state();
        for expected in [
            (StateEventType::RoomPowerLevels, String::new()),
            (StateEventType::RoomJoinRules, String::new()),
            (StateEventType::RoomCanonicalAlias, String::new()),
            (StateEventType::RoomAvatar, String::new()),
            (StateEventType::SpaceChild, "*".to_owned()),
            (StateEventType::SpaceParent, "*".to_owned()),
        ] {
            assert!(
                required.contains(&expected),
                "Sliding Sync required_state missing {expected:?}"
            );
        }
    }

    #[test]
    fn resolve_child_via_servers_dedups_and_pending_created_space_overlays_work() {
        let hs = Url::parse("https://hs.local:8448/").expect("hs url");
        let uid = UserId::parse("@alice:user.org").expect("uid");
        let room_id = RoomId::parse("!chan:room.org").expect("room id");
        let via = resolve_child_via_servers(&room_id, Some(&uid), &hs).expect("via");
        let strs: Vec<String> = via.iter().map(ToString::to_string).collect();
        assert_eq!(strs, vec!["room.org", "user.org"]);

        let same_server_room = RoomId::parse("!chan2:user.org").expect("room id");
        let via_same =
            resolve_child_via_servers(&same_server_room, Some(&uid), &hs).expect("via same");
        let same_strs: Vec<String> = via_same.iter().map(ToString::to_string).collect();
        assert_eq!(same_strs, vec!["user.org"]);

        // Pending created space bridges until sync hydrates its name.
        let mut maps = SdkRuntimeMaps::default();
        let t0 = Instant::now();
        maps.record_pending_created_space(
            "!newspace:user.org".to_owned(),
            PendingCreatedSpaceMeta {
                name: "Engineering".to_owned(),
                topic: "Core team".to_owned(),
                recorded_at: t0,
            },
        );
        let missing = maps.remaining_pending_created_spaces(&HashSet::new(), t0);
        assert_eq!(missing.len(), 1);
        assert_eq!(missing[0].0, "!newspace:user.org");
        assert_eq!(missing[0].1.name, "Engineering");

        // Still preserved when space exists without synced name, cleared once name syncs.
        assert!(maps
            .reconcile_created_space("!newspace:user.org", false, t0)
            .is_some());
        assert!(maps
            .reconcile_created_space("!newspace:user.org", true, t0)
            .is_none());
        assert!(maps
            .remaining_pending_created_spaces(&HashSet::new(), t0)
            .is_empty());
    }

    #[test]
    fn sdk_power_levels_policy_roundtrip_preserves_users_unknown_events_and_v12_creators() {
        use crate::domain::{
            apply_power_levels_policy_update, CALL_MEMBER_MSC3401_EVENT_TYPE,
            CALL_MEMBER_STABLE_EVENT_TYPE, PRIVILEGED_CREATOR_POWER_LEVEL,
        };
        use matrix_sdk::ruma::{
            events::room::power_levels::{
                RoomPowerLevels, RoomPowerLevelsEventContent, RoomPowerLevelsSource,
            },
            room_version_rules::RoomVersionRules,
            OwnedUserId,
        };

        let creator: OwnedUserId = "@creator:hs.org".try_into().unwrap();
        let alice: OwnedUserId = "@alice:hs.org".try_into().unwrap();
        let bob: OwnedUserId = "@bob:hs.org".try_into().unwrap();

        let mut raw_content =
            RoomPowerLevelsEventContent::new(&RoomVersionRules::V12.authorization);
        raw_content.users.insert(alice.clone(), Int::from(100));
        raw_content.users.insert(bob.clone(), Int::from(50));
        raw_content.events.insert(
            TimelineEventType::from("com.example.custom.bot"),
            Int::from(75),
        );
        raw_content.events.insert(
            TimelineEventType::from(CALL_MEMBER_MSC3401_EVENT_TYPE),
            Int::from(0),
        );
        raw_content.events.insert(
            TimelineEventType::from(CALL_MEMBER_STABLE_EVENT_TYPE),
            Int::from(0),
        );

        let mut pl = RoomPowerLevels::new(
            RoomPowerLevelsSource::Original(raw_content),
            &RoomVersionRules::V12.authorization,
            [creator.clone()],
        );
        let current_policy = power_levels_to_policy(&pl);
        assert_eq!(
            current_policy.events.get("com.example.custom.bot"),
            Some(&75)
        );

        // Apply read-modify-write update as Room v12 privileged creator
        let mut update = current_policy.to_update(false);
        update.events_default = 50;
        update.redact = 50;
        update.call_member_level = Some(25);
        let next = apply_power_levels_policy_update(
            &current_policy,
            &update,
            PRIVILEGED_CREATOR_POWER_LEVEL,
        )
        .expect("creator update");

        pl.events_default = i64_to_ruma_int(next.events_default).unwrap();
        pl.redact = i64_to_ruma_int(next.redact).unwrap();
        for (ev_ty, lvl) in &next.events {
            pl.events.insert(
                TimelineEventType::from(ev_ty.as_str()),
                i64_to_ruma_int(*lvl).unwrap(),
            );
        }
        // Room v12 creator never written into `users`
        pl.users.remove(&creator);

        let out = RoomPowerLevelsEventContent::try_from(pl).expect("valid content");
        assert_eq!(out.users.get(&alice), Some(&Int::from(100)));
        assert_eq!(out.users.get(&bob), Some(&Int::from(50)));
        assert!(!out.users.contains_key(&creator));
        assert_eq!(
            out.events
                .get(&TimelineEventType::from("com.example.custom.bot")),
            Some(&Int::from(75))
        );
        assert_eq!(
            out.events
                .get(&TimelineEventType::from(CALL_MEMBER_MSC3401_EVENT_TYPE)),
            Some(&Int::from(25))
        );
        assert_eq!(
            out.events
                .get(&TimelineEventType::from(CALL_MEMBER_STABLE_EVENT_TYPE)),
            Some(&Int::from(25))
        );
        assert_eq!(out.events_default, Int::from(50));
    }

    #[test]
    fn sliding_sync_required_state_and_sdk_mappers_cover_security_and_knock_restricted() {
        let required = build_native_sliding_sync_required_state();
        assert!(required.contains(&(StateEventType::RoomHistoryVisibility, String::new())));
        assert!(required.contains(&(StateEventType::RoomGuestAccess, String::new())));
        assert!(required.contains(&(StateEventType::RoomServerAcl, String::new())));
        assert!(required.contains(&(StateEventType::RoomJoinRules, String::new())));

        let space_id = RoomId::parse("!space:matrix.org").unwrap();
        assert_eq!(
            map_sdk_join_rule(Some(JoinRule::KnockRestricted(
                matrix_sdk::ruma::events::room::join_rules::Restricted::new(vec![
                    AllowRule::room_membership(space_id.clone())
                ])
            ))),
            RoomJoinRuleMode::KnockRestricted {
                allow_space_id: "!space:matrix.org".to_owned(),
            }
        );
        assert_eq!(
            map_sdk_join_rule_summary(&JoinRuleSummary::Knock),
            RoomJoinRuleMode::Knock
        );
        assert_eq!(
            map_sdk_history_visibility(HistoryVisibility::WorldReadable),
            RoomHistoryVisibility::WorldReadable
        );
        assert_eq!(
            map_sdk_history_visibility(HistoryVisibility::Shared),
            RoomHistoryVisibility::Shared
        );
        assert_eq!(
            map_sdk_history_visibility(HistoryVisibility::Invited),
            RoomHistoryVisibility::Invited
        );
        assert_eq!(
            map_sdk_history_visibility(HistoryVisibility::Joined),
            RoomHistoryVisibility::Joined
        );
    }

    #[test]
    fn sliding_sync_required_state_includes_all_matrix_rtc_call_member_types() {
        let required = build_native_sliding_sync_required_state();
        for expected in [
            (StateEventType::CallMember, "*".to_owned()),
            (
                StateEventType::from(CALL_MEMBER_STABLE_EVENT_TYPE),
                "*".to_owned(),
            ),
            (StateEventType::from(RTC_MEMBER_EVENT_TYPE), "*".to_owned()),
        ] {
            assert!(
                required.contains(&expected),
                "Sliding Sync required_state missing MatrixRTC call.member state filter: {expected:?}"
            );
        }
        assert!(is_call_member_state_event_type(
            "org.matrix.msc3401.call.member"
        ));
        assert!(is_call_member_state_event_type("m.call.member"));
        assert!(is_call_member_state_event_type("m.rtc.member"));
        assert!(is_call_member_state_event_type(
            "org.matrix.msc4143.rtc.member"
        ));
        assert!(!is_call_member_state_event_type("m.room.member"));
    }

    #[test]
    fn sliding_sync_required_state_includes_room_pinned_events() {
        let required = build_native_sliding_sync_required_state();
        assert!(
            required.contains(&(StateEventType::RoomPinnedEvents, String::new())),
            "Sliding Sync required_state must include RoomPinnedEvents with empty state key"
        );
    }

    #[test]
    fn build_pin_notice_timeline_items_creates_structured_notices() {
        let items = build_pin_notice_timeline_items(
            "!dm:hs",
            "$state-pin-1",
            "@alice:hs",
            Some("Alice".to_owned()),
            1_700_000_000_000,
            &["$target-1".to_owned(), "$target-2".to_owned()],
        );
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].event_id, "$state-pin-1:pin:$target-1");
        assert_eq!(items[0].room_id, "!dm:hs");
        assert_eq!(items[0].display_sender(), "Alice");
        assert_eq!(
            items[0].payload,
            TimelinePayload::SystemPinNotice {
                target_event_id: "$target-1".to_owned(),
            }
        );
        assert_eq!(items[1].event_id, "$state-pin-1:pin:$target-2");
    }

    #[test]
    fn parse_call_member_state_event_candidates_handles_legacy_msc4143_and_empty_leave() {
        let now = 1_760_000_100_000_u64;
        let mut out = Vec::new();

        // 1. Legacy `memberships` array on org.matrix.msc3401.call.member
        parse_call_member_state_event_candidates(
            "@alice:hs",
            "@alice:hs",
            now - 5_000,
            &serde_json::json!({
                "memberships": [{
                    "application": "m.call",
                    "scope": "m.room",
                    "device_id": "ADEV1",
                    "created_ts": now - 5_000,
                    "expires": 60_000
                }]
            }),
            &mut out,
        );

        // 2. MSC4143 per-device m.call.member omitting `scope`, `expires`, and `focus_active`
        //    (device_id inferred from state_key fallback)
        parse_call_member_state_event_candidates(
            "@bob:hs",
            "_@bob:hs_BDEV2_m.call",
            now - 3_000,
            &serde_json::json!({
                "application": "m.call",
                "call_id": ""
            }),
            &mut out,
        );

        // 3. m.rtc.member using `slot_id: "m.call"`, `member.claimed_device_id`, and `expires_ts`
        parse_call_member_state_event_candidates(
            "@carol:hs",
            "_@carol:hs_CDEV3_m.call",
            now - 1_000,
            &serde_json::json!({
                "slot_id": "m.call",
                "member": { "claimed_device_id": "CDEV3" },
                "expires_ts": now + 119_000
            }),
            &mut out,
        );

        // 4. Empty `{}` leave event emits zero candidates
        let before_leave = out.len();
        parse_call_member_state_event_candidates(
            "@dave:hs",
            "_@dave:hs_DDEV_m.call",
            now,
            &serde_json::json!({}),
            &mut out,
        );
        assert_eq!(out.len(), before_leave);

        let deduped = deduplicate_active_call_members(&out, now);
        assert_eq!(deduped.len(), 3);
        assert_eq!(deduped[0].user_id, "@alice:hs");
        assert_eq!(deduped[0].device_id, "ADEV1");
        assert_eq!(deduped[0].expires_ms, 60_000);
        assert_eq!(deduped[1].user_id, "@bob:hs");
        assert_eq!(deduped[1].device_id, "BDEV2");
        assert_eq!(deduped[1].expires_ms, DEFAULT_CALL_MEMBER_EXPIRES_MS);
        assert_eq!(deduped[2].user_id, "@carol:hs");
        assert_eq!(deduped[2].device_id, "CDEV3");
        assert_eq!(deduped[2].expires_ms, 120_000);
    }

    #[test]
    fn in_flight_room_set_deduplicates_and_releases_via_raii_guard_on_early_return() {
        let set = InFlightRoomSet::default();
        let room_a = RoomId::parse("!room-a:example.org").expect("valid room_a");
        let room_b = RoomId::parse("!room-b:example.org").expect("valid room_b");

        // Simulates an early error return while holding the RAII guard.
        fn run_with_early_err(
            set: &InFlightRoomSet,
            room: OwnedRoomId,
        ) -> Result<(), &'static str> {
            let _guard = set.try_acquire(room.clone()).expect("first acquire");
            // Concurrent duplicate for the same room is rejected while guard is live.
            assert!(set.try_acquire(room).is_none());
            Err("simulated early error")
        }

        assert_eq!(
            run_with_early_err(&set, room_a.clone()),
            Err("simulated early error")
        );
        assert_eq!(set.len(), 0);

        // Slot is immediately re-acquirable after RAII drop.
        let guard_a = set
            .try_acquire(room_a.clone())
            .expect("re-acquire after drop");
        assert!(set.try_acquire(room_a.clone()).is_none());
        // Independent rooms acquire concurrently without blocking each other.
        let guard_b = set.try_acquire(room_b.clone()).expect("acquire room_b");
        assert_eq!(set.len(), 2);

        // Logout / clear resets the set cleanly.
        set.clear();
        assert_eq!(set.len(), 0);
        drop(guard_a);
        drop(guard_b);
        assert_eq!(set.len(), 0);
    }

    #[tokio::test]
    async fn in_flight_singleflight_coalesces_concurrent_room_queries_and_releases_on_error() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let sf: InFlightRoomSingleflight<String> = InFlightRoomSingleflight::default();
        let room = RoomId::parse("!coalesce:example.org").expect("valid room");
        let calls = Arc::new(AtomicUsize::new(0));
        let gate = Arc::new(tokio::sync::Notify::new());

        let sf1 = sf.clone();
        let room1 = room.clone();
        let calls1 = Arc::clone(&calls);
        let gate1 = Arc::clone(&gate);
        let t1 = tokio::spawn(async move {
            sf1.run(room1, || async move {
                calls1.fetch_add(1, Ordering::SeqCst);
                gate1.notified().await;
                Ok("snapshot-v1".to_owned())
            })
            .await
        });

        // Wait briefly for t1 to register as leader.
        tokio::task::yield_now().await;
        while sf.len() == 0 {
            tokio::task::yield_now().await;
        }

        let sf2 = sf.clone();
        let room2 = room.clone();
        let calls2 = Arc::clone(&calls);
        let t2 = tokio::spawn(async move {
            sf2.run(room2, || async move {
                calls2.fetch_add(1, Ordering::SeqCst);
                Ok("should-not-run".to_owned())
            })
            .await
        });

        tokio::task::yield_now().await;
        gate.notify_one();

        let (r1, r2) = tokio::join!(t1, t2);
        assert_eq!(r1.unwrap().unwrap(), "snapshot-v1");
        assert_eq!(r2.unwrap().unwrap(), "snapshot-v1");
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(sf.len(), 0);

        // Error path also releases the slot via RAII guard.
        let err_res = sf
            .run(room.clone(), || async {
                Err(BackendError::Protocol("boom".to_owned()))
            })
            .await;
        assert!(err_res.is_err());
        assert_eq!(sf.len(), 0);

        // Subsequent call runs fresh after error release.
        let ok_res = sf.run(room, || async { Ok("recovered".to_owned()) }).await;
        assert_eq!(ok_res.unwrap(), "recovered");
        assert_eq!(sf.len(), 0);
    }

    #[test]
    fn call_member_redaction_matching_and_external_force_disconnect_detection() {
        // 1. State key matching handles legacy + MSC4143 formats without MXID prefix collisions.
        assert!(call_member_state_key_belongs_to_user("@bob:hs", "@bob:hs"));
        assert!(call_member_state_key_belongs_to_user(
            "_@bob:hs_DEV1",
            "@bob:hs"
        ));
        assert!(call_member_state_key_belongs_to_user(
            "_@bob:hs_DEV1_m.call",
            "@bob:hs"
        ));
        assert!(call_member_state_key_belongs_to_user(
            "@bob:hs_DEV1",
            "@bob:hs"
        ));
        assert!(!call_member_state_key_belongs_to_user(
            "_@bob:hs2_DEV1",
            "@bob:hs"
        ));
        assert!(!call_member_state_key_belongs_to_user(
            "_@bob_jr:hs_DEV1",
            "@bob:hs"
        ));
        assert!(!call_member_state_key_belongs_to_user("", "@bob:hs"));

        // 2. Collecting active call.member event IDs for a target skips empty/left events and other users.
        let raw_events = vec![
            serde_json::json!({
                "type": CALL_MEMBER_MSC3401_EVENT_TYPE,
                "event_id": "$ev-bob-1",
                "sender": "@bob:hs",
                "state_key": "_@bob:hs_DEV1_m.call",
                "content": { "application": "m.call", "device_id": "DEV1" }
            }),
            serde_json::json!({
                "type": CALL_MEMBER_STABLE_EVENT_TYPE,
                "event_id": "$ev-bob-left",
                "sender": "@bob:hs",
                "state_key": "_@bob:hs_DEV2_m.call",
                "content": {}
            }),
            serde_json::json!({
                "type": RTC_MEMBER_EVENT_TYPE,
                "event_id": "$ev-bob-legacy-empty",
                "sender": "@bob:hs",
                "state_key": "@bob:hs",
                "content": { "memberships": [] }
            }),
            serde_json::json!({
                "type": CALL_MEMBER_MSC3401_EVENT_TYPE,
                "event_id": "$ev-bob-3",
                "sender": "@bob:hs",
                "state_key": "_@bob:hs_DEV3",
                "content": { "application": "m.call", "device_id": "DEV3" }
            }),
            serde_json::json!({
                "type": CALL_MEMBER_MSC3401_EVENT_TYPE,
                "event_id": "$ev-alice-1",
                "sender": "@alice:hs",
                "state_key": "_@alice:hs_DEV1_m.call",
                "content": { "application": "m.call", "device_id": "DEV1" }
            }),
        ];
        assert_eq!(
            collect_active_call_member_event_ids_for_user(&raw_events, "@bob:hs"),
            vec!["$ev-bob-1".to_owned(), "$ev-bob-3".to_owned()]
        );

        // 3. External redaction of local user's active call.member triggers force-disconnect.
        let external_redaction = serde_json::json!({
            "type": CALL_MEMBER_MSC3401_EVENT_TYPE,
            "event_id": "$ev-bob-1",
            "sender": "@bob:hs",
            "state_key": "_@bob:hs_DEV1_m.call",
            "content": {},
            "unsigned": {
                "redacted_because": {
                    "sender": "@mod:hs",
                    "content": { "reason": "Disconnected from call" }
                }
            }
        });
        assert_eq!(
            detect_external_call_member_removal(&external_redaction, "@bob:hs"),
            Some((
                "@mod:hs".to_owned(),
                Some("Disconnected from call".to_owned())
            ))
        );

        // 4. External empty-content state replacement triggers force-disconnect.
        let external_empty_replace = serde_json::json!({
            "type": CALL_MEMBER_STABLE_EVENT_TYPE,
            "event_id": "$ev-bob-2",
            "sender": "@mod:hs",
            "state_key": "_@bob:hs_DEV1_m.call",
            "content": {}
        });
        assert_eq!(
            detect_external_call_member_removal(&external_empty_replace, "@bob:hs"),
            Some(("@mod:hs".to_owned(), None))
        );

        // 5. Self-redaction and normal self-leave MUST be ignored (no false force-disconnect).
        let self_redaction = serde_json::json!({
            "type": CALL_MEMBER_MSC3401_EVENT_TYPE,
            "event_id": "$ev-bob-self",
            "sender": "@bob:hs",
            "state_key": "_@bob:hs_DEV1_m.call",
            "content": {},
            "unsigned": {
                "redacted_because": {
                    "sender": "@bob:hs",
                    "content": { "reason": "Left call" }
                }
            }
        });
        assert_eq!(
            detect_external_call_member_removal(&self_redaction, "@bob:hs"),
            None
        );

        let self_leave = serde_json::json!({
            "type": CALL_MEMBER_MSC3401_EVENT_TYPE,
            "event_id": "$ev-bob-leave",
            "sender": "@bob:hs",
            "state_key": "_@bob:hs_DEV1_m.call",
            "content": {}
        });
        assert_eq!(
            detect_external_call_member_removal(&self_leave, "@bob:hs"),
            None
        );

        // 6. Non-empty active call.member or another user's state key is ignored.
        assert_eq!(
            detect_external_call_member_removal(&raw_events[0], "@bob:hs"),
            None
        );
        assert_eq!(
            detect_external_call_member_removal(&external_redaction, "@alice:hs"),
            None
        );
    }

    #[test]
    fn versions_msc4140_feature_detection_handles_enabled_disabled_and_absent() {
        let mut resp_enabled = get_supported_versions::Response::new(vec![]);
        resp_enabled.unstable_features = [("org.matrix.msc4140".to_owned(), true)].into();
        assert!(supports_msc4140_from_versions(
            &resp_enabled.as_supported_versions()
        ));

        let mut resp_disabled = get_supported_versions::Response::new(vec![]);
        resp_disabled.unstable_features = [("org.matrix.msc4140".to_owned(), false)].into();
        assert!(!supports_msc4140_from_versions(
            &resp_disabled.as_supported_versions()
        ));

        let resp_absent = get_supported_versions::Response::new(vec![]);
        assert!(!supports_msc4140_from_versions(
            &resp_absent.as_supported_versions()
        ));
    }

    #[test]
    fn collect_stale_self_call_member_targets_isolates_local_device_and_skips_legacy_shared_state()
    {
        let raw_events = vec![
            // 1. Stale MSC3401 per-device event for our own (alice, DEV1) -> MUST retract.
            serde_json::json!({
                "type": CALL_MEMBER_MSC3401_EVENT_TYPE,
                "sender": "@alice:hs",
                "state_key": "_@alice:hs_DEV1_m.call",
                "content": {
                    "application": "m.call",
                    "device_id": "DEV1",
                    "expires": 120000
                }
            }),
            // 2. Stale stable m.call.member per-device event for our own (alice, DEV1) -> MUST retract.
            serde_json::json!({
                "type": CALL_MEMBER_STABLE_EVENT_TYPE,
                "sender": "@alice:hs",
                "state_key": "_@alice:hs_DEV1",
                "content": {
                    "application": "m.call",
                    "device_id": "DEV1"
                }
            }),
            // 3. Already-empty {} retraction -> MUST ignore.
            serde_json::json!({
                "type": CALL_MEMBER_MSC3401_EVENT_TYPE,
                "sender": "@alice:hs",
                "state_key": "_@alice:hs_DEV1_m.call",
                "content": {}
            }),
            // 4. Same user on a DIFFERENT device (DEV_PHONE) -> MUST ignore.
            serde_json::json!({
                "type": CALL_MEMBER_MSC3401_EVENT_TYPE,
                "sender": "@alice:hs",
                "state_key": "_@alice:hs_DEV_PHONE_m.call",
                "content": {
                    "application": "m.call",
                    "device_id": "DEV_PHONE"
                }
            }),
            // 5. Another user (@bob:hs) -> MUST ignore.
            serde_json::json!({
                "type": CALL_MEMBER_MSC3401_EVENT_TYPE,
                "sender": "@bob:hs",
                "state_key": "_@bob:hs_DEV1_m.call",
                "content": {
                    "application": "m.call",
                    "device_id": "DEV1"
                }
            }),
            // 6. Legacy shared `memberships` array state event -> MUST NOT overwrite (may contain other devices).
            serde_json::json!({
                "type": CALL_MEMBER_MSC3401_EVENT_TYPE,
                "sender": "@alice:hs",
                "state_key": "@alice:hs",
                "content": {
                    "memberships": [
                        { "application": "m.call", "device_id": "DEV1" },
                        { "application": "m.call", "device_id": "DEV_PHONE" }
                    ]
                }
            }),
        ];

        let targets = collect_stale_self_call_member_targets(&raw_events, "@alice:hs", "DEV1");
        assert_eq!(
            targets,
            vec![
                StaleSelfCallMemberTarget {
                    event_type: CALL_MEMBER_STABLE_EVENT_TYPE.to_owned(),
                    state_key: "_@alice:hs_DEV1".to_owned(),
                },
                StaleSelfCallMemberTarget {
                    event_type: CALL_MEMBER_MSC3401_EVENT_TYPE.to_owned(),
                    state_key: "_@alice:hs_DEV1_m.call".to_owned(),
                },
            ]
        );
    }

    #[test]
    fn call_member_candidate_expiry_and_sliding_sync_msc4143_parity() {
        // 1. Sliding Sync required_state includes `org.matrix.msc4143.rtc.member`.
        let req_state = build_native_sliding_sync_required_state();
        assert!(
            req_state.contains(&(
                StateEventType::from(MSC4143_RTC_MEMBER_EVENT_TYPE),
                "*".to_owned()
            )),
            "build_native_sliding_sync_required_state must subscribe to org.matrix.msc4143.rtc.member"
        );

        let t0 = 1_770_000_000_000u64;

        // 2. Cumulative renewal at t = 180 s (expires = 300 s): live at t = 250 s,
        //    expired at t = 300_001 ms.
        let mut out = Vec::new();
        parse_call_member_state_event_candidates(
            "@alice:matrix.org",
            "_@alice:matrix.org_DEV1_m.call",
            t0 + 180_000,
            &serde_json::json!({
                "application": "m.call",
                "scope": "m.room",
                "call_id": "",
                "device_id": "DEV1",
                "created_ts": t0,
                "expires": 300_000u64
            }),
            &mut out,
        );
        assert_eq!(deduplicate_active_call_members(&out, t0 + 250_000).len(), 1);
        assert_eq!(deduplicate_active_call_members(&out, t0 + 300_000).len(), 1);
        assert!(deduplicate_active_call_members(&out, t0 + 300_001).is_empty());

        // 3. Crashed peer after a 1-hour call expires at exact last_renewal + 120 s.
        out.clear();
        let last_renewal_1h = t0 + 3_600_000;
        parse_call_member_state_event_candidates(
            "@alice:matrix.org",
            "_@alice:matrix.org_DEV1_m.call",
            last_renewal_1h,
            &serde_json::json!({
                "application": "m.call",
                "scope": "m.room",
                "call_id": "",
                "device_id": "DEV1",
                "created_ts": t0,
                "expires": 3_720_000u64
            }),
            &mut out,
        );
        assert_eq!(
            deduplicate_active_call_members(&out, last_renewal_1h + 120_000).len(),
            1
        );
        assert!(
            deduplicate_active_call_members(&out, last_renewal_1h + 120_001).is_empty(),
            "1-hour renewed peer must expire at exact last_renewal + 120 s"
        );

        // 4. 3-min slow-clock peer on join is NOT instantly expired.
        out.clear();
        parse_call_member_state_event_candidates(
            "@bob:matrix.org",
            "_@bob:matrix.org_SLOWDEV_m.call",
            t0,
            &serde_json::json!({
                "application": "m.call",
                "scope": "m.room",
                "call_id": "",
                "device_id": "SLOWDEV",
                "created_ts": t0 - 180_000,
                "expires": 120_000u64
            }),
            &mut out,
        );
        assert_eq!(
            deduplicate_active_call_members(&out, t0).len(),
            1,
            "3-min slow-clock peer must stay live on join"
        );
        assert!(deduplicate_active_call_members(&out, t0 + 120_001).is_empty());

        // 5. Forged future `created_ts` is rejected and cannot extend expiry.
        out.clear();
        parse_call_member_state_event_candidates(
            "@mallory:matrix.org",
            "_@mallory:matrix.org_EVILDEV_m.call",
            t0,
            &serde_json::json!({
                "application": "m.call",
                "scope": "m.room",
                "call_id": "",
                "device_id": "EVILDEV",
                "created_ts": t0 + 600_000,
                "expires": 120_000u64
            }),
            &mut out,
        );
        assert!(
            deduplicate_active_call_members(&out, t0).is_empty(),
            "far-future forged created_ts must be rejected"
        );
        assert!(deduplicate_active_call_members(&out, t0 + 120_001).is_empty());
    }

    #[tokio::test]
    async fn startup_pre_fanout_refresh_gate_runs_once_for_refresh_sessions_and_skips_without_refresh_token(
    ) {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let meta = PersistedSessionMeta {
            user_id: "@alice:matrix.org".to_owned(),
            device_id: "DEV1".to_owned(),
        };
        let oauth_with_refresh = PersistedAuthSession::OAuth {
            client_id: "ratrix-client".to_owned(),
            meta: meta.clone(),
            tokens: PersistedSessionTokens {
                access_token: "acc".to_owned(),
                refresh_token: Some("ref-tok-1".to_owned()),
            },
        };
        let matrix_without_refresh = PersistedAuthSession::Matrix {
            meta: meta.clone(),
            tokens: PersistedSessionTokens {
                access_token: "acc".to_owned(),
                refresh_token: None,
            },
        };
        let matrix_blank_refresh = PersistedAuthSession::Matrix {
            meta,
            tokens: PersistedSessionTokens {
                access_token: "acc".to_owned(),
                refresh_token: Some("   ".to_owned()),
            },
        };

        assert!(persisted_auth_has_refresh_token(&oauth_with_refresh));
        assert!(!persisted_auth_has_refresh_token(&matrix_without_refresh));
        assert!(!persisted_auth_has_refresh_token(&matrix_blank_refresh));

        // 1. Session WITH refresh_token runs the single gate to completion BEFORE parallel startup
        //    tasks fan out.
        let events = Arc::new(StdMutex::new(Vec::<String>::new()));
        let probe_calls = Arc::new(AtomicUsize::new(0));
        let events_for_probe = Arc::clone(&events);
        let calls_for_probe = Arc::clone(&probe_calls);
        let outcome = run_pre_fanout_refresh_gate(
            persisted_auth_has_refresh_token(&oauth_with_refresh),
            Duration::from_secs(2),
            move || async move {
                calls_for_probe.fetch_add(1, Ordering::SeqCst);
                events_for_probe
                    .lock()
                    .unwrap()
                    .push("gate_start".to_owned());
                tokio::task::yield_now().await;
                events_for_probe
                    .lock()
                    .unwrap()
                    .push("gate_done".to_owned());
                Ok::<(), &'static str>(())
            },
        )
        .await;
        assert_eq!(outcome, PreFanoutRefreshGateOutcome::Validated);
        assert_eq!(probe_calls.load(Ordering::SeqCst), 1);

        // Simulate concurrent startup fan-out tasks running strictly after the gate returns.
        let mut fanout_tasks = Vec::new();
        for idx in 0..4 {
            let ev = Arc::clone(&events);
            fanout_tasks.push(tokio::spawn(async move {
                ev.lock().unwrap().push(format!("fanout_{idx}"));
            }));
        }
        for t in fanout_tasks {
            t.await.expect("fanout task");
        }
        let log = events.lock().unwrap().clone();
        assert_eq!(log[0], "gate_start");
        assert_eq!(log[1], "gate_done");
        assert_eq!(log.len(), 6);

        // 2. Transient network error and timeout are both non-fatal.
        let err_outcome = run_pre_fanout_refresh_gate(true, Duration::from_secs(1), || async {
            Err::<(), &'static str>("temporary dns failure")
        })
        .await;
        assert_eq!(err_outcome, PreFanoutRefreshGateOutcome::TransientError);

        let timeout_outcome =
            run_pre_fanout_refresh_gate(true, Duration::from_millis(10), || async {
                tokio::time::sleep(Duration::from_secs(5)).await;
                Ok::<(), &'static str>(())
            })
            .await;
        assert_eq!(timeout_outcome, PreFanoutRefreshGateOutcome::TimedOut);

        // 3. Session WITHOUT refresh_token skips the gate entirely (0 calls, 0 ms overhead).
        let skip_calls = Arc::new(AtomicUsize::new(0));
        let skip_calls_probe = Arc::clone(&skip_calls);
        let skip_outcome = run_pre_fanout_refresh_gate(
            persisted_auth_has_refresh_token(&matrix_without_refresh),
            Duration::from_secs(5),
            move || async move {
                skip_calls_probe.fetch_add(1, Ordering::SeqCst);
                Ok::<(), &'static str>(())
            },
        )
        .await;
        assert_eq!(
            skip_outcome,
            PreFanoutRefreshGateOutcome::SkippedNoRefreshToken
        );
        assert_eq!(skip_calls.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn versions_msc3026_busy_feature_detection_handles_enabled_disabled_and_absent() {
        let mut resp_enabled = get_supported_versions::Response::new(vec![]);
        resp_enabled
            .unstable_features
            .insert(MSC3026_BUSY_PRESENCE_FEATURE.to_owned(), true);
        assert!(supports_msc3026_busy_from_versions(
            &resp_enabled.as_supported_versions()
        ));

        let mut resp_disabled = get_supported_versions::Response::new(vec![]);
        resp_disabled
            .unstable_features
            .insert(MSC3026_BUSY_PRESENCE_FEATURE.to_owned(), false);
        assert!(!supports_msc3026_busy_from_versions(
            &resp_disabled.as_supported_versions()
        ));

        let resp_absent = get_supported_versions::Response::new(vec![]);
        assert!(!supports_msc3026_busy_from_versions(
            &resp_absent.as_supported_versions()
        ));

        // Verify PresenceState custom MSC3026 busy wire representation round-trips.
        let busy_state = PresenceState::from(crate::domain::MSC3026_BUSY_PRESENCE_STATE);
        assert_eq!(busy_state.as_str(), "org.matrix.msc3026.busy");
    }

    #[test]
    fn map_public_room_chunk_maps_spaces_rooms_aliases_and_fallbacks() {
        use matrix_sdk::ruma::directory::PublicRoomsChunkInit;

        let mut space_chunk = PublicRoomsChunk::from(PublicRoomsChunkInit {
            num_joined_members: UInt::from(128u32),
            room_id: RoomId::parse("!space:matrix.org").unwrap(),
            world_readable: true,
            guest_can_join: false,
        });
        space_chunk.name = Some("  Rust Community  ".to_owned());
        space_chunk.canonical_alias = Some(RoomAliasId::parse("#rust:matrix.org").unwrap());
        space_chunk.topic = Some("  Official Rust Space  ".to_owned());
        space_chunk.room_type = Some(RoomType::Space);
        space_chunk.join_rule = JoinRuleKind::Public;

        let mapped_space = map_public_room_chunk(space_chunk);
        assert_eq!(mapped_space.room_id, "!space:matrix.org");
        assert_eq!(mapped_space.name, "Rust Community");
        assert_eq!(
            mapped_space.canonical_alias.as_deref(),
            Some("#rust:matrix.org")
        );
        assert_eq!(mapped_space.topic.as_deref(), Some("Official Rust Space"));
        assert_eq!(mapped_space.num_joined_members, 128);
        assert!(mapped_space.is_space);
        assert_eq!(mapped_space.join_rule, Some(RoomJoinRuleMode::Public));

        // Unnamed room falls back to canonical alias, then room ID.
        let mut fallback_chunk = PublicRoomsChunk::from(PublicRoomsChunkInit {
            num_joined_members: UInt::from(3u32),
            room_id: RoomId::parse("!unnamed:matrix.org").unwrap(),
            world_readable: false,
            guest_can_join: false,
        });
        fallback_chunk.canonical_alias = Some(RoomAliasId::parse("#fallback:matrix.org").unwrap());
        fallback_chunk.join_rule = JoinRuleKind::Knock;
        let mapped_fallback = map_public_room_chunk(fallback_chunk);
        assert_eq!(mapped_fallback.name, "#fallback:matrix.org");
        assert!(!mapped_fallback.is_space);
        assert_eq!(mapped_fallback.join_rule, Some(RoomJoinRuleMode::Knock));
    }

    #[tokio::test]
    async fn room_key_export_and_import_round_trip_with_0600_permissions() {
        let dir = tempfile::tempdir().expect("tempdir");
        let export_path = dir.path().join("roundtrip-keys.txt");
        let store_path = dir.path().join("sdk-store");
        let client = Client::builder()
            .homeserver_url("https://example.invalid")
            .sqlite_store(&store_path, None)
            .build()
            .await
            .expect("build offline matrix client");

        // Initialize OlmMachine via restore_session so encryption().export_room_keys works offline.
        client
            .matrix_auth()
            .restore_session(
                MatrixSession {
                    meta: SdkSessionMeta {
                        user_id: UserId::parse("@alice:example.invalid").unwrap(),
                        device_id: OwnedDeviceId::from("TESTDEV1"),
                    },
                    tokens: SessionTokens {
                        access_token: "test-token".to_owned(),
                        refresh_token: None,
                    },
                },
                matrix_sdk::store::RoomLoadSettings::default(),
            )
            .await
            .expect("restore offline session");

        let pass = SecretString::new("roundtrip-passphrase-42");
        precreate_private_key_file(&export_path).expect("precreate 0600");
        client
            .encryption()
            .export_room_keys(export_path.clone(), pass.expose(), |_| true)
            .await
            .expect("export room keys");
        enforce_private_key_file_permissions(&export_path).expect("enforce 0600");

        #[cfg(target_os = "linux")]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&export_path)
                .expect("metadata")
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600);
        }

        // Wrong passphrase must fail decryption cleanly.
        assert!(client
            .encryption()
            .import_room_keys(export_path.clone(), "wrong-passphrase")
            .await
            .is_err());

        // Correct passphrase decrypts and imports cleanly.
        let imported = client
            .encryption()
            .import_room_keys(export_path, pass.expose())
            .await
            .expect("import room keys");
        assert_eq!(imported.imported_count, 0);
        assert_eq!(imported.total_count, 0);
    }

    #[tokio::test]
    async fn backup_key_coordinator_deduplicates_in_flight_negative_caches_404_and_clears_on_recovery(
    ) {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let coordinator = Arc::new(BackupKeyFetchCoordinator::new(3, 2));
        let calls = Arc::new(AtomicUsize::new(0));
        let gate = Arc::new(tokio::sync::Notify::new());

        // 1. Concurrent callers for the exact same (room_id, session_id) execute ONLY 1 fetch.
        let mut tasks = Vec::new();
        for _ in 0..5 {
            let coord = Arc::clone(&coordinator);
            let calls_c = Arc::clone(&calls);
            let gate_c = Arc::clone(&gate);
            tasks.push(tokio::spawn(async move {
                coord
                    .fetch_room_key(
                        "!room:matrix.org",
                        "sess_missing",
                        false,
                        move || async move {
                            calls_c.fetch_add(1, Ordering::SeqCst);
                            gate_c.notified().await;
                            BackupKeyFetchOutcome::NotFound
                        },
                    )
                    .await
            }));
        }
        // Wait briefly for all 5 tasks to join singleflight on the same key.
        tokio::time::sleep(Duration::from_millis(25)).await;
        gate.notify_waiters();

        for task in tasks {
            assert_eq!(task.await.unwrap(), BackupKeyFetchOutcome::NotFound);
        }
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "identical concurrent (room_id, session_id) lookups must singleflight to 1 HTTP request"
        );
        assert!(coordinator.is_negatively_cached("!room:matrix.org", "sess_missing"));

        // 2. Subsequent automatic lookup hits negative cache with ZERO HTTP calls.
        let calls_before = calls.load(Ordering::SeqCst);
        let cached_out = coordinator
            .fetch_room_key("!room:matrix.org", "sess_missing", false, || async {
                calls.fetch_add(1, Ordering::SeqCst);
                BackupKeyFetchOutcome::Downloaded
            })
            .await;
        assert_eq!(cached_out, BackupKeyFetchOutcome::CachedNotFound);
        assert_eq!(calls.load(Ordering::SeqCst), calls_before);

        // 3. Clearing negative cache (logout / 4S recovery / manual import) allows fresh fetch.
        coordinator.clear_negative_cache();
        assert!(!coordinator.is_negatively_cached("!room:matrix.org", "sess_missing"));
        let retry_out = coordinator
            .fetch_room_key("!room:matrix.org", "sess_missing", false, || async {
                calls.fetch_add(1, Ordering::SeqCst);
                BackupKeyFetchOutcome::Downloaded
            })
            .await;
        assert_eq!(retry_out, BackupKeyFetchOutcome::Downloaded);
        assert_eq!(calls.load(Ordering::SeqCst), calls_before + 1);

        // 4. Bounded negative cache evicts oldest entry beyond max capacity (3).
        for idx in 0..4 {
            let sid = format!("missing_{idx}");
            let out = coordinator
                .fetch_room_key("!room:matrix.org", &sid, false, || async {
                    BackupKeyFetchOutcome::NotFound
                })
                .await;
            assert_eq!(out, BackupKeyFetchOutcome::NotFound);
        }
        assert_eq!(coordinator.negative_cache_len(), 3);
        assert!(!coordinator.is_negatively_cached("!room:matrix.org", "missing_0"));
        assert!(coordinator.is_negatively_cached("!room:matrix.org", "missing_3"));

        // 5. 429 cooldown blocks subsequent automatic fetches until cleared.
        let rl_out = coordinator
            .fetch_room_key("!room:matrix.org", "sess_rl", false, || async {
                BackupKeyFetchOutcome::RateLimited(Duration::from_secs(10))
            })
            .await;
        assert!(matches!(rl_out, BackupKeyFetchOutcome::RateLimited(_)));
        assert!(coordinator.is_rate_limited_now());
        let blocked = coordinator
            .fetch_room_key("!room:matrix.org", "sess_other", false, || async {
                panic!("rate-limited coordinator must not fire another background HTTP fetch");
            })
            .await;
        assert!(matches!(blocked, BackupKeyFetchOutcome::RateLimited(_)));

        // 6. Startup verification hydration (None -> Verified) must NOT trigger bulk room-key downloads;
        //    only an actual transition Unverified/Unknown -> Verified does.
        assert!(!should_download_room_keys_on_verification_transition(
            None,
            VerificationState::Verified
        ));
        assert!(should_download_room_keys_on_verification_transition(
            Some(VerificationState::Unverified),
            VerificationState::Verified
        ));
        assert!(should_download_room_keys_on_verification_transition(
            Some(VerificationState::Unknown),
            VerificationState::Verified
        ));
        assert!(!should_download_room_keys_on_verification_transition(
            Some(VerificationState::Verified),
            VerificationState::Verified
        ));

        // 7. Encryption settings use Manual strategy so SDK never bypasses our coordinator.
        assert_eq!(
            ratrix_encryption_settings().backup_download_strategy,
            BackupDownloadStrategy::Manual
        );

        // 8. 404 detail detection recognizes both ErrorKind::NotFound and "No room_keys found".
        assert!(is_backup_key_not_found_detail(true, "any"));
        assert!(is_backup_key_not_found_detail(
            false,
            "M_NOT_FOUND: No room_keys found"
        ));
        assert!(!is_backup_key_not_found_detail(false, "502 Bad Gateway"));
    }

    #[tokio::test]
    async fn sdk_event_lookup_guards_reject_synthetic_call_and_pin_event_ids() {
        let backend = MatrixSdkBackend::new();

        for synthetic in [
            "$evt123:call",
            "$evt123:call:extra",
            "$st:pin:$t",
            "local-txn-1",
        ] {
            let err_retry = backend
                .retry_message_decryption("!room:matrix.org", synthetic)
                .await
                .expect_err("retry_message_decryption must reject synthetic ID");
            assert!(matches!(err_retry, BackendError::InvalidInput(_)));

            let err_fwd = backend
                .forward_message("!room:matrix.org", synthetic, "!dst:matrix.org")
                .await
                .expect_err("forward_message must reject synthetic ID");
            assert!(matches!(err_fwd, BackendError::InvalidInput(_)));

            let err_pin = backend
                .pin_message("!room:matrix.org", synthetic)
                .await
                .expect_err("pin_message must reject synthetic ID");
            assert!(matches!(err_pin, BackendError::InvalidInput(_)));

            let err_unpin = backend
                .unpin_message("!room:matrix.org", synthetic)
                .await
                .expect_err("unpin_message must reject synthetic ID");
            assert!(matches!(err_unpin, BackendError::InvalidInput(_)));
        }
    }
}
