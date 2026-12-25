use super::*;
use crate::views::call_stage::{CallStageOverride, CallStagePresentation};
use ratrix_core::{AppState, DeliveryState, DmPeerStatus, LayoutMode, RoomItem, RoomKind};

fn sample_room(name: &str, kind: RoomKind, is_direct: bool) -> RoomItem {
    RoomItem {
        id: "!room:example.org".to_owned(),
        space_id: "space".to_owned(),
        name: name.to_owned(),
        topic: String::new(),
        kind,
        is_direct,
        dm_peer_mxid: None,
        is_encrypted: true,
        is_invited: false,
        unread_count: 0,
        active_participants: 0,
    }
}

#[test]
fn format_room_label_omits_hash_for_direct_messages() {
    let dm = sample_room("Sam", RoomKind::Text, true);
    assert_eq!(format_room_label(&dm), "Sam");
}

#[test]
fn format_room_label_keeps_hash_for_non_dm_text_channels() {
    let chan = sample_room("general", RoomKind::Text, false);
    assert_eq!(format_room_label(&chan), "# general");
}

#[test]
fn format_room_label_uses_voice_glyph_for_voice_rooms() {
    let voice = sample_room("Lounge", RoomKind::Voice, false);
    assert_eq!(format_room_label(&voice), "◈ Lounge");
}

#[test]
fn resolve_call_room_display_name_formats_voice_text_dm_and_hides_raw_ids() {
    let mut state = AppState::default();
    let mut voice = sample_room("lobby", RoomKind::Voice, false);
    voice.id = "!voice_room_demo:example.org".to_owned();
    let mut text = sample_room("general", RoomKind::Text, false);
    text.id = "!text1:matrix.org".to_owned();
    let mut dm = sample_room("alice", RoomKind::Text, true);
    dm.id = "!dm1:matrix.org".to_owned();
    let mut raw_named = sample_room("!rawonly:matrix.org", RoomKind::Voice, false);
    raw_named.id = "!rawonly:matrix.org".to_owned();

    state.rooms = std::sync::Arc::new(vec![voice, text, dm, raw_named]);
    state.active_room_id = "!voice_room_demo:example.org".to_owned();

    let voice_name = resolve_call_room_display_name(&state, Some("!voice_room_demo:example.org"));
    assert_eq!(voice_name, "lobby");
    assert!(!voice_name.starts_with('#'));
    assert!(!voice_name.contains("!voice_room_demo"));

    assert_eq!(
        resolve_call_room_display_name(&state, Some("!text1:matrix.org")),
        "#general"
    );
    assert_eq!(
        resolve_call_room_display_name(&state, Some("!dm1:matrix.org")),
        "alice"
    );
    assert_eq!(
        resolve_call_room_display_name(&state, Some("!rawonly:matrix.org")),
        "voice"
    );
    assert_eq!(
        resolve_call_room_display_name(&state, Some("!unknown:matrix.org")),
        "voice"
    );
    assert_eq!(resolve_call_room_display_name(&state, None), "lobby");
}

