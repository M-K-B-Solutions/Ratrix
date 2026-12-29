//! Offline native GPUI showcase for Ratrix (`--scene chat | call | settings`).
//!
//! Launches the real `ratrix_ui` shell at `1440x900` with synthetic Matrix & RTC state and a
//! zero-network background thread draining `CoreCommand` / `RtcViewCommand` / `DesktopCommand`.

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
    thread,
    time::{SystemTime, UNIX_EPOCH},
};

use ratrix_core::{
    create_bridge, AuthState, CoreCommand, CoreEvent, DeliveryState, E2eeBannerState, LayoutMode,
    ReactionGroup, RecoveryState, ReplyPreview, RoomItem, RoomKind, RoomTimelineState, SessionMeta,
    SpaceItem, SyncLifecycle, TimelineEventItem, TimelinePayload, SYNTHETIC_DM_SPACE_ID,
};
use ratrix_theme::palette;
use ratrix_ui::{
    create_desktop_bridge, create_rtc_view_bridge, create_ui_video_slot, run_app_with_options,
    DesktopCommand, RtcViewCommand, RtcViewEvent, SessionBootstrapInfo, SettingsTab,
    ShellLaunchOptions, UiAudioDeviceInfo, UiCallConnectionState, UiCallE2eeStatus,
    UiCallTelemetry, UiEncoderBackend, UiEncoderCapability, UiFrameRatePreset, UiGpuClass,
    UiGpuInfo, UiGpuVendor, UiGraphicsPrefs, UiHardwareCapabilities, UiMicMeter,
    UiParticipantAudio, UiParticipantState, UiPixelFormat, UiPttConfig, UiResolutionPreset,
    UiResolvedScreensharePlan, UiRtcState, UiScreenshareConfig, UiVideoCodec, UiVideoFrame,
    UiVideoFrameReceiver, UiVideoFrameSender, UiVoiceInputMode, UiVoiceProfile,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ShowcaseScene {
    Chat,
    Call,
    Settings,
}

impl ShowcaseScene {
    fn parse_args() -> Result<Self, String> {
        let mut args = std::env::args().skip(1);
        let mut scene = Self::Chat;
        while let Some(arg) = args.next() {
            match arg.as_str() {
                "--scene" => {
                    let val = args
                        .next()
                        .ok_or_else(|| "missing value after --scene".to_owned())?;
                    scene = Self::from_str(&val)?;
                }
                _ if arg.starts_with("--scene=") => {
                    let val = arg.trim_start_matches("--scene=");
                    scene = Self::from_str(val)?;
                }
                "-h" | "--help" => {
                    print_usage();
                    std::process::exit(0);
                }
                other => {
                    return Err(format!("unknown argument '{other}'"));
                }
            }
        }
        Ok(scene)
    }

    fn from_str(val: &str) -> Result<Self, String> {
        match val {
            "chat" => Ok(Self::Chat),
            "call" => Ok(Self::Call),
            "settings" => Ok(Self::Settings),
            other => Err(format!(
                "invalid scene '{other}' (expected chat, call, or settings)"
            )),
        }
    }
}

fn print_usage() {
    eprintln!("Usage: cargo run -p ratrix-ui --example showcase -- [--scene chat|call|settings]");
}

fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(1_760_000_000_000)
}

#[allow(clippy::too_many_arguments)]
fn text_msg(
    event_id: &str,
    room_id: &str,
    sender: &str,
    display_name: &str,
    timestamp_ms: u64,
    formatted_time: &str,
    body: &str,
    in_reply_to: Option<ReplyPreview>,
    is_edited: bool,
    reactions: Vec<ReactionGroup>,
) -> TimelineEventItem {
    TimelineEventItem {
        event_id: event_id.to_owned(),
        room_id: room_id.to_owned(),
        sender: sender.to_owned(),
        sender_display_name: Some(display_name.to_owned()),
        timestamp_ms,
        formatted_time: formatted_time.to_owned(),
        payload: TimelinePayload::Text {
            body: body.to_owned(),
            inline_emotes: BTreeMap::new(),
        },
        in_reply_to,
        thread_root_id: None,
        thread_summary: None,
        reactions,
        is_encrypted: true,
        delivery: DeliveryState::Sent,
        is_edited,
        latest_edit_ts_ms: is_edited.then_some(timestamp_ms.saturating_add(15_000)),
    }
}

