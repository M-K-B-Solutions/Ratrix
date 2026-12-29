//! Core application state, deterministic reducers, `MatrixBackend` trait,
//! `matrix-sdk` implementation, and bounded Tokio actor bridge.

#[cfg(not(any(target_os = "linux", target_os = "windows")))]
compile_error!("Ratrix targets Linux and Windows desktop platforms only.");

pub mod actor;
pub mod arc_serde;
pub mod avatar_convert;
pub mod backend;
pub mod cache;
pub mod domain;
pub mod image_pack;
pub mod markdown;
pub mod oauth_callback;
pub mod pagination;
pub mod people_search;
pub mod protocol;
pub mod session_envelope;
pub mod soundboard_pack;
pub mod space_order;
pub mod state;

pub use actor::{
    create_bridge, run_core_actor, run_core_actor_with_cache,
    run_core_actor_with_cache_and_draft_sink, run_core_actor_with_sinks,
    run_core_actor_with_sinks_and_call_mod, run_core_actor_with_sinks_call_mod_and_status,
    CoreWorkerEndpoints, UiBridge, BACKEND_EVENT_CAPACITY, BOUNDED_CHANNEL_CAPACITY,
};
pub use avatar_convert::{
    convert_avatar_bytes, convert_avatar_file, frame_square_rgba, normalize_local_file_path,
    normalize_local_pathbuf, sniff_avatar_format, AvatarConvertOptions, AvatarCropMode,
    ConvertedAvatar, DetectedAvatarFormat, DEFAULT_ANIMATED_AVATAR_SIZE,
    DEFAULT_MAX_AVATAR_OUTPUT_BYTES, DEFAULT_STATIC_AVATAR_SIZE, MAX_ANIMATED_AVATAR_FRAMES,
    MAX_AVATAR_INPUT_BYTES, MAX_AVATAR_SOURCE_DIMENSION, MAX_AVATAR_SOURCE_PIXELS,
};
#[cfg(feature = "sdk")]
pub use backend::MatrixSdkBackend;
pub use backend::{
    BackendError, CreateRoomRequest, CreateSpaceChannelRequest, DownloadedAttachment,
    EditMessageRequest, LoginConfig, MatrixBackend, NoopMatrixBackend, OAuthLoginConfig,
    PaginatedBatch, RestoreConfig, SendAttachmentRequest, SendMessageRequest, SendStickerRequest,
    SendVoiceNoteRequest,
};
pub use cache::{
    CacheError, CacheSettings, CacheStats, CachedPrivateAttachment, CachedPublicBlob,
    MediaKeyLookup, MediaKeyProvider, PrivateCacheMode, PrivateMediaCache, PublicDiskLruCache,
    SplitMediaCache, UnavailableMediaKeyProvider, DEFAULT_PRIVATE_DISK_MAX_BYTES,
    DEFAULT_PRIVATE_RAM_MAX_BYTES, DEFAULT_PUBLIC_CACHE_MAX_MB, PUBLIC_CACHE_PRESETS_MB,
};
pub use domain::{
    apply_power_levels_policy_update, body_contains_room_mention, build_forwarded_text_payload,
    can_user_pin_events, classify_media_forward_strategy, classify_member_role,
    collect_recent_redactable_event_ids, compute_call_moderation_power_levels,
    compute_room_settings_permissions, compute_space_settings_permissions, diff_pinned_events,
    enforce_private_key_file_permissions, extract_mentioned_user_ids,
    extract_server_name_from_user_id, format_call_duration_mm_ss, format_display_label,
    format_pin_permission_error, format_typing_summary, format_user_facing_error,
    is_presence_api_disabled_error, is_privileged_creator_power_level, map_matrix_peer_presence,
    merge_room_search_results, message_mentions_user, mxid_localpart,
    normalize_public_rooms_server, normalize_user_search_query, parse_custom_power_level,
    parse_matrix_join_target, parse_ratrix_presence_json, parse_server_acl_patterns,
    parse_space_invite_input, resolve_matrix_presence_target, room_version_supports_knock,
    room_version_supports_knock_restricted, sanitize_room_drafts, search_timeline_messages,
    serialize_ratrix_presence_json, server_acl_allows_server, server_acl_glob_matches,
    should_emit_desktop_notification, should_publish_offline_on_shutdown, sort_account_devices,
    sort_banned_members, sort_knocked_members, sort_room_members, validate_assignable_power_level,
    validate_forward_source_item, validate_join_rule_for_room_version, validate_matrix_user_id,
    validate_room_alias, validate_room_id, validate_room_key_export_request,
    validate_room_key_import_request, validate_room_server_acl, validate_space_avatar_bytes,
    validate_space_invite_list, zeroize_string, AccountDeviceItem, AccountProfileSnapshot,
    ActiveVerificationState, AttachmentMeta, AuthState, BannedMemberItem, BulkRedactReport,
    CallDisconnectStrategy, CallModerationPowerLevelPlan, CallNoticeKind,
    CallPowerLevelModerationAction, DeliveryState, DmPeerStatus, E2eeBannerState,
    ForwardMessageState, ForwardedTextPayload, HomeserverAuthDiscovery, KnockedMemberItem,
    LayoutMode, LocalCallModerationUpdate, MatrixPresenceTarget, MediaForwardStrategy,
    ParsedMatrixJoinTarget, PendingEdit, PendingInvite, PendingKnockPrompt, PinnedEventsDiff,
    PinnedMessageItem, PublicRoomDirectoryPage, PublicRoomDirectoryState, PublicRoomEntry,
    ReactionGroup, RecoveryState, RecoveryStateKind, RecoveryStatusSnapshot, RedactedSecret,
    ReplyPreview, RoomAliasAction, RoomDraft, RoomHistoryVisibility, RoomItem, RoomJoinRuleMode,
    RoomKeyBackupOpResult, RoomKeyBackupState, RoomKind, RoomMemberItem, RoomMemberMembership,
    RoomMemberRole, RoomMembersSnapshot, RoomNotificationMode, RoomPinnedSnapshot,
    RoomPowerLevelsPolicy, RoomPowerLevelsPolicyUpdate, RoomReadState, RoomSearchResult,
    RoomSearchSource, RoomSearchState, RoomServerAcl, RoomSettingsPermissions,
    RoomSettingsSnapshot, RoomTimelineState, SasEmoji, SecretString, SelectableUserStatus,
    SessionMeta, SpaceCascadeFailure, SpaceCascadeReport, SpaceChannelAccess, SpaceChannelKind,
    SpaceChildInfo, SpaceChildPreview, SpaceItem, SpaceModerationAction, SpaceSettingsSnapshot,
    StickerMeta, SyncLifecycle, SystemSettings, ThreadSummary, TimelineEventItem, TimelinePayload,
    TypingUser, UserPresenceStatus, UserSearchResult, VerificationPhase, VerificationSession,
    VerificationStage, CALL_DISCONNECT_REASON, CALL_MEMBER_MSC3401_EVENT_TYPE,
    CALL_MEMBER_RTC_EVENT_TYPE, CALL_MEMBER_STABLE_EVENT_TYPE, DEFAULT_BULK_REDACT_LIMIT,
    DEFAULT_PUBLIC_ROOMS_LIMIT, DEFAULT_USER_SEARCH_LIMIT, DND_FALLBACK_STATUS_MSG,
    MAX_BULK_REDACT_LIMIT, MAX_MXID_LEN, MAX_ROOM_DRAFTS, MAX_ROOM_DRAFT_BODY_BYTES,
    MAX_ROOM_KEY_IMPORT_BYTES, MAX_SAFE_POWER_LEVEL, MAX_SPACE_AVATAR_BYTES,
    MAX_TRACKED_PEER_PRESENCE, MAX_USER_SEARCH_LIMIT, MAX_USER_SEARCH_QUERY_CHARS,
    MIN_SAFE_POWER_LEVEL, MSC3026_BUSY_PRESENCE_FEATURE, MSC3026_BUSY_PRESENCE_STATE,
    PRIVILEGED_CREATOR_POWER_LEVEL, RATRIX_PRESENCE_EVENT_TYPE, ROOM_POLICY_EVENT_TYPES,
    SPACE_CHILD_EVENT_TYPE, SYNTHETIC_DM_SPACE_ID,
};
pub use image_pack::{
    build_formatted_emote_html, extract_html_inline_emotes, parse_account_pack_rooms_json,
    parse_image_pack_json, resolve_packs_for_room, serialize_image_pack_json, validate_mxc_uri,
    validate_shortcode, ImagePack, ImagePackEntry, ImagePackUsage, PackScope, ResolvedPackEntry,
    ResolvedPackView, ResolvedRoomPacks, MAX_SHORTCODE_LEN,
};
pub use markdown::{
    is_safe_https_url, parse_message_markdown, render_safe_matrix_html,
    render_safe_matrix_html_with_mentions, strip_matrix_reply_fallback, InlineSpan, MarkdownBlock,
    ParsedMessageBody,
};
pub use oauth_callback::{
    build_monochrome_callback_html_response, build_plain_http_status_response,
    build_registered_loopback_uri, build_runtime_loopback_uri, is_browser_blocked_port,
    oauth_state_matches, parse_http_callback_request, resolve_oauth_client_uri, CallbackOutcome,
    CallbackParseResult, DEFAULT_OAUTH_CLIENT_URI, MAX_CALLBACK_REQUEST_BYTES, OAUTH_CALLBACK_PATH,
    OAUTH_CLIENT_NAME,
};
pub use pagination::{
    compute_next_cursor, extract_backfill_anchor, is_server_context_event_id,
    page_has_items_older_than_anchor, plan_backfill_start, resolve_fallback_backfill_token,
    run_backfill_page_loop, BackfillAnchor, BackfillLoopOutcome, BackfillStartPlan,
    BoundedBackPaginationCursors, RawBackfillPage, ResolvedBackfillToken, RoomBackPaginationCursor,
    MAX_CONSECUTIVE_EMPTY_BACKFILL_PAGES, MAX_ROOM_BACK_PAGINATION_CURSORS,
};
pub use people_search::{
    build_people_exclude_set, collect_local_known_people, is_fuzzy_subsequence,
    merge_and_rank_people_candidates, resolve_direct_mxid_candidate, PeopleCandidateSource,
    PeopleSearchCandidate, DEFAULT_PEOPLE_PICKER_LIMIT,
};
pub use protocol::{
    BackendEffect, BackendEvent, CoreCommand, CoreEvent, LightboxMediaSource, ReduceOutcome,
    UiCommand,
};
pub use session_envelope::{
    decode_encrypted_session_bytes, encode_encrypted_session_bytes, read_encrypted_session_file,
    write_encrypted_session_atomic, PersistedAuthSession, PersistedSessionMeta,
    PersistedSessionTokens, SessionEnvelopeV2, SessionPersistenceGuard, SESSION_ENVELOPE_FILENAME,
    SESSION_ENVELOPE_VERSION,
};
pub use soundboard_pack::{
    parse_account_soundboard_rooms_json, parse_soundboard_pack_json, resolve_soundboard_for_room,
    serialize_soundboard_pack_json, sniff_audio_mime, validate_soundboard_audio_mime,
    ResolvedRoomSoundboard, ResolvedSoundboardClip, ResolvedSoundboardPackView,
    SoundboardClipEntry, SoundboardPack, ACCOUNT_SOUNDBOARD_ROOMS_EVENT_TYPE,
    MAX_SOUNDBOARD_UPLOAD_BYTES, ROOM_SOUNDBOARD_EVENT_TYPE,
};
pub use space_order::{
    compare_space_child_order, compute_reorder_updates, generate_balanced_order_keys,
    is_valid_space_order, next_append_order_key, order_key_between,
    sort_topology_rooms_by_space_order, SpaceOrderEntry, SpaceOrderUpdate, SPACE_ORDER_MAX_BYTE,
    SPACE_ORDER_MAX_LEN, SPACE_ORDER_MIN_BYTE,
};
pub use state::{AppState, SpaceInviteCandidate, SpaceInviteCandidateSource};
