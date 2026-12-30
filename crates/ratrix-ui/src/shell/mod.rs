//! Root GPUI application shell, App-level ForegroundCoordinator, and window bootstrap.

mod composer_and_media;
mod coordinator;
mod modals_and_nav;
mod render;
mod rtc_actions;
mod state_helpers;
mod state_sync;
#[cfg(test)]
mod tests;

pub use crate::updater_bridge::*;
#[allow(unused_imports)]
use coordinator::*;
pub use coordinator::{
    build_perf_screenshare_config, compute_unmuted_unread_total, run_app, run_app_with_options,
    run_app_with_updater, ShellLaunchOptions,
};
pub(crate) use coordinator::{
    close_popout_window_internally, dock_back_popout_window, stop_watching_popout_stream,
};
#[allow(unused_imports)]
use state_helpers::*;
pub use state_helpers::{
    audio_device_toast_copy, can_auto_mark_room_read, can_enter_stage_fullscreen,
    close_profile_popover_state, compute_loading_toast_bottom_offset, private_asset_key,
    reconcile_auto_read_generation, reconcile_room_leave_ui_state,
    resolve_audio_device_toast_effect, resolve_desired_ringtone, resolve_escape_action,
    select_active_top_banner, select_profile_status_transition,
    should_auto_close_encoder_rack_on_screenshare_start, should_clear_highlight_for_generation,
    should_clear_local_preview_on_rtc_state, should_exit_stage_fullscreen,
    should_join_voice_room_on_click, should_lazy_fetch_pinned_on_room_switch,
    should_refetch_members_on_room_switch, should_send_typing_heartbeat,
    should_suspend_main_viewport, toggle_profile_popover_state,
    toggle_profile_status_submenu_state, transition_open_thread_closes_members,
    transition_toggle_members_panel, transition_toggle_search_panel, ActiveAudioPlaybackState,
    ActiveResizeDrag, ActiveTopBannerSelection, AttachmentDownloadStatus, AudioDeviceToastAction,
    AudioDeviceToastCopy, AudioDeviceToastEffect, AudioDeviceToastState, AutoReadEligibility,
    AutoReadTransition, AutocompleteState, ErrorToastState, EscapeAction, EscapeContext,
    LocalPreviewUiState, ProfilePopoverState, RoomHeaderActionsMenuState,
    SidebarRoomContextMenuState, SpaceHeaderActionsMenuState, TopBannerKind,
    VoiceDetailsPopoverState, AUDIO_DEVICE_TOAST_TIMEOUT,
};
#[allow(unused_imports)]
pub(crate) use state_helpers::{
    decide_remote_video_attach, should_forward_attach_to_popout, RemoteVideoAttachAction,
};

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    path::PathBuf,
    sync::Arc,
    time::Instant,
};

use gpui::{
    actions, prelude::*, px, ClipboardItem, Context, Entity, FocusHandle, Focusable, ListAlignment,
    ListState, Subscription, Window,
};
use ratrix_core::{AppState, AuthState, CoreCommand, SecretString, UiBridge};

use crate::{
    components::text_input::{InputEvent, MonoTextInput},
    composer_state::{
        DraftDebounceTimer, DraftSyncTracker, StagedAttachmentQueue, VoiceNoteRecorderUiState,
    },
    desktop_bridge::{DesktopBridge, DesktopCommand, RingtoneKind},
    fullscreen_chrome::FullscreenChromeState,
    keybindings::{
        resolve_keybind_dispatch, resolve_next_unread_room_id, KeyDispatchContext, KeybindAction,
        KeybindRecordOutcome, KeybindRecorderState, KeybindingsConfig,
    },
    layouts::shared::{DEFAULT_LAYOUT_B_DRAWER_WIDTH_PX, DEFAULT_STAGE_SPLIT_RATIO},
    lightbox::LightboxState,
    media_assets::UiImageCache,
    modals::{
        dm_modal::DmModalFormState,
        forward_modal::ForwardModalFormState,
        gpu_setup_modal::GpuSetupFormState,
        pack_manager_modal::PackManagerFormState,
        quick_share_modal::QuickShareConfigFormState,
        room_modal::RoomModalFormState,
        room_settings_modal::RoomSettingsModalState,
        settings_modal::{
            can_submit_recovery_key, RecoveryResetConfirmState, RoomKeyBackupFormState, SettingsTab,
        },
        space_invite_modal::SpaceInviteModalFormState,
        space_modal::CreateSpaceFormState,
        space_settings_modal::SpaceSettingsModalState,
        user_profile_modal::UserProfileTarget,
        verification_modal::VerificationFormState,
    },
    quick_jump::RecentNavHistory,
    repaint_gate::TelemetrySlot,
    rtc_bridge::{
        is_local_preview_stream_key, local_preview_stream_key, should_show_dual_gpu_modal,
        ActiveRendererProviderFn, RtcViewBridge, RtcViewCommand, UiActiveRendererInfo, UiMicMeter,
        UiRtcState, UiVideoFrameReceiver,
    },
    timeline_state::{
        compute_row_date_dividers, compute_row_groupings_with_dividers,
        compute_row_groupings_with_dividers_and_unread, format_read_receipts_summary,
        should_show_unread_divider_before, should_trigger_scroll_top_paginate,
        TimelineRowFingerprint,
    },
    typing_idle::TypingIdleTimer,
    views::{
        account_settings::AccountSettingsState,
        call_stage::{
            CallStageOverride, RemoteStreamContextMenuState, ScreenshareAudioWarningState,
        },
        emoji_picker::{EmojiPickerState, PickerTarget},
        encoder_rack::EncoderRackFormState,
        login_view::{
            resolve_login_submit_action, LoginAuthMode, LoginField, LoginFormState,
            LoginSubmitAction, SessionBootstrapInfo,
        },
        members_panel::MemberActionPopoverState,
        participant_mixer::ParticipantMixerPopoverState,
        search_and_pins::PinnedPopoverState,
        soundboard_panel::SoundboardPanelState,
        video_viewport::VideoViewport,
    },
};

actions!(
    ratrix_shell,
    [
        OpenSettings,
        CloseModal,
        ToggleQuickJump,
        QuickSwitcherNext,
        QuickSwitcherPrev,
        ToggleRoomSearch,
        ToggleStageFullscreen,
        QuitApp
    ]
);

/// Desktop `app_id` (Wayland) / `WM_CLASS` (X11) for the primary Ratrix window.
/// Matches `assets/linux/dev.ratrix.Ratrix.desktop`.
pub const MAIN_WINDOW_APP_ID: &str = "dev.ratrix.Ratrix";

pub(crate) fn accept_in_app_keybind_trigger_from_view(
    action: KeybindAction,
    cx: &mut gpui::App,
) -> bool {
    coordinator::accept_in_app_keybind_trigger(action, cx)
}

struct WindowLifecycleState {
    tray_available: bool,
    main_window_hidden: bool,
    main_window_active: bool,
    stage_fullscreen_entered_os: bool,
    fullscreen_chrome: FullscreenChromeState,
    active_resize_drag: Option<ActiveResizeDrag>,
    next_txn_seq: u64,
}

struct TimelineSyncState {
    prev_main_room_id: String,
    prev_main_fps: Vec<TimelineRowFingerprint>,
    prev_main_has_typing_strip: bool,
    prev_thread_scope_id: String,
    prev_thread_fps: Vec<TimelineRowFingerprint>,
    last_seen_verification_flow_id: Option<String>,
    auto_read_generation: u64,
    auto_read_last_dispatched: Option<(String, String)>,
    initial_short_backfill_rooms: HashSet<String>,
}

struct ToastAndUpdateState {
    error_toast: ErrorToastState,
    audio_device_toast: AudioDeviceToastState,
    update_status: UpdateUiStatus,
    update_bridge: Option<UpdateUiBridge>,
    update_banner_dismissed_version: Option<String>,
    update_toast: Option<String>,
}

struct ComposerRuntimeState {
    mention_members_fetched_rooms: HashSet<String>,
    avatar_members_fetched_rooms: HashSet<String>,
    local_typing_room_id: Option<String>,
    last_typing_sent_at: Option<Instant>,
    typing_idle: TypingIdleTimer,
    typing_expiry_generation: u64,
    draft_sync: DraftSyncTracker,
    draft_debounce: DraftDebounceTimer,
}