fn build_demo_app_state(scene: ShowcaseScene) -> ratrix_core::AppState {
    let now_ms = now_unix_ms();
    let yesterday_ms = now_ms.saturating_sub(26 * 3_600 * 1_000);
    let today_base_ms = now_ms.saturating_sub(18 * 60 * 1_000);

    let spaces = vec![
        SpaceItem {
            id: "space-ratrix-hq".to_owned(),
            code: "RH".to_owned(),
            name: "Ratrix HQ".to_owned(),
            child_room_ids: vec![
                "room-general".to_owned(),
                "room-ratrix-core".to_owned(),
                "room-release-ops".to_owned(),
                "room-voice-lounge".to_owned(),
            ],
            is_synthetic_dm_bucket: false,
        },
        SpaceItem {
            id: "space-systems-lab".to_owned(),
            code: "SL".to_owned(),
            name: "Systems Lab".to_owned(),
            child_room_ids: vec![
                "room-media-pipeline".to_owned(),
                "room-codec-bench".to_owned(),
            ],
            is_synthetic_dm_bucket: false,
        },
        SpaceItem::synthetic_dm_bucket(vec!["dm-kai".to_owned(), "dm-mina".to_owned()]),
    ];

    let rooms = vec![
        RoomItem {
            id: "room-general".to_owned(),
            space_id: "space-ratrix-hq".to_owned(),
            name: "general".to_owned(),
            topic: "Ratrix HQ — pure-Rust monochrome Matrix client coordination".to_owned(),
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
            id: "room-ratrix-core".to_owned(),
            space_id: "space-ratrix-hq".to_owned(),
            name: "ratrix-core".to_owned(),
            topic: "Deterministic state reducers, E2EE session envelopes, and v0.2.0 prep"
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
            id: "room-release-ops".to_owned(),
            space_id: "space-ratrix-hq".to_owned(),
            name: "release-ops".to_owned(),
            topic: "Linux tarball packaging, Wayland desktop integration & smoke tests".to_owned(),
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
            id: "room-voice-lounge".to_owned(),
            space_id: "space-ratrix-hq".to_owned(),
            name: "Voice Lounge".to_owned(),
            topic: "48 kHz Opus MatrixRTC stage · E2EE key rotation active".to_owned(),
            kind: RoomKind::Voice,
            is_direct: false,
            dm_peer_mxid: None,
            is_encrypted: true,
            is_invited: false,
            unread_count: 0,
            active_participants: 3,
            last_activity_ts: None,
        },
        RoomItem {
            id: "room-media-pipeline".to_owned(),
            space_id: "space-systems-lab".to_owned(),
            name: "media-pipeline".to_owned(),
            topic: "PipeWire screen capture, VA-API/NVENC presets, and zero-copy slots".to_owned(),
            kind: RoomKind::Text,
            is_direct: false,
            dm_peer_mxid: None,
            is_encrypted: true,
            is_invited: false,
            unread_count: 1,
            active_participants: 0,
            last_activity_ts: None,
        },
        RoomItem {
            id: "room-codec-bench".to_owned(),
            space_id: "space-systems-lab".to_owned(),
            name: "Codec Bench".to_owned(),
            topic: "1080p60 VP8 / H.264 / AV1 telemetry benchmarks".to_owned(),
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
            id: "dm-kai".to_owned(),
            space_id: SYNTHETIC_DM_SPACE_ID.to_owned(),
            name: "Kai".to_owned(),
            topic: "Direct Message".to_owned(),
            kind: RoomKind::Text,
            is_direct: true,
            dm_peer_mxid: Some("@kai:example.org".to_owned()),
            is_encrypted: true,
            is_invited: false,
            unread_count: 1,
            active_participants: 0,
            last_activity_ts: None,
        },
        RoomItem {
            id: "dm-mina".to_owned(),
            space_id: SYNTHETIC_DM_SPACE_ID.to_owned(),
            name: "Mina".to_owned(),
            topic: "Direct Message".to_owned(),
            kind: RoomKind::Text,
            is_direct: true,
            dm_peer_mxid: Some("@mina:example.org".to_owned()),
            is_encrypted: true,
            is_invited: false,
            unread_count: 0,
            active_participants: 0,
            last_activity_ts: None,
        },
    ];

    let mut timelines: BTreeMap<String, std::sync::Arc<RoomTimelineState>> = BTreeMap::new();

    timelines.insert(
        "room-ratrix-core".to_owned(),
        std::sync::Arc::new(RoomTimelineState {
            items: vec![
                text_msg(
                    "$ev-rc-01",
                    "room-ratrix-core",
                    "@mina:example.org",
                    "Mina",
                    yesterday_ms,
                    "17:42:10",
                    "Completed the Linux **Wayland + PipeWire** soak test for `v0.2.0` — zero frame drops across 45 minutes at `1080p60`.",
                    None,
                    false,
                    vec![ReactionGroup {
                        key: "✓".to_owned(),
                        senders: BTreeSet::from([
                            "@nora:example.org".to_owned(),
                            "@kai:example.org".to_owned(),
                        ]),
                    }],
                ),
                text_msg(
                    "$ev-rc-02",
                    "room-ratrix-core",
                    "@kai:example.org",
                    "Kai",
                    today_base_ms,
                    "10:52:04",
                    "Measured steady-state memory on Linux after opening three E2EE rooms: **`162 MB` idle RSS** with `SplitMediaCache` set to `RamOnly`.",
                    None,
                    false,
                    vec![
                        ReactionGroup {
                            key: "▲".to_owned(),
                            senders: BTreeSet::from(["@nora:example.org".to_owned()]),
                        },
                        ReactionGroup {
                            key: "✓".to_owned(),
                            senders: BTreeSet::from(["@mina:example.org".to_owned()]),
                        },
                    ],
                ),
                text_msg(
                    "$ev-rc-03",
                    "room-ratrix-core",
                    "@kai:example.org",
                    "Kai",
                    today_base_ms + 42_000,
                    "10:52:46",
                    "Background Tokio runtime stays quiet when minimized — `CoreActor` only wakes on Sliding Sync diffs and bounded `flume` commands.",
                    None,
                    false,
                    Vec::new(),
                ),
                text_msg(
                    "$ev-rc-04",
                    "room-ratrix-core",
                    "@nora:example.org",
                    "Nora",
                    today_base_ms + 130_000,
                    "10:54:14",
                    "Awesome numbers. Let's freeze **`v0.2.0`** once `assets/linux/install.sh` and the 32x32 monochrome tray icon pass verification.",
                    Some(ReplyPreview {
                        target_event_id: "$ev-rc-02".to_owned(),
                        sender: Some("@kai:example.org".to_owned()),
                        sender_display_name: Some("Kai".to_owned()),
                        snippet: "Measured steady-state memory on Linux after opening three E2EE rooms: 162 MB idle RSS".to_owned(),
                    }),
                    true,
                    vec![ReactionGroup {
                        key: "✓".to_owned(),
                        senders: BTreeSet::from([
                            "@kai:example.org".to_owned(),
                            "@mina:example.org".to_owned(),
                        ]),
                    }],
                ),
                text_msg(
                    "$ev-rc-05",
                    "room-ratrix-core",
                    "@nora:example.org",
                    "Nora",
                    today_base_ms + 185_000,
                    "10:55:09",
                    "Tagging `ratrix-core` and `ratrix-ui` checksums next, then we can open `Voice Lounge` for the final release sign-off call.",
                    None,
                    false,
                    Vec::new(),
                ),
                text_msg(
                    "$ev-rc-06",
                    "room-ratrix-core",
                    "@mina:example.org",
                    "Mina",
                    today_base_ms + 240_000,
                    "10:56:04",
                    "Ready whenever you are — `cargo clippy --workspace --all-targets -- -D warnings` is already green on my branch.",
                    None,
                    false,
                    vec![ReactionGroup {
                        key: "▲".to_owned(),
                        senders: BTreeSet::from(["@nora:example.org".to_owned()]),
                    }],
                ),
            ],
            has_more_back: false,
            loading_back: false,
            pending_edits: BTreeMap::new(),
        }),
    );

    timelines.insert(
        "room-general".to_owned(),
        std::sync::Arc::new(RoomTimelineState {
            items: vec![
                text_msg(
                    "$ev-gen-01",
                    "room-general",
                    "@nora:example.org",
                    "Nora",
                    today_base_ms,
                    "10:40:12",
                    "Welcome to **Ratrix HQ** — pure monochrome GPUI desktop workspace (`R == G == B`).",
                    None,
                    false,
                    Vec::new(),
                ),
                text_msg(
                    "$ev-gen-02",
                    "room-general",
                    "@kai:example.org",
                    "Kai",
                    today_base_ms + 65_000,
                    "10:41:17",
                    "Press `Ctrl+K` for Quick Jump or `Ctrl+,` for Settings.",
                    None,
                    false,
                    Vec::new(),
                ),
            ],
            has_more_back: false,
            loading_back: false,
            pending_edits: BTreeMap::new(),
        }),
    );

    timelines.insert(
        "room-release-ops".to_owned(),
        std::sync::Arc::new(RoomTimelineState {
            items: vec![
                text_msg(
                    "$ev-rel-01",
                    "room-release-ops",
                    "@mina:example.org",
                    "Mina",
                    today_base_ms + 120_000,
                    "10:50:00",
                    "Updated `dev.ratrix.Ratrix.desktop` categories and verified zero-sudo install paths under `~/.local`.",
                    None,
                    false,
                    Vec::new(),
                ),
                text_msg(
                    "$ev-rel-02",
                    "room-release-ops",
                    "@kai:example.org",
                    "Kai",
                    today_base_ms + 190_000,
                    "10:51:10",
                    "Release checklist for **`v0.2.0`** is ready for final review.",
                    None,
                    false,
                    Vec::new(),
                ),
            ],
            has_more_back: false,
            loading_back: false,
            pending_edits: BTreeMap::new(),
        }),
    );

    timelines.insert(
        "room-voice-lounge".to_owned(),
        std::sync::Arc::new(RoomTimelineState {
            items: vec![
                text_msg(
                    "$ev-vl-01",
                    "room-voice-lounge",
                    "@nora:example.org",
                    "Nora",
                    today_base_ms + 300_000,
                    "10:57:04",
                    "Joined **Voice Lounge** with `[E2EE: LOCKED]` (`AES-GCM`).",
                    None,
                    false,
                    Vec::new(),
                ),
                text_msg(
                    "$ev-vl-02",
                    "room-voice-lounge",
                    "@kai:example.org",
                    "Kai",
                    today_base_ms + 345_000,
                    "10:57:49",
                    "Sharing `1920x1080` `60 fps` calibration pattern over `VP8` (`18 ms` RTT).",
                    None,
                    false,
                    vec![ReactionGroup {
                        key: "✓".to_owned(),
                        senders: BTreeSet::from(["@nora:example.org".to_owned()]),
                    }],
                ),
            ],
            has_more_back: false,
            loading_back: false,
            pending_edits: BTreeMap::new(),
        }),
    );

    timelines.insert(
        "dm-kai".to_owned(),
        std::sync::Arc::new(RoomTimelineState {
            items: vec![text_msg(
                "$ev-kai-01",
                "dm-kai",
                "@kai:example.org",
                "Kai",
                today_base_ms + 200_000,
                "10:55:24",
                "Pinged you in `#ratrix-core` with the **`162 MB`** idle RSS profile.",
                None,
                false,
                Vec::new(),
            )],
            has_more_back: false,
            loading_back: false,
            pending_edits: BTreeMap::new(),
        }),
    );

    timelines.insert(
        "dm-mina".to_owned(),
        std::sync::Arc::new(RoomTimelineState {
            items: vec![text_msg(
                "$ev-mina-01",
                "dm-mina",
                "@mina:example.org",
                "Mina",
                yesterday_ms + 60_000,
                "17:43:10",
                "PipeWire Studio/Pure audio profile sounds super clean on Linux.",
                None,
                false,
                Vec::new(),
            )],
            has_more_back: false,
            loading_back: false,
            pending_edits: BTreeMap::new(),
        }),
    );

    let (layout, active_room_id) = match scene {
        ShowcaseScene::Call => (LayoutMode::LayoutB, "room-voice-lounge".to_owned()),
        ShowcaseScene::Chat | ShowcaseScene::Settings => {
            (LayoutMode::LayoutA, "room-ratrix-core".to_owned())
        }
    };

    let mut state = ratrix_core::AppState::empty_logged_out();
    state.layout = layout;
    state.auth = AuthState::LoggedIn(SessionMeta {
        homeserver_url: "https://matrix.example.org".to_owned(),
        user_id: "@nora:example.org".to_owned(),
        device_id: "NORA_LINUX_01".to_owned(),
        cross_signing_ready: true,
    });
    state.sync = SyncLifecycle::Syncing;
    state.e2ee = E2eeBannerState::Verified;
    state.session_verified = true;
    state.recovery_state = RecoveryState::Enabled;
    state.spaces = std::sync::Arc::new(spaces);
    state.rooms = std::sync::Arc::new(rooms);
    state.timelines = std::sync::Arc::new(timelines);
    state.active_space_id = "space-ratrix-hq".to_owned();
    state.active_room_id = active_room_id;
    state.right_chat_drawer_open = true;
    state
}

