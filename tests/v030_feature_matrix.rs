//! Deterministic end-to-end verification matrix for all Ratrix v0.3.0 slices and regressions.
//!
//! Covers:
//! - Slice 1: E2EE SAS verification, 4S recovery, and `7B-fix` own-device cross-signing truth.
//! - Slice 2: Space management, MSC1772 ordering, and `7D-fix` Space retention + unified sidebar.
//! - Slice 3: Screenshare system audio pipeline, live mid-share toggle, and independent teardown.
//! - Slice 4: Per-user & per-stream volume mixer + persisted prefs sanitization/pruning.
//! - Slice 5: Composer power features (drafts, attachment staging, MSC3245 voice notes, Escape priority).
//! - Slice 6: Global Quick Switcher (`Ctrl+K`) indexing, prefix filters, ranking, and activation.

use std::{
    collections::BTreeMap,
    future::Future,
    path::PathBuf,
    pin::Pin,
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc, Mutex,
    },
    time::Duration,
};

use ratrix::prefs::{PersistedParticipantVolume, PersistedRtcPrefs};
use ratrix_core::{
    compute_reorder_updates, create_bridge, next_append_order_key, order_key_between,
    run_core_actor, AccountDeviceItem, AccountProfileSnapshot, ActiveVerificationState, AppState,
    AuthState, BackendError, BackendEvent, CoreCommand, CoreEvent, CreateRoomRequest,
    CreateSpaceChannelRequest, DownloadedAttachment, EditMessageRequest, HomeserverAuthDiscovery,
    ImagePack, LoginConfig, MatrixBackend, OAuthLoginConfig, PaginatedBatch, RecoveryState,
    RecoveryStateKind, RecoveryStatusSnapshot, RedactedSecret, RestoreConfig, RoomAliasAction,
    RoomDraft, RoomItem, RoomJoinRuleMode, RoomKind, RoomMembersSnapshot, RoomNotificationMode,
    RoomPinnedSnapshot, RoomSearchResult, RoomSettingsSnapshot, SasEmoji, SecretString,
    SendAttachmentRequest, SendMessageRequest, SendStickerRequest, SendVoiceNoteRequest,
    SessionMeta, SoundboardPack, SpaceChannelKind, SpaceChildPreview, SpaceItem, SpaceOrderEntry,
    SpaceSettingsSnapshot, SyncLifecycle, UserSearchResult, VerificationPhase, MAX_ROOM_DRAFTS,
    MAX_ROOM_DRAFT_BODY_BYTES, SYNTHETIC_DM_SPACE_ID,
};
use ratrix_media::{
    decode_chat_audio_attachment, frame_channel, software_fallback_encoder,
    voice_note::{
        compute_msc3245_waveform, encode_voice_note_wav, finalize_voice_note_samples,
        VOICE_NOTE_WAVEFORM_SAMPLES,
    },
    BoundedPcmRingBuffer, FrameSender, HardwareCapabilities, HardwareProbe, RawAudioFrame,
    RawVideoFrame, ScreenshareAudioNormalizer,
};
use ratrix_rtc::{
    build_screenshare_audio_publish_options, build_screenshare_audio_source_options,
    canonical_participant_volume_key, create_rtc_bridge, run_rtc_actor, scale_pcm_i16_saturating,
    AudioTrackRole, CallConnectionState, CallMemberRecord, CapturedScreenshareAudio,
    CapturedScreenshareStreams, ConnectRequest, EncryptionKeysPayload, LivekitFocusSpec,
    NoopPttBackend, NullAudioDevice, OpenIdTokenPayload, ParticipantVolumeOverride,
    ResolvedScreensharePlan, RtcActorOptions, RtcCommand, RtcError, RtcEvent, RtcTransport,
    RtcTransportSession, ScreenshareAudioPublishSpec, ScreenshareCaptureProvider,
    ScreenshareCaptureStopper, ScreenshareConfig, ScreenshareVideoPublishSpec, SfuJwtExchanger,
    SfuTokenRequest, SfuTokenResponse, SignallingSubscription, TransportEvent,
    DEFAULT_PARTICIPANT_VOLUME, MAX_PARTICIPANT_VOLUME,
};
use ratrix_ui::{
    composer_state::{decide_draft_hydration, StagedAttachmentQueue, VoiceNoteRecorderUiState},
    layouts::layout_a::{ordered_rooms_for_space, partition_sidebar_sections_with_unjoined},
    quick_jump::{
        index_quick_switcher_targets, plan_quick_switcher_activation, quick_switcher_move_next,
        quick_switcher_move_prev, rank_quick_switcher_targets, QuickSwitcherKind, RecentNavHistory,
    },
    rtc_bridge::{
        RtcViewCommand, UiAudioStreamKind, UiCallConnectionState, UiParticipantAudio,
        UiParticipantState, UiRtcState,
    },
    shell::{resolve_escape_action, EscapeAction, EscapeContext},
    views::{
        account_settings::{device_verify_action, DeviceVerifyAction},
        participant_mixer::{
            format_remote_screenshare_audio_badge, format_remote_voice_override_badge,
            is_local_participant, visible_mixer_streams_for_participant,
        },
    },
    StagedAttachment,
};

// ---------------------------------------------------------------------------
// Mock MatrixBackend for CoreActor tests (Slices 1, 2, 5)
// ---------------------------------------------------------------------------

#[derive(Default)]
struct V030MockBackend {
    evt_tx: Mutex<Option<flume::Sender<BackendEvent>>>,
    next_seq: AtomicUsize,
    cross_signing_ready: AtomicBool,
    sent_voice_notes: Mutex<Vec<SendVoiceNoteRequest>>,
    created_space_channels: Mutex<Vec<CreateSpaceChannelRequest>>,
    tracked_rooms: Mutex<Vec<RoomItem>>,
}

impl V030MockBackend {
    async fn emit(&self, event: BackendEvent) {
        let tx = self.evt_tx.lock().expect("lock evt_tx").clone();
        if let Some(tx) = tx {
            let _ = tx.send_async(event).await;
        }
    }

    fn next_id(&self, prefix: &str) -> String {
        let n = self.next_seq.fetch_add(1, Ordering::SeqCst) + 1;
        format!("{prefix}_{n}")
    }
}

impl MatrixBackend for V030MockBackend {
    async fn discover_homeserver_auth(
        &self,
        input: &str,
    ) -> Result<HomeserverAuthDiscovery, BackendError> {
        Ok(HomeserverAuthDiscovery {
            input: input.to_owned(),
            resolved_homeserver_url: format!("https://{input}"),
            oauth_supported: false,
            oauth_issuer: None,
            oauth_create_account_supported: false,
            account_management_url: None,
            password_supported: true,
        })
    }

    async fn start_oauth_login(
        &self,
        _cfg: OAuthLoginConfig,
        _evt_tx: flume::Sender<BackendEvent>,
    ) -> Result<SessionMeta, BackendError> {
        Err(BackendError::InvalidInput("unused".to_owned()))
    }

    async fn cancel_oauth_login(&self) -> Result<(), BackendError> {
        Ok(())
    }

    async fn login(
        &self,
        cfg: LoginConfig,
        evt_tx: flume::Sender<BackendEvent>,
    ) -> Result<SessionMeta, BackendError> {
        *self.evt_tx.lock().expect("lock evt_tx") = Some(evt_tx.clone());
        let _ = evt_tx
            .send_async(BackendEvent::SyncLifecycleChanged(SyncLifecycle::Syncing))
            .await;
        Ok(SessionMeta {
            homeserver_url: cfg.homeserver_url,
            user_id: format!("@{}:hs", cfg.username),
            device_id: "DEV_CUR".to_owned(),
            cross_signing_ready: self.cross_signing_ready.load(Ordering::SeqCst),
        })
    }

    async fn restore_session(
        &self,
        _cfg: RestoreConfig,
        evt_tx: flume::Sender<BackendEvent>,
    ) -> Result<SessionMeta, BackendError> {
        *self.evt_tx.lock().expect("lock evt_tx") = Some(evt_tx);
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
        Ok(format!("!{}:hs", self.next_id("space")))
    }

    async fn update_space_profile(
        &self,
        _space_id: &str,
        _name: Option<String>,
        _topic: Option<String>,
    ) -> Result<(), BackendError> {
        Ok(())
    }

    async fn set_space_avatar(&self, _space_id: &str, _path: PathBuf) -> Result<(), BackendError> {
        Ok(())
    }

    async fn add_room_to_space(&self, _space_id: &str, _room_id: &str) -> Result<(), BackendError> {
        Ok(())
    }

    async fn remove_room_from_space(
        &self,
        _space_id: &str,
        _room_id: &str,
    ) -> Result<(), BackendError> {
        Ok(())
    }

