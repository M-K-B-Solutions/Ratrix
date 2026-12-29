//! Pure channel protocol enums (`CoreCommand`, `BackendEvent`, `BackendEffect`, `CoreEvent`).
//!
//! Decoupled from `matrix-sdk` so both `ratrix-ui` and pure reducer tests compile
//! without linking protocol or database internals.

use std::{
    collections::{BTreeMap, BTreeSet},
    path::PathBuf,
    sync::Arc,
};

use crate::{
    cache::{CacheStats, PrivateCacheMode},
    domain::{
        AccountDeviceItem, AccountProfileSnapshot, ActiveVerificationState, BulkRedactReport,
        CallPowerLevelModerationAction, DmPeerStatus, HomeserverAuthDiscovery, LayoutMode,
        PendingInvite, PublicRoomDirectoryPage, RecoveryState, RecoveryStatusSnapshot,
        RedactedSecret, RoomAliasAction, RoomDraft, RoomHistoryVisibility, RoomItem,
        RoomJoinRuleMode, RoomKind, RoomMembersSnapshot, RoomNotificationMode, RoomPinnedSnapshot,
        RoomPowerLevelsPolicyUpdate, RoomSearchResult, RoomServerAcl, RoomSettingsSnapshot,
        SecretString, SelectableUserStatus, SessionMeta, SpaceCascadeReport, SpaceChannelAccess,
        SpaceChannelKind, SpaceChildPreview, SpaceItem, SpaceModerationAction,
        SpaceSettingsSnapshot, SyncLifecycle, TimelineEventItem, TypingUser, UserPresenceStatus,
        UserSearchResult, VerificationSession,
    },
    image_pack::{ImagePack, ImagePackUsage},
    soundboard_pack::SoundboardPack,
    state::{ActiveCallMember, AppState, CallNotificationType},
};

/// Source identifier for full-resolution Image Lightbox fetches.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LightboxMediaSource {
    PrivateAttachment { room_id: String, event_id: String },
    PublicMedia { mxc_uri: String },
}