pub struct RatrixShell {
    state: Arc<AppState>,
    rtc_state: Arc<UiRtcState>,
    bridge: UiBridge,
    rtc_bridge: RtcViewBridge,
    desktop_bridge: DesktopBridge,
    mic_meter: UiMicMeter,
    mic_meter_streaming: bool,
    telemetry_slot: TelemetrySlot,
    connection_health_pill: crate::style::ConnectionHealthPillState,
    active_modal: Option<ActiveModal>,
    pub user_profile_target: Option<UserProfileTarget>,
    pub settings_tab: SettingsTab,
    pub keybindings: KeybindingsConfig,
    pub keybind_recorder: KeybindRecorderState,
    pub show_raw_alsa_plugins: bool,
    focus_handle: FocusHandle,
    pub login_form: LoginFormState,
    pub verification_form: VerificationFormState,
    pub pack_manager_form: PackManagerFormState,
    pub room_modal_form: RoomModalFormState,
    pub forward_modal_form: ForwardModalFormState,
    pub public_rooms_debounce_gen: u64,
    pub dm_modal_form: DmModalFormState,
    pub people_search_debounce_gen: u64,
    pub create_space_form: CreateSpaceFormState,
    pub space_invite_form: SpaceInviteModalFormState,
    pub space_settings_form: SpaceSettingsModalState,
    pub room_settings_form: RoomSettingsModalState,
    pub account_settings_form: AccountSettingsState,
    pub emoji_picker: EmojiPickerState,
    pub encoder_rack_form: EncoderRackFormState,
    pub quick_share_form: QuickShareConfigFormState,
    pub gpu_setup_form: GpuSetupFormState,
    pub ptt_shortcut_input: Entity<MonoTextInput>,
    pub recovery_key_input: Entity<MonoTextInput>,
    pub recovery_key_revealed: bool,
    pub recovery_reset_confirm: RecoveryResetConfirmState,
    pub room_key_backup_form: RoomKeyBackupFormState,
    pub inline_edit_target: Option<(String, String)>,
    pub inline_edit_input: Entity<MonoTextInput>,
    pub pending_redact_target: Option<(String, String)>,
    pub room_header_actions_menu: Option<RoomHeaderActionsMenuState>,
    pub space_header_actions_menu: Option<SpaceHeaderActionsMenuState>,
    pub sidebar_room_context_menu: Option<SidebarRoomContextMenuState>,
    pub voice_details_popover: Option<VoiceDetailsPopoverState>,
    pub profile_popover: Option<ProfilePopoverState>,
    pub participant_mixer_popover: Option<ParticipantMixerPopoverState>,
    pub members_panel_open: bool,
    pub members_invite_open: bool,
    pub members_invite_input: Entity<MonoTextInput>,
    pub members_invite_error: Option<String>,
    pub member_action_popover: Option<MemberActionPopoverState>,
    pub member_moderation_reason_input: Entity<MonoTextInput>,
    pub member_custom_pl_input: Entity<MonoTextInput>,
    pub search_panel_open: bool,
    pub search_input: Entity<MonoTextInput>,
    pub search_jump_notice: Option<String>,
    search_debounce_generation: u64,
    pub pinned_popover: Option<PinnedPopoverState>,
    pub highlighted_event_id: Option<(String, String)>,
    pub pending_jump_event: Option<(String, String)>,
    pub highlight_generation: u64,
    pub reaction_picker_target: Option<(String, String)>,
    pub reaction_picker_filter: Entity<MonoTextInput>,
    pub video_viewport: Entity<VideoViewport>,
    pub active_video_stream: Option<(String, String)>,
    pub available_video_streams: Vec<(String, String)>,
    pub popped_out_stream_key: Option<(String, String)>,
    pub local_preview: LocalPreviewUiState,
    pub remote_stream_context_menu: Option<RemoteStreamContextMenuState>,
    pub call_stage_override: CallStageOverride,
    pub stage_fullscreen: bool,
    pub stage_split_ratio: f32,
    pub layout_b_drawer_width_px: f32,
    pub outgoing_ringing_room_id: Option<String>,
    pub(super) call_connected_at: Option<(String, Instant)>,
    pub(super) call_starter_mxid: Option<String>,
    active_ringtone: Option<RingtoneKind>,
    incoming_call_timer_gen: u64,
    pub encoder_rack_open: bool,
    pub quick_share_modal_open: bool,
    pub screenshare_audio_popover_open: bool,
    pub telemetry_hud_expanded: bool,
    pub screenshare_audio_warning: ScreenshareAudioWarningState,
    pub soundboard_panel: SoundboardPanelState,
    pub soundboard_panel_open: bool,
    pub main_autocomplete: AutocompleteState,
    pub main_mention_autocomplete: AutocompleteState,
    pub thread_autocomplete: AutocompleteState,
    pub thread_mention_autocomplete: AutocompleteState,
    pub composer_input: Entity<MonoTextInput>,
    pub thread_composer_input: Entity<MonoTextInput>,
    pub staged_attachments: StagedAttachmentQueue,
    pub pending_stage_room_id: Option<String>,
    pub composer_error_notice: Option<String>,
    pub voice_note_recorder: VoiceNoteRecorderUiState,
    pub quick_jump_input: Entity<MonoTextInput>,
    pub quick_jump_selected_idx: usize,
    pub recent_nav_history: RecentNavHistory,
    pub main_timeline_list: ListState,
    pub thread_timeline_list: ListState,
    pub main_timeline_scrolled_up: bool,
    pub main_unread_while_scrolled: usize,
    pub attachment_downloads: HashMap<(String, String), AttachmentDownloadStatus>,
    pub pending_attachment_saves: HashMap<(String, String), PathBuf>,
    pub in_flight_attachment_saves: HashMap<String, (String, String)>,
    pub pending_audio_play: Option<(String, String)>,
    pub active_audio_playback: Option<ActiveAudioPlaybackState>,
    pub audio_playback_error: Option<(String, String, String)>,
    pub desktop_error_notice: Option<String>,
    pub copied_feedback_key: Option<String>,
    copied_feedback_generation: u64,
    pub media_assets: UiImageCache,
    pub private_image_assets: UiImageCache,
    pub lightbox: Option<LightboxState>,
    pub lightbox_generation: u64,
    pub diagnostic_log_path: Option<PathBuf>,
    active_renderer_provider: Option<ActiveRendererProviderFn>,
    active_renderer: Option<UiActiveRendererInfo>,
    window_lifecycle: WindowLifecycleState,
    timeline_sync: TimelineSyncState,
    toasts_and_updates: ToastAndUpdateState,
    whats_new_modal: Option<(crate::whats_new::ResolvedWhatsNew, bool)>,
    composer_runtime: ComposerRuntimeState,
    _subscriptions: Vec<Subscription>,
}

impl RatrixShell {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        initial_state: Arc<AppState>,
        initial_rtc_state: Arc<UiRtcState>,
        initial_mic_meter: UiMicMeter,
        initial_video_streams: &BTreeMap<(String, String), UiVideoFrameReceiver>,
        initial_local_preview_watching: bool,
        initial_popped_out_stream_key: Option<(String, String)>,
        preferred_active_video_stream: Option<(String, String)>,
        bridge: UiBridge,
        rtc_bridge: RtcViewBridge,
        desktop_bridge: DesktopBridge,
        tray_available: bool,
        session_bootstrap: SessionBootstrapInfo,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let focus_handle = cx.focus_handle();
        let login_form = LoginFormState::new(session_bootstrap, cx);
        let verification_form = VerificationFormState::new(cx);
        let pack_manager_form = PackManagerFormState::new(cx);
        let room_modal_form = RoomModalFormState::new(cx);
        let forward_modal_form = ForwardModalFormState::new(cx);
        let dm_modal_form = DmModalFormState::new(cx);
        let create_space_form = CreateSpaceFormState::new(cx);
        let space_invite_form = SpaceInviteModalFormState::new(cx);
        let space_settings_form = SpaceSettingsModalState::new(cx);
        let main_window_active = window.is_window_active();
        let room_settings_form = RoomSettingsModalState::new(cx);
        let account_settings_form = AccountSettingsState::new(cx);
        let emoji_picker = EmojiPickerState::new(cx);
        let encoder_rack_form = EncoderRackFormState::new(
            initial_rtc_state.graphics_prefs.default_encoder_backend,
            initial_rtc_state.graphics_prefs.default_screenshare_codec,
            &initial_rtc_state.hardware,
            &initial_rtc_state.screenshare_audio_filter,
            cx,
        );
        let quick_share_form = QuickShareConfigFormState::new(&initial_rtc_state.quick_share, cx);
        let soundboard_panel = SoundboardPanelState::new(cx);
        let gpu_setup_form = GpuSetupFormState::from_hardware(&initial_rtc_state.hardware);
        let ptt_trigger = initial_rtc_state.ptt_config.preferred_trigger.clone();
        let ptt_shortcut_input = cx.new(|cx| {
            let mut input =
                MonoTextInput::new("Shortcut (e.g. Control+Alt+v or F13)", false, true, cx);
            input.set_text(ptt_trigger, cx);
            input
        });
        let recovery_key_input =
            cx.new(|cx| MonoTextInput::new("Enter 4S Recovery Key", true, true, cx));
        let room_key_backup_form = RoomKeyBackupFormState::new(cx);
        let inline_edit_input =
            cx.new(|cx| MonoTextInput::new_multiline("Edit message...", false, cx));
        let reaction_picker_filter =
            cx.new(|cx| MonoTextInput::new("Filter reactions or :shortcode:...", false, true, cx));
        let video_viewport = cx.new(|_| {
            VideoViewport::new().with_bounds_reporter(Arc::new(report_main_viewport_bounds))
        });

