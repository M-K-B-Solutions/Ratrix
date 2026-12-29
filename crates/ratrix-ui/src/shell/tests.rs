#[cfg(test)]
mod text_rendering_tests {
    #[cfg(target_os = "linux")]
    #[test]
    fn linux_uses_grayscale_text_antialiasing() {
        assert_eq!(
            super::super::coordinator::app_text_rendering_mode(),
            gpui::TextRenderingMode::Grayscale
        );
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn windows_keeps_the_platform_default_text_antialiasing() {
        assert_eq!(
            super::super::coordinator::app_text_rendering_mode(),
            gpui::TextRenderingMode::PlatformDefault
        );
    }
}

use ratrix_core::{AppState, AuthState, CoreCommand, LayoutMode, RoomItem, RoomKind, SessionMeta};
use ratrix_theme::spacing;

use super::{
    compute_loading_toast_bottom_offset, reconcile_room_leave_ui_state, resolve_escape_action,
    EscapeAction, EscapeContext, LocalPreviewUiState, RoomHeaderActionsMenuState,
    SidebarRoomContextMenuState,
};

#[test]
fn loading_toast_bottom_offset_clears_composer_and_call_controls_across_layouts() {
    // Active room in Layouts A & C clears the single-line composer (55px) with breathing room.
    let a_active = compute_loading_toast_bottom_offset(true, false, LayoutMode::LayoutA, false);
    let c_active = compute_loading_toast_bottom_offset(true, false, LayoutMode::LayoutC, false);
    assert_eq!(a_active, spacing::COMPOSER_MIN_HEIGHT + spacing::SPACE_6);
    assert_eq!(c_active, a_active);
    assert!(a_active > 60.0);

    // Reply banner lifts the toast further so it never overlaps the composer reply strip (~81px).
    let a_reply = compute_loading_toast_bottom_offset(true, true, LayoutMode::LayoutA, false);
    assert!(a_reply > a_active);
    assert!(a_reply > 90.0);

    // Layout B with right drawer open clears the drawer composer; with drawer closed clears Call Control Strip.
    let b_drawer_open = compute_loading_toast_bottom_offset(true, false, LayoutMode::LayoutB, true);
    let b_drawer_closed =
        compute_loading_toast_bottom_offset(true, false, LayoutMode::LayoutB, false);
    assert_eq!(b_drawer_open, a_active);
    assert_eq!(
        b_drawer_closed,
        spacing::CALL_CONTROL_BAR_HEIGHT + spacing::SPACE_6
    );
    assert!(b_drawer_closed > spacing::CALL_CONTROL_BAR_HEIGHT);

    // Empty right pane in Layouts A & C (composer hidden) sits neatly in the bottom-right corner.
    let a_empty = compute_loading_toast_bottom_offset(false, false, LayoutMode::LayoutA, false);
    assert_eq!(a_empty, spacing::SPACE_4);
}

#[test]
fn escape_priority_unwinds_topmost_layer_in_order() {
    let mut ctx = EscapeContext {
        lightbox_open: true,
        voice_note_recording_active: true,
        sidebar_room_context_menu_open: true,
        room_header_actions_menu_open: true,
        space_header_actions_menu_open: true,
        voice_details_popover_open: true,
        profile_popover_open: true,
        participant_mixer_popover_open: true,
        preview_context_menu_open: true,
        remote_stream_context_menu_open: true,
        member_moderation_confirm_open: true,
        member_action_popover_open: true,
        pinned_popover_open: true,
        user_profile_open: true,
        account_device_revoke_confirm_open: true,
        keybind_recorder_active: true,
        has_modal: true,
        encoder_rack_open: true,
        stage_fullscreen: true,
        emoji_picker_open: true,
        reaction_picker_open: true,
        autocomplete_open: true,
        inline_edit_open: true,
        pending_redact_open: true,
        reply_target_open: true,
        members_invite_bar_open: true,
        thread_drawer_open: true,
        members_panel_open: true,
        search_panel_open: true,
    };

    assert_eq!(
        resolve_escape_action(&ctx),
        Some(EscapeAction::CloseLightbox)
    );
    ctx.lightbox_open = false;

    assert_eq!(
        resolve_escape_action(&ctx),
        Some(EscapeAction::CancelVoiceNoteRecording)
    );
    ctx.voice_note_recording_active = false;

    assert_eq!(
        resolve_escape_action(&ctx),
        Some(EscapeAction::CloseSidebarRoomContextMenu)
    );
    ctx.sidebar_room_context_menu_open = false;

    assert_eq!(
        resolve_escape_action(&ctx),
        Some(EscapeAction::CloseRoomHeaderActionsMenu)
    );
    ctx.room_header_actions_menu_open = false;

    assert_eq!(
        resolve_escape_action(&ctx),
        Some(EscapeAction::CloseSpaceHeaderActionsMenu)
    );
    ctx.space_header_actions_menu_open = false;

    assert_eq!(
        resolve_escape_action(&ctx),
        Some(EscapeAction::CloseVoiceDetailsPopover)
    );
    ctx.voice_details_popover_open = false;

    assert_eq!(
        resolve_escape_action(&ctx),
        Some(EscapeAction::CloseProfilePopover)
    );
    ctx.profile_popover_open = false;

    assert_eq!(
        resolve_escape_action(&ctx),
        Some(EscapeAction::CloseParticipantMixerPopover)
    );
    ctx.participant_mixer_popover_open = false;

    assert_eq!(
        resolve_escape_action(&ctx),
        Some(EscapeAction::ClosePreviewContextMenu)
    );
    ctx.preview_context_menu_open = false;
    assert_eq!(
        resolve_escape_action(&ctx),
        Some(EscapeAction::CloseRemoteStreamContextMenu)
    );
    ctx.remote_stream_context_menu_open = false;

    assert_eq!(
        resolve_escape_action(&ctx),
        Some(EscapeAction::CancelMemberModeration)
    );
    ctx.member_moderation_confirm_open = false;

    assert_eq!(
        resolve_escape_action(&ctx),
        Some(EscapeAction::CloseMemberActionPopover)
    );
    ctx.member_action_popover_open = false;

    assert_eq!(
        resolve_escape_action(&ctx),
        Some(EscapeAction::ClosePinnedPopover)
    );
    ctx.pinned_popover_open = false;

    assert_eq!(
        resolve_escape_action(&ctx),
        Some(EscapeAction::CloseUserProfile)
    );
    ctx.user_profile_open = false;

    assert_eq!(
        resolve_escape_action(&ctx),
        Some(EscapeAction::CancelAccountDeviceRevoke)
    );
    ctx.account_device_revoke_confirm_open = false;

    assert_eq!(
        resolve_escape_action(&ctx),
        Some(EscapeAction::CancelKeybindRecording)
    );
    ctx.keybind_recorder_active = false;

    assert_eq!(resolve_escape_action(&ctx), Some(EscapeAction::CloseModal));
    ctx.has_modal = false;

    assert_eq!(
        resolve_escape_action(&ctx),
        Some(EscapeAction::CollapseCallRack)
    );
    ctx.encoder_rack_open = false;

    assert_eq!(
        resolve_escape_action(&ctx),
        Some(EscapeAction::ExitStageFullscreen)
    );
    ctx.stage_fullscreen = false;

    assert_eq!(
        resolve_escape_action(&ctx),
        Some(EscapeAction::CloseEmojiPicker)
    );
    ctx.emoji_picker_open = false;

    assert_eq!(
        resolve_escape_action(&ctx),
        Some(EscapeAction::CloseReactionPicker)
    );
    ctx.reaction_picker_open = false;

    assert_eq!(
        resolve_escape_action(&ctx),
        Some(EscapeAction::DismissAutocomplete)
    );
    ctx.autocomplete_open = false;

    assert_eq!(
        resolve_escape_action(&ctx),
        Some(EscapeAction::CancelInlineEdit)
    );
    ctx.inline_edit_open = false;

    assert_eq!(
        resolve_escape_action(&ctx),
        Some(EscapeAction::CancelPendingRedact)
    );
    ctx.pending_redact_open = false;

    assert_eq!(
        resolve_escape_action(&ctx),
        Some(EscapeAction::ClearReplyTarget)
    );
    ctx.reply_target_open = false;

    assert_eq!(
        resolve_escape_action(&ctx),
        Some(EscapeAction::CloseMembersInviteBar)
    );
    ctx.members_invite_bar_open = false;

    assert_eq!(
        resolve_escape_action(&ctx),
        Some(EscapeAction::CloseThreadDrawer)
    );
    ctx.thread_drawer_open = false;

    assert_eq!(
        resolve_escape_action(&ctx),
        Some(EscapeAction::CloseMembersPanel)
    );
    ctx.members_panel_open = false;

    assert_eq!(
        resolve_escape_action(&ctx),
        Some(EscapeAction::CloseSearchPanel)
    );
    ctx.search_panel_open = false;

    assert_eq!(resolve_escape_action(&ctx), None);
}

#[test]
fn room_header_leave_confirm_and_sidebar_context_menu_transitions() {
    // 1. Room header [...] popover rejects empty room ID and enforces two-step Leave.
    assert_eq!(
        RoomHeaderActionsMenuState::open("   ".to_owned(), "bad".to_owned(), false, 10.0, 20.0),
        None
    );
    let mut hdr_menu = RoomHeaderActionsMenuState::open(
        "!dm:hs".to_owned(),
        "Alice".to_owned(),
        true,
        900.0,
        40.0,
    )
    .expect("valid header actions menu");
    assert!(!hdr_menu.confirm_leave);
    assert_eq!(hdr_menu.confirm_leave_command(), None);

    hdr_menu.request_leave_confirmation();
    assert!(hdr_menu.confirm_leave);
    hdr_menu.cancel_leave_confirmation();
    assert!(!hdr_menu.confirm_leave);
    assert_eq!(hdr_menu.confirm_leave_command(), None);

    hdr_menu.request_leave_confirmation();
    assert_eq!(
        hdr_menu.confirm_leave_command(),
        Some(CoreCommand::LeaveRoom {
            room_id: "!dm:hs".to_owned(),
        })
    );
    assert!(!hdr_menu.confirm_leave);

    // 2. Sidebar right-click context menu rejects empty room ID and enforces two-step confirm.
    assert_eq!(
        SidebarRoomContextMenuState::open("   ".to_owned(), "bad".to_owned(), false, 10.0, 20.0),
        None
    );
    let mut menu = SidebarRoomContextMenuState::open(
        "!room:hs".to_owned(),
        "# general".to_owned(),
        false,
        120.0,
        240.0,
    )
    .expect("valid room menu");
    assert!(!menu.confirm_leave);
    assert_eq!(menu.confirm_leave_command(), None);

    menu.request_leave_confirmation();
    assert!(menu.confirm_leave);
    menu.cancel_leave_confirmation();
    assert!(!menu.confirm_leave);
    assert_eq!(menu.confirm_leave_command(), None);

    menu.request_leave_confirmation();
    assert_eq!(
        menu.confirm_leave_command(),
        Some(CoreCommand::LeaveRoom {
            room_id: "!room:hs".to_owned(),
        })
    );
    assert!(!menu.confirm_leave);

    // 3. Reconciliation clears header actions popover on room switch, room disappearance, and logout.
    let mut state = AppState::empty_logged_out();
    state.auth = AuthState::LoggedIn(SessionMeta {
        homeserver_url: "https://hs".to_owned(),
        user_id: "@alice:hs".to_owned(),
        device_id: "DEV".to_owned(),
        cross_signing_ready: true,
    });
    state.active_room_id = "!room:hs".to_owned();
    std::sync::Arc::make_mut(&mut state.rooms).push(RoomItem {
        id: "!room:hs".to_owned(),
        space_id: "!space:hs".to_owned(),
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
    });

    let mut hdr_state = RoomHeaderActionsMenuState::open(
        "!room:hs".to_owned(),
        "# general".to_owned(),
        false,
        900.0,
        40.0,
    );
    let mut ctx_menu = SidebarRoomContextMenuState::open(
        "!room:hs".to_owned(),
        "# general".to_owned(),
        false,
        100.0,
        120.0,
    );
    // Same room, still present -> preserved.
    reconcile_room_leave_ui_state(&mut hdr_state, &mut ctx_menu, &state, false);
    assert!(hdr_state.is_some());
    assert!(ctx_menu.is_some());

    // Switching rooms resets header actions popover while keeping sidebar menu for an existing room.
    reconcile_room_leave_ui_state(&mut hdr_state, &mut ctx_menu, &state, true);
    assert_eq!(hdr_state, None);
    assert!(ctx_menu.is_some());

    // Room disappears from state -> clears both header actions popover and sidebar menu.
    hdr_state = RoomHeaderActionsMenuState::open(
        "!room:hs".to_owned(),
        "# general".to_owned(),
        false,
        900.0,
        40.0,
    );
    std::sync::Arc::make_mut(&mut state.rooms).clear();
    reconcile_room_leave_ui_state(&mut hdr_state, &mut ctx_menu, &state, false);
    assert_eq!(hdr_state, None);
    assert_eq!(ctx_menu, None);

    // Logout clears both unconditionally.
    hdr_state = RoomHeaderActionsMenuState::open(
        "!room:hs".to_owned(),
        "# general".to_owned(),
        false,
        900.0,
        40.0,
    );
    ctx_menu = SidebarRoomContextMenuState::open(
        "!room:hs".to_owned(),
        "# general".to_owned(),
        false,
        100.0,
        120.0,
    );
    state.auth = AuthState::LoggedOut;
    reconcile_room_leave_ui_state(&mut hdr_state, &mut ctx_menu, &state, false);
    assert_eq!(hdr_state, None);
    assert_eq!(ctx_menu, None);
}

#[test]
fn local_preview_ui_state_transitions_cover_toggle_context_menu_collapse_and_detach() {
    let mut st = LocalPreviewUiState::default();
    assert!(!st.attached);
    assert!(st.watching);
    assert!(!st.effective_backend_enabled(true, true));

    // Attaching enables backend preview feed when Call Stage is visible & local stream selected.
    st.on_attached();
    assert!(st.attached);
    assert!(st.watching);
    assert!(st.effective_backend_enabled(true, true));

    // Collapsing Call Stage or viewing a remote stream disables backend preview frame cloning.
    assert!(!st.effective_backend_enabled(true, false));
    assert!(!st.effective_backend_enabled(false, true));

    // Right-click menu opens & closes on Esc or toggle/hide.
    st.open_context_menu(240.0, 180.0);
    assert_eq!(st.context_menu_pos, Some((240.0, 180.0)));
    assert!(st.close_context_menu());
    assert_eq!(st.context_menu_pos, None);

    // Toggle off / Hide Preview clears watching & disables backend feed; toggle on resumes.
    st.open_context_menu(300.0, 220.0);
    assert!(!st.toggle_watching());
    assert!(!st.watching);
    assert_eq!(st.context_menu_pos, None);
    assert!(!st.effective_backend_enabled(true, true));

    assert!(st.toggle_watching());
    assert!(st.watching);
    assert!(st.effective_backend_enabled(true, true));

    // Stopping screenshare / leaving call detaches cleanly.
    st.open_context_menu(100.0, 100.0);
    st.on_detached();
    assert!(!st.attached);
    assert_eq!(st.context_menu_pos, None);
    assert!(!st.effective_backend_enabled(true, true));
}

#[test]
fn error_toast_state_handles_display_dismiss_room_clear_and_new_error() {
    let mut toast = super::ErrorToastState::default();

    // Initial display when last_error is present
    toast.sync_with_last_error(Some("Send failed"));
    assert_eq!(
        toast.active_error(Some("Send failed")).as_deref(),
        Some("Send failed")
    );

    // Manual × dismiss hides the error immediately and stays hidden for the same string
    toast.dismiss("Send failed");
    assert_eq!(toast.active_error(Some("Send failed")), None);
    toast.sync_with_last_error(Some("Send failed"));
    assert_eq!(toast.active_error(Some("Send failed")), None);

    // Clearing last_error (e.g. room switch) resets dismissed state
    toast.sync_with_last_error(None);
    assert_eq!(toast.active_error(None), None);
    assert_eq!(toast.dismissed_error, None);

    // Same error re-appearing after clearing is shown again
    toast.sync_with_last_error(Some("Send failed"));
    assert_eq!(
        toast.active_error(Some("Send failed")).as_deref(),
        Some("Send failed")
    );

    // New distinct error while old error was dismissed re-triggers immediately
    toast.dismiss("Send failed");
    toast.sync_with_last_error(Some("Rate limited"));
    assert_eq!(
        toast.active_error(Some("Rate limited")).as_deref(),
        Some("Rate limited")
    );
}

#[test]
fn floating_error_toast_suppresses_duplicates_already_shown_inline_in_active_modal() {
    use super::{resolve_floating_error_toast, ActiveModal, ErrorToastState};
    use crate::modals::settings_modal::SettingsTab;
    use ratrix_core::{AppState, SpaceSettingsSnapshot};

    let err = "This recovery key does not match your account's current cross-signing master key.";
    let mut state = AppState::empty_logged_out();
    state.recovery_status.last_error = Some(err.to_owned());
    state.last_error = Some(err.to_owned());

    let mut toast = ErrorToastState::default();
    toast.sync_with_last_error(state.last_error.as_deref());

    // Suppress when Settings -> Security is open and displaying the exact same error inline.
    assert_eq!(
        resolve_floating_error_toast(
            true,
            Some(ActiveModal::Settings),
            SettingsTab::Security,
            &state,
            &toast,
            None,
        ),
        None
    );

    // Do not suppress when Settings is on another tab or modal is closed.
    assert_eq!(
        resolve_floating_error_toast(
            true,
            Some(ActiveModal::Settings),
            SettingsTab::General,
            &state,
            &toast,
            None,
        )
        .as_deref(),
        Some(err)
    );
    assert_eq!(
        resolve_floating_error_toast(true, None, SettingsTab::Security, &state, &toast, None)
            .as_deref(),
        Some(err)
    );

    // Unrelated global error is NOT suppressed while Settings -> Security shows a recovery error.
    let other_err = "Rate limited by homeserver.";
    state.last_error = Some(other_err.to_owned());
    toast.sync_with_last_error(state.last_error.as_deref());
    assert_eq!(
        resolve_floating_error_toast(
            true,
            Some(ActiveModal::Settings),
            SettingsTab::Security,
            &state,
            &toast,
            None,
        )
        .as_deref(),
        Some(other_err)
    );

    // SpaceSettings and PackManager inline errors are also deduplicated when active.
    state.space_settings = Some(SpaceSettingsSnapshot {
        space_id: "!sp:localhost".to_owned(),
        name: "Space".to_owned(),
        topic: String::new(),
        avatar_url: None,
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
        children: Vec::new(),
        busy: false,
        last_error: Some(other_err.to_owned()),
    });
    assert_eq!(
        resolve_floating_error_toast(
            true,
            Some(ActiveModal::SpaceSettings),
            SettingsTab::General,
            &state,
            &toast,
            None,
        ),
        None
    );
    assert_eq!(
        resolve_floating_error_toast(
            true,
            Some(ActiveModal::PackManager),
            SettingsTab::General,
            &state,
            &toast,
            None,
        ),
        None
    );

    // Logged-out never shows floating toast.
    assert_eq!(
        resolve_floating_error_toast(false, None, SettingsTab::General, &state, &toast, None),
        None
    );
}

#[test]
fn voice_details_popover_toggle_mutual_exclusion_escape_and_disconnect() {
    use super::{
        resolve_escape_action, EscapeAction, EscapeContext, RoomHeaderActionsMenuState,
        SidebarRoomContextMenuState, VoiceDetailsPopoverState,
    };

    let mut popover: Option<VoiceDetailsPopoverState> = None;
    let mut header_menu = RoomHeaderActionsMenuState::open(
        "!room:example.org".into(),
        "#lobby".into(),
        false,
        100.0,
        40.0,
    );
    let mut sidebar_menu = SidebarRoomContextMenuState::open(
        "!room:example.org".into(),
        "#lobby".into(),
        false,
        24.0,
        120.0,
    );

    // Toggle open clears competing popovers/menus (mutual exclusion).
    if popover.take().is_none() {
        sidebar_menu = None;
        header_menu = None;
        popover = Some(VoiceDetailsPopoverState {
            anchor_pos: (180.0, 620.0),
        });
    }
    assert!(popover.is_some());
    assert!(sidebar_menu.is_none());
    assert!(header_menu.is_none());

    // Escape unwind closes the voice details popover before underlying modals/drawers.
    let mut esc = EscapeContext {
        voice_details_popover_open: popover.is_some(),
        has_modal: true,
        encoder_rack_open: true,
        ..Default::default()
    };
    assert_eq!(
        resolve_escape_action(&esc),
        Some(EscapeAction::CloseVoiceDetailsPopover)
    );
    popover = None;
    assert!(popover.is_none());
    esc.voice_details_popover_open = false;
    assert_eq!(resolve_escape_action(&esc), Some(EscapeAction::CloseModal));

    // Toggle open again, then auto-close on call disconnect.
    popover = Some(VoiceDetailsPopoverState {
        anchor_pos: (180.0, 620.0),
    });
    let call_active = false;
    if !call_active {
        popover = None;
    }
    assert!(popover.is_none());
}

#[test]
fn encoder_rack_auto_closes_strictly_on_screenshare_start_transition() {
    use super::should_auto_close_encoder_rack_on_screenshare_start;

    // false -> true while open: auto-closes immediately so live screenshare is visible.
    assert!(should_auto_close_encoder_rack_on_screenshare_start(
        false, true, true
    ));
    // false -> true while already closed: no-op.
    assert!(!should_auto_close_encoder_rack_on_screenshare_start(
        false, true, false
    ));
    // true -> true while open: user manually reopened Encoder tab during active share -> do NOT close.
    assert!(!should_auto_close_encoder_rack_on_screenshare_start(
        true, true, true
    ));
    // true -> false or false -> false: do NOT auto-close.
    assert!(!should_auto_close_encoder_rack_on_screenshare_start(
        true, false, true
    ));
    assert!(!should_auto_close_encoder_rack_on_screenshare_start(
        false, false, true
    ));
}

#[test]
fn double_click_voice_join_triggers_only_for_eligible_voice_rooms() {
    use super::should_join_voice_room_on_click;

    // Single click selects only, never joins.
    assert!(!should_join_voice_room_on_click(
        true,
        1,
        false,
        None,
        "!voice:example.org"
    ));
    // Double click on text room never joins.
    assert!(!should_join_voice_room_on_click(
        false,
        2,
        false,
        None,
        "!text:example.org"
    ));
    // Double click on empty room ID never joins.
    assert!(!should_join_voice_room_on_click(true, 2, false, None, "  "));
    // Double click on voice room when idle joins.
    assert!(should_join_voice_room_on_click(
        true,
        2,
        false,
        None,
        "!voice:example.org"
    ));
    // Double click on voice room when already active in a DIFFERENT room is blocked while in a call.
    assert!(!should_join_voice_room_on_click(
        true,
        2,
        true,
        Some("!other:example.org"),
        "!voice:example.org"
    ));
    // Double click on voice room when already active in that SAME room does NOT duplicate-join.
    assert!(!should_join_voice_room_on_click(
        true,
        2,
        true,
        Some("!voice:example.org"),
        "!voice:example.org"
    ));
}

#[test]
fn members_panel_toggle_mutual_exclusion_and_room_switch_refetch() {
    use super::{
        should_clear_highlight_for_generation, should_refetch_members_on_room_switch,
        transition_open_thread_closes_members, transition_toggle_members_panel,
        transition_toggle_search_panel,
    };

    let mut open = false;
    let mut search_open = false;
    let mut invite_open = false;
    let mut invite_err = None;
    let mut popover = None;

    // Opening members while a thread is open closes the thread and fetches members.
    let cmds = transition_toggle_members_panel(
        &mut open,
        &mut search_open,
        &mut invite_open,
        &mut invite_err,
        &mut popover,
        "!room1:matrix.org",
        Some("$thread-root"),
    );
    assert!(open);
    assert!(!search_open);
    assert_eq!(
        cmds,
        vec![
            CoreCommand::SelectThread(None),
            CoreCommand::FetchRoomMembers {
                room_id: "!room1:matrix.org".to_owned(),
            },
        ]
    );

    // Opening Search closes Members and Thread (3-way mutual exclusion).
    let search_cmds = transition_toggle_search_panel(
        &mut search_open,
        &mut open,
        &mut invite_open,
        &mut invite_err,
        &mut popover,
        "!room1:matrix.org",
        Some("$thread-root"),
    );
    assert!(search_open);
    assert!(!open);
    assert_eq!(search_cmds, vec![CoreCommand::SelectThread(None)]);

    // Opening Members while Search is open closes Search.
    let member_cmds = transition_toggle_members_panel(
        &mut open,
        &mut search_open,
        &mut invite_open,
        &mut invite_err,
        &mut popover,
        "!room1:matrix.org",
        None,
    );
    assert!(open);
    assert!(!search_open);
    assert_eq!(
        member_cmds,
        vec![CoreCommand::FetchRoomMembers {
            room_id: "!room1:matrix.org".to_owned(),
        }]
    );

    // Opening a thread closes both Members and Search and clears invite/popover state.
    search_open = true;
    invite_open = true;
    invite_err = Some("invalid".to_owned());
    transition_open_thread_closes_members(
        &mut open,
        &mut search_open,
        &mut invite_open,
        &mut invite_err,
        &mut popover,
    );
    assert!(!open);
    assert!(!search_open);
    assert!(!invite_open);
    assert!(invite_err.is_none());

    // Highlight generation guard only clears when generation matches.
    assert!(should_clear_highlight_for_generation(3, 3));
    assert!(!should_clear_highlight_for_generation(4, 3));

    // Room switch refetch helper.
    assert!(should_refetch_members_on_room_switch(
        true,
        true,
        "!room2:matrix.org"
    ));
    assert!(!should_refetch_members_on_room_switch(
        false,
        true,
        "!room2:matrix.org"
    ));
    assert!(!should_refetch_members_on_room_switch(
        true,
        false,
        "!room2:matrix.org"
    ));
    assert!(!should_refetch_members_on_room_switch(true, true, "  "));
}

#[test]
fn typing_heartbeat_throttles_within_interval_and_triggers_on_room_switch() {
    let interval = std::time::Duration::from_secs(15);
    assert!(!super::should_send_typing_heartbeat(
        None, "   ", None, interval
    ));
    assert!(super::should_send_typing_heartbeat(
        None, "!r1:hs", None, interval
    ));
    assert!(super::should_send_typing_heartbeat(
        Some("!r1:hs"),
        "!r2:hs",
        Some(std::time::Duration::from_secs(2)),
        interval
    ));
    assert!(!super::should_send_typing_heartbeat(
        Some("!r1:hs"),
        "!r1:hs",
        Some(std::time::Duration::from_secs(5)),
        interval
    ));
    assert!(super::should_send_typing_heartbeat(
        Some("!r1:hs"),
        "!r1:hs",
        Some(std::time::Duration::from_secs(15)),
        interval
    ));
}

#[test]
fn popped_out_stream_reattach_forwards_new_receiver_only_to_matching_open_popout() {
    use super::{
        decide_remote_video_attach, should_forward_attach_to_popout, RemoteVideoAttachAction,
    };
    let popped = ("@bob:localhost:BDEV".to_owned(), "TR_VID_1".to_owned());
    let other = ("@carol:localhost:CDEV".to_owned(), "TR_VID_9".to_owned());
    // Re-attach after reconnect: main shell defers, so the pop-out must get the receiver.
    assert_eq!(
        decide_remote_video_attach(
            &popped,
            Some(&popped),
            std::slice::from_ref(&popped),
            Some(&popped),
            false,
            true,
        ),
        RemoteVideoAttachAction::DeferPoppedOut
    );
    assert!(should_forward_attach_to_popout(
        &popped,
        Some(&popped),
        true
    ));
    assert!(!should_forward_attach_to_popout(
        &other,
        Some(&popped),
        true
    ));
    assert!(!should_forward_attach_to_popout(
        &popped,
        Some(&popped),
        false
    ));
    assert!(!should_forward_attach_to_popout(&popped, None, true));
}

#[test]
fn remote_video_attach_decision_handles_focus_stale_hidden_and_popout() {
    use super::{decide_remote_video_attach, RemoteVideoAttachAction};
    let key_new = ("@alice:localhost:ADEV".to_owned(), "TR_3".to_owned());
    let key_old = ("@alice:localhost:ADEV".to_owned(), "TR_1".to_owned());

    // Fresh attach when active_video_stream is None and stage is visible.
    assert_eq!(
        decide_remote_video_attach(
            &key_new,
            None,
            std::slice::from_ref(&key_new),
            None,
            false,
            true,
        ),
        RemoteVideoAttachAction::AttachNow
    );

    // Stale active_video_stream no longer in available_video_streams still allows focusing new share.
    assert_eq!(
        decide_remote_video_attach(
            &key_new,
            Some(&key_old),
            std::slice::from_ref(&key_new),
            None,
            false,
            true,
        ),
        RemoteVideoAttachAction::AttachNow
    );

    // Another live stream keeps focus.
    assert_eq!(
        decide_remote_video_attach(
            &key_new,
            Some(&key_old),
            &[key_old.clone(), key_new.clone()],
            None,
            false,
            true,
        ),
        RemoteVideoAttachAction::KeepExistingActiveStream
    );

    // Popped-out, hidden window, and hidden/collapsed stage each defer cleanly with distinct reasons.
    assert_eq!(
        decide_remote_video_attach(
            &key_new,
            Some(&key_new),
            std::slice::from_ref(&key_new),
            Some(&key_new),
            false,
            true,
        ),
        RemoteVideoAttachAction::DeferPoppedOut
    );
    assert_eq!(
        decide_remote_video_attach(
            &key_new,
            None,
            std::slice::from_ref(&key_new),
            None,
            true,
            false,
        ),
        RemoteVideoAttachAction::DeferWindowHidden
    );
    assert_eq!(
        decide_remote_video_attach(
            &key_new,
            None,
            std::slice::from_ref(&key_new),
            None,
            false,
            false,
        ),
        RemoteVideoAttachAction::DeferStageHidden
    );
}

#[test]
fn should_clear_local_preview_on_rtc_state_detects_stale_preview_when_inactive() {
    use super::{should_clear_local_preview_on_rtc_state, should_suspend_main_viewport};
    assert!(should_suspend_main_viewport(true));
    assert!(!should_suspend_main_viewport(false));

    // Active screenshare never triggers local preview clear.
    assert!(!should_clear_local_preview_on_rtc_state(
        true, true, true, true, true
    ));
    // Inactive screenshare with clean state does not need clear.
    assert!(!should_clear_local_preview_on_rtc_state(
        false, false, false, false, false
    ));
    // Inactive screenshare with any lingering local preview state triggers clear.
    assert!(should_clear_local_preview_on_rtc_state(
        false, true, false, false, false
    ));
    assert!(should_clear_local_preview_on_rtc_state(
        false, false, true, false, false
    ));
    assert!(should_clear_local_preview_on_rtc_state(
        false, false, false, true, false
    ));
    assert!(should_clear_local_preview_on_rtc_state(
        false, false, false, false, true
    ));
}

#[test]
fn compute_unmuted_unread_total_excludes_muted_rooms() {
    let mut state = ratrix_core::AppState::empty_logged_out();
    state.reduce_backend_event(ratrix_core::BackendEvent::TopologyUpdated {
        spaces: vec![],
        rooms: vec![
            ratrix_core::RoomItem {
                id: "!r1:hs".to_owned(),
                space_id: ratrix_core::SYNTHETIC_DM_SPACE_ID.to_owned(),
                name: "r1".to_owned(),
                topic: String::new(),
                kind: ratrix_core::RoomKind::Text,
                unread_count: 3,
                is_encrypted: false,
                is_direct: false,
                is_invited: false,
                dm_peer_mxid: None,
                active_participants: 0,
                last_activity_ts: None,
            },
            ratrix_core::RoomItem {
                id: "!r2:hs".to_owned(),
                space_id: ratrix_core::SYNTHETIC_DM_SPACE_ID.to_owned(),
                name: "r2".to_owned(),
                topic: String::new(),
                kind: ratrix_core::RoomKind::Text,
                unread_count: 7,
                is_encrypted: false,
                is_direct: false,
                is_invited: false,
                dm_peer_mxid: None,
                active_participants: 0,
                last_activity_ts: None,
            },
        ],
        space_topics: std::collections::BTreeMap::new(),
        space_unjoined_rooms: std::collections::BTreeMap::new(),
        dm_peer_statuses: std::collections::BTreeMap::new(),
    });
    state.reduce_backend_event(ratrix_core::BackendEvent::RoomNotificationModeUpdated {
        room_id: "!r2:hs".to_owned(),
        mode: ratrix_core::RoomNotificationMode::Muted,
    });

    assert_eq!(super::compute_unmuted_unread_total(&state), 3);
}

#[test]
fn stage_fullscreen_and_ringtone_predicates_enforce_call_lifecycle() {
    use super::{
        can_enter_stage_fullscreen, resolve_desired_ringtone, should_exit_stage_fullscreen,
        RingtoneKind,
    };
    use ratrix_core::state::{CallNotificationType, IncomingCallState};

    assert!(!can_enter_stage_fullscreen(false, false));
    assert!(!can_enter_stage_fullscreen(true, false));
    assert!(can_enter_stage_fullscreen(true, true));

    assert!(!should_exit_stage_fullscreen(false, false, false));
    assert!(!should_exit_stage_fullscreen(true, true, true));
    assert!(should_exit_stage_fullscreen(true, false, true));
    assert!(should_exit_stage_fullscreen(true, true, false));

    let inc_dm = IncomingCallState {
        event_id: "$ev1".to_owned(),
        room_id: "!dm:hs".to_owned(),
        room_name: "Alice".to_owned(),
        is_direct: true,
        caller_user_id: "@alice:hs".to_owned(),
        caller_display_name: "Alice".to_owned(),
        notification_type: CallNotificationType::Ring,
        received_ts_ms: 1_000,
        expires_at_ms: 61_000,
        silenced: false,
    };
    assert_eq!(
        resolve_desired_ringtone(Some(&inc_dm), false, false, 0, false),
        Some(RingtoneKind::Incoming)
    );
    let mut inc_silenced = inc_dm.clone();
    inc_silenced.silenced = true;
    assert_eq!(
        resolve_desired_ringtone(Some(&inc_silenced), false, false, 0, false),
        None
    );
    assert_eq!(
        resolve_desired_ringtone(Some(&inc_dm), true, true, 0, false),
        Some(RingtoneKind::OutgoingRingback)
    );
    assert_eq!(
        resolve_desired_ringtone(Some(&inc_dm), true, true, 1, false),
        None
    );
}

#[test]
fn top_banner_selector_enforces_single_slot_strict_priority_and_pending_count() {
    use super::{select_active_top_banner, ActiveTopBannerSelection, TopBannerKind};

    assert_eq!(
        select_active_top_banner(false, false, false, false, false),
        None
    );

    // Strict priority: IncomingCall > Verification > E2eeRecovery > UpdateAvailable.
    assert_eq!(
        select_active_top_banner(true, true, true, true, false),
        Some(ActiveTopBannerSelection {
            active: TopBannerKind::IncomingCall,
            additional_pending: 3,
        })
    );
    assert_eq!(
        select_active_top_banner(false, true, true, true, false),
        Some(ActiveTopBannerSelection {
            active: TopBannerKind::Verification,
            additional_pending: 2,
        })
    );
    assert_eq!(
        select_active_top_banner(false, false, true, true, false),
        Some(ActiveTopBannerSelection {
            active: TopBannerKind::E2eeRecovery,
            additional_pending: 1,
        })
    );

    // Dismissing E2eeRecovery automatically reveals UpdateAvailable with 0 pending.
    assert_eq!(
        select_active_top_banner(false, false, false, true, false),
        Some(ActiveTopBannerSelection {
            active: TopBannerKind::UpdateAvailable,
            additional_pending: 0,
        })
    );

    // Stage fullscreen suppresses non-call banners but keeps IncomingCall visible.
    assert_eq!(
        select_active_top_banner(false, true, true, true, true),
        None
    );
    assert_eq!(
        select_active_top_banner(true, true, true, true, true),
        Some(ActiveTopBannerSelection {
            active: TopBannerKind::IncomingCall,
            additional_pending: 0,
        })
    );
}

#[test]
fn audio_device_toast_state_covers_all_variants_actions_and_generation_timeout() {
    use super::{
        audio_device_toast_copy, resolve_audio_device_toast_effect, AudioDeviceToastAction,
        AudioDeviceToastEffect, AudioDeviceToastState, AUDIO_DEVICE_TOAST_TIMEOUT,
    };
    use crate::rtc_bridge::{RtcViewCommand, UiAudioDeviceDirection, UiAudioDeviceNotice};
    use std::time::Duration;

    let mut toast = AudioDeviceToastState::default();
    assert_eq!(AUDIO_DEVICE_TOAST_TIMEOUT, Duration::from_secs(12));

    // 1. AutoSwitched: [Keep] dismisses, [Revert] pins prior device.
    let auto = UiAudioDeviceNotice::AutoSwitched {
        direction: UiAudioDeviceDirection::Output,
        new_device: "USB Headset".to_owned(),
        previous_device: Some("Speakers".to_owned()),
    };
    let gen1 = toast.show(auto.clone());
    let copy = audio_device_toast_copy(&auto);
    assert_eq!(copy.primary_label, "Keep");
    assert_eq!(copy.secondary_label, "Revert");
    assert_eq!(
        resolve_audio_device_toast_effect(&auto, AudioDeviceToastAction::Primary),
        AudioDeviceToastEffect::DismissOnly
    );
    match resolve_audio_device_toast_effect(&auto, AudioDeviceToastAction::Secondary) {
        AudioDeviceToastEffect::Dispatch(RtcViewCommand::SetAudioOutputDevice(Some(name))) => {
            assert_eq!(name, "Speakers");
        }
        other => panic!("unexpected revert effect: {other:?}"),
    }

    // 2. DefaultChangedPrompt: [Switch] binds new default, [Keep] dismisses.
    let prompt = UiAudioDeviceNotice::DefaultChangedPrompt {
        direction: UiAudioDeviceDirection::Input,
        new_device: "Blue Yeti".to_owned(),
    };
    let gen2 = toast.show(prompt.clone());
    // Stale timer for gen1 must not dismiss gen2.
    assert!(!toast.expire_if_generation(gen1));
    assert!(toast.notice.is_some());
    let copy = audio_device_toast_copy(&prompt);
    assert_eq!(copy.primary_label, "Switch");
    assert_eq!(copy.secondary_label, "Keep");
    match resolve_audio_device_toast_effect(&prompt, AudioDeviceToastAction::Primary) {
        AudioDeviceToastEffect::Dispatch(RtcViewCommand::SetAudioInputDevice(Some(name))) => {
            assert_eq!(name, "Blue Yeti");
        }
        other => panic!("unexpected switch effect: {other:?}"),
    }
    assert_eq!(
        resolve_audio_device_toast_effect(&prompt, AudioDeviceToastAction::Secondary),
        AudioDeviceToastEffect::DismissOnly
    );
    assert!(toast.expire_if_generation(gen2));
    assert!(toast.notice.is_none());

    // 3. Fallback: [OK] dismisses, [Audio Settings] opens Settings -> Audio.
    let fallback = UiAudioDeviceNotice::Fallback {
        direction: UiAudioDeviceDirection::Output,
        fallback_device: "Speakers".to_owned(),
        missing_device: "DAC".to_owned(),
    };
    let copy = audio_device_toast_copy(&fallback);
    assert_eq!(copy.primary_label, "OK");
    assert_eq!(copy.secondary_label, "Audio Settings");
    assert_eq!(
        resolve_audio_device_toast_effect(&fallback, AudioDeviceToastAction::Primary),
        AudioDeviceToastEffect::DismissOnly
    );
    assert_eq!(
        resolve_audio_device_toast_effect(&fallback, AudioDeviceToastAction::Secondary),
        AudioDeviceToastEffect::OpenAudioSettings
    );

    // 4. PinnedReturned: [Switch back] re-pins device, [Keep] dismisses.
    let returned = UiAudioDeviceNotice::PinnedReturned {
        direction: UiAudioDeviceDirection::Output,
        device_name: "DAC".to_owned(),
    };
    let copy = audio_device_toast_copy(&returned);
    assert_eq!(copy.primary_label, "Switch back");
    assert_eq!(copy.secondary_label, "Keep");
    match resolve_audio_device_toast_effect(&returned, AudioDeviceToastAction::Primary) {
        AudioDeviceToastEffect::Dispatch(RtcViewCommand::SetAudioOutputDevice(Some(name))) => {
            assert_eq!(name, "DAC");
        }
        other => panic!("unexpected switch-back effect: {other:?}"),
    }
    assert_eq!(
        resolve_audio_device_toast_effect(&returned, AudioDeviceToastAction::Secondary),
        AudioDeviceToastEffect::DismissOnly
    );

    // Placement across Layouts A/B/C uses compute_loading_toast_bottom_offset.
    assert!(compute_loading_toast_bottom_offset(true, false, LayoutMode::LayoutA, false) > 0.0);
    assert!(compute_loading_toast_bottom_offset(true, false, LayoutMode::LayoutB, false) > 0.0);
    assert!(compute_loading_toast_bottom_offset(true, false, LayoutMode::LayoutC, false) > 0.0);
}

#[test]
fn main_close_to_tray_keeps_popout_alive_clears_active_window_by_id_and_marks_tray_hidden() {
    use std::collections::HashSet;

    use gpui::WindowId;

    use super::{
        resolve_window_closed_by_id, should_close_popout_on_main_window_close,
        PopoutCloseDisposition,
    };
    use crate::desktop_bridge::{resolve_window_close_action, WindowCloseAction};

    let main_id = WindowId::from(10);
    let popout_id = WindowId::from(20);
    let stream_key = ("@bob:hs".to_owned(), "TR_VIDEO".to_owned());

    // minimize_to_tray=true with tray available: HideToTray preserves live pop-out,
    // clears active_window immediately by WindowId, wipes private RAM cache, and marks tray hidden.
    let close_action = resolve_window_close_action(true, true, false);
    assert_eq!(close_action, WindowCloseAction::HideToTray);
    assert!(!should_close_popout_on_main_window_close(close_action));

    let mut internal_popouts = HashSet::new();
    let hide_plan = resolve_window_closed_by_id(
        main_id,
        Some(main_id),
        Some(popout_id),
        Some(stream_key.clone()),
        &mut internal_popouts,
        false,
        true,
        true,
        false,
    );
    assert!(hide_plan.clear_active_window);
    assert!(!hide_plan.clear_popout_window);
    assert!(!hide_plan.clear_popped_out_stream_key);
    assert!(!hide_plan.close_popout_for_quit);
    assert_eq!(
        hide_plan.popout_disposition,
        PopoutCloseDisposition::NotPopout
    );
    assert!(hide_plan.publish_tray_hidden);
    assert!(hide_plan.wipe_private_ram_cache);
    assert!(!hide_plan.quit_app);

    // minimize_to_tray=false: Quit closes pop-out and exits cleanly.
    let quit_action = resolve_window_close_action(false, true, false);
    assert_eq!(quit_action, WindowCloseAction::Quit);
    assert!(should_close_popout_on_main_window_close(quit_action));

    let quit_plan = resolve_window_closed_by_id(
        main_id,
        Some(main_id),
        Some(popout_id),
        Some(stream_key),
        &mut internal_popouts,
        false,
        false,
        true,
        false,
    );
    assert!(quit_plan.clear_active_window);
    assert!(quit_plan.close_popout_for_quit);
    assert!(quit_plan.quit_app);
    assert!(!quit_plan.publish_tray_hidden);
    assert!(!quit_plan.wipe_private_ram_cache);
    assert!(!quit_plan.enter_tray_idle);
}

#[test]
fn resolve_window_closed_enter_tray_idle_handles_internal_popout_and_opening_guard() {
    use super::{resolve_window_closed_by_id, PopoutCloseDisposition};
    use std::collections::HashSet;

    let main_id = gpui::WindowId::from(10u64);
    let popout_id = gpui::WindowId::from(20u64);
    let mut internal_popouts = HashSet::new();

    // Main closes to tray with no popout open -> enters tray idle immediately.
    let main_only = resolve_window_closed_by_id(
        main_id,
        Some(main_id),
        None,
        None,
        &mut internal_popouts,
        false,
        true,
        true,
        false,
    );
    assert!(main_only.enter_tray_idle);

    // Main closes to tray while a popout window is still open -> stays active for popout.
    let main_with_popout = resolve_window_closed_by_id(
        main_id,
        Some(main_id),
        Some(popout_id),
        Some(("@bob:hs".to_owned(), "TR_1".to_owned())),
        &mut internal_popouts,
        false,
        true,
        true,
        false,
    );
    assert!(!main_with_popout.enter_tray_idle);

    // Internal popout close (`close_popout_window_internally` already cleared `popout_window`)
    // while main is hidden in tray -> must still enter tray idle.
    internal_popouts.insert(popout_id);
    let internal_last = resolve_window_closed_by_id(
        popout_id,
        None,
        None,
        Some(("@bob:hs".to_owned(), "TR_1".to_owned())),
        &mut internal_popouts,
        false,
        true,
        true,
        false,
    );
    assert_eq!(
        internal_last.popout_disposition,
        PopoutCloseDisposition::Internal
    );
    assert!(internal_last.enter_tray_idle);
    assert!(!internal_last.quit_app);

    // Closing main or internal popout while `open_or_focus_main_window` is in progress must NOT
    // trigger a spurious tray pause.
    internal_popouts.insert(popout_id);
    let internal_while_opening = resolve_window_closed_by_id(
        popout_id,
        None,
        None,
        None,
        &mut internal_popouts,
        true,
        true,
        true,
        false,
    );
    assert!(!internal_while_opening.enter_tray_idle);

    let main_while_opening = resolve_window_closed_by_id(
        main_id,
        Some(main_id),
        None,
        None,
        &mut internal_popouts,
        true,
        true,
        true,
        false,
    );
    assert!(!main_while_opening.enter_tray_idle);
}

#[test]
fn saved_main_window_geometry_preserves_size_bounds_and_maximized_state() {
    use gpui::{point, px, size, Bounds, WindowBounds};

    use super::SavedMainWindowGeometry;

    let custom = Bounds::new(point(px(120.0), px(80.0)), size(px(1600.0), px(960.0)));
    let windowed =
        SavedMainWindowGeometry::capture(WindowBounds::Windowed(custom), (1280.0, 800.0));
    assert_eq!(windowed.bounds, Some(custom));
    assert_eq!(windowed.size, (1600.0, 960.0));
    assert!(!windowed.maximized);

    let maximized =
        SavedMainWindowGeometry::capture(WindowBounds::Maximized(custom), (1280.0, 800.0));
    assert_eq!(maximized.bounds, Some(custom));
    assert_eq!(maximized.size, (1600.0, 960.0));
    assert!(maximized.maximized);

    // Fullscreen normalizes back to windowed restore bounds so reopen is not trapped.
    let fullscreen =
        SavedMainWindowGeometry::capture(WindowBounds::Fullscreen(custom), (1280.0, 800.0));
    assert_eq!(fullscreen.bounds, Some(custom));
    assert!(!fullscreen.maximized);

    // Degenerate/tiny bounds (e.g. minimized window metrics) fall back to last known size.
    let tiny = Bounds::new(point(px(0.0), px(0.0)), size(px(0.0), px(0.0)));
    let fallback = SavedMainWindowGeometry::capture(WindowBounds::Maximized(tiny), (1440.0, 900.0));
    assert_eq!(fallback.bounds, None);
    assert_eq!(fallback.size, (1440.0, 900.0));
    assert!(fallback.maximized);
}

#[test]
fn reopening_main_window_with_active_popout_preserves_popout_key_without_double_mount() {
    use std::collections::BTreeMap;

    use crate::rtc_bridge::create_ui_video_slot;
    use crate::views::stream_popout::should_show_popout_placeholder;

    use super::{select_initial_active_video_stream, should_mount_initial_main_viewport};

    let popped_key = ("@bob:hs".to_owned(), "TR_1".to_owned());
    let other_key = ("@carol:hs".to_owned(), "TR_2".to_owned());
    let (_tx1, rx1) = create_ui_video_slot();
    let (_tx2, rx2) = create_ui_video_slot();
    let mut streams = BTreeMap::new();
    streams.insert(popped_key.clone(), rx1);
    streams.insert(other_key.clone(), rx2);

    // Hydrating main window while pop-out is live keeps popped_out_stream_key selected and
    // suppresses VideoViewport mounting so Call Stage renders the docked placeholder.
    let selected = select_initial_active_video_stream(&streams, None, Some(&popped_key));
    assert_eq!(selected.as_ref(), Some(&popped_key));
    assert!(should_show_popout_placeholder(
        selected.as_ref(),
        Some(&popped_key)
    ));
    assert!(!should_mount_initial_main_viewport(
        true,
        selected.as_ref(),
        Some(&popped_key),
        true,
    ));

    // Selecting a different non-popped stream or docking back mounts the viewport normally.
    assert!(should_mount_initial_main_viewport(
        true,
        Some(&other_key),
        Some(&popped_key),
        true,
    ));
    let docked = select_initial_active_video_stream(&streams, Some(&other_key), None);
    assert_eq!(docked.as_ref(), Some(&other_key));
    assert!(should_mount_initial_main_viewport(
        true,
        docked.as_ref(),
        None,
        true,
    ));
}

#[test]
fn local_screenshare_preview_restores_across_close_to_tray_cycles_and_respects_watching_preference()
{
    use std::collections::BTreeMap;

    use crate::rtc_bridge::{
        create_ui_video_slot, local_preview_stream_key, UiPixelFormat, UiVideoFrame,
    };

    use super::{
        select_initial_active_video_stream, should_mount_initial_main_viewport, LocalPreviewUiState,
    };

    let local_key = local_preview_stream_key();
    let (tx, coord_rx) = create_ui_video_slot();
    let mut attached_streams = BTreeMap::new();
    attached_streams.insert(local_key.clone(), coord_rx);

    // 1. Reopening from tray with local screenshare active and watching=true mounts VideoViewport
    //    and re-enables backend preview emission.
    let selected = select_initial_active_video_stream(&attached_streams, None, None);
    assert_eq!(selected.as_ref(), Some(&local_key));
    assert!(should_mount_initial_main_viewport(
        true,
        selected.as_ref(),
        None,
        true,
    ));
    let preview_state_watching = LocalPreviewUiState {
        attached: true,
        watching: true,
        ..Default::default()
    };
    assert!(preview_state_watching.effective_backend_enabled(true, true));

    // 2. Reopening from tray when user hid local preview (watching=false) skips viewport mount
    //    and keeps backend preview emission disabled.
    assert!(!should_mount_initial_main_viewport(
        true,
        selected.as_ref(),
        None,
        false,
    ));
    let preview_state_hidden = LocalPreviewUiState {
        attached: true,
        watching: false,
        ..Default::default()
    };
    assert!(!preview_state_hidden.effective_backend_enabled(true, true));

    // 3. Reopening with Call Stage hidden or stream popped out skips main viewport mount.
    assert!(!should_mount_initial_main_viewport(
        false,
        selected.as_ref(),
        None,
        true,
    ));
    assert!(!should_mount_initial_main_viewport(
        true,
        selected.as_ref(),
        Some(&local_key),
        true,
    ));

    // 4. Rapid close-to-tray -> reopen cycles: dropping old VideoViewport's cloned receiver and
    //    clearing pending frames on tray hide never closes the coordinator's shared slot; a newly
    //    mounted VideoViewport clone receives subsequent frames immediately.
    let make_frame = |ts_us: u64| {
        UiVideoFrame::new(
            UiPixelFormat::Bgra,
            4,
            4,
            [16, 0, 0],
            vec![0xFFu8; 4 * 4 * 4],
            ts_us,
        )
        .expect("valid 4x4 BGRA frame")
    };
    for cycle in 0..3u64 {
        let vp_rx = attached_streams
            .get(&local_key)
            .expect("coordinator retains local preview slot")
            .clone();
        tx.send_latest(make_frame(100 + cycle))
            .expect("slot remains open across tray cycles");
        assert_eq!(
            vp_rx.take_latest().map(|f| f.timestamp_us()),
            Some(100 + cycle)
        );
        // Simulate close-to-tray teardown: viewport drops its receiver and backend clears pending.
        drop(vp_rx);
        tx.clear_pending();
    }
}

#[test]
fn popout_close_docks_back_when_main_open_and_unsubscribes_when_main_hidden() {
    use std::collections::HashSet;

    use gpui::WindowId;

    use super::{resolve_window_closed_by_id, PopoutCloseDisposition};

    let main_id = WindowId::from(1);
    let popout_id = WindowId::from(2);
    let stream_key = ("@bob:hs".to_owned(), "TR_1".to_owned());
    let mut internal_popouts = HashSet::new();

    // Main window open -> pop-out X docks back into Call Stage (keep watching).
    let dock_plan = resolve_window_closed_by_id(
        popout_id,
        Some(main_id),
        Some(popout_id),
        Some(stream_key.clone()),
        &mut internal_popouts,
        false,
        true,
        true,
        false,
    );
    assert!(!dock_plan.clear_active_window);
    assert!(dock_plan.clear_popout_window);
    assert!(dock_plan.clear_popped_out_stream_key);
    assert_eq!(
        dock_plan.popout_disposition,
        PopoutCloseDisposition::DockBackIntoMain {
            key: Some(stream_key.clone()),
        }
    );
    assert!(!dock_plan.publish_tray_hidden);
    assert!(!dock_plan.quit_app);

    // Main window hidden in tray -> pop-out X closes and unsubscribes, keeping voice call & tray alive.
    let orphan_plan = resolve_window_closed_by_id(
        popout_id,
        None,
        Some(popout_id),
        Some(stream_key.clone()),
        &mut internal_popouts,
        false,
        true,
        true,
        false,
    );
    assert!(!orphan_plan.clear_active_window);
    assert!(orphan_plan.clear_popout_window);
    assert!(orphan_plan.clear_popped_out_stream_key);
    assert_eq!(
        orphan_plan.popout_disposition,
        PopoutCloseDisposition::StopWatchingOrphaned {
            key: Some(stream_key.clone()),
        }
    );
    assert!(orphan_plan.publish_tray_hidden);
    assert!(!orphan_plan.quit_app);

    // Zero-window cleanup must NOT be skipped when main is already closed and keep_alive is false.
    let quit_plan = resolve_window_closed_by_id(
        popout_id,
        None,
        Some(popout_id),
        Some(stream_key),
        &mut internal_popouts,
        false,
        false,
        true,
        false,
    );
    assert!(quit_plan.quit_app);
}

#[test]
fn popout_dock_back_and_stop_watching_handle_hidden_or_stale_main_window() {
    use std::collections::HashSet;

    use gpui::WindowId;

    use super::{
        resolve_popout_dock_back_action, resolve_popout_stop_watching_action,
        resolve_window_closed_by_id, PopoutCloseDisposition, PopoutDockBackAction,
        PopoutStopWatchingAction,
    };

    assert_eq!(
        resolve_popout_dock_back_action(true),
        PopoutDockBackAction::DockIntoExistingMain
    );
    assert_eq!(
        resolve_popout_dock_back_action(false),
        PopoutDockBackAction::ReopenMainWindow
    );

    assert_eq!(
        resolve_popout_stop_watching_action(true),
        PopoutStopWatchingAction::HandledByMain
    );
    assert_eq!(
        resolve_popout_stop_watching_action(false),
        PopoutStopWatchingAction::UnsubscribeDirectlyAndClearStaleMain
    );

    // When Dock Back starts reopening the main window (`opening_main_window = true`), closing
    // the pop-out internally must not trigger quit or publish a stale hidden tray state.
    let popout_id = WindowId::from(99);
    let mut internal_popouts = HashSet::from([popout_id]);
    let reopening_plan = resolve_window_closed_by_id(
        popout_id,
        None,
        None,
        None,
        &mut internal_popouts,
        true,
        false,
        false,
        false,
    );
    assert_eq!(
        reopening_plan.popout_disposition,
        PopoutCloseDisposition::Internal
    );
    assert!(!reopening_plan.quit_app);
    assert!(!reopening_plan.publish_tray_hidden);
    assert!(internal_popouts.is_empty());
}

#[test]
fn remote_screenshare_end_while_main_hidden_closes_popout_cleanly_preserving_tray_state() {
    use std::collections::HashSet;

    use gpui::WindowId;

    use super::{resolve_window_closed_by_id, PopoutCloseDisposition};

    let popout_id = WindowId::from(42);
    let mut internal_popouts = HashSet::from([popout_id]);

    // Remote sharer stops or call drops -> close_popout_window_internally already cleared
    // popout_window/popped_out_stream_key and registered popout_id in internal_popouts.
    let plan = resolve_window_closed_by_id(
        popout_id,
        None,
        None,
        None,
        &mut internal_popouts,
        false,
        true,
        true,
        false,
    );
    assert!(internal_popouts.is_empty());
    assert_eq!(plan.popout_disposition, PopoutCloseDisposition::Internal);
    assert!(!plan.clear_active_window);
    assert!(!plan.clear_popout_window);
    assert!(plan.publish_tray_hidden);
    assert!(!plan.quit_app);
}

#[test]
fn show_window_action_is_idempotent_when_visible_and_focused_and_restores_otherwise() {
    use super::{resolve_show_window_action, ShowWindowAction};

    // Hidden in tray (no window) -> recreate & focus.
    assert_eq!(
        resolve_show_window_action(false, false, false),
        ShowWindowAction::OpenNew
    );
    // Visible and focused -> idempotent no-op (never hides or flickers).
    assert_eq!(
        resolve_show_window_action(true, true, true),
        ShowWindowAction::NoopAlreadyFocused
    );
    // Visible but unfocused / behind another window / on another workspace -> raise & focus.
    assert_eq!(
        resolve_show_window_action(true, true, false),
        ShowWindowAction::ActivateExisting
    );
    // Minimized or Wayland Suspended -> restore & focus.
    assert_eq!(
        resolve_show_window_action(true, false, false),
        ShowWindowAction::ActivateExisting
    );
    assert_eq!(
        resolve_show_window_action(true, false, true),
        ShowWindowAction::ActivateExisting
    );
}

#[test]
fn can_auto_mark_room_read_enforces_all_visibility_and_focus_conditions() {
    use super::{can_auto_mark_room_read, AutoReadEligibility};

    let base = AutoReadEligibility {
        logged_in: true,
        has_active_room: true,
        main_window_hidden: false,
        main_window_active: true,
        viewing_stage_fullscreen: false,
        layout_b_drawer_collapsed: false,
        main_timeline_scrolled_up: false,
    };
    assert!(can_auto_mark_room_read(base));

    assert!(!can_auto_mark_room_read(AutoReadEligibility {
        logged_in: false,
        ..base
    }));
    assert!(!can_auto_mark_room_read(AutoReadEligibility {
        has_active_room: false,
        ..base
    }));
    assert!(!can_auto_mark_room_read(AutoReadEligibility {
        main_window_hidden: true,
        ..base
    }));
    assert!(!can_auto_mark_room_read(AutoReadEligibility {
        main_window_active: false,
        ..base
    }));
    assert!(!can_auto_mark_room_read(AutoReadEligibility {
        viewing_stage_fullscreen: true,
        ..base
    }));
    assert!(!can_auto_mark_room_read(AutoReadEligibility {
        layout_b_drawer_collapsed: true,
        ..base
    }));
    assert!(!can_auto_mark_room_read(AutoReadEligibility {
        main_timeline_scrolled_up: true,
        ..base
    }));
}

#[test]
fn auto_read_generation_cancels_on_occlusion_and_schedules_on_restore() {
    use super::{reconcile_auto_read_generation, AutoReadTransition};

    // Focus/visibility/fullscreen/drawer occlusion cancels pending 600ms timer.
    assert_eq!(
        reconcile_auto_read_generation(7, true, false),
        (8, AutoReadTransition::Cancel)
    );
    // Restoring visibility/focus/drawer schedules flush without discarding next generation.
    assert_eq!(
        reconcile_auto_read_generation(8, false, true),
        (8, AutoReadTransition::Schedule)
    );
    // Stable states are no-ops.
    assert_eq!(
        reconcile_auto_read_generation(8, true, true),
        (8, AutoReadTransition::Noop)
    );
    assert_eq!(
        reconcile_auto_read_generation(8, false, false),
        (8, AutoReadTransition::Noop)
    );
    // Wrap-around safety.
    assert_eq!(
        reconcile_auto_read_generation(u64::MAX, true, false),
        (0, AutoReadTransition::Cancel)
    );
}

#[test]
fn main_window_options_sets_desktop_app_id() {
    use gpui::{bounds, point, px, size, WindowBounds};

    use super::{main_window_options, MAIN_WINDOW_APP_ID};

    assert_eq!(MAIN_WINDOW_APP_ID, "dev.ratrix.Ratrix");
    let opts = main_window_options(WindowBounds::Windowed(bounds(
        point(px(0.0), px(0.0)),
        size(px(1280.0), px(800.0)),
    )));
    assert_eq!(opts.app_id.as_deref(), Some("dev.ratrix.Ratrix"));
}

#[test]
fn hide_to_tray_ringtone_handoff_preserves_outgoing_ringback_for_coordinator_stop_on_decline() {
    use super::coordinator::handoff_shell_ringtone_to_coordinator;
    use super::resolve_desired_ringtone;
    use crate::desktop_bridge::RingtoneKind;

    let mut coord_outgoing: Option<String> = None;
    let mut coord_active: Option<RingtoneKind> = None;

    // Shell started outgoing DM ringback and hid to tray before the next RtcEvent::StateChanged.
    handoff_shell_ringtone_to_coordinator(
        &mut coord_outgoing,
        &mut coord_active,
        Some("!dm:hs".to_owned()),
        Some(RingtoneKind::OutgoingRingback),
    );
    assert_eq!(coord_outgoing.as_deref(), Some("!dm:hs"));
    assert_eq!(coord_active, Some(RingtoneKind::OutgoingRingback));

    // When MSC4310 decline arrives in tray, coordinator clears outgoing_ringing_room_id and
    // sees desired (None) != coord_active (Some(OutgoingRingback)), dispatching StopRingtone.
    coord_outgoing = None;
    let desired = resolve_desired_ringtone(None, true, coord_outgoing.is_some(), 0, false);
    assert_eq!(desired, None);
    assert_ne!(desired, coord_active);
}

#[test]
fn profile_popover_toggle_submenu_selection_and_escape_unwind() {
    use ratrix_core::{AppState, CoreCommand, SelectableUserStatus};

    use super::{
        close_profile_popover_state, resolve_escape_action, select_profile_status_transition,
        toggle_profile_popover_state, toggle_profile_status_submenu_state, EscapeAction,
        EscapeContext, ProfilePopoverState,
    };

    let mut popover: Option<ProfilePopoverState> = None;
    let mut state = AppState::empty_logged_out();
    assert_eq!(state.user_status, SelectableUserStatus::Online);

    // 1. Open bottom-left profile popover.
    assert!(toggle_profile_popover_state(&mut popover, (42.0, 680.0)));
    assert_eq!(
        popover,
        Some(ProfilePopoverState {
            anchor_pos: (42.0, 680.0),
            status_menu_open: false,
        })
    );

    // 2. Toggle status submenu open, select each of the 3 statuses, verify optimistic update +
    //    CoreCommand::SetUserStatus + submenu closes cleanly.
    for status in [
        SelectableUserStatus::DoNotDisturb,
        SelectableUserStatus::Invisible,
        SelectableUserStatus::Online,
    ] {
        assert!(toggle_profile_status_submenu_state(&mut popover));
        assert!(popover.unwrap().status_menu_open);
        let cmd = select_profile_status_transition(&mut popover, &mut state, status);
        assert_eq!(cmd, CoreCommand::SetUserStatus(status));
        assert_eq!(state.user_status, status);
        assert!(!popover.unwrap().status_menu_open);
    }

    // 3. Escape resolves CloseProfilePopover before underlying modals, and close clears slot.
    let esc = EscapeContext {
        profile_popover_open: popover.is_some(),
        has_modal: true,
        ..Default::default()
    };
    assert_eq!(
        resolve_escape_action(&esc),
        Some(EscapeAction::CloseProfilePopover)
    );
    assert!(close_profile_popover_state(&mut popover));
    assert!(popover.is_none());

    // 4. Re-opening and clicking again toggles closed.
    assert!(toggle_profile_popover_state(&mut popover, (42.0, 680.0)));
    assert!(!toggle_profile_popover_state(&mut popover, (42.0, 680.0)));
    assert!(popover.is_none());
}

#[test]
fn dnd_suppresses_desktop_notifications_and_incoming_ringtone_while_online_and_invisible_preserve()
{
    use ratrix_core::{
        state::{CallNotificationType, IncomingCallState},
        SelectableUserStatus,
    };

    use super::resolve_desired_ringtone;
    use crate::desktop_bridge::{should_emit_desktop_notification_for_status, RingtoneKind};

    let incoming = IncomingCallState {
        event_id: "$ring-dnd".to_owned(),
        room_id: "!dm:hs".to_owned(),
        room_name: "Bob".to_owned(),
        is_direct: true,
        caller_user_id: "@bob:hs".to_owned(),
        caller_display_name: "Bob".to_owned(),
        notification_type: CallNotificationType::Ring,
        received_ts_ms: 1_000,
        expires_at_ms: 61_000,
        silenced: false,
    };

    // Do Not Disturb suppresses desktop notifications and incoming ringtone audio.
    assert!(!should_emit_desktop_notification_for_status(
        true,
        SelectableUserStatus::DoNotDisturb,
        false,
        "!a",
        "!b",
    ));
    assert_eq!(
        resolve_desired_ringtone(Some(&incoming), false, false, 0, true),
        None
    );

    // Online and Invisible preserve normal desktop notifications and incoming ringtone rules.
    for status in [
        SelectableUserStatus::Online,
        SelectableUserStatus::Invisible,
    ] {
        assert!(should_emit_desktop_notification_for_status(
            true, status, false, "!a", "!b",
        ));
        assert!(!should_emit_desktop_notification_for_status(
            true, status, true, "!a", "!a",
        ));
        assert_eq!(
            resolve_desired_ringtone(Some(&incoming), false, false, 0, status.is_dnd()),
            Some(RingtoneKind::Incoming)
        );
    }
}

#[test]
fn tray_tooltip_reflects_call_mute_deafen_and_disconnect_state() {
    use super::coordinator::build_tray_tooltip_with_rtc;
    use crate::{UiCallConnectionState, UiRtcState};

    let state = AppState::empty_logged_out();
    let mut rtc = UiRtcState::default();

    // Idle call: base tooltip without call suffix.
    let idle_tip = build_tray_tooltip_with_rtc(&state, &rtc);
    assert!(!idle_tip.contains("Call ["));

    // Active live call -> [LIVE].
    rtc.connection = UiCallConnectionState::Connected;
    assert!(build_tray_tooltip_with_rtc(&state, &rtc).ends_with("· Call [LIVE]"));

    // Global ToggleMute while minimized to tray -> [MUTED].
    rtc.mic_muted = true;
    assert!(build_tray_tooltip_with_rtc(&state, &rtc).ends_with("· Call [MUTED]"));

    // Global ToggleDeafen while minimized to tray -> [DEAFENED] takes precedence.
    rtc.deafened = true;
    assert!(build_tray_tooltip_with_rtc(&state, &rtc).ends_with("· Call [DEAFENED]"));

    // Global DisconnectCall while minimized to tray -> returns to idle tooltip.
    rtc.connection = UiCallConnectionState::Idle;
    assert_eq!(build_tray_tooltip_with_rtc(&state, &rtc), idle_tip);
}

#[test]
fn compute_any_window_visible_keeps_true_while_popout_remains_open() {
    use super::coordinator::compute_any_window_visible;

    assert!(!compute_any_window_visible(false, false));
    assert!(compute_any_window_visible(true, false));
    assert!(compute_any_window_visible(false, true));
    assert!(compute_any_window_visible(true, true));
}