/// Commands sent non-blockingly from `ratrix-ui` (GPUI foreground) to `ratrix-core` (Tokio).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CoreCommand {
    // --- Shell & Layout ---
    SetLayout(LayoutMode),
    SetMinimizeToTray(bool),
    SetDesktopNotifications(bool),
    SetUserStatus(SelectableUserStatus),
    SetPrivateCacheMode(PrivateCacheMode),
    SetPublicCacheMaxMb(u32),
    ClearPublicCache,
    WipePrivateCache,
    /// Wipes only the in-memory `RamOnly` private attachment LRU (e.g. when hiding window to tray)
    /// without removing `EncryptedAtRest` disk blobs or OS keyring keys.
    WipePrivateRamCache,
    /// Wipes the in-memory private RAM cache and clears/shrinks safely reconstructible backend
    /// lookup caches when the last window closes to the system tray.
    TrimForTray,
    SelectSpace(String),
    SelectRoom(String),
    SelectThread(Option<String>),
    SetReplyTarget(Option<String>),
    ToggleRightChatDrawer,
    ToggleMicMute,
    ToggleDeafen,
    DismissError,
    DismissLoadingToast,

    // --- Single-Account Auth & Encrypted SQLite Persistence ---
    DiscoverHomeserverAuth {
        homeserver_input: String,
    },
    StartOAuthLogin {
        homeserver_input: String,
        store_dir: PathBuf,
        store_passphrase: SecretString,
        prompt_create: bool,
    },
    CancelOAuthLogin,
    Login {
        homeserver_url: String,
        username: String,
        password: SecretString,
        store_dir: PathBuf,
        store_passphrase: SecretString,
    },
    RestoreSession {
        store_dir: PathBuf,
        store_passphrase: SecretString,
    },
    Logout,

    // --- Spaces, Rooms & Timeline Operations ---
    CreateSpace {
        name: String,
        topic: Option<String>,
        invite_user_ids: Vec<String>,
    },
    UpdateSpaceProfile {
        space_id: String,
        name: Option<String>,
        topic: Option<String>,
    },
    SetSpaceAvatar {
        space_id: String,
        path: PathBuf,
    },
    AddRoomToSpace {
        space_id: String,
        room_id: String,
    },
    RemoveRoomFromSpace {
        space_id: String,
        room_id: String,
    },
    LeaveSpace {
        space_id: String,
    },
    FetchSpaceHierarchy {
        space_id: String,
    },
    FetchSpaceSettings {
        space_id: String,
    },
    UpdateSpaceAvatar {
        space_id: String,
        data: Vec<u8>,
        mime_type: String,
    },
    CreateSpaceChannel {
        space_id: String,
        name: String,
        topic: Option<String>,
        kind: SpaceChannelKind,
        encrypted: bool,
        suggested: bool,
        access: SpaceChannelAccess,
    },
    AddSpaceChild {
        space_id: String,
        child_room_id: String,
        suggested: bool,
    },
    RemoveSpaceChild {
        space_id: String,
        child_room_id: String,
    },
    ReorderSpaceChild {
        space_id: String,
        child_room_id: String,
        new_index: usize,
    },
    SetSpaceChildSuggested {
        space_id: String,
        child_room_id: String,
        suggested: bool,
    },
    CreateRoom {
        name: String,
        topic: Option<String>,
        parent_space_id: Option<String>,
        kind: RoomKind,
        encrypted: bool,
        is_direct: bool,
        invite_user_ids: Vec<String>,
    },
    JoinRoom {
        room_id: String,
    },
    JoinSpaceRoom {
        room_id: String,
        via: Vec<String>,
    },
    KnockRoom {
        room_id_or_alias: String,
        via: Vec<String>,
        reason: Option<String>,
    },
    DismissKnockPrompt,
    LeaveRoom {
        room_id: String,
    },
    SearchUsers {
        query: String,
        limit: u32,
    },
    StartDirectMessage {
        user_id: String,
    },
    AcceptInvite {
        room_id: String,
    },
    DeclineInvite {
        room_id: String,
    },
    FetchRoomMembers {
        room_id: String,
    },
    InviteUserToRoom {
        room_id: String,
        user_id: String,
    },
    InviteUserToSpace {
        space_id: String,
        user_id: String,
        child_room_ids: Vec<String>,
    },
    KickUser {
        room_id: String,
        user_id: String,
        reason: Option<String>,
    },
    BanUser {
        room_id: String,
        user_id: String,
        reason: Option<String>,
    },
    UnbanUser {
        room_id: String,
        user_id: String,
        reason: Option<String>,
    },
    SetUserPowerLevel {
        room_id: String,
        user_id: String,
        power_level: i64,
        cascade_child_room_ids: Vec<String>,
    },
    UpdateRoomPowerLevelsPolicy {
        room_id: String,
        policy: RoomPowerLevelsPolicyUpdate,
    },
    ModerateCallPowerLevel {
        room_id: String,
        user_id: String,
        action: CallPowerLevelModerationAction,
    },
    DisconnectCallParticipant {
        room_id: String,
        user_id: String,
        reason: String,
    },
    RedactUserRecentMessages {
        room_id: String,
        user_id: String,
        limit: Option<usize>,
        reason: Option<String>,
    },
    DismissBulkRedactReport,
    SpaceModerateUser {
        space_id: String,
        user_id: String,
        action: SpaceModerationAction,
        reason: Option<String>,
        cascade_child_room_ids: Vec<String>,
    },
    DismissSpaceCascadeReport,
    FetchRoomSettings {
        room_id: String,
    },
    UpdateRoomProfile {
        room_id: String,
        name: String,
        topic: Option<String>,
    },
    SetRoomAvatar {
        room_id: String,
        file_path: String,
    },
    UpdateRoomAvatarBytes {
        room_id: String,
        data: Vec<u8>,
        mime_type: String,
    },
    UpdateRoomJoinRule {
        room_id: String,
        join_rule: RoomJoinRuleMode,
    },
    UpdateRoomHistoryVisibility {
        room_id: String,
        history_visibility: RoomHistoryVisibility,
    },
    UpdateRoomGuestAccess {
        room_id: String,
        guest_access: bool,
    },
    UpdateRoomServerAcl {
        room_id: String,
        allow: Vec<String>,
        deny: Vec<String>,
        allow_ip_literals: bool,
    },
    ManageRoomAlias {
        room_id: String,
        action: RoomAliasAction,
    },
    EnableRoomEncryption {
        room_id: String,
    },
    PaginateBack {
        room_id: String,
        limit: u16,
    },
    SendMessage {
        room_id: String,
        client_txn_id: String,
        body: String,
        reply_to_event_id: Option<String>,
        thread_root_event_id: Option<String>,
    },
    RetryFailedMessage {
        room_id: String,
        message_id: String,
    },
    RetryMessageDecryption {
        room_id: String,
        event_id: String,
    },
    DismissFailedMessage {
        room_id: String,
        message_id: String,
    },
    ToggleReaction {
        room_id: String,
        target_event_id: String,
        key: String,
    },
    SendAttachment {
        room_id: String,
        filename: String,
        mime_type: String,
        bytes: Arc<[u8]>,
        thread_root_event_id: Option<String>,
    },
    SendVoiceNote {
        room_id: String,
        filename: String,
        mime_type: String,
        duration_ms: u64,
        waveform: Vec<u16>,
        data: Vec<u8>,
        reply_to_event_id: Option<String>,
    },
    SetRoomDraft {
        room_id: String,
        body: String,
        reply_to_event_id: Option<String>,
    },
    HydrateRoomDrafts {
        drafts: BTreeMap<String, RoomDraft>,
    },
    DownloadAttachment {
        room_id: String,
        event_id: String,
    },
    EditMessage {
        room_id: String,
        target_event_id: String,
        new_body: String,
    },
    RedactMessage {
        room_id: String,
        target_event_id: String,
        reason: Option<String>,
    },
    FetchPrivateImagePreview {
        room_id: String,
        event_id: String,
    },
    /// Fetches original image bytes from cache (or network on miss) for the full-res lightbox
    /// without churning thumbnail preview state.
    FetchLightboxImage {
        request_id: u64,
        source: LightboxMediaSource,
    },
    SetTyping {
        room_id: String,
        typing: bool,
    },
    MarkRoomAsRead {
        room_id: String,
        event_id: Option<String>,
    },
    SearchRoomMessages {
        room_id: String,
        query: String,
    },
    ClearRoomSearch,
    FetchPinnedMessages {
        room_id: String,
    },
    PinMessage {
        room_id: String,
        event_id: String,
    },
    UnpinMessage {
        room_id: String,
        event_id: String,
    },
    ForwardMessage {
        source_room_id: String,
        event_id: String,
        target_room_id: String,
    },
    ClearForwardState,
    FetchPublicRooms {
        server: Option<String>,
        search_term: Option<String>,
        since: Option<String>,
    },
    ClearPublicRooms,

    // --- Per-Room Notifications, Account Profile, Sessions & Ignored Users ---
    FetchRoomNotificationMode {
        room_id: String,
    },
    SetRoomNotificationMode {
        room_id: String,
        mode: RoomNotificationMode,
    },
    FetchAccountProfile,
    UpdateOwnDisplayName {
        display_name: String,
    },
    UpdateOwnAvatar {
        file_path: String,
    },
    UpdateOwnAvatarBytes {
        data: Vec<u8>,
        mime_type: String,
    },
    FetchAccountDevices,
    DeleteAccountDevice {
        device_id: String,
        password: Option<SecretString>,
    },
    FetchIgnoredUsers,
    IgnoreUser {
        user_id: String,
    },
    UnignoreUser {
        user_id: String,
    },

    // --- MSC2545 Custom Emojis, Stickers & Public Media Cache ---
    FetchPublicMedia {
        mxc_uri: String,
    },
    SendSticker {
        room_id: String,
        client_txn_id: String,
        shortcode: String,
        body: String,
        mxc_uri: String,
        mime_type: String,
        width: Option<u32>,
        height: Option<u32>,
        thread_root_event_id: Option<String>,
    },
    CreateImagePack {
        target_id: String,
        state_key: String,
        display_name: Option<String>,
        usage: ImagePackUsage,
    },
    DeleteImagePack {
        target_id: String,
        state_key: String,
    },
    UploadPackEntry {
        target_id: String,
        state_key: String,
        pack_display_name: Option<String>,
        shortcode: String,
        mime_type: String,
        bytes: Arc<[u8]>,
        width: Option<u32>,
        height: Option<u32>,
        usage: ImagePackUsage,
    },
    UpdatePackEntry {
        target_id: String,
        state_key: String,
        old_shortcode: String,
        new_shortcode: String,
        body: Option<String>,
        usage: ImagePackUsage,
    },
    RemovePackEntry {
        target_id: String,
        state_key: String,
        shortcode: String,
    },

    // --- MSC4577 Call Soundboard Packs ---
    UploadSoundboardClip {
        target_id: String,
        state_key: String,
        pack_display_name: Option<String>,
        shortcode: String,
        body: Option<String>,
        mime_type: String,
        duration_ms: Option<u64>,
        bytes: Arc<[u8]>,
    },
    RemoveSoundboardClip {
        target_id: String,
        state_key: String,
        shortcode: String,
    },

    // --- E2EE Secret Storage, Cross-Signing & SAS Verification ---
    RecoverEncryption {
        recovery_key: SecretString,
        fix_backup: bool,
    },
    EnableRecovery {
        passphrase: Option<SecretString>,
    },
    DismissRecoveryBanner,
    BootstrapCrossSigning {
        password: Option<SecretString>,
    },
    StartUserVerification {
        user_id: String,
    },
    StartDeviceVerification {
        user_id: String,
        device_id: String,
    },
    AcceptVerification {
        flow_id: String,
    },
    ConfirmSas {
        flow_id: String,
    },
    MismatchSas {
        flow_id: String,
    },
    CancelVerification {
        flow_id: String,
    },
    RequestDeviceVerification {
        user_id: String,
        device_id: String,
    },
    ConfirmSasMatch {
        flow_id: String,
    },
    FetchEncryptionRecoveryState,
    RecoverWithKey {
        recovery_key: RedactedSecret,
    },
    ResetRecoveryKey,
    ExportRoomKeys {
        path: PathBuf,
        passphrase: SecretString,
    },
    ImportRoomKeys {
        path: PathBuf,
        passphrase: SecretString,
    },
    ClearRoomKeyBackupStatus,
    ClearActiveVerification,
    ClearGeneratedRecoveryKey,

    // --- Calling & Ringing (MSC4075 / MSC4310) ---
    SendCallNotification {
        room_id: String,
        notification_type: CallNotificationType,
    },
    DeclineIncomingCall {
        room_id: String,
        notification_event_id: String,
    },
    ExpireIncomingCall {
        room_id: String,
        notification_event_id: String,
    },
    DismissIncomingCall {
        room_id: Option<String>,
    },
    SilenceIncomingCall,
    SendCallSummary {
        room_id: String,
        duration_secs: u64,
        caller_mxid: String,
    },

    // --- Actor Lifecycle ---
    Shutdown,
}

