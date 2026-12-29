//! Trait abstraction wrapping `matrix-sdk` + `vodozemac` behind clean domain contracts.

#[cfg(feature = "sdk")]
pub mod sdk;

use std::{future::Future, path::PathBuf, sync::Arc};

use thiserror::Error;

use crate::{
    domain::{
        AccountDeviceItem, AccountProfileSnapshot, BulkRedactReport, HomeserverAuthDiscovery,
        PublicRoomDirectoryPage, RecoveryStatusSnapshot, RedactedSecret, RoomAliasAction,
        RoomHistoryVisibility, RoomJoinRuleMode, RoomKind, RoomMembersSnapshot,
        RoomNotificationMode, RoomPinnedSnapshot, RoomPowerLevelsPolicyUpdate, RoomSearchResult,
        RoomServerAcl, RoomSettingsSnapshot, SecretString, SelectableUserStatus, SessionMeta,
        SpaceCascadeReport, SpaceChannelAccess, SpaceChannelKind, SpaceChildPreview,
        SpaceModerationAction, SpaceSettingsSnapshot, TimelineEventItem, UserSearchResult,
    },
    image_pack::ImagePack,
    protocol::BackendEvent,
    soundboard_pack::SoundboardPack,
};

#[cfg(feature = "sdk")]
pub use sdk::MatrixSdkBackend;

/// Computes whether the current/own Matrix device is genuinely verified.
///
/// `matrix-sdk-crypto`'s `Device::is_verified()` returns `true` for our own local device via
/// `is_locally_trusted()` even when cross-signing is missing/incomplete or the device has not
/// been signed by our self-signing key. For the current session, only cross-signing trust counts,
/// and only when cross-signing keys are complete locally.
#[inline]
#[cfg_attr(not(feature = "sdk"), allow(dead_code))]
pub(crate) fn compute_own_device_verified(
    cross_signing_ready: bool,
    verified_with_cross_signing: bool,
) -> bool {
    cross_signing_ready && verified_with_cross_signing
}

/// Computes the `AccountDeviceItem::is_verified` flag for either the current session or a remote
/// device on the same account.
///
/// - Current device: requires `cross_signing_ready && verified_with_cross_signing` (ignoring
///   `Device::is_verified()`'s local-only self-trust).
/// - Remote device: uses `is_verified` (cross-signed or locally trusted by this session).
#[inline]
#[cfg_attr(not(feature = "sdk"), allow(dead_code))]
pub(crate) fn compute_account_device_verified(
    is_current: bool,
    cross_signing_ready: bool,
    verified_with_cross_signing: bool,
    is_verified: bool,
) -> bool {
    if is_current {
        compute_own_device_verified(cross_signing_ready, verified_with_cross_signing)
    } else {
        is_verified
    }
}

/// Errors surfaced by [`MatrixBackend`] operations.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum BackendError {
    #[error("not authenticated")]
    NotAuthenticated,
    #[error("authentication failed: {0}")]
    Auth(String),
    #[error("local encrypted store error: {0}")]
    Store(String),
    #[error("room `{0}` not found in local client state")]
    RoomNotFound(String),
    #[error("verification session `{0}` not found")]
    VerificationNotFound(String),
    #[error("attachment media source for event `{0}` is not cached")]
    AttachmentNotFound(String),
    #[error("insufficient permissions: {0}")]
    Forbidden(String),
    #[error("knock required to join `{target}`: {message}")]
    KnockRequired {
        target: String,
        via: Vec<String>,
        message: String,
    },
    #[error("invalid parameter: {0}")]
    InvalidInput(String),
    #[error("operation cancelled")]
    Cancelled,
    #[error("matrix protocol error: {0}")]
    Protocol(String),
}

#[derive(Debug, Clone)]
pub struct LoginConfig {
    pub homeserver_url: String,
    pub username: String,
    pub password: SecretString,
    pub store_dir: PathBuf,
    pub store_passphrase: SecretString,
}

#[derive(Debug, Clone)]
pub struct OAuthLoginConfig {
    pub homeserver_input: String,
    pub store_dir: PathBuf,
    pub store_passphrase: SecretString,
    pub prompt_create: bool,
}

#[derive(Debug, Clone)]
pub struct RestoreConfig {
    pub store_dir: PathBuf,
    pub store_passphrase: SecretString,
}

#[derive(Debug, Clone)]
pub struct CreateRoomRequest {
    pub name: String,
    pub topic: Option<String>,
    pub parent_space_id: Option<String>,
    pub kind: RoomKind,
    pub encrypted: bool,
    pub is_direct: bool,
    pub invite_user_ids: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct CreateSpaceChannelRequest {
    pub space_id: String,
    pub name: String,
    pub topic: Option<String>,
    pub kind: SpaceChannelKind,
    pub encrypted: bool,
    pub suggested: bool,
    pub access: SpaceChannelAccess,
}

#[derive(Debug, Clone)]
pub struct SendMessageRequest {
    pub room_id: String,
    pub client_txn_id: String,
    pub body: String,
    pub formatted_html: Option<String>,
    pub reply_to_event_id: Option<String>,
    pub thread_root_event_id: Option<String>,
}

#[derive(Debug, Clone)]
pub struct EditMessageRequest {
    pub room_id: String,
    pub target_event_id: String,
    pub new_body: String,
    pub formatted_html: Option<String>,
}

#[derive(Debug, Clone)]
pub struct SendStickerRequest {
    pub room_id: String,
    pub client_txn_id: String,
    pub body: String,
    pub mxc_uri: String,
    pub mime_type: String,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub thread_root_event_id: Option<String>,
}

#[derive(Debug, Clone)]
pub struct SendAttachmentRequest {
    pub room_id: String,
    pub filename: String,
    pub mime_type: String,
    pub bytes: Arc<[u8]>,
    pub thread_root_event_id: Option<String>,
}

#[derive(Debug, Clone)]
pub struct SendVoiceNoteRequest {
    pub room_id: String,
    pub filename: String,
    pub mime_type: String,
    pub duration_ms: u64,
    pub waveform: Vec<u16>,
    pub data: Vec<u8>,
    pub reply_to_event_id: Option<String>,
}

#[derive(Debug, Clone)]
pub struct PaginatedBatch {
    pub items: Vec<TimelineEventItem>,
    pub has_more_back: bool,
}

#[derive(Debug, Clone)]
pub struct DownloadedAttachment {
    pub room_id: String,
    pub event_id: String,
    pub filename: String,
    pub mime_type: String,
    pub data: Arc<[u8]>,
}

/// Clean application-level trait isolating `matrix-sdk` I/O from `AppState` reducers.
pub trait MatrixBackend: Send + Sync + 'static {
    fn discover_homeserver_auth(
        &self,
        input: &str,
    ) -> impl Future<Output = Result<HomeserverAuthDiscovery, BackendError>> + Send;