    async fn leave_space(&self, _space_id: &str) -> Result<(), BackendError> {
        Ok(())
    }

    async fn fetch_space_hierarchy(
        &self,
        _space_id: &str,
    ) -> Result<Vec<SpaceChildPreview>, BackendError> {
        Ok(Vec::new())
    }

    async fn fetch_space_settings(
        &self,
        space_id: &str,
    ) -> Result<SpaceSettingsSnapshot, BackendError> {
        Ok(SpaceSettingsSnapshot {
            space_id: space_id.to_owned(),
            name: "Engineering".to_owned(),
            topic: String::new(),
            avatar_url: None,
            children: Vec::new(),
            can_edit_profile: true,
            can_manage_children: true,
            can_edit_power_levels: true,
            local_power_level: 100,
            power_levels: ratrix_core::RoomPowerLevelsPolicy::default(),
            join_rule: ratrix_core::RoomJoinRuleMode::Invite,
            can_edit_join_rules: true,
            history_visibility: ratrix_core::RoomHistoryVisibility::Shared,
            can_edit_history_visibility: true,
            guest_access: false,
            can_edit_guest_access: true,
            server_acl: None,
            can_edit_server_acl: true,
            room_version: Some("11".to_owned()),
            supports_knock: true,
            supports_knock_restricted: true,
            busy: false,
            last_error: None,
        })
    }

    async fn create_space_channel(
        &self,
        req: CreateSpaceChannelRequest,
    ) -> Result<String, BackendError> {
        let space_id = req.space_id.clone();
        let name = req.name.clone();
        let kind = match req.kind {
            SpaceChannelKind::Text => RoomKind::Text,
            SpaceChannelKind::Voice => RoomKind::Voice,
        };
        self.created_space_channels
            .lock()
            .expect("lock channels")
            .push(req);
        let room_id = format!("!{}:hs", self.next_id("chan"));
        let rooms = {
            let mut guard = self.tracked_rooms.lock().expect("lock tracked_rooms");
            guard.push(RoomItem {
                id: room_id.clone(),
                space_id: space_id.clone(),
                name,
                topic: String::new(),
                kind,
                is_direct: false,
                dm_peer_mxid: None,
                is_encrypted: true,
                is_invited: false,
                unread_count: 0,
                active_participants: 0,
                last_activity_ts: None,
            });
            guard.clone()
        };
        let child_ids: Vec<String> = rooms.iter().map(|r| r.id.clone()).collect();
        self.emit(BackendEvent::TopologyUpdated {
            spaces: vec![
                SpaceItem::synthetic_dm_bucket(vec![]),
                SpaceItem {
                    id: space_id,
                    code: "EN".to_owned(),
                    name: "Engineering".to_owned(),
                    child_room_ids: child_ids,
                    is_synthetic_dm_bucket: false,
                },
            ],
            space_topics: BTreeMap::new(),
            space_unjoined_rooms: BTreeMap::new(),
            rooms,
            dm_peer_statuses: BTreeMap::new(),
        })
        .await;
        Ok(room_id)
    }

    async fn create_room(&self, _req: CreateRoomRequest) -> Result<String, BackendError> {
        Ok("!room:hs".to_owned())
    }

    async fn join_room(&self, room_id_or_alias: &str) -> Result<String, BackendError> {
        Ok(room_id_or_alias.to_owned())
    }

    async fn join_space_room(
        &self,
        room_id: &str,
        _via: &[String],
    ) -> Result<String, BackendError> {
        Ok(room_id.to_owned())
    }

    async fn leave_room(&self, _room_id: &str) -> Result<(), BackendError> {
        Ok(())
    }

    async fn search_users(
        &self,
        _query: &str,
        _limit: u32,
    ) -> Result<Vec<UserSearchResult>, BackendError> {
        Ok(Vec::new())
    }

    async fn start_direct_message(&self, _user_id: &str) -> Result<String, BackendError> {
        Ok("!dm:hs".to_owned())
    }

    async fn accept_invite(&self, room_id: &str) -> Result<String, BackendError> {
        Ok(room_id.to_owned())
    }

    async fn decline_invite(&self, _room_id: &str) -> Result<(), BackendError> {
        Ok(())
    }

    async fn fetch_room_members(
        &self,
        _room_id: &str,
    ) -> Result<RoomMembersSnapshot, BackendError> {
        Ok(RoomMembersSnapshot {
            members: Vec::new(),
            local_power_level: 0,
            invite_level: 50,
            kick_level: 50,
            ban_level: 50,
            ..Default::default()
        })
    }

    async fn invite_user_to_room(
        &self,
        _room_id: &str,
        _user_id: &str,
    ) -> Result<(), BackendError> {
        Ok(())
    }

    async fn kick_user(
        &self,
        _room_id: &str,
        _user_id: &str,
        _reason: Option<String>,
    ) -> Result<(), BackendError> {
        Ok(())
    }

    async fn ban_user(
        &self,
        _room_id: &str,
        _user_id: &str,
        _reason: Option<String>,
    ) -> Result<(), BackendError> {
        Ok(())
    }

    async fn set_room_avatar(&self, _room_id: &str, _path: PathBuf) -> Result<(), BackendError> {
        Ok(())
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
        Ok(())
    }

    async fn update_room_join_rule(
        &self,
        _room_id: &str,
        _rule: RoomJoinRuleMode,
    ) -> Result<(), BackendError> {
        Ok(())
    }

    async fn manage_room_alias(
        &self,
        _room_id: &str,
        _action: RoomAliasAction,
    ) -> Result<(), BackendError> {
        Ok(())
    }

    async fn enable_room_encryption(&self, _room_id: &str) -> Result<(), BackendError> {
        Ok(())
    }

    async fn paginate_back(
        &self,
        _room_id: &str,
        _limit: u16,
    ) -> Result<PaginatedBatch, BackendError> {
        Ok(PaginatedBatch {
            items: Vec::new(),
            has_more_back: false,
        })
    }

    async fn send_message(&self, _req: SendMessageRequest) -> Result<String, BackendError> {
        Ok(format!("${}:hs", self.next_id("msg")))
    }

    async fn edit_message(&self, _req: EditMessageRequest) -> Result<String, BackendError> {
        Ok(format!("${}:hs", self.next_id("edit")))
    }

    async fn redact_message(
        &self,
        _room_id: &str,
        _target_event_id: &str,
        _reason: Option<String>,
    ) -> Result<(), BackendError> {
        Ok(())
    }

    async fn toggle_reaction(
        &self,
        _room_id: &str,
        _target_event_id: &str,
        _key: &str,
    ) -> Result<(), BackendError> {
        Ok(())
    }

    async fn send_attachment(&self, _req: SendAttachmentRequest) -> Result<String, BackendError> {
        Ok(format!("${}:hs", self.next_id("att")))
    }

    async fn send_voice_note(&self, req: SendVoiceNoteRequest) -> Result<String, BackendError> {
        self.sent_voice_notes
            .lock()
            .expect("lock voice_notes")
            .push(req);
        Ok(format!("${}:hs", self.next_id("vn")))
    }

    async fn download_attachment(
        &self,
        _room_id: &str,
        _event_id: &str,
    ) -> Result<DownloadedAttachment, BackendError> {
        Err(BackendError::AttachmentNotFound("unused".to_owned()))
    }

    async fn recover_encryption(
        &self,
        _recovery_key: SecretString,
        _fix_backup: bool,
    ) -> Result<(), BackendError> {
        Ok(())
    }

    async fn enable_recovery(
        &self,
        _passphrase: Option<SecretString>,
    ) -> Result<SecretString, BackendError> {
        Ok(SecretString::new("RECKEY"))
    }

    async fn fetch_encryption_recovery_state(
        &self,
    ) -> Result<RecoveryStatusSnapshot, BackendError> {
        Ok(RecoveryStatusSnapshot {
            state: RecoveryStateKind::Incomplete,
            is_cross_signing_ready: false,
            is_backup_enabled: false,
            is_current_device_verified: false,
            busy: false,
            last_error: None,
            generated_recovery_key: None,
        })
    }

    async fn recover_with_key(
        &self,
        _recovery_key: RedactedSecret,
    ) -> Result<RecoveryStatusSnapshot, BackendError> {
        Ok(RecoveryStatusSnapshot {
            state: RecoveryStateKind::Enabled,
            is_cross_signing_ready: true,
            is_backup_enabled: true,
            is_current_device_verified: true,
            busy: false,
            last_error: None,
            generated_recovery_key: None,
        })
    }

    async fn reset_recovery_key(&self) -> Result<RecoveryStatusSnapshot, BackendError> {
        Ok(RecoveryStatusSnapshot {
            state: RecoveryStateKind::Enabled,
            is_cross_signing_ready: true,
            is_backup_enabled: true,
            is_current_device_verified: true,
            busy: false,
            last_error: None,
            generated_recovery_key: Some(RedactedSecret::new("EsTc-NEW-4S-KEY".to_owned())),
        })
    }