        let composer_input = cx.new(|cx| {
            MonoTextInput::new_multiline("Message room...", false, cx)
                .with_border(false)
                .with_image_paste(true)
        });
        let thread_composer_input = cx.new(|cx| {
            MonoTextInput::new_multiline("Reply in thread...", false, cx).with_border(false)
        });
        let quick_jump_input = cx.new(|cx| {
            MonoTextInput::new(
                "Jump to channel, DM, or space... (@ # ! *)",
                false,
                true,
                cx,
            )
            .with_border(false)
        });
        let mut recent_nav_history = RecentNavHistory::new();
        if matches!(initial_state.auth, AuthState::LoggedIn(_)) {
            if !initial_state.active_space_id.trim().is_empty() {
                recent_nav_history.record_space(&initial_state.active_space_id);
            }
            if !initial_state.active_room_id.trim().is_empty() {
                recent_nav_history.record_room(&initial_state.active_room_id);
            }
        }
        let members_invite_input =
            cx.new(|cx| MonoTextInput::new("@user:matrix.org", false, true, cx));
        let member_moderation_reason_input =
            cx.new(|cx| MonoTextInput::new("Reason (optional)", false, false, cx));
        let member_custom_pl_input = cx.new(|cx| MonoTextInput::new("PL (0-100)", false, true, cx));
        let search_input = cx.new(|cx| MonoTextInput::new("Search messages...", false, false, cx));

        let initial_main_items = initial_state.main_timeline_for_active_room();
        let initial_main_dividers = compute_row_date_dividers(&initial_main_items);
        let initial_read_state = initial_state.room_read_state_for(&initial_state.active_room_id);
        let initial_unread_after =
            initial_read_state.and_then(|rs| rs.unread_divider_after_event_id.as_deref());
        let initial_main_groupings = compute_row_groupings_with_dividers_and_unread(
            &initial_main_items,
            &initial_main_dividers,
            initial_unread_after,
            false,
        );
        let mut initial_main_fps = Vec::with_capacity(initial_main_items.len());
        let mut prev_main_event_id: Option<&str> = None;
        for ((item, grouping), divider) in initial_main_items
            .into_iter()
            .zip(initial_main_groupings)
            .zip(initial_main_dividers)
        {
            let show_unread =
                should_show_unread_divider_before(prev_main_event_id, initial_unread_after);
            let receipt_summary = initial_read_state
                .and_then(|rs| rs.receipts_by_event.get(&item.event_id))
                .and_then(|users| format_read_receipts_summary(users));
            prev_main_event_id = Some(item.event_id.as_str());
            initial_main_fps.push(
                TimelineRowFingerprint::from_item(item)
                    .with_grouping(grouping)
                    .with_date_divider(divider)
                    .with_read_state(show_unread, receipt_summary),
            );
        }
        let initial_thread_items = initial_state.thread_timeline_for_active_room();
        let initial_thread_dividers = compute_row_date_dividers(&initial_thread_items);
        let initial_thread_groupings = compute_row_groupings_with_dividers(
            &initial_thread_items,
            &initial_thread_dividers,
            true,
        );
        let initial_thread_fps: Vec<TimelineRowFingerprint> = initial_thread_items
            .into_iter()
            .zip(initial_thread_groupings)
            .zip(initial_thread_dividers)
            .map(|((item, grouping), divider)| {
                TimelineRowFingerprint::from_item(item)
                    .with_grouping(grouping)
                    .with_date_divider(divider)
            })
            .collect();

        let main_timeline_list =
            ListState::new(initial_main_fps.len(), ListAlignment::Bottom, px(240.0));
        // Align Thread Drawer from the top so 1-message / short threads never sit at the bottom
        // with empty dead space above them.
        let thread_timeline_list =
            ListState::new(initial_thread_fps.len(), ListAlignment::Top, px(160.0));

        // Track scroll-up state for Jump-to-Latest pill and auto-paginate backward at index 0.
        let weak_for_scroll = cx.weak_entity();
        main_timeline_list.set_scroll_handler(move |event, _window, cx| {
            let _ = weak_for_scroll.update(cx, |shell, cx| {
                let was_scrolled = shell.main_timeline_scrolled_up;
                shell.main_timeline_scrolled_up = event.is_scrolled;
                if !event.is_scrolled {
                    shell.main_unread_while_scrolled = 0;
                    shell.schedule_auto_mark_room_read(cx);
                } else if !was_scrolled {
                    shell.cancel_auto_mark_room_read();
                }
                let room_id = shell.state.active_room_id.clone();
                if let Some(tl) = shell.state.room_timeline(&room_id) {
                    if should_trigger_scroll_top_paginate(
                        tl.has_more_back,
                        tl.loading_back,
                        event.is_scrolled,
                        &event.visible_range,
                        event.count,
                    ) {
                        shell.dispatch(CoreCommand::PaginateBack { room_id, limit: 50 });
                    }
                }
                if was_scrolled != shell.main_timeline_scrolled_up {
                    cx.notify();
                }
            });
        });

        let mut subscriptions = Vec::new();

        // Login form field subscriptions (Tab cycling & Enter submission)
        let login_entities = [
            login_form.homeserver_input.clone(),
            login_form.username_input.clone(),
            login_form.password_input.clone(),
            login_form.store_passphrase_input.clone(),
        ];
        for (idx, ent) in login_entities.into_iter().enumerate() {
            subscriptions.push(cx.subscribe_in(
                &ent,
                window,
                move |this, _, event: &InputEvent, window, cx| {
                    if *event == InputEvent::Changed && idx == 0 {
                        cx.notify();
                    }
                    let current_hs = this
                        .login_form
                        .homeserver_input
                        .read(cx)
                        .text()
                        .trim()
                        .to_owned();
                    let matching_disc = this
                        .state
                        .auth_discovery
                        .as_ref()
                        .filter(|d| d.input == current_hs)
                        .cloned();
                    let show_password_fields = match this.login_form.auth_mode {
                        LoginAuthMode::Password => true,
                        LoginAuthMode::AutoOAuth => {
                            matching_disc.as_ref().is_some_and(|d| !d.oauth_supported)
                        }
                    };
                    if this.login_form.handle_field_event(
                        idx,
                        event,
                        show_password_fields,
                        window,
                        cx,
                    ) && !matches!(
                        this.state.auth,
                        AuthState::Discovering { .. }
                            | AuthState::Authenticating { .. }
                            | AuthState::AwaitingOAuthBrowser { .. }
                    ) && !this.login_form.pending_keyring_lookup
                    {
                        match resolve_login_submit_action(
                            this.login_form.is_unlock_saved_mode(),
                            LoginField::from_index(idx),
                            this.login_form.auth_mode,
                            matching_disc.as_ref(),
                        ) {
                            LoginSubmitAction::UnlockSavedSession => {
                                this.submit_restore_with_passphrase(Some(window), cx);
                            }
                            LoginSubmitAction::DiscoverHomeserver => {
                                this.discover_homeserver_auth(Some(window), cx);
                            }
                            LoginSubmitAction::StartOAuthLogin => {
                                this.start_oauth_login(Some(window), cx);
                            }
                            LoginSubmitAction::SubmitPasswordLogin => {
                                this.submit_login_form(Some(window), cx);
                            }
                        }
                    }
                },
            ));
        }

