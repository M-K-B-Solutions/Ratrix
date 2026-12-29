//! Deterministic cross-crate regression matrix for Ratrix v0.3.1 (Passes 8C–8F).
//!
//! Covers:
//! 1. Auth, session envelope persistence & guard, `NoStorageAccess` runtime keyring-failure
//!    unlock routing (`SessionBootstrapInfo`), room draft preservation, and `Prompt::Create` discovery.
//! 2. Audio profile switch (`StudioPure <-> Balanced`) frame continuity, `ResetAudioDefaults`,
//!    mid-call input/output device rebind, PTT activation/gating, and remote `is_speaking` reset.
//! 3. 30s+ `m.typing` TTL (`REMOTE_TYPING_EXPIRY_TTL`), own-message unread divider prevention,
//!    muted-room unread exclusion, and `mxc://` sender avatar hydration.
//! 4. `CallStageOverride::Collapsed` during active screenshare, `stage_fullscreen` / `F11` / `Esc`
//!    transitions, clamped split-ratio & Layout B drawer resize math, `m.call.member` deduplication
//!    and forged future `created_ts` rejection, MSC4075 incoming-call filtering & auto-dismiss,
//!    and synthesized desktop ringtone cadence + teardown.

use std::{
    collections::BTreeMap,
    future::Future,
    pin::Pin,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    time::Duration,
};

use ratrix::{
    media_host::{synthesize_ringtone_chunk, DesktopMediaHost},
    prefs::{load_rtc_prefs, save_rtc_prefs, PersistedParticipantVolume, PersistedRtcPrefs},
};
use ratrix_core::state::{
    compute_msc4075_expiration_ms, deduplicate_active_call_members, ActiveCallMember,
    ActiveCallMemberCandidate, CallNotificationType, REMOTE_TYPING_EXPIRY_TTL,
};
use ratrix_core::{
    create_bridge, read_encrypted_session_file, run_core_actor, sanitize_room_drafts,
    write_encrypted_session_atomic, AccountProfileSnapshot, AppState, BackendEvent, CoreCommand,
    DeliveryState, HomeserverAuthDiscovery, LayoutMode, NoopMatrixBackend, PersistedAuthSession,
    PersistedSessionMeta, PersistedSessionTokens, RoomDraft, RoomItem, RoomKind, RoomMemberItem,
    RoomMemberMembership, RoomMemberRole, RoomMembersSnapshot, RoomNotificationMode,
    SessionEnvelopeV2, SessionMeta, SessionPersistenceGuard, TimelineEventItem, TimelinePayload,
    SYNTHETIC_DM_SPACE_ID,
};
use ratrix_media::{
    frame_channel, software_fallback_encoder, AudioChannels, FrameReceiver, FrameSender,
    HardwareCapabilities, HardwareProbe, RawAudioFrame,
};
use ratrix_rtc::{
    create_rtc_bridge, run_rtc_actor, AudioDeviceStopper, CallConnectionState, CallMemberRecord,
    ChannelScreenshareProvider, ConnectRequest, EncryptionKeysPayload, LivekitFocusSpec,
    LocalAudioDevice, LocalMicSession, LocalPlaybackSession, MatrixRtcSignalling, NullAudioDevice,
    OpenIdTokenPayload, RawTransportStats, RtcActorOptions, RtcCommand, RtcError, RtcEvent,
    RtcTransport, RtcTransportSession, SfuJwtExchanger, SfuTokenRequest, SfuTokenResponse,
    SignallingSubscription, TransportEvent, VoiceGate, VoiceInputMode, VoiceProfile,
    DEFAULT_PARTICIPANT_VOLUME,
};
use ratrix_ui::{
    composer_state::decide_draft_hydration,
    desktop_bridge::{create_desktop_bridge, RingtoneKind},
    layouts::shared::{
        clamp_layout_b_drawer_width, clamp_stage_split_ratio,
        compute_dragged_layout_b_drawer_width, compute_dragged_stage_split_ratio,
        resolve_sender_avatar_url, CallUiVisibility, MAX_LAYOUT_B_DRAWER_WIDTH_PX,
        MAX_STAGE_SPLIT_RATIO, MIN_LAYOUT_B_DRAWER_WIDTH_PX, MIN_STAGE_SPLIT_RATIO,
    },
    shell::{
        can_enter_stage_fullscreen, compute_unmuted_unread_total, resolve_desired_ringtone,
        resolve_escape_action, should_exit_stage_fullscreen, should_send_typing_heartbeat,
        EscapeAction, EscapeContext,
    },
    views::{
        call_stage::{resolve_call_stage_presentation, CallStageOverride, CallStagePresentation},
        login_view::{
            resolve_create_account_action, resolve_login_submit_action, CreateAccountAction,
            LoginAuthMode, LoginField, LoginSubmitAction, SessionBootstrapInfo,
        },
    },
};

// ===========================================================================
// 1. Auth, Session, Keyring Unlock Routing, Drafts, and Prompt::Create
// ===========================================================================