    async fn bootstrap_cross_signing(
        &self,
        _password: Option<SecretString>,
    ) -> Result<(), BackendError> {
        Ok(())
    }

    async fn request_user_verification(&self, _user_id: &str) -> Result<String, BackendError> {
        Ok("flow_1".to_owned())
    }

    async fn request_device_verification(
        &self,
        _user_id: &str,
        _device_id: &str,
    ) -> Result<String, BackendError> {
        Ok("flow_dev_1".to_owned())
    }

    async fn accept_verification(&self, _flow_id: &str) -> Result<(), BackendError> {
        Ok(())
    }

    async fn confirm_sas(&self, _flow_id: &str) -> Result<(), BackendError> {
        Ok(())
    }

    async fn mismatch_sas(&self, _flow_id: &str) -> Result<(), BackendError> {
        Ok(())
    }

    async fn cancel_verification(&self, _flow_id: &str) -> Result<(), BackendError> {
        Ok(())
    }

    async fn download_public_media(
        &self,
        _mxc_uri: &str,
    ) -> Result<(String, Vec<u8>), BackendError> {
        Err(BackendError::InvalidInput("unused".to_owned()))
    }

    async fn upload_public_media(
        &self,
        _mime_type: &str,
        _bytes: Vec<u8>,
    ) -> Result<String, BackendError> {
        Ok("mxc://hs/media".to_owned())
    }

    async fn put_room_image_pack(
        &self,
        _target_id: &str,
        _state_key: &str,
        _pack: Option<ImagePack>,
    ) -> Result<(), BackendError> {
        Ok(())
    }

    async fn send_sticker(&self, _req: SendStickerRequest) -> Result<String, BackendError> {
        Ok("$stk:hs".to_owned())
    }

    async fn put_room_soundboard(
        &self,
        _target_id: &str,
        _state_key: &str,
        _pack: Option<SoundboardPack>,
    ) -> Result<(), BackendError> {
        Ok(())
    }

    async fn set_typing(&self, _room_id: &str, _typing: bool) -> Result<(), BackendError> {
        Ok(())
    }

    async fn mark_room_as_read(
        &self,
        _room_id: &str,
        event_id: Option<&str>,
    ) -> Result<Option<String>, BackendError> {
        Ok(event_id.map(str::to_owned))
    }

    async fn search_room_messages(
        &self,
        _room_id: &str,
        _query: &str,
    ) -> Result<(Vec<RoomSearchResult>, bool), BackendError> {
        Ok((Vec::new(), false))
    }

    async fn fetch_pinned_messages(
        &self,
        _room_id: &str,
    ) -> Result<RoomPinnedSnapshot, BackendError> {
        Ok(RoomPinnedSnapshot {
            pinned_event_ids: Vec::new(),
            items: Vec::new(),
            can_pin: false,
        })
    }

    async fn pin_message(&self, _room_id: &str, _event_id: &str) -> Result<(), BackendError> {
        Ok(())
    }

    async fn unpin_message(&self, _room_id: &str, _event_id: &str) -> Result<(), BackendError> {
        Ok(())
    }

    async fn fetch_room_notification_mode(
        &self,
        _room_id: &str,
    ) -> Result<RoomNotificationMode, BackendError> {
        Ok(RoomNotificationMode::All)
    }

    async fn set_room_notification_mode(
        &self,
        _room_id: &str,
        _mode: RoomNotificationMode,
    ) -> Result<(), BackendError> {
        Ok(())
    }

    async fn fetch_account_profile(&self) -> Result<AccountProfileSnapshot, BackendError> {
        Ok(AccountProfileSnapshot {
            user_id: "@alice:hs".to_owned(),
            display_name: "Alice".to_owned(),
            avatar_url: None,
        })
    }

    async fn update_own_display_name(&self, _display_name: &str) -> Result<(), BackendError> {
        Ok(())
    }

    async fn update_own_avatar(&self, _file_path: PathBuf) -> Result<(), BackendError> {
        Ok(())
    }

    async fn fetch_account_devices(&self) -> Result<Vec<AccountDeviceItem>, BackendError> {
        Ok(vec![AccountDeviceItem {
            device_id: "DEV_CUR".to_owned(),
            display_name: Some("Ratrix Linux".to_owned()),
            last_seen_ip: None,
            last_seen_ts_ms: None,
            is_current: true,
            is_verified: false,
        }])
    }

    async fn delete_account_device(
        &self,
        _device_id: &str,
        _password: Option<SecretString>,
    ) -> Result<(), BackendError> {
        Ok(())
    }

    async fn fetch_ignored_users(&self) -> Result<Vec<String>, BackendError> {
        Ok(Vec::new())
    }

    async fn ignore_user(&self, _user_id: &str) -> Result<(), BackendError> {
        Ok(())
    }

    async fn unignore_user(&self, _user_id: &str) -> Result<(), BackendError> {
        Ok(())
    }
}

async fn recv_matching_core_state<F>(
    rx: &flume::Receiver<CoreEvent>,
    mut predicate: F,
) -> Arc<AppState>
where
    F: FnMut(&AppState) -> bool,
{
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        assert!(
            !remaining.is_zero(),
            "timed out waiting for CoreEvent state"
        );
        let evt = tokio::time::timeout(remaining, rx.recv_async())
            .await
            .expect("CoreEvent timeout")
            .expect("CoreEvent channel closed");
        if let CoreEvent::StateChanged(state) = evt {
            if predicate(&state) {
                return state;
            }
        }
    }
}

async fn login_mock_core(
    backend: &Arc<V030MockBackend>,
) -> (
    ratrix_core::UiBridge,
    flume::Receiver<CoreEvent>,
    tokio::task::JoinHandle<()>,
) {
    let (bridge, endpoints) = create_bridge();
    let evt_rx = bridge.evt_rx.clone();
    let handle = tokio::spawn(run_core_actor(
        AppState::empty_logged_out(),
        Arc::clone(backend),
        endpoints,
    ));

    bridge
        .cmd_tx
        .send_async(CoreCommand::Login {
            homeserver_url: "https://hs".to_owned(),
            username: "alice".to_owned(),
            password: SecretString::new("pw"),
            store_dir: PathBuf::from("/tmp/ratrix-v030-test"),
            store_passphrase: SecretString::new("pass"),
        })
        .await
        .expect("send Login");

    let _ = recv_matching_core_state(&evt_rx, |s| matches!(s.auth, AuthState::LoggedIn(_))).await;
    (bridge, evt_rx, handle)
}

// ===========================================================================
// Slice 1: E2EE SAS Verification, 4S Recovery & 7B-fix Cross-Signing Truth
// ===========================================================================

