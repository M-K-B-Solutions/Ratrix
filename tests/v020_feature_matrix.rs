//! Deterministic end-to-end verification matrix for all Ratrix v0.2.0 slices.
//!
//! Exercises `ratrix-core` (`CoreActor` + `AppState` + domain helpers), `ratrix-ui`
//! (pure grouping, form state, mention autocomplete/splitting, search/pin, and media
//! helpers), `ratrix-media` (`decode_chat_audio_attachment`), and `ratrix`
//! (`DesktopMediaHost` file save + `NullAudioDevice` playback) in < 2 seconds with
//! zero network or audio-hardware dependencies.

use std::{
    collections::{BTreeMap, HashMap},
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc, Mutex,
    },
    time::Duration,
};

use ratrix::media_host::DesktopMediaHost;
use ratrix_core::{
    create_bridge, extract_mentioned_user_ids, merge_room_search_results, run_core_actor,
    should_emit_desktop_notification, AccountDeviceItem, AccountProfileSnapshot, AppState,
    AttachmentMeta, AuthState, BackendError, BackendEvent, CoreCommand, CoreEvent,
    CreateRoomRequest, DeliveryState, DmPeerStatus, DownloadedAttachment, EditMessageRequest,
    HomeserverAuthDiscovery, ImagePack, LoginConfig, MatrixBackend, OAuthLoginConfig,
    PaginatedBatch, PendingInvite, PinnedMessageItem, RestoreConfig, RoomAliasAction, RoomItem,
    RoomJoinRuleMode, RoomKind, RoomMemberItem, RoomMemberMembership, RoomMemberRole,
    RoomMembersSnapshot, RoomNotificationMode, RoomPinnedSnapshot, RoomSearchResult,
    RoomSearchSource, RoomSettingsPermissions, RoomSettingsSnapshot, SecretString,
    SendAttachmentRequest, SendMessageRequest, SendStickerRequest, SessionMeta, SoundboardPack,
    SpaceChildPreview, SpaceItem, StickerMeta, SyncLifecycle, TimelineEventItem, TimelinePayload,
    UserSearchResult,
};
use ratrix_media::decode_chat_audio_attachment;
use ratrix_rtc::NullAudioDevice;
use ratrix_ui::{
    inline_content::{split_text_with_mentions, MentionTextPart},
    media_assets::{build_matrix_permalink, extract_copyable_message_text, is_audio_attachment},
    mention_autocomplete::{
        build_mention_replacement, collect_mention_candidates, extract_mention_trigger,
        rank_mention_candidates,
    },
    modals::room_settings_modal::RoomSettingsFormState,
    views::{
        members_panel::group_room_members,
        search_and_pins::{can_toggle_pin_for_message, find_timeline_event_index},
    },
    DesktopEvent,
};

type SearchResultsMap = HashMap<(String, String), (Vec<RoomSearchResult>, bool)>;

#[derive(Default)]
struct MatrixFeatureMockBackend {
    evt_tx: Mutex<Option<flume::Sender<BackendEvent>>>,
    next_event_seq: AtomicUsize,
    fail_send_message: AtomicBool,
    send_attempts: AtomicUsize,
    room_members: Mutex<HashMap<String, RoomMembersSnapshot>>,
    room_settings: Mutex<HashMap<String, RoomSettingsSnapshot>>,
    typing_calls: Mutex<Vec<(String, bool)>>,
    read_marks: Mutex<Vec<(String, Option<String>)>>,
    search_results: Mutex<SearchResultsMap>,
    pinned_events: Mutex<HashMap<String, Vec<String>>>,
    notification_modes: Mutex<HashMap<String, RoomNotificationMode>>,
    profile: Mutex<Option<AccountProfileSnapshot>>,
    devices: Mutex<Vec<AccountDeviceItem>>,
    ignored_users: Mutex<Vec<String>>,
}

impl MatrixFeatureMockBackend {
    async fn emit(&self, event: BackendEvent) {
        let tx = self.evt_tx.lock().expect("lock evt_tx").clone();
        if let Some(tx) = tx {
            let _ = tx.send_async(event).await;
        }
    }

    fn next_event_id(&self, prefix: &str) -> String {
        let n = self.next_event_seq.fetch_add(1, Ordering::SeqCst) + 1;
        format!("${prefix}_{n}:hs")
    }
}

impl MatrixBackend for MatrixFeatureMockBackend {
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
        Err(BackendError::InvalidInput("unused in mock".to_owned()))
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
            cross_signing_ready: true,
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
        Ok("!space:hs".to_owned())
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