#[test]
fn call_ui_visibility_never_duplicates_controls_across_layouts() {
    let call_room = Some("!voice:matrix.org");
    let other_room = "!general:matrix.org";

    for layout in LayoutMode::ALL {
        for is_voice_room in [false, true] {
            for has_active_video in [false, true] {
                for stage_override in [
                    CallStageOverride::Auto,
                    CallStageOverride::Expanded,
                    CallStageOverride::Collapsed,
                ] {
                    for (call_active, active_room_id) in [
                        (false, "!voice:matrix.org"),
                        (true, "!voice:matrix.org"),
                        (true, other_room),
                    ] {
                        let vis = CallUiVisibility::compute_with_media(
                            layout,
                            call_active,
                            stage_override,
                            has_active_video,
                            active_room_id,
                            if call_active { call_room } else { None },
                            is_voice_room,
                        );

                        assert!(
                                vis.mic_control_count() <= 1,
                                "duplicate mic buttons for {layout:?} active={call_active} ovr={stage_override:?} vid={has_active_video}"
                            );
                        assert!(
                                vis.deafen_control_count() <= 1,
                                "duplicate deafen buttons for {layout:?} active={call_active} ovr={stage_override:?} vid={has_active_video}"
                            );
                        assert!(
                                vis.screenshare_control_count(call_active) <= 1,
                                "duplicate screenshare buttons for {layout:?} active={call_active} ovr={stage_override:?} vid={has_active_video}"
                            );
                        assert!(
                                vis.leave_control_count(call_active) <= 1,
                                "duplicate leave/disconnect buttons for {layout:?} active={call_active} ovr={stage_override:?} vid={has_active_video}"
                            );
                        for is_sharing in [false, true] {
                            let audio_ctrl_count =
                                vis.screenshare_audio_control_count(call_active, is_sharing);
                            if call_active && is_sharing {
                                assert_eq!(
                                        audio_ctrl_count, 1,
                                        "expected exactly 1 screenshare audio toggle for {layout:?} ovr={stage_override:?} vid={has_active_video}"
                                    );
                            } else {
                                assert_eq!(audio_ctrl_count, 0);
                            }
                        }
                    }
                }
            }
        }
    }

    // Layout B idle MUST NOT hide sidebar Mic/Deafen or report call_stage_visible = true.
    let b_idle = CallUiVisibility::compute_with_media(
        LayoutMode::LayoutB,
        false,
        CallStageOverride::Auto,
        false,
        "!voice:matrix.org",
        None,
        true,
    );
    assert!(!b_idle.call_stage_visible);
    assert_eq!(
        b_idle.call_stage_presentation,
        CallStagePresentation::Hidden
    );
    assert!(b_idle.show_sidebar_mic_deafen);
    assert!(!b_idle.show_stage_primary_controls);

    // Layout A audio-only call in the call room shows CompactAudioBar + docked VOICE CONNECTED bar,
    // keeps Mic/Deafen in bottom dock, and avoids duplicate primary controls on Call Stage.
    let a_audio_only = CallUiVisibility::compute_with_media(
        LayoutMode::LayoutA,
        true,
        CallStageOverride::Auto,
        false,
        "!voice:matrix.org",
        call_room,
        true,
    );
    assert!(!a_audio_only.call_stage_visible);
    assert_eq!(
        a_audio_only.call_stage_presentation,
        CallStagePresentation::CompactAudioBar
    );
    assert!(a_audio_only.show_mini_call_bar);
    assert!(a_audio_only.show_sidebar_mic_deafen);
    assert!(!a_audio_only.show_stage_primary_controls);
    assert!(!a_audio_only.show_top_voice_banner);
    assert!(!a_audio_only.show_top_banner_disconnect);

    // Layout A with active video expands Call Stage without duplicating Mic/Deafen/Screenshare/Disconnect.
    let a_video = CallUiVisibility::compute_with_media(
        LayoutMode::LayoutA,
        true,
        CallStageOverride::Auto,
        true,
        "!voice:matrix.org",
        call_room,
        true,
    );
    assert!(a_video.call_stage_visible);
    assert_eq!(
        a_video.call_stage_presentation,
        CallStagePresentation::ExpandedVideoStage
    );
    assert!(a_video.show_mini_call_bar);
    assert!(a_video.show_sidebar_mic_deafen);
    assert!(!a_video.show_stage_primary_controls);

    // Explicit Collapsed collapses Call Stage even during active screenshare/video.
    let a_collapsed_video = CallUiVisibility::compute_with_media(
        LayoutMode::LayoutA,
        true,
        CallStageOverride::Collapsed,
        true,
        "!voice:matrix.org",
        call_room,
        true,
    );
    assert!(!a_collapsed_video.call_stage_visible);
    assert_eq!(
        a_collapsed_video.call_stage_presentation,
        CallStagePresentation::CompactAudioBar
    );

    // Layout A viewing a different text room hides Call Stage and keeps docked VOICE CONNECTED bar.
    let a_other_room = CallUiVisibility::compute_with_media(
        LayoutMode::LayoutA,
        true,
        CallStageOverride::Expanded,
        true,
        other_room,
        call_room,
        false,
    );
    assert!(!a_other_room.call_stage_visible);
    assert_eq!(
        a_other_room.call_stage_presentation,
        CallStagePresentation::Hidden
    );
    assert!(a_other_room.show_mini_call_bar);
    assert!(a_other_room.show_sidebar_mic_deafen);
}

