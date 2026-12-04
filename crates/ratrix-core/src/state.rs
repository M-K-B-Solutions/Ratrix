//! Pure deterministic `AppState` container and synchronous reducers.
//!
//! Zero `async`, zero `tokio`, and zero `matrix-sdk` imports: every protocol,
//! timeline, thread, reaction, and SAS verification transition is unit-tested
//! directly with mock commands and `BackendEvent`s.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::{
    cache::{CacheSettings, CacheStats},
    domain::{
        AuthState, DeliveryState, E2eeBannerState, HomeserverAuthDiscovery, LayoutMode,
        PendingEdit, ReactionGroup, RecoveryState, ReplyPreview, RoomItem, RoomKind,
        RoomTimelineState, SpaceItem, StickerMeta, SyncLifecycle, SystemSettings, ThreadSummary,
        TimelineEventItem, TimelinePayload, VerificationSession, VerificationStage,
        SYNTHETIC_DM_SPACE_ID,
    },
    image_pack::{
        resolve_packs_for_room, validate_shortcode, ImagePack, ImagePackUsage, ResolvedRoomPacks,
    },
    markdown::render_safe_matrix_html,
    protocol::{BackendEffect, BackendEvent, CoreCommand, CoreEvent, ReduceOutcome},
    soundboard_pack::{
        resolve_soundboard_for_room, validate_soundboard_audio_mime, ResolvedRoomSoundboard,
        SoundboardPack, MAX_SOUNDBOARD_UPLOAD_BYTES,
    },
};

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
    pub sync: SyncLifecycle,
    pub e2ee: E2eeBannerState,
    pub session_verified: bool,
    #[serde(default)]
    pub recovery_state: RecoveryState,
    #[serde(default)]
    pub recovery_busy: bool,
    #[serde(default)]
    pub recovery_banner_dismissed: bool,
    pub spaces: Vec<SpaceItem>,
    pub rooms: Vec<RoomItem>,
    pub timelines: BTreeMap<String, RoomTimelineState>,
    pub room_image_packs: BTreeMap<String, BTreeMap<String, ImagePack>>,
    pub account_image_packs: BTreeMap<String, ImagePack>,
    pub account_pack_rooms: BTreeMap<String, BTreeSet<String>>,
    #[serde(default)]
    pub room_soundboards: BTreeMap<String, BTreeMap<String, SoundboardPack>>,
    #[serde(default)]
    pub account_soundboard_rooms: BTreeMap<String, BTreeSet<String>>,
    pub active_space_id: String,
    pub active_room_id: String,
    pub active_thread_root_id: Option<String>,
    pub active_reply_to_id: Option<String>,
    pub verification: Option<VerificationSession>,
    pub right_chat_drawer_open: bool,
    pub mic_muted: bool,
    pub deafened: bool,
    pub last_error: Option<String>,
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
            sync: SyncLifecycle::Offline,
            e2ee: E2eeBannerState::Offline,
            session_verified: false,
            recovery_state: RecoveryState::Unknown,
            recovery_busy: false,
            recovery_banner_dismissed: false,
            spaces: Vec::new(),
            rooms: Vec::new(),
            timelines: BTreeMap::new(),
            room_image_packs: BTreeMap::new(),
            account_image_packs: BTreeMap::new(),
            account_pack_rooms: BTreeMap::new(),
            room_soundboards: BTreeMap::new(),
            account_soundboard_rooms: BTreeMap::new(),
            active_space_id: String::new(),
            active_room_id: String::new(),
            active_thread_root_id: None,
            active_reply_to_id: None,
            verification: None,
            right_chat_drawer_open: true,
            mic_muted: false,
            deafened: false,
            last_error: None,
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
            },
        ];

        let mut timelines = BTreeMap::new();
        timelines.insert(
            "room-general".to_owned(),
            RoomTimelineState {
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
            },
        );

        Self {
            layout: LayoutMode::LayoutA,
            system: SystemSettings::default(),
            cache: CacheSettings::default(),
            cache_stats: CacheStats::default(),
            auth: AuthState::LoggedOut,
            auth_discovery: None,
            sync: SyncLifecycle::Offline,
            e2ee: E2eeBannerState::Offline,
            session_verified: false,
            recovery_state: RecoveryState::Unknown,
            recovery_busy: false,
            recovery_banner_dismissed: false,
            spaces,
            rooms,
            timelines,
            room_image_packs: BTreeMap::new(),
            account_image_packs: BTreeMap::new(),
            account_pack_rooms: BTreeMap::new(),
            room_soundboards: BTreeMap::new(),
            account_soundboard_rooms: BTreeMap::new(),
            active_space_id: "space-ratrix".to_owned(),
            active_room_id: "room-general".to_owned(),
            active_thread_root_id: None,
            active_reply_to_id: None,
            verification: None,
            right_chat_drawer_open: true,
            mic_muted: false,
            deafened: false,
            last_error: None,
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
        self.timelines.get(room_id)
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
            CoreCommand::SelectSpace(space_id) => {
                if self.active_space_id == space_id || !self.spaces.iter().any(|s| s.id == space_id)
                {
                    return ReduceOutcome::noop();
                }
                self.active_space_id = space_id.clone();
                self.active_thread_root_id = None;
                self.active_reply_to_id = None;
                if let Some(first_room) = self.rooms.iter().find(|r| r.space_id == space_id) {
                    self.active_room_id = first_room.id.clone();
                }
                self.recompute_e2ee_banner();
                ReduceOutcome::changed()
            }
            CoreCommand::SelectRoom(room_id) => {
                let Some(room_space_id) = self
                    .rooms
                    .iter()
                    .find(|r| r.id == room_id)
                    .map(|r| r.space_id.clone())
                else {
                    return ReduceOutcome::noop();
                };
                if self.active_room_id == room_id && self.active_space_id == room_space_id {
                    return ReduceOutcome::noop();
                }
                self.active_space_id = room_space_id;
                self.active_room_id = room_id.clone();
                self.active_thread_root_id = None;
                self.active_reply_to_id = None;
                if let Some(room) = self.rooms.iter_mut().find(|r| r.id == room_id) {
                    room.unread_count = 0;
                }
                self.recompute_e2ee_banner();
                ReduceOutcome::changed()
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
            CoreCommand::DiscoverHomeserverAuth { homeserver_input } => {
                self.auth = AuthState::Discovering {
                    homeserver_input: homeserver_input.clone(),
                };
                self.auth_discovery = None;
                self.last_error = None;
                self.recompute_e2ee_banner();
                ReduceOutcome::with_effect(
                    true,
                    BackendEffect::DiscoverHomeserverAuth { homeserver_input },
                )
            }
            CoreCommand::StartOAuthLogin {
                homeserver_input,
                store_dir,
                store_passphrase,
            } => {
                self.auth = AuthState::Authenticating {
                    homeserver_url: homeserver_input.clone(),
                    username: "Starting OAuth 2.0 browser flow...".to_owned(),
                };
                self.sync = SyncLifecycle::Connecting;
                self.last_error = None;
                self.recompute_e2ee_banner();
                ReduceOutcome::with_effect(
                    true,
                    BackendEffect::StartOAuthLogin {
                        homeserver_input,
                        store_dir,
                        store_passphrase,
                    },
                )
            }
            CoreCommand::CancelOAuthLogin => {
                self.auth = AuthState::LoggedOut;
                self.sync = SyncLifecycle::Offline;
                self.recompute_e2ee_banner();
                ReduceOutcome::with_effect(true, BackendEffect::CancelOAuthLogin)
            }
            CoreCommand::Login {
                homeserver_url,
                username,
                password,
                store_dir,
                store_passphrase,
            } => {
                self.auth = AuthState::Authenticating {
                    homeserver_url: homeserver_url.clone(),
                    username: username.clone(),
                };
                self.sync = SyncLifecycle::Connecting;
                self.last_error = None;
                self.recompute_e2ee_banner();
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
                self.auth = AuthState::Authenticating {
                    homeserver_url: String::new(),
                    username: "Restoring encrypted session...".to_owned(),
                };
                self.sync = SyncLifecycle::Connecting;
                self.last_error = None;
                self.recompute_e2ee_banner();
                ReduceOutcome::with_effect(
                    true,
                    BackendEffect::RestoreSession {
                        store_dir,
                        store_passphrase,
                    },
                )
            }
            CoreCommand::Logout => ReduceOutcome::with_effect(false, BackendEffect::Logout),
            CoreCommand::CreateSpace { name, topic } => {
                ReduceOutcome::with_effect(false, BackendEffect::CreateSpace { name, topic })
            }
            CoreCommand::CreateRoom {
                name,
                topic,
                parent_space_id,
                kind,
                encrypted,
                is_direct,
                invite_user_ids,
            } => ReduceOutcome::with_effect(
                false,
                BackendEffect::CreateRoom {
                    name,
                    topic,
                    parent_space_id,
                    kind,
                    encrypted,
                    is_direct,
                    invite_user_ids,
                },
            ),
            CoreCommand::JoinRoom { room_id } => {
                ReduceOutcome::with_effect(false, BackendEffect::JoinRoom { room_id })
            }
            CoreCommand::LeaveRoom { room_id } => {
                ReduceOutcome::with_effect(false, BackendEffect::LeaveRoom { room_id })
            }
            CoreCommand::PaginateBack { room_id, limit } => {
                let tl = self.timelines.entry(room_id.clone()).or_default();
                if tl.loading_back {
                    return ReduceOutcome::noop();
                }
                tl.loading_back = true;
                ReduceOutcome::with_effect(true, BackendEffect::PaginateBack { room_id, limit })
            }
            CoreCommand::SendMessage {
                room_id,
                client_txn_id,
                body,
                reply_to_event_id,
                thread_root_event_id,
            } => {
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
                    render_safe_matrix_html(&body, &resolved.emoticons)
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
                if self.active_room_id == room_id {
                    self.active_reply_to_id = None;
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
                let formatted_html = render_safe_matrix_html(&new_body, &resolved.emoticons);
                let inline_emotes: BTreeMap<String, String> = resolved
                    .emoticons
                    .into_iter()
                    .map(|(sc, r)| (sc, r.entry.mxc_uri))
                    .collect();
                let mut state_changed = false;
                if let Some(tl) = self.timelines.get_mut(&room_id) {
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
                let mut state_changed = false;
                if let Some(tl) = self.timelines.get_mut(&room_id) {
                    if let Some(target) =
                        tl.items.iter_mut().find(|i| i.event_id == target_event_id)
                    {
                        if own_user.as_deref() != Some(target.sender.as_str()) {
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
            } => ReduceOutcome::with_effect(
                false,
                BackendEffect::SendAttachment {
                    room_id,
                    filename,
                    mime_type,
                    bytes,
                    thread_root_event_id,
                },
            ),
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
                ReduceOutcome::with_effect(
                    true,
                    BackendEffect::SendSticker {
                        room_id,
                        client_txn_id,
                        body,
                        mxc_uri,
                        mime_type,
                        width,
                        height,
                        thread_root_event_id,
                    },
                )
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
                    self.room_image_packs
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
                if let Some(map) = self.room_image_packs.get_mut(&target_id) {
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
                self.last_error = None;
                ReduceOutcome::with_effect(true, BackendEffect::EnableRecovery { passphrase })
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
            CoreCommand::AcceptVerification { flow_id } => {
                ReduceOutcome::with_effect(false, BackendEffect::AcceptVerification { flow_id })
            }
            CoreCommand::ConfirmSas { flow_id } => {
                let mut changed = false;
                if let Some(ref mut ver) = self.verification {
                    if ver.flow_id == flow_id {
                        ver.stage = VerificationStage::ConfirmedWaitingPeer;
                        changed = true;
                    }
                }
                ReduceOutcome::with_effect(changed, BackendEffect::ConfirmSas { flow_id })
            }
            CoreCommand::MismatchSas { flow_id } => {
                ReduceOutcome::with_effect(false, BackendEffect::MismatchSas { flow_id })
            }
            CoreCommand::CancelVerification { flow_id } => {
                ReduceOutcome::with_effect(false, BackendEffect::CancelVerification { flow_id })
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
                ReduceOutcome {
                    state_changed: true,
                    effects: Vec::new(),
                    edge_events: vec![CoreEvent::OpenBrowserUrl {
                        url: authorization_url,
                    }],
                }
            }
            BackendEvent::OAuthCancelled => {
                self.auth = AuthState::LoggedOut;
                self.sync = SyncLifecycle::Offline;
                self.recompute_e2ee_banner();
                ReduceOutcome::changed()
            }
            BackendEvent::SessionEstablished(meta) => {
                self.session_verified = meta.cross_signing_ready && self.session_verified;
                self.auth = AuthState::LoggedIn(meta);
                self.auth_discovery = None;
                self.recovery_state = RecoveryState::Unknown;
                self.recovery_busy = false;
                self.recovery_banner_dismissed = false;
                self.spaces.clear();
                self.rooms.clear();
                self.timelines.clear();
                self.room_image_packs.clear();
                self.account_image_packs.clear();
                self.account_pack_rooms.clear();
                self.room_soundboards.clear();
                self.account_soundboard_rooms.clear();
                self.active_space_id.clear();
                self.active_room_id.clear();
                self.active_thread_root_id = None;
                self.active_reply_to_id = None;
                self.last_error = None;
                self.recompute_e2ee_banner();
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
                let mut preserved_stats = self.cache_stats;
                preserved_stats.private_disk_bytes_used = 0;
                preserved_stats.private_ram_bytes_used = 0;
                *self = Self::empty_logged_out();
                self.layout = preserved_layout;
                self.system = preserved_system;
                self.cache = preserved_cache;
                self.cache_stats = preserved_stats;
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
                self.recovery_busy = false;
                self.auth = AuthState::Failed {
                    homeserver_url,
                    username,
                    reason: reason.clone(),
                };
                self.sync = SyncLifecycle::Offline;
                self.session_verified = false;
                self.last_error = Some(reason.clone());
                self.recompute_e2ee_banner();
                ReduceOutcome {
                    state_changed: true,
                    effects: Vec::new(),
                    edge_events: vec![CoreEvent::ErrorOccurred {
                        scope: "auth".to_owned(),
                        message: reason,
                    }],
                }
            }
            BackendEvent::LoggedOut => {
                let preserved_layout = self.layout;
                let preserved_system = self.system;
                let preserved_cache = self.cache;
                let mut preserved_stats = self.cache_stats;
                preserved_stats.private_disk_bytes_used = 0;
                preserved_stats.private_ram_bytes_used = 0;
                *self = Self::empty_logged_out();
                self.layout = preserved_layout;
                self.system = preserved_system;
                self.cache = preserved_cache;
                self.cache_stats = preserved_stats;
                ReduceOutcome::changed()
            }
            BackendEvent::SyncLifecycleChanged(lifecycle) => {
                if self.sync == lifecycle {
                    return ReduceOutcome::noop();
                }
                self.sync = lifecycle;
                ReduceOutcome::changed()
            }
            BackendEvent::TopologyUpdated { spaces, mut rooms } => {
                // Partition rooms whose space_id does not belong to any explicit Space into the synthetic DM bucket.
                let known_space_ids: BTreeSet<&str> =
                    spaces.iter().map(|s| s.id.as_str()).collect();

                let mut unparented_ids = Vec::new();
                for room in &mut rooms {
                    if room.space_id.is_empty() || !known_space_ids.contains(room.space_id.as_str())
                    {
                        room.space_id = SYNTHETIC_DM_SPACE_ID.to_owned();
                        unparented_ids.push(room.id.clone());
                    }
                }

                let mut final_spaces = spaces;
                if !unparented_ids.is_empty() {
                    final_spaces.push(SpaceItem::synthetic_dm_bucket(unparented_ids));
                }

                if self.spaces == final_spaces && self.rooms == rooms {
                    return ReduceOutcome::noop();
                }

                self.spaces = final_spaces;
                self.rooms = rooms;

                // Ensure active_space_id and active_room_id remain valid.
                if !self.spaces.iter().any(|s| s.id == self.active_space_id) {
                    self.active_space_id = self
                        .spaces
                        .first()
                        .map(|s| s.id.clone())
                        .unwrap_or_default();
                }
                if !self.rooms.iter().any(|r| r.id == self.active_room_id) {
                    self.active_room_id = self
                        .rooms
                        .iter()
                        .find(|r| r.space_id == self.active_space_id)
                        .or_else(|| self.rooms.first())
                        .map(|r| r.id.clone())
                        .unwrap_or_default();
                }

                self.recompute_e2ee_banner();
                ReduceOutcome::changed()
            }
            BackendEvent::RoomEntered { room_id } => {
                let Some(room_space_id) = self
                    .rooms
                    .iter()
                    .find(|r| r.id == room_id)
                    .map(|r| r.space_id.clone())
                else {
                    return ReduceOutcome::noop();
                };
                if self.active_room_id == room_id && self.active_space_id == room_space_id {
                    return ReduceOutcome::noop();
                }
                self.active_space_id = room_space_id;
                self.active_room_id = room_id.clone();
                self.active_thread_root_id = None;
                self.active_reply_to_id = None;
                if let Some(room) = self.rooms.iter_mut().find(|r| r.id == room_id) {
                    room.unread_count = 0;
                }
                self.recompute_e2ee_banner();
                ReduceOutcome::changed()
            }
            BackendEvent::TimelineDiff {
                room_id,
                items,
                prepend_history,
                has_more_back,
            } => {
                let mut notifications = Vec::new();
                let own_user = self.auth.user_id().map(str::to_owned);
                let should_notify = self.system.desktop_notifications
                    && self.sync == SyncLifecycle::Syncing
                    && !prepend_history;

                if should_notify {
                    let room_name = self
                        .rooms
                        .iter()
                        .find(|r| r.id == room_id)
                        .map(|r| r.name.clone())
                        .unwrap_or_else(|| room_id.clone());

                    for item in &items {
                        let is_remote = own_user
                            .as_deref()
                            .is_none_or(|me| me != item.sender.as_str());
                        let already_present = self
                            .timelines
                            .get(&room_id)
                            .is_some_and(|tl| tl.items.iter().any(|e| e.event_id == item.event_id));
                        if is_remote && !already_present {
                            notifications.push(CoreEvent::DesktopNotification {
                                room_id: room_id.clone(),
                                room_name: room_name.clone(),
                                sender: item.sender.clone(),
                                summary: item.payload.short_snippet(),
                            });
                        }
                    }
                }

                let changed =
                    self.upsert_timeline_items(&room_id, items, prepend_history, has_more_back);

                ReduceOutcome {
                    state_changed: changed,
                    effects: Vec::new(),
                    edge_events: notifications,
                }
            }
            BackendEvent::MessageDelivered {
                room_id,
                client_txn_id,
                event_id,
            } => {
                let Some(tl) = self.timelines.get_mut(&room_id) else {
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
                let mut state_changed = false;
                if let Some(tl) = self.timelines.get_mut(&room_id) {
                    if let Some(item) = tl.items.iter_mut().find(|i| {
                        i.event_id == client_txn_id
                            || matches!(&i.delivery, DeliveryState::Sending { client_txn_id: txn } if *txn == client_txn_id)
                    }) {
                        item.delivery = DeliveryState::Failed {
                            error: error.clone(),
                        };
                        state_changed = true;
                    }
                }
                self.last_error = Some(error.clone());
                ReduceOutcome {
                    state_changed: true.max(state_changed),
                    effects: Vec::new(),
                    edge_events: vec![CoreEvent::ErrorOccurred {
                        scope: "send_message".to_owned(),
                        message: error,
                    }],
                }
            }
            BackendEvent::ReactionUpserted {
                room_id,
                target_event_id,
                sender,
                key,
            } => {
                let Some(tl) = self.timelines.get_mut(&room_id) else {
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
                let Some(tl) = self.timelines.get_mut(&room_id) else {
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
                let Some(tl) = self.timelines.get_mut(&room_id) else {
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
                let tl = self.timelines.entry(room_id).or_default();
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
            BackendEvent::VerificationUpdated(session) => {
                if matches!(session.stage, VerificationStage::Done) {
                    self.session_verified = true;
                    self.recompute_e2ee_banner();
                }
                self.verification = Some(session);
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
                if self.session_verified != verified {
                    self.session_verified = verified;
                    changed = true;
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
                let mut changed = self.recovery_busy;
                self.recovery_busy = false;
                if self.recovery_state != state {
                    self.recovery_state = state;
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
            BackendEvent::RecoveryCompleted { generated_key } => {
                let mut changed = self.recovery_busy || self.recovery_banner_dismissed;
                self.recovery_busy = false;
                self.recovery_banner_dismissed = false;
                if generated_key.is_some() && self.recovery_state != RecoveryState::Enabled {
                    self.recovery_state = RecoveryState::Enabled;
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
            BackendEvent::RoomImagePackUpdated {
                room_id,
                state_key,
                pack,
            } => {
                let changed = match pack {
                    Some(p) => {
                        let map = self.room_image_packs.entry(room_id).or_default();
                        if map.get(&state_key) == Some(&p) {
                            false
                        } else {
                            map.insert(state_key, p);
                            true
                        }
                    }
                    None => self
                        .room_image_packs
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
                            self.account_image_packs.insert(state_key, p);
                            true
                        }
                    }
                    None => self.account_image_packs.remove(&state_key).is_some(),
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
                        let map = self.room_soundboards.entry(room_id).or_default();
                        if map.get(&state_key) == Some(&p) {
                            false
                        } else {
                            map.insert(state_key, p);
                            true
                        }
                    }
                    None => self
                        .room_soundboards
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
            BackendEvent::Error { scope, message } => {
                if scope == "recovery" {
                    self.recovery_busy = false;
                }
                self.last_error = Some(message.clone());
                ReduceOutcome {
                    state_changed: true,
                    effects: Vec::new(),
                    edge_events: vec![CoreEvent::ErrorOccurred { scope, message }],
                }
            }
        }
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
        incoming
    }

    /// Looks up the best known display name for `sender` from room timeline items, DM peer metadata,
    /// or other rooms' cached timeline items.
    pub fn known_display_name_for_sender(&self, room_id: &str, sender: &str) -> Option<String> {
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
                let trimmed = room.name.trim();
                if !trimmed.is_empty() {
                    return Some(trimmed.to_owned());
                }
            }
        }
        self.timelines.values().find_map(|tl| {
            tl.items
                .iter()
                .rev()
                .find(|i| i.sender == sender && i.sender_display_name.is_some())
                .and_then(|i| i.sender_display_name.clone())
        })
    }

    fn upsert_timeline_items(
        &mut self,
        room_id: &str,
        incoming: Vec<TimelineEventItem>,
        prepend_history: bool,
        has_more_back: Option<bool>,
    ) -> bool {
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
        let tl = self.timelines.entry(room_id.to_owned()).or_default();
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

            let mut prepended = Vec::new();
            for mut item in incoming {
                Self::apply_pending_edit_if_any(&mut item, &mut tl.pending_edits);
                if let Some(existing) = tl.items.iter_mut().find(|e| e.event_id == item.event_id) {
                    let merged = Self::merge_timeline_item(existing, item);
                    if *existing != merged {
                        *existing = merged;
                        changed = true;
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
        }

        if changed {
            Self::backfill_sender_display_names(&mut tl.items, dm_peer_hint.as_ref());
            Self::rebuild_room_relations(&mut tl.items);
        }
        changed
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

#[cfg(test)]
mod tests {
    use std::{collections::BTreeMap, path::PathBuf, sync::Arc};

    use crate::{
        domain::{
            AttachmentMeta, AuthState, DeliveryState, E2eeBannerState, HomeserverAuthDiscovery,
            LayoutMode, RecoveryState, ReplyPreview, RoomItem, RoomKind, SasEmoji, SessionMeta,
            SpaceItem, SyncLifecycle, TimelineEventItem, TimelinePayload, VerificationSession,
            VerificationStage, SYNTHETIC_DM_SPACE_ID,
        },
        protocol::{BackendEffect, BackendEvent, CoreCommand, CoreEvent},
        soundboard_pack::{SoundboardClipEntry, SoundboardPack},
        state::AppState,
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
        assert!(!state.system.minimize_to_tray_on_close);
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
            },
        ];
        state.reduce_backend_event(BackendEvent::TopologyUpdated {
            spaces: spaces.clone(),
            rooms: rooms.clone(),
        });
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

        // 5. Switching back via SelectSpace onto unencrypted room immediately drops back to [E2EE: NONE]
        let to_plain_space = state.reduce_command(CoreCommand::SelectSpace(
            "!space-plain:localhost".to_owned(),
        ));
        assert!(to_plain_space.state_changed);
        assert_eq!(state.active_room_id, "!plain:localhost");
        assert_eq!(state.e2ee, E2eeBannerState::Unencrypted);

        // 6. Selecting encrypted space and then upgrading active room encryption via TopologyUpdated
        state.reduce_command(CoreCommand::SelectSpace("!space-sec:localhost".to_owned()));
        assert_eq!(state.e2ee, E2eeBannerState::Verified);

        let mut downgraded_rooms = rooms;
        downgraded_rooms[1].is_encrypted = false;
        state.reduce_backend_event(BackendEvent::TopologyUpdated {
            spaces,
            rooms: downgraded_rooms,
        });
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
            },
        ];

        let out = state.reduce_backend_event(BackendEvent::TopologyUpdated { spaces, rooms });
        assert!(out.state_changed);
        assert_eq!(state.spaces.len(), 2);
        assert_eq!(state.spaces[1].id, SYNTHETIC_DM_SPACE_ID);
        assert!(state.spaces[1].is_synthetic_dm_bucket);
        assert_eq!(state.active_space_id, "!space1:localhost");
        assert_eq!(state.active_room_id, "!general:localhost");

        // Selecting the DM room switches active_space_id to SYNTHETIC_DM_SPACE_ID and clears unread_count
        state.reduce_command(CoreCommand::SelectRoom("!dm_bob:localhost".to_owned()));
        assert_eq!(state.active_space_id, SYNTHETIC_DM_SPACE_ID);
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

        state.spaces = vec![SpaceItem {
            id: "sp1".to_owned(),
            name: "Space".to_owned(),
            code: "SP".to_owned(),
            child_room_ids: vec!["!r1:hs".to_owned(), "!r2:hs".to_owned()],
            is_synthetic_dm_bucket: false,
        }];
        state.rooms = vec![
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
            },
        ];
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
}