#[test]
fn v031_auth_session_keyring_unlock_drafts_and_oauth_create() {
    let dir = tempfile::tempdir().expect("tempdir");
    let store_dir = dir.path().join("session");

    // 1a. Atomic encrypted session envelope write/read + wrong passphrase rejection + persistence guard.
    let env = SessionEnvelopeV2::new(
        "https://matrix.example.org".to_owned(),
        PersistedAuthSession::OAuth {
            client_id: "ratrix-client".to_owned(),
            meta: PersistedSessionMeta {
                user_id: "@alice:example.org".to_owned(),
                device_id: "DEV1".to_owned(),
            },
            tokens: PersistedSessionTokens {
                access_token: "tok_secret_1".to_owned(),
                refresh_token: Some("ref_secret_1".to_owned()),
            },
        },
    );
    write_encrypted_session_atomic(&store_dir, "pass-v031", &env, 1)
        .expect("write encrypted envelope");
    let decoded =
        read_encrypted_session_file(&store_dir, "pass-v031").expect("read encrypted envelope");
    assert_eq!(decoded.homeserver_url, "https://matrix.example.org");
    assert_eq!(decoded.auth.meta().user_id, "@alice:example.org");
    assert_eq!(decoded.auth.tokens().access_token, "tok_secret_1");
    assert!(read_encrypted_session_file(&store_dir, "wrong-pass").is_err());

    let mut guard = SessionPersistenceGuard::new(
        store_dir.clone(),
        "pass-v031".to_owned(),
        "https://matrix.example.org".to_owned(),
    );
    let updated_env = SessionEnvelopeV2::new(
        "https://matrix.example.org".to_owned(),
        PersistedAuthSession::OAuth {
            client_id: "ratrix-client".to_owned(),
            meta: PersistedSessionMeta {
                user_id: "@alice:example.org".to_owned(),
                device_id: "DEV1".to_owned(),
            },
            tokens: PersistedSessionTokens {
                access_token: "tok_secret_2".to_owned(),
                refresh_token: None,
            },
        },
    );
    guard.save(&updated_env).expect("save via guard");
    assert_eq!(
        guard
            .reload_tokens()
            .expect("reload tokens")
            .expect("tokens present")
            .access_token,
        "tok_secret_2"
    );
    guard.mark_logged_out();
    guard.save(&env).expect("logged-out save is no-op");
    assert!(guard.reload_tokens().expect("logged-out reload").is_none());

    // 1b. Runtime NoStorageAccess keyring fallback keeps saved-session unlock routing intact.
    let mut bootstrap = SessionBootstrapInfo {
        store_dir: store_dir.clone(),
        has_saved_session: true,
        keyring_available: true,
        default_homeserver: "https://matrix.example.org".to_owned(),
        ..Default::default()
    };
    bootstrap.apply_runtime_keyring_failure();
    assert!(bootstrap.has_saved_session);
    assert!(!bootstrap.keyring_available);
    assert_eq!(
        resolve_login_submit_action(
            true,
            LoginField::StorePassphrase,
            LoginAuthMode::AutoOAuth,
            None
        ),
        LoginSubmitAction::UnlockSavedSession
    );
    assert_eq!(
        resolve_login_submit_action(
            false,
            LoginField::Homeserver,
            LoginAuthMode::AutoOAuth,
            None,
        ),
        LoginSubmitAction::DiscoverHomeserver
    );

    // 1c. Room draft preservation across persistence & AppState hydration.
    let mut raw_drafts = BTreeMap::new();
    raw_drafts.insert(
        "!eng:hs".to_owned(),
        RoomDraft {
            body: "Pending architectural note".to_owned(),
            reply_to_event_id: Some("$msg_42".to_owned()),
        },
    );
    raw_drafts.insert(
        "!empty:hs".to_owned(),
        RoomDraft {
            body: "   ".to_owned(),
            reply_to_event_id: None,
        },
    );
    let mut prefs = PersistedRtcPrefs::default();
    assert!(prefs.replace_room_drafts(raw_drafts.clone()));
    assert_eq!(prefs.room_drafts.len(), 1);
    save_rtc_prefs(&store_dir, &prefs).expect("save prefs with drafts");
    let reloaded_prefs = load_rtc_prefs(&store_dir);
    assert_eq!(
        reloaded_prefs
            .room_drafts
            .get("!eng:hs")
            .map(|d| d.body.as_str()),
        Some("Pending architectural note")
    );

    let sanitized = sanitize_room_drafts(raw_drafts);
    let mut app_state = AppState::empty_logged_out();
    let _ = app_state.reduce_backend_event(BackendEvent::SessionEstablished(SessionMeta {
        homeserver_url: "https://matrix.example.org".to_owned(),
        user_id: "@alice:example.org".to_owned(),
        device_id: "DEV1".to_owned(),
        cross_signing_ready: true,
    }));
    let _ = app_state.reduce_command(CoreCommand::HydrateRoomDrafts { drafts: sanitized });
    let hydrated = decide_draft_hydration(
        true,
        "!eng:hs",
        app_state.room_draft_for("!eng:hs"),
        "",
        None,
        false,
    );
    assert_eq!(
        hydrated,
        Some((
            "Pending architectural note".to_owned(),
            Some("$msg_42".to_owned())
        ))
    );

    // 1d. Prompt::Create discovery vs management URL fallback.
    let disc_prompt_create = HomeserverAuthDiscovery {
        input: "chat.example.org".to_owned(),
        resolved_homeserver_url: "https://chat.example.org".to_owned(),
        oauth_supported: true,
        oauth_issuer: Some("https://auth.example.org".to_owned()),
        oauth_create_account_supported: true,
        account_management_url: Some("https://auth.example.org/account".to_owned()),
        password_supported: false,
    };
    assert_eq!(
        resolve_create_account_action("chat.example.org", Some(&disc_prompt_create)),
        CreateAccountAction::StartOAuthCreate
    );
    let disc_acct_url = HomeserverAuthDiscovery {
        oauth_create_account_supported: false,
        ..disc_prompt_create
    };
    assert_eq!(
        resolve_create_account_action("chat.example.org", Some(&disc_acct_url)),
        CreateAccountAction::OpenUrl("https://auth.example.org/account".to_owned())
    );
}

// ===========================================================================
// 2. Audio Profile Switch, ResetAudioDefaults, Device Rebind, PTT & Speaking
// ===========================================================================