#[test]
fn resize_math_and_live_call_badges_clamp_and_format_cleanly() {
    assert_eq!(
        super::clamp_stage_split_ratio(0.10),
        super::MIN_STAGE_SPLIT_RATIO
    );
    assert_eq!(
        super::clamp_stage_split_ratio(0.95),
        super::MAX_STAGE_SPLIT_RATIO
    );
    assert_eq!(
        super::clamp_stage_split_ratio(f32::NAN),
        super::DEFAULT_STAGE_SPLIT_RATIO
    );

    let dragged_ratio = super::compute_dragged_stage_split_ratio(0.50, 200.0, 300.0, 500.0);
    assert!((dragged_ratio - 0.70).abs() < 0.001);

    assert_eq!(
        super::clamp_layout_b_drawer_width(120.0),
        super::MIN_LAYOUT_B_DRAWER_WIDTH_PX
    );
    assert_eq!(
        super::clamp_layout_b_drawer_width(900.0),
        super::MAX_LAYOUT_B_DRAWER_WIDTH_PX
    );
    assert_eq!(
        super::clamp_layout_b_drawer_width(f32::INFINITY),
        super::DEFAULT_LAYOUT_B_DRAWER_WIDTH_PX
    );

    // Dragging left widens right drawer
    assert_eq!(
        super::compute_dragged_layout_b_drawer_width(320.0, 800.0, 720.0),
        400.0
    );
    assert_eq!(
        super::compute_dragged_layout_b_drawer_width(320.0, 800.0, 950.0),
        240.0
    );

    assert_eq!(super::format_live_call_badge(0), None);
    assert_eq!(
        super::format_live_call_badge(2).as_deref(),
        Some("[LIVE · 2]")
    );
    assert_eq!(super::format_room_header_call_cta(false, 0), "Call");
    assert_eq!(
        super::format_room_header_call_cta(false, 3),
        "[JOIN CALL (3)]"
    );
    assert_eq!(super::format_room_header_call_cta(true, 3), "Call");

    // Join Call button state while idle vs active in any room.
    assert!(!super::can_join_call_in_room(false, "  "));
    assert!(super::can_join_call_in_room(false, "!voice:hs"));
    assert!(!super::can_join_call_in_room(true, "!voice:hs"));
    assert!(!super::can_join_call_in_room(true, "!other:hs"));

    let idle_empty = super::resolve_room_header_call_button_state(false, None, "!voice:hs", 0);
    assert!(idle_empty.enabled);
    assert_eq!(idle_empty.label, "Join Call");

    let idle_with_peers = super::resolve_room_header_call_button_state(false, None, "!voice:hs", 3);
    assert!(idle_with_peers.enabled);
    assert_eq!(idle_with_peers.label, "[JOIN CALL (3)]");

    let active_same_room =
        super::resolve_room_header_call_button_state(true, Some("!voice:hs"), "!voice:hs", 2);
    assert!(!active_same_room.enabled);
    assert_eq!(active_same_room.label, "In Call");

    let active_other_room =
        super::resolve_room_header_call_button_state(true, Some("!other:hs"), "!voice:hs", 2);
    assert!(!active_other_room.enabled);
    assert_eq!(active_other_room.label, "Join Call");
}

#[test]
fn dm_peer_status_notice_covers_invited_left_joined_none_and_non_dm() {
    assert_eq!(
        super::format_dm_peer_status_notice(true, "Alice", Some(DmPeerStatus::Invited)),
        Some("Waiting for Alice to accept your invite...".to_owned())
    );
    assert_eq!(
        super::format_dm_peer_status_notice(true, "Alice", Some(DmPeerStatus::Left)),
        Some("Alice has left this direct message.".to_owned())
    );
    assert_eq!(
        super::format_dm_peer_status_notice(true, "Alice", Some(DmPeerStatus::Joined)),
        None
    );
    assert_eq!(
        super::format_dm_peer_status_notice(true, "Alice", None),
        None
    );
    assert_eq!(
        super::format_dm_peer_status_notice(false, "general", Some(DmPeerStatus::Invited)),
        None
    );
    assert_eq!(
        super::format_dm_peer_status_notice(false, "general", Some(DmPeerStatus::Left)),
        None
    );
}

#[test]
fn failed_message_action_predicate_only_matches_failed_delivery_state() {
    assert!(super::show_failed_message_actions(&DeliveryState::Failed {
        error: "network timeout".to_owned(),
    }));
    assert!(!super::show_failed_message_actions(
        &DeliveryState::Sending {
            client_txn_id: "txn-1".to_owned(),
        }
    ));
    assert!(!super::show_failed_message_actions(&DeliveryState::Sent));
}