#[tokio::test]
async fn slice1_sas_verification_4s_recovery_and_7b_fix_cross_signing_truth() {
    // 1. RedactedSecret Debug must strictly print "[REDACTED]"
    let secret = RedactedSecret::new("super-secret-4s-recovery-key".to_owned());
    assert_eq!(format!("{secret:?}"), "[REDACTED]");
    assert!(!format!("{secret:?}").contains("super-secret"));

    // 2. Drive CoreActor through interactive SAS verification lifecycle & 4S recovery
    let backend = Arc::new(V030MockBackend::default());
    backend.cross_signing_ready.store(false, Ordering::SeqCst);
    let (bridge, evt_rx, actor_task) = login_mock_core(&backend).await;

    // 7B-fix Regression Guard:
    // When cross_signing_ready is false, session_verified, recovery_status.is_current_device_verified,
    // and [CURRENT] AccountDeviceItem MUST all remain false, even if local trust were true.
    bridge
        .cmd_tx
        .send_async(CoreCommand::FetchEncryptionRecoveryState)
        .await
        .unwrap();
    let s1 =
        recv_matching_core_state(&evt_rx, |s| s.recovery_state == RecoveryState::Incomplete).await;
    assert!(!s1.session_verified);
    assert!(!s1.recovery_status.is_cross_signing_ready);
    assert!(!s1.recovery_status.is_current_device_verified);

    bridge
        .cmd_tx
        .send_async(CoreCommand::FetchAccountDevices)
        .await
        .unwrap();
    let s2 = recv_matching_core_state(&evt_rx, |s| !s.account_devices.is_empty()).await;
    let cur_dev = s2
        .account_devices
        .iter()
        .find(|d| d.is_current)
        .expect("current device");
    assert!(!cur_dev.is_verified);
    assert_eq!(
        device_verify_action(cur_dev),
        Some(DeviceVerifyAction::VerifyCurrentSession)
    );
    assert_eq!(
        DeviceVerifyAction::VerifyCurrentSession.button_label(),
        "[VERIFY THIS SESSION]"
    );

    // Interactive SAS Verification lifecycle: Requested -> Ready -> Started -> Confirmed -> Done
    backend
        .emit(BackendEvent::ActiveVerificationUpdated {
            state: ActiveVerificationState {
                flow_id: "sas_1".to_owned(),
                other_user_id: "@alice:hs".to_owned(),
                other_device_id: Some("DEV_OTHER".to_owned()),
                is_self_verification: true,
                phase: VerificationPhase::Requested,
                emojis: Vec::new(),
                decimals: None,
            },
            initiated_by_us: true,
        })
        .await;
    let _ = recv_matching_core_state(&evt_rx, |s| {
        s.active_verification.as_ref().is_some_and(|v| {
            v.flow_id == "sas_1" && matches!(v.phase, VerificationPhase::Requested)
        })
    })
    .await;

    backend
        .emit(BackendEvent::ActiveVerificationUpdated {
            state: ActiveVerificationState {
                flow_id: "sas_1".to_owned(),
                other_user_id: "@alice:hs".to_owned(),
                other_device_id: Some("DEV_OTHER".to_owned()),
                is_self_verification: true,
                phase: VerificationPhase::Ready,
                emojis: Vec::new(),
                decimals: None,
            },
            initiated_by_us: true,
        })
        .await;
    let _ = recv_matching_core_state(&evt_rx, |s| {
        s.active_verification
            .as_ref()
            .is_some_and(|v| matches!(v.phase, VerificationPhase::Ready))
    })
    .await;

    let emojis: Vec<SasEmoji> = (0..7)
        .map(|i| SasEmoji {
            symbol: "🔑".to_owned(),
            description: format!("Emoji{i}"),
        })
        .collect();
    backend
        .emit(BackendEvent::ActiveVerificationUpdated {
            state: ActiveVerificationState {
                flow_id: "sas_1".to_owned(),
                other_user_id: "@alice:hs".to_owned(),
                other_device_id: Some("DEV_OTHER".to_owned()),
                is_self_verification: true,
                phase: VerificationPhase::Started,
                emojis,
                decimals: Some([1111, 2222, 3333]),
            },
            initiated_by_us: true,
        })
        .await;
    let started = recv_matching_core_state(&evt_rx, |s| {
        s.active_verification.as_ref().is_some_and(|v| {
            matches!(v.phase, VerificationPhase::Started)
                && v.emojis.len() == 7
                && v.decimals == Some([1111, 2222, 3333])
        })
    })
    .await;
    assert!(started.active_verification.is_some());

    bridge
        .cmd_tx
        .send_async(CoreCommand::ConfirmSasMatch {
            flow_id: "sas_1".to_owned(),
        })
        .await
        .unwrap();
    backend
        .emit(BackendEvent::ActiveVerificationUpdated {
            state: ActiveVerificationState {
                flow_id: "sas_1".to_owned(),
                other_user_id: "@alice:hs".to_owned(),
                other_device_id: Some("DEV_OTHER".to_owned()),
                is_self_verification: true,
                phase: VerificationPhase::Confirmed,
                emojis: Vec::new(),
                decimals: None,
            },
            initiated_by_us: true,
        })
        .await;
    let _ = recv_matching_core_state(&evt_rx, |s| {
        s.active_verification
            .as_ref()
            .is_some_and(|v| matches!(v.phase, VerificationPhase::Confirmed))
    })
    .await;

    backend
        .emit(BackendEvent::ActiveVerificationUpdated {
            state: ActiveVerificationState {
                flow_id: "sas_1".to_owned(),
                other_user_id: "@alice:hs".to_owned(),
                other_device_id: Some("DEV_OTHER".to_owned()),
                is_self_verification: true,
                phase: VerificationPhase::Done,
                emojis: Vec::new(),
                decimals: None,
            },
            initiated_by_us: true,
        })
        .await;
    let _ = recv_matching_core_state(&evt_rx, |s| {
        s.active_verification
            .as_ref()
            .is_some_and(|v| matches!(v.phase, VerificationPhase::Done))
    })
    .await;

    // Cancelled + ClearActiveVerification
    backend
        .emit(BackendEvent::ActiveVerificationUpdated {
            state: ActiveVerificationState {
                flow_id: "sas_2".to_owned(),
                other_user_id: "@alice:hs".to_owned(),
                other_device_id: Some("DEV_OTHER".to_owned()),
                is_self_verification: true,
                phase: VerificationPhase::Cancelled {
                    reason: "mismatched".to_owned(),
                },
                emojis: Vec::new(),
                decimals: None,
            },
            initiated_by_us: true,
        })
        .await;
    let _ = recv_matching_core_state(&evt_rx, |s| {
        s.active_verification
            .as_ref()
            .is_some_and(|v| matches!(v.phase, VerificationPhase::Cancelled { .. }))
    })
    .await;
    bridge
        .cmd_tx
        .send_async(CoreCommand::ClearActiveVerification)
        .await
        .unwrap();
    let cleared = recv_matching_core_state(&evt_rx, |s| s.active_verification.is_none()).await;
    assert!(cleared.active_verification.is_none());

    // 4S Recovery: RecoverWithKey -> ResetRecoveryKey -> ClearGeneratedRecoveryKey
    bridge
        .cmd_tx
        .send_async(CoreCommand::RecoverWithKey {
            recovery_key: RedactedSecret::new("EsTc-OLD".to_owned()),
        })
        .await
        .unwrap();
    let recovered = recv_matching_core_state(&evt_rx, |s| {
        s.recovery_state == RecoveryState::Enabled && s.session_verified
    })
    .await;
    assert!(recovered.recovery_status.is_cross_signing_ready);
    assert!(recovered.recovery_status.is_current_device_verified);

    bridge
        .cmd_tx
        .send_async(CoreCommand::ResetRecoveryKey)
        .await
        .unwrap();
    let reset = recv_matching_core_state(&evt_rx, |s| {
        s.recovery_status.generated_recovery_key.is_some()
    })
    .await;
    assert_eq!(
        reset
            .recovery_status
            .generated_recovery_key
            .as_ref()
            .unwrap()
            .expose(),
        "EsTc-NEW-4S-KEY"
    );

    bridge
        .cmd_tx
        .send_async(CoreCommand::ClearGeneratedRecoveryKey)
        .await
        .unwrap();
    let after_clear = recv_matching_core_state(&evt_rx, |s| {
        s.recovery_status.generated_recovery_key.is_none()
    })
    .await;
    assert!(after_clear.recovery_status.generated_recovery_key.is_none());

    actor_task.abort();
}

// ===========================================================================
// Slice 2: Space Management, MSC1772 Ordering & 7D-fix Retention + Sidebar
// ===========================================================================