/// Compatibility alias for Phase 0 callers.
pub type UiCommand = CoreCommand;

/// Normalized facts emitted by any `MatrixBackend` implementation into `AppState::reduce_backend_event`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BackendEvent {
    HomeserverDiscovered(HomeserverAuthDiscovery),
    OAuthBrowserReady {
        homeserver_url: String,
        authorization_url: String,
        redirect_uri: String,
    },
    OAuthCancelled {
        generation: u64,
    },
    SessionEstablished(SessionMeta),
    SessionExpired {
        reason: String,
        soft_logout: bool,
    },
    AuthFailed {
        homeserver_url: String,
        username: String,
        reason: String,
    },
    LoggedOut,
    SyncLifecycleChanged(SyncLifecycle),
    TopologyUpdated {
        spaces: Vec<SpaceItem>,
        rooms: Vec<RoomItem>,
        space_topics: BTreeMap<String, String>,
        space_unjoined_rooms: BTreeMap<String, Vec<SpaceChildPreview>>,
        dm_peer_statuses: BTreeMap<String, DmPeerStatus>,
    },
    AvatarUrlsSynced {
        space_avatars: BTreeMap<String, String>,
        room_avatars: BTreeMap<String, String>,
    },
    SpaceHierarchyUpdated {
        space_id: String,
        unjoined_rooms: Vec<SpaceChildPreview>,
    },
    SpaceSettingsLoaded(SpaceSettingsSnapshot),
    SpaceReady {
        space_id: String,
    },
    SpaceChannelCreated {
        space_id: String,
        room_id: String,
    },
    SpaceCascadeCompleted(SpaceCascadeReport),
    BulkRedactCompleted {
        report: BulkRedactReport,
        redacted_event_ids: Vec<String>,
    },
    RoomEntered {
        room_id: String,
    },
    RoomKnocked {
        room_id: String,
        target: String,
    },
    KnockedRoomsUpdated {
        room_ids: BTreeSet<String>,
    },
    JoinRequiresKnock {
        target: String,
        via: Vec<String>,
        message: String,
    },
    RoomMembersUpdated {
        room_id: String,
        snapshot: RoomMembersSnapshot,
    },
    LocalRoomMembershipRevoked {
        room_id: String,
        banned: bool,
        reason: Option<String>,
    },
    LocalCallForceDisconnected {
        room_id: String,
        moderator_id: String,
        reason: Option<String>,
    },
    LocalRoomPowerLevelsUpdated {
        room_id: String,
        local_power_level: i64,
        events_default: i64,
        call_member_level: i64,
    },
    RoomSettingsUpdated {
        room_id: String,
        snapshot: RoomSettingsSnapshot,
    },
    UserSearchResults {
        query: String,
        results: Vec<UserSearchResult>,
    },
    PendingInvitesUpdated {
        invites: Vec<PendingInvite>,
    },
    DirectMessageReady {
        room_id: String,
    },
    TimelineDiff {
        room_id: String,
        items: Vec<TimelineEventItem>,
        prepend_history: bool,
        has_more_back: Option<bool>,
    },
    MessageDelivered {
        room_id: String,
        client_txn_id: String,
        event_id: String,
    },
    MessageDeliveryFailed {
        room_id: String,
        client_txn_id: String,
        error: String,
    },
    MessageEdited {
        room_id: String,
        target_event_id: String,
        edit_event_id: String,
        sender: String,
        new_body: String,
        inline_emotes: BTreeMap<String, String>,
        edited_ts_ms: u64,
    },
    ReactionUpserted {
        room_id: String,
        target_event_id: String,
        sender: String,
        key: String,
    },
    ReactionRemoved {
        room_id: String,
        target_event_id: String,
        sender: String,
        key: String,
    },
    EventRedacted {
        room_id: String,
        target_event_id: String,
    },
    AttachmentDecrypted {
        room_id: String,
        event_id: String,
        filename: String,
        mime_type: String,
        data: Arc<[u8]>,
    },
    PrivateImagePreviewReady {
        room_id: String,
        event_id: String,
        mime_type: String,
        data: Arc<[u8]>,
    },
    PrivateImagePreviewError {
        room_id: String,
        event_id: String,
        reason: String,
    },
    LightboxImageReady {
        request_id: u64,
        mime_type: String,
        data: Arc<[u8]>,
    },
    LightboxImageError {
        request_id: u64,
        reason: String,
    },
    VerificationUpdated(VerificationSession),
    ActiveVerificationUpdated {
        state: ActiveVerificationState,
        initiated_by_us: bool,
    },
    EncryptionStatusChanged {
        cross_signing_ready: bool,
        verified: bool,
    },
    RecoveryStateChanged(RecoveryState),
    RecoveryStatusUpdated(RecoveryStatusSnapshot),
    RecoveryCompleted {
        generated_key: Option<SecretString>,
    },
    RoomImagePackUpdated {
        room_id: String,
        state_key: String,
        pack: Option<ImagePack>,
    },
    AccountImagePackUpdated {
        state_key: String,
        pack: Option<ImagePack>,
    },
    AccountPackRoomsUpdated(BTreeMap<String, BTreeSet<String>>),
    RoomSoundboardUpdated {
        room_id: String,
        state_key: String,
        pack: Option<SoundboardPack>,
    },
    AccountSoundboardRoomsUpdated(BTreeMap<String, BTreeSet<String>>),
    PublicMediaReady {
        mxc_uri: String,
        mime_type: String,
        data: Arc<[u8]>,
    },
    PublicMediaError {
        mxc_uri: String,
        reason: String,
    },
    CacheStatsUpdated(CacheStats),
    TypingUsersUpdated {
        room_id: String,
        users: Vec<TypingUser>,
    },
    RoomReadStateUpdated {
        room_id: String,
        last_read_event_id: Option<String>,
        receipts_by_event: Option<BTreeMap<String, Vec<TypingUser>>>,
    },
    RoomSearchResultsUpdated {
        room_id: String,
        query: String,
        server_results: Vec<RoomSearchResult>,
        server_search_used: bool,
    },
    RoomPinnedMessagesUpdated {
        room_id: String,
        snapshot: RoomPinnedSnapshot,
    },
    MessageForwarded {
        source_room_id: String,
        event_id: String,
        target_room_id: String,
        new_event_id: String,
    },
    MessageForwardFailed {
        source_room_id: String,
        event_id: String,
        target_room_id: String,
        error: String,
    },
    PublicRoomsLoaded(PublicRoomDirectoryPage),
    PublicRoomsFailed {
        error: String,
    },
    RoomKeysExported {
        path: String,
    },
    RoomKeysImported {
        imported_count: u64,
        total_count: u64,
    },
    RoomKeyBackupFailed {
        error: String,
    },
    RoomNotificationModeUpdated {
        room_id: String,
        mode: RoomNotificationMode,
    },
    AccountProfileUpdated {
        profile: AccountProfileSnapshot,
    },
    AccountDevicesUpdated {
        devices: Vec<AccountDeviceItem>,
    },
    IgnoredUsersUpdated {
        user_ids: Vec<String>,
    },
    UserStatusAccountDataLoaded {
        status: SelectableUserStatus,
    },
    PeerPresenceUpdated {
        updates: Vec<(String, UserPresenceStatus)>,
    },
    RoomCallMembersUpdated {
        room_id: String,
        members: Vec<ActiveCallMember>,
    },
    ActiveCallMembersHydrated {
        by_room: BTreeMap<String, Vec<ActiveCallMember>>,
    },
    IncomingCallNotification {
        event_id: String,
        room_id: String,
        sender: String,
        sender_device_id: Option<String>,
        sender_display_name: String,
        notification_type: CallNotificationType,
        origin_ts_ms: u64,
        sender_ts_ms: Option<u64>,
        lifetime_ms: u64,
        now_ms: u64,
    },
    IncomingCallDeclined {
        event_id: String,
        room_id: String,
        sender: String,
        sender_display_name: String,
        notification_event_id: String,
        origin_ts_ms: u64,
    },
    Error {
        scope: String,
        message: String,
    },
}