    fn start_oauth_login(
        &self,
        cfg: OAuthLoginConfig,
        evt_tx: flume::Sender<BackendEvent>,
    ) -> impl Future<Output = Result<SessionMeta, BackendError>> + Send;

    fn cancel_oauth_login(&self) -> impl Future<Output = Result<(), BackendError>> + Send;

    fn login(
        &self,
        cfg: LoginConfig,
        evt_tx: flume::Sender<BackendEvent>,
    ) -> impl Future<Output = Result<SessionMeta, BackendError>> + Send;

    fn restore_session(
        &self,
        cfg: RestoreConfig,
        evt_tx: flume::Sender<BackendEvent>,
    ) -> impl Future<Output = Result<SessionMeta, BackendError>> + Send;

    fn logout(&self) -> impl Future<Output = Result<(), BackendError>> + Send;

    /// Aborts background sync and closes local client handles without revoking the server token.
    fn shutdown(&self) -> impl Future<Output = Result<(), BackendError>> + Send {
        async { Ok(()) }
    }

    fn create_space(
        &self,
        name: String,
        topic: Option<String>,
        invite_user_ids: Vec<String>,
    ) -> impl Future<Output = Result<String, BackendError>> + Send;

    fn update_space_profile(
        &self,
        space_id: &str,
        name: Option<String>,
        topic: Option<String>,
    ) -> impl Future<Output = Result<(), BackendError>> + Send;

    fn set_space_avatar(
        &self,
        space_id: &str,
        path: PathBuf,
    ) -> impl Future<Output = Result<(), BackendError>> + Send;

    fn add_room_to_space(
        &self,
        space_id: &str,
        room_id: &str,
    ) -> impl Future<Output = Result<(), BackendError>> + Send;

    fn remove_room_from_space(
        &self,
        space_id: &str,
        room_id: &str,
    ) -> impl Future<Output = Result<(), BackendError>> + Send;

    fn leave_space(&self, space_id: &str) -> impl Future<Output = Result<(), BackendError>> + Send;

    fn fetch_space_hierarchy(
        &self,
        space_id: &str,
    ) -> impl Future<Output = Result<Vec<SpaceChildPreview>, BackendError>> + Send;

    fn fetch_space_settings(
        &self,
        _space_id: &str,
    ) -> impl Future<Output = Result<SpaceSettingsSnapshot, BackendError>> + Send {
        async { Err(BackendError::NotAuthenticated) }
    }

    fn update_space_avatar(
        &self,
        _space_id: &str,
        _data: Vec<u8>,
        _mime_type: String,
    ) -> impl Future<Output = Result<(), BackendError>> + Send {
        async { Err(BackendError::NotAuthenticated) }
    }

    fn create_space_channel(
        &self,
        _req: CreateSpaceChannelRequest,
    ) -> impl Future<Output = Result<String, BackendError>> + Send {
        async { Err(BackendError::NotAuthenticated) }
    }

    fn add_space_child(
        &self,
        _space_id: &str,
        _child_room_id: &str,
        _suggested: bool,
    ) -> impl Future<Output = Result<(), BackendError>> + Send {
        async { Err(BackendError::NotAuthenticated) }
    }

    fn remove_space_child(
        &self,
        _space_id: &str,
        _child_room_id: &str,
    ) -> impl Future<Output = Result<(), BackendError>> + Send {
        async { Err(BackendError::NotAuthenticated) }
    }

    fn reorder_space_child(
        &self,
        _space_id: &str,
        _child_room_id: &str,
        _new_index: usize,
    ) -> impl Future<Output = Result<(), BackendError>> + Send {
        async { Err(BackendError::NotAuthenticated) }
    }

    fn set_space_child_suggested(
        &self,
        _space_id: &str,
        _child_room_id: &str,
        _suggested: bool,
    ) -> impl Future<Output = Result<(), BackendError>> + Send {
        async { Err(BackendError::NotAuthenticated) }
    }

    fn create_room(
        &self,
        req: CreateRoomRequest,
    ) -> impl Future<Output = Result<String, BackendError>> + Send;

    fn join_room(
        &self,
        room_id_or_alias: &str,
    ) -> impl Future<Output = Result<String, BackendError>> + Send;

    fn join_space_room(
        &self,
        room_id: &str,
        via: &[String],
    ) -> impl Future<Output = Result<String, BackendError>> + Send;

    fn knock_room(
        &self,
        _room_id_or_alias: &str,
        _via: &[String],
        _reason: Option<String>,
    ) -> impl Future<Output = Result<String, BackendError>> + Send {
        async { Err(BackendError::NotAuthenticated) }
    }

    fn leave_room(&self, room_id: &str) -> impl Future<Output = Result<(), BackendError>> + Send;

    fn search_users(
        &self,
        query: &str,
        limit: u32,
    ) -> impl Future<Output = Result<Vec<UserSearchResult>, BackendError>> + Send;

    fn start_direct_message(
        &self,
        user_id: &str,
    ) -> impl Future<Output = Result<String, BackendError>> + Send;