#[tokio::test]
async fn slice2_space_ordering_7d_fix_retention_and_unified_sidebar() {
    // 1. MSC1772 space_order bounds, append, and zero-gap rebalancing
    let k1 = next_append_order_key(&[]).expect("first append key");
    let k2 = next_append_order_key(&[Some(k1.as_str())]).expect("second append key");
    assert!(k1 < k2);
    let mid = order_key_between(Some(&k1), Some(&k2)).expect("midpoint");
    assert!(k1 < mid && mid < k2);
    assert!(mid.len() <= 50 && mid.is_ascii());

    // Zero-gap rebalancing: adjacent keys "!" and "!" (or exhausted gap) triggers rebalance updates
    let reordered = compute_reorder_updates(
        &[
            SpaceOrderEntry {
                room_id: "!a:hs",
                order: Some("!"),
            },
            SpaceOrderEntry {
                room_id: "!b:hs",
                order: Some("!"),
            },
            SpaceOrderEntry {
                room_id: "!c:hs",
                order: Some("\""),
            },
        ],
        "!c:hs",
        1,
    );
    assert!(!reordered.is_empty());
    for upd in &reordered {
        assert!(upd.order.len() <= 50 && upd.order.is_ascii());
    }

    // 2. 7D-fix Bug 1: Creating Text and Voice channels inside an active Space retains active_space_id
    let backend = Arc::new(V030MockBackend::default());
    let (bridge, evt_rx, actor_task) = login_mock_core(&backend).await;

    backend
        .emit(BackendEvent::TopologyUpdated {
            spaces: vec![
                SpaceItem::synthetic_dm_bucket(vec![]),
                SpaceItem {
                    id: "!eng:hs".to_owned(),
                    code: "EN".to_owned(),
                    name: "Engineering".to_owned(),
                    child_room_ids: Vec::new(),
                    is_synthetic_dm_bucket: false,
                },
            ],
            space_topics: BTreeMap::new(),
            space_unjoined_rooms: BTreeMap::new(),
            rooms: Vec::new(),
            dm_peer_statuses: BTreeMap::new(),
        })
        .await;
    let _ =
        recv_matching_core_state(&evt_rx, |s| s.spaces.iter().any(|sp| sp.id == "!eng:hs")).await;

    bridge
        .cmd_tx
        .send_async(CoreCommand::SelectSpace("!eng:hs".to_owned()))
        .await
        .unwrap();
    let _ = recv_matching_core_state(&evt_rx, |s| s.active_space_id == "!eng:hs").await;

    // Create a Text channel
    bridge
        .cmd_tx
        .send_async(CoreCommand::CreateSpaceChannel {
            space_id: "!eng:hs".to_owned(),
            name: "rust-core".to_owned(),
            topic: None,
            kind: SpaceChannelKind::Text,
            encrypted: true,
            suggested: false,
            access: ratrix_core::SpaceChannelAccess::SpaceMembers,
        })
        .await
        .unwrap();
    let after_text = recv_matching_core_state(&evt_rx, |s| {
        s.rooms.iter().any(|r| r.name == "rust-core")
            && s.active_room().is_some_and(|r| r.name == "rust-core")
    })
    .await;
    assert_eq!(after_text.active_space_id, "!eng:hs");
    assert_ne!(after_text.active_space_id, SYNTHETIC_DM_SPACE_ID);

    // Create a Voice channel
    bridge
        .cmd_tx
        .send_async(CoreCommand::CreateSpaceChannel {
            space_id: "!eng:hs".to_owned(),
            name: "standup".to_owned(),
            topic: None,
            kind: SpaceChannelKind::Voice,
            encrypted: true,
            suggested: false,
            access: ratrix_core::SpaceChannelAccess::SpaceMembers,
        })
        .await
        .unwrap();
    let after_voice = recv_matching_core_state(&evt_rx, |s| {
        s.rooms.iter().any(|r| r.name == "standup")
            && s.active_room().is_some_and(|r| r.name == "standup")
    })
    .await;
    assert_eq!(after_voice.active_space_id, "!eng:hs");
    assert_ne!(after_voice.active_space_id, SYNTHETIC_DM_SPACE_ID);

    actor_task.abort();

    // 3. 7D-fix Bug 2: Space sidebar partitioning puts [Voice, Text] in exact MSC1772 child_room_ids order
    // inside the unified "CHANNELS" section (not hardcoded text-above-voice).
    let space = SpaceItem {
        id: "!eng:hs".to_owned(),
        code: "EN".to_owned(),
        name: "Engineering".to_owned(),
        child_room_ids: vec!["!voice_first:hs".to_owned(), "!text_second:hs".to_owned()],
        is_synthetic_dm_bucket: false,
    };
    let rooms = vec![
        RoomItem {
            id: "!text_second:hs".to_owned(),
            space_id: "!eng:hs".to_owned(),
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
            id: "!voice_first:hs".to_owned(),
            space_id: "!eng:hs".to_owned(),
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
    ];
    let ordered = ordered_rooms_for_space("!eng:hs", Some(&space), &rooms, false);
    let sections =
        partition_sidebar_sections_with_unjoined("!eng:hs", false, ordered.into_iter(), &[]);
    assert_eq!(sections.len(), 1);
    assert_eq!(sections[0].header, "CHANNELS");
    assert_eq!(
        sections[0]
            .joined
            .iter()
            .map(|r| r.id.as_str())
            .collect::<Vec<_>>(),
        vec!["!voice_first:hs", "!text_second:hs"]
    );
}

// ===========================================================================
// Slice 3: Screenshare System Audio Pipeline & Independent Teardown
// ===========================================================================

#[tokio::test]
async fn slice3_screenshare_audio_normalizer_options_and_rtc_actor_teardown() {
    // 1. ScreenshareAudioNormalizer: 44.1kHz mono -> exact 48kHz stereo 10ms (960 i16 samples)
    let mut norm = ScreenshareAudioNormalizer::new(44_100, 1).expect("normalizer");
    let mono_input = vec![0.25_f32; 882]; // 20ms @ 44.1kHz mono
    let frames = norm.push_f32(&mono_input).expect("push_f32");
    assert!(!frames.is_empty());
    for frame in &frames {
        assert_eq!(frame.samples().len(), 960);
    }

    // BoundedPcmRingBuffer overflow & underrun safety
    let mut ring = BoundedPcmRingBuffer::new(4);
    let evicted = ring.push_drop_oldest(&[1, 2, 3, 4, 5, 6]);
    assert_eq!(ring.len(), 4);
    assert_eq!(evicted, 2);
    let mut out = [0_i16; 6];
    let read = ring.pop_exact(&mut out[..4]);
    assert!(read);
    assert_eq!(&out[..4], &[3, 4, 5, 6]);
    assert!(!ring.pop_exact(&mut out[..4]));

    // 2. LiveKit source & publish options
    let src_opts = build_screenshare_audio_source_options();
    assert!(!src_opts.echo_cancellation);
    assert!(!src_opts.noise_suppression);
    assert!(!src_opts.auto_gain_control);

    let pub_opts = build_screenshare_audio_publish_options();
    assert!(!pub_opts.dtx);

    // 3. RtcActor lifecycle: start-screenshare-with-audio -> toggle false -> toggle true -> StopScreenshare
    #[derive(Default)]
    struct ShareCounters {
        unpub_video: AtomicUsize,
        unpub_audio: AtomicUsize,
        unpub_mic: AtomicUsize,
        fail_audio_capture: AtomicBool,
        live_video_txs: Mutex<Vec<FrameSender<RawVideoFrame>>>,
        live_audio_txs: Mutex<Vec<FrameSender<RawAudioFrame>>>,
        transport_txs: Mutex<Vec<flume::Sender<TransportEvent>>>,
        sig_txs: Mutex<Vec<flume::Sender<ratrix_rtc::SignallingEvent>>>,
    }

    struct StubStopper;
    impl ScreenshareCaptureStopper for StubStopper {
        fn stop_async(&mut self) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
            Box::pin(async {})
        }
    }

    struct StubShareProvider(Arc<ShareCounters>);
    impl ScreenshareCaptureProvider for StubShareProvider {
        async fn start_capture(
            &self,
            plan: &ResolvedScreensharePlan,
        ) -> Result<CapturedScreenshareStreams, RtcError> {
            let (vtx, vrx) = frame_channel::<RawVideoFrame>(2);
            self.0.live_video_txs.lock().unwrap().push(vtx);
            let audio = if plan.config.include_system_audio
                && !self.0.fail_audio_capture.load(Ordering::SeqCst)
            {
                let (atx, arx) = frame_channel::<RawAudioFrame>(4);
                self.0.live_audio_txs.lock().unwrap().push(atx);
                Some(arx)
            } else {
                None
            };
            Ok(CapturedScreenshareStreams::new(
                vrx,
                audio,
                Some(Box::new(StubStopper)),
            ))
        }

        async fn start_audio_capture(&self) -> Result<CapturedScreenshareAudio, RtcError> {
            if self.0.fail_audio_capture.load(Ordering::SeqCst) {
                return Err(RtcError::Signalling("loopback unavailable".to_owned()));
            }
            let (atx, arx) = frame_channel::<RawAudioFrame>(4);
            self.0.live_audio_txs.lock().unwrap().push(atx);
            Ok(CapturedScreenshareAudio {
                frames: arx,
                stopper: Some(Box::new(StubStopper)),
                ended: None,
                warning: None,
            })
        }
    }

    struct StubSession(Arc<ShareCounters>);
    impl RtcTransportSession for StubSession {
        fn local_identity(&self) -> &str {
            "@alice:hs:DEV1"
        }
        fn is_e2ee_enabled(&self) -> bool {
            true
        }
        fn is_data_encryption_enabled(&self) -> bool {
            true
        }
        fn set_participant_key<'a>(
            &'a self,
            _: &'a str,
            _: u8,
            _: &'a [u8],
        ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + 'a>> {
            Box::pin(async { Ok(()) })
        }
        fn ratchet_local_key<'a>(
            &'a self,
            _: u8,
            _: &'a [u8],
        ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + 'a>> {
            Box::pin(async { Ok(()) })
        }
        fn publish_microphone(
            &mut self,
            _: ratrix_rtc::VoiceProfile,
        ) -> Pin<Box<dyn Future<Output = Result<FrameSender<RawAudioFrame>, RtcError>> + Send + '_>>
        {
            Box::pin(async {
                let (tx, _rx) = frame_channel(4);
                Ok(tx)
            })
        }
        fn set_microphone_muted(
            &mut self,
            _: bool,
        ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + '_>> {
            Box::pin(async { Ok(()) })
        }
        fn unpublish_microphone(
            &mut self,
        ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + '_>> {
            self.0.unpub_mic.fetch_add(1, Ordering::SeqCst);
            Box::pin(async { Ok(()) })
        }
        fn publish_screenshare_video(
            &mut self,
            _: ScreenshareVideoPublishSpec,
        ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + '_>> {
            Box::pin(async { Ok(()) })
        }
        fn unpublish_screenshare_video(
            &mut self,
        ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + '_>> {
            self.0.unpub_video.fetch_add(1, Ordering::SeqCst);
            Box::pin(async { Ok(()) })
        }
        fn publish_screenshare_audio(
            &mut self,
            _: ScreenshareAudioPublishSpec,
        ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + '_>> {
            Box::pin(async { Ok(()) })
        }
        fn unpublish_screenshare_audio(
            &mut self,
        ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + '_>> {
            self.0.unpub_audio.fetch_add(1, Ordering::SeqCst);
            Box::pin(async { Ok(()) })
        }
        fn collect_stats(
            &self,
        ) -> Pin<
            Box<dyn Future<Output = Result<ratrix_rtc::RawTransportStats, RtcError>> + Send + '_>,
        > {
            Box::pin(async { Ok(Default::default()) })
        }
        fn send_encrypted_data(
            &self,
            _: String,
            _: Vec<u8>,
        ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + '_>> {
            Box::pin(async { Ok(()) })
        }
        fn disconnect(
            &mut self,
        ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + '_>> {
            Box::pin(async { Ok(()) })
        }
    }

    struct StubTransport(Arc<ShareCounters>);
    impl RtcTransport for StubTransport {
        async fn connect(
            &self,
            _req: ConnectRequest,
        ) -> Result<
            (
                Box<dyn RtcTransportSession>,
                flume::Receiver<TransportEvent>,
            ),
            RtcError,
        > {
            let (tx, rx) = flume::bounded(8);
            self.0.transport_txs.lock().unwrap().push(tx);
            Ok((Box::new(StubSession(Arc::clone(&self.0))), rx))
        }
    }

    struct StubSig(Arc<ShareCounters>);
    impl ratrix_rtc::MatrixRtcSignalling for StubSig {
        async fn local_identity(&self) -> Result<(String, String), RtcError> {
            Ok(("@alice:hs".to_owned(), "DEV1".to_owned()))
        }
        async fn discover_livekit_foci(&self) -> Result<Vec<LivekitFocusSpec>, RtcError> {
            Ok(vec![LivekitFocusSpec {
                service_url: "https://lk.hs".to_owned(),
                alias: "lk".to_owned(),
            }])
        }
        async fn fetch_room_members(
            &self,
            _room_id: &str,
        ) -> Result<Vec<CallMemberRecord>, RtcError> {
            Ok(Vec::new())
        }
        async fn publish_membership(
            &self,
            _room_id: &str,
            _foci_preferred: Vec<LivekitFocusSpec>,
            _created_ts_ms: Option<u64>,
            _expires_ms: u64,
        ) -> Result<(), RtcError> {
            Ok(())
        }
        async fn clear_membership(&self, _room_id: &str) -> Result<(), RtcError> {
            Ok(())
        }
        async fn schedule_delayed_leave(
            &self,
            _: &str,
            _: u64,
        ) -> Result<Option<String>, RtcError> {
            Ok(None)
        }
        async fn restart_delayed_leave(&self, _: &str) -> Result<(), RtcError> {
            Ok(())
        }
        async fn cancel_delayed_leave(&self, _: &str) -> Result<(), RtcError> {
            Ok(())
        }
        async fn request_openid_token(&self) -> Result<OpenIdTokenPayload, RtcError> {
            Ok(OpenIdTokenPayload {
                access_token: "tok".to_owned(),
                token_type: "Bearer".to_owned(),
                expires_in: 600,
                matrix_server_name: "hs".to_owned(),
            })
        }
        async fn send_encrypted_call_keys(
            &self,
            _: &str,
            _: &[(String, String)],
            _: &EncryptionKeysPayload,
        ) -> Result<Vec<(String, String)>, RtcError> {
            Ok(Vec::new())
        }
        async fn subscribe_signalling_events(
            &self,
            _: &str,
        ) -> Result<SignallingSubscription, RtcError> {
            let (tx, rx) = flume::bounded(4);
            self.0.sig_txs.lock().unwrap().push(tx);
            Ok(SignallingSubscription::new(rx, None))
        }
    }

    struct StubJwt;
    impl SfuJwtExchanger for StubJwt {
        async fn exchange_openid_for_jwt(
            &self,
            _: &str,
            _: &SfuTokenRequest,
        ) -> Result<SfuTokenResponse, RtcError> {
            Ok(SfuTokenResponse {
                url: "wss://lk.hs".to_owned(),
                jwt: "jwt".to_owned(),
            })
        }
    }

    struct StubProbe;
    impl HardwareProbe for StubProbe {
        fn probe(&self) -> HardwareCapabilities {
            HardwareCapabilities {
                gpus: Vec::new(),
                encoders: vec![software_fallback_encoder()],
                audio_inputs: Vec::new(),
                audio_outputs: Vec::new(),
            }
        }
    }

    let counters = Arc::new(ShareCounters::default());
    let (bridge, endpoints) = create_rtc_bridge();
    let actor = tokio::spawn(run_rtc_actor(
        endpoints,
        Arc::new(StubSig(Arc::clone(&counters))),
        Arc::new(StubJwt),
        Arc::new(StubTransport(Arc::clone(&counters))),
        Arc::new(NullAudioDevice),
        Arc::new(StubProbe),
        RtcActorOptions::<NoopPttBackend, StubShareProvider>::with_screenshare(Arc::new(
            StubShareProvider(Arc::clone(&counters)),
        )),
    ));

    let wait_rtc = |pred: Box<dyn Fn(&ratrix_rtc::RtcState) -> bool + Send>| {
        let rx = bridge.evt_rx.clone();
        async move {
            let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
            loop {
                let rem = deadline.saturating_duration_since(tokio::time::Instant::now());
                let evt = tokio::time::timeout(rem, rx.recv_async())
                    .await
                    .expect("rtc timeout")
                    .expect("rtc closed");
                if let RtcEvent::StateChanged(st) = evt {
                    if pred(&st) {
                        return st;
                    }
                }
            }
        }
    };

    bridge
        .cmd_tx
        .send_async(RtcCommand::JoinCall {
            room_id: "!vc:hs".to_owned(),
        })
        .await
        .unwrap();
    let _ = wait_rtc(Box::new(|s| s.connection == CallConnectionState::Connected)).await;

    let cfg = ScreenshareConfig {
        include_system_audio: true,
        ..Default::default()
    };
    bridge
        .cmd_tx
        .send_async(RtcCommand::StartScreenshare(cfg))
        .await
        .unwrap();
    let sharing = wait_rtc(Box::new(|s| {
        s.active_screenshare.is_some() && s.local_screenshare_audio_active
    }))
    .await;
    assert!(sharing.local_screenshare_audio_active);

    // Mid-share toggle OFF keeps video & call alive
    bridge
        .cmd_tx
        .send_async(RtcCommand::SetScreenshareAudioEnabled { enabled: false })
        .await
        .unwrap();
    let muted_share = wait_rtc(Box::new(|s| !s.local_screenshare_audio_active)).await;
    assert!(muted_share.active_screenshare.is_some());
    assert_eq!(muted_share.connection, CallConnectionState::Connected);

    // Mid-share toggle ON while loopback fails must be non-fatal (emits screenshare_audio ErrorOccurred) and keep video alive
    counters.fail_audio_capture.store(true, Ordering::SeqCst);
    bridge
        .cmd_tx
        .send_async(RtcCommand::SetScreenshareAudioEnabled { enabled: true })
        .await
        .unwrap();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    loop {
        let rem = deadline.saturating_duration_since(tokio::time::Instant::now());
        let evt = tokio::time::timeout(rem, bridge.evt_rx.recv_async())
            .await
            .expect("rtc screenshare_audio error timeout")
            .expect("rtc closed");
        if let RtcEvent::ErrorOccurred { scope, .. } = evt {
            if scope == "screenshare_audio" {
                break;
            }
        }
    }

    // Toggle back ON when capture succeeds, then StopScreenshare tears down video + audio while call & mic stay active
    counters.fail_audio_capture.store(false, Ordering::SeqCst);
    bridge
        .cmd_tx
        .send_async(RtcCommand::SetScreenshareAudioEnabled { enabled: true })
        .await
        .unwrap();
    let _ = wait_rtc(Box::new(|s| s.local_screenshare_audio_active)).await;

    bridge
        .cmd_tx
        .send_async(RtcCommand::StopScreenshare)
        .await
        .unwrap();
    let stopped = wait_rtc(Box::new(|s| {
        s.active_screenshare.is_none() && !s.local_screenshare_audio_active
    }))
    .await;
    assert_eq!(stopped.connection, CallConnectionState::Connected);
    assert_eq!(counters.unpub_mic.load(Ordering::SeqCst), 0);
    assert!(counters.unpub_video.load(Ordering::SeqCst) >= 1);
    assert!(counters.unpub_audio.load(Ordering::SeqCst) >= 1);

    actor.abort();
}