#[test]
fn resolve_sender_avatar_url_hydrates_from_room_members_and_own_profile() {
    let mut state = ratrix_core::AppState::empty_logged_out();
    state.auth = ratrix_core::AuthState::LoggedIn(ratrix_core::SessionMeta {
        user_id: "@me:matrix.org".to_owned(),
        homeserver_url: "https://matrix.org".to_owned(),
        device_id: "DEV".to_owned(),
        cross_signing_ready: true,
    });
    state.account_profile = Some(ratrix_core::AccountProfileSnapshot {
        user_id: "@me:matrix.org".to_owned(),
        display_name: "Me".to_owned(),
        avatar_url: Some("mxc://matrix.org/my_avatar".to_owned()),
    });
    std::sync::Arc::make_mut(&mut state.room_members).insert(
        "!welcome:matrix.org".to_owned(),
        std::sync::Arc::new(ratrix_core::RoomMembersSnapshot {
            members: vec![
                ratrix_core::RoomMemberItem {
                    user_id: "@matrix:matrix.org".to_owned(),
                    display_name: "Matrix".to_owned(),
                    avatar_url: Some("mxc://matrix.org/welcome_bot".to_owned()),
                    membership: ratrix_core::RoomMemberMembership::Joined,
                    power_level: 100,
                    role: ratrix_core::RoomMemberRole::Admin,
                },
                ratrix_core::RoomMemberItem {
                    user_id: "@bad:matrix.org".to_owned(),
                    display_name: "@bad:matrix.org".to_owned(),
                    avatar_url: Some("https://not-mxc.example/a.png".to_owned()),
                    membership: ratrix_core::RoomMemberMembership::Joined,
                    power_level: 0,
                    role: ratrix_core::RoomMemberRole::Member,
                },
            ],
            local_power_level: 0,
            invite_level: 0,
            kick_level: 50,
            ban_level: 50,
            ..Default::default()
        }),
    );

    assert_eq!(
        super::resolve_sender_avatar_url(&state, "!welcome:matrix.org", "@matrix:matrix.org"),
        Some("mxc://matrix.org/welcome_bot")
    );
    assert_eq!(
        super::resolve_sender_avatar_url(&state, "!welcome:matrix.org", "@bad:matrix.org"),
        None
    );
    assert_eq!(
        super::resolve_sender_avatar_url(&state, "!welcome:matrix.org", "@me:matrix.org"),
        Some("mxc://matrix.org/my_avatar")
    );
}

#[test]
fn dedupe_dm_rooms_by_peer_prefers_joined_active_and_preserves_non_dms() {
    use ratrix_core::{DmPeerStatus, PendingInvite, RoomItem, RoomKind, SYNTHETIC_DM_SPACE_ID};
    use std::collections::BTreeMap;

    let make_dm = |id: &str, peer: &str, is_invited: bool, unread_count: u32| RoomItem {
        id: id.to_owned(),
        space_id: SYNTHETIC_DM_SPACE_ID.to_owned(),
        name: peer.to_owned(),
        topic: String::new(),
        kind: RoomKind::Text,
        is_direct: true,
        dm_peer_mxid: Some(peer.to_owned()),
        is_encrypted: true,
        is_invited,
        unread_count,
        active_participants: 0,
    };

    let dm_invited = make_dm("!dm-a:m", "@neo31:m", true, 5);
    let dm_peer_left = make_dm("!dm-b:m", "@neo31:m", false, 2);
    let dm_peer_joined = make_dm("!dm-c:m", "@neo31:m", false, 1);
    let dm_other = make_dm("!dm-d:m", "@alice:m", false, 0);
    let normal = sample_room("general", RoomKind::Text, false);

    let mut statuses = BTreeMap::new();
    statuses.insert("!dm-b:m".to_owned(), DmPeerStatus::Left);
    statuses.insert("!dm-c:m".to_owned(), DmPeerStatus::Joined);

    let deduped = super::dedupe_dm_rooms_by_peer(
        [
            &dm_invited,
            &normal,
            &dm_peer_left,
            &dm_peer_joined,
            &dm_other,
        ],
        &statuses,
    );
    let ids: Vec<&str> = deduped.iter().map(|r| r.id.as_str()).collect();
    assert_eq!(ids, vec!["!dm-c:m", normal.id.as_str(), "!dm-d:m"]);

    let invites = vec![
        PendingInvite {
            room_id: "!1:m".to_owned(),
            name: "neo31".to_owned(),
            inviter: Some("@neo31:m".to_owned()),
            inviter_display_name: None,
            is_direct: true,
            is_space: false,
        },
        PendingInvite {
            room_id: "!2:m".to_owned(),
            name: "group".to_owned(),
            inviter: None,
            inviter_display_name: None,
            is_direct: false,
            is_space: false,
        },
    ];
    assert_eq!(super::count_direct_pending_invites(&invites), 1);
    assert!(crate::composer_state::is_composer_send_blocked(
        true, false, None
    ));
    assert!(crate::composer_state::is_composer_send_blocked(
        false,
        true,
        Some(DmPeerStatus::Invited)
    ));
    assert!(!crate::composer_state::is_composer_send_blocked(
        false,
        true,
        Some(DmPeerStatus::Joined)
    ));
}