        // Inline edit, quick reaction filter, and recovery key Enter/filter subscriptions
        subscriptions.push(cx.subscribe_in(
            &inline_edit_input,
            window,
            |this, ent, event: &InputEvent, window, cx| match event {
                InputEvent::Submit => this.save_inline_edit(window, cx),
                InputEvent::MoveUp => {
                    ent.update(cx, |inp, cx| {
                        inp.move_line_up(cx);
                    });
                }
                InputEvent::MoveDown => {
                    ent.update(cx, |inp, cx| {
                        inp.move_line_down(cx);
                    });
                }
                _ => {}
            },
        ));
        subscriptions.push(cx.subscribe_in(
            &reaction_picker_filter,
            window,
            |_this, _, event: &InputEvent, _window, cx| {
                if *event == InputEvent::Changed {
                    cx.notify();
                }
            },
        ));
        subscriptions.push(cx.subscribe_in(
            &recovery_key_input,
            window,
            |this, _, event: &InputEvent, _window, cx| match event {
                InputEvent::Changed => cx.notify(),
                InputEvent::Submit => {
                    let busy = this.state.recovery_status.busy;
                    if can_submit_recovery_key(this.recovery_key_input.read(cx).text(), busy) {
                        this.submit_recover_with_key(cx);
                    }
                }
                _ => {}
            },
        ));

        // Verification form field subscriptions
        let ver_entities = [
            verification_form.bootstrap_password_input.clone(),
            verification_form.target_user_input.clone(),
            verification_form.target_device_input.clone(),
        ];
        for (idx, ent) in ver_entities.into_iter().enumerate() {
            subscriptions.push(cx.subscribe_in(
                &ent,
                window,
                move |this, _, event: &InputEvent, window, cx| {
                    if this
                        .verification_form
                        .handle_field_event(idx, event, window, cx)
                    {
                        if idx == 0 {
                            let raw = this
                                .verification_form
                                .bootstrap_password_input
                                .read(cx)
                                .text()
                                .to_owned();
                            let password = if raw.is_empty() {
                                None
                            } else {
                                Some(SecretString::new(raw))
                            };
                            this.dispatch(CoreCommand::BootstrapCrossSigning { password });
                        } else {
                            this.submit_start_verification(cx);
                        }
                    }
                },
            ));
        }

        // Main composer inline `:shortcode:` autocomplete + Enter submission + focus border sync
        subscriptions.push(cx.subscribe_in(
            &composer_input,
            window,
            |this, _, event: &InputEvent, window, cx| {
                this.handle_composer_input_event(PickerTarget::Main, event, window, cx);
            },
        ));
        let main_composer_focus = composer_input.read(cx).focus_handle(cx);
        subscriptions.push(cx.on_focus(&main_composer_focus, window, |_, _, cx| {
            cx.notify();
        }));
        subscriptions.push(cx.on_blur(&main_composer_focus, window, |this, _, cx| {
            this.flush_main_room_draft();
            cx.notify();
        }));

        // Thread composer inline `:shortcode:` autocomplete + Enter submission + focus border sync
        subscriptions.push(cx.subscribe_in(
            &thread_composer_input,
            window,
            |this, _, event: &InputEvent, window, cx| {
                this.handle_composer_input_event(PickerTarget::Thread, event, window, cx);
            },
        ));
        let thread_composer_focus = thread_composer_input.read(cx).focus_handle(cx);
        subscriptions.push(cx.on_focus(&thread_composer_focus, window, |_, _, cx| {
            cx.notify();
        }));
        subscriptions.push(cx.on_blur(&thread_composer_focus, window, |_, _, cx| {
            cx.notify();
        }));

        // Emoji picker filter live re-render
        let picker_filter = emoji_picker.filter_input.clone();
        subscriptions.push(cx.subscribe_in(
            &picker_filter,
            window,
            |_this, _, event: &InputEvent, _window, cx| {
                if *event == InputEvent::Changed {
                    cx.notify();
                }
            },
        ));

        // Pack manager shortcode live validation re-render
        let pm_sc_input = pack_manager_form.upload_shortcode_input.clone();
        subscriptions.push(cx.subscribe_in(
            &pm_sc_input,
            window,
            |this, _, event: &InputEvent, _window, cx| {
                if *event == InputEvent::Changed {
                    this.pack_manager_form.validation_error = None;
                    cx.notify();
                }
            },
        ));

        // Create / Join Room modal field subscriptions (Tab cycling, debounced people search & Enter)
        let room_create_entities = [
            room_modal_form.room_name_input.clone(),
            room_modal_form.invites_input.clone(),
        ];
        for (idx, ent) in room_create_entities.into_iter().enumerate() {
            subscriptions.push(cx.subscribe_in(
                &ent,
                window,
                move |this, _, event: &InputEvent, window, cx| {
                    if idx == 1 && *event == InputEvent::Changed {
                        let q = this
                            .room_modal_form
                            .invites_input
                            .read(cx)
                            .text()
                            .to_owned();
                        this.room_modal_form.validation_error = None;
                        this.schedule_people_directory_search(&q, cx);
                        cx.notify();
                    } else if idx == 1 && *event == InputEvent::Submit {
                        this.submit_room_invite_picker_enter(window, cx);
                    } else if this
                        .room_modal_form
                        .handle_create_field_event(idx, event, window, cx)
                    {
                        this.submit_create_room_form(window, cx);
                    }
                },
            ));
        }
        let room_join_ent = room_modal_form.join_target_input.clone();
        subscriptions.push(cx.subscribe_in(
            &room_join_ent,
            window,
            |this, _, event: &InputEvent, window, cx| match event {
                InputEvent::Changed => {
                    this.room_modal_form.validation_error = None;
                    cx.notify();
                }
                InputEvent::Submit => {
                    this.submit_join_room_form(window, cx);
                }
                _ => {}
            },
        ));
        let explore_search_ent = room_modal_form.explore_search_input.clone();
        subscriptions.push(cx.subscribe_in(
            &explore_search_ent,
            window,
            |this, _, event: &InputEvent, _window, cx| match event {
                InputEvent::Changed => {
                    this.schedule_public_rooms_search(cx);
                    cx.notify();
                }
                InputEvent::Submit => {
                    this.fetch_public_rooms_now(None, cx);
                }
                _ => {}
            },
        ));
        let explore_server_ent = room_modal_form.explore_server_input.clone();
        subscriptions.push(cx.subscribe_in(
            &explore_server_ent,
            window,
            |this, _, event: &InputEvent, _window, cx| match event {
                InputEvent::Changed => {
                    cx.notify();
                }
                InputEvent::Submit => {
                    this.fetch_public_rooms_now(None, cx);
                }
                _ => {}
            },
        ));
        let forward_filter_ent = forward_modal_form.filter_input.clone();
        subscriptions.push(cx.subscribe_in(
            &forward_filter_ent,
            window,
            |_this, _, event: &InputEvent, _window, cx| {
                if *event == InputEvent::Changed {
                    cx.notify();
                }
            },
        ));
        for ent in [
            room_key_backup_form.export_passphrase_input.clone(),
            room_key_backup_form.export_confirm_input.clone(),
        ] {
            subscriptions.push(cx.subscribe_in(
                &ent,
                window,
                |this, _, event: &InputEvent, _window, cx| match event {
                    InputEvent::Changed => {
                        this.room_key_backup_form.local_validation_error = None;
                        cx.notify();
                    }
                    InputEvent::Submit => {
                        this.submit_export_room_keys(cx);
                    }
                    _ => {}
                },
            ));
        }
        let import_pass_ent = room_key_backup_form.import_passphrase_input.clone();
        subscriptions.push(cx.subscribe_in(
            &import_pass_ent,
            window,
            |this, _, event: &InputEvent, _window, cx| match event {
                InputEvent::Changed => {
                    this.room_key_backup_form.local_validation_error = None;
                    cx.notify();
                }
                InputEvent::Submit => {
                    this.submit_import_room_keys(cx);
                }
                _ => {}
            },
        ));