fn build_demo_hardware() -> UiHardwareCapabilities {
    let gpu = UiGpuInfo {
        id: "gpu-igpu-0".to_owned(),
        name: "Intel(R) Iris(R) Xe Graphics".to_owned(),
        vendor: UiGpuVendor::Intel,
        vendor_id: 0x8086,
        device_id: 0x9a49,
        class: UiGpuClass::Integrated,
        dedicated_vram_mb: None,
        driver_name: Some("iris".to_owned()),
        tradeoff_description: UiGpuClass::Integrated.tradeoff_description().to_owned(),
    };
    let encoders = vec![
        UiEncoderCapability {
            backend: UiEncoderBackend::Vaapi,
            display_name: "VA-API Hardware (Intel Iris Xe)".to_owned(),
            gpu_id: Some(gpu.id.clone()),
            gpu_class: Some(UiGpuClass::Integrated),
            supported_codecs: vec![UiVideoCodec::H264, UiVideoCodec::Vp8, UiVideoCodec::Vp9],
            vram_fps_tradeoff: "Zero-copy PipeWire DMA-BUF -> VA-API encode (<2% CPU)".to_owned(),
            is_hardware: true,
            available: true,
        },
        UiEncoderCapability {
            backend: UiEncoderBackend::Software,
            display_name: "CPU Software Fallback (libvpx / OpenH264)".to_owned(),
            gpu_id: None,
            gpu_class: None,
            supported_codecs: vec![UiVideoCodec::H264, UiVideoCodec::Vp8, UiVideoCodec::Vp9],
            vram_fps_tradeoff: "Higher CPU usage; available on all systems".to_owned(),
            is_hardware: false,
            available: true,
        },
    ];
    UiHardwareCapabilities {
        gpus: vec![gpu],
        encoders,
        audio_inputs: vec![
            UiAudioDeviceInfo {
                name: "PipeWire — USB Studio Condenser (Mono)".to_owned(),
                is_default: true,
                node_name: Some("alsa_input.usb-condenser".to_owned()),
                is_virtual: false,
            },
            UiAudioDeviceInfo {
                name: "PipeWire — Built-in Analog Stereo Mic".to_owned(),
                is_default: false,
                node_name: Some("alsa_input.pci-analog".to_owned()),
                is_virtual: false,
            },
        ],
        audio_outputs: vec![
            UiAudioDeviceInfo {
                name: "PipeWire — Open-Back Reference DAC (Stereo)".to_owned(),
                is_default: true,
                node_name: Some("alsa_output.usb-dac".to_owned()),
                is_virtual: false,
            },
            UiAudioDeviceInfo {
                name: "PipeWire — HDMI / DisplayPort Digital Audio".to_owned(),
                is_default: false,
                node_name: Some("alsa_output.pci-hdmi".to_owned()),
                is_virtual: false,
            },
        ],
        should_prompt_gpu_selection: false,
        recommended_ui_gpu_id: Some("gpu-igpu-0".to_owned()),
    }
}