#[test]
fn compute_media_hover_bar_anchor_handles_standard_narrow_sticker_ultrawide_and_compact() {
    use super::{
        compute_media_hover_bar_anchor, estimate_action_bar_width_px,
        estimate_timeline_content_width_px, MediaHoverBarAnchor, MEDIA_FRAME_CHROME_PX,
        MEDIA_HOVER_BAR_GAP_PX, MEDIA_HOVER_BAR_RIGHT_PAD_PX,
    };
    use ratrix_core::LayoutMode;

    let full_bar_w = estimate_action_bar_width_px(&[
        "Reply", "Thread", "React", "Copy", "Link", "Pin", "Edit", "Del",
    ]);
    // Desktop Layout A (1280px window -> 1280 - 296 - 96 = 888px content_col).
    let desktop_content_w =
        estimate_timeline_content_width_px(1280.0, LayoutMode::LayoutA, false, false, 320.0, 0.0);
    assert_eq!(desktop_content_w, 888.0);

    // 1. Standard image attachment (420x320 -> pw=420 + 6px chrome = 426px) stays anchored
    //    beside the rendered media footprint, never pushed out by long filename lines.
    let std_media_w = 420.0 + MEDIA_FRAME_CHROME_PX;
    let std_anchor =
        compute_media_hover_bar_anchor(std_media_w, full_bar_w, desktop_content_w, false);
    assert_eq!(
        std_anchor,
        MediaHoverBarAnchor::LeftAligned {
            left_px: std_media_w + MEDIA_HOVER_BAR_GAP_PX
        }
    );

    // 2. Narrow portrait image (64x48 -> 70px): left_px >= 0 (zero left-gutter overflow).
    let narrow_media_w = 64.0 + MEDIA_FRAME_CHROME_PX;
    match compute_media_hover_bar_anchor(narrow_media_w, full_bar_w, desktop_content_w, false) {
        MediaHoverBarAnchor::LeftAligned { left_px } => {
            assert!(left_px >= 0.0);
            assert_eq!(left_px, narrow_media_w + MEDIA_HOVER_BAR_GAP_PX);
            assert!(left_px + full_bar_w <= desktop_content_w - MEDIA_HOVER_BAR_RIGHT_PAD_PX);
        }
        other => panic!("expected LeftAligned for narrow portrait, got {other:?}"),
    }

    // 3. Sticker (160x128 -> 166px): left_px >= 0 (zero left-gutter overflow).
    let sticker_media_w = 160.0 + MEDIA_FRAME_CHROME_PX;
    match compute_media_hover_bar_anchor(sticker_media_w, full_bar_w, desktop_content_w, false) {
        MediaHoverBarAnchor::LeftAligned { left_px } => {
            assert!(left_px >= 0.0);
            assert_eq!(left_px, sticker_media_w + MEDIA_HOVER_BAR_GAP_PX);
            assert!(left_px + full_bar_w <= desktop_content_w - MEDIA_HOVER_BAR_RIGHT_PAD_PX);
        }
        other => panic!("expected LeftAligned for sticker, got {other:?}"),
    }

    // 4. Ultra-wide image (or narrow pane) where placing beside overflows falls back cleanly.
    let ultrawide_media_w = 720.0 + MEDIA_FRAME_CHROME_PX;
    assert_eq!(
        compute_media_hover_bar_anchor(ultrawide_media_w, full_bar_w, desktop_content_w, false),
        MediaHoverBarAnchor::RightInsideContent {
            right_px: MEDIA_HOVER_BAR_RIGHT_PAD_PX
        }
    );

    // 5. Layout B compact_width drawer (260px -> content_col = 164px) falls back cleanly.
    let compact_content_w =
        estimate_timeline_content_width_px(1280.0, LayoutMode::LayoutB, true, false, 260.0, 0.0);
    assert_eq!(compact_content_w, 164.0);
    assert_eq!(
        compute_media_hover_bar_anchor(narrow_media_w, full_bar_w, compact_content_w, true),
        MediaHoverBarAnchor::RightInsideContent {
            right_px: MEDIA_HOVER_BAR_RIGHT_PAD_PX
        }
    );

    // 6. Layout C without sidebars gives wider content_col and handles non-finite inputs safely.
    let layout_c_w =
        estimate_timeline_content_width_px(1000.0, LayoutMode::LayoutC, false, false, 320.0, 0.0);
    assert_eq!(layout_c_w, 904.0);
    assert_eq!(
        compute_media_hover_bar_anchor(f32::NAN, full_bar_w, desktop_content_w, false),
        MediaHoverBarAnchor::RightInsideContent {
            right_px: MEDIA_HOVER_BAR_RIGHT_PAD_PX
        }
    );
}