// ===========================================================================
// Slice 4: Per-User & Per-Stream Volume Mixer + Persistence
// ===========================================================================

#[test]
fn slice4_per_user_per_stream_volume_mixer_and_prefs_persistence() {
    // 1. Saturating i16 scaling at 200% without wraparound
    let pcm = [i16::MAX, i16::MIN, 1000, -1000];
    let scaled = scale_pcm_i16_saturating(&pcm, MAX_PARTICIPANT_VOLUME);
    assert_eq!(scaled, vec![i16::MAX, i16::MIN, 2000, -2000]);

    // 2. Canonical Matrix user ID keying across device reconnects
    assert_eq!(
        canonical_participant_volume_key("@alice:hs:DEVICE_1"),
        "@alice:hs"
    );
    assert_eq!(
        canonical_participant_volume_key("@alice:hs:DEVICE_2"),
        "@alice:hs"
    );

    // 3. Independent Voice vs ScreenShareAudio gain & mute in ParticipantVolumeOverride
    let mut ov = ParticipantVolumeOverride::default();
    ov.set_gain(AudioTrackRole::Voice, 1.5);
    ov.set_muted(AudioTrackRole::Voice, false);
    ov.set_gain(AudioTrackRole::ScreenShareAudio, 0.5);
    ov.set_muted(AudioTrackRole::ScreenShareAudio, true);
    assert_eq!(ov.effective_gain(AudioTrackRole::Voice, false), 1.5);
    assert_eq!(
        ov.effective_gain(AudioTrackRole::ScreenShareAudio, false),
        0.0
    );
    assert!(
        (ratrix_rtc::sanitize_participant_gain(f32::NAN) - DEFAULT_PARTICIPANT_VOLUME).abs() < 1e-6
    );
    assert_eq!(
        ratrix_rtc::sanitize_participant_gain(9.0),
        MAX_PARTICIPANT_VOLUME
    );

    // 4. ratrix-ui participant_mixer: hides local self, shows ScreenshareAudio conditionally, formats badges
    let mut rtc_ui = UiRtcState {
        connection: UiCallConnectionState::Connected,
        active_room_id: Some("!vc:hs".to_owned()),
        local_participant_id: Some("@me:hs:DEV0".to_owned()),
        ..Default::default()
    };
    let local = UiParticipantState {
        participant_id: "@me:hs:DEV0".to_owned(),
        user_id: "@me:hs".to_owned(),
        device_id: "DEV0".to_owned(),
        display_name: "Me".to_owned(),
        audio: UiParticipantAudio::default(),
        is_speaking: false,
        mic_muted_remotely: false,
        has_screenshare_video: false,
        screenshare_video_track_ids: Vec::new(),
        screenshare_video_subscribed: false,
        has_screenshare_audio: false,
        screenshare_audio_track_ids: Vec::new(),
        screenshare_audio_subscribed: false,
        e2ee_key_installed: true,
        testing_mic: false,
    };
    let remote = UiParticipantState {
        participant_id: "@alice:hs:DEV2".to_owned(),
        user_id: "@alice:hs".to_owned(),
        device_id: "DEV2".to_owned(),
        display_name: "Alice".to_owned(),
        audio: UiParticipantAudio {
            voice_volume: 1.5,
            voice_muted: false,
            stream_volume: 1.0,
            stream_muted: true,
            soundboard_muted: false,
        },
        is_speaking: false,
        mic_muted_remotely: false,
        has_screenshare_video: false,
        screenshare_video_track_ids: Vec::new(),
        screenshare_video_subscribed: false,
        has_screenshare_audio: true,
        screenshare_audio_track_ids: vec!["TR_SAUD".to_owned()],
        screenshare_audio_subscribed: true,
        e2ee_key_installed: true,
        testing_mic: false,
    };
    rtc_ui
        .participants
        .insert(remote.participant_id.clone(), remote.clone());

    assert!(is_local_participant(&local, &rtc_ui, Some("@me:hs")));
    assert!(!is_local_participant(&remote, &rtc_ui, Some("@me:hs")));
    assert_eq!(
        visible_mixer_streams_for_participant(&remote, &rtc_ui, Some("@me:hs")),
        vec![
            UiAudioStreamKind::Voice,
            UiAudioStreamKind::ScreenshareAudio
        ]
    );
    assert_eq!(
        format_remote_voice_override_badge(remote.audio.voice_volume, remote.audio.voice_muted),
        Some("[150%]".to_owned())
    );
    assert_eq!(
        format_remote_screenshare_audio_badge(
            remote.has_screenshare_audio,
            remote.audio.stream_volume,
            remote.audio.stream_muted,
        ),
        Some("[AUDIO: MUTED]".to_owned())
    );

    // 5. PersistedRtcPrefs default load + sanitization/pruning of default entries
    let mut prefs = PersistedRtcPrefs::default();
    prefs.participant_volumes.insert(
        "@default_user:hs:DEV1".to_owned(),
        PersistedParticipantVolume {
            voice_gain: 1.0,
            voice_muted: false,
            screenshare_gain: 1.0,
            screenshare_muted: false,
        },
    );
    prefs.participant_volumes.insert(
        "@alice:hs:DEV2".to_owned(),
        PersistedParticipantVolume {
            voice_gain: 1.75,
            voice_muted: false,
            screenshare_gain: 5.0, // should clamp to 2.0
            screenshare_muted: true,
        },
    );
    prefs.sanitize_participant_volumes();
    assert!(!prefs.participant_volumes.contains_key("@default_user:hs"));
    let saved = prefs
        .participant_volumes
        .get("@alice:hs")
        .expect("alice persisted");
    assert_eq!(saved.voice_gain, 1.75);
    assert_eq!(saved.screenshare_gain, MAX_PARTICIPANT_VOLUME);
    assert!(saved.screenshare_muted);
}