        // New Direct Message / Unified People Search modal input subscription
        let dm_query_ent = dm_modal_form.query_input.clone();
        subscriptions.push(cx.subscribe_in(
            &dm_query_ent,
            window,
            |this, _, event: &InputEvent, window, cx| {
                if *event == InputEvent::Changed {
                    this.dm_modal_form.handle_query_event(event);
                    let q = this.dm_modal_form.query_input.read(cx).text().to_owned();
                    this.schedule_people_directory_search(&q, cx);
                    cx.notify();
                } else if this.dm_modal_form.handle_query_event(event) {
                    this.submit_dm_enter(window, cx);
                }
            },
        ));

        // Create Space modal field subscriptions (Tab cycling & Enter submission)
        let create_space_entities = [
            create_space_form.name_input.clone(),
            create_space_form.topic_input.clone(),
            create_space_form.invites_input.clone(),
        ];
        for (idx, ent) in create_space_entities.into_iter().enumerate() {
            subscriptions.push(cx.subscribe_in(
                &ent,
                window,
                move |this, _, event: &InputEvent, window, cx| {
                    if *event == InputEvent::Changed {
                        this.create_space_form
                            .handle_field_event(idx, event, window, cx);
                        cx.notify();
                    } else if this
                        .create_space_form
                        .handle_field_event(idx, event, window, cx)
                    {
                        this.submit_create_space_form(window, cx);
                    }
                },
            ));
        }
        let create_space_join_ent = create_space_form.join_target_input.clone();
        subscriptions.push(cx.subscribe_in(
            &create_space_join_ent,
            window,
            |this, _, event: &InputEvent, window, cx| match event {
                InputEvent::Changed => {
                    this.create_space_form.logic.join_error = None;
                    cx.notify();
                }
                InputEvent::Submit => {
                    this.submit_join_space_form(window, cx);
                }
                _ => {}
            },
        ));

        // Space Settings modal field subscriptions
        let space_settings_profile_entities = [
            space_settings_form.name_input.clone(),
            space_settings_form.topic_input.clone(),
        ];
        for (idx, ent) in space_settings_profile_entities.into_iter().enumerate() {
            subscriptions.push(cx.subscribe_in(
                &ent,
                window,
                move |this, _, event: &InputEvent, window, cx| {
                    if *event == InputEvent::Changed {
                        this.space_settings_form
                            .handle_profile_field_event(idx, event, window, cx);
                        cx.notify();
                    } else if this
                        .space_settings_form
                        .handle_profile_field_event(idx, event, window, cx)
                    {
                        this.submit_space_settings_profile(cx);
                    }
                },
            ));
        }
        let space_settings_channel_entities = [
            space_settings_form.new_channel_name_input.clone(),
            space_settings_form.new_channel_topic_input.clone(),
        ];
        for (idx, ent) in space_settings_channel_entities.into_iter().enumerate() {
            subscriptions.push(cx.subscribe_in(
                &ent,
                window,
                move |this, _, event: &InputEvent, window, cx| {
                    if *event == InputEvent::Changed {
                        this.space_settings_form
                            .handle_create_channel_field_event(idx, event, window, cx);
                        cx.notify();
                    } else if this
                        .space_settings_form
                        .handle_create_channel_field_event(idx, event, window, cx)
                    {
                        this.submit_space_settings_create_channel(cx);
                    }
                },
            ));
        }
        subscriptions.push(cx.subscribe_in(
            &space_settings_form.add_room_id_input,
            window,
            |this, _, event: &InputEvent, _, cx| match event {
                InputEvent::Changed => {
                    this.space_settings_form.logic.add_existing_error = None;
                    cx.notify();
                }
                InputEvent::Submit => {
                    this.submit_space_settings_add_raw_room(cx);
                }
                _ => {}
            },
        ));
        subscriptions.push(cx.subscribe_in(
            &space_settings_form.custom_pl_input,
            window,
            |this, _, event: &InputEvent, _, cx| match event {
                InputEvent::Changed => {
                    this.space_settings_form.logic.members_error = None;
                    cx.notify();
                }
                InputEvent::Submit => {
                    let target_uid = this
                        .space_settings_form
                        .logic
                        .custom_pl_target_user_id
                        .clone();
                    let sid = this.space_settings_form.logic.space_id.clone();
                    if let (Some(uid), Some(snap)) = (target_uid, this.state.room_members_for(&sid))
                    {
                        if let Some(member) =
                            snap.members.iter().find(|m| m.user_id == uid).cloned()
                        {
                            this.submit_space_member_custom_pl(member, cx);
                        }
                    }
                }
                _ => {}
            },
        ));
        subscriptions.push(cx.subscribe_in(
            &space_settings_form.custom_policy_pl_input,
            window,
            |this, _, event: &InputEvent, _, cx| match event {
                InputEvent::Changed => {
                    this.space_settings_form.logic.power_levels_editor.error = None;
                    cx.notify();
                }
                InputEvent::Submit => {
                    this.submit_power_levels_custom_input(
                        crate::modals::power_levels_editor::PowerLevelsEditorOwner::SpaceSettings,
                        cx,
                    );
                }
                _ => {}
            },
        ));
        for ent in [
            space_settings_form.acl_allow_input.clone(),
            space_settings_form.acl_deny_input.clone(),
        ] {
            subscriptions.push(cx.subscribe_in(
                &ent,
                window,
                |this, _, event: &InputEvent, _, cx| match event {
                    InputEvent::Changed => {
                        this.space_settings_form.logic.on_server_acl_field_changed();
                        cx.notify();
                    }
                    InputEvent::Submit => {
                        this.submit_space_settings_server_acl(cx);
                    }
                    _ => {}
                },
            ));
        }
        subscriptions.push(cx.subscribe_in(
            &room_settings_form.custom_policy_pl_input,
            window,
            |this, _, event: &InputEvent, _, cx| match event {
                InputEvent::Changed => {
                    this.room_settings_form.logic.power_levels_editor.error = None;
                    cx.notify();
                }
                InputEvent::Submit => {
                    this.submit_power_levels_custom_input(
                        crate::modals::power_levels_editor::PowerLevelsEditorOwner::RoomSettings,
                        cx,
                    );
                }
                _ => {}
            },
        ));
        subscriptions.push(cx.subscribe_in(
            &member_custom_pl_input,
            window,
            |this, _, event: &InputEvent, window, cx| match event {
                InputEvent::Changed => {
                    if let Some(pop) = this.member_action_popover.as_mut() {
                        pop.power_level_error = None;
                    }
                    cx.notify();
                }
                InputEvent::Submit => {
                    this.submit_popover_custom_pl(window, cx);
                }
                _ => {}
            },
        ));
        subscriptions.push(cx.subscribe_in(
            &space_invite_form.search_input,
            window,
            |this, _, event: &InputEvent, _, cx| match event {
                InputEvent::Changed => {
                    this.space_invite_form.logic.error = None;
                    let q = this
                        .space_invite_form
                        .search_input
                        .read(cx)
                        .text()
                        .to_owned();
                    this.schedule_people_directory_search(&q, cx);
                    cx.notify();
                }
                InputEvent::Submit => {
                    this.submit_space_invite_query_enter(cx);
                }
                _ => {}
            },
        ));

        // Room Settings modal field subscriptions
        let room_settings_profile_entities = [
            room_settings_form.name_input.clone(),
            room_settings_form.topic_input.clone(),
        ];
        for (idx, ent) in room_settings_profile_entities.into_iter().enumerate() {
            subscriptions.push(cx.subscribe_in(
                &ent,
                window,
                move |this, _, event: &InputEvent, window, cx| {
                    if *event == InputEvent::Changed {
                        this.room_settings_form
                            .handle_profile_field_event(idx, event, window, cx);
                        cx.notify();
                    } else if this
                        .room_settings_form
                        .handle_profile_field_event(idx, event, window, cx)
                    {
                        this.submit_room_settings_profile(cx);
                    }
                },
            ));
        }
        subscriptions.push(cx.subscribe_in(
            &room_settings_form.restricted_space_input,
            window,
            |this, ent, event: &InputEvent, _window, cx| match event {
                InputEvent::Changed => {
                    let text = ent.read(cx).text().to_owned();
                    this.room_settings_form
                        .logic
                        .on_restricted_space_input_changed(&text);
                    cx.notify();
                }
                InputEvent::Submit => {
                    this.submit_room_settings_join_rule(cx);
                }
                _ => {}
            },
        ));
        subscriptions.push(cx.subscribe_in(
            &room_settings_form.alias_input,
            window,
            |this, _, event: &InputEvent, _window, cx| match event {
                InputEvent::Changed => {
                    this.room_settings_form.logic.on_alias_field_changed();
                    cx.notify();
                }
                InputEvent::Submit => {
                    this.submit_room_settings_add_alias(cx);
                }
                _ => {}
            },
        ));
        for ent in [
            room_settings_form.acl_allow_input.clone(),
            room_settings_form.acl_deny_input.clone(),
        ] {
            subscriptions.push(cx.subscribe_in(
                &ent,
                window,
                |this, _, event: &InputEvent, _window, cx| match event {
                    InputEvent::Changed => {
                        this.room_settings_form.logic.on_server_acl_field_changed();
                        cx.notify();
                    }
                    InputEvent::Submit => {
                        this.submit_room_settings_server_acl(cx);
                    }
                    _ => {}
                },
            ));
        }