fn build_demo_rtc_state(scene: ShowcaseScene) -> UiRtcState {
    let hardware = build_demo_hardware();
    let graphics_prefs = UiGraphicsPrefs {
        selected_ui_gpu_id: Some("gpu-igpu-0".to_owned()),
        selected_ui_gpu_device_id: Some(0x9a49),
        gpu_prompt_completed: true,
        active_startup_ui_gpu_id: Some("gpu-igpu-0".to_owned()),
        default_encoder_backend: Some(UiEncoderBackend::Vaapi),
        default_screenshare_codec: Some(UiVideoCodec::Vp8),
    };

    let mut rtc = UiRtcState {
        hardware,
        graphics_prefs,
        selected_audio_input: Some("PipeWire — USB Studio Condenser (Mono)".to_owned()),
        selected_audio_output: Some("PipeWire — Open-Back Reference DAC (Stereo)".to_owned()),
        voice_profile: UiVoiceProfile::StudioPure,
        voice_input_mode: UiVoiceInputMode::VoiceActivity {
            threshold_dbfs: -42.0,
            holdover_ms: 250,
            auto_sensitivity: true,
        },
        ptt_config: UiPttConfig::default(),
        ..Default::default()
    };

    if scene == ShowcaseScene::Call {
        let mut participants = BTreeMap::new();
        participants.insert(
            "p-nora".to_owned(),
            UiParticipantState {
                participant_id: "p-nora".to_owned(),
                user_id: "@nora:example.org".to_owned(),
                device_id: "NORA_LINUX_01".to_owned(),
                display_name: "Nora".to_owned(),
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
            },
        );
        participants.insert(
            "p-kai".to_owned(),
            UiParticipantState {
                participant_id: "p-kai".to_owned(),
                user_id: "@kai:example.org".to_owned(),
                device_id: "KAI_WS_02".to_owned(),
                display_name: "Kai".to_owned(),
                audio: UiParticipantAudio::default(),
                is_speaking: true,
                mic_muted_remotely: false,
                has_screenshare_video: true,
                screenshare_video_track_ids: vec!["TR_KAI_1".to_owned()],
                screenshare_video_subscribed: true,
                has_screenshare_audio: true,
                screenshare_audio_track_ids: vec!["TR_KAI_AUD_1".to_owned()],
                screenshare_audio_subscribed: true,
                e2ee_key_installed: true,
                testing_mic: false,
            },
        );
        participants.insert(
            "p-mina".to_owned(),
            UiParticipantState {
                participant_id: "p-mina".to_owned(),
                user_id: "@mina:example.org".to_owned(),
                device_id: "MINA_LT_03".to_owned(),
                display_name: "Mina".to_owned(),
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
            },
        );

        let screenshare_cfg = UiScreenshareConfig {
            codec: UiVideoCodec::Vp8,
            resolution: UiResolutionPreset::P1080,
            fps: UiFrameRatePreset::Fps60,
            max_bitrate_bps: 4_200_000,
            simulcast: false,
            preferred_backend: Some(UiEncoderBackend::Vaapi),
            include_system_audio: true,
            selected_capture_target_id: None,
            selected_audio_target_id: None,
            audio_filter: Default::default(),
            preserve_resolution: false,
            dual_share: Default::default(),
        };

        rtc.connection = UiCallConnectionState::Connected;
        rtc.active_room_id = Some("room-voice-lounge".to_owned());
        rtc.local_participant_id = Some("p-nora".to_owned());
        rtc.participants = participants;
        rtc.active_screenshare = Some(UiResolvedScreensharePlan {
            config: screenshare_cfg,
            selected_encoder_backend: UiEncoderBackend::Vaapi,
            selected_encoder_name: "VA-API Hardware (Intel Iris Xe)".to_owned(),
            fallback_reason: None,
        });
        rtc.telemetry = UiCallTelemetry {
            video_codec: Some(UiVideoCodec::Vp8),
            audio_codec: "opus".to_owned(),
            resolution: Some((1920, 1080)),
            fps: 60.0,
            video_bitrate_kbps: 4104,
            audio_bitrate_kbps: 96,
            rtt_ms: Some(18),
            packet_loss_pct: 0.0,
            encoder_backend: Some(UiEncoderBackend::Vaapi),
            encoder_implementation: Some("VA-API VP8".to_owned()),
            e2ee_status: UiCallE2eeStatus::Locked {
                cipher: "AES-GCM".to_owned(),
                peers_verified: 3,
            },
            sample_timestamp_ms: now_unix_ms(),
            ..UiCallTelemetry::default()
        };
    }

    rtc
}