    fn accept_invite(
        &self,
        room_id: &str,
    ) -> impl Future<Output = Result<String, BackendError>> + Send;

    fn decline_invite(
        &self,
        room_id: &str,
    ) -> impl Future<Output = Result<(), BackendError>> + Send;

    fn fetch_room_members(
        &self,
        room_id: &str,
    ) -> impl Future<Output = Result<RoomMembersSnapshot, BackendError>> + Send;

    fn refresh_dm_peer_status(&self, _room_id: &str) -> impl Future<Output = ()> + Send {
        async {}
    }

    fn invite_user_to_room(
        &self,
        room_id: &str,
        user_id: &str,
    ) -> impl Future<Output = Result<(), BackendError>> + Send;

    fn invite_user_to_space(
        &self,
        space_id: &str,
        user_id: &str,
        child_room_ids: &[String],
    ) -> impl Future<Output = Result<SpaceCascadeReport, BackendError>> + Send {
        let space_id_owned = space_id.to_owned();
        let user_id_owned = user_id.to_owned();
        let children = child_room_ids.to_vec();
        async move {
            self.invite_user_to_room(&space_id_owned, &user_id_owned)
                .await?;
            let mut succeeded_rooms = Vec::new();
            let mut failed_rooms = Vec::new();
            for child_id in children {
                match self.invite_user_to_room(&child_id, &user_id_owned).await {
                    Ok(()) => succeeded_rooms.push(child_id),
                    Err(err) => failed_rooms.push(crate::domain::SpaceCascadeFailure {
                        room_id: child_id.clone(),
                        room_name: child_id,
                        error: err.to_string(),
                    }),
                }
            }
            Ok(SpaceCascadeReport {
                scope: "invite_user_to_space".to_owned(),
                space_id: space_id_owned,
                target_user_id: user_id_owned,
                summary: format!(
                    "Invited to Space ({} child channel(s) invited, {} failed).",
                    succeeded_rooms.len(),
                    failed_rooms.len()
                ),
                succeeded_rooms,
                skipped_rooms: Vec::new(),
                failed_rooms,
            })
        }
    }

    fn kick_user(
        &self,
        room_id: &str,
        user_id: &str,
        reason: Option<String>,
    ) -> impl Future<Output = Result<(), BackendError>> + Send;

    fn ban_user(
        &self,
        room_id: &str,
        user_id: &str,
        reason: Option<String>,
    ) -> impl Future<Output = Result<(), BackendError>> + Send;

    fn unban_user(
        &self,
        _room_id: &str,
        _user_id: &str,
        _reason: Option<String>,
    ) -> impl Future<Output = Result<(), BackendError>> + Send {
        async { Err(BackendError::NotAuthenticated) }
    }

    fn set_user_power_level(
        &self,
        _room_id: &str,
        _user_id: &str,
        _power_level: i64,
        _cascade_child_room_ids: &[String],
    ) -> impl Future<Output = Result<Option<SpaceCascadeReport>, BackendError>> + Send {
        async { Err(BackendError::NotAuthenticated) }
    }

    fn update_room_power_levels_policy(
        &self,
        _room_id: &str,
        _policy: RoomPowerLevelsPolicyUpdate,
    ) -> impl Future<Output = Result<(), BackendError>> + Send {
        async { Err(BackendError::NotAuthenticated) }
    }

    fn moderate_call_power_level(
        &self,
        _room_id: &str,
        _user_id: &str,
        _action: crate::domain::CallPowerLevelModerationAction,
    ) -> impl Future<Output = Result<(), BackendError>> + Send {
        async { Err(BackendError::NotAuthenticated) }
    }

    fn disconnect_call_participant(
        &self,
        _room_id: &str,
        _user_id: &str,
        _reason: &str,
    ) -> impl Future<Output = Result<(), BackendError>> + Send {
        async { Err(BackendError::NotAuthenticated) }
    }