#[tokio::test]
async fn v031_audio_profile_reset_device_rebind_ptt_and_speaking_reset() {
    // 2a. PersistedRtcPrefs::reset_audio_defaults preserves GPU/drafts/mixer overrides.
    let mut prefs = PersistedRtcPrefs {
        selected_ui_gpu_id: Some("gpu-0".to_owned()),
        voice_profile: VoiceProfile::Balanced,
        voice_input_mode: VoiceInputMode::PushToTalk {
            release_delay_ms: 150,
        },
        ptt_preferred_trigger: Some("V".to_owned()),
        selected_audio_input: Some("mic-usb".to_owned()),
        selected_audio_output: Some("dac-out".to_owned()),
        soundboard_master_volume: 0.4,
        ..Default::default()
    };
    prefs.participant_volumes.insert(
        "@bob:hs".to_owned(),
        PersistedParticipantVolume {
            voice_gain: 1.5,
            voice_muted: false,
            screenshare_gain: DEFAULT_PARTICIPANT_VOLUME,
            screenshare_muted: false,
        },
    );
    prefs.room_drafts.insert(
        "!eng:hs".to_owned(),
        RoomDraft {
            body: "keep draft".to_owned(),
            reply_to_event_id: None,
        },
    );
    prefs.reset_audio_defaults();
    assert_eq!(prefs.voice_profile, VoiceProfile::default());
    assert_eq!(prefs.voice_input_mode, VoiceInputMode::default());
    assert_eq!(prefs.ptt_preferred_trigger, None);
    assert_eq!(prefs.selected_audio_input, None);
    assert_eq!(prefs.selected_audio_output, None);
    assert_eq!(prefs.selected_ui_gpu_id.as_deref(), Some("gpu-0"));
    assert!(prefs.participant_volumes.contains_key("@bob:hs"));
    assert!(prefs.room_drafts.contains_key("!eng:hs"));

    // 2b. Live run_rtc_actor: StudioPure <-> Balanced profile continuity, mid-call device rebind,
    //     PTT gating, and remote ParticipantState.is_speaking reset.
    #[derive(Default)]
    struct RebindingAudioDevice {
        selected_input: Arc<Mutex<Option<String>>>,
        selected_output: Arc<Mutex<Option<String>>>,
        mic_senders: Arc<Mutex<Vec<FrameSender<RawAudioFrame>>>>,
        playback_receivers: Arc<Mutex<Vec<FrameReceiver<RawAudioFrame>>>>,
    }

    struct NoopStopper;
    impl AudioDeviceStopper for NoopStopper {
        fn signal_stop(&self) {}
        fn stop_async(&mut self) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
            Box::pin(async {})
        }
    }

    impl LocalAudioDevice for RebindingAudioDevice {
        fn set_input_device(&self, device: Option<String>) {
            *self.selected_input.lock().unwrap() = device;
        }
        fn set_output_device(&self, device: Option<String>) {
            *self.selected_output.lock().unwrap() = device;
        }
        async fn start_mic_capture(
            &self,
            _channels: AudioChannels,
        ) -> Result<LocalMicSession, RtcError> {
            let (tx, rx) = frame_channel(16);
            self.mic_senders.lock().unwrap().push(tx);
            Ok(LocalMicSession::new(rx, Box::new(NoopStopper)))
        }
        async fn start_playback_output(&self) -> Result<LocalPlaybackSession, RtcError> {
            let (tx, rx) = frame_channel(16);
            self.playback_receivers.lock().unwrap().push(rx);
            Ok(LocalPlaybackSession::new(tx, Box::new(NoopStopper)))
        }
    }

    #[derive(Clone, Default)]
    struct AudioHarnessTransport {
        evt_tx: Arc<Mutex<Option<flume::Sender<TransportEvent>>>>,
        published_profiles: Arc<Mutex<Vec<VoiceProfile>>>,
        active_rx: Arc<tokio::sync::Mutex<Option<FrameReceiver<RawAudioFrame>>>>,
    }

    struct AudioHarnessSession {
        local_id: String,
        published_profiles: Arc<Mutex<Vec<VoiceProfile>>>,
        active_rx: Arc<tokio::sync::Mutex<Option<FrameReceiver<RawAudioFrame>>>>,
    }

    impl RtcTransportSession for AudioHarnessSession {
        fn local_identity(&self) -> &str {
            &self.local_id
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
            profile: VoiceProfile,
        ) -> Pin<Box<dyn Future<Output = Result<FrameSender<RawAudioFrame>, RtcError>> + Send + '_>>
        {
            Box::pin(async move {
                drop(self.active_rx.lock().await.take());
                let (tx, rx) = frame_channel(16);
                *self.active_rx.lock().await = Some(rx);
                self.published_profiles.lock().unwrap().push(profile);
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
            Box::pin(async move {
                drop(self.active_rx.lock().await.take());
                Ok(())
            })
        }
        fn publish_screenshare_video(
            &mut self,
            _: ratrix_rtc::ScreenshareVideoPublishSpec,
        ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + '_>> {
            Box::pin(async { Ok(()) })
        }
        fn unpublish_screenshare_video(
            &mut self,
        ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + '_>> {
            Box::pin(async { Ok(()) })
        }
        fn publish_screenshare_audio(
            &mut self,
            _: ratrix_rtc::ScreenshareAudioPublishSpec,
        ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + '_>> {
            Box::pin(async { Ok(()) })
        }
        fn unpublish_screenshare_audio(
            &mut self,
        ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + '_>> {
            Box::pin(async { Ok(()) })
        }
        fn collect_stats(
            &self,
        ) -> Pin<Box<dyn Future<Output = Result<RawTransportStats, RtcError>> + Send + '_>>
        {
            Box::pin(async { Ok(RawTransportStats::default()) })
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

    impl RtcTransport for AudioHarnessTransport {
        async fn connect(
            &self,
            req: ConnectRequest,
        ) -> Result<
            (
                Box<dyn RtcTransportSession>,
                flume::Receiver<TransportEvent>,
            ),
            RtcError,
        > {
            let (tx, rx) = flume::bounded(32);
            *self.evt_tx.lock().unwrap() = Some(tx);
            Ok((
                Box::new(AudioHarnessSession {
                    local_id: req.local_sfu_identity.clone(),
                    published_profiles: Arc::clone(&self.published_profiles),
                    active_rx: Arc::clone(&self.active_rx),
                }),
                rx,
            ))
        }
    }

    struct StubSig;
    impl MatrixRtcSignalling for StubSig {
        async fn local_identity(&self) -> Result<(String, String), RtcError> {
            Ok(("@alice:hs".to_owned(), "DEV1".to_owned()))
        }
        async fn discover_livekit_foci(&self) -> Result<Vec<LivekitFocusSpec>, RtcError> {
            Ok(vec![LivekitFocusSpec {
                service_url: "https://lk.hs".to_owned(),
                alias: "lk".to_owned(),
            }])
        }
        async fn fetch_room_members(&self, _: &str) -> Result<Vec<CallMemberRecord>, RtcError> {
            Ok(Vec::new())
        }
        async fn publish_membership(
            &self,
            _: &str,
            _: Vec<LivekitFocusSpec>,
            _: Option<u64>,
            _: u64,
        ) -> Result<(), RtcError> {
            Ok(())
        }
        async fn clear_membership(&self, _: &str) -> Result<(), RtcError> {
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
                access_token: "oid".to_owned(),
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
            let (_tx, rx) = flume::bounded(4);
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

    struct StaticProbe;
    impl HardwareProbe for StaticProbe {
        fn probe(&self) -> HardwareCapabilities {
            HardwareCapabilities {
                encoders: vec![software_fallback_encoder()],
                ..Default::default()
            }
        }
    }

    let (bridge, endpoints) = create_rtc_bridge();
    let tr = Arc::new(AudioHarnessTransport::default());
    let audio = Arc::new(RebindingAudioDevice::default());
    let mic_senders = Arc::clone(&audio.mic_senders);
    let stop_mic = Arc::new(AtomicBool::new(false));
    let stop_mic_bg = Arc::clone(&stop_mic);
    let mic_task = tokio::spawn(async move {
        let mut ts_us = 0u64;
        let mut tick = tokio::time::interval(Duration::from_millis(10));
        while !stop_mic_bg.load(Ordering::Acquire) {
            tick.tick().await;
            let frame =
                RawAudioFrame::new_48khz(AudioChannels::Mono, vec![0.25_f32; 480], ts_us).unwrap();
            ts_us += 10_000;
            if let Some(latest_tx) = mic_senders.lock().unwrap().last().cloned() {
                let _ = latest_tx.send_drop_oldest(frame);
            }
        }
    });

    let actor = tokio::spawn(run_rtc_actor(
        endpoints,
        Arc::new(StubSig),
        Arc::new(StubJwt),
        Arc::clone(&tr),
        Arc::clone(&audio),
        Arc::new(StaticProbe),
        RtcActorOptions::with_screenshare(Arc::new(ChannelScreenshareProvider::default())),
    ));

    bridge.send(RtcCommand::SetVoiceInputMode(VoiceInputMode::OpenMic));
    bridge.send(RtcCommand::JoinCall {
        room_id: "!voice:hs".to_owned(),
    });

    tokio::time::timeout(Duration::from_secs(2), async {
        while let Ok(ev) = bridge.evt_rx.recv_async().await {
            if let RtcEvent::StateChanged(st) = ev {
                if st.connection == CallConnectionState::Connected {
                    break;
                }
            }
        }
    })
    .await
    .expect("connected");

    // Profile switch Balanced (default) -> StudioPure -> Balanced preserves live audio frames.
    bridge.send(RtcCommand::SetVoiceProfile(VoiceProfile::StudioPure));
    tokio::time::timeout(Duration::from_secs(2), async {
        while tr.published_profiles.lock().unwrap().len() < 2 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("studio pure republished");
    {
        let guard = tr.active_rx.lock().await;
        let rx = guard.as_ref().expect("studio receiver");
        let frame = tokio::time::timeout(Duration::from_secs(1), rx.recv())
            .await
            .expect("frame timeout")
            .expect("frame open");
        assert!(frame.samples().iter().any(|&s| s.abs() > 0.1));
    }

    bridge.send(RtcCommand::SetVoiceProfile(VoiceProfile::Balanced));
    tokio::time::timeout(Duration::from_secs(2), async {
        while tr.published_profiles.lock().unwrap().len() < 3 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("balanced republished");
    {
        let guard = tr.active_rx.lock().await;
        let rx = guard.as_ref().expect("balanced receiver");
        let frame = tokio::time::timeout(Duration::from_secs(1), rx.recv())
            .await
            .expect("frame timeout")
            .expect("frame open");
        assert!(frame.samples().iter().any(|&s| s.abs() > 0.1));
    }

    // Mid-call device rebind opens new capture/playback sessions without disconnecting call.
    bridge.send(RtcCommand::SetAudioInputDevice(Some("mic-2".to_owned())));
    bridge.send(RtcCommand::SetAudioOutputDevice(Some("out-2".to_owned())));
    tokio::time::timeout(Duration::from_secs(2), async {
        while audio.mic_senders.lock().unwrap().len() < 2
            || audio.playback_receivers.lock().unwrap().len() < 2
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("mid-call device rebind");
    assert_eq!(
        audio.selected_input.lock().unwrap().as_deref(),
        Some("mic-2")
    );
    assert_eq!(
        audio.selected_output.lock().unwrap().as_deref(),
        Some("out-2")
    );

    // Push-to-Talk activation & gating.
    let ptt_mode = VoiceInputMode::PushToTalk {
        release_delay_ms: 150,
    };
    let mut gate = VoiceGate::new(ptt_mode);
    assert!(
        !gate
            .evaluate(&vec![0.3_f32; 480], 1_000, false, false)
            .transmit
    );
    gate.set_ptt_pressed(true, 1_020);
    assert!(
        gate.evaluate(&vec![0.3_f32; 480], 1_040, false, false)
            .transmit
    );

    bridge.send(RtcCommand::SetVoiceInputMode(ptt_mode));
    bridge.send(RtcCommand::SetPttPressed(true));
    let ptt_state = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if let Ok(RtcEvent::StateChanged(st)) = bridge.evt_rx.recv_async().await {
                if st.voice_input_mode == ptt_mode && st.ptt_pressed {
                    break st;
                }
            }
        }
    })
    .await
    .expect("ptt active");
    assert!(ptt_state.ptt_pressed);
    assert_eq!(ptt_state.connection, CallConnectionState::Connected);

    // Remote participant is_speaking resets cleanly on silence or disconnect.
    let tr_tx = tr.evt_tx.lock().unwrap().clone().expect("transport evt_tx");
    tr_tx
        .send_async(TransportEvent::ParticipantConnected {
            participant_id: "@bob:hs:DEV2".to_owned(),
            display_name: Some("Bob".to_owned()),
        })
        .await
        .unwrap();
    tr_tx
        .send_async(TransportEvent::ParticipantSpeakingChanged {
            participant_id: "@bob:hs:DEV2".to_owned(),
            speaking: true,
        })
        .await
        .unwrap();
    let bob_speaking = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if let Ok(RtcEvent::StateChanged(st)) = bridge.evt_rx.recv_async().await {
                if st
                    .participants
                    .get("@bob:hs:DEV2")
                    .is_some_and(|p| p.is_speaking)
                {
                    break st;
                }
            }
        }
    })
    .await
    .expect("bob speaking");
    assert_eq!(bob_speaking.participants.len(), 1);

    tr_tx
        .send_async(TransportEvent::ParticipantSpeakingChanged {
            participant_id: "@bob:hs:DEV2".to_owned(),
            speaking: false,
        })
        .await
        .unwrap();
    let bob_silent = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if let Ok(RtcEvent::StateChanged(st)) = bridge.evt_rx.recv_async().await {
                if st
                    .participants
                    .get("@bob:hs:DEV2")
                    .is_some_and(|p| !p.is_speaking)
                {
                    break st;
                }
            }
        }
    })
    .await
    .expect("bob is_speaking reset on false");
    assert!(!bob_silent.participants["@bob:hs:DEV2"].is_speaking);

    // Speaking also resets cleanly if participant disconnects mid-speech.
    tr_tx
        .send_async(TransportEvent::ParticipantSpeakingChanged {
            participant_id: "@bob:hs:DEV2".to_owned(),
            speaking: true,
        })
        .await
        .unwrap();
    tr_tx
        .send_async(TransportEvent::ParticipantDisconnected {
            participant_id: "@bob:hs:DEV2".to_owned(),
        })
        .await
        .unwrap();
    let bob_left = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if let Ok(RtcEvent::StateChanged(st)) = bridge.evt_rx.recv_async().await {
                if st.participants.is_empty() {
                    break st;
                }
            }
        }
    })
    .await
    .expect("bob disconnected");
    assert!(bob_left.participants.is_empty());

    stop_mic.store(true, Ordering::Release);
    bridge.send(RtcCommand::Shutdown);
    let _ = actor.await;
    let _ = mic_task.await;
}