/// Declarative side-effect intents returned by `AppState::reduce_command` for `CoreActor` to execute.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BackendEffect {
    DiscoverHomeserverAuth {
        homeserver_input: String,
    },
    StartOAuthLogin {
        homeserver_input: String,
        store_dir: PathBuf,
        store_passphrase: SecretString,
        prompt_create: bool,
        generation: u64,
    },
    CancelOAuthLogin,
    Login {
        homeserver_url: String,
        username: String,
        password: SecretString,
        store_dir: PathBuf,
        store_passphrase: SecretString,
    },
    RestoreSession {
        store_dir: PathBuf,
        store_passphrase: SecretString,
    },
    Logout,
    CreateSpace {
        name: String,
        topic: Option<String>,
        invite_user_ids: Vec<String>,
    },
    UpdateSpaceProfile {
        space_id: String,
        name: Option<String>,
        topic: Option<String>,
    },
    SetSpaceAvatar {
        space_id: String,
        path: PathBuf,
    },
    AddRoomToSpace {
        space_id: String,
        room_id: String,
    },
    RemoveRoomFromSpace {
        space_id: String,
        room_id: String,
    },
    LeaveSpace {
        space_id: String,
    },
    FetchSpaceHierarchy {
        space_id: String,
    },
    FetchSpaceSettings {
        space_id: String,
    },
    UpdateSpaceAvatar {
        space_id: String,
        data: Vec<u8>,
        mime_type: String,
    },
    CreateSpaceChannel {
        space_id: String,
        name: String,
        topic: Option<String>,
        kind: SpaceChannelKind,
        encrypted: bool,
        suggested: bool,
        access: SpaceChannelAccess,
    },
    AddSpaceChild {
        space_id: String,
        child_room_id: String,
        suggested: bool,
    },
    RemoveSpaceChild {
        space_id: String,
        child_room_id: String,
    },
    ReorderSpaceChild {
        space_id: String,
        child_room_id: String,
        new_index: usize,
    },
    SetSpaceChildSuggested {
        space_id: String,
        child_room_id: String,
        suggested: bool,
    },
    CreateRoom {
        name: String,
        topic: Option<String>,
        parent_space_id: Option<String>,
        kind: RoomKind,
        encrypted: bool,
        is_direct: bool,
        invite_user_ids: Vec<String>,
    },
    JoinRoom {
        room_id: String,
    },
    JoinSpaceRoom {
        room_id: String,
        via: Vec<String>,
    },
    KnockRoom {
        room_id_or_alias: String,
        via: Vec<String>,
        reason: Option<String>,
    },
    LeaveRoom {
        room_id: String,
    },
    SearchUsers {
        query: String,
        limit: u32,
    },
    StartDirectMessage {
        user_id: String,
    },
    AcceptInvite {
        room_id: String,
    },
    DeclineInvite {
        room_id: String,
    },
    FetchRoomMembers {
        room_id: String,
    },
    RefreshDmPeerStatus {
        room_id: String,
    },
    InviteUserToRoom {
        room_id: String,
        user_id: String,
    },
    InviteUserToSpace {
        space_id: String,
        user_id: String,
        child_room_ids: Vec<String>,
    },
    KickUser {
        room_id: String,
        user_id: String,
        reason: Option<String>,
    },
    BanUser {
        room_id: String,
        user_id: String,
        reason: Option<String>,
    },
    UnbanUser {
        room_id: String,
        user_id: String,
        reason: Option<String>,
    },
    SetUserPowerLevel {
        room_id: String,
        user_id: String,
        power_level: i64,
        cascade_child_room_ids: Vec<String>,
    },
    UpdateRoomPowerLevelsPolicy {
        room_id: String,
        policy: RoomPowerLevelsPolicyUpdate,
    },
    ModerateCallPowerLevel {
        room_id: String,
        user_id: String,
        action: CallPowerLevelModerationAction,
    },
    DisconnectCallParticipant {
        room_id: String,
        user_id: String,
        reason: String,
    },
    RedactUserRecentMessages {
        room_id: String,
        user_id: String,
        event_ids: Vec<String>,
        reason: Option<String>,
    },
    SpaceModerateUser {
        space_id: String,
        user_id: String,
        action: SpaceModerationAction,
        reason: Option<String>,
        cascade_child_room_ids: Vec<String>,
    },
    FetchRoomSettings {
        room_id: String,
    },
    UpdateRoomProfile {
        room_id: String,
        name: String,
        topic: Option<String>,
    },
    SetRoomAvatar {
        room_id: String,
        file_path: String,
    },
    UpdateRoomAvatarBytes {
        room_id: String,
        data: Vec<u8>,
        mime_type: String,
    },
    UpdateRoomJoinRule {
        room_id: String,
        join_rule: RoomJoinRuleMode,
    },
    UpdateRoomHistoryVisibility {
        room_id: String,
        history_visibility: RoomHistoryVisibility,
    },
    UpdateRoomGuestAccess {
        room_id: String,
        guest_access: bool,
    },
    UpdateRoomServerAcl {
        room_id: String,
        acl: RoomServerAcl,
    },
    ManageRoomAlias {
        room_id: String,
        action: RoomAliasAction,
    },
    EnableRoomEncryption {
        room_id: String,
    },
    PaginateBack {
        room_id: String,
        limit: u16,
    },
    SendMessage {
        room_id: String,
        client_txn_id: String,
        body: String,
        formatted_html: Option<String>,
        reply_to_event_id: Option<String>,
        thread_root_event_id: Option<String>,
    },
    SendSticker {
        room_id: String,
        client_txn_id: String,
        body: String,
        mxc_uri: String,
        mime_type: String,
        width: Option<u32>,
        height: Option<u32>,
        thread_root_event_id: Option<String>,
    },
    FetchPublicMedia {
        mxc_uri: String,
    },
    PutRoomImagePack {
        target_id: String,
        state_key: String,
        pack: Option<ImagePack>,
    },
    UploadAndPutPackEntry {
        target_id: String,
        state_key: String,
        base_pack: ImagePack,
        shortcode: String,
        mime_type: String,
        bytes: Arc<[u8]>,
        width: Option<u32>,
        height: Option<u32>,
        usage: ImagePackUsage,
    },
    PutRoomSoundboard {
        target_id: String,
        state_key: String,
        pack: Option<SoundboardPack>,
    },
    UploadAndPutSoundboardClip {
        target_id: String,
        state_key: String,
        base_pack: SoundboardPack,
        shortcode: String,
        body: Option<String>,
        mime_type: String,
        duration_ms: Option<u64>,
        bytes: Arc<[u8]>,
    },
    ToggleReaction {
        room_id: String,
        target_event_id: String,
        key: String,
    },
    SendAttachment {
        room_id: String,
        filename: String,
        mime_type: String,
        bytes: Arc<[u8]>,
        thread_root_event_id: Option<String>,
    },
    SendVoiceNote {
        room_id: String,
        filename: String,
        mime_type: String,
        duration_ms: u64,
        waveform: Vec<u16>,
        data: Vec<u8>,
        reply_to_event_id: Option<String>,
    },
    DownloadAttachment {
        room_id: String,
        event_id: String,
    },
    EditMessage {
        room_id: String,
        target_event_id: String,
        new_body: String,
        formatted_html: Option<String>,
    },
    RedactMessage {
        room_id: String,
        target_event_id: String,
        reason: Option<String>,
    },
    FetchPrivateImagePreview {
        room_id: String,
        event_id: String,
    },
    FetchLightboxImage {
        request_id: u64,
        source: LightboxMediaSource,
    },
    SetTyping {
        room_id: String,
        typing: bool,
    },
    MarkRoomAsRead {
        room_id: String,
        event_id: Option<String>,
    },
    SearchRoomMessages {
        room_id: String,
        query: String,
    },
    FetchPinnedMessages {
        room_id: String,
    },
    PinMessage {
        room_id: String,
        event_id: String,
    },
    UnpinMessage {
        room_id: String,
        event_id: String,
    },
    ForwardMessage {
        source_room_id: String,
        event_id: String,
        target_room_id: String,
    },
    FetchPublicRooms {
        server: Option<String>,
        search_term: Option<String>,
        since: Option<String>,
    },
    RetryMessageDecryption {
        room_id: String,
        event_id: String,
    },
    FetchRoomNotificationMode {
        room_id: String,
    },
    SetRoomNotificationMode {
        room_id: String,
        mode: RoomNotificationMode,
    },
    FetchAccountProfile,
    UpdateOwnDisplayName {
        display_name: String,
    },
    UpdateOwnAvatar {
        file_path: String,
    },
    UpdateOwnAvatarBytes {
        data: Vec<u8>,
        mime_type: String,
    },
    FetchAccountDevices,
    DeleteAccountDevice {
        device_id: String,
        password: Option<SecretString>,
    },
    FetchIgnoredUsers,
    IgnoreUser {
        user_id: String,
    },
    UnignoreUser {
        user_id: String,
    },
    RecoverEncryption {
        recovery_key: SecretString,
        fix_backup: bool,
    },
    EnableRecovery {
        passphrase: Option<SecretString>,
    },
    BootstrapCrossSigning {
        password: Option<SecretString>,
    },
    StartUserVerification {
        user_id: String,
    },
    StartDeviceVerification {
        user_id: String,
        device_id: String,
    },
    AcceptVerification {
        flow_id: String,
    },
    ConfirmSas {
        flow_id: String,
    },
    MismatchSas {
        flow_id: String,
    },
    CancelVerification {
        flow_id: String,
    },
    RequestDeviceVerification {
        user_id: String,
        device_id: String,
    },
    FetchEncryptionRecoveryState,
    RecoverWithKey {
        recovery_key: RedactedSecret,
    },
    ResetRecoveryKey,
    ExportRoomKeys {
        path: PathBuf,
        passphrase: SecretString,
    },
    ImportRoomKeys {
        path: PathBuf,
        passphrase: SecretString,
    },
    SetPrivateCacheMode(PrivateCacheMode),
    SetPublicCacheMaxMb(u32),
    ClearPublicCache,
    WipePrivateCache,
    WipePrivateRamCache,
    TrimForTray,
    SendCallNotification {
        room_id: String,
        notification_type: CallNotificationType,
        lifetime_ms: u64,
    },
    SendCallDecline {
        room_id: String,
        notification_event_id: String,
    },
    SendCallSummary {
        room_id: String,
        duration_secs: u64,
        caller_mxid: String,
    },
    SetUserStatus {
        status: SelectableUserStatus,
    },
    ApplyUserPresence {
        status: SelectableUserStatus,
    },
    ShutdownActor,
}