        // Account Settings (Profile display name, Device-revoke password, Ignored users)
        subscriptions.push(cx.subscribe_in(
            &account_settings_form.display_name_input,
            window,
            |this, _, event: &InputEvent, _window, cx| match event {
                InputEvent::Changed => {
                    this.account_settings_form.profile.on_display_name_changed();
                    cx.notify();
                }
                InputEvent::Submit => {
                    this.submit_own_display_name(cx);
                }
                _ => {}
            },
        ));
        subscriptions.push(cx.subscribe_in(
            &account_settings_form.revoke_password_input,
            window,
            |this, _, event: &InputEvent, _window, cx| {
                if *event == InputEvent::Submit {
                    this.confirm_device_revoke(cx);
                }
            },
        ));
        subscriptions.push(cx.subscribe_in(
            &account_settings_form.ignore_user_input,
            window,
            |this, _, event: &InputEvent, _window, cx| match event {
                InputEvent::Changed => {
                    this.account_settings_form.ignore_user_error = None;
                    this.account_settings_form.ignore_user_notice = None;
                    cx.notify();
                }
                InputEvent::Submit => {
                    this.submit_ignore_user(cx);
                }
                _ => {}
            },
        ));

        // Quick-Jump search palette keyboard navigation & Enter / Shift+Enter selection
        subscriptions.push(cx.subscribe_in(
            &quick_jump_input,
            window,
            |this, _, event: &InputEvent, window, cx| match event {
                InputEvent::Changed => {
                    this.quick_jump_selected_idx = 0;
                    cx.notify();
                }
                InputEvent::MoveUp => {
                    this.quick_jump_move_prev(cx);
                }
                InputEvent::MoveDown => {
                    this.quick_jump_move_next(cx);
                }
                InputEvent::Submit => {
                    this.submit_quick_jump_selection(false, window, cx);
                }
                InputEvent::ShiftSubmit => {
                    this.submit_quick_jump_selection(true, window, cx);
                }
                _ => {}
            },
        ));

        // In-room Search drawer input subscription (debounced live search + Enter submit + clear)
        subscriptions.push(cx.subscribe_in(
            &search_input,
            window,
            |this, _, event: &InputEvent, _window, cx| match event {
                InputEvent::Changed => {
                    this.on_search_input_changed(cx);
                }
                InputEvent::Submit => {
                    this.submit_room_search(cx);
                }
                _ => {}
            },
        ));

        // Encoder rack bitrate field subscriptions
        let rack_br_input = encoder_rack_form.bitrate_input.clone();
        subscriptions.push(cx.subscribe_in(
            &rack_br_input,
            window,
            |this, _, event: &InputEvent, _window, cx| match event {
                InputEvent::Changed => {
                    this.encoder_rack_form.bitrate_custom = true;
                    this.encoder_rack_form.validation_error = None;
                }
                InputEvent::Submit => {
                    let is_sharing = this.rtc_state.active_screenshare.is_some();
                    this.submit_screenshare_config(is_sharing, cx);
                }
                _ => {}
            },
        ));

        // Push-to-Talk shortcut input submission
        subscriptions.push(cx.subscribe_in(
            &ptt_shortcut_input,
            window,
            |this, _, event: &InputEvent, _window, cx| {
                if *event == InputEvent::Submit {
                    let trig = this.ptt_shortcut_input.read(cx).text().trim().to_owned();
                    if !trig.is_empty() {
                        this.apply_ptt_shortcut_from_audio_tab(trig, cx);
                    }
                }
            },
        ));

        // Members panel inline invite MXID input
        subscriptions.push(cx.subscribe_in(
            &members_invite_input,
            window,
            |this, _, event: &InputEvent, window, cx| match event {
                InputEvent::Changed => {
                    if this.members_invite_error.take().is_some() {
                        cx.notify();
                    }
                }
                InputEvent::Submit => {
                    this.submit_member_invite(window, cx);
                }
                _ => {}
            },
        ));

        // Member moderation reason input submission
        subscriptions.push(cx.subscribe_in(
            &member_moderation_reason_input,
            window,
            |this, _, event: &InputEvent, window, cx| {
                if *event == InputEvent::Submit {
                    this.confirm_member_moderation(window, cx);
                }
            },
        ));

        // Stream zoom HUD/cursor notifications (emitted ONLY on zoom/HUD changes, never per video frame).
        subscriptions.push(cx.subscribe(
            &video_viewport,
            |_this, _, _event: &crate::views::stream_zoom::StreamZoomEvent, cx| {
                cx.notify();
            },
        ));

        // Re-attach any active remote video stream ONLY when the Call Stage is actually visible
        // and the stream is not currently popped out (prevents double-decode on main-window reopen).
        let available_video_streams: Vec<(String, String)> =
            initial_video_streams.keys().cloned().collect();
        let active_video_stream = select_initial_active_video_stream(
            initial_video_streams,
            preferred_active_video_stream.as_ref(),
            initial_popped_out_stream_key.as_ref(),
        );
        let initial_call_stage_override = CallStageOverride::Auto;
        let initial_has_active_video = crate::views::call_stage::has_active_call_video(
            &initial_rtc_state,
            active_video_stream.as_ref(),
            &available_video_streams,
        );
        let initial_is_voice_room = initial_state
            .active_room()
            .is_some_and(|r| r.kind == ratrix_core::RoomKind::Voice);
        let initial_stage_visible = crate::layouts::shared::CallUiVisibility::compute_with_media(
            initial_state.layout,
            initial_rtc_state.connection.is_active(),
            initial_call_stage_override,
            initial_has_active_video,
            &initial_state.active_room_id,
            initial_rtc_state.active_room_id.as_deref(),
            initial_is_voice_room,
        )
        .call_stage_visible;
        if should_mount_initial_main_viewport(
            initial_stage_visible,
            active_video_stream.as_ref(),
            initial_popped_out_stream_key.as_ref(),
            initial_local_preview_watching,
        ) {
            if let Some(key) = active_video_stream.as_ref() {
                if let Some(rx) = initial_video_streams.get(key) {
                    video_viewport.update(cx, |vp, cx| {
                        vp.attach_stream(key.clone(), rx.clone(), Some(window), cx);
                    });
                    let remote_key = (!is_local_preview_stream_key(key)).then(|| key.clone());
                    report_main_viewport_visibility(remote_key.clone(), remote_key.is_some(), cx);
                }
            }
        } else {
            report_main_viewport_visibility(None, false, cx);
        }

        let initial_modal = if should_show_dual_gpu_modal(
            &initial_rtc_state.hardware,
            &initial_rtc_state.graphics_prefs,
        ) {
            Some(ActiveModal::DualGpuSetup)
        } else {
            None
        };

        // Focus initial input depending on auth state
        if matches!(initial_state.auth, AuthState::LoggedIn(_)) {
            composer_input.update(cx, |input, cx| input.focus(window, cx));
        } else {
            login_form.focus_initial(window, cx);
        }

        let prev_main_room_id = initial_state.active_room_id.clone();
        let prev_thread_scope_id = format!(
            "{}::{}",
            initial_state.active_room_id,
            initial_state.active_thread_root_id.as_deref().unwrap_or("")
        );
        let last_seen_verification_flow_id = initial_state
            .active_verification
            .as_ref()
            .map(|v| v.flow_id.clone());