/// Generates a crisp 1920x1080 pure-monochrome (`R == G == B`) geometric calibration pattern.
fn build_monochrome_1080p_test_pattern() -> UiVideoFrame {
    const W: u32 = 1920;
    const H: u32 = 1080;
    let w_usize = W as usize;
    let h_usize = H as usize;
    let mut bgra = vec![0u8; w_usize * h_usize * 4];

    let set_luma = |buf: &mut [u8], x: usize, y: usize, luma: u8| {
        if x < w_usize && y < h_usize {
            let idx = (y * w_usize + x) * 4;
            buf[idx] = luma;
            buf[idx + 1] = luma;
            buf[idx + 2] = luma;
            buf[idx + 3] = 255;
        }
    };

    let bg = palette::BG_VOID.luma();
    let minor_grid = 0x16u8;
    let major_grid = 0x2Cu8;
    let mid_line = palette::BORDER_STRONG.luma();
    let bright = palette::PURE_WHITE.luma();

    // Base fill + 60px minor / 240px major Swiss calibration grid
    for y in 0..h_usize {
        let is_major_y = y % 240 == 0;
        let is_minor_y = y % 60 == 0;
        for x in 0..w_usize {
            let is_major_x = x % 240 == 0;
            let is_minor_x = x % 60 == 0;
            let luma = if is_major_x || is_major_y {
                major_grid
            } else if is_minor_x || is_minor_y {
                minor_grid
            } else {
                bg
            };
            set_luma(&mut bgra, x, y, luma);
        }
    }

    // Center crosshair axes
    let cx = w_usize / 2;
    let cy = h_usize / 2;
    for x in 0..w_usize {
        set_luma(&mut bgra, x, cy, mid_line);
    }
    for y in 0..h_usize {
        set_luma(&mut bgra, cx, y, mid_line);
    }

    // Concentric geometric rings (r = 140, 260, 380)
    for (radius, ring_luma) in [(140i64, bright), (260i64, mid_line), (380i64, bright)] {
        let r_sq_min = (radius - 1) * (radius - 1);
        let r_sq_max = (radius + 1) * (radius + 1);
        let y0 = (cy as i64 - radius - 2).max(0) as usize;
        let y1 = (cy as i64 + radius + 2).min(h_usize as i64 - 1) as usize;
        let x0 = (cx as i64 - radius - 2).max(0) as usize;
        let x1 = (cx as i64 + radius + 2).min(w_usize as i64 - 1) as usize;
        for y in y0..=y1 {
            let dy = y as i64 - cy as i64;
            for x in x0..=x1 {
                let dx = x as i64 - cx as i64;
                let dist_sq = dx * dx + dy * dy;
                if dist_sq >= r_sq_min && dist_sq <= r_sq_max {
                    set_luma(&mut bgra, x, y, ring_luma);
                }
            }
        }
    }

    // Diagonal geometric sweep inside central reticle
    for offset in -140i64..=140i64 {
        set_luma(
            &mut bgra,
            (cx as i64 + offset) as usize,
            (cy as i64 + offset) as usize,
            mid_line,
        );
        set_luma(
            &mut bgra,
            (cx as i64 + offset) as usize,
            (cy as i64 - offset) as usize,
            mid_line,
        );
    }

    // 12-step monochrome luminance ramp bar (bottom third)
    let bar_x0 = 480usize;
    let bar_w = 960usize;
    let step_w = bar_w / 12;
    let bar_y0 = 860usize;
    let bar_y1 = 924usize;
    for step in 0..12usize {
        let luma = ((step * 255) / 11) as u8;
        let sx0 = bar_x0 + step * step_w;
        let sx1 = sx0 + step_w;
        for y in bar_y0..bar_y1 {
            for x in sx0..sx1 {
                let border = y == bar_y0 || y + 1 == bar_y1 || x == sx0 || x + 1 == sx1;
                set_luma(&mut bgra, x, y, if border { mid_line } else { luma });
            }
        }
    }

    // Crisp outer frame & corner registration brackets
    let m = 24usize;
    let arm = 72usize;
    for t in 0..3usize {
        for i in 0..arm {
            // Top-left
            set_luma(&mut bgra, m + i, m + t, bright);
            set_luma(&mut bgra, m + t, m + i, bright);
            // Top-right
            set_luma(&mut bgra, w_usize - 1 - m - i, m + t, bright);
            set_luma(&mut bgra, w_usize - 1 - m - t, m + i, bright);
            // Bottom-left
            set_luma(&mut bgra, m + i, h_usize - 1 - m - t, bright);
            set_luma(&mut bgra, m + t, h_usize - 1 - m - i, bright);
            // Bottom-right
            set_luma(&mut bgra, w_usize - 1 - m - i, h_usize - 1 - m - t, bright);
            set_luma(&mut bgra, w_usize - 1 - m - t, h_usize - 1 - m - i, bright);
        }
    }

    UiVideoFrame::new(UiPixelFormat::Bgra, W, H, [W * 4, 0, 0], bgra, 1_000)
        .expect("1080p test pattern frame dimensions and stride are valid")
}