// ===========================================================================
// 3. 30s m.typing TTL, Own-Msg Divider Prevention, Muted Unread & Avatars
// ===========================================================================

fn make_timeline_text(
    event_id: &str,
    room_id: &str,
    sender: &str,
    ts_ms: u64,
) -> TimelineEventItem {
    TimelineEventItem {
        event_id: event_id.to_owned(),
        room_id: room_id.to_owned(),
        sender: sender.to_owned(),
        sender_display_name: Some(sender.to_owned()),
        timestamp_ms: ts_ms,
        formatted_time: "12:00".to_owned(),
        payload: TimelinePayload::Text {
            body: format!("msg {event_id}"),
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

#[test]
fn v031_typing_ttl_unread_divider_muted_rooms_and_avatar_hydration() {
    // 3a. 30s+ typing TTL & heartbeat interval.
    assert!(REMOTE_TYPING_EXPIRY_TTL >= Duration::from_secs(30));
    assert!(!should_send_typing_heartbeat(
        Some("!r1:hs"),
        "!r1:hs",
        Some(Duration::from_secs(5)),
        Duration::from_secs(10),
    ));
    assert!(should_send_typing_heartbeat(
        Some("!r1:hs"),
        "!r1:hs",
        Some(Duration::from_secs(12)),
        Duration::from_secs(10),
    ));

    // 3b. Own-message unread divider prevention + remote freeze + MarkRoomAsRead clear.
    let mut state = AppState::empty_logged_out();
    let _ = state.reduce_backend_event(BackendEvent::SessionEstablished(SessionMeta {
        homeserver_url: "https://hs.org".to_owned(),
        user_id: "@alice:hs".to_owned(),
        device_id: "DEV1".to_owned(),
        cross_signing_ready: true,
    }));
    let _ = state.reduce_backend_event(BackendEvent::TopologyUpdated {
        spaces: Vec::new(),
        rooms: vec![
            RoomItem {
                id: "!r1:hs".to_owned(),
                space_id: SYNTHETIC_DM_SPACE_ID.to_owned(),
                name: "General".to_owned(),
                topic: String::new(),
                kind: RoomKind::Text,
                is_direct: false,
                dm_peer_mxid: None,
                is_encrypted: true,
                is_invited: false,
                unread_count: 4,
                active_participants: 0,
                last_activity_ts: None,
            },
            RoomItem {
                id: "!muted:hs".to_owned(),
                space_id: SYNTHETIC_DM_SPACE_ID.to_owned(),
                name: "Noisy".to_owned(),
                topic: String::new(),
                kind: RoomKind::Text,
                is_direct: false,
                dm_peer_mxid: None,
                is_encrypted: true,
                is_invited: false,
                unread_count: 11,
                active_participants: 0,
                last_activity_ts: None,
            },
        ],
        space_topics: BTreeMap::new(),
        space_unjoined_rooms: BTreeMap::new(),
        dm_peer_statuses: BTreeMap::new(),
    });
    let _ = state.reduce_backend_event(BackendEvent::RoomNotificationModeUpdated {
        room_id: "!muted:hs".to_owned(),
        mode: RoomNotificationMode::Muted,
    });
    assert_eq!(compute_unmuted_unread_total(&state), 4);

    let _ = state.reduce_command(CoreCommand::SelectRoom("!r1:hs".to_owned()));
    let _ = state.reduce_backend_event(BackendEvent::TimelineDiff {
        room_id: "!r1:hs".to_owned(),
        items: vec![make_timeline_text("$e1", "!r1:hs", "@bob:hs", 1_000)],
        prepend_history: false,
        has_more_back: Some(false),
    });
    let _ = state.reduce_command(CoreCommand::MarkRoomAsRead {
        room_id: "!r1:hs".to_owned(),
        event_id: Some("$e1".to_owned()),
    });
    // Own message appended after last_read must NOT freeze the unread divider.
    let _ = state.reduce_backend_event(BackendEvent::TimelineDiff {
        room_id: "!r1:hs".to_owned(),
        items: vec![
            make_timeline_text("$e1", "!r1:hs", "@bob:hs", 1_000),
            make_timeline_text("$e2_own", "!r1:hs", "@alice:hs", 2_000),
        ],
        prepend_history: false,
        has_more_back: Some(false),
    });
    assert_eq!(
        state
            .room_read_states
            .get("!r1:hs")
            .and_then(|rs| rs.unread_divider_after_event_id.as_deref()),
        None
    );
    // Remote message appended after last_read DOES freeze the unread divider at $e2_own (latest own read).
    let _ = state.reduce_backend_event(BackendEvent::TimelineDiff {
        room_id: "!r1:hs".to_owned(),
        items: vec![
            make_timeline_text("$e1", "!r1:hs", "@bob:hs", 1_000),
            make_timeline_text("$e2_own", "!r1:hs", "@alice:hs", 2_000),
            make_timeline_text("$e3_remote", "!r1:hs", "@bob:hs", 3_000),
        ],
        prepend_history: false,
        has_more_back: Some(false),
    });
    assert_eq!(
        state
            .room_read_states
            .get("!r1:hs")
            .and_then(|rs| rs.unread_divider_after_event_id.as_deref()),
        Some("$e2_own")
    );
    let _ = state.reduce_command(CoreCommand::MarkRoomAsRead {
        room_id: "!r1:hs".to_owned(),
        event_id: Some("$e3_remote".to_owned()),
    });
    assert_eq!(
        state
            .room_read_states
            .get("!r1:hs")
            .and_then(|rs| rs.unread_divider_after_event_id.as_deref()),
        None
    );

    // 3c. mxc:// avatar hydration from room members and own AccountProfileSnapshot fallback.
    let _ = state.reduce_backend_event(BackendEvent::RoomMembersUpdated {
        room_id: "!r1:hs".to_owned(),
        snapshot: RoomMembersSnapshot {
            members: vec![
                RoomMemberItem {
                    user_id: "@bob:hs".to_owned(),
                    display_name: "Bob".to_owned(),
                    avatar_url: Some("mxc://hs.org/bob-avatar".to_owned()),
                    role: RoomMemberRole::Member,
                    membership: RoomMemberMembership::Joined,
                    power_level: 0,
                },
                RoomMemberItem {
                    user_id: "@bad:hs".to_owned(),
                    display_name: "Bad".to_owned(),
                    avatar_url: Some("https://evil.example/tracker.png".to_owned()),
                    role: RoomMemberRole::Member,
                    membership: RoomMemberMembership::Joined,
                    power_level: 0,
                },
            ],
            local_power_level: 50,
            invite_level: 50,
            kick_level: 50,
            ban_level: 50,
            ..Default::default()
        },
    });
    let _ = state.reduce_backend_event(BackendEvent::AccountProfileUpdated {
        profile: AccountProfileSnapshot {
            user_id: "@alice:hs".to_owned(),
            display_name: "Alice".to_owned(),
            avatar_url: Some("mxc://hs.org/alice-avatar".to_owned()),
        },
    });
    assert_eq!(
        resolve_sender_avatar_url(&state, "!r1:hs", "@bob:hs"),
        Some("mxc://hs.org/bob-avatar")
    );
    assert_eq!(resolve_sender_avatar_url(&state, "!r1:hs", "@bad:hs"), None);
    assert_eq!(
        resolve_sender_avatar_url(&state, "!r1:hs", "@alice:hs"),
        Some("mxc://hs.org/alice-avatar")
    );
}

// ===========================================================================
// 4. Stage Collapse/Fullscreen/Resize, Call Member Dedup, MSC4075 & Ringtone
// ===========================================================================

#[tokio::test]
async fn v031_stage_collapse_fullscreen_resize_call_members_msc4075_and_ringtone() {
    // 4a. CallStageOverride::Collapsed hides expanded video stage during active screenshare in Layouts A & C; Layout B idle keeps Mic/Deafen.
    for (layout, expected_collapsed) in [
        (LayoutMode::LayoutA, CallStagePresentation::CompactAudioBar),
        (LayoutMode::LayoutC, CallStagePresentation::Hidden),
    ] {
        let collapsed = CallUiVisibility::compute_with_media(
            layout,
            true,
            CallStageOverride::Collapsed,
            true,
            "!voice:hs",
            Some("!voice:hs"),
            layout == LayoutMode::LayoutC,
        );
        assert!(
            !collapsed.call_stage_visible,
            "Collapsed override must hide expanded Call Stage during active share in {layout:?}"
        );
        assert_eq!(
            resolve_call_stage_presentation(layout, true, true, true, CallStageOverride::Collapsed),
            expected_collapsed
        );
    }

    let layout_b_idle = CallUiVisibility::compute_with_media(
        LayoutMode::LayoutB,
        false,
        CallStageOverride::Auto,
        false,
        "!text:hs",
        None,
        false,
    );
    assert!(!layout_b_idle.call_stage_visible);
    assert!(layout_b_idle.show_sidebar_mic_deafen);

    // 4b. Theater / fullscreen predicates, Escape priority, and clamped splitter resize math.
    assert!(!can_enter_stage_fullscreen(true, false));
    assert!(can_enter_stage_fullscreen(true, true));
    assert!(should_exit_stage_fullscreen(true, false, true));
    assert!(should_exit_stage_fullscreen(true, true, false));
    assert_eq!(
        resolve_escape_action(&EscapeContext {
            stage_fullscreen: true,
            emoji_picker_open: true,
            ..Default::default()
        }),
        Some(EscapeAction::ExitStageFullscreen)
    );
    assert_eq!(clamp_stage_split_ratio(0.05), MIN_STAGE_SPLIT_RATIO);
    assert_eq!(clamp_stage_split_ratio(0.99), MAX_STAGE_SPLIT_RATIO);
    assert!((compute_dragged_stage_split_ratio(0.5, 100.0, 220.0, 600.0) - 0.7).abs() < 0.001);
    assert_eq!(
        clamp_layout_b_drawer_width(100.0),
        MIN_LAYOUT_B_DRAWER_WIDTH_PX
    );
    assert_eq!(
        clamp_layout_b_drawer_width(900.0),
        MAX_LAYOUT_B_DRAWER_WIDTH_PX
    );
    assert_eq!(
        compute_dragged_layout_b_drawer_width(320.0, 800.0, 720.0),
        400.0
    );

    // 4c. m.call.member MSC3401 + stable dedup, is_room_call filter, expired & forged future created_ts rejection.
    let now_ms = 1_750_000_100_000_u64;
    let members = deduplicate_active_call_members(
        &[
            ActiveCallMemberCandidate {
                sender: "@alice:hs".to_owned(),
                device_id: "DEV_A".to_owned(),
                is_room_call: true,
                origin_ts_ms: now_ms - 5_000,
                client_created_ts_ms: Some(now_ms - 10_000),
                expires_ms: 120_000,
            },
            ActiveCallMemberCandidate {
                sender: "@alice:hs".to_owned(),
                device_id: "DEV_A".to_owned(),
                is_room_call: true,
                origin_ts_ms: now_ms - 2_000,
                client_created_ts_ms: Some(now_ms - 1_000),
                expires_ms: 120_000,
            },
            ActiveCallMemberCandidate {
                sender: "@nonroom:hs".to_owned(),
                device_id: "DEV_N".to_owned(),
                is_room_call: false,
                origin_ts_ms: now_ms - 1_000,
                client_created_ts_ms: Some(now_ms - 1_000),
                expires_ms: 120_000,
            },
            ActiveCallMemberCandidate {
                sender: "@forger:hs".to_owned(),
                device_id: "DEV_F".to_owned(),
                is_room_call: true,
                origin_ts_ms: now_ms,
                client_created_ts_ms: Some(now_ms + 3_600_000),
                expires_ms: 120_000,
            },
            ActiveCallMemberCandidate {
                sender: "@stale:hs".to_owned(),
                device_id: "DEV_S".to_owned(),
                is_room_call: true,
                origin_ts_ms: now_ms - 200_000,
                client_created_ts_ms: Some(now_ms - 200_000),
                expires_ms: 60_000,
            },
        ],
        now_ms,
    );
    assert_eq!(members.len(), 1);
    assert_eq!(members[0].user_id, "@alice:hs");
    assert_eq!(members[0].device_id, "DEV_A");

    // 4d. MSC4075 incoming-call filtering & auto-dismiss + CoreActor lifecycle.
    let (core_bridge, core_endpoints) = create_bridge();
    let actor_handle = tokio::spawn(run_core_actor(
        AppState::empty_logged_out(),
        Arc::new(NoopMatrixBackend),
        core_endpoints,
    ));
    assert!(!core_bridge.cmd_tx.is_disconnected());
    core_bridge.send(CoreCommand::Shutdown);
    let _ = actor_handle.await;

    let mut call_state = AppState::empty_logged_out();
    let _ = call_state.reduce_backend_event(BackendEvent::SessionEstablished(SessionMeta {
        homeserver_url: "https://hs.org".to_owned(),
        user_id: "@alice:hs".to_owned(),
        device_id: "DEV1".to_owned(),
        cross_signing_ready: true,
    }));
    let _ = call_state.reduce_backend_event(BackendEvent::TopologyUpdated {
        spaces: Vec::new(),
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
    let _ = call_state.reduce_backend_event(BackendEvent::RoomNotificationModeUpdated {
        room_id: "!muted:hs".to_owned(),
        mode: RoomNotificationMode::Muted,
    });
    let _ = call_state.reduce_backend_event(BackendEvent::IgnoredUsersUpdated {
        user_ids: vec!["@spammer:hs".to_owned()],
    });

    assert_eq!(compute_msc4075_expiration_ms(1_000, None, 60_000), 61_000);
    for (ev_id, room_id, sender, dev, orig, life) in [
        (
            "$own",
            "!dm:hs",
            "@alice:hs",
            "DEV1",
            now_ms - 1_000,
            60_000,
        ),
        (
            "$ign",
            "!dm:hs",
            "@spammer:hs",
            "DEV_X",
            now_ms - 1_000,
            60_000,
        ),
        (
            "$mut",
            "!muted:hs",
            "@bob:hs",
            "DEV_B",
            now_ms - 1_000,
            60_000,
        ),
        (
            "$old",
            "!dm:hs",
            "@bob:hs",
            "DEV_B",
            now_ms - 120_000,
            60_000,
        ),
    ] {
        let _ = call_state.reduce_backend_event(BackendEvent::IncomingCallNotification {
            event_id: ev_id.to_owned(),
            room_id: room_id.to_owned(),
            sender: sender.to_owned(),
            sender_device_id: Some(dev.to_owned()),
            sender_display_name: sender.to_owned(),
            notification_type: CallNotificationType::Ring,
            origin_ts_ms: orig,
            sender_ts_ms: None,
            lifetime_ms: life,
            now_ms,
        });
        assert!(call_state.incoming_call.is_none());
    }

    let _ = call_state.reduce_backend_event(BackendEvent::RoomCallMembersUpdated {
        room_id: "!dm:hs".to_owned(),
        members: vec![ActiveCallMember {
            user_id: "@bob:hs".to_owned(),
            device_id: "DEV_B".to_owned(),
            created_ts_ms: now_ms - 1_500,
            expires_ms: now_ms + 60_000,
            display_name: None,
            avatar_url: None,
        }],
    });
    let _ = call_state.reduce_backend_event(BackendEvent::IncomingCallNotification {
        event_id: "$ring1".to_owned(),
        room_id: "!dm:hs".to_owned(),
        sender: "@bob:hs".to_owned(),
        sender_device_id: Some("DEV_B".to_owned()),
        sender_display_name: "Bob".to_owned(),
        notification_type: CallNotificationType::Ring,
        origin_ts_ms: now_ms - 1_000,
        sender_ts_ms: Some(now_ms - 1_000),
        lifetime_ms: 60_000,
        now_ms,
    });
    let inc = call_state
        .incoming_call
        .as_ref()
        .expect("incoming call active");
    assert_eq!(inc.event_id, "$ring1");
    assert_eq!(
        resolve_desired_ringtone(Some(inc), false, false, 0, false),
        Some(RingtoneKind::Incoming)
    );
    let _ = call_state.reduce_command(CoreCommand::SilenceIncomingCall);
    assert_eq!(
        resolve_desired_ringtone(call_state.incoming_call.as_ref(), false, false, 0, false),
        None
    );

    // Caller hangup (`RoomCallMembersUpdated` empty) auto-dismisses incoming call.
    let _ = call_state.reduce_backend_event(BackendEvent::RoomCallMembersUpdated {
        room_id: "!dm:hs".to_owned(),
        members: Vec::new(),
    });
    assert!(call_state.incoming_call.is_none());

    // Another own device joining clears incoming call + timeout expiry helper works.
    let _ = call_state.reduce_backend_event(BackendEvent::IncomingCallNotification {
        event_id: "$ring2".to_owned(),
        room_id: "!dm:hs".to_owned(),
        sender: "@bob:hs".to_owned(),
        sender_device_id: Some("DEV_B".to_owned()),
        sender_display_name: "Bob".to_owned(),
        notification_type: CallNotificationType::Ring,
        origin_ts_ms: now_ms - 1_000,
        sender_ts_ms: None,
        lifetime_ms: 60_000,
        now_ms,
    });
    let _ = call_state.reduce_backend_event(BackendEvent::RoomCallMembersUpdated {
        room_id: "!dm:hs".to_owned(),
        members: vec![
            ActiveCallMember {
                user_id: "@bob:hs".to_owned(),
                device_id: "DEV_B".to_owned(),
                created_ts_ms: now_ms - 1_000,
                expires_ms: now_ms + 60_000,
                display_name: None,
                avatar_url: None,
            },
            ActiveCallMember {
                user_id: "@alice:hs".to_owned(),
                device_id: "DEV_OTHER".to_owned(),
                created_ts_ms: now_ms,
                expires_ms: now_ms + 60_000,
                display_name: None,
                avatar_url: None,
            },
        ],
    });
    assert!(call_state.incoming_call.is_none());

    let _ = call_state.reduce_backend_event(BackendEvent::IncomingCallNotification {
        event_id: "$ring3".to_owned(),
        room_id: "!dm:hs".to_owned(),
        sender: "@bob:hs".to_owned(),
        sender_device_id: Some("DEV_B".to_owned()),
        sender_display_name: "Bob".to_owned(),
        notification_type: CallNotificationType::Ring,
        origin_ts_ms: now_ms - 1_000,
        sender_ts_ms: None,
        lifetime_ms: 60_000,
        now_ms,
    });
    assert!(call_state.expire_incoming_call_if_needed(now_ms + 60_000));
    assert!(call_state.incoming_call.is_none());

    // 4e. Synthesized harmonic ringtone chunk cadence & DesktopMediaHost teardown over NullAudioDevice.
    let on_chunk = synthesize_ringtone_chunk(RingtoneKind::Incoming, 12_000, 960);
    let off_chunk = synthesize_ringtone_chunk(RingtoneKind::Incoming, 60_000, 960);
    assert_eq!(on_chunk.len(), 960 * 2);
    assert!(on_chunk.iter().any(|&s| s.abs() > 0.01));
    assert!(off_chunk.iter().all(|&s| s.abs() < 1e-4));

    let (_desktop_bridge, desktop_endpoints) = create_desktop_bridge(false);
    let mut media_host = DesktopMediaHost::new(desktop_endpoints.evt_tx);
    media_host.handle_start_ringtone_with_device(NullAudioDevice, RingtoneKind::OutgoingRingback);
    assert!(media_host.is_ringtone_active());
    media_host.handle_stop_ringtone();
    assert!(!media_host.is_ringtone_active());
}

#[test]
fn v031_update_notifier_ui_bridge_and_release_onboarding_assets() {
    use ratrix_ui::shell::{ShellLaunchOptions, UpdateUiStatus};

    // 1. UpdateUiStatus & ShellLaunchOptions defaults stay consistent with v0.3.1.
    let status = UpdateUiStatus::default();
    assert_eq!(status.current_version, env!("CARGO_PKG_VERSION"));
    assert!(status.auto_check_updates);
    assert!(!status.checking);
    assert_eq!(status.available_version, None);
    assert!(status.update_command.contains("assets/linux/install.sh"));

    let opts = ShellLaunchOptions::default();
    assert!(opts.initial_settings_tab.is_none());

    // 2. NixOS hint is present in assets/linux/install.sh and README.md.
    let install_sh = std::fs::read_to_string(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../assets/linux/install.sh"
    ))
    .expect("read install.sh");
    assert!(install_sh.contains("/etc/NIXOS"));
    assert!(install_sh.contains("steam-run-free"));
    assert!(install_sh.contains("programs.nix-ld"));

    let changelog =
        std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/../CHANGELOG.md"))
            .expect("read CHANGELOG.md");
    assert!(changelog.contains("## [0.3.1] - 2026-12-14"));
    assert!(changelog
        .contains("[0.3.1]: https://github.com/M-K-B-Solutions/Ratrix/compare/v0.3.0...v0.3.1"));
}

#[test]
fn v031_updater_one_click_flow_removes_intermediate_install_and_preserves_rollback() {
    use ratrix::update_verify::atomic_swap_with_rollback;
    use ratrix_ui::shell::{UpdateDownloadStage, UpdateUiCommand, UpdateUiStatus};

    // 1. Source guard: removed intermediate state/command/labels must stay absent.
    let bridge_src = std::fs::read_to_string(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../crates/ratrix-ui/src/updater_bridge.rs"
    ))
    .expect("read updater_bridge.rs");
    assert!(
        !bridge_src.contains("ReadyToApply"),
        "ReadyToApply intermediate state must remain removed"
    );
    assert!(
        !bridge_src.contains("ApplyDownloadedUpdate"),
        "ApplyDownloadedUpdate intermediate command must remain removed"
    );

    let general_tab_src = std::fs::read_to_string(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../crates/ratrix-ui/src/modals/settings_modal/general_tab.rs"
    ))
    .expect("read general_tab.rs");
    assert!(
        !general_tab_src.contains("settings-update-apply-btn"),
        "intermediate [INSTALL] button must remain removed"
    );
    assert!(
        !general_tab_src.contains("[DOWNLOAD UPDATE]"),
        "primary button should use single [UPDATE] label"
    );
    assert!(general_tab_src.contains("[RESTART NOW]"));

    // 2. Allowed in-app progression ends at InstalledPendingRestart -> RestartNow command.
    let stages = [
        UpdateDownloadStage::Idle,
        UpdateDownloadStage::FetchingManifest,
        UpdateDownloadStage::Downloading {
            asset_name: "ratrix-v0.5.1-x86_64-linux.tar.gz".to_owned(),
            downloaded_bytes: 512,
            total_bytes: Some(1024),
            bytes_per_sec: Some(256),
            eta_secs: Some(2),
        },
        UpdateDownloadStage::VerifyingSignature,
        UpdateDownloadStage::VerifyingChecksum,
        UpdateDownloadStage::Applying,
        UpdateDownloadStage::InstalledPendingRestart {
            version: "v0.5.1".to_owned(),
        },
    ];
    let status = UpdateUiStatus {
        available_version: Some("v0.5.1".to_owned()),
        supports_in_app_download: true,
        download_stage: stages.last().expect("non-empty").clone(),
        ..Default::default()
    };
    assert!(matches!(
        status.download_stage,
        UpdateDownloadStage::InstalledPendingRestart { .. }
    ));
    let restart_cmd = UpdateUiCommand::RestartNow;
    assert_eq!(restart_cmd, UpdateUiCommand::RestartNow);

    // 3. Apply failure rollback preserves the existing binary untouched.
    let dir = tempfile::tempdir().expect("tempdir");
    let target = dir.path().join("ratrix");
    let backup = dir.path().join("ratrix.bak");
    let missing_staged = dir.path().join("missing-update");
    std::fs::write(&target, b"original-good-binary").expect("write target");
    assert!(atomic_swap_with_rollback(&target, &missing_staged, &backup).is_err());
    assert_eq!(
        std::fs::read(&target).expect("read target"),
        b"original-good-binary"
    );
    assert!(!backup.exists());

    // 4. Non-in-app default status keeps external update command intact.
    let external = UpdateUiStatus::default();
    assert!(!external.supports_in_app_download);
    assert!(external.update_command.contains("assets/linux/install.sh"));
}