        // Drop all decoded GPU RenderImages cleanly when the shell closes (including close-to-tray).
        cx.on_release(|shell, cx| {
            shell.clear_gpu_resources(None, cx);
        })
        .detach();

        let local_key = local_preview_stream_key();
        let mut local_preview = LocalPreviewUiState {
            attached: initial_video_streams.contains_key(&local_key),
            watching: initial_local_preview_watching,
            ..Default::default()
        };
        if local_preview.attached {
            let active_is_local = active_video_stream
                .as_ref()
                .is_some_and(is_local_preview_stream_key);
            let local_popped_out = crate::views::stream_popout::should_show_popout_placeholder(
                active_video_stream.as_ref(),
                initial_popped_out_stream_key.as_ref(),
            );
            let preview_enabled = local_preview.effective_backend_enabled(
                active_is_local,
                initial_stage_visible && !local_popped_out,
            );
            local_preview.last_dispatched_enabled = Some(preview_enabled);
            rtc_bridge.send(RtcViewCommand::SetLocalScreensharePreviewEnabled(
                preview_enabled,
            ));
        }

        let mut draft_sync = DraftSyncTracker::default();
        if !initial_state.active_room_id.is_empty() {
            if let Some(draft) = initial_state.room_draft_for(&initial_state.active_room_id) {
                if !draft.body.is_empty() {
                    composer_input
                        .update(cx, |inp, cx| inp.set_text_silent(draft.body.clone(), cx));
                }
                if draft.reply_to_event_id.is_some() {
                    bridge.send(CoreCommand::SetReplyTarget(draft.reply_to_event_id.clone()));
                }
                draft_sync.mark_room_hydrated(&initial_state.active_room_id);
                draft_sync.record_synced(
                    &initial_state.active_room_id,
                    draft.body.clone(),
                    draft.reply_to_event_id.clone(),
                );
            }
        }