fn spawn_dummy_background_loops(
    mut app_state: ratrix_core::AppState,
    mut rtc_state: UiRtcState,
    core_endpoints: ratrix_core::CoreWorkerEndpoints,
    rtc_endpoints: ratrix_ui::RtcViewWorkerEndpoints,
    desktop_endpoints: ratrix_ui::DesktopWorkerEndpoints,
    video_sender_guard: Option<UiVideoFrameSender>,
) -> Vec<thread::JoinHandle<()>> {
    let core_handle = thread::spawn(move || {
        while let Ok(cmd) = core_endpoints.cmd_rx.recv() {
            if matches!(cmd, CoreCommand::Shutdown) {
                break;
            }
            let outcome = app_state.reduce_command(cmd);
            if outcome.state_changed {
                let _ = core_endpoints
                    .evt_tx
                    .try_send(CoreEvent::StateChanged(Arc::new(app_state.clone())));
            }
        }
    });

    let rtc_handle = thread::spawn(move || {
        let _keep_video_sender_alive = video_sender_guard;
        while let Ok(cmd) = rtc_endpoints.cmd_rx.recv() {
            if matches!(cmd, RtcViewCommand::Shutdown) {
                break;
            }
            if apply_demo_rtc_command(&mut rtc_state, cmd) {
                let _ = rtc_endpoints
                    .evt_tx
                    .try_send(RtcViewEvent::StateChanged(Arc::new(rtc_state.clone())));
            }
        }
    });

    let desktop_handle = thread::spawn(move || {
        while let Ok(cmd) = desktop_endpoints.cmd_rx.recv() {
            if matches!(cmd, DesktopCommand::Shutdown) {
                break;
            }
        }
    });

    vec![core_handle, rtc_handle, desktop_handle]
}