/// Events streamed over bounded `flume` channels from `ratrix-core` (Tokio) to `ratrix-ui` (GPUI).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CoreEvent {
    /// Zero-copy shared immutable state snapshot for foreground GPUI rendering.
    StateChanged(Arc<AppState>),
    /// Ask the GPUI foreground window to open the OAuth authorization URL in the OS browser.
    OpenBrowserUrl { url: String },
    /// Newly generated E2EE recovery key returned once when enabling recovery.
    RecoveryKeyGenerated { recovery_key: SecretString },
    /// Decrypted private image attachment preview bytes fetched strictly via `SplitMediaCache`.
    PrivateImagePreviewLoaded {
        room_id: String,
        event_id: String,
        mime_type: String,
        data: Arc<[u8]>,
    },
    /// Private image preview fetch failure surfaced for crisp placeholder rendering.
    PrivateImagePreviewFailed {
        room_id: String,
        event_id: String,
        reason: String,
    },
    /// Full-resolution image bytes fetched for the Image Lightbox without churning thumbnail caches.
    LightboxImageLoaded {
        request_id: u64,
        mime_type: String,
        data: Arc<[u8]>,
    },
    /// Full-resolution Image Lightbox fetch failure.
    LightboxImageFailed { request_id: u64, reason: String },
    /// Decrypted (or public) attachment bytes delivered out-of-band so `AppState` stays lean.
    AttachmentDownloaded {
        room_id: String,
        event_id: String,
        filename: String,
        mime_type: String,
        data: Arc<[u8]>,
    },
    /// Public custom emoji / sticker / soundboard asset bytes delivered out-of-band.
    PublicMediaLoaded {
        mxc_uri: String,
        mime_type: String,
        data: Arc<[u8]>,
    },
    /// Public asset fetch failure surfaced for UI fallback rendering.
    PublicMediaFailed { mxc_uri: String, reason: String },
    /// Emitted when `SystemSettings::desktop_notifications` is enabled and a remote message arrives.
    DesktopNotification {
        room_id: String,
        room_name: String,
        sender: String,
        summary: String,
    },
    /// Emitted when an inbound MSC4310 decline stops an active call ring.
    CallDeclined {
        room_id: String,
        notification_event_id: String,
        decliner_user_id: String,
        decliner_display_name: String,
    },
    /// Surfaced non-fatal backend error.
    ErrorOccurred { scope: String, message: String },
}