    fn redact_user_recent_messages(
        &self,
        room_id: &str,
        user_id: &str,
        event_ids: &[String],
        reason: Option<String>,
    ) -> impl Future<Output = Result<(BulkRedactReport, Vec<String>), BackendError>> + Send {
        let room_id_owned = room_id.to_owned();
        let user_id_owned = user_id.to_owned();
        let targets = event_ids.to_vec();
        async move {
            let attempted = targets.len();
            let mut removed_ids = Vec::with_capacity(attempted);
            let mut errors = Vec::new();
            for event_id in targets {
                match self
                    .redact_message(&room_id_owned, &event_id, reason.clone())
                    .await
                {
                    Ok(()) => removed_ids.push(event_id),
                    Err(err) => errors.push(err.to_string()),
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
        }
    }

    fn space_moderate_user(
        &self,
        space_id: &str,
        user_id: &str,
        action: SpaceModerationAction,
        reason: Option<String>,
        cascade_child_room_ids: &[String],
    ) -> impl Future<Output = Result<SpaceCascadeReport, BackendError>> + Send {
        let space_id_owned = space_id.to_owned();
        let user_id_owned = user_id.to_owned();
        let children = cascade_child_room_ids.to_vec();
        async move {
            match action {
                SpaceModerationAction::Kick => {
                    self.kick_user(&space_id_owned, &user_id_owned, reason.clone())
                        .await?;
                }
                SpaceModerationAction::Ban => {
                    self.ban_user(&space_id_owned, &user_id_owned, reason.clone())
                        .await?;
                }
                SpaceModerationAction::Unban => {
                    self.unban_user(&space_id_owned, &user_id_owned, reason.clone())
                        .await?;
                }
            }
            let mut succeeded_rooms = Vec::new();
            let mut failed_rooms = Vec::new();
            for child_id in children {
                let res = match action {
                    SpaceModerationAction::Kick => {
                        self.kick_user(&child_id, &user_id_owned, reason.clone())
                            .await
                    }
                    SpaceModerationAction::Ban => {
                        self.ban_user(&child_id, &user_id_owned, reason.clone())
                            .await
                    }
                    SpaceModerationAction::Unban => {
                        self.unban_user(&child_id, &user_id_owned, reason.clone())
                            .await
                    }
                };
                match res {
                    Ok(()) => succeeded_rooms.push(child_id),
                    Err(err) => failed_rooms.push(crate::domain::SpaceCascadeFailure {
                        room_id: child_id.clone(),
                        room_name: child_id,
                        error: err.to_string(),
                    }),
                }
            }
            Ok(SpaceCascadeReport {
                scope: "space_moderate_user".to_owned(),
                space_id: space_id_owned,
                target_user_id: user_id_owned,
                summary: format!(
                    "Applied {:?} to Space ({} child channel(s) updated, {} failed).",
                    action,
                    succeeded_rooms.len(),
                    failed_rooms.len()
                ),
                succeeded_rooms,
                skipped_rooms: Vec::new(),
                failed_rooms,
            })
        }
    }

    fn fetch_room_settings(
        &self,
        room_id: &str,
    ) -> impl Future<Output = Result<RoomSettingsSnapshot, BackendError>> + Send;

    fn update_room_profile(
        &self,
        room_id: &str,
        name: String,
        topic: Option<String>,
    ) -> impl Future<Output = Result<(), BackendError>> + Send;

    fn set_room_avatar(
        &self,
        room_id: &str,
        file_path: PathBuf,
    ) -> impl Future<Output = Result<(), BackendError>> + Send;

    fn update_room_avatar_bytes(
        &self,
        _room_id: &str,
        _data: Vec<u8>,
        _mime_type: String,
    ) -> impl Future<Output = Result<(), BackendError>> + Send {
        async { Err(BackendError::NotAuthenticated) }
    }

    fn update_room_join_rule(
        &self,
        room_id: &str,
        join_rule: RoomJoinRuleMode,
    ) -> impl Future<Output = Result<(), BackendError>> + Send;

    fn update_room_history_visibility(
        &self,
        _room_id: &str,
        _history_visibility: RoomHistoryVisibility,
    ) -> impl Future<Output = Result<(), BackendError>> + Send {
        async { Err(BackendError::NotAuthenticated) }
    }

    fn update_room_guest_access(
        &self,
        _room_id: &str,
        _guest_access: bool,
    ) -> impl Future<Output = Result<(), BackendError>> + Send {
        async { Err(BackendError::NotAuthenticated) }
    }

    fn update_room_server_acl(
        &self,
        _room_id: &str,
        _acl: RoomServerAcl,
    ) -> impl Future<Output = Result<(), BackendError>> + Send {
        async { Err(BackendError::NotAuthenticated) }
    }

    fn manage_room_alias(
        &self,
        room_id: &str,
        action: RoomAliasAction,
    ) -> impl Future<Output = Result<(), BackendError>> + Send;

    fn enable_room_encryption(
        &self,
        room_id: &str,
    ) -> impl Future<Output = Result<(), BackendError>> + Send;

    fn paginate_back(
        &self,
        room_id: &str,
        limit: u16,
    ) -> impl Future<Output = Result<PaginatedBatch, BackendError>> + Send;

    fn paginate_back_anchored(
        &self,
        room_id: &str,
        limit: u16,
        _anchor: crate::pagination::BackfillAnchor,
    ) -> impl Future<Output = Result<PaginatedBatch, BackendError>> + Send {
        self.paginate_back(room_id, limit)
    }

    fn send_message(
        &self,
        req: SendMessageRequest,
    ) -> impl Future<Output = Result<String, BackendError>> + Send;

    fn edit_message(
        &self,
        req: EditMessageRequest,
    ) -> impl Future<Output = Result<String, BackendError>> + Send;

    fn redact_message(
        &self,
        room_id: &str,
        target_event_id: &str,
        reason: Option<String>,
    ) -> impl Future<Output = Result<(), BackendError>> + Send;

    fn toggle_reaction(
        &self,
        room_id: &str,
        target_event_id: &str,
        key: &str,
    ) -> impl Future<Output = Result<(), BackendError>> + Send;

    fn send_attachment(
        &self,
        req: SendAttachmentRequest,
    ) -> impl Future<Output = Result<String, BackendError>> + Send;

    fn send_voice_note(
        &self,
        _req: SendVoiceNoteRequest,
    ) -> impl Future<Output = Result<String, BackendError>> + Send {
        async { Err(BackendError::NotAuthenticated) }
    }

    fn download_attachment(
        &self,
        room_id: &str,
        event_id: &str,
    ) -> impl Future<Output = Result<DownloadedAttachment, BackendError>> + Send;

    fn recover_encryption(
        &self,
        recovery_key: SecretString,
        fix_backup: bool,
    ) -> impl Future<Output = Result<(), BackendError>> + Send;

    fn enable_recovery(
        &self,
        passphrase: Option<SecretString>,
    ) -> impl Future<Output = Result<SecretString, BackendError>> + Send;

    fn fetch_encryption_recovery_state(
        &self,
    ) -> impl Future<Output = Result<RecoveryStatusSnapshot, BackendError>> + Send {
        async { Err(BackendError::NotAuthenticated) }
    }

    fn recover_with_key(
        &self,
        _recovery_key: RedactedSecret,
    ) -> impl Future<Output = Result<RecoveryStatusSnapshot, BackendError>> + Send {
        async { Err(BackendError::NotAuthenticated) }
    }

    fn reset_recovery_key(
        &self,
    ) -> impl Future<Output = Result<RecoveryStatusSnapshot, BackendError>> + Send {
        async { Err(BackendError::NotAuthenticated) }
    }

    fn bootstrap_cross_signing(
        &self,
        password: Option<SecretString>,
    ) -> impl Future<Output = Result<(), BackendError>> + Send;

    fn request_user_verification(
        &self,
        user_id: &str,
    ) -> impl Future<Output = Result<String, BackendError>> + Send;

    fn request_device_verification(
        &self,
        user_id: &str,
        device_id: &str,
    ) -> impl Future<Output = Result<String, BackendError>> + Send;

    fn accept_verification(
        &self,
        flow_id: &str,
    ) -> impl Future<Output = Result<(), BackendError>> + Send;

    fn confirm_sas(&self, flow_id: &str) -> impl Future<Output = Result<(), BackendError>> + Send;

    fn mismatch_sas(&self, flow_id: &str) -> impl Future<Output = Result<(), BackendError>> + Send;

    fn cancel_verification(
        &self,
        flow_id: &str,
    ) -> impl Future<Output = Result<(), BackendError>> + Send;

    fn download_public_media(
        &self,
        mxc_uri: &str,
    ) -> impl Future<Output = Result<(String, Vec<u8>), BackendError>> + Send;

    /// Downloads unencrypted public media (`mxc://`) while enforcing a strict maximum byte cap
    /// (`max_bytes`) during response streaming before buffering into memory.
    fn download_public_media_capped(
        &self,
        mxc_uri: &str,
        max_bytes: usize,
    ) -> impl Future<Output = Result<(String, Vec<u8>), BackendError>> + Send {
        let uri = mxc_uri.to_owned();
        async move {
            let (mime, bytes) = self.download_public_media(&uri).await?;
            if bytes.len() > max_bytes {
                return Err(BackendError::InvalidInput(format!(
                    "public media exceeds maximum allowed size of {max_bytes} bytes"
                )));
            }
            Ok((mime, bytes))
        }
    }

    fn upload_public_media(
        &self,
        mime_type: &str,
        bytes: Vec<u8>,
    ) -> impl Future<Output = Result<String, BackendError>> + Send;

    fn put_room_image_pack(
        &self,
        target_id: &str,
        state_key: &str,
        pack: Option<ImagePack>,
    ) -> impl Future<Output = Result<(), BackendError>> + Send;

    fn send_sticker(
        &self,
        req: SendStickerRequest,
    ) -> impl Future<Output = Result<String, BackendError>> + Send;

    fn put_room_soundboard(
        &self,
        target_id: &str,
        state_key: &str,
        pack: Option<SoundboardPack>,
    ) -> impl Future<Output = Result<(), BackendError>> + Send;

    /// Releases safely reconstructible in-memory lookup caches (e.g., when closing to tray)
    /// without disturbing sync state, rooms, or E2EE keys.
    fn trim_transient_caches(&self) -> impl Future<Output = ()> + Send {
        async {}
    }

    fn set_typing(
        &self,
        _room_id: &str,
        _typing: bool,
    ) -> impl Future<Output = Result<(), BackendError>> + Send {
        async { Ok(()) }
    }

    fn mark_room_as_read(
        &self,
        _room_id: &str,
        event_id: Option<&str>,
    ) -> impl Future<Output = Result<Option<String>, BackendError>> + Send {
        let resolved = event_id.map(str::to_owned);
        async move { Ok(resolved) }
    }

    fn search_room_messages(
        &self,
        _room_id: &str,
        _query: &str,
    ) -> impl Future<Output = Result<(Vec<RoomSearchResult>, bool), BackendError>> + Send {
        async { Ok((Vec::new(), false)) }
    }

    fn fetch_pinned_messages(
        &self,
        _room_id: &str,
    ) -> impl Future<Output = Result<RoomPinnedSnapshot, BackendError>> + Send {
        async { Err(BackendError::NotAuthenticated) }
    }

    fn pin_message(
        &self,
        _room_id: &str,
        _event_id: &str,
    ) -> impl Future<Output = Result<(), BackendError>> + Send {
        async { Err(BackendError::NotAuthenticated) }
    }

    fn unpin_message(
        &self,
        _room_id: &str,
        _event_id: &str,
    ) -> impl Future<Output = Result<(), BackendError>> + Send {
        async { Err(BackendError::NotAuthenticated) }
    }

    fn fetch_room_notification_mode(
        &self,
        _room_id: &str,
    ) -> impl Future<Output = Result<RoomNotificationMode, BackendError>> + Send {
        async { Ok(RoomNotificationMode::All) }
    }

    fn set_room_notification_mode(
        &self,
        _room_id: &str,
        _mode: RoomNotificationMode,
    ) -> impl Future<Output = Result<(), BackendError>> + Send {
        async { Err(BackendError::NotAuthenticated) }
    }

    fn fetch_account_profile(
        &self,
    ) -> impl Future<Output = Result<AccountProfileSnapshot, BackendError>> + Send {
        async { Err(BackendError::NotAuthenticated) }
    }

    fn update_own_display_name(
        &self,
        _display_name: &str,
    ) -> impl Future<Output = Result<(), BackendError>> + Send {
        async { Err(BackendError::NotAuthenticated) }
    }

    fn update_own_avatar(
        &self,
        _file_path: PathBuf,
    ) -> impl Future<Output = Result<(), BackendError>> + Send {
        async { Err(BackendError::NotAuthenticated) }
    }

    fn update_own_avatar_bytes(
        &self,
        _data: Vec<u8>,
        _mime_type: String,
    ) -> impl Future<Output = Result<(), BackendError>> + Send {
        async { Err(BackendError::NotAuthenticated) }
    }

    fn fetch_account_devices(
        &self,
    ) -> impl Future<Output = Result<Vec<AccountDeviceItem>, BackendError>> + Send {
        async { Err(BackendError::NotAuthenticated) }
    }

    fn delete_account_device(
        &self,
        _device_id: &str,
        _password: Option<SecretString>,
    ) -> impl Future<Output = Result<(), BackendError>> + Send {
        async { Err(BackendError::NotAuthenticated) }
    }

    fn fetch_ignored_users(
        &self,
    ) -> impl Future<Output = Result<Vec<String>, BackendError>> + Send {
        async { Err(BackendError::NotAuthenticated) }
    }

    fn ignore_user(&self, _user_id: &str) -> impl Future<Output = Result<(), BackendError>> + Send {
        async { Err(BackendError::NotAuthenticated) }
    }

    fn unignore_user(
        &self,
        _user_id: &str,
    ) -> impl Future<Output = Result<(), BackendError>> + Send {
        async { Err(BackendError::NotAuthenticated) }
    }

    fn retry_message_decryption(
        &self,
        _room_id: &str,
        _event_id: &str,
    ) -> impl Future<Output = Result<bool, BackendError>> + Send {
        async { Ok(false) }
    }

    fn send_call_notification(
        &self,
        _room_id: &str,
        _is_ring: bool,
        _lifetime_ms: u64,
    ) -> impl Future<Output = Result<(), BackendError>> + Send {
        async { Ok(()) }
    }

    fn send_call_decline(
        &self,
        _room_id: &str,
        _notification_event_id: &str,
    ) -> impl Future<Output = Result<(), BackendError>> + Send {
        async { Ok(()) }
    }

    fn send_call_summary(
        &self,
        _room_id: &str,
        _duration_secs: u64,
        _caller_mxid: &str,
    ) -> impl Future<Output = Result<(), BackendError>> + Send {
        async { Ok(()) }
    }

    /// Persists `dev.ratrix.presence` in Matrix global account data and applies best-effort
    /// Matrix presence + sync default presence.
    fn set_user_status(
        &self,
        _status: SelectableUserStatus,
    ) -> impl Future<Output = Result<(), BackendError>> + Send {
        async { Ok(()) }
    }

    /// Applies best-effort Matrix presence + sync default presence without rewriting
    /// `dev.ratrix.presence` global account data.
    fn apply_user_presence(
        &self,
        _status: SelectableUserStatus,
    ) -> impl Future<Output = Result<(), BackendError>> + Send {
        async { Ok(()) }
    }

    /// Publishes a bounded best-effort `PresenceState::Offline` update on clean shutdown or
    /// logout without mutating saved `dev.ratrix.presence` account data.
    fn publish_shutdown_offline(
        &self,
        _current_status: SelectableUserStatus,
    ) -> impl Future<Output = ()> + Send {
        async {}
    }

    /// Forwards an existing message (text or media) from `source_room_id` to `target_room_id`,
    /// re-encrypting or re-uploading media cleanly for the target room's encryption mode.
    fn forward_message(
        &self,
        _source_room_id: &str,
        _event_id: &str,
        _target_room_id: &str,
    ) -> impl Future<Output = Result<String, BackendError>> + Send {
        async { Err(BackendError::NotAuthenticated) }
    }

    /// Queries Matrix `/_matrix/client/v3/publicRooms` on the local or federated server.
    fn fetch_public_rooms(
        &self,
        _server: Option<String>,
        _search_term: Option<String>,
        _since: Option<String>,
    ) -> impl Future<Output = Result<PublicRoomDirectoryPage, BackendError>> + Send {
        async { Err(BackendError::NotAuthenticated) }
    }

    /// Exports E2EE room keys encrypted with `passphrase` in Matrix spec-compliant format.
    fn export_room_keys(
        &self,
        _path: PathBuf,
        _passphrase: SecretString,
    ) -> impl Future<Output = Result<(), BackendError>> + Send {
        async { Err(BackendError::NotAuthenticated) }
    }

    /// Imports E2EE room keys from a passphrase-encrypted Matrix key backup file.
    /// Returns `(imported_count, total_count)`.
    fn import_room_keys(
        &self,
        _path: PathBuf,
        _passphrase: SecretString,
    ) -> impl Future<Output = Result<(u64, u64), BackendError>> + Send {
        async { Err(BackendError::NotAuthenticated) }
    }

    /// Notifies the backend of the currently focused room so automatic UTD key-backup fetches
    /// prioritize the active room instead of firing a startup burst across background rooms.
    fn set_active_room(&self, _room_id: Option<&str>) {}
}

/// Zero-network backend implementation used for offline UI tests or `--no-default-features` builds.
#[derive(Debug, Default, Clone, Copy)]
pub struct NoopMatrixBackend;

impl MatrixBackend for NoopMatrixBackend {
    async fn discover_homeserver_auth(
        &self,
        _input: &str,
    ) -> Result<HomeserverAuthDiscovery, BackendError> {
        Err(BackendError::NotAuthenticated)
    }

    async fn start_oauth_login(
        &self,
        _cfg: OAuthLoginConfig,
        _evt_tx: flume::Sender<BackendEvent>,
    ) -> Result<SessionMeta, BackendError> {
        Err(BackendError::NotAuthenticated)
    }

    async fn cancel_oauth_login(&self) -> Result<(), BackendError> {
        Ok(())
    }

    async fn login(
        &self,
        _cfg: LoginConfig,
        _evt_tx: flume::Sender<BackendEvent>,
    ) -> Result<SessionMeta, BackendError> {
        Err(BackendError::NotAuthenticated)
    }

    async fn restore_session(
        &self,
        _cfg: RestoreConfig,
        _evt_tx: flume::Sender<BackendEvent>,
    ) -> Result<SessionMeta, BackendError> {
        Err(BackendError::NotAuthenticated)
    }

    async fn logout(&self) -> Result<(), BackendError> {
        Ok(())
    }

    async fn create_space(
        &self,
        _name: String,
        _topic: Option<String>,
        _invite_user_ids: Vec<String>,
    ) -> Result<String, BackendError> {
        Err(BackendError::NotAuthenticated)
    }

    async fn update_space_profile(
        &self,
        _space_id: &str,
        _name: Option<String>,
        _topic: Option<String>,
    ) -> Result<(), BackendError> {
        Err(BackendError::NotAuthenticated)
    }

    async fn set_space_avatar(&self, _space_id: &str, _path: PathBuf) -> Result<(), BackendError> {
        Err(BackendError::NotAuthenticated)
    }

    async fn add_room_to_space(&self, _space_id: &str, _room_id: &str) -> Result<(), BackendError> {
        Err(BackendError::NotAuthenticated)
    }

    async fn remove_room_from_space(
        &self,
        _space_id: &str,
        _room_id: &str,
    ) -> Result<(), BackendError> {
        Err(BackendError::NotAuthenticated)
    }

    async fn leave_space(&self, _space_id: &str) -> Result<(), BackendError> {
        Err(BackendError::NotAuthenticated)
    }

    async fn fetch_space_hierarchy(
        &self,
        _space_id: &str,
    ) -> Result<Vec<SpaceChildPreview>, BackendError> {
        Err(BackendError::NotAuthenticated)
    }

    async fn fetch_space_settings(
        &self,
        _space_id: &str,
    ) -> Result<SpaceSettingsSnapshot, BackendError> {
        Err(BackendError::NotAuthenticated)
    }

    async fn update_space_avatar(
        &self,
        _space_id: &str,
        _data: Vec<u8>,
        _mime_type: String,
    ) -> Result<(), BackendError> {
        Err(BackendError::NotAuthenticated)
    }

    async fn create_space_channel(
        &self,
        _req: CreateSpaceChannelRequest,
    ) -> Result<String, BackendError> {
        Err(BackendError::NotAuthenticated)
    }

    async fn add_space_child(
        &self,
        _space_id: &str,
        _child_room_id: &str,
        _suggested: bool,
    ) -> Result<(), BackendError> {
        Err(BackendError::NotAuthenticated)
    }

    async fn remove_space_child(
        &self,
        _space_id: &str,
        _child_room_id: &str,
    ) -> Result<(), BackendError> {
        Err(BackendError::NotAuthenticated)
    }

    async fn reorder_space_child(
        &self,
        _space_id: &str,
        _child_room_id: &str,
        _new_index: usize,
    ) -> Result<(), BackendError> {
        Err(BackendError::NotAuthenticated)
    }

    async fn set_space_child_suggested(
        &self,
        _space_id: &str,
        _child_room_id: &str,
        _suggested: bool,
    ) -> Result<(), BackendError> {
        Err(BackendError::NotAuthenticated)
    }

    async fn create_room(&self, _req: CreateRoomRequest) -> Result<String, BackendError> {
        Err(BackendError::NotAuthenticated)
    }

    async fn join_room(&self, _room_id_or_alias: &str) -> Result<String, BackendError> {
        Err(BackendError::NotAuthenticated)
    }

    async fn join_space_room(
        &self,
        _room_id: &str,
        _via: &[String],
    ) -> Result<String, BackendError> {
        Err(BackendError::NotAuthenticated)
    }

    async fn leave_room(&self, _room_id: &str) -> Result<(), BackendError> {
        Err(BackendError::NotAuthenticated)
    }

    async fn search_users(
        &self,
        _query: &str,
        _limit: u32,
    ) -> Result<Vec<UserSearchResult>, BackendError> {
        Err(BackendError::NotAuthenticated)
    }

    async fn start_direct_message(&self, _user_id: &str) -> Result<String, BackendError> {
        Err(BackendError::NotAuthenticated)
    }

    async fn accept_invite(&self, _room_id: &str) -> Result<String, BackendError> {
        Err(BackendError::NotAuthenticated)
    }

    async fn decline_invite(&self, _room_id: &str) -> Result<(), BackendError> {
        Err(BackendError::NotAuthenticated)
    }

    async fn fetch_room_members(
        &self,
        _room_id: &str,
    ) -> Result<RoomMembersSnapshot, BackendError> {
        Err(BackendError::NotAuthenticated)
    }

    async fn invite_user_to_room(
        &self,
        _room_id: &str,
        _user_id: &str,
    ) -> Result<(), BackendError> {
        Err(BackendError::NotAuthenticated)
    }

    async fn kick_user(
        &self,
        _room_id: &str,
        _user_id: &str,
        _reason: Option<String>,
    ) -> Result<(), BackendError> {
        Err(BackendError::NotAuthenticated)
    }

    async fn ban_user(
        &self,
        _room_id: &str,
        _user_id: &str,
        _reason: Option<String>,
    ) -> Result<(), BackendError> {
        Err(BackendError::NotAuthenticated)
    }

    async fn fetch_room_settings(
        &self,
        _room_id: &str,
    ) -> Result<RoomSettingsSnapshot, BackendError> {
        Err(BackendError::NotAuthenticated)
    }

    async fn update_room_profile(
        &self,
        _room_id: &str,
        _name: String,
        _topic: Option<String>,
    ) -> Result<(), BackendError> {
        Err(BackendError::NotAuthenticated)
    }

    async fn set_room_avatar(
        &self,
        _room_id: &str,
        _file_path: PathBuf,
    ) -> Result<(), BackendError> {
        Err(BackendError::NotAuthenticated)
    }

    async fn update_room_join_rule(
        &self,
        _room_id: &str,
        _join_rule: RoomJoinRuleMode,
    ) -> Result<(), BackendError> {
        Err(BackendError::NotAuthenticated)
    }

    async fn manage_room_alias(
        &self,
        _room_id: &str,
        _action: RoomAliasAction,
    ) -> Result<(), BackendError> {
        Err(BackendError::NotAuthenticated)
    }

    async fn enable_room_encryption(&self, _room_id: &str) -> Result<(), BackendError> {
        Err(BackendError::NotAuthenticated)
    }

    async fn paginate_back(
        &self,
        _room_id: &str,
        _limit: u16,
    ) -> Result<PaginatedBatch, BackendError> {
        Err(BackendError::NotAuthenticated)
    }

    async fn send_message(&self, _req: SendMessageRequest) -> Result<String, BackendError> {
        Err(BackendError::NotAuthenticated)
    }

    async fn edit_message(&self, _req: EditMessageRequest) -> Result<String, BackendError> {
        Err(BackendError::NotAuthenticated)
    }

    async fn redact_message(
        &self,
        _room_id: &str,
        _target_event_id: &str,
        _reason: Option<String>,
    ) -> Result<(), BackendError> {
        Err(BackendError::NotAuthenticated)
    }

    async fn toggle_reaction(
        &self,
        _room_id: &str,
        _target_event_id: &str,
        _key: &str,
    ) -> Result<(), BackendError> {
        Err(BackendError::NotAuthenticated)
    }

    async fn send_attachment(&self, _req: SendAttachmentRequest) -> Result<String, BackendError> {
        Err(BackendError::NotAuthenticated)
    }

    async fn send_voice_note(&self, _req: SendVoiceNoteRequest) -> Result<String, BackendError> {
        Err(BackendError::NotAuthenticated)
    }

    async fn download_attachment(
        &self,
        _room_id: &str,
        _event_id: &str,
    ) -> Result<DownloadedAttachment, BackendError> {
        Err(BackendError::NotAuthenticated)
    }

    async fn recover_encryption(
        &self,
        _recovery_key: SecretString,
        _fix_backup: bool,
    ) -> Result<(), BackendError> {
        Err(BackendError::NotAuthenticated)
    }

    async fn enable_recovery(
        &self,
        _passphrase: Option<SecretString>,
    ) -> Result<SecretString, BackendError> {
        Err(BackendError::NotAuthenticated)
    }

    async fn fetch_encryption_recovery_state(
        &self,
    ) -> Result<RecoveryStatusSnapshot, BackendError> {
        Err(BackendError::NotAuthenticated)
    }

    async fn recover_with_key(
        &self,
        _recovery_key: RedactedSecret,
    ) -> Result<RecoveryStatusSnapshot, BackendError> {
        Err(BackendError::NotAuthenticated)
    }

    async fn reset_recovery_key(&self) -> Result<RecoveryStatusSnapshot, BackendError> {
        Err(BackendError::NotAuthenticated)
    }

    async fn bootstrap_cross_signing(
        &self,
        _password: Option<SecretString>,
    ) -> Result<(), BackendError> {
        Err(BackendError::NotAuthenticated)
    }

    async fn request_user_verification(&self, _user_id: &str) -> Result<String, BackendError> {
        Err(BackendError::NotAuthenticated)
    }

    async fn request_device_verification(
        &self,
        _user_id: &str,
        _device_id: &str,
    ) -> Result<String, BackendError> {
        Err(BackendError::NotAuthenticated)
    }

    async fn accept_verification(&self, _flow_id: &str) -> Result<(), BackendError> {
        Err(BackendError::NotAuthenticated)
    }

    async fn confirm_sas(&self, _flow_id: &str) -> Result<(), BackendError> {
        Err(BackendError::NotAuthenticated)
    }

    async fn mismatch_sas(&self, _flow_id: &str) -> Result<(), BackendError> {
        Err(BackendError::NotAuthenticated)
    }

    async fn cancel_verification(&self, _flow_id: &str) -> Result<(), BackendError> {
        Err(BackendError::NotAuthenticated)
    }

    async fn download_public_media(
        &self,
        _mxc_uri: &str,
    ) -> Result<(String, Vec<u8>), BackendError> {
        Err(BackendError::NotAuthenticated)
    }

    async fn upload_public_media(
        &self,
        _mime_type: &str,
        _bytes: Vec<u8>,
    ) -> Result<String, BackendError> {
        Err(BackendError::NotAuthenticated)
    }

    async fn put_room_image_pack(
        &self,
        _target_id: &str,
        _state_key: &str,
        _pack: Option<ImagePack>,
    ) -> Result<(), BackendError> {
        Err(BackendError::NotAuthenticated)
    }

    async fn send_sticker(&self, _req: SendStickerRequest) -> Result<String, BackendError> {
        Err(BackendError::NotAuthenticated)
    }

    async fn put_room_soundboard(
        &self,
        _target_id: &str,
        _state_key: &str,
        _pack: Option<SoundboardPack>,
    ) -> Result<(), BackendError> {
        Err(BackendError::NotAuthenticated)
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::{
        compute_account_device_verified, compute_own_device_verified, LoginConfig, RestoreConfig,
    };
    use crate::domain::SecretString;

    #[test]
    fn own_device_verified_requires_cross_signing_and_rejects_local_only_trust() {
        // Local-only trust (device.is_verified() == true) without cross-signing must be false.
        assert!(!compute_own_device_verified(false, false));
        assert!(!compute_own_device_verified(false, true));
        assert!(!compute_own_device_verified(true, false));
        assert!(compute_own_device_verified(true, true));

        // Account device list: current device ignores local-only trust (`is_verified = true`).
        assert!(!compute_account_device_verified(true, false, false, true));
        assert!(!compute_account_device_verified(true, false, true, true));
        assert!(!compute_account_device_verified(true, true, false, true));
        assert!(compute_account_device_verified(true, true, true, true));

        // Remote devices trust `is_verified` (e.g. false before cross-signing, true once trusted).
        assert!(!compute_account_device_verified(false, false, false, false));
        assert!(compute_account_device_verified(false, false, false, true));
        assert!(compute_account_device_verified(false, true, true, true));
    }

    #[test]
    fn login_and_restore_configs_redact_debug_output() {
        let login = LoginConfig {
            homeserver_url: "https://matrix.org".to_owned(),
            username: "alice".to_owned(),
            password: SecretString::new("login-pw-secret"),
            store_dir: PathBuf::from("/tmp/store"),
            store_passphrase: SecretString::new("login-store-secret"),
        };
        let dbg_login = format!("{login:?}");
        assert!(!dbg_login.contains("login-pw-secret"));
        assert!(!dbg_login.contains("login-store-secret"));
        assert!(dbg_login.contains("[REDACTED]"));

        let restore = RestoreConfig {
            store_dir: PathBuf::from("/tmp/store"),
            store_passphrase: SecretString::new("restore-store-secret"),
        };
        let dbg_restore = format!("{restore:?}");
        assert!(!dbg_restore.contains("restore-store-secret"));
        assert!(dbg_restore.contains("[REDACTED]"));
    }
}