fn apply_demo_rtc_command(rtc: &mut UiRtcState, cmd: RtcViewCommand) -> bool {
    match cmd {
        RtcViewCommand::SetMicMuted(muted) => {
            rtc.mic_muted = muted;
            if !muted && rtc.deafened {
                rtc.deafened = false;
            }
            true
        }
        RtcViewCommand::SetDeafened(deafened) => {
            rtc.deafened = deafened;
            if deafened {
                rtc.mic_muted = true;
            }
            true
        }
        RtcViewCommand::SetVoiceProfile(profile) => {
            rtc.voice_profile = profile;
            true
        }
        RtcViewCommand::SetVoiceInputMode(mode) => {
            rtc.voice_input_mode = mode;
            true
        }
        RtcViewCommand::SetPttShortcut(shortcut) => {
            rtc.ptt_config.preferred_trigger = shortcut;
            true
        }
        RtcViewCommand::SetPttPressed(pressed) => {
            rtc.ptt_pressed = pressed;
            true
        }
        RtcViewCommand::SetAudioInputDevice(dev) => {
            rtc.selected_audio_input = dev;
            true
        }
        RtcViewCommand::SetAudioOutputDevice(dev) => {
            rtc.selected_audio_output = dev;
            true
        }
        RtcViewCommand::LeaveCall => {
            rtc.connection = UiCallConnectionState::Idle;
            rtc.active_room_id = None;
            rtc.active_screenshare = None;
            true
        }
        RtcViewCommand::JoinCall { room_id } | RtcViewCommand::ForceJoinCall { room_id } => {
            rtc.connection = UiCallConnectionState::Connected;
            rtc.active_room_id = Some(room_id);
            rtc.pending_takeover_prompt = None;
            rtc.call_notice = None;
            true
        }
        RtcViewCommand::CancelTakeoverPrompt => {
            rtc.pending_takeover_prompt = None;
            true
        }
        RtcViewCommand::DismissCallNotice => {
            rtc.call_notice = None;
            true
        }
        RtcViewCommand::StopScreenshare => {
            rtc.active_screenshare = None;
            true
        }
        RtcViewCommand::SaveGraphicsPreferences {
            ui_gpu_id,
            ui_gpu_device_id,
            default_encoder,
            mark_prompt_completed,
        } => {
            rtc.graphics_prefs.selected_ui_gpu_id = ui_gpu_id;
            rtc.graphics_prefs.selected_ui_gpu_device_id = ui_gpu_device_id;
            rtc.graphics_prefs.default_encoder_backend = default_encoder;
            if mark_prompt_completed {
                rtc.graphics_prefs.gpu_prompt_completed = true;
            }
            true
        }
        RtcViewCommand::DismissError => {
            rtc.last_error = None;
            true
        }
        _ => false,
    }
}