/// Pure output of a deterministic `AppState` reduction step.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ReduceOutcome {
    pub state_changed: bool,
    pub effects: Vec<BackendEffect>,
    pub edge_events: Vec<CoreEvent>,
}

impl ReduceOutcome {
    #[inline]
    pub fn noop() -> Self {
        Self::default()
    }

    #[inline]
    pub fn changed() -> Self {
        Self {
            state_changed: true,
            effects: Vec::new(),
            edge_events: Vec::new(),
        }
    }

    #[inline]
    pub fn with_effect(state_changed: bool, effect: BackendEffect) -> Self {
        Self {
            state_changed,
            effects: vec![effect],
            edge_events: Vec::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::{BackendEffect, CoreCommand};
    use crate::domain::SecretString;

    #[test]
    fn secret_bearing_commands_and_effects_redact_debug_output() {
        let cmd_login = CoreCommand::Login {
            homeserver_url: "https://matrix.org".to_owned(),
            username: "alice".to_owned(),
            password: SecretString::new("super-secret-pw-123"),
            store_dir: PathBuf::from("/tmp/s"),
            store_passphrase: SecretString::new("store-passphrase-xyz"),
        };
        let dbg_cmd_login = format!("{cmd_login:?}");
        assert!(!dbg_cmd_login.contains("super-secret-pw-123"));
        assert!(!dbg_cmd_login.contains("store-passphrase-xyz"));
        assert!(dbg_cmd_login.contains("[REDACTED]"));

        let cmd_restore = CoreCommand::RestoreSession {
            store_dir: PathBuf::from("/tmp/s"),
            store_passphrase: SecretString::new("restore-passphrase-xyz"),
        };
        let dbg_cmd_restore = format!("{cmd_restore:?}");
        assert!(!dbg_cmd_restore.contains("restore-passphrase-xyz"));
        assert!(dbg_cmd_restore.contains("[REDACTED]"));

        let cmd_boot = CoreCommand::BootstrapCrossSigning {
            password: Some(SecretString::new("uiaa-secret-pw")),
        };
        let dbg_cmd_boot = format!("{cmd_boot:?}");
        assert!(!dbg_cmd_boot.contains("uiaa-secret-pw"));
        assert!(dbg_cmd_boot.contains("[REDACTED]"));

        let eff_login = BackendEffect::Login {
            homeserver_url: "https://matrix.org".to_owned(),
            username: "alice".to_owned(),
            password: SecretString::new("eff-secret-pw-123"),
            store_dir: PathBuf::from("/tmp/s"),
            store_passphrase: SecretString::new("eff-store-passphrase-xyz"),
        };
        let dbg_eff_login = format!("{eff_login:?}");
        assert!(!dbg_eff_login.contains("eff-secret-pw-123"));
        assert!(!dbg_eff_login.contains("eff-store-passphrase-xyz"));
        assert!(dbg_eff_login.contains("[REDACTED]"));

        let eff_restore = BackendEffect::RestoreSession {
            store_dir: PathBuf::from("/tmp/s"),
            store_passphrase: SecretString::new("eff-restore-passphrase"),
        };
        let dbg_eff_restore = format!("{eff_restore:?}");
        assert!(!dbg_eff_restore.contains("eff-restore-passphrase"));
        assert!(dbg_eff_restore.contains("[REDACTED]"));

        let eff_boot = BackendEffect::BootstrapCrossSigning {
            password: Some(SecretString::new("eff-uiaa-pw")),
        };
        let dbg_eff_boot = format!("{eff_boot:?}");
        assert!(!dbg_eff_boot.contains("eff-uiaa-pw"));
        assert!(dbg_eff_boot.contains("[REDACTED]"));

        let cmd_del_dev = CoreCommand::DeleteAccountDevice {
            device_id: "DEV_OTHER".to_owned(),
            password: Some(SecretString::new("delete-device-secret-pw")),
        };
        let dbg_cmd_del_dev = format!("{cmd_del_dev:?}");
        assert!(!dbg_cmd_del_dev.contains("delete-device-secret-pw"));
        assert!(dbg_cmd_del_dev.contains("[REDACTED]"));

        let eff_del_dev = BackendEffect::DeleteAccountDevice {
            device_id: "DEV_OTHER".to_owned(),
            password: Some(SecretString::new("eff-delete-device-secret-pw")),
        };
        let dbg_eff_del_dev = format!("{eff_del_dev:?}");
        assert!(!dbg_eff_del_dev.contains("eff-delete-device-secret-pw"));
        assert!(dbg_eff_del_dev.contains("[REDACTED]"));
    }

    #[test]
    fn redacted_secret_and_recovery_snapshot_redact_debug_and_skip_serde() {
        use crate::domain::{RecoveryStateKind, RecoveryStatusSnapshot, RedactedSecret};

        let secret = RedactedSecret::new("EsTc-super-secret-recovery-key");
        assert_eq!(secret.as_str(), "EsTc-super-secret-recovery-key");
        assert_eq!(format!("{secret:?}"), "[REDACTED]");

        let cmd_recover = CoreCommand::RecoverWithKey {
            recovery_key: secret.clone(),
        };
        let dbg_cmd = format!("{cmd_recover:?}");
        assert!(!dbg_cmd.contains("EsTc-super-secret-recovery-key"));
        assert!(dbg_cmd.contains("[REDACTED]"));

        let eff_recover = BackendEffect::RecoverWithKey {
            recovery_key: secret.clone(),
        };
        let dbg_eff = format!("{eff_recover:?}");
        assert!(!dbg_eff.contains("EsTc-super-secret-recovery-key"));
        assert!(dbg_eff.contains("[REDACTED]"));

        let snap = RecoveryStatusSnapshot {
            state: RecoveryStateKind::Enabled,
            is_cross_signing_ready: true,
            is_backup_enabled: true,
            is_current_device_verified: true,
            busy: false,
            last_error: None,
            generated_recovery_key: Some(secret),
        };
        let dbg_snap = format!("{snap:?}");
        assert!(!dbg_snap.contains("EsTc-super-secret-recovery-key"));
        assert!(dbg_snap.contains("[REDACTED]"));

        let json = serde_json::to_string(&snap).expect("serialize RecoveryStatusSnapshot");
        assert!(!json.contains("EsTc-super-secret-recovery-key"));
        assert!(!json.contains("generated_recovery_key"));
    }

    #[test]
    fn room_key_export_and_import_commands_redact_passphrases_in_debug() {
        let secret = "ultra-secret-megolm-backup-passphrase-999";
        let cmd_exp = CoreCommand::ExportRoomKeys {
            path: PathBuf::from("/tmp/keys.txt"),
            passphrase: SecretString::new(secret),
        };
        let cmd_imp = CoreCommand::ImportRoomKeys {
            path: PathBuf::from("/tmp/keys.txt"),
            passphrase: SecretString::new(secret),
        };
        let eff_exp = BackendEffect::ExportRoomKeys {
            path: PathBuf::from("/tmp/keys.txt"),
            passphrase: SecretString::new(secret),
        };
        let eff_imp = BackendEffect::ImportRoomKeys {
            path: PathBuf::from("/tmp/keys.txt"),
            passphrase: SecretString::new(secret),
        };
        for dbg in [
            format!("{cmd_exp:?}"),
            format!("{cmd_imp:?}"),
            format!("{eff_exp:?}"),
            format!("{eff_imp:?}"),
        ] {
            assert!(!dbg.contains(secret), "passphrase leaked in Debug: {dbg}");
            assert!(dbg.contains("[REDACTED]"));
        }
    }
}