        Self {
            state: initial_state,
            rtc_state: initial_rtc_state,
            bridge,
            rtc_bridge,
            desktop_bridge,
            mic_meter: initial_mic_meter,
            mic_meter_streaming: false,
            telemetry_slot: TelemetrySlot::default(),
            connection_health_pill: crate::style::ConnectionHealthPillState::default(),
            active_modal: initial_modal,
            user_profile_target: None,
            settings_tab: SettingsTab::default(),
            keybindings: KeybindingsConfig::default(),
            keybind_recorder: KeybindRecorderState::default(),
            show_raw_alsa_plugins: false,
            focus_handle,
            login_form,
            verification_form,
            pack_manager_form,
            room_modal_form,
            forward_modal_form,
            public_rooms_debounce_gen: 0,
            dm_modal_form,
            people_search_debounce_gen: 0,
            create_space_form,
            space_invite_form,
            space_settings_form,
            room_settings_form,
            account_settings_form,
            emoji_picker,
            encoder_rack_form,
            quick_share_form,
            gpu_setup_form,
            ptt_shortcut_input,
            recovery_key_input,
            recovery_key_revealed: false,
            recovery_reset_confirm: RecoveryResetConfirmState::default(),
            room_key_backup_form,
            inline_edit_target: None,
            inline_edit_input,
            pending_redact_target: None,
            room_header_actions_menu: None,
            space_header_actions_menu: None,
            sidebar_room_context_menu: None,
            voice_details_popover: None,
            profile_popover: None,
            participant_mixer_popover: None,
            members_panel_open: false,
            members_invite_open: false,
            members_invite_input,
            members_invite_error: None,
            member_action_popover: None,
            member_moderation_reason_input,
            member_custom_pl_input,
            search_panel_open: false,
            search_input,
            search_jump_notice: None,
            search_debounce_generation: 0,
            pinned_popover: None,
            highlighted_event_id: None,
            pending_jump_event: None,
            highlight_generation: 0,
            reaction_picker_target: None,
            reaction_picker_filter,
            video_viewport,
            active_video_stream,
            available_video_streams,
            popped_out_stream_key: initial_popped_out_stream_key,
            local_preview,
            remote_stream_context_menu: None,
            call_stage_override: initial_call_stage_override,
            stage_fullscreen: false,
            stage_split_ratio: DEFAULT_STAGE_SPLIT_RATIO,
            layout_b_drawer_width_px: DEFAULT_LAYOUT_B_DRAWER_WIDTH_PX,
            outgoing_ringing_room_id: None,
            call_connected_at: None,
            call_starter_mxid: None,
            active_ringtone: None,
            incoming_call_timer_gen: 0,
            encoder_rack_open: false,
            quick_share_modal_open: false,
            screenshare_audio_popover_open: false,
            telemetry_hud_expanded: false,
            screenshare_audio_warning: ScreenshareAudioWarningState::default(),
            soundboard_panel,
            soundboard_panel_open: false,
            main_autocomplete: AutocompleteState::default(),
            main_mention_autocomplete: AutocompleteState::default(),
            thread_autocomplete: AutocompleteState::default(),
            thread_mention_autocomplete: AutocompleteState::default(),
            composer_input,
            thread_composer_input,
            staged_attachments: StagedAttachmentQueue::default(),
            pending_stage_room_id: None,
            composer_error_notice: None,
            voice_note_recorder: VoiceNoteRecorderUiState::default(),
            quick_jump_input,
            quick_jump_selected_idx: 0,
            recent_nav_history,
            main_timeline_list,
            thread_timeline_list,
            main_timeline_scrolled_up: false,
            main_unread_while_scrolled: 0,
            attachment_downloads: HashMap::new(),
            pending_attachment_saves: HashMap::new(),
            in_flight_attachment_saves: HashMap::new(),
            pending_audio_play: None,
            active_audio_playback: None,
            audio_playback_error: None,
            desktop_error_notice: None,
            copied_feedback_key: None,
            copied_feedback_generation: 0,
            media_assets: UiImageCache::new(),
            private_image_assets: UiImageCache::with_limits(
                MAX_PRIVATE_PREVIEW_ASSETS,
                MAX_PRIVATE_PREVIEW_BYTES_BUDGET,
            ),
            lightbox: None,
            lightbox_generation: 0,
            diagnostic_log_path: None,
            active_renderer_provider: None,
            active_renderer: None,
            window_lifecycle: WindowLifecycleState {
                tray_available,
                main_window_hidden: false,
                main_window_active,
                stage_fullscreen_entered_os: false,
                fullscreen_chrome: FullscreenChromeState::default(),
                active_resize_drag: None,
                next_txn_seq: 0,
            },
            timeline_sync: TimelineSyncState {
                prev_main_room_id,
                prev_main_fps: initial_main_fps,
                prev_main_has_typing_strip: false,
                prev_thread_scope_id,
                prev_thread_fps: initial_thread_fps,
                last_seen_verification_flow_id,
                auto_read_generation: 0,
                auto_read_last_dispatched: None,
                initial_short_backfill_rooms: HashSet::new(),
            },
            toasts_and_updates: ToastAndUpdateState {
                error_toast: ErrorToastState::default(),
                audio_device_toast: AudioDeviceToastState::default(),
                update_status: UpdateUiStatus::default(),
                update_bridge: None,
                update_banner_dismissed_version: None,
                update_toast: None,
            },
            whats_new_modal: None,
            composer_runtime: ComposerRuntimeState {
                mention_members_fetched_rooms: HashSet::new(),
                avatar_members_fetched_rooms: HashSet::new(),
                local_typing_room_id: None,
                last_typing_sent_at: None,
                typing_idle: TypingIdleTimer::new(TYPING_IDLE_TIMEOUT),
                typing_expiry_generation: 0,
                draft_sync,
                draft_debounce: DraftDebounceTimer::default(),
            },
            _subscriptions: subscriptions,
        }
    }

    #[inline]
    pub fn state(&self) -> &AppState {
        &self.state
    }

    #[inline]
    pub fn active_renderer(&self) -> Option<&UiActiveRendererInfo> {
        self.active_renderer.as_ref()
    }

    /// Queries the live active GPUI renderer adapter from the host provider (Linux `wgpu`) or
    /// falls back to `window.gpu_specs()` (Windows Direct3D 11 / non-wgpu platforms).
    pub fn refresh_active_renderer(&mut self, window: &Window) {
        let resolved = self
            .active_renderer_provider
            .as_ref()
            .and_then(|provider| provider())
            .or_else(|| {
                let specs = window.gpu_specs()?;
                #[cfg(target_os = "windows")]
                let backend = "Direct3D 11";
                #[cfg(not(target_os = "windows"))]
                let backend = "Unknown";
                let info = UiActiveRendererInfo::from_gpui_specs(specs, backend);
                if self.active_renderer.as_ref() != Some(&info) {
                    if info.is_software_fallback {
                        tracing::warn!(
                            adapter = %info.adapter_name,
                            backend = %info.backend,
                            device_type = %info.device_type,
                            driver = %info.driver_name,
                            driver_info = %info.driver_info,
                            "Active GPUI renderer is using CPU software fallback"
                        );
                    } else {
                        tracing::info!(
                            adapter = %info.adapter_name,
                            backend = %info.backend,
                            device_type = %info.device_type,
                            driver = %info.driver_name,
                            driver_info = %info.driver_info,
                            "Active GPUI renderer selected"
                        );
                    }
                }
                Some(info)
            });
        if let Some(info) = resolved {
            self.active_renderer = Some(info);
        }
    }

    #[inline]
    pub fn state_arc(&self) -> Arc<AppState> {
        Arc::clone(&self.state)
    }

    #[inline]
    pub fn rtc_state(&self) -> &UiRtcState {
        &self.rtc_state
    }

    #[inline]
    pub fn rtc_state_arc(&self) -> Arc<UiRtcState> {
        Arc::clone(&self.rtc_state)
    }

    #[inline]
    pub fn rtc_bridge(&self) -> RtcViewBridge {
        self.rtc_bridge.clone()
    }

    #[inline]
    pub fn mic_meter(&self) -> UiMicMeter {
        self.mic_meter
    }

    #[inline]
    pub fn tray_available(&self) -> bool {
        self.window_lifecycle.tray_available
    }

    #[inline]
    pub fn update_status(&self) -> &UpdateUiStatus {
        &self.toasts_and_updates.update_status
    }

    pub fn send_update_command(&self, cmd: UpdateUiCommand) {
        if let Some(bridge) = &self.toasts_and_updates.update_bridge {
            let _ = bridge.cmd_tx.try_send(cmd);
        }
    }

    pub fn trigger_update_action(&mut self, cx: &mut Context<Self>) {
        if self
            .toasts_and_updates
            .update_status
            .supports_in_app_download
            && self.toasts_and_updates.update_bridge.is_some()
        {
            self.active_modal = Some(ActiveModal::Settings);
            self.settings_tab = SettingsTab::General;
            if matches!(
                self.toasts_and_updates.update_status.download_stage,
                UpdateDownloadStage::Idle | UpdateDownloadStage::Failed { .. }
            ) {
                self.send_update_command(UpdateUiCommand::StartInAppDownload);
            }
            cx.notify();
            return;
        }
        let cmd = self.toasts_and_updates.update_status.update_command.clone();
        cx.write_to_clipboard(ClipboardItem::new_string(cmd));
        if self.toasts_and_updates.update_bridge.is_some() {
            self.send_update_command(UpdateUiCommand::LaunchTerminalUpdate);
        } else {
            self.toasts_and_updates.update_toast =
                Some("Update command copied to clipboard.".to_owned());
            cx.notify();
        }
    }

    #[inline]
    pub fn is_settings_open(&self) -> bool {
        self.active_modal == Some(ActiveModal::Settings)
    }

    /// Whether the 20 Hz mic-meter stream should be requested from the RTC host.
    pub(super) fn mic_meter_detail_desired(&self) -> bool {
        self.mic_meter.testing_idle_mic
            || self.rtc_state.local_testing_mic
            || (self.active_modal == Some(ActiveModal::Settings)
                && self.settings_tab == SettingsTab::Audio)
    }

    /// Sends `SetMicMeterStreaming` only when the desired detail state flips.
    pub(crate) fn sync_mic_meter_streaming(&mut self) {
        let desired = self.mic_meter_detail_desired();
        if self.mic_meter_streaming != desired {
            self.mic_meter_streaming = desired;
            self.dispatch_rtc(RtcViewCommand::SetMicMeterStreaming(desired));
        }
    }

    #[inline]
    pub fn is_quick_jump_open(&self) -> bool {
        self.active_modal == Some(ActiveModal::QuickJump)
    }

    #[inline]
    pub fn is_verification_open(&self) -> bool {
        self.active_modal == Some(ActiveModal::Verification)
    }

    #[inline]
    pub fn is_pack_manager_open(&self) -> bool {
        self.active_modal == Some(ActiveModal::PackManager)
    }

    #[inline]
    pub fn is_room_modal_open(&self) -> bool {
        self.active_modal == Some(ActiveModal::RoomManager)
    }

    #[inline]
    pub fn is_dm_modal_open(&self) -> bool {
        self.active_modal == Some(ActiveModal::DirectMessage)
    }

    #[inline]
    pub fn is_create_space_modal_open(&self) -> bool {
        self.active_modal == Some(ActiveModal::CreateSpace)
    }

    #[inline]
    pub fn is_space_settings_modal_open(&self) -> bool {
        self.active_modal == Some(ActiveModal::SpaceSettings)
    }

    #[inline]
    pub fn is_space_header_actions_menu_open(&self, space_id: &str) -> bool {
        self.space_header_actions_menu
            .as_ref()
            .is_some_and(|m| m.space_id == space_id)
    }

    pub fn dispatch(&self, cmd: CoreCommand) {
        match &cmd {
            CoreCommand::SendMessage {
                room_id,
                reply_to_event_id,
                thread_root_event_id,
                ..
            } => {
                tracing::debug!(
                    action = "SendMessage",
                    room_id = %room_id,
                    has_reply = reply_to_event_id.is_some(),
                    has_thread = thread_root_event_id.is_some(),
                    "User action dispatched"
                );
            }
            CoreCommand::SelectRoom(room_id) => {
                tracing::debug!(
                    action = "SwitchRoom",
                    room_id = %room_id,
                    "User action dispatched"
                );
            }
            CoreCommand::ToggleMicMute => {
                tracing::debug!(action = "ToggleMute", "User action dispatched");
            }
            CoreCommand::RecoverWithKey { .. } => {
                tracing::debug!(action = "RestoreRecoveryKey", "User action dispatched");
            }
            CoreCommand::JoinRoom { room_id } => {
                tracing::debug!(
                    action = "JoinRoom",
                    room_id = %room_id,
                    "User action dispatched"
                );
            }
            CoreCommand::LeaveRoom { room_id } => {
                tracing::debug!(
                    action = "LeaveRoom",
                    room_id = %room_id,
                    "User action dispatched"
                );
            }
            _ => {}
        }
        self.bridge.send(cmd);
    }

    pub fn dispatch_rtc(&self, cmd: RtcViewCommand) {
        match &cmd {
            RtcViewCommand::JoinCall { room_id } => {
                tracing::debug!(
                    action = "JoinCall",
                    room_id = %room_id,
                    "User action dispatched"
                );
            }
            RtcViewCommand::ForceJoinCall { room_id } => {
                tracing::debug!(
                    action = "ForceJoinCall",
                    room_id = %room_id,
                    "User action dispatched"
                );
            }
            RtcViewCommand::LeaveCall => {
                tracing::debug!(action = "LeaveCall", "User action dispatched");
            }
            RtcViewCommand::SetMicMuted(muted) => {
                tracing::debug!(action = "ToggleMute", muted, "User action dispatched");
            }
            RtcViewCommand::StartScreenshare(cfg) => {
                tracing::debug!(
                    action = "StartScreenshare",
                    codec = ?cfg.codec,
                    resolution = ?cfg.resolution,
                    fps = ?cfg.fps,
                    include_system_audio = cfg.include_system_audio,
                    "User action dispatched"
                );
            }
            RtcViewCommand::StartSyntheticScreenshare {
                config,
                width,
                height,
                fps,
            } => {
                tracing::debug!(
                    action = "StartSyntheticScreenshare",
                    codec = ?config.codec,
                    resolution = ?config.resolution,
                    width,
                    height,
                    fps,
                    "Perf automation action dispatched"
                );
            }
            RtcViewCommand::StopScreenshare => {
                tracing::debug!(action = "StopScreenshare", "User action dispatched");
            }
            _ => {}
        }
        self.rtc_bridge.send(cmd);
    }

    pub fn dispatch_desktop(&self, cmd: DesktopCommand) {
        self.desktop_bridge.send(cmd);
    }
}