fn main() {
    let scene = match ShowcaseScene::parse_args() {
        Ok(scene) => scene,
        Err(err) => {
            eprintln!("showcase: {err}");
            print_usage();
            std::process::exit(2);
        }
    };

    let app_state = build_demo_app_state(scene);
    let rtc_state = build_demo_rtc_state(scene);

    let (ui_bridge, core_endpoints) = create_bridge();
    let (rtc_bridge, rtc_endpoints) = create_rtc_view_bridge();
    let (desktop_bridge, desktop_endpoints) = create_desktop_bridge(false);

    let mut initial_video_streams: BTreeMap<(String, String), UiVideoFrameReceiver> =
        BTreeMap::new();
    let video_sender_guard = if scene == ShowcaseScene::Call {
        let (tx, rx) = create_ui_video_slot();
        let _ = tx.send_latest(build_monochrome_1080p_test_pattern());
        initial_video_streams.insert(("p-kai".to_owned(), "screen-main".to_owned()), rx);
        Some(tx)
    } else {
        None
    };

    let bg_handles = spawn_dummy_background_loops(
        app_state.clone(),
        rtc_state.clone(),
        core_endpoints,
        rtc_endpoints,
        desktop_endpoints,
        video_sender_guard,
    );

    let options = ShellLaunchOptions {
        window_width: 1440.0,
        window_height: 900.0,
        initial_settings_tab: (scene == ShowcaseScene::Settings).then_some(SettingsTab::Audio),
        initial_telemetry_hud_expanded: scene == ShowcaseScene::Call,
        initial_whats_new: None,
        initial_keybindings: ratrix_ui::KeybindingsConfig::default(),
        initial_mic_meter: if scene == ShowcaseScene::Settings {
            UiMicMeter {
                rms_dbfs: -34.0,
                peak_dbfs: -26.5,
                gate_open: true,
                testing_idle_mic: false,
            }
        } else {
            UiMicMeter::default()
        },
        initial_video_streams,
        diagnostic_log_path: None,
        window_always_on_top_fn: None,
        activation_token_sink: None,
        active_renderer_provider: None,
        perf_state_sink: None,
        perf_control_rx: None,
    };

    let session_bootstrap = SessionBootstrapInfo {
        default_homeserver: "https://matrix.example.org".to_owned(),
        ..Default::default()
    };

    run_app_with_options(
        app_state,
        ui_bridge.clone(),
        desktop_bridge.clone(),
        rtc_bridge.clone(),
        rtc_state,
        session_bootstrap,
        None,
        options,
    );

    rtc_bridge.send(RtcViewCommand::Shutdown);
    desktop_bridge.send(DesktopCommand::Shutdown);
    ui_bridge.send(CoreCommand::Shutdown);
    for handle in bg_handles {
        let _ = handle.join();
    }
}