    async fn create_room(&self, _req: CreateRoomRequest) -> Result<String, BackendError> {
        Ok("!room_new:hs".to_owned())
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
        self.emit(BackendEvent::PendingInvitesUpdated {
            invites: Vec::new(),
        })
        .await;
        self.emit(BackendEvent::TopologyUpdated {
            spaces: Vec::new(),
            rooms: vec![
                RoomItem {
                    id: room_id.to_owned(),
                    space_id: ratrix_core::SYNTHETIC_DM_SPACE_ID.to_owned(),
                    name: "Accepted Room".to_owned(),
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
                    id: "!dm1:hs".to_owned(),
                    space_id: ratrix_core::SYNTHETIC_DM_SPACE_ID.to_owned(),
                    name: "DM Bob".to_owned(),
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
        })
        .await;
        Ok(room_id.to_owned())
    }

    async fn decline_invite(&self, _room_id: &str) -> Result<(), BackendError> {
        Ok(())
    }

    async fn fetch_room_members(&self, room_id: &str) -> Result<RoomMembersSnapshot, BackendError> {
        let snap = self
            .room_members
            .lock()
            .expect("lock room_members")
            .get(room_id)
            .cloned()
            .unwrap_or_default();
        Ok(snap)
    }

    async fn invite_user_to_room(&self, room_id: &str, user_id: &str) -> Result<(), BackendError> {
        let mut guard = self.room_members.lock().expect("lock room_members");
        if let Some(snap) = guard.get_mut(room_id) {
            snap.members.push(RoomMemberItem {
                user_id: user_id.to_owned(),
                display_name: user_id.to_owned(),
                avatar_url: None,
                membership: RoomMemberMembership::Invited,
                power_level: 0,
                role: RoomMemberRole::Member,
            });
            ratrix_core::sort_room_members(&mut snap.members);
        }
        Ok(())
    }

    async fn kick_user(
        &self,
        room_id: &str,
        user_id: &str,
        _reason: Option<String>,
    ) -> Result<(), BackendError> {
        let mut guard = self.room_members.lock().expect("lock room_members");
        if let Some(snap) = guard.get_mut(room_id) {
            snap.members.retain(|m| m.user_id != user_id);
        }
        Ok(())
    }

    async fn ban_user(
        &self,
        room_id: &str,
        user_id: &str,
        _reason: Option<String>,
    ) -> Result<(), BackendError> {
        let mut guard = self.room_members.lock().expect("lock room_members");
        if let Some(snap) = guard.get_mut(room_id) {
            snap.members.retain(|m| m.user_id != user_id);
        }
        Ok(())
    }

    async fn fetch_room_settings(
        &self,
        room_id: &str,
    ) -> Result<RoomSettingsSnapshot, BackendError> {
        self.room_settings
            .lock()
            .expect("lock room_settings")
            .get(room_id)
            .cloned()
            .ok_or_else(|| BackendError::RoomNotFound(room_id.to_owned()))
    }

    async fn update_room_profile(
        &self,
        room_id: &str,
        name: String,
        topic: Option<String>,
    ) -> Result<(), BackendError> {
        let mut guard = self.room_settings.lock().expect("lock room_settings");
        if let Some(snap) = guard.get_mut(room_id) {
            snap.name = name;
            snap.topic = topic.unwrap_or_default();
        }
        Ok(())
    }

    async fn set_room_avatar(
        &self,
        _room_id: &str,
        _file_path: PathBuf,
    ) -> Result<(), BackendError> {
        Ok(())
    }

    async fn update_room_join_rule(
        &self,
        room_id: &str,
        join_rule: RoomJoinRuleMode,
    ) -> Result<(), BackendError> {
        let mut guard = self.room_settings.lock().expect("lock room_settings");
        if let Some(snap) = guard.get_mut(room_id) {
            snap.join_rule = join_rule;
        }
        Ok(())
    }

    async fn manage_room_alias(
        &self,
        room_id: &str,
        action: RoomAliasAction,
    ) -> Result<(), BackendError> {
        let mut guard = self.room_settings.lock().expect("lock room_settings");
        if let Some(snap) = guard.get_mut(room_id) {
            match action {
                RoomAliasAction::Add { alias } => {
                    if !snap.alt_aliases.contains(&alias)
                        && snap.canonical_alias.as_deref() != Some(alias.as_str())
                    {
                        snap.alt_aliases.push(alias);
                    }
                }
                RoomAliasAction::Remove { alias } => {
                    snap.alt_aliases.retain(|a| a != &alias);
                    if snap.canonical_alias.as_deref() == Some(alias.as_str()) {
                        snap.canonical_alias = None;
                    }
                }
                RoomAliasAction::SetCanonical { alias } => {
                    if let Some(prev) = snap.canonical_alias.take() {
                        if !snap.alt_aliases.contains(&prev) {
                            snap.alt_aliases.push(prev);
                        }
                    }
                    if let Some(ref next) = alias {
                        snap.alt_aliases.retain(|a| a != next);
                    }
                    snap.canonical_alias = alias;
                }
            }
        }
        Ok(())
    }

    async fn enable_room_encryption(&self, room_id: &str) -> Result<(), BackendError> {
        let mut guard = self.room_settings.lock().expect("lock room_settings");
        if let Some(snap) = guard.get_mut(room_id) {
            snap.is_encrypted = true;
            snap.permissions.can_enable_encryption = false;
        }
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
        self.send_attempts.fetch_add(1, Ordering::SeqCst);
        if self.fail_send_message.load(Ordering::SeqCst) {
            return Err(BackendError::Protocol(
                "M_UNKNOWN: simulated timeout".to_owned(),
            ));
        }
        Ok(self.next_event_id("msg"))
    }

    async fn edit_message(&self, _req: EditMessageRequest) -> Result<String, BackendError> {
        Ok(self.next_event_id("edit"))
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
        Ok(self.next_event_id("att"))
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

    async fn bootstrap_cross_signing(
        &self,
        _password: Option<SecretString>,
    ) -> Result<(), BackendError> {
        Ok(())
    }

    async fn request_user_verification(&self, _user_id: &str) -> Result<String, BackendError> {
        Ok("flow".to_owned())
    }

    async fn request_device_verification(
        &self,
        _user_id: &str,
        _device_id: &str,
    ) -> Result<String, BackendError> {
        Ok("flow".to_owned())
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
        Ok(self.next_event_id("stk"))
    }

    async fn put_room_soundboard(
        &self,
        _target_id: &str,
        _state_key: &str,
        _pack: Option<SoundboardPack>,
    ) -> Result<(), BackendError> {
        Ok(())
    }

    async fn set_typing(&self, room_id: &str, typing: bool) -> Result<(), BackendError> {
        self.typing_calls
            .lock()
            .expect("lock typing_calls")
            .push((room_id.to_owned(), typing));
        Ok(())
    }

    async fn mark_room_as_read(
        &self,
        room_id: &str,
        event_id: Option<&str>,
    ) -> Result<Option<String>, BackendError> {
        let resolved = event_id.map(str::to_owned);
        self.read_marks
            .lock()
            .expect("lock read_marks")
            .push((room_id.to_owned(), resolved.clone()));
        Ok(resolved)
    }

    async fn search_room_messages(
        &self,
        room_id: &str,
        query: &str,
    ) -> Result<(Vec<RoomSearchResult>, bool), BackendError> {
        let key = (room_id.to_owned(), query.to_owned());
        Ok(self
            .search_results
            .lock()
            .expect("lock search_results")
            .get(&key)
            .cloned()
            .unwrap_or_default())
    }

    async fn fetch_pinned_messages(
        &self,
        room_id: &str,
    ) -> Result<RoomPinnedSnapshot, BackendError> {
        let ids = self
            .pinned_events
            .lock()
            .expect("lock pinned_events")
            .get(room_id)
            .cloned()
            .unwrap_or_default();
        let items = ids
            .iter()
            .map(|id| PinnedMessageItem {
                event_id: id.clone(),
                sender_id: "@alice:hs".to_owned(),
                sender_display_name: "Alice".to_owned(),
                body: format!("Pinned {id}"),
                timestamp_ms: 1_000,
                is_loaded: true,
            })
            .collect();
        Ok(RoomPinnedSnapshot {
            pinned_event_ids: ids,
            items,
            can_pin: true,
        })
    }

    async fn pin_message(&self, room_id: &str, event_id: &str) -> Result<(), BackendError> {
        let mut guard = self.pinned_events.lock().expect("lock pinned_events");
        let list = guard.entry(room_id.to_owned()).or_default();
        if !list.iter().any(|id| id == event_id) {
            list.push(event_id.to_owned());
        }
        Ok(())
    }

    async fn unpin_message(&self, room_id: &str, event_id: &str) -> Result<(), BackendError> {
        let mut guard = self.pinned_events.lock().expect("lock pinned_events");
        if let Some(list) = guard.get_mut(room_id) {
            list.retain(|id| id != event_id);
        }
        Ok(())
    }

    async fn fetch_room_notification_mode(
        &self,
        room_id: &str,
    ) -> Result<RoomNotificationMode, BackendError> {
        Ok(self
            .notification_modes
            .lock()
            .expect("lock notification_modes")
            .get(room_id)
            .copied()
            .unwrap_or(RoomNotificationMode::All))
    }

    async fn set_room_notification_mode(
        &self,
        room_id: &str,
        mode: RoomNotificationMode,
    ) -> Result<(), BackendError> {
        self.notification_modes
            .lock()
            .expect("lock notification_modes")
            .insert(room_id.to_owned(), mode);
        Ok(())
    }

    async fn fetch_account_profile(&self) -> Result<AccountProfileSnapshot, BackendError> {
        Ok(self
            .profile
            .lock()
            .expect("lock profile")
            .clone()
            .unwrap_or(AccountProfileSnapshot {
                user_id: "@alice:hs".to_owned(),
                display_name: "Alice".to_owned(),
                avatar_url: None,
            }))
    }

    async fn update_own_display_name(&self, display_name: &str) -> Result<(), BackendError> {
        let mut guard = self.profile.lock().expect("lock profile");
        let snap = guard.get_or_insert(AccountProfileSnapshot {
            user_id: "@alice:hs".to_owned(),
            display_name: String::new(),
            avatar_url: None,
        });
        snap.display_name = display_name.to_owned();
        Ok(())
    }

    async fn update_own_avatar(&self, _file_path: PathBuf) -> Result<(), BackendError> {
        Ok(())
    }

    async fn fetch_account_devices(&self) -> Result<Vec<AccountDeviceItem>, BackendError> {
        Ok(self.devices.lock().expect("lock devices").clone())
    }

    async fn delete_account_device(
        &self,
        device_id: &str,
        _password: Option<SecretString>,
    ) -> Result<(), BackendError> {
        let mut guard = self.devices.lock().expect("lock devices");
        if guard
            .iter()
            .any(|d| d.device_id == device_id && d.is_current)
        {
            return Err(BackendError::InvalidInput(
                "Cannot revoke current active device".to_owned(),
            ));
        }
        guard.retain(|d| d.device_id != device_id);
        Ok(())
    }

    async fn fetch_ignored_users(&self) -> Result<Vec<String>, BackendError> {
        Ok(self
            .ignored_users
            .lock()
            .expect("lock ignored_users")
            .clone())
    }

    async fn ignore_user(&self, user_id: &str) -> Result<(), BackendError> {
        let mut guard = self.ignored_users.lock().expect("lock ignored_users");
        if !guard.iter().any(|u| u == user_id) {
            guard.push(user_id.to_owned());
        }
        Ok(())
    }

    async fn unignore_user(&self, user_id: &str) -> Result<(), BackendError> {
        self.ignored_users
            .lock()
            .expect("lock ignored_users")
            .retain(|u| u != user_id);
        Ok(())
    }
}

async fn wait_for_state(
    evt_rx: &flume::Receiver<CoreEvent>,
    predicate: impl Fn(&AppState) -> bool,
) -> AppState {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    loop {
        let remaining = deadline
            .checked_duration_since(tokio::time::Instant::now())
            .expect("timed out waiting for expected AppState");
        let evt = tokio::time::timeout(remaining, evt_rx.recv_async())
            .await
            .expect("timed out waiting for CoreEvent")
            .expect("CoreEvent channel closed");
        if let CoreEvent::StateChanged(state) = evt {
            if predicate(&state) {
                return (*state).clone();
            }
        }
    }
}

fn logged_in_state_with_room(room_id: &str) -> AppState {
    let mut state = AppState::empty_logged_out();
    state.auth = AuthState::LoggedIn(SessionMeta {
        homeserver_url: "https://hs".to_owned(),
        user_id: "@alice:hs".to_owned(),
        device_id: "DEV_CUR".to_owned(),
        cross_signing_ready: true,
    });
    state.rooms = std::sync::Arc::new(vec![RoomItem {
        id: room_id.to_owned(),
        space_id: ratrix_core::SYNTHETIC_DM_SPACE_ID.to_owned(),
        name: "General".to_owned(),
        topic: String::new(),
        kind: RoomKind::Text,
        is_direct: false,
        dm_peer_mxid: None,
        is_encrypted: false,
        is_invited: false,
        unread_count: 0,
        active_participants: 0,
        last_activity_ts: None,
    }]);
    state.active_room_id = room_id.to_owned();
    state
}

fn make_text_event(
    event_id: &str,
    room_id: &str,
    sender: &str,
    body: &str,
    ts: u64,
) -> TimelineEventItem {
    TimelineEventItem {
        event_id: event_id.to_owned(),
        room_id: room_id.to_owned(),
        sender: sender.to_owned(),
        sender_display_name: None,
        timestamp_ms: ts,
        formatted_time: "12:00".to_owned(),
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

fn build_test_wav_48k_mono() -> Vec<u8> {
    let num_samples: u32 = 960;
    let data_bytes: u32 = num_samples * 2;
    let riff_size: u32 = 36 + data_bytes;
    let mut out = Vec::with_capacity(44 + data_bytes as usize);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&riff_size.to_le_bytes());
    out.extend_from_slice(b"WAVEfmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&48_000u32.to_le_bytes());
    out.extend_from_slice(&(48_000u32 * 2).to_le_bytes());
    out.extend_from_slice(&2u16.to_le_bytes());
    out.extend_from_slice(&16u16.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_bytes.to_le_bytes());
    for i in 0..num_samples {
        let s = ((i as f32 / 48_000.0) * 440.0 * std::f32::consts::TAU).sin() * 8_000.0;
        out.extend_from_slice(&(s as i16).to_le_bytes());
    }
    out
}

#[tokio::test]
async fn slice1_dm_invite_exclusion_error_hygiene_and_retry_dismiss() {
    let backend = Arc::new(MatrixFeatureMockBackend::default());
    let (bridge, endpoints) = create_bridge();
    let actor = tokio::spawn(run_core_actor(
        AppState::empty_logged_out(),
        Arc::clone(&backend),
        endpoints,
    ));

    bridge.send(CoreCommand::Login {
        homeserver_url: "https://hs".to_owned(),
        username: "alice".to_owned(),
        password: SecretString::new("pw"),
        store_dir: PathBuf::from("/tmp/ratrix-test-store"),
        store_passphrase: SecretString::new("store-pw"),
    });
    let _ = wait_for_state(&bridge.evt_rx, |s| matches!(s.auth, AuthState::LoggedIn(_))).await;

    // Invited rooms are excluded from active `rooms` until accepted, while outbound DMs
    // show PendingInvite until peer joins.
    backend
        .emit(BackendEvent::PendingInvitesUpdated {
            invites: vec![PendingInvite {
                room_id: "!inv1:hs".to_owned(),
                name: "Secret Room".to_owned(),
                inviter: Some("@bob:hs".to_owned()),
                inviter_display_name: Some("Bob".to_owned()),
                is_direct: false,
                is_space: false,
            }],
        })
        .await;
    let mut dm_statuses = BTreeMap::new();
    dm_statuses.insert("!dm1:hs".to_owned(), DmPeerStatus::Invited);
    backend
        .emit(BackendEvent::TopologyUpdated {
            spaces: Vec::new(),
            rooms: vec![RoomItem {
                id: "!dm1:hs".to_owned(),
                space_id: ratrix_core::SYNTHETIC_DM_SPACE_ID.to_owned(),
                name: "DM Bob".to_owned(),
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
            dm_peer_statuses: dm_statuses,
        })
        .await;

    let state = wait_for_state(&bridge.evt_rx, |s| {
        s.pending_invites.len() == 1
            && s.rooms.iter().any(|r| r.id == "!dm1:hs")
            && s.dm_peer_statuses.get("!dm1:hs") == Some(&DmPeerStatus::Invited)
    })
    .await;
    assert!(!state.rooms.iter().any(|r| r.id == "!inv1:hs"));

    // Accepting the invite moves !inv1:hs into active rooms.
    bridge.send(CoreCommand::AcceptInvite {
        room_id: "!inv1:hs".to_owned(),
    });
    let state = wait_for_state(&bridge.evt_rx, |s| {
        s.pending_invites.is_empty() && s.rooms.iter().any(|r| r.id == "!inv1:hs")
    })
    .await;
    assert!(state.rooms.iter().any(|r| r.id == "!inv1:hs"));

    // Failed SendMessage -> RetryFailedMessage succeeds -> second failure -> DismissFailedMessage.
    bridge.send(CoreCommand::SelectRoom("!dm1:hs".to_owned()));
    let _ = wait_for_state(&bridge.evt_rx, |s| s.active_room_id == "!dm1:hs").await;

    backend.fail_send_message.store(true, Ordering::SeqCst);
    bridge.send(CoreCommand::SendMessage {
        room_id: "!dm1:hs".to_owned(),
        client_txn_id: "txn-retry-1".to_owned(),
        body: "retry me".to_owned(),
        reply_to_event_id: None,
        thread_root_event_id: None,
    });
    let state = wait_for_state(&bridge.evt_rx, |s| {
        s.last_error.is_some()
            && s.timelines.get("!dm1:hs").is_some_and(|t| {
                t.items
                    .iter()
                    .any(|e| matches!(e.delivery, DeliveryState::Failed { .. }))
            })
    })
    .await;
    let failed_id = state.timelines["!dm1:hs"]
        .items
        .iter()
        .find(|e| matches!(e.delivery, DeliveryState::Failed { .. }))
        .expect("failed event")
        .event_id
        .clone();

    backend.fail_send_message.store(false, Ordering::SeqCst);
    bridge.send(CoreCommand::RetryFailedMessage {
        room_id: "!dm1:hs".to_owned(),
        message_id: failed_id,
    });
    let state = wait_for_state(&bridge.evt_rx, |s| {
        s.timelines.get("!dm1:hs").is_some_and(|t| {
            !t.items.is_empty()
                && t.items
                    .iter()
                    .all(|e| matches!(e.delivery, DeliveryState::Sent))
        })
    })
    .await;
    assert!(state.timelines["!dm1:hs"].items.len() == 1);

    // DismissFailedMessage removes the failed optimistic message; SelectRoom clears last_error.
    backend.fail_send_message.store(true, Ordering::SeqCst);
    bridge.send(CoreCommand::SendMessage {
        room_id: "!dm1:hs".to_owned(),
        client_txn_id: "txn-dismiss-2".to_owned(),
        body: "dismiss me".to_owned(),
        reply_to_event_id: None,
        thread_root_event_id: None,
    });
    let state = wait_for_state(&bridge.evt_rx, |s| {
        s.last_error.is_some()
            && s.timelines.get("!dm1:hs").is_some_and(|t| {
                t.items
                    .iter()
                    .any(|e| matches!(e.delivery, DeliveryState::Failed { .. }))
            })
    })
    .await;
    let failed_id2 = state.timelines["!dm1:hs"]
        .items
        .iter()
        .find(|e| matches!(e.delivery, DeliveryState::Failed { .. }))
        .expect("second failed event")
        .event_id
        .clone();
    bridge.send(CoreCommand::DismissFailedMessage {
        room_id: "!dm1:hs".to_owned(),
        message_id: failed_id2,
    });
    let _ = wait_for_state(&bridge.evt_rx, |s| {
        s.timelines
            .get("!dm1:hs")
            .is_some_and(|t| t.items.len() == 1)
    })
    .await;

    bridge.send(CoreCommand::SelectRoom("!inv1:hs".to_owned()));
    let state = wait_for_state(&bridge.evt_rx, |s| {
        s.active_room_id == "!inv1:hs" && s.last_error.is_none()
    })
    .await;
    assert!(state.last_error.is_none());

    bridge.send(CoreCommand::Shutdown);
    let _ = actor.await;
}

#[tokio::test]
async fn slice4_members_sorting_moderation_and_ui_grouping() {
    let mut initial = logged_in_state_with_room("!r1:hs");
    let backend = Arc::new(MatrixFeatureMockBackend::default());

    let mut members = vec![
        RoomMemberItem {
            user_id: "@inv:hs".to_owned(),
            display_name: "Invitee".to_owned(),
            avatar_url: None,
            membership: RoomMemberMembership::Invited,
            power_level: 100,
            role: RoomMemberRole::Admin,
        },
        RoomMemberItem {
            user_id: "@carol:hs".to_owned(),
            display_name: "Carol".to_owned(),
            avatar_url: None,
            membership: RoomMemberMembership::Joined,
            power_level: 0,
            role: RoomMemberRole::Member,
        },
        RoomMemberItem {
            user_id: "@bob:hs".to_owned(),
            display_name: "Bob".to_owned(),
            avatar_url: None,
            membership: RoomMemberMembership::Joined,
            power_level: 50,
            role: RoomMemberRole::Moderator,
        },
        RoomMemberItem {
            user_id: "@alice:hs".to_owned(),
            display_name: "Alice".to_owned(),
            avatar_url: None,
            membership: RoomMemberMembership::Joined,
            power_level: 100,
            role: RoomMemberRole::Admin,
        },
    ];
    ratrix_core::sort_room_members(&mut members);
    backend.room_members.lock().expect("lock").insert(
        "!r1:hs".to_owned(),
        RoomMembersSnapshot {
            members,
            local_power_level: 100,
            invite_level: 50,
            kick_level: 50,
            ban_level: 50,
            ..Default::default()
        },
    );

    initial.active_room_id = "!r1:hs".to_owned();
    let (bridge, endpoints) = create_bridge();
    let actor = tokio::spawn(run_core_actor(initial, Arc::clone(&backend), endpoints));

    bridge.send(CoreCommand::Login {
        homeserver_url: "https://hs".to_owned(),
        username: "alice".to_owned(),
        password: SecretString::new("pw"),
        store_dir: PathBuf::from("/tmp/ratrix-test-store-s8"),
        store_passphrase: SecretString::new("store-pw"),
    });
    let _ = wait_for_state(&bridge.evt_rx, |s| matches!(s.auth, AuthState::LoggedIn(_))).await;

    bridge.send(CoreCommand::FetchRoomMembers {
        room_id: "!r1:hs".to_owned(),
    });
    let state = wait_for_state(&bridge.evt_rx, |s| {
        s.room_members
            .get("!r1:hs")
            .is_some_and(|snap| snap.members.len() == 4)
    })
    .await;
    let snap = &state.room_members["!r1:hs"];
    let order: Vec<&str> = snap.members.iter().map(|m| m.user_id.as_str()).collect();
    assert_eq!(order, vec!["@alice:hs", "@bob:hs", "@carol:hs", "@inv:hs"]);
    assert!(snap.can_invite());
    assert!(snap.can_kick(Some("@alice:hs"), &snap.members[2]));
    assert!(snap.can_ban(Some("@alice:hs"), &snap.members[2]));
    assert!(!snap.can_kick(Some("@alice:hs"), &snap.members[0])); // cannot kick self

    let low_priv = RoomMembersSnapshot {
        members: snap.members.clone(),
        local_power_level: 10,
        invite_level: 50,
        kick_level: 50,
        ban_level: 50,
        ..Default::default()
    };
    assert!(!low_priv.can_invite());
    assert!(!low_priv.can_kick(Some("@carol:hs"), &snap.members[1]));

    let grouped = group_room_members(&snap.members);
    assert_eq!(grouped.admins.len(), 1);
    assert_eq!(grouped.moderators.len(), 1);
    assert_eq!(grouped.members.len(), 1);
    assert_eq!(grouped.invited.len(), 1);

    // Moderation round-trips refresh RoomMembersSnapshot.
    bridge.send(CoreCommand::InviteUserToRoom {
        room_id: "!r1:hs".to_owned(),
        user_id: "@dave:hs".to_owned(),
    });
    let state = wait_for_state(&bridge.evt_rx, |s| {
        s.room_members
            .get("!r1:hs")
            .is_some_and(|m| m.members.iter().any(|u| u.user_id == "@dave:hs"))
    })
    .await;
    assert_eq!(state.room_members["!r1:hs"].members.len(), 5);

    bridge.send(CoreCommand::KickUser {
        room_id: "!r1:hs".to_owned(),
        user_id: "@carol:hs".to_owned(),
        reason: Some("test kick".to_owned()),
    });
    let state = wait_for_state(&bridge.evt_rx, |s| {
        s.room_members
            .get("!r1:hs")
            .is_some_and(|m| !m.members.iter().any(|u| u.user_id == "@carol:hs"))
    })
    .await;
    assert_eq!(state.room_members["!r1:hs"].members.len(), 4);

    bridge.send(CoreCommand::BanUser {
        room_id: "!r1:hs".to_owned(),
        user_id: "@bob:hs".to_owned(),
        reason: Some("test ban".to_owned()),
    });
    let state = wait_for_state(&bridge.evt_rx, |s| {
        s.room_members
            .get("!r1:hs")
            .is_some_and(|m| !m.members.iter().any(|u| u.user_id == "@bob:hs"))
    })
    .await;
    assert_eq!(state.room_members["!r1:hs"].members.len(), 3);

    bridge.send(CoreCommand::Shutdown);
    let _ = actor.await;
}

#[tokio::test]
async fn slice5_room_settings_round_trips_and_dirty_form_preservation() {
    let initial = logged_in_state_with_room("!r1:hs");
    let backend = Arc::new(MatrixFeatureMockBackend::default());
    backend.room_settings.lock().expect("lock").insert(
        "!r1:hs".to_owned(),
        RoomSettingsSnapshot {
            room_id: "!r1:hs".to_owned(),
            name: "Initial".to_owned(),
            topic: "Old topic".to_owned(),
            avatar_url: None,
            join_rule: RoomJoinRuleMode::Invite,
            canonical_alias: None,
            alt_aliases: Vec::new(),
            is_encrypted: false,
            history_visibility: ratrix_core::RoomHistoryVisibility::Shared,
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
            power_levels: ratrix_core::RoomPowerLevelsPolicy::default(),
        },
    );

    let (bridge, endpoints) = create_bridge();
    let actor = tokio::spawn(run_core_actor(initial, Arc::clone(&backend), endpoints));

    bridge.send(CoreCommand::Login {
        homeserver_url: "https://hs".to_owned(),
        username: "alice".to_owned(),
        password: SecretString::new("pw"),
        store_dir: PathBuf::from("/tmp/ratrix-test-store-s8"),
        store_passphrase: SecretString::new("store-pw"),
    });
    let _ = wait_for_state(&bridge.evt_rx, |s| matches!(s.auth, AuthState::LoggedIn(_))).await;

    bridge.send(CoreCommand::FetchRoomSettings {
        room_id: "!r1:hs".to_owned(),
    });
    let state = wait_for_state(&bridge.evt_rx, |s| s.room_settings.contains_key("!r1:hs")).await;

    // Exercise RoomSettingsFormState dirty-edit preservation.
    let spaces: Vec<SpaceItem> = Vec::new();
    let mut form = RoomSettingsFormState::default();
    let (init_name, init_topic, _) = form.open_for_room(
        "!r1:hs".to_owned(),
        None,
        state.room_settings.get("!r1:hs").map(|s| s.as_ref()),
        &spaces,
    );
    assert_eq!(init_name, "Initial");
    assert_eq!(init_topic, "Old topic");

    form.profile_dirty = true;
    let mut updated_snap = (*state.room_settings["!r1:hs"]).clone();
    updated_snap.name = "RemoteOverwrite".to_owned();
    assert!(form.hydrate_from_snapshot(&updated_snap, "").is_none());

    // Round-trip profile, join rules (Invite / Restricted / Public), aliases, and one-way E2EE.
    bridge.send(CoreCommand::UpdateRoomProfile {
        room_id: "!r1:hs".to_owned(),
        name: "Renamed Room".to_owned(),
        topic: Some("New topic".to_owned()),
    });
    let _ = wait_for_state(&bridge.evt_rx, |s| {
        s.room_settings
            .get("!r1:hs")
            .is_some_and(|r| r.name == "Renamed Room" && r.topic == "New topic")
    })
    .await;

    for mode in [
        RoomJoinRuleMode::Restricted {
            allow_space_id: "!space1:hs".to_owned(),
        },
        RoomJoinRuleMode::Public,
        RoomJoinRuleMode::Invite,
    ] {
        bridge.send(CoreCommand::UpdateRoomJoinRule {
            room_id: "!r1:hs".to_owned(),
            join_rule: mode.clone(),
        });
        let _ = wait_for_state(&bridge.evt_rx, |s| {
            s.room_settings
                .get("!r1:hs")
                .is_some_and(|r| r.join_rule == mode)
        })
        .await;
    }

    bridge.send(CoreCommand::ManageRoomAlias {
        room_id: "!r1:hs".to_owned(),
        action: RoomAliasAction::Add {
            alias: "#ratrix:hs".to_owned(),
        },
    });
    let _ = wait_for_state(&bridge.evt_rx, |s| {
        s.room_settings
            .get("!r1:hs")
            .is_some_and(|r| r.alt_aliases.contains(&"#ratrix:hs".to_owned()))
    })
    .await;

    bridge.send(CoreCommand::ManageRoomAlias {
        room_id: "!r1:hs".to_owned(),
        action: RoomAliasAction::SetCanonical {
            alias: Some("#ratrix:hs".to_owned()),
        },
    });
    let _ = wait_for_state(&bridge.evt_rx, |s| {
        s.room_settings
            .get("!r1:hs")
            .is_some_and(|r| r.canonical_alias.as_deref() == Some("#ratrix:hs"))
    })
    .await;

    bridge.send(CoreCommand::ManageRoomAlias {
        room_id: "!r1:hs".to_owned(),
        action: RoomAliasAction::Remove {
            alias: "#ratrix:hs".to_owned(),
        },
    });
    let _ = wait_for_state(&bridge.evt_rx, |s| {
        s.room_settings
            .get("!r1:hs")
            .is_some_and(|r| r.canonical_alias.is_none() && r.alt_aliases.is_empty())
    })
    .await;

    bridge.send(CoreCommand::EnableRoomEncryption {
        room_id: "!r1:hs".to_owned(),
    });
    let state = wait_for_state(&bridge.evt_rx, |s| {
        s.room_settings
            .get("!r1:hs")
            .is_some_and(|r| r.is_encrypted && !r.permissions.can_enable_encryption)
    })
    .await;
    assert!(state.room_settings["!r1:hs"].is_encrypted);

    bridge.send(CoreCommand::Shutdown);
    let _ = actor.await;
}

#[tokio::test]
async fn slice6_typing_read_receipts_and_mentions() {
    let mut initial = logged_in_state_with_room("!r1:hs");
    std::sync::Arc::make_mut(&mut initial.rooms).push(RoomItem {
        id: "!r2:hs".to_owned(),
        space_id: ratrix_core::SYNTHETIC_DM_SPACE_ID.to_owned(),
        name: "Room 2".to_owned(),
        topic: String::new(),
        kind: RoomKind::Text,
        is_direct: false,
        dm_peer_mxid: None,
        is_encrypted: false,
        is_invited: false,
        unread_count: 3,
        active_participants: 0,
        last_activity_ts: None,
    });
    std::sync::Arc::make_mut(&mut initial.rooms)[0].unread_count = 4;
    std::sync::Arc::make_mut(&mut initial.room_read_states).insert(
        "!r1:hs".to_owned(),
        std::sync::Arc::new(ratrix_core::RoomReadState {
            unread_divider_after_event_id: Some("$old:hs".to_owned()),
            ..Default::default()
        }),
    );

    let backend = Arc::new(MatrixFeatureMockBackend::default());
    let (bridge, endpoints) = create_bridge();
    let actor = tokio::spawn(run_core_actor(initial, Arc::clone(&backend), endpoints));

    // Typing debounce: duplicate true is suppressed; SelectRoom auto-stops typing.
    bridge.send(CoreCommand::SetTyping {
        room_id: "!r1:hs".to_owned(),
        typing: true,
    });
    bridge.send(CoreCommand::SetTyping {
        room_id: "!r1:hs".to_owned(),
        typing: true,
    });
    bridge.send(CoreCommand::MarkRoomAsRead {
        room_id: "!r1:hs".to_owned(),
        event_id: Some("$latest:hs".to_owned()),
    });
    let state = wait_for_state(&bridge.evt_rx, |s| {
        s.rooms[0].unread_count == 0
            && s.room_read_states
                .get("!r1:hs")
                .is_some_and(|rs| rs.unread_divider_after_event_id.is_none())
    })
    .await;
    assert_eq!(state.rooms[0].unread_count, 0);

    bridge.send(CoreCommand::SelectRoom("!r2:hs".to_owned()));
    let _ = wait_for_state(&bridge.evt_rx, |s| s.active_room_id == "!r2:hs").await;

    let calls = backend
        .typing_calls
        .lock()
        .expect("lock typing_calls")
        .clone();
    assert!(calls.contains(&("!r1:hs".to_owned(), true)));
    assert!(calls.contains(&("!r1:hs".to_owned(), false)));

    // Mentions extraction, UI autocomplete ranking/replacement, and inline splitting.
    let mentioned = extract_mentioned_user_ids("ping @bob:hs and @carol:hs");
    assert_eq!(mentioned, vec!["@bob:hs", "@carol:hs"]);

    let members_snap = RoomMembersSnapshot {
        members: vec![
            RoomMemberItem {
                user_id: "@bob:hs".to_owned(),
                display_name: "Bob".to_owned(),
                avatar_url: None,
                membership: RoomMemberMembership::Joined,
                power_level: 50,
                role: RoomMemberRole::Moderator,
            },
            RoomMemberItem {
                user_id: "@bobby:hs".to_owned(),
                display_name: "Bobby".to_owned(),
                avatar_url: None,
                membership: RoomMemberMembership::Joined,
                power_level: 0,
                role: RoomMemberRole::Member,
            },
        ],
        ..Default::default()
    };
    let text = "hello @bo";
    let trigger = extract_mention_trigger(text, text.len(), false).expect("mention trigger");
    assert_eq!(trigger.query, "bo");
    let cands =
        collect_mention_candidates(Some(&members_snap), None, &[], Some("@alice:hs"), false);
    let ranked = rank_mention_candidates(&cands, &trigger.query, 8);
    assert_eq!(ranked[0].user_id, "@bob:hs");
    assert_eq!(build_mention_replacement(&ranked[0].user_id), "@bob:hs ");

    let parts = split_text_with_mentions(
        "hi @alice:hs, check user@example.com",
        Some("@alice:hs"),
        None,
    );
    assert!(parts.contains(&MentionTextPart::Mention {
        text: "@alice:hs".to_owned(),
        display_label: "@alice:hs".to_owned(),
        resolved_user_id: Some("@alice:hs".to_owned()),
        is_self: true,
        is_room: false,
    }));
    assert!(!parts.iter().any(|p| matches!(
        p,
        MentionTextPart::Mention { text, .. } if text.contains("example.com")
    )));

    bridge.send(CoreCommand::Shutdown);
    let _ = actor.await;
}

#[tokio::test]
async fn slice7_in_room_search_and_pinned_messages() {
    let mut initial = logged_in_state_with_room("!r1:hs");
    let ev1 = make_text_event("$e1:hs", "!r1:hs", "@alice:hs", "alpha launch plan", 100);
    let ev2 = make_text_event("$e2:hs", "!r1:hs", "@bob:hs", "unrelated", 200);
    std::sync::Arc::make_mut(&mut initial.timelines).insert(
        "!r1:hs".to_owned(),
        std::sync::Arc::new(ratrix_core::RoomTimelineState {
            items: vec![ev1.clone(), ev2.clone()],
            ..Default::default()
        }),
    );

    let backend = Arc::new(MatrixFeatureMockBackend::default());
    backend.search_results.lock().expect("lock").insert(
        ("!r1:hs".to_owned(), "launch".to_owned()),
        (
            vec![
                RoomSearchResult {
                    room_id: "!r1:hs".to_owned(),
                    event_id: "$e1:hs".to_owned(),
                    sender_id: "@alice:hs".to_owned(),
                    sender_display_name: "Alice".to_owned(),
                    body: "alpha launch plan".to_owned(),
                    timestamp_ms: 100,
                    source: RoomSearchSource::Server,
                },
                RoomSearchResult {
                    room_id: "!r1:hs".to_owned(),
                    event_id: "$e_old:hs".to_owned(),
                    sender_id: "@bob:hs".to_owned(),
                    sender_display_name: "Bob".to_owned(),
                    body: "older launch notes".to_owned(),
                    timestamp_ms: 50,
                    source: RoomSearchSource::Server,
                },
            ],
            true,
        ),
    );

    let (bridge, endpoints) = create_bridge();
    let actor = tokio::spawn(run_core_actor(initial, Arc::clone(&backend), endpoints));

    bridge.send(CoreCommand::SearchRoomMessages {
        room_id: "!r1:hs".to_owned(),
        query: "launch".to_owned(),
    });
    let state = wait_for_state(&bridge.evt_rx, |s| {
        s.room_search
            .as_ref()
            .is_some_and(|rs| !rs.is_loading && rs.results.len() == 2 && rs.server_search_used)
    })
    .await;
    let results = &state.room_search.as_ref().expect("search state").results;
    // Deduplicated to 2 results ($e1:hs and $e_old:hs).
    assert_eq!(results.len(), 2);
    assert!(results.iter().any(|r| r.event_id == "$e1:hs"));
    assert!(results.iter().any(|r| r.event_id == "$e_old:hs"));

    // Direct merge helper check + timeline jump index lookup.
    let local_hit = RoomSearchResult {
        source: RoomSearchSource::Local,
        ..results[0].clone()
    };
    let server_hit = RoomSearchResult {
        source: RoomSearchSource::Server,
        ..results[0].clone()
    };
    let merged = merge_room_search_results(vec![local_hit], vec![server_hit], 10);
    assert_eq!(merged.len(), 1);
    assert_eq!(merged[0].source, RoomSearchSource::Local);

    let timeline_refs: Vec<&TimelineEventItem> = state.timelines["!r1:hs"].items.iter().collect();
    assert_eq!(find_timeline_event_index(&timeline_refs, "$e2:hs"), Some(1));
    assert_eq!(find_timeline_event_index(&timeline_refs, "$missing"), None);

    // PinMessage / UnpinMessage round-trips + UI permission helper.
    bridge.send(CoreCommand::PinMessage {
        room_id: "!r1:hs".to_owned(),
        event_id: "$e1:hs".to_owned(),
    });
    let state = wait_for_state(&bridge.evt_rx, |s| {
        s.room_pinned_messages
            .get("!r1:hs")
            .is_some_and(|p| p.is_pinned("$e1:hs"))
    })
    .await;
    let snap = state.room_pinned_messages.get("!r1:hs").map(|s| s.as_ref());
    assert_eq!(
        can_toggle_pin_for_message(snap, "$e1:hs", false),
        Some(true)
    );
    assert_eq!(
        can_toggle_pin_for_message(snap, "$e2:hs", false),
        Some(false)
    );
    assert_eq!(can_toggle_pin_for_message(snap, "$e1:hs", true), None);
    assert_eq!(can_toggle_pin_for_message(snap, "local-1", false), None);

    bridge.send(CoreCommand::UnpinMessage {
        room_id: "!r1:hs".to_owned(),
        event_id: "$e1:hs".to_owned(),
    });
    let state = wait_for_state(&bridge.evt_rx, |s| {
        s.room_pinned_messages
            .get("!r1:hs")
            .is_some_and(|p| !p.is_pinned("$e1:hs"))
    })
    .await;
    assert!(state.room_pinned_messages["!r1:hs"]
        .pinned_event_ids
        .is_empty());

    bridge.send(CoreCommand::Shutdown);
    let _ = actor.await;
}

#[tokio::test]
async fn slice8_notifications_account_profile_devices_and_ignore_list() {
    let initial = logged_in_state_with_room("!r1:hs");
    let backend = Arc::new(MatrixFeatureMockBackend::default());
    *backend.devices.lock().expect("lock") = vec![
        AccountDeviceItem {
            device_id: "DEV_CUR".to_owned(),
            display_name: Some("Desktop".to_owned()),
            last_seen_ip: Some("127.0.0.1".to_owned()),
            last_seen_ts_ms: Some(100),
            is_current: true,
            is_verified: true,
        },
        AccountDeviceItem {
            device_id: "DEV_OLD".to_owned(),
            display_name: Some("Laptop".to_owned()),
            last_seen_ip: Some("127.0.0.2".to_owned()),
            last_seen_ts_ms: Some(50),
            is_current: false,
            is_verified: false,
        },
    ];

    let (bridge, endpoints) = create_bridge();
    let actor = tokio::spawn(run_core_actor(initial, Arc::clone(&backend), endpoints));

    bridge.send(CoreCommand::Login {
        homeserver_url: "https://hs".to_owned(),
        username: "alice".to_owned(),
        password: SecretString::new("pw"),
        store_dir: PathBuf::from("/tmp/ratrix-test-store-s8"),
        store_passphrase: SecretString::new("store-pw"),
    });
    let _ = wait_for_state(&bridge.evt_rx, |s| matches!(s.auth, AuthState::LoggedIn(_))).await;

    // Notification modes + IgnoredUsersUpdated gating.
    for mode in [
        RoomNotificationMode::All,
        RoomNotificationMode::MentionsOnly,
        RoomNotificationMode::Muted,
    ] {
        bridge.send(CoreCommand::SetRoomNotificationMode {
            room_id: "!r1:hs".to_owned(),
            mode,
        });
        let _ = wait_for_state(&bridge.evt_rx, |s| {
            s.room_notification_mode_for("!r1:hs") == mode
        })
        .await;
    }

    assert!(should_emit_desktop_notification(
        RoomNotificationMode::All,
        "hello",
        "@alice:hs",
        Some("Alice"),
    ));
    assert!(!should_emit_desktop_notification(
        RoomNotificationMode::MentionsOnly,
        "hello",
        "@alice:hs",
        Some("Alice"),
    ));
    assert!(should_emit_desktop_notification(
        RoomNotificationMode::MentionsOnly,
        "ping @alice:hs",
        "@alice:hs",
        Some("Alice"),
    ));
    assert!(!should_emit_desktop_notification(
        RoomNotificationMode::Muted,
        "ping @alice:hs",
        "@alice:hs",
        Some("Alice"),
    ));

    // UpdateOwnDisplayName.
    bridge.send(CoreCommand::UpdateOwnDisplayName {
        display_name: "Alice v0.2.0".to_owned(),
    });
    let _ = wait_for_state(&bridge.evt_rx, |s| {
        s.account_profile
            .as_ref()
            .is_some_and(|p| p.display_name == "Alice v0.2.0")
    })
    .await;

    // FetchAccountDevices + DeleteAccountDevice (current-device guard + SecretString redaction).
    let secret_pw = SecretString::new("super-secret-password");
    assert!(!format!("{secret_pw:?}").contains("super-secret-password"));

    bridge.send(CoreCommand::FetchAccountDevices);
    let _ = wait_for_state(&bridge.evt_rx, |s| s.account_devices.len() == 2).await;

    bridge.send(CoreCommand::DeleteAccountDevice {
        device_id: "DEV_CUR".to_owned(),
        password: Some(secret_pw.clone()),
    });
    let state = wait_for_state(&bridge.evt_rx, |s| s.last_error.is_some()).await;
    assert_eq!(state.account_devices.len(), 2);

    bridge.send(CoreCommand::DeleteAccountDevice {
        device_id: "DEV_OLD".to_owned(),
        password: Some(secret_pw),
    });
    let state = wait_for_state(&bridge.evt_rx, |s| s.account_devices.len() == 1).await;
    assert_eq!(state.account_devices[0].device_id, "DEV_CUR");

    // IgnoreUser / UnignoreUser + IgnoredUsersUpdated.
    bridge.send(CoreCommand::IgnoreUser {
        user_id: "@spammer:hs".to_owned(),
    });
    let _ = wait_for_state(&bridge.evt_rx, |s| {
        s.ignored_users.contains(&"@spammer:hs".to_owned())
    })
    .await;

    bridge.send(CoreCommand::UnignoreUser {
        user_id: "@spammer:hs".to_owned(),
    });
    let state = wait_for_state(&bridge.evt_rx, |s| s.ignored_users.is_empty()).await;
    assert!(state.ignored_users.is_empty());

    backend
        .emit(BackendEvent::IgnoredUsersUpdated {
            user_ids: vec!["@muted:hs".to_owned()],
        })
        .await;
    let state = wait_for_state(&bridge.evt_rx, |s| {
        s.ignored_users == vec!["@muted:hs".to_owned()]
    })
    .await;
    assert_eq!(state.ignored_users, vec!["@muted:hs".to_owned()]);

    bridge.send(CoreCommand::Shutdown);
    let _ = actor.await;
}

#[tokio::test]
async fn slice9_attachment_save_audio_playback_and_permalinks() {
    let wav_bytes = build_test_wav_48k_mono();
    let clip = decode_chat_audio_attachment(&wav_bytes, Some("audio/wav")).expect("decode wav");
    assert_eq!(clip.frame_count(), 960);
    assert!(clip.duration_ms >= 15);

    let temp_dir = tempfile::tempdir().expect("tempdir");
    let save_path = temp_dir.path().join("exports").join("voice_note.wav");
    let (evt_tx, evt_rx) = flume::bounded(32);
    let mut host = DesktopMediaHost::new(evt_tx);

    let wav_arc: Arc<[u8]> = Arc::from(wav_bytes.into_boxed_slice());
    host.handle_save_attachment(
        save_path.clone(),
        "voice_note.wav".to_owned(),
        wav_arc.clone(),
    );
    let save_evt = evt_rx.recv_async().await.expect("AttachmentSaved");
    match save_evt {
        DesktopEvent::AttachmentSaved {
            filename,
            path_display,
        } => {
            assert_eq!(filename, "voice_note.wav");
            assert_eq!(path_display, save_path.display().to_string());
            assert_eq!(
                std::fs::read(&save_path).expect("read saved").len(),
                wav_arc.len()
            );
        }
        other => panic!("expected AttachmentSaved, got {other:?}"),
    }

    host.handle_play_audio_with_device(
        NullAudioDevice,
        "!r1:hs".to_owned(),
        "$audio1:hs".to_owned(),
        "voice_note.wav".to_owned(),
        "audio/wav".to_owned(),
        wav_arc,
    );

    let mut saw_progress = false;
    let mut saw_finished_ok = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while !saw_finished_ok {
        let remaining = deadline
            .checked_duration_since(tokio::time::Instant::now())
            .expect("timed out waiting for audio playback events");
        let ev = tokio::time::timeout(remaining, evt_rx.recv_async())
            .await
            .expect("audio event timeout")
            .expect("audio event channel closed");
        match ev {
            DesktopEvent::AudioPlaybackProgress { is_playing, .. } => {
                assert!(is_playing);
                saw_progress = true;
            }
            DesktopEvent::AudioPlaybackFinished { error, .. } => {
                assert!(error.is_none());
                saw_finished_ok = true;
            }
            _ => {}
        }
    }
    assert!(saw_progress);
    host.shutdown().await;

    // UI helpers: is_audio_attachment, build_matrix_permalink, extract_copyable_message_text.
    let audio_meta = AttachmentMeta {
        filename: "clip.ogg".to_owned(),
        mime_type: "audio/ogg".to_owned(),
        size_bytes: Some(1024),
        is_encrypted: false,
        width: None,
        height: None,
    };
    assert!(is_audio_attachment(&audio_meta));
    let image_meta = AttachmentMeta {
        filename: "photo.png".to_owned(),
        mime_type: "image/png".to_owned(),
        size_bytes: Some(2048),
        is_encrypted: false,
        width: Some(100),
        height: Some(100),
    };
    assert!(!is_audio_attachment(&image_meta));

    assert_eq!(
        build_matrix_permalink("!room_1:matrix.org", "$ev/1+2:matrix.org"),
        "https://matrix.to/#/%21room_1%3Amatrix.org/%24ev%2F1%2B2%3Amatrix.org"
    );

    let text_msg = make_text_event("$t1:hs", "!r1:hs", "@alice:hs", "hello world", 10);
    assert_eq!(
        extract_copyable_message_text(&text_msg).as_deref(),
        Some("hello world")
    );
    let sticker_msg = TimelineEventItem {
        payload: TimelinePayload::Sticker(StickerMeta {
            body: "wave".to_owned(),
            mxc_uri: "mxc://hs/s".to_owned(),
            mime_type: "image/png".to_owned(),
            width: None,
            height: None,
        }),
        ..text_msg.clone()
    };
    assert_eq!(
        extract_copyable_message_text(&sticker_msg).as_deref(),
        Some("wave")
    );
    let redacted_msg = TimelineEventItem {
        payload: TimelinePayload::Redacted,
        ..text_msg
    };
    assert_eq!(extract_copyable_message_text(&redacted_msg), None);
}