// ===========================================================================
// Slice 5: Composer Power Features (Drafts, Staging & MSC3245 Voice Notes)
// ===========================================================================

#[tokio::test]
async fn slice5_drafts_staging_msc3245_voice_notes_and_escape_priority() {
    // 1. CoreActor drafts: HydrateRoomDrafts -> SetRoomDraft -> room switch -> auto-clear on SendMessage & SendVoiceNote
    let backend = Arc::new(V030MockBackend::default());
    let (bridge, evt_rx, actor_task) = login_mock_core(&backend).await;

    backend
        .emit(BackendEvent::TopologyUpdated {
            spaces: vec![SpaceItem::synthetic_dm_bucket(vec![])],
            space_topics: BTreeMap::new(),
            space_unjoined_rooms: BTreeMap::new(),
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
            dm_peer_statuses: BTreeMap::new(),
        })
        .await;
    let _ = recv_matching_core_state(&evt_rx, |s| s.rooms.len() == 2).await;

    let mut initial_drafts = BTreeMap::new();
    for i in 0..(MAX_ROOM_DRAFTS + 5) {
        initial_drafts.insert(
            format!("!extra_{i}:hs"),
            RoomDraft {
                body: "x".repeat(MAX_ROOM_DRAFT_BODY_BYTES + 100),
                reply_to_event_id: None,
            },
        );
    }
    bridge
        .cmd_tx
        .send_async(CoreCommand::HydrateRoomDrafts {
            drafts: initial_drafts,
        })
        .await
        .unwrap();
    let hydrated = recv_matching_core_state(&evt_rx, |s| !s.room_drafts.is_empty()).await;
    assert!(hydrated.room_drafts.len() <= MAX_ROOM_DRAFTS);

    bridge
        .cmd_tx
        .send_async(CoreCommand::SetRoomDraft {
            room_id: "!r1:hs".to_owned(),
            body: "draft in r1".to_owned(),
            reply_to_event_id: Some("$e0:hs".to_owned()),
        })
        .await
        .unwrap();
    let _ = recv_matching_core_state(&evt_rx, |s| s.room_draft_for("!r1:hs").is_some()).await;

    // Auto-clear on SendMessage
    bridge
        .cmd_tx
        .send_async(CoreCommand::SendMessage {
            room_id: "!r1:hs".to_owned(),
            client_txn_id: "txn_1".to_owned(),
            body: "draft in r1".to_owned(),
            reply_to_event_id: Some("$e0:hs".to_owned()),
            thread_root_event_id: None,
        })
        .await
        .unwrap();
    let after_send =
        recv_matching_core_state(&evt_rx, |s| s.room_draft_for("!r1:hs").is_none()).await;
    assert!(after_send.room_draft_for("!r1:hs").is_none());

    // Set draft on r2 and verify auto-clear on SendVoiceNote
    bridge
        .cmd_tx
        .send_async(CoreCommand::SetRoomDraft {
            room_id: "!r2:hs".to_owned(),
            body: "draft in r2".to_owned(),
            reply_to_event_id: None,
        })
        .await
        .unwrap();
    let _ = recv_matching_core_state(&evt_rx, |s| s.room_draft_for("!r2:hs").is_some()).await;

    let samples = vec![4_000_i16; 8_000]; // 500ms @ 16kHz
    let (wav_bytes, duration_ms) = encode_voice_note_wav(&samples).expect("encode wav");
    assert_eq!(duration_ms, 500);
    let waveform = compute_msc3245_waveform(&samples, VOICE_NOTE_WAVEFORM_SAMPLES);
    assert_eq!(waveform.len(), VOICE_NOTE_WAVEFORM_SAMPLES);
    assert!(waveform.iter().all(|&v| v <= 1024));
    assert!(finalize_voice_note_samples(&vec![100_i16; 1_600]).is_err()); // < 250ms rejected

    // Decode via chat audio attachment decoder to prove WAV round-trip
    let decoded = decode_chat_audio_attachment(&wav_bytes, Some("audio/wav")).expect("decode wav");
    assert!(!decoded.samples_48k_stereo.is_empty());

    bridge
        .cmd_tx
        .send_async(CoreCommand::SendVoiceNote {
            room_id: "!r2:hs".to_owned(),
            filename: "voice.wav".to_owned(),
            mime_type: "audio/wav".to_owned(),
            data: wav_bytes,
            duration_ms,
            waveform,
            reply_to_event_id: None,
        })
        .await
        .unwrap();
    let after_vn =
        recv_matching_core_state(&evt_rx, |s| s.room_draft_for("!r2:hs").is_none()).await;
    assert!(after_vn.room_draft_for("!r2:hs").is_none());
    assert_eq!(backend.sent_voice_notes.lock().unwrap().len(), 1);

    actor_task.abort();

    // 2. ratrix-ui composer_state: decide_draft_hydration never clobbers active typing
    let stored = RoomDraft {
        body: "stored draft".to_owned(),
        reply_to_event_id: None,
    };
    assert_eq!(
        decide_draft_hydration(false, "!r1:hs", Some(&stored), "typing now", None, false),
        None
    );

    // StagedAttachmentQueue allows send with empty text
    let mut queue = StagedAttachmentQueue::default();
    queue.add(
        "!r1:hs",
        vec![StagedAttachment {
            id: "att1".to_owned(),
            filename: "pic.png".to_owned(),
            mime_type: "image/png".to_owned(),
            data: Arc::from(vec![1, 2, 3]),
            size_bytes: 3,
            width: Some(10),
            height: Some(10),
            is_image: true,
        }],
    );
    assert!(queue.can_send_composer("!r1:hs", "   "));

    // VoiceNoteRecorderUiState locks target room_id & reply_to even if active room changes
    let mut recorder = VoiceNoteRecorderUiState::default();
    assert!(recorder.start("!r1:hs".to_owned(), Some("$rep:hs".to_owned())));
    let recorded_cmd = recorder
        .finish_recorded(
            "voice.wav".to_owned(),
            "audio/wav".to_owned(),
            600,
            vec![100; 48],
            vec![1, 2, 3],
        )
        .expect("recorded command");
    assert!(matches!(
        recorded_cmd,
        CoreCommand::SendVoiceNote {
            ref room_id,
            reply_to_event_id: Some(ref rep),
            ..
        } if room_id == "!r1:hs" && rep == "$rep:hs"
    ));

    // Escape prioritizes CancelVoiceNoteRecording above modals/popovers
    let esc_ctx = EscapeContext {
        voice_note_recording_active: true,
        has_modal: true,
        ..Default::default()
    };
    assert_eq!(
        resolve_escape_action(&esc_ctx),
        Some(EscapeAction::CancelVoiceNoteRecording)
    );
}

// ===========================================================================
// Slice 6: Global Quick Switcher (Ctrl+K)
// ===========================================================================

#[test]
fn slice6_global_quick_switcher_indexing_filters_ranking_and_voice_activation() {
    let mut state = AppState::empty_logged_out();
    state.auth = AuthState::LoggedIn(SessionMeta {
        homeserver_url: "https://hs".to_owned(),
        user_id: "@me:hs".to_owned(),
        device_id: "DEV".to_owned(),
        cross_signing_ready: true,
    });
    state.spaces = std::sync::Arc::new(vec![
        SpaceItem::synthetic_dm_bucket(vec!["!dm_bob:hs".into()]),
        SpaceItem {
            id: "!ops:hs".into(),
            code: "OP".to_owned(),
            name: "Operations".to_owned(),
            child_room_ids: vec!["!gen:hs".into(), "!war:hs".into()],
            is_synthetic_dm_bucket: false,
        },
    ]);
    state.rooms = std::sync::Arc::new(vec![
        RoomItem {
            id: "!dm_bob:hs".into(),
            space_id: SYNTHETIC_DM_SPACE_ID.into(),
            name: "Bob".into(),
            topic: String::new(),
            kind: RoomKind::Text,
            is_direct: true,
            dm_peer_mxid: Some("@bob:hs".into()),
            is_encrypted: true,
            is_invited: false,
            unread_count: 1,
            active_participants: 0,
            last_activity_ts: None,
        },
        RoomItem {
            id: "!gen:hs".into(),
            space_id: "!ops:hs".into(),
            name: "general".into(),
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
            id: "!war:hs".into(),
            space_id: "!ops:hs".into(),
            name: "war-room".into(),
            topic: String::new(),
            kind: RoomKind::Voice,
            is_direct: false,
            dm_peer_mxid: None,
            is_encrypted: true,
            is_invited: false,
            unread_count: 0,
            active_participants: 2,
            last_activity_ts: None,
        },
    ]);

    let mut recent = RecentNavHistory::new();
    recent.record_room("!gen:hs");

    let items = index_quick_switcher_targets(&state, &recent, None);
    assert!(items.iter().any(|i| i.kind == QuickSwitcherKind::Home));
    assert!(items.iter().any(|i| i.kind == QuickSwitcherKind::Space));
    assert!(items
        .iter()
        .any(|i| i.kind == QuickSwitcherKind::DirectMessage));
    assert!(items
        .iter()
        .any(|i| i.kind == QuickSwitcherKind::TextChannel));
    assert!(items
        .iter()
        .any(|i| i.kind == QuickSwitcherKind::VoiceChannel));

    // Prefix filters
    assert_eq!(
        rank_quick_switcher_targets(&state, "@bob", &recent, None)
            .into_iter()
            .map(|i| i.id)
            .collect::<Vec<_>>(),
        vec!["!dm_bob:hs"]
    );
    assert_eq!(
        rank_quick_switcher_targets(&state, "#gen", &recent, None)
            .into_iter()
            .map(|i| i.id)
            .collect::<Vec<_>>(),
        vec!["!gen:hs"]
    );
    assert_eq!(
        rank_quick_switcher_targets(&state, "!war", &recent, None)
            .into_iter()
            .map(|i| i.id)
            .collect::<Vec<_>>(),
        vec!["!war:hs"]
    );
    assert!(rank_quick_switcher_targets(&state, "*ops", &recent, None)
        .into_iter()
        .all(|i| matches!(i.kind, QuickSwitcherKind::Space | QuickSwitcherKind::Home)));

    // Empty-query ordering: unread DM > recent general > remaining
    let empty_ranked = rank_quick_switcher_targets(&state, "", &recent, None);
    assert_eq!(empty_ranked[0].id, "!dm_bob:hs");
    assert_eq!(empty_ranked[1].id, "!gen:hs");

    // Wraparound selection
    assert_eq!(quick_switcher_move_next(2, 3), 0);
    assert_eq!(quick_switcher_move_prev(0, 3), 2);

    // Voice activation: normal Enter selects without hijacking call; join_voice=true triggers JoinCall
    let voice_item = items
        .iter()
        .find(|i| i.kind == QuickSwitcherKind::VoiceChannel)
        .unwrap();
    let open_plan = plan_quick_switcher_activation(voice_item, false);
    assert_eq!(
        open_plan.core_commands,
        vec![
            CoreCommand::SelectSpace("!ops:hs".to_owned()),
            CoreCommand::SelectRoom("!war:hs".to_owned()),
        ]
    );
    assert_eq!(open_plan.rtc_command, None);

    let join_plan = plan_quick_switcher_activation(voice_item, true);
    assert_eq!(
        join_plan.rtc_command,
        Some(RtcViewCommand::JoinCall {
            room_id: "!war:hs".to_owned()
        })
    );
}
